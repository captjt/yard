# Quickstart

From nothing to a sandbox on your own machine, then a task in it and its commits back. It makes
a local Kubernetes cluster with kind and gVisor, builds Yard's images, and installs Yard; the
first time, most of it is building images.

These steps haven't yet been run in this form on a cluster made from nothing, so this page shows
no output. It will, once they have.

- [What you need](#what-you-need)
- [1. The cluster](#1-the-cluster)
- [2. The command line](#2-the-command-line)
- [3. A sandbox](#3-a-sandbox)
- [4. Its Rex](#4-its-rex)
- [5. A task](#5-a-task)
- [6. Pause, resume, delete](#6-pause-resume-delete)
- [Cleaning up](#cleaning-up)

## What you need

- Docker, on an amd64 or arm64 machine.
- `kubectl`, `git`, and Go (once, to install kind).
- Rust, as `rust-toolchain.toml` pins it (rustup picks it up).
- For step 4: Rex's own `rex` command on this machine, which `yard rex` runs.
- For the task in step 5: a model token for Claude Code (an Anthropic API key) in a file only you
  can read. Without one, everything up to step 5 works, and Claude Code in the sandbox waits for
  someone to sign in through Rex.

## 1. The cluster

From a clone of this repository:

```sh
deploy/kind/up
```

It's safe to run again: each step skips what's done. The API is on `http://127.0.0.1:7300`, on
this machine only, and tokens for two tenants are in `.tmp/kind/tokens/`.

## 2. The command line

```sh
cargo install --path crates/yard-cli
yard context add kind --api http://127.0.0.1:7300 --token-file .tmp/kind/tokens/full
yard templates
```

## 3. A sandbox

A sandbox from Yard's template `rex-claude`, with the model token in its slot `token`:

```sh
yard up sb1 --template rex-claude --file token=$HOME/.secrets/model-token
yard ls
```

## 4. Its Rex

One `rex` command against the sandbox's Rex:

```sh
yard rex sb1 ls
```

Or serve it on this machine, for Rex's app or `rex` itself, until Ctrl-C:

```sh
yard attach sb1
```

## 5. A task

A small repository, and a task for Claude Code in it. `--fetch` brings the task's commits back
onto `yard/<id>` once it's done:

```sh
mkdir -p .tmp/demo && cd .tmp/demo
git init -q && echo 'print("hello")' > hello.py && git add . && git commit -qm 'hello'
yard run 'Add a README.md that says what hello.py does.' --sandbox sb1 --repo . --id readme --fetch
git log --oneline yard/readme
cd -
```

## 6. Pause, resume, delete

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
