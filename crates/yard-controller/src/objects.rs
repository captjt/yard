//! What a sandbox has in Kubernetes, built from its record and its template: an agent-sandbox
//! `Sandbox` (its pod) while it's starting or ready, its home volume `home-<name>` while it has
//! one, and its files' Secret `yard-files.<name>`.
//!
//! Each carries only Yard's own keys: `yard.dev/sandbox` and `yard.dev/uid` (which incarnation of
//! the name it belongs to), and on the pod `yard.dev/role` and `yard.dev/template`, which the
//! network policies select on, and `yard.dev/egress-hosts`, which yard-egress reads. A client's
//! labels and annotations never reach any of them.

use std::{collections::BTreeMap, sync::OnceLock};

use k8s_openapi::{
    api::core::v1::{
        Capabilities, Container, ContainerPort, EmptyDirVolumeSource, EnvVar, ExecAction, HTTPGetAction, KeyToPath, LocalObjectReference, PersistentVolumeClaim,
        PersistentVolumeClaimSpec, PersistentVolumeClaimVolumeSource, PodSecurityContext, PodSpec, Probe, ResourceRequirements, SeccompProfile, Secret, SecretVolumeSource,
        SecurityContext, Toleration, Volume, VolumeMount, VolumeResourceRequirements,
    },
    apimachinery::pkg::{api::resource::Quantity, apis::meta::v1::ObjectMeta, util::intstr::IntOrString},
};
use kube::{
    api::{ApiResource, DynamicObject},
    core::GroupVersionKind,
};
use yard_types::{FileKey, Isolation, Revision, SandboxName};

use crate::crd::{YardSandbox, YardTemplateSpec};

pub const REX_PORT: u16 = 7297;
pub const DECKHAND_PORT: u16 = 7298;
/// The container Yard adds to every sandbox.
pub const DECKHAND: &str = "deckhand";

pub const SANDBOX_LABEL: &str = "yard.dev/sandbox";
pub const UID_LABEL: &str = "yard.dev/uid";
pub const ROLE_LABEL: &str = "yard.dev/role";
pub const TEMPLATE_LABEL: &str = "yard.dev/template";
pub const EGRESS_HOSTS: &str = "yard.dev/egress-hosts";
const REVISIONS: &str = "yard.dev/revisions";

/// What the controller needs to build a pod that isn't in a template.
#[derive(Debug, Clone)]
pub struct PodConfig {
    /// deckhand's image, which Yard adds to every sandbox.
    pub deckhand_image: String,
    pub deckhand_pull_policy: Option<String>,
    /// `http://yard-egress.<namespace>.svc.cluster.local:3128`: every container's way out.
    pub egress_proxy: String,
    /// Where sandboxes may run, beside the CPU their template names: the cluster's own labels.
    pub node_selector: BTreeMap<String, String>,
    pub tolerations: Vec<Toleration>,
    /// Secrets, by name, each tenant's namespace holds for pulling its templates' images.
    pub image_pull_secrets: Vec<String>,
}

static GVISOR: OnceLock<Option<String>> = OnceLock::new();

/// The `RuntimeClass` that runs a pod under gVisor, or `None` when the cluster has none, and a
/// template that needs it is left out. Set once, at start; `gvisor` until then.
pub fn gvisor_runtime_class() -> Option<&'static str> {
    GVISOR.get_or_init(|| Some("gvisor".into())).as_deref()
}

/// Sets [`gvisor_runtime_class`]: once, at start, before anything reads it.
pub fn offer_gvisor(class: Option<String>) {
    GVISOR.set(class).expect("gVisor's runtime class is set once, before it's read");
}

/// The node label Kubernetes gives each node's CPU.
pub const ARCH_LABEL: &str = "kubernetes.io/arch";

pub fn agent_sandbox_resource() -> ApiResource {
    ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk("agents.x-k8s.io", "v1beta1", "Sandbox"), "sandboxes")
}

