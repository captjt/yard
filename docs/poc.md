# Yard POC (local)

Rex servers as Kubernetes sandboxes, on one Mac, in a throwaway kind cluster. Built 10 Dec 2026
to prove the plan locally.

Its gateway, idle controller, warm pool and command line have since been replaced by
`yard-controller`, which serves Yard's API (v0) on the same kind cluster: [the README](../README.md)
and [the quickstart](quickstart.md) describe what runs now. This page is the record of what the
proof of concept proved and taught; names below (`sb1`, `yard-gw`, `scripts/yard repo-in`, the
warm pool) are of the POC, and are gone.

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
  swallows the next thing typed. Anything that sends prompts (deckhand, or a supervisor of its own)
  must read the screen or the program status before typing, and the image should pre-seed Claude
  Code's settings so first-run and promo screens don't appear.
- **First run needs onboarding**: theme, login method, the sign-in code, security notes, folder
  trust. Each sandbox signed in separately. In Yard, the image settles the first-run screens, and a
  model token in the sandbox's `token` slot takes the place of signing in.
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
