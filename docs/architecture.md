# Architecture

How Yard is put together, for someone about to change it: the parts, how a request moves
through them, what a sandbox is in Kubernetes, why the controller is the only writer, and where
each piece of code lives. The words are those of [concepts](concepts.md). How to build and test a
change is in [`CONTRIBUTING.md`](../CONTRIBUTING.md).

- [The parts](#the-parts)
- [How a request moves](#how-a-request-moves)
- [What a sandbox is in Kubernetes](#what-a-sandbox-is-in-kubernetes)
- [Why the controller is the only writer](#why-the-controller-is-the-only-writer)
- [deckhand](#deckhand)
- [yard-egress](#yard-egress)
- [One set of rules, two implementations](#one-set-of-rules-two-implementations)
- [The crates](#the-crates)
- [Images](#images)

## The parts

```mermaid
flowchart LR
    client["Client<br/>(yard CLI, a script, a program)"]
    subgraph system["yard-system namespace"]
        controller["yard-controller<br/>API v0 · gateway · admission · idle · reconcile"]
        egress["yard-egress<br/>HTTPS proxy"]
    end
    subgraph tenant["a tenant's namespace"]
        record[("YardSandbox<br/>YardTask")]
        subgraph pod["a sandbox's pod"]
            rex["Rex"]
            deckhand["deckhand"]
        end
        volume[("home volume")]
    end
    kube["Kubernetes API<br/>+ agent-sandbox"]
    internet(["allowed hosts"])

    client -- "HTTP, Bearer token" --> controller
    controller -- "records, pods, volumes, Secrets" --> kube
    kube --> record
    kube --> pod
    controller -- "gateway: /s/NAME/api" --> rex
    controller -- "tasks, idle, repos" --> deckhand
    deckhand -- "Unix socket" --> rex
    pod --- volume
    pod -- "CONNECT, allowed hosts only" --> egress
    egress --> internet
```

- **yard-controller** is all of Yard on a cluster, in one process: API v0, the gateway, admission
  and the queues, idle, timers, and the reconciler that keeps each sandbox's Kubernetes objects as
  its record says. One replica serves at a time, held to one by a Lease.
- **yard-egress** is the sandboxes' only way out: an HTTPS proxy that lets each reach its
  template's hosts.
- **agent-sandbox**
  ([kubernetes-sigs/agent-sandbox](https://github.com/kubernetes-sigs/agent-sandbox)) runs each
  sandbox's pod from a `Sandbox` object the controller makes. Yard uses it for the pod alone: not
  its warm pools or claims, and not its volumes.
- **A sandbox's pod** runs Rex, deckhand beside it, and any other containers its template adds,
  sharing the home volume and an in-memory `/run/rex` that holds Rex's socket.

## How a request moves

Every request reaches `yard_server::router` first (`crates/yard-server`). It checks the token
(401) and the route's scope (403), parses the path, the query and the body against
`yard-types`, enforces the body limits (413), and hands a typed call to a `Backend`. The
controller's `Backend` is `crates/yard-controller/src/api.rs`; the fake's is
`crates/yard-fake/src/api.rs`. Neither parses a request its own way.

**A `PUT /v1/sandboxes/sb1`**, on the controller:

1. `api.rs` takes the tenant's lock and opens a transaction (`store::Tx`): a working copy of the
   records the decision touches.
2. `store.rs` decides: it compares the spec with the record, if there's one (200 or 409), or makes
   a record and admits it (`starting`) or queues it (`queued`).
3. The commit writes the `YardSandbox`, whole, compared on `resourceVersion`; then puts it in
   memory; then sends the event. The lock is let go, and the API answers 201.
4. `reconcile.rs`, outside the lock, sees a `starting` record and makes what it needs: the volume
   `home-sb1` and the `Sandbox` `sb1`, from the template as it is now (the API wrote the Secret
   `yard-files.sb1` during the `PUT`).
   agent-sandbox makes the pod.
5. `watch.rs` sees the pod become ready, and asks for a decision: `become_ready`, under the lock,
   only if the record is still `starting` at that generation. Its commit sends `ready`.

**A request through the gateway**, `GET /s/sb1/api/control`: `yard-server` checks `attach` and
strips the credentials; the controller wakes the sandbox if it's `paused` (a decision like any
other), holds the request until it's `ready` (up to `YARD_WAKE_TIMEOUT`), counts it as activity,
and passes it to the pod's address on Rex's port (`gateway.rs`), WebSocket upgrades included.

**A task**, `PUT /v1/tasks/t1`: the decision writes a `YardTask`, and makes, resumes or waits
for its sandbox as above. `tasks.rs` then runs one loop per task with something to do: once the
sandbox is `ready`, it asks deckhand to deliver (`POST /v1/tasks` on the pod), then follows the
agent (`GET /v1/tasks/{uid}`, a long poll). Each answer is read outside the lock, and decided
under it only if the task's phase and its sandbox's uid and generation are still what it asked
about.

**Time** (`timers.rs`): one loop per tenant sleeps until the next deadline in the records
(`start_timeout`, idle, `release_after`, `ttl`, retention), or until a commit wakes it. Before an
idle pause it asks deckhand, outside the lock, then checks again under it.

## What a sandbox is in Kubernetes

| Object | Name | Namespace | Exists | Holds |
| --- | --- | --- | --- | --- |
| `YardSandbox` (`yard.dev/v1alpha1`) | the sandbox's | the tenant's | From the first `PUT` until its record goes, after it's deleted | The spec as sent (without file contents), labels, annotations, and Yard's status: uid, revision, phase, reason, generation, volume, file revisions, times |
| `PersistentVolumeClaim` | `home-<name>` | the tenant's | From its first start until it's deleted | The home volume, `/home/agent` |
| `Secret` | `yard-files.<name>` | the tenant's | From the first `PUT` until it's deleted | Its files (none is fine), mounted at `/run/yard/files/` |
| `Sandbox` (`agents.x-k8s.io/v1beta1`) | the sandbox's | the tenant's | Only while it's `starting` or `ready` | The pod's spec; agent-sandbox makes the pod from it |
| `YardTask` (`yard.dev/v1alpha1`) | the task's ID | the tenant's | From its `PUT` until 7 days after it finished | Its spec and prompt, and Yard's status |

Each carries only Yard's own keys: `yard.dev/sandbox` and `yard.dev/uid` (which incarnation of
the name it belongs to), and on the pod `yard.dev/role: sandbox` and `yard.dev/template`, which the
network policies select, and the annotation `yard.dev/egress-hosts`, which yard-egress reads. A
client's labels and annotations stay in the `YardSandbox`.

Each tenant's namespace also has two network policies that every sandbox shares, applied with
the tenant (`yard-sandbox-ingress`, `yard-sandbox-egress`), and one per template with
`egress.services` (`yard-services-<template>`), which the controller writes.

Why it's built this way:

- **The `Sandbox` exists only while a pod should.** A pause, a release or a failure deletes it;
  a resume makes it again. So every start takes one path, from the template as it is then, and a
  template's change reaches a sandbox at its next start. agent-sandbox doesn't roll a running pod
  when its template changes, so this is also how an upgrade reaches one.
- **Yard owns the volume.** agent-sandbox's own volume templates aren't used, so a volume's life
  is Yard's alone: kept across pauses and releases, deleted only by Yard.
- **A deleted sandbox's record is kept** as `deleted` for as long as events are, so a client that
  missed the event can still read what happened. A finalizer (`yard.dev/cleanup`) keeps a
  `YardSandbox` deleted with `kubectl` until the controller has removed what it had. A `YardTask`
  has one too, so that deleting it with `kubectl` (an operator's way to remove a task's record)
  waits until nothing is owed its agent: an unfinished task is canceled (`external`) first, and
  its record goes once deckhand has interrupted the agent.

## Why the controller is the only writer

A client that lists and then watches must miss nothing and never hold a stale copy. So:

- **One writer.** Only the controller writes a phase, and only one controller runs: a Lease
  (`yard-controller` in Yard's namespace, 15 s, renewed every 5 s) is taken before it serves, and
  it exits the moment it can't renew. The Deployment runs one replica with `Recreate` as well.
- **One lock per tenant.** A decision is made under the tenant's lock, on a copy of the records it
  touches. Nothing slow happens under the lock: no pods, Secrets or volumes, no calls to a
  sandbox. Those follow from the records, in the reconciler.
- **Write, then remember, then tell.** A commit writes each record to Kubernetes (the whole
  object, compared on `resourceVersion`), then puts it in memory, then sends its event. An event
  is never ahead of what Kubernetes holds, and a list and its cursor, read under the same lock,
  are from one moment.
- **Kubernetes wins a conflict.** A write that finds the record changed by someone else takes
  Kubernetes' copy and answers 503; the client retries, and every action is idempotent.
- **Level-triggered.** The reconciler reads what's there and does the next thing. A missed watch
  event, a failed call or a restart costs a little time and nothing else. It looks at a sandbox
  whenever a decision touches it, a watch sees one of its objects move, and every 30 s.
- **Deadlines from the records.** Every timer is worked out from times stored in the record, so a
  restart keeps them.
- **Events in memory.** Events live only in the controller's memory, at least 10 minutes. A restart
  starts a new epoch, and every cursor from before it answers 410. There's no database.

## deckhand

deckhand (`crates/deckhand`) runs beside Rex in every sandbox, added by the controller from
`YARD_DECKHAND_IMAGE`. It reaches Rex over the pod's Unix socket as the same user, which Rex's
peer-credential check admits, and serves a small HTTP API on port 7298 that the controller (and
the gateway's `/s/{name}/deckhand/…`) reach:

| Route | Does |
| --- | --- |
| `GET /livez` | deckhand answers: Kubernetes' liveness probe. It never asks Rex, so a slow Rex never gets deckhand restarted |
| `GET /healthz` | Rex answers on its socket |
| `GET /v1/agents`, `GET /v1/screen` | Every terminal with a program status; the last lines of one |
| `GET /v1/activity` | Whether anything is going on, and whether an agent waits, with the template's `ignore_client` and `probe` rules |
| `POST /v1/prompt` | Types into a terminal, after reading it |
| `POST /v1/tasks`, `GET /v1/tasks/{uid}`, `DELETE /v1/tasks/{uid}` | Deliver a task once; what became of it; cancel it |
| `GET /v1/repos`, `PUT /v1/repos/{name}`, `GET /v1/repos/{name}/bundle` | Repositories in, as bundles; a branch's commits out |

Three things make tasks keep their promises (`crates/deckhand/src/tasks.rs`):

- **The journal** (`~/.yard/tasks/<uid>.json`, on the volume) is written before anything is typed
  (`typing`, with Rex's boot ID) and again once the agent took the prompt (`delivered`). A delivery
  that finds `typing` was cut off: it's `interrupted`, never typed again.
- **The latch**: `done` only after the agent was seen working, then back at an empty prompt, in
  one boot of Rex. It's kept in memory; the controller tells a restarted deckhand what it had
  already seen (`seen=working`), so a deckhand restart loses nothing.
- **The settle**: at a new pod's start, a task that was `waiting` is answered the moment its agent
  says anything in this boot of Rex, or after 30 s.

Its rule throughout: never type into an agent without first reading its screen and program
status. A resumed Claude Code can open with a one-time dialog, and text typed into a dialog is
lost or, worse, answers it.

## yard-egress

yard-egress (`crates/yard-egress`) listens on port 3128 in Yard's namespace. A sandbox's pod
carries its template's hosts in the annotation `yard.dev/egress-hosts`, written when the pod is
made. The proxy watches the sandbox pods of every tenant (each `YardTenant` names a namespace),
keeps a map from pod address to hosts, and answers each `CONNECT` from it. See
[security](security.md#egress) for its rules.

## One set of rules, two implementations

The rules a client sees are written twice: in `yard-fake` (`crates/yard-fake/src/state.rs`), all
in memory, and in the controller (`crates/yard-controller/src/store.rs` and `tasks.rs`), on
Kubernetes. The conformance suite (`crates/yard-conformance`) holds them to each other: one case
per cell of the [action table](api.md#what-each-action-does-in-each-phase) and per rule, run
through the API alone, against either. A change to a rule changes both, and a case.

Where the two differ, it's for what only a cluster has: a pod is ready when Kubernetes says so,
a failed start keeps its volume only if it was ever bound, `message` carries Kubernetes' words,
and deadlines land when a timer runs rather than at the exact instant. See
[building a client](clients.md#where-the-fake-and-a-real-yard-differ).

## The crates

| Path | What |
| --- | --- |
| `crates/yard-types` | API v0's types and their checks, shared by its server and clients; `openapi.json` is generated from them |
| `crates/yard-server` | API v0's HTTP layer (routes, tokens and scopes, body limits, the gateway's routing and credential stripping), shared by the fake and the controller |
| `crates/yard-controller` | Yard on Kubernetes, in one process: API v0, the gateway, the sandboxes' pods and volumes, idle, tasks; and `token create` |
| `crates/deckhand` | The supervisor beside Rex in each sandbox: tasks, repositories as git bundles, activity |
| `crates/yard-egress` | The sandboxes' only way out: an HTTPS proxy that lets each reach its template's hosts |
| `crates/yard-fake` | API v0 over HTTP, in memory, for clients' tests: a library and a binary |
| `crates/yard-conformance` | API v0's conformance suite, run through the API alone against the fake or a real Yard |
| `crates/yard-cli` | `yard`, the command line, on API v0 alone |
| `crates/yard-kind-hooks` | Dev only: the conformance suite's hooks for the local kind cluster |
| `crates/yard-scripted` | Test only: `scripted`, a stand-in agent the suite moves from step to step on the local cluster |

And beside them:

| Path | What |
| --- | --- |
| `charts/yard/` | The Helm chart: the controller, the egress proxy, `rex-claude`, and each tenant. Its `crds/` hold Yard's four custom resources, generated from the controller's types (`UPDATE_CRDS=1 cargo test -p yard-controller crds`) |
| `deploy/kind/` | The local cluster: `up`, which installs the chart with `values.yaml`; the fixtures the conformance suite needs; and `check-tasks` and `check-cli` |
| `images/` | The images, from one Dockerfile, for amd64 and arm64: `yard-system` (the controller, the proxy and deckhand), `yard-base` (a sandbox: Rex, Claude Code) and `yard-fake`; and, test only, `yard-fixture` (`yard-base` with `scripted`) |
| `scripts/` | `ci` (every gate), `check-words`, `check-docs`, `check-chart`, `check-license`, `check-pins`, `third-party-notices`, `release` (with `glibc-floor`, its check of the Linux binaries) and `install.sh`; and `yard`, the command line pointed at the local cluster |
| `bench/` | A build benchmark under runc and gVisor |

## Images

`images/Dockerfile` builds Yard's images for `linux/amd64` and `linux/arm64`, from the
repository root (`--platform` for another CPU than the machine's):

```sh
docker build -t yard-system:dev --target system -f images/Dockerfile .
docker build -t yard-base:dev -f images/Dockerfile .
docker build -t yard-fake:dev --target fake -f images/Dockerfile .
docker build -t yard-fixture:dev -f images/fixture.Dockerfile .   # test only, after yard-base
```

Every `FROM` names its image by digest, beside the tag it was taken from, so an image is built
from the same parts each time. To move one, run `docker buildx imagetools inspect IMAGE:TAG` and
put the Digest it prints after the tag.

- `yard-system`: `yard-controller`, `yard-egress` and deckhand, on Debian slim, with the licence and
  the third-party notices in `/usr/share/doc/yard/`. The controller and the proxy run as uid 65532;
  the controller adds deckhand from this image to every sandbox's pod, where it runs as the agent's
  uid.
- `yard-base`: a sandbox. Rex (pinned, checked against its published SHA-256), git, Node.js,
  ripgrep, and Claude Code (pinned, its updater off), as the user `agent` (uid 1000) with its
  home on the sandbox's volume.
- `yard-fake`: `yard-fake` alone (and the licence and notices, as in `yard-system`), for clients'
  tests: the API on 7400, its control surface on 7401.
- `yard-fixture`: `yard-base` with `scripted`, the test agent. No image Yard ships carries it.
