//! The fake's own rules, beyond the contract: a stopped clock moves only when a test moves it,
//! and a config that would make it easier than the real thing is refused.

use std::time::Duration;

use yard_fake::{Clock, Config, Fake, Timing};

async fn phase(http: &reqwest::Client, fake: &Fake, name: &str) -> String {
    let r = http.get(format!("{}/v1/sandboxes/{name}", fake.api_url())).header("authorization", "Bearer yard-full").send().await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
    v["phase"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_stopped_clock_moves_only_when_advanced() {
    let mut config = Config::example();
    config.clock = Clock::stopped("2026-01-01T00:00:00Z".parse().unwrap());
    let fake = Fake::start(config).await.unwrap();
    let http = reqwest::Client::new();
    let r = http.put(format!("{}/v1/sandboxes/sb1", fake.api_url())).header("authorization", "Bearer yard-full").body(r#"{"template": "basic"}"#).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 201);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(phase(&http, &fake, "sb1").await, "starting", "no time has passed on a stopped clock");

    // A poll's wait is on the fake's clock too: it answers when the clock is moved past it.
    let (h, url) = (http.clone(), format!("{}/v1/events?wait=25", fake.api_url()));
    let poll = tokio::spawn(async move { h.get(url).header("authorization", "Bearer yard-full").send().await.unwrap().status().as_u16() });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!poll.is_finished(), "the poll waits");
    fake.control().advance(Duration::from_secs(1));
    assert_eq!(phase(&http, &fake, "sb1").await, "ready", "its start's latency passed");
    let status = tokio::time::timeout(Duration::from_secs(5), poll).await.expect("the ready event ends the poll").unwrap();
    assert_eq!(status, 200);
    assert_eq!(fake.control().now().to_string(), "2026-01-01T00:00:01Z");
}

#[tokio::test]
async fn events_are_kept_at_least_ten_minutes() {
    let mut config = Config::example();
    config.timing = Timing { event_retention_secs: 599, ..Timing::default() };
    assert!(Fake::start(config).await.is_err(), "the contract keeps events at least 10 minutes");
}

#[tokio::test]
async fn a_config_names_only_what_it_has() {
    let mut config = Config::example();
    config.tenants[0].templates.push("no-such".parse().unwrap());
    assert!(Fake::start(config).await.is_err());
    let mut config = Config::example();
    config.tokens[0].tenant = "nobody".into();
    assert!(Fake::start(config).await.is_err());
}
