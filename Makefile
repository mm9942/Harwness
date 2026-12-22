# HARW — workspace targets
#
# `clippy-tests` is this repo's canonical verification command: it runs
# Clippy across the whole workspace including test targets with
# `-D warnings`, then runs the test suite. Do not call `cargo` directly
# outside of these targets.
#
# `gates` invokes `xtask gates` — the dependency-graph, privilege and warden
# structure gates, built on top of `WorkspaceGraph::load` over the root
# workspace (which, since PL-60, includes the DoD crates under
# `harw-dod/crates/`). It does NOT
# hang off `check`: `check` is meant to stay a fast type check that can be
# run repeatedly on its own, and a gate that slows down every `check` gets
# bypassed in practice (e.g. by calling `cargo check` directly). It hangs
# off `clippy-tests`, the canonical verification command before a
# commit/PR — an extra run there is acceptable, and that is exactly where a
# red gate must not be missed anymore. `gates` stays callable on its own as
# well, because a gate you have to call separately does not get called — it
# also has to run in normal operation.

# Use the user-specific Rust toolchain even when `cargo` is not on PATH
# (e.g. in slim shells/GUI launches). On systems without a rustup fallback
# the normal PATH lookup still applies; `make CARGO=…` explicitly overrides
# both.
CARGO ?= $(if $(wildcard $(HOME)/.cargo/bin/cargo),$(HOME)/.cargo/bin/cargo,cargo)
CARGO_OUTPUT = $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),target)

# Install prefix. BINDIR defaults to ~/.local/bin (no root required);
# PREFIX=/some/prefix, if given, is honored as $(PREFIX)/bin unless BINDIR
# is set explicitly. BINDIR always wins over PREFIX.
PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin

.PHONY: release-apk help clippy-tests clippy tests fmt check build install uninstall service gates \
	dod-build dod-install dod-enable dod-uninstall release release-publish publish-cli-update site site-check

.DEFAULT_GOAL := help

## List available targets with a short description (default goal).
help:
	@echo "HARW — available targets:"
	@awk 'BEGIN {FS = ":.*?## "} /^[a-zA-Z0-9_-]+:.*?## / {printf "  %-18s %s\n", $$1, $$2}' $(MAKEFILE_LIST)
	@echo ""
	@echo "Variables: CARGO, PREFIX, BINDIR (default $(HOME)/.local/bin), HARW_FEATURES (Linux default: linux-product)"

clippy-tests: ## Canonical verification: clippy (incl. tests, -D warnings) + test suite + gates
	$(CARGO) clippy --workspace --all-targets --all-features -- -D warnings
	$(CARGO) test --workspace --all-features
	$(MAKE) gates

gates: ## Dependency-graph, privilege and warden structure gates (xtask gates)
	$(CARGO) run -q -p xtask -- gates

clippy: ## Clippy only (incl. test targets), warnings as errors
	$(CARGO) clippy --workspace --all-targets --all-features -- -D warnings

tests: ## Test suite only
	$(CARGO) test --workspace --all-features

fmt: ## Format check without changing anything
	$(CARGO) fmt --all --check

check: ## Fast type check of the whole workspace
	$(CARGO) check --workspace --all-features

# killer needs Linux procfs and pidfd (compile_error! elsewhere). Termux on
# Android reports `uname -o` = Android and builds harw + the runner only.
# harw-job-exec is the job sandbox trampoline (Landlock, cgroup join,
# rlimits; PL-97 E1). The job runtime looks for it next to the running
# harw, so it is built and installed next to harw; it only works on Linux.
HOST_OS := $(shell uname -s)
HOST_IS_ANDROID := $(filter Android,$(shell uname -o 2>/dev/null))
HOST_IS_LINUX := $(if $(HOST_IS_ANDROID),,$(filter Linux,$(HOST_OS)))
LINUX_HELPERS := killer harw-job-exec harw-cloud-files
LINUX_HELPER_PACKAGES := harw-killer harw-job-exec harw-cloud-files

