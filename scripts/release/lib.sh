#!/usr/bin/env bash
# lib.sh — shared helpers for the Ember VPS release automation.
#
# Sourced by build.sh, publish.sh and watch.sh. Holds configuration defaults,
# logging, locking, the persisted state file, and small pure helpers. No side
# effects on source other than defining functions and default variables.
#
# Design notes live in docs/RELEASES.md.

# --- Logging ----------------------------------------------------------------
# All output is line-oriented so the Dokploy schedule-job log stays greppable.
log()  { printf '[%s] %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*"; }
warn() { printf '[%s] WARN: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2; }
die()  { printf '[%s] ERROR: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2; exit 1; }

# --- Configuration defaults -------------------------------------------------
# Every value can be overridden from the environment (Dokploy project env).
: "${EMBER_REPO:=Freeman-death/Ember}"
: "${EMBER_REMOTE:=https://github.com/${EMBER_REPO}.git}"
: "${EMBER_MAIN_REF:=refs/heads/main}"
: "${EMBER_STATE_DIR:=/var/lib/ember-release}"
: "${EMBER_WORK_DIR:=${EMBER_STATE_DIR}/work}"
: "${EMBER_DIST_DIR:=${EMBER_STATE_DIR}/dist}"
# Pinned Rust toolchain for reproducible builds (must match the VPS image).
: "${EMBER_RUST_TOOLCHAIN:=1.100.1}"
# Cap parallel codegen: the VPS has ~2.5 GiB RAM and must build both platforms
# sequentially. Override only on a host with more headroom.
: "${EMBER_BUILD_JOBS:=3}"
# Rust targets (fixed by the installer/update.rs contract).
: "${EMBER_LINUX_TARGET:=x86_64-unknown-linux-gnu}"
: "${EMBER_MACOS_TARGET:=aarch64-apple-darwin}"
# macOS floor: Big Sur 11.0, first Apple Silicon macOS. Never raise silently.
: "${EMBER_MACOS_FLOOR:=11.0}"
# osxcross (open-SDK) toolchain location. Required only for the macOS build.
: "${EMBER_OSXCROSS_DIR:=}"
# When 1, publishing is enabled. Publishing is fail-closed: it stays a no-op
# (build/verify only) unless this is explicitly 1 AND a token is present.
: "${EMBER_PUBLISH_ENABLED:=0}"
# Token lookup order: EMBER_PUBLISH_TOKEN_FILE (0600) then EMBER_PUBLISH_TOKEN.
: "${EMBER_PUBLISH_TOKEN_FILE:=}"
# Stable gating: the exact SHA that a human approved for stable publication.
# Read from a file so the approval is an out-of-band, auditable artifact.
: "${EMBER_STABLE_APPROVAL_FILE:=${EMBER_STATE_DIR}/stable-approved-sha}"
# Number of transient retries for network operations in the publisher.
: "${EMBER_PUBLISH_RETRIES:=3}"

# Paths inside the state dir.
EMBER_LOCK_FILE="${EMBER_STATE_DIR}/watch.lock"
EMBER_STATE_FILE="${EMBER_STATE_DIR}/state.env"

# --- Small helpers ----------------------------------------------------------

# Emit the Cargo [package] version of a checkout at $1 (default: cwd).
cargo_version() {
  local dir="${1:-.}"
  sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' \
    "${dir}/Cargo.toml" | head -n 1
}

# Canonicalise a directory argument to an absolute path. Prints the absolute
# path, or the argument unchanged when it cannot be resolved (so the caller's
# existing error checks still fire). Empty input prints nothing.
abs_dir() {
  local p="$1"
  [ -n "$p" ] || return 0
  ( cd "$p" 2>/dev/null && pwd ) || printf '%s' "$p"
}

# Rewrite the [package] version of $dir/Cargo.toml AND the matching
# `[[package]] name = "ember"` entry in $dir/Cargo.lock so a `--locked` build
# sees a coherent manifest. This is how a preview version (e.g.
# 0.1.0-preview.abc1234) is made to appear *in the binary* (main.rs reads
# env!("CARGO_PKG_VERSION")), not just in the tag and archive names.
#
# It edits only the local build checkout; the caller restores both files when
# done and nothing is ever committed or pushed. Cargo.lock must be updated in
# lockstep or `cargo build --locked` rejects the manifest ("lock file needs to
# be updated").
inject_version() {
  local dir="$1" new="$2" cur
  cur="$(cargo_version "$dir")"
  [ -n "$cur" ] || die "inject_version: no [package] version in ${dir}/Cargo.toml"
  [ "$cur" = "$new" ] && return 0
  # Cargo.toml: replace only the first top-level `version = "..."` (the
  # [package] one; dependency versions are inline `{ version = "..." }`).
  sed -i "0,/^version[[:space:]]*=[[:space:]]*\"[^\"]*\"/s//version = \"${new}\"/" \
    "${dir}/Cargo.toml"
  # Cargo.lock: replace the version inside the ember package block only.
  if [ -f "${dir}/Cargo.lock" ]; then
    awk -v new="$new" '
      /^\[\[package\]\]/ { in_pkg=0 }
      /^name = "ember"$/ { in_pkg=1 }
      in_pkg && /^version = / { sub(/version = ".*"/, "version = \"" new "\""); in_pkg=0 }
      { print }
    ' "${dir}/Cargo.lock" > "${dir}/Cargo.lock.inj.$$"
    mv -f "${dir}/Cargo.lock.inj.$$" "${dir}/Cargo.lock"
  fi
  [ "$(cargo_version "$dir")" = "$new" ] \
    || die "inject_version: failed to set version ${new} in ${dir}/Cargo.toml"
}

# Read a value from the persisted state file, or print nothing.
state_get() {
  local key="$1"
  [ -f "$EMBER_STATE_FILE" ] || return 0
  # shellcheck disable=SC1090
  sed -n "s/^${key}=//p" "$EMBER_STATE_FILE" | tail -n 1
}

# Write (upsert) a key=value into the persisted state file atomically.
state_set() {
  local key="$1" value="$2" tmp
  mkdir -p "$EMBER_STATE_DIR"
  tmp="${EMBER_STATE_FILE}.tmp.$$"
  if [ -f "$EMBER_STATE_FILE" ]; then
    grep -v -E "^${key}=" "$EMBER_STATE_FILE" > "$tmp" || true
  else
    : > "$tmp"
  fi
  printf '%s=%s\n' "$key" "$value" >> "$tmp"
  mv -f "$tmp" "$EMBER_STATE_FILE"
}

# Resolve the current tip SHA of the tracked branch without a local checkout.
main_sha() {
  git ls-remote "$EMBER_REMOTE" "$EMBER_MAIN_REF" 2>/dev/null \
    | awk 'NR==1 {print $1}'
}

# Fail unless $1 looks like a full 40-hex git SHA.
require_full_sha() {
  local sha="$1"
  case "$sha" in
    *[!0-9a-fA-F]*|'') die "not a full git SHA: '${sha}'" ;;
  esac
  [ "${#sha}" -eq 40 ] || die "not a full 40-char git SHA: '${sha}'"
}

short_sha() { printf '%s' "${1:0:7}"; }

# Prefix the SHA so even 0935221 is a non-numeric SemVer identifier.
release_version() {
  local version="$1" channel="$2" sha="$3"
  case "$channel" in
    preview) printf '%s-preview.g%s' "$version" "$(short_sha "$sha")" ;;
    stable) printf '%s' "$version" ;;
    *) die "invalid release channel" ;;
  esac
}

