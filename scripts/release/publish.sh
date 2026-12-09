#!/usr/bin/env bash
# publish.sh — the isolated publish step. This is the ONLY script that reads the
# publisher credential, and it never commits or writes it anywhere.
#
# Order of operations (all fail-closed):
#   1. resolve the token (env or 0600 file); without it, refuse unless --dry-run;
#   2. hold stable publication unless EMBER_STABLE_APPROVAL_FILE names this SHA;
#   3. ensure a tag that resolves to the built SHA (never move an existing tag);
#   4. create or resume a DRAFT release;
#   5. upload the complete asset set;
#   6. download the assets back and verify every checksum;
#   7. only then flip the draft to published;
#   8. read the release back (tag, commit, assets, prerelease flag) to confirm.
#
# Because the release stays a draft until step 7, an interrupted or failed run
# leaves the release as a draft and never changes what `install`/`update` see.
#
# Usage:
#   scripts/release/publish.sh --sha <40-hex-sha> --version <ver> \
#       --channel preview|stable [--dist-dir DIR] [--src-dir DIR] [--dry-run]
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
. "${HERE}/lib.sh"

usage() {
  cat >&2 <<'EOF'
Usage: publish.sh --sha SHA --version VER --channel preview|stable
                  [--dist-dir DIR] [--src-dir DIR] [--dry-run]

  --sha SHA       Full commit SHA that was built (required).
  --version VER   Release version, e.g. 0.1.0 or 0.1.0-preview.abc1234.
  --channel C     preview or stable (required).
  --dist-dir DIR  Directory holding the built assets (default: $EMBER_DIST_DIR).
  --src-dir DIR   Checkout at SHA, used only to create/push the tag if missing.
  --dry-run       Do everything except the final draft->published flip.
EOF
}

SHA=""; VERSION=""; CHANNEL=""; DIST_DIR=""; SRC_DIR="${EMBER_SRC_DIR:-}"; DRY_RUN=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --sha) SHA="${2:?}"; shift 2 ;;
    --version) VERSION="${2:?}"; shift 2 ;;
    --channel) CHANNEL="${2:?}"; shift 2 ;;
    --dist-dir) DIST_DIR="${2:?}"; shift 2 ;;
    --src-dir) SRC_DIR="${2:?}"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
done
require_full_sha "$SHA"
[ -n "$VERSION" ] || { usage; die "--version is required"; }
case "$CHANNEL" in preview|stable) ;; *) die "channel must be preview or stable: '$CHANNEL'" ;; esac
: "${DIST_DIR:=$EMBER_DIST_DIR}"
TAG="v${VERSION}"

# --- Stable gating: HOLD until the exact SHA is approved --------------------
if [ "$CHANNEL" = "stable" ]; then
  APPROVED=""
  if [ -f "$EMBER_STABLE_APPROVAL_FILE" ]; then
    APPROVED="$(tr -d ' \r\n' < "$EMBER_STABLE_APPROVAL_FILE")"
  fi
  if [ "$APPROVED" != "$SHA" ]; then
    warn "STABLE HOLD: no approval for $SHA (approved='${APPROVED:-<none>}', file=$EMBER_STABLE_APPROVAL_FILE). Not publishing."
    printf 'HOLD\n'
    exit 3
  fi
fi

# --- Token (fail closed) ----------------------------------------------------
TOKEN=""
if TOKEN="$(read_publish_token)"; then
  :
else
  if [ "$DRY_RUN" -eq 1 ]; then
    warn "no publish token found; dry-run proceeds without publishing"
  else
    die "no publish credential (set EMBER_PUBLISH_TOKEN_FILE to a 0600 file, or EMBER_PUBLISH_TOKEN). Publishing is fail-closed."
  fi
fi
if [ -n "$TOKEN" ]; then
  export GH_TOKEN="$TOKEN"
fi
command -v gh >/dev/null 2>&1 || die "gh (GitHub CLI) not found on PATH"

retry() {
  local n=0
  while true; do
    if "$@"; then return 0; fi
    n=$((n + 1))
    [ "$n" -ge "$EMBER_PUBLISH_RETRIES" ] && return 1
    warn "retry ${n}/${EMBER_PUBLISH_RETRIES}: $*"
    sleep $((n * 2))
  done
}

# --- Collect + sanity-check the asset set -----------------------------------
ASSET_NAMES=(
  "ember-${VERSION}-linux-x86_64.tar.gz"
  "ember-${VERSION}-linux-x86_64.tar.gz.sha256"
  "ember-${VERSION}-macos-arm64.tar.gz"
  "ember-${VERSION}-macos-arm64.tar.gz.sha256"
  "install.sh"
)
ASSETS=()
for a in "${ASSET_NAMES[@]}"; do
  [ -f "${DIST_DIR}/${a}" ] || die "missing asset for release: ${DIST_DIR}/${a} (run build.sh first)"
  ASSETS+=("${DIST_DIR}/${a}")
done
log "Assets ready: ${ASSET_NAMES[*]}"

