//! Code in and out as git bundles: `push` puts a local clone's branches in a sandbox, and
//! `fetch` brings a task's commits back onto `yard/<id>`. git gets paths and names as
//! arguments, never through a shell, and `fetch` never touches the checked-out branch or the
//! working tree.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

use futures_util::StreamExt;
use reqwest::{Method, header};
use tokio::io::AsyncWriteExt;
use yard_types::{RepoName, RepoReceipt, SandboxName, TaskId, TaskSpec, api::GIT_BUNDLE};

use crate::{
    api::Api,
    fail::{Fail, R},
    out::Out,
};

/// The most a bundle may be, either way: the API's own cap.
const BUNDLE_LIMIT: u64 = 256 * 1024 * 1024;

async fn git(dir: &Path, args: &[&str]) -> R<String> {
    let out = tokio::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| Fail::new(format!("can't run git: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(Fail::new(format!("git {} failed: {err}", args.first().copied().unwrap_or_default())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The clone's top directory.
async fn toplevel(path: Option<&Path>) -> R<PathBuf> {
    let dir = path.unwrap_or(Path::new("."));
    let top = git(dir, &["rev-parse", "--show-toplevel"]).await.map_err(|_| Fail::new(format!("{} isn't in a git clone", dir.display())))?;
    Ok(PathBuf::from(top))
}

/// A directory of its own for a bundle, only the user's, removed when it's dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> R<Scratch> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!("yard-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| Fail::new(format!("can't make {}: {e}", dir.display())))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Puts the clone at `path` in sandbox `name` as `repo` (default: its directory's name): its
/// checked-out commit and every branch, as one bundle.
pub async fn push(api: &Api, out: &Out, name: &SandboxName, path: Option<&Path>, repo: Option<RepoName>) -> R<RepoName> {
    let top = toplevel(path).await?;
    let repo = match repo {
        Some(r) => r,
        None => {
            let base = top.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            base.parse().map_err(|e| Fail::new(format!("the clone's directory name {base:?} can't name a repository in the sandbox ({e}): give --as NAME")))?
        }
    };
    if git(&top, &["rev-parse", "--verify", "--quiet", "HEAD"]).await.is_err() {
        return Err(Fail::new(format!("{} has no commits to push", top.display())));
    }
    if !git(&top, &["status", "--porcelain", "--untracked-files=no"]).await?.is_empty() {
        out.progress(format!("note: {} has uncommitted changes; only commits go in", top.display()));
    }
    let scratch = Scratch::new()?;
    let file = scratch.0.join("in.bundle");
    git(&top, &["bundle", "create", "--quiet", &file.to_string_lossy(), "HEAD", "--branches"]).await?;
    let size = std::fs::metadata(&file)?.len();
    if size > BUNDLE_LIMIT {
        return Err(Fail::new(format!("the bundle is {} MiB; the most is 256 MiB", size / (1024 * 1024))));
    }
    out.progress(format!("{name}: pushing {} as {repo} ({})", top.display(), kib(size)));
    let f = tokio::fs::File::open(&file).await?;
    let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(f));
    let rb = api.request(Method::PUT, &format!("/v1/sandboxes/{name}/repos/{repo}")).header(header::CONTENT_TYPE, GIT_BUNDLE).header(header::CONTENT_LENGTH, size).body(body);
    let got = api.json::<RepoReceipt>(rb).await?;
    let r = &got.value;
    if out.json() {
        out.raw(&got.raw);
    } else {
        let verb = if r.created { "cloned" } else { "fetched into" };
        out.line(format!("{name}: {verb} ~/work/{repo} ({}, {} refs)", kib(r.bundle_bytes), r.heads.len()));
    }
    Ok(repo)
}

fn kib(bytes: u64) -> String {
    if bytes < 1024 * 1024 { format!("{} KiB", bytes.div_ceil(1024)) } else { format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0)) }
}

/// Brings task `id`'s commits into the clone at `path`, onto branch `yard/<id>`.
pub async fn fetch(api: &Api, out: &Out, id: &TaskId, path: Option<&Path>) -> R<()> {
    let top = toplevel(path).await?;
    let branch = TaskSpec::branch(id);
    let full = format!("refs/heads/{branch}");
    if git(&top, &["symbolic-ref", "--quiet", "HEAD"]).await.ok().as_deref() == Some(full.as_str()) {
        return Err(Fail::new(format!("{branch} is checked out in {}: switch to another branch first, so yard leaves your working tree alone", top.display())));
    }
    let resp = api.send(api.get(&format!("/v1/tasks/{id}/bundle"))).await?;
    if resp.status().as_u16() == 204 {
        out.progress(format!("{id}: no commits to bring back"));
        return Ok(());
    }
    let scratch = Scratch::new()?;
    let file = scratch.0.join("out.bundle");
    let mut f = tokio::fs::File::create(&file).await?;
    let mut seen: u64 = 0;
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| Fail::new(format!("the bundle broke off: {}", crate::api::root(&e))))?;
        seen += chunk.len() as u64;
        if seen > BUNDLE_LIMIT {
            return Err(Fail::new("the bundle is over 256 MiB"));
        }
        f.write_all(&chunk).await?;
    }
    f.flush().await?;
    drop(f);
    let file_arg = file.to_string_lossy().to_string();
    let heads = git(&top, &["bundle", "list-heads", &file_arg]).await?;
    if !heads.lines().any(|l| l.split_whitespace().nth(1) == Some(full.as_str())) {
        return Err(Fail::new(format!("the task's bundle doesn't carry {branch}")));
    }
    git(&top, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &file_arg, &format!("+{full}:{full}")])
        .await
        .map_err(|f| Fail::new(format!("{}. If it lacks prerequisite commits, fetch into the clone the code was pushed from", f.message)))?;
    let tip = git(&top, &["log", "-1", "--format=%h %s", &full]).await?;
    if out.json() {
        out.line(serde_json::json!({"task": id, "branch": branch, "commit": tip.split(' ').next()}).to_string());
    } else {
        out.line(format!("{id}: its commits are on {branch} in {} (tip: {tip})", top.display()));
    }
    Ok(())
}
