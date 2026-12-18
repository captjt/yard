//! `GET /v1/sandboxes/{name}/logs` and `/egress`: a sandbox's container log, read from its pod,
//! and yard-egress's decisions about it, read from yard-egress's own log. A decision keeps a
//! host and a port, never a path or a query: a refused plain-HTTP request names a whole URL, and
//! a URL can carry a secret.

use k8s_openapi::api::core::v1::Pod;
use kube::{
    Api,
    api::{ListParams, LogParams},
};
use serde_json::Value;
use yard_server::{ApiError, err};
use yard_types::{EgressDecision, EgressList, EgressVerdict, ErrorCode, LogContainer, LogLines, MAX_LOG_BYTES, Phase, SandboxName, Time};

use crate::ctl::{Ctl, Tenant};

/// How much of each yard-egress pod's log is read to find one sandbox's decisions.
const EGRESS_SCAN_LINES: i64 = 20_000;
const EGRESS_SCAN_BYTES: i64 = 16 * 1024 * 1024;

type Result<T> = std::result::Result<T, ApiError>;

fn said(e: &kube::Error) -> String {
    match e {
        kube::Error::Api(s) => format!("{} {}", s.code, s.message),
        e => e.to_string(),
    }
}

impl Ctl {
    /// The last `tail` lines of `container` in the sandbox's pod. Without a pod (queued, paused,
    /// released, failed), 409 `wrong_phase` with the sandbox, as deckhand's routes answer.
    pub async fn container_log(&self, t: &Tenant, name: &SandboxName, container: LogContainer, tail: u32) -> Result<LogLines> {
        let not_running = |why: String| async move {
            let view = self.read(t, |st, rules| st.records.get(name).map(|r| st.view(rules, r))).await;
            let e = err(ErrorCode::WrongPhase, why);
            match view {
                Some(s) => e.with_sandbox(s),
                None => e,
            }
        };
        let generation = self
            .read(t, |st, _| match st.records.get(name) {
                None => Err(None),
                Some(r) if r.status.phase == Phase::Deleted => Err(None),
                Some(r) if r.status.phase.has_pod() => Ok(r.status.generation),
                Some(r) => Err(Some(r.status.phase)),
            })
            .await;
        let generation = match generation {
            Ok(g) => g,
            Err(None) => return Err(err(ErrorCode::NotFound, format!("no sandbox {name}"))),
            Err(Some(phase)) => return Err(not_running(format!("sandbox {name} has no pod to read a log from: it's {phase}")).await),
        };
        let params = LogParams { container: Some(container.as_str().into()), tail_lines: Some(tail.into()), limit_bytes: Some(MAX_LOG_BYTES as i64), ..Default::default() };
        match Api::<Pod>::namespaced(self.client.clone(), &t.namespace).logs(name.as_str(), &params).await {
            Ok(text) => Ok(LogLines { sandbox: name.clone(), container, generation, lines: text.lines().map(str::to_string).collect() }),
            // No pod yet, or the container not started: Kubernetes answers 404 or 400.
            Err(kube::Error::Api(s)) if s.code == 404 || s.code == 400 => {
                Err(not_running(format!("sandbox {name}'s {} container isn't running yet: {}", container.as_str(), s.message)).await)
            }
            Err(e) => Err(err(ErrorCode::Unavailable, format!("reading its log: {}", said(&e)))),
        }
    }

