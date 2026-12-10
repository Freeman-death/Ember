#!/usr/bin/env bash
# build.sh — build and package both Ember release archives from one pinned SHA.
#
# Split out of the old manual scripts/release.sh (Mac-only, single-host,
# Docker-Linux + host-macOS). This script:
#   * refuses to run with a publish credential in its environment (fail closed);
#   * pins the Rust toolchain and honours Cargo.lock (--locked);
#   * runs the CI gate (fmt + clippy + tests) before building;
#   * builds Linux natively and macOS aarch64 by cross-compiling with
#     osxcross + the open-source SDK (never Apple's proprietary SDK);
#   * verifies the macOS Mach-O (arm64, minimum-OS == floor);
#   * packages archives + checksums with the exact names the installer and
#     `ember update` expect, and ships install.sh as an asset;
#   * writes a manifest with the SHA, toolchain versions and digests.
#
# It NEVER tags, pushes, uploads or publishes — that is publish.sh's job.
#
# Usage:
#   scripts/release/build.sh --sha <40-hex-sha> [--channel preview|stable] [--out-dir DIR]
#
# Env: see lib.sh and docs/RELEASES.md.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${HERE}/../.." && pwd)"
# shellcheck source=lib.sh
. "${HERE}/lib.sh"

usage() {
  cat >&2 <<'EOF'
Usage: build.sh --sha <40-hex-sha> [--channel preview|stable] [--out-dir DIR]

  --sha SHA       Full commit SHA to build (required).
  --channel C     preview (default) or stable. Controls the version string.
  --out-dir DIR   Where to write archives (default: $EMBER_DIST_DIR).
  --src-dir DIR   Use an existing checkout at SHA instead of fetching one.
  -h, --help      Show this help.
EOF
}

SHA=""
CHANNEL="preview"
OUT_DIR=""
SRC_DIR="${EMBER_SRC_DIR:-}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --sha) SHA="${2:?}"; shift 2 ;;
    --channel) CHANNEL="${2:?}"; shift 2 ;;
    --out-dir) OUT_DIR="${2:?}"; shift 2 ;;
    --src-dir) SRC_DIR="${2:?}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
done
[ -n "$SHA" ] || { usage; die "--sha is required"; }
require_full_sha "$SHA"
case "$CHANNEL" in preview|stable) ;; *) die "channel must be preview or stable: '$CHANNEL'" ;; esac
: "${OUT_DIR:=$EMBER_DIST_DIR}"
# Canonicalise relative paths up front: this script does not cd, but it is
# sourced/run from several places and a relative --src-dir/--out-dir must not
# break when the calling directory differs.
OUT_DIR="$(abs_dir "$OUT_DIR")"
[ -z "$SRC_DIR" ] || SRC_DIR="$(abs_dir "$SRC_DIR")"
mkdir -p "$OUT_DIR" "$EMBER_WORK_DIR"

# --- Fail closed: no publish credential in the builder ----------------------
assert_no_publish_token_in_env

# --- Toolchain gate ---------------------------------------------------------
command -v cargo >/dev/null 2>&1 || die "cargo not found on PATH"
RUSTC_VERSION="$(rustc --version 2>/dev/null | awk '{print $2}')"
CARGO_VERSION_STR="$(cargo --version 2>/dev/null | awk '{print $2}')"
log "Rust toolchain: rustc ${RUSTC_VERSION}, cargo ${CARGO_VERSION_STR}"
if [ "$RUSTC_VERSION" != "$EMBER_RUST_TOOLCHAIN" ] && [ "${EMBER_ALLOW_ANY_TOOLCHAIN:-0}" != "1" ]; then
  die "rustc ${RUSTC_VERSION} != pinned EMBER_RUST_TOOLCHAIN ${EMBER_RUST_TOOLCHAIN} (set EMBER_ALLOW_ANY_TOOLCHAIN=1 to override)"
