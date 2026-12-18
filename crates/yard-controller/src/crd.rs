//! Yard's own Kubernetes objects (`yard.dev/v1alpha1`): `YardTemplate` and `YardTenant`, which the
//! operator applies, and `YardSandbox` and `YardTask`, the records of one sandbox and one task,
//! which only the controller writes.
//!
//! Their definitions are generated from these types (`yard-controller crds`) and checked in at
//! the chart's `crds/` folder; a test fails when the two differ.
//!
//! A client's labels and annotations live in the `YardSandbox`'s spec and nowhere else: never on a
//! pod, a `Sandbox`, a Secret or a volume, where a policy's selector could match them. File
//! contents live only in the sandbox's Secret.

use std::collections::BTreeMap;

use k8s_openapi::{
    api::core::v1::ResourceRequirements,
    apiextensions_apiserver::pkg::apis::apiextensions::v1::{
        CustomResourceColumnDefinition, CustomResourceDefinition, CustomResourceDefinitionNames, CustomResourceDefinitionSpec, CustomResourceDefinitionVersion,
        CustomResourceValidation, JSONSchemaProps,
    },
    apimachinery::pkg::apis::meta::v1::ObjectMeta,
};
use kube::{CustomResource, CustomResourceExt, Resource};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use yard_types::{
    AgentName, Annotations, BundleHead, Capabilities, DEFAULT_START_TIMEOUT, Duration, Env, FileSlot, FileStatus, GitRef, IdleOverrides, IdleProbe, Isolation, Labels, Limit,
    Phase, RepoName, Revision, SandboxName, TaskPhase, Template, TemplateIdle, TemplateName, Time, VolumeState,
};

pub const GROUP: &str = "yard.dev";
pub const VERSION: &str = "v1alpha1";

/// The finalizer on every `YardSandbox`: a `kubectl delete` lets the controller remove what the
/// sandbox had, and tell its watchers, before the record goes.
pub const FINALIZER: &str = "yard.dev/cleanup";

/// A template: what its sandboxes run, and the limits a tenant has with it. Cluster-wide; the
/// operator applies it.
#[derive(CustomResource, Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(group = "yard.dev", version = "v1alpha1", kind = "YardTemplate", shortname = "ytemplate", doc = "A Yard template, applied by the operator.")]
#[kube(printcolumn = r#"{"name":"Isolation","type":"string","jsonPath":".spec.isolation"}"#)]
#[kube(printcolumn = r#"{"name":"Max","type":"integer","jsonPath":".spec.max"}"#)]
#[serde(deny_unknown_fields)]
pub struct YardTemplateSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub capabilities: Capabilities,
    pub isolation: Isolation,
    /// A tenant's sandboxes of this template at once: those `starting`, `ready` or `paused`.
    pub max: u32,
    /// How long a start may take before the sandbox is `failed`. Default 5m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_timeout: Option<Duration>,
    #[serde(default)]
    pub idle: IdleSpec,
    /// Whether its sandboxes take tasks. Default true.
    #[serde(default = "yes")]
    pub tasks: bool,
    /// File slots: each is mounted read only at `/run/yard/files/<key>` in the containers it
    /// names, and in no other.
    #[serde(default)]
    pub files: Vec<FileSlot>,
    /// The containers of its pod. `rex` is required; Yard adds `deckhand`. All run as uid 1000
    /// with the home volume at `/home/agent`.
    pub containers: Vec<ContainerSpec>,
    pub volume: VolumeSpec,
    /// In-memory folders shared between containers (Rex's socket folder, `/run/rex`, is always
    /// one). Yard adds gVisor's mount hints for each.
    #[serde(default)]
    pub shared_dirs: Vec<SharedDir>,
    #[serde(default)]
    pub egress: Egress,
    /// How long a pod has to stop when it's paused, released or deleted: every container gets
    /// SIGTERM first. Default 60s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_grace: Option<Duration>,
}

fn yes() -> bool {
    true
}

