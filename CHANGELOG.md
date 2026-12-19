# Changelog

Each release's changes, newest first. API v0 may still change before v1; a change to it is listed
here under **API**.

## 0.1.0 (2026-12-18)

Yard's first version.

**API v0**, under `/v1`, described by `crates/yard-types/openapi.json`:

- Templates, read only, for the tenants an operator allowed them.
- Sandboxes: `PUT` to make one or get it again, `PATCH` with `If-Match` on a revision, pause,
  resume, and delete keeping or deleting the volume. Phases `queued`, `starting`, `ready`,
  `paused`, `released`, `failed` and `deleted`, each but `ready` with a reason.
- Admission: a template's `max` per tenant, and a queue past it.
- Files, into a template's slots, changed without a restart.
- Idle: a `ready` sandbox nothing uses is paused, and a paused one released, by the template's
  times or the sandbox's own.
- Events, by long poll with a cursor, kept at least 10 minutes.
- The gateway, `/s/{name}/api/…` and `/s/{name}/deckhand/…`, which wakes a paused sandbox, and
  never passes on the client's token.
- Tasks: a prompt for an agent in a sandbox, delivered at most once, `done` only after the agent
  was seen working; waiting across a pause; cancel.
- Repositories in, as git bundles; a task's commits out, as a git bundle.
- A sandbox's container logs, and what its egress proxy let it reach and refused.
- Tokens with `read`, `manage` and `attach` scopes, one tenant each.

**On Kubernetes**:

- `yard-controller`: API v0, the gateway, admission, idle and tasks, in one process, with its
  records in four custom resources; and `token create`.
- A tenant the controller can't reach, its namespace or its Role gone, is left out and tried
  again each minute; Kubernetes' refusals for one tenant are retried slowly, without slowing the
  others.
- `yard-egress`: the sandboxes' only way out, to the HTTPS hosts their template allows.
- `deckhand`: beside Rex in every sandbox; delivers tasks, takes repositories, reports activity.
- A Helm chart, `charts/yard`: the controller, the egress proxy, the template `rex-claude`, and
  each tenant with its walls. Tenants outlive an uninstall.
- The images `yard-system` (the controller, the proxy and deckhand), `yard-base` (Rex and Claude
  Code, under their own terms) and `yard-fake`, for linux/amd64 and linux/arm64, which a release
  publishes to `ghcr.io/captjt`. Rex logs failed requests and warnings only, unless a template sets
  `REX_LOG_LEVEL`.

**For people, clients and tests**:

- `yard`: the command line, on API v0 alone: sandboxes, tasks, code in and out, and a sandbox's
  Rex, logs and egress; an agent's screen, and typing at its empty prompt, a task's held before
  delivery too. What a sandbox wrote is printed with its control characters shown, not acted on.
- `yard-fake`: API v0 in memory, as a program and a Rust library, with a control surface for the
  clock, agents and faults.
- `yard-conformance`: 182 cases, run against `yard-fake` or a real Yard.
- `yard-types`: API v0's types and checks, in Rust.

**Releases**:

- `yard`, `yard-controller`, `yard-fake` and `yard-conformance` for Linux (glibc 2.34 or newer)
  and macOS, on amd64 and arm64, and `install.sh`, which checks them against the release's
  `SHA256SUMS`.
- The chart, at `oci://ghcr.io/captjt/charts/yard`, and `install.yaml` and `crds.yaml` for a
  cluster without Helm.
- The images signed with cosign, keyless, from the release's workflow, with provenance and an
  SBOM for each CPU. The chart and the files are checked against `SHA256SUMS`.
- A pre-release is never the latest: `install.sh` and Helm install one only by name, and GitHub
  and Artifact Hub mark it as one.

Checked on 2026-12-18, on one kind cluster on an arm64 machine:

- **0.1.0-rc.2**, from its published artifacts alone (the images and the chart from the registry,
  the binaries from its tarball): the conformance suite's `core` group, 149 of 149; its `agent`
  group, 10 of 10 under runc and 10 of 10 under gVisor; `deploy/kind/check-cli`, 21 of 21 steps;
  and `deploy/kind/check-tasks`, 23 of 23. 0.1.0 is rc.2 with its pages and the release notes'
  order for installing without Helm changed, and no code.
- **At `78b607e`**, the whole suite with its slow cases, under runc: 178 of 182 pass, and 4 were
  skipped, needing a fault the cluster's hooks don't make.

All 182 pass against `yard-fake`.

Not yet tried: a cloud cluster, another CNI, an outage of the Kubernetes API, scale, IPv6, and a
real coding agent end to end. See [security](docs/security.md#what-hasnt-been-tested).