fi
command -v git >/dev/null 2>&1 || die "git not found on PATH"

# --- Isolated checkout of the exact SHA -------------------------------------
if [ -n "$SRC_DIR" ]; then
  [ -d "$SRC_DIR/.git" ] || die "--src-dir is not a git checkout: $SRC_DIR"
  HEAD_SHA="$(git -C "$SRC_DIR" rev-parse HEAD)"
  [ "$HEAD_SHA" = "$SHA" ] || die "--src-dir HEAD $HEAD_SHA != --sha $SHA"
  BUILD_SRC="$SRC_DIR"
  log "Using existing checkout at $BUILD_SRC ($SHA)"
else
  BUILD_SRC="${EMBER_WORK_DIR}/src-${SHA}"
  if [ ! -d "$BUILD_SRC/.git" ]; then
    log "Fetching $SHA from $EMBER_REMOTE"
    mkdir -p "$BUILD_SRC"
    git -C "$BUILD_SRC" init -q
    git -C "$BUILD_SRC" remote add origin "$EMBER_REMOTE" 2>/dev/null || \
      git -C "$BUILD_SRC" remote set-url origin "$EMBER_REMOTE"
    git -C "$BUILD_SRC" fetch -q --depth 1 origin "$SHA"
    git -C "$BUILD_SRC" checkout -q FETCH_HEAD
  fi
  HEAD_SHA="$(git -C "$BUILD_SRC" rev-parse HEAD)"
  [ "$HEAD_SHA" = "$SHA" ] || die "checkout HEAD $HEAD_SHA != $SHA"
fi
log "Building SHA $SHA from $BUILD_SRC"

# --- Version string ---------------------------------------------------------
CARGO_V="$(cargo_version "$BUILD_SRC")"
[ -n "$CARGO_V" ] || die "could not read version from Cargo.toml"
SHA_SHORT="$(short_sha "$SHA")"
if [ "$CHANNEL" = "preview" ]; then
  # Unique SemVer prerelease tied to the SHA; lives only in this checkout.
  VERSION="${CARGO_V}-preview.${SHA_SHORT}"
else
  VERSION="${CARGO_V}"
fi
TAG="v${VERSION}"
log "Version: ${VERSION} (tag ${TAG}, channel ${CHANNEL})"

# --- Inject the version into the isolated build checkout --------------------
# The version must be *in the binary* (main.rs reports env!("CARGO_PKG_VERSION")),
# not only in the tag and archive names. Preview versions differ from the
# committed Cargo version, so rewrite the checkout's Cargo.toml and keep
# Cargo.lock in lockstep (otherwise `cargo build --locked` refuses the manifest).
# The files are restored on exit, so the checkout is left pristine; nothing here
# is ever committed or pushed ("never write back to main").
VERSION_INJECTED=0
if [ "$VERSION" != "$CARGO_V" ]; then
  CARGO_TOML="${BUILD_SRC}/Cargo.toml"
  CARGO_LOCK="${BUILD_SRC}/Cargo.lock"
  TOML_BAK="${EMBER_WORK_DIR}/.manifest-Cargo.toml.$$.bak"
  LOCK_BAK="${EMBER_WORK_DIR}/.manifest-Cargo.lock.$$.bak"
  cp -p "$CARGO_TOML" "$TOML_BAK"
  if [ -f "$CARGO_LOCK" ]; then cp -p "$CARGO_LOCK" "$LOCK_BAK"; fi
  restore_manifest() {
    cp -p "$TOML_BAK" "$CARGO_TOML" 2>/dev/null || true
    if [ -f "$LOCK_BAK" ]; then cp -p "$LOCK_BAK" "$CARGO_LOCK" 2>/dev/null || true; fi
    rm -f "$TOML_BAK" "$LOCK_BAK"
  }
  trap restore_manifest EXIT
  inject_version "$BUILD_SRC" "$VERSION"
  VERSION_INJECTED=1
  log "Injected version ${VERSION} into ${BUILD_SRC}/Cargo.toml (+ Cargo.lock); restored on exit"
