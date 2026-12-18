//! One controller at a time: a Lease (`yard-controller` in Yard's namespace) held before it
//! serves, renewed every few seconds, and exit the moment it can't be. The Deployment also runs
//! one replica with `Recreate`; the Lease is what makes two impossible, even for a moment.

use std::time::Duration;

use anyhow::Context as _;
use k8s_openapi::{
    api::coordination::v1::{Lease, LeaseSpec},
    apimachinery::pkg::apis::meta::v1::{MicroTime, ObjectMeta},
    jiff::Timestamp,
};
use kube::{Api, api::PostParams};
use serde_json::json;

use crate::ctl::log;

const NAME: &str = "yard-controller";
const DURATION: i32 = 15;
const RENEW: Duration = Duration::from_secs(5);

fn held_by_other(l: &Lease, me: &str) -> Option<String> {
    let spec = l.spec.as_ref()?;
    let holder = spec.holder_identity.clone().filter(|h| !h.is_empty() && h != me)?;
    let renewed = spec.renew_time.as_ref().map(|t| t.0)?;
    let lasts = spec.lease_duration_seconds.unwrap_or(DURATION) as i64;
    (Timestamp::now().duration_since(renewed).as_secs() < lasts).then_some(holder)
}

fn mine(me: &str, transitions: i32) -> LeaseSpec {
    let now = MicroTime(Timestamp::now());
    LeaseSpec {
        holder_identity: Some(me.into()),
        lease_duration_seconds: Some(DURATION),
        acquire_time: Some(now.clone()),
        renew_time: Some(now),
        lease_transitions: Some(transitions),
        ..LeaseSpec::default()
    }
}

/// Gives the Lease back, so the next controller needn't wait for it to lapse. Best effort: if it
/// can't, the Lease lapses on its own.
pub async fn release(client: kube::Client, namespace: &str, me: &str) {
    let api: Api<Lease> = Api::namespaced(client, namespace);
    let Ok(mut l) = api.get(NAME).await else { return };
    let Some(spec) = l.spec.as_mut().filter(|s| s.holder_identity.as_deref() == Some(me)) else { return };
    spec.holder_identity = None;
    spec.renew_time = None;
    match api.replace(NAME, &PostParams::default(), &l).await {
        Ok(_) => log("gave the Lease back", json!({})),
        Err(e) => log("couldn't give the Lease back; it lapses on its own", json!({"error": e.to_string()})),
    }
}

/// Waits until it holds the Lease, then keeps it in the background: the process exits if a
/// renewal fails for longer than the Lease lasts.
pub async fn hold(client: kube::Client, namespace: &str, me: &str) -> anyhow::Result<()> {
    let api: Api<Lease> = Api::namespaced(client, namespace);
    loop {
        match api.get_opt(NAME).await.context("reading the Lease")? {
            None => {
                let lease = Lease { metadata: ObjectMeta { name: Some(NAME.into()), ..ObjectMeta::default() }, spec: Some(mine(me, 0)) };
                match api.create(&PostParams::default(), &lease).await {
                    Ok(_) => break,
                    Err(kube::Error::Api(s)) if s.is_already_exists() => continue,
                    Err(e) => return Err(e).context("making the Lease"),
                }
            }
            Some(l) => match held_by_other(&l, me) {
                Some(holder) => {
                    log("waiting for the Lease", json!({"holder": holder}));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                None => {
                    let transitions = l.spec.as_ref().and_then(|s| s.lease_transitions).unwrap_or(0) + 1;
                    let lease = Lease { metadata: l.metadata.clone(), spec: Some(mine(me, transitions)) };
                    match api.replace(NAME, &PostParams::default(), &lease).await {
                        Ok(_) => break,
                        Err(kube::Error::Api(s)) if s.is_conflict() => continue,
                        Err(e) => return Err(e).context("taking the Lease"),
                    }
                }
            },
        }
    }
    log("holding the Lease", json!({"holder": me}));
    let me = me.to_string();
    tokio::spawn(async move {
        let mut last = tokio::time::Instant::now();
        loop {
            tokio::time::sleep(RENEW).await;
            let renewed = async {
                let mut l = api.get(NAME).await?;
                if l.spec.as_ref().and_then(|s| s.holder_identity.as_deref()) != Some(me.as_str()) {
                    return Ok::<bool, kube::Error>(false);
                }
                if let Some(s) = l.spec.as_mut() {
                    s.renew_time = Some(MicroTime(Timestamp::now()));
                }
                api.replace(NAME, &PostParams::default(), &l).await.map(|_| true)
            }
            .await;
            match renewed {
                Ok(true) => last = tokio::time::Instant::now(),
                Ok(false) => {
                    log("lost the Lease to another controller; stopping", json!({}));
                    std::process::exit(1);
                }
                Err(e) if last.elapsed() > Duration::from_secs(DURATION as u64 - 3) => {
                    log("couldn't renew the Lease; stopping", json!({"error": e.to_string()}));
                    std::process::exit(1);
                }
                Err(_) => {}
            }
        }
    });
    Ok(())
}
