#!/usr/bin/env bash
# p4-shots.sh — P4 screenshot harness (docs/P4.md §8, acceptance T11).
#
# Drives the real --fake binary under tmux at 80x24, 120x40 and 200x50,
# captures scenarios S1-S8 via `tmux capture-pane`, renders each capture
# to a PNG under shots/p4/ (override: P4_SHOTS_DIR), and writes a
# manifest recording the binary version, git SHA, terminal size and
# scenario steps per shot.
#
# Exit contract (T11): non-zero if any scenario x size PNG is missing
# or blank, or if any scenario's expected on-screen marker never
# appears. `--verify` re-checks an existing shots/p4/ without driving
# the binary (missing/blank => non-zero).
#
# Scenarios (fresh binary+session per scenario; S3->S8 share one):
#   S1 cold start        logo only, bare prompt, bottom line
#   S2 streaming turn    read-tool turn, collapsed tool line (no tok/s in --fake, §4/F2)
#   S3 approval dialog   ask-mode edit over a diff (F3) in the transcript
#   S8 denied            after 'n': denied tool line, turn continues
#   S4 /context overlay  measured sections, ≈ estimate labels
#   S5 /model overlay    picker with filter line and esc-cancel foot
#   S6 /help overlay     command/shortcut tables
#   S7 narrow/resize     200x50 turn, resize pane to target, capture
#
# Env overrides: EMBER_BIN (preset binary), P4_SHOTS_DIR, CARGO.
#
# TUI mode (T01 slice 6): P4_TUI_MODE=in-process (default, the
# historical behaviour) drives `ember --fake` with the session in the
# client process. P4_TUI_MODE=daemon first starts a real
# `ember daemon --foreground` (fake model) on the same data dir and
# then starts the same `--fake` TUI, whose TTY attach probe claims
# the daemon session — the identical scenarios render from the
# daemon-client path. `--mode daemon|in-process` / `--daemon` /
# `--in-process` flags override the env var; unknown modes fail.
set -u

cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 2
REPO=$PWD
TUI_MODE=${P4_TUI_MODE:-in-process}
OUT=${P4_SHOTS_DIR:-$REPO/shots/p4}
RENDER=$REPO/scripts/p4_shots_render.py
SIZES=("80 24" "120 40" "200 50")
SCENARIOS=(s1-cold-start s2-streaming s3-approval s4-context s5-model s6-help s7-narrow s8-denied)
MANIFEST=$OUT/manifest.txt
FAILURES=0
DAEMON_SESS=""

# Parse mode flags (anything else stays reserved for future flags).
VERIFY_ONLY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --verify) VERIFY_ONLY=1 ;;
    --mode)
      [ $# -ge 2 ] || { echo "FAIL: --mode needs a value (daemon|in-process)" >&2; exit 2; }
      TUI_MODE=$2; shift ;;
    --daemon) TUI_MODE=daemon ;;
    --in-process) TUI_MODE=in-process ;;
    *) echo "FAIL: unknown argument '$1' (usage: p4-shots.sh [--verify] [--mode daemon|in-process])" >&2; exit 2 ;;
  esac
  shift
done
case "$TUI_MODE" in
  in-process|daemon) ;;
  *) echo "FAIL: unknown TUI mode '$TUI_MODE' (expected daemon|in-process)" >&2; exit 2 ;;
esac

fail() { echo "FAIL: $*" >&2; FAILURES=$((FAILURES + 1)); }

expected_shots() {
  local sz w h s
  for sz in "${SIZES[@]}"; do
    set -- $sz; w=$1; h=$2
    for s in "${SCENARIOS[@]}"; do echo "${s}-${w}x${h}.png"; done
  done
}

