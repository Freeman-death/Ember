#!/usr/bin/env bash
# Strict release evidence. scripts/quality.sh remains informational.
set -euo pipefail
cd "$(dirname "$0")/.."
if ! cargo llvm-cov --version >/dev/null 2>&1; then
  echo 'FAIL: coverage unavailable (check cargo llvm-cov --version)' >&2
  exit 127
fi
if cargo llvm-cov --locked --summary-only; then
  echo 'PASS: coverage measured'
else
  status=$?
  echo "FAIL: coverage run failed (exit $status)" >&2
  exit "$status"
fi
