#!/usr/bin/env bash
# publish-pending.sh — the publisher worker. Consumes pending records written by
# watch.sh (build.sh) and publishes them through publish.sh. This is the only
# process that runs with a publish credential; it never builds and never reads
# source outside the built artifact directory.
#
# Fail-closed:
#   * does nothing unless EMBER_PUBLISH_ENABLED=1;
#   * does nothing without a scoped token;
#   * a record is removed only after publish.sh reports a successful publish.
#
# Usage: scripts/release/publish-pending.sh [--once|--loop]
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
. "${HERE}/lib.sh"

MODE="once"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --once|--loop) MODE="${1#--}"; shift ;;
    -h|--help) echo "Usage: publish-pending.sh [--once|--loop]"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done
: "${EMBER_PUBLISH_INTERVAL:=300}"

PENDING_DIR="${EMBER_STATE_DIR}/pending"
PUBLISH_LOCK="${EMBER_STATE_DIR}/publish.lock"

run_once() {
  if [ "${EMBER_PUBLISH_ENABLED}" != "1" ]; then
    log "Publishing disabled (EMBER_PUBLISH_ENABLED!=1); publisher idle (fail closed)"
    return 0
  fi
  if ! read_publish_token >/dev/null 2>&1; then
    log "No publish credential present; publisher idle (fail closed)"
    return 0
  fi
  [ -d "$PENDING_DIR" ] || { log "no pending releases"; return 0; }

  # Serialise publishers so two runs cannot act on the same record.
  exec 8>"$PUBLISH_LOCK"
  if ! flock -n 8; then
    log "another publisher holds the lock; skipping (no-op)"
    return 0
  fi

  local any=0 f
  for f in "$PENDING_DIR"/*.pending; do
    [ -e "$f" ] || continue
    any=1
    local sha version channel src_dir
    sha="$(sed -n 's/^sha=//p' "$f")"
    version="$(sed -n 's/^version=//p' "$f")"
    channel="$(sed -n 's/^channel=//p' "$f")"
    src_dir="$(sed -n 's/^src_dir=//p' "$f")"
    log "Publishing pending ${version} (${channel}) sha=${sha}"
    set +e
    pub_args=(--sha "$sha" --version "$version" --channel "$channel" --dist-dir "$EMBER_DIST_DIR")
    # Pass the built checkout through when it is visible to the publisher so
    # publish.sh can verify/create the tag at the built SHA (never move tags).
    [ -n "$src_dir" ] && [ -d "$src_dir/.git" ] && pub_args+=(--src-dir "$src_dir")
    "${HERE}/publish.sh" "${pub_args[@]}"
    rc=$?
    set -e
    case "$rc" in
      0) log "Published ${version}; clearing pending record"; rm -f "$f" ;;
      3) log "Stable ${version} still held pending approval; keeping record" ;;
      *) warn "publish failed for ${version} (rc=$rc); keeping record for retry" ;;
    esac
  done
  [ "$any" -eq 1 ] || log "no pending releases"
}

if [ "$MODE" = "loop" ]; then
  log "publish-pending.sh loop started (interval ${EMBER_PUBLISH_INTERVAL}s)"
  while true; do
    run_once || warn "publisher tick failed; will retry next interval"
    sleep "$EMBER_PUBLISH_INTERVAL"
  done
else
  run_once
fi
