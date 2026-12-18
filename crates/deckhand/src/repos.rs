//! Repositories in and out of the sandbox as git bundles, with no credentials in the pod.
//!
//! In:  PUT the bundle; the first one clones `~/work/<name>`, later ones fetch into origin/*.
//!      The bundle stays at `~/.yard/bundles/<name>.bundle`, which is the clone's `origin`.
//! Out: GET a bundle of the sandbox's own commits: the branches' commits that aren't on
//!      origin/*, so it applies to any copy of the repository the bundle came from.
//! Tasks: a task with `repo` gets its own worktree, `~/work/.tasks/<id>`, on branch `yard/<id>`. A
//!      task ID used again (its old record gone after its retention) starts both afresh.
//!
//! Names and refs come from outside: each is checked against a set that can't climb out of a
//! directory or read as an option, and git gets them after `--` where it takes one, never
//! through a shell.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tokio::process::Command;

/// A repository's name, as the API takes it (`yard_types::RepoName`): a directory under ~/work and
/// an argument to git, so nothing that climbs out or reads as an option.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.starts_with(['.', '-']) && !name.contains("..") && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A branch name, as the API takes it (`yard_types::GitRef`): letters, digits, `.`, `_`, `-` and
/// `/`, in parts none empty, none starting with `.` or `-` or ending with `.lock`, no `..`.
pub fn valid_ref(r: &str) -> bool {
    !r.is_empty()
        && r.len() <= 255
        && !r.contains("..")
        && r.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
        && r.split('/').all(|p| !p.is_empty() && !p.starts_with(['.', '-']) && !p.ends_with(".lock"))
}

/// Why a task's worktree couldn't be made.
#[derive(Debug)]
pub enum WorktreeError {
    /// Its ref isn't a branch of the repository.
    UnknownRef(String),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for WorktreeError {
    fn from(e: anyhow::Error) -> Self {
        WorktreeError::Other(e)
    }
}

impl From<std::io::Error> for WorktreeError {
    fn from(e: std::io::Error) -> Self {
        WorktreeError::Other(e.into())
    }
}

pub struct Repos {
    pub work: PathBuf,
    pub bundles: PathBuf,
}

/// Runs git and returns its stdout, or an error with its stderr.
pub async fn git(dir: Option<&Path>, args: &[&str]) -> anyhow::Result<String> {
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    let out = cmd.args(args).env("GIT_TERMINAL_PROMPT", "0").output().await?;
    if !out.status.success() {
        anyhow::bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Claude Code asks before it works in a git repository it hasn't been told to trust, and the
/// trust the image gives ~/work doesn't reach a repository's worktrees (seen in the POC: a task
/// worktree opened on "Is this a project you trust?"). Sending a repository in is the decision
/// to trust it, so deckhand records it where Claude Code looks. Written whole and renamed into
/// place; Claude Code re-reads the file before it saves its own changes.
pub fn trust(claude_json: &Path, folders: &[&Path]) -> anyhow::Result<()> {
    let mut v: Value = std::fs::read_to_string(claude_json).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}));
    let mut changed = false;
    for f in folders {
        let entry = &mut v["projects"][f.to_string_lossy().as_ref()]["hasTrustDialogAccepted"];
        if *entry != json!(true) {
            *entry = json!(true);
            changed = true;
        }
    }
    if changed {
        let tmp = claude_json.with_extension("json.deckhand");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&v)?)?;
        std::fs::rename(&tmp, claude_json)?;
    }
    Ok(())
}

impl Repos {
    fn claude_json(&self) -> PathBuf {
        self.work.parent().unwrap_or(&self.work).join(".claude.json")
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        self.work.join(name)
    }

    pub fn bundle(&self, name: &str) -> PathBuf {
        self.bundles.join(format!("{name}.bundle"))
    }

    /// Takes a bundle already written to `incoming` and clones or fetches it.
    pub async fn receive(&self, name: &str, incoming: &Path) -> anyhow::Result<Value> {
        let dir = self.dir(name);
        let bundle = self.bundle(name);
        // Check it before it replaces the last good one. `list-heads` needs no repository.
        let heads = git(None, &["bundle", "list-heads", "--", &incoming.to_string_lossy()]).await?;
        anyhow::ensure!(!heads.is_empty(), "the bundle has no refs");
        tokio::fs::rename(incoming, &bundle).await?;
        let cloned = !dir.join(".git").exists();
        if cloned {
            git(None, &["clone", "--quiet", "--", &bundle.to_string_lossy(), &dir.to_string_lossy()]).await?;
        } else {
            git(Some(&dir), &["fetch", "--quiet", "--prune", "origin"]).await?;
        }
        trust(&self.claude_json(), &[&dir])?;
        let mut v = self.describe(name).await?;
        v["cloned"] = json!(cloned);
        Ok(v)
    }