comma := ,
space := $() $()
features = $(strip $(subst $(comma),$(space),$(1)))
feature_flags = $(if $(1),--features $(subst $(space),$(comma),$(addprefix harw-cli/,$(1))))
# Make cannot see that linux-agent-channels contains linux-product.
has_terminal = $(filter linux-product linux-agent-channels onion-terminal,$(1))
has_command = $(filter linux-product linux-agent-channels onion-operator-command onion-fleet-process,$(1))
launchers = $(if $(call has_terminal,$(1)),harw-terminal-launcher) $(if $(call has_command,$(1)),harw-operator-command-launcher)
linux_packages = $(LINUX_HELPER_PACKAGES) $(if $(strip $(call launchers,$(1))),harw-terminal)
linux_custom_layout = linux-custom$(if $(call has_terminal,$(1)),-terminal)$(if $(call has_command,$(1)),-command)
linux_product_layout = $(if $(filter-out linux-product,$(1)),$(call linux_custom_layout,$(1)),linux-product)
linux_release_layout = $(if $(1),$(if $(filter-out linux-agent-channels,$(1)),$(call linux_product_layout,$(1)),linux-agent-channels),linux-minimal)

# Preserve explicitly empty HARW_FEATURES and RELEASE_FEATURES.
HARW_FEATURES ?= $(if $(HOST_IS_LINUX),linux-product)
HOST_FEATURES = $(call features,$(HARW_FEATURES))
HOST_BINS = harw $(if $(HOST_IS_LINUX),$(LINUX_HELPERS) $(call launchers,$(HOST_FEATURES)))
HOST_PACKAGES = harw-cli $(if $(HOST_IS_LINUX),$(call linux_packages,$(HOST_FEATURES)))

build: ## Release-build harw (HARW_FEATURES, Linux default linux-product), its helpers and the agent runner
	$(CARGO) build --release $(addprefix -p ,$(HOST_PACKAGES)) $(addprefix --bin ,$(HOST_BINS)) $(call feature_flags,$(HOST_FEATURES))
	$(CARGO) build --profile release-runner --bin harw-agent-runner

# HARW_HOME follows the same default the Rust side uses (harw-home::paths,
# `HARW_HOME` env override, else `~/.harw`) — kept in sync by hand since Make
# cannot call into that crate without invoking cargo. `?=` already leaves an
# inherited `HARW_HOME` environment variable untouched.
HARW_HOME ?= $(HOME)/.harw

# Host target triple, read from `rustc -vV` (not `cargo`) at install time —
# see `docs/adr/0001-agent-compiler.md`: this runs once per install,
# never inside an agent's build, so it does not fall under the
# subagents-never-build rule above.
HARW_HOST_TARGET = $(shell rustc -vV | sed -n 's/^host: //p')

# Workspace version, read straight from the root Cargo.toml's
# `[workspace.package]` table (the same value `harw-agent-compiler`'s
# `HARW_VERSION` embeds via `CARGO_PKG_VERSION`), so Make needs no cargo
# subprocess to know it.
HARW_VERSION = $(shell awk -F'"' '/^version = /{print $$2; exit}' Cargo.toml)

release-apk: ## Build the Android app, bump the version (VERSION=x.y.z to pin) and push a changed APK to the update channel
	mobile/scripts/release-apk $(if $(VERSION),--version $(VERSION)) $(if $(NOTES),--notes "$(NOTES)") $(RELEASE_ARGS)

install: build ## Install harw, Linux helpers and the agent runner into BINDIR (default ~/.local/bin)
	@set -e; for binary in $(HOST_BINS); do \
		install -Dm755 "$(CARGO_OUTPUT)/release/$$binary" "$(BINDIR)/$$binary"; \
	done
	install -Dm755 "$(CARGO_OUTPUT)/release-runner/harw-agent-runner" "$(BINDIR)/harw-agent-runner"
	install -Dm755 "$(CARGO_OUTPUT)/release-runner/harw-agent-runner" \
		"$(HARW_HOME)/bin/.runners/$(HARW_HOST_TARGET)/$(HARW_VERSION)/harw-agent-runner"
	@echo "Installed into $(BINDIR): $(strip $(HOST_BINS)) harw-agent-runner"
	@echo "Runner copy: $(HARW_HOME)/bin/.runners/$(HARW_HOST_TARGET)/$(HARW_VERSION)/harw-agent-runner"
	@case ":$$PATH:" in \
		*":$(BINDIR):"*) ;; \
		*) echo "Hint: $(BINDIR) is not on your PATH. Add e.g. 'export PATH=\"$(BINDIR):\$$PATH\"' to your shell profile." ;; \
	esac
	"$(BINDIR)/harw" agent install-record --source-dir "$(CURDIR)" --bindir "$(BINDIR)"
	"$(BINDIR)/harw" agent auto-build-uia || true