fi

# --- CI gate ----------------------------------------------------------------
log "Running CI gate"
EMBER_CI_SRC="$BUILD_SRC" "${HERE}/../ci.sh" || die "CI gate failed"

# --- Build: Linux x86_64 (native) -------------------------------------------
export CARGO_BUILD_JOBS="${EMBER_BUILD_JOBS}"
log "Building Linux ${EMBER_LINUX_TARGET}"
( cd "$BUILD_SRC" && cargo build --release --locked --target "$EMBER_LINUX_TARGET" )
LINUX_BIN="${BUILD_SRC}/target/${EMBER_LINUX_TARGET}/release/ember"
[ -x "$LINUX_BIN" ] || die "Linux binary not produced at $LINUX_BIN"
# The version must be in the binary, not just in the name. Run it and check.
LINUX_VER_OUT="$("$LINUX_BIN" --version 2>/dev/null || true)"
case "$LINUX_VER_OUT" in
  *"$VERSION"*) ;;
  *) die "Linux binary --version '${LINUX_VER_OUT}' does not contain ${VERSION}; version was not injected into the build" ;;
esac
log "Linux binary reports: ${LINUX_VER_OUT}"

# --- Build: macOS arm64 (cross, osxcross + open SDK) ------------------------
log "Building macOS ${EMBER_MACOS_TARGET} (cross)"
[ -n "$EMBER_OSXCROSS_DIR" ] || die "EMBER_OSXCROSS_DIR is not set; the macOS cross toolchain is required"
[ -d "$EMBER_OSXCROSS_DIR" ] || die "EMBER_OSXCROSS_DIR does not exist: $EMBER_OSXCROSS_DIR"
OSXCROSS_TRIPLE="${EMBER_OSXCROSS_TRIPLE:-aarch64-apple-darwin20.4}"
# The wrapper `bin` dir is layout-dependent: a packaged image puts it at
# $EMBER_OSXCROSS_DIR/bin, a raw source checkout at $EMBER_OSXCROSS_DIR/target/bin.
OSXCROSS_BIN="$(osxcross_bin_dir "$EMBER_OSXCROSS_DIR" "$OSXCROSS_TRIPLE")"
[ -n "$OSXCROSS_BIN" ] || die "osxcross bin dir not found under ${EMBER_OSXCROSS_DIR} (looked for bin/ and target/bin/)"
# The cross wrapper and its lld need to be first on PATH; LD_LIBRARY_PATH is
# extended only if the toolchain was installed with a non-system LLVM.
export PATH="${OSXCROSS_BIN}:${EMBER_LLVM_BIN:+${EMBER_LLVM_BIN}:}${PATH}"
export MACOSX_DEPLOYMENT_TARGET="${EMBER_MACOS_FLOOR}"
export CC_aarch64_apple_darwin="${OSXCROSS_TRIPLE}-clang"
export CXX_aarch64_apple_darwin="${OSXCROSS_TRIPLE}-clang++"
export "CARGO_TARGET_$(echo "$EMBER_MACOS_TARGET" | tr 'a-z-' 'A-Z_')_LINKER=${OSXCROSS_TRIPLE}-clang"
command -v "${OSXCROSS_TRIPLE}-clang" >/dev/null 2>&1 || die "osxcross clang not found: ${OSXCROSS_TRIPLE}-clang"
# Free the Linux target before the cross build on a small-RAM VPS.
if [ "${EMBER_CLEAN_BETWEEN_PLATFORMS:-0}" = "1" ]; then
  log "Cleaning target/ between platforms"
  cargo clean --manifest-path "${BUILD_SRC}/Cargo.toml" 2>/dev/null || true
