# Installing Yard

What Yard needs from a Kubernetes cluster, and how to put it there. To try Yard on your own
machine first, the [quickstart](quickstart.md) does all of this on a local kind cluster in one
command.

Yard 0.1.0 has been run only on kind (`deploy/kind/up`, kind v0.33.0, one node). Everything below
it needs is what that cluster has; nothing else has been tried yet.

## What the cluster needs

- **Nodes for linux/arm64.** Yard's images are built for arm64 only so far: Rex is downloaded for
  arm64 in `images/Dockerfile`.
- **agent-sandbox**, which runs each sandbox's pod. Yard is tested with v1.0.13, whose manifest is
  in `deploy/kind/`.
- **A CNI that enforces NetworkPolicy.** A sandbox's only wall is its tenant's two network
  policies. On a CNI that ignores them, every sandbox can reach the whole cluster and the
  internet, and any pod can type into a sandbox's Rex. See
  [security](security.md#what-hasnt-been-tested).
- **Cluster DNS labelled `k8s-app: kube-dns` in `kube-system`**, which is what the sandboxes'
  network policy lets them ask.
- **A default StorageClass**, or one each template names, for the sandboxes' volumes.
- **gVisor**, for templates with `isolation: gvisor` (Yard's `rex-claude` is one): `runsc` and its
  containerd shim on every node that runs sandboxes, with the `gvisor-bin/` folder newer releases
  ship beside `runsc`; containerd's `runsc` runtime passing gVisor's pod annotations; and a
  RuntimeClass named `gvisor`. On kind, `deploy/kind/up` installs gVisor release 20261130, and
  containerd is set up from `deploy/kind/cluster.yaml`:

```toml
[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.runsc]
  runtime_type = "io.containerd.runsc.v1"
  pod_annotations = ["dev.gvisor.*"]
```

- **TLS in front of the API.** The controller serves plain HTTP. Put it behind something that ends
  TLS, or keep it on loopback as kind does.

## Installing

The Helm chart and its settings are described here once they're in the repository. Until then,
`deploy/kind/up` is the way Yard is installed, and `deploy/kind/system.yaml` and
`deploy/kind/tenant.yaml.tpl` are what it applies.
