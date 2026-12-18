# Building a client

For a program that drives Yard through API v0: how to test it without a cluster, against
`yard-fake`; how to check that a Yard keeps the contract, with `yard-conformance`; and the Rust
types both use, in `yard-types`. The API itself is in the [API guide](api.md) and
[`openapi.json`](../crates/yard-types/openapi.json).

- [yard-fake](#yard-fake)
- [The control surface](#the-control-surface)
- [Where the fake and a real Yard differ](#where-the-fake-and-a-real-yard-differ)
- [yard-conformance](#yard-conformance)
- [yard-types](#yard-types)

None of these crates is published to crates.io yet. Depend on them by git, pinned to a commit:

```toml
[dev-dependencies]
yard-fake = { git = "https://github.com/captjt/yard", rev = "COMMIT" }
```

and `yard-types` or `yard-conformance` the same way.

## yard-fake

`yard-fake` is API v0 in one process, in memory: no Kubernetes, no pods, no Rex. It keeps every
rule a client can see: phases and the action table, admission with `max` and queue positions,
idle pauses, `release_after` and `ttl`, `PUT` and `PATCH` and files and their revisions, events
and cursors (410 included), scopes and tenants, and tasks. The conformance suite holds it to the
same cases as a real Yard. A sandbox's start takes a time its template sets, on the fake's clock;
the gateway answers for Rex and deckhand itself; a task's agent does what the test tells it.

**As a program**, for a client in any language:

```sh
cargo run -p yard-fake
```

```text
yard-fake: API on http://127.0.0.1:7400, control on http://127.0.0.1:7401
```

`--api` and `--control` choose the addresses (`127.0.0.1:0` picks free ports, and the first line
says which), and `--config FILE` a setup of your own. With none, it has the setup the
conformance suite expects:

| Token | Tenant | Scopes |
| --- | --- | --- |
| `yard-full` | `yard` | `read`, `manage`, `attach` |
| `yard-read` | `yard` | `read` |
| `yard-manage` | `yard` | `manage` |
| `yard-attach` | `yard` | `attach` |
| `other-full` | `other` | `read`, `manage`, `attach` |

and the templates `basic` (`max` 50, ready 300 ms after it starts), `small` (`max` 1),
`no-tasks`, `files` (a required file `seed`), `stuck` (never ready), `broken` (fails, with a
volume), `broken-no-volume` (fails before it has one), and `elsewhere`, which only `other` may
use. Each takes an optional file `token` and the agent `claude`. These tokens are made up and
work only on a fake; the [API guide](api.md) uses them throughout.

A config of your own is JSON: tenants, tokens, and templates, each a template as
`GET /v1/templates/{name}` shows it, with how its sandboxes start:

```json fake-config
{
  "tenants": [{"name": "team", "templates": ["dev"]}],
  "tokens": [{"token": "team-token", "tenant": "team", "scopes": ["read", "manage"]}],
  "templates": [{
    "template": {
      "name": "dev",
      "capabilities": {"os": "linux", "arch": "arm64", "agents": ["claude"]},
      "isolation": "gvisor",
      "max": 2,
      "start_timeout": "5m",
      "idle": {"after": "15m", "waiting_after": "2h", "release_after": "1d"},
      "tasks": true
    },
    "start": {"kind": "ready", "after_ms": 2000}
  }],
  "agent": {"kind": "auto", "work_ms": 1000}
}
```

| Field | Means |
| --- | --- |
| `start` | What a sandbox's start does: `{"kind": "ready", "after_ms": N}` (the default, 300 ms), `{"kind": "never"}` (it stays `starting`), or `{"kind": "fail", "after_ms": N, "volume": true}` (it fails, with or without its volume) |
| `agent` | What a task's agent does once its prompt is delivered: `{"kind": "scripted"}` (the default: only what the control surface says), or `{"kind": "auto", "work_ms": N}` (`working` at once, `done` N ms later) |
| `timing` | `event_retention_secs` (600, and no less), `wake_timeout_secs` (120), `delivery_ms` (how long typing a prompt takes, 100) |

Use `auto` for a client that only needs tasks to finish; use `scripted` to test what it does
when an agent waits, fails or is cut off.

**As a library**, for a Rust client's tests: `Fake::start` takes a `Config` and binds both
ports on free addresses. This test, from the fake's own, stops the clock and moves it by hand:

```rust from=crates/yard-fake/tests/clock.rs
    let mut config = Config::example();
    config.clock = Clock::stopped("2026-01-01T00:00:00Z".parse().unwrap());
    let fake = Fake::start(config).await.unwrap();
    let http = reqwest::Client::new();
    let r = http.put(format!("{}/v1/sandboxes/sb1", fake.api_url())).header("authorization", "Bearer yard-full").body(r#"{"template": "basic"}"#).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 201);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(phase(&http, &fake, "sb1").await, "starting", "no time has passed on a stopped clock");
```

With `Clock::system()` (the default) time passes as it does, and `fake.control().advance(…)`
still jumps it forward. `fake.control()` does in Rust everything the control surface does over
HTTP.

## The control surface

The control surface is a second port, apart from the API, that moves the fake's clock, scripts
agents and makes things go wrong. It takes no token: bind it where only your tests reach it.
Its JSON calls need `content-type: application/json` (the API's don't).

The examples run against `cargo run -p yard-fake`, with a token in a file as in the
[API guide](api.md#trying-it):

```sh fake
Y=http://127.0.0.1:7400
C=http://127.0.0.1:7401
mkdir -p .tmp && (umask 077; printf 'yard-full\n' > .tmp/token; sed 's/^/Authorization: Bearer /' .tmp/token > .tmp/auth)
curl -sS $C/control/hooks
```

```json output
{"hooks":["advance","agent","fail-next-start","kill-pod","delete","api","restart"]}
```

Fifteen minutes on, a sandbox of `basic` that nobody used has paused:

```sh fake
curl -sS -X PUT $Y/v1/sandboxes/sb1 -H @.tmp/auth -d '{"template": "basic"}' -o /dev/null
sleep 1
curl -sS -X POST $C/control/advance -H 'content-type: application/json' -d '{"secs": 900}' -o /dev/null
curl -sS $Y/v1/sandboxes/sb1 -H @.tmp/auth | jq -c '{phase, reason}'
```

```json output
{"phase":"paused","reason":"idle"}
```

| Route | Does |
| --- | --- |
| `GET /control/hooks` | Which hooks it offers (all of them) |
| `GET /control/now` | The fake's time |
| `POST /control/advance` `{"secs": S, "ms": M}` | Moves the clock forward |
| `POST /control/api` `{"down": true, "delay_ms": N}` | The API answers 503 while down; each answer is held N ms |
| `POST /control/restart` | A controller restart: events are lost, and every cursor answers 410 |
| `POST /control/tenants/{tenant}/sandboxes/{name}/fail-next-start` `{"volume": B}` | Its next start fails, with or without a volume |
| `POST /control/tenants/{tenant}/sandboxes/{name}/kill-pod` | Its pod dies, and a new one starts |
| `POST /control/tenants/{tenant}/sandboxes/{name}/delete` | It's deleted outside the API, as `kubectl delete` would |
| `POST /control/tenants/{tenant}/sandboxes/{name}/touch` | A client uses it: its idle time starts again |
| `POST /control/tenants/{tenant}/tasks/{id}/agent` `{"step": S}` | Its agent goes `working`, `waiting`, `idle` (back at an empty prompt) or `error`. With `error` only, an optional `"message"` becomes the task's `message`, as a real deckhand passes one on; with another step it's 400 |
| `POST /control/tenants/{tenant}/tasks/{id}/survives-restart` `{"survives": B}` | Whether a waiting agent is still there after its pod is replaced |
| `PUT /control/tenants/{tenant}/tasks/{id}/commits` (a git bundle) | What its bundle route answers |
| `PUT /control/tenants/{tenant}/sandboxes/{name}/logs/{container}` `{"lines": […]}` | What its logs route answers for that container |
| `PUT /control/tenants/{tenant}/sandboxes/{name}/egress` `{"decisions": […]}` | What its egress route answers |

[Tasks](tasks.md) walks a task through every one of its phases with these.

## Where the fake and a real Yard differ

A client that passes against the fake should work against a real Yard, but some things only a
cluster has:

| | yard-fake | A real Yard |
| --- | --- | --- |
| A sandbox becomes ready | Its template's `start` time after it starts | When its pod passes its readiness probe: seconds, or minutes for a new image |
| A failed start | Keeps its volume as `start` says | Keeps its volume only if it was ever bound |
| A sandbox's `message` | The fake's words | Kubernetes' words, as they come |
| Deadlines (idle, `release_after`, `ttl`, `start_timeout`) | At the exact instant, on its clock | When the controller's timer runs: a few seconds late |
| The gateway | Answers itself, with JSON saying what reached it | Passes the request to Rex or deckhand |
| Repositories | Reads a bundle's header and gives a receipt; nothing is fetched | deckhand checks the bundle and fetches it with git |
| A task's agent | Does what the config or the control surface says | A real agent, read off its screen |
| Logs and egress | What the control surface put there | The pod's log, and the egress proxy's decisions |
| Idle | Only the gateway, tasks, repositories put in, and `touch` count | Also what deckhand sees: clients, agents, foreground programs, probes |
| `GET /healthz` | 401 or 404, like any path not in the API | 200, with no token |
| Tenants | `yard` and `other` | Named after their namespaces |

A client shouldn't depend on any of these: wait for phases through events, not for times.

## yard-conformance

`yard-conformance` is the contract, written as cases run through the API alone: one per cell of
the [action table](api.md#what-each-action-does-in-each-phase), and one per rule beyond it. It
runs against the fake in Yard's own CI, and against a real Yard the same way:

```sh
cargo run -p yard-conformance -- --list
```

lists each case with its groups and what it checks:

| Group | Cases | Need |
| --- | --- | --- |
| `core` | 148 | The API alone |
| `timing` | 18 | Time to pass, or a clock to move: idle, `release_after`, `ttl`, retention |
| `agent` | 10 | An agent the suite can move from step to step |
| `faults` | 8 | Pods killed, sandboxes deleted outside the API, a failed start, a restart |

A case can be in two groups, so the counts add up to more than its 181 cases.

**Against a fake**, every case runs, in about 15 seconds, since the fake's clock jumps:

```sh fake
cargo run -q -p yard-conformance -- --fake http://127.0.0.1:7400 http://127.0.0.1:7401 --only table.put-same-spec
```

```text output
ok   core    table.put-same-spec.starting                        2ms
ok   core    table.put-same-spec.ready                         314ms
ok   core    table.put-same-spec.paused                        314ms
ok   core    table.put-same-spec.released                      314ms
ok   core    table.put-same-spec.failed                        314ms
ok   core    table.put-same-spec.deleted                         2ms
ok   core    table.put-same-spec.queued                          1ms
7 passed, 0 failed, 0 skipped
```

`--group G`, `--only PREFIX` and `--skip PREFIX` choose cases (each may be given more than once);
`--slow` runs the cases that wait out event retention or the wake timeout, which against a real
Yard take more than ten minutes. It exits 1 if any case fails.

**Against a real Yard**, `--target FILE` reads where it is, and the tokens' files:

```json
{
  "base_url": "https://yard.example.com",
  "tenant": "team",
  "other_tenant": "team-b",
  "token_files": {"full": "tokens/full", "read": "tokens/read", "manage": "tokens/manage", "attach": "tokens/attach", "other": "tokens/other"},
  "fixtures": {"basic": "basic", "small": "small", "agent": "claude"}
}
```

| Field | Means |
| --- | --- |
| `base_url`, `tenant`, `other_tenant` | The API, and the two tenants its tokens belong to |
| `token_files` | A file for each token, relative to the target file: `full` (`read`, `manage`, `attach`), one each for `read`, `manage` and `attach`, and `other`, the other tenant's, with all three |
| `fixtures` | The templates the cases use, by role: `basic`, `small` (`max` 1), `no_tasks`, `files` (with a required file), `stuck`, `broken`, `broken_no_volume`, `not_allowed`, and the `agent`, `file` and `required_file` names. Each defaults to the fake's name |
| `control_url` | Optional: a control surface for the hooks. Without one, only cases that need none run; the rest are skipped, and said so |
| `ready_timeout_secs`, `wake_timeout_secs`, `event_retention_secs`, `task_retention_secs`, `margin_secs` | How long the target takes and keeps things, if not the defaults (120, 120, 600, 7 days, 15) |
| `concurrency` | How many cases run at once (4) |

Without a control surface, the cases that need a fault, a scripted agent or a moved clock are
skipped, so a real Yard of your own is checked on the API alone. Yard's own local cluster has
one, `yard-kind-hooks` (dev only, never on a cluster anyone else uses), which waits instead of
moving the clock and makes faults with `kubectl`. See [`CONTRIBUTING.md`](../CONTRIBUTING.md).

The cases use the target file's two tenants, and make sandboxes and tasks named `c<run>-<n>`.
Each case deletes what it made, volumes too, when it ends. Run them only against tenants kept for
tests: the admission cases fill the `small` template's one place, and a sandbox someone else
made there would fail them.

## yard-types

`yard-types` is API v0 as Rust types: what each request and answer holds, and the checks on
names, labels, durations and sizes that the server and its clients share. The fake and the
controller use it; so may a Rust client, to send exactly what the server will take. Its
documentation:

```sh
cargo doc -p yard-types --no-deps --open
```

`crates/yard-types/openapi.json` is generated from these types, and a test fails when it's out of
date. A client in another language can be generated from it.