/// A template's idle rules; a sandbox's spec can override each.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdleSpec {
    /// Default 15m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Limit>,
    /// Default: the same as `after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_after: Option<Limit>,
    /// Default 24h.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_after: Option<Limit>,
    /// Rex client names that aren't people: a client by one of them doesn't keep a sandbox up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore_clients: Vec<String>,
    /// Programs in the pod that deckhand asks too, at `http://127.0.0.1:<port><path>` (IPv4 only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<IdleProbe>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    /// `Always`, `IfNotPresent` or `Never`, as Kubernetes has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_pull_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Plain values only: secrets are file slots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

/// The home volume: one per sandbox, kept while it's paused or released.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VolumeSpec {
    /// A Kubernetes quantity (`2Gi`).
    pub size: String,
    /// The cluster's default when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_class: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SharedDir {
    /// The volume's name in the pod.
    pub name: String,
    pub path: String,
    /// The containers that see it.
    pub containers: Vec<String>,
}

/// Where a sandbox of the template may reach. Nothing else: no other sandbox, and not Yard.
/// Read when a sandbox starts, so a change reaches a running sandbox at its next start.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Egress {
    /// Hosts reached through yard-egress, by HTTPS (`api.anthropic.com`, or `.github.com` for it
    /// and every name under it).
    #[serde(default)]
    pub hosts: Vec<String>,
    /// Pods in the cluster reached directly, each by namespace and labels, with a port: one
    /// network policy rule each. A sandbox reaches them through a Service's name, which must be in
    /// the container's `NO_PROXY` (the template's own env) so it doesn't go to yard-egress.
    #[serde(default)]
    pub services: Vec<ServiceRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServiceRule {
    pub namespace: String,
    /// The pods' labels.
    pub selector: BTreeMap<String, String>,
    pub port: u16,
}

impl YardTemplateSpec {
    pub fn start_timeout(&self) -> Duration {
        self.start_timeout.unwrap_or(DEFAULT_START_TIMEOUT)
    }

    pub fn stop_grace(&self) -> u64 {
        self.stop_grace.map_or(60, |d| d.secs())
    }

    pub fn idle(&self) -> TemplateIdle {
        let after = self.idle.after.unwrap_or(Limit::After(Duration::from_secs(15 * 60).expect("15m")));
        TemplateIdle {
            after,
            waiting_after: self.idle.waiting_after.unwrap_or(after),
            release_after: self.idle.release_after.unwrap_or(Limit::After(Duration::from_secs(86_400).expect("1d"))),
            ignore_clients: self.idle.ignore_clients.clone(),
            probes: self.idle.probes.clone(),
        }
    }

    /// As the API shows it.
    pub fn view(&self, name: &TemplateName) -> Template {
        Template {
            name: name.clone(),
            description: self.description.clone(),
            capabilities: self.capabilities.clone(),
            isolation: self.isolation,
            max: self.max,
            start_timeout: self.start_timeout(),
            idle: self.idle(),
            tasks: self.tasks,
            files: self.files.clone(),
        }
    }

    /// What's wrong with it, if anything: a template the controller can't build a pod from is
    /// left out, and the reason logged.
    pub fn problem(&self) -> Option<String> {
        if self.isolation == Isolation::Microvm {
            return Some("isolation microvm isn't offered on this cluster".into());
        }
        if self.isolation == Isolation::Gvisor && crate::objects::gvisor_runtime_class().is_none() {
            return Some("isolation gvisor isn't offered on this cluster".into());
        }
        if !["amd64", "arm64"].contains(&self.capabilities.arch.as_str()) {
            return Some(format!("arch {} isn't amd64 or arm64", self.capabilities.arch));
        }
        if !self.containers.iter().any(|c| c.name == "rex") {
            return Some("it has no container named rex".into());
        }
        if self.containers.iter().any(|c| c.name == "deckhand") {
            return Some("deckhand is Yard's to add".into());
        }
        if let Err(e) = self.idle().validate() {
            return Some(e.to_string());
        }
        let names: Vec<&str> = self.containers.iter().map(|c| c.name.as_str()).collect();
        for slot in &self.files {
            if let Some(c) = slot.containers.iter().find(|c| !names.contains(&c.as_str())) {
                return Some(format!("file slot {} names container {c}, which it doesn't have", slot.key));
            }
        }
        for d in &self.shared_dirs {
            if d.name == "home" || d.name == "run" || d.name.starts_with("files") {
                return Some(format!("shared dir {} takes a name Yard uses", d.name));
            }
        }
        None
    }
}

