# Operating Yard

For the person who runs Yard on a cluster: writing templates, adding tenants, minting and revoking
tokens, deciding where sandboxes may reach, and what to do when something goes wrong. How to put
Yard on a cluster in the first place is in [installing](install.md); the words are those of
[concepts](concepts.md).

- [Writing a template](#writing-a-template)
- [Tenants](#tenants)
- [Tokens](#tokens)
- [Egress](#egress)
- [Files and secrets](#files-and-secrets)
- [Idle](#idle)
- [Limits and queues](#limits-and-queues)
- [The controller's settings](#the-controllers-settings)
- [Logs](#logs)
- [Troubleshooting](#troubleshooting)

Everything here is done with `kubectl`, as someone who can change Yard's custom resources and
Secrets. Nothing in the API changes templates, tenants or tokens.

## Writing a template

A template is a `YardTemplate`: what its sandboxes run, how they're isolated, where they may
reach, and how many a tenant may have. It's cluster-wide; a tenant can use it once its
`YardTenant` lists it. Yard's own, `rex-claude`, comes with the chart, which fills in what's in
`{{ … }}` from its values (`rexClaude.arch`, `.max`, `.resources`, `.volume`, and `images.base`):

```yaml from=charts/yard/templates/rex-claude.yaml
apiVersion: yard.dev/v1alpha1
kind: YardTemplate
metadata:
  name: rex-claude
  labels: {{- include "yard.labels" $ | nindent 4 }}
spec:
  description: Rex with Claude Code, under gVisor.
  capabilities:
    os: linux
    arch: {{ .arch }}
    agents: [claude]
    tools: [git, node, npm, rg, jq]
  isolation: gvisor
  max: {{ .max }}
  start_timeout: 5m
  idle:
    after: 15m
    release_after: 1d
  files:
    - key: token
      containers: [rex]
  containers:
    - name: rex
      image: {{ include "yard.baseImage" $ | quote }}
      image_pull_policy: {{ $.Values.images.base.pullPolicy }}
      env:
        - { name: YARD_LLM_TOKEN_FILE, value: /run/yard/files/token }
        # Claude Code: no telemetry or error reports (the proxy would refuse them anyway).
        - { name: CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC, value: "1" }
        # claude.ai connectors go through mcp-proxy.anthropic.com, which egress leaves out.
        - { name: ENABLE_CLAUDEAI_MCP_SERVERS, value: "false" }
      resources: {{- toYaml .resources | nindent 8 }}
  volume:
    size: {{ .volume.size }}
    {{- with .volume.storageClass }}
    storage_class: {{ . }}
    {{- end }}
```

and its `egress`, below. A template of your own is the same, written out in plain YAML and
applied like any other object:

```sh
kubectl apply -f my-template.yaml
```

What each field does:

| Field | Required | Means |
| --- | --- | --- |
| `description` | | One line, shown to clients |
| `capabilities` | yes | What a client can count on: `os`, `arch`, `agents` (the agents deckhand may start for a task; a task names one of these), `tools`. Shown to clients. Yard uses `agents`, and `arch`: the pods run only on nodes of that CPU |
| `isolation` | yes | `gvisor` (the pod runs on gVisor's kernel: the cluster needs a `gvisor` RuntimeClass) or `runc` (the node's kernel). `microvm` is in the API for later, and refused |
| `max` | yes | How many of a tenant's sandboxes of this template may be `starting`, `ready` or `paused` at once. More queue |
| `start_timeout` | | How long a start may take before the sandbox is `failed`. Default `5m` |
| `idle` | | `after` (default `15m`), `waiting_after` (default: `after`), `release_after` (default `1d`), `ignore_clients`, `probes`. See [idle](#idle) |
| `tasks` | | Whether its sandboxes take [tasks](tasks.md). Default `true` |
| `files` | | Slots for files a client gives each sandbox: `key`, `required` (default `false`), and the `containers` that see it. See [files](#files-and-secrets) |
| `containers` | yes | The pod's containers: `name`, `image`, and optionally `image_pull_policy`, `command`, `args`, `env` (plain values only), `resources`. One must be named `rex`, and run a Rex server. `deckhand` is Yard's name: the controller adds that container itself |
| `volume` | yes | The home volume: `size` (`2Gi`), and `storage_class` (the cluster's default if left out) |
| `shared_dirs` | | In-memory folders shared between containers: `name`, `path`, `containers`. `home`, `run` and names starting with `files` are Yard's |
| `egress` | | Where sandboxes may reach: `hosts`, `services`. See [egress](#egress) |
| `stop_grace` | | How long a pod has to stop after `SIGTERM`, when it's paused, released or deleted. Default `60s` |

Durations are written as in the API: a whole number and `s`, `m`, `h` or `d`; idle limits may
also be `never`.

**What Yard adds** to every container, whatever the template says: uid and gid 1000, no
capabilities, the home volume at `/home/agent`, Rex's socket folder at `/run/rex`, the environment
variables `YARD_SANDBOX` (the sandbox's name), `HTTPS_PROXY` and `HTTP_PROXY` (the egress proxy),
and `NO_PROXY` (`localhost,127.0.0.1,::1`), the last three in lower case too. A template's `env`
comes after Yard's and wins, so a template can add to `NO_PROXY`; a client's comes after that,
except that clients can't set `YARD_*`, the proxy variables or `REX_*`. The pod's security settings
are in [security](security.md#what-a-sandbox-can-reach).

**An image for `rex`** runs Rex 1.1.0-preview.2 or later (deckhand speaks Rex 1.1's API alone: with
an older Rex, its health check and every task say so), listening on `unix:///run/rex/server.sock`
and, for the gateway, on `http://0.0.0.0:7297` with anonymous access; has `rex` on its `PATH` (the
readiness probe runs `rex server status`); runs as uid 1000 with its home at `/home/agent`; and has
the agents its template's `capabilities.agents` name, and git for them. deckhand runs from Yard's
own image (`YARD_DECKHAND_IMAGE`), so the template's needn't carry it. Yard's `yard-base` is one
such image: see `images/Dockerfile` and `images/base/yard-entrypoint`, which also settles Claude
Code's first-run screens before Rex starts. A sandbox's Claude Code is the version its image was
built with, and doesn't change under a running sandbox; a newer one comes in a newer image
([installing](install.md#the-sandbox-image)), at the sandbox's next start.

**How many tasks at once** a sandbox runs is Rex's session limit, less the sessions people hold:
each task has a session of its own. `yard-base` allows 8; a template changes that in the `rex`
container's `env`:

```yaml
env:
  - { name: REX_MAX_SESSIONS, value: "16" }
```

A finished task's session is closed after an hour quiet, or sooner when a new task needs the room.
See [tasks](tasks.md#a-tasks-life).

**When a template is wrong**, the controller leaves it out: clients don't see it, a `PUT` naming
it answers 400 `unknown_template`, and the controller logs `template left out` with why. It
checks that there's a `rex` container and no `deckhand` one, that `arch` is `amd64` or `arm64`,
that `isolation` isn't `microvm`, nor `gvisor` on a cluster without its RuntimeClass,
that the idle rules are within their limits, that each file slot names containers the template
has, and that no shared folder takes one of Yard's names. Kubernetes checks the rest against
the custom resources' schemas (`charts/yard/crds/`) when you apply it.

**When a template changes**, sandboxes already running carry on as they were. Each one picks up
the change at its next start: a resume, a pod's death, or a start from the queue. To move a
running sandbox to the new template, pause it and resume it; its volume is kept. Lowering `max`
stops nothing: the sandboxes over it keep running, and new ones queue. Deleting a template, or
taking it from a tenant, stops nothing either: each sandbox of it is `failed` (`start_failed`,
"template … isn't on this cluster any more") at its next start, with its volume kept.

## Tenants

A tenant is a namespace with a `YardTenant` of the same name, listing the templates it may use.
Yard needs a few things in that namespace besides: a Role for the controller and one for the
egress proxy, and two network policies that wall in its sandboxes. The chart makes all of them
for each tenant in its values:

```yaml
tenants:
  - name: team-a
    templates: [rex-claude]
  - name: team-b
    templates: [rex-claude]
    createNamespace: false  # the namespace exists already
```

and `helm upgrade` adds one.
The controller and the egress proxy see a new `YardTenant` at once, and so does a token for it.
To change what a tenant may use, change its `templates` in the values and upgrade.

Taking a template away works as deleting it does: its running sandboxes carry on, and fail at
their next start.

**The two network policies are the wall.** `yard-sandbox-ingress` lets only the controller reach
a sandbox, on Rex's port (7297) and deckhand's (7298); `yard-sandbox-egress` lets a sandbox reach
only DNS and the egress proxy. Without them, or on a CNI that doesn't enforce NetworkPolicy, any
pod can type into a sandbox's Rex and every sandbox can reach anything. Both select pods labelled
`yard.dev/role: sandbox`, which the controller puts on every sandbox's pod. See
[security](security.md#what-hasnt-been-tested) for what's been checked.

Give each tenant a namespace of its own, holding nothing else: the controller may read and
change every Secret and delete every volume claim there.

The namespace, the `YardTenant` and the two policies outlive the chart. After `helm uninstall`
they stay, with every sandbox, volume and record there, walled in still, and start again under a
later install. A tenant taken out of the values keeps the same things, but its Roles go, and the
controller can no longer act on it ([installing](install.md#uninstalling) says what that leaves).
So taking a tenant out of the values is the last step of removing it, never a way to park it.

**To remove a tenant for good**, in this order, as tried on the local cluster:

1. Delete its sandboxes through the API, keeping or deleting their volumes as you want
   (`yard rm NAME --delete`, or `DELETE /v1/sandboxes/{name}?volume=delete`).
2. Delete its tokens' Secrets, in Yard's own namespace, where the namespace's deletion doesn't
   reach. Until they're gone, a removed tenant's token still answers from what the controller
   remembers of it, until the controller restarts. On the local cluster this deleted exactly the
   one tenant's Secrets, and its tokens got 401 on the next request:

   ```sh
   kubectl -n yard-system get secrets -l yard.dev/token -o json \
     | jq -r '.items[] | select(.data.tenant | @base64d == "team-a") | .metadata.name' \
     | xargs -r kubectl -n yard-system delete secret
   ```

3. Delete its namespace, take Yard's finalizer off its records, and then its `YardTenant`:

   ```sh
   kubectl delete namespace team-a --wait=false
   kubectl -n team-a get yardsandboxes,yardtasks -o name \
     | xargs -r kubectl -n team-a patch --type merge -p '{"metadata":{"finalizers":null}}'
   kubectl delete yardtenant team-a
   ```

4. Only now, if the tenant is in the chart's values, take it out and upgrade. Done first, that
   takes away the Role that gives the controller its rights in the namespace, and leaves the
   namespace and `YardTenant` the chart keeps: the controller can no longer act on the tenant's
   sandboxes, and the API answers a change to them with 503 ([installing](install.md#uninstalling)
   says what such a tenant is).

**Why the finalizer comes off by hand.** Each `YardSandbox` and `YardTask` carries
`yard.dev/cleanup`, which the controller takes off when it lets a record go. Its only rights in a
tenant's namespace come from a Role in that namespace, and deleting the namespace deletes the Role
at once; every write the controller then tries is refused. Without the `patch`, the namespace
stays `Terminating` for good, in any order, with the controller running or not, and says so in its
conditions (`yard.dev/cleanup in N resource instances`). With it, the namespace went in seconds.
Nothing outside the cluster depends on the finalizer.

**What's left afterwards.** A volume whose PersistentVolume has the reclaim policy `Delete` (kind's
`standard` class) goes with the namespace. With `Retain`, the PersistentVolume stays `Released`,
its data still on its storage: delete it, and the storage, yourself. The `YardTenant` stays if you
didn't delete it: the chart keeps it (`helm.sh/resource-policy: keep`), even through
`helm uninstall`.

**Deleting the `YardTenant` while its sandboxes are still there** takes every template from the
tenant: its running sandboxes carry on, and its tokens can still read, pause and delete them, but
none of them starts again. That lasts only until the controller restarts. It loads only the
tenants that exist, so from then on the tenant's tokens answer 401, nothing manages its sandboxes,
and their pods and volumes stay in the namespace until it's deleted as above.

## Tokens

A token is minted with `yard-controller token create`, run on your machine as you, with your
`kubectl` access: the controller can't make tokens itself. `yard-controller` comes in each
release beside `yard` (see [installing the command line](cli.md#installing)):

```sh
yard-controller token create --tenant team-a --scopes read,manage --out team-a.token
```

```text
token exampleid2345abc for tenant team-a (read,manage) written to team-a.token
```

It makes a Secret in Yard's namespace, `yard-token-<id>`, holding the tenant, the scopes and the
token's SHA-256; then writes the token to the file, with mode 0600. The file mustn't exist
already. The token is printed nowhere, and Yard can't show it again: give the file to whoever
needs it, and keep no other copy.

`--scopes` is any of `read`, `manage` and `attach`, joined with commas; see
[scopes](concepts.md#token-and-scopes) for what each allows. `--namespace` is Yard's namespace, if
not `yard-system`.

Every token's Secret (each holds its tenant and scopes, and the token's hash):

```sh
kubectl -n yard-system get secrets -l yard.dev/token
```

**To revoke a token**, delete its Secret, by the ID `token create` printed (the second part of
the token, `yard_<id>_…`):

```sh
kubectl -n yard-system delete secret yard-token-exampleid2345abc
```

The controller watches these Secrets and refuses the token once it sees it go. Tokens don't
expire; to rotate one, mint a new token, hand it over, then delete the old one's Secret.

## Egress

A template's `egress` says where its sandboxes may reach. By default, nowhere: no host on the
internet, no pod in the cluster.

**`hosts`** are reached through `yard-egress`, the HTTPS proxy every container finds in
`HTTPS_PROXY`:

| Written | Allows |
| --- | --- |
| `api.anthropic.com` | That name, port 443 |
| `.github.com` | `github.com` and every name under it, port 443 |
| `registry.example.com:8443` | That name, port 8443 |

Only HTTPS, through `CONNECT`: plain HTTP is refused. A name that resolves only to addresses in
the cluster or the node's networks is refused even when listed. `rex-claude`'s are what Claude
Code needs, and the package registries:

```yaml from=charts/yard/templates/rex-claude.yaml
  egress:
    hosts:
      # Claude Code: the model API, and signing in with a Claude account
      - api.anthropic.com
      - claude.ai
      - console.anthropic.com
      - platform.claude.com
      # GitHub
      - github.com
      - .github.com
      - .githubusercontent.com
      # Package registries
      - registry.npmjs.org
      - crates.io
      - .crates.io
      - pypi.org
      - files.pythonhosted.org
```

Claude Code also asks for a few hosts it can do without: its telemetry
(`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` in the template turns it off), a signed-in account's
claude.ai connectors through `mcp-proxy.anthropic.com` (`ENABLE_CLAUDEAI_MCP_SERVERS=false` turns
them off: a sandbox shouldn't carry a person's connectors), and `downloads.claude.ai` for its
model list, which it falls back from. The proxy refuses all three, and logs each refusal.

**`services`** are pods in the cluster a sandbox reaches directly, not through the proxy: each is
a namespace, the pods' labels, and a port. The controller writes one network policy per template
for them, `yard-services-<template>` in each tenant's namespace. The sandbox reaches them by their
Service's name, which must be in `NO_PROXY` so they don't go to the proxy:

```yaml
  containers:
    - name: rex
      image: registry.example.com/my-image:1.0
      env:
        - { name: NO_PROXY, value: "localhost,127.0.0.1,::1,.svc,.cluster.local" }
        - { name: no_proxy, value: "localhost,127.0.0.1,::1,.svc,.cluster.local" }
  egress:
    services:
      - { namespace: tools, selector: { app: cache }, port: 8080 }
```

A change to `egress` reaches a sandbox at its next start: pause it and resume it to apply one now.

## Files and secrets

A template's `files` are the slots for what a client gives each sandbox: a model token, a deploy
key, a config. Each slot has a `key` (its file name), whether it's `required` (a `PUT` without it
answers 400), and the `containers` that see it:

```yaml from=charts/yard/templates/rex-claude.yaml
  files:
    - key: token
      containers: [rex]
```

A sandbox's files are a Secret in its tenant's namespace, `yard-files.<sandbox>`, mounted read
only at `/run/yard/files/<key>` (mode 0440, group `agent`) in the containers the slot names, and
in no other. A client changes one with `PUT /v1/sandboxes/{name}/files/{key}`, and a running
sandbox sees the change without a restart, once the kubelet refreshes the mount: in a second or
two on kind, and within about a minute on any cluster. All of a sandbox's files together are at
most 512 KiB.

`rex-claude`'s slot `token` is the model token: Claude Code reads it through `YARD_LLM_TOKEN_FILE`
and its `apiKeyHelper`, set up in `yard-base`. Without it, Claude Code in the sandbox is signed out:
a task there stays `starting` at its sign-in screen until someone signs in by hand through Rex.
The image sets `apiKeyHelper` only when the `rex` container starts with the file there, so a token
given to a running sandbox takes effect after a pause and resume.

Every program in a slot's containers can read the file, the agent included. Give a sandbox only
what its agent may hold, and see [security](security.md#what-isnt-protected).

## Idle

A `ready` sandbox that nothing has used for `idle.after` is paused, and a paused one that nobody
resumed for `release_after` is released: its pod goes in both cases, and its volume stays. What
counts as being used is in [concepts](concepts.md#idle). For an operator, three rules matter:

- **An agent waiting on a person** gets `waiting_after` instead of `after`, so a question left
  overnight can be answered in the morning. Set it longer than `after`.
- **`ignore_clients`** are the names of Rex clients that aren't people: a supervisor of your own,
  a dashboard that follows every sandbox. A client by one of these names doesn't keep a sandbox
  up. At most 16.
- **`probes`** are programs in the pod deckhand asks too, before a pause: each a `port` and a
  `path`, asked as `GET http://127.0.0.1:<port><path>`, which answers
  `{"busy": true|false, "reason": "…", "last_activity": "…"}` (`reason` and `last_activity`
  optional). A sandbox is idle only when deckhand and every probe say so, and a probe that doesn't
  answer within 2 s counts as busy. At most 8.

```yaml
  idle:
    after: 15m
    waiting_after: 2h
    release_after: 1d
    ignore_clients: [dashboard]
    probes:
      - { port: 7400, path: /busy }
```

A client can override `after`, `waiting_after` and `release_after` for one sandbox, `never`
included: the template sets the default, not a ceiling. What that costs falls on the client's own
tenant. With `after: never`, the sandbox's pod runs, with its CPU and memory, until someone pauses
it. With `release_after: never`, a paused sandbox keeps its place under the template's `max` until
someone releases or deletes it, so the tenant can run one sandbox fewer of that template. In v0
an operator can't cap or forbid these overrides.

Two things keep a sandbox up that you might not expect:

- **A deckhand that doesn't answer** counts as busy: a sandbox whose Rex has hung is never paused.
  The controller logs `idle check` with the sandbox's name each time.
- **Anything connected to its Rex for more than 5 seconds**, such as Rex's app left open on
  someone's desk.

And one thing doesn't, under gVisor: **a program left running in a terminal** (a long build) keeps
a sandbox up under `runc`, but under gVisor Rex can't see a terminal's foreground program, so it
doesn't. A template whose sandboxes run long builds by hand should have a probe for them.

## Limits and queues

`max` is per tenant and per template: how many of the tenant's sandboxes of that template may be
`starting`, `ready` or `paused` at once. A released, failed or deleted sandbox has no place. A
sandbox made or resumed past `max` is `queued`, in order, and starts when a place frees: when one
is paused long enough to be released, or is deleted, or fails. A client sees its
`position` in the queue.

A paused sandbox keeps its place, so the place a paused sandbox holds frees only at its
`release_after`. A tenant that runs into `max` often wants a shorter `release_after`, or a larger
`max`.

What each sandbox may use is the template's: `resources` on each container (Kubernetes' requests and
limits, as written) and the volume's `size`. deckhand's container asks for 10m of CPU and 32 MiB,
and may use 128 MiB. Yard doesn't limit requests, tasks, or a tenant's total; Kubernetes'
`ResourceQuota` on the tenant's namespace can.

The API's own limits (body sizes, names, labels, environment) are in the
[API guide](api.md#limits).

## The controller's settings

The chart sets these from its values (see [installing](install.md#the-charts-values)).
`yard-controller serve` reads them from the environment:

| Variable | Default | Means |
| --- | --- | --- |
| `YARD_NAMESPACE` | `yard-system` | Yard's own namespace: tokens, the Lease, the egress proxy |
| `YARD_LISTEN` | `0.0.0.0:8080` | Where the API and the gateway listen |
| `YARD_EVENT_RETENTION` | `10m` | How long events, and deleted sandboxes' records, are kept. At least `10m` |
| `YARD_TASK_RETENTION` | `7d` | How long a finished task's record is kept. Shorter only for tests, and no shorter than events |
| `YARD_WAKE_TIMEOUT` | `120s` | How long the gateway holds a request for a sandbox to wake, before 504 |
| `YARD_DECKHAND_IMAGE` | `yard-system:dev` | deckhand's image, added to every sandbox: the controller's own |
| `YARD_DECKHAND_PULL_POLICY` | Kubernetes' | Its pull policy |
| `YARD_EGRESS_PROXY` | `http://yard-egress.<namespace>.svc.cluster.local:3128` | Every container's `HTTPS_PROXY`; empty for none |
| `YARD_GVISOR_RUNTIME_CLASS` | `gvisor` | The RuntimeClass for gVisor; empty when there's none, and templates that need it are left out |
| `YARD_SANDBOX_NODE_SELECTOR` | `{}` | Node labels every sandbox's pod must match, as a JSON object, beside the CPU its template names |
| `YARD_SANDBOX_TOLERATIONS` | `[]` | Taints every sandbox tolerates, as a JSON list of Kubernetes tolerations |
| `YARD_SANDBOX_IMAGE_PULL_SECRETS` | none | Pull secrets, by name and comma separated, that each tenant's namespace holds |
| `POD_NAME` | | Its name in the Lease, from the Downward API |

`yard-egress` reads only `YARD_EGRESS_LISTEN` (default `0.0.0.0:3128`).

Run one controller. A second waits for the Lease (`yard-controller` in Yard's namespace), and
takes over within 15 seconds of the first one stopping.

## Logs

The controller and the egress proxy log JSON, one line each, to standard error: `time`, `msg`,
and what it's about (`tenant`, `sandbox`, `task`, `error`).

```sh
kubectl -n yard-system logs deployment/yard-controller
kubectl -n yard-system logs deployment/yard-egress
```

The controller's that you'll want:

| `msg` | Says |
| --- | --- |
| `holding the Lease`, `waiting for the Lease` | Whether this one serves, or another does |
| `loaded`, `tenant` | What it found at start, and each tenant as it's seen or changed |
| `template left out` | A template it can't build sandboxes from, and why |
| `reconcile` | Something went wrong making or removing a sandbox's objects; it tries again in 5 s, or after the tenant's wait if Kubernetes is refusing it |
| `idle check` | deckhand didn't answer before a pause: the sandbox counts as busy |
| `deckhand`, `delivering`, `following`, `interrupted`, `canceling` | A task, as deckhand reports it |
| `deleted outside`, `record gone outside`, `volume deleted outside` | Someone deleted a sandbox's objects with `kubectl` |
| `task deleted outside` | An operator deleted a task's record with `kubectl`; with the task's phase. An unfinished task is canceled first |
| `task record gone outside` | A task's record went without the controller: its finalizer was taken off by hand |
| `a change wasn't written` | A write to Kubernetes failed, other than a refusal, or the record changed outside Yard; the client got 503 and may retry |
| `tenant refused`, `tenant still refused` | Kubernetes refused a change to the tenant's records, or a look at its sandboxes, with 403: its namespace's Role is gone (the namespace deleted, or the tenant taken out of the chart's values). The controller's own work for that tenant then waits between tries: 5 s, growing to a minute. A client's change is still tried at once and gets 503 `unavailable`; reads answer from memory. Other tenants aren't slowed. `still refused` comes at each longer wait, then at most once a minute |
| `tenant accepted again` | A change for a refused tenant went through: how long the refusals lasted, and how many there were |
| `tenant left out` | At start, or when a `YardTenant` appears, Kubernetes wouldn't show the tenant's records: 403 (its Role is gone) or 404 (no namespace). The others load; its tokens get 401 until it does. It's tried again each minute and logged each time, so giving its Role back loads it without a restart. Any other error at start stops the controller, for its restart to try again |
| `couldn't renew the Lease; stopping` | It lost the Kubernetes API, and exits rather than risk two controllers |

The egress proxy's: `tunnel` for each connection (sandbox, host, port, bytes, seconds),
`denied` for each refusal, and `upstream failed` when an allowed host couldn't be reached, each
with its reason. A client reads them for one sandbox through the API
(`GET /v1/sandboxes/{name}/egress`, or `yard egress`), for as long as the proxy's log holds them.

Neither logs a token, a file's contents, or a prompt of Yard's. A refused plain-HTTP request is
logged by its method and host alone.

A sandbox's Rex logs failed requests and warnings only. To see each request it answers, and the
server's own lines (ready, sessions restored), a template sets `REX_LOG_LEVEL` to `info` (or
`debug`) in the `rex` container's `env`; a client can't. That's a lot of log: at `info`, Rex
writes about 680 KB a minute while deckhand watches a task, so the 10 MiB a kubelet keeps by
default holds about a quarter of an hour.

deckhand says once for each connection which Rex it found: a `rex connected` line with Rex's
version, when that Rex started, and how many sessions it had, so a resume that came back without
its sessions shows there. A client reads a sandbox's Rex and deckhand logs with `yard logs`
(`--container deckhand` for deckhand's; `GET /v1/sandboxes/{name}/logs` in the API), with
`attach`.

## Troubleshooting

Each of these happened while Yard was built.

**`helm install` answers "Error: could not locate a version matching provided version string".**
Only pre-releases match what was asked for: Helm leaves them out when `--version` is a range, such
as `^0.2`, or isn't given, and takes one only by its exact version, as a release's notes give it
([installing](install.md#installing-the-chart)). An exact version that no release has answers
`not found` instead.

**A template isn't in `GET /v1/templates`.** If a `PUT` naming it answers 403
`template_not_allowed`, the tenant's `YardTenant` doesn't list it. If it answers 400
`unknown_template`, the controller left it out: look for `template left out` in its log, which
says why.

**A token answers 401** ("a request needs Authorization: Bearer with a token Yard knows"). Its
Secret is gone; or its tenant has no `YardTenant`, or isn't loaded (`tenant left out` in the
controller's log); or the token file was changed, and the checksum refuses a token with a
character wrong. A new token works once the controller has seen both its Secret and its tenant's
`YardTenant`, which takes a moment.

**A sandbox is `failed` with `start_failed`.** Its `message` is Kubernetes' reason, as it came:

| `message` | So |
| --- | --- |
| `container rex: ErrImagePull: …`, `ImagePullBackOff`, `ErrImageNeverPull` | The image can't be had. With `image_pull_policy: Never`, it isn't on the node |
| `container rex: CrashLoopBackOff: …` | The container exits. `kubectl logs -n <tenant> <sandbox> -c rex --previous` |
| `its pod failed: …` | The pod stopped for good |
| (none: it was `starting` until `start_timeout`) | Something never finished: often a volume that never binds (a `storage_class` that doesn't exist), or a node without room. `kubectl describe pod -n <tenant> <sandbox>` |
| `template … isn't on this cluster any more`, `this tenant isn't allowed template …` | The template was deleted, or taken from the tenant, since the sandbox was made |

A failed sandbox keeps its volume if it ever had one. Resume it once the cause is fixed.

**Sandboxes under gVisor never become ready.** deckhand's readiness asks Rex on its socket in
`/run/rex`, shared between containers. gVisor shares it only when the pod carries gVisor's mount
annotations (Yard adds them) and containerd passes them on: its `runsc` runtime needs
`pod_annotations = ["dev.gvisor.*"]`. See [installing](install.md).

**gVisor won't start any pod: `gvisor_sentry not usable`.** Newer gVisor releases ship a
`gvisor-bin/` folder that must sit beside `runsc`; installing `runsc` alone isn't enough.

**A sandbox never pauses.** Something counts as busy: an agent working, or waiting (it gets
`waiting_after`), a client connected (Rex's app, left open), a probe that says busy or doesn't
answer, or a deckhand that doesn't answer (`idle check` in the log). Or a client set
`idle.after: never`: `GET /v1/sandboxes/{name}` shows its `idle`.

**A sandbox paused in the middle of a build under gVisor.** Rex can't see a program running in a
terminal under gVisor, so it isn't activity. Add a probe, or use `runc` for that template.

**A task stays `waiting` under gVisor, and its screen shows a shell.** Its agent, brought back
after a pause, died while waiting for an answer, and under gVisor nothing tells that from a live
agent waiting ([tasks](tasks.md#the-promises)). Cancel it (`yard cancel ID`); the sandbox then
pauses on `idle.after`. Under `runc` the task would have failed `interrupted` within seconds.

**An agent can't reach a host.** Look for `denied` in the egress proxy's log, with the sandbox's
name: the reason says whether the host isn't in the template, isn't HTTPS, or resolves inside the
cluster. Add it to `egress.hosts`, then pause and resume the sandbox.

**A sandbox can't reach a service in the cluster that's in `egress.services`.** Its Service's
name isn't in the container's `NO_PROXY`, so the request went to the proxy, which refuses
addresses inside the cluster.

**A template change doesn't show in a running sandbox.** It shows at the next start: pause and
resume it.

**A task stays `starting` with a message.** deckhand can't deliver it yet, and says why in
`message`: most often its agent isn't one the pod was started with (the template's `agents`
changed since). It keeps trying; a pause and resume starts a pod with the template's current
agents. An agent at a dialog takes a key in its own terminal, and the task goes on
([tasks](tasks.md#a-tasks-life)). The message is in Yard's own words, never the screen's or a
tool's: the agent's screen is `yard screen SANDBOX --task ID`, and git's or Rex's own words are in
deckhand's log (`yard logs SANDBOX --container deckhand`), both with `attach`.

**A task is `failed` (`interrupted`), but its agent seems to be working on it.** deckhand was
stopped hard just after it pressed Enter: the prompt arrived, but deckhand couldn't record that
it had. Yard never types a prompt twice, so it calls the task interrupted. Read the sandbox
before retrying under a new ID, or the agent gets the prompt a second time.

**A task fails at once with `sandbox_full`.** Every Rex session in its sandbox is an unfinished
task's or a person's; `message` says how many there are. Finish or cancel a task, close a
session, or raise the template's `REX_MAX_SESSIONS` (it takes effect at the sandbox's next start).

**Every request, `/healthz` too, answers 503 after an upgrade, saying the CRDs installed aren't
the controller's.** The new release's custom resources weren't applied first. Apply them
(`kubectl apply --server-side -f crds.yaml`, from that release), and the controller starts
serving.

**Clients get 410 on their event cursors.** The controller restarted, and events are kept only
in its memory. Each client lists again and follows from the new cursor; nothing else is lost.

**The API answers 503 `unavailable`.** A write to Kubernetes failed, or a record was changed
outside Yard: the controller took Kubernetes' copy. A retry is safe; every action is idempotent.
