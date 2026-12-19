#!/usr/bin/env bash
# Checks the database migrations against a base commit: scripts/check-migrations.sh origin/main
#
# Two branches can each add a migration. If the older one merges last, a new database runs them in a
# different order from a database that is already in use. This check stops that branch.
set -euo pipefail

base=${1:?Name the commit to compare with, such as origin/main.}
dir=crates/rivet-server/migrations
cd "$(git rev-parse --show-toplevel)"

# Prints what is wrong, and remembers it so that one run shows every problem.
failed=0
problem() {
  printf '%s\n' "$1" >&2
  failed=1
}

git rev-parse --verify --quiet "$base^{commit}" >/dev/null || {
  echo "There is no commit called $base here. Run \`git fetch origin\` first." >&2
  exit 1
}

# A merged migration has run on real databases, so it stays exactly as it is. The comparison uses the
# commit where this branch started, because the base can have migrations that this branch doesn't.
start=$(git merge-base "$base" HEAD)
while read -r _ _ blob path; do
  if [ ! -f "$path" ]; then
    problem "$path is missing. Restore it, then undo its effect in a new migration."
  elif [ "$(git hash-object "$path")" != "$blob" ]; then
    problem "$path is merged, so it can't change. Restore it, then make a new migration."
  fi
done < <(git ls-tree -r "$start" -- "$dir/")

# sqlx knows a migration by the number before the first `_`, so two files can't share one. `10#` reads
# a number as decimal: the shell takes a leading zero for octal.
newest=$(git ls-tree -r --name-only "$base" -- "$dir/" | LC_ALL=C sort | tail -n 1)
newest=${newest##*/}
latest=${newest%%_*}
for path in "$dir"/*.sql; do
  name=${path##*/}
  if git cat-file -e "$base:$path" 2>/dev/null; then continue; fi
  if ! [[ $name =~ ^[0-9]{14}_[a-z0-9_]+\.sql$ ]]; then
    problem "$name needs a name like 20270105093000_pins.sql. Make it with \`make server/migration NAME=pins\`."
  elif ((10#${name%%_*} <= 10#${latest:-0})); then
    problem "$name must sort after $newest. Give it a later time."
  fi
done

# Two new files in one branch can clash too.
for version in $(for path in "$dir"/*.sql; do name=${path##*/}; echo "${name%%_*}"; done | sort | uniq -d); do
  problem "Two migrations have the number $version. Give one of them a later time."
done

exit "$failed"