/// The templates a tenant may use. Cluster-wide, named after the tenant's namespace; the operator
/// applies it.
#[derive(CustomResource, Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(group = "yard.dev", version = "v1alpha1", kind = "YardTenant", shortname = "ytenant", doc = "A Yard tenant: its namespace, and the templates it may use.")]
#[serde(deny_unknown_fields)]
pub struct YardTenantSpec {
    #[serde(default)]
    pub templates: Vec<TemplateName>,
}

/// The record of one sandbox: what was asked for, and where it is. Only the controller writes
/// it, and it writes the whole object at once (there's no status subresource), comparing
/// `resourceVersion`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YardSandbox {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "apiVersion")]
    pub api_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub metadata: ObjectMeta,
    pub spec: YardSandboxSpec,
    pub status: YardSandboxStatus,
}

/// As the client sent it, without its files (their contents are in the sandbox's Secret).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct YardSandboxSpec {
    pub template: TemplateName,
    #[serde(default, skip_serializing_if = "Labels::is_empty")]
    pub labels: Labels,
    #[serde(default, skip_serializing_if = "Annotations::is_empty")]
    pub annotations: Annotations,
    #[serde(default, skip_serializing_if = "Env::is_empty")]
    pub env: Env,
    #[serde(default, skip_serializing_if = "IdleOverrides::is_empty")]
    pub idle: IdleOverrides,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<Limit>,
}

/// Where it is. Every deadline is worked out from the times here, so a restart keeps them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct YardSandboxStatus {
    /// Yard's own, new each time the name is made.
    pub uid: String,
    pub revision: Revision,
    pub phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub generation: u64,
    pub volume: VolumeState,
    /// Its volume was bound at least once: a failed start keeps it only then.
    #[serde(default)]
    pub volume_bound: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileStatus>,
    /// When it joined its queue: a queue is in this order, then by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<Time>,
    pub created_at: Time,
    pub phase_at: Time,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_at: Option<Time>,
    /// The last activity seen through the gateway or from deckhand, written at most once a
    /// minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_at: Option<Time>,
    /// The pod it was ready on: another pod is a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_uid: Option<String>,
    /// The repositories put in it, with the refs their last bundle carried.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub repos: BTreeMap<RepoName, Vec<BundleHead>>,
}

impl Resource for YardSandbox {
    type DynamicType = ();
    type Scope = k8s_openapi::NamespaceResourceScope;

    fn kind(_: &()) -> std::borrow::Cow<'_, str> {
        "YardSandbox".into()
    }
    fn group(_: &()) -> std::borrow::Cow<'_, str> {
        GROUP.into()
    }
    fn version(_: &()) -> std::borrow::Cow<'_, str> {
        VERSION.into()
    }
    fn plural(_: &()) -> std::borrow::Cow<'_, str> {
        "yardsandboxes".into()
    }
    fn meta(&self) -> &ObjectMeta {
        &self.metadata
    }
    fn meta_mut(&mut self) -> &mut ObjectMeta {
        &mut self.metadata
    }
}

impl YardSandbox {
    pub fn new(name: &str, namespace: &str, spec: YardSandboxSpec, status: YardSandboxStatus) -> Self {
        YardSandbox {
            api_version: Some(format!("{GROUP}/{VERSION}")),
            kind: Some("YardSandbox".into()),
            metadata: ObjectMeta { name: Some(name.into()), namespace: Some(namespace.into()), finalizers: Some(vec![FINALIZER.into()]), ..ObjectMeta::default() },
            spec,
            status,
        }
    }
}

/// The record of one task: what was asked for, and where it is. As with `YardSandbox`, only the
/// controller writes it, whole, comparing `resourceVersion`. It outlives its sandbox's record: a
/// finished task is kept 7 days.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YardTask {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(rename = "apiVersion")]
    pub api_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub metadata: ObjectMeta,
    pub spec: YardTaskSpec,
    pub status: YardTaskStatus,
}

