#!/usr/bin/env bash
# ci.sh — local release gate for Ember: fmt + clippy(-D warnings) + tests.
#
# Two modes:
#   * docker (default when the Docker CLI and a reachable daemon exist):
#     builds the Dockerfile `test` stage, which runs the three checks at
#     image-build time. The build fails non-zero if any check fails.
#   * native (EMBER_CI_MODE=native, or automatically when Docker is
#     unavailable): runs the same three checks directly with the host cargo.
#     This is the mode the VPS watcher uses — it must not depend on Docker.
#
# Optional:
#   DOCKER_BUILD_EXTRA_FLAGS="--no-cache" ./scripts/ci.sh   (docker mode)
#   EMBER_CI_SRC=/path/to/checkout ./scripts/ci.sh          (native mode root)
#   ./scripts/ci.sh --full                                  (native full tier)
#
# Tiers (T00 Q2):
#   * default: fmt + clippy(-D warnings, Q2 crate lints) + tests, then
#     `cargo deny check` / `cargo audit` when those tools are installed
#     (SKIP notice with the reason when they are not — never silently
#     claimed green).
#   * --full (forces native mode): default tier plus the TUI screenshot
#     suite (scripts/p4-shots.sh; needs tmux), `cargo test --features
#     security`, and the T01 slice-7 `http-ingress` suite
#     (clippy + t01_ingress_daemon and p3_service).
#     The screenshot suite is NOT optional in --full: without tmux the
#     run FAILS (naming the tool and how to install it). The only skip
#     hatch is EMBER_ALLOW_SKIP_TUI=1, which prints a warning banner
#     and is not a PASS.
set -euo pipefail

ORIG_PWD="$PWD"
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Native mode may be pointed at an isolated checkout (the builder's work dir).
# Resolve EMBER_CI_SRC relative to the *caller's* cwd — this script has already
# cd'd to the repo root, so a relative path must be anchored to ORIG_PWD — and
# canonicalise it to an absolute path so it is stable across the `cd` calls in
# run_native(). (Without this, `EMBER_CI_SRC=some/rel/dir` fails with
# "cd: some/rel/dir: No such file or directory".)
if [ -n "${EMBER_CI_SRC:-}" ]; then
  CI_SRC="$(cd "$ORIG_PWD" && cd "$EMBER_CI_SRC" && pwd)"
else
  CI_SRC="$PWD"
fi

FULL=0
for arg in "$@"; do
  case "$arg" in
    --full) FULL=1 ;;
    *) echo "ci.sh: unknown argument '$arg' (only --full is supported)" >&2; exit 2 ;;
  esac
done

# D1: --full requires the TUI screenshot suite, which requires tmux.
# Fail fast (before any expensive test tier) when tmux is missing,
# naming the tool and how to install it. The ONLY skip hatch is
# EMBER_ALLOW_SKIP_TUI=1, and it prints a warning banner — a skipped
# suite is never silently green.
if [ "$FULL" = "1" ] && ! command -v tmux >/dev/null 2>&1; then
  if [ "${EMBER_ALLOW_SKIP_TUI:-}" = "1" ]; then
    echo "======================================================================" >&2
    echo "WARNING: EMBER_ALLOW_SKIP_TUI=1 — TUI SCREENSHOT SUITE SKIPPED" >&2
    echo "WARNING: tmux is not installed, so scripts/p4-shots.sh will NOT run" >&2
    echo "WARNING: in --full mode. This is an explicit skip, NOT a PASS:" >&2
    echo "WARNING: no S1-S8 screenshots were captured or verified." >&2
    echo "WARNING: install tmux (macOS: brew install tmux;" >&2
    echo "WARNING: Debian/Ubuntu: sudo apt-get install tmux;" >&2
    echo "WARNING: Fedora: sudo dnf install tmux) and re-run without" >&2
    echo "WARNING: EMBER_ALLOW_SKIP_TUI=1 for a real --full result." >&2
    echo "======================================================================" >&2
  else
    echo "FAIL: tmux not installed — TUI screenshot suite (scripts/p4-shots.sh) is required for ci.sh --full" >&2
    echo "FAIL: install tmux: macOS: brew install tmux; Debian/Ubuntu: sudo apt-get install tmux; Fedora: sudo dnf install tmux" >&2
    echo "FAIL: or set EMBER_ALLOW_SKIP_TUI=1 to explicitly skip the suite (prints a warning banner; not a PASS)" >&2
    exit 1
  fi
fi

# Each feature set owns its CLI even while another Cargo job is running.
test_phase() {
  local phase=$1 before after status=0
  shift
  cargo test --locked --no-run "$@" || return 1
  before=$(shasum -a 256 "$CARGO_TARGET_DIR/debug/ember") || return 1
  echo "CLI before: $(git rev-parse HEAD) $phase $before"
  cargo test --locked "$@" || status=$?
  after=$(shasum -a 256 "$CARGO_TARGET_DIR/debug/ember") || return 1
  echo "CLI after: $phase $after"
  if [[ "$before" != "$after" ]]; then
    echo "FAIL: $phase CLI changed during tests" >&2
    return 1
  fi
  return "$status"
}

