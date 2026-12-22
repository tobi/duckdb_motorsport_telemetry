# Run inside `nix develop` (direnv loads it through .envrc). The Makefile stays:
# DuckDB's Community Extensions build drives it, and some recipes wrap it.

set shell := ["bash", "-euo", "pipefail", "-c"]

default: build

# Interactive loop: the browser telemetry lab with the Wasm extension.
dev: build-wasm web-deps
    scripts/stage_wasm.sh
    cd web && bun run dev

# Release builds: the native extension (Nix) and the browser lab.
build: build-native build-web

# result/motorsport_telemetry.duckdb_extension
build-native:
    nix build .#default

# build/wasm/{wasm_eh,wasm_mvp}: the frozen API-v1 browser adapter, from the cache.
build-wasm:
    mkdir -p build
    rm -rf build/wasm
    cp -rL "$(nix build .#wasm-extension --no-link --print-out-paths)" build/wasm
    chmod -R u+w build/wasm

# dist/: the release extension for linux_amd64, linux_arm64 or osx_arm64.
dist platform:
    nix develop .#dist --command scripts/dist_native.sh {{platform}}

# web/dist
build-web: build-wasm web-deps
    scripts/stage_wasm.sh
    cd web && bun run build

web-deps:
    cd web && bun install --frozen-lockfile

# Static checks only.
check: web-deps
    nixfmt --check flake.nix nix/*.nix
    cargo fmt --all --check
    cargo fmt --manifest-path wasm-extension/Cargo.toml --check
    cargo clippy --workspace --all-targets -- -D warnings
    uv run --no-project scripts/sync_version.py --check
    actionlint
    cd web && bunx tsc --noEmit

# Runtime tests: Rust, SQL in DuckDB 2.0, the Community runner and the browser lab.
test: test-rust test-sql test-community test-web

test-rust:
    cargo test --workspace --all-targets
    cargo test --workspace --doc

# tests/integration.sh and tests/api_v2.sh against a fresh release build.
test-sql: submodules
    LD_LIBRARY_PATH="${PYPI_LIBRARY_PATH:-}" make integration-test

# The Makefile's build, as Community Extensions makes it: test/sql with its
# runner (needs PyPI), then the SQL suites against that same extension. The
# fixture helper is built on the release dependencies, with the Makefile's env.
test-community: submodules
    LD_LIBRARY_PATH="${PYPI_LIBRARY_PATH:-}" make configure release
    LD_LIBRARY_PATH="${PYPI_LIBRARY_PATH:-}" make SKIP_TESTS=0 test_release
    DUCKDB_EXTENSION_NAME=motorsport_telemetry DUCKDB_EXTENSION_MIN_DUCKDB_VERSION=v2.0.0 \
        cargo build --release -p duckdb-motorsport-telemetry --example generate_recording
    EXTENSION="$PWD/build/release/motorsport_telemetry.duckdb_extension" \
        RECORDING_HELPER="$PWD/target/release/examples/generate_recording" tests/integration.sh
    EXTENSION="$PWD/build/release/motorsport_telemetry.duckdb_extension" tests/api_v2.sh

# Build the Wasm extension and the lab, then parse recordings in Chromium.
test-web: build-web
    scripts/smoke_web.sh

[private]
submodules:
    test -f extension-ci-tools/makefiles/c_api_extensions/base.Makefile || git submodule update --init

# Web and docs edits must not rebuild the native extension.
test-cache-boundaries:
    bun scripts/nix_build_graph_test.ts

# The local pre-push gate.
verify: check test test-cache-boundaries

# What GitHub Actions runs. Every gate in check and test is also a flake check,
# except test-community (it needs PyPI), which CI runs as a job of its own.
ci: test-cache-boundaries nix-check build

nix-check:
    nix flake check --keep-going

# Format sources in place and refresh baseline.lock.
format: && lock
    cargo fmt --all
    cargo fmt --manifest-path wasm-extension/Cargo.toml
    nixfmt flake.nix nix/*.nix

# Refresh baseline.lock after changing Cargo.toml, features or Cargo.lock.
lock:
    baseline-lock Cargo.toml