    /// yard-egress's last `tail` decisions about the sandbox, from every yard-egress pod's log.
    pub async fn egress_decisions(&self, t: &Tenant, name: &SandboxName, tail: u32) -> Result<EgressList> {
        if !self.read(t, |st, _| st.records.contains_key(name)).await {
            return Err(err(ErrorCode::NotFound, format!("no sandbox {name}")));
        }
        let pods = Api::<Pod>::namespaced(self.client.clone(), &self.cfg.namespace);
        let unavailable = |e: kube::Error| err(ErrorCode::Unavailable, format!("reading yard-egress's log: {}", said(&e)));
        let list = pods.list(&ListParams::default().labels("app=yard-egress")).await.map_err(unavailable)?;
        let who = format!("{}/{name}", t.namespace);
        let mut decisions = Vec::new();
        for pod in list.items {
            let Some(pod_name) = pod.metadata.name else { continue };
            let params = LogParams { tail_lines: Some(EGRESS_SCAN_LINES), limit_bytes: Some(EGRESS_SCAN_BYTES), ..Default::default() };
            let text = match pods.logs(&pod_name, &params).await {
                Ok(t) => t,
                // A pod that hasn't started has nothing to say.
                Err(kube::Error::Api(s)) if s.code == 400 || s.code == 404 => continue,
                Err(e) => return Err(unavailable(e)),
            };
            decisions.extend(text.lines().filter_map(|l| decision(l, &who)));
        }
        decisions.sort_by_key(|d| d.at);
        let keep = decisions.len().saturating_sub(tail as usize);
        Ok(EgressList { sandbox: name.clone(), decisions: decisions.split_off(keep) })
    }
}

/// One line of yard-egress's log, as a decision about the sandbox `who` (`namespace/name`).
pub fn decision(line: &str, who: &str) -> Option<EgressDecision> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v["sandbox"].as_str()? != who {
        return None;
    }
    let verdict = match v["msg"].as_str()? {
        "tunnel" => EgressVerdict::Allowed,
        "denied" => EgressVerdict::Denied,
        "upstream failed" => EgressVerdict::Failed,
        _ => return None,
    };
    let at: Time = serde_json::from_value(v["time"].clone()).ok()?;
    let (host, port) = match v["host"].as_str() {
        Some(h) => (h.to_string(), v["port"].as_u64().and_then(|p| u16::try_from(p).ok())),
        None => host_of(v["target"].as_str().unwrap_or_default()),
    };
    Some(EgressDecision {
        at,
        verdict,
        host,
        port,
        reason: v["reason"].as_str().map(str::to_string),
        bytes_up: v["bytes_up"].as_u64(),
        bytes_down: v["bytes_down"].as_u64(),
        secs: v["secs"].as_f64(),
    })
}

/// The host (and port) of a request's target, and nothing else of it: no user, path or query.
fn host_of(target: &str) -> (String, Option<u16>) {
    let rest = target.split_once("://").map_or(target, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    if authority.is_empty() {
        return ("-".into(), None);
    }
    match authority.rsplit_once(':').map(|(h, p)| (h, p.parse::<u16>())) {
        Some((h, Ok(p))) if !h.ends_with(']') || h.starts_with('[') => (h.trim_matches(['[', ']']).to_string(), Some(p)),
        _ => (authority.trim_matches(['[', ']']).to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions_keep_a_host_and_never_a_path() {
        let who = "yard/sb1";
        let tunnel = r#"{"time":"2026-12-18T01:02:03Z","msg":"tunnel","component":"yard-egress","sandbox":"yard/sb1","src":"10.0.0.5","host":"api.anthropic.com","port":443,"remote":"1.2.3.4:443","bytes_up":10,"bytes_down":20,"secs":1.5}"#;
        let d = decision(tunnel, who).unwrap();
        assert_eq!((d.verdict, d.host.as_str(), d.port, d.bytes_down), (EgressVerdict::Allowed, "api.anthropic.com", Some(443), Some(20)));
        let plain = r#"{"time":"2026-12-18T01:02:04Z","msg":"denied","sandbox":"yard/sb1","src":"10.0.0.5","method":"GET","target":"http://user:pw@example.com:8080/p?token=secret","reason":"only HTTPS through CONNECT"}"#;
        let d = decision(plain, who).unwrap();
        assert_eq!((d.verdict, d.host.as_str(), d.port), (EgressVerdict::Denied, "example.com", Some(8080)));
        assert!(!serde_json::to_string(&d).unwrap().contains("secret"));
        assert!(decision(plain, "yard/sb2").is_none(), "another sandbox's");
        assert!(decision(plain, "other/sb1").is_none(), "another tenant's");
        assert!(decision(r#"{"msg":"listening","addr":"0.0.0.0:3128"}"#, who).is_none());
        assert!(decision("not json", who).is_none());
        assert_eq!(host_of("/just/a/path?q=1"), ("-".into(), None));
        assert_eq!(host_of("[::1]:80"), ("::1".into(), Some(80)));
    }
}
