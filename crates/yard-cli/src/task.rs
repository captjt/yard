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
use tokio::signal::unix::Signal;
use yard_types::{LabelSelector, Limit, Phase, Sandbox, SandboxName, SandboxSpec, Task, TaskId, TaskList, TaskPhase, TaskSpec, Template};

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

/// The task by that ID, unless there's none.
async fn existing_task(api: &Api, id: &TaskId) -> R<Option<Got<Task>>> {
    match api.json::<Task>(api.get(&format!("/v1/tasks/{id}"))).await {
        Ok(g) => Ok(Some(g)),
        Err(f) if f.is("not_found") => Ok(None),
        Err(f) => Err(f),
    }
}

/// A failure before the task was made, once this run had made its sandbox: it says what's left,
/// and how to remove it.
async fn left(api: &Api, name: &SandboxName, made: bool, mut f: Fail) -> Fail {
    if made {
        f.message = format!("{}; {}", f.message, no_task(api, name, true).await);
    }
    f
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

    // 0. A task an earlier run made with this --id: this run picks it up as it is, and makes and
    // pushes nothing. One that ended is that run's result: an ID names one task for 7 days after
    // it ends, and another --id runs the prompt again.
    if a.id.is_some()
        && let Some(got) = existing_task(api, &id).await?
    {
        let t = &got.value;
        let repo = match &a.repo {
            Some(path) => Some(git::repo_name(Some(path), a.repo_name.clone()).await?),
            None => None,
        };
        // What the API compares (all but `create`). The agent only when --agent is given: without
        // it, a retry takes the task's own.
        let differs: Vec<&str> = [
            ("sandbox", t.sandbox != name),
            ("agent", a.agent.as_ref().is_some_and(|x| x != &t.agent)),
            ("prompt", t.prompt != prompt),
            ("repository", t.repo != repo),
            ("ref", t.git_ref != a.git_ref),
            ("labels", t.labels != task_labels),
        ]
        .into_iter()
        .filter_map(|(field, differs)| differs.then_some(field))
        .collect();
        if !differs.is_empty() {
            let mut f = Fail::new(format!("task {id} is there already with a different {}: give another --id", differs.join(", ")));
            f.code = Some("spec_mismatch".into());
            return Err(f);
        }
        if t.phase.is_finished() {
            return finished(api, out, &a, &id, got, &mut stop).await;
        }
        // Live: followed as if this run had made it. It was pushed to before it was made, so
        // nothing is pushed again.
        out.progress(format!("{id}: already there ({}), so nothing is made or pushed: yard follows it", t.phase));
        return finish(api, out, &a, &id, &name, a.sandbox.is_none(), got, &mut stop).await;
    }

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
    // Whether this run made the sandbox before the task: a failure until the task is made says
    // what's left.
    let mut made = false;

    // 2. The repository, as a bundle. The repos route takes one only once the sandbox has a
    // place (it answers 409 while it's queued), so yard waits for that first, and the task is
    // made only after it.
    let mut repo = None;
    if let Some(path) = &a.repo {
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
            Err(f) => return Err(left(api, &name, made, f).await),
        };
    } else if !a.branches.extra.is_empty() || a.branches.all_branches {
        return Err(Fail::new("--branch and --all-branches need --repo").exit(exit::USAGE));
    }

    // 3. The task.
    let spec = TaskSpec { sandbox: name.clone(), create: Some(create), agent, prompt, repo, git_ref: a.git_ref.clone(), labels: task_labels };
    if let Err(e) = spec.validate() {
        return Err(left(api, &name, made, Fail::new(e.to_string()).exit(exit::USAGE)).await);
    }
    let put = tokio::select! {
        r = api.json::<Task>(api.request(Method::PUT, &format!("/v1/tasks/{id}")).json(&spec)) => r,
        _ = stop.recv() => {
            out.progress(format!("\nyard: stopped while task {id} was being made: it may be there (yard task {id}), and yard cancel {id} stops it"));
            return Ok(exit::INTERRUPTED);
        }
    };
    let got = match put {
        Ok(g) => g,
        Err(mut f) if f.is("spec_mismatch") => {
            f.message = format!("task {id} is there already with a different sandbox, agent, prompt, repository, ref or labels: give another --id");
            return Err(left(api, &name, made, f).await);
        }
        Err(f) => return Err(left(api, &name, made, f).await),
    };
    if got.status == 201 {
        out.progress(format!("{id}: made, for {} in {name}", spec.agent));
    } else {
        out.progress(format!("{id}: already there ({})", got.value.phase));
    }
    finish(api, out, &a, &id, &name, own, got, &mut stop).await
}

