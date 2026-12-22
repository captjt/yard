# Tasks

A **task** is one prompt for one agent in one sandbox. A client names the sandbox, one of its
template's agents, the prompt, and optionally a repository to work in; Yard makes or wakes the
sandbox, has [deckhand](concepts.md#deckhand) type the prompt once, follows the agent until it's
done, and gives its commits back as a git bundle. This page is a task's life and the promises Yard
keeps about it. The words are defined in [concepts](concepts.md); the requests are in
[the API guide](api.md).

- [A task's life](#a-tasks-life)
- [The promises](#the-promises)
- [Pauses and lost pods](#pauses-and-lost-pods)
- [Cancel](#cancel)
- [Code in, commits out](#code-in-commits-out)
- [How long a task is kept](#how-long-a-task-is-kept)
- [Timings on a real Yard](#timings-on-a-real-yard)
- [Not in v0](#not-in-v0)

The examples run against `yard-fake`, as in [the API guide](api.md#trying-it). The fake has no
agent: its control surface, on port 7401, moves a task's agent from step to step, as a real agent
would on its own. On a real Yard the agent is a program such as Claude Code, and deckhand reads
its state from Rex.

```sh fake
Y=http://127.0.0.1:7400 C=http://127.0.0.1:7401
mkdir -p .tmp
echo yard-full > .tmp/token
(umask 077; sed 's/^/Authorization: Bearer /' .tmp/token > .tmp/auth)
agent() { curl -sS -X POST "$C/control/tenants/yard/tasks/$1/agent" -H 'content-type: application/json' -d "{\"step\": \"$2\"}" -o /dev/null; }
```

## A task's life

`PUT /v1/tasks/{id}` takes:

| Field | |
| --- | --- |
| `sandbox` | The sandbox's name |
| `create` | Optional: what `PUT /v1/sandboxes` takes, used only when there's no sandbox by that name (or only a deleted one), and never compared |
| `agent` | One of the template's agents (its `capabilities.agents`) |
| `prompt` | What to type, at most 64 KiB |
| `repo` | Optional: a repository already put in the sandbox; the task works on a branch of its own |
| `ref` | Optional, with `repo`: the branch to start from. Left out, the repository's default branch, or its only branch if it has no default; with neither, the task fails `unknown_ref` |
| `labels` | Optional, for finding it |

It's create-or-get, as a sandbox's `PUT` is: 201 when it made the task, 200 when one is there with
the same spec, 409 `spec_mismatch` when one is there with another. A finished task stays as it is:
a client that wants another go uses a new ID.

Yard then makes the sandbox from `create` if there's none, resumes it if it's `paused`, `released`
or `failed`, waits while it's `queued` and while it starts, and has deckhand type the prompt once
the sandbox is `ready`. Each task gets a Rex session of its own, with its agent started in it, so
tasks in one sandbox run side by side. The session has a second window, `files`, with Rex's file
browser on the task's folder (its worktree, or `~/work`): a person who attaches can look over what
the agent is changing, open a file beside the list, or drag one in or out. The agent's window
stays the active one, and a browser that won't open doesn't hold up the task.

How many at once is Rex's session limit: 8 in Yard's image, or what the template sets in
`REX_MAX_SESSIONS` on its `rex` container (clients can't set `REX_*`). People's sessions count
against it too. A finished task's session stays, with its agent, for a person to look at: until
it's been quiet for an hour, or sooner when a new task needs its room (the one quiet longest goes
first). So a finished task's `session` and `pane` may name ones that are gone. A task that finds
no room, every session being an unfinished task's or a person's, fails at once (`sandbox_full`).

```text
 queued ─▶ starting ─▶ delivered ─▶ working ⇄ waiting
                                       │
                                       └─▶ done
 (any phase before done) ─▶ failed, or canceled
```

| Phase | Means |
| --- | --- |
| `queued` | Its sandbox is waiting for admission; `position` says where |
| `starting` | Not delivered yet: its sandbox is starting or resuming, or deckhand hasn't typed the prompt |
| `delivered` | deckhand typed the prompt |
| `working` | The agent is at work |
| `waiting` | The agent is waiting on a person (a permission prompt, a question) |
| `done` | The agent was seen working, then back at an empty prompt, in one pod |
| `failed` | It ended without finishing: `reason` says why |
| `canceled` | A client canceled it (`reason: requested`), or it was canceled outside the API (`external`) |

| `reason` for `failed` | Means |
| --- | --- |
| `interrupted` | Its sandbox's pod went while the agent was on it, or a delivery was cut off part way |
| `sandbox_failed` | Its sandbox couldn't start |
| `sandbox_deleted` | Its sandbox was deleted under it |
| `unknown_ref` | Its `ref` isn't a branch of its repository; or it has none, and the repository has no default branch and not exactly one branch |
| `agent_failed` | The agent stopped with an error |
| `sandbox_full` | Its sandbox had no Rex session free: each was an unfinished task's or a person's. Its `message` says how many there are |
| `undeliverable` | Its sandbox's Rex refused it a session, for a reason asking again won't change |

While a delivery is being retried (deckhand or Rex didn't answer), the task stays `starting`, and
its `message` says why.

**Answering an agent.** deckhand never types into a dialog, and neither does `yard say`. A task
`waiting` on a person, or held `starting` at a dialog, is answered in the agent's own terminal:
send the key its screen asks for (`yard screen SANDBOX --task ID` shows it) to the task's Rex
session, which deckhand labels `task ID`:

```sh
yard rex sb1 send-key -s 'task t1' escape
```

or the same with `rex -S` on [`yard attach`](cli.md#reaching-a-sandbox)'s address. A held task is
delivered once its agent is back at an empty prompt. A sign-in hasn't been answered this way yet:
it takes several screens, ending with a code pasted from a browser.

A task also shows its sandbox's `uid` (`sandbox_uid`; a name can be made again after a delete),
its sandbox's phase now (`sandbox_phase`), the Rex session and pane its agent runs in, and its
branch.

On the fake:

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/tasks/t1 \
  -d '{"sandbox": "sb1", "create": {"template": "basic"}, "agent": "claude", "prompt": "Write a haiku about queues."}' \
  -o .tmp/t1.json -w '%{http_code}\n'
jq -c '{id, phase, sandbox, sandbox_phase}' .tmp/t1.json
sleep 1
curl -sS -H @.tmp/auth $Y/v1/tasks/t1 | jq -c '{id, phase, sandbox_phase, session, pane}'
```

```text output
201
{"id":"t1","phase":"starting","sandbox":"sb1","sandbox_phase":"starting"}
{"id":"t1","phase":"delivered","sandbox_phase":"ready","session":"task-t1","pane":"agent"}
```

The agent takes the prompt, works, and comes back to an empty prompt:

```sh fake
agent t1 working
curl -sS -H @.tmp/auth $Y/v1/tasks/t1 | jq -c '{phase}'
agent t1 idle
curl -sS -H @.tmp/auth $Y/v1/tasks/t1 | jq -c '{phase, finished_at}'
```

```text output
{"phase":"working"}
{"phase":"done","finished_at":"2026-12-18T04:26:59.948514Z"}
```

Every change of a task's phase is an event, in the same stream as its sandbox's (`GET
/v1/events`), with `"object": "task"` and the phase it moved to as `type`:

```sh fake
cursor=$(curl -sS -H @.tmp/auth $Y/v1/tasks | jq -r .cursor)
curl -sS -H @.tmp/auth -X PUT $Y/v1/tasks/t2 -d '{"sandbox": "sb1", "agent": "claude", "prompt": "Another."}' -o /dev/null
sleep 1
agent t2 working
curl -sS -H @.tmp/auth "$Y/v1/events?cursor=$cursor" | jq -c '.events[] | {object, type, task, sandbox}'
```

```text output
{"object":"task","type":"starting","task":"t2","sandbox":"sb1"}
{"object":"task","type":"delivered","task":"t2","sandbox":"sb1"}
{"object":"task","type":"working","task":"t2","sandbox":"sb1"}
```

`GET /v1/tasks` lists the tenant's tasks, with `?label=k=v` and `?sandbox=NAME` to narrow it,
and a cursor to watch from.

## The promises

**A prompt is typed at most once.** deckhand writes a journal for the task on the sandbox's volume
before it types anything (`typing`), and again once the agent has taken the prompt (`delivered`).
Whatever restarts (deckhand, the pod, the controller), a delivery that finds the journal at
`typing` was cut off part way, and the task fails `interrupted`. It's never typed again. If the
cut came after the keys were sent, the agent may have taken that one prompt and be at work on a
task Yard calls failed; a client that retries under a new ID gives it a second prompt. Cut off
before the typing began, the task is simply delivered in the next pod.

**deckhand never types into a dialog.** It reads the agent's screen and program status first, and
types only when the agent is at an empty prompt. An agent that isn't taking input (a sign-in
screen, a one-time notice after a resume) holds the delivery back; the task stays `starting`, and
its `message` says what's in the way and where to see it (`yard screen SANDBOX --task ID`), never
what's on the screen.

**A task is never called done wrongly.** `done` means the agent was seen working and then back at an
empty prompt, in one start of Rex, in one pod (one [generation](concepts.md#generation-and-revision)
of its sandbox). An agent that reports `done` through Rex's program status after the prompt was
typed says the same. A task is never `done` because its agent sits at an empty prompt after a
restart: after a resume, a cut-off agent sits at an empty prompt too.

**An agent that dies mid-turn fails its task `interrupted`.** In its first pod, the agent is its
terminal's program, so the terminal goes with it, and the task fails within seconds under either
runtime. An agent brought back after a pause runs under a shell. Under `runc`, Rex sees at once
that the shell is in front. Under gVisor it can't tell what runs in front, so deckhand watches the
screen instead: an agent that looks busy, but whose screen and status don't move for 10 minutes,
is taken for gone (a live agent's spinner moves), and the `message` says so.

**One death isn't seen, under gVisor:** an agent brought back after a pause that dies while its
task is `waiting` leaves the task `waiting`. The agent's last status said it was waiting for an
answer, nothing deckhand can read there tells that from a live agent, and the 10 minutes apply
only to an agent that looks busy. Meanwhile its sandbox gets `idle.waiting_after`. `yard screen
SANDBOX --task ID` shows a shell where the agent was, and `yard cancel ID` ends it: the task is
`canceled`, and the sandbox pauses on `idle.after` like one with nothing running. Under `runc`, the
same death fails the task within seconds.

**A finished task stays finished.** `done`, `failed` and `canceled` are final: nothing moves a task
after.

**Each task's sandbox is its own claim.** deckhand runs in the sandbox, beside whatever the agent
runs. The controller asks it about one task at a time, by the task's uid, in the pod it asked, and
takes its answer only about that task. Nothing a sandbox says can move another task, sandbox or
tenant. See [security](security.md#deckhand).

**A task keeps its sandbox awake** until it's delivered, and while it's `delivered` or
`working`: idle never pauses under it. A pause someone asks for still stands. While it's
`waiting`, the sandbox's `idle.waiting_after` applies in place of `idle.after`.

## Pauses and lost pods

Anything that takes the pod away (a pause someone asked for, a node lost, the pod running out of
memory) does this to the sandbox's tasks:

| The task was | Then |
| --- | --- |
| `queued` or `starting` | It waits, and is delivered once the sandbox is `ready` again. If someone paused the sandbox, the pause stands until someone resumes it |
| `delivered` or `working` | `failed`, reason `interrupted`. Its agent was cut off mid-turn |
| `waiting` | Still `waiting`, showing `sandbox_phase`. At the next `ready`, it's still `waiting` only if its agent came back to its question |

A sandbox that had a task `waiting` isn't `ready` after a resume until each such task is settled:
an agent back at its question (reporting `blocked` again) keeps its task `waiting`; anything else
fails it `interrupted`; an agent that says nothing for 30 s fails it the same way. So a task still
`waiting` at `ready` really has its question up.

On the fake, a task that was working when its sandbox paused:

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/tasks/t3 -d '{"sandbox": "sb1", "agent": "claude", "prompt": "Count to a million."}' -o /dev/null
sleep 1
agent t3 working
curl -sS -H @.tmp/auth -X POST $Y/v1/sandboxes/sb1/pause -o /dev/null
curl -sS -H @.tmp/auth $Y/v1/tasks/t3 | jq -c '{phase, reason}'
```

```text output
{"phase":"failed","reason":"interrupted"}
```

And one that was waiting on a person. The fake's control surface says whether the agent comes
back to its question after a restart (`survives-restart`); here it does:

```sh fake
curl -sS -H @.tmp/auth -X POST $Y/v1/sandboxes/sb1/resume -o /dev/null
curl -sS -H @.tmp/auth -X PUT $Y/v1/tasks/t4 -d '{"sandbox": "sb1", "agent": "claude", "prompt": "Delete the logs?"}' -o /dev/null
sleep 1
agent t4 waiting
curl -sS -X POST $C/control/tenants/yard/tasks/t4/survives-restart -H 'content-type: application/json' -d '{"survives": true}' -o /dev/null
curl -sS -H @.tmp/auth -X POST $Y/v1/sandboxes/sb1/pause -o /dev/null
curl -sS -H @.tmp/auth $Y/v1/tasks/t4 | jq -c '{phase, sandbox_phase}'
curl -sS -H @.tmp/auth -X POST $Y/v1/sandboxes/sb1/resume -o /dev/null
sleep 1
curl -sS -H @.tmp/auth $Y/v1/tasks/t4 | jq -c '{phase, sandbox_phase}'
```

```text output
{"phase":"waiting","sandbox_phase":"paused"}
{"phase":"waiting","sandbox_phase":"ready"}
```

Whether a real agent comes back to its question depends on the agent: Rex restarts it with its
resume command, and Claude Code resumes its conversation, but what was on its screen may not come
back. Yard doesn't guess: it asks the agent at the next start, as above. A real Claude Code waiting
across a pause hasn't been run end to end yet (see [the project's
state](../README.md#state-of-the-project)).

A **deleted** sandbox fails its unfinished tasks `sandbox_deleted`. A sandbox that **fails** to
start fails its undelivered tasks `sandbox_failed`.

## Cancel

`DELETE /v1/tasks/{id}` cancels a task, and answers it:

- **Not delivered yet**: it's `canceled`, and never delivered.
- **Delivered**: it's `canceled`, and deckhand interrupts the agent with Escape, as a person would.
- **Its agent can't be reached** (its sandbox is paused, or deckhand doesn't answer): it's
  `canceled` at once, with a message saying so, and the agent is interrupted when its sandbox is
  next `ready`.
- **Finished**: nothing changes. The answer is the task as it is.

```sh fake
curl -sS -H @.tmp/auth -X DELETE $Y/v1/tasks/t4 | jq -c '{phase, reason}'
curl -sS -H @.tmp/auth -X DELETE $Y/v1/tasks/t1 | jq -c '{phase}'
```

```text output
{"phase":"canceled","reason":"requested"}
{"phase":"done"}
```

## Code in, commits out

A sandbox holds no git credentials. Code goes in and commits come out as
[git bundles](https://git-scm.com/docs/git-bundle), through the API, with a `manage` token:

1. `PUT /v1/sandboxes/{name}/repos/{repo}` with a bundle as the body. The first one clones it at
   `~/work/<repo>` in the sandbox; a later one fetches into that clone's `origin`. It answers the
   refs the bundle carried.
2. `PUT /v1/tasks/{id}` with `repo` (and `ref`, a branch, if not the default). The task works in a
   worktree of its own, `~/work/.tasks/<id>`, on a branch of its own, `yard/<id>`, made from
   `origin`'s `ref`.
3. `GET /v1/tasks/{id}/bundle`: that branch's commits that weren't in what came in, as a bundle
   of `refs/heads/yard/<id>`, or 204 when there are none.

So a client with a local clone runs a task in three idempotent calls (the sandbox, the
repository, the task) and fetches the result with git.

```sh fake
git init -q -b main .tmp/demo
git -C .tmp/demo commit -q --allow-empty -m "The first commit"
git -C .tmp/demo bundle create -q ../demo.bundle main
curl -sS -H @.tmp/auth -X PUT $Y/v1/sandboxes/sb1/repos/demo --data-binary @.tmp/demo.bundle | jq .
```

```json output
{
  "sandbox": "sb1",
  "repo": "demo",
  "created": true,
  "bundle_bytes": 239,
  "heads": [
    {
      "name": "refs/heads/main",
      "commit": "58a6bc1e8a9d514043f2ea792cca50e82bf8c90f"
    }
  ]
}
```

```sh fake
curl -sS -H @.tmp/auth -X PUT $Y/v1/tasks/t5 \
  -d '{"sandbox": "sb1", "agent": "claude", "prompt": "Add a README.", "repo": "demo", "ref": "main"}' \
  | jq -c '{phase, repo, ref, branch}'
sleep 1
curl -sS -H @.tmp/auth $Y/v1/tasks/t5/bundle -o .tmp/t5.bundle -w '%{http_code}\n'
```

```text output
{"phase":"starting","repo":"demo","ref":"main","branch":"yard/t5"}
204
```

The fake has no agent to commit, so its bundle route answers 204 here. On a real Yard, once the
agent has committed on `yard/t5`, the same request answers 200 with a bundle, and the commits go
into the local clone on a branch of the same name, leaving its checkout alone:

```sh
curl -sS -H @.tmp/auth $Y/v1/tasks/t5/bundle -o .tmp/t5.bundle -w '%{http_code}\n'
git -C .tmp/demo fetch -q ../t5.bundle yard/t5:yard/t5
git -C .tmp/demo log --oneline yard/t5
```

[The quickstart](quickstart.md) does this on a local cluster.

The rules:

- **Names.** A repository's name is letters, digits, `.`, `_` and `-`, not starting with `.` or
  `-`, with no `..`. A branch is the same with `/` too, and no part may start with `.` or `-` or
  end in `.lock`. git gets them as arguments, after `--`, never through a shell.
- **An unknown `ref`** fails the task at delivery (`unknown_ref`), not at the `PUT`: the sandbox
  may be paused, and its repository can't be read until it's up. So does a task with no `ref` on
  a repository that has no default branch (a bundle made without `HEAD`) and more than one
  branch: its `message` says "demo has no default branch: name one as its ref".
- **An unknown `repo`** is refused at the `PUT` (409 `unknown_repo`): Yard knows what went in.
- **The bundle route** answers 409 `no_branch` for a task with no repository, and 409
  `wrong_phase` for one not delivered yet, or whose sandbox is queued, released, failed or
  deleted. It wakes a paused sandbox, and waits for a starting one.
- **Size.** Bundles are capped at 256 MiB each way, and one over it is refused with 413
  `too_large`. Going in, a `Content-Length` over the cap is refused before the body is read; a
  bundle sent without one is cut off at the cap. Coming out, it's refused before its first byte.
- **Activity.** Putting a repository in is activity: it keeps a sandbox up. Reading a bundle isn't.
  An idle pause waits for a bundle on its way in or out, for 15 minutes at most; a pause someone
  asks for doesn't.
- **An ID used again** (once the earlier task's record is gone) gets a fresh `yard/<id>` and
  worktree: the earlier commits on them are gone. Take a task's commits while its record is kept.

## How long a task is kept

A finished task's record is kept **7 days** after it finished (the operator's
`YARD_TASK_RETENTION`; 10 minutes on the local kind cluster), then removed; its ID is free again,
and its bundle route answers 404. A task that hasn't finished is kept as long as it takes. The
branch stays in the sandbox until a new task with the same ID replaces it, or the sandbox is
deleted.

A client can't remove a task's record: `DELETE` cancels a task, and leaves a finished one as it
is. An operator can, with `kubectl -n <tenant> delete yardtask <id>`. A finished task's record
goes at once, and its ID is free. An unfinished task is canceled (`external`), and its record
goes once deckhand has interrupted its agent: within seconds if its sandbox is ready, when the
sandbox is next ready if it's paused, and at once if the sandbox is gone.

## Timings on a real Yard

The fake moves at once. A real Yard on a local cluster, with the test agent:

| What | How long |
| --- | --- |
| A delivery, while the agent isn't taking input yet | deckhand waits up to 90 s, then says why in the task's `message`, and Yard asks again |
| `ready` after a resume, while a waiting task is settled | Up to 30 s more |
| A cancel that interrupts an agent | Up to 20 s for the request; an interrupt left pending is tried again for up to 45 s at the next `ready` |
| The controller's rounds on a task | At least 1 s apart |

## Not in v0

- Priorities or fair turns between tasks: each is delivered as soon as its sandbox is ready.
- Dependencies between tasks.
- Usage and cost per task or label.
- A task's own time limit: a task runs until its agent is done, it fails, or someone cancels it.
