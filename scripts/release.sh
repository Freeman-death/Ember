#!/usr/bin/env bash
# release.sh — build release artifacts for a pushed Ember tag and publish
# a GitHub release.
#
# Usage: ./scripts/release.sh vVERSION [--dry-run]
#   vVERSION   Release tag/version, e.g. v0.1.0 (the leading v is stripped
#              to get VERSION for filenames and the Cargo.toml check).
#   --dry-run  Build and package everything, but do not publish a release.
#
# This script NEVER commits or pushes code. The tag must already exist,
# point at HEAD, and be pushed to origin by the maintainer before running.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

usage() {
  echo "Usage: ./scripts/release.sh vVERSION [--dry-run]" >&2
}

fail() {
  echo "ERROR: $*" >&2
  exit 1
}

# --- Parse arguments -------------------------------------------------------
TAG_ARG=""
DRY_RUN=0
for arg in "$@"; do
  case "$arg" in
    --dry-run)
      DRY_RUN=1
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "ERROR: unknown option: $arg" >&2
      usage
      exit 2
      ;;
    *)
      if [[ -n "$TAG_ARG" ]]; then
        echo "ERROR: unexpected extra argument: $arg" >&2
        usage
        exit 2
      fi
      TAG_ARG="$arg"
      ;;
  esac
done
if [[ -z "$TAG_ARG" ]]; then
  echo "ERROR: missing version/tag argument" >&2
  usage
  exit 2
fi

VERSION="${TAG_ARG#v}"
TAG="v${VERSION}"
[[ -n "$VERSION" ]] || fail "empty version in argument: $TAG_ARG"

if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "=== RELEASE (DRY-RUN) $TAG ==="
else
  echo "=== RELEASE $TAG ==="
fi

# --- Preflight: clean working tree -----------------------------------------
echo "=== PREFLIGHT: clean working tree ==="
# dist/ is build output (tarballs, checksums, staging) — not source — so it
# is excluded from the clean-tree check; everything else must be committed.
DIRTY_FILES="$(git status --porcelain -- . ':(exclude)dist')"
if [[ -n "$DIRTY_FILES" ]]; then
  fail "git working tree is not clean. Commit or stash your changes first (this script never commits):
$DIRTY_FILES"
fi
echo "Working tree clean."

# --- Preflight: Cargo.toml version matches the tag -------------------------
echo "=== PREFLIGHT: Cargo.toml version ==="
CARGO_VERSION="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' Cargo.toml | head -n 1)"
[[ -n "$CARGO_VERSION" ]] || fail "could not find a version line in Cargo.toml"
if [[ "$CARGO_VERSION" != "$VERSION" ]]; then
  fail "Cargo.toml version ($CARGO_VERSION) does not match release version ($VERSION). Bump the [package] version in Cargo.toml to $VERSION (and commit), or release v$CARGO_VERSION instead."
fi
echo "Cargo.toml version matches: $CARGO_VERSION"

# --- Preflight: tag exists at HEAD and is pushed ---------------------------
echo "=== PREFLIGHT: release tag ==="
# Testing override (undocumented): EMBER_RELEASE_SKIP_TAGCHECK=1 skips only
# the tag-exists/pushed checks below. The clean-tree and Cargo-version
# checks above still apply.
if [[ "${EMBER_RELEASE_SKIP_TAGCHECK:-}" == "1" ]]; then
  echo "Skipping tag-exists/pushed check (EMBER_RELEASE_SKIP_TAGCHECK=1)."
else
  HEAD_SHA="$(git rev-parse HEAD)"
  if ! git rev-parse -q --verify "refs/tags/$TAG" >/dev/null 2>&1; then
    fail "local git tag $TAG does not exist. Create and push it first, then re-run:
  git tag -a $TAG -m \"Ember $TAG\"
  git push origin $TAG"
  fi
  TAG_COMMIT="$(git rev-list -n 1 "$TAG")"
  if [[ "$TAG_COMMIT" != "$HEAD_SHA" ]]; then
    fail "local git tag $TAG points at commit $TAG_COMMIT, not HEAD ($HEAD_SHA). Move the tag to HEAD (git tag -f $TAG HEAD), push it (git push origin $TAG), then re-run."
  fi
  if [[ -z "$(git ls-remote origin "refs/tags/$TAG")" ]]; then
    fail "tag $TAG is not pushed to origin. Push it first, then re-run:
  git push origin $TAG"
  fi
  echo "Tag $TAG exists at HEAD and is pushed to origin."
fi