run_native() {
  local root=${CARGO_TARGET_DIR:-$CI_SRC/target}/ci
  export CARGO_TARGET_DIR="$root/default"
  echo "=== NATIVE CI GATE (fmt + clippy + cargo test) @ ${CI_SRC} ==="
  ( cd "$CI_SRC" \
      && cargo fmt --all --check \
      && cargo clippy --all-targets --locked -- -D warnings \
      && test_phase default )
  echo "PASS: native CI gate succeeded (fmt + clippy + cargo test)"
  ( cd "$CI_SRC" && cargo run --locked --quiet --bin ember -- eval run offline )
  echo "PASS: offline workflow evaluations"
  # T00 Q2 default tier: supply-chain checks when the tools exist.
  if ( cd "$CI_SRC" && command -v cargo-deny >/dev/null 2>&1 ); then
    ( cd "$CI_SRC" && cargo deny check )
    echo "PASS: cargo deny check"
  else
    echo "SKIP: cargo-deny not installed (cargo deny check not run)"
  fi
  if ( cd "$CI_SRC" && command -v cargo-audit >/dev/null 2>&1 ); then
    ( cd "$CI_SRC" && cargo audit )
    echo "PASS: cargo audit"
  else
    echo "SKIP: cargo-audit not installed (cargo audit not run)"
  fi
  if [ "$FULL" = "1" ]; then
    echo "=== --full tier: security-feature tests + TUI screenshot suite ==="
    if grep -q '^\[features\]' "$CI_SRC/Cargo.toml" && grep -q '^security[[:space:]]*=' "$CI_SRC/Cargo.toml"; then
      ( cd "$CI_SRC" && export CARGO_TARGET_DIR="$root/security" && test_phase security --features security )
      echo "PASS: cargo test --features security"
    else
      echo "SKIP: no 'security' cargo feature yet (lands with T00 Q11)"
    fi
    if grep -q '^\[features\]' "$CI_SRC/Cargo.toml" && grep -q '^http-ingress[[:space:]]*=' "$CI_SRC/Cargo.toml"; then
      ( cd "$CI_SRC" \
          && export CARGO_TARGET_DIR="$root/http-ingress" \
          && cargo clippy --all-targets --locked --features http-ingress -- -D warnings \
          && test_phase http-ingress --features http-ingress --test t01_ingress_daemon --test p3_service )
      echo "PASS: http-ingress suite (clippy + t01_ingress_daemon + p3_service)"
    else
      echo "SKIP: no 'http-ingress' cargo feature"
    fi
    if command -v tmux >/dev/null 2>&1; then
      ( cd "$CI_SRC" && ./scripts/p4-shots.sh --mode in-process )
      echo "PASS: TUI screenshot suite (scripts/p4-shots.sh, in-process mode)"
      # T01 slice 6: the same 24 shots through the daemon-client path
      # (real daemon + attaching --fake TUI). A separate output dir
      # keeps both modes' evidence; neither may overwrite goldens the
      # other produced.
      ( cd "$CI_SRC" && P4_SHOTS_DIR="$CI_SRC/shots/p4-daemon" ./scripts/p4-shots.sh --mode daemon )
      echo "PASS: TUI screenshot suite (scripts/p4-shots.sh, daemon mode)"
    elif [ "${EMBER_ALLOW_SKIP_TUI:-}" = "1" ]; then
      echo "======================================================================" >&2
      echo "WARNING: EMBER_ALLOW_SKIP_TUI=1 — TUI SCREENSHOT SUITE SKIPPED" >&2
      echo "WARNING: tmux is not installed, so scripts/p4-shots.sh will NOT run" >&2
      echo "WARNING: in --full mode. This is an explicit skip, NOT a PASS:" >&2
      echo "WARNING: no S1-S8 screenshots were captured or verified." >&2
      echo "======================================================================" >&2
    else
      echo "FAIL: tmux not installed — TUI screenshot suite (scripts/p4-shots.sh) is required for ci.sh --full" >&2
      echo "FAIL: install tmux: macOS: brew install tmux; Debian/Ubuntu: sudo apt-get install tmux; Fedora: sudo dnf install tmux" >&2
      echo "FAIL: or set EMBER_ALLOW_SKIP_TUI=1 to explicitly skip the suite (prints a warning banner; not a PASS)" >&2
      exit 1
    fi
  fi
}

# Decide the mode. --full forces native (screenshot suite needs a
# host tmux; the Docker test stage stays the default-tier gate).
mode="${EMBER_CI_MODE:-}"
if [ "$FULL" = "1" ]; then
  if [ -n "$mode" ] && [ "$mode" != "native" ]; then
    echo "ci.sh: --full forces native mode (EMBER_CI_MODE=$mode overridden)"
  fi
  mode="native"
fi
if [ -z "$mode" ]; then
  if command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
    mode="docker"
  else
    mode="native"
  fi
fi

if [ "$mode" = "native" ]; then
  run_native
  exit 0
fi

echo "=== DOCKER CI GATE (test stage: fmt + clippy + cargo test) ==="

extra_flags=()
if [ -n "${DOCKER_BUILD_EXTRA_FLAGS:-}" ]; then
  # Intentional word-splitting: the env var is a space-separated flag list.
  read -r -a extra_flags <<< "$DOCKER_BUILD_EXTRA_FLAGS"
fi

if [ ${#extra_flags[@]} -gt 0 ]; then
  docker build --target test -t ember-ci:test "${extra_flags[@]}" .
else
  docker build --target test -t ember-ci:test .
fi

echo "PASS: Docker test stage succeeded (fmt + clippy + cargo test)"
