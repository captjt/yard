# Yard

Rex servers as Kubernetes sandboxes. Each sandbox is a pod running one Rex server, with its home
on a volume of its own. Agents such as Claude Code work in it behind an egress allowlist; an idle
sandbox pauses (the pod goes, the volume stays) and comes back in the same conversation when
something connects to it.

Yard is the scheduler in front of them: it starts sandboxes from templates, routes to each one
through a single gateway, pauses the idle ones, and puts agents to work in them.

It's early. The proof of concept runs on a local kind cluster, and [docs/poc.md](docs/poc.md)
records what it proved and taught. Yard's public API (v0) is being built on top of it: its types,
an in-memory fake of it and a conformance suite exist; the server doesn't yet.

## What's here

| Path | What |
| --- | --- |
| `crates/yard-controller` | The gateway (`/s/<sandbox>/…`, waking paused sandboxes) and the idle controller |
| `crates/deckhand` | The supervisor beside Rex in each sandbox: agents, tasks, repositories as git bundles, activity |
| `crates/yard-egress` | The sandboxes' only way out: an HTTPS proxy with a hostname allowlist |
| `crates/yard-types` | API v0's types and their checks, shared by its server and clients; `openapi.json` is generated from them |
| `crates/yard-fake` | API v0 over HTTP, in memory, for clients' tests: a library and a binary |
| `crates/yard-conformance` | API v0's conformance suite, run through the API alone against the fake or a real Yard |
| `images/` | The sandbox image (`yard-base`) and the system image (`yard-system`), from one Dockerfile |
| `deploy/kind/` | The local kind cluster: its config and manifests |
| `scripts/yard` | The proof of concept's command line, until the `yard` CLI replaces it |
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

## A local cluster

Docker, `kubectl`, and Go (once, to install kind into `.bin/`). From the repository root:

```sh
deploy/kind/up                     # kind cluster `yard`, gVisor, agent-sandbox, the images, Yard
export KUBECONFIG=$PWD/.kube/config
scripts/yard up sb1 --gvisor       # a sandbox, through the gateway on 127.0.0.1:7300
scripts/yard rex sb1 ls
```

`deploy/kind/up` is safe to run again, and `--build` rebuilds the images. Everything stays in
this repository (`.bin/`, `.kube/`, `.tmp/`) and in the `kind-yard` cluster. The rest of the
commands, and what the proof of concept found, are in [docs/poc.md](docs/poc.md).
