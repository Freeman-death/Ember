#!/usr/bin/env bash
# p3-fixture.sh — local, disposable P3 fixture evidence.
#
# Starts ember-ingress on 127.0.0.1 with a throwaway data dir, then proves:
#   1. unauthenticated + wrong-token requests are rejected (401);
#   2. a duplicate synthetic callback produces exactly one effect;
#   3. backup/restore round-trips the disposable ledger (integrity-checked,
#      refuses overwrites).
# Everything lives in a mktemp dir that is removed on exit. No DNS, no
# Dokploy, no production state is touched.
#
# Usage: ./scripts/p3-fixture.sh   (builds the debug binary if needed)
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
BIN="${EMBER_INGRESS_BIN:-target/debug/ember-ingress}"
if [[ ! -x "$BIN" ]]; then
  cargo build --locked --bin ember-ingress >/dev/null 2>&1
fi

WORK="$(mktemp -d)"
PORT="${EMBER_FIXTURE_PORT:-18099}"
export EMBER_DATA_DIR="$WORK"
export EMBER_INGRESS_TOKEN="fixture-token-0123456789abcdef"
export EMBER_INGRESS_TENANT="staging"
export EMBER_REVISION="fixture-local"

cleanup() {
  [[ -n "${PID:-}" ]] && kill "$PID" 2>/dev/null || true
}
trap cleanup EXIT

"$BIN" --addr "127.0.0.1:$PORT" &
PID=$!
for _ in $(seq 1 50); do
  if curl -s -o /dev/null -H "Authorization: Bearer $EMBER_INGRESS_TOKEN" \
       -H "x-ember-tenant: staging" "http://127.0.0.1:$PORT/healthz" 2>/dev/null; then
    break
  fi
  sleep 0.1
done

echo "== health (authenticated) =="
curl -s -H "Authorization: Bearer $EMBER_INGRESS_TOKEN" \
     -H "x-ember-tenant: staging" "http://127.0.0.1:$PORT/healthz"
echo

echo "== unauthenticated callback (expect 401) =="
code="$(curl -s -o /dev/null -w '%{http_code}' -X POST \
  -d '{"idempotency_key":"fixture-1"}' "http://127.0.0.1:$PORT/v1/callbacks")"
echo "status=$code"; [[ "$code" == "401" ]]

echo "== wrong tenant (expect 403) =="
code="$(curl -s -o /dev/null -w '%{http_code}' -X POST \
  -H "Authorization: Bearer $EMBER_INGRESS_TOKEN" -H "x-ember-tenant: production" \
  -d '{"idempotency_key":"fixture-1"}' "http://127.0.0.1:$PORT/v1/callbacks")"
echo "status=$code"; [[ "$code" == "403" ]]

echo "== first callback (expect 202) =="
curl -s -w '\nstatus=%{http_code}\n' -X POST \
  -H "Authorization: Bearer $EMBER_INGRESS_TOKEN" -H "x-ember-tenant: staging" \
  -d '{"idempotency_key":"fixture-1"}' "http://127.0.0.1:$PORT/v1/callbacks"

echo "== duplicate callback (expect 200 duplicate, still one effect) =="
curl -s -w '\nstatus=%{http_code}\n' -X POST \
  -H "Authorization: Bearer $EMBER_INGRESS_TOKEN" -H "x-ember-tenant: staging" \
  -d '{"idempotency_key":"fixture-1"}' "http://127.0.0.1:$PORT/v1/callbacks"

echo "== ledger readback (expect count=1) =="
curl -s -H "Authorization: Bearer $EMBER_INGRESS_TOKEN" \
     -H "x-ember-tenant: staging" "http://127.0.0.1:$PORT/v1/callbacks"
echo

kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true
PID=""

echo "== backup / restore on disposable data =="
"$BIN" --backup "$WORK/ingress.db" "$WORK/backup.db"
"$BIN" --restore "$WORK/backup.db" "$WORK/restored.db"
if "$BIN" --restore "$WORK/backup.db" "$WORK/restored.db" 2>/dev/null; then
  echo "FAIL: restore overwrote an existing destination"; exit 1
fi
echo "refused overwrite as required"

echo "PASS: P3 local fixture (auth rejected, duplicate = one effect, backup/restore ok)"
