#!/usr/bin/env bash
# Exercise real screenshot binary selection without starting a tmux session.
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/scripts" "$tmp/target/debug" "$tmp/selected/debug"
cp scripts/p4-shots.sh "$tmp/scripts/"
cd "$tmp"
for name in tmux python3 cargo; do
  printf '#!/bin/sh\nexit 0\n' > "$name"
  chmod +x "$name"
done
printf '#!/bin/sh\nexit 1\n' > tmux
for dir in target selected; do
  printf '#!/bin/sh\necho %s > selected-path\nexit 1\n' "$dir" > "$dir/debug/ember"
  chmod +x "$dir/debug/ember"
done
unset EMBER_BIN
export PATH="$PWD:$PATH" CARGO="$PWD/cargo"
for root in selected "$PWD/selected"; do
  CARGO_TARGET_DIR="$root" bash scripts/p4-shots.sh >log 2>&1 || true
  grep -qx selected selected-path || { cat log selected-path; exit 1; }
  rm selected-path
done
