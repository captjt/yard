# Test only: yard-base:dev with the scripted agent, which the conformance suite drives on the
# local kind cluster. Never shipped: Yard's own images come from images/Dockerfile, and none of
# them carries it. Build from the repository root, after yard-base:dev (or --build-arg BASE=…):
#   docker build -t yard-fixture:dev -f images/fixture.Dockerfile .

# The base: yard-base:dev, or a released yard-base (deploy/kind/up --images released).
ARG BASE=yard-base:dev

FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p yard-scripted \
 && mkdir /out && cp target/release/scripted /out/

FROM ${BASE}
COPY --from=build /out/scripted /usr/local/bin/scripted
# Rex resumes a program only by a rule: scripted's.
COPY images/fixture/rex.lua /etc/yard-fixture/rex.lua
ENV REX_CONFIG=/etc/yard-fixture/rex.lua
