#!/usr/bin/env bash
# ci.sh — local Docker gate for Ember.
#
# Builds the Dockerfile `test` stage, which runs cargo fmt --check,
# clippy (-D warnings), and cargo test at image build time. The docker
# build fails (non-zero exit) if any of those checks fail.
#
# Optional: DOCKER_BUILD_EXTRA_FLAGS="--no-cache" ./scripts/ci.sh
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

echo "=== DOCKER CI GATE (test stage: fmt + clippy + cargo test) ==="

extra_flags=()
if [[ -n "${DOCKER_BUILD_EXTRA_FLAGS:-}" ]]; then
  # Intentional word-splitting: the env var is a space-separated flag list.
  read -r -a extra_flags <<< "$DOCKER_BUILD_EXTRA_FLAGS"
fi

if [[ ${#extra_flags[@]} -gt 0 ]]; then
  docker build --target test -t ember-ci:test "${extra_flags[@]}" .
else
  docker build --target test -t ember-ci:test .
fi

echo "PASS: Docker test stage succeeded (fmt + clippy + cargo test)"
