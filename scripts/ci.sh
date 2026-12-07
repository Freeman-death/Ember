#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

echo "=== FORMAT ==="
cargo fmt --all --check

echo "=== CLIPPY ==="
cargo clippy --all-targets --locked -- -D warnings

echo "=== TEST ==="
cargo test --locked
