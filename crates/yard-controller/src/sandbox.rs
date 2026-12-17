//! agent-sandbox's Sandbox objects, read and patched as untyped JSON (only a few fields matter).

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, DynamicObject, ListParams, Patch, PatchParams};
use kube::core::{ApiResource, GroupVersionKind};
use serde_json::{Value, json};

pub const REX_PORT: u16 = 7297;
pub const DECKHAND_PORT: u16 = 7298;

#[derive(Clone)]
pub struct Sandboxes {
    pub namespace: String,
    api: Api<DynamicObject>,
    pods: Api<Pod>,
}

/// What the controller and gateway need to know about one sandbox.
#[derive(Debug, Clone)]
pub struct Sandbox {
    pub name: String,
    pub running: bool,
    pub ready: bool,
    /// An unclaimed spare in a SandboxWarmPool.
    pub warm_spare: bool,
    pub annotations: std::collections::BTreeMap<String, String>,
}

impl Sandbox {
    fn from_object(o: &DynamicObject) -> Self {
        let mode = o.data["spec"]["operatingMode"].as_str().unwrap_or("Running");
        let ready = o.data["status"]["conditions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| c["type"] == "Ready" && c["status"] == "True");
        let warm_spare = o.metadata.owner_references.iter().flatten().any(|r| r.kind == "SandboxWarmPool");
        Sandbox {
            name: o.metadata.name.clone().unwrap_or_default(),
            running: mode == "Running",
            ready,
            warm_spare,
            annotations: o.metadata.annotations.clone().unwrap_or_default(),
        }
    }

    pub fn annotation(&self, key: &str) -> Option<&str> {
        self.annotations.get(key).map(String::as_str)
    }
}

impl Sandboxes {
    pub fn new(client: kube::Client, namespace: &str) -> Self {
        let gvk = GroupVersionKind::gvk("agents.x-k8s.io", "v1beta1", "Sandbox");
        let ar = ApiResource::from_gvk_with_plural(&gvk, "sandboxes");
        Sandboxes {
            namespace: namespace.to_string(),
            api: Api::namespaced_with(client.clone(), namespace, &ar),
            pods: Api::namespaced(client, namespace),
        }
    }

    pub async fn list(&self) -> anyhow::Result<Vec<Sandbox>> {
        Ok(self.api.list(&ListParams::default()).await?.items.iter().map(Sandbox::from_object).collect())
    }

    pub async fn get(&self, name: &str) -> anyhow::Result<Option<Sandbox>> {
        Ok(self.api.get_opt(name).await?.as_ref().map(Sandbox::from_object))
    }

    /// Sets operatingMode and merges annotations (a null value removes one).
    pub async fn set_mode(&self, name: &str, running: bool, annotations: Value) -> anyhow::Result<()> {
        let mode = if running { "Running" } else { "Suspended" };
        let patch = json!({ "metadata": { "annotations": annotations }, "spec": { "operatingMode": mode } });
        self.api.patch(name, &PatchParams::default(), &Patch::Merge(&patch)).await?;
        Ok(())
    }

    /// The sandbox's DNS name inside the cluster (agent-sandbox's headless Service).
    pub fn host(&self, name: &str) -> String {
        format!("{name}.{}.svc.cluster.local", self.namespace)
    }

    /// Waits for the sandbox's pod to be Ready and a port on it to accept connections. Uses the
    /// pod's IP from the API rather than DNS, whose negative answers are cached for a few seconds.
    pub async fn wait_port(&self, name: &str, port: u16, timeout: Duration) -> anyhow::Result<SocketAddr> {
        let start = Instant::now();
        loop {
            if let Some(pod) = self.pods.get_opt(name).await? {
                let status = pod.status.unwrap_or_default();
                let ready = status.conditions.unwrap_or_default().iter().any(|c| c.type_ == "Ready" && c.status == "True");
                let deleting = pod.metadata.deletion_timestamp.is_some();
                if let (true, false, Some(ip)) = (ready, deleting, status.pod_ip) {
                    let addr = SocketAddr::new(ip.parse()?, port);
                    if tokio::net::TcpStream::connect(addr).await.is_ok() {
                        return Ok(addr);
                    }
                }
            }
            if start.elapsed() > timeout {
                anyhow::bail!("{name} wasn't ready within {}s", timeout.as_secs());
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
}
