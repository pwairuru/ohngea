#!/usr/bin/env bash
# Live BCore stack wrapper: boot self-contained compose, wait, run B suite.
#
# Usage (from repo root):
#   bash rust/tests/live_fs_B.sh [-- <extra cargo-test args>]
#
# What it does:
#   1. `docker compose -f rust/live-compose.yml up -d --build db rust-api freeswitch`
#   2. Waits for Postgres healthy, `rust-api` /health on the host port,
#      and ESL reachable on 127.0.0.1:8022.
#   3. Runs the live B suite (#[ignore], loud-fail when ESL is down):
#        FS_ESL_HOST=127.0.0.1 FS_ESL_PORT=8022 \
#          cargo test -p pbx-api --test live_fs_B_test -- --ignored
#
# Host env knobs: RUST_API_PORT (default 8001), LAN_IP (FreeSWITCH
# ext-sip-ip), FS_JWT_SECRET (strong secret for shared environments).
# The stack is disposable: `docker compose -f rust/live-compose.yml down -v`
# wipes the live-B Postgres volume. Never point this at prod.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

API_PORT="${RUST_API_PORT:-8001}"
ESL_HOST="127.0.0.1"
ESL_PORT="8022"

echo "=== live-B: compose up ==="
docker compose -f rust/live-compose.yml up -d --build db rust-api freeswitch

echo "=== live-B: wait for db healthy ==="
DB_CID="$(docker compose -f rust/live-compose.yml ps -q db)"
for _ in $(seq 1 60); do
  if [ "$(docker inspect -f '{{.State.Health.Status}}' "$DB_CID" 2>/dev/null || echo starting)" = "healthy" ]; then
    echo "db healthy"
    break
  fi
  sleep 2
done
[ "$(docker inspect -f '{{.State.Health.Status}}' "$DB_CID" 2>/dev/null || echo starting)" = "healthy" ] || {
  echo "FAIL: db never became healthy"
  docker compose -f rust/live-compose.yml ps
  docker compose -f rust/live-compose.yml logs --tail=30 db
  exit 1
}

echo "=== live-B: wait for rust-api /health on :$API_PORT ==="
for _ in $(seq 1 60); do
  if curl -sf "http://127.0.0.1:$API_PORT/health" >/dev/null 2>&1; then
    echo "api up"
    break
  fi
  sleep 3
done
curl -sf "http://127.0.0.1:$API_PORT/health" || {
  echo "FAIL: rust-api never answered /health on :$API_PORT"
  docker compose -f rust/live-compose.yml ps
  docker compose -f rust/live-compose.yml logs --tail=30 rust-api
  exit 1
}

echo "=== live-B: wait for ESL $ESL_HOST:$ESL_PORT ==="
for _ in $(seq 1 60); do
  if python3 -c "import socket; s=socket.create_connection(('$ESL_HOST',$ESL_PORT),timeout=2); s.close()" 2>/dev/null; then
    echo "esl reachable"
    break
  fi
  sleep 3
done
python3 -c "import socket; s=socket.create_connection(('$ESL_HOST',$ESL_PORT),timeout=5); s.close()" || {
  echo "FAIL: ESL $ESL_HOST:$ESL_PORT unreachable (is freeswitch RUNNING? check 'docker compose -f rust/live-compose.yml ps' and fs_cli)."
  exit 1
}

echo "=== live-B: run B suite ==="
cd rust
FS_ESL_HOST="$ESL_HOST" FS_ESL_PORT="$ESL_PORT" \
  cargo test -p pbx-api --test live_fs_B_test -- --ignored "$@"
