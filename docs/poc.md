# Yard POC (local)

Rex servers as Kubernetes sandboxes, on this Mac, in a throwaway kind cluster. Built 10 Dec 2026
to prove the plan (a planning page kept out of the repository) locally. The code has since moved
from `poc/` into the workspace; the paths below are where each piece lives now.

Nothing here touches your own Rex server, `rex hosts` (which anything that follows a Rex host reads),
`~/.kube/config`, Homebrew or your tailnet. Everything lives in this repository and in the `kind-yard` cluster.

## The pieces

| Piece | Where |
| --- | --- |
| kind v0.33.0 | `.bin/kind` (installed with `go install`, not Homebrew) |
| Cluster `kind-yard` (Kubernetes 1.37, containerd 2.3) | kubeconfig in `.kube/config` |
| agent-sandbox v1.0.13 (`v1beta1`) | `deploy/kind/agent-sandbox-v1.0.13.yaml`, namespace `agent-sandbox-system` |
| Image `yard-base:dev` (Debian trixie, Rex 1.0.1, Claude Code 2.1.341, uid 1000) | `images/` |
| Gateway `yard-gw` (Rust, `yard-controller gateway`): `/s/<sandbox>/api/*` and `/deckhand/*`, wakes paused sandboxes | `crates/yard-controller/`, `deploy/kind/system.yaml`, published on `127.0.0.1:7300` only (nginx version kept in `deploy/kind/gw-nginx.yaml`) |
| Idle controller (`yard-controller idle`): pauses sandboxes idle past `yard.dev/idle-after` (default 15m) | `crates/yard-controller/`, `deploy/kind/system.yaml` |
| Egress proxy `yard-egress`: the only way out, HTTPS to an allowlist, every decision logged | `crates/yard-egress/`, `deploy/kind/system.yaml` (allowlist in ConfigMap `yard-egress`) |
| NetworkPolicies: in, only the gateway (and the controller to deckhand); out, only DNS and the proxy | `deploy/kind/base.yaml` |
| gVisor release-20261130 in the kind node, RuntimeClass `gvisor` | `deploy/kind/gvisor.yaml`; `deploy/kind/up` puts the binaries in the node, and `deploy/kind/cluster.yaml` has containerd pass `dev.gvisor.*` pod annotations (both were done by hand in the POC) |
| SandboxTemplate + SandboxWarmPool `rex-claude` (1 warm) | `deploy/kind/warmpool.yaml` |
| deckhand: a second container in each sandbox, on Rex's socket, HTTP on :7298 | `crates/deckhand/` (Rust, rex-rs 0.1.1), routed at `/s/<name>/deckhand/` |
| Image `yard-system:dev` (183 MB): `yard-controller` and `yard-egress` | `images/Dockerfile --target system` |
| Build benchmark: rex-rs under runc and gVisor | `bench/` |
| Sandboxes the POC ran, which the record below refers to: `sb1` (Claude Code signed in, rex-rs in `~/work`), `sb2`, `sb3` (gVisor), `sb4` (dummy model token), claim `c1` | Gone with that cluster |

The Rust is one workspace (`Cargo.toml` at the root): `crates/deckhand`, `crates/yard-controller`, `crates/yard-egress`.
`cargo test --workspace` runs the unit tests, including a git bundle round trip.

## Driving it

