# Yard

Rex servers as Kubernetes sandboxes. Each sandbox is a pod running one Rex server, with its home
on a volume of its own. Agents such as Claude Code work in it behind an egress allowlist; an idle
sandbox pauses (the pod goes, the volume stays) and comes back in the same conversation when
something connects to it.

Yard is the scheduler in front of them: it starts sandboxes from templates, routes to each one
through a single gateway, pauses the idle ones, and puts agents to work in them.

It's early. The proof of concept runs on a local kind cluster, and [docs/poc.md](docs/poc.md)
records what it proved and taught. Yard's public API (v0) is being built on top of it.

## What's here

| Path | What |
| --- | --- |
| `crates/yard-controller` | The gateway (`/s/<sandbox>/…`, waking paused sandboxes) and the idle controller |
| `crates/deckhand` | The supervisor beside Rex in each sandbox: agents, tasks, repositories as git bundles, activity |
| `crates/yard-egress` | The sandboxes' only way out: an HTTPS proxy with a hostname allowlist |
| `crates/yard-types` | The API's types, shared by its server and clients |
| `images/` | The sandbox image (`yard-base`) and the system image (`yard-system`), from one Dockerfile |
| `deploy/kind/` | The local kind cluster: its config and manifests |
| `scripts/yard` | The proof of concept's command line, until the `yard` CLI replaces it |
| `bench/` | A build benchmark under runc and gVisor |

## Build and test

Stable Rust (edition 2024):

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
