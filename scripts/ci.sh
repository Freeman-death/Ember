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
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Native mode may be pointed at an isolated checkout (the builder's work dir).
CI_SRC="${EMBER_CI_SRC:-$PWD}"

run_native() {
  echo "=== NATIVE CI GATE (fmt + clippy + cargo test) @ ${CI_SRC} ==="
  ( cd "$CI_SRC" \
      && cargo fmt --all --check \
      && cargo clippy --all-targets --locked -- -D warnings \
      && cargo test --locked )
  echo "PASS: native CI gate succeeded (fmt + clippy + cargo test)"
}

# Decide the mode.
mode="${EMBER_CI_MODE:-}"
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
