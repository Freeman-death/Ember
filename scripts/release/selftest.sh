#!/usr/bin/env bash
# selftest.sh — mock/failure tests for the release automation.
#
# Exercises watch.sh and publish.sh with fake `git` and `gh` so the
# control-flow guarantees can be checked without network, a real build, or a
# real release:
#   * a duplicate poll is a no-op (no second build, no duplicate release);
#   * a failed build advances no state and queues no publish;
#   * an overlapping tick takes no work (flock);
#   * a stable release is held without an exact-SHA approval;
#   * an upload failure or a checksum mismatch leaves the release a DRAFT;
#   * a published release is never clobbered;
#   * inject_version rewrites Cargo.toml and its Cargo.lock entry in lockstep;
#   * ci.sh resolves a relative EMBER_CI_SRC to an absolute path.
#
# Usage: scripts/release/selftest.sh
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${HERE}/../.." && pwd)"
TMP="$(mktemp -d)"
if [ "${EMBER_SELFTEST_KEEP:-0}" = "1" ]; then
  echo "selftest: keeping workdir at $TMP"
else
  trap 'rm -rf "$TMP"' EXIT
fi

PASS=0; FAIL=0
ok()  { printf 'ok   - %s\n' "$1"; PASS=$((PASS+1)); }
bad() { printf 'FAIL - %s\n' "$1"; FAIL=$((FAIL+1)); }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

BIN="$TMP/bin"; mkdir -p "$BIN"

# ---------------------------------------------------------------------------
# Fake git: answers ls-remote with $FAKE_MAIN_SHA and fabricates a checkout.
# ---------------------------------------------------------------------------
cat > "$BIN/git" <<'GIT'
#!/usr/bin/env bash
dir="."; args=()
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-C" ]; then dir="$2"; shift 2; else args+=("$1"); shift; fi
done
cmd="${args[0]:-}"
case "$cmd" in
  ls-remote) printf '%s\trefs/heads/main\n' "${FAKE_MAIN_SHA:-0000000000000000000000000000000000000000}"; ;;
  rev-parse) cat "$dir/HEAD_SHA" 2>/dev/null || echo unknown ;;
  init) mkdir -p "$dir/.git" ;;
  remote) : ;;
  fetch)
    printf '%s' "${FAKE_MAIN_SHA:-}" > "$dir/HEAD_SHA"
    printf '[package]\nname = "ember"\nversion = "0.1.0"\n' > "$dir/Cargo.toml" ;;
  checkout) : ;;
  tag) printf '%s' "${FAKE_MAIN_SHA:-}" > "$dir/.tagged" ;;
  push) : ;;
  *) : ;;
esac
GIT
chmod +x "$BIN/git"

