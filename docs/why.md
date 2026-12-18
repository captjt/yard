# Where Yard fits

Yard is built on parts that already exist, and adds what it takes to hand work to coding agents
on a shared cluster. This page says which part does what. The [concepts](concepts.md) say how
each of Yard's parts behaves.

## What it's built on

- **Kubernetes** places the pods, holds the volumes and enforces the network policies. Yard keeps
  its records there too, as custom resources.
- **[agent-sandbox](https://github.com/kubernetes-sigs/agent-sandbox)** runs each sandbox's pod,
  from a `Sandbox` object that Yard makes while the sandbox is starting or ready. Yard uses it for
  the pod alone: not its warm pools or claims, and not its volumes.
- **[Rex](https://www.superlogical.com/rex/docs)**, a terminal multiplexer with a server, runs in
  each sandbox's pod. It holds the terminals the agent and people work in, and Rex's app or its
  `rex` command attaches to them.
- **[gVisor](https://gvisor.dev)** runs a sandbox's pod when its template asks for it. Yard's own
  template, `rex-claude`, does.

## What Yard adds

| | What it is | Read more |
| --- | --- | --- |
| **One API** | API v0 over HTTP: sandboxes, tasks, repositories and events, with tokens and scopes. `yard`, the command line, uses it alone | [API guide](api.md), [CLI](cli.md) |
| **A fake, and a suite** | `yard-fake` is the API in memory, for a client's tests. The conformance suite's 182 cases hold it and the controller to one contract, and can check any Yard | [Building a client](clients.md) |
| **Tenants** | A tenant is a namespace. Its tokens, sandboxes, tasks and events are its own, and it can't see or reach another's, through the API or the network | [Concepts](concepts.md#tenant), [security](security.md) |
| **Templates** | What an operator allows: the images, the agents, the volume's size, the idle times, gVisor or runc, and where a sandbox may reach | [Operating](operating.md) |
| **Admission** | A template's `max` per tenant, with a queue for each template, first in, first out | [Concepts](concepts.md#admission-and-the-queue) |
| **Tasks** | One prompt for one agent in one sandbox, and optionally a repository to work in. deckhand, Yard's supervisor in the pod, delivers the prompt once, after reading the agent's screen, and reports what became of it | [Tasks](tasks.md) |
| **Code in and out** | A repository goes in as a git bundle, and a task's commits on its own branch, `yard/<id>`, come back as one. A sandbox needs no git credentials | [Concepts](concepts.md#repositories-and-bundles) |
| **Idle** | A sandbox nobody is using is paused: its pod goes and its volume stays. Later it gives up its place, and in the end it's deleted. It starts again when a client or a task needs it | [Concepts](concepts.md#idle) |
| **Egress** | A sandbox reaches its template's hosts through Yard's HTTPS proxy and its named services directly; a network policy refuses the rest | [Concepts](concepts.md#egress), [security](security.md#egress) |
| **A gateway** | Rex and deckhand, reached at the API's address with a token, which is dropped before the request reaches the sandbox. A request for Rex wakes a paused sandbox | [Concepts](concepts.md#the-gateway) |

## What Yard leaves to others

- **The agent and its model.** Yard runs the agents a template's image has, and Yard's own
  template has Claude Code. The model token, or a sign-in through Rex, is yours to give.
- **The cluster.** Kubernetes 1.33 or later, with agent-sandbox, a network plugin that enforces
  NetworkPolicy, and gVisor for Yard's own template ([installing](install.md)).
- **Seeing the terminals.** That's Rex's: its `rex` command shows a sandbox's terminals, through
  `yard attach` or `yard rex` ([the CLI](cli.md)). Rex's app on `yard attach`'s address hasn't
  been tried yet.
