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
# Public releases support anonymous curl downloads. gh and tokens are optional.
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
Public installation:

  curl -fsSL https://raw.githubusercontent.com/Freeman-death/Ember/main/scripts/install.sh | bash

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

fetch_release_file() {
  local url="$1" destination="$2" token status result=0
  local -a options=(-fsSL -o "$destination" -w '%{http_code}')
  token="$(github_token)"
  if [ -n "$token" ]; then
    options+=(-H "Authorization: Bearer $token")
  fi
  status="$(curl "${options[@]}" "$url")" || result=$?
  case "$result" in
    0) return 0 ;;
    5|6) fail "DNS lookup failed for GitHub. Check your network and proxy settings." ;;
    22)
      case "$status" in
        401) fail "GitHub rejected the credentials. Check GH_TOKEN or gh auth status." ;;
        403) fail "GitHub denied access. Check permissions and API rate limits." ;;
        404) fail "Release or asset unavailable at $url. Check the tag, platform and access." ;;
        *) fail "GitHub returned HTTP $status for $url" ;;
      esac ;;
    7|28) fail "GitHub network connection failed. Check connectivity and retry." ;;
    *) fail "Could not download $url (curl exit $result)." ;;
  esac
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
  fetch_release_file "https://api.github.com/repos/${REPO}/releases/latest" "$WORK_DIR/latest.json" || return 1
  sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' "$WORK_DIR/latest.json" | head -n 1
}

WORK_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$WORK_DIR"
  if [ -n "${TMP_BIN:-}" ] && [ -f "$TMP_BIN" ]; then
    rm -f "$TMP_BIN"
  fi
}
trap cleanup EXIT

if [ -n "$VERSION_INPUT" ]; then
  TAG="v${VERSION_INPUT#v}"
else
  TAG="$(resolve_latest_tag)"
  [ -n "$TAG" ] || fail "could not determine the latest Ember release for ${REPO}. Check the latest published release."
fi
VERSION="${TAG#v}"
ASSET="ember-${VERSION}-${PLATFORM}.tar.gz"

# --- Download -----------------------------------------------------------------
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
  base_url="https://github.com/${REPO}/releases/download/${TAG}"
  fetch_release_file "${base_url}/${ASSET}" "${WORK_DIR}/${ASSET}"
  fetch_release_file "${base_url}/${ASSET}.sha256" "${WORK_DIR}/${ASSET}.sha256"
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