/// As the client sent it, without `create` (used once, to make the sandbox, and never compared).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct YardTaskSpec {
    pub sandbox: SandboxName,
    pub agent: AgentName,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoName>,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<GitRef>,
    #[serde(default, skip_serializing_if = "Labels::is_empty")]
    pub labels: Labels,
}

/// Where it is. A delivered task's `generation` is its sandbox's when it was delivered, or when it
/// was carried, waiting, across a restart: `done` is only ever said within one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct YardTaskStatus {
    /// Yard's own, new each time the ID is used.
    pub uid: String,
    pub sandbox_uid: String,
    pub phase: TaskPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    pub created_at: Time,
    pub phase_at: Time,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<Time>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<Time>,
    /// The agent was seen working in this pod: back at an empty prompt, it's done.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seen_working: bool,
    /// Canceled while its agent couldn't be reached: deckhand is told to interrupt it at its
    /// sandbox's next start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupt_pending: bool,
}

impl Resource for YardTask {
    type DynamicType = ();
    type Scope = k8s_openapi::NamespaceResourceScope;

    fn kind(_: &()) -> std::borrow::Cow<'_, str> {
        "YardTask".into()
    }
    fn group(_: &()) -> std::borrow::Cow<'_, str> {
        GROUP.into()
    }
    fn version(_: &()) -> std::borrow::Cow<'_, str> {
        VERSION.into()
    }
    fn plural(_: &()) -> std::borrow::Cow<'_, str> {
        "yardtasks".into()
    }
    fn meta(&self) -> &ObjectMeta {
        &self.metadata
    }
    fn meta_mut(&mut self) -> &mut ObjectMeta {
        &mut self.metadata
    }
}

impl YardTask {
    pub fn new(name: &str, namespace: &str, spec: YardTaskSpec, status: YardTaskStatus) -> Self {
        YardTask {
            api_version: Some(format!("{GROUP}/{VERSION}")),
            kind: Some("YardTask".into()),
            metadata: ObjectMeta { name: Some(name.into()), namespace: Some(namespace.into()), finalizers: Some(vec![FINALIZER.into()]), ..ObjectMeta::default() },
            spec,
            status,
        }
    }
}

/// An object's schema as a CRD holds it: every subschema inline, and structural.
fn schema<T: JsonSchema>() -> JSONSchemaProps {
    let generator = schemars::generate::SchemaSettings::openapi3()
        .with(|s| {
            s.inline_subschemas = true;
            s.meta_schema = None;
        })
        .with_transform(schemars::transform::RecursiveTransform(kube::core::schema::StructuralSchemaRewriter))
        .into_generator();
    let mut schema = serde_json::to_value(generator.into_root_schema_for::<T>()).expect("a schema is JSON");
    for_kubernetes(&mut schema);
    serde_json::from_value(schema).expect("a schema is a JSONSchemaProps")
}

/// What Kubernetes refuses in a CRD's schema, made into what it takes: a map's key pattern goes
/// (its values' schema stays, as `additionalProperties`), and so do number formats it doesn't
/// know, and patterns its regular expressions can't read (lookaround: Go's have none). The API
/// still checks every key and value; the CRD only keeps out what isn't the shape.
fn for_kubernetes(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(o) => {
            if let Some(serde_json::Value::Object(patterns)) = o.remove("patternProperties")
                && let Some((_, values)) = patterns.into_iter().next()
            {
                o.insert("additionalProperties".into(), values);
            }
            o.remove("propertyNames");
            if o.get("pattern").and_then(|p| p.as_str()).is_some_and(|p| ["(?!", "(?=", "(?<"].iter().any(|l| p.contains(l))) {
                o.remove("pattern");
            }
            if o.get("format").and_then(|f| f.as_str()).is_some_and(|f| f.starts_with("uint")) {
                o.remove("format");
            }
            o.values_mut().for_each(for_kubernetes);
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(for_kubernetes),
        _ => {}
    }
}