# Resolve the osxcross wrapper `bin` directory from a toolchain *root*, where
# the root is either:
#   * a packaged install: deploy/releases/Dockerfile copies osxcross's `target/`
#     to $EMBER_OSXCROSS_DIR, so the wrappers live in $EMBER_OSXCROSS_DIR/bin;
#   * a raw osxcross source checkout built with TARGET_DIR=<root>/target, so the
#     wrappers live in $EMBER_OSXCROSS_DIR/target/bin.
# Prints the directory containing the requested triple's clang wrapper, else the
# first layout dir that merely exists (so the caller's own wrapper check gives
# the sharper reason), else nothing when no layout dir exists at all.
# $1 = root (default: $EMBER_OSXCROSS_DIR); $2 = triple (default:
# $EMBER_OSXCROSS_TRIPLE, then aarch64-apple-darwin20.4).
osxcross_bin_dir() {
  local root="${1:-${EMBER_OSXCROSS_DIR:-}}"
  local triple="${2:-${EMBER_OSXCROSS_TRIPLE:-aarch64-apple-darwin20.4}}"
  [ -n "$root" ] || return 0
  local cand
  # Prefer a layout whose `bin` actually holds the requested cross wrapper.
  for cand in "${root}/bin" "${root}/target/bin"; do
    [ -x "${cand}/${triple}-clang" ] && { printf '%s' "$cand"; return 0; }
  done
  # Otherwise fall back to the first layout dir that exists.
  for cand in "${root}/bin" "${root}/target/bin"; do
    [ -d "$cand" ] && { printf '%s' "$cand"; return 0; }
  done
  return 0
}

# Resolve the publisher token, failing closed when absent. Prints the token.
# Only publish.sh calls this; builders must never hold the credential.
read_publish_token() {
  if [ -n "$EMBER_PUBLISH_TOKEN_FILE" ] && [ -f "$EMBER_PUBLISH_TOKEN_FILE" ]; then
    # The token file must not be group/world readable.
    local mode
    mode="$(stat -c '%a' "$EMBER_PUBLISH_TOKEN_FILE" 2>/dev/null || echo '?')"
    case "$mode" in
      600|400) ;;
      *) die "publish token file $EMBER_PUBLISH_TOKEN_FILE must be mode 0600 (found ${mode})" ;;
    esac
    tr -d '\r\n' < "$EMBER_PUBLISH_TOKEN_FILE"
    return 0
  fi
  if [ -n "${EMBER_PUBLISH_TOKEN:-}" ]; then
    printf '%s' "$EMBER_PUBLISH_TOKEN"
    return 0
  fi
  return 1
}

# Fail closed if a publish credential leaked into a builder's environment.
# build.sh calls this so a misconfigured service cannot build-and-publish.
assert_no_publish_token_in_env() {
  if [ -n "${EMBER_PUBLISH_TOKEN:-}" ]; then
    die "EMBER_PUBLISH_TOKEN is set in the builder environment; builders must not hold publish credentials (fail closed)"
  fi
  if [ -n "$EMBER_PUBLISH_TOKEN_FILE" ] && [ -f "$EMBER_PUBLISH_TOKEN_FILE" ]; then
    die "publish token file $EMBER_PUBLISH_TOKEN_FILE is readable by the builder; builders must not hold publish credentials (fail closed)"
  fi
}
