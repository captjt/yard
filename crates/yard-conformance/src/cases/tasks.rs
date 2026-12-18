//! "Tasks": one agent, one prompt, in a sandbox. Those that need the agent to do something are
//! in the agent group.

use yard_types::{ErrorCode, Phase, TaskPhase};

use super::{R, case};
use crate::{Case, Ctx, Group, ctx::At, ensure, ensure_eq};

const DOC: &str = "Tasks";

fn c<F: Fn(Ctx) -> Fut + Send + Sync + 'static, Fut: std::future::Future<Output = R> + Send + 'static>(id: &str, rule: &str, f: F) -> Case {
    case(id, Group::Core, format!("{DOC}: {rule}"), f)
}

fn a<F: Fn(Ctx) -> Fut + Send + Sync + 'static, Fut: std::future::Future<Output = R> + Send + 'static>(id: &str, rule: &str, f: F) -> Case {
    case(id, Group::Agent, format!("{DOC}: {rule}"), f)
}

pub(crate) fn cases() -> Vec<Case> {
    vec![
        c("tasks.put", "PUT /v1/tasks/{id}: 201 when it made one, 200 for the same spec, 409 spec_mismatch carrying the task", put),
        c("tasks.create-makes-sandbox", "the sandbox is made from what PUT /v1/sandboxes takes when it doesn't exist; that part is never compared", create_makes_sandbox),
        c("tasks.no-sandbox", "no sandbox by that name and nothing to make it with: 404", no_sandbox),
        c("tasks.tasks-disabled", "a task to a sandbox whose template has tasks: false is 409", tasks_disabled),
        c("tasks.unknown-repo", "repo names a repository already put in the sandbox: 409 unknown_repo otherwise", unknown_repo),
        c("tasks.unknown-agent", "the agent must be one of the template's: 400", unknown_agent),
        c("tasks.delivered", "starting while its sandbox starts, then delivered, with its session and pane", delivered),
        c("tasks.queued", "queued, with the position, while its sandbox waits for admission", queued).alone(),
        c("tasks.resumes-paused", "a task resumes its paused sandbox", resumes_paused),
        c("tasks.resumes-released", "a task resumes its released sandbox", resumes_released),
        c("tasks.resumes-failed", "a task tries its failed sandbox again, as a resume does", resumes_failed),
        c("tasks.undelivered-across-pause", "an undelivered task stays starting while its sandbox is paused, showing the sandbox's phase", undelivered_across_pause),
        c("tasks.cancel", "DELETE cancels it, delivered or not; a finished task stays as it is", cancel),
        c("tasks.list", "GET /v1/tasks?label&sandbox, with a cursor", list),
        c("tasks.sandbox-uid", "a task shows its sandbox's uid, so the tasks of a name made again are told apart", sandbox_uid),
        case("tasks.retention", Group::Timing, format!("{DOC}: a finished task's record is kept 7 days, then removed, and its ID is free again"), retention).alone(),
        c("tasks.sandbox-deleted", "a task whose sandbox is deleted fails", sandbox_deleted),
        c("tasks.sandbox-failed", "a task whose sandbox can't start fails", sandbox_failed),
        c("tasks.failed-not-retried", "a failed task isn't retried under its id: a PUT with it answers the failed task", failed_not_retried),
        c("tasks.repos", "PUT …/repos/{repo} takes a git bundle: created, then fetched into; 400 for what isn't one", repos),
        c("tasks.repos-phases", "the repos route wakes a paused sandbox, waits for a starting one, and is 409 for one that's released, failed or deleted", repos_phases),
        c("tasks.repos-queued", "the repos route is 409 for a queued sandbox", repos_queued).alone(),
        c("tasks.unknown-ref", "a ref that isn't a branch of the repository fails the task", unknown_ref),
        c("tasks.names-refused", "a repository name or a ref that could climb out of ~/work or read as an option is 400, before anything else", names_refused),
        c("tasks.bundle-no-branch", "a task with no repository has no branch: 409 no_branch", bundle_no_branch),
        c("tasks.bundle-undelivered", "no bundle from a task that was never delivered: 409", bundle_undelivered).alone(),
        c("tasks.bundle-nothing-new", "a bundle with nothing new is 204", bundle_nothing_new),
        c("tasks.bundle-phases", "the bundle route is 409 when the task's sandbox is released or deleted", bundle_phases),
        c("tasks.bundle-wakes", "the bundle route wakes a paused sandbox, and answers once it's ready", bundle_wakes),
        a("tasks.agent-done", "done once the agent was seen working, then back at an empty prompt", agent_done),
        a("tasks.agent-waiting", "waiting while the agent waits on a person, then done", agent_waiting),
        a("tasks.agent-error", "an agent that stops with an error fails the task", agent_error),
        a("tasks.pause-interrupts", "a task that's cut off fails (interrupted); it's never called done", pause_interrupts),
        a("tasks.waiting-across-pause", "a waiting task stays waiting across a pause, showing its sandbox's phase; gone after the resume, it fails", waiting_across_pause),
        a("tasks.waiting-survives", "a waiting task whose agent is still there after the resume stays waiting", waiting_survives),
        a("tasks.bundle", "a task's commits come back as a bundle, and the route wakes a paused sandbox", bundle),
    ]
}

