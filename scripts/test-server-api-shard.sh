#!/usr/bin/env bash
# Runs one deterministic shard of the server API integration tests:
#   scripts/test-server-api-shard.sh <shard> <total>
#
# Tests are sorted and split round-robin so every module spreads evenly across shards and no test is
# skipped or duplicated when new tests are added.
set -euo pipefail

shard=${1:-}
total=${2:-}
if ! [[ $shard =~ ^[1-9][0-9]*$ ]] || ! [[ $total =~ ^[1-9][0-9]*$ ]] || (( shard > total )); then
  echo "Usage: scripts/test-server-api-shard.sh <shard> <total> (1 <= shard <= total)." >&2
  exit 1
fi

cd "$(git rev-parse --show-toplevel)"

# Compile only the API integration test binary; unit and client tests run in a separate job.
cargo test --locked -p rivet-server --test api --no-run

mapfile -t tests < <(
  cargo test --locked -p rivet-server --test api -- --list --format=terse \
    | sed -n 's/: test$//p' \
    | LC_ALL=C sort \
    | awk -v s="$shard" -v n="$total" '(NR - 1) % n == (s - 1)'
)

if (( ${#tests[@]} == 0 )); then
  echo "Shard $shard/$total selected no server API tests." >&2
  exit 1
fi

echo "Running ${#tests[@]} server API tests (shard $shard/$total)."
cargo test --locked --no-fail-fast -p rivet-server --test api -- --exact "${tests[@]}"
