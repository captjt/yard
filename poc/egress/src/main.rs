//! yard-egress: the sandboxes' only way out (POC).
//!
//! A NetworkPolicy lets a sandbox reach DNS and this proxy, nothing else. Clients find it through
//! HTTPS_PROXY. It answers CONNECT for hosts on the allowlist and nothing more: no plain HTTP, no
//! IP addresses unless listed, and never an address inside the cluster or the node's networks,
//! even when an allowed name resolves to one. Every decision is a JSON line on stderr, with the
//! sandbox's name looked up from the caller's pod IP.
//!
//! The allowlist is a file, one entry per line, re-read when it changes:
//!   api.anthropic.com        that host, port 443
//!   .github.com              github.com and every subdomain, port 443
//!   registry.example:8443    another port
//!
//! It doesn't look inside the TLS it tunnels, so it can't swap credentials yet; that's the
//! LLM gateway's job in the plan.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MAX_HEAD: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq)]
struct Rule {
    host: String,
    suffix: bool,
    port: u16,
}

#[derive(Default)]
struct Allowlist {
    rules: Vec<Rule>,
    loaded: Option<SystemTime>,
}

fn parse_allowlist(text: &str) -> Vec<Rule> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let (host, port) = match l.rsplit_once(':') {
                Some((h, p)) => (h, p.parse().ok()?),
                None => (l, 443),
            };
            let host = host.to_ascii_lowercase();
            let (host, suffix) = match host.strip_prefix('.') {
                Some(h) => (h.to_string(), true),
                None => (host, false),
            };
            Some(Rule { host, suffix, port })
        })
        .collect()
}

fn allowed(rules: &[Rule], host: &str, port: u16) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    rules.iter().any(|r| {
        r.port == port && (host == r.host || (r.suffix && host.ends_with(&format!(".{}", r.host))))
    })
}

/// Addresses a sandbox must never reach through the proxy: the cluster, the node, link-local
/// (cloud metadata), the tailnet's CGNAT range, loopback.
fn is_internal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10
                || o[0] == 0
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_internal(IpAddr::V4(v4));
            }
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link local
        }
    }
}

struct Proxy {
    allowlist_path: PathBuf,
    allowlist: RwLock<Allowlist>,
    /// Pod IP -> sandbox name, refreshed from the Kubernetes API.
    pods: RwLock<HashMap<IpAddr, String>>,
    /// Asks watch_pods to list now: a resumed sandbox comes back on a new IP.
    refresh: tokio::sync::Notify,
}

impl Proxy {
    fn reload(&self) {
        let modified = std::fs::metadata(&self.allowlist_path).and_then(|m| m.modified()).ok();
        if modified.is_some() && modified == self.allowlist.read().unwrap().loaded {
            return;
        }
        match std::fs::read_to_string(&self.allowlist_path) {
            Ok(text) => {
                let rules = parse_allowlist(&text);
                log("allowlist loaded", json!({ "path": self.allowlist_path, "rules": rules.len() }));
                *self.allowlist.write().unwrap() = Allowlist { rules, loaded: modified };
            }
            Err(e) => log("allowlist unreadable; denying everything", json!({ "error": e.to_string() })),
        }
    }

    /// The sandbox behind a pod IP. An address we don't know yet triggers a refresh and waits
    /// up to 2 s for it, so the first requests after a resume carry the sandbox's name.
    async fn sandbox(&self, ip: IpAddr) -> Value {
        for attempt in 0..20 {
            let hit = self.pods.read().unwrap().get(&ip).cloned();
            if let Some(name) = hit {
                return json!(name);
            }
            if attempt == 0 {
                self.refresh.notify_one();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Value::Null
    }
}

async fn read_head(s: &mut TcpStream) -> anyhow::Result<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            anyhow::bail!("closed before the request ended");
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > MAX_HEAD {
            anyhow::bail!("request head over {MAX_HEAD} bytes");
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn reply(s: &mut TcpStream, status: &str, body: &str) {
    let msg = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nX-Yard-Egress: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
        if status.starts_with("200") { "ok" } else { "denied" },
    );
    let _ = s.write_all(msg.as_bytes()).await;
    let _ = s.shutdown().await;
}

async fn handle(p: Arc<Proxy>, mut client: TcpStream, peer: SocketAddr) -> anyhow::Result<()> {
    let head = tokio::time::timeout(Duration::from_secs(10), read_head(&mut client)).await??;
    let line = head.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if method == "GET" && target == "/healthz" {
        reply(&mut client, "200 OK", "ok\n").await;
        return Ok(());
    }
    let sandbox = p.sandbox(peer.ip()).await;
    if method != "CONNECT" {
        log("denied", json!({ "sandbox": sandbox, "src": peer.ip(), "method": method, "target": target, "reason": "only HTTPS through CONNECT" }));
        reply(&mut client, "403 Forbidden", "yard-egress: only HTTPS (CONNECT) leaves a sandbox\n").await;
        return Ok(());
    }
    let Some((host, port)) = target.rsplit_once(':').and_then(|(h, p)| Some((h.trim_matches(['[', ']']).to_string(), p.parse::<u16>().ok()?))) else {
        reply(&mut client, "400 Bad Request", "yard-egress: CONNECT host:port\n").await;
        return Ok(());
    };
    let deny = |reason: &str| json!({ "sandbox": sandbox, "src": peer.ip(), "host": host, "port": port, "reason": reason });
    if !allowed(&p.allowlist.read().unwrap().rules, &host, port) {
        log("denied", deny("not on the allowlist"));
        reply(&mut client, "403 Forbidden", &format!("yard-egress: {host}:{port} isn't on this sandbox's allowlist\n")).await;
        return Ok(());
    }
    // Resolve here, and refuse names that point inside: an allowed name must not become a way in.
    let addrs: Vec<SocketAddr> = match tokio::net::lookup_host((host.as_str(), port)).await {
        Ok(a) => a.collect(),
        Err(e) => {
            log("denied", deny(&format!("doesn't resolve: {e}")));
            reply(&mut client, "502 Bad Gateway", &format!("yard-egress: {host} doesn't resolve\n")).await;
            return Ok(());
        }
    };
    let public: Vec<SocketAddr> = addrs.iter().copied().filter(|a| !is_internal(a.ip())).collect();
    if public.is_empty() {
        log("denied", deny("resolves only to internal addresses"));
        reply(&mut client, "403 Forbidden", &format!("yard-egress: {host} resolves to an internal address\n")).await;
        return Ok(());
    }
    let started = Instant::now();
    let mut upstream = match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&public[..])).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            log("upstream failed", deny(&e.to_string()));
            reply(&mut client, "502 Bad Gateway", &format!("yard-egress: can't reach {host}:{port}\n")).await;
            return Ok(());
        }
        Err(_) => {
            log("upstream failed", deny("connect timed out"));
            reply(&mut client, "504 Gateway Timeout", &format!("yard-egress: {host}:{port} timed out\n")).await;
            return Ok(());
        }
    };
    client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
    let remote = upstream.peer_addr().ok();
    let (up, down) = tokio::io::copy_bidirectional(&mut client, &mut upstream).await.unwrap_or((0, 0));
    log(
        "tunnel",
        json!({ "sandbox": sandbox, "src": peer.ip(), "host": host, "port": port, "remote": remote,
                "bytes_up": up, "bytes_down": down, "secs": started.elapsed().as_secs_f32() }),
    );
    Ok(())
}