verify_only() {
  local missing=0 f
  for f in $(expected_shots); do
    if ! python3 "$RENDER" --verify "$OUT/$f" >/dev/null 2>&1; then
      echo "FAIL: missing/blank shot $OUT/$f" >&2; missing=1
    fi
  done
  if [ ! -s "$MANIFEST" ]; then echo "FAIL: missing manifest $MANIFEST" >&2; missing=1; fi
  if [ "$missing" -ne 0 ]; then exit 1; fi
  echo "VERIFY PASS: 24 shots + manifest present and non-blank in $OUT"
  exit 0
}

if [ "$VERIFY_ONLY" = "1" ]; then verify_only; fi

# --- prerequisites -------------------------------------------------------
for tool in tmux python3; do
  command -v "$tool" >/dev/null 2>&1 || { echo "FAIL: required tool missing: $tool" >&2; exit 2; }
done
python3 -c 'import PIL' >/dev/null 2>&1 || {
  echo "FAIL: python3 Pillow (PIL) missing; install pillow or set EMBER_BIN/PYTHONPATH" >&2; exit 2; }

# --- binary --------------------------------------------------------------
BIN=${EMBER_BIN:-}
if [ -z "$BIN" ]; then
  CARGO=${CARGO:-cargo}
  if ! "$CARGO" build --offline --locked >/dev/null 2>&1; then
    "$CARGO" build --locked || exit 2
  fi
  target=${CARGO_TARGET_DIR:-$REPO/target}
  case "$target" in /*) ;; *) target="$REPO/$target" ;; esac
  BIN="$target/debug/ember"
fi
[ -x "$BIN" ] || { echo "FAIL: binary not executable: $BIN" >&2; exit 2; }
BIN_VERSION=$("$BIN" --version 2>/dev/null | head -1)
GIT_SHA=$(git rev-parse HEAD 2>/dev/null || echo unknown)
echo "binary: $BIN ($BIN_VERSION) git: $GIT_SHA out: $OUT mode: $TUI_MODE"

mkdir -p "$OUT"
WORK=$(mktemp -d)
FIXTURE=$REPO/shots-fixture.txt
FIXTURE_CREATED=0
if [ ! -e "$FIXTURE" ]; then
  printf 'fixture content for p4 shots\n' > "$FIXTURE"; FIXTURE_CREATED=1
fi
SESS=""
cleanup() {
  [ -n "$SESS" ] && tmux kill-session -t "$SESS" 2>/dev/null
  [ -n "$DAEMON_SESS" ] && tmux kill-session -t "$DAEMON_SESS" 2>/dev/null
  [ "$FIXTURE_CREATED" = 1 ] && rm -f "$FIXTURE"
  rm -rf "$WORK"
}
trap cleanup EXIT

# --- tmux helpers ---------------------------------------------------------
start_session() { # name w h datadir
  SESS=$1
  tmux kill-session -t "$SESS" 2>/dev/null || true
  rm -rf "$WORK/$4"; mkdir -p "$WORK/$4"
  if [ "$TUI_MODE" = "daemon" ]; then
    # Real daemon on this data dir first; the --fake TUI below then
    # probes + attaches to it (slice 6 TTY policy) instead of
    # constructing an in-process session.
    DAEMON_SESS="${SESS}d"
    tmux kill-session -t "$DAEMON_SESS" 2>/dev/null || true
    tmux new-session -d -s "$DAEMON_SESS" -x 80 -y 24 -c "$REPO" \
      "EMBER_DATA_DIR=$WORK/$4 EMBER_DB=$WORK/$4/ember.db EMBER_FAKE_MODEL=1 EMBER_DAEMON_DRAIN_SECS=5 $BIN daemon --foreground" || return 1
    local dwaited=0
    while [ "$dwaited" -lt 120 ]; do
      [ -S "$WORK/$4/ember.sock" ] && break
      sleep 0.5; dwaited=$((dwaited + 1))
    done
    [ -S "$WORK/$4/ember.sock" ] || return 1
  fi
  tmux new-session -d -s "$SESS" -x "$2" -y "$3" -c "$REPO" \
    "EMBER_NO_SPLASH=1 EMBER_DATA_DIR=$WORK/$4 $BIN --fake" || return 1
  # Keys sent before the TUI is up are lost (typed into a not-yet-ready
  # input, Enter dropped) — wait for the bottom line before returning.
  local waited=0 txt
  while [ "$waited" -lt 60 ]; do
    txt=$(tmux capture-pane -p -t "$SESS" 2>/dev/null) || return 1
    case "$txt" in *"scripted/ember-test"*) return 0 ;; esac
    sleep 0.5; waited=$((waited + 1))
  done
  return 1
}

send_prompt() { # session text
  tmux send-keys -t "$1" -l "$2"; sleep 0.3; tmux send-keys -t "$1" Enter
}

# wait_marker session timeout_secs marker... — succeed if ANY marker line appears.
wait_marker() {
  local sess=$1 timeout=$2; shift 2
  local waited=0 m txt
  while [ "$waited" -lt "$timeout" ]; do
    txt=$(tmux capture-pane -p -t "$sess" 2>/dev/null) || return 1
    for m in "$@"; do
      case "$txt" in *"$m"*) return 0 ;; esac
    done
    sleep 0.5; waited=$((waited + 1))
  done
  return 1
}

# Exercise the missing-key CLI path on an actual TTY before capturing shots.
check_missing_provider_key() {
  local home=$WORK/missing-provider-key
  mkdir -p "$home" || return 1
  SESS="p4-$$-missing-key"
  tmux new-session -d -s "$SESS" -x 60 -y 18 -c "$home" \
    /bin/sh -c '
      env -i "PATH=$2" "HOME=$3" TERM=xterm-256color "EMBER_DATA_DIR=$3/data" \
        HTTPS_PROXY=http://127.0.0.1:1 "$1"
      printf "ember exit: %s\n" "$?"
      read -r ignored
    ' sh "$BIN" "$PATH" "$home" || return 1
  wait_marker "$SESS" 10 "ember exit:" || return 1
  local screen
  screen=$(tmux capture-pane -p -t "$SESS") || return 1
  [[ "$screen" == *"OpenRouter configuration needed."* &&
     "$screen" == *"Set OPENROUTER_API_KEY and restart Ember."* &&
     "$screen" == *"ember --fake --provider scripted"* &&
     "$screen" == *"ember exit: 1"* ]] || return 1
  tmux kill-session -t "$SESS" || return 1
  SESS=""
  echo "PASS: missing OpenRouter credentials get setup guidance before the TUI"
}

# manifest_block file scenario size steps
manifest_block() {
  {
    echo "shot: $1"
    echo "scenario: $2"
    echo "size: $3"
    echo "steps: $4"
    echo "binary: $BIN"
    echo "binary_version: $BIN_VERSION"
    echo "git_sha: $GIT_SHA"
    echo "---"
  } >> "$MANIFEST"
}

capture_shot() { # session scenario size-label filebase steps
  local sess=$1 scen=$2 size=$3 base=$4 steps=$5
  tmux capture-pane -p -e -t "$sess" > "$WORK/$base.ansi.txt" 2>/dev/null
  if ! python3 "$RENDER" "$WORK/$base.ansi.txt" "$OUT/$base.png" \
        --plain "$OUT/$base.txt" >/dev/null; then
    fail "$scen $size: render failed for $base.png"; return 1
  fi
  if ! python3 "$RENDER" --verify "$OUT/$base.png" >/dev/null; then
    fail "$scen $size: blank PNG $OUT/$base.png"; return 1
  fi
  local nonblank
  nonblank=$(grep -c '[^[:space:]]' "$OUT/$base.txt" || true)
  if [ "$nonblank" -lt 4 ]; then
    fail "$scen $size: suspiciously blank capture $base.txt ($nonblank lines)"; return 1
  fi
  manifest_block "$base.png" "$scen" "$size" "$steps"
  echo "OK $base.png ($nonblank text lines)"
}

run_scenario() { # scenario size-label w h
  local scen=$1 size=$2 w=$3 h=$4
  local uname="p4shots${size//x/}-$$"
  local sess marker_ok=0
  case "$scen" in
    S1)
      sess=${uname}s1
      start_session "$sess" "$w" "$h" "d-$size-s1" || { fail "S1 $size: start"; return; }
      wait_marker "$sess" 30 "scripted/ember-test" && marker_ok=1
      [ "$marker_ok" = 1 ] || fail "S1 $size: cold-start marker never appeared"
      capture_shot "$sess" S1 "$size" "s1-cold-start-$size" \
        "start ember --fake at ${size}; wait for bottom line; capture-pane"
      ;;
    S2)
      sess=${uname}s2
      start_session "$sess" "$w" "$h" "d-$size-s2" || { fail "S2 $size: start"; return; }
      send_prompt "$sess" "read file shots-fixture.txt"
      # F2/§4: --fake is scripted ⇒ TPS must be ABSENT; wait for the
      # collapsed tool line instead of tok/s, and fail if tok/s appears.
      wait_marker "$sess" 40 "✓ read" && marker_ok=1
      [ "$marker_ok" = 1 ] || fail "S2 $size: collapsed read tool line never appeared"
      if tmux capture-pane -p -t "$sess" 2>/dev/null | grep -q "tok/s"; then
        fail "S2 $size: tok/s present in --fake capture (§4/F2 requires absent)"
      fi
      capture_shot "$sess" S2 "$size" "s2-streaming-$size" \
        "start --fake at ${size}; send 'read file shots-fixture.txt'; wait for collapsed tool line; assert no tok/s (§4/F2); capture-pane"
      ;;
    S3S8)
      sess=${uname}s38
      start_session "$sess" "$w" "$h" "d-$size-s38" || { fail "S3 $size: start"; return; }
      # F3: drive the diff-producing `edit` tool (not run_delayed_job) so
      # the approval dialog sits over a +/- diff derived from its args.
      send_prompt "$sess" "edit file shots-fixture.txt"
      wait_marker "$sess" 40 "approve edit?" && marker_ok=1
      [ "$marker_ok" = 1 ] || fail "S3 $size: approval dialog never appeared"
      if ! tmux capture-pane -p -t "$sess" 2>/dev/null | grep -q "+ updated fixture content for p4 shots"; then
        fail "S3 $size: diff underlay (+ updated fixture content) missing above dialog"
      fi
      capture_shot "$sess" S3 "$size" "s3-approval-$size" \
        "start --fake at ${size}; send 'edit file shots-fixture.txt'; wait for approval dialog over +/- diff (full args, esc=deny); capture-pane"
      tmux send-keys -t "$sess" -l n; sleep 0.3
      marker_ok=0
      wait_marker "$sess" 40 "✗ edit" "denied edit" && marker_ok=1
      [ "$marker_ok" = 1 ] || fail "S8 $size: denied tool line never appeared"
      capture_shot "$sess" S8 "$size" "s8-denied-$size" \
        "same session as S3; press n (deny, fail-closed); wait for denied tool line + continuation; capture-pane"
      ;;
    S4)
      sess=${uname}s4
      start_session "$sess" "$w" "$h" "d-$size-s4" || { fail "S4 $size: start"; return; }
      send_prompt "$sess" "/context"
      wait_marker "$sess" 40 "Tool definitions" && marker_ok=1
      [ "$marker_ok" = 1 ] || fail "S4 $size: /context overlay never appeared"
      capture_shot "$sess" S4 "$size" "s4-context-$size" \
        "start --fake at ${size}; send '/context'; wait for measured sections overlay; capture-pane"
      ;;
    S5)
      sess=${uname}s5
      start_session "$sess" "$w" "$h" "d-$size-s5" || { fail "S5 $size: start"; return; }
      send_prompt "$sess" "/model"
      wait_marker "$sess" 40 "type to filter" "esc cancel (no change)" && marker_ok=1
      [ "$marker_ok" = 1 ] || fail "S5 $size: /model picker never appeared"
      capture_shot "$sess" S5 "$size" "s5-model-$size" \
        "start --fake at ${size}; send '/model'; wait for picker overlay; capture-pane"
      ;;
    S6)
      sess=${uname}s6
      start_session "$sess" "$w" "$h" "d-$size-s6" || { fail "S6 $size: start"; return; }
      send_prompt "$sess" "/help"
      wait_marker "$sess" 40 "esc close" && marker_ok=1
      [ "$marker_ok" = 1 ] || fail "S6 $size: /help overlay never appeared"
      capture_shot "$sess" S6 "$size" "s6-help-$size" \
        "start --fake at ${size}; send '/help'; wait for help overlay; capture-pane"
      ;;
    S7)
      sess=${uname}s7
      start_session "$sess" 200 50 "d-$size-s7" || { fail "S7 $size: start"; return; }
      send_prompt "$sess" "read file shots-fixture.txt"
      wait_marker "$sess" 40 "✓ read" || fail "S7 $size: pre-resize turn never finished"
      tmux resize-window -t "$sess" -x "$w" -y "$h" \
        || tmux resize-window -t "$sess" -A -x "$w" -y "$h"
      sleep 1
      local got_size
      got_size=$(tmux display-message -p -t "$sess" '#{pane_width}x#{pane_height}' 2>/dev/null)
      if [ "$got_size" != "$size" ]; then
        fail "S7 $size: resize did not take (pane is ${got_size:-unknown})"
      fi
      marker_ok=0
      wait_marker "$sess" 20 "scripted/ember-test" && marker_ok=1
      [ "$marker_ok" = 1 ] || fail "S7 $size: frame broken after resize"
      capture_shot "$sess" S7 "$size" "s7-narrow-$size" \
        "start --fake at 200x50; send read prompt; wait collapsed tool line; resize-window to ${size}; wait bottom line; capture-pane"
      ;;
  esac
  tmux kill-session -t "$sess" 2>/dev/null || true
  [ -n "$DAEMON_SESS" ] && tmux kill-session -t "$DAEMON_SESS" 2>/dev/null || true
  DAEMON_SESS=""
  SESS=""
}

if [ "$TUI_MODE" = "in-process" ] && ! check_missing_provider_key; then
  echo "FAIL: missing OpenRouter credentials did not get startup guidance" >&2
  exit 1
fi

# --- manifest header -------------------------------------------------------
{
  echo "P4 screenshot manifest (docs/P4.md §8/T11)"
  echo "generated_utc: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "binary: $BIN"
  echo "binary_version: $BIN_VERSION"
  echo "git_sha: $GIT_SHA"
  echo "sizes: 80x24 120x40 200x50"
  echo "tui_mode: $TUI_MODE"
  echo "scenarios: S1 cold-start, S2 streaming, S3 approval, S4 /context, S5 /model, S6 /help, S7 narrow/resize, S8 denied"
  echo "---"
} > "$MANIFEST"

for sz in "${SIZES[@]}"; do
  set -- $sz; w=$1; h=$2; size="${w}x${h}"
  for scen in S1 S2 S3S8 S4 S5 S6 S7; do
    run_scenario "$scen" "$size" "$w" "$h"
  done
done

# --- final verification (T11) -----------------------------------------------
if [ "$FAILURES" -ne 0 ]; then
  echo "FAIL: $FAILURES scenario failure(s); shots/manifest in $OUT" >&2
  exit 1
fi
verify_only
echo "PASS: 24 PNGs (S1-S8 x 80x24/120x40/200x50) + manifest in $OUT"