    /// The repository's branches, worktrees and how far each branch is ahead of origin.
    pub async fn describe(&self, name: &str) -> anyhow::Result<Value> {
        let dir = self.dir(name);
        let refs = git(Some(&dir), &["for-each-ref", "--format=%(refname)\t%(objectname:short)\t%(subject)", "refs/heads", "refs/remotes/origin"]).await?;
        let mut branches = Vec::new();
        let mut origin = Vec::new();
        for line in refs.lines() {
            let mut f = line.splitn(3, '\t');
            let (r, sha, subject) = (f.next().unwrap_or(""), f.next().unwrap_or(""), f.next().unwrap_or(""));
            if let Some(b) = r.strip_prefix("refs/heads/") {
                let ahead = git(Some(&dir), &["rev-list", "--count", r, "--not", "--remotes=origin"]).await.unwrap_or_default();
                branches.push(json!({ "branch": b, "commit": sha, "subject": subject, "ahead": ahead.parse::<u64>().unwrap_or(0) }));
            } else if let Some(b) = r.strip_prefix("refs/remotes/origin/")
                && b != "HEAD"
            {
                origin.push(json!({ "branch": b, "commit": sha }));
            }
        }
        let mut worktrees = Vec::new();
        let list = git(Some(&dir), &["worktree", "list", "--porcelain"]).await?;
        for block in list.split("\n\n") {
            let path = block.lines().find_map(|l| l.strip_prefix("worktree ")).unwrap_or_default().to_string();
            let branch = block.lines().find_map(|l| l.strip_prefix("branch refs/heads/")).map(str::to_string);
            let dirty = !git(Some(Path::new(&path)), &["status", "--porcelain"]).await.unwrap_or_default().is_empty();
            worktrees.push(json!({ "path": path, "branch": branch, "dirty": dirty }));
        }
        Ok(json!({ "name": name, "path": dir, "branches": branches, "origin": origin, "worktrees": worktrees }))
    }

    /// Every repository that came in as a bundle.
    pub async fn list(&self) -> anyhow::Result<Vec<Value>> {
        let mut out = Vec::new();
        let Ok(mut rd) = tokio::fs::read_dir(&self.bundles).await else { return Ok(out) };
        let mut names = Vec::new();
        while let Some(e) = rd.next_entry().await? {
            if let Some(n) = e.file_name().to_string_lossy().strip_suffix(".bundle") {
                names.push(n.to_string());
            }
        }
        names.sort();
        for n in names {
            if self.dir(&n).join(".git").exists() {
                out.push(self.describe(&n).await?);
            }
        }
        Ok(out)
    }

