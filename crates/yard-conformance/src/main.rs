//! `yard-conformance`: list the cases, or run them against a Yard.
//!
//! ```text
//! yard-conformance --list [--markdown]
//! yard-conformance --fake API_URL CONTROL_URL [OPTIONS]
//! yard-conformance --target FILE [OPTIONS]
//!
//! OPTIONS: --group G... --only PREFIX... --skip PREFIX... --slow
//! ```
//!
//! `--fake` is `yard-fake` with its example config, every hook included. `--target` reads a JSON
//! file:
//!
//! - `base_url`, `tenant`, `other_tenant`;
//! - `tokens` (`full`, `read`, `manage`, `attach`, `other`), or `token_files` naming a file for
//!   each (relative to the target file). Tokens go in files, never in arguments;
//! - optionally `control_url`, a control surface whose hooks it asks for (`GET /control/hooks`);
//!   without one, only cases that need no hooks run;
//! - optionally `fixtures` (the template names, as `Fixtures::example`), `ready_timeout_secs`,
//!   `wake_timeout_secs`, `event_retention_secs`, `task_retention_secs` (a target that keeps
//!   finished tasks less than 7 days, for tests), `margin_secs`, `rex_path`, `deckhand_path` and
//!   `concurrency`.
//!
//! `--group` runs every case `--list` shows under the group, including those from another group
//! that need its hooks. Slow cases (they wait out event retention or the wake timeout) run with
//! `--slow`; `--fake` always runs them, since the fake's clock jumps.

