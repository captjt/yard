#!/usr/bin/env bash
# Build rex-rs from a bundle under runc, then under gVisor, one after the other. Prints JSON lines.
#   bench/bench.sh BUNDLE
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export KUBECONFIG="$ROOT/.kube/config"
bundle=${1:?usage: bench.sh BUNDLE}
# The benchmark's image: built if missing, and loaded into the node (kind skips it if it's there).
docker image inspect yard-bench:dev >/dev/null 2>&1 || docker build -q -t yard-bench:dev "$ROOT/bench" >/dev/null
out=$("$ROOT/.bin/kind" load docker-image yard-bench:dev --name yard 2>&1) || { echo "$out" >&2; exit 1; }
docker exec yard-control-plane mkdir -p /var/local/yard-bench
docker cp "$bundle" yard-control-plane:/var/local/yard-bench/repo.bundle >/dev/null
docker exec yard-control-plane chmod -R a+rX /var/local/yard-bench
kubectl create namespace yard-bench --dry-run=client -o yaml | kubectl apply -f - >/dev/null
for rt in runc gvisor; do
	kubectl -n yard-bench delete job "bench-$rt" --ignore-not-found --wait=true >/dev/null
	rc=""; [[ $rt == gvisor ]] && rc="      runtimeClassName: gvisor"
	sed "s/__RUNTIME__/$rt/g" "$ROOT/bench/job.yaml.tpl" | awk -v rc="$rc" '{ if ($0 == "__RUNTIME_CLASS__") { if (rc != "") print rc } else print }' | kubectl apply -f - >/dev/null
	kubectl -n yard-bench wait job/"bench-$rt" --for=condition=Complete --timeout=1800s >/dev/null || kubectl -n yard-bench wait job/"bench-$rt" --for=condition=Failed --timeout=5s >/dev/null || true
	kubectl -n yard-bench logs job/"bench-$rt"
done
