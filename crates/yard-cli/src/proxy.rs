//! `attach` and `rex`: a proxy on this machine's loopback that adds the token, since Rex's
//! clients can't send one. A request for `/api/…` goes to the gateway's `/s/<name>/api/…` with
//! `Authorization` added (any the client sent is dropped first); a WebSocket upgrade is passed
//! through, and bytes go both ways until either side closes. It listens on 127.0.0.1 only, on a
//! port the system picks unless one is asked for.

use std::{convert::Infallible, ffi::OsString, net::SocketAddr, sync::Arc};

use hyper::{
    Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderMap, HeaderValue},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use yard_types::{Sandbox, SandboxName};

use crate::{
    api::{Api, root},
    fail::{Fail, R, exit},
    out::Out,
};

const HOP_BY_HOP: &[&str] = &["connection", "keep-alive", "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade"];

struct Proxy {
    http: reqwest::Client,
    /// `<api>/s/<name>`: where `/api/…` goes.
    upstream: String,
    authorization: HeaderValue,
}

fn is_upgrade(headers: &HeaderMap) -> bool {
    headers.get(header::CONNECTION).and_then(|v| v.to_str().ok()).is_some_and(|v| v.to_ascii_lowercase().contains("upgrade")) && headers.contains_key(header::UPGRADE)
}

fn answer(status: StatusCode, text: String) -> Response<reqwest::Body> {
    let mut r = Response::new(reqwest::Body::from(text));
    *r.status_mut() = status;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    r
}

impl Proxy {
    async fn handle(self: Arc<Self>, mut req: Request<Incoming>) -> Result<Response<reqwest::Body>, Infallible> {
        let path = req.uri().path_and_query().map_or("/", |p| p.as_str()).to_string();
        if !(path == "/api" || path.starts_with("/api/") || path.starts_with("/api?")) {
            return Ok(answer(StatusCode::NOT_FOUND, "this proxy serves a sandbox's Rex, under /api/\n".into()));
        }
        let upgrade = is_upgrade(req.headers());
        let client_side = upgrade.then(|| hyper::upgrade::on(&mut req));
        let mut headers = req.headers().clone();
        for h in [header::HOST, header::AUTHORIZATION, header::PROXY_AUTHORIZATION] {
            headers.remove(h);
        }
        if !upgrade {
            for h in HOP_BY_HOP {
                headers.remove(*h);
            }
        }
        headers.insert(header::AUTHORIZATION, self.authorization.clone());
        let has_body = req.headers().contains_key(header::CONTENT_LENGTH) || req.headers().contains_key(header::TRANSFER_ENCODING);
        let mut rb = self.http.request(req.method().clone(), format!("{}{path}", self.upstream)).headers(headers);
        if has_body {
            rb = rb.body(reqwest::Body::wrap(req.into_body()));
        }
        let resp = match rb.send().await {
            Ok(r) => r,
            Err(e) => return Ok(answer(StatusCode::BAD_GATEWAY, format!("yard: can't reach the API: {}\n", root(&e)))),
        };
        if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            let mut down = Response::new(reqwest::Body::from(""));
            *down.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
            *down.headers_mut() = resp.headers().clone();
            tokio::spawn(async move {
                let Some(client_side) = client_side else { return };
                let (Ok(mut up), Ok(client)) = (resp.upgrade().await, client_side.await) else { return };
                let mut client = TokioIo::new(client);
                let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
            });
            return Ok(down);
        }
        let mut r: Response<reqwest::Body> = resp.into();
        for h in HOP_BY_HOP {
            r.headers_mut().remove(*h);
        }
        Ok(r)
    }
}

/// Listens on 127.0.0.1 (`port`, or one the system picks) and serves until the task is dropped.
async fn start(api: &Api, name: &SandboxName, port: Option<u16>) -> R<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port.unwrap_or(0)))).await.map_err(|e| Fail::new(format!("can't listen on 127.0.0.1: {e}")))?;
    let addr = listener.local_addr()?;
    let proxy = Arc::new(Proxy { http: api.client().clone(), upstream: format!("{}/s/{name}", api.base()), authorization: api.authorization()? });
    let serving = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let proxy = proxy.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req| proxy.clone().handle(req));
                let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), svc).with_upgrades().await;
            });
        }
    });
    Ok((addr, serving))
}

/// A friendlier error than the gateway's for a sandbox that isn't there. A token without `read`
/// can still attach, so a 403 here isn't one.
async fn check(api: &Api, name: &SandboxName) -> R<()> {
    match api.json::<Sandbox>(api.get(&format!("/v1/sandboxes/{name}"))).await {
        Ok(_) => Ok(()),
        Err(f) if f.is("forbidden") => Ok(()),
        Err(f) => Err(f),
    }
}