fi
( cd "$BUILD_SRC" && cargo build --release --locked --target "$EMBER_MACOS_TARGET" )
MACOS_BIN="${BUILD_SRC}/target/${EMBER_MACOS_TARGET}/release/ember"
[ -f "$MACOS_BIN" ] || die "macOS binary not produced at $MACOS_BIN"

# --- Verify macOS Mach-O (arm64, minimum-OS == floor) -----------------------
OTOOL="${EMBER_OTOOL:-llvm-otool}"
command -v "$OTOOL" >/dev/null 2>&1 || OTOOL="otool"
command -v "$OTOOL" >/dev/null 2>&1 || die "no otool/llvm-otool available to verify the macOS binary"
MACHO_INFO="$("$OTOOL" -l "$MACOS_BIN" 2>/dev/null || true)"
case "$MACHO_INFO" in
  *"LC_BUILD_VERSION"*|*"LC_VERSION_MIN_MACOSX"*) ;;
  *) die "macOS binary is not a recognised Mach-O (no build-version load command)" ;;
esac
case "$MACHO_INFO" in
  *"platform 1"*) ;;
  *) die "macOS binary is not a macOS (platform 1) Mach-O" ;;
esac
# minos (LC_BUILD_VERSION) or version (LC_VERSION_MIN_MACOSX) must equal the floor.
GOT_MINOS="$(printf '%s\n' "$MACHO_INFO" | sed -n 's/^[[:space:]]*minos[[:space:]]*\([0-9.]*\).*/\1/p' | head -n 1)"
[ -n "$GOT_MINOS" ] || GOT_MINOS="$(printf '%s\n' "$MACHO_INFO" | sed -n 's/^[[:space:]]*version[[:space:]]*\([0-9.]*\).*/\1/p' | head -n 1)"
[ "$GOT_MINOS" = "$EMBER_MACOS_FLOOR" ] || die "macOS minimum OS ${GOT_MINOS:-<none>} != pinned floor ${EMBER_MACOS_FLOOR} (do not raise the floor silently)"
# Architecture must be arm64. Capture the objdump header into a variable and
# match with a shell pattern: `objdump ... | grep -q` is unsafe under `pipefail`
# because grep -q exits at the first match and objdump then dies on SIGPIPE,
# making the pipeline report failure even when the match succeeded. The magic
# bytes (0xcffaedfe) plus CPU type 0x0100000c also confirm arm64.
ARCH_OK=0
if command -v llvm-objdump >/dev/null 2>&1; then
  OBJDUMP_OUT="$(llvm-objdump --macho --private-headers "$MACOS_BIN" 2>/dev/null || true)"
  case "$OBJDUMP_OUT" in
    *arm64*|*ARM64*|*AArch64*|*CPU_TYPE_ARM64*) ARCH_OK=1 ;;
  esac
fi
if [ "$ARCH_OK" -ne 1 ] && command -v "${EMBER_FILE:-file}" >/dev/null 2>&1; then
  case "$("${EMBER_FILE:-file}" "$MACOS_BIN" 2>/dev/null || true)" in *arm64*) ARCH_OK=1 ;; esac
fi
[ "$ARCH_OK" -eq 1 ] || die "could not verify the macOS binary is arm64"
# Byte-level sanity: Mach-O 64-bit little-endian magic + arm64 cputype.
if command -v od >/dev/null 2>&1; then
  MAGIC="$(od -An -tx1 -N4 "$MACOS_BIN" | tr -d ' \n')"
  case "$MAGIC" in
    cffaedfe|cefaedfe|feedfacf) ;;
    *) die "macOS binary header is not a Mach-O 64-bit magic (got ${MAGIC})" ;;
  esac
fi
log "macOS Mach-O OK: arm64, minos ${GOT_MINOS}"
# The macOS binary cannot be executed here, but the injected version is a
# compile-time string literal; assert it is embedded in the Mach-O image.
grep -aqF -- "$VERSION" "$MACOS_BIN" \
  || die "macOS binary does not embed version ${VERSION}; version was not injected into the cross build"
