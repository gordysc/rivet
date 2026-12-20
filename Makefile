# Everyday commands for Rivet. Run `make` to list them, or `make dev/help` for one section.

# A worktree's own database and Redis, from `make worktree/env`. These win over the environment.
ifneq ($(wildcard .env),)
include .env
export COMPOSE_PROJECT_NAME RIVET_POSTGRES_PORT RIVET_REDIS_PORT DATABASE_URL REDIS_URL
endif

# Where the development server keeps uploads. It's outside the checkout, so deleting a worktree doesn't
# delete them. They belong to the rows in a database, so each database's Compose project has a folder.
DEV_DATA := $(or $(XDG_DATA_HOME),$(HOME)/.local/share)/rivet-dev/$(or $(COMPOSE_PROJECT_NAME),rivet)
RIVET_FILES ?= $(DEV_DATA)/files
export RIVET_FILES

# What check/migrations compares with.
BASE ?= origin/main

TARGET := $(or $(CARGO_TARGET_DIR),target)

# What app/snap draws: make app/snap SCENE=thread THEME=light SIZE=860x520
SCENE ?= channel
THEME ?= dark
SIZE ?= 1280x800
SNAP ?= $(TARGET)/snaps/$(SCENE)-$(THEME)-$(SIZE).png
# What app/sheet draws side by side: make app/sheet SCENES="thread direct" THEME=light. All by default.
SCENES ?=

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
	$(call print_targets,branch/)
	$(call section,34,💬 APP)
	$(call print_targets,app/)
	$(call section,33,📦 PACKAGE)
	$(call print_targets,package/)
	$(call section,32,✅ CHECK)
	$(call print_targets,check/)

.PHONY: dev/help server/help worktree/help app/help package/help check/help
dev/help server/help worktree/help app/help package/help check/help: %/help:
	@echo 'Usage:'
	$(call print_targets,$*/)

.DEFAULT_GOAL := help

# ==================================================================================== #
# DEV
# ==================================================================================== #

## dev/help: show the help for the dev section

## dev/run: run the server and the app together, and stop both when the app closes
.PHONY: dev/run
dev/run: dev/up
	@scripts/dev-run.sh

## dev/diagnostics: start a temporary client, server and Rune diagnostics proxy
.PHONY: dev/diagnostics
dev/diagnostics: dev/up
	cargo build --locked -p rivet -p rivet-server
	RIVET_DIAGNOSTICS_LAUNCH=1 cargo run --locked -p rivet-diagnostics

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

## worktree/clean: delete this checkout's own database and uploads (worktree/env made them)
.PHONY: worktree/clean
worktree/clean:
	@grep -qs '^COMPOSE_PROJECT_NAME=rivet-[0-9]' .env || { echo 'This checkout has no database of its own.' >&2; exit 1; }
	docker compose down --volumes
	@case "$(COMPOSE_PROJECT_NAME)" in rivet-[0-9]*) rm -rf -- "$(DEV_DATA)";; esac

## branch/rebase: rebase onto origin/main (FROM=old-parent-tip after a squash merge)
.PHONY: branch/rebase
branch/rebase:
	@scripts/rebase.py

# ==================================================================================== #
# APP
# ==================================================================================== #

## app/help: show the help for the app section

## app/run: build the app and run it
.PHONY: app/run
app/run: app/build
	$(TARGET)/release/rivet

## app/demo: build the app and run it with made-up data (no server needed)
.PHONY: app/demo
app/demo: app/build
	$(TARGET)/release/rivet --demo

## app/dev: run a debug build with its logs on (quicker to rebuild, slower to run)
.PHONY: app/dev
app/dev:
	cargo build --locked -p rivet
	@scripts/sign-app.sh "$(TARGET)/debug/rivet"
	RIVET_LOG="$${RIVET_LOG:-info,rivet=debug,rivet_client=debug}" $(TARGET)/debug/rivet

## app/build: build the app into target/release/rivet
.PHONY: app/build
app/build:
	cargo build --release --locked -p rivet
	@scripts/sign-app.sh "$(TARGET)/release/rivet"

## app/snap: draw a page to a PNG without a window (SCENE=thread THEME=light SIZE=860x520)
.PHONY: app/snap
app/snap:
	@mkdir -p "$(dir $(SNAP))"
	cargo run --locked -p rivet -- --snap "$(SNAP)" --scene $(SCENE) --theme $(THEME) --size $(SIZE)

## app/sheet: draw many pages side by side in one PNG, with ImageMagick (SCENES="thread direct" THEME=light)
.PHONY: app/sheet
app/sheet:
	cargo build --locked -p rivet
	@CARGO_TARGET_DIR="$(TARGET)" scripts/app-sheet.sh $(THEME) $(SIZE) $(SCENES)

# ==================================================================================== #
# PACKAGE
# ==================================================================================== #

## package/help: show the help for the package section

## package/linux: build the Linux tarball, .deb and AppImage in target/package
.PHONY: package/linux
package/linux:
	@CARGO_TARGET_DIR="$(TARGET)" scripts/package-linux.sh

## package/macos: build the macOS .app and .dmg in target/package (macOS only)
.PHONY: package/macos
package/macos:
	@CARGO_TARGET_DIR="$(TARGET)" scripts/package-macos.sh

## package/windows: build the Windows zip in target/package (Windows only)
.PHONY: package/windows
package/windows:
	@CARGO_TARGET_DIR="$(TARGET)" scripts/package-windows.sh

## package/image: build the server container image locally
.PHONY: package/image
package/image:
	docker build -t rivet-server:local .

# ==================================================================================== #
# CHECK
# ==================================================================================== #

## check/help: show the help for the check section

## check/quick: run all checks except the tests before you push
.PHONY: check/quick
check/quick: check/format check/migrations check/lint check/docs

## check/all: run check/quick and the tests
.PHONY: check/all
check/all: check/quick check/test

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

## check/ci: show CI on main and every open pull request
.PHONY: check/ci
check/ci:
	@scripts/ci.sh status

## check/ci-failures: show failed tests and other CI errors (PR=56, a run ID or a branch)
.PHONY: check/ci-failures
check/ci-failures:
	@scripts/ci.sh failures "$${PR}"
