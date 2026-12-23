default: build

.PHONY: api-docs check-api-docs all build build-docker test wasm check-wasm clippy clippy-fix fmt fmt-check lint audit ci clean help wasm-opt

CLIPPY_FLAGS ?= -D warnings

# ─── WASM size / gas optimization ─────────────────────────────────────────
# Binaryen's wasm-opt runs post-link optimization passes over the compiled
# module: dead-code elimination, function inlining, constant folding, and
# aggressive size reduction (-Oz). This typically shrinks Soroban
# contracts by 10–30% and lowers gas by removing dead code paths.
# Set WASM_OPT= to disable, or point it at a custom binary.
WASM_OPT ?= wasm-opt
WASM_OPT_FLAGS ?= -Oz --strip-dwarf --strip-debug --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int

# Explicit release-profile environment variables. These mirror
# [profile.release] in Cargo.toml and guarantee optimal codegen settings
# (size-optimized, single codegen unit, fat LTO, stripped) even if the
# profile table is edited later.
export CARGO_PROFILE_RELEASE_OPT_LEVEL := z
export CARGO_PROFILE_RELEASE_LTO := true
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS := 1
export CARGO_PROFILE_RELEASE_DEBUG := 0
export CARGO_PROFILE_RELEASE_STRIP := symbols
export CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS := false
export CARGO_PROFILE_RELEASE_PANIC := abort
export CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS := true

WASM_PATH = target/wasm32-unknown-unknown/release/proof_of_heart.wasm

all: lint test

build:
	stellar contract build
	@$(MAKE) wasm-opt

# Reproducible WASM (#1629).
# CI compiles with dtolnay/rust-toolchain@stable (the channel in
# rust-toolchain.toml), then runs `make wasm-opt`. Published
# stellar/rs-soroban-sdk tags stop at 22.0.0 and freeze an older
# toolchain, so they do not match soroban-sdk =22.0.11 or the CI job.
# rust:1-bookworm tracks the same stable channel. Stellar CLI is not on
# the compile path: CI calls it only after the .wasm exists. This target
# runs `make wasm` (release cargo build + wasm-opt -Oz), which is the
# artifact CI uploads.
RUST_BUILD_IMAGE ?= rust:1-bookworm

build-docker:
	docker run --rm \
		-v "$(CURDIR)":/workspace \
		-w /workspace \
		-e CI=true \
		$(RUST_BUILD_IMAGE) \
		bash -lc 'apt-get update && apt-get install -y --no-install-recommends binaryen make && rustup target add wasm32-unknown-unknown && make wasm'

test:
	cargo test --features testutils

wasm:
	cargo build --target wasm32-unknown-unknown --release
	@$(MAKE) wasm-opt

# Post-process the compiled WASM with Binaryen's wasm-opt. Runs
# automatically after `make wasm`; can also be invoked standalone.
# Local builds warn and skip when Binaryen is missing. CI sets CI=true
# and must fail instead, otherwise the size baseline is checked against
# an unoptimized module (#1634).
wasm-opt:
	@if command -v $(WASM_OPT) >/dev/null 2>&1; then \
		echo "Optimizing WASM with $(WASM_OPT) $(WASM_OPT_FLAGS)..."; \
		$(WASM_OPT) $(WASM_OPT_FLAGS) $(WASM_PATH) -o $(WASM_PATH).tmp; \
		mv $(WASM_PATH).tmp $(WASM_PATH); \
		echo "WASM optimized: $$(wc -c < $(WASM_PATH)) bytes"; \
	elif [ "$${CI:-}" = "true" ]; then \
		echo "::error::wasm-opt is required in CI. Install Binaryen (apt-get install binaryen, or brew install binaryen)."; \
		exit 1; \
	else \
		echo "::warning::wasm-opt not found; skipping WASM optimization."; \
		echo "  Install via: brew install binaryen"; \
	fi

api-docs:
	python3 scripts/gen-api-docs.py

check-api-docs:
	python3 scripts/gen-api-docs.py --check

check-wasm: wasm
	./scripts/check-wasm.sh

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

# Zero-warning policy (#1259): any clippy warning fails the build.
clippy:
	cargo clippy --all-targets --features testutils -- $(CLIPPY_FLAGS)

# Auto-fix clippy suggestions locally; always review the diff before committing.
clippy-fix:
	cargo clippy --all-targets --features testutils --fix --allow-dirty --allow-staged

lint: fmt-check clippy

# Issue #1217: run cargo audit for known dependency vulnerabilities.
audit:
	cargo audit --ignore RUSTSEC-2026-0009 --ignore RUSTSEC-2025-0001 --ignore RUSTSEC-2025-0056 --ignore RUSTSEC-2024-0436 --ignore RUSTSEC-2026-0097 --ignore RUSTSEC-2026-0387 --ignore RUSTSEC-2026-0620 --ignore RUSTSEC-2026-0649 --ignore RUSTSEC-2026-0650 --ignore RUSTSEC-2026-0659

ci: lint test check-wasm

clean:
	cargo clean

help:
	@echo "Available targets:"
	@echo "  build        - Build the Stellar contract WASM (wasm-opt runs after)"
	@echo "  build-docker - Build via Docker (reproducible)"
	@echo "  test         - Run unit tests"
	@echo "  wasm         - Compile to wasm32-unknown-unknown"
	@echo "  check-wasm   - Build and validate WASM output"
	@echo "  fmt          - Format code with cargo fmt"
	@echo "  fmt-check    - Check formatting without modifying"
	@echo "  clippy       - Run clippy with zero-warning policy"
	@echo "  clippy-fix   - Auto-fix clippy suggestions"
	@echo "  lint         - Run fmt-check + clippy"
	@echo "  audit        - Run cargo audit for dependency vulnerabilities"
	@echo "  ci           - Run full CI pipeline (lint + test + check-wasm)"
	@echo "  clean        - Remove build artifacts"
	@echo "  help         - Show this help message"