async fn put(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let id = cx.name();
    let spec = cx.task_spec(m.name());
    let t = cx.put_task(&id, spec.clone()).await?.expect(201)?.task()?;
    ensure!(matches!(t.phase, TaskPhase::Queued | TaskPhase::Starting), "a new task is queued or starting, not {}", t.phase);
    let again = cx.put_task(&id, spec.clone()).await?.expect(200)?.task()?;
    ensure_eq!(again.uid, t.uid, "the same task");
    let mut other = spec;
    other["prompt"] = "Something else.".into();
    let e = cx.put_task(&id, other).await?.expect_error(409, ErrorCode::SpecMismatch)?;
    ensure_eq!(e.task.map(|t| t.uid), Some(t.uid), "a task's 409 carries the task");
    Ok(())
}

async fn create_makes_sandbox(cx: Ctx) -> R {
    let (name, id) = (cx.name(), cx.name());
    let mut spec = cx.task_spec(&name);
    spec["create"] = cx.spec(&cx.fx().basic.clone());
    cx.put_task(&id, spec.clone()).await?.expect(201)?;
    cx.put(&name, cx.spec(&cx.fx().basic.clone())).await?.expect(200)?;
    spec["create"] = cx.spec(&cx.fx().stuck.clone());
    cx.put_task(&id, spec).await?.expect(200)?;
    cx.wait_task(&id, TaskPhase::Delivered).await?;
    Ok(())
}

async fn no_sandbox(cx: Ctx) -> R {
    cx.put_task(&cx.name(), cx.task_spec(&cx.name())).await?.expect_error(404, ErrorCode::NotFound)?;
    Ok(())
}

async fn tasks_disabled(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().no_tasks.clone()).await?;
    cx.put_task(&cx.name(), cx.task_spec(m.name())).await?.expect_error(409, ErrorCode::TasksDisabled)?;
    let mut spec = cx.task_spec(&cx.name());
    spec["create"] = cx.spec(&cx.fx().no_tasks.clone());
    cx.put_task(&cx.name(), spec).await?.expect_error(409, ErrorCode::TasksDisabled)?;
    Ok(())
}

async fn unknown_repo(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let mut spec = cx.task_spec(m.name());
    spec["repo"] = "nothing-here".into();
    let e = cx.put_task(&cx.name(), spec).await?.expect_error(409, ErrorCode::UnknownRepo)?;
    ensure!(e.sandbox.is_some(), "a 409 about the sandbox carries it");
    Ok(())
}

async fn unknown_agent(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let mut spec = cx.task_spec(m.name());
    spec["agent"] = "nobody".into();
    cx.put_task(&cx.name(), spec).await?.expect_error(400, ErrorCode::InvalidRequest)?;
    Ok(())
}

