#!/usr/bin/env bash
# Gives this checkout its own database and Redis: scripts/worktree-env.sh 42
#
# Writes `.env`, which Docker Compose reads by itself and the Makefile passes to every command. The
# number makes the names and the ports unique, so use the number of the issue you work on.
set -euo pipefail

number=${1:-}
cd "$(git rev-parse --show-toplevel)"

# Three digits at most keeps the two ranges of ports apart, and below 65536.
if ! [[ $number =~ ^[1-9][0-9]{0,2}$ ]]; then
  echo "Say which issue this checkout is for, from 1 to 999: make worktree/env ISSUE=42" >&2
  exit 1
fi
# Never replace settings that someone wrote. Those of another issue are the only record of its
# containers, so they stay too.
if [ -f .env ] && ! grep -qx "COMPOSE_PROJECT_NAME=rivet-$number" .env; then
  echo "This checkout already has a .env for something else. Run \`make worktree/clean\` if it has a" >&2
  echo "database of its own. Then delete .env and try again." >&2
  exit 1
fi

postgres=$((54400 + number))
redis=$((63800 + number))
cat > .env <<SETTINGS
# Written by \`make worktree/env\`. The Makefile and Docker Compose read it.
COMPOSE_PROJECT_NAME=rivet-$number
RIVET_POSTGRES_PORT=$postgres
RIVET_REDIS_PORT=$redis
DATABASE_URL=postgres://rivet:rivet@127.0.0.1:$postgres/rivet
REDIS_URL=redis://127.0.0.1:$redis
SETTINGS
echo "This checkout now uses Postgres on port $postgres and Redis on port $redis."
