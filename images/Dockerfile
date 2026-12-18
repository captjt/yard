# Yard's images, from one Dockerfile, for linux/amd64 and linux/arm64. Build from the repository
# root (--platform linux/amd64 or linux/arm64 for another CPU than the machine's):
#   docker build -t yard-base:dev -f images/Dockerfile .                    a sandbox: Rex, Claude Code
#   docker build -t yard-system:dev --target system -f images/Dockerfile .  yard-controller, yard-egress, deckhand
#   docker build -t yard-fake:dev --target fake -f images/Dockerfile .      the fake API, for clients' tests
# scripts/release passes VERSION and REVISION, for the images' labels.
# Every image here is pinned by its digest (the index's, for every CPU) beside the tag it was taken
# from, and the build stage's Rust is rust-toolchain.toml's: scripts/check-pins keeps both true.
# To move one, docker buildx imagetools inspect IMAGE:TAG and put the Digest it prints after the tag.

FROM rust:1.100.1-slim-trixie@sha256:996ea1f6b13cbc7c6af06cca5e109a178aadc9717bfcd58ca64240f9bbc15e7c AS build
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,id=yard-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=yard-target-${TARGETARCH},target=/src/target \
    cargo build --release --locked -p deckhand -p yard-controller -p yard-egress -p yard-fake \
 && mkdir /out && cp target/release/deckhand target/release/yard-controller target/release/yard-egress target/release/yard-fake /out/


# The cluster side: yard-controller (API v0, the gateway, the sandboxes), yard-egress, and
# deckhand, which the controller adds to every sandbox's pod (it runs there as the agent's uid,
# with the sandbox's home; git is for it). Its own user is for the controller and yard-egress.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS system
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="yard-system" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.description="Yard's controller, egress proxy and deckhand" \
      org.opencontainers.image.source="https://github.com/captjt/yard" \
      org.opencontainers.image.url="https://github.com/captjt/yard" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git tini && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/yard-controller /out/yard-egress /out/deckhand /usr/local/bin/
COPY LICENSE /usr/share/doc/yard/LICENSE
COPY THIRD-PARTY-NOTICES /usr/share/doc/yard/THIRD-PARTY-NOTICES
USER 65532:65532
ENTRYPOINT ["/usr/bin/tini", "--"]

# yard-fake: API v0 in memory, for testing clients against. No shell; listens on every address
# in the container (the API on 7400, its control API on 7401). Its tokens are the example's.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd AS fake
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="yard-fake" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.description="Yard API v0, in memory, for clients' tests" \
      org.opencontainers.image.source="https://github.com/captjt/yard" \
      org.opencontainers.image.url="https://github.com/captjt/yard" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"
COPY --from=build /out/yard-fake /usr/local/bin/yard-fake
COPY LICENSE /usr/share/doc/yard/LICENSE
COPY THIRD-PARTY-NOTICES /usr/share/doc/yard/THIRD-PARTY-NOTICES
EXPOSE 7400 7401
ENTRYPOINT ["/usr/local/bin/yard-fake"]
CMD ["--api", "0.0.0.0:7400", "--control", "0.0.0.0:7401"]

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS sandbox
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="yard-base" \
      org.opencontainers.image.description="A Yard sandbox: Rex and Claude Code" \
      org.opencontainers.image.source="https://github.com/captjt/yard" \
      org.opencontainers.image.url="https://github.com/captjt/yard" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"

# Rex 1.0.1 (stable), each CPU's archive pinned to the SHA-256 Superlogical's release list gives
# for it (https://blob.superlogical.com/api/releases/rex/stable), not one taken from the download.
ARG TARGETARCH
ARG REX_VERSION=1.0.1
ARG REX_COMMIT=fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0
ARG REX_SHA256_ARM64=8668f9a895c444e18c6df83094e290cdb920c5ae7cbc92eb4d3e12fc10d05cea
ARG REX_SHA256_AMD64=5edbd023e837b88cc376b547ac0c8408091930ba61cb941e5b429da1e22a19ac
ARG CLAUDE_CODE_VERSION=2.1.352

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      bash ca-certificates curl git jq less locales nodejs npm openssh-client procps ripgrep tini \
 && sed -i 's/^# *en_US.UTF-8/en_US.UTF-8/' /etc/locale.gen && locale-gen \
 && rm -rf /var/lib/apt/lists/*

# Rex, pinned and checked against Superlogical's release list.
RUN case "$TARGETARCH" in \
      arm64) sum=$REX_SHA256_ARM64 ;; \
      amd64) sum=$REX_SHA256_AMD64 ;; \
      *) echo "no pinned Rex for $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && curl -fsSL "https://blob.superlogical.com/download/rex/stable/$REX_COMMIT/rex-linux-$TARGETARCH.tar.gz" -o /tmp/rex.tgz \
 && echo "$sum  /tmp/rex.tgz" | sha256sum -c - \
 && tar -xzf /tmp/rex.tgz -C /usr/local/bin rex \
 && chmod 0755 /usr/local/bin/rex \
 && rm /tmp/rex.tgz \
 && rex version \
 && rex terminfo setup --system

# Claude Code, pinned, by its number (never "latest", which the entrypoint would take for one). It
# doesn't update itself inside a sandbox; the image does. Debian's npm ignores the package's libc
# field and lays down the musl build beside the glibc one this image runs, some 320 MB: it goes,
# and the build fails unless claude still answers with this version.
RUN npm install -g "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" \
 && npm cache clean --force \
 && rm -rf "$(npm root -g)"/@anthropic-ai/claude-code/node_modules/@anthropic-ai/claude-code-linux-*-musl \
 && v=$(claude --version) \
 && case "$v" in "$CLAUDE_CODE_VERSION "*) ;; *) echo "claude --version says '$v', not $CLAUDE_CODE_VERSION" >&2; exit 1 ;; esac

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
