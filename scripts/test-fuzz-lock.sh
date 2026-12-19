#!/usr/bin/env bash
# Offline smoke test for the pinned fuzz workspace. Run after cargo fetch
# --locked --manifest-path fuzz/Cargo.toml on a new machine.
set -euo pipefail
cd "$(dirname "$0")/.."
flags=(--manifest-path fuzz/Cargo.toml --locked --offline)
cargo metadata "${flags[@]}" --format-version 1 >/dev/null
cargo build "${flags[@]}" --bins
cargo run "${flags[@]}" --bin skill_frontmatter -- fuzz/corpus/seeds/frontmatter.md
cargo run "${flags[@]}" --bin workflow_manifest -- fuzz/corpus/seeds/manifest.json
git diff --exit-code HEAD -- fuzz/Cargo.lock fuzz/corpus/seeds