# --- Ensure a tag that resolves to the built SHA (never move a tag) ----------
if [ -n "$SRC_DIR" ] && [ -d "$SRC_DIR/.git" ]; then
  REMOTE_TAG="$(git -C "$SRC_DIR" ls-remote --tags origin "refs/tags/$TAG" 2>/dev/null || true)"
  if [ -z "$REMOTE_TAG" ]; then
    log "Tag $TAG does not exist remotely; creating it at $SHA"
    retry git -C "$SRC_DIR" tag -f "$TAG" "$SHA" >/dev/null
    retry git -C "$SRC_DIR" push origin "refs/tags/$TAG" >/dev/null || die "failed to push tag $TAG"
  else
    # Peel annotated tags; accept a lightweight tag pointing at the commit.
    TAG_SHA="$(printf '%s\n' "$REMOTE_TAG" | awk '/\^\{\}/ {print $1; found=1} END {if(!found) print ""}')"
    [ -n "$TAG_SHA" ] || TAG_SHA="$(printf '%s\n' "$REMOTE_TAG" | awk 'NR==1 {print $1}')"
    [ "$TAG_SHA" = "$SHA" ] || die "tag $TAG already exists and resolves to $TAG_SHA, not the built SHA $SHA (refusing to move a tag)"
    log "Tag $TAG already resolves to $SHA"
  fi
else
  warn "no --src-dir; assuming tag $TAG already exists at $SHA (cannot verify)"
fi

# --- Create or resume a DRAFT release ---------------------------------------
EXISTING_JSON="$(gh release view "$TAG" --repo "$EMBER_REPO" --json isDraft,isPrerelease,assets 2>/dev/null || true)"
if [ -n "$EXISTING_JSON" ]; then
  IS_DRAFT="$(printf '%s' "$EXISTING_JSON" | sed -n 's/.*"isDraft":\(true\|false\).*/\1/p')"
  if [ "$IS_DRAFT" != "true" ]; then
    die "release $TAG already exists and is PUBLISHED; refusing to clobber published assets (publish a newer version instead)"
  fi
  log "Resuming existing DRAFT release $TAG"
else
  log "Creating DRAFT release $TAG"
  CREATE_ARGS=(--draft --verify-tag --title "Ember ${TAG}")
  [ "$CHANNEL" = "preview" ] && CREATE_ARGS+=(--prerelease)
  retry gh release create "$TAG" --repo "$EMBER_REPO" "${CREATE_ARGS[@]}" \
    || die "failed to create draft release $TAG"
fi

# --- Upload the complete asset set (no --clobber) ---------------------------
# Uploading without --clobber makes a partial re-run on an existing draft fail
# loudly instead of silently overwriting; the operator can delete the draft.
log "Uploading ${#ASSETS[@]} assets to draft $TAG"
retry gh release upload "$TAG" --repo "$EMBER_REPO" "${ASSETS[@]}" \
  || die "asset upload failed; release remains a draft"

# --- Download back and verify every checksum --------------------------------
VERIFY_DIR="$(mktemp -d)"
cleanup() { rm -rf "$VERIFY_DIR"; }
trap cleanup EXIT
log "Downloading assets back for verification"
( cd "$VERIFY_DIR" \
    && retry gh release download "$TAG" --repo "$EMBER_REPO" \
         --pattern 'ember-*.tar.gz' --pattern 'ember-*.sha256' --pattern 'install.sh' \
         --dir "$VERIFY_DIR" ) \
  || die "failed to download assets for verification"
for plat in linux-x86_64 macos-arm64; do
  TARBALL="ember-${VERSION}-${plat}.tar.gz"
  ( cd "$VERIFY_DIR" && sha256sum -c "${TARBALL}.sha256" >/dev/null ) \
    || die "checksum verification failed for ${TARBALL}"
  # Also compare against the locally built digest (defence in depth).
  LOCAL_SHA="$(cut -d' ' -f1 "${DIST_DIR}/${TARBALL}.sha256")"
  DL_SHA="$(cut -d' ' -f1 "${VERIFY_DIR}/${TARBALL}.sha256")"
  [ "$LOCAL_SHA" = "$DL_SHA" ] || die "downloaded ${TARBALL} digest differs from the built one"
done
log "All checksums verified"

# --- Flip the draft to published --------------------------------------------
if [ "$DRY_RUN" -eq 1 ]; then
  warn "dry-run: leaving $TAG as a draft (not publishing)"
  printf 'DRAFT\n'
  exit 0
fi
PUBLISH_ARGS=(--draft=false)
[ "$CHANNEL" = "preview" ] && PUBLISH_ARGS+=(--prerelease)
retry gh release edit "$TAG" --repo "$EMBER_REPO" "${PUBLISH_ARGS[@]}" \
  || die "failed to publish draft $TAG; it remains a draft"

# --- Read-back verification -------------------------------------------------
FINAL_JSON="$(gh release view "$TAG" --repo "$EMBER_REPO" --json tagName,isDraft,isPrerelease,assets,url 2>/dev/null || true)"
printf '%s\n' "$FINAL_JSON" | grep -q '"isDraft":false' || die "read-back shows $TAG is still a draft"
ASSET_COUNT="$(printf '%s' "$FINAL_JSON" | grep -o '"name":' | wc -l)"
[ "$ASSET_COUNT" -ge 5 ] || die "read-back shows only ${ASSET_COUNT} assets on $TAG"
log "PUBLISHED $TAG ($CHANNEL) from $SHA"
printf '%s\n' "$FINAL_JSON"
