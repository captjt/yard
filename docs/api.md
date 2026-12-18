# API v0

A guide to Yard's API, version 0, for anyone calling it with `curl` or writing a client. It
explains the rules a client relies on, each with an example. The reference, route by route and
field by field, is the OpenAPI document,
[`crates/yard-types/openapi.json`](../crates/yard-types/openapi.json); this page doesn't repeat
it. The words used here are defined in [concepts](concepts.md).

Every example on this page was run against `yard-fake`, the in-memory Yard, and printed what's
shown under it. `scripts/check-docs` runs them again on every change, so they stay true. Values
that differ from run to run (times, uids, revisions, cursors) will differ when you run them.

- [Trying it](#trying-it)
- [Requests](#requests)
- [Create or get: 201, 200, 409](#create-or-get-201-200-409)
- [Reading and listing](#reading-and-listing)
- [Revisions and If-Match](#revisions-and-if-match)
- [Files](#files)
- [Pause, resume, release, delete](#pause-resume-release-delete)
- [What each action does in each phase](#what-each-action-does-in-each-phase)
- [Events and cursors](#events-and-cursors)
- [Tasks, repositories and bundles](#tasks-repositories-and-bundles)
- [The gateway](#the-gateway)
- [Logs and egress](#logs-and-egress)
- [Errors](#errors)
- [Durations](#durations)
- [Names](#names)
- [Limits](#limits)
- [The OpenAPI document](#the-openapi-document)

## Trying it

`yard-fake` serves the whole API from memory, with no cluster. From a clone of the repository:

```sh
cargo run -p yard-fake       # API on 127.0.0.1:7400, its control surface on 127.0.0.1:7401
```

In another shell, from the same folder:

```sh fake
Y=http://127.0.0.1:7400
mkdir -p .tmp
echo yard-full > .tmp/token
(umask 077; sed 's/^/Authorization: Bearer /' .tmp/token > .tmp/auth)
curl -sS -H @.tmp/auth $Y/v1/templates | jq -r '.templates[].name'
```

```text output
basic
broken
broken-no-volume
files
no-tasks
small
stuck
```

`yard-full` is one of the fake's made-up tokens, with every scope. Against a real Yard, your token
is a file the operator gave you: make `.tmp/auth` from it with the same `sed`, and set `Y` to your
Yard's address. A token never goes in a command's arguments, where other users of the machine and
your shell's history can read it; `curl -H @FILE` reads the header from a file.

## Requests

- Every route is under `/v1`, but the gateway's (`/s/…`).
- Every request needs `Authorization: Bearer <token>`. Without one, or with one Yard doesn't know,
  it's 401. With a token that lacks the route's [scope](concepts.md#token-and-scopes), 403.
- Bodies are JSON, but a file's and a bundle's, which are bytes. A field Yard doesn't know is
  refused with 400, and so is a query parameter it doesn't know: a typo never passes silently.
- Every answer is JSON, but a bundle. Every error is `{"error": {"code", "message"}}`; a client
  acts on `code` and shows `message` to people. See [errors](#errors).
- Times are RFC 3339, in UTC. Durations are written `90s`, `15m`, `2h`, `7d`. See
  [durations](#durations).

```sh fake
curl -sS $Y/v1/templates
```

```json output
{"error":{"code":"unauthenticated","message":"a request needs Authorization: Bearer with a token Yard knows"}}
```

## Create or get: 201, 200, 409

A sandbox is named by its client, and `PUT /v1/sandboxes/{name}` is create-or-get. A client that
isn't sure its first `PUT` arrived sends it again: it can't make two sandboxes.

- **201**: there was no sandbox by that name, and it made one.
- **200**: one is there with the same spec. Nothing changes: a `PUT` never resumes or changes a
  sandbox.
- **409** `spec_mismatch`: one is there with a different spec. The answer carries it as it is.

Each answers the sandbox as it is.

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb1 -d '{"template": "basic", "labels": {"team": "docs"}}' \
  -o .tmp/sb1.json -w '%{http_code}\n'
jq . .tmp/sb1.json
```

```text output
201
{
  "name": "sb1",
  "uid": "911c1f16-b051-492f-93fb-dd64ff6885ed",
  "template": "basic",
  "revision": "04012f3920fd",
  "phase": "starting",
  "reason": "created",
  "generation": 1,
  "volume": "kept",
  "labels": {
    "team": "docs"
  },
  "annotations": {},
  "env": {},
  "files": [],
  "repos": [],
  "idle": {
    "after": "15m",
    "waiting_after": "2h",
    "release_after": "1d"
  },
  "ttl": "7d",
  "created_at": "2026-12-18T04:24:33.719226Z",
  "phase_at": "2026-12-18T04:24:33.719226Z"
}
```

The same `PUT` again:

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb1 -d '{"template": "basic", "labels": {"team": "docs"}}' \
  -o /dev/null -w '%{http_code}\n'
```

```text output
200
```

A different spec under the same name:

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb1 -d '{"template": "basic"}' | jq '{error, phase: .sandbox.phase}'
```

```json output
{
  "error": {
    "code": "spec_mismatch",
    "message": "sandbox sb1 is there with a different spec"
  },
  "phase": "starting"
}
```

**The spec** is everything in the body but `annotations`: `template`, `labels`, `env`, `files`,
`idle` and `ttl`. It's compared as sent, so a `ttl` given isn't the same as one left out, even
when it's the default. Files are compared by their contents as they are now: see [files](#files).

**A deleted sandbox's name** is free: a `PUT` to it makes a new sandbox (201), with a new `uid`
and an empty volume.

## Reading and listing

`GET /v1/sandboxes/{name}` answers one sandbox, a deleted one included while its record is kept.
`GET /v1/sandboxes` lists the tenant's sandboxes that aren't deleted, with a cursor to
[watch](#events-and-cursors) from. `?label=k=v` keeps those with that label; give it more than
once and all must match.

```sh fake
sleep 1
curl -sS -H @.tmp/auth "$Y/v1/sandboxes?label=team=docs" | jq -c '.sandboxes[] | {name, phase, generation}'
curl -sS -H @.tmp/auth "$Y/v1/sandboxes?label=team=other" | jq -c '.sandboxes'
```

```text output
{"name":"sb1","phase":"ready","generation":1}
[]
```

On the fake a start takes 300 ms, so after a second `sb1` is `ready`. A client never sleeps to
wait for a phase: it [watches events](#events-and-cursors), or reads again.

What a sandbox shows, field by field, is the `Sandbox` schema in the OpenAPI document. A file's
contents and hash are never shown: only its key and a revision.

## Revisions and If-Match

`PATCH /v1/sandboxes/{name}` changes annotations, and nothing else. A value sets one, `null`
removes one, and those left out stay as they are. It needs `If-Match` with the
[revision](concepts.md#generation-and-revision) the change is based on, so two clients can't
overwrite each other's annotations without knowing.

Without `If-Match`, 428:

```sh fake
curl -sS -H @.tmp/auth -X PATCH $Y/v1/sandboxes/sb1 -d '{"annotations": {"note": "hello"}}'
```

```json output
{"error":{"code":"revision_required","message":"a PATCH needs If-Match with the revision it's based on"}}
```

With the revision just read, the change is made, and the revision moves:

```sh fake
rev=$(curl -sS -H @.tmp/auth $Y/v1/sandboxes/sb1 | jq -r .revision)
curl -sS -H @.tmp/auth -X PATCH $Y/v1/sandboxes/sb1 -H "If-Match: $rev" -d '{"annotations": {"note": "hello"}}' \
  | jq -c '{revision, annotations}'
```

```json output
{"revision":"d23c5af75dc9","annotations":{"note":"hello"}}
```

The same `PATCH`, still naming the old revision, gets 412 `revision_mismatch`, with the sandbox as
it is now:

```sh fake
curl -sS -H @.tmp/auth -X PATCH $Y/v1/sandboxes/sb1 -H "If-Match: $rev" -d '{"annotations": {"note": "again"}}' \
  | jq -c '{code: .error.code, revision: .sandbox.revision, annotations: .sandbox.annotations}'
```

```json output
{"code":"revision_mismatch","revision":"d23c5af75dc9","annotations":{"note":"hello"}}
```

Only a change to annotations or files moves the revision. A pause, a resume or any other change of
phase never does, so a client's `PATCH` never loses a race with Yard's own work.

## Files

A template's file slots say which files a sandbox takes. In a `PUT`'s body, `files` maps each
slot's key to its contents in standard base64. The `files` template on the fake has a required
slot `seed` and an optional one, `token`:

```sh fake
seed=$(printf 'first' | base64)
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb2 -d "{\"template\": \"files\", \"files\": {\"seed\": \"$seed\"}}" \
  | jq -c '{phase, revision, files}'
```

```json output
{"phase":"starting","revision":"b862f11d0ee9","files":[{"key":"seed","revision":"4d284aac9f44"}]}
```

`PUT /v1/sandboxes/{name}/files/{key}` replaces one file, with the bytes as the body. A running
pod sees the new contents within about a minute, at `/run/yard/files/<key>`. The sandbox's
revision, and the file's, move only if the contents change:

```sh fake
printf 'not-a-real-token' > .tmp/model-token
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb2/files/token --data-binary @.tmp/model-token | jq -c '{revision, files}'
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb2/files/token --data-binary @.tmp/model-token | jq -c '{revision, files}'
```

```text output
{"revision":"776cd8bb23a3","files":[{"key":"seed","revision":"4d284aac9f44"},{"key":"token","revision":"fc7d093a2084"}]}
{"revision":"776cd8bb23a3","files":[{"key":"seed","revision":"4d284aac9f44"},{"key":"token","revision":"fc7d093a2084"}]}
```

The file route takes `If-Match` too, but doesn't need it.

**A `PUT` compares files as they are now.** Once a file is replaced or added, a retry of the
first `PUT`, carrying the files as they were, gets 409:

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb2 -d "{\"template\": \"files\", \"files\": {\"seed\": \"$seed\"}}" \
  -o /dev/null -w '%{http_code}\n'
```

```text output
409
```

So a client that changes a sandbox's files keeps its own copy of the spec up to date, or reads the
sandbox instead of putting it again.

## Pause, resume, release, delete

`POST …/pause` and `POST …/resume` are idempotent, and answer the sandbox as it is:

```sh fake
curl -sS -H @.tmp/auth -X POST $Y/v1/sandboxes/sb1/pause | jq -c '{phase, reason, generation}'
curl -sS -H @.tmp/auth -X POST $Y/v1/sandboxes/sb1/pause | jq -c '{phase, reason, generation}'
curl -sS -H @.tmp/auth -X POST $Y/v1/sandboxes/sb1/resume | jq -c '{phase, reason, generation}'
```

```text output
{"phase":"paused","reason":"requested","generation":1}
{"phase":"paused","reason":"requested","generation":1}
{"phase":"starting","reason":"resumed","generation":2}
```

A resume starts a new pod, so the generation goes up.

`DELETE /v1/sandboxes/{name}` must say what becomes of the volume: `?volume=keep` releases the
sandbox (no pod, the volume kept, its place under `max` given up), and `?volume=delete` deletes it.
Without `volume` it's refused, so a forgotten parameter never deletes a volume:

```sh fake
curl -sS -H @.tmp/auth -X DELETE $Y/v1/sandboxes/sb1
```

```json output
{"error":{"code":"invalid_request","message":"DELETE needs ?volume=keep or ?volume=delete"}}
```

```sh fake
curl -sS -H @.tmp/auth -X DELETE "$Y/v1/sandboxes/sb1?volume=keep" | jq -c '{phase, reason, volume}'
curl -sS -H @.tmp/auth -X DELETE "$Y/v1/sandboxes/sb1?volume=delete" | jq -c '{phase, reason, volume}'
```

```text output
{"phase":"released","reason":"requested","volume":"kept"}
{"phase":"deleted","reason":"requested","volume":"deleted"}
```

## What each action does in each phase

"Same" answers 200 with the sandbox as it is; 409 is `wrong_phase`, carrying the sandbox. The
conformance suite has a case for every cell (`yard-conformance --list`, the `table.` cases).

| | `queued` | `starting` | `ready` | `paused` | `released` | `failed` | `deleted` |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `PUT`, same spec | Same | Same | Same | Same | Same | Same | 201: a new sandbox |
| `pause` | 409 | → `paused` | → `paused` | Same | Same | Same | 409 |
| `resume` | Same | Same | Same | → `starting` | → `queued` or `starting` | → `queued` or `starting` | 409 |
| `DELETE ?volume=keep` | → `deleted`, or `released` if it has a kept volume | → `released` | → `released` | → `released` | Same | → `released`, or `deleted` if it never had a volume | Same |
| `DELETE ?volume=delete` | → `deleted` | → `deleted` | → `deleted` | → `deleted` | → `deleted` | → `deleted` | Same |
| `PATCH`, or a file `PUT` | Yes | Yes | Yes | Yes | Yes | Yes | 409 |
| The gateway, to Rex | 409 | Held until `ready` | Passed on | Wakes it; held until `ready` | 409 | 409 | 404 |
| The gateway, to deckhand | 409 | 409 | Passed on | 409 | 409 | 409 | 404 |

And:

- A pause of a `starting` sandbox stops its start. Its next resume starts again.
- A `ready` sandbox whose pod dies is `starting` again (reason `restarted`), on the same volume,
  with its generation raised.
- A write that fails part way answers 503 with the earlier steps kept. Every action is idempotent,
  so the client retries.

## Events and cursors

`GET /v1/events` is the tenant's events, oldest first, from a cursor. Every list (`GET
/v1/sandboxes`, `GET /v1/tasks`) answers with a cursor taken at the same moment as the list, so a
client that lists, then polls from that cursor, misses nothing between the two. Each answer
carries the cursor to give next.

```sh fake
cursor=$(curl -sS -H @.tmp/auth $Y/v1/sandboxes | jq -r .cursor)
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb3 -d '{"template": "basic", "labels": {"app": "demo"}}' -o /dev/null
sleep 1
curl -sS -H @.tmp/auth "$Y/v1/events?cursor=$cursor&wait=25&label=app=demo" | jq -c '.events[]'
```

```text output
{"object":"sandbox","seq":10,"at":"2026-12-18T04:24:34.875347Z","type":"starting","sandbox":"sb3","uid":"f46e9dd1-e18b-444e-b7cf-35807a327167","phase":"starting","generation":1,"volume":"kept","revision":"8ae92ae4817d","reason":"created"}
{"object":"sandbox","seq":12,"at":"2026-12-18T04:24:35.175347Z","type":"ready","sandbox":"sb3","uid":"f46e9dd1-e18b-444e-b7cf-35807a327167","phase":"ready","generation":1,"volume":"kept","revision":"8ae92ae4817d"}
```

- **`wait`** is how many seconds a poll may wait for an event, at most 30 (more is taken as 30).
  A poll that finds none in that time answers no events and the cursor it was given. Without
  `wait` it answers at once.
- **Without a cursor**, a poll starts from now.
- **`label=k=v`** keeps the events of sandboxes and tasks with that label. A filtered poll's cursor
  still moves past the events that didn't match, so a narrow watcher doesn't fall behind.
- **An event** is `{"object": "sandbox", …}` or `{"object": "task", …}`. A sandbox's `type` is
  `queued`, `starting`, `ready`, `paused`, `resumed`, `released`, `deleted`, `failed`, or
  `updated` (an annotation or a file changed: `revision` is the new one). A task's `type` is the
  phase it moved to. `phase` is the sandbox's phase after the event: a resume from `paused` is one
  `resumed` event with `phase: starting`.
- **`seq`** rises by one with each of the tenant's events. A client may use it to order events;
  the cursor is what it gives back.

Cursors are opaque. Events are kept at least 10 minutes. A cursor older than that, or from before
the controller restarted, answers 410 `cursor_expired`: the client lists again, and watches from
the new list's cursor. On the fake, the control surface's `restart` does what a controller restart
does:

```sh fake
cursor=$(curl -sS -H @.tmp/auth $Y/v1/sandboxes | jq -r .cursor)
curl -sS -X POST http://127.0.0.1:7401/control/restart -o /dev/null
curl -sS -H @.tmp/auth "$Y/v1/events?cursor=$cursor" -w '\n%{http_code}\n'
```

```text output
{"error":{"code":"cursor_expired","message":"that cursor is from before the oldest event kept, or from before a restart: list again"}}
410
```

A watcher, then, is a loop: list, keep the cursor, poll with `wait`, apply each event, and on 410
list again.

## Tasks, repositories and bundles

A task gives an agent a prompt in a sandbox. `PUT /v1/tasks/{id}` is create-or-get, as for
sandboxes: 201, 200 or 409 `spec_mismatch`. Its `create` is what `PUT /v1/sandboxes` takes, used
only when there's no sandbox by that name, and never compared:

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/tasks/t1 \
  -d '{"sandbox": "sb4", "create": {"template": "basic"}, "agent": "claude", "prompt": "Add a README."}' \
  | jq -c '{id, phase, sandbox, sandbox_phase}'
sleep 1
curl -sS -H @.tmp/auth $Y/v1/tasks/t1 | jq -c '{id, phase, sandbox_phase, session, pane}'
```

```text output
{"id":"t1","phase":"starting","sandbox":"sb4","sandbox_phase":"starting"}
{"id":"t1","phase":"delivered","sandbox_phase":"ready","session":"task-t1","pane":"agent"}
```

Without `create` and without a sandbox by that name, it's 404. A task to a sandbox whose template
has `tasks: false` is 409 `tasks_disabled`; one naming a repository the sandbox hasn't been given
is 409 `unknown_repo`.

`PUT /v1/sandboxes/{name}/repos/{repo}` puts a git bundle in, and `GET /v1/tasks/{id}/bundle`
gives a task's commits back as one. Both wake a paused sandbox and wait for a starting one; both
need `manage`. A task's phases, its promises, and code in and out are in [tasks](tasks.md).

## The gateway

`/s/{name}/api/…` is passed to the sandbox's Rex, and `/s/{name}/deckhand/…` to its deckhand,
with any method, WebSockets included. Both need `attach`. The token is taken off the request
before it goes on: the sandbox never sees it.

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb5 -d '{"template": "basic"}' -o /dev/null
curl -sS -H @.tmp/auth -X POST $Y/v1/sandboxes/sb5/pause -o /dev/null
curl -sS -H @.tmp/auth $Y/s/sb5/api/control | jq -c .
curl -sS -H @.tmp/auth $Y/v1/sandboxes/sb5 | jq -c '{phase, generation}'
```

```text output
{"authorization_seen":false,"generation":2,"method":"GET","passed_to":"rex","path":"/api/control","sandbox":"sb5"}
{"phase":"ready","generation":2}
```

The fake has no Rex: its gateway answers with what it would have passed on, and whether the
token reached it (`authorization_seen`). A real Yard passes the request to Rex. Either way, the
connection to the paused `sb5` woke it, and was held until it was ready (120 s at most, then 504
`wake_timeout`).

deckhand's routes never wake a sandbox: they answer 409 unless it's `ready`. A read through them
isn't activity, so a dashboard that polls a screen doesn't keep a sandbox up. A token without
`attach` gets 403:

```sh fake
echo yard-read > .tmp/token-read
(umask 077; sed 's/^/Authorization: Bearer /' .tmp/token-read > .tmp/auth-read)
curl -sS -H @.tmp/auth-read $Y/s/sb5/api/control
```

```json output
{"error":{"code":"forbidden","message":"this route needs the attach scope"}}
```

## Logs and egress

Two reads for a person looking into a sandbox: a container's log, and what the egress proxy
decided about it. Neither is in the conformance suite.

`GET /v1/sandboxes/{name}/logs` gives the last lines of `rex` (the default) or `deckhand`
(`?container=`), from its pod as it is now, oldest first: `tail` lines (200 by default, at most
5000), and at most 1 MiB. It needs `attach`, since a container's log can hold what was on a
screen. A sandbox with no pod (queued, paused, released or failed) answers 409 `wrong_phase`,
carrying the sandbox; this route doesn't wake one. Rex logs only failed requests and warnings
unless its template asks for more ([operating](operating.md#logs)).

`GET /v1/sandboxes/{name}/egress` gives the egress proxy's last decisions about the sandbox,
oldest first, as many as `tail`: each a time, a `verdict` (`allowed`, `denied`, or `failed`:
allowed, but the host couldn't be reached), a host and a port, a refusal's `reason`, and the
bytes each way. Never a path. It needs `read`, and goes back only as far as the proxy's log
still holds.

On the fake, both answer what its control surface last put there:

```sh fake
C=http://127.0.0.1:7401
curl -sS -X PUT $C/control/tenants/yard/sandboxes/sb5/logs/rex -H 'content-type: application/json' -d '{"lines": ["rex: listening", "rex: client attached"]}' -o /dev/null
curl -sS -H @.tmp/auth "$Y/v1/sandboxes/sb5/logs?tail=1" | jq -c
curl -sS -X PUT $C/control/tenants/yard/sandboxes/sb5/egress -H 'content-type: application/json' -d '{"decisions": [{"at": "2026-01-01T00:00:00Z", "verdict": "denied", "host": "example.com", "port": 443, "reason": "not one of its template'"'"'s hosts"}]}' -o /dev/null
curl -sS -H @.tmp/auth $Y/v1/sandboxes/sb5/egress | jq -c
```

```json output
{"sandbox":"sb5","container":"rex","generation":2,"lines":["rex: client attached"]}
{"sandbox":"sb5","decisions":[{"at":"2026-01-01T00:00:00Z","verdict":"denied","host":"example.com","port":443,"reason":"not one of its template's hosts"}]}
```

## Errors

Every error is `{"error": {"code": "…", "message": "…"}}`. A 409 or 412 about a sandbox or a task
also carries it, as it is now, beside the error (`"sandbox": {…}` or `"task": {…}`), so the client
needn't read it again. Each code has one status:

| Status | `code` | Means |
| --- | --- | --- |
| 400 | `invalid_request` | The request is malformed, or a value breaks a rule. The message names the field |
| 400 | `unknown_template` | No template by that name on this cluster |
| 401 | `unauthenticated` | No token, or not one Yard knows |
| 403 | `forbidden` | The token lacks the route's scope |
| 403 | `template_not_allowed` | The tenant isn't allowed that template |
| 404 | `not_found` | No such sandbox, task, template or route in this tenant |
| 405 | `method_not_allowed` | The route doesn't take that method; `Allow` lists those it does |
| 409 | `spec_mismatch` | Something by that name is there with a different spec |
| 409 | `wrong_phase` | Not in this phase (see [the table](#what-each-action-does-in-each-phase)) |
| 409 | `tasks_disabled` | The sandbox's template takes no tasks |
| 409 | `unknown_repo` | The task names a repository the sandbox hasn't been given |
| 409 | `no_branch` | The task has no repository, so no commits to bundle |
| 410 | `cursor_expired` | The cursor is older than the events kept, or from before a restart: list again |
| 412 | `revision_mismatch` | `If-Match` names a revision the sandbox has moved on from |
| 413 | `too_large` | The body, or a sandbox's files together, are too big |
| 428 | `revision_required` | The change needs `If-Match` |
| 500 | `internal` | Yard's own fault |
| 503 | `unavailable` | Yard can't answer now; try again |
| 504 | `wake_timeout` | A sandbox didn't become ready in time for a held request |

A client should treat a code it doesn't know by its status. (`yard-types` reads one as
`ErrorCode::Unknown`.)

A few of them:

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb6 -d '{"template": "basic", "size": "large"}'; echo
curl -sS -H @.tmp/auth "$Y/v1/sandboxes?limit=10"; echo
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb6 -d '{"template": "elsewhere"}'; echo
curl -sS -H @.tmp/auth -X POST $Y/v1/sandboxes/sb6 -D - -o /dev/null | grep -i '^allow'
```

```text output
{"error":{"code":"invalid_request","message":"the body isn't valid: unknown field `size`, expected one of `template`, `labels`, `annotations`, `env`, `files`, `idle`, `ttl` at line 1 column 28"}}
{"error":{"code":"invalid_request","message":"unknown query parameter limit"}}
{"error":{"code":"template_not_allowed","message":"this tenant isn't allowed template elsewhere"}}
allow: DELETE, GET, PATCH, PUT
```

## Durations

A duration is a whole number and one unit: `s`, `m`, `h` or `d`, as in `90s`, `15m`, `2h`, `7d`.
At least a second, at most 365 days. Yard writes one back in the largest unit that divides it
exactly, so `120s` reads back as `2m`. Where a limit can be lifted (`idle.after`,
`idle.waiting_after`, `idle.release_after`, `ttl`), it also takes `never`.

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb6 -d '{"template": "basic", "idle": {"after": "90min"}}'; echo
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb6 -d '{"template": "basic", "idle": {"after": "120s"}, "ttl": "never"}' \
  | jq -c '{idle, ttl}'
```

```text output
{"error":{"code":"invalid_request","message":"the body isn't valid: duration \"90min\" isn't a whole number and one of s, m, h, d (as in 90s, 15m, 2h, 7d) at line 1 column 48"}}
{"idle":{"after":"2m","waiting_after":"2h","release_after":"1d"},"ttl":"never"}
```

## Names

| What | Rule |
| --- | --- |
| A sandbox's name, a task's ID | Lowercase letters, digits and `-`; starting with a letter, ending with a letter or digit; at most 63 |
| A template's name | Lowercase letters, digits and `-`; starting and ending with a letter or digit; at most 63 |
| A repository's name | Letters, digits, `.`, `_` and `-`; not starting with `.` or `-`; no `..`; at most 64 |
| A branch (`ref`) | Letters, digits, `.`, `_`, `-` and `/`; no part empty, starting with `.` or `-`, or ending in `.lock`; no `..`; at most 255 |
| A file's key | Lowercase letters, digits, `-`, `_` and `.`; starting and ending with a letter or digit; at most 63 |
| A label or annotation key | Kubernetes' rule: an optional DNS prefix and `/`, then at most 63 letters, digits, `-`, `_` and `.`. Keys under `yard.dev/` are Yard's |
| A label's value | Empty, or at most 63 letters, digits, `-`, `_` and `.`, starting and ending with a letter or digit |
| An environment variable's name | Letters, digits and `_`, not starting with a digit; at most 128. `YARD_*` and the proxy variables are Yard's, `REX_*` the template's |
| An agent's name | Lowercase letters, digits and `-`, starting with a letter; at most 32 |

A sandbox's name is the name of its pod and Kubernetes objects, which is why it's so narrow.

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/Sb7 -d '{"template": "basic"}'; echo
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb7 -d '{"template": "basic", "labels": {"yard.dev/team": "docs"}}'; echo
```

```text output
{"error":{"code":"invalid_request","message":"sandbox name may hold only lowercase letters, digits and '-'"}}
{"error":{"code":"invalid_request","message":"labels yard.dev/team is under yard.dev/, which is Yard's own"}}
```

## Limits

| What | Limit | Past it |
| --- | --- | --- |
| A JSON body | 1 MiB | 413 |
| A sandbox's files, together | 512 KiB | 413 |
| A bundle | 256 MiB | 413 |
| A task's prompt | 64 KiB | 413 |
| Labels on a sandbox or task | 64 | 400 |
| One annotation's value; all of a sandbox's annotations | 4 KiB; 64 KiB | 413 |
| Environment variables; one value; all of them | 64; 4 KiB; 32 KiB | 400; 413; 413 |
| `wait` on `GET /v1/events` | 30 s | Taken as 30 |
| How long events are kept | At least 10 minutes | 410 |
| How long the gateway, the repos route and the bundle route hold a request for a sandbox to wake | 120 s (the operator's setting) | 504 |
| How long a finished task's record is kept | 7 days (the operator's setting) | 404 |

A body is refused on its `Content-Length` before any of it is read, or as soon as it passes the
limit when it doesn't say.

```sh fake
head -c 600000 /dev/zero > .tmp/big
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb2/files/token --data-binary @.tmp/big -w '\n%{http_code}\n'
```

```text output
{"error":{"code":"too_large","message":"the body is over 524288 bytes"}}
413
```

## The OpenAPI document

[`crates/yard-types/openapi.json`](../crates/yard-types/openapi.json) is API v0's OpenAPI 3.1
document: every route, its scope (`x-yard-scope`), its parameters, its body and each answer, and
every schema. It's generated from the types in `yard-types`, and a test fails when the two
differ. After changing the types, regenerate it and commit it with the change:

```sh
UPDATE_OPENAPI=1 cargo test -p yard-types --test openapi
```

A Rust client can use `yard-types` itself: the same types, with the same checks. See
[building a client](clients.md).
