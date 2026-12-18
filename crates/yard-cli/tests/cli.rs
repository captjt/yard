//! The real `yard` binary against `yard_fake::Fake`, in-process on a free port: each command,
//! its error paths, and the token rules. Every output any test captures is checked for the
//! token's secret part.

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use yard_fake::{AgentStep, Config, Fake, TokenConfig};
use yard_types::{Scope, TaskId};

/// The secret part of the token-shaped tokens below. No output may ever hold it.
const SECRET: &str = "q7xk2mzp4rtv9wbn3hcj6dfs5gly8eua";
fn token(id: &str) -> String {
    format!("yard_{id}_{SECRET}_c4k7")
}

struct H {
    fake: Fake,
    dir: PathBuf,
    token_file: PathBuf,
}

/// A fake with token-shaped tokens beside the example's: `full` (every scope) and `read`.
async fn setup() -> H {
    setup_with(|_| {}).await
}

/// As `setup`, with the fake's config changed first.
async fn setup_with(change: impl FnOnce(&mut Config)) -> H {
    let mut config = Config::example();
    change(&mut config);
    let all = vec![Scope::Read, Scope::Manage, Scope::Attach];
    config.tokens.push(TokenConfig { token: token("full0001"), tenant: "yard".into(), scopes: all });
    config.tokens.push(TokenConfig { token: token("read0001"), tenant: "yard".into(), scopes: vec![Scope::Read] });
    let fake = Fake::start(config).await.expect("the fake starts");
    let dir = std::env::temp_dir().join(format!("yard-cli-test-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let token_file = write_token(&dir, "full", &token("full0001"));
    H { fake, dir, token_file }
}

fn write_token(dir: &Path, name: &str, token: &str) -> PathBuf {
    let p = dir.join(format!("{name}.token"));
    std::fs::write(&p, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    p
}

impl Drop for H {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug)]
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn ok(self) -> Self {
        assert_eq!(self.code, 0, "exit {}\nstdout: {}\nstderr: {}", self.code, self.stdout, self.stderr);
        self
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {}", self.stdout))
    }
}

/// Fails the test if an output holds the token's secret.
fn no_secret(r: &Run) {
    assert!(!r.stdout.contains(SECRET) && !r.stderr.contains(SECRET), "the token's secret was printed:\n{r:?}");
}

impl H {
    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_yard"));
        c.args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.dir.join("home"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("YARD_API", self.fake.api_url())
            .env("YARD_TOKEN_FILE", &self.token_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        c
    }

    async fn yard(&self, args: &[&str]) -> Run {
        self.yard_with(self.command(args), None).await
    }

    async fn yard_in(&self, args: &[&str], stdin: &str) -> Run {
        self.yard_with(self.command(args), Some(stdin)).await
    }

    async fn yard_with(&self, mut c: tokio::process::Command, stdin: Option<&str>) -> Run {
        if stdin.is_some() {
            c.stdin(Stdio::piped());
        }
        let mut child = c.spawn().expect("yard runs");
        if let Some(s) = stdin {
            let mut i = child.stdin.take().unwrap();
            i.write_all(s.as_bytes()).await.unwrap();
        }
        finish(child).await
    }

    fn agent(&self, id: &str, step: AgentStep) -> Result<(), String> {
        let id: TaskId = id.parse().unwrap();
        self.fake.control().agent("yard", &id, step).map(|_| ()).map_err(|e| format!("{e:?}"))
    }

    /// Does `step` once the task can take it (it's delivered), trying for a while.
    async fn agent_when_ready(&self, id: &str, step: AgentStep) {
        let t0 = Instant::now();
        loop {
            match self.agent(id, step) {
                Ok(()) => return,
                Err(e) if t0.elapsed() > Duration::from_secs(20) => panic!("the agent couldn't {step:?}: {e}"),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }
}

/// Waits for it to end, reading what's left of its output (a test may have read some already).
async fn finish(mut child: tokio::process::Child) -> Run {
    let out = child.stdout.take();
    let err = child.stderr.take();
    let (mut o, mut e) = (String::new(), String::new());
    let read = async |s: Option<&mut (dyn tokio::io::AsyncRead + Unpin + Send)>, into: &mut String| match s {
        Some(s) => s.read_to_string(into).await.map(|_| ()),
        None => Ok(()),
    };
    let (mut out, mut err) = (out, err);
    let (a, b, status) = tokio::join!(
        read(out.as_mut().map(|s| s as &mut (dyn tokio::io::AsyncRead + Unpin + Send)), &mut o),
        read(err.as_mut().map(|s| s as &mut (dyn tokio::io::AsyncRead + Unpin + Send)), &mut e),
        child.wait()
    );
    a.unwrap();
    b.unwrap();
    let r = Run { code: status.unwrap().code().unwrap_or(-1), stdout: o, stderr: e };
    no_secret(&r);
    r
}

/// A child's standard error, read until it holds `want`.
async fn wait_for_line(err: &mut tokio::process::ChildStderr, seen: &mut String, want: &str) {
    let t0 = Instant::now();
    let mut buf = [0u8; 4096];
    while !seen.contains(want) {
        assert!(t0.elapsed() < Duration::from_secs(20), "never saw {want:?} in:\n{seen}");
        let n = tokio::time::timeout(Duration::from_secs(20), err.read(&mut buf)).await.expect("output in time").unwrap();
        assert!(n > 0, "yard ended before {want:?}:\n{seen}");
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
}

// ---- Connecting and the token rules ----

#[tokio::test(flavor = "multi_thread")]
async fn there_is_no_token_option() {
    let h = setup().await;
    let t = token("full0001");
    for args in [vec!["--token", t.as_str(), "ls"], vec![&format!("--token={t}"), "ls"], vec!["ls", "--token", t.as_str()]] {
        let r = h.yard(&args.iter().map(|s| &**s).collect::<Vec<_>>()).await;
        assert_eq!(r.code, 2, "{r:?}");
        assert!(r.stderr.contains("there's no --token"), "{r:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_file_others_can_read_is_refused() {
    let h = setup().await;
    std::fs::set_permissions(&h.token_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let r = h.yard(&["ls"]).await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("can be read by others (mode 644)") && r.stderr.contains("chmod 600"), "{r:?}");
    std::fs::set_permissions(&h.token_file, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(h.yard(&["ls"]).await.code, 1);
    std::fs::set_permissions(&h.token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    h.yard(&["ls"]).await.ok();
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_http_goes_only_to_this_machine() {
    let h = setup().await;
    // 192.0.2.0/24 is for documentation: nothing answers there, and yard mustn't try.
    let t0 = Instant::now();
    let r = h.yard(&["--api", "http://192.0.2.10:7300", "ls"]).await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("refusing to send a token over plain HTTP to 192.0.2.10"), "{r:?}");
    assert!(t0.elapsed() < Duration::from_secs(5), "it tried to connect");
    let r = h.yard(&["--api", "http://user:pw@127.0.0.1:1", "ls"]).await;
    assert!(r.stderr.contains("never in an address"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_token_comes_from_the_environment_too() {
    let h = setup().await;
    let mut c = h.command(&["templates"]);
    c.env_remove("YARD_TOKEN_FILE").env("YARD_TOKEN", token("read0001"));
    h.yard_with(c, None).await.ok();
    let mut c = h.command(&["templates"]);
    c.env_remove("YARD_TOKEN_FILE");
    let r = h.yard_with(c, None).await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("no token"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn contexts_keep_the_token_in_a_file_of_its_own() {
    let h = setup().await;
    let r = h.yard(&["context", "ls"]).await.ok();
    assert!(r.stdout.is_empty() && r.stderr.contains("no contexts yet. Add one: yard context add"), "{r:?}");
    let api = h.fake.api_url();
    let r = h.yard_in(&["context", "add", "local", "--api", &api], &format!("{}\n", token("full0001"))).await.ok();
    assert!(r.stderr.contains("mode 0600"), "{r:?}");
    let file = h.dir.join("config/yard/tokens/local");
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(h.dir.join("config/yard")).unwrap().permissions().mode() & 0o777, 0o700);
    let config = std::fs::read_to_string(h.dir.join("config/yard/config.toml")).unwrap();
    assert!(!config.contains(SECRET) && config.contains("current = \"local\""), "{config}");

    // With nothing in the environment, the current context answers.
    let bare = |args: &[&str]| {
        let mut c = h.command(args);
        c.env_remove("YARD_API").env_remove("YARD_TOKEN_FILE");
        c
    };
    h.yard_with(bare(&["templates"]), None).await.ok();
    let r = h.yard_with(bare(&["context", "ls"]), None).await.ok();
    assert!(r.stdout.contains("*  local") && r.stdout.contains(&api), "{r:?}");

    // A context's token goes only to its own address.
    let r = h.yard_with(bare(&["--api", "http://127.0.0.1:9", "templates"]), None).await;
    assert!(r.stderr.contains("give --token-file"), "{r:?}");

    // One from a token file, which is checked as any is.
    let loose = write_token(&h.dir, "loose", &token("full0001"));
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o604)).unwrap();
    let r = h.yard(&["context", "add", "other", "--api", &api, "--token-file", &loose.to_string_lossy()]).await;
    assert!(r.stderr.contains("chmod 600"), "{r:?}");

    h.yard(&["context", "rm", "local"]).await.ok();
    assert!(!file.exists());
    let r = h.yard_with(bare(&["templates"]), None).await;
    assert!(r.stderr.contains("no API address"), "{r:?}");
}

// ---- Errors ----

#[tokio::test(flavor = "multi_thread")]
async fn the_apis_errors_are_shown_with_their_codes() {
    let h = setup().await;
    let bad = write_token(&h.dir, "bad", &token("nobody01"));
    let r = h.yard(&["--token-file", &bad.to_string_lossy(), "ls"]).await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.starts_with("yard: ") && r.stderr.contains("(unauthenticated)"), "{r:?}");
    assert!(r.stderr.contains(&format!("The token sent came from --token-file {}", bad.display())), "{r:?}");

    let read = write_token(&h.dir, "read", &token("read0001"));
    let r = h.yard(&["--token-file", &read.to_string_lossy(), "up", "sb1", "--template", "basic"]).await;
    assert!(r.stderr.contains("(forbidden)"), "{r:?}");

    let r = h.yard(&["get", "nope"]).await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("(not_found)"), "{r:?}");

    let r = h.yard(&["up", "sb1", "--template", "elsewhere"]).await;
    assert!(r.stderr.contains("(template_not_allowed)"), "{r:?}");

    // The API unreachable.
    let r = h.yard(&["--api", "http://127.0.0.1:9", "ls"]).await;
    assert!(r.stderr.contains("can't reach the API at http://127.0.0.1:9"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn verbose_shows_requests_and_never_the_token() {
    let h = setup().await;
    let r = h.yard(&["-v", "up", "sb1", "--template", "basic"]).await.ok();
    assert!(r.stderr.contains("> PUT ") && r.stderr.contains("< 201"), "{r:?}");
    assert!(!r.stderr.to_lowercase().contains("authorization") && !r.stderr.contains("Bearer"), "{r:?}");
    let r = h.yard(&["-v", "get", "nope"]).await;
    assert!(r.stderr.contains("< 404"), "{r:?}");
}

// ---- Templates and sandboxes ----

#[tokio::test(flavor = "multi_thread")]
async fn templates_lists_the_tenants_own() {
    let h = setup().await;
    let r = h.yard(&["templates"]).await.ok();
    assert!(r.stdout.starts_with("NAME"), "{r:?}");
    assert!(r.stdout.contains("basic") && r.stdout.contains("no-tasks") && !r.stdout.contains("elsewhere"), "{r:?}");
    let j = h.yard(&["templates", "-o", "json"]).await.ok().json();
    assert!(j["templates"].as_array().unwrap().len() >= 7);

    // Several to choose from: up shows the same table, on standard error, and asks for one.
    let r = h.yard(&["up", "sb1"]).await;
    assert_eq!(r.code, 2, "{r:?}");
    let table = h.yard(&["templates"]).await.ok().stdout;
    assert!(r.stdout.is_empty() && r.stderr.starts_with(&table), "{r:?}");
    assert!(r.stderr.ends_with("yard: there are 7 templates to choose from: choose one of those above with --template NAME\n"), "{r:?}");
    // run lists only those that take tasks.
    let r = h.yard(&["run", "p"]).await;
    assert!(r.code == 2 && r.stderr.contains("basic") && !r.stderr.contains("no-tasks") && r.stderr.contains("templates that take tasks"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn up_waits_until_ready_and_a_different_spec_says_what_differs() {
    let h = setup().await;
    let r = h.yard(&["up", "sb1", "--template", "basic", "--label", "team=a", "--idle", "30m", "--env", "MODE=x"]).await.ok();
    assert!(r.stderr.contains("sb1: made from basic") && r.stderr.contains("starting") && r.stderr.contains("ready in"), "{r:?}");
    assert!(r.stdout.contains("sb1") && r.stdout.contains("ready"), "{r:?}");

    // The same again: taken as it is.
    let r = h.yard(&["up", "sb1", "--template", "basic", "--label", "team=a", "--idle", "30m", "--env", "MODE=x"]).await.ok();
    assert!(r.stderr.contains("already there"), "{r:?}");

    let r = h.yard(&["up", "sb1", "--template", "basic", "--label", "team=b", "--idle", "1h"]).await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("(spec_mismatch)"), "{r:?}");
    assert!(r.stderr.contains("its labels are team=a, not team=b"), "{r:?}");
    assert!(r.stderr.contains("its env differs in MODE"), "{r:?}");

    // How Rex and Yard run in a sandbox isn't a client's to set: refused, saying whose it is,
    // with nothing made.
    for (k, whose) in [("REX_MAX_SESSIONS", "the template's"), ("rex_config", "the template's"), ("YARD_X", "Yard's")] {
        let r = h.yard(&["up", "sb9", "--template", "basic", "--env", &format!("{k}=1")]).await;
        assert!(r.code == 2 && r.stderr.contains(&format!("env {k} is {whose} to set")), "{r:?}");
    }
    assert_eq!(h.yard(&["get", "sb9"]).await.code, 1);
    assert!(r.stderr.contains("it pauses after 30m idle, not 1h"), "{r:?}");

    // --no-wait answers at once; -o json is the API's answer.
    let j = h.yard(&["up", "sb2", "--template", "stuck", "--no-wait", "-o", "json"]).await.ok().json();
    assert_eq!(j["phase"], "starting");
}

#[tokio::test(flavor = "multi_thread")]
async fn up_shows_the_queue_and_gives_up_when_told() {
    let h = setup().await;
    h.yard(&["up", "first", "--template", "small"]).await.ok();
    let r = h.yard(&["up", "second", "--template", "small", "--timeout", "2s"]).await;
    assert_eq!(r.code, 5, "{r:?}");
    assert!(r.stderr.contains("second: queued (position 1 in line for small)"), "{r:?}");
    assert!(r.stderr.contains("gave up waiting"), "{r:?}");

    // A failed start ends up with 3.
    let r = h.yard(&["up", "third", "--template", "broken"]).await;
    assert_eq!(r.code, 3, "{r:?}");
    assert!(r.stderr.contains("third failed: start_failed"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ls_get_pause_resume_rm() {
    let h = setup().await;
    h.yard(&["up", "sb1", "--template", "basic", "--label", "team=a"]).await.ok();
    h.yard(&["up", "sb2", "--template", "basic"]).await.ok();
    let r = h.yard(&["ls"]).await.ok();
    assert!(r.stdout.contains("sb1") && r.stdout.contains("sb2"), "{r:?}");
    let r = h.yard(&["ls", "--label", "team=a"]).await.ok();
    assert!(r.stdout.contains("sb1") && !r.stdout.contains("sb2"), "{r:?}");
    let j = h.yard(&["ls", "-o", "json"]).await.ok().json();
    assert!(j["cursor"].is_string());

    let r = h.yard(&["get", "sb1"]).await.ok();
    assert!(r.stdout.contains("team=a") && r.stdout.contains("generation"), "{r:?}");

    assert!(h.yard(&["pause", "sb1"]).await.ok().stdout.contains("paused"));
    let r = h.yard(&["resume", "sb1", "--wait", "--timeout", "30s"]).await.ok();
    assert!(r.stderr.contains("ready") && r.stdout.contains("ready"), "{r:?}");
    // --timeout is for --wait; with it, resume gives up as up does.
    assert_eq!(h.yard(&["resume", "sb1", "--timeout", "30s"]).await.code, 2);
    h.yard(&["up", "stuck1", "--template", "stuck", "--no-wait"]).await.ok();
    h.yard(&["pause", "stuck1"]).await.ok();
    let r = h.yard(&["resume", "stuck1", "--wait", "--timeout", "2s"]).await;
    assert!(r.code == 5 && r.stderr.contains("gave up waiting: stuck1 is still starting"), "{r:?}");

    // rm needs the choice.
    let r = h.yard(&["rm", "sb1"]).await;
    assert_eq!(r.code, 2, "{r:?}");
    assert!(r.stderr.contains("--keep") && r.stderr.contains("--delete"), "{r:?}");
    let r = h.yard(&["rm", "sb1", "--keep", "--delete"]).await;
    assert_eq!(r.code, 2, "{r:?}");
    let r = h.yard(&["rm", "sb1", "--keep"]).await.ok();
    assert!(r.stdout.contains("released") && r.stderr.contains("yard resume sb1"), "{r:?}");
    assert_eq!(h.yard(&["get", "sb1", "-o", "json"]).await.ok().json()["volume"], "kept");
    let r = h.yard(&["rm", "sb2", "--delete"]).await.ok();
    assert!(r.stdout.contains("deleted"), "{r:?}");

    // up brings back a released one.
    let r = h.yard(&["up", "sb1", "--template", "basic", "--label", "team=a"]).await.ok();
    assert!(r.stderr.contains("resuming"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn files_replace_one_slot() {
    let h = setup().await;
    let seed = h.dir.join("seed");
    std::fs::write(&seed, b"seed bytes").unwrap();
    let r = h.yard(&["up", "sb1", "--template", "files"]).await;
    assert!(r.stderr.contains("seed is required"), "{r:?}");
    h.yard(&["up", "sb1", "--template", "files", "--file", &format!("seed={}", seed.display())]).await.ok();
    let r = h.yard_in(&["file", "sb1", "token", "-"], "a model token").await.ok();
    assert!(r.stdout.contains("token replaced"), "{r:?}");
    let j = h.yard(&["get", "sb1", "-o", "json"]).await.ok().json();
    let keys: Vec<&str> = j["files"].as_array().unwrap().iter().map(|f| f["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["seed", "token"]);
    let r = h.yard(&["file", "sb1", "nope", &seed.to_string_lossy()]).await;
    assert!(r.stderr.contains("(invalid_request)"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn annotate_reads_again_after_a_412() {
    let h = setup().await;
    h.yard(&["up", "sb1", "--template", "basic"]).await.ok();
    h.yard(&["annotate", "sb1", "a=1", "b=2"]).await.ok();
    let r = h.yard(&["annotate", "sb1", "b-", "c=3"]).await.ok();
    assert!(r.stdout.contains("annotated"), "{r:?}");
    let j = h.yard(&["get", "sb1", "-o", "json"]).await.ok().json();
    assert_eq!(j["annotations"], serde_json::json!({"a": "1", "c": "3"}));

    // Every request held a second: yard reads the revision, someone else changes the sandbox,
    // yard's PATCH gets 412 and goes again with the revision the 412 carried.
    h.fake.control().set_api_delay(Duration::from_millis(1000));
    let child = h.command(&["annotate", "sb1", "d=4"]).spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let other = h.command(&["annotate", "sb1", "e=5"]).spawn().unwrap();
    let (r, o) = tokio::join!(finish(child), finish(other));
    h.fake.control().set_api_delay(Duration::ZERO);
    let (r, o) = (r.ok(), o.ok());
    // The one whose PATCH came second read again and went on.
    assert!(r.stderr.contains("changed meanwhile; trying again") || o.stderr.contains("changed meanwhile; trying again"), "{r:?} {o:?}");
    let j = h.yard(&["get", "sb1", "-o", "json"]).await.ok().json();
    assert_eq!(j["annotations"]["d"], "4");
    assert_eq!(j["annotations"]["e"], "5");
}

// ---- Events ----

#[tokio::test(flavor = "multi_thread")]
async fn events_poll_and_an_expired_cursor_starts_from_now() {
    let h = setup().await;
    let first = h.yard(&["events", "--wait", "0", "-o", "json"]).await.ok().json();
    let cursor = first["cursor"].as_str().unwrap().to_string();
    h.yard(&["up", "sb1", "--template", "basic", "--label", "team=a"]).await.ok();
    let r = h.yard(&["events", "--cursor", &cursor, "--wait", "0"]).await.ok();
    assert!(r.stdout.contains("sandbox sb1") && r.stdout.contains("ready"), "{r:?}");
    assert!(r.stderr.contains("next: yard events --cursor"), "{r:?}");
    let r = h.yard(&["events", "--cursor", &cursor, "--wait", "0", "--label", "team=b"]).await.ok();
    assert!(!r.stdout.contains("sb1"), "{r:?}");

    h.fake.control().restart();
    let r = h.yard(&["events", "--cursor", &cursor, "--wait", "0"]).await.ok();
    assert!(r.stderr.contains("past what Yard keeps") && r.stderr.contains("starting from now"), "{r:?}");

    // --follow keeps watching until Ctrl-C.
    let mut child = h.command(&["events", "--follow", "--wait", "1"]).spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    h.yard(&["pause", "sb1"]).await.ok();
    let mut out = child.stdout.take().unwrap();
    let mut seen = String::new();
    let mut buf = [0u8; 4096];
    while !seen.contains("paused") {
        let n = tokio::time::timeout(Duration::from_secs(10), out.read(&mut buf)).await.expect("an event").unwrap();
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    interrupt(&child);
    let status = child.wait().await.unwrap();
    assert_eq!(status.code(), Some(130));
}

fn interrupt(child: &tokio::process::Child) {
    let pid = child.id().expect("running").to_string();
    assert!(std::process::Command::new("kill").args(["-INT", &pid]).status().unwrap().success());
}

// ---- Tasks ----

#[tokio::test(flavor = "multi_thread")]
async fn run_queues_starts_and_finishes() {
    let h = setup().await;
    h.yard(&["up", "blocker", "--template", "small"]).await.ok();
    let mut child = h.command(&["run", "Write the tests", "--template", "small", "--id", "t1", "--label", "kind=test"]).spawn().unwrap();
    let mut err = child.stderr.take().unwrap();
    let mut seen = String::new();
    wait_for_line(&mut err, &mut seen, "t1: queued (sandbox t1 is position 1 in line)").await;
    h.yard(&["rm", "blocker", "--delete"]).await.ok();
    wait_for_line(&mut err, &mut seen, "t1: delivered to claude in t1").await;
    h.agent_when_ready("t1", AgentStep::Working).await;
    wait_for_line(&mut err, &mut seen, "t1: working").await;
    h.agent_when_ready("t1", AgentStep::Idle).await;
    let mut rest = String::new();
    err.read_to_string(&mut rest).await.unwrap();
    seen.push_str(&rest);
    let r = Run {
        code: child.wait().await.unwrap().code().unwrap(),
        stdout: {
            let mut s = String::new();
            child.stdout.take().unwrap().read_to_string(&mut s).await.unwrap();
            s
        },
        stderr: seen,
    };
    no_secret(&r);
    assert_eq!(r.code, 0, "{r:?}");
    for want in ["t1: made, for claude in t1", "t1: queued", "t1: starting", "t1: delivered", "t1: working", "t1: done in"] {
        assert_eq!(r.stderr.matches(want).count(), 1, "{want:?} once in:\n{}", r.stderr);
    }
    assert!(r.stdout.contains("t1") && r.stdout.contains("done"), "{r:?}");
    // The sandbox the run made for it stays, and the run says for how long.
    assert!(
        r.stderr.ends_with(
            "sandbox t1 stays: it pauses after 15m idle, gives up its place 1d later, and is deleted with its volume 7d after that. Remove it now: yard rm t1 --delete\n"
        ),
        "{r:?}"
    );

    // The same --id again: t1 is a finished task, shown as `yard task t1` shows it, with its
    // outcome as the exit status. Nothing is made.
    let r = h.yard(&["run", "Write the tests", "--template", "small", "--id", "t1", "--label", "kind=test"]).await.ok();
    assert!(r.stdout.contains("phase") && r.stdout.contains("Write the tests") && r.stdout.contains("finished"), "{r:?}");
    assert!(r.stderr.contains("t1 is a finished task (done ") && r.stderr.contains("ago): a new run needs another --id. Nothing was made or pushed"), "{r:?}");
    assert!(!r.stderr.contains("made, for") && !r.stderr.contains("made from"), "{r:?}");
    let r = h.yard(&["run", "Something else", "--template", "small", "--id", "t1"]).await;
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.stderr.contains("with a different prompt, labels: give another --id (spec_mismatch)"), "{r:?}");

    let r = h.yard(&["tasks", "--label", "kind=test"]).await.ok();
    assert!(r.stdout.contains("t1"), "{r:?}");
    let r = h.yard(&["task", "t1"]).await.ok();
    assert!(r.stdout.contains("Write the tests") && r.stdout.contains("done"), "{r:?}");
}

async fn follow_to_the_end(h: &H, args: &[&str], id: &str, then: impl AsyncFnOnce()) -> Run {
    let mut child = h.command(args).spawn().unwrap();
    let mut err = child.stderr.take().unwrap();
    let mut seen = String::new();
    wait_for_line(&mut err, &mut seen, &format!("{id}: delivered")).await;
    h.agent_when_ready(id, AgentStep::Working).await;
    wait_for_line(&mut err, &mut seen, &format!("{id}: working")).await;
    then().await;
    let mut rest = String::new();
    err.read_to_string(&mut rest).await.unwrap();
    seen.push_str(&rest);
    let mut o = String::new();
    child.stdout.take().unwrap().read_to_string(&mut o).await.unwrap();
    let r = Run { code: child.wait().await.unwrap().code().unwrap(), stdout: o, stderr: seen };
    no_secret(&r);
    r
}

#[tokio::test(flavor = "multi_thread")]
async fn run_exits_3_when_the_task_fails_and_4_when_canceled() {
    let h = setup().await;
    let r = follow_to_the_end(&h, &["run", "p", "--template", "basic", "--id", "t-fail"], "t-fail", async || {
        h.agent("t-fail", AgentStep::Error).unwrap();
    })
    .await;
    assert_eq!(r.code, 3, "{r:?}");
    assert!(r.stderr.contains("t-fail: failed: agent_failed"), "{r:?}");

    let r = follow_to_the_end(&h, &["run", "p", "--template", "basic", "--id", "t-cancel"], "t-cancel", async || {
        h.yard(&["cancel", "t-cancel"]).await.ok();
    })
    .await;
    assert_eq!(r.code, 4, "{r:?}");
    assert!(r.stderr.contains("t-cancel: canceled"), "{r:?}");

    // Run again with their IDs: the outcome is the exit status, and nothing is made.
    for (id, code, phase) in [("t-fail", 3, "failed"), ("t-cancel", 4, "canceled")] {
        let r = h.yard(&["run", "p", "--template", "basic", "--id", id]).await;
        assert_eq!(r.code, code, "{r:?}");
        assert!(r.stderr.contains(&format!("{id} is a finished task ({phase} ")), "{r:?}");
        assert!(!r.stderr.contains("made from") && !r.stderr.contains("made, for"), "{r:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_leaves_the_task_running() {
    let h = setup().await;
    let mut child = h.command(&["run", "p", "--template", "basic", "--id", "t-int"]).spawn().unwrap();
    let mut err = child.stderr.take().unwrap();
    let mut seen = String::new();
    wait_for_line(&mut err, &mut seen, "t-int: delivered").await;
    h.agent_when_ready("t-int", AgentStep::Working).await;
    wait_for_line(&mut err, &mut seen, "t-int: working").await;
    interrupt(&child);
    let mut rest = String::new();
    err.read_to_string(&mut rest).await.unwrap();
    seen.push_str(&rest);
    assert_eq!(child.wait().await.unwrap().code(), Some(130), "{seen}");
    assert!(seen.contains("yard task t-int --follow") && seen.contains("yard cancel t-int"), "{seen}");
    let j = h.yard(&["task", "t-int", "-o", "json"]).await.ok().json();
    assert_eq!(j["phase"], "working");

    // Followed again, to its end.
    let child = h.command(&["task", "t-int", "--follow"]).spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.agent("t-int", AgentStep::Idle).unwrap();
    let r = finish(child).await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.stderr.contains("t-int: done"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_gives_up_waiting_when_told() {
    let h = setup().await;
    let r = h.yard(&["run", "p", "--template", "stuck", "--id", "t-stuck", "--timeout", "2s"]).await;
    assert_eq!(r.code, 5, "{r:?}");
    assert!(r.stderr.contains("gave up waiting") && r.stderr.contains("yard task t-stuck --follow"), "{r:?}");
    let r = h.yard(&["run", "p", "--template", "stuck", "--id", "t-det", "--detach"]).await.ok();
    assert!(r.stdout.contains("t-det") && r.stderr.contains("yard task t-det --follow"), "{r:?}");
    let r = h.yard_in(&["run", "-", "--template", "no-tasks", "--id", "t-no"], "from stdin").await;
    assert!(r.stderr.contains("(tasks_disabled)"), "{r:?}");
}

// ---- Code in and out ----

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().expect("git runs");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A clone with one commit on `main`.
fn repo(dir: &Path) -> PathBuf {
    let r = dir.join("app");
    std::fs::create_dir_all(&r).unwrap();
    git(&r, &["init", "--quiet", "--initial-branch=main"]);
    git(&r, &["config", "user.email", "test@example.com"]);
    git(&r, &["config", "user.name", "Test"]);
    std::fs::write(r.join("a.txt"), "a\n").unwrap();
    git(&r, &["add", "a.txt"]);
    git(&r, &["commit", "--quiet", "-m", "first"]);
    r
}

/// The bundle deckhand would make for task `id`: a commit on `yard/<id>`, without what came in.
fn task_bundle(dir: &Path, origin: &Path, id: &str) -> Vec<u8> {
    let work = dir.join(format!("sandbox-{id}"));
    git(dir, &["clone", "--quiet", &origin.to_string_lossy(), &work.to_string_lossy()]);
    git(&work, &["config", "user.email", "agent@example.com"]);
    git(&work, &["config", "user.name", "Agent"]);
    git(&work, &["checkout", "--quiet", "-b", &format!("yard/{id}")]);
    std::fs::write(work.join("b.txt"), "from the sandbox\n").unwrap();
    git(&work, &["add", "b.txt"]);
    git(&work, &["commit", "--quiet", "-m", "from the sandbox"]);
    let out = dir.join(format!("{id}.bundle"));
    git(&work, &["bundle", "create", "--quiet", &out.to_string_lossy(), &format!("refs/heads/yard/{id}"), "--not", "--remotes=origin"]);
    std::fs::read(out).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn push_and_fetch_round_trip_a_real_repository() {
    let h = setup().await;
    let app = repo(&h.dir);
    h.yard(&["up", "sb1", "--template", "basic"]).await.ok();
    let r = h.yard(&["push", "sb1", &app.to_string_lossy()]).await.ok();
    assert!(r.stdout.contains("cloned ~/work/app"), "{r:?}");
    let j = h.yard(&["push", "sb1", &app.to_string_lossy(), "--as", "app", "-o", "json"]).await.ok().json();
    assert_eq!(j["created"], false);
    assert!(j["heads"].as_array().unwrap().iter().any(|h| h["name"] == "refs/heads/main"), "{j}");

    let r = h.yard(&["run", "p", "--sandbox", "sb1", "--repo", &app.to_string_lossy(), "--id", "t1", "--detach"]).await.ok();
    assert!(r.stdout.contains("app"), "{r:?}");
    h.agent_when_ready("t1", AgentStep::Working).await;
    h.fake.control().agent_commits("yard", &"t1".parse().unwrap(), task_bundle(&h.dir, &app, "t1")).unwrap();
    h.agent("t1", AgentStep::Idle).unwrap();

    std::fs::write(app.join("a.txt"), "changed here, not committed\n").unwrap();
    let r = h.yard(&["fetch", "t1", &app.to_string_lossy()]).await.ok();
    assert!(r.stdout.contains("on yard/t1"), "{r:?}");
    assert_eq!(git(&app, &["log", "-1", "--format=%s", "yard/t1"]), "from the sandbox");
    // The checked-out branch and the working tree are as they were.
    assert_eq!(git(&app, &["symbolic-ref", "--short", "HEAD"]), "main");
    assert_eq!(git(&app, &["log", "-1", "--format=%s"]), "first");
    assert_eq!(std::fs::read_to_string(app.join("a.txt")).unwrap(), "changed here, not committed\n");
    assert!(!app.join("b.txt").exists());

    // yard/<id> checked out: fetch won't touch it.
    git(&app, &["checkout", "--quiet", "-f", "yard/t1"]);
    let r = h.yard(&["fetch", "t1", &app.to_string_lossy()]).await;
    assert!(r.stderr.contains("checked out"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_with_a_repository_and_fetch_end_to_end() {
    let h = setup().await;
    let app = repo(&h.dir);
    let child = h.command(&["run", "Add b.txt", "--template", "basic", "--repo", &app.to_string_lossy(), "--id", "t2", "--fetch"]).spawn().unwrap();
    h.agent_when_ready("t2", AgentStep::Working).await;
    h.fake.control().agent_commits("yard", &"t2".parse().unwrap(), task_bundle(&h.dir, &app, "t2")).unwrap();
    h.agent("t2", AgentStep::Idle).unwrap();
    let r = finish(child).await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.stderr.contains("t2: made from basic") && r.stderr.contains("pushing"), "{r:?}");
    assert!(r.stdout.contains("its commits are on yard/t2"), "{r:?}");
    assert_eq!(git(&app, &["log", "-1", "--format=%s", "yard/t2"]), "from the sandbox");
    assert_eq!(git(&app, &["symbolic-ref", "--short", "HEAD"]), "main");

    // The same run again, as a retry after a dropped connection would be: t2 is finished, so
    // nothing is pushed, and --fetch still brings its commits back.
    git(&app, &["branch", "-D", "yard/t2"]);
    let r = h.yard(&["run", "Add b.txt", "--template", "basic", "--repo", &app.to_string_lossy(), "--id", "t2", "--fetch"]).await.ok();
    assert!(r.stderr.contains("t2 is a finished task (done ") && !r.stderr.contains("pushing"), "{r:?}");
    assert!(r.stdout.contains("its commits are on yard/t2"), "{r:?}");
    assert_eq!(git(&app, &["log", "-1", "--format=%s", "yard/t2"]), "from the sandbox");

    // A task with nothing new: 204.
    let r = h.yard(&["fetch", "t1-none", &app.to_string_lossy()]).await;
    assert!(r.stderr.contains("(not_found)"), "{r:?}");
}

/// What docs met in the quickstart (#249): step 3 again, with its task done and its sandbox
/// deleted. The run used to make the sandbox again and push before learning the task was there,
/// then fail on the fetch and leave that sandbox without a word, with "done in 0.0s".
#[tokio::test(flavor = "multi_thread")]
async fn run_with_a_used_id_makes_and_pushes_nothing() {
    let h = setup().await;
    let app = repo(&h.dir);
    let args = ["run", "Make a commit.", "--template", "small", "--sandbox", "second", "--repo", &app.to_string_lossy(), "--id", "hello", "--fetch"];
    let child = h.command(&args).spawn().unwrap();
    h.agent_when_ready("hello", AgentStep::Working).await;
    h.fake.control().agent_commits("yard", &"hello".parse().unwrap(), task_bundle(&h.dir, &app, "hello")).unwrap();
    h.agent("hello", AgentStep::Idle).unwrap();
    let r = finish(child).await;
    assert_eq!(r.code, 0, "{r:?}");
    h.yard(&["rm", "second", "--delete"]).await.ok();

    let r = h.yard(&args).await;
    assert!(r.stderr.contains("hello is a finished task (done ") && r.stderr.contains("a new run needs another --id"), "{r:?}");
    assert!(!r.stderr.contains("made from") && !r.stderr.contains("pushing"), "{r:?}");
    // Its sandbox is gone, so its commits can't come back. With --fetch, 0 would mean they're in
    // the repository: it's 1, as for a failed fetch in a first run (the lead's rule, #294). The
    // first run's fetch put them on yard/hello, but the record names no commit to check them by,
    // so that doesn't count.
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.stderr.contains("yard: its commits couldn't be brought back: task hello's sandbox was deleted (wrong_phase)"), "{r:?}");
    assert!(r.stdout.contains("phase") && r.stdout.contains("done"), "the outcome is still shown: {r:?}");
    assert_eq!(git(&app, &["log", "-1", "--format=%s", "yard/hello"]), "from the sandbox");
    // Not here at all: the same.
    git(&app, &["branch", "-D", "yard/hello"]);
    let r = h.yard(&args).await;
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.stderr.contains("its commits couldn't be brought back"), "{r:?}");
    let j = h.yard(&["get", "second", "-o", "json"]).await.ok().json();
    assert_eq!(j["phase"], "deleted", "{j}");
    let j = h.yard(&["ls", "-o", "json"]).await.ok().json();
    assert!(j["sandboxes"].as_array().unwrap().iter().all(|s| s["phase"] == "deleted"), "{j}");
}

/// A follow that begins after the task ended says how long the task took, and how long ago.
#[tokio::test(flavor = "multi_thread")]
async fn following_an_ended_task_says_when_it_ended() {
    let h = setup().await;
    let r = follow_to_the_end(&h, &["run", "p", "--template", "basic", "--id", "t-old"], "t-old", async || {
        h.agent("t-old", AgentStep::Idle).unwrap();
    })
    .await;
    assert_eq!(r.code, 0, "{r:?}");
    let r = h.yard(&["task", "t-old", "--follow"]).await.ok();
    assert!(r.stderr.lines().any(|l| l.starts_with("t-old: done in ") && l.ends_with(" ago)")), "{r:?}");
}

/// The same run again while its task is live (a retry after a dropped connection): followed as
/// if this run had made it, and nothing is pushed again.
#[tokio::test(flavor = "multi_thread")]
async fn run_with_a_live_tasks_id_follows_it_and_pushes_nothing() {
    let h = setup().await;
    let app = repo(&h.dir);
    let args = ["run", "Add b.txt", "--template", "basic", "--sandbox", "sb-l", "--repo", &app.to_string_lossy(), "--id", "t-live"];
    let first = [&args[..], &["--detach"]].concat();
    let r = h.yard(&first).await.ok();
    assert!(r.stderr.contains("pushing"), "{r:?}");

    let r = follow_to_the_end(&h, &args, "t-live", async || {
        h.agent("t-live", AgentStep::Idle).unwrap();
    })
    .await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.stderr.contains("t-live: already there (") && r.stderr.contains("so nothing is made or pushed: yard follows it"), "{r:?}");
    assert!(!r.stderr.contains("pushing") && !r.stderr.contains("made from"), "{r:?}");
    assert!(r.stderr.contains("t-live: done in"), "{r:?}");
}

/// A run that stops after making its sandbox, before the task, says what's left.
#[tokio::test(flavor = "multi_thread")]
async fn run_that_fails_after_making_its_sandbox_says_what_is_left() {
    let h = setup().await;
    let empty = h.dir.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    git(&empty, &["init", "--quiet", "--initial-branch=main"]);
    let r = h.yard(&["run", "p", "--template", "basic", "--sandbox", "sb-e", "--repo", &empty.to_string_lossy(), "--id", "t-e"]).await;
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.stderr.contains("sb-e: made from basic"), "{r:?}");
    assert!(r.stderr.contains("has no commits to push; no task was made. sb-e is "), "{r:?}");
    assert!(r.stderr.trim_end().ends_with("Remove it: yard rm sb-e --delete"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn version_and_completions() {
    let h = setup().await;
    let r = h.yard(&["version"]).await.ok();
    assert!(r.stdout.starts_with("yard 0."), "{r:?}");
    // What scripts/release checks: --version says the name and version, and nothing else.
    let r = h.yard(&["--version"]).await.ok();
    assert_eq!(r.stdout, format!("yard {}\n", env!("CARGO_PKG_VERSION")), "{r:?}");
    let r = h.yard(&["completions", "zsh"]).await.ok();
    assert!(r.stdout.contains("#compdef yard"), "{r:?}");
    let r = h.yard(&["--help"]).await.ok();
    assert!(r.stdout.contains("Exit codes:") && r.stdout.contains("130"), "{r:?}");
    for cmd in
        ["templates", "up", "ls", "get", "pause", "resume", "rm", "file", "annotate", "events", "run", "tasks", "task", "cancel", "push", "fetch", "attach", "rex", "version"]
    {
        let r = h.yard(&[cmd, "--help"]).await.ok();
        assert!(r.stdout.contains("Example:\n  yard "), "{cmd} --help has no example:\n{}", r.stdout);
    }
}

// ---- Rex through the gateway ----

/// `yard attach`'s address, from the first line it prints.
async fn attached(child: &mut tokio::process::Child) -> String {
    let mut out = child.stdout.take().unwrap();
    let mut seen = String::new();
    let mut buf = [0u8; 256];
    while !seen.contains('\n') {
        let n = tokio::time::timeout(Duration::from_secs(10), out.read(&mut buf)).await.expect("an address").unwrap();
        assert!(n > 0, "attach ended: {seen}");
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    // host:port, as rex takes an address: no scheme.
    let addr = seen.trim().to_string();
    assert!(addr.starts_with("127.0.0.1:") && addr.parse::<std::net::SocketAddr>().is_ok(), "{addr}");
    addr
}

/// A plain client for the test's own requests.
fn http() -> reqwest::Client {
    reqwest::Client::new()
}

#[tokio::test(flavor = "multi_thread")]
async fn attach_serves_the_sandboxs_rex_with_the_token_added() {
    let h = setup().await;
    h.yard(&["up", "sb1", "--template", "basic"]).await.ok();
    let mut child = h.command(&["attach", "sb1"]).spawn().unwrap();
    let addr = attached(&mut child).await;
    assert!(addr.starts_with("127.0.0.1:"), "{addr}");
    let c = http();
    let j: Value = c.get(format!("http://{addr}/api/sessions?x=1")).send().await.unwrap().json().await.unwrap();
    assert_eq!(j["passed_to"], "rex");
    assert_eq!(j["path"], "/api/sessions?x=1");
    assert_eq!(j["authorization_seen"], false, "the gateway takes the token off before the sandbox");
    assert_eq!(c.get(format!("http://{addr}/elsewhere")).send().await.unwrap().status(), 404);
    // A paused sandbox wakes for it, as for any Rex client.
    h.yard(&["pause", "sb1"]).await.ok();
    let j: Value = c.get(format!("http://{addr}/api/x")).send().await.unwrap().json().await.unwrap();
    assert_eq!(j["passed_to"], "rex");
    interrupt(&child);
    let r = finish(child).await;
    assert_eq!(r.code, 0, "{r:?}");

    // A token without attach: the gateway's 403 comes through.
    let read = write_token(&h.dir, "read", &token("read0001"));
    let mut child = h.command(&["--token-file", &read.to_string_lossy(), "attach", "sb1"]).spawn().unwrap();
    let addr = attached(&mut child).await;
    let r = c.get(format!("http://{addr}/api/x")).send().await.unwrap();
    assert_eq!(r.status(), 403);
    assert!(!r.text().await.unwrap().contains(SECRET));
    interrupt(&child);
    finish(child).await;

    let r = h.yard(&["attach", "nope"]).await;
    assert!(r.stderr.contains("(not_found)"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn rex_runs_the_local_cli_against_the_proxy() {
    let h = setup().await;
    h.yard(&["up", "sb1", "--template", "basic"]).await.ok();
    // A stand-in rex: says how it was run, reaches Rex through the address it was given, and
    // exits with a code of its own.
    let bin = h.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("rex");
    std::fs::write(&stub, "#!/bin/sh\necho \"args: $*\"\necho \"server: $REX_SERVER session: ${REX_SESSION:-none}\"\ncurl -s \"http://$REX_SERVER/api/ping\"\necho\nexit 7\n")
        .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut c = h.command(&["rex", "sb1", "ls", "--json"]);
    c.env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())).env("REX_SESSION", "this-machines-session");
    let r = h.yard_with(c, None).await;
    assert_eq!(r.code, 7, "{r:?}");
    assert!(r.stdout.contains("args: -S 127.0.0.1:") && r.stdout.contains("--autostart=false ls --json"), "{r:?}");
    assert!(r.stdout.contains("server: 127.0.0.1:") && r.stdout.contains("session: none"), "{r:?}");
    assert!(r.stdout.contains("\"passed_to\":\"rex\"") && r.stdout.contains("\"path\":\"/api/ping\""), "{r:?}");

    let mut c = h.command(&["rex", "sb1", "ls"]);
    c.env("PATH", h.dir.join("empty"));
    let r = h.yard_with(c, None).await;
    assert!(r.stderr.contains("isn't on PATH"), "{r:?}");
}

// ---- Logs and egress ----

#[tokio::test(flavor = "multi_thread")]
async fn logs_need_attach_and_a_pod_and_egress_keeps_to_hosts() {
    let h = setup().await;
    h.yard(&["up", "sb1", "--template", "basic"]).await.ok();
    let sb1: yard_types::SandboxName = "sb1".parse().unwrap();
    let lines: Vec<String> = (1..=300).map(|i| format!("rex line {i}")).collect();
    h.fake.control().set_logs("yard", &sb1, yard_types::LogContainer::Rex, lines).unwrap();
    h.fake.control().set_logs("yard", &sb1, yard_types::LogContainer::Deckhand, vec!["deckhand line".into()]).unwrap();

    let r = h.yard(&["logs", "sb1"]).await.ok();
    assert_eq!(r.stdout.lines().count(), 200, "200 by default");
    assert!(r.stdout.ends_with("rex line 300\n"), "{r:?}");
    let r = h.yard(&["logs", "sb1", "--tail", "2"]).await.ok();
    assert_eq!(r.stdout, "rex line 299\nrex line 300\n");
    let j = h.yard(&["logs", "sb1", "--container", "deckhand", "-o", "json"]).await.ok().json();
    assert_eq!(j["lines"], serde_json::json!(["deckhand line"]));
    assert_eq!(j["generation"], 1);
    let j = h.yard(&["logs", "sb1", "--tail", "99999", "-o", "json"]).await.ok().json();
    assert_eq!(j["lines"].as_array().unwrap().len(), 300, "capped at 5000, and 300 is all there is");

    // A token with read but not attach can't read a log: it can hold what's on a screen.
    let read = write_token(&h.dir, "read", &token("read0001"));
    let r = h.yard(&["--token-file", &read.to_string_lossy(), "logs", "sb1"]).await;
    assert!(r.stderr.contains("(forbidden)") && r.stderr.contains("attach"), "{r:?}");
    // No pod: 409, as deckhand's routes answer.
    h.yard(&["pause", "sb1"]).await.ok();
    let r = h.yard(&["logs", "sb1"]).await;
    assert!(r.stderr.contains("(wrong_phase)") && r.stderr.contains("paused"), "{r:?}");
    // Another tenant's sandbox is no sandbox at all.
    let r = h.yard(&["logs", "nope"]).await;
    assert!(r.stderr.contains("(not_found)"), "{r:?}");

    let at: yard_types::Time = serde_json::from_value(serde_json::json!("2026-12-18T01:02:03Z")).unwrap();
    let decisions = vec![
        yard_types::EgressDecision {
            at,
            verdict: yard_types::EgressVerdict::Allowed,
            host: "api.anthropic.com".into(),
            port: Some(443),
            reason: None,
            bytes_up: Some(10),
            bytes_down: Some(20),
            secs: Some(1.0),
        },
        yard_types::EgressDecision {
            at,
            verdict: yard_types::EgressVerdict::Denied,
            host: "example.com".into(),
            port: Some(443),
            reason: Some("not one of its template's hosts".into()),
            bytes_up: None,
            bytes_down: None,
            secs: None,
        },
    ];
    h.fake.control().set_egress("yard", &sb1, decisions).unwrap();
    let r = h.yard(&["--token-file", &read.to_string_lossy(), "egress", "sb1"]).await.ok();
    assert!(r.stdout.contains("allowed") && r.stdout.contains("api.anthropic.com:443") && r.stdout.contains("10 B up, 20 B down"), "{r:?}");
    assert!(r.stdout.contains("denied") && r.stdout.contains("not one of its template's hosts"), "{r:?}");
    let j = h.yard(&["egress", "sb1", "--tail", "1", "-o", "json"]).await.ok().json();
    assert_eq!(j["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(j["decisions"][0]["host"], "example.com");
}

// ---- Nothing from a sandbox reaches the terminal raw ----

/// A retitle (OSC 0 … BEL) and a clear screen (CSI 2 J): what a hostile sandbox would send.
const EVIL: &str = "\u{1b}]0;pwned\u{7}\u{1b}[2Jhello";
/// The same, as yard shows it.
const SHOWN: &str = "␛]0;pwned␇␛[2Jhello";

/// No control character but newline and tab, and no bidi formatting character, in what yard
/// printed (its colour is off here: neither stream is a terminal).
fn harmless(r: &Run) {
    for (which, s) in [("stdout", &r.stdout), ("stderr", &r.stderr)] {
        let bidi = |c: char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{061c}');
        let bad: Vec<char> = s.chars().filter(|c| (c.is_control() && *c != '\n' && *c != '\t') || bidi(*c)).collect();
        assert!(bad.is_empty(), "{which} carries {bad:?}:\n{r:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tasks_message_from_its_sandbox_is_shown_not_acted_on() {
    let h = setup().await;
    let cursor = h.yard(&["events", "--wait", "0", "-o", "json"]).await.ok().json()["cursor"].as_str().unwrap().to_string();
    // The agent stops with an error, saying something a terminal would act on.
    let r = follow_to_the_end(&h, &["run", "p", "--template", "basic", "--id", "t-evil"], "t-evil", async || {
        h.fake.control().agent_error("yard", &"t-evil".parse().unwrap(), EVIL).unwrap();
    })
    .await;
    assert_eq!(r.code, 3, "{r:?}");
    assert!(r.stderr.contains(&format!("t-evil: failed: agent_failed: {SHOWN}")), "{r:?}");
    harmless(&r);
    for args in [&["task", "t-evil"][..], &["tasks"], &["events", "--cursor", &cursor, "--wait", "0"]] {
        let r = h.yard(args).await.ok();
        harmless(&r);
    }
    assert!(h.yard(&["task", "t-evil"]).await.ok().stdout.contains(SHOWN));
    // -o json is the API's answer as it came.
    assert_eq!(h.yard(&["task", "t-evil", "-o", "json"]).await.ok().json()["message"], EVIL);
    // A message goes with the error step alone, over HTTP as in Rust.
    let r = reqwest::Client::new()
        .post(format!("{}/control/tenants/yard/tasks/t-evil/agent", h.fake.control_url()))
        .json(&serde_json::json!({"step": "working", "message": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn log_lines_and_egress_hosts_from_a_sandbox_are_shown_not_acted_on() {
    let h = setup().await;
    h.yard(&["up", "sb1", "--template", "basic"]).await.ok();
    let sb1: yard_types::SandboxName = "sb1".parse().unwrap();
    let rlo = "t1: \u{202e}enod\u{202c}";
    h.fake.control().set_logs("yard", &sb1, yard_types::LogContainer::Rex, vec![EVIL.into(), "a\ttab".into(), "a\rreturn".into(), rlo.into()]).unwrap();
    let r = h.yard(&["logs", "sb1"]).await.ok();
    harmless(&r);
    assert_eq!(r.stdout, format!("{SHOWN}\na\ttab\na␍return\nt1: <U+202E>enod<U+202C>\n"), "tab kept, the rest shown");
    // --raw: the lines as the container wrote them, for whoever asks.
    assert_eq!(h.yard(&["logs", "sb1", "--raw"]).await.ok().stdout, format!("{EVIL}\na\ttab\na\rreturn\n{rlo}\n"));
    assert_eq!(h.yard(&["logs", "sb1", "-o", "json"]).await.ok().json()["lines"][0], EVIL);

    let at: yard_types::Time = serde_json::from_value(serde_json::json!("2026-12-18T01:02:03Z")).unwrap();
    let denied = yard_types::EgressDecision {
        at,
        verdict: yard_types::EgressVerdict::Denied,
        host: EVIL.into(),
        port: Some(443),
        reason: Some(EVIL.into()),
        bytes_up: None,
        bytes_down: None,
        secs: None,
    };
    h.fake.control().set_egress("yard", &sb1, vec![denied]).unwrap();
    let r = h.yard(&["egress", "sb1"]).await.ok();
    harmless(&r);
    assert!(r.stdout.contains(&format!("{SHOWN}:443")), "{r:?}");
    assert_eq!(h.yard(&["egress", "sb1", "-o", "json"]).await.ok().json()["decisions"][0]["host"], EVIL);
}

// ---- deckhand through the gateway ----

#[tokio::test(flavor = "multi_thread")]
async fn screen_and_say_reach_the_tasks_agent() {
    let h = setup().await;
    h.yard(&["run", "p", "--template", "basic", "--sandbox", "sb1", "--id", "t1", "--detach"]).await.ok();
    h.agent_when_ready("t1", AgentStep::Working).await;
    // The fake's gateway answers with what it was asked: deckhand's own path and query.
    let j = h.yard(&["screen", "sb1", "--task", "t1", "--lines", "5", "-o", "json"]).await.ok().json();
    assert_eq!(j["passed_to"], "deckhand");
    assert_eq!(j["path"], "/v1/screen?session_id=task-t1&block_id=agent&lines=5");
    let j = h.yard_in(&["say", "sb1", "--task", "t1", "-", "-o", "json"], "Yes, go ahead").await.ok().json();
    assert_eq!((j["method"].as_str(), j["path"].as_str()), (Some("POST"), Some("/v1/prompt")));

    let r = h.yard(&["say", "sb2", "--task", "t1", "hi"]).await;
    assert!(r.stderr.contains("task t1 is in sandbox sb1, not sb2"), "{r:?}");
    // Without --task, deckhand's list of agents picks one; the fake's answer lists none.
    let r = h.yard(&["screen", "sb1"]).await;
    assert!(r.stderr.contains("no agent is running in sb1"), "{r:?}");
    // deckhand's routes answer only while it's ready, and need attach.
    let read = write_token(&h.dir, "read", &token("read0001"));
    let r = h.yard(&["--token-file", &read.to_string_lossy(), "screen", "sb1", "--task", "t1"]).await;
    assert!(r.stderr.contains("(forbidden)"), "{r:?}");
    h.yard(&["pause", "sb1"]).await.ok();
    let r = h.yard(&["screen", "sb1", "--task", "t1"]).await;
    assert!(r.stderr.contains("(wrong_phase)"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn screen_and_say_ask_deckhand_for_a_task_it_hasnt_delivered() {
    // Its sandbox is ready, and the task stays starting: as one held at a sign-in or a dialog.
    let h = setup_with(|c| c.timing.delivery_ms = 3_600_000).await;
    h.yard(&["up", "sb1", "--template", "basic"]).await.ok();
    h.yard(&["run", "p", "--sandbox", "sb1", "--id", "t1", "--detach"]).await.ok();
    let t = h.yard(&["task", "t1", "-o", "json"]).await.ok().json();
    assert_eq!((t["phase"].as_str(), t["pane"].as_str()), (Some("starting"), None), "{t}");
    let uid = t["uid"].as_str().unwrap();

    // The record has no pane yet, so deckhand's answer for the task is asked for the one it made.
    // The fake's gateway answers with what it was asked, which names none: the task has none.
    for args in [&["-v", "screen", "sb1", "--task", "t1"][..], &["-v", "say", "sb1", "--task", "t1", "hi"]] {
        let r = h.yard(args).await;
        assert_eq!(r.code, 1, "{r:?}");
        assert!(r.stderr.contains("> GET http://") && r.stderr.contains(&format!("/s/sb1/deckhand/v1/tasks/{uid}\n")), "{r:?}");
        assert!(r.stderr.contains("yard: task t1 hasn't reached its agent yet (starting): it has no pane to show"), "{r:?}");
        assert!(!r.stderr.contains("/v1/screen") && !r.stderr.contains("/v1/prompt"), "{r:?}");
    }

    // A sandbox that isn't ready can't be asked, and asking doesn't wake it.
    h.yard(&["pause", "sb1"]).await.ok();
    let r = h.yard(&["screen", "sb1", "--task", "t1"]).await;
    assert!(r.stderr.contains("task t1 hasn't reached its agent yet (starting), and its pane can't be reached until its sandbox is ready (this never wakes it): "), "{r:?}");
    assert!(r.stderr.contains("(wrong_phase)"), "{r:?}");
    assert_eq!(h.yard(&["get", "sb1", "-o", "json"]).await.ok().json()["phase"], "paused");

    // One that ended before it was delivered never had a pane, and deckhand isn't asked.
    h.yard(&["cancel", "t1"]).await.ok();
    let r = h.yard(&["-v", "screen", "sb1", "--task", "t1"]).await;
    assert!(r.stderr.contains("yard: task t1 ended (canceled) without reaching its agent: it has no pane to show"), "{r:?}");
    assert!(!r.stderr.contains("/deckhand/"), "{r:?}");
}

/// The end of a run whose standard error was read up to `seen`.
async fn finish_after(child: tokio::process::Child, mut err: tokio::process::ChildStderr, seen: String) -> Run {
    let mut rest = String::new();
    err.read_to_string(&mut rest).await.unwrap();
    let mut r = finish(child).await;
    r.stderr = format!("{seen}{rest}{}", r.stderr);
    no_secret(&r);
    r
}

/// The refs a push's receipt says went in, sorted.
fn heads(receipt: &serde_json::Value) -> Vec<String> {
    let mut v: Vec<String> = receipt["heads"].as_array().unwrap().iter().map(|h| h["name"].as_str().unwrap().to_string()).collect();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn push_sends_the_checked_out_branch_and_only_the_others_named() {
    let h = setup().await;
    let app = repo(&h.dir);
    let at = app.to_string_lossy().to_string();
    git(&app, &["branch", "secret-work"]);
    git(&app, &["branch", "fix-parser"]);
    h.yard(&["up", "sb1", "--template", "basic"]).await.ok();

    let r = h.yard(&["push", "sb1", &at, "-o", "json"]).await.ok();
    assert_eq!(heads(&r.json()), ["HEAD", "refs/heads/main"]);
    assert!(r.stderr.contains("as app: main (") && r.stderr.contains("2 other branches stay here"), "{r:?}");
    let j = h.yard(&["push", "sb1", &at, "--branch", "fix-parser", "-o", "json"]).await.ok().json();
    assert_eq!(heads(&j), ["HEAD", "refs/heads/fix-parser", "refs/heads/main"]);
    let j = h.yard(&["push", "sb1", &at, "--all-branches", "-o", "json"]).await.ok().json();
    assert_eq!(heads(&j), ["HEAD", "refs/heads/fix-parser", "refs/heads/main", "refs/heads/secret-work"]);
    let r = h.yard(&["push", "sb1", &at, "--branch", "nope"]).await;
    assert!(r.code == 1 && r.stderr.contains("has no branch nope"), "{r:?}");
    // No bundle is made for a sandbox that isn't there, or has no place yet.
    let r = h.yard(&["push", "nope", &at]).await;
    assert!(r.stderr.contains("(not_found)") && !r.stderr.contains("pushing"), "{r:?}");
    h.yard(&["up", "first", "--template", "small"]).await.ok();
    h.yard(&["up", "sb-q", "--template", "small", "--no-wait"]).await.ok();
    let r = h.yard(&["push", "sb-q", &at]).await;
    assert!(r.stderr.contains("sb-q is queued, and a repository goes in only once it has a place") && !r.stderr.contains("pushing"), "{r:?}");

    // run --ref sends the branch it starts from.
    let r = h.yard(&["run", "p", "--sandbox", "sb1", "--repo", &at, "--ref", "fix-parser", "--id", "t1", "--detach"]).await.ok();
    assert!(r.stderr.contains("as app: main, fix-parser (") && r.stderr.contains("1 other branch stays here"), "{r:?}");
    let r = h.yard(&["run", "p", "--sandbox", "sb1", "--branch", "x", "--id", "t2"]).await;
    assert!(r.code == 2 && r.stderr.contains("need --repo"), "{r:?}");

    // A detached HEAD goes alone.
    git(&app, &["checkout", "--quiet", "--detach"]);
    let r = h.yard(&["push", "sb1", &at, "-o", "json"]).await.ok();
    assert_eq!(heads(&r.json()), ["HEAD"]);
    assert!(r.stderr.contains("its detached HEAD alone") && r.stderr.contains("3 other branches stay here"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_refuses_a_malformed_commit_from_the_sandbox() {
    let h = setup().await;
    let app = repo(&h.dir);
    let at = app.to_string_lossy().to_string();
    h.yard(&["run", "p", "--template", "basic", "--sandbox", "sb1", "--repo", &at, "--id", "t1", "--detach"]).await.ok();
    h.agent_when_ready("t1", AgentStep::Working).await;
    // A commit git would never make: its author has no email.
    let work = h.dir.join("sandbox-bad");
    git(&h.dir, &["clone", "--quiet", &at, &work.to_string_lossy()]);
    let (tree, parent) = (git(&work, &["rev-parse", "HEAD^{tree}"]), git(&work, &["rev-parse", "HEAD"]));
    let raw = work.join("commit.raw");
    std::fs::write(&raw, format!("tree {tree}\nparent {parent}\nauthor no email 1700000000 +0000\ncommitter c <c@example.com> 1700000000 +0000\n\nbad\n")).unwrap();
    let bad = git(&work, &["hash-object", "--literally", "-t", "commit", "-w", &raw.to_string_lossy()]);
    git(&work, &["update-ref", "refs/heads/yard/t1", &bad]);
    let bundle = h.dir.join("bad.bundle");
    git(&work, &["bundle", "create", "--quiet", &bundle.to_string_lossy(), "refs/heads/yard/t1", "--not", "--remotes=origin"]);
    h.fake.control().agent_commits("yard", &"t1".parse().unwrap(), std::fs::read(&bundle).unwrap()).unwrap();
    h.agent("t1", AgentStep::Idle).unwrap();

    let r = h.yard(&["fetch", "t1", &at]).await;
    assert_eq!(r.code, 1, "{r:?}");
    assert!(r.stderr.contains("missingEmail") && r.stderr.contains("nothing was fetched"), "{r:?}");
    let has = std::process::Command::new("git").arg("-C").arg(&app).args(["rev-parse", "--verify", "--quiet", "refs/heads/yard/t1"]).status().unwrap();
    assert!(!has.success(), "yard/t1 was made");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_with_a_repository_waits_for_its_sandboxs_place_even_detached() {
    let h = setup().await;
    let app = repo(&h.dir);
    h.yard(&["up", "first", "--template", "small"]).await.ok();
    let mut child = h.command(&["run", "p", "--template", "small", "--sandbox", "sb-q", "--repo", &app.to_string_lossy(), "--id", "tq", "--detach"]).spawn().unwrap();
    let mut err = child.stderr.take().unwrap();
    let mut seen = String::new();
    wait_for_line(&mut err, &mut seen, "sb-q: queued (position 1 in line for small): the repository goes in once it has a place, and then the task is made").await;
    assert!(
        seen.contains("sb-q is queued, and the repository must go in before the task can be made: yard waits for its place, pushes, makes the task, and then detaches"),
        "{seen}"
    );
    assert!(!seen.contains("tq: made"), "{seen}");
    h.yard(&["rm", "first", "--delete"]).await.ok();
    let r = finish_after(child, err, seen).await;
    assert_eq!(r.code, 0, "{r:?}");
    let (pushed, made) = (r.stderr.find("pushing").unwrap(), r.stderr.find("tq: made").unwrap());
    assert!(pushed < made, "{r:?}");
    assert!(r.stdout.contains("tq") && r.stderr.contains("follow it: yard task tq --follow"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_before_the_task_is_made_says_no_task_was_made() {
    let h = setup().await;
    let app = repo(&h.dir);
    h.yard(&["up", "first", "--template", "small"]).await.ok();
    let mut child = h.command(&["run", "p", "--template", "small", "--sandbox", "sb-q", "--repo", &app.to_string_lossy(), "--id", "tq"]).spawn().unwrap();
    let mut err = child.stderr.take().unwrap();
    let mut seen = String::new();
    wait_for_line(&mut err, &mut seen, "sb-q: queued (position 1").await;
    interrupt(&child);
    let r = finish_after(child, err, seen).await;
    assert_eq!(r.code, 130, "{r:?}");
    assert!(r.stderr.contains("no task was made. sb-q is still queued, position 1 in line for small. Remove it: yard rm sb-q --delete"), "{r:?}");
    let r = h.yard(&["task", "tq"]).await;
    assert!(r.stderr.contains("(not_found)"), "{r:?}");
    assert_eq!(h.yard(&["get", "sb-q", "-o", "json"]).await.ok().json()["phase"], "queued");

    // A sandbox that was there before is left be, and said so.
    let mut child = h.command(&["run", "p", "--sandbox", "sb-q", "--repo", &app.to_string_lossy(), "--id", "tq"]).spawn().unwrap();
    let mut err = child.stderr.take().unwrap();
    let mut seen = String::new();
    wait_for_line(&mut err, &mut seen, "sb-q: queued (position 1").await;
    interrupt(&child);
    let r = finish_after(child, err, seen).await;
    assert!(r.code == 130 && r.stderr.contains("It was there before this run, so yard leaves it be"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn detach_without_a_repository_returns_at_once_and_the_task_shows_the_queue() {
    let h = setup().await;
    h.yard(&["up", "first", "--template", "small"]).await.ok();
    let r = h.yard(&["run", "p", "--template", "small", "--sandbox", "sb-q", "--id", "tq", "--detach"]).await.ok();
    assert!(r.stderr.contains("tq: queued (sandbox sb-q is position 1 in line)"), "{r:?}");
    assert!(r.stdout.contains("queued (1)"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn run_gives_its_own_sandbox_a_ttl_and_never_touches_one_that_was_there() {
    let h = setup().await;
    let r = h.yard(&["run", "p", "--template", "basic", "--id", "t-ttl", "--ttl", "2h", "--detach"]).await.ok();
    assert!(r.stderr.contains("sandbox t-ttl stays: it pauses after 15m idle, gives up its place 1d later, and is deleted with its volume 2h after that"), "{r:?}");
    assert_eq!(h.yard(&["get", "t-ttl", "-o", "json"]).await.ok().json()["ttl"], "2h");
    let r = h.yard(&["run", "p", "--template", "basic", "--id", "t-never", "--ttl", "never", "--detach"]).await.ok();
    assert!(r.stderr.contains("sandbox t-never stays: it pauses after 15m idle, gives up its place 1d later, and keeps its volume until it's removed"), "{r:?}");

    // A sandbox that was there before: its ttl is left as it was, and the run says nothing of it.
    h.yard(&["up", "sb1", "--template", "basic"]).await.ok();
    let r = h.yard(&["run", "p", "--sandbox", "sb1", "--id", "t-there", "--ttl", "1h", "--detach"]).await.ok();
    assert!(r.stderr.contains("sb1: already there, so --ttl 1h isn't used") && !r.stderr.contains("stays:"), "{r:?}");
    assert_eq!(h.yard(&["get", "sb1", "-o", "json"]).await.ok().json()["ttl"], "7d");
}
