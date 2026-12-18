# Quickstart

From nothing to a sandbox on your own machine, then a task in it and its commits back. It takes a
local kind cluster with gVisor, made by one script.

This page is being written: its steps are filled in, with what each printed, once they've been
run on a cluster made from nothing. Until then, [`CONTRIBUTING.md`](../CONTRIBUTING.md#a-local-cluster)
says how to bring up the local cluster, and [tasks](tasks.md) how a task works.

## What you need

- A Mac with Apple silicon, or a Linux arm64 machine, with Docker.
- `kubectl`, and Go (once, to install kind).
- Rust, as `rust-toolchain.toml` pins it.

## The steps

1. Bring up the cluster: `deploy/kind/up`.
2. Make a sandbox from `rex-claude`.
3. Reach its Rex.
4. Give it a repository and a task.
5. Take the task's commits.
6. Pause it, resume it, delete it.