async fn delivered(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().basic.clone()).await?;
    let id = cx.name();
    let t = cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?.task()?;
    ensure_eq!(t.phase, TaskPhase::Starting, "starting, while its sandbox starts");
    ensure_eq!(t.sandbox_phase, Some(Phase::Starting), "it shows its sandbox's phase");
    let t = cx.wait_task(&id, TaskPhase::Delivered).await?;
    ensure!(t.delivered_at.is_some() && t.session.is_some() && t.pane.is_some(), "delivered, with its session and pane: {t:?}");
    ensure_eq!(t.branch, None, "no repository, no branch");
    Ok(())
}

async fn queued(cx: Ctx) -> R {
    let m = cx.in_phase(At::Queued).await?;
    let id = cx.name();
    let t = cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?.task()?;
    ensure_eq!((t.phase, t.position), (TaskPhase::Queued, Some(1)), "queued, with its sandbox's position");
    Ok(())
}

async fn resumes_paused(cx: Ctx) -> R {
    let m = cx.in_phase(At::Paused).await?;
    let id = cx.name();
    cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?;
    ensure!(cx.get(m.name()).await?.phase != Phase::Paused, "the task resumed it");
    cx.wait_task(&id, TaskPhase::Delivered).await?;
    Ok(())
}

async fn resumes_released(cx: Ctx) -> R {
    let m = cx.in_phase(At::Released).await?;
    let id = cx.name();
    cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?;
    cx.wait_task(&id, TaskPhase::Delivered).await?;
    ensure_eq!(cx.get(m.name()).await?.generation, m.sandbox.generation + 1, "on a new pod");
    Ok(())
}

async fn resumes_failed(cx: Ctx) -> R {
    let m = cx.in_phase(At::Failed).await?;
    let id = cx.name();
    cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?;
    // Its template's starts always fail: the task fails with it, on a new pod.
    let t = cx.wait_task(&id, TaskPhase::Failed).await?;
    ensure_eq!(t.reason.as_deref(), Some("sandbox_failed"), "its reason");
    ensure_eq!(cx.get(m.name()).await?.generation, m.sandbox.generation + 1, "the sandbox was tried again");
    Ok(())
}

async fn undelivered_across_pause(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().stuck.clone()).await?;
    let id = cx.name();
    cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?;
    cx.pause(m.name()).await?.expect(200)?;
    let t = cx.task(&id).await?;
    ensure_eq!((t.phase, t.sandbox_phase), (TaskPhase::Starting, Some(Phase::Paused)), "still starting, and it shows the pause");
    cx.resume(m.name()).await?.expect(200)?;
    let t = cx.task(&id).await?;
    ensure_eq!((t.phase, t.sandbox_phase), (TaskPhase::Starting, Some(Phase::Starting)), "still starting after the resume");
    Ok(())
}

async fn cancel(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().stuck.clone()).await?;
    let id = cx.name();
    cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?;
    let t = cx.api().delete(&format!("/v1/tasks/{id}")).await?.expect(200)?.task()?;
    ensure_eq!(t.phase, TaskPhase::Canceled, "canceled before delivery");
    ensure!(t.delivered_at.is_none(), "never delivered");
    let again = cx.api().delete(&format!("/v1/tasks/{id}")).await?.expect(200)?.task()?;
    ensure_eq!(again.finished_at, t.finished_at, "a finished task stays as it is");
    let (_, id) = cx.delivered_task().await?;
    let t = cx.api().delete(&format!("/v1/tasks/{id}")).await?.expect(200)?.task()?;
    ensure_eq!(t.phase, TaskPhase::Canceled, "canceled after delivery");
    cx.api().delete(&format!("/v1/tasks/{}", cx.name())).await?.expect_error(404, ErrorCode::NotFound)?;
    Ok(())
}

