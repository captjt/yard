//! The gateway's last step: a request, already checked, its URI already the sandbox's own path
//! and without the caller's credentials, sent to the sandbox's pod. A WebSocket (or any HTTP/1.1
//! upgrade) is passed through: once the pod answers 101, bytes go both ways until either side
//! closes.

use std::{net::SocketAddr, time::Duration};

use axum::{body::Body, extract::Request, response::Response};
use http::{StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpStream;
use yard_server::ApiError;
use yard_types::ErrorCode;

use crate::ctl::log;

const HOP_BY_HOP: &[&str] = &["connection", "keep-alive", "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade"];

fn is_upgrade(headers: &http::HeaderMap) -> bool {
    headers.get(header::CONNECTION).and_then(|v| v.to_str().ok()).is_some_and(|v| v.to_ascii_lowercase().contains("upgrade")) && headers.contains_key(header::UPGRADE)
}

fn bad_gateway(what: impl std::fmt::Display) -> ApiError {
    ApiError::new(ErrorCode::Unavailable, format!("the sandbox didn't answer: {what}"))
}

/// Connects, trying for a few seconds: a pod that's just ready may not have its port open yet.
async fn connect(addr: SocketAddr) -> Result<TcpStream, ApiError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr)).await {
            Ok(Ok(s)) => return Ok(s),
            Ok(Err(e)) if tokio::time::Instant::now() >= deadline => return Err(bad_gateway(e)),
            Err(_) if tokio::time::Instant::now() >= deadline => return Err(bad_gateway("it timed out")),
            _ => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

/// Sends `req` to `addr` and answers what came back.
pub async fn proxy(addr: SocketAddr, sandbox: &str, mut req: Request) -> Result<Response, ApiError> {
    let upgrade = is_upgrade(req.headers());
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));
    let stream = connect(addr).await?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake::<_, Body>(TokioIo::new(stream)).await.map_err(bad_gateway)?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    if !upgrade {
        for h in HOP_BY_HOP {
            req.headers_mut().remove(*h);
        }
    }
    let mut resp = sender.send_request(req).await.map_err(bad_gateway)?;
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let upstream = hyper::upgrade::on(&mut resp);
        let sandbox = sandbox.to_string();
        tokio::spawn(async move {
            let Some(client) = client_upgrade else { return };
            let (c, u) = tokio::join!(client, upstream);
            let (Ok(c), Ok(u)) = (c, u) else { return };
            let started = std::time::Instant::now();
            let (mut c, mut u) = (TokioIo::new(c), TokioIo::new(u));
            let (up, down) = tokio::io::copy_bidirectional(&mut c, &mut u).await.unwrap_or((0, 0));
            log("connection closed", json!({ "sandbox": sandbox, "secs": started.elapsed().as_secs(), "bytes_in": up, "bytes_out": down }));
        });
        let (parts, _) = resp.into_parts();
        return Ok(Response::from_parts(parts, Body::empty()));
    }
    let (mut parts, body) = resp.into_parts();
    for h in HOP_BY_HOP {
        parts.headers.remove(*h);
    }
    Ok(Response::from_parts(parts, Body::new(body)))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::{Router, extract::Request, response::IntoResponse};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    /// A pod's port: answers with the request head it got, or takes an upgrade and echoes bytes.
    async fn upstream() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if s.read(&mut b).await.unwrap() == 0 {
                            return;
                        }
                        head.push(b[0]);
                    }
                    let head = String::from_utf8(head).unwrap();
                    if head.to_ascii_lowercase().contains("upgrade: websocket") {
                        s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n").await.unwrap();
                        let mut buf = [0u8; 64];
                        loop {
                            let n = s.read(&mut buf).await.unwrap_or(0);
                            if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                    }
                    let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{head}", head.len());
                    s.write_all(reply.as_bytes()).await.unwrap();
                });
            }
        });
        addr
    }

    /// The gateway as the controller runs it: yard-server's stripping, then [`super::proxy`].
    async fn gateway(to: SocketAddr) -> SocketAddr {
        let app = Router::new().fallback(move |mut req: Request| async move {
            yard_server::strip_credentials(req.headers_mut());
            match super::proxy(to, "sb", req).await {
                Ok(r) => r,
                Err(e) => e.into_response(),
            }
        });
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        addr
    }

    async fn exchange(addr: SocketAddr, request: &str) -> (TcpStream, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(request.as_bytes()).await.unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 1];
        while !got.ends_with(b"\r\n\r\n") {
            assert_ne!(s.read(&mut b).await.unwrap(), 0, "closed early: {}", String::from_utf8_lossy(&got));
            got.push(b[0]);
        }
        (s, String::from_utf8(got).unwrap())
    }

    #[tokio::test]
    async fn the_callers_credentials_never_reach_the_pod() {
        let gw = gateway(upstream().await).await;
        let (mut s, head) = exchange(
            gw,
            "GET /api/control HTTP/1.1\r\nHost: yard.test\r\nAuthorization: Bearer yard_secret\r\nProxy-Authorization: Basic x\r\nCookie: yard_session=s1; theme=dark; YardOther=s2\r\nX-Kept: 1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let mut seen = String::new();
        s.read_to_string(&mut seen).await.unwrap();
        let seen = seen.to_ascii_lowercase();
        assert!(seen.starts_with("get /api/control http/1.1"), "{seen}");
        assert!(!seen.contains("authorization"), "{seen}");
        assert!(!seen.contains("yard_secret") && !seen.contains("s1") && !seen.contains("s2"), "{seen}");
        assert!(seen.contains("cookie: theme=dark") && seen.contains("x-kept: 1") && seen.contains("host: yard.test"), "{seen}");
    }

    #[tokio::test]
    async fn a_websocket_passes_through_both_ways() {
        let gw = gateway(upstream().await).await;
        let (mut s, head) = exchange(
            gw,
            "GET /api/data HTTP/1.1\r\nHost: yard.test\r\nAuthorization: Bearer yard_secret\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\r\n",
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        for msg in [&b"hello"[..], b"and back again"] {
            s.write_all(msg).await.unwrap();
            let mut got = vec![0u8; msg.len()];
            s.read_exact(&mut got).await.unwrap();
            assert_eq!(got, msg);
        }
    }
}
