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
#     suite (scripts/p4-shots.sh; needs tmux) and, once Q11 lands the
#     `security` cargo feature, `cargo test --features security`.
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

run_native() {
  echo "=== NATIVE CI GATE (fmt + clippy + cargo test) @ ${CI_SRC} ==="
  ( cd "$CI_SRC" \
      && cargo fmt --all --check \
      && cargo clippy --all-targets --locked -- -D warnings \
      && cargo test --locked )
  echo "PASS: native CI gate succeeded (fmt + clippy + cargo test)"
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
      ( cd "$CI_SRC" && cargo test --locked --features security )
      echo "PASS: cargo test --features security"
    else
      echo "SKIP: no 'security' cargo feature yet (lands with T00 Q11)"
    fi
    if command -v tmux >/dev/null 2>&1; then
      ( cd "$CI_SRC" && ./scripts/p4-shots.sh )
      echo "PASS: TUI screenshot suite (scripts/p4-shots.sh)"
    else
      echo "SKIP: tmux not installed (TUI screenshot suite not run)"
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
