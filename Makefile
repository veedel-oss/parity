# The checks and builds of CI (.github/workflows/ci.yml, and e2e.yml for
# tests/e2e) with the same commands; change both together. `make help` lists
# the targets.

SHELL := bash
.SHELLFLAGS := -euo pipefail -c
.DEFAULT_GOAL := help

TARGET := x86_64-unknown-linux-musl
RELEASE := target/$(TARGET)/release
BINS := $(RELEASE)/parity $(RELEASE)/parity-collect
SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct)

# $(call each,PATTERN) COMMAND: COMMAND on the files matching PATTERN, also
# uncommitted ones.
each = git ls-files -z --cached --others --exclude-standard '$(1)' | xargs -0 -r

DOCKERFILES := :(glob)**/Dockerfile

# Cargo tools in the version pinned in tests/tools/Cargo.toml, installed into
# target/tools: $(call install,NAME[,OPTIONS of cargo install]) as a recipe
# line, then $(call tool,NAME).
tool_version = $(shell sed -n 's/^$(1) = "=\([0-9.]*\)"$$/\1/p' tests/tools/Cargo.toml)
tool = target/tools/$(1)-$(call tool_version,$(1))/bin/$(1)
install = @[[ -n "$(call tool_version,$(1))" ]] || \
		{ echo "error: tests/tools/Cargo.toml must pin $(1) to an exact version" >&2; exit 1; }; \
	[[ -x $(call tool,$(1)) ]] || cargo install --locked --quiet $(2) \
		--root target/tools/$(1)-$(call tool_version,$(1)) $(1)@$(call tool_version,$(1))
JOBS ?= 4
FUZZ_TIME ?= 60
# Installs or updates the nightly; offline, the installed one stays.
nightly = rustup toolchain install nightly --profile minimal || rustup run nightly rustc --version

.PHONY: help fmt lint lint-rust lint-shell lint-docker lint-deps deny \
	build test static copyright build-deb e2e gitignore-comparison mutants fuzz check clean

help: ## List the targets
	@awk 'BEGIN { FS = ":.*## " } /^[a-z0-9-]+:.*## / { printf "  %-20s %s\n", $$1, $$2 }' \
		$(MAKEFILE_LIST)

fmt: ## Format the Rust code
	cargo fmt --all
	cargo fmt --manifest-path fuzz/Cargo.toml
	cargo fmt --manifest-path tests/e2e/Cargo.toml
	cargo fmt --manifest-path tests/gitignore-comparison/Cargo.toml

lint: lint-rust lint-shell lint-docker lint-deps deny ## Run all lint checks

lint-rust: ## Check the Rust formatting, run clippy
	cargo fmt --all --check
	cargo fmt --manifest-path fuzz/Cargo.toml --check
	cargo fmt --manifest-path tests/e2e/Cargo.toml --check
	cargo fmt --manifest-path tests/gitignore-comparison/Cargo.toml --check
	cargo clippy --workspace --all-targets --locked -- -D warnings
	cargo clippy --manifest-path tests/e2e/Cargo.toml --all-targets --locked -- -D warnings
	cargo clippy --manifest-path tests/gitignore-comparison/Cargo.toml --all-targets --locked -- -D warnings

lint-shell: ## Run shellcheck on every *.sh file
	$(call each,*.sh) shellcheck

lint-docker: ## Run hadolint on every Dockerfile
	$(call each,$(DOCKERFILES)) hadolint

lint-deps: copyright ## Check the crate boundaries and the copyright files of the Debian packages
	@for pair in 'parity-collect parity-analyze' 'parity-analyze parity-collect' 'parity parity-collect'; do \
		read -r crate other <<<"$$pair"; \
		deps=$$(cargo tree --locked -p "$$crate" -e normal,build,dev --target all --prefix none); \
		if grep -q "^$$other " <<<"$$deps"; then \
			echo "error: $$crate must not depend on $$other" >&2; \
			exit 1; \
		fi; \
	done

build: ## Build all targets of the workspace (development build)
	cargo build --workspace --all-targets --locked

test: ## Run the workspace tests
	cargo test --workspace --locked