use std::{
    io::{ErrorKind, Write as _},
    path::Path,
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use serde_json::Value;
use yard_conformance::{ControlHooks, Filter, Fixtures, Group, Target, Tokens, cases, run};

fn usage() -> ExitCode {
    eprintln!(
        "usage: yard-conformance --list [--markdown] | --version\n       yard-conformance --fake API_URL CONTROL_URL [OPTIONS]\n       yard-conformance --target FILE [OPTIONS]\n\nOPTIONS: --group G  --only PREFIX  --skip PREFIX  --slow"
    );
    ExitCode::from(2)
}

/// A line to stdout. A reader that has gone (`--list | head`) is an error the caller stops at,
/// where `println!` would panic.
fn out(line: std::fmt::Arguments) -> std::io::Result<()> {
    let mut o = std::io::stdout().lock();
    o.write_fmt(line)?;
    o.write_all(b"\n")
}

/// What became of writing the output: a reader that went is fine; anything else is said.
fn written(r: std::io::Result<()>) -> bool {
    match r {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::BrokenPipe => true,
        Err(e) => {
            eprintln!("yard-conformance: writing the output: {e}");
            false
        }
    }
}

fn list(markdown: bool) -> std::io::Result<()> {
    if markdown {
        out(format_args!("| Case | Groups | Hooks | Runs | Checks |\n| --- | --- | --- | --- | --- |"))?;
    }
    for c in cases() {
        let groups: Vec<&str> = c.groups().into_iter().map(Group::as_str).collect();
        let hooks: Vec<&str> = c.needs().into_iter().map(|h| h.as_str()).collect();
        let runs = [c.alone.then_some("alone"), c.slow.then_some("slow")].into_iter().flatten().collect::<Vec<_>>().join(", ");
        if markdown {
            out(format_args!("| `{}` | {} | {} | {} | {} |", c.id, groups.join(", "), hooks.join(", "), runs, c.doc.replace('|', "\\|")))?;
        } else {
            out(format_args!("{:<46} {:<14} {:<18} {:<11} {}", c.id, groups.join(","), hooks.join(","), runs, c.doc))?;
        }
    }
    Ok(())
}

async fn target_from_file(path: &str) -> Result<Target, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
    let dir = Path::new(path).parent().unwrap_or(Path::new("."));
    let s = |v: &Value, k: &str| v[k].as_str().map(String::from).ok_or_else(|| format!("{path}: {k} is missing"));
    let secs = |k: &str, default: u64| Duration::from_secs(v[k].as_u64().unwrap_or(default));
    let token = |k: &str| -> Result<String, String> {
        if let Some(t) = v["tokens"][k].as_str() {
            return Ok(t.to_string());
        }
        let file = v["token_files"][k].as_str().ok_or_else(|| format!("{path}: no token or token file for {k}"))?;
        let file = dir.join(file);
        let t = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        Ok(t.trim().to_string())
    };
    let mut fixtures = Fixtures::example();
    if let Some(f) = v["fixtures"].as_object() {
        let set = |slot: &mut String, k: &str| {
            if let Some(x) = f.get(k).and_then(Value::as_str) {
                *slot = x.into();
            }
        };
        set(&mut fixtures.basic, "basic");
        set(&mut fixtures.small, "small");
        set(&mut fixtures.no_tasks, "no_tasks");
        set(&mut fixtures.files, "files");
        set(&mut fixtures.stuck, "stuck");
        set(&mut fixtures.broken, "broken");
        set(&mut fixtures.broken_no_volume, "broken_no_volume");
        set(&mut fixtures.not_allowed, "not_allowed");
        set(&mut fixtures.agent, "agent");
        set(&mut fixtures.file, "file");
        set(&mut fixtures.required_file, "required_file");
    }
    let hooks = match v["control_url"].as_str() {
        Some(url) => Some(Arc::new(ControlHooks::discover(url).await?) as Arc<dyn yard_conformance::Hooks>),
        None => None,
    };
    Ok(Target {
        base_url: s(&v, "base_url")?.trim_end_matches('/').into(),
        tenant: s(&v, "tenant")?,
        other_tenant: s(&v, "other_tenant")?,
        tokens: Tokens { full: token("full")?, read: token("read")?, manage: token("manage")?, attach: token("attach")?, other: token("other")? },
        fixtures,
        hooks,
        ready_timeout: secs("ready_timeout_secs", 120),
        wake_timeout: secs("wake_timeout_secs", 120),
        event_retention: secs("event_retention_secs", 600),
        task_retention: secs("task_retention_secs", yard_types::TASK_RETENTION.secs()),
        rex_path: v["rex_path"].as_str().unwrap_or("control").into(),
        deckhand_path: v["deckhand_path"].as_str().unwrap_or("healthz").into(),
        concurrency: v["concurrency"].as_u64().unwrap_or(4) as usize,
        margin: secs("margin_secs", 15),
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut target = None;
    let mut filter = Filter::default();
    let mut i = 0;
    while i < args.len() {
        let next = |n: usize| args.get(i + n).cloned();
        match args[i].as_str() {
            "--version" => {
                let ok = written(out(format_args!("yard-conformance {}", env!("CARGO_PKG_VERSION"))));
                return if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
            }
            "--list" => {
                let ok = written(list(args.iter().any(|a| a == "--markdown")));
                return if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
            }
            "--fake" => {
                let (Some(api), Some(control)) = (next(1), next(2)) else { return usage() };
                target = Some(Target::fake(&api, &control));
                filter.slow = true;
                i += 2;
            }
            "--target" => {
                let Some(path) = next(1) else { return usage() };
                match target_from_file(&path).await {
                    Ok(t) => target = Some(t),
                    Err(e) => {
                        eprintln!("yard-conformance: {e}");
                        return ExitCode::FAILURE;
                    }
                }
                i += 1;
            }
            "--group" => {
                let Some(g) = next(1).and_then(|g| g.parse().ok()) else { return usage() };
                filter.groups.push(g);
                i += 1;
            }
            "--only" | "--skip" => {
                let Some(p) = next(1) else { return usage() };
                if args[i] == "--only" {
                    filter.prefixes.push(p)
                } else {
                    filter.skip.push(p)
                }
                i += 1;
            }
            "--slow" => filter.slow = true,
            _ => return usage(),
        }
        i += 1;
    }
    let Some(target) = target else { return usage() };
    let report = run(target, &filter).await;
    // The run's outcome stands whether or not anyone read it all.
    written(out(format_args!("{report}")));
    if report.failed().is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
