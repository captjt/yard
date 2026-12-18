# Yard

Rex servers as Kubernetes sandboxes. Each sandbox is a pod running one Rex server, with its home
on a volume of its own. Agents such as Claude Code work in it behind an egress allowlist; an idle
sandbox pauses (the pod goes, the volume stays) and comes back in the same conversation when
something connects to it.

Yard is the scheduler in front of them: it starts sandboxes from templates, routes to each one
through a single gateway, pauses the idle ones, and puts agents to work in them.

It's early. `yard-controller` serves Yard's public API (v0) on a local kind cluster: templates,
tenants and tokens, sandboxes and their phases, admission, files, events, idle pausing, the
gateway, and tasks with their repositories and bundles. An in-memory fake of the same API and a
conformance suite run against either. [docs/poc.md](docs/poc.md) records what the proof of
concept before it proved and taught.

## What's here

| Path | What |
| --- | --- |
| `crates/yard-controller` | Yard on Kubernetes, in one process: API v0, the gateway (`/s/<sandbox>/…`, waking paused sandboxes), the sandboxes' pods and volumes, idle pausing; and `token create` |
| `crates/deckhand` | The supervisor beside Rex in each sandbox: agents, tasks, repositories as git bundles, activity |
| `crates/yard-egress` | The sandboxes' only way out: an HTTPS proxy that lets each reach its template's hosts |
| `crates/yard-types` | API v0's types and their checks, shared by its server and clients; `openapi.json` is generated from them |
| `crates/yard-server` | API v0's HTTP layer (routes, auth, body caps, the gateway's routing), shared by the fake and the controller |
| `crates/yard-fake` | API v0 over HTTP, in memory, for clients' tests: a library and a binary |
| `crates/yard-conformance` | API v0's conformance suite, run through the API alone against the fake or a real Yard |
| `crates/yard-kind-hooks` | Dev only: the conformance suite's hooks for the kind cluster |
| `crates/yard-scripted` | Test only: `scripted`, a stand-in agent the suite moves from step to step on the kind cluster |
| `images/` | The sandbox image (`yard-base`) and the system image (`yard-system`), from one Dockerfile; and, test only, `yard-fixture` (`yard-base` with `scripted`), which no shipped image carries |
| `deploy/` | `crds.json` (generated from the controller's types), `templates/` (Yard's own templates), and `kind/`, the local cluster |
| `scripts/yard` | The `yard` CLI (`crates/yard-cli`), pointed at the kind cluster's API with the token `deploy/kind/up` minted |
| `bench/` | A build benchmark under runc and gVisor |

## Build and test