/// The definition of a record only the controller writes: a hand-written root holding `spec` and
/// `status` (no status subresource, so both are one write).
fn record_crd(
    kind: &str,
    plural: &str,
    short: &str,
    description: &str,
    spec: JSONSchemaProps,
    status: JSONSchemaProps,
    columns: Vec<CustomResourceColumnDefinition>,
) -> CustomResourceDefinition {
    let mut root =
        JSONSchemaProps { type_: Some("object".into()), description: Some(description.into()), required: Some(vec!["spec".into(), "status".into()]), ..JSONSchemaProps::default() };
    root.properties = Some(BTreeMap::from([("spec".to_string(), spec), ("status".to_string(), status)]));
    CustomResourceDefinition {
        metadata: ObjectMeta { name: Some(format!("{plural}.{GROUP}")), ..ObjectMeta::default() },
        spec: CustomResourceDefinitionSpec {
            group: GROUP.into(),
            names: CustomResourceDefinitionNames {
                kind: kind.into(),
                plural: plural.into(),
                singular: Some(kind.to_lowercase()),
                short_names: Some(vec![short.into()]),
                ..Default::default()
            },
            scope: "Namespaced".into(),
            versions: vec![CustomResourceDefinitionVersion {
                name: VERSION.into(),
                served: true,
                storage: true,
                schema: Some(CustomResourceValidation { open_api_v3_schema: Some(root) }),
                additional_printer_columns: Some(columns),
                ..Default::default()
            }],
            ..Default::default()
        },
        status: None,
    }
}

fn column(name: &str, type_: &str, path: &str) -> CustomResourceColumnDefinition {
    CustomResourceColumnDefinition { name: name.into(), type_: type_.into(), json_path: path.into(), ..Default::default() }
}

fn sandbox_crd() -> CustomResourceDefinition {
    record_crd(
        "YardSandbox",
        "yardsandboxes",
        "ysandbox",
        "A Yard sandbox's record. Only the controller writes it.",
        schema::<YardSandboxSpec>(),
        schema::<YardSandboxStatus>(),
        vec![
            column("Template", "string", ".spec.template"),
            column("Phase", "string", ".status.phase"),
            column("Reason", "string", ".status.reason"),
            column("Generation", "integer", ".status.generation"),
        ],
    )
}

fn task_crd() -> CustomResourceDefinition {
    record_crd(
        "YardTask",
        "yardtasks",
        "ytask",
        "A Yard task's record. Only the controller writes it.",
        schema::<YardTaskSpec>(),
        schema::<YardTaskStatus>(),
        vec![
            column("Sandbox", "string", ".spec.sandbox"),
            column("Agent", "string", ".spec.agent"),
            column("Phase", "string", ".status.phase"),
            column("Reason", "string", ".status.reason"),
        ],
    )
}

/// On each definition: the SHA-256 of its spec, so the controller can tell its own from another
/// version's.
pub const SCHEMA_ANNOTATION: &str = "yard.dev/schema";

/// Every definition, as a `List`: the chart's `crds/` folder holds each in a file of its own.
pub fn crds() -> serde_json::Value {
    use sha2::{Digest as _, Sha256};
    let items = [YardTemplate::crd(), YardTenant::crd(), sandbox_crd(), task_crd()];
    let mut list = serde_json::json!({"apiVersion": "v1", "kind": "List", "items": items});
    for crd in list["items"].as_array_mut().into_iter().flatten() {
        for version in crd["spec"]["versions"].as_array_mut().into_iter().flatten() {
            for_kubernetes(&mut version["schema"]);
        }
        let hash: String = Sha256::digest(serde_json::to_vec(&crd["spec"]).expect("a spec serializes")).iter().map(|b| format!("{b:02x}")).collect();
        crd["metadata"]["annotations"] = serde_json::json!({ SCHEMA_ANNOTATION: hash });
    }
    list
}

