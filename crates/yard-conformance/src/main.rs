//! `yard-conformance`: list the cases, or run them against a Yard.
//!
//! ```text
//! yard-conformance --list [--markdown]
//! yard-conformance --fake API_URL CONTROL_URL [--group G]... [--only PREFIX]...
//! yard-conformance --target FILE [--group G]... [--only PREFIX]...
//! ```
//!
//! `--fake` is `yard-fake` with its example config, every hook included. `--target` reads a JSON
//! file: `base_url`, `tenant`, `other_tenant`, `tokens` (`full`, `read`, `manage`, `attach`,
//! `other`), and optionally `fixtures` (the template names, as `Fixtures::example`),
//! `ready_timeout_secs`, `wake_timeout_secs`, `event_retention_secs`, `rex_path`,
//! `deckhand_path` and `concurrency`. Tokens go in the file, never in arguments. Such a target
//! has no hooks, so only the core group runs; the rest are listed as skipped.

use std::{process::ExitCode, time::Duration};

use serde_json::Value;
use yard_conformance::{Filter, Fixtures, Group, Target, Tokens, cases, run};

fn usage() -> ExitCode {
    eprintln!(
        "usage: yard-conformance --list [--markdown]\n       yard-conformance --fake API_URL CONTROL_URL [--group G]... [--only PREFIX]...\n       yard-conformance --target FILE [--group G]... [--only PREFIX]..."
    );
    ExitCode::from(2)
}

fn list(markdown: bool) {
    if markdown {
        println!("| Case | Group | Alone | Checks |\n| --- | --- | --- | --- |");
    }
    for c in cases() {
        let groups: Vec<&str> = std::iter::once(c.group).chain(c.also.iter().copied()).map(Group::as_str).collect();
        if markdown {
            println!("| `{}` | {} | {} | {} |", c.id, groups.join(", "), if c.alone { "yes" } else { "" }, c.doc.replace('|', "\\|"));
        } else {
            println!("{:<46} {:<14} {:<5} {}", c.id, groups.join(","), if c.alone { "alone" } else { "" }, c.doc);
        }
    }
}

fn target_from_file(path: &str) -> Result<Target, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
    let s = |v: &Value, k: &str| v[k].as_str().map(String::from).ok_or_else(|| format!("{path}: {k} is missing"));
    let secs = |k: &str, default: u64| Duration::from_secs(v[k].as_u64().unwrap_or(default));
    let t = &v["tokens"];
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
    Ok(Target {
        base_url: s(&v, "base_url")?.trim_end_matches('/').into(),
        tenant: s(&v, "tenant")?,
        other_tenant: s(&v, "other_tenant")?,
        tokens: Tokens { full: s(t, "full")?, read: s(t, "read")?, manage: s(t, "manage")?, attach: s(t, "attach")?, other: s(t, "other")? },
        fixtures,
        hooks: None,
        ready_timeout: secs("ready_timeout_secs", 120),
        wake_timeout: secs("wake_timeout_secs", 120),
        event_retention: secs("event_retention_secs", 600),
        rex_path: v["rex_path"].as_str().unwrap_or("control").into(),
        deckhand_path: v["deckhand_path"].as_str().unwrap_or("healthz").into(),
        concurrency: v["concurrency"].as_u64().unwrap_or(4) as usize,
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
            "--list" => {
                list(args.iter().any(|a| a == "--markdown"));
                return ExitCode::SUCCESS;
            }
            "--fake" => {
                let (Some(api), Some(control)) = (next(1), next(2)) else { return usage() };
                target = Some(Target::fake(&api, &control));
                i += 2;
            }
            "--target" => {
                let Some(path) = next(1) else { return usage() };
                match target_from_file(&path) {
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
            "--only" => {
                let Some(p) = next(1) else { return usage() };
                filter.prefixes.push(p);
                i += 1;
            }
            _ => return usage(),
        }
        i += 1;
    }
    let Some(target) = target else { return usage() };
    let report = run(target, &filter).await;
    println!("{report}");
    if report.failed().is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
