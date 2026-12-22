# Contributing

How to build Yard, test a change, and keep its documents true. How the code is laid out is in
[architecture](docs/architecture.md). A change you send is taken under the Apache License 2.0, as
section 5 of [`LICENSE`](LICENSE) provides.

- [Building and testing](#building-and-testing)
- [The rules every change keeps](#the-rules-every-change-keeps)
- [Generated files](#generated-files)
- [Documents](#documents)
- [A local cluster](#a-local-cluster)
- [Commits](#commits)

## Building and testing

Rust, as `rust-toolchain.toml` pins it (rustup picks it up). To raise it, raise the Rust images
in the same change: those in `images/`'s Dockerfiles, and `LINUX_BUILD_IMAGE` in
`scripts/release`, which builds the Linux binaries. `scripts/check-pins` fails while they differ.
Every gate a change must pass is in one script, and CI on GitHub runs it on every push and every
pull request:

```sh
scripts/ci
```

It runs, in order, stopping at the first failure:

1. the word rule, `scripts/check-words` (below);
2. that `yard`, the command line, reaches Yard through the API alone: no Kubernetes client in
   its dependencies, and no `kubectl` or kubeconfig in its code;
3. `cargo fmt --all --check`;
4. `cargo clippy --workspace --all-targets --locked -- -D warnings`;
5. the test that `openapi.json` is what `yard-types` generates;
6. the Helm chart, `scripts/check-chart`: its version, `helm lint`, that it renders, that its CRDs
   are the controller's, and that its Artifact Hub annotations name this version's `yard-system`
   and `yard-base`, and those CRDs (it needs `jq`, and fetches the pinned `helm` into `.bin/`);
7. the licence, `scripts/check-license`: that `LICENSE` is the Apache License 2.0's text,
   unaltered, that every crate, the chart and the `yard-system` and `yard-fake` images say
   Apache-2.0, that those two images hold `LICENSE` and `THIRD-PARTY-NOTICES`, and that `yard-base`
   has no licence label (it needs `jq`);
8. the images' pins, `scripts/check-pins`: that every `FROM` in `images/`'s Dockerfiles names its
   image by digest, and that every Rust image is `rust-toolchain.toml`'s version (it needs no
   network);
9. the third-party notices, `scripts/third-party-notices --check`: that `THIRD-PARTY-NOTICES` is
   what `Cargo.lock` and the crates' sources give (it needs `jq`, and a network the first time,
   like the build; see [generated files](#generated-files));
10. the conformance suite, every group, against `yard-fake`;
11. the rest of the tests;
12. the Rust API docs, `cargo doc` with warnings as errors (`yard-types` documents every public
    item);
13. the documents, `scripts/check-docs` (below), which needs `python3`, `curl`, `jq` and `git`.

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
  controller, and a conformance case holds them to each other. A change to a rule changes both, and
  a case. Where they must differ, [building a
  client](docs/clients.md#where-the-fake-and-a-real-yard-differ) says so.
- **Tokens never go in an argument or a URL.** Tools read them from files and send them as
  headers. Tests and examples use made-up tokens that can't be mistaken for real ones.
- **Images are pinned.** Every `FROM` in `images/`'s Dockerfiles is written
  `IMAGE:TAG@sha256:DIGEST`, the digest of the image's index, which covers every CPU. To move one,
  run `docker buildx imagetools inspect IMAGE:TAG` and take the Digest it prints. The Rust images
  move together with `rust-toolchain.toml` ([building and testing](#building-and-testing)).
- **No personal details** in a tracked file: no names of people, hostnames, or paths on someone's
  machine. Examples use `example.com` and `yard.example.com`. The one exception is
  `THIRD-PARTY-NOTICES`, which carries the crates' own copyright notices, as their licences ask.

## Generated files

Some files are generated from the code, and a check fails when one is out of date. After a change
to what they're made from, regenerate them and commit them with it:

| File | Made from | Regenerate |
| --- | --- | --- |
| `crates/yard-types/openapi.json` | `yard-types` | `UPDATE_OPENAPI=1 cargo test -p yard-types --test openapi` |
| `charts/yard/crds/` | The controller's custom resources | `UPDATE_CRDS=1 cargo test -p yard-controller crds` |
| The `output` and `yard-help` blocks in the documents | Running their examples, and `yard`'s help | `scripts/check-docs --update FILE` |
| `THIRD-PARTY-NOTICES` | `Cargo.lock`, and the licence texts in the crates' sources | `scripts/third-party-notices` |

Any change to `Cargo.lock`, a new dependency or a `cargo update`, fails `scripts/ci` until
`THIRD-PARTY-NOTICES` is written again and committed with it. A crate whose package has no licence
file gets the Apache-2.0 text, if its licence offers Apache-2.0. Any other needs its own text kept
in `scripts/notices/crates/`, as `NAME-VERSION.txt`: byte for byte from its repository at the
commit that version was published from, which the package's `.cargo_vcs_info.json` names. The
script says so. A kept text that no crate needs any more, after a new version or once the package
has its licence file, fails the gate until it's deleted.

## Documents

`README.md` and `docs/` say how Yard works today. A change that changes what a user sees changes
the page that says it, in the same commit. `docs/poc.md` is a record and isn't updated.

`scripts/check-docs` keeps them true. On every Markdown file it checks that relative links and
their anchors resolve, that repository paths in code exist, that `cargo` commands name real
packages and tests, that quoted files (a block marked `from=PATH`) are word for word, that the
project's addresses are the chart's, and that `yard`'s help (a block marked `yard-help`) is what
it prints. It runs every block marked `sh fake` against a `yard-fake` it starts, with `yard` on
the `PATH`, and compares what each printed with the `json output` or `text output` block after
it, setting aside times, uids, revisions and the like. When an example's output, or `yard`'s
help, changes on purpose:

```sh
scripts/check-docs --update docs/api.md
git diff docs/api.md      # read it before committing it
```

The words in [concepts](docs/concepts.md) are the ones the pages use; a new idea gets its word
there first.

## A local cluster

Docker, `kubectl` and Rust. `up` downloads kind and helm into `.bin/`, each a pinned release
checked against its checksum (`scripts/tools`). From the repository root:

```sh
deploy/kind/up
export KUBECONFIG=$PWD/.kube/config
```

It makes the kind cluster `yard` with gVisor and agent-sandbox, builds and loads the images,
installs Yard through its chart (with `deploy/kind/values.yaml`: two tenants, `yard` and
`yard-other`) and the conformance suite's fixtures, and mints tokens for them into
`.tmp/kind/tokens/`. It's safe to run again; `--build` rebuilds the images, and `--images released`
installs a release's instead: its images, chart and CRDs, at this checkout's version. `--rex
preview` or `--rex stable` builds the sandbox image with Rex from that channel; without it, `up`
builds the channel `images/Dockerfile` names (`REX_CHANNEL`), preview on this line, whose deckhand
needs Rex 1.1. Everything
stays in this repository (`.bin/`, `.kube/`, `.tmp/`) and in the cluster, never in
`~/.kube/config`. The API listens on `127.0.0.1:7300` only.

The conformance suite against it, with `yard-kind-hooks` (dev only) for the hooks the cluster can
offer:

```sh
cargo run -p yard-kind-hooks &
cargo run -p yard-conformance -- --target .tmp/kind/target.json --group core
cargo run -p yard-conformance -- --target .tmp/kind/target.json --group agent --group timing --group faults --slow
```

The second takes about an hour and a half, as its cases wait for real time to pass. It skips 4
faults cases, and says so: `yard-kind-hooks` doesn't make a start fail (that would take a way into
the controller made only for tests), or make Yard answer 503 as if it were down.

`deploy/kind/check-tasks` (with the hooks running, about 23 minutes) checks what the suite can't
reach through the API: a pod cut at each point of a task, restarts in the middle of a delivery, a
cancel that can't reach its agent, idle's rules for clients and probes, an agent that dies (in its
first pod, and brought back after a pause), an agent whose tool has the terminal, more tasks than a
sandbox has sessions, a task's record deleted with `kubectl`, a token revoked by deleting its
Secret, and a task's `files` window, under runc and gVisor. `restored-agent-dies-gvisor` checks a known limit ([tasks](docs/tasks.md#the-promises)): it
expects the dead agent's task still `waiting` after a minute, then cancels it, in a little over 2
minutes. It fails once Rex can name a terminal's foreground under gVisor, and then the limit should
come out of the docs. `deploy/kind/check-cli` takes `yard` through a session on the cluster, through
the API alone. `scripts/yard` runs `yard` against it.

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