pub fn pvc_name(name: &SandboxName) -> String {
    format!("home-{name}")
}

pub fn secret_name(name: &SandboxName) -> String {
    format!("yard-files.{name}")
}

fn labels(name: &SandboxName, uid: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(SANDBOX_LABEL.to_string(), name.to_string()), (UID_LABEL.to_string(), uid.to_string())])
}

/// Whether an object is this incarnation's.
pub fn is_own(meta: &ObjectMeta, uid: &str) -> bool {
    meta.labels.as_ref().and_then(|l| l.get(UID_LABEL)).is_some_and(|u| u == uid) || meta.annotations.as_ref().and_then(|a| a.get(UID_LABEL)).is_some_and(|u| u == uid)
}

pub fn pvc(name: &SandboxName, namespace: &str, uid: &str, t: &YardTemplateSpec) -> PersistentVolumeClaim {
    PersistentVolumeClaim {
        metadata: ObjectMeta { name: Some(pvc_name(name)), namespace: Some(namespace.into()), labels: Some(labels(name, uid)), ..ObjectMeta::default() },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".into()]),
            storage_class_name: t.volume.storage_class.clone(),
            resources: Some(VolumeResourceRequirements { requests: Some(BTreeMap::from([("storage".to_string(), Quantity(t.volume.size.clone()))])), limits: None }),
            ..PersistentVolumeClaimSpec::default()
        }),
        status: None,
    }
}

/// A sandbox's files, as its Secret holds them: the contents, and each one's revision.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Files {
    pub contents: BTreeMap<FileKey, Vec<u8>>,
    pub revisions: BTreeMap<FileKey, Revision>,
}

impl Files {
    pub fn from_secret(s: &Secret) -> Files {
        let contents = s.data.iter().flatten().filter_map(|(k, v)| Some((k.parse().ok()?, v.0.clone()))).collect();
        let revisions = s.metadata.annotations.as_ref().and_then(|a| a.get(REVISIONS)).and_then(|r| serde_json::from_str(r).ok()).unwrap_or_default();
        Files { contents, revisions }
    }

    pub fn to_secret(&self, name: &SandboxName, namespace: &str, uid: &str, resource_version: Option<String>) -> Secret {
        let annotations = BTreeMap::from([(UID_LABEL.to_string(), uid.to_string()), (REVISIONS.to_string(), serde_json::to_string(&self.revisions).expect("revisions are JSON"))]);
        Secret {
            metadata: ObjectMeta {
                name: Some(secret_name(name)),
                namespace: Some(namespace.into()),
                labels: Some(BTreeMap::from([(SANDBOX_LABEL.to_string(), name.to_string())])),
                annotations: Some(annotations),
                resource_version,
                ..ObjectMeta::default()
            },
            data: Some(self.contents.iter().map(|(k, v)| (k.to_string(), k8s_openapi::ByteString(v.clone()))).collect()),
            type_: Some("Opaque".into()),
            ..Secret::default()
        }
    }
}

fn env(name: &str, value: &str) -> EnvVar {
    EnvVar { name: name.into(), value: Some(value.into()), value_from: None }
}

/// Sets each, the last of a name winning, in the order first seen.
fn merge_env(sets: impl IntoIterator<Item = (String, String)>) -> Vec<EnvVar> {
    let mut out: Vec<EnvVar> = vec![];
    for (k, v) in sets {
        match out.iter_mut().find(|e| e.name == k) {
            Some(e) => e.value = Some(v),
            None => out.push(env(&k, &v)),
        }
    }
    out
}

fn locked_down() -> SecurityContext {
    SecurityContext { allow_privilege_escalation: Some(false), capabilities: Some(Capabilities { drop: Some(vec!["ALL".into()]), add: None }), ..SecurityContext::default() }
}

fn mount(name: &str, path: &str, read_only: bool) -> VolumeMount {
    VolumeMount { name: name.into(), mount_path: path.into(), read_only: read_only.then_some(true), ..VolumeMount::default() }
}

