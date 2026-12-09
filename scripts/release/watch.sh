#!/usr/bin/env bash
# watch.sh — the release watcher: one tick (Dokploy schedule entry point) or a
# standalone loop. It checks refs/heads/main, dedupes by full SHA, coalesces
# rapid pushes to the newest tip, builds, and hands off to the publisher.
#
# No GitHub Actions and no Hermes cron: the VPS (Dokploy) scheduler invokes
# `watch.sh --once` every 5 minutes, and this script is also runnable
# standalone with `watch.sh --loop`.
#
# Concurrency/state guarantees:
#   * an exclusive flock is taken for the whole tick; a second overlapping tick
#     logs a no-op and exits 0 (never two builds at once);
#   * the last successfully built SHA is persisted; an unchanged tip is a no-op;
#   * only the current tip is ever built, so a burst of pushes collapses into a
#     single build of the newest SHA.
#
# Publishing is fail-closed: with EMBER_PUBLISH_ENABLED=0 (the default) the tick
# builds and verifies only. Stable releases additionally HOLD until the exact
# SHA appears in EMBER_STABLE_APPROVAL_FILE (publish.sh enforces this too).
#
# Usage: scripts/release/watch.sh [--once|--loop]
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
. "${HERE}/lib.sh"

MODE="once"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --once|--loop) MODE="${1#--}"; shift ;;
    -h|--help) echo "Usage: watch.sh [--once|--loop]"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done
: "${EMBER_POLL_INTERVAL:=300}"   # seconds between ticks in --loop mode
: "${EMBER_COALESCE_SECONDS:=0}"  # settle delay before latching the tip

mkdir -p "$EMBER_STATE_DIR" "$EMBER_WORK_DIR"

# Compare two dotted numeric version cores; true when A > B.
version_core_gt() {
  local a="${1%%-*}" b="${2%%-*}" i
  IFS=. read -r -a a_parts <<< "$a"
  IFS=. read -r -a b_parts <<< "$b"
  for i in 0 1 2; do
    local av="${a_parts[i]:-0}" bv="${b_parts[i]:-0}"
    [ "$av" -gt "$bv" ] && return 0
    [ "$av" -lt "$bv" ] && return 1
  done
  return 1
}

# Decide the channel for a candidate SHA.
# Prints "preview" or "stable". Stable requires an exact-SHA approval AND a
# committed Cargo version strictly higher than the latest published stable.
decide_channel() {
  local sha="$1" src="$2"
  local approved=""
  if [ -f "$EMBER_STABLE_APPROVAL_FILE" ]; then
    approved="$(tr -d ' \r\n' < "$EMBER_STABLE_APPROVAL_FILE")"
  fi
  if [ "$approved" != "$sha" ]; then
    printf 'preview'; return 0
  fi
  local cargo_v latest_tag latest_v=""
  cargo_v="$(cargo_version "$src")"
  latest_tag="$(gh release view --repo "$EMBER_REPO" --json tagName -q .tagName 2>/dev/null || true)"
  [ -n "$latest_tag" ] && latest_v="${latest_tag#v}"
  if [ -z "$latest_v" ] || version_core_gt "$cargo_v" "$latest_v"; then
    log "Stable candidate approved: $sha (cargo $cargo_v > latest $latest_v)"
    printf 'stable'
  else
    warn "SHA $sha is approved but Cargo version $cargo_v <= latest stable $latest_v; downgrading to preview"
    printf 'preview'
  fi
}

tick() {
  # Exclusive lock for the whole tick. A held lock means a concurrent tick is
  # already working: no-op, never duplicate.
  exec 9>"$EMBER_LOCK_FILE"
  if ! flock -n 9; then
    log "another watcher tick holds the lock; skipping (no-op)"
    return 0
  fi

  local sha
  sha="$(main_sha)"
  [ -n "$sha" ] || die "could not resolve ${EMBER_MAIN_REF} on ${EMBER_REMOTE}"

  # Coalesce: give a burst of pushes a moment to settle, then latch the newest
  # tip only. We never build an older SHA than the current tip.
  if [ "${EMBER_COALESCE_SECONDS%.*}" != "0" ]; then
    sleep "$EMBER_COALESCE_SECONDS"
    local newer; newer="$(main_sha)"
    if [ -n "$newer" ] && [ "$newer" != "$sha" ]; then
      log "Main moved during coalescing: $sha -> $newer (building the newer tip only)"
      sha="$newer"
    fi
  fi

  local last; last="$(state_get last_built_sha)"
  if [ "$sha" = "$last" ]; then
    log "No change: main is still $sha (already built); no-op"
    return 0
  fi
  log "New main tip: $sha (last built: ${last:-<none>})"

  # Prepare an isolated checkout to read Cargo.toml for channel/version.
  local src="${EMBER_WORK_DIR}/src-${sha}"
  if [ ! -d "$src/.git" ]; then
    mkdir -p "$src"
    git -C "$src" init -q
    git -C "$src" remote add origin "$EMBER_REMOTE" 2>/dev/null || git -C "$src" remote set-url origin "$EMBER_REMOTE"
    log "Fetching $sha"
    git -C "$src" fetch -q --depth 1 origin "$sha"
    git -C "$src" checkout -q FETCH_HEAD
  fi
  [ "$(git -C "$src" rev-parse HEAD)" = "$sha" ] || die "checkout mismatch for $sha"

  local channel; channel="$(decide_channel "$sha" "$src")"

  # --- Build + package (never publishes) ---
  if ! "${HERE}/build.sh" --sha "$sha" --channel "$channel" --src-dir "$src" --out-dir "$EMBER_DIST_DIR"; then
    # Fail closed: keep last_built_sha unchanged so the next tick retries, and
    # do not publish anything. A failed cross-build produces no release.
    die "build failed for $sha; not publishing and not advancing state"
  fi
  version="$(cargo_version "$src")"
  [ "$channel" = "preview" ] && version="${version}-preview.$(short_sha "$sha")"

  # --- Hand off to the isolated publisher ----------------------------------
  # The builder holds no publish credential. On success it writes a pending
  # record; a separate publisher service (publish-pending.sh, token mounted
  # read-only) consumes it. Publishing stays fail-closed: nothing is uploaded
  # until the publisher runs with a scoped token and EMBER_PUBLISH_ENABLED=1.
  local pending_dir="${EMBER_STATE_DIR}/pending"
  mkdir -p "$pending_dir"
  {
    printf 'sha=%s\n' "$sha"
    printf 'version=%s\n' "$version"
    printf 'channel=%s\n' "$channel"
    printf 'src_dir=%s\n' "$src"
    printf 'built_at=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  } > "${pending_dir}/${sha}.pending"
  log "Built ${version} (${channel}); queued ${sha} for the publisher"

  state_set last_built_sha "$sha"
  state_set last_version "$version"
  state_set last_channel "$channel"
  state_set last_built_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  log "Tick complete for $sha (${channel} ${version})"
}

if [ "$MODE" = "loop" ]; then
  log "watch.sh loop started (interval ${EMBER_POLL_INTERVAL}s)"
  while true; do
    tick || warn "tick failed; will retry next interval"
    sleep "$EMBER_POLL_INTERVAL"
  done
else
  tick
fi
