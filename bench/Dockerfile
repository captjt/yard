# yard-bench: the Rust toolchain plus git, for timing a real build under runc and gVisor.
FROM rust:1-slim-trixie
RUN apt-get update && apt-get install -y --no-install-recommends git ca-certificates pkg-config && rm -rf /var/lib/apt/lists/*
COPY run.sh /usr/local/bin/yard-bench