if [[ "$DRY_RUN" -eq 0 ]]; then
  command -v gh >/dev/null 2>&1 || fail "gh (GitHub CLI) not found in PATH; install it or use --dry-run."
fi

# --- CI gate ---------------------------------------------------------------
echo "=== CI GATE ==="
./scripts/ci.sh

# --- Build: Linux x86_64 (Docker) ------------------------------------------
echo "=== BUILD: Linux x86_64 (Docker) ==="
docker build --target build-x86_64 -t ember-build:linux-x86_64 .

mkdir -p dist/staging/linux-x86_64 dist/staging/macos-arm64

echo "Extracting Linux binary from Docker image..."
CONTAINER_ID="$(docker create ember-build:linux-x86_64)"
trap 'docker rm -f "$CONTAINER_ID" >/dev/null 2>&1 || true' EXIT
docker cp "$CONTAINER_ID:/app/target/x86_64-unknown-linux-gnu/release/ember" "dist/staging/linux-x86_64/ember"
docker rm -f "$CONTAINER_ID"
trap - EXIT
chmod +x dist/staging/linux-x86_64/ember
cp README.md dist/staging/linux-x86_64/README.md
echo "Linux binary staged: dist/staging/linux-x86_64/ember"

# --- Build: macOS arm64 (host) ---------------------------------------------
echo "=== BUILD: macOS arm64 (host) ==="
# Host build because Docker cannot produce macOS binaries.
if [[ "$(uname -s)" != "Darwin" || "$(uname -m)" != "arm64" ]]; then
  fail "macOS arm64 build requires an Apple Silicon Mac (uname: $(uname -s)/$(uname -m)). Run this on the Mac, or use --dry-run on a Mac."
fi
cargo build --release --locked
cp target/release/ember dist/staging/macos-arm64/ember
chmod +x dist/staging/macos-arm64/ember
cp README.md dist/staging/macos-arm64/README.md
echo "macOS binary staged: dist/staging/macos-arm64/ember"

# --- Package ---------------------------------------------------------------
echo "=== PACKAGE ==="
LINUX_TARBALL="dist/ember-${VERSION}-linux-x86_64.tar.gz"
MACOS_TARBALL="dist/ember-${VERSION}-macos-arm64.tar.gz"

bash scripts/release/archive.sh "$LINUX_TARBALL" dist/staging/linux-x86_64
bash scripts/release/archive.sh "$MACOS_TARBALL" dist/staging/macos-arm64

# Checksums recorded with bare filenames so `shasum -a 256 -c` works in dist/.
( cd dist && shasum -a 256 "$(basename "$LINUX_TARBALL")" > "$(basename "$LINUX_TARBALL").sha256" )
( cd dist && shasum -a 256 "$(basename "$MACOS_TARBALL")" > "$(basename "$MACOS_TARBALL").sha256" )

# install.sh ships as a standalone release asset too, so the installer
# itself can be fetched from a release (gh release download --pattern
# install.sh) as well as from the repo via the gh api one-liner.
ASSETS=(
  "$LINUX_TARBALL"
  "${LINUX_TARBALL}.sha256"
  "$MACOS_TARBALL"
  "${MACOS_TARBALL}.sha256"
  "scripts/install.sh"
)

echo "Artifacts:"
ls -lh "${ASSETS[@]}"
for f in "${LINUX_TARBALL}.sha256" "${MACOS_TARBALL}.sha256"; do
  cat "$f"
done

# --- Publish ---------------------------------------------------------------
echo "=== PUBLISH ==="
if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "Dry-run: skipping GitHub release publish. Assets that would be uploaded:"
  printf '  %s\n' "${ASSETS[@]}"
  echo "Dry-run complete. No release was published."
  exit 0
fi

if gh release view "$TAG" >/dev/null 2>&1; then
  echo "Release $TAG already exists — uploading assets with --clobber."
  gh release upload "$TAG" "${ASSETS[@]}" --clobber
else
  echo "Creating GitHub release $TAG..."
  CREATE_ARGS=(--title "Ember $TAG" --generate-notes)
  case "$TAG" in
    *-*) CREATE_ARGS+=(--prerelease) ;;
  esac
  gh release create "$TAG" "${ASSETS[@]}" "${CREATE_ARGS[@]}"
fi

RELEASE_URL="$(gh release view "$TAG" --json url -q .url 2>/dev/null || true)"
echo "=== DONE ==="
echo "Assets:"
printf '  %s\n' "${ASSETS[@]}"
if [[ -n "$RELEASE_URL" ]]; then
  echo "Release: $RELEASE_URL"
else
  echo "Release: published (tag $TAG) — run: gh release view $TAG"
fi