```sh
cd yard                                       # the repository root
export KUBECONFIG=$PWD/.kube/config           # the kind cluster's, never ~/.kube/config
deploy/kind/up                                # the cluster, from nothing; safe to run again
scripts/yard ls                               # sandboxes, mode, sessions
scripts/yard up sb4 [--gvisor]                # a new sandbox, ready in ~6 s
scripts/yard rex sb1 ls                       # any rex command, against that sandbox
scripts/yard rex sb1 capture -s SESSION -b BLOCK --trim
scripts/yard pause sb1 && scripts/yard resume sb1 # pod deleted, volume kept; Claude Code resumes
scripts/yard up sb5 --idle 10m                # paused after 10 idle minutes (default 15m; never: --idle never)
scripts/yard idle                             # the idle controller's view: busy or idle, for how long, why
scripts/yard logs sb1
scripts/yard rm sb4

# a paused sandbox wakes when something connects to its Rex: any rex command just works, ~1 s later
scripts/yard rex sb2 ls

# repositories in and out as git bundles: no credentials in the sandbox
scripts/yard repo-in sb1 ~/some/clone rex-rs                 # clones ~/work/rex-rs (or fetches into it)
scripts/yard task sb1 t5 "fix the typo in …, then commit" --repo rex-rs # own worktree, branch yard/t5
scripts/yard repos sb1                                       # branches and commits ahead of what came in
scripts/yard repo-out sb1 rex-rs ~/some/clone                # fetched as refs/remotes/yard-sb1/yard/t5
scripts/yard repo-out sb1 rex-rs out.bundle                  # or kept as a file

# deckhand: types into an agent only after reading its screen and status
scripts/yard agents sb1                           # each agent: state, and input ready/busy/dialog/draft/sign_in
scripts/yard task sb1 t3 "Summarize ~/work/demo" /home/agent/work/demo # start Claude Code, deliver once per id
scripts/yard say sb1 SESSION BLOCK "next instruction" 30             # waits up to 30 s for the agent to take input
scripts/yard screen sb1 SESSION BLOCK
scripts/yard activity sb1                         # what the idle controller sees

# egress: what left, what was refused
scripts/yard egress sb1 20
kubectl -n yard edit configmap yard-egress        # the allowlist; picked up within a minute

# after changing the Rust or the manifests
docker build -t yard-system:dev --target system -f images/Dockerfile .   # from the repository root
docker build -t yard-base:dev -f images/Dockerfile .
scripts/yard deploy                               # load into kind, apply, restart the system pods

# a model token instead of signing in (Phase 1: a per-sandbox gateway token)
kubectl -n yard create secret generic yard-llm-sb5 --from-file=token=FILE   # then up, or pause/resume
```

`scripts/yard rex` runs `rex -S http://127.0.0.1:7300/s/<name>` without this pane's `REX_*`
variables, and refuses if the server that answers has this Mac's `host_id`.

`sb1`'s Claude Code was in session `agents`, window `claude`. To see it in Rex.app you would add
`http://127.0.0.1:7300/s/sb1` as a remote host, but anything that follows Rex hosts would then follow
it too and keep it awake, so that is deliberately not done.

## What it proved

