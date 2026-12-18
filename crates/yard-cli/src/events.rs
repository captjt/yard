//! `yard events`: the event stream, one long poll at a time. A cursor past what Yard keeps
//! (410) is said so, and the watch starts again from now.

use clap::Args;
use serde_json::Value;
use yard_types::LabelSelector;

use crate::{
    api::{Api, Got},
    fail::{R, exit},
    out::{Out, Style},
};

#[derive(Args)]
pub struct EventsArgs {
    /// Keep watching, until Ctrl-C.
    #[arg(long)]
    follow: bool,
    /// Start after this cursor (from a list, or the last poll). Default: from now.
    #[arg(long)]
    cursor: Option<String>,
    /// Only events about sandboxes or tasks with this label (k=v). Give it again for more.
    #[arg(long = "label", value_name = "K=V")]
    labels: Vec<LabelSelector>,
    /// How long one poll waits for an event, in seconds (at most 30).
    #[arg(long, default_value_t = 25, value_parser = clap::value_parser!(u64).range(0..=30))]
    wait: u64,
}

fn line(out: &Out, e: &Value) -> String {
    let at = e["at"].as_str().unwrap_or_default();
    let time = at.get(11..19).unwrap_or(at);
    let kind = e["type"].as_str().unwrap_or("?");
    let style = match kind {
        "ready" | "done" => Style::Good,
        "failed" | "canceled" | "deleted" => Style::Bad,
        "paused" | "released" => Style::Quiet,
        "waiting" => Style::Waiting,
        _ => Style::Busy,
    };
    let what = match e["object"].as_str() {
        Some("task") => format!("task {} ({})", e["task"].as_str().unwrap_or("?"), e["sandbox"].as_str().unwrap_or("?")),
        _ => format!("sandbox {}", e["sandbox"].as_str().unwrap_or("?")),
    };
    let mut extra = Vec::new();
    if let Some(p) = e["position"].as_u64() {
        extra.push(format!("position {p}"));
    }
    if let Some(r) = e["reason"].as_str() {
        extra.push(r.to_string());
    }
    if e["object"].as_str() == Some("sandbox") {
        if let Some(g) = e["generation"].as_u64() {
            extra.push(format!("gen {g}"));
        }
        if kind == "updated" {
            extra.push(format!("revision {}", e["revision"].as_str().unwrap_or("?")));
        }
    }
    format!("{time}  {:<5} {what:<40} {:<10} {}", e["seq"].as_u64().unwrap_or(0), out.paint(kind, style), extra.join(", "))
}

pub async fn run(api: &Api, out: &Out, a: EventsArgs) -> R<i32> {
    let mut cursor = a.cursor.clone();
    loop {
        let mut q: Vec<(&str, String)> = a.labels.iter().map(|l| ("label", l.to_string())).collect();
        q.push(("wait", a.wait.to_string()));
        if let Some(c) = &cursor {
            q.push(("cursor", c.clone()));
        }
        let poll = api.json::<Value>(api.get("/v1/events").query(&q));
        let page: Got<Value> = tokio::select! {
            r = poll => match r {
                Ok(p) => p,
                Err(f) if f.is("cursor_expired") => {
                    out.progress(out.paint_err(
                        "yard: that cursor is past what Yard keeps (events are kept at least 10 minutes, and a restart of Yard forgets them): \
                         starting from now. Some events were missed: list again (yard ls, yard tasks) to see where things stand",
                        Style::Busy,
                    ));
                    cursor = None;
                    continue;
                }
                Err(f) => return Err(f),
            },
            _ = tokio::signal::ctrl_c() => {
                if let Some(c) = &cursor {
                    out.progress(format!("\nyard: stopped. Carry on from here: yard events --follow --cursor {c}"));
                }
                return Ok(exit::INTERRUPTED);
            }
        };
        let events = page.value["events"].as_array().cloned().unwrap_or_default();
        if out.json() {
            if !a.follow || !events.is_empty() {
                out.raw(&page.raw);
            }
        } else {
            for e in &events {
                out.line(line(out, e));
            }
        }
        cursor = page.value["cursor"].as_str().map(str::to_string);
        if !a.follow {
            if !out.json()
                && let Some(c) = &cursor
            {
                out.progress(format!("next: yard events --cursor {c}"));
            }
            return Ok(exit::OK);
        }
    }
}
