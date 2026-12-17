#!/bin/sh
# Times a real repository's build: clone from a git bundle, fetch crates, build, test, rebuild.
# One JSON line per step on stdout. Run once per runtime with the same resources.
set -eu
RUNTIME=${RUNTIME:-unknown}
export CARGO_HOME=/work/cargo CARGO_TERM_COLOR=never CARGO_BUILD_JOBS=${JOBS:-4}
now() { date +%s.%N; }
step() {
	name=$1; shift
	s=$(now)
	if "$@" >/work/step.log 2>&1; then ok=true; else ok=false; tail -30 /work/step.log >&2; fi
	e=$(now)
	awk -v n="$name" -v s="$s" -v e="$e" -v r="$RUNTIME" -v ok="$ok" 'BEGIN { printf "{\"runtime\":\"%s\",\"step\":\"%s\",\"seconds\":%.2f,\"ok\":%s}\n", r, n, e - s, ok }'
}
cd /work
step clone git clone -q /bench/repo.bundle /work/repo
cd /work/repo
step fetch cargo fetch --locked
step build cargo build --offline --locked --workspace --all-targets
step test cargo test --offline --locked --workspace
f=$(git ls-files 'crates/rex/src/*.rs' | head -1)
echo "// touched" >>"$f"
step rebuild cargo build --offline --locked --workspace --all-targets
step status git status --porcelain
du -sh /work/repo/target /work/cargo 2>/dev/null | awk -v r="$RUNTIME" '{ printf "{\"runtime\":\"%s\",\"size\":\"%s\",\"path\":\"%s\"}\n", r, $1, $2 }'
