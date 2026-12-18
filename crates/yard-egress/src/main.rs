//! yard-egress: the sandboxes' only way out.
//!
//! A NetworkPolicy lets a sandbox reach DNS and this proxy, and nothing else (but the services its
//! template names). Clients find it through `HTTPS_PROXY`. It answers CONNECT for the hosts the
//! caller's template allows and nothing more: no plain HTTP, no IP addresses unless listed, and
//! never an address inside the cluster or the node's networks, even when an allowed name resolves
//! to one. Every decision is a JSON line on stderr, naming the sandbox.
//!
//! Each sandbox's pod carries its template's hosts in the annotation `yard.dev/egress-hosts`,
//! which the controller writes when it makes the pod (so a template's change reaches a sandbox at
//! its next start), comma-separated:
//!   api.anthropic.com        that host, port 443
//!   .github.com              github.com and every subdomain, port 443
//!   registry.example:8443    another port
//!
//! The caller is known by its pod's address, from a watch on the sandbox pods of every tenant
//! (each `YardTenant` names a namespace). An address leaves the map the moment its pod is gone or
//! terminating, since Kubernetes can hand it to another pod; and when in doubt (an address no pod
//! has, or one two pods claim) the answer is no.
//!
//! It doesn't look inside the TLS it tunnels, so it can't swap credentials yet; that's the
//! LLM gateway's job in the plan.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind};
use kube::runtime::{WatchStreamExt as _, watcher};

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

const HOSTS: &str = "yard.dev/egress-hosts";

