# Yard

Yard runs [Rex](https://www.superlogical.com/rex/docs) servers as sandboxes on Kubernetes: one pod
and one volume each, for coding agents such as Claude Code to work in. It starts sandboxes from
templates an operator writes, lets each reach only the hosts its template allows, pauses the idle
ones and wakes them when someone connects, and puts agents to work in them as tasks. Programs
drive it through one HTTP API, and people reach a sandbox's terminals through Rex.

It's for a team that wants agents working where they can't reach what they shouldn't, each with
its own disk that outlives the pod; and for someone building a tool on top that needs such
sandboxes, with a fake of the API to test against.

```mermaid
flowchart LR
    client["A program or a person<br/>with a token"] -- "API v0" --> controller["yard-controller"]
    controller -- "pods, volumes" --> kube["Kubernetes"]
    controller -- "gateway" --> sandbox
    subgraph sandbox["a sandbox: one pod"]
        rex["Rex, and agents in it"]
        deckhand["deckhand"]
    end
    sandbox --- volume[("its volume")]
    sandbox -- "allowed hosts only" --> egress["yard-egress"] --> internet(["the internet"])
```

## Try it

**Without a cluster**, against `yard-fake`, the API in memory (Rust, as `rust-toolchain.toml`
pins it, and `curl` and `jq`):

```sh
cargo run -p yard-fake
```

In another terminal, with one of the fake's made-up tokens in a file, make a sandbox and give it
a task:

```sh fake
Y=http://127.0.0.1:7400
mkdir -p .tmp && (umask 077; printf 'yard-full\n' > .tmp/token; sed 's/^/Authorization: Bearer /' .tmp/token > .tmp/auth)
curl -sS -X PUT $Y/v1/sandboxes/sb1 -H @.tmp/auth -d '{"template": "basic"}' | jq -c '{name, phase, reason}'
curl -sS -X PUT $Y/v1/tasks/t1 -H @.tmp/auth -d '{"sandbox": "sb1", "agent": "claude", "prompt": "Add a README."}' | jq -c '{id, phase}'
sleep 1
curl -sS $Y/v1/tasks/t1 -H @.tmp/auth | jq -c '{id, phase}'
```

```json output
{"name":"sb1","phase":"starting","reason":"created"}
{"id":"t1","phase":"starting"}
{"id":"t1","phase":"delivered"}
```

The [API guide](docs/api.md) goes on from there.

**On your machine**, with Docker: `deploy/kind/up` makes a local Kubernetes cluster with gVisor,
builds the images, and installs Yard, and the [quickstart](docs/quickstart.md) takes it from a
first sandbox to a first task's commits. **On a cluster of your own**, see
[installing](docs/install.md).

## State of the project

Yard is at 0.1.0, and early. API v0 may still change, and each change will be in the
[changelog](CHANGELOG.md).

It has been run on one kind cluster on one machine. There, every one of the conformance suite's
147 core cases passes, and its agent cases pass under both runc and gVisor. Against `yard-fake`,
all 180 pass.

Not yet tried: a cloud cluster or one of more than one node, nodes that aren't arm64 (the images
are built for arm64 only), a CNI other than kind's, an outage of the Kubernetes API, many
sandboxes or tenants at once, IPv6, and a real coding agent end to end (tasks were checked with a
scripted stand-in). [Security](docs/security.md) says what is and isn't
protected.

## Documentation

| If you want to | Read |
| --- | --- |
| Understand what Yard is and its words | [Concepts](docs/concepts.md) |
| Run Yard on your machine | [Quickstart](docs/quickstart.md) |
| Use Yard from the command line | [The `yard` command line](docs/cli.md) |
| Give agents work and take their commits | [Tasks](docs/tasks.md) |
| Drive Yard from a program | [The API guide](docs/api.md), and [`openapi.json`](crates/yard-types/openapi.json) |
| Test a client without a cluster, or check a Yard keeps the contract | [Building a client](docs/clients.md) |
| Install Yard on a cluster | [Installing](docs/install.md) |
| Write templates, add tenants, mint tokens, fix what breaks | [Operating](docs/operating.md) |
| Know what's protected and what isn't | [Security](docs/security.md) |
| Change Yard | [Architecture](docs/architecture.md) and [contributing](CONTRIBUTING.md) |
| Report a security problem | [`SECURITY.md`](SECURITY.md) |

[`docs/poc.md`](docs/poc.md) records what the proof of concept before Yard proved and taught.