# Each binary on its own: docs/maintaining.md, Static release builds.
static: ## Build the static release binaries and check them as CI does
	cargo build --release --locked --target $(TARGET) -p parity
	cargo build --release --locked --target $(TARGET) -p parity-collect
	@for bin in $(BINS); do \
		info=$$(file "$$bin"); \
		echo "$$info"; \
		if ! grep -q 'statically linked\|static-pie linked' <<<"$$info"; then \
			echo "error: $$bin is not statically linked" >&2; \
			exit 1; \
		fi; \
		size=$$(stat -c %s "$$bin"); \
		echo "size: $$size bytes"; \
		if (( size >= 5000000 )); then \
			echo "error: $$bin is not smaller than the limit of 5000000 bytes" >&2; \
			exit 1; \
		fi; \
		"$$bin" --version; \
	done

# Next to each binary, as <binary>.copyright: docs/maintaining.md, License
# notices. cargo-about has a binary only with the feature cli.
copyright: ## Generate the copyright files of the Debian packages, checked against cargo tree
	$(call install,cargo-about,--features cli)
	mkdir -p $(RELEASE)
	for package in parity parity-collect; do \
		CARGO_ABOUT=$(call tool,cargo-about) packaging/deb/copyright.sh "$$package" "$(RELEASE)/$$package.copyright"; \
	done

# Only build.sh runs in the container. It has no git, so the commit time is
# passed in.
build-deb: static copyright ## Build the Debian packages in target/, with dpkg-deb from docker
	docker build -q -t parity-deb packaging/deb >/dev/null
	for bin in $(BINS); do \
		docker run --rm --network none --user "$$(id -u):$$(id -g)" \
			-v "$(CURDIR):/src:ro" -v "$(CURDIR)/target:/src/target" -w /src \
			-e "SOURCE_DATE_EPOCH=$(SOURCE_DATE_EPOCH)" \
			parity-deb packaging/deb/build.sh "$$bin" "$$bin.copyright" target; \
	done

# What the runs share is built once, as in e2e.yml; the workspace tests here, so that each run's build of them finds nothing to do.
e2e: copyright ## Run the e2e tests on VMs, for all OSes at the same time or for OS, only those whose name contains FILTER (make e2e OS=debian-10 FILTER=reports)
	cargo build --release --locked --target $(TARGET) -p parity
	cargo build --release --locked --target $(TARGET) -p parity-collect
	cargo test --workspace --locked --target $(TARGET) --no-run
	cargo test --locked --manifest-path tests/e2e/Cargo.toml --no-run
	docker build -q -t parity-vm-runner tests/e2e >/dev/null
	PARITY_E2E_BIN=$(RELEASE)/parity PARITY_E2E_COLLECT_BIN=$(RELEASE)/parity-collect PARITY_E2E_IMAGE=parity-vm-runner \
		FILTER='$(FILTER)' tests/e2e/run.sh $(OS)

gitignore-comparison: ## Compare the pattern matcher with git check-ignore
	cargo test --locked --manifest-path tests/gitignore-comparison/Cargo.toml

deny: ## Check the dependencies for advisories, licenses, duplicates and sources
	$(call install,cargo-deny)
	$(call tool,cargo-deny) --locked check
	$(call tool,cargo-deny) --manifest-path tests/e2e/Cargo.toml --config tests/e2e/deny.toml \
		--locked check advisories sources

# With the current nightly, as fuzz.
mutants: ## Run mutation testing over the workspace (make mutants JOBS=8)
	$(call install,cargo-mutants)
	$(nightly)
	RUSTUP_TOOLCHAIN=nightly $(call tool,cargo-mutants) mutants --workspace --jobs $(JOBS)

# libFuzzer needs a nightly.
fuzz: ## Run each fuzz target for FUZZ_TIME seconds (make fuzz FUZZ_TIME=600)
	$(call install,cargo-fuzz)
	$(nightly)
	@targets=$$($(call tool,cargo-fuzz) fuzz list); failed=; \
	tmp=$$(mktemp -d); trap 'rm -rf "$$tmp"' EXIT; \
	for t in $$targets; do \
		TMPDIR="$$tmp" RUSTUP_TOOLCHAIN=nightly $(call tool,cargo-fuzz) fuzz run "$$t" \
			-- -max_total_time=$(FUZZ_TIME) || failed="$$failed $$t"; \
	done; \
	if [[ -n "$$failed" ]]; then \
		echo "error: these fuzz targets failed:$$failed" >&2; \
		exit 1; \
	fi

# Prerequisites inherit the variable.
check: export CARGO_BUILD_WARNINGS := deny
check: lint build test static gitignore-comparison ## Run everything ci.yml runs

clean: ## Remove the build output
	cargo clean
