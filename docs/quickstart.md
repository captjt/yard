# Quickstart

From nothing to a task on your own machine: a local Kubernetes cluster with Yard on it, a task
that queues, starts, works and brings a commit back, then Claude Code in a sandbox of its own.
Steps 1 to 3 need no model token and no Rex.

Steps 2, 3, 5 and 7 were run as written, and step 4 without a model token, on a cluster that step
1 made from nothing. The output here is from that run, with only this machine's paths changed.
Step 6 hasn't yet been run with a real model token.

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

It makes the kind cluster `yard` with gVisor and agent-sandbox, builds Yard's images, and installs
Yard through its chart, with test templates beside Yard's own and tokens for two tenants, `yard` and
`yard-other`, in `.tmp/kind/tokens/`. It builds the images only when they're missing (`--build`
rebuilds them). `deploy/kind/up --build` took a little over three minutes (188 s) with Docker's
build cache warm; the first time, every image is built from nothing, and it takes longer. It's safe
to run again: each step skips what's done. The API is on `http://127.0.0.1:7300`, on this machine
only. The cluster's kubeconfig is `.kube/config`, never `~/.kube/config`.

## 2. The command line

```sh
cargo install --locked --path crates/yard-cli
yard context add kind --api http://127.0.0.1:7300 --token-file .tmp/kind/tokens/full
yard templates
```

```text
context kind: http://127.0.0.1:7300, its token in ~/.config/yard/tokens/kind (mode 0600)
NAME              ISOLATION  MAX  TASKS  AGENTS    DESCRIPTION
basic             runc       50   yes    scripted  A conformance fixture.
basic-gvisor      gvisor     50   yes    scripted  A conformance fixture.
broken            runc       50   yes    scripted  A conformance fixture.
broken-no-volume  runc       50   yes    scripted  A conformance fixture.
files             runc       50   yes    scripted  A conformance fixture.
idle-rules        runc       50   yes    scripted  A conformance fixture.
no-tasks          runc       50   no     scripted  A conformance fixture.
rex-claude        gvisor     4    yes    claude    Rex with Claude Code, under gVisor.
services          runc       50   yes    scripted  A conformance fixture.
sessions-3        runc       50   yes    scripted  A conformance fixture.
small             runc       1    yes    scripted  A conformance fixture.
stuck             runc       50   yes    scripted  A conformance fixture.
```

All but `rex-claude` are the test templates.

## 3. A first task, with a stand-in agent

Among the test templates, `small` runs `scripted`: a test agent that does what it's told, and
nothing until it's told. `small` takes one sandbox at a time, so a sandbox holding its place
makes the next one wait:

```sh
yard up first --template small
```

```text
first: made from small
first: starting
first: ready in 3.5s
NAME   PHASE  REASON  TEMPLATE  GEN  SINCE
first  ready  -       small     1    0s
```

