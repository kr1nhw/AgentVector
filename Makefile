SHELL := /bin/bash
ROOTDIR := $(realpath .)
RUST_SRCDIR := $(ROOTDIR)/agentvec
EXTENSION := agentvec

PG_CONFIG ?= $(shell which pg_config)
PG_VERSION ?= $(shell $(PG_CONFIG) --version | awk -F'[ .]' '{print $$2}')
PGRX_HOME ?= ${HOME}/.pgrx
PGRX_VERSION ?= $(shell sed -n 's/^pgrx = "=\(.*\)"/\1/p' agentvec/Cargo.toml)
PG_DATA := ${PGRX_HOME}/data-${PG_VERSION}

$(info PostgreSQL $(PG_VERSION) from $(PG_CONFIG); pgrx $(PGRX_VERSION))

.PHONY: build
build: ## Type-check the extension for the pg_config on PATH
	cd $(RUST_SRCDIR) && cargo build --no-default-features --features pg$(PG_VERSION)

.PHONY: check
check: ## clippy across all targets
	cd $(RUST_SRCDIR) && cargo clippy --all-targets --no-default-features \
		--features "pg_test pg$(PG_VERSION)" -- -D warnings

.PHONY: format
format: ## rustfmt the crate
	cd $(RUST_SRCDIR) && cargo fmt --all

.PHONY: init-pgrx
init-pgrx: $(PG_DATA)
$(PG_DATA):
	cd $(RUST_SRCDIR) && cargo pgrx init --pg$(PG_VERSION)=$(PG_CONFIG)

.PHONY: install
install: init-pgrx ## Install a debug build into the PostgreSQL on PATH
	cd $(RUST_SRCDIR) && cargo pgrx install --no-default-features --features pg$(PG_VERSION)

.PHONY: install-release
install-release: init-pgrx ## Install a release build into the PostgreSQL on PATH
	cd $(RUST_SRCDIR) && cargo pgrx install --release --no-default-features --features pg$(PG_VERSION)

.PHONY: package
package: init-pgrx ## Write installable artifacts under target/release/
	cd $(RUST_SRCDIR) && cargo pgrx package --no-default-features --features pg$(PG_VERSION)

.PHONY: test
test: ## Run the pgrx test suite (RUST_TEST_THREADS=1 is required)
	cd $(RUST_SRCDIR) && RUST_TEST_THREADS=1 cargo pgrx test \
		--no-default-features --features "pg_test pg$(PG_VERSION)" -- pg$(PG_VERSION)

.PHONY: test-unit
test-unit: ## Run the pure-Rust unit tests (no server)
	cd $(RUST_SRCDIR) && cargo test --lib --no-default-features --features pg$(PG_VERSION)

.PHONY: test-gates
test-gates: ## Run the end-to-end SQL acceptance/adversarial suite
	PSQL=$(shell which psql) PG_CTL=$(shell which pg_ctl) PG_RUN_AS=$(shell whoami) \
		bash tests/agentvec_audit_gates.sh

.PHONY: shellcheck
shellcheck: ## Lint the shell scripts
	find . -name '*.sh' -not -path './target/*' -exec shellcheck '{}' +

.PHONY: help
help:
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-16s\033[0m %s\n", $$1, $$2}'
