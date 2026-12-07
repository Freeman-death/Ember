#!/usr/bin/env bash
# pilot-p2.sh — run one disposable app end-to-end through Ember's P2
# workflow gate: design->build (snapshot) -> test -> independent review
# -> approve exact revision -> staging deploy + hash verify.
# Usage: EMBER_BIN=/path/to/ember ./scripts/pilot-p2.sh
# Artifacts live in a temp dir (printed at the end; keep with PILOT_KEEP=1).
set -euo pipefail

EMBER_BIN="${EMBER_BIN:-ember}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/ember-p2-pilot.XXXXXX")"
if [[ "${PILOT_KEEP:-0}" != "1" ]]; then
  trap 'rm -rf "$WORK"' EXIT
fi
APP="$WORK/app"
DATA="$WORK/data"
mkdir -p "$APP"
printf 'hello pilot\n' > "$APP/app.txt"
printf 'cat app.txt\n' > "$APP/test.sh"
export EMBER_DATA_DIR="$DATA"

echo "pilot workdir: $WORK"
echo "== create (design)"
OUT="$("$EMBER_BIN" workflow create --kind app --title "p2 pilot" --created-by builder-1)"
echo "$OUT"
RUN="$(printf '%s' "$OUT" | sed -n 's/.*run=\([^ ]*\).*/\1/p')"
test -n "$RUN"

echo "== snapshot (build artifact revision)"
OUT="$("$EMBER_BIN" workflow snapshot --run "$RUN" --source "$APP")"
echo "$OUT"
REV="$(printf '%s' "$OUT" | sed -n 's/.*revision=\([^ ]*\).*/\1/p')"
test -n "$REV"

echo "== test (evidence)"
"$EMBER_BIN" workflow test --run "$RUN" --command "sh test.sh"

echo "== review (independent)"
"$EMBER_BIN" workflow review --run "$RUN" --reviewer reviewer-9 --verdict pass --summary "matches brief"

echo "== approve exact revision (staging only)"
"$EMBER_BIN" workflow approve --run "$RUN" --action staging_deploy --revision "$REV" --approver operator

echo "== promote to staging + verify read-back"
"$EMBER_BIN" workflow promote --run "$RUN"
"$EMBER_BIN" workflow verify-staging --run "$RUN"

echo "== status"
"$EMBER_BIN" workflow status --run "$RUN"

test "$(cat "$DATA/workflow/staging/$RUN/app.txt")" = "hello pilot"
echo "PILOT PASS run=$RUN revision=$REV"