async fn sandbox_uid(cx: Ctx) -> R {
    let basic = cx.fx().basic.clone();
    let first = cx.create(&basic).await?;
    let a = cx.name();
    let ta = cx.put_task(&a, cx.task_spec(first.name())).await?.expect(201)?.task()?;
    ensure_eq!(ta.sandbox_uid, first.sandbox.uid, "the task shows its sandbox's uid");
    cx.delete(first.name(), "delete").await?.expect(200)?;
    let second = cx.put(first.name(), cx.spec(&basic)).await?.expect(201)?.sandbox()?;
    ensure!(second.uid != first.sandbox.uid, "the name made again has a new uid");
    let b = cx.name();
    let tb = cx.put_task(&b, cx.task_spec(first.name())).await?.expect(201)?.task()?;
    ensure_eq!(tb.sandbox_uid, second.uid, "the new task shows the new sandbox's uid");
    let list = cx.api().get(&format!("/v1/tasks?{}&sandbox={}", cx.label_query(), first.name())).await?.expect(200)?.json()?;
    let mut uids: Vec<(String, String)> =
        list["tasks"].as_array().ok_or("a task list")?.iter().map(|t| (t["id"].as_str().unwrap_or("").to_string(), t["sandbox_uid"].as_str().unwrap_or("").to_string())).collect();
    uids.sort();
    let mut want = vec![(a, first.sandbox.uid.clone()), (b, second.uid.clone())];
    want.sort();
    ensure_eq!(uids, want, "both of the name's tasks, each with its own sandbox's uid");
    Ok(())
}

async fn retention(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().stuck.clone()).await?;
    let id = cx.name();
    let first = cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?.task()?;
    cx.api().delete(&format!("/v1/tasks/{id}")).await?.expect(200)?;
    // 7 days, or what the target says it keeps (a cluster made for tests keeps them less).
    let keep = cx.target().task_retention.max(cx.target().event_retention);
    let margin = cx.target().margin;
    cx.advance(keep - margin).await?;
    ensure_eq!(cx.task(&id).await?.phase, TaskPhase::Canceled, "kept, finished, for 7 days");
    cx.advance(2 * margin).await?;
    cx.api().get(&format!("/v1/tasks/{id}")).await?.expect_error(404, ErrorCode::NotFound)?;
    let again = cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?.task()?;
    ensure!(again.uid != first.uid, "the ID is free again: a new task");
    Ok(())
}

async fn list(cx: Ctx) -> R {
    let a = cx.create(&cx.fx().basic.clone()).await?;
    let b = cx.create(&cx.fx().basic.clone()).await?;
    let (ta, tb) = (cx.name(), cx.name());
    cx.put_task(&ta, cx.task_spec(a.name())).await?.expect(201)?;
    cx.put_task(&tb, cx.task_spec(b.name())).await?.expect(201)?;
    let all = cx.api().get(&format!("/v1/tasks?{}", cx.label_query())).await?.expect(200)?.json()?;
    ensure!(all["cursor"].is_string(), "a list answers a cursor");
    ensure_eq!(all["tasks"].as_array().map(Vec::len), Some(2), "both, by label");
    let one = cx.api().get(&format!("/v1/tasks?{}&sandbox={}", cx.label_query(), a.name())).await?.expect(200)?.json()?;
    let ids: Vec<&str> = one["tasks"].as_array().unwrap().iter().filter_map(|t| t["id"].as_str()).collect();
    ensure_eq!(ids, vec![ta.as_str()], "by sandbox");
    Ok(())
}

async fn sandbox_deleted(cx: Ctx) -> R {
    let (m, id) = cx.delivered_task().await?;
    cx.delete(m.name(), "delete").await?.expect(200)?;
    let t = cx.task(&id).await?;
    ensure_eq!((t.phase, t.reason.as_deref()), (TaskPhase::Failed, Some("sandbox_deleted")), "the task");
    Ok(())
}

async fn sandbox_failed(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().broken.clone()).await?;
    let id = cx.name();
    cx.put_task(&id, cx.task_spec(m.name())).await?.expect(201)?;
    let t = cx.wait_task(&id, TaskPhase::Failed).await?;
    ensure_eq!(t.reason.as_deref(), Some("sandbox_failed"), "its reason");
    Ok(())
}