log "macOS binary embeds version ${VERSION}"

# --- Package ----------------------------------------------------------------
STAGE_LINUX="${EMBER_WORK_DIR}/stage/linux-x86_64"
STAGE_MACOS="${EMBER_WORK_DIR}/stage/macos-arm64"
mkdir -p "$STAGE_LINUX" "$STAGE_MACOS"
cp "$LINUX_BIN" "${STAGE_LINUX}/ember"; chmod +x "${STAGE_LINUX}/ember"
cp "$MACOS_BIN" "${STAGE_MACOS}/ember"; chmod +x "${STAGE_MACOS}/ember"
cp "${BUILD_SRC}/README.md" "${STAGE_LINUX}/README.md"
cp "${BUILD_SRC}/README.md" "${STAGE_MACOS}/README.md"

LINUX_TARBALL="${OUT_DIR}/ember-${VERSION}-linux-x86_64.tar.gz"
MACOS_TARBALL="${OUT_DIR}/ember-${VERSION}-macos-arm64.tar.gz"
tar -czf "$LINUX_TARBALL" -C "$STAGE_LINUX" ember README.md
tar -czf "$MACOS_TARBALL" -C "$STAGE_MACOS" ember README.md

# Checksums recorded with bare filenames so `shasum -a 256 -c` works in dist/.
( cd "$OUT_DIR" && sha256sum "$(basename "$LINUX_TARBALL")" > "$(basename "$LINUX_TARBALL").sha256" )
( cd "$OUT_DIR" && sha256sum "$(basename "$MACOS_TARBALL")" > "$(basename "$MACOS_TARBALL").sha256" )

# install.sh ships as a standalone release asset (fetched by the one-liner).
cp "${BUILD_SRC}/scripts/install.sh" "${OUT_DIR}/install.sh"

# --- Manifest ---------------------------------------------------------------
LINUX_SHA="$(cut -d' ' -f1 "${LINUX_TARBALL}.sha256")"
MACOS_SHA="$(cut -d' ' -f1 "${MACOS_TARBALL}.sha256")"
MANIFEST="${OUT_DIR}/build-manifest.json"
cat > "$MANIFEST" <<EOF
{
  "sha": "${SHA}",
  "tag": "${TAG}",
  "version": "${VERSION}",
  "channel": "${CHANNEL}",
  "cargo_version": "${CARGO_V}",
  "version_injected": ${VERSION_INJECTED},
  "rustc_version": "${RUSTC_VERSION}",
  "cargo_toolchain_version": "${CARGO_VERSION_STR}",
  "macos_floor": "${EMBER_MACOS_FLOOR}",
  "macos_minos_verified": "${GOT_MINOS}",
  "assets": [
    {"name": "$(basename "$LINUX_TARBALL")", "sha256": "${LINUX_SHA}"},
    {"name": "$(basename "$LINUX_TARBALL").sha256", "sha256": "$(sha256sum "${LINUX_TARBALL}.sha256" | cut -d' ' -f1)"},
    {"name": "$(basename "$MACOS_TARBALL")", "sha256": "${MACOS_SHA}"},
    {"name": "$(basename "$MACOS_TARBALL").sha256", "sha256": "$(sha256sum "${MACOS_TARBALL}.sha256" | cut -d' ' -f1)"},
    {"name": "install.sh", "sha256": "$(sha256sum "${OUT_DIR}/install.sh" | cut -d' ' -f1)"}
  ]
}
EOF

log "=== BUILT ${TAG} (${CHANNEL}) from ${SHA} ==="
ls -l "$LINUX_TARBALL" "$LINUX_TARBALL.sha256" "$MACOS_TARBALL" "$MACOS_TARBALL.sha256" "${OUT_DIR}/install.sh"
cat "${LINUX_TARBALL}.sha256" "${MACOS_TARBALL}.sha256"
log "Manifest: $MANIFEST"
