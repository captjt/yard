//! Repositories in and out of the sandbox as git bundles, with no credentials in the pod.
//!
//! In:  PUT the bundle; the first one clones ~/work/<name>, later ones fetch into origin/*.
//!      The bundle stays at ~/.yard/bundles/<name>.bundle, which is the clone's `origin`.
//! Out: GET a bundle of the sandbox's own commits: the branches' commits that aren't on
//!      origin/*, so it applies to any copy of the repository the bundle came from.
//! Tasks: a task with `repo` gets its own worktree, ~/work/tasks/<id>, on branch yard/<id>.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tokio::process::Command;

/// A repository's name, as the API takes it (`yard_types::RepoName`): a directory under ~/work and
/// an argument to git, so nothing that climbs out or reads as an option.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.starts_with(['.', '-']) && !name.contains("..") && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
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
        let heads = git(None, &["bundle", "list-heads", &incoming.to_string_lossy()]).await?;
        anyhow::ensure!(!heads.is_empty(), "the bundle has no refs");
        tokio::fs::rename(incoming, &bundle).await?;
        let cloned = !dir.join(".git").exists();
        if cloned {
            git(None, &["clone", "--quiet", &bundle.to_string_lossy(), &dir.to_string_lossy()]).await?;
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

    /// The task's worktree on branch yard/<id>, made from origin's `base` (default: origin's HEAD).
    pub async fn worktree(&self, name: &str, id: &str, base: Option<&str>) -> anyhow::Result<(PathBuf, String)> {
        let dir = self.dir(name);
        anyhow::ensure!(dir.join(".git").exists(), "no repository {name}; PUT /v1/repos/{name} first");
        let wt = self.work.join("tasks").join(id);
        let branch = format!("yard/{id}");
        trust(&self.claude_json(), &[&dir, &wt])?;
        if wt.join(".git").exists() {
            return Ok((wt, branch));
        }
        tokio::fs::create_dir_all(self.work.join("tasks")).await?;
        let wt_s = wt.to_string_lossy().into_owned();
        if git(Some(&dir), &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).await.is_ok() {
            git(Some(&dir), &["worktree", "add", "--quiet", &wt_s, &branch]).await?;
        } else {
            let start = match base {
                Some(b) => format!("origin/{b}"),
                None if git(Some(&dir), &["rev-parse", "--verify", "--quiet", "refs/remotes/origin/HEAD"]).await.is_ok() => "origin/HEAD".into(),
                None => "HEAD".into(),
            };
            git(Some(&dir), &["worktree", "add", "--quiet", "--no-track", "-b", &branch, &wt_s, &start]).await?;
        }
        Ok((wt, branch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let (wt, branch) = r.worktree("demo", "t1", None).await.unwrap();
        assert_eq!(branch, "yard/t1");
        std::fs::write(wt.join("b.txt"), "two\n").unwrap();
        g(&wt, &["add", "."]).await;
        g(&wt, &["commit", "--quiet", "-m", "from the sandbox"]).await;
        let again = r.worktree("demo", "t1", None).await.unwrap();
        assert_eq!(again.0, wt);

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
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