# ---------------------------------------------------------------------------
# Fake gh: a tiny stateful GitHub release API.
#   FAKE_GH_UPLOAD_FAIL=1  -> release upload returns non-zero
#   FAKE_GH_CORRUPT=1      -> stored tarball bytes are corrupted
# State lives in $GH_STATE (a directory): $GH_STATE/state, $GH_STATE/assets/*
# ---------------------------------------------------------------------------
cat > "$BIN/gh" <<'GH'
#!/usr/bin/env bash
S="$GH_STATE"
sub="$1"; verb="$2"; tag="$3"; shift 3 || true
args=("$@")
state="none"; [ -f "$S/state" ] && state="$(cat "$S/state")"
json() {
  printf '{"tagName":"%s","isDraft":%s,"isPrerelease":%s,"url":"https://x/%s","assets":[' "$tag" "$1" "$2" "$tag"
  first=1
  for f in "$S"/assets/*; do [ -e "$f" ] || continue
    [ $first -eq 1 ] || printf ','; first=0
    printf '{"name":"%s"}' "$(basename "$f")"; done
  printf ']}'
}
case "$sub $verb" in
  "release view")
    if [ "$state" = "none" ]; then echo "release not found" >&2; exit 1; fi
    case "${args[*]:-}" in
      *isDraft*) [ "$state" = "draft" ] && json true false || json false true ;;
      *) json "$([ "$state" = draft ] && echo true || echo false)" "$([ "$state" = preview ] && echo true || echo false)" ;;
    esac ;;
  "release create")
    mkdir -p "$S/assets"; echo draft > "$S/state"; echo true > "$S/prerelease"
    case "${args[*]} ${tag}" in *prerelease*) echo true > "$S/prerelease";; esac ;;
  "release upload")
    if [ "${FAKE_GH_UPLOAD_FAIL:-0}" = "1" ]; then echo "upload boom" >&2; exit 1; fi
    mkdir -p "$S/assets"
    for f in "${args[@]}"; do
      [ -f "$f" ] || continue
      if [ "${FAKE_GH_CORRUPT:-0}" = "1" ]; then printf 'CORRUPT' > "$S/assets/$(basename "$f")"
      else cp "$f" "$S/assets/$(basename "$f")"; fi
    done ;;
  "release download")
    d="$S"
    prev=""
    for a in "${args[@]}"; do [ "$prev" = "--dir" ] && d="$a"; prev="$a"; done
    mkdir -p "$d"
    for f in "$S"/assets/*.tar.gz "$S"/assets/*.sha256 "$S"/assets/install.sh; do
      [ -e "$f" ] && cp "$f" "$d/$(basename "$f")"
    done ;;
  "release edit")
    case "${args[*]}" in *--draft=false*) echo published > "$S/state" ;; esac ;;
  *) : ;;
esac
exit 0
GH
chmod +x "$BIN/gh"
[ -x "$BIN/gh" ] || true

export PATH="$BIN:$PATH"
export EMBER_BUILD_JOBS=1
export FAKE_MAIN_SHA_S1="1111111111111111111111111111111111111111"
export FAKE_MAIN_SHA_S2="2222222222222222222222222222222222222222"
export FAKE_MAIN_SHA_S3="3333333333333333333333333333333333333333"

# --- Sandbox for the watch tests (build.sh is stubbed) ----------------------
WB="$TMP/watch"; mkdir -p "$WB/release"
cp "$HERE/lib.sh" "$HERE/watch.sh" "$WB/release/"
# build.sh stub: records each call, honours FAKE_BUILD_RC.
cat > "$WB/release/build.sh" <<'STUB'
#!/usr/bin/env bash
echo "BUILD $*" >> "$BUILD_LOG"
exit "${FAKE_BUILD_RC:-0}"
STUB
chmod +x "$WB/release/build.sh"

export BUILD_LOG="$WB/builds.log"; : > "$BUILD_LOG"
export EMBER_STATE_DIR="$WB/state"
export EMBER_REMOTE="https://example.invalid/Ember.git"
export EMBER_PUBLISH_ENABLED=0

echo "== duplicate poll is a no-op =="
FAKE_MAIN_SHA="$FAKE_MAIN_SHA_S1" "$WB/release/watch.sh" --once >"$WB/t1.log" 2>&1
check "first tick builds S1"        '[ "$(cat "$WB/state/state.env" | sed -n "s/^last_built_sha=//p")" = "$FAKE_MAIN_SHA_S1" ]'
check "first tick queues a publish" '[ -f "$WB/state/pending/$FAKE_MAIN_SHA_S1.pending" ]'
FAKE_MAIN_SHA="$FAKE_MAIN_SHA_S1" "$WB/release/watch.sh" --once >"$WB/t2.log" 2>&1
check "duplicate tick logs no-op"   'grep -q "no-op" "$WB/t2.log"'
check "duplicate tick built once"   '[ "$(grep -c BUILD "$BUILD_LOG")" -eq 1 ]'
check "no second pending record"    '[ "$(ls "$WB/state/pending" | wc -l)" -eq 1 ]'

echo "== a new tip rebuilds =="
FAKE_MAIN_SHA="$FAKE_MAIN_SHA_S2" "$WB/release/watch.sh" --once >"$WB/t3.log" 2>&1
check "second SHA builds"           '[ "$(grep -c BUILD "$BUILD_LOG")" -eq 2 ]'
check "second SHA queued"           '[ -f "$WB/state/pending/$FAKE_MAIN_SHA_S2.pending" ]'

echo "== a failed build advances nothing and queues no publish =="
FAKE_BUILD_RC=1 FAKE_MAIN_SHA="$FAKE_MAIN_SHA_S3" "$WB/release/watch.sh" --once >"$WB/t4.log" 2>&1
RC=$?
check "failed build returns nonzero" '[ "$RC" -ne 0 ]'
check "state still points at S2"    '[ "$(sed -n "s/^last_built_sha=//p" "$WB/state/state.env")" = "$FAKE_MAIN_SHA_S2" ]'
check "no pending record for S3"    '[ ! -f "$WB/state/pending/$FAKE_MAIN_SHA_S3.pending" ]'

echo "== overlapping tick takes no work (flock) =="
mkdir -p "$WB/state"
exec 9>"$WB/state/watch.lock"; flock -n 9
FAKE_MAIN_SHA="$FAKE_MAIN_SHA_S2" "$WB/release/watch.sh" --once >"$WB/t5.log" 2>&1
check "locked tick logs skip"       'grep -q "holds the lock; skipping" "$WB/t5.log"'
exec 9>&- || true

# --- Publish tests ----------------------------------------------------------
echo "== publish: upload failure leaves the release a DRAFT =="
PB="$TMP/pub"; DIST="$PB/dist"; ST="$PB/ghstate"; mkdir -p "$DIST" "$ST"
V="0.1.0-preview.1111111"
for a in "ember-$V-linux-x86_64.tar.gz" "ember-$V-macos-arm64.tar.gz"; do
  printf 'payload %s' "$a" > "$DIST/$a"
  ( cd "$DIST" && sha256sum "$a" > "$a.sha256" )
done
printf 'installer' > "$DIST/install.sh"
run_publish() {
  EMBER_DIST_DIR="$DIST" EMBER_REPO="Freeman-death/Ember" EMBER_PUBLISH_TOKEN="fake" \
    GH_STATE="$ST" "$@" "$HERE/publish.sh" --sha "$FAKE_MAIN_SHA_S1" --version "$V" --channel preview
}
FAKE_GH_UPLOAD_FAIL=1 run_publish >"$PB/p1.log" 2>&1; RC=$?
check "upload failure returns nonzero" '[ "$RC" -ne 0 ]'
check "release is still a draft"       '[ "$(cat "$ST/state")" = "draft" ]'

echo "== publish: checksum mismatch leaves the release a DRAFT =="
rm -rf "$ST"; mkdir -p "$ST"
FAKE_GH_CORRUPT=1 run_publish >"$PB/p2.log" 2>&1; RC=$?
check "corrupt download returns nonzero" '[ "$RC" -ne 0 ]'
check "release still a draft"            '[ "$(cat "$ST/state")" = "draft" ]'

echo "== publish: happy path flips draft -> published =="
rm -rf "$ST"; mkdir -p "$ST"
run_publish >"$PB/p3.log" 2>&1; RC=$?
check "happy path succeeds"              '[ "$RC" -eq 0 ]'
check "release is published"             '[ "$(cat "$ST/state")" = "published" ]'

echo "== publish: an already-published release is never clobbered =="
echo published > "$ST/state"
run_publish >"$PB/p4.log" 2>&1; RC=$?
check "re-publish refused"               '[ "$RC" -ne 0 ]'
check "refusal names the reason"         'grep -q "refusing to clobber" "$PB/p4.log"'

echo "== publish: stable is HOLD until the exact SHA is approved =="
S4="4444444444444444444444444444444444444444"
rm -rf "$ST"; mkdir -p "$ST"
EMBER_DIST_DIR="$DIST" EMBER_REPO="Freeman-death/Ember" EMBER_PUBLISH_TOKEN="fake" GH_STATE="$ST" \
  EMBER_STABLE_APPROVAL_FILE="$PB/approved" \
  "$HERE/publish.sh" --sha "$FAKE_MAIN_SHA_S1" --version "$V" --channel stable >"$PB/p5.log" 2>&1
RC=$?
check "unapproved stable held (rc=3)"     '[ "$RC" -eq 3 ]'
check "held release was never created"   '[ ! -f "$ST/state" ]'
printf '%s\n' "$FAKE_MAIN_SHA_S1" > "$PB/approved"
EMBER_DIST_DIR="$DIST" EMBER_REPO="Freeman-death/Ember" EMBER_PUBLISH_TOKEN="fake" GH_STATE="$ST" \
  EMBER_STABLE_APPROVAL_FILE="$PB/approved" \
  "$HERE/publish.sh" --sha "$FAKE_MAIN_SHA_S1" --version "$V" --channel stable >"$PB/p6.log" 2>&1
check "approved stable publishes"        '[ "$(cat "$ST/state")" = "published" ]'

echo "== inject_version rewrites manifest + lock coherently =="
IV="$TMP/inj"; mkdir -p "$IV"
cat > "$IV/Cargo.toml" <<'TOML'
[package]
name = "ember"
version = "0.1.0"

[dependencies]
serde = { version = "1", features = ["derive"] }
TOML
cat > "$IV/Cargo.lock" <<'LOCK'
[[package]]
name = "serde"
version = "1.0.200"

[[package]]
name = "ember"
version = "0.1.0"
dependencies = ["serde"]
LOCK
( . "$HERE/lib.sh" && inject_version "$IV" "0.1.0-preview.abc1234" ) >"$TMP/inj.log" 2>&1
check "Cargo.toml package version injected" \
  '[ "$(sed -n "s/^version = \"\(.*\)\"/\1/p" "$IV/Cargo.toml" | head -n1)" = "0.1.0-preview.abc1234" ]'
check "Cargo.lock ember entry updated" \
  '[ "$(awk "/^name = \"ember\"$/{f=1;next} f&&/^version = /{print;exit}" "$IV/Cargo.lock")" = "version = \"0.1.0-preview.abc1234\"" ]'
check "Cargo.lock dependency version untouched" \
  'grep -qx "version = \"1.0.200\"" "$IV/Cargo.lock"'

echo "== ci.sh resolves a relative EMBER_CI_SRC to an absolute path =="
CIROOT="$TMP/cisrc"; mkdir -p "$CIROOT/subrepo/.git" "$TMP/cibin"
cat > "$TMP/cibin/cargo" <<'CARGOSTUB'
#!/usr/bin/env bash
printf 'CARGO_PWD=%s\n' "$PWD" >> "$CARGOLOG"
exit 0
CARGOSTUB
chmod +x "$TMP/cibin/cargo"
CARGOLOG="$TMP/cargo.log"; : > "$CARGOLOG"; export CARGOLOG
( cd "$CIROOT" && PATH="$TMP/cibin:$PATH" EMBER_CI_MODE=native EMBER_CI_SRC=subrepo \
    "$ROOT/scripts/ci.sh" ) >"$TMP/ci-rel.log" 2>&1
RC=$?
check "relative --src-dir ci gate rc=0" '[ "$RC" -eq 0 ]'
check "ci gate ran in the absolute src dir" \
  '[ "$(sed -n "s/^CARGO_PWD=//p" "$CARGOLOG" | head -n1)" = "$(cd "$CIROOT/subrepo" && pwd)" ]'

echo
echo "== selftest summary: ${PASS} passed, ${FAIL} failed =="
[ "$FAIL" -eq 0 ]