/// A run given the ID of a task that has ended: an ID names one task, so this is that task's
/// result, and its outcome is the exit status (done 0, failed 3, canceled 4). Nothing is made or
/// pushed. With --fetch, a done task's commits are brought back, as the run that made it would
/// have (a retry after a dropped connection needs them). With --fetch, 0 means they're in the
/// repository, so if they can't come back the exit is 1, as for a failed fetch in a first run.
/// The record names a branch but no commit, so a copy fetched before can't be told from none.
async fn finished(api: &Api, out: &Out, a: &RunArgs, id: &TaskId, got: Got<Task>, stop: &mut Signal) -> R<i32> {
    let t = &got.value;
    let code = watch::task_exit(t.phase);
    print_one(out, &got);
    out.progress(format!("{id} is a finished task ({} {} ago): a new run needs another --id. Nothing was made or pushed", t.phase, ago(watch::ended_at(t))));
    if let (Some(path), true, exit::OK, Some(_)) = (&a.repo, a.fetch, code, &t.branch) {
        tokio::select! {
            r = git::fetch(api, out, id, Some(path)) => if let Err(mut f) = r {
                f.message = format!("its commits couldn't be brought back: {}", f.message);
                return Err(f);
            },
            _ = stop.recv() => {
                out.progress(format!("\nyard: stopped: its commits: yard fetch {id} {}", path.display()));
                return Ok(exit::INTERRUPTED);
            }
        }
    }
    Ok(code)
}

/// The rest of a run once its task is there. With --detach, the task as it is and what's left;
/// otherwise the task followed to its end, its commits brought back with --fetch, and what's left,
/// which a failed fetch says too.
#[allow(clippy::too_many_arguments)]
async fn finish(api: &Api, out: &Out, a: &RunArgs, id: &TaskId, name: &SandboxName, own: bool, got: Got<Task>, stop: &mut Signal) -> R<i32> {
    if a.detach {
        if got.value.phase == TaskPhase::Queued {
            out.progress(watch::task_line(out, &got.value));
        }
        print_task(out, &got);
        if own {
            what_stays(api, out, name).await;
        }
        if !got.value.phase.is_finished() {
            out.progress(format!("follow it: yard task {id} --follow"));
        }
        return Ok(exit::OK);
    }

    let followed = tokio::select! {
        r = watch::task(api, out, id, deadline(a.timeout)) => r,
        _ = stop.recv() => {
            out.progress(format!("\nyard: {id} carries on in {name}. Follow it: yard task {id} --follow. Cancel it: yard cancel {id}"));
            return Ok(exit::INTERRUPTED);
        }
    };
    let ended = followed?;
    let t = &ended.value;
    let code = watch::task_exit(t.phase);
    let mut fetched = Ok(());
    if code == exit::OK && t.branch.is_some() {
        match (&a.repo, a.fetch) {
            (Some(path), true) => tokio::select! {
                r = git::fetch(api, out, id, Some(path)) => fetched = r,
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
        what_stays(api, out, name).await;
    }
    fetched?;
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
    print_one(out, &got);
    Ok(code)
}

/// A task as `yard task` shows it: each field, or the API's JSON.
fn print_one(out: &Out, got: &Got<Task>) {
    if out.json() {
        out.raw(&got.raw);
        return;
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
