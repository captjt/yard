# Security

What a sandbox can and can't reach, what each token allows, and why; then, as plainly, what
isn't protected and what hasn't been tested. Read the last two sections before you trust Yard
with anything.

To report a problem in Yard's security, see [`SECURITY.md`](../SECURITY.md).

- [Who's trusted](#whos-trusted)
- [What a sandbox can reach](#what-a-sandbox-can-reach)
- [Egress](#egress)
- [Tenants](#tenants)
- [Tokens and scopes](#tokens-and-scopes)
- [The gateway](#the-gateway)
- [deckhand](#deckhand)
- [Repositories and bundles](#repositories-and-bundles)
- [What `yard` prints](#what-yard-prints)
- [What Yard keeps, and where](#what-yard-keeps-and-where)
- [What isn't protected](#what-isnt-protected)
- [What hasn't been tested](#what-hasnt-been-tested)

## Who's trusted

| Who | Trusted with |
| --- | --- |
| The operator | The cluster. They install Yard, write templates (which choose images and where sandboxes may reach), allow templates to tenants, and mint tokens |
| A token's holder | Its tenant, within its [scopes](concepts.md#token-and-scopes) |
| A sandbox: its agent, and anything the agent runs | Nothing. Yard assumes the agent may be confused or hostile: it may run any program, read and write anything on its volume, and answer for deckhand |

The rest of this page is how Yard keeps the third row from reaching the first two.

## What a sandbox can reach

Each sandbox is a pod in its tenant's namespace, built by the controller from its template. The
template chooses the images; the controller sets everything below, and a template can't change it:

- **No Kubernetes credentials.** The service account token isn't mounted
  (`automountServiceAccountToken: false`), and Service links aren't injected into the
  environment.
- **No root.** Every container runs as uid and gid 1000, with `runAsNonRoot`, every capability
  dropped, no privilege escalation, and the `RuntimeDefault` seccomp profile.
- **gVisor**, when the template's `isolation` is `gvisor` (Yard's `rex-claude` is): the pod's
  programs talk to gVisor's kernel, not the node's. With `runc`, they share the node's kernel.
- **Its own volume**, at `/home/agent`, and nothing else of the node's.
- **Its files**, from a Secret mounted read only (mode 0440) at `/run/yard/files/`, in the
  containers each file's slot names and no other.
- **The network**, as two network policies in each tenant's namespace say:
  - *in*: only the controller (the gateway, and its calls to deckhand), on Rex's and deckhand's
    ports;
  - *out*: DNS (the cluster's `kube-dns`), the egress proxy, and the pods its template's
    `egress.services` name. Nothing else: not another sandbox, not Yard, not the Kubernetes API,
    not the node, not the internet.

A client's labels and annotations never reach a pod or any other Kubernetes object, so no
client can label its way into a network policy. A client can't set `YARD_*` or the proxy
variables in a sandbox's environment, nor `REX_*`, which say how Rex runs there.

## Egress

A sandbox's only way out is `yard-egress`, an HTTPS proxy that sandboxes find through
`HTTPS_PROXY`. It allows a `CONNECT` to a host only if the caller's template lists it:

- `api.anthropic.com` is that host, on port 443; `.github.com` is `github.com` and every name
  under it; `registry.example.com:8443` is another port.
- Plain HTTP is refused: only `CONNECT`.
- An IP address is refused unless it's listed.
- A name that resolves only to addresses inside the cluster or the node's networks (private
  ranges, loopback, link-local and so cloud metadata, `100.64.0.0/10`, their IPv6 kin) is refused,
  even when it's listed: an allowed name can't become a way in. A name with some public addresses
  is connected to those alone.
- The proxy knows its caller by the pod's address, from a watch on every tenant's sandbox pods. An
  address leaves its map the moment its pod is gone or terminating, since Kubernetes can give it
  to another pod; an address no pod has, or that two pods claim, is refused.
- Every decision is a JSON line in the proxy's log, naming the sandbox: each tunnel with its host,
  port and bytes, each refusal with its reason.

A template's egress is read when a pod starts. A change reaches a running sandbox at its next
start.

## Tenants

A tenant is a namespace. A token belongs to one tenant, and every list, read and event it gets is
that tenant's. Another tenant's sandbox or task answers 404, as one that doesn't exist does,
through the API and the gateway. Each tenant's network policies keep its sandboxes from reaching
any other pod.

The controller's only access across the cluster is reading `YardTemplate`s and `YardTenant`s, and
its own four CRDs by name, to tell they're its version's; the
egress proxy's, reading `YardTenant`s. Each tenant's namespace gives them a Role of its own: the
controller manages its records, `Sandbox` objects, volumes, Secrets and network policies there,
and reads its pods and their logs; the proxy only reads its pods. In Yard's own namespace the
controller can read Secrets (its tokens), read pods and their logs (the egress proxy's
decisions), and hold its Lease. It can't read a Secret in any other namespace, and can't
make a token itself: tokens are minted from outside, with the operator's own access.

## Tokens and scopes

| Scope | Allows | So it's worth |
| --- | --- | --- |
| `read` | Reading templates, sandboxes, tasks and events, and where each sandbox reached | Everything about the tenant's sandboxes but what's in them: names, labels, annotations, phases, prompts, hosts |
| `manage` | Making, changing, pausing, resuming and deleting sandboxes; their files; putting repositories in; tasks and their bundles | Running any prompt in a sandbox, so as much as an agent can do there; and reading a task's commits |
| `attach` | The gateway: a sandbox's Rex and deckhand; its containers' logs | Full control of the sandbox's Rex: typing into any pane, running any program |

No scope implies another. Give a script the least it needs: a task runner needs `read` and
`manage`, not `attach`.

What's on a sandbox's screens is `attach`'s alone. A task's `message`, which `read` tokens see,
is in Yard's own words (what's in the way, and where to look), never text read off a terminal or
a tool's output; that detail goes to deckhand's log, which only `attach` reads.

A token is `yard_<id>_<secret>_<check>`: a public ID, 32 random bytes, and a checksum that refuses
a typo without a lookup. Each is a Secret in Yard's own namespace (`yard-token-<id>`) holding the
tenant, the scopes and the secret's SHA-256, never the token. The controller compares in constant
time. `yard-controller token create` writes a new token once, to a file with mode 0600, and prints
only its ID. Deleting the Secret revokes the token: the controller watches them, and refuses a
deleted one from the moment it sees it go (see the last section).

Yard's tools never take a token as an argument or put one in a URL, where other users of the
machine, shell history and logs could read it: a token goes from a file to a header.

The API doesn't serve TLS. A token sent over plain HTTP can be read and used by anyone on the
path, so the API must listen only on loopback, or behind a proxy that ends TLS. See
[installing](install.md).

## The gateway

The gateway (`/s/{name}/api/…`, `/s/{name}/deckhand/…`) needs `attach`, and takes the token off
every request before it reaches a sandbox: `Authorization`, `Proxy-Authorization`, and any cookie
whose name starts with `yard`. So an agent can never read its tenant's token off the wire. Other
headers and cookies pass.

Behind the gateway, Rex sees every caller as one anonymous client with full access. `attach` is
the only thing between a token and typing into a pane.

## deckhand

deckhand runs in the sandbox, as the same user as the agent, on the same volume. The agent can
write deckhand's journal, or answer on its port. So the controller treats what deckhand says as
the sandbox's claim about itself:

- every answer is read with a size cap and a time limit, and checked for shape;
- the controller asks about one task at a time, by its uid, and takes an answer only about that
  task, in the pod it asked (by generation). Nothing deckhand says can name or move another task,
  sandbox or tenant;
- every call names the sandbox it's for by uid (`x-yard-sandbox`), and deckhand refuses one for
  another sandbox (421), so a pod that has taken over a gone pod's address isn't handed its
  prompts;
- a time deckhand gives for its last activity is never taken as later than now;
- a bundle from a sandbox is read no further than its header.

The most a sandbox can do is misreport its own tasks (call one done, or failed), or keep itself
awake, and with it its place under `max`.

Idle probes (`idle.probes`) are asked by deckhand at `127.0.0.1` only, with one plain `GET`, no
redirect followed, a 2 s limit and an 8 KiB cap: a template can't make deckhand call anything
outside its pod.

## Repositories and bundles

Code goes in and out as git bundles, so a sandbox holds no git credentials and the client never
gives it any. Repository names and branches come from a narrow set: letters, digits, `.`, `_`,
`-` (and `/` in a branch), with no `..` and no part starting with `.` or `-`. They're checked
in the API's types and again in deckhand, and git gets them as arguments, after `--`, never
through a shell. A sandbox's name and a task's ID are narrower still.

An agent wrote the commits in a task's bundle. Read them before you run or merge them, as you
would anyone's.

## What `yard` prints

Much of what the command line prints was written inside a sandbox: a task's message, deckhand's
refusals, git's words about a bundle, log lines, egress hosts, an agent's screen. Printed raw, an
escape sequence could retitle the terminal, hide text or rewrite a line; a newline could forge a
line of `yard`'s own (a `t1: done` under a failing run); a right-to-left override could make
`enod` read as `done`. So `yard` shows control characters and bidi formatting characters as
symbols, in every string it prints from an answer, and keeps a newline only in a task's prompt.
What it doesn't clean: `-o json` (the API's bytes as they came), `yard logs --raw`, and
`yard attach` and `yard rex`, which hand the terminal to `rex`. See
[the command line](cli.md#output-and-exit-codes).

## What Yard keeps, and where

| What | Where | Who can read it |
| --- | --- | --- |
| A token | Only the file it was minted into; Yard keeps its SHA-256, in a Secret in Yard's namespace | The file's owner |
| A sandbox's files | A Secret in the tenant's namespace (`yard-files.<name>`), and the pod's mount | Whoever can read Secrets there; the containers the slots name |
| Labels, annotations, env, the spec | The `YardSandbox` in the tenant's namespace | Whoever can read it in Kubernetes; `read` tokens |
| A task's prompt | The `YardTask` in the tenant's namespace, until 7 days after it finished, or until an operator deletes it | The same |
| Conversations, code, Rex's sessions | The sandbox's volume | Anyone with `attach` or `manage` on the sandbox, and whoever can read the volume |
| What Rex logs: failed requests and warnings; at `info` or `debug`, which only a template sets, each request's method, session and block, outcome and time, and a session's label (a task's ID). Never a request's arguments: nothing typed, pasted, or sent through `attach` | The `rex` container's log, while the pod is there | `attach` tokens (`yard logs`); whoever can read pod logs there |
| What deckhand logs: tasks, repositories by name and size, the Rex it found; when something goes wrong, git's or Rex's own words, and a dialog's title from the agent's screen. Never a prompt | The `deckhand` container's log, while the pod is there | The same |
| Where a sandbox reached, and was refused | The egress proxy's log: host, port, bytes, never a path | `read` tokens; whoever can read pod logs in Yard's namespace |

Yard encrypts none of this itself: at rest it's as safe as the cluster's etcd and storage. Yard
puts no tokens, no file contents and no prompts in its logs. That was checked on the local cluster
by searching the controller's and the proxy's logs, every `YardSandbox`, and every Kubernetes event
for the tokens, their secrets, the files' contents and `Bearer`; and by searching every `rex`
container's log from a full run with Rex at `info` for the prompts the tests typed, which aren't
there.

## What isn't protected

These are true of v0 by design, or not yet built:

- **No TLS.** The controller serves plain HTTP. Anything but loopback needs TLS in front of it.
- **`attach` is everything.** Rex has no users behind the gateway: an `attach` token can do
  anything in a sandbox that its agent can.
- **Removing a tenant doesn't revoke its tokens.** They're Secrets in Yard's own namespace, which
  deleting the tenant's namespace and `YardTenant` doesn't reach. Until they're deleted, they
  still answer from what the controller remembers of the tenant, until it restarts.
  [Operating](operating.md#tenants) deletes them as a step.
- **An allowed host is allowed in full.** yard-egress doesn't look inside the TLS it tunnels: it
  can't limit a host to some paths or some accounts, and it can't swap credentials. Data can
  leave to any host a template allows, and a credential the agent holds for that host works
  there.
- **DNS answers anything.** Sandboxes may ask the cluster's DNS any name, and it forwards names it
  doesn't know. A sandbox can send data out in the names it asks for, and can learn the cluster's
  Service names (though not reach them).
- **Files are the agent's.** A file is readable by every program in the containers its slot
  names, the agent included. A model token given to a sandbox can be read by its agent and sent
  to any host the template allows.
- **`runc` shares the node's kernel.** A template with `isolation: runc` is one kernel bug away from
  the node. Only `gvisor` puts a kernel of its own between the pod and the node.
- **A sandbox can keep itself awake.** A busy-looking agent, a probe that says busy, or a deckhand
  that doesn't answer keeps a sandbox `ready` and its place taken, for as long as it likes.
- **Tokens don't expire.** A token is good until its Secret is deleted. There's no rotation but
  minting a new one and deleting the old.
- **No rate limits.** A template's `max` caps a tenant's sandboxes, but nothing limits requests or
  tasks.
- **No audit log.** The controller logs what it does to sandboxes, not who asked.
- **The test hooks take no token.** `yard-fake`'s control surface and `yard-kind-hooks` are for
  tests on one machine, on loopback. Never expose either.

## What hasn't been tested

Yard v0 has been run on one kind cluster on one machine. Not yet:

- **Another cluster.** No cloud cluster, no cluster of more than one node.
- **Another CNI.** Every network policy above was checked with kindnet only. A CNI that doesn't
  enforce NetworkPolicy leaves every sandbox open to the cluster and the internet, with nothing
  in Yard to say so. Check yours before trusting it (see [installing](install.md)).
- **IPv6.** yard-egress parses IPv6 addresses, but every pod tested had IPv4.
- **Revocation, on a cluster.** The controller drops a token when its watch sees the token's
  Secret deleted. `deploy/kind/check-tasks token-revoked` deletes one and expects the next
  request refused within 5 s, but it came after the last run on the local cluster.
- **An API-server outage, or the Lease under a network partition.** The controller should keep
  answering reads from memory, refuse writes with 503, and exit when it can't renew its Lease.
  None of it has been seen.
- **Many tenants, or many sandboxes, at once.**
- **A real agent end to end.** The task checks ran with a scripted stand-in agent; a real Claude
  Code with a model token has only been seen reaching `api.anthropic.com` through the proxy.