# Release tarballs in the layout `harw update` and `install.sh --binary` read
# (scripts/package-release.sh). RELEASE_TARGET defaults to the host;
# another target needs its Rust target and linker installed (or run the
# same two builds under `cross`).
RELEASE_TARGET ?= $(HARW_HOST_TARGET)
RELEASE_TAG ?= v$(HARW_VERSION)
DIST ?= dist

# A cross build follows its target. The archive layout records which
# launcher binaries the target's CLI features need.
RELEASE_IS_ANDROID = $(findstring android,$(RELEASE_TARGET))
RELEASE_IS_LINUX = $(if $(RELEASE_IS_ANDROID),,$(findstring -linux-,$(RELEASE_TARGET)))
RELEASE_FEATURES ?= $(if $(RELEASE_IS_LINUX),linux-product)
TARGET_FEATURES = $(call features,$(RELEASE_FEATURES))
RELEASE_BINS = harw $(if $(RELEASE_IS_LINUX),$(LINUX_HELPERS) $(call launchers,$(TARGET_FEATURES)))
RELEASE_PACKAGES = harw-cli $(if $(RELEASE_IS_LINUX),$(call linux_packages,$(TARGET_FEATURES)))
RELEASE_LAYOUT = $(if $(RELEASE_IS_ANDROID),android,$(call linux_release_layout,$(TARGET_FEATURES)))

release: ## Build and package a release tarball + SHA256SUMS into $(DIST)/ (RELEASE_TARGET, RELEASE_TAG)
	$(if $(or $(RELEASE_IS_LINUX),$(RELEASE_IS_ANDROID)),,$(error release packaging supports Linux and Android targets))
	$(CARGO) build --release --locked $(addprefix -p ,$(RELEASE_PACKAGES)) $(addprefix --bin ,$(RELEASE_BINS)) $(call feature_flags,$(TARGET_FEATURES)) --target $(RELEASE_TARGET)
	$(CARGO) build --profile release-runner --locked -p harw-agent-runner --target $(RELEASE_TARGET)
	CARGO_TARGET_DIR="$(CARGO_OUTPUT)" scripts/package-release.sh "$(RELEASE_TAG)" "$(RELEASE_TARGET)" "$(DIST)" "$(RELEASE_LAYOUT)"

release-publish: ## Refuse unverified publication; use the guarded Release workflow
	@echo "Publication disabled here: use Release workflow_dispatch with publish=true and exact-commit CI evidence." >&2
	@exit 1

# Channel of publish-cli-update; stable must be named explicitly.
CHANNEL ?= beta

publish-cli-update: ## Publish the $(DIST) archives of RELEASE_TAG to the CLI update channel (CHANNEL=beta|stable, NOTES; builds nothing)
	python3 -I scripts/publish-cli-update --channel "$(CHANNEL)" $(if $(NOTES),--notes="$(NOTES)") "$(RELEASE_TAG)" "$(DIST)"

uninstall: ## Remove harw and its helpers from BINDIR, plus the regenerable agent-build cache
	rm -f $(addprefix $(BINDIR)/,harw $(LINUX_HELPERS) $(call launchers,linux-product) harw-agent-runner)
	rm -rf "$${HARW_HOME:-$$HOME/.harw}/cache/agent-builds"
	rm -f "$${HARW_HOME:-$$HOME/.harw}/install.toml"
	@echo "Removed Harwness executables from $(BINDIR) and the agent-build cache"

service: install ## Install and enable the user systemd services, incl. the gateway
	$(BINDIR)/harw service install
	@echo "Harw services installed and enabled."

dod-build: ## DoD: build the system package (host binaries + eBPF artifacts)
	$(MAKE) -C harw-dod build

dod-install: ## DoD: install the system package onto the host (root; see docs/setup/dod.md)
	$(MAKE) -C harw-dod install

dod-enable: ## DoD: explicitly validate config and enable observation
	$(MAKE) -C harw-dod enable

dod-uninstall: ## DoD: stop/disable all DoD units, remove manifest-owned files (config/state/logs preserved; re-enable opt-ins after reinstall)
	$(MAKE) -C harw-dod uninstall

site: ## Website: build site/dist from site/src
	python3 -I site/build_content.py

site-check: site ## Website: build and validate site/dist
	python3 -I site/validate_site.py
