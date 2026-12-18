# Reporting a security problem

Please report a security problem in Yard privately, through GitHub's private vulnerability
reporting: on this repository's **Security** tab, choose **Report a vulnerability**. Don't open a
public issue or pull request for it.

Say what you found, how to make it happen, and what it lets someone do. A report stays private
until a fix is released.

## What counts

Anything that lets a sandbox, or a token's holder, do more than [security](docs/security.md) says
it can. For example:

- a sandbox reaching something its template doesn't allow: another sandbox, Yard itself, the
  Kubernetes API, the node, a host not in its `egress`;
- a token reaching another tenant, or doing what its scopes don't allow;
- a token, a file's contents, or a prompt showing up where Yard said it wouldn't;
- a sandbox moving another task, sandbox or tenant through what deckhand tells the controller.

What [security](docs/security.md#what-isnt-protected) already lists as not protected (no TLS,
`attach` giving full control of Rex, tokens that don't expire) is known. A way to make one of
those worse than it says is still worth a report.

## Versions

Yard is at 0.1.0. Fixes go into the latest release and `main`.
