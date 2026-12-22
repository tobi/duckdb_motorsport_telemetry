#!/usr/bin/env bash
# Serve the built browser lab and drive it with headless Chromium.
set -euo pipefail

cd "$(cd "$(dirname "$0")/.." && pwd)/web"
port=${PORT:-4173}
node node_modules/vite/bin/vite.js preview --host 127.0.0.1 --port "$port" --strictPort &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT
for _ in $(seq 50); do
  # A dead server means the port is taken: don't test someone else's page.
  kill -0 "$server"
  if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then break; fi
  sleep 0.2
done
TEST_URL="http://127.0.0.1:$port/duckdb_motorsport_telemetry/" node tests/smoke.mjs
