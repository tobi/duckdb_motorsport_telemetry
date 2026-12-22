#!/usr/bin/env bash
# Copy the built side modules to where the browser lab loads them from.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
for platform in wasm_eh wasm_mvp; do
  mkdir -p "$root/web/public/v1.5.4/$platform"
  cp "$root/build/wasm/$platform/motorsport_telemetry.duckdb_extension.wasm" \
    "$root/web/public/v1.5.4/$platform/"
done