fn parse_allowlist(text: &str) -> Vec<Rule> {
    text.split([',', '\n'])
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
    rules.iter().any(|r| r.port == port && (host == r.host || (r.suffix && host.ends_with(&format!(".{}", r.host)))))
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

/// A sandbox pod, as the watch last saw it.
#[derive(Debug, Clone)]
struct Source {
    namespace: String,
    name: String,
    pod_uid: String,
    rules: Vec<Rule>,
}

impl Source {
    fn who(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }
}

#[derive(Default)]
struct Proxy {
    /// Pod IP -> the pods that have it: one, or the answer is no.
    by_ip: RwLock<HashMap<IpAddr, Vec<Source>>>,
}

impl Proxy {
    fn who(&self, ip: IpAddr) -> Result<Source, &'static str> {
        match self.by_ip.read().unwrap().get(&ip).map(Vec::as_slice) {
            None | Some([]) => Err("no sandbox pod has this address"),
            Some([one]) => Ok(one.clone()),
            Some(_) => Err("more than one pod claims this address"),
        }
    }

    fn forget(&self, pod_uid: &str) {
        let mut map = self.by_ip.write().unwrap();
        map.retain(|_, v| {
            v.retain(|s| s.pod_uid != pod_uid);
            !v.is_empty()
        });
    }

    /// What a pod says now: its address and its hosts, or nothing once it's going.
    fn saw(&self, namespace: &str, pod: &Pod) {
        let Some(uid) = pod.metadata.uid.clone() else { return };
        self.forget(&uid);
        if pod.metadata.deletion_timestamp.is_some() {
            return;
        }
        let Some(ip) = pod.status.as_ref().and_then(|s| s.pod_ip.as_ref()).and_then(|ip| ip.parse::<IpAddr>().ok()) else { return };
        let name = pod.metadata.labels.as_ref().and_then(|l| l.get("yard.dev/sandbox")).cloned().unwrap_or_default();
        let rules = pod.metadata.annotations.as_ref().and_then(|a| a.get(HOSTS)).map(|h| parse_allowlist(h)).unwrap_or_default();
        let source = Source { namespace: namespace.into(), name, pod_uid: uid, rules };
        self.by_ip.write().unwrap().entry(ip).or_default().push(source);
    }

    /// After a watch lists again: pods of the namespace it didn't see are gone.
    fn keep_only(&self, namespace: &str, seen: &BTreeSet<String>) {
        let mut map = self.by_ip.write().unwrap();
        map.retain(|_, v| {
            v.retain(|s| s.namespace != namespace || seen.contains(&s.pod_uid));
            !v.is_empty()
        });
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
    let source = p.who(peer.ip());
    let sandbox = source.as_ref().map(Source::who).unwrap_or_default();
    if method != "CONNECT" {
        // The host and port, never the whole target: a URL's path or query can carry a secret.
        let (host, port) = host_of(target);
        log("denied", json!({ "sandbox": sandbox, "src": peer.ip(), "method": method, "host": host, "port": port, "reason": "only HTTPS through CONNECT" }));
        reply(&mut client, "403 Forbidden", "yard-egress: only HTTPS (CONNECT) leaves a sandbox\n").await;
        return Ok(());
    }
    let Some((host, port)) = target.rsplit_once(':').and_then(|(h, p)| Some((h.trim_matches(['[', ']']).to_string(), p.parse::<u16>().ok()?))) else {
        reply(&mut client, "400 Bad Request", "yard-egress: CONNECT host:port\n").await;
        return Ok(());
    };
    let deny = |reason: &str| json!({ "sandbox": sandbox, "src": peer.ip(), "host": host, "port": port, "reason": reason });
    let source = match source {
        Ok(s) => s,
        Err(why) => {
            log("denied", deny(why));
            reply(&mut client, "403 Forbidden", "yard-egress: this address isn't a sandbox's\n").await;
            return Ok(());
        }
    };
    if !allowed(&source.rules, &host, port) {
        log("denied", deny("not one of its template's hosts"));
        reply(&mut client, "403 Forbidden", &format!("yard-egress: {host}:{port} isn't one of this sandbox's hosts\n")).await;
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

/// Every tenant's namespace, from the `YardTenant`s, each with a watch on its sandbox pods.
async fn watch_tenants(p: Arc<Proxy>, client: kube::Client) {
    let resource = ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk("yard.dev", "v1alpha1", "YardTenant"), "yardtenants");
    let mut watching = BTreeSet::new();
    let tenants = watcher(Api::<DynamicObject>::all_with(client.clone(), &resource), watcher::Config::default()).default_backoff();
    tokio::pin!(tenants);
    while let Some(e) = tenants.next().await {
        let t = match e {
            Ok(watcher::Event::InitApply(t) | watcher::Event::Apply(t)) => t,
            Ok(_) => continue,
            Err(e) => {
                log("watching tenants", json!({ "error": e.to_string() }));
                continue;
            }
        };
        let Some(ns) = t.metadata.name.clone() else { continue };
        if watching.insert(ns.clone()) {
            log("watching", json!({ "namespace": ns }));
            tokio::spawn(watch_pods(p.clone(), client.clone(), ns));
        }
    }
}

async fn watch_pods(p: Arc<Proxy>, client: kube::Client, namespace: String) {
    let pods = watcher(Api::<Pod>::namespaced(client, &namespace), watcher::Config::default().labels("yard.dev/role=sandbox")).default_backoff();
    tokio::pin!(pods);
    let mut seen = BTreeSet::new();
    while let Some(e) = pods.next().await {
        match e {
            Ok(watcher::Event::Init) => seen.clear(),
            Ok(watcher::Event::InitApply(pod) | watcher::Event::Apply(pod)) => {
                seen.extend(pod.metadata.uid.clone());
                p.saw(&namespace, &pod);
            }
            Ok(watcher::Event::InitDone) => p.keep_only(&namespace, &seen),
            Ok(watcher::Event::Delete(pod)) => {
                if let Some(uid) = &pod.metadata.uid {
                    p.forget(uid);
                }
            }
            Err(e) => log("watching pods", json!({ "namespace": namespace, "error": e.to_string() })),
        }
    }
}

/// A request target's host and port, and nothing else of it: no user, path or query. A target
/// that names no host (`/path`, as a server is asked rather than a proxy) gives none.
fn host_of(target: &str) -> (&str, Option<u16>) {
    let rest = target.split_once("://").map_or(target, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    match authority.rsplit_once(':').filter(|(h, p)| !h.ends_with(':') && p.parse::<u16>().is_ok()) {
        Some((h, p)) => (h.trim_matches(['[', ']']), p.parse().ok()),
        None => (authority.trim_matches(['[', ']']), None),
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
    let p = Arc::new(Proxy::default());
    let client = kube::Client::try_default().await?;
    tokio::spawn(watch_tenants(p.clone(), client));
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
        let rules = parse_allowlist("api.anthropic.com, .github.com,registry.example:8443,,");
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
    fn a_refused_request_is_logged_by_its_host_alone() {
        assert_eq!(host_of("http://user:pw@example.com:8080/a/b?key=secret#x"), ("example.com", Some(8080)));
        assert_eq!(host_of("http://example.com?token=secret"), ("example.com", None));
        assert_eq!(host_of("http://[::1]:80/x"), ("::1", Some(80)));
        assert_eq!(host_of("/path?token=secret"), ("", None));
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

    fn pod(uid: &str, ip: &str, hosts: &str, deleting: bool) -> Pod {
        let mut v = json!({
            "metadata": {"name": uid, "uid": uid, "labels": {"yard.dev/sandbox": uid}, "annotations": {HOSTS: hosts}},
            "status": {"podIP": ip},
        });
        if deleting {
            v["metadata"]["deletionTimestamp"] = json!("2026-12-17T00:00:00Z");
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn an_address_is_its_pods_until_the_pod_goes_and_never_two_pods() {
        let p = Proxy::default();
        let ip: IpAddr = "10.244.0.9".parse().unwrap();
        assert!(p.who(ip).is_err(), "an unknown address is refused");
        p.saw("t", &pod("a", "10.244.0.9", "api.anthropic.com", false));
        let a = p.who(ip).unwrap();
        assert_eq!(a.who(), "t/a");
        assert!(allowed(&a.rules, "api.anthropic.com", 443) && !allowed(&a.rules, "github.com", 443));
        // Terminating: gone at once, though the pod object is still there.
        p.saw("t", &pod("a", "10.244.0.9", "api.anthropic.com", true));
        assert!(p.who(ip).is_err());
        // The address goes to another pod, with its own hosts.
        p.saw("t", &pod("b", "10.244.0.9", ".github.com", false));
        assert!(allowed(&p.who(ip).unwrap().rules, "codeload.github.com", 443));
        // Two at once: in doubt, so no.
        p.saw("u", &pod("c", "10.244.0.9", ".github.com", false));
        assert!(p.who(ip).is_err());
        p.keep_only("u", &BTreeSet::new());
        assert_eq!(p.who(ip).unwrap().who(), "t/b");
    }
}