pub async fn attach(api: &Api, out: &Out, name: &SandboxName, port: Option<u16>) -> R<i32> {
    check(api, name).await?;
    let (addr, serving) = start(api, name, port).await?;
    // An address as rex takes one: host and port, no scheme (rex 1.0 refuses ws://).
    out.line(addr.to_string());
    out.progress(format!("{name}'s Rex is at {addr} on this machine until Ctrl-C (a paused sandbox wakes when a client connects)"));
    out.progress(format!("  rex -S {addr} ls"));
    let _ = tokio::signal::ctrl_c().await;
    serving.abort();
    Ok(exit::OK)
}

pub async fn rex(api: &Api, out: &Out, name: &SandboxName, args: &[OsString]) -> R<i32> {
    check(api, name).await?;
    let (addr, serving) = start(api, name, None).await?;
    let server = addr.to_string();
    // The proxy's address, and nothing of this machine's own Rex: its session and pane names
    // mean nothing in the sandbox.
    let status = tokio::process::Command::new("rex")
        .arg("-S")
        .arg(&server)
        .arg("--autostart=false")
        .args(args)
        .env("REX_SERVER", &server)
        .env_remove("REX_SESSION")
        .env_remove("REX_BLOCK")
        .status()
        .await;
    serving.abort();
    match status {
        Ok(s) => Ok(s.code().unwrap_or(exit::ERROR)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = out;
            Err(Fail::new(format!("the rex CLI isn't on PATH: install it, or run yard attach {name} and point another Rex client at the address it prints")))
        }
        Err(e) => Err(Fail::new(format!("can't run rex: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::conn::{Target, Token};

    /// A server standing in for the gateway: answers a request with the head it got, or takes a
    /// WebSocket upgrade and echoes bytes.
    async fn gateway() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = s.read(&mut buf).await.unwrap();
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    if head.to_ascii_lowercase().contains("upgrade: websocket") {
                        s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n").await.unwrap();
                        s.write_all(head.lines().next().unwrap_or_default().as_bytes()).await.unwrap();
                        s.write_all(b"\n").await.unwrap();
                        loop {
                            let n = s.read(&mut buf).await.unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            s.write_all(&buf[..n]).await.unwrap();
                        }
                    } else {
                        let body = head.replace("\r\n", "\n");
                        let r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        s.write_all(r.as_bytes()).await.unwrap();
                    }
                });
            }
        });
        addr
    }

    fn api(addr: SocketAddr) -> Api {
        Api::new(Target { api: format!("http://{addr}"), token: Token::parse("yard_test_token_x", "test").unwrap(), from: "a test".into() }, false).unwrap()
    }

    #[tokio::test]
    async fn requests_get_the_token_and_the_sandboxs_path() {
        let gw = gateway().await;
        let (addr, _serving) = start(&api(gw), &"sb1".parse().unwrap(), None).await.unwrap();
        assert!(addr.ip().is_loopback());
        let c = reqwest::Client::new();
        let head = c.get(format!("http://{addr}/api/control?x=1")).header("authorization", "Bearer someone-elses").send().await.unwrap().text().await.unwrap();
        assert!(head.starts_with("GET /s/sb1/api/control?x=1 HTTP/1.1"), "{head}");
        assert!(head.contains("authorization: Bearer yard_test_token_x"), "{head}");
        assert!(!head.contains("someone-elses"), "{head}");
        let r = c.get(format!("http://{addr}/deckhand/v1/screen")).send().await.unwrap();
        assert_eq!(r.status(), 404);
    }

    #[tokio::test]
    async fn a_websocket_is_passed_through() {
        let gw = gateway().await;
        let (addr, _serving) = start(&api(gw), &"sb1".parse().unwrap(), None).await.unwrap();
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(
            b"GET /api/data HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\r\n",
        )
        .await
        .unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        while !String::from_utf8_lossy(&got).contains("HTTP/1.1\n") {
            let n = s.read(&mut buf).await.unwrap();
            assert!(n > 0, "{}", String::from_utf8_lossy(&got));
            got.extend_from_slice(&buf[..n]);
        }
        let text = String::from_utf8_lossy(&got).to_string();
        assert!(text.starts_with("HTTP/1.1 101"), "{text}");
        assert!(text.contains("GET /s/sb1/api/data HTTP/1.1"), "{text}");
        s.write_all(b"ping").await.unwrap();
        let n = s.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"ping");
    }
}