    /// A bundle of the commits made here. `branch` picks one; otherwise every branch with new
    /// commits. Returns None when there's nothing new to send.
    pub async fn export(&self, name: &str, branch: Option<&str>, out: &Path) -> anyhow::Result<Option<Vec<String>>> {
        let dir = self.dir(name);
        let mut refs = Vec::new();
        match branch {
            Some(b) => {
                anyhow::ensure!(valid_ref(b), "bad branch name");
                git(Some(&dir), &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{b}")]).await.map_err(|_| anyhow::anyhow!("no branch {b}"))?;
                refs.push(format!("refs/heads/{b}"));
            }
            None => {
                let heads = git(Some(&dir), &["for-each-ref", "--format=%(refname)", "refs/heads"]).await?;
                for r in heads.lines() {
                    let ahead = git(Some(&dir), &["rev-list", "--count", r, "--not", "--remotes=origin"]).await?;
                    if ahead != "0" {
                        refs.push(r.to_string());
                    }
                }
            }
        }
        if refs.is_empty() {
            return Ok(None);
        }
        let mut args = vec!["bundle".to_string(), "create".into(), "--quiet".into(), out.to_string_lossy().into_owned()];
        args.extend(refs.iter().cloned());
        args.extend(["--not".into(), "--remotes=origin".into()]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        match git(Some(&dir), &args).await {
            Ok(_) => Ok(Some(refs)),
            Err(e) if e.to_string().contains("empty bundle") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The task's worktree on branch `yard/<id>`, made from origin's `base` (default: origin's
    /// HEAD, or its one branch if the bundle had no HEAD). The same task (`uid`) gets the one it
    /// had; a task ID used again gets both afresh.
    pub async fn worktree(&self, name: &str, id: &str, uid: &str, base: Option<&str>) -> Result<PathBuf, WorktreeError> {
        if !valid_name(name) || base.is_some_and(|b| !valid_ref(b)) {
            return Err(anyhow::anyhow!("bad repository name or ref").into());
        }
        let dir = self.dir(name);
        if !dir.join(".git").exists() {
            return Err(anyhow::anyhow!("no repository {name}; PUT /v1/repos/{name} first").into());
        }
        let tasks = self.work.join(".tasks");
        let wt = tasks.join(id);
        let owner = tasks.join(format!("{id}.uid"));
        let branch = format!("yard/{id}");
        trust(&self.claude_json(), &[&dir, &wt])?;
        let mine = tokio::fs::read_to_string(&owner).await.is_ok_and(|u| u.trim() == uid);
        if mine && wt.join(".git").exists() {
            return Ok(wt);
        }
        let start = match base {
            Some(b) => {
                if git(Some(&dir), &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{b}")]).await.is_err() {
                    return Err(WorktreeError::UnknownRef(format!("{b} isn't a branch of {name}")));
                }
                format!("origin/{b}")
            }
            None if git(Some(&dir), &["rev-parse", "--verify", "--quiet", "refs/remotes/origin/HEAD"]).await.is_ok() => "origin/HEAD".into(),
            None if git(Some(&dir), &["rev-parse", "--verify", "--quiet", "HEAD"]).await.is_ok() => "HEAD".into(),
            // A bundle without HEAD leaves no default: its one branch, if it has only one.
            None => {
                let heads = git(Some(&dir), &["for-each-ref", "--format=%(refname:strip=3)", "refs/remotes/origin"]).await?;
                let mut heads = heads.lines().filter(|b| *b != "HEAD");
                match (heads.next(), heads.next()) {
                    (Some(b), None) => format!("origin/{b}"),
                    _ => return Err(WorktreeError::UnknownRef(format!("{name} has no default branch: name one as its ref"))),
                }
            }
        };
        tokio::fs::create_dir_all(&tasks).await?;
        let wt_s = wt.to_string_lossy().into_owned();
        // An earlier task's, under the same ID: it goes, branch and all.
        if wt.exists() {
            let _ = git(Some(&dir), &["worktree", "remove", "--force", "--", &wt_s]).await;
            if wt.exists() {
                tokio::fs::remove_dir_all(&wt).await?;
            }
        }
        let _ = git(Some(&dir), &["worktree", "prune"]).await;
        if git(Some(&dir), &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).await.is_ok() {
            git(Some(&dir), &["branch", "--quiet", "-D", &branch]).await?;
        }
        git(Some(&dir), &["worktree", "add", "--quiet", "--no-track", "-b", &branch, "--", &wt_s, &start]).await?;
        tokio::fs::write(&owner, uid).await?;
        Ok(wt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs() {
        for good in ["main", "feat/x-1", "release/1.2_x"] {
            assert!(valid_ref(good), "{good}");
        }
        for bad in ["", "-x", "--orphan", "a..b", "../main", "a//b", "/a", "a/", ".a", "a/.b", "a.lock", "a b", "a:b", "a~1", "@{u}", "ü"] {
            assert!(!valid_ref(bad), "{bad}");
        }
    }

    #[test]
    fn names() {
        assert!(valid_name("rex-rs"));
        assert!(valid_name("yard_2.0"));
        assert!(!valid_name(".git"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name(""));
        assert!(!valid_name("-x"));
        assert!(!valid_name("--upload-pack=x"));
        assert!(!valid_name("a..b"));
        assert!(!valid_name("../x"));
    }

    /// A bundle without HEAD: a task with no ref starts from its one branch, and with two there's
    /// no default to start from (unknown_ref, never a retry).
    #[tokio::test]
    async fn a_bundle_without_head_has_its_one_branch_as_the_default() {
        let tmp = std::env::temp_dir().join(format!("deckhand-nohead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (src, home) = (tmp.join("src"), tmp.join("home"));
        std::fs::create_dir_all(&src).unwrap();
        let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let g = |dir: &Path, args: &[&str]| {
            let dir = dir.to_path_buf();
            let args: Vec<String> = id.iter().chain(args).map(|s| s.to_string()).collect();
            async move { git(Some(&dir), &args.iter().map(String::as_str).collect::<Vec<_>>()).await.unwrap() }
        };
        g(&src, &["init", "--quiet", "-b", "main"]).await;
        std::fs::write(src.join("a.txt"), "one\n").unwrap();
        g(&src, &["add", "."]).await;
        g(&src, &["commit", "--quiet", "-m", "first"]).await;
        let r = Repos { work: home.join("work"), bundles: home.join(".yard/bundles") };
        std::fs::create_dir_all(&r.bundles).unwrap();

        let one = tmp.join("one.bundle");
        g(&src, &["bundle", "create", "--quiet", &one.to_string_lossy(), "main"]).await;
        r.receive("one", &one).await.unwrap();
        let wt = r.worktree("one", "t1", "u1", None).await.unwrap();
        assert!(wt.join("a.txt").exists(), "made from main");

        g(&src, &["branch", "other"]).await;
        let two = tmp.join("two.bundle");
        g(&src, &["bundle", "create", "--quiet", &two.to_string_lossy(), "main", "other"]).await;
        r.receive("two", &two).await.unwrap();
        assert!(matches!(r.worktree("two", "t2", "u2", None).await, Err(WorktreeError::UnknownRef(_))));
        assert!(r.worktree("two", "t2", "u2", Some("other")).await.is_ok(), "named, it's found");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The round trip on real git: bundle in, clone, a task's worktree and commit, bundle out,
    /// and the bundle applies to the original repository.
    #[tokio::test]
    async fn bundle_round_trip() {
        let tmp = std::env::temp_dir().join(format!("deckhand-repos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let (src, home) = (tmp.join("src"), tmp.join("home"));
        std::fs::create_dir_all(&src).unwrap();
        let id = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let g = |dir: &Path, args: &[&str]| {
            let dir = dir.to_path_buf();
            let args: Vec<String> = id.iter().chain(args).map(|s| s.to_string()).collect();
            async move { git(Some(&dir), &args.iter().map(String::as_str).collect::<Vec<_>>()).await.unwrap() }
        };
        g(&src, &["init", "--quiet", "-b", "main"]).await;
        std::fs::write(src.join("a.txt"), "one\n").unwrap();
        g(&src, &["add", "."]).await;
        g(&src, &["commit", "--quiet", "-m", "first"]).await;
        let incoming = tmp.join("in.bundle");
        g(&src, &["bundle", "create", "--quiet", &incoming.to_string_lossy(), "HEAD", "--branches"]).await;

        let r = Repos { work: home.join("work"), bundles: home.join(".yard/bundles") };
        std::fs::create_dir_all(&r.bundles).unwrap();
        let v = r.receive("demo", &incoming).await.unwrap();
        assert_eq!(v["cloned"], json!(true));
        assert_eq!(r.export("demo", None, &tmp.join("none.bundle")).await.unwrap(), None);

        assert!(matches!(r.worktree("demo", "t1", "u1", Some("no-such")).await, Err(WorktreeError::UnknownRef(_))));
        assert!(matches!(r.worktree("demo", "t1", "u1", Some("--orphan")).await, Err(WorktreeError::Other(_))));
        let wt = r.worktree("demo", "t1", "u1", Some("main")).await.unwrap();
        assert_eq!(wt, home.join("work/.tasks/t1"));
        assert_eq!(g(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]).await, "yard/t1");
        std::fs::write(wt.join("b.txt"), "two\n").unwrap();
        g(&wt, &["add", "."]).await;
        g(&wt, &["commit", "--quiet", "-m", "from the sandbox"]).await;
        // The same task again: the same worktree, its commit kept.
        assert_eq!(r.worktree("demo", "t1", "u1", None).await.unwrap(), wt);
        assert!(wt.join("b.txt").exists());

        let out = tmp.join("out.bundle");
        let refs = r.export("demo", None, &out).await.unwrap().unwrap();
        assert_eq!(refs, vec!["refs/heads/yard/t1".to_string()]);
        g(&src, &["fetch", "--quiet", &out.to_string_lossy(), "refs/heads/yard/*:refs/remotes/sandbox/*"]).await;
        assert_eq!(g(&src, &["log", "-1", "--format=%s", "sandbox/t1"]).await, "from the sandbox");

        let cj: Value = serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(cj["projects"][r.dir("demo").to_string_lossy().as_ref()]["hasTrustDialogAccepted"], json!(true));
        assert_eq!(cj["projects"][wt.to_string_lossy().as_ref()]["hasTrustDialogAccepted"], json!(true));

        let listed = r.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["branches"].as_array().unwrap().iter().find(|b| b["branch"] == "yard/t1").unwrap()["ahead"], json!(1));

        // The ID used again, by another task: a fresh worktree and branch, the old commit gone.
        let fresh = r.worktree("demo", "t1", "u2", None).await.unwrap();
        assert_eq!(fresh, wt);
        assert!(!fresh.join("b.txt").exists());
        assert_eq!(r.export("demo", Some("yard/t1"), &tmp.join("none2.bundle")).await.unwrap(), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
