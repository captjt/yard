# Changelog

Each release's changes, newest first. API v0 may still change before v1; a change to it is listed
here under **API**.

## 0.1.0 (not yet released)

Yard's first version.

**API v0**, under `/v1`, described by `crates/yard-types/openapi.json`:

- Templates, read only, for the tenants an operator allowed them.
- Sandboxes: `PUT` to make one or get it again, `PATCH` with `If-Match` on a revision, pause,
  resume, and delete keeping or deleting the volume. Phases `queued`, `starting`, `ready`,
  `paused`, `released`, `failed` and `deleted`, each with a reason.
- Admission: a template's `max` per tenant, and a queue past it.
- Files, into a template's slots, changed without a restart.
- Idle: a `ready` sandbox nothing uses is paused, and a paused one released, by the template's
  times or the sandbox's own.
- Events, by long poll with a cursor, kept at least 10 minutes.
- The gateway, `/s/{name}/api/…` and `/s/{name}/deckhand/…`, which wakes a paused sandbox, and
  never passes on the client's token.
- Tasks: a prompt for an agent in a sandbox, delivered at most once, `done` only after the agent
  was seen working; waiting across a pause; cancel.
- Repositories in, as git bundles; a task's commits out, as a git bundle.
- Tokens with `read`, `manage` and `attach` scopes, one tenant each.

**On Kubernetes**:

- `yard-controller`: API v0, the gateway, admission, idle and tasks, in one process, with its
  records in four custom resources (`deploy/crds.json`); and `token create`.
- `yard-egress`: the sandboxes' only way out, to the HTTPS hosts their template allows.
- `deckhand`: beside Rex in every sandbox; delivers tasks, takes repositories, reports activity.
- The images `yard-system` and `yard-base` (Rex and Claude Code), for linux/arm64, and the template
  `rex-claude`.

**For clients and tests**:

- `yard-fake`: API v0 in memory, as a program and a Rust library, with a control surface for the
  clock, agents and faults.
- `yard-conformance`: 180 cases, run against `yard-fake` or a real Yard.
- `yard-types`: API v0's types and checks, in Rust.

Not yet tried: a cloud cluster, another CNI, an outage of the Kubernetes API, scale, IPv6, and a
real coding agent end to end. See [security](docs/security.md#what-hasnt-been-tested).
