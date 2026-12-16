#!/usr/bin/env bash
# quality.sh — T00 scorecard printer (Q1). Prints Markdown to stdout.
#
# Measures, without modifying anything:
#   * largest files / files > 800 lines / functions > 80 lines
#     (brace-depth scan in python3; heuristic — strings/comments can
#     fool brace counting, so treat exact lines as advisory)
#   * unwrap/expect/panic!/todo!/unimplemented!/dbg! outside
#     #[cfg(test)] modules and tests/ (cut at the first #[cfg(test)]
#     mod in each file — all current test modules are trailing)
#   * unsafe occurrences with file:line
#   * cargo clippy --all-targets -- -D warnings result
#   * cargo deny check / cargo audit (or "not installed")
#   * coverage via cargo llvm-cov (or "not measured")
#   * total test count
#
# This script never fails because a metric is red: it reports and
# exits 0. Commit its output to docs/QUALITY.md (before/after columns).
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
echo "## Production counters (lexical estimates)"
python3 - <<'PY'
import re
from pathlib import Path

patterns = {
    'let_underscore_results': r'\blet\s+_\s*=',
    'unwrap_or_default': r'\bunwrap_or_default\s*\(',
    'as_casts': r'\bas\s+(?:[iu](?:8|16|32|64|128|size)|f32|char|_)' + r'\b',
    'sleep_poll_prod': r'\bsleep\s*\(',
    'prepare_uncached': r'\.prepare\s*\(',
    'prepare_cached': r'\.prepare_cached\s*\(',
}
counts = dict.fromkeys(patterns, 0)
for path in sorted(Path('src').rglob('*.rs')):
    if any(s.startswith('security') or s in ('tests', 'tests.rs') or '_tests' in s
           for s in path.parts):
        continue
    # Skip inline test items, including those followed by production code.
    source = path.read_text()
    source = re.sub(r'(?ms)^([ \t]*)#\[cfg\(test\)\]\s*'
                    r'(?:mod \w+;|[^{;]*?\{.*?^\1\})', '', source)
    source = re.sub(r'//.*', '', source)
    for name, pattern in patterns.items():
        if name == 'sleep_poll_prod' and path.as_posix() == 'src/provider/scripted_stream.rs':
            continue
        counts[name] += len(re.findall(pattern, source))
    blocks = re.findall(r'(?ms)^impl Db\s*\{(.*?)^}', source)
    if blocks:
        methods = re.findall(r'(?m)^\s*pub\s+(?:async\s+)?fn\b', '\n'.join(blocks))
        print('db_public_methods', path, len(methods))
for name, count in counts.items():
    print(name, count)
PY
if [[ ${1:-} == --counters ]]; then exit 0; fi


echo "# Ember quality scorecard"
echo
echo "Generated: $(date -u '+%Y-%m-%d %H:%M UTC' 2>/dev/null || echo unknown)"
echo "Commit: $(git rev-parse --short HEAD 2>/dev/null || echo unknown) ($(git branch --show-current 2>/dev/null || echo unknown))"
echo

echo "## Largest files (src/, lines)"
echo '```'
find src -name '*.rs' -exec wc -l {} + | grep -v ' total$' | sort -rn | head -n 15
echo '```'
echo
echo "Files > 800 lines:"
find src -name '*.rs' -exec wc -l {} + | awk '$1 > 800 && $2 != "total" {print "  " $0}' | sort -rn || true
echo

