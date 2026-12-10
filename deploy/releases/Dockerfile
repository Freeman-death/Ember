# Ember Releases — builder/publisher image.
#
# Build context: the repository root, from the reviewed automation commit.
# The image is tagged with that commit's full SHA and pinned in Dokploy via
# EMBER_RELEASE_IMAGE (pull_policy: never). The scripts baked in here are the
# *automation*; the watcher separately fetches the source SHA it is told to
# build, so automation and built code are versioned independently.
#
# The macOS toolchain is the OSXCross *Open* SDK, built from open source only.
# Apple's proprietary SDK is never copied to this non-Apple host.
#
#   docker build -f deploy/releases/Dockerfile -t ember-release:$(git rev-parse HEAD) .
#
# syntax=docker/dockerfile:1

# --- Stage 1: OSXCross + open SDK (cross compiler for aarch64-apple-darwin) ---
FROM debian:bookworm-slim AS osxcross
ARG OSXCROSS_REPO=https://github.com/tpoechtrager/osxcross.git
# Pinned to the immutable release tag of the open-source SDK.
ARG OSXCROSS_OPEN_SDK_URL=https://github.com/tpoechtrager/osxcross-open-sdk/releases/download/232a9d8/MacOSX11.3-open-sdk-232a9d8.tar.xz
ARG OSXCROSS_SDK_VERSION=11.3
ARG MACOSX_FLOOR=11.0
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      clang lld llvm cmake git make patch sed tar gzip xz-utils bzip2 cpio \
      ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
# osxcross's LLVM flavor looks up `ld64.lld` on PATH (tools/tools.sh: require),
# but Debian's `lld` metapackage installs only the versioned binary (e.g.
# /usr/lib/llvm-14/bin/ld64.lld), not the unversioned name. Expose it so the
# toolchain build finds it regardless of the default LLVM version.
RUN set -eux; \
    ld64="$(find /usr/lib/llvm-*/bin -maxdepth 1 -name ld64.lld | head -n 1)"; \
    ln -sf "$ld64" /usr/local/bin/ld64.lld; \
    command -v ld64.lld
# Pinned osxcross revision (the rev this toolchain was proven with).
ARG OSXCROSS_REV=e713090b7f4d012a332217a4e8298aec03eacfe2
RUN git clone "$OSXCROSS_REPO" /osxcross \
 && git -C /osxcross checkout -q "$OSXCROSS_REV" \
 && mkdir -p /osxcross/tarballs \
 && curl -fsSL -o /osxcross/tarballs/MacOSX${OSXCROSS_SDK_VERSION}.sdk.tar.xz "$OSXCROSS_OPEN_SDK_URL"
RUN cd /osxcross \
 && UNATTENDED=1 BUILD_FLAVOR=llvm SDK_VERSION="$OSXCROSS_SDK_VERSION" \
    DEFAULT_DEPLOYMENT_TARGET="$MACOSX_FLOOR" ENABLE_ARCHS="arm64" \
    TARGET_DIR=/osxcross/target JOBS=4 ./build.sh

# --- Stage 2: runtime image ------------------------------------------------
FROM rust:1.100.1-slim-bookworm AS release

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      build-essential pkg-config clang lld llvm git ca-certificates gh \
 && rm -rf /var/lib/apt/lists/* \
 && rustup component add rustfmt clippy \
 && rustup target add x86_64-unknown-linux-gnu aarch64-apple-darwin

# Non-root runtime user.
RUN groupadd --system --gid 10001 ember \
 && useradd --system --uid 10001 --gid ember --home-dir /work ember \
 && mkdir -p /state /work /usr/local/lib/ember \
 && chown -R ember:ember /state /work /usr/local/lib/ember

# Cross toolchain (open SDK) — world-readable, owned by root.
COPY --from=osxcross /osxcross/target /opt/osxcross

# Automation scripts from the reviewed commit, kept in the repo-relative layout
# the scripts expect (scripts/release/*, scripts/ci.sh, scripts/install.sh).
COPY scripts /usr/local/lib/ember/scripts
# The scripts locate their sibling lib.sh via ${BASH_SOURCE[0]}, so a symlink in
# /usr/local/bin would make HERE resolve to /usr/local/bin and fail to find
# lib.sh. Install thin exec wrappers that hand off to the real path instead.
RUN chmod +x /usr/local/lib/ember/scripts/ci.sh /usr/local/lib/ember/scripts/release/*.sh \
 && for s in watch.sh publish-pending.sh publish.sh; do \
      printf '#!/bin/sh\nexec /usr/local/lib/ember/scripts/release/%s "$@"\n' "$s" > "/usr/local/bin/$s"; \
      chmod +x "/usr/local/bin/$s"; \
    done

ENV EMBER_STATE_DIR=/state \
    EMBER_WORK_DIR=/work \
    EMBER_DIST_DIR=/state/dist \
    EMBER_RUST_TOOLCHAIN=1.100.1 \
    EMBER_MACOS_FLOOR=11.0 \
    EMBER_OSXCROSS_DIR=/opt/osxcross \
    EMBER_PUBLISH_ENABLED=0 \
    HOME=/work \
    CARGO_HOME=/work/.cargo \
    RUSTUP_HOME=/usr/local/rustup

USER ember
WORKDIR /work
# No ENTRYPOINT: the Dokploy compose sets `command:` per service (builder runs
# watch.sh, publisher runs publish-pending.sh). A service `command:` overrides
# CMD but is *prepended* to any ENTRYPOINT, so an image ENTRYPOINT here would
# duplicate the script path and break argument parsing.
CMD ["/usr/local/bin/watch.sh", "--loop"]
