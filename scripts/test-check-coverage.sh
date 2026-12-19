#!/usr/bin/env bash
# Exercise release coverage reporting without compiling or installing anything.
set -euo pipefail
cd "$(dirname "$0")/.."
sandbox="$(mktemp -d)"
trap 'rm -rf "$sandbox"' EXIT
cat > "$sandbox/cargo" <<'MOCK'
#!/bin/sh
case "$*" in
  "llvm-cov --version") test "$CASE" != unavailable ;;
  "llvm-cov --locked --summary-only")
    echo "synthetic coverage summary"
    test "$CASE" = success || exit 101 ;;
  *) exit 42 ;;
esac
MOCK
chmod +x "$sandbox/cargo"

check() {
  local status=0
  CASE="$1" PATH="$sandbox:$PATH" ./scripts/check-coverage.sh > "$sandbox/log" 2>&1 || status=$?
  if [[ "$status" != "$2" ]] || ! grep -Fq "$3" "$sandbox/log"; then
    cat "$sandbox/log" >&2
    echo "$1 expected exit $2 and '$3', got exit $status" >&2
    exit 1
  fi
  if [[ "$status" != 0 ]] && grep -Fq 'PASS:' "$sandbox/log"; then
    echo "$1 incorrectly reported success" >&2
    exit 1
  fi
}
check failed 101 'FAIL: coverage run failed'
check unavailable 127 'FAIL: coverage unavailable'
check success 0 'PASS: coverage measured'
grep -Fq 'synthetic coverage summary' "$sandbox/log"
echo 'PASS: coverage status checks'
