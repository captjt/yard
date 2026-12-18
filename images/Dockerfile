# Yard's images (linux/arm64), from one Dockerfile. Build from the repository root:
#   docker build -t yard-base:dev -f images/Dockerfile .                    a sandbox: Rex, Claude Code
#   docker build -t yard-system:dev --target system -f images/Dockerfile .  yard-controller, yard-egress, deckhand

FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p deckhand -p yard-controller -p yard-egress \
 && mkdir /out && cp target/release/deckhand target/release/yard-controller target/release/yard-egress /out/

# The cluster side: yard-controller (API v0, the gateway, the sandboxes), yard-egress, and
# deckhand, which the controller adds to every sandbox's pod (it runs there as the agent's uid,
# with the sandbox's home; git is for it). Its own user is for the controller and yard-egress.
FROM debian:trixie-slim AS system
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git tini && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/yard-controller /out/yard-egress /out/deckhand /usr/local/bin/
USER 65532:65532
ENTRYPOINT ["/usr/bin/tini", "--"]

FROM debian:trixie-slim AS sandbox

ARG REX_VERSION=1.0.1
ARG REX_URL=https://blob.superlogical.com/download/rex/stable/fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0/rex-linux-arm64.tar.gz
ARG REX_SHA256=8668f9a895c444e18c6df83094e290cdb920c5ae7cbc92eb4d3e12fc10d05cea
ARG CLAUDE_CODE_VERSION=2.1.341

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      bash ca-certificates curl git jq less locales nodejs npm openssh-client procps ripgrep tini \
 && sed -i 's/^# *en_US.UTF-8/en_US.UTF-8/' /etc/locale.gen && locale-gen \
 && rm -rf /var/lib/apt/lists/*

# Rex, pinned and checked against Superlogical's release list.
RUN curl -fsSL "$REX_URL" -o /tmp/rex.tgz \
 && echo "$REX_SHA256  /tmp/rex.tgz" | sha256sum -c - \
 && tar -xzf /tmp/rex.tgz -C /usr/local/bin rex \
 && chmod 0755 /usr/local/bin/rex \
 && rm /tmp/rex.tgz \
 && rex version \
 && rex terminfo setup --system

# Claude Code, pinned. It doesn't update itself inside a sandbox; the image does.
RUN npm install -g "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" && npm cache clean --force

# The agent account. Its home is the sandbox's volume at run time, so nothing is baked into it.
RUN useradd --create-home --uid 1000 --shell /bin/bash agent \
 && install -d -o agent -g agent /run/rex

COPY images/base/yard-entrypoint images/base/yard-llm-token /usr/local/bin/

ENV HOME=/home/agent \
    SHELL=/bin/bash \
    LANG=en_US.UTF-8 \
    DISABLE_AUTOUPDATER=1 \
    REX_AUTOSTART=0 \
    CLAUDE_CODE_VERSION=${CLAUDE_CODE_VERSION}

USER agent
WORKDIR /home/agent
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/yard-entrypoint"]