| Claim from the plan | Result |
| --- | --- |
| `rex server run` works as a pod's only process | Yes. tini → rex; first boot runs `rex skill setup --agent claude` onto the volume. |
| One gateway reaches many sandboxes by path prefix | Yes. Control (`/api/control`) and data (`/api/data`, a 3 MB `rex cp` round trip with matching checksums) both route through `/s/<name>`. |
| The anonymous listener can be fenced to the gateway | Yes. kindnet enforces the NetworkPolicy: a stray pod and another sandbox both time out; the gateway connects. Rex sees every caller as `anonymous` from the gateway's IP, as expected. |
| Pause = delete the pod, keep the volume | Yes. `operatingMode: Suspended` → pod gone in ~1 s, PVC bound; resume → Rex answering in ~1 s. |
| Claude Code comes back in the same conversation | Yes, twice. After the pause/resume and after `kill -9` of Rex (`clean_shutdown: false`), Claude answered the codeword it was given before. Block IDs stay the same across restores. |
| gVisor runs Rex and agents | Yes. `Starting gVisor…`, real PTYs (`/dev/pts/0`), Rex through the gateway, Claude Code starts. |
| Warm pools make starts instant | Yes. A `SandboxClaim` was bound in 87 ms and its Rex answered through the gateway at 126 ms; the pool refilled itself. |
| Claude Code's first run can be settled in the image | Yes. A fresh sandbox's Claude Code skips theme, onboarding, security notes and folder trust (including subfolders of `~/work`) and lands at its prompt. With a model token mounted, it also skips sign-in. |
| deckhand never types into a dialog | Yes. With the `/model` picker open it refused (409, `reason: dialog`, with the screen); after Esc it delivered and Claude answered. It reads a fresh agent's placeholder as ready and an unsent draft as not. |
| A task is delivered once | Yes. `POST /v1/tasks` started Claude Code in a new folder and delivered the prompt in 1 s; Claude wrote the file. A retry returns the first delivery. |
| Upgrading a sandbox keeps its state | Yes. Changing `sb1`'s pod template (adding deckhand) and pausing and resuming it kept the volume, the sessions and Claude's conversation. |
| Repositories can come and go without credentials | Yes, as git bundles. rex-rs (420 KB bundle) went in through deckhand in 0.15 s. A task got its own worktree on `yard/t3`; Claude fixed a doc comment and committed as `Yard agent (sb1)`. The commit came back in 0.08 s and was fetched into a clone as `yard-sb1/yard/t3`, with the clone's checkout untouched. Asking again with nothing new returns 409. |
| Egress can be locked to an allowlist | Yes. kindnet enforces egress policy: direct connections to the internet, the API server and another sandbox time out. Through `yard-egress`, Claude Code (signed in with a subscription), git (github.com) and npm work; `example.com`, plain HTTP and the metadata address are refused. Every request is logged with the sandbox's name. |
| Idle sandboxes pause themselves | Yes. With the default 15 minutes, the controller paused `sb2` at 900 s and `sb4` at 904 s idle. Anything it can't read (no deckhand) counts as busy and is never paused. |
| A paused sandbox wakes on connect | Yes. A plain `rex ls` against paused `sb4` answered in 0.65 s; the gateway resumed it and held the connection until Rex answered (0.62 s). A status read of a paused deckhand answers `503 {"paused": true}` and doesn't wake it. |
| Sandboxes survive the node going down | Yes, by accident: Docker Desktop quit on the evening of 10 Dec (found down at 20:53), taking the kind node with it. When Docker came back, the node, the system pods and the warm spare restarted on their own; paused sandboxes stayed paused. A `rex ls` woke `sb1` in 0.62 s with all four sessions, and Claude's conversation in `task t3` was intact. |
| gVisor's cost on a real build | Measured, twice: rex-rs (242 crates), 4 cores each. Full build 22.5–23 s on runc, 44–47 s on gVisor (2×). Rebuild after a one-line change 3.6–3.8 s vs 8.8–10.4 s (2.4–2.7×). Tests 2.8 s vs 3.8 s. Fetching crates is about the same. |

## What it taught us

- **A resumed Claude Code can show a one-time dialog** (a "try flicker-free output?" prompt) that
  swallows the next thing typed. Anything that sends prompts (deckhand, or a supervisor of its own) must read the
  screen or the program status before typing, and the image should pre-seed Claude Code's
  settings so first-run and promo screens don't appear.
- **First run needs onboarding**: theme, login method, the sign-in code, security notes, folder
  trust. Each sandbox signed in separately; Phase 1's LLM gateway token removes all of it.
- **gVisor's newer releases ship a `gvisor-bin/` folder** (the sentry and helpers) that must sit
  next to `runsc`; installing `runsc` alone fails with `gvisor_sentry not usable`.
- **gVisor overhead is real for file-heavy work**: 4,000 small files plus a 200-file git commit
  took 103 ms on runc and 439 ms on gVisor (local volume, default gVisor settings). Measure real
  builds before making gVisor the default for build-heavy repositories.
- **agent-sandbox details**: pod labels come from the template, not the Sandbox object; the
  headless Service selects `agents.x-k8s.io/sandbox-name-hash`; a claim's sandbox name comes from
  the pool (`rex-claude-xxxxx`), read from `status.sandbox.name`; claims require a warm pool.
- **Sizes**: the image is 1.8 GB (Node.js and Claude Code are most of it).
- **Rex's `idempotency_key` doesn't survive a server restart.** A retried `session.create` after a
  pause made a second session. deckhand now records each task's session on the volume before it
  types, and a retry reuses it.
- **An agent that never got going doesn't resume.** Claude Code without sign-in reports no resume
  command, so after a restart Rex brings its pane back as a shell. deckhand checks the pane's
  foreground process and replaces the session when the prompt was never delivered.
- **agent-sandbox doesn't roll a running pod when its template changes.** Applying an upgrade is a
  pause and resume, which keeps the volume.
