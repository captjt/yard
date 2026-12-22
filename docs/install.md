# Installing Yard

Yard on a Kubernetes cluster of your own, with its Helm chart. To try Yard on your own machine
first, the [quickstart](quickstart.md) does all of this on a local kind cluster in one command.

Yard 0.1.0 has been run only on kind, with one node. Everything below is what that cluster has;
no other cluster has been tried yet. See [security](security.md#what-hasnt-been-tested).

- [What the cluster needs](#what-the-cluster-needs)
- [The sandbox image](#the-sandbox-image)
- [Checking a release](#checking-a-release)
- [Installing the chart](#installing-the-chart)
- [Reaching the API](#reaching-the-api)
- [A first token](#a-first-token)
- [Upgrading](#upgrading)
- [Uninstalling](#uninstalling)
- [The chart's values](#the-charts-values)

## What the cluster needs

- **Kubernetes 1.33 or later**, on linux/amd64 or linux/arm64 nodes: the oldest version the
  Kubernetes client library Yard uses is tested against. The chart refuses an older one. Yard
  itself has been run only on Kubernetes 1.37, the version kind v0.33 ships.
- **agent-sandbox** v1.0.13, which runs each sandbox's pod. Install it first; the chart stops if
  it's missing:

```sh
kubectl apply --server-side -f https://github.com/kubernetes-sigs/agent-sandbox/releases/download/v1.0.13/sandbox-with-extensions.yaml
```

- **A CNI that enforces NetworkPolicy.** A sandbox's only wall is its tenant's two network
  policies. On a CNI that ignores them, every sandbox can reach the whole cluster and the
  internet, and any pod can type into a sandbox's Rex.
- **DNS the sandboxes may ask.** By default they may ask `kube-dns` (CoreDNS) in `kube-system`,
  as on kind and most clusters. Where DNS is answered on the node instead (NodeLocal DNSCache),
  say so in `sandboxes.dns`: a sandbox that can't resolve the egress proxy's name fails slowly.
- **A default StorageClass**, or one each template names, for the sandboxes' volumes.
- **gVisor**, for templates with `isolation: gvisor`, `rex-claude` among them: `runsc` and its
  containerd shim on the nodes that run sandboxes, with the `gvisor-bin/` folder newer releases
  ship beside `runsc`; containerd's `runsc` runtime passing gVisor's pod annotations; and a
  RuntimeClass named `gvisor`. containerd's part, as kind's node has it:

```toml
[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.runsc]
  runtime_type = "io.containerd.runsc.v1"
  pod_annotations = ["dev.gvisor.*"]
```

Without gVisor, set `gvisor.enabled: false`: templates that need it are left out.

## The sandbox image

`rex-claude`'s sandboxes run `yard-base`: Rex, Claude Code, git and the usual tools. A release
publishes it with Yard's other images, as `ghcr.io/captjt/yard-base` tagged with the release's
version, for amd64 and arm64. Rex and Claude Code in it come under their own terms, which Yard's
licence doesn't cover. The chart runs that image, at the chart's own version, unless your values
name another.

Its Claude Code is the version the release pinned, which the release's notes name. It can't update
itself in a sandbox: root owns the install, and the image turns its updater off.

To keep the image in a registry of your own, copy the published one there. To change what's in
it, to run a newer Claude Code than the release's, or for a fork of Yard whose releases don't
publish it, build it for your nodes' CPU and push it where your cluster can pull it. For another
Claude Code, give its version number (not `latest`) as `CLAUDE_CODE_VERSION`:

```sh
docker build --platform linux/amd64 --build-arg CLAUDE_CODE_VERSION=X.Y.Z \
  -t registry.example.com/yard-base:0.1.0 -f images/Dockerfile .
docker push registry.example.com/yard-base:0.1.0
```

Either way, name it in your values, under `images.base`.

This is Yard's Rex 1.1 line: its deckhand speaks Rex 1.1's API alone, so `yard-base` is built with
Rex's preview (`REX_CHANNEL`, pinned like the stable release), and only pre-releases of Yard come
from it until Rex 1.1.0 is stable. Rex's previews may change without notice; don't run one where
people depend on it.

## Checking a release

A release signs each image it publishes, `yard-system`, `yard-fake` and `yard-base`, with cosign,
keyless, from the release's own workflow run. To check one, give the release's version in the
image and its tag in the identity: the tag is what ties the signature to that release, and an
identity naming a branch is refused.

```sh
cosign verify ghcr.io/captjt/yard-system:0.1.0 \
  --certificate-identity https://github.com/captjt/yard/.github/workflows/release.yml@refs/tags/v0.1.0 \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

Each image also carries, for each CPU, its build's provenance (SLSA v1) and an SBOM (SPDX),
attached as BuildKit attestations. The chart and the release's files aren't signed: the release's
`SHA256SUMS` has a checksum for each, the chart's `.tgz` among them, and `install.sh` checks what
it downloads against it. The chart Helm pulls from the registry is that `.tgz`, byte for byte, so
it's checked the same way:

```sh
helm pull oci://ghcr.io/captjt/charts/yard --version 0.1.0
curl -fsSLO https://github.com/captjt/yard/releases/download/v0.1.0/SHA256SUMS
grep ' yard-0.1.0.tgz$' SHA256SUMS | shasum -a 256 -c
```

It prints `yard-0.1.0.tgz: OK`. Where there's no `shasum`, as on a minimal Debian, `sha256sum -c`
in its place does the same.

## Installing the chart

A values file says what's yours: the tenants, and how the API is reached.

```yaml
rexClaude:
  arch: amd64

api:
  ingress:
    enabled: true
    className: nginx
    host: yard.example.com
    tlsSecretName: yard-tls

tenants:
  - name: team-a
    templates: [rex-claude]
```

```sh
CHART=oci://ghcr.io/captjt/charts/yard
helm install yard $CHART -n yard-system --create-namespace -f values.yaml
```

Helm takes a pre-release, such as a release candidate, only by its exact version: give `helm`
`--version` with the chart's version. The release's notes have the line, ready to paste.

It installs the custom resources, the controller and the egress proxy in `yard-system`, Yard's
template `rex-claude`, and each tenant: its namespace, its `YardTenant`, the roles Yard needs
there, and the network policies that wall in its sandboxes. Its notes say how to reach the API
and mint a first token.

Without Helm, each release also has `install.yaml`: the chart rendered with its defaults into
`yard-system`. It has no tenants. Apply the release's `crds.yaml` first, and wait for it: on a new
cluster, `install.yaml` alone stops at Yard's template, since kubectl can't place a `YardTemplate`
until its CRD is established.

```sh
kubectl apply --server-side -f crds.yaml
kubectl wait --for=condition=Established -f crds.yaml
kubectl apply --server-side -f install.yaml
```

## Reaching the API

The API has no TLS of its own. The chart's Service `yard` is a ClusterIP, and stays inside the
cluster unless something that ends TLS is put in front of it: the chart's Ingress (`api.ingress`,
which refuses to be made without a TLS Secret), or a Gateway of your own.

To try it from your machine without either:

```sh
kubectl -n yard-system port-forward svc/yard 7300:80
```

and use `http://127.0.0.1:7300`.

## A first token

Tokens are minted with `yard-controller`, which a release ships beside `yard` (see
[installing the command line](cli.md#installing)), run on your machine where `kubectl` reaches
the cluster:

```sh
yard-controller token create --namespace yard-system --tenant team-a --scopes read,manage,attach --out team-a.token
```

The token is written once, to a file only you can read, and never printed.
[Operating](operating.md#tokens) says how to list and revoke them. Then, with the
[command line](cli.md):

```sh
yard context add work --api https://yard.example.com --token-file team-a.token
yard templates
```

## Upgrading

Helm installs the custom resources the first time, and never changes them after. Before an
upgrade, apply the new release's own, then upgrade the chart:

```sh
kubectl apply --server-side -f https://github.com/captjt/yard/releases/download/v0.1.0/crds.yaml
helm upgrade yard $CHART -n yard-system -f values.yaml
```

A controller whose custom resources aren't its own answers 503 until they are, and says which
and how, so a new controller never runs against old ones.

## Uninstalling

`helm uninstall yard -n yard-system` removes the controller and the egress proxy. It leaves the
custom resources, every tenant's namespace, `YardTenant` and the two network policies, and with
them every sandbox, its volume and its records: they're walled in still, and start again under a
later install.

Taking a tenant out of the values is different. Its namespace, `YardTenant`, records, volumes and
the two network policies stay, so its sandboxes stay walled in, but its Roles go, and with them
the controller's rights there. Its pods keep running and are never paused or released; the API
still reads its sandboxes from memory, but answers a change with 503 (`tenant refused` in the
controller's log); and from the controller's next start the tenant isn't loaded (`tenant left
out`; its tokens get 401). Put back in the values, it's loaded within a minute, with no restart,
and carries on from its records. So it's only ever the last step of
[removing a tenant](operating.md#tenants), never a way to park one: to park a tenant, pause or
release its sandboxes through the API, and leave it in the values.

To remove a tenant for good, follow [operating](operating.md#tenants): its sandboxes through the
API, its tokens, then its namespace, with Yard's finalizer taken off its records by hand (without
that, the namespace waits for good), and its `YardTenant`.

## The chart's values

`charts/yard/values.yaml` holds every value, with a line on each. The ones you'll set:

| Value | Default | Means |
| --- | --- | --- |
| `images.base.repository`, `.tag` | `ghcr.io/captjt/yard-base`, at the chart's version | `rex-claude`'s sandbox image: the one a release publishes, unless you [build your own](#the-sandbox-image) |
| `rexClaude.enabled`, `.arch`, `.max` | `true`, `amd64`, `4` | Yard's template: on or off, the CPU its sandboxes run on, how many per tenant |
| `rexClaude.volume.size`, `.storageClass` | `2Gi`, the default | Each sandbox's volume |
| `tenants` | none | Each a `name`, its `templates`, and `createNamespace` (`false` when the namespace exists already) |
| `api.ingress.*` | off | An Ingress in front of the API: `host`, `tlsSecretName`, `className`, `annotations` |
| `api.service.type` | `ClusterIP` | The API's Service |
| `gvisor.enabled`, `.runtimeClassName` | `true`, `gvisor` | Whether templates under gVisor are offered |
| `sandboxes.dns` | `kube-dns` in `kube-system`, port 53 | Where sandboxes may ask DNS, as NetworkPolicy peers and ports |
| `sandboxes.nodeSelector`, `.tolerations`, `.imagePullSecrets` | none | For every sandbox, whatever its template |
| `controller.eventRetention` | `10m` | How long events, and deleted sandboxes' records, are kept |
| `controller.taskRetention` | `7d` | How long a finished task's record is kept |
| `controller.wakeTimeout` | `120s` | How long the gateway holds a request for a sandbox to wake |
| `imagePullSecrets` | none | For Yard's own pods |