/// What's wrong with the definitions installed, for this controller: each one missing, or
/// another version's. Empty when they're all its own.
pub async fn stale(client: &kube::Client) -> kube::Result<Vec<String>> {
    let api: kube::Api<CustomResourceDefinition> = kube::Api::all(client.clone());
    let mut out = vec![];
    for crd in crds()["items"].as_array().into_iter().flatten() {
        let name = crd["metadata"]["name"].as_str().unwrap_or_default();
        let want = crd["metadata"]["annotations"][SCHEMA_ANNOTATION].as_str();
        match api.get_opt(name).await? {
            None => out.push(format!("{name} isn't installed")),
            Some(have) if have.metadata.annotations.as_ref().and_then(|a| a.get(SCHEMA_ANNOTATION)).map(String::as_str) != want => out.push(format!("{name} is another version's")),
            Some(_) => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chart's `crds/` folder is what these types generate, one file per definition (Helm
    /// takes no `List` there). `UPDATE_CRDS=1` writes it.
    #[test]
    fn the_charts_crds_are_what_the_types_generate() {
        let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../charts/yard/crds"));
        let update = std::env::var_os("UPDATE_CRDS").is_some();
        let mut want = BTreeMap::new();
        for crd in crds()["items"].as_array().unwrap() {
            let file = format!("{}.json", crd["metadata"]["name"].as_str().unwrap());
            want.insert(file, serde_json::to_string_pretty(crd).unwrap() + "\n");
        }
        if update {
            for entry in std::fs::read_dir(dir).unwrap() {
                std::fs::remove_file(entry.unwrap().path()).unwrap();
            }
            for (file, body) in &want {
                std::fs::write(dir.join(file), body).unwrap();
            }
        }
        let have: BTreeMap<String, String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (e.file_name().to_string_lossy().into_owned(), std::fs::read_to_string(e.path()).unwrap())
            })
            .collect();
        assert!(have == want, "charts/yard/crds/ differs from the types: run UPDATE_CRDS=1 cargo test -p yard-controller crds");
    }

    #[test]
    fn each_definition_carries_its_specs_hash() {
        let list = crds();
        let items = list["items"].as_array().unwrap();
        let hashes: std::collections::BTreeSet<&str> = items.iter().map(|c| c["metadata"]["annotations"][SCHEMA_ANNOTATION].as_str().unwrap()).collect();
        assert_eq!(hashes.len(), items.len(), "one each, all different");
        assert!(hashes.iter().all(|h| h.len() == 64));
        // The same types, the same hashes: a controller rebuilt from one version knows its own.
        assert_eq!(crds(), list);
    }

    #[test]
    fn a_template_reads_from_yaml_shaped_json() {
        let t: YardTemplateSpec = serde_json::from_value(serde_json::json!({
            "capabilities": {"os": "linux", "arch": "arm64"}, "isolation": "gvisor", "max": 3,
            "containers": [{"name": "rex", "image": "yard-base:dev"}], "volume": {"size": "2Gi"},
            "files": [{"key": "token", "containers": ["rex"]}],
        }))
        .unwrap();
        assert_eq!(t.problem(), None);
        let v = t.view(&"t".parse().unwrap());
        assert_eq!(v.start_timeout, DEFAULT_START_TIMEOUT);
        assert_eq!(v.idle.after.to_string(), "15m");
        assert_eq!(v.idle.waiting_after, v.idle.after);
        assert_eq!(v.idle.release_after.to_string(), "1d");
        assert!(v.tasks);
    }

    #[test]
    fn templates_yard_cant_build_are_refused() {
        let base = serde_json::json!({"capabilities": {"os": "linux", "arch": "arm64"}, "isolation": "runc", "max": 1, "volume": {"size": "1Gi"}});
        let with = |extra: serde_json::Value| {
            let mut v = base.clone();
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            serde_json::from_value::<YardTemplateSpec>(v).unwrap().problem()
        };
        assert!(with(serde_json::json!({"containers": [{"name": "agent", "image": "x"}]})).unwrap().contains("rex"));
        assert!(with(serde_json::json!({"containers": [{"name": "rex", "image": "x"}, {"name": "deckhand", "image": "x"}]})).is_some());
        assert!(with(serde_json::json!({"containers": [{"name": "rex", "image": "x"}], "files": [{"key": "k", "containers": ["nope"]}]})).is_some());
        let rex = serde_json::json!([{"name": "rex", "image": "x"}]);
        assert!(with(serde_json::json!({"containers": rex, "capabilities": {"os": "linux", "arch": "x86_64"}})).unwrap().contains("arch x86_64"));
        assert_eq!(with(serde_json::json!({"containers": rex, "capabilities": {"os": "linux", "arch": "amd64"}})), None);
    }
}
