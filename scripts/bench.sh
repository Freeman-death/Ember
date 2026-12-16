#!/usr/bin/env bash
set -eu
cd "$(dirname "$0")/.."
cargo bench --locked --profile measure --bench baseline -- --test