/// Keeps the pod-IP-to-sandbox map fresh, so log lines name the sandbox.
async fn watch_pods(p: Arc<Proxy>, namespace: String) {
    use k8s_openapi::api::core::v1::Pod;
    use kube::api::{Api, ListParams};
    let client = match kube::Client::try_default().await {
        Ok(c) => c,
        Err(e) => {
            log("no Kubernetes API; logging addresses only", json!({ "error": e.to_string() }));
            return;
        }
    };
    let pods: Api<Pod> = Api::namespaced(client, &namespace);
    loop {
        match pods.list(&ListParams::default().labels("yard.dev/role=sandbox")).await {
            Ok(list) => {
                let map = list
                    .items
                    .iter()
                    .filter_map(|pod| {
                        let ip: IpAddr = pod.status.as_ref()?.pod_ip.as_ref()?.parse().ok()?;
                        Some((ip, pod.metadata.name.clone()?))
                    })
                    .collect();
                *p.pods.write().unwrap() = map;
            }
            Err(e) => log("listing pods failed", json!({ "error": e.to_string() })),
        }
        // Every 10 s, or sooner when a request comes from an address we don't know; never more
        // than twice a second.
        tokio::time::sleep(Duration::from_millis(500)).await;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(9500)) => {}
            _ = p.refresh.notified() => {}
        }
    }
}

fn log(msg: &str, fields: Value) {
    let mut v = json!({ "time": jiff::Timestamp::now().to_string(), "msg": msg, "component": "yard-egress" });
    if let (Some(o), Some(f)) = (v.as_object_mut(), fields.as_object()) {
        o.extend(f.clone());
    }
    eprintln!("{v}");
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let listen = std::env::var("YARD_EGRESS_LISTEN").unwrap_or_else(|_| "0.0.0.0:3128".into());
    let path = std::env::var("YARD_EGRESS_ALLOWLIST").unwrap_or_else(|_| "/etc/yard-egress/allowlist".into());
    let namespace = std::env::var("YARD_NAMESPACE").unwrap_or_else(|_| "yard".into());
    let p = Arc::new(Proxy { allowlist_path: path.into(), allowlist: RwLock::default(), pods: RwLock::default(), refresh: tokio::sync::Notify::new() });
    p.reload();
    {
        let p = p.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                p.reload();
            }
        });
    }
    tokio::spawn(watch_pods(p.clone(), namespace));
    let listener = TcpListener::bind(&listen).await?;
    log("listening", json!({ "addr": listen }));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (sock, peer) = accepted?;
                let p = p.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle(p, sock, peer).await {
                        log("connection error", json!({ "src": peer.ip(), "error": format!("{e:#}") }));
                    }
                });
            }
            _ = term.recv() => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_rules() {
        let rules = parse_allowlist("# models\napi.anthropic.com\n.github.com  # and subdomains\nregistry.example:8443\n\n");
        assert!(allowed(&rules, "api.anthropic.com", 443));
        assert!(allowed(&rules, "API.Anthropic.com.", 443));
        assert!(!allowed(&rules, "api.anthropic.com", 80));
        assert!(!allowed(&rules, "evil-api.anthropic.com", 443));
        assert!(allowed(&rules, "github.com", 443));
        assert!(allowed(&rules, "codeload.github.com", 443));
        assert!(!allowed(&rules, "notgithub.com", 443));
        assert!(allowed(&rules, "registry.example", 8443));
        assert!(!allowed(&rules, "registry.example", 443));
    }

    #[test]
    fn internal_addresses() {
        for ip in ["10.244.0.5", "172.18.0.2", "192.168.1.1", "127.0.0.1", "169.254.169.254", "100.100.100.100", "0.0.0.0", "::1", "fd00::1", "fe80::1", "::ffff:10.0.0.1"] {
            assert!(is_internal(ip.parse().unwrap()), "{ip} should be internal");
        }
        for ip in ["160.79.104.10", "140.82.112.3", "2606:4700::6810:84e5"] {
            assert!(!is_internal(ip.parse().unwrap()), "{ip} should be public");
        }
    }
}