A small repository, and a task in a sandbox of its own, `second`. `--fetch` brings the task's
commits back onto the branch `yard/<id>`. An ID names one task until its record goes: seven days
after it ends by default, ten minutes on this local cluster. So to go through this again sooner,
use another one: with the same ID, `yard run` makes and pushes
nothing, and shows the finished task as `yard task hello` would. It exits by the task's outcome,
except that with `--fetch` it exits 1 when the commits can't come back, as here once `second` is
deleted (they're on `yard/hello` from the first run).

```sh
mkdir -p .tmp/demo && cd .tmp/demo
git init -q -b main && echo 'print("hello")' > hello.py && git add . && git commit -qm hello
yard run 'Make a commit.' --template small --sandbox second --repo . --id hello --fetch
```

```text
second: made from small
second: queued (position 1 in line for small): the repository goes in once it has a place, and then the task is made
```

`yard run` says what it's waiting for as it goes: `second` waits `queued`, behind `first`. It's
the sandbox that queues here, not the task: a task that brings a repository is made only once its
sandbox has a place, since the repository goes in first. In a second terminal, from the clone,
give up `first`'s place:

```sh
yard rm first --delete
```

```text
NAME   PHASE    REASON     TEMPLATE  GEN  SINCE
first  deleted  requested  small     1    0s
```

`second` starts, the repository goes in, and the task is `delivered`: the agent has the prompt.
Tell it to work, make a commit and finish its turn, as a real agent would by itself. `scripted
ctl` is how the test agent is told, run in the sandbox's pod with `kubectl exec`:

```sh
export KUBECONFIG=$PWD/.kube/config
for step in working commit idle; do kubectl -n yard exec second -c rex -- scripted ctl hello $step; done
```

It prints nothing. In the first terminal, `yard run` has gone on all the while: the task went
`working`, then `done`, and its commit came back:

```text
second: starting
second: pushing ~/src/yard/.tmp/demo as demo: main (1 KiB)
second: cloned ~/work/demo (1 KiB, 2 refs)
hello: made, for scripted in second
hello: starting (sandbox second is ready)
hello: delivered to scripted in second
hello: working
hello: done in 11.5s
hello: its commits are on yard/hello in ~/src/yard/.tmp/demo (tip: aa6ee7d scripted: an empty commit)
ID     SANDBOX  PHASE  REASON  AGENT     REPO  SINCE
hello  second   done   -       scripted  demo  0s
sandbox second stays: it pauses after 2m idle, gives up its place 1m later, and is deleted with its volume 7d after that. Remove it now: yard rm second --delete
```

The test agent's commit is an empty one; Claude Code's, in step 6, has its work in it.

```sh
git log --oneline yard/hello
cd ../..
yard rm second --delete
```

```text
aa6ee7d scripted: an empty commit
a34021f hello
NAME    PHASE    REASON     TEMPLATE  GEN  SINCE
second  deleted  requested  small     1    0s
```

## 4. A sandbox for Claude Code

A sandbox from Yard's own template `rex-claude`, with your model token in its slot `token`:

```sh
yard up sb1 --template rex-claude --file token=$HOME/.secrets/model-token
```

```text
sb1: made from rex-claude
sb1: starting
sb1: ready in 5.4s
NAME  PHASE  REASON  TEMPLATE    GEN  SINCE
sb1   ready  -       rex-claude  1    0s
```

That's from a run without `--file`: the sandbox starts all the same, with Claude Code in it signed
out, and a task there waits at its sign-in screen until someone signs in. A token given later
(`yard file sb1 token $HOME/.secrets/model-token`) takes effect after `yard pause` and
`yard resume`. Signing in with a Claude
account worked in the proof of concept before Yard, through Rex's app, but hasn't been tried with
this version past its first screen. In one of the sandbox's terminals, run `cd ~/work`, then
`claude`: a terminal starts in your home folder, which Claude Code first asks whether you trust,
while `~/work`, where tasks run, is trusted already. It opens saying it isn't logged in: type
`/login`, choose to sign in with your account, open the address it shows in your browser, and type
back the code you get. It needs a terminal you can type into, such as Rex's app on the address in
step 5.

## 5. Its Rex

One `rex` command against the sandbox's Rex:

```sh
yard rex sb1 ls
```

```text
LABEL  ID
```

No sessions yet: deckhand makes one for each task, and the task's Claude Code starts in it.

Or serve the sandbox's Rex on this machine until Ctrl-C, with your token added to each request:

```sh
yard attach sb1 --port 7310
```

```text
127.0.0.1:7310
sb1's Rex is at 127.0.0.1:7310 on this machine until Ctrl-C (a paused sandbox wakes when a client connects)
  rex -S 127.0.0.1:7310 ls
```

and in another terminal, point `rex` at it:

```sh
rex -S 127.0.0.1:7310 ls
```

```text
LABEL  ID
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
cd ../..
```

## 7. Pause, resume, delete

```sh
yard pause sb1
yard resume sb1 --wait
yard rm sb1 --delete
```

```text
NAME  PHASE   REASON     TEMPLATE    GEN  SINCE
sb1   paused  requested  rex-claude  1    0s
sb1: starting
sb1: ready in 0.6s
NAME  PHASE  REASON  TEMPLATE    GEN  SINCE
sb1   ready  -       rex-claude  2    0s
NAME  PHASE    REASON     TEMPLATE    GEN  SINCE
sb1   deleted  requested  rex-claude  2    0s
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