echo "## Functions > 80 lines (brace-depth scan, advisory)"
if command -v python3 >/dev/null 2>&1; then
python3 - <<'PY'
import pathlib, re
for p in sorted(pathlib.Path("src").rglob("*.rs")):
    if p.name == "tests.rs" or "_tests" in p.name:
        continue  # extracted test-module file (T00 Q5), not production
    text = p.read_text()
    lines = text.splitlines()
    # production code only: stop at the trailing #[cfg(test)] module
    lines = lines[: next((i for i, l in enumerate(lines) if re.search(r"#\[cfg\([^\]]*\btest\b", l)), len(lines))]
    # find fn starts; track brace depth ignoring nothing (heuristic)
    for i, line in enumerate(lines):
        m = re.search(r'\bfn\s+([A-Za-z_][A-Za-z0-9_]*)', line)
        if not m and not re.search(r'\bfn\s*\(', line):
            continue
        # find opening brace from here
        depth = 0
        started = False
        start_depth = None
        for j in range(i, len(lines)):
            for ch in lines[j]:
                if ch == '{':
                    if not started:
                        started = True
                        start_depth = depth
                    depth += 1
                elif ch == '}':
                    depth -= 1
                    if started and depth == start_depth:
                        length = j - i + 1
                        if length > 80:
                            print(f"{p}:{i+1} {m.group(1) if m else '?'} ~{length} lines")
                        started = False
                        break
            if started and depth == start_depth and j > i:
                break
            if not started and j > i + 5:
                break
PY
else
echo "  python3 not available — not measured"
fi
echo

echo "## unwrap/expect/panic!/todo!/unimplemented!/dbg! outside #[cfg(test)] and tests/"
if command -v python3 >/dev/null 2>&1; then
python3 - <<'PY'
import pathlib, re
pat = re.compile(r'\.(unwrap|expect)\(|panic!|todo!|unimplemented!|dbg!')
total = 0
for p in sorted(pathlib.Path("src").rglob("*.rs")):
    if p.name == "tests.rs" or "_tests" in p.name:
        continue  # extracted test-module file (T00 Q5), not production
    lines = p.read_text().splitlines()
    cut = next((i for i, l in enumerate(lines) if re.search(r"#\[cfg\([^\]]*\btest\b", l)), len(lines))
    hits = [(i + 1, l.strip()) for i, l in enumerate(lines[:cut]) if pat.search(l)]
    if hits:
        total += len(hits)
        print(f"{p}: {len(hits)}")
        for n, l in hits:
            print(f"  {p}:{n}: {l[:140]}")
print(f"TOTAL outside tests: {total}")
PY
else
echo "  python3 not available — not measured"
fi
echo

echo "## unsafe occurrences (src/)"
grep -rn 'unsafe' src --include='*.rs' || echo "  (none)"
echo

echo "## clippy: cargo clippy --all-targets -- -D warnings"
if cargo clippy --all-targets --locked -- -D warnings > /tmp/ember-quality-clippy.log 2>&1; then
  echo "PASS"
else
  echo "FAIL (tail of output; full log was /tmp/ember-quality-clippy.log during the run)"
  tail -n 30 /tmp/ember-quality-clippy.log || true
fi
echo

echo "## cargo deny / cargo audit"
if command -v cargo-deny >/dev/null 2>&1; then
  if cargo deny check > /tmp/ember-quality-deny.log 2>&1; then echo "cargo deny: PASS"; else echo "cargo deny: FAIL"; tail -n 30 /tmp/ember-quality-deny.log || true; fi
else
  echo "cargo deny: not installed — not measured"
fi
if command -v cargo-audit >/dev/null 2>&1; then
  if cargo audit > /tmp/ember-quality-audit.log 2>&1; then echo "cargo audit: PASS"; else echo "cargo audit: FAIL"; tail -n 30 /tmp/ember-quality-audit.log || true; fi
else
  echo "cargo audit: not installed — not measured"
fi
echo

echo "## coverage (cargo llvm-cov --summary-only)"
if cargo llvm-cov --version >/dev/null 2>&1; then
  cargo llvm-cov --summary-only 2>&1 | tail -n 40 || echo "coverage run failed"
else
  echo "not measured — cargo-llvm-cov not installed"
fi
echo

echo "## total test count"
count=$(cargo test --locked -- --list 2>/dev/null | grep -c ': test' || true)
echo "tests listed: $count"
