# Yard

Yard gives coding agents such as Claude Code sandboxes of their own, on Kubernetes. You give an
agent a prompt and a repository; it works in a sandbox that reaches only the hosts you allow, and
its commits come back to you as a branch. You can open the sandbox's terminals to watch the agent
or answer it, and a sandbox nobody is using pauses, keeping its disk, until someone comes back.

Each sandbox is one pod and one volume, running [Rex](https://www.superlogical.com/rex/docs), a
terminal multiplexer with a server. Rex holds the terminals the agent and people work in, and
Rex's app or its `rex` command attaches to them, to watch and type. An operator writes the
templates sandboxes start from, and the hosts each may reach. Programs drive Yard through one
HTTP API, with a fake of it to test against; people use `yard`, a command line built on that API
alone.

What you need:

- **To try the API:** Rust, `curl` and `jq`. [Try it](#try-it) runs it in memory, with no cluster.
- **To run Yard on your machine:** Docker, `kubectl`, git and Rust. The
  [quickstart](docs/quickstart.md) makes a local cluster with everything below.
- **To run it on a cluster:** Kubernetes 1.33 or later, with
  [agent-sandbox](https://github.com/kubernetes-sigs/agent-sandbox), a network plugin that enforces
  NetworkPolicy, and gVisor for Yard's own template. See [installing](docs/install.md).
- **To open a sandbox's terminals:** Rex's app or its `rex` command, free from
  [Rex's download page](https://www.superlogical.com/rex/download).
- **For an agent to work:** a model token for Claude Code (an Anthropic API key), or someone to
  sign it in through Rex.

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

It has been run on one kind cluster on one machine, an arm64 one. There, under runc, 178 of the
conformance suite's 182 cases pass; the other 4 need a fault the local cluster's hooks don't make,
and were skipped. Under gVisor, its 10 agent cases pass. Against `yard-fake`, all 182 pass.

Not yet tried: a cloud cluster or one of more than one node, amd64 nodes (the images are built
for them, but haven't run there), a CNI other than kind's, an outage of the Kubernetes API, many
sandboxes or tenants at once, IPv6, and a real coding agent end to end (tasks were checked with a
scripted stand-in). [Security](docs/security.md) says what is and isn't protected.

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

## Licence

Yard is under the Apache License 2.0: see [`LICENSE`](LICENSE). Rex and Claude Code, in the
sandbox image, come under their own terms ([installing](docs/install.md#the-sandbox-image)). The
licences of the crates Yard is built from are in [`THIRD-PARTY-NOTICES`](THIRD-PARTY-NOTICES),
which goes with every copy, as `LICENSE` does.
