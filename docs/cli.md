# The `yard` command line

`yard` drives a Yard through API v0, and nothing else: sandboxes, tasks, their code, and a
sandbox's Rex. It needs no Kubernetes access, only the API's address and a token.

- [Installing](#installing)
- [Connecting](#connecting)
- [A first session](#a-first-session)
- [Tasks and code](#tasks-and-code)
- [Reaching a sandbox](#reaching-a-sandbox)
- [Output and exit codes](#output-and-exit-codes)
- [Reference](#reference)

## Installing

From a release, into `~/.local/bin`, checked against the release's `SHA256SUMS` first:

```sh
curl -fsSLO https://github.com/captjt/yard/releases/latest/download/install.sh
sh install.sh
```

0.1.0 isn't released yet; its release candidates are on the
[releases page](https://github.com/captjt/yard/releases). A pre-release isn't what "latest" gives,
so to try one, take `install.sh` from that release's own page and give it `--version` with the
release's tag: the release's notes have the line, ready to paste. Without `--version`, while
there's no stable release, `install.sh` says so and names the newest pre-release.

It installs `yard`, `yard-controller`, `yard-fake` and `yard-conformance` for this machine, and
nothing outside that folder. On Linux they need glibc 2.34 or newer, which Debian 12, Ubuntu
22.04, RHEL 9 and later have. Or from a clone of this repository:

```sh
cargo install --path crates/yard-cli
```

## Connecting

`yard` needs an address and a token. It looks for each in this order:

| | Address | Token |
| --- | --- | --- |
| 1 | `--api URL` | `--token-file PATH` |
| 2 | `YARD_API` | `YARD_TOKEN_FILE`, then `YARD_TOKEN` |
| 3 | The current context | The current context |

There's no `--token`: a token never goes in an argument, where the process list and your shell's
history would keep it. A token file must be readable by you alone (mode 0600), as ssh insists of
a key.

A **context** keeps an address and a token, so you don't give them each time. `yard context add`
reads the token from a file or standard input and keeps its own copy, mode 0600, beside its
config in `~/.config/yard/` (or under `$XDG_CONFIG_HOME`):

```sh
yard context add work --api https://yard.example.com --token-file ~/yard-token
yard context ls
yard context use work
```

`yard` sends a token over plain HTTP only to this machine (`127.0.0.1`, `localhost`). To another
address it wants HTTPS, unless `--insecure-http` says otherwise.

## A first session

These run against `yard-fake` (`cargo run -p yard-fake`), with one of its made-up tokens in a file:

```sh fake
mkdir -p .tmp && (umask 077; printf 'yard-full\n' > .tmp/token)
yard context add fake --api http://127.0.0.1:7400 --token-file .tmp/token
yard templates
```

```text output
context fake: http://127.0.0.1:7400, its token in ~/.config/yard/tokens/fake (mode 0600)
NAME              ISOLATION  MAX  TASKS  AGENTS  DESCRIPTION
basic             runc       50   yes    claude  A template of the fake's.
broken            runc       50   yes    claude  A template of the fake's.
broken-no-volume  runc       50   yes    claude  A template of the fake's.
files             runc       50   yes    claude  A template of the fake's.
no-tasks          runc       50   no     claude  A template of the fake's.
small             runc       1    yes    claude  A template of the fake's.
stuck             runc       50   yes    claude  A template of the fake's.
```

Make a sandbox, and wait until it's ready:

```sh fake
yard up sb1 --template basic --label team=infra
```

```text output
sb1: made from basic
sb1: starting
sb1: ready in 0.3s
NAME  PHASE  REASON  TEMPLATE  GEN  SINCE
sb1   ready  -       basic     1    0s
```

Pause it, and bring it back:

```sh fake
yard pause sb1
yard resume sb1 --wait
yard get sb1 -o json | jq -c '{name, phase, generation}'
```

```text output
NAME  PHASE   REASON     TEMPLATE  GEN  SINCE
sb1   paused  requested  basic     1    0s
sb1: starting
sb1: ready in 0.3s
NAME  PHASE  REASON  TEMPLATE  GEN  SINCE
sb1   ready  -       basic     2    0s
{"name":"sb1","phase":"ready","generation":2}
```

## Tasks and code

`yard run` gives an agent a prompt and follows the task until it ends. With `--repo`, it first
puts the clone's checked-out branch in the sandbox, and with `--fetch` brings the task's commits
back onto `yard/<id>` in the clone:

```sh
yard run 'Fix the failing test in src/lib.rs' --repo . --template rex-claude --fetch
```

Without `--sandbox`, the task gets a sandbox of its own, named after it (`--ttl` says how long it's
kept once released). `--branch` and `--all-branches` send more of the clone's branches. With
`--detach`, `yard` makes the task and stops; `yard task ID --follow` follows it later, and exits as
`run` does. Give `--id` to make a retry safe: the same ID is the same task, until its record goes (7
days after it ends, by default). A retry makes and pushes nothing: it follows the task as it is, or,
once it has ended, shows that result and exits by it. With `--fetch`, 0 means its commits are in
your repository: when they can't come back, the exit is 1. To run the prompt again, use another ID.

On the fake, a task's agent does what its control surface says, so here it's moved by hand:

```sh fake
yard run 'Add a README.' --sandbox sb1 --id t1 --detach
sleep 1
curl -sS -X POST http://127.0.0.1:7401/control/tenants/yard/tasks/t1/agent -H 'content-type: application/json' -d '{"step": "working"}' -o /dev/null
curl -sS -X POST http://127.0.0.1:7401/control/tenants/yard/tasks/t1/agent -H 'content-type: application/json' -d '{"step": "idle"}' -o /dev/null
yard task t1 --follow
yard tasks
```

```text output
t1: made, for claude in sb1
ID  SANDBOX  PHASE     REASON  AGENT   REPO  SINCE
t1  sb1      starting  -       claude  -     0s
follow it: yard task t1 --follow
t1: done in 1.0s (0s ago)
id         t1
phase      done
sandbox    sb1 (ready)
agent      claude
prompt     Add a README.
session    task-t1
pane       agent
created    2026-12-18T07:12:57.428344Z (1s ago)
delivered  2026-12-18T07:12:57.528344Z (1s ago)
finished   2026-12-18T07:12:58.454814Z (0s ago)
ID  SANDBOX  PHASE  REASON  AGENT   REPO  SINCE
t1  sb1      done   -       claude  -     0s
```

`yard push` and `yard fetch` do the two halves of `--repo` and `--fetch` by hand: a clone's branch
into a sandbox, and a task's commits back. Your checked-out branch and working tree are left
alone; the commits arrive on `yard/<id>`. [Tasks](tasks.md) says what a task promises.

## Reaching a sandbox

| Command | Does |
| --- | --- |
| `yard attach NAME` | Serves the sandbox's Rex on this machine's loopback, adding the token, until Ctrl-C. Point `rex` at the address it prints, host and port (`rex -S 127.0.0.1:PORT ls`). Rex's app on that address hasn't been tried yet |
| `yard rex NAME ARGS…` | Runs your `rex` against the sandbox's Rex, for one command |
| `yard screen NAME [--task ID]` | An agent's screen: a task's, or the only agent's |
| `yard say NAME [--task ID] TEXT` | Types to an agent at its empty prompt. Anything else on its screen (a sign-in, a dialog deckhand doesn't close, text in its input box, work under way) is refused, with why. A dialog takes a key in the agent's own terminal ([tasks](tasks.md#a-tasks-life)) |
| `yard logs NAME [--container C]` | A container's log |
| `yard egress NAME` | What the sandbox reached through the egress proxy, and what it was refused |

`attach`, `rex`, `screen`, `say` and `logs` need the `attach` scope; `egress` needs `read`. `attach`
and `rex` go through the gateway to Rex, which wakes a paused sandbox. `screen` and `say` go to
deckhand, which answers only a `ready` sandbox (409 otherwise), and `logs` reads the pod there is,
and says so when there's none.

## Output and exit codes

Tables are for people; `-o json` prints the API's answer as it came, for scripts. `-v` shows each
request's method, address and status on standard error, never a header.

Much of what `yard` prints was shaped inside a sandbox, where an agent writes: a task's message,
deckhand's refusals, git's words about a bundle, log lines, egress hosts, an agent's screen. So
every string in an answer is cleaned once as it arrives, before `yard` adds colour of its own, on
standard output and standard error alike. Control characters show as symbols instead of acting on
your terminal (ESC as ␛, BEL as ␇, CR as ␍, the C1 range by code point, `<U+009B>`), and so do the
bidi formatting characters that reorder how a line reads (`<U+202E>`); right-to-left text itself
is left alone. Tab is kept. A newline is kept only in a task's prompt; anywhere else it shows as ␊,
so a message can't print a line that looks like `yard`'s own. Not cleaned: `-o json`, which is
the API's bytes as they came (JSON escapes C0, but DEL, C1 and bidi characters can be there raw);
`yard logs --raw`; and `yard attach` and `yard rex`, which hand your terminal to `rex`, as ssh
does.

| Code | Means |
| --- | --- |
| 0 | It did what was asked (for `run` and `task --follow`: the task is `done`) |
| 1 | An error: the API refused, or couldn't be reached |
| 2 | The command line was wrong |
| 3 | What was waited for failed: a task failed, or a sandbox failed while `up` waited |
| 4 | The task was canceled |
| 5 | Gave up waiting (`--timeout`, or the API gone too long); what was waited for carries on |
| 130 | Ctrl-C; what was waited for carries on |

## Reference

What `yard --help` prints, then each command's `-h` (`--help` says a little more).

```text yard-help
$ yard --help
Usage: yard [OPTIONS] <COMMAND>

Commands:
  templates    The templates this token's tenant may use
  up           Make a sandbox (or take the one there) and wait until it's ready
  ls           The sandboxes
  get          One sandbox, in full
  pause        Pause a sandbox: its pod goes, its volume and its place stay
  resume       Bring back a paused, released or failed sandbox
  rm           Release a sandbox, keeping its volume (--keep), or delete it with its volume
               (--delete)
  file         Replace one of a sandbox's files (a model token rotated). - reads standard input
  annotate     Change a sandbox's annotations: k=v sets one, k- removes one
  events       The events: one poll, or --follow to keep watching
  run          Give an agent a prompt in a sandbox, and follow the task to its end
  tasks        The tasks
  task         One task; --follow follows it to its end, as run does
  cancel       Cancel a task: never delivered if it hadn't been, else its agent is interrupted
  push         Put a local clone in a sandbox, as a git bundle: its checked-out branch, and others
               only when named
  fetch        Bring a task's commits back, onto the branch yard/<id> in a local clone
  logs         A sandbox's container logs
  egress       What a sandbox reached and what it was refused, newest last
  attach       Serve a sandbox's Rex on this machine's loopback, with the token added, until Ctrl-C
  rex          Run the local rex CLI against a sandbox's Rex, for one command
  screen       An agent's screen in a sandbox: a task's, or the only agent's
  say          Type at an agent's empty prompt in a sandbox. - reads standard input
  context      The Yards yard knows: their addresses, and tokens kept in files of their own
  version      yard's version
  completions  A completion script for a shell
  help         Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')

  -V, --version
          Print version

Connection and output:
      --api <URL>
          The API's address (else YARD_API, else the current context)

      --token-file <PATH>
          A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN, the context)

      --context <NAME>
          The context to use (else YARD_CONTEXT, else the current one)

      --insecure-http
          Allow plain HTTP to an address that isn't this machine. A token sent so can be taken

  -o, --output <OUTPUT>
          table for people; json for the API's answer exactly as it came

          Possible values:
          - table: Columns for people
          - json:  The API's answer, exactly as it came

          [default: table]

  -v, --verbose
          Show each request's method, address and answer on standard error (never a header)

Exit codes:
  0    done: it did what was asked (for run and task --follow: the task is done)
  1    an error: the API refused (yard: <message> (<code>)), or it couldn't be reached
  2    the command line was wrong
  3    what was waited for failed: a task failed, or a sandbox failed while up waited
  4    the task was canceled
  5    gave up waiting (--timeout, or the API gone too long); what was waited for carries on
  130  Ctrl-C; what was waited for carries on

Connecting: --api URL, else YARD_API, else the current context. The token: --token-file PATH,
else YARD_TOKEN_FILE, else YARD_TOKEN, else the current context. There's no --token: a token
never goes in an argument.
```

### `yard templates`

```text yard-help
$ yard templates -h
The templates this token's tenant may use

Usage: yard templates [OPTIONS]

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard templates
```

### `yard up`

```text yard-help
$ yard up -h
Make a sandbox (or take the one there) and wait until it's ready

Usage: yard up [OPTIONS] <NAME>

Arguments:
  <NAME>

Options:
      --template <TEMPLATE>  The template (default: the tenant's only one, if it has one)
      --idle <D>             Pause it after this long idle (15m, 2h, or never)
      --ttl <D>              Keep it this long once released or failed (default 7d)
      --label <K=V>          A label (k=v), fixed once it's made. Give it again for more
      --env <K=V>            An environment variable (K=V), not for secrets: those are files. Not
                             YARD_* or the proxy settings, which are Yard's, nor REX_*, which are
                             the template's
      --file <KEY=PATH>      A file for one of the template's slots, from a local file
      --no-wait              Don't wait until it's ready
      --timeout <D>          Give up waiting after this long (90s, 15m, 2h)
  -h, --help                 Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard up sb1 --template rex-claude --idle 30m --label team=infra
```

### `yard ls`

```text yard-help
$ yard ls -h
The sandboxes

Usage: yard ls [OPTIONS]

Options:
      --label <K=V>  Only those with this label (k=v). Give it again, and all must match
  -h, --help         Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard ls --label team=infra
```

### `yard get`

```text yard-help
$ yard get -h
One sandbox, in full

Usage: yard get [OPTIONS] <NAME>

Arguments:
  <NAME>  The sandbox

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard get sb1 -o json
```

### `yard pause`

```text yard-help
$ yard pause -h
Pause a sandbox: its pod goes, its volume and its place stay

Usage: yard pause [OPTIONS] <NAME>

Arguments:
  <NAME>  The sandbox

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard pause sb1
```

### `yard resume`

```text yard-help
$ yard resume -h
Bring back a paused, released or failed sandbox

Usage: yard resume [OPTIONS] <NAME>

Arguments:
  <NAME>  The sandbox

Options:
      --wait         Wait until it's ready
      --timeout <D>  With --wait: give up after this long (90s, 15m, 2h)
  -h, --help         Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard resume sb1 --wait --timeout 5m
```

### `yard rm`

```text yard-help
$ yard rm -h
Release a sandbox, keeping its volume (--keep), or delete it with its volume (--delete)

Usage: yard rm [OPTIONS] <--keep|--delete> <NAME>

Arguments:
  <NAME>  The sandbox

Options:
      --keep    Release it: no pod, its volume kept, its place given up. A resume brings it back
      --delete  Delete it, volume and all
  -h, --help    Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard rm sb1 --keep
```

### `yard file`

```text yard-help
$ yard file -h
Replace one of a sandbox's files (a model token rotated). - reads standard input

Usage: yard file [OPTIONS] <NAME> <KEY> <PATH>

Arguments:
  <NAME>  The sandbox
  <KEY>   One of its template's file slots
  <PATH>  A local file, or - for standard input

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard file sb1 token ~/.secrets/model-token
```

### `yard annotate`

```text yard-help
$ yard annotate -h
Change a sandbox's annotations: k=v sets one, k- removes one

Usage: yard annotate [OPTIONS] <NAME> <K=V|K->...

Arguments:
  <NAME>       The sandbox
  <K=V|K->...  k=v sets an annotation; k- removes one

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard annotate sb1 owner=infra note-
```

### `yard events`

```text yard-help
$ yard events -h
The events: one poll, or --follow to keep watching

Usage: yard events [OPTIONS]

Options:
      --follow           Keep watching, until Ctrl-C
      --cursor <CURSOR>  Start after this cursor (from a list, or the last poll). Default: from now
      --label <K=V>      Only events about sandboxes or tasks with this label (k=v). Give it again
                         for more
      --wait <WAIT>      How long one poll waits for an event, in seconds (at most 30) [default: 25]
  -h, --help             Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard events --follow --label team=infra
```

### `yard run`

```text yard-help
$ yard run -h
Give an agent a prompt in a sandbox, and follow the task to its end

Usage: yard run [OPTIONS] [PROMPT]

Arguments:
  [PROMPT]  The prompt. - (or nothing) reads it from standard input

Options:
      --sandbox <SANDBOX>    The sandbox (made if there's none). Default: one of the task's own,
                             named after it
      --template <TEMPLATE>  The template for a sandbox it makes (default: the tenant's only one
                             that takes tasks)
      --ttl <D>              For a sandbox this run makes: how long it's kept once it's released or
                             failed (7d by default, or never). One that was there already is left as
                             it is
      --repo <PATH>          A local clone to work on: its checked-out branch goes in as a bundle
                             (with --ref's, and any --branch), and the agent works on yard/<id>
      --as <REPO>            The repository's name in the sandbox (default: the clone's directory
                             name)
      --ref <REF>            The branch to start from (default: the one checked out). It goes in
                             with the rest
      --branch <B>           Send this branch too. Give it again for more
      --all-branches         Send every local branch
      --agent <AGENT>        The agent (default: the template's first)
      --id <ID>              The task's ID: give one to make a retry safe. Default: a new one
      --label <K=V>          A label for the task (k=v). Give it again for more
      --detach               Make the task and stop: don't follow it
      --fetch                Once it's done, bring its commits back onto yard/<id> in the --repo
                             clone
      --timeout <D>          Give up waiting after this long (90s, 15m, 2h). The task carries on
  -h, --help                 Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard run 'Fix the failing test in src/lib.rs' --repo . --template rex-claude --fetch

Exit codes: 0 done, 3 failed, 4 canceled, 5 gave up waiting, 130 Ctrl-C (the task carries on).
```

### `yard tasks`

```text yard-help
$ yard tasks -h
The tasks

Usage: yard tasks [OPTIONS]

Options:
      --sandbox <SANDBOX>  Only this sandbox's
      --label <K=V>        Only those with this label (k=v). Give it again, and all must match
  -h, --help               Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard tasks --sandbox sb1
```

### `yard task`

```text yard-help
$ yard task -h
One task; --follow follows it to its end, as run does

Usage: yard task [OPTIONS] <ID>

Arguments:
  <ID>  The task's ID

Options:
      --follow       Follow it to its end. Exits as run does
      --timeout <D>  With --follow: give up after this long (90s, 15m, 2h)
  -h, --help         Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard task fix-tests --follow
```

### `yard cancel`

```text yard-help
$ yard cancel -h
Cancel a task: never delivered if it hadn't been, else its agent is interrupted

Usage: yard cancel [OPTIONS] <ID>

Arguments:
  <ID>  The task's ID

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard cancel fix-tests
```

### `yard push`

```text yard-help
$ yard push -h
Put a local clone in a sandbox, as a git bundle: its checked-out branch, and others only when named

Usage: yard push [OPTIONS] <NAME> [PATH]

Arguments:
  <NAME>  The sandbox
  [PATH]  The clone (default: here)

Options:
      --as <REPO>     Its name in the sandbox (~/work/<repo>); default: the clone's directory name
      --branch <B>    Send this branch too. Give it again for more
      --all-branches  Send every local branch
  -h, --help          Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard push sb1 . --as app --branch fix-parser
```

### `yard fetch`

```text yard-help
$ yard fetch -h
Bring a task's commits back, onto the branch yard/<id> in a local clone

Usage: yard fetch [OPTIONS] <ID> [PATH]

Arguments:
  <ID>    The task's ID
  [PATH]  The clone (default: here). Its checked-out branch and working tree are left alone

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard fetch fix-tests .
```

### `yard logs`

```text yard-help
$ yard logs -h
A sandbox's container logs

Usage: yard logs [OPTIONS] <NAME>

Arguments:
  <NAME>  The sandbox

Options:
      --container <CONTAINER>  rex, Rex's server; or deckhand, which delivers tasks and reads
                               screens [default: rex] [possible values: rex, deckhand]
      --tail <N>               The last N lines (at most 5000)
      --raw                    Each line as its container wrote it, escape sequences and all.
                               Without it, control and bidi characters show as symbols (ESC as ␛),
                               since a sandbox's program writes these lines
  -h, --help                   Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard logs sb1 --container deckhand --tail 100
```

### `yard egress`

```text yard-help
$ yard egress -h
What a sandbox reached and what it was refused, newest last

Usage: yard egress [OPTIONS] <NAME>

Arguments:
  <NAME>  The sandbox

Options:
      --tail <N>  The last N decisions (at most 5000)
  -h, --help      Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard egress sb1 --tail 20
```

### `yard attach`

```text yard-help
$ yard attach -h
Serve a sandbox's Rex on this machine's loopback, with the token added, until Ctrl-C

Usage: yard attach [OPTIONS] <NAME>

Arguments:
  <NAME>  The sandbox

Options:
      --port <PORT>  The port to listen on (default: one the system picks)
  -h, --help         Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard attach sb1
  rex -S 127.0.0.1:PORT ls      # in another terminal, with the address it prints
```

### `yard rex`

```text yard-help
$ yard rex -h
Run the local rex CLI against a sandbox's Rex, for one command

Usage: yard rex [OPTIONS] <NAME> [ARGS]...

Arguments:
  <NAME>     The sandbox
  [ARGS]...  The rex command and its arguments

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard rex sb1 ls
```

### `yard screen`

```text yard-help
$ yard screen -h
An agent's screen in a sandbox: a task's, or the only agent's

Usage: yard screen [OPTIONS] <NAME>

Arguments:
  <NAME>  The sandbox

Options:
      --task <TASK>    The task whose agent to show
      --lines <LINES>  How many of the screen's last lines [default: 30]
  -h, --help           Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard screen sb1 --task fix-tests --lines 40
```

### `yard say`

```text yard-help
$ yard say -h
Type at an agent's empty prompt in a sandbox. - reads standard input

Usage: yard say [OPTIONS] <NAME> <TEXT>

Arguments:
  <NAME>  The sandbox
  <TEXT>  What to type, or - for standard input

Options:
      --task <TASK>  The task whose agent to type to
  -h, --help         Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard say sb1 --task fix-tests 'Yes, go ahead'
```

### `yard context`

```text yard-help
$ yard context -h
The Yards yard knows: their addresses, and tokens kept in files of their own

Usage: yard context [OPTIONS] <COMMAND>

Commands:
  add   Add a Yard (or replace one), reading its token from standard input or --token-file
  use   Make a context the current one
  ls    The contexts, and which is current
  rm    Forget a context, and delete its token file
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard context add kind --api http://127.0.0.1:7300 < .tmp/kind/tokens/full
```

```text yard-help
$ yard context add -h
Add a Yard (or replace one), reading its token from standard input or --token-file

Usage: yard context add [OPTIONS] --api <URL> <NAME>

Arguments:
  <NAME>  A name for it: kind, prod, …

Options:
      --api <URL>          The API's address (https://, or http:// on this machine)
      --token-file <PATH>  Read the token from this file instead of standard input. It's copied
      --no-use             Don't make it the current context
  -h, --help               Print help (see more with '--help')

Connection and output:
      --context <NAME>   The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http    Allow plain HTTP to an address that isn't this machine. A token sent so can
                         be taken
  -o, --output <OUTPUT>  table for people; json for the API's answer exactly as it came [default:
                         table] [possible values: table, json]
  -v, --verbose          Show each request's method, address and answer on standard error (never a
                         header)

Example:
  yard context add kind --api http://127.0.0.1:7300 < .tmp/kind/tokens/full
```

### `yard version`, `yard completions`

```text yard-help
$ yard completions -h
A completion script for a shell

Usage: yard completions [OPTIONS] <SHELL>

Arguments:
  <SHELL>  The shell [possible values: bash, elvish, fish, powershell, zsh]

Options:
  -h, --help  Print help (see more with '--help')

Connection and output:
      --api <URL>          The API's address (else YARD_API, else the current context)
      --token-file <PATH>  A file holding the token, mode 0600 (else YARD_TOKEN_FILE, YARD_TOKEN,
                           the context)
      --context <NAME>     The context to use (else YARD_CONTEXT, else the current one)
      --insecure-http      Allow plain HTTP to an address that isn't this machine. A token sent so
                           can be taken
  -o, --output <OUTPUT>    table for people; json for the API's answer exactly as it came [default:
                           table] [possible values: table, json]
  -v, --verbose            Show each request's method, address and answer on standard error (never a
                           header)

Example:
  yard completions zsh > ~/.zfunc/_yard
```