Rust as `rust-toolchain.toml` pins it (rustup picks it up):

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
scripts/check-words      # Yard names no product built on it: see the script
```

The images, for linux/arm64, from the repository root:

```sh
docker build -t yard-system:dev --target system -f images/Dockerfile .
docker build -t yard-base:dev -f images/Dockerfile .
docker build -t yard-fixture:dev -f images/fixture.Dockerfile .   # test only, after yard-base
```

## API v0

[`crates/yard-types/openapi.json`](crates/yard-types/openapi.json) is the API's OpenAPI 3.1
document. It's generated from the types in `yard-types`, and a test fails when the two differ;
after changing the types, regenerate it and commit it with the change:

```sh
UPDATE_OPENAPI=1 cargo test -p yard-types --test openapi
```

`yard-fake` serves the whole API from memory, keeping the rules a client can see: phases,
admission and queues, idle pausing, `release_after` and `ttl`, revisions, events and cursors,
scopes and tenants, tasks. It runs no pods: a start takes its template's latency on the fake's
own clock, and a task's agent does what the test says. Its control surface, on a port of its own,
moves the clock, scripts agents and injects faults. A Rust test starts one with
`yard_fake::Fake::start(Config::example())`; by hand:

```sh
cargo run -p yard-fake       # API on 127.0.0.1:7400, control on 127.0.0.1:7401
token=yard-full              # one of the example config's made-up tokens
curl -H "Authorization: Bearer $token" 127.0.0.1:7400/v1/templates
```

The conformance suite tests the contract through the API alone: one case per cell of the action
table and per rule, in groups (`core`, and `timing`, `agent` and `faults`, which need the
target's clock moved, an agent scripted or a fault injected). CI runs every group against the
fake. To list the cases, or run them against a fake started as above:

```sh
cargo run -p yard-conformance -- --list
cargo run -p yard-conformance -- --fake http://127.0.0.1:7400 http://127.0.0.1:7401
```

## Yard on Kubernetes

`yard-controller serve` is all of Yard on a cluster: one replica (a Lease keeps it to one, even
during a rollout), holding API v0, the gateway, and the sandboxes. It keeps its state in
Kubernetes, as four custom resources (`deploy/crds.json`, generated from its types:
`UPDATE_CRDS=1 cargo test -p yard-controller crds_json`):

- `YardTemplate` (cluster-wide): what a sandbox is made from: its containers, volume, file slots,
  idle times, `start_timeout`, isolation (`runc` or `gvisor`), and egress.
- `YardTenant` (cluster-wide, named after the tenant's namespace): the templates it may use.
- `YardSandbox` (in the tenant's namespace): one per sandbox, the API's record of it.
- `YardTask` (in the tenant's namespace): one per task, with its prompt, phase and times.

A sandbox is a pod (an agent-sandbox `Sandbox`), a volume `home-<name>` and a Secret
`yard-files.<name>` for its files, in its tenant's namespace. Clients' labels and annotations stay
in the `YardSandbox`; nothing they choose reaches a Kubernetes object.

Tokens are `yard_<id>_<secret>_<check>`. Each is a Secret in Yard's namespace holding its tenant,
scopes and the secret's SHA-256, never the token. One is minted into a file, written once with
mode 0600, never printed:

```sh
yard-controller token create --tenant yard --scopes read,manage,attach --out FILE
```

A template's `egress` is where its sandboxes may reach, and nothing else:

- `hosts`: names reached by HTTPS through `yard-egress` (`api.anthropic.com`, or `.github.com` for
  it and every name under it). Sandboxes find the proxy through `HTTPS_PROXY`.
- `services`: pods in the cluster reached directly, each `{namespace, selector, port}`, one
  network policy rule each. A sandbox reaches one through its Service's name, so the template
  sets `NO_PROXY` (and `no_proxy`) in its containers' env to keep that name off the proxy.

Egress is read when a sandbox starts: a template's change reaches a running sandbox at its next
start. A template that's gone, or no longer allowed, lets running sandboxes be and fails the next
start (`start_failed`); a lowered `max` stops nothing that's running.

## Tasks

A task is a prompt for an agent in a sandbox: `PUT /v1/tasks/{id}` names the sandbox (made from
the request's template if it doesn't exist yet, woken if it's paused), one of its template's
agents, the prompt, and optionally a repository given to the sandbox (`PUT /v1/repos/{repo}`, a
git bundle) and a branch of it to start from. The controller keeps the task as a `YardTask` and
moves it through its phases; deckhand, beside Rex in the sandbox, does the work.

- **Delivered once.** deckhand writes the task's journal to the sandbox's volume before it types
  anything, and types a prompt at most once, whatever restarts. Cut off before the typing began,
  the task is delivered in the next pod; cut off while it was typed, it's `interrupted`, and it's
  never typed again, though the agent may have taken that one typing.
- **A worktree each.** A task with a repository works in `~/work/.tasks/<id>`, on the branch
  `yard/<id>`, made from origin's branch (or its HEAD). `GET /v1/tasks/{id}/bundle` is that
  branch's commits since the repository was given, as a git bundle, or 204 when there are none.
  Bundles are streamed both ways and capped at 256 MiB. Repository names and branches are letters,
  digits, `.`, `_` and `-` (and `/` in a branch), with no `..` and no part starting with `.` or
  `-`; git gets them as arguments, after `--`, never through a shell.
- **Done means done.** A task is `done` once its agent has been seen working and then back at an
  empty prompt, all in one pod (Rex's program status `done` after delivery says the same).
  Anything that takes the pod away in the middle (a pause, a crash, a restart) fails it
  `interrupted`. A task waiting on a person stays `waiting` across a pause; when its sandbox is
  next ready, it's still waiting if its agent came back to its question (reporting `blocked`
  again), and `interrupted` otherwise. Readiness waits up to 30 s for that answer.
- **Cancel** (`DELETE /v1/tasks/{id}`) marks it `canceled` at once. An agent at work is
  interrupted with Escape, as a person would; one that can't be reached then is interrupted when
  its sandbox is next ready.
- **Seven days.** A finished task's record is removed 7 days after it finished
  (`YARD_TASK_RETENTION`, never less than the event retention). After that its bundle route
  answers 404: take a task's commits within those 7 days. Its branch stays in the sandbox until a
  new task with the same ID replaces it: that task gets a fresh `yard/<id>` and worktree, and the
  earlier commits on them are gone.

While a task is `delivered` or `working`, its sandbox isn't paused for being idle. While an agent
waits on a person (a task `waiting`, or any agent in the sandbox reporting `blocked`),
`idle.waiting_after` applies in place of `idle.after`. A template can also name Rex clients that
aren't people (`idle.ignore_clients`, such as a dashboard left attached), and probes: programs in
the pod that say whether they're busy, each a port and a path (`idle.probes`), asked with one
`GET` at `127.0.0.1` (2 s, 8 KiB, no redirect followed) and answering `{"busy": bool}`. A probe
that says busy, or doesn't answer, keeps the sandbox up. So does a Rex that doesn't answer
deckhand: such a sandbox is never paused for being idle, and the controller's `idle check` log
line names it with the error. Giving a sandbox a repository is activity; reading a task's bundle
isn't, since nothing that only reads keeps a sandbox up. Neither is cut off by a pause: a bundle
on its way in or out holds one off, for at most 15 minutes, the longest deckhand gets to take one
in.

**deckhand's answers are input, not truth.** deckhand runs in the sandbox, beside whatever the
agent runs, so the controller treats what it says as the sandbox's claim about itself. It reads
each answer with a size cap and a time limit, takes one only about the task it asked of (by its
uid) in the pod it asked (by generation), and nothing deckhand says can name another task,
sandbox or tenant. Every call names the sandbox it's for by uid (`x-yard-sandbox`), and deckhand
refuses one for another sandbox, so a pod that has taken over a gone pod's address isn't
delivered its prompts. A time deckhand gives for its last activity is never taken as later than
now. A bundle from a sandbox is checked no further than its header. The most a sandbox can do is
misreport its own tasks, or keep itself awake.

## A local cluster

Docker, `kubectl`, and Go (once, to install kind into `.bin/`). From the repository root:

```sh
deploy/kind/up                     # kind cluster `yard`, gVisor, agent-sandbox, the images, Yard
export KUBECONFIG=$PWD/.kube/config
scripts/yard templates                       # with the token deploy/kind/up minted
scripts/yard up sb1 --template rex-claude    # a sandbox from rex-claude, under gVisor
scripts/yard rex sb1 ls                      # this machine's rex, against the sandbox's Rex
```

`deploy/kind/up` is safe to run again, and `--build` rebuilds the images. It sets up two tenants,
`yard` and `yard-other`, with Yard's `rex-claude` template and the conformance suite's fixtures,
and mints tokens for them into `.tmp/kind/tokens/`. Everything stays in this repository (`.bin/`,
`.kube/`, `.tmp/`) and in the `kind-yard` cluster; `.bin/kind delete cluster --name yard
--kubeconfig .kube/config` removes the cluster with every sandbox and volume in it.

**The API has no TLS yet.** It's published on `127.0.0.1:7300` only (kind's port mapping), and
must not listen anywhere else: a token sent in the clear is a token anyone on the path can use.

The conformance suite against the cluster, with `yard-kind-hooks` for the hooks it can offer
there (waiting for the clock, killing a pod, deleting a sandbox outside the API, restarting the
controller, and moving the fixtures' `scripted` agent through a task):

```sh
cargo run -p yard-kind-hooks &     # on 127.0.0.1:7399
cargo run -p yard-conformance -- --target .tmp/kind/target.json --group core
cargo run -p yard-conformance -- --target .tmp/kind/target.json --group agent --group timing --group faults --slow
```

`deploy/kind/check-tasks` (with the hooks running) checks what the suite can't reach through the
API: a pod cut at each point of a task, a delivery cut short by a controller or deckhand restart,
a cancel that can't reach its agent, idle's clients and probes, and a token without `attach`.

What the proof of concept found is in [docs/poc.md](docs/poc.md).
