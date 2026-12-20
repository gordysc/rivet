#!/usr/bin/env bash
# Runs the server and the app together, with both logs in this terminal: scripts/dev-run.sh
#
# Close the app or press Ctrl+C to stop both. `make dev/run` starts Postgres and Redis first.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

address=${RIVET_LISTEN:-127.0.0.1:7400}
health=http://$address/health

command -v curl >/dev/null || {
  echo "This needs curl, to see when the server is ready. Install it, then try again." >&2
  exit 1
}

# Another server would answer the health check below, and the app would then use the wrong one.
# Any answer counts, even an error, so this doesn't use --fail.
refuse_busy_address() {
  if curl --silent --output /dev/null --max-time 2 "$health"; then
    echo "Something already listens on $address. Stop it, then try again." >&2
    exit 1
  fi
}
refuse_busy_address

# What `make dev/up` starts. `cargo run` reads the same addresses from .cargo/config.toml, but this
# script starts the programs without Cargo.
export DATABASE_URL=${DATABASE_URL:-postgres://rivet:rivet@127.0.0.1:54329/rivet}
export REDIS_URL=${REDIS_URL:-redis://127.0.0.1:63799}
# The Makefile sets this too, and says why it isn't in the checkout.
export RIVET_FILES=${RIVET_FILES:-${XDG_DATA_HOME:-$HOME/.local/share}/rivet-dev/${COMPOSE_PROJECT_NAME:-rivet}/files}

# Build both first, so that the app opens as soon as the server is ready. Two builds give each package
# the same features as `make server/run` and `make app/dev` do, so they all share their work.
cargo build --locked -p rivet-server
cargo build --locked -p rivet
programs=${CARGO_TARGET_DIR:-target}/debug
scripts/sign-app.sh "$programs/rivet"
# The builds can take minutes, and another server may have started since.
refuse_busy_address

server=
stop() {
  if [ -n "$server" ]; then
    kill "$server" 2>/dev/null || true
    wait "$server" 2>/dev/null || true
  fi
}
trap stop EXIT

# Not `cargo run`: where a wrapper stands in for Cargo, stopping it can leave the server running.
RIVET_LOG=${RIVET_LOG:-info,rivet_server=debug} "$programs/rivet-server" &
server=$!

until curl --silent --fail --output /dev/null --max-time 2 "$health"; do
  if ! kill -0 "$server" 2>/dev/null; then
    echo "The server stopped before it was ready. Its log above says why." >&2
    exit 1
  fi
  sleep 0.2
done

echo "The server is ready. Sign in to $address in the app."
RIVET_LOG=${RIVET_LOG:-info,rivet=debug,rivet_client=debug} "$programs/rivet"
