#!/usr/bin/env bash
# install.sh — one-line Ember installer/updater.
#
#   gh api repos/Freeman-death/Ember/contents/scripts/install.sh \
#     -H "Accept: application/vnd.github.raw+json" | bash
#
# Or from a checkout: ./scripts/install.sh [vVERSION]
#
# Downloads the latest GitHub release tarball for this platform,
# verifies its SHA-256 checksum, smoke-tests the binary, and installs
# it to ~/.local/bin/ember. Re-running updates in place.
#
# Overrides:
#   EMBER_VERSION=v0.1.0            pin a release (or pass it as an argument)
#   EMBER_INSTALL_DIR=/some/dir     install somewhere else
#   EMBER_REPO=owner/repo           install from a different fork
#
# The repo and its releases are private, so downloads are authenticated:
# an authenticated `gh` CLI is used when present, otherwise GH_TOKEN /
# GITHUB_TOKEN is passed to curl.
set -euo pipefail

REPO="${EMBER_REPO:-Freeman-death/Ember}"
INSTALL_DIR="${EMBER_INSTALL_DIR:-$HOME/.local/bin}"
TMP_BIN=""

fail() {
  echo "ERROR: $*" >&2
  exit 1
}

info() {
  echo "==> $*"
}

usage() {
  cat <<'EOF'
Usage: install.sh [vVERSION]

Install or update Ember from the latest GitHub release (or vVERSION if given).
One-line form (private repo — requires an authenticated gh CLI):

  gh api repos/Freeman-death/Ember/contents/scripts/install.sh \
    -H "Accept: application/vnd.github.raw+json" | bash

Pin a version in the piped form with:  ... | EMBER_VERSION=v0.1.0 bash

Environment:
  EMBER_VERSION=v0.1.0    release to install instead of the latest
  EMBER_INSTALL_DIR=DIR   install directory (default ~/.local/bin)
  EMBER_REPO=owner/repo   GitHub repo to download from
  GH_TOKEN / GITHUB_TOKEN token for curl downloads when gh is unavailable
EOF
}

# --- Arguments ---------------------------------------------------------------
VERSION_INPUT=""
for arg in "$@"; do
  case "$arg" in
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      fail "unknown option: $arg (see --help)"
      ;;
    *)
      [ -z "$VERSION_INPUT" ] || fail "unexpected extra argument: $arg"
      VERSION_INPUT="$arg"
      ;;
  esac
done
VERSION_INPUT="${VERSION_INPUT:-${EMBER_VERSION:-}}"

# --- Platform ----------------------------------------------------------------
OS="$(uname -s)"
ARCH="$(uname -m)"
case "${OS}/${ARCH}" in
  Darwin/arm64)
    PLATFORM="macos-arm64"
    ;;
  Linux/x86_64|Linux/amd64)
    PLATFORM="linux-x86_64"
    ;;
  *)
    fail "no prebuilt Ember binary for ${OS}/${ARCH} (only macOS arm64 and Linux x86_64 are shipped). Build from source instead:
  git clone https://github.com/${REPO}.git && cd ember && cargo build --release"
    ;;
esac

# --- Auth + latest-tag resolution ---------------------------------------------
github_token() {
  if [ -n "${GH_TOKEN:-}" ]; then
    printf '%s' "$GH_TOKEN"
    return 0
  fi
  if [ -n "${GITHUB_TOKEN:-}" ]; then
    printf '%s' "$GITHUB_TOKEN"
    return 0
  fi
  if command -v gh >/dev/null 2>&1; then
    gh auth token 2>/dev/null || true
  fi
}

resolve_latest_tag() {
  if command -v gh >/dev/null 2>&1; then
    local tag
    tag="$(gh release view --repo "$REPO" --json tagName -q .tagName 2>/dev/null || true)"
    if [ -n "$tag" ]; then
      printf '%s' "$tag"
      return 0
    fi
  fi
  local token api_out
  token="$(github_token)"
  if [ -n "$token" ]; then
    api_out="$(curl -fsSL -H "Authorization: Bearer $token" \
      -H "Accept: application/vnd.github+json" \
      "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null || true)"
  else
    api_out="$(curl -fsSL -H "Accept: application/vnd.github+json" \
      "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null || true)"
  fi
  printf '%s' "$api_out" \
    | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' \
    | head -n 1
}

if [ -n "$VERSION_INPUT" ]; then
  TAG="v${VERSION_INPUT#v}"
else
  TAG="$(resolve_latest_tag)"
  [ -n "$TAG" ] || fail "could not determine the latest Ember release for ${REPO}. The repo is private — authenticate first: gh auth login (or set GH_TOKEN)."
fi
VERSION="${TAG#v}"
ASSET="ember-${VERSION}-${PLATFORM}.tar.gz"

# --- Download -----------------------------------------------------------------
WORK_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$WORK_DIR"
  if [ -n "${TMP_BIN:-}" ] && [ -f "$TMP_BIN" ]; then
    rm -f "$TMP_BIN"
  fi
}
trap cleanup EXIT

info "Downloading ${ASSET} (${TAG})..."