async fn failed_not_retried(cx: Ctx) -> R {
    let m = cx.create(&cx.fx().broken.clone()).await?;
    let id = cx.name();
    let spec = cx.task_spec(m.name());
    cx.put_task(&id, spec.clone()).await?.expect(201)?;
    let failed = cx.wait_task(&id, TaskPhase::Failed).await?;
    let again = cx.put_task(&id, spec).await?.expect(200)?.task()?;
    ensure_eq!((again.uid, again.phase), (failed.uid, TaskPhase::Failed), "the same, failed task");
    Ok(())
}

async fn repos(cx: Ctx) -> R {
    let m = cx.in_phase(At::Ready).await?;
    let first = cx.put_repo(m.name(), "repo").await?.expect(200)?.json()?;
    ensure_eq!(first["created"], true, "the first put makes it");
    ensure_eq!(first["heads"][0]["name"], "refs/heads/main", "the bundle's ref");
    let second = cx.put_repo(m.name(), "repo").await?.expect(200)?.json()?;
    ensure_eq!(second["created"], false, "the second fetches into it");
    ensure!(cx.get(m.name()).await?.repos.iter().any(|r| r.as_str() == "repo"), "the sandbox lists it");
    let r = cx.api().call("PUT", &format!("/v1/sandboxes/{}/repos/other", m.name()), crate::Body::Bytes(b"not a bundle".to_vec()), &[]).await?;
    r.expect_error(400, ErrorCode::InvalidRequest)?;
    let r = cx.api().call("PUT", &format!("/v1/sandboxes/{}/repos/.git", m.name()), crate::Body::Bytes(crate::ctx::TINY_BUNDLE.to_vec()), &[]).await?;
    r.expect_error(400, ErrorCode::InvalidRequest)?;
    Ok(())
}

async fn repos_phases(cx: Ctx) -> R {
    let p = cx.in_phase(At::Paused).await?;
    cx.put_repo(p.name(), "repo").await?.expect(200)?;
    ensure_eq!(cx.get(p.name()).await?.phase, Phase::Ready, "it woke the paused sandbox");
    let s = cx.create(&cx.fx().basic.clone()).await?;
    ensure_eq!(s.sandbox.phase, Phase::Starting, "a new sandbox");
    cx.put_repo(s.name(), "repo").await?.expect(200)?;
    for at in [At::Released, At::Failed, At::Deleted] {
        let m = cx.in_phase(at).await?;
        super::wrong_phase(&cx.put_repo(m.name(), "repo").await?, at.phase())?;
    }
    Ok(())
}

async fn unknown_ref(cx: Ctx) -> R {
    let m = cx.in_phase(At::Ready).await?;
    cx.put_repo(m.name(), "repo").await?.expect(200)?;
    let mut spec = cx.task_spec(m.name());
    spec["repo"] = "repo".into();
    spec["ref"] = "no-such-branch".into();
    let id = cx.name();
    cx.put_task(&id, spec).await?.expect(201)?;
    let t = cx.wait_task(&id, TaskPhase::Failed).await?;
    ensure_eq!(t.reason.as_deref(), Some("unknown_ref"), "its reason");
    Ok(())
}

async fn names_refused(cx: Ctx) -> R {
    let m = cx.in_phase(At::Ready).await?;
    for repo in ["-x", "--upload-pack=touch", "a..b", ".git"] {
        let r = cx
            .api()
            .call(
                "PUT",
                &format!("/v1/sandboxes/{}/repos/{repo}", m.name()),
                crate::Body::Bytes(crate::ctx::TINY_BUNDLE.to_vec()),
                &[("content-type", yard_types::api::GIT_BUNDLE)],
            )
            .await?;
        r.expect_error(400, ErrorCode::InvalidRequest).map_err(|e| format!("repository {repo}: {e}"))?;
    }
    for (repo, git_ref) in [("-x", "main"), ("repo", "-x"), ("repo", "../main"), ("repo", "a..b"), ("repo", "--orphan")] {
        let mut spec = cx.task_spec(m.name());
        spec["repo"] = repo.into();
        spec["ref"] = git_ref.into();
        cx.put_task(&cx.name(), spec).await?.expect_error(400, ErrorCode::InvalidRequest).map_err(|e| format!("repo {repo}, ref {git_ref}: {e}"))?;
    }
    Ok(())
}

