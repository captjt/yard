//! yard-controller (POC): the two jobs that need the Kubernetes API.
//!
//!   yard-controller idle      pause sandboxes nobody is using (operatingMode: Suspended)
//!   yard-controller gateway   route /s/<sandbox>/… to that sandbox, waking it if it's paused
//!
//! Both act on agent-sandbox's Sandbox objects in one namespace. A sandbox's own deckhand says
//! whether it's busy; the controller only decides when idle has lasted long enough.

mod gateway;
mod idle;
mod sandbox;

use serde_json::{Value, json};

pub fn log(msg: &str, fields: Value) {
    let mut v = json!({ "time": jiff::Timestamp::now().to_string(), "msg": msg });
    if let (Some(o), Some(f)) = (v.as_object_mut(), fields.as_object()) {
        o.extend(f.clone());
    }
    eprintln!("{v}");
}

/// "90s", "15m", "1h", or a bare number of seconds.
pub fn parse_duration(s: &str) -> Option<std::time::Duration> {
    let s = s.trim();
    let (n, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, "s"),
    };
    let n: u64 = n.parse().ok()?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => return None,
    };
    Some(std::time::Duration::from_secs(secs))
}

pub fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

pub async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let role = std::env::args().nth(1).unwrap_or_default();
    let namespace = env("YARD_NAMESPACE", "yard");
    let client = kube::Client::try_default().await?;
    let sandboxes = sandbox::Sandboxes::new(client, &namespace);
    match role.as_str() {
        "idle" => idle::run(sandboxes).await,
        "gateway" => gateway::run(sandboxes).await,
        _ => anyhow::bail!("usage: yard-controller idle|gateway"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("15m"), Some(Duration::from_secs(900)));
        assert_eq!(parse_duration("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_duration("45"), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration("never"), None);
        assert_eq!(parse_duration("5d"), None);
    }
}