downloaded=0
if command -v gh >/dev/null 2>&1; then
  if gh release download "$TAG" --repo "$REPO" \
      --pattern "$ASSET" --pattern "${ASSET}.sha256" --dir "$WORK_DIR"; then
    downloaded=1
  else
    echo "gh release download failed; falling back to curl..." >&2
  fi
fi

if [ "$downloaded" -eq 0 ]; then
  token="$(github_token)"
  base_url="https://github.com/${REPO}/releases/download/${TAG}"
  if [ -n "$token" ]; then
    curl -fsSL -H "Authorization: Bearer $token" \
      -o "${WORK_DIR}/${ASSET}" "${base_url}/${ASSET}" \
      || fail "download failed: ${base_url}/${ASSET} (check the release/tag exists; the repo is private — run 'gh auth login' or set GH_TOKEN)"
    curl -fsSL -H "Authorization: Bearer $token" \
      -o "${WORK_DIR}/${ASSET}.sha256" "${base_url}/${ASSET}.sha256" \
      || fail "download failed: ${base_url}/${ASSET}.sha256 (check the release/tag exists; the repo is private — run 'gh auth login' or set GH_TOKEN)"
  else
    curl -fsSL -o "${WORK_DIR}/${ASSET}" "${base_url}/${ASSET}" \
      || fail "download failed: ${base_url}/${ASSET} (check the release/tag exists; the repo is private — run 'gh auth login' or set GH_TOKEN)"
    curl -fsSL -o "${WORK_DIR}/${ASSET}.sha256" "${base_url}/${ASSET}.sha256" \
      || fail "download failed: ${base_url}/${ASSET}.sha256 (check the release/tag exists; the repo is private — run 'gh auth login' or set GH_TOKEN)"
  fi
fi

[ -f "${WORK_DIR}/${ASSET}" ] \
  || fail "expected asset ${ASSET} was not downloaded (no ${PLATFORM} asset on release ${TAG}?)"
[ -f "${WORK_DIR}/${ASSET}.sha256" ] \
  || fail "checksum file ${ASSET}.sha256 is missing from release ${TAG}"

# --- Verify -------------------------------------------------------------------
info "Verifying SHA-256 checksum..."
if command -v shasum >/dev/null 2>&1; then
  (cd "$WORK_DIR" && shasum -a 256 -c "${ASSET}.sha256" >/dev/null) \
    || fail "checksum mismatch for ${ASSET} — refusing to install"
elif command -v sha256sum >/dev/null 2>&1; then
  (cd "$WORK_DIR" && sha256sum -c "${ASSET}.sha256" >/dev/null) \
    || fail "checksum mismatch for ${ASSET} — refusing to install"
else
  fail "neither shasum nor sha256sum found; cannot verify the download"
fi

# --- Extract + smoke test (before touching any existing install) -------------- 
EXTRACT_DIR="${WORK_DIR}/extract"
mkdir -p "$EXTRACT_DIR"
tar -xzf "${WORK_DIR}/${ASSET}" -C "$EXTRACT_DIR" \
  || fail "could not extract ${ASSET}"

BIN="$(find "$EXTRACT_DIR" -type f -name ember | head -n 1)"
[ -n "$BIN" ] && [ -f "$BIN" ] \
  || fail "ember binary not found inside ${ASSET}"
chmod +x "$BIN" || fail "could not make the extracted binary executable"

SMOKE_OUT="$("$BIN" --help 2>&1 || true)"
case "$SMOKE_OUT" in
  *Ember*) ;;
  *) fail "the downloaded binary did not run (--help smoke test failed); it may not match this host (${OS}/${ARCH})" ;;
esac
INSTALLED_LINE="$(printf '%s' "$SMOKE_OUT" | head -n 1)"

# --- Install (atomic replace) -------------------------------------------------
mkdir -p "$INSTALL_DIR" || fail "could not create install directory: $INSTALL_DIR"
TMP_BIN="${INSTALL_DIR}/.ember.install.$$"
cp "$BIN" "$TMP_BIN" && chmod 0755 "$TMP_BIN" && mv -f "$TMP_BIN" "${INSTALL_DIR}/ember" \
  || fail "could not install to ${INSTALL_DIR}/ember"

TARGET="${INSTALL_DIR}/ember"
info "Installed ${INSTALLED_LINE:-ember ${TAG}} -> ${TARGET}"

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*)
    ;;
  *)
    rc_file=".bashrc"
    case "$(basename "${SHELL:-bash}")" in
      zsh) rc_file=".zshrc" ;;
      fish) rc_file=".config/fish/config.fish" ;;
    esac
    echo "NOTE: ${INSTALL_DIR} is not on your PATH. Add it, e.g.:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\"   # in ~/${rc_file}"
    ;;
esac

FOUND_EMBER="$(command -v ember || true)"
if [ -n "$FOUND_EMBER" ] && [ "$FOUND_EMBER" != "$TARGET" ]; then
  echo "NOTE: 'ember' in PATH resolves to ${FOUND_EMBER}; the freshly installed ${TARGET} will be used once ${INSTALL_DIR} precedes it on PATH." >&2
fi

echo "Smoke test it with: ember --doctor"