async fn bundle_no_branch(cx: Ctx) -> R {
    let (_, id) = cx.delivered_task().await?;
    let e = cx.api().get(&format!("/v1/tasks/{id}/bundle")).await?.expect_error(409, ErrorCode::NoBranch)?;
    ensure!(e.task.is_some(), "a task's 409 carries the task");
    Ok(())
}

async fn repos_queued(cx: Ctx) -> R {
    let m = cx.in_phase(At::Queued).await?;
    super::wrong_phase(&cx.put_repo(m.name(), "repo").await?, Phase::Queued)
}

async fn bundle_phases(cx: Ctx) -> R {
    for (volume, phase) in [("keep", Phase::Released), ("delete", Phase::Deleted)] {
        let (name, id) = repo_task(&cx).await?;
        cx.delete(&name, volume).await?.expect(200)?;
        let e = cx.api().get(&format!("/v1/tasks/{id}/bundle")).await?.expect_error(409, ErrorCode::WrongPhase)?;
        ensure_eq!(e.sandbox.map(|s| s.phase), Some(phase), "the 409 carries the sandbox");
    }
    Ok(())
}

async fn bundle_wakes(cx: Ctx) -> R {
    let (name, id) = repo_task(&cx).await?;
    cx.pause(&name).await?.expect(200)?;
    cx.api().get(&format!("/v1/tasks/{id}/bundle")).await?.expect(204)?;
    ensure_eq!(cx.get(&name).await?.phase, Phase::Ready, "woken for it");
    Ok(())
}

/// A task with a repository, canceled before it was delivered: there's no bundle to read.
async fn bundle_undelivered(cx: Ctx) -> R {
    let m = cx.in_phase(At::Ready).await?;
    cx.put_repo(m.name(), "repo").await?.expect(200)?;
    cx.pause(m.name()).await?.expect(200)?;
    let mut spec = cx.task_spec(m.name());
    spec["repo"] = "repo".into();
    let id = cx.name();
    cx.put_task(&id, spec).await?.expect(201)?;
    let t = cx.api().delete(&format!("/v1/tasks/{id}")).await?.expect(200)?.task()?;
    ensure!(t.delivered_at.is_none(), "canceled before it was delivered");
    let e = cx.api().get(&format!("/v1/tasks/{id}/bundle")).await?.expect_error(409, ErrorCode::WrongPhase)?;
    ensure!(e.task.is_some(), "a task's 409 carries the task");
    Ok(())
}

async fn repo_task(cx: &Ctx) -> Result<(String, String), String> {
    let m = cx.in_phase(At::Ready).await?;
    cx.put_repo(m.name(), "repo").await?.expect(200)?;
    let mut spec = cx.task_spec(m.name());
    spec["repo"] = "repo".into();
    spec["ref"] = "main".into();
    let id = cx.name();
    let t = cx.put_task(&id, spec).await?.expect(201)?.task()?;
    ensure_eq!(t.branch, Some(format!("yard/{id}")), "its own branch");
    cx.wait_task(&id, TaskPhase::Delivered).await?;
    Ok((m.name().to_string(), id))
}

async fn bundle_nothing_new(cx: Ctx) -> R {
    let (_, id) = repo_task(&cx).await?;
    cx.api().get(&format!("/v1/tasks/{id}/bundle")).await?.expect(204)?;
    Ok(())
}

async fn agent_done(cx: Ctx) -> R {
    let (m, id) = cx.delivered_task().await?;
    cx.agent(&id, "working").await?;
    ensure_eq!(cx.task(&id).await?.phase, TaskPhase::Working, "working");
    cx.agent(&id, "idle").await?;
    let t = cx.task(&id).await?;
    ensure_eq!(t.phase, TaskPhase::Done, "done");
    ensure!(t.finished_at.is_some(), "a finished time");
    ensure_eq!(cx.get(m.name()).await?.phase, Phase::Ready, "the sandbox stays");
    Ok(())
}

