# Concepts

The words Yard uses, what each one means, and the rules that go with it. Every other page uses
these words in these senses and links here for them.

Yard runs [Rex](https://www.superlogical.com/rex/docs) servers as sandboxes on Kubernetes. Rex is
a terminal multiplexer with a server: it holds sessions and panes that programs run in (a shell,
a coding agent such as Claude Code), and clients attach to it to watch and type. Yard gives each
Rex server a pod, a volume and a fence, starts and stops them on demand, and can hand an agent in
one a prompt and bring its commits back.

- [Sandbox](#sandbox)
- [Template](#template)
- [Tenant](#tenant)
- [Token and scopes](#token-and-scopes)
- [Phases](#phases)
- [Generation and revision](#generation-and-revision)
- [Pause, resume, release, delete](#pause-resume-release-delete)
- [Idle](#idle)
- [Admission and the queue](#admission-and-the-queue)
- [The gateway](#the-gateway)
- [deckhand](#deckhand)
- [Egress](#egress)
- [Files, env, labels and annotations](#files-env-labels-and-annotations)
- [Tasks](#tasks)
- [Repositories and bundles](#repositories-and-bundles)
- [Events and cursors](#events-and-cursors)
- [The controller](#the-controller)
- [Who's who](#whos-who)

## Sandbox

A **sandbox** is one Rex server with a home of its own. It has:

- a **name**, chosen by its client and kept for as long as it exists;
- a **uid**, Yard's own, new each time the name is made again after a delete;
- a **pod** while it runs, with Rex and [deckhand](#deckhand) in it, and any other containers its
  template adds;
- a **home volume**, mounted at `/home/agent`, that outlives the pod. Rex keeps its sessions there,
  and agents keep their conversations there, so a sandbox that stops and starts again comes back
  where it was.

Every container runs as uid 1000 with no Kubernetes credentials, behind a network policy, and,
when its template says so, under [gVisor](https://gvisor.dev). See [security](security.md).

A sandbox is made with `PUT /v1/sandboxes/{name}`, from a [template](#template). That `PUT` is
create-or-get: sent twice with the same spec it makes one sandbox. See [the API guide](api.md).

## Template

A **template** is what a sandbox is made from: its containers and images, the size of its
volume, its [file slots](#files-env-labels-and-annotations), its [idle](#idle) times, how long a
start may take (`start_timeout`), its isolation (`gvisor` or `runc`), where it may reach
([egress](#egress)), which agents it has, and whether it takes [tasks](#tasks).

A template is cluster configuration, not something the API makes. The operator applies a
`YardTemplate` object with `kubectl`; the API only lists and reads templates. A template is
cluster-wide, and each [tenant](#tenant) is allowed some of them.

A template's **`max`** is how many sandboxes of it a tenant may have at once, counting those
`starting`, `ready` and `paused`. It's counted per tenant: two tenants with the same template each
get `max`.

A template's change reaches a sandbox at its next start, never a running pod. A template that's
removed, or no longer allowed, leaves running sandboxes alone and fails their next start. A
lowered `max` stops nothing that's running.

Yard ships one template with its chart, `rex-claude`: Rex with Claude Code, under gVisor
([`charts/yard/templates/rex-claude.yaml`](../charts/yard/templates/rex-claude.yaml)). Writing
your own is in [operating Yard](operating.md#writing-a-template).

## Tenant

A **tenant** is one Kubernetes namespace and everything in it: its sandboxes, tasks, events and
names. Names of sandboxes and tasks are unique within a tenant, and every list, read and event is
the tenant's own. One tenant can't see, name or reach another's sandboxes, through the API or the
network.

A `YardTenant` object, cluster-wide and named after its namespace, lists the templates the tenant
may use. A single-user install has one tenant.

## Token and scopes

A **token** belongs to one tenant and holds one or more **scopes**:

| Scope | Allows |
| --- | --- |
| `read` | Listing and reading templates, sandboxes, tasks and events, and where a sandbox reached |
| `manage` | Making, pausing, resuming, changing and deleting sandboxes; files; putting repositories in; tasks and their bundles |
| `attach` | The [gateway](#the-gateway): full control of a sandbox's Rex, and its deckhand; its containers' logs |

No scope implies another. A token for a script that only starts tasks needs `read` and `manage`,
not `attach`.

A token looks like `yard_<id>_<secret>_<check>`. The operator mints one into a file with
`yard-controller token create`; it's written once, with mode 0600, and never printed. Yard keeps
only the secret's SHA-256. Every request carries the token as `Authorization: Bearer <token>`.
See [operating Yard](operating.md#tokens).

## Phases

A sandbox is always in one **phase**:

```text
            ┌──────────── resume ────────────┐
            ▼                                │
 queued ─▶ starting ─▶ ready ─── pause ─▶ paused ─── DELETE keep ─▶ released
   │          │          │                   │                          │
   └──────────┴──────────┴─── DELETE ────────┴──────────────────────────┴─▶ deleted
              └─▶ failed (with a reason)
```

| Phase | Pod | Volume | Counts against `max` | A connection wakes it | Ends by itself |
| --- | --- | --- | --- | --- | --- |
| `queued` | No | No, or kept if it was resumed from `released` or `failed` | No | | When a place comes free |
| `starting` | Yes | Yes | Yes | | `failed` after `start_timeout` |
| `ready` | Yes | Yes | Yes | | `paused` when [idle](#idle) |
| `paused` | No | Kept | **Yes**: it keeps its place | Yes | `released` after `idle.release_after` |
| `released` | No | Kept | No | No | `deleted` after its `ttl` |
| `failed` | No | Kept if it had one | No | No | `deleted` after its `ttl` |
| `deleted` | No | No | No | | Its record goes when events do |

A sandbox also has a **reason**, a word for why it's in its phase, and sometimes a **message**,
in people's words:

| Reason | Phase | Means |
| --- | --- | --- |
| `created` | `starting` | Made, and admitted at once |
| `admitted` | `starting` | It was `queued`, and a place came free |
| `resumed` | `starting`, `queued` | A resume, a task, or a connection through the gateway woke it |
| `restarted` | `starting` | Its pod died (its node went, it ran out of memory), and a new one is starting on the same volume |
| `requested` | `paused`, `released`, `deleted` | A client asked |
| `idle` | `paused` | Nothing happened in it for its idle time |
| `release_after` | `released` | It was paused longer than `idle.release_after` |
| `ttl` | `deleted` | It was released or failed longer than its `ttl` |
| `external` | `deleted` | Its objects were deleted in the cluster, outside the API |
| `start_failed` | `failed` | Its pod couldn't start; `message` says why, in Kubernetes' words |
| `start_timeout` | `failed` | It wasn't ready within its template's `start_timeout` |

A `ready` sandbox has no reason. More reasons may come; a client should treat one it doesn't
know as it would no reason.

Some rules that follow from the table:

- A `paused` sandbox keeps its place under `max`, so a resume from `paused` never queues.
- A `released` sandbox has given its place up: its resume goes through
  [admission](#admission-and-the-queue) like a new sandbox, and can be `queued`.
- A `failed` start may be tried again with a resume.
- A `deleted` sandbox's record stays for as long as events are kept (at least 10 minutes). A `PUT`
  to its name makes a new sandbox, with a new uid and an empty volume.

What every action does in every phase is in [the API
guide](api.md#what-each-action-does-in-each-phase).

## Generation and revision

A sandbox's **generation** goes up by one each time a pod starts for it: 0 before its first. A
pod that dies and is replaced raises it; a deckhand container that restarts alone doesn't. A
[task](#tasks) is only ever called `done` within one generation.

A sandbox's **revision** changes when its annotations or one of its files change, and only then:
a phase change never moves it. It's opaque (compare it, never parse it) and it's what
`PATCH`'s `If-Match` names. Each file has a revision of its own too.

## Pause, resume, release, delete

- **Pause** deletes the pod and keeps the volume and the sandbox's place under `max`. Every
  container gets SIGTERM and the template's `stop_grace` (60 s by default) to stop, so Rex saves
  its sessions. On a local cluster a quiet pod is gone in 1 to 2 s.
- **Resume** starts a pod again on the same volume, from the template as it is now. From `paused`
  it's `starting` at once; on a local cluster, `ready` about a second later. Rex restores its
  sessions, and an agent such as Claude Code comes back in the same conversation, though not in
  the same process: what was on its screen may not be there after.
- **Release** (`DELETE ?volume=keep`) is a pause that also gives up the place under `max`. A
  released sandbox doesn't wake on a connection, and it's deleted after its `ttl` (7 days by
  default).
- **Delete** (`DELETE ?volume=delete`) removes the pod, the volume and the files. There's no
  default: a `DELETE` without `volume` is refused, so a forgotten parameter can't delete a volume.

Pause and resume are idempotent: a second pause of a paused sandbox answers it as it is.

## Idle

A `ready` sandbox that nothing is happening in is **paused** after its idle time, so an idle pod
doesn't hold a node. The rules, from its template and optionally its spec:

| Rule | Default | Means |
| --- | --- | --- |
| `idle.after` | 15m | How long a `ready` sandbox may sit idle before it's paused |
| `idle.waiting_after` | `idle.after` | The same, while an agent in it waits on a person (a task `waiting`, or any agent reporting `blocked`) |
| `idle.release_after` | 24h | How long a `paused` sandbox keeps its place before it's released |
| `ttl` | 7d | How long a `released` or `failed` sandbox is kept before it's deleted |

Each takes a [duration](api.md#durations) or `never`.

What counts as something happening, and so keeps a sandbox up:

- a request to its Rex through the [gateway](#the-gateway);
- a Rex client connected for 5 s or more (a person attached), unless the template names that
  client in `idle.ignore_clients`;
- an agent at work, or a program other than a shell in front of a terminal (a build someone left
  running). Under gVisor, Rex can't see a terminal's foreground program, so a program left running
  in a shell doesn't hold a gVisor sandbox up;
- a task in it that isn't finished or `waiting`: one not yet delivered, `delivered` or
  `working`;
- a repository being put in;
- a template's **probe** that says it's busy, or doesn't answer (`idle.probes`: a port and a path
  in the pod that answers `{"busy": true|false}`);
- a deckhand that doesn't answer. A sandbox Yard can't read is never paused for being idle.

Reading isn't activity: polling the API, reading a screen through deckhand's routes or reading a
task's bundle keeps nothing up. A bundle on its way in or out does hold off an idle pause until
it's through (15 minutes at most), so idle never cuts one off; a pause, release or delete someone
asks for doesn't wait.

## Admission and the queue

Yard decides whether a sandbox can start now. When its template's `max` is reached for the
tenant, the sandbox is `queued`, with a **position** (from 1) in its queue. There's one queue per
tenant and template, first in, first out, so a full template never holds up another. When a
place comes free, the head of the queue is `admitted` and starts.

Clients don't count capacity: they make the sandbox and watch its phase.

## The gateway

The **gateway** is how a client reaches inside a sandbox: `/s/{name}/api/…` is the sandbox's Rex,
and `/s/{name}/deckhand/…` is its [deckhand](#deckhand). Both need a token with `attach`, and
both drop the token (`Authorization`, `Proxy-Authorization` and any cookie named `yard…`) before
the request reaches the sandbox, so nothing in a sandbox ever sees a token.

- A connection to a `paused` sandbox's Rex **wakes** it, and is held until it's `ready` (120 s at
  most, then 504 `wake_timeout`). WebSockets pass through.
- deckhand's routes never wake a sandbox: they answer 409 unless it's `ready`.

Rex treats every caller behind the gateway as one anonymous client with full access, so `attach`
is the only thing between a token and typing into a pane. Rex's own clients can't send a token
yet; the `yard` command line runs a local proxy that adds it. See [the CLI](cli.md).

## deckhand

**deckhand** is Yard's supervisor beside Rex in every sandbox. Yard adds it to every pod; a
template can't. It reaches Rex over the pod's Unix socket and:

- says whether the sandbox is busy, for [idle](#idle);
- delivers a [task](#tasks)'s prompt, once, after reading the agent's screen, and reports what
  became of it;
- takes [repositories](#repositories-and-bundles) in and gives a task's commits back, as git
  bundles.

deckhand runs beside whatever the agent runs, as the same user, so Yard treats what it says as
the sandbox's claim about itself, never as truth about anything else. The most a sandbox can do
is misreport its own tasks, or keep itself awake. See [security](security.md#deckhand).

## Egress

A sandbox reaches nothing but what its template's **egress** names:

- `hosts`: names it may reach by HTTPS, through **yard-egress**, Yard's proxy. `api.anthropic.com`
  is that host on port 443; `.github.com` is `github.com` and every name under it. Plain HTTP, IP
  addresses (unless listed) and anything inside the cluster are refused, even when an allowed name
  resolves to an address inside it.
- `services`: pods in the cluster it may reach directly, each a namespace, a label selector and a
  port.

Everything else (another sandbox, Yard itself, the Kubernetes API, the internet) is refused by a
network policy. Egress is read when a pod starts, so a change reaches a sandbox at its next start.
See [operating Yard](operating.md#egress) and [security](security.md#egress).

## Files, env, labels and annotations

A sandbox's spec carries four kinds of data, each for one purpose:

| | Files | Env | Labels | Annotations |
| --- | --- | --- | --- | --- |
| For | Secrets: a model token, a key | Plain settings | Finding sandboxes and tasks (`?label=k=v`) | What a client needs to remember about a sandbox |
| Where it ends up | `/run/yard/files/<key>`, read only, in the containers the slot names | Every container's environment | Yard's record only | Yard's record only |
| Changed later | `PUT …/files/{key}`: a running pod sees it within about a minute | No | No | `PATCH`, with `If-Match` |
| Limits | 512 KiB in all | 64 variables, 4 KiB each, 32 KiB in all | 64; values up to 63 characters | 4 KiB each, 64 KiB in all |

- **Files** fill the template's **file slots**: a template says which keys a sandbox may (or must)
  be given, and which containers see each. A file's contents are never shown back: the API shows
  its key and a revision.
- **Env** is for values that aren't secret. Yard sets `YARD_SANDBOX` (the sandbox's name) and the
  proxy variables; a client can't set `YARD_*`, `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY` or
  `ALL_PROXY`, nor `REX_*`, which say how Rex runs and are the template's.
- **Labels** and **annotations** are the client's. Yard never interprets them and never copies
  them onto a pod or any Kubernetes object, so a client's label can't match a network policy.
  Keys under `yard.dev/` are Yard's own, and a client can't set them.

## Tasks

A **task** is one prompt for one **agent** in one sandbox: `PUT /v1/tasks/{id}` names the
sandbox, one of its template's agents, the prompt, and optionally a
[repository](#repositories-and-bundles) to work in. Yard makes the sandbox if it isn't there,
wakes it if it's paused, waits for it to be ready, and has deckhand type the prompt. A task moves
through these phases:

| Phase | Means |
| --- | --- |
| `queued` | Its sandbox is waiting for admission |
| `starting` | Its prompt isn't delivered yet: its sandbox is starting, or deckhand hasn't typed it |
| `delivered` | deckhand typed the prompt |
| `working` | The agent is at work |
| `waiting` | The agent is waiting on a person |
| `done` | The agent was seen working, then back at an empty prompt, in one pod |
| `failed` | It ended without finishing; `reason` says why |
| `canceled` | A client canceled it |

A task is **delivered at most once**, and **never called `done` wrongly**: anything that takes the
pod away in the middle fails it `interrupted`. A task's promises, and what a pause or a lost pod
does to one, are in [tasks](tasks.md).

## Repositories and bundles

Code goes into a sandbox and comes back out as **git bundles**, so a sandbox needs no git
credentials:

- `PUT /v1/sandboxes/{name}/repos/{repo}` takes a bundle and clones it at `~/work/<repo>` in the
  sandbox, or fetches into the clone already there.
- A task with `repo` works in a **worktree** of its own, `~/work/.tasks/<id>`, on a **branch** of
  its own, `yard/<id>`.
- `GET /v1/tasks/{id}/bundle` answers that branch's commits since the repository went in, as a
  bundle, or 204 when there are none.

Both routes need `manage`, not `attach`. Bundles are capped at 256 MiB. See
[tasks](tasks.md#code-in-commits-out).

## Events and cursors

Every change to a tenant's sandboxes and tasks is an **event**, in one ordered stream per tenant
(`GET /v1/events`). A **cursor** marks a place in that stream. Every list answers with a cursor
taken at the same moment, so a client that lists and then watches from that cursor misses
nothing. A poll waits up to 30 s for an event.

Events are kept at least 10 minutes. A cursor older than that, or from before the controller
restarted, answers 410: the client lists again. See [the API guide](api.md#events-and-cursors).

## The controller

The **controller** (`yard-controller`) is all of Yard on a cluster, in one process: the API, the
gateway, admission, idle, and the work that keeps each sandbox's pod, volume and Secret as its
record says. It's the only writer of a sandbox's or a task's phase. It keeps its state in
Kubernetes, as four custom resources:

| Resource | Scope | Holds | Written by |
| --- | --- | --- | --- |
| `YardTemplate` | Cluster | A template | The operator |
| `YardTenant` | Cluster, named after its namespace | The templates a tenant may use | The operator |
| `YardSandbox` | The tenant's namespace | One sandbox: its spec, labels, annotations, phase and times | The controller |
| `YardTask` | The tenant's namespace | One task: its spec, prompt, phase and times | The controller |

There's no database. One controller serves at a time, held to one by a Lease. See
[architecture](architecture.md).

## Who's who

- The **operator** runs Yard on a cluster: installs it, applies templates and tenants, mints
  tokens. See [installing](install.md) and [operating](operating.md).
- A **client** uses a Yard through its API with a token: a person with the `yard` command line,
  or a program. See [the API guide](api.md), [the CLI](cli.md) and [tasks](tasks.md).
- A program that builds on API v0 tests against `yard-fake` and the conformance suite. See
  [building a client](clients.md).
