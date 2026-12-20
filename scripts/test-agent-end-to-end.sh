#!/usr/bin/env bash
# Starts a server, then lets an agent finish a whole task in the app. CI runs this:
#   scripts/test-agent-end-to-end.sh
#
# Needs an empty Postgres database at DATABASE_URL.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
target=${CARGO_TARGET_DIR:-target}
work=$(mktemp -d)
server=
# The server runs until the test ends, also when the test fails.
trap '[ -z "$server" ] || kill "$server" 2>/dev/null || true; rm -rf "$work"' EXIT

cargo build --locked -p rivet-server
cargo test --locked -p rivet --lib --no-run

export RIVET_LISTEN=127.0.0.1:7411
RIVET_FILES=$work/files RIVET_MAIL_DIR=$work/mail "$target/debug/rivet-server" >"$work/server.log" 2>&1 &
server=$!
if ! curl --silent --fail --output /dev/null --retry 60 --retry-delay 1 --retry-all-errors "http://$RIVET_LISTEN/readyz"; then
  echo "The server did not start." >&2
  cat "$work/server.log" >&2
  exit 1
fi

# The app keeps its socket in this folder, and only its owner may open it.
mkdir -m 700 "$work/run"
if ! XDG_RUNTIME_DIR=$work/run RIVET_TEST_SERVER=http://$RIVET_LISTEN \
  cargo test --locked -p rivet --lib -- --ignored --exact mcp::end_to_end::an_agent_finishes_a_task; then
  tail -n 50 "$work/server.log" >&2
  exit 1
fi
