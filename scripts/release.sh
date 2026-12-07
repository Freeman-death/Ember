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
# the tag-exists/pushed checks below, and only on --dry-run. The clean-tree
# and Cargo-version checks above still apply. On a publishing run this
# override is a hard error: a real release must never bypass the tag guard.
if [[ "${EMBER_RELEASE_SKIP_TAGCHECK:-}" == "1" ]]; then
  if [[ "$DRY_RUN" -ne 1 ]]; then
    fail "EMBER_RELEASE_SKIP_TAGCHECK=1 is only allowed with --dry-run. Unset EMBER_RELEASE_SKIP_TAGCHECK (or re-run with --dry-run) before publishing a release."
  fi
  echo "Skipping tag-exists/pushed check (EMBER_RELEASE_SKIP_TAGCHECK=1, dry-run only)."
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
  REMOTE_LINES="$(git ls-remote origin "refs/tags/$TAG" "refs/tags/${TAG}^{}")"
  if [[ -z "$REMOTE_LINES" ]]; then
    fail "tag $TAG is not pushed to origin. Push it first, then re-run:
  git push origin $TAG"
  fi
  # Compare the remote tag's commit to the local tag commit. For an
  # annotated tag the peeled ^{} ref names the commit; fall back to the
  # tag ref SHA (the commit itself for a lightweight tag).
  REMOTE_PEELED_SHA="$(printf '%s\n' "$REMOTE_LINES" | awk -v ref="refs/tags/${TAG}^{}" '$2 == ref {print $1; exit}')"
  REMOTE_TAG_SHA="$(printf '%s\n' "$REMOTE_LINES" | awk -v ref="refs/tags/${TAG}" '$2 == ref {print $1; exit}')"
  REMOTE_SHA="${REMOTE_PEELED_SHA:-$REMOTE_TAG_SHA}"
  if [[ -z "$REMOTE_SHA" ]]; then
    fail "tag $TAG is not pushed to origin. Push it first, then re-run:
  git push origin $TAG"
  fi
  if [[ "$REMOTE_SHA" != "$TAG_COMMIT" ]]; then
    fail "remote git tag $TAG on origin points at commit $REMOTE_SHA, not local tag commit $TAG_COMMIT. Re-push the tag so origin matches (git push -f origin $TAG), then re-run."
  fi
  echo "Tag $TAG exists at HEAD and is pushed to origin."
fi

# --- Preflight: Apple Silicon host and gh auth -----------------------------
echo "=== PREFLIGHT: host and gh auth ==="
# Checked here, before the CI gate and any builds: the macOS arm64 build
# below needs an Apple Silicon host, and a publishing run needs an
# authenticated gh. Failing late (after CI/Docker/Linux builds) wastes
# the whole run.
if [[ "$(uname -s)" != "Darwin" || "$(uname -m)" != "arm64" ]]; then
  fail "macOS arm64 build requires an Apple Silicon Mac (uname: $(uname -s)/$(uname -m)). Run this on the Mac, or use --dry-run on a Mac."
fi
echo "Apple Silicon host: $(uname -s)/$(uname -m)"
if [[ "$DRY_RUN" -eq 0 ]]; then
  command -v gh >/dev/null 2>&1 || fail "gh (GitHub CLI) not found in PATH; install it or use --dry-run."
  gh auth status >/dev/null 2>&1 || fail "gh is not authenticated. Run 'gh auth login' (or 'gh auth status' to check), then re-run."
  echo "gh authenticated."
fi

# --- Preflight: LICENSE present for packaging ------------------------------
echo "=== PREFLIGHT: LICENSE ==="
# Release tarballs include LICENSE (see Packaging). Fail here, before the
# CI gate and any build work, rather than cryptically at
# `cp LICENSE ...` under `set -e` after expensive builds.
[[ -f LICENSE ]] || fail "LICENSE file is missing: release tarballs must include LICENSE (ember README.md LICENSE) at packaging time. Add a LICENSE file to the repository root and commit it, then re-run."
echo "LICENSE present."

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
cp LICENSE dist/staging/linux-x86_64/LICENSE
echo "Linux binary staged: dist/staging/linux-x86_64/ember"

# --- Build: macOS arm64 (host) ---------------------------------------------
echo "=== BUILD: macOS arm64 (host) ==="
# Host build because Docker cannot produce macOS binaries.
# (The Apple Silicon uname guard lives in Preflight, above the CI gate.)
cargo build --release --locked
cp target/release/ember dist/staging/macos-arm64/ember
chmod +x dist/staging/macos-arm64/ember
cp README.md dist/staging/macos-arm64/README.md
cp LICENSE dist/staging/macos-arm64/LICENSE
echo "macOS binary staged: dist/staging/macos-arm64/ember"

# --- Package ---------------------------------------------------------------
echo "=== PACKAGE ==="
LINUX_TARBALL="dist/ember-${VERSION}-linux-x86_64.tar.gz"
MACOS_TARBALL="dist/ember-${VERSION}-macos-arm64.tar.gz"

# Re-check at packaging time (preflight already checks): tarballs must
# include LICENSE, so fail clearly rather than with a tar/cp error.
[[ -f LICENSE ]] || fail "LICENSE file is missing at packaging time: release tarballs must include LICENSE (ember README.md LICENSE). Add a LICENSE file to the repository root and commit it, then re-run."
tar -czf "$LINUX_TARBALL" -C dist/staging/linux-x86_64 ember README.md LICENSE
tar -czf "$MACOS_TARBALL" -C dist/staging/macos-arm64 ember README.md LICENSE

# Checksums recorded with bare filenames so `shasum -a 256 -c` works in dist/.
( cd dist && shasum -a 256 "$(basename "$LINUX_TARBALL")" > "$(basename "$LINUX_TARBALL").sha256" )
( cd dist && shasum -a 256 "$(basename "$MACOS_TARBALL")" > "$(basename "$MACOS_TARBALL").sha256" )

# Self-check: verify both freshly written checksums before any publish
# (and on --dry-run too), so a truncated/corrupt tarball never ships.
echo "Verifying checksums..."
( cd dist && shasum -a 256 -c "$(basename "$LINUX_TARBALL").sha256" )
( cd dist && shasum -a 256 -c "$(basename "$MACOS_TARBALL").sha256" )
echo "Checksums verified."

ASSETS=(
  "$LINUX_TARBALL"
  "${LINUX_TARBALL}.sha256"
  "$MACOS_TARBALL"
  "${MACOS_TARBALL}.sha256"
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