fn memory_dir(name: &str, size: &str) -> Volume {
    Volume {
        name: name.into(),
        empty_dir: Some(EmptyDirVolumeSource { medium: Some("Memory".into()), size_limit: Some(Quantity(size.into())), ..Default::default() }),
        ..Volume::default()
    }
}

/// The agent-sandbox `Sandbox` for a record: its pod, as the template says, with deckhand added.
pub fn sandbox(cfg: &PodConfig, record: &YardSandbox, t: &YardTemplateSpec) -> Result<DynamicObject, String> {
    let name: SandboxName = record.metadata.name.as_deref().unwrap_or_default().parse().map_err(|_| "a record's name is a sandbox name".to_string())?;
    let namespace = record.metadata.namespace.clone().unwrap_or_default();
    let uid = &record.status.uid;
    let runtime_class = match t.isolation {
        Isolation::Gvisor => Some(gvisor_runtime_class().ok_or("isolation gvisor isn't offered on this cluster")?.to_string()),
        Isolation::Runc => None,
        Isolation::Microvm => return Err("isolation microvm isn't offered on this cluster".into()),
    };

    let mut volumes = vec![
        Volume { name: "home".into(), persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource { claim_name: pvc_name(&name), read_only: None }), ..Volume::default() },
        memory_dir("run", "16Mi"),
    ];
    // gVisor gives each container its own view of a volume unless told it's shared in the pod.
    let mut annotations = BTreeMap::new();
    let mut shared = |vol: &str| {
        annotations.insert(format!("dev.gvisor.spec.mount.{vol}.share"), "pod".to_string());
        annotations.insert(format!("dev.gvisor.spec.mount.{vol}.type"), "tmpfs".to_string());
        annotations.insert(format!("dev.gvisor.spec.mount.{vol}.options"), "rw,rprivate".to_string());
    };
    shared("run");
    for d in &t.shared_dirs {
        shared(&d.name);
        volumes.push(memory_dir(&d.name, "64Mi"));
    }
    annotations.insert(EGRESS_HOSTS.to_string(), t.egress.hosts.join(","));

    let base_env = {
        let mut e = vec![("YARD_SANDBOX".to_string(), name.to_string())];
        if !cfg.egress_proxy.is_empty() {
            for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
                e.push((k.to_string(), cfg.egress_proxy.clone()));
            }
            for k in ["NO_PROXY", "no_proxy"] {
                e.push((k.to_string(), "localhost,127.0.0.1,::1".to_string()));
            }
        }
        e
    };

    let mut containers = vec![];
    for (i, c) in t.containers.iter().enumerate() {
        let mut mounts = vec![mount("home", "/home/agent", false), mount("run", "/run/rex", false)];
        for d in t.shared_dirs.iter().filter(|d| d.containers.contains(&c.name)) {
            mounts.push(mount(&d.name, &d.path, false));
        }
        // The files its slots name, and no others: a volume of its own, listing only those keys.
        let keys: Vec<&FileKey> = t.files.iter().filter(|s| s.containers.contains(&c.name)).map(|s| &s.key).collect();
        if !keys.is_empty() {
            let vol = format!("files-{i}");
            volumes.push(Volume {
                name: vol.clone(),
                secret: Some(SecretVolumeSource {
                    secret_name: Some(secret_name(&name)),
                    optional: Some(true),
                    default_mode: Some(0o440),
                    items: Some(keys.iter().map(|k| KeyToPath { key: k.to_string(), path: k.to_string(), ..Default::default() }).collect()),
                    ..Default::default()
                }),
                ..Volume::default()
            });
            mounts.push(mount(&vol, "/run/yard/files", true));
        }
        let template_env = c.env.iter().map(|e| (e.name.clone(), e.value.clone()));
        let client_env = record.spec.env.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        // Yard's own last, so neither a template nor a client can say it's another sandbox.
        let env = merge_env(base_env.iter().cloned().chain(template_env).chain(client_env).chain([("YARD_SANDBOX".to_string(), name.to_string())]));
        let is_rex = c.name == "rex";
        containers.push(Container {
            name: c.name.clone(),
            image: Some(c.image.clone()),
            image_pull_policy: c.image_pull_policy.clone(),
            command: (!c.command.is_empty()).then(|| c.command.clone()),
            args: (!c.args.is_empty()).then(|| c.args.clone()),
            env: Some(env),
            resources: c.resources.clone(),
            ports: is_rex.then(|| vec![ContainerPort { name: Some("rex".into()), container_port: REX_PORT as i32, ..ContainerPort::default() }]),
            readiness_probe: is_rex.then(|| Probe {
                exec: Some(ExecAction { command: Some(["rex", "--autostart=false", "-S", "unix:///run/rex/server.sock", "server", "status"].map(String::from).to_vec()) }),
                period_seconds: Some(2),
                timeout_seconds: Some(5),
                ..Probe::default()
            }),
            security_context: Some(locked_down()),
            volume_mounts: Some(mounts),
            ..Container::default()
        });
    }
    containers.push(Container {
        name: DECKHAND.into(),
        image: Some(cfg.deckhand_image.clone()),
        image_pull_policy: cfg.deckhand_pull_policy.clone(),
        command: Some(["/usr/bin/tini", "--", "/usr/local/bin/deckhand"].map(String::from).to_vec()),
        // The agents a task may name: the template's, and nothing a task says. The sandbox's uid,
        // so it refuses a call meant for another sandbox's pod. Its home is the sandbox's, whatever
        // its image says: the image has no account for the agent's uid.
        env: Some(merge_env(base_env.iter().cloned().chain([
            ("HOME".to_string(), "/home/agent".to_string()),
            ("DECKHAND_AGENTS".to_string(), t.capabilities.agents.iter().map(|a| a.as_str()).collect::<Vec<_>>().join(",")),
            ("YARD_SANDBOX_UID".to_string(), uid.clone()),
        ]))),
        ports: Some(vec![ContainerPort { name: Some("deckhand".into()), container_port: DECKHAND_PORT as i32, ..ContainerPort::default() }]),
        readiness_probe: Some(Probe {
            http_get: Some(HTTPGetAction { path: Some("/healthz".into()), port: IntOrString::Int(DECKHAND_PORT as i32), ..HTTPGetAction::default() }),
            period_seconds: Some(2),
            ..Probe::default()
        }),
        // A deckhand that doesn't answer counts as busy, so a hung one would hold its sandbox up
        // for good: Kubernetes restarts it. `/livez` never asks Rex, so a Rex that's down or still
        // starting doesn't get deckhand restarted, nor a start failed for a crash loop. deckhand's
        // restarts aren't the sandbox's (see `restarts`).
        liveness_probe: Some(Probe {
            http_get: Some(HTTPGetAction { path: Some("/livez".into()), port: IntOrString::Int(DECKHAND_PORT as i32), ..HTTPGetAction::default() }),
            initial_delay_seconds: Some(5),
            period_seconds: Some(10),
            timeout_seconds: Some(3),
            failure_threshold: Some(3),
            ..Probe::default()
        }),
        resources: Some(ResourceRequirements {
            requests: Some(BTreeMap::from([("cpu".to_string(), Quantity("10m".into())), ("memory".to_string(), Quantity("32Mi".into()))])),
            limits: Some(BTreeMap::from([("memory".to_string(), Quantity("128Mi".into()))])),
            ..ResourceRequirements::default()
        }),
        security_context: Some(locked_down()),
        volume_mounts: Some(vec![mount("home", "/home/agent", false), mount("run", "/run/rex", false)]),
        ..Container::default()
    });

    // The CPU the template names is what its sandboxes have: they run only on such nodes.
    let mut node_selector = cfg.node_selector.clone();
    node_selector.insert(ARCH_LABEL.into(), t.capabilities.arch.clone());
    let pod = PodSpec {
        runtime_class_name: runtime_class,
        node_selector: Some(node_selector),
        tolerations: Some(cfg.tolerations.clone()).filter(|t| !t.is_empty()),
        image_pull_secrets: Some(cfg.image_pull_secrets.iter().map(|n| LocalObjectReference { name: n.clone() }).collect::<Vec<_>>()).filter(|s| !s.is_empty()),
        automount_service_account_token: Some(false),
        enable_service_links: Some(false),
        termination_grace_period_seconds: Some(t.stop_grace() as i64),
        security_context: Some(PodSecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(1000),
            run_as_group: Some(1000),
            fs_group: Some(1000),
            seccomp_profile: Some(SeccompProfile { type_: "RuntimeDefault".into(), ..SeccompProfile::default() }),
            ..PodSecurityContext::default()
        }),
        containers,
        volumes: Some(volumes),
        ..PodSpec::default()
    };
    let mut pod_labels = labels(&name, uid);
    pod_labels.insert(ROLE_LABEL.into(), "sandbox".into());
    pod_labels.insert(TEMPLATE_LABEL.into(), record.spec.template.to_string());

    let mut obj = DynamicObject::new(name.as_str(), &agent_sandbox_resource()).within(&namespace);
    obj.metadata.labels = Some(labels(&name, uid));
    obj.data = serde_json::json!({
        "spec": {
            "operatingMode": "Running",
            "podTemplate": {"metadata": {"labels": pod_labels, "annotations": annotations}, "spec": pod},
        }
    });
    Ok(obj)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::{YardSandboxSpec, YardSandboxStatus};

    fn template() -> YardTemplateSpec {
        serde_json::from_value(serde_json::json!({
            "capabilities": {"os": "linux", "arch": "arm64"}, "isolation": "gvisor", "max": 2,
            "containers": [
                {"name": "rex", "image": "yard-base:dev", "env": [{"name": "NO_PROXY", "value": "localhost,echo.svc"}]},
                {"name": "helper", "image": "helper:dev"},
            ],
            "volume": {"size": "1Gi"},
            "files": [{"key": "token", "containers": ["rex"]}, {"key": "seed", "containers": ["helper"]}, {"key": "both", "containers": ["rex", "helper"]}],
            "shared_dirs": [{"name": "spool", "path": "/run/spool", "containers": ["rex", "helper"]}],
            "egress": {"hosts": ["api.anthropic.com", ".github.com"], "services": [{"namespace": "tools", "selector": {"app": "echo"}, "port": 8080}]},
        }))
        .unwrap()
    }

    fn record(name: &str) -> YardSandbox {
        let spec: YardSandboxSpec = serde_json::from_value(serde_json::json!({
            "template": "t",
            "labels": {"app": "echo", "yard-team": "x"},
            "annotations": {"note": "a client's"},
            "env": {"FOO": "bar", "YARD_SANDBOX": "someone-else"},
        }))
        .unwrap();
        let now = crate::store::now();
        let status = YardSandboxStatus {
            uid: "u1".into(),
            revision: crate::store::new_revision(),
            phase: yard_types::Phase::Starting,
            reason: None,
            message: None,
            generation: 1,
            repos: Default::default(),
            volume: yard_types::VolumeState::Kept,
            volume_bound: false,
            files: vec![],
            queued_at: None,
            created_at: now,
            phase_at: now,
            ready_at: None,
            active_at: None,
            pod_uid: None,
        };
        YardSandbox::new(name, "tenant", spec, status)
    }

    fn cfg() -> PodConfig {
        PodConfig {
            deckhand_image: "yard-base:dev".into(),
            deckhand_pull_policy: None,
            egress_proxy: "http://yard-egress.yard-system.svc.cluster.local:3128".into(),
            node_selector: BTreeMap::new(),
            tolerations: vec![],
            image_pull_secrets: vec![],
        }
    }

    fn pod_of(obj: &DynamicObject) -> (serde_json::Value, PodSpec) {
        let t = obj.data["spec"]["podTemplate"].clone();
        (t["metadata"].clone(), serde_json::from_value(t["spec"].clone()).unwrap())
    }

    #[test]
    fn a_clients_labels_and_annotations_never_reach_kubernetes_objects() {
        let r = record("s1");
        let obj = sandbox(&cfg(), &r, &template()).unwrap();
        let (meta, _) = pod_of(&obj);
        let keys = |v: &serde_json::Value| v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
        let mut all = keys(&meta["labels"]);
        all.extend(keys(&meta["annotations"]));
        all.extend(obj.metadata.labels.clone().unwrap().into_keys());
        all.extend(pvc(&"s1".parse().unwrap(), "tenant", "u1", &template()).metadata.labels.unwrap().into_keys());
        all.extend(Files::default().to_secret(&"s1".parse().unwrap(), "tenant", "u1", None).metadata.labels.unwrap().into_keys());
        for k in &all {
            assert!(k.starts_with("yard.dev/") || k.starts_with("dev.gvisor.spec.mount."), "{k} isn't Yard's own");
        }
        assert!(!serde_json::to_string(&obj).unwrap().contains("a client's"));
        assert_eq!(meta["labels"][TEMPLATE_LABEL], "t");
        assert_eq!(meta["annotations"][EGRESS_HOSTS], "api.anthropic.com,.github.com");
    }

    #[test]
    fn each_container_sees_only_the_files_its_slots_name() {
        let obj = sandbox(&cfg(), &record("s1"), &template()).unwrap();
        let (_, pod) = pod_of(&obj);
        let volumes = pod.volumes.unwrap();
        let keys_of = |container: &str| -> Vec<String> {
            let c = pod.containers.iter().find(|c| c.name == container).unwrap();
            let Some(m) = c.volume_mounts.as_ref().unwrap().iter().find(|m| m.mount_path == "/run/yard/files") else { return vec![] };
            assert_eq!(m.read_only, Some(true));
            let v = volumes.iter().find(|v| v.name == m.name).unwrap().secret.clone().unwrap();
            assert_eq!(v.secret_name.as_deref(), Some("yard-files.s1"));
            v.items.unwrap().into_iter().map(|i| i.key).collect()
        };
        assert_eq!(keys_of("rex"), ["token", "both"]);
        assert_eq!(keys_of("helper"), ["seed", "both"]);
        assert!(keys_of("deckhand").is_empty());
    }

    #[test]
    fn sandboxes_run_on_their_templates_cpu_and_where_the_cluster_says() {
        let mut cfg = cfg();
        cfg.node_selector.insert("pool".into(), "sandboxes".into());
        cfg.tolerations.push(Toleration { key: Some("yard.dev/sandboxes".into()), operator: Some("Exists".into()), effect: Some("NoSchedule".into()), ..Toleration::default() });
        cfg.image_pull_secrets.push("registry".into());
        let (_, pod) = pod_of(&sandbox(&cfg, &record("s1"), &template()).unwrap());
        let selector = pod.node_selector.unwrap();
        assert_eq!(selector.get(ARCH_LABEL).map(String::as_str), Some("arm64"));
        assert_eq!(selector.get("pool").map(String::as_str), Some("sandboxes"));
        assert_eq!(pod.tolerations.unwrap()[0].key.as_deref(), Some("yard.dev/sandboxes"));
        assert_eq!(pod.image_pull_secrets.unwrap()[0].name, "registry");
        // Nothing to tolerate or pull with: none listed.
        let (_, pod) = pod_of(&sandbox(&self::cfg(), &record("s1"), &template()).unwrap());
        assert_eq!((pod.tolerations, pod.image_pull_secrets), (None, None));
    }

    #[test]
    fn pods_run_locked_down_as_uid_1000_without_a_service_account_token() {
        let obj = sandbox(&cfg(), &record("s1"), &template()).unwrap();
        let (meta, pod) = pod_of(&obj);
        assert_eq!(pod.automount_service_account_token, Some(false));
        assert_eq!(pod.runtime_class_name.as_deref(), Some("gvisor"));
        let sc = pod.security_context.unwrap();
        assert_eq!((sc.run_as_user, sc.run_as_group, sc.run_as_non_root), (Some(1000), Some(1000), Some(true)));
        assert_eq!(sc.seccomp_profile.as_ref().map(|p| p.type_.as_str()), Some("RuntimeDefault"));
        for c in &pod.containers {
            let s = c.security_context.as_ref().unwrap();
            assert_eq!(s.allow_privilege_escalation, Some(false), "{}", c.name);
        }
        assert_eq!(pod.termination_grace_period_seconds, Some(60));
        assert_eq!(meta["annotations"]["dev.gvisor.spec.mount.spool.share"], "pod");
        // A client's env can't rename the sandbox; a template's NO_PROXY wins over Yard's.
        let rex = &pod.containers[0];
        let get = |k: &str| rex.env.as_ref().unwrap().iter().find(|e| e.name == k).and_then(|e| e.value.clone());
        assert_eq!(get("YARD_SANDBOX").as_deref(), Some("s1"));
        assert_eq!(get("FOO").as_deref(), Some("bar"));
        assert_eq!(get("NO_PROXY").as_deref(), Some("localhost,echo.svc"));
        assert_eq!(get("https_proxy").as_deref(), Some("http://yard-egress.yard-system.svc.cluster.local:3128"));
    }

    #[test]
    fn deckhand_runs_as_the_agent_in_the_sandboxs_home_whatever_its_image() {
        let (_, pod) = pod_of(&sandbox(&cfg(), &record("s1"), &template()).unwrap());
        let deckhand = pod.containers.iter().find(|c| c.name == DECKHAND).unwrap();
        let home = deckhand.env.as_ref().unwrap().iter().find(|e| e.name == "HOME").and_then(|e| e.value.clone());
        assert_eq!(home.as_deref(), Some("/home/agent"));
        assert!(deckhand.volume_mounts.as_ref().unwrap().iter().any(|m| m.name == "home" && m.mount_path == "/home/agent"));
        // The pod's uid, not the image's user; no account token.
        assert_eq!(deckhand.security_context.as_ref().unwrap().run_as_user, None);
        assert_eq!(pod.security_context.as_ref().unwrap().run_as_user, Some(1000));
        assert_eq!(pod.automount_service_account_token, Some(false));
    }

    #[test]
    fn a_hung_deckhand_is_restarted_but_never_for_rex() {
        let obj = sandbox(&cfg(), &record("s1"), &template()).unwrap();
        let (_, pod) = pod_of(&obj);
        let deckhand = pod.containers.iter().find(|c| c.name == DECKHAND).unwrap();
        let live = deckhand.liveness_probe.as_ref().and_then(|p| p.http_get.as_ref()).and_then(|h| h.path.as_deref());
        assert_eq!(live, Some("/livez"), "the liveness probe asks deckhand alone; /healthz asks Rex");
        // Only deckhand is restarted by a probe: Rex's container has none.
        assert!(pod.containers.iter().filter(|c| c.name != DECKHAND).all(|c| c.liveness_probe.is_none()));
    }

    #[test]
    fn a_63_character_name_fits_every_object() {
        let name = format!("a{}", "b".repeat(62));
        let obj = sandbox(&cfg(), &record(&name), &template()).unwrap();
        let (_, pod) = pod_of(&obj);
        // Volume names are DNS labels (63 at most); names of objects are subdomains (253).
        for v in pod.volumes.unwrap() {
            assert!(v.name.len() <= 63, "{}", v.name);
        }
        let n: SandboxName = name.parse().unwrap();
        assert!(pvc_name(&n).len() <= 253 && secret_name(&n).len() <= 253);
        for v in obj.metadata.labels.unwrap().values() {
            assert!(v.len() <= 63);
        }
    }
}