- **Esc puts an interrupted prompt back in Claude Code's input box**, where deckhand sees it as a
  draft and won't type over it.
- **gVisor needs mount hints for a socket shared between containers.** deckhand couldn't see
  Rex's socket in `/run/rex` until the pod carried `dev.gvisor.spec.mount.run.{share,type}`
  annotations, and containerd only passes those through with `pod_annotations = ["dev.gvisor.*"]`
  on the runsc runtime. Files on the home volume were shared fine without hints.
- **Claude Code trusts a git repository, not a folder under a trusted one.** A task's worktree
  opened on "Is this a project you trust?" although `~/work` was trusted. deckhand now records
  trust for a repository when it arrives and for each task's worktree; sending it in is the
  decision to trust it.
- **Claude Code reaches for more than the model API**:
  - Datadog log intake, gone with `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` (in the template).
  - `mcp-proxy.anthropic.com` for the signed-in account's claude.ai connectors (four of them on
    sb1), about 50 attempts each time agents resume. Gone with
    `ENABLE_CLAUDEAI_MCP_SERVERS=false` (in the template since 10 Dec); `claude mcp list` then
    shows none. Sandboxes shouldn't carry a person's connectors anyway.
  - `downloads.claude.ai` for the signed model catalog (`/model-catalog/v1/catalog.json`), which
    fills in model names in pickers. Refused on purpose: Claude Code falls back to the copy it
    ships with. It is not the updater; `DISABLE_AUTOUPDATER=1` is set in the image.
- **"Busy" has to include people and programs, not just agents.** deckhand counts a client
  connected for more than 5 s (Rex.app, an attached CLI) and any foreground program that isn't a
  shell or an idle agent (a build someone left running). So a sandbox open in Rex.app never
  pauses, and neither would one that anything following its Rex host keeps a connection to.
- **A claim that started this way needs claiming again to pick up template changes.** Claim `c1`
  was bound before deckhand joined the template, so the idle controller couldn't read it and kept
  it awake. Deleting the claim and claiming again bound the current spare (re-claimed 10 Dec).
- **After a node restart, agent-sandbox takes ~15 s to come back**, so the first claim waited for
  its controller; the adoption itself took 0.23 s.
- **The egress proxy names a new pod's requests right away**: an unknown source address now
  triggers an immediate pod list (at most twice a second) instead of waiting up to 10 s.
- **gVisor roughly doubles compile time** on a real Rust build. Fine for agents that edit and
  test; a build-heavy template may want runc on dedicated nodes, or a microVM.

## Next: a sandbox on the tailnet

`scripts/yard up NAME --tailnet` gives the sandbox Rex's built-in Tailscale: it joins as
`yard-NAME`, tagged `tag:yard-sandbox`, and Rex checks each caller's Tailscale identity. It needs:

1. In the tailnet policy, a tag owner for `tag:yard-sandbox` (and, if your policy isn't allow-all,
   a rule letting your devices reach it on 443).
2. An auth key: tagged `tag:yard-sandbox`, pre-approved, ephemeral, single use, saved to a file only
   you can read. Then `scripts/yard tailnet-key NAME FILE` and `scripts/yard up NAME --tailnet`.

It's reached with `rex -S https://yard-NAME.<tailnet>.ts.net`, never added to `rex hosts`.

With egress locked down, the sandbox can't reach Tailscale directly. The allowlist includes
`.tailscale.com`, and Rex has `HTTPS_PROXY`, so the node should reach its control plane and DERP
relays through `yard-egress` (no direct UDP: every connection relayed). That's untested until
the key exists; if it fails, the fallback is a narrow egress rule for tailnet sandboxes, or the
gateway as the single tailnet node (Phase 3).

## Removing it

```sh
cd yard
.bin/kind delete cluster --name yard --kubeconfig .kube/config   # cluster, sandboxes, volumes, gVisor
docker image rm yard-base:dev yard-system:dev yard-bench:dev
rm -rf .bin .kube                                                # kind binary and kubeconfig
```

Docker Desktop was started for this; quit it if you don't otherwise need it.