async fn agent_waiting(cx: Ctx) -> R {
    let (_, id) = cx.delivered_task().await?;
    cx.agent(&id, "working").await?;
    cx.agent(&id, "waiting").await?;
    ensure_eq!(cx.task(&id).await?.phase, TaskPhase::Waiting, "waiting");
    cx.agent(&id, "working").await?;
    cx.agent(&id, "idle").await?;
    ensure_eq!(cx.task(&id).await?.phase, TaskPhase::Done, "done");
    Ok(())
}

async fn agent_error(cx: Ctx) -> R {
    let (_, id) = cx.delivered_task().await?;
    cx.agent(&id, "working").await?;
    cx.agent(&id, "error").await?;
    let t = cx.task(&id).await?;
    ensure_eq!((t.phase, t.reason.as_deref()), (TaskPhase::Failed, Some("agent_failed")), "the task");
    Ok(())
}

async fn pause_interrupts(cx: Ctx) -> R {
    for step in [None, Some("working")] {
        let (m, id) = cx.delivered_task().await?;
        if let Some(step) = step {
            cx.agent(&id, step).await?;
        }
        cx.pause(m.name()).await?.expect(200)?;
        let t = cx.task(&id).await?;
        ensure_eq!((t.phase, t.reason.as_deref()), (TaskPhase::Failed, Some("interrupted")), "a {} task across a pause", step.unwrap_or("delivered"));
        cx.resume(m.name()).await?.expect(200)?;
        cx.wait_phase(m.name(), Phase::Ready).await?;
        ensure_eq!(cx.task(&id).await?.phase, TaskPhase::Failed, "still failed after the resume: never called done");
    }
    Ok(())
}

async fn waiting_across_pause(cx: Ctx) -> R {
    let (m, id) = cx.delivered_task().await?;
    cx.agent(&id, "working").await?;
    cx.agent(&id, "waiting").await?;
    cx.pause(m.name()).await?.expect(200)?;
    let t = cx.task(&id).await?;
    ensure_eq!((t.phase, t.sandbox_phase), (TaskPhase::Waiting, Some(Phase::Paused)), "waiting, across the pause");
    cx.resume(m.name()).await?.expect(200)?;
    cx.wait_phase(m.name(), Phase::Ready).await?;
    let t = cx.task(&id).await?;
    ensure_eq!((t.phase, t.reason.as_deref()), (TaskPhase::Failed, Some("interrupted")), "what it waited on is gone");
    Ok(())
}

async fn waiting_survives(cx: Ctx) -> R {
    let (m, id) = cx.delivered_task().await?;
    cx.agent(&id, "working").await?;
    cx.agent(&id, "waiting").await?;
    cx.hooks().agent_survives_restart(&cx.target().tenant, &id, true).await?;
    cx.pause(m.name()).await?.expect(200)?;
    cx.resume(m.name()).await?.expect(200)?;
    cx.wait_phase(m.name(), Phase::Ready).await?;
    ensure_eq!(cx.task(&id).await?.phase, TaskPhase::Waiting, "still waiting");
    cx.agent(&id, "working").await?;
    cx.agent(&id, "idle").await?;
    ensure_eq!(cx.task(&id).await?.phase, TaskPhase::Done, "done, in the new pod");
    Ok(())
}

async fn bundle(cx: Ctx) -> R {
    let (name, id) = repo_task(&cx).await?;
    cx.agent(&id, "working").await?;
    cx.hooks().agent_commits(&cx.target().tenant, &id, crate::ctx::TINY_BUNDLE.to_vec()).await?;
    cx.agent(&id, "idle").await?;
    cx.pause(&name).await?.expect(200)?;
    let r = cx.api().get(&format!("/v1/tasks/{id}/bundle")).await?.expect(200)?;
    ensure!(r.bytes.starts_with(b"# v2 git bundle\n"), "a git bundle");
    ensure_eq!(cx.get(&name).await?.phase, Phase::Ready, "the bundle route woke the sandbox");
    Ok(())
}
