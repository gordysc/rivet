# Everyday commands for Rivet. Run `make` to list them, or `make dev/help` for one section.

# A worktree's own database and Redis, from `make worktree/env`. These win over the environment.
ifneq ($(wildcard .env),)
include .env
export COMPOSE_PROJECT_NAME RIVET_POSTGRES_PORT RIVET_REDIS_PORT DATABASE_URL REDIS_URL
endif

# What check/migrations compares with.
BASE ?= origin/main

# $(call section,<ansi color code>,<title>): print a colored section header with dividers
define section
	@printf '\n\033[1;$(1)m%s\033[0m\n' '────────────────────────────────────────────────────'
	@printf '\033[1;$(1)m $(2)\033[0m\n'
	@printf '\033[1;$(1)m%s\033[0m\n' '────────────────────────────────────────────────────'
endef

# $(call print_targets,<prefix>): print the ## comment lines whose target matches the prefix, target names in cyan
define print_targets
	@sed -n 's/^## //p' $(MAKEFILE_LIST) | grep '^$(1)' | awk -F': ' '{ printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2 }'
endef

# ==================================================================================== #
# HELPERS
# ==================================================================================== #

## help: show this help message
.PHONY: help
help:
	$(call section,33,📖 HELP)
	$(call print_targets,help)
	$(call section,36,🐘 DEV)
	$(call print_targets,dev/)
	$(call section,31,🛰  SERVER)
	$(call print_targets,server/)
	$(call section,35,🌳 WORKTREE)
	$(call print_targets,worktree/)
	$(call section,32,✅ CHECK)
	$(call print_targets,check/)

.PHONY: dev/help server/help worktree/help check/help
dev/help server/help worktree/help check/help: %/help:
	@echo 'Usage:'
	$(call print_targets,$*/)

.DEFAULT_GOAL := help

# ==================================================================================== #
# DEV
# ==================================================================================== #

## dev/help: show the help for the dev section

## dev/up: start the Postgres and Redis that the server and its tests use
.PHONY: dev/up
dev/up:
	docker compose up --detach --wait

## dev/down: stop them, keeping their data
.PHONY: dev/down
dev/down:
	docker compose down

## dev/psql: open a prompt on the development database
.PHONY: dev/psql
dev/psql:
	docker compose exec postgres psql -U rivet

# ==================================================================================== #
# SERVER
# ==================================================================================== #

## server/help: show the help for the server section

## server/run: run the server on port 7400, against the development database
.PHONY: server/run
server/run: dev/up
	RIVET_LOG="$${RIVET_LOG:-info,rivet_server=debug}" cargo run --locked -p rivet-server

## server/build: build the server into target/release/rivet-server
.PHONY: server/build
server/build:
	cargo build --release --locked -p rivet-server

## server/migration: add a database migration, named with the time now (NAME=pins)
.PHONY: server/migration
server/migration:
	@case "$(NAME)" in ''|*[!a-z0-9_]*) echo 'Name it in small letters: make server/migration NAME=pins' >&2; exit 1;; esac
	@file="crates/rivet-server/migrations/$$(date -u +%Y%m%d%H%M%S)_$(NAME).sql" && \
		printf -- '-- What this changes, and why.\n' > "$$file" && echo "$$file"

# ==================================================================================== #
# WORKTREE
# ==================================================================================== #

## worktree/help: show the help for the worktree section

## worktree/env: give this checkout its own database and ports, so checkouts can test at once (ISSUE=42)
.PHONY: worktree/env
worktree/env:
	@scripts/worktree-env.sh "$(ISSUE)"

## worktree/clean: delete this checkout's own database (worktree/env made it)
.PHONY: worktree/clean
worktree/clean:
	@grep -qs '^COMPOSE_PROJECT_NAME=rivet-[0-9]' .env || { echo 'This checkout has no database of its own.' >&2; exit 1; }
	docker compose down --volumes

# ==================================================================================== #
# CHECK
# ==================================================================================== #

## check/help: show the help for the check section

## check/all: run every check CI runs on the code, worth doing before you push
.PHONY: check/all
check/all: check/format check/migrations check/lint check/docs check/test

## check/format: check the formatting
.PHONY: check/format
check/format:
	cargo fmt --all --check

## check/migrations: check that new migrations sort last and merged ones are unchanged (BASE=origin/main)
.PHONY: check/migrations
check/migrations:
	@scripts/check-migrations.sh "$(BASE)"

## check/lint: run clippy, with warnings as errors
.PHONY: check/lint
check/lint:
	cargo clippy --workspace --all-targets --locked -- -D warnings

## check/docs: build the code's documentation, failing on broken links
.PHONY: check/docs
check/docs:
	RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --document-private-items --locked

## check/test: run the tests (the server's need `make dev/up`)
.PHONY: check/test
check/test: dev/up
	cargo test --workspace --locked

## check/fix: apply clippy's suggestions and format the code
.PHONY: check/fix
check/fix:
	cargo clippy --workspace --all-targets --fix --allow-dirty --allow-staged
	cargo fmt --all
