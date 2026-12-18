# Quickstart

From nothing to a task on your own machine: a local Kubernetes cluster with Yard on it, a task
that queues, starts, works and brings a commit back, then Claude Code in a sandbox of its own.
Steps 1 to 3 need no model token and no Rex.

These steps haven't yet been run in this form on a cluster made from nothing, so this page shows
no output. It will, once they have.

- [What you need](#what-you-need)
- [1. The cluster](#1-the-cluster)
- [2. The command line](#2-the-command-line)
- [3. A first task, with a stand-in agent](#3-a-first-task-with-a-stand-in-agent)
- [4. A sandbox for Claude Code](#4-a-sandbox-for-claude-code)
- [5. Its Rex](#5-its-rex)
- [6. A task for Claude Code](#6-a-task-for-claude-code)
- [7. Pause, resume, delete](#7-pause-resume-delete)
- [Cleaning up](#cleaning-up)

## What you need

An amd64 or arm64 machine, and a clone of this repository. Then, by step:

| Step | Needs |
| --- | --- |
| 1. The cluster | Docker, `kubectl`, and Rust as `rust-toolchain.toml` pins it (rustup picks it up). kind and helm are downloaded into `.bin/`, each checked against its checksum |
| 2. The command line | Rust |
| 3. A first task | git and `kubectl` |
| 5. Its Rex | Rex's `rex` command. Rex is free, from [its download page](https://www.superlogical.com/rex/download): on a Mac, the Rex app, whose terminals have `rex` on their `PATH` ([Rex's CLI page](https://www.superlogical.com/rex/docs/automate/cli) says how to have it in others); on Linux, the server, which is the `rex` command |
| 6. A task for Claude Code | A model token for Claude Code (an Anthropic API key), in a file only you can read |

So you can stop after step 3 with Docker, `kubectl`, Rust and git. Everything stays in this
repository's `.bin/`, `.kube/` and `.tmp/`, and in Docker.

## 1. The cluster

From the clone:

```sh
deploy/kind/up
```

It makes the kind cluster `yard` with gVisor and agent-sandbox, builds Yard's images, and
installs Yard through its chart, with test templates beside Yard's own and tokens for two tenants
in `.tmp/kind/tokens/`. The first time, most of it is building images. It's safe to run again:
each step skips what's done. The API is on `http://127.0.0.1:7300`, on this machine only. The
cluster's kubeconfig is `.kube/config`, never `~/.kube/config`.

## 2. The command line

```sh
cargo install --path crates/yard-cli
yard context add kind --api http://127.0.0.1:7300 --token-file .tmp/kind/tokens/full
yard templates
```

## 3. A first task, with a stand-in agent

Among the test templates, `small` runs `scripted`: a test agent that does what it's told, and
nothing until it's told. `small` takes one sandbox at a time, so a sandbox holding its place
makes the next one wait:

```sh
yard up first --template small
```

A small repository, and a task in a sandbox of its own, `second`. `--fetch` brings the task's
commits back onto the branch `yard/<id>`. An ID names one task until seven days after it ends, so
to go through this again, use another one: the same ID gets the finished task back, and `yard run`
ends at once, having done nothing.

```sh
mkdir -p .tmp/demo && cd .tmp/demo
git init -q -b main && echo 'print("hello")' > hello.py && git add . && git commit -qm hello
yard run 'Make a commit.' --template small --sandbox second --repo . --id hello --fetch
```

`yard run` says what it's waiting for as it goes: `second` waits `queued`, behind `first`. It's
the sandbox that queues here, not the task: a task that brings a repository is made only once its
sandbox has a place, since the repository goes in first. In a second terminal, from the clone,
give up `first`'s place:

```sh
yard rm first --delete
```

`second` starts, the repository goes in, and the task is `delivered`: the agent has the prompt.
Tell it to work, make a commit and finish its turn, as a real agent would by itself. `scripted
ctl` is how the test agent is told, run in the sandbox's pod with `kubectl exec`:

```sh
export KUBECONFIG=$PWD/.kube/config
for step in working commit idle; do kubectl -n yard exec second -c rex -- scripted ctl hello $step; done
```

In the first terminal, the task goes `working`, then `done`, and its commit comes back:

```sh
git log --oneline yard/hello
cd -
yard rm second --delete
```

## 4. A sandbox for Claude Code

A sandbox from Yard's own template `rex-claude`, with your model token in its slot `token`:

```sh
yard up sb1 --template rex-claude --file token=$HOME/.secrets/model-token
```

Without `--file`, the sandbox starts all the same, and Claude Code in it waits for someone to
sign in. Signing in with a Claude account worked in the proof of concept before Yard, through
Rex's app, but hasn't been tried with this version: run `claude` in one of the sandbox's
terminals, choose to sign in with your account, open the address it shows in your browser, and
type back the code you get. It needs a terminal you can type into, such as Rex's app on the
address in step 5.

## 5. Its Rex

One `rex` command against the sandbox's Rex:

```sh
yard rex sb1 ls
```

Or serve the sandbox's Rex on this machine until Ctrl-C, with your token added to each request:

```sh
yard attach sb1 --port 7310
```

and in another terminal, point `rex` at it:

```sh
REX_SERVER=ws://127.0.0.1:7310 rex ls
```

`rex run`, `rex capture` and `rex send` start a program in the sandbox, read a terminal's screen,
and type into it. Rex's app connecting to that address hasn't been tried yet; the `rex` command
has.

## 6. A task for Claude Code

This step is written from the code, and hasn't yet been run end to end with a real model token.

The same as step 3, with Claude Code doing the work:

```sh
cd .tmp/demo
yard run 'Add a README.md that says what hello.py does.' --sandbox sb1 --repo . --id readme --fetch
git log --oneline yard/readme
cd -
```

## 7. Pause, resume, delete

```sh
yard pause sb1
yard resume sb1 --wait
yard rm sb1 --delete
```

A paused sandbox keeps its volume, and its conversations: Claude Code comes back where it was.

## Cleaning up

```sh
.bin/kind delete cluster --name yard --kubeconfig .kube/config
```

removes the cluster, with every sandbox and volume in it. Nothing outside this repository's
`.bin/`, `.kube/` and `.tmp/` was touched, except the images Docker keeps and the `yard` that
`cargo install` put in `~/.cargo/bin`.

Next: [concepts](concepts.md) for what you just did, [tasks](tasks.md) for what a task promises,
and [the command line](cli.md) for the rest of `yard`.
