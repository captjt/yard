# Contributing

How to build Yard, test a change, and keep its documents true. How the code is laid out is in
[architecture](docs/architecture.md).

- [Building and testing](#building-and-testing)
- [The rules every change keeps](#the-rules-every-change-keeps)
- [Generated files](#generated-files)
- [Documents](#documents)
- [A local cluster](#a-local-cluster)
- [Commits](#commits)

## Building and testing

Rust, as `rust-toolchain.toml` pins it (rustup picks it up). Every gate a change must pass is in
one script, which CI runs too:

```sh
scripts/ci
```

It runs, in order, stopping at the first failure:

1. the word rule, `scripts/check-words` (below);
2. `cargo fmt --all --check`, and `cargo clippy --workspace --all-targets --locked -- -D warnings`;
3. the test that `openapi.json` is what `yard-types` generates;
4. the conformance suite, every group, against `yard-fake`;
5. the rest of the tests;
6. the Rust API docs, `cargo doc` with warnings as errors (`yard-types` documents every public
   item);
7. the documents, `scripts/check-docs` (below), which needs `python3`, `curl`, `jq` and `git`.

Each on its own:

```sh
cargo build --workspace
cargo test --workspace
cargo test -p yard-fake --test conformance -- --nocapture
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
scripts/check-docs
```

## The rules every change keeps

- **The word rule.** Yard stands on its own, and never names a product built on top of it: no
  tracked file or path may contain one of the words in `scripts/check-words`, which spells them in
  pieces so it doesn't contain them itself. That includes `Cargo.lock`, so a dependency on such a
  product fails too.
- **One contract, two implementations.** A rule a client can see is in `yard-fake` and in the
  controller, and a conformance case holds them to each other. A change to a rule changes both,
  and a case. Where they must differ, [building a client](docs/clients.md#where-the-fake-and-a-real-yard-differ)
  says so.
- **Tokens never go in an argument or a URL.** Tools read them from files and send them as
  headers. Tests and examples use made-up tokens that can't be mistaken for real ones.
- **No personal details** in a tracked file: no names of people, hostnames, or paths on someone's
  machine. Examples use `example.com` and `yard.example.com`.

## Generated files

Three files are generated from the code, and a test fails when one is out of date. After a change
to what they're made from, regenerate them and commit them with it:

| File | Made from | Regenerate |
| --- | --- | --- |
| `crates/yard-types/openapi.json` | `yard-types` | `UPDATE_OPENAPI=1 cargo test -p yard-types --test openapi` |
| `deploy/crds.json` | The controller's custom resources | `UPDATE_CRDS=1 cargo test -p yard-controller crds_json` |
| The output blocks in the documents | Running their examples | `scripts/check-docs --update FILE` |

## Documents

`README.md` and `docs/` say how Yard works today. A change that changes what a user sees changes
the page that says it, in the same commit. `docs/poc.md` is a record and isn't updated.

`scripts/check-docs` keeps them true. On every Markdown file it checks that relative links and
their anchors resolve, that repository paths in code exist, that `cargo` commands name real
packages and tests, and that quoted files (a block marked `from=PATH`) are word for word. It runs
every block marked `sh fake` against a `yard-fake` it starts, and compares what each printed
with the `json output` or `text output` block after it, setting aside times, uids, revisions and
the like. When an example's output changes on purpose:

```sh
scripts/check-docs --update docs/api.md
git diff docs/api.md      # read it before committing it
```

The words in [concepts](docs/concepts.md) are the ones the pages use; a new idea gets its word
there first.

## A local cluster

Docker, `kubectl`, and Go (once, to install kind into `.bin/`). From the repository root:

```sh
deploy/kind/up
export KUBECONFIG=$PWD/.kube/config
```

It makes the kind cluster `yard` with gVisor and agent-sandbox, builds and loads the images,
installs Yard with Yard's template `rex-claude` and the conformance suite's fixtures, sets up two
tenants (`yard` and `yard-other`), and mints tokens for them into `.tmp/kind/tokens/`. It's safe to
run again; `--build` rebuilds the images. Everything stays in this repository (`.bin/`, `.kube/`,
`.tmp/`) and in the cluster, never in `~/.kube/config`. The API listens on `127.0.0.1:7300` only.

The conformance suite against it, with `yard-kind-hooks` (dev only) for the hooks the cluster can
offer:

```sh
cargo run -p yard-kind-hooks &
cargo run -p yard-conformance -- --target .tmp/kind/target.json --group core
cargo run -p yard-conformance -- --target .tmp/kind/target.json --group agent --group timing --group faults --slow
```

The second takes more than an hour: its cases wait for real time to pass. `deploy/kind/check-tasks`
(with the hooks running) checks what the suite can't reach through the API: a pod cut at each
point of a task, restarts in the middle of a delivery, a cancel that can't reach its agent, and
idle's rules for clients and probes.

To remove the cluster, with every sandbox and volume in it:

```sh
.bin/kind delete cluster --name yard --kubeconfig .kube/config
```

The images, built by `deploy/kind/up`, can be built alone; see
[architecture](docs/architecture.md#images).

## Commits

One change per commit, each building and passing `scripts/ci` on its own. Subjects follow
Conventional Commits, with the crate or area in parentheses when it helps:
`fix(deckhand): …`, `test(kind): …`, `docs: …`. The body says why.
