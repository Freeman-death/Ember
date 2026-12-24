# Ember releases — VPS automation

How a push to `main` becomes a downloadable (preview) or stable release, with no
GitHub Actions, no Hermes cron, and no Mac in the loop. This documents the
scripts in `scripts/release/`, the Dokploy wiring in `deploy/releases/`, and the
operator procedures for credentials, hold and rollback.

Design source: the "Ember — Dokploy release automation plan" note in the vault
(decisions confirmed 2026-12-09). Runtime is **Dokploy + scripts on the VPS**;
GitHub is only the source repository and release destination.

## Pipeline

```
refs/heads/main ──▶ watch.sh (Dokploy schedule / loop, every 5 min)
                       │  flock + persisted state, dedupe by full SHA,
                       │  coalesce bursts to the newest tip
                       ▼
                    build.sh  (NO publish credential; fail-closed)
                       │  pinned toolchain + Cargo.lock
                       │  CI gate: fmt + clippy(-D warnings) + tests
                       │  Linux x86_64 native  +  macOS arm64 cross (osxcross open SDK)
                       │  verify Mach-O (arm64, minos == 11.0)
                       │  package archives + .sha256 + install.sh
                       ▼
                    pending/<sha>.pending  (handoff record)
                       ▼
                    publish-pending.sh  (ONLY process holding the token)
                       ▼
                    publish.sh
                         1. HOLD stable unless the exact SHA is approved
                         2. tag resolves to the built SHA (never moved)
                         3. create/resume a DRAFT release
                         4. upload the full asset set
                         5. download back + verify every checksum
                         6. flip draft -> published
                         7. read the release back
```

Key invariants:

* **Builders never hold the publish credential.** `build.sh` refuses to run if a
  token is in its environment (`assert_no_publish_token_in_env`). The builder
  service mounts no token.
* **Publish last, and only from a draft.** The release stays a *draft* until
  every asset is uploaded and re-verified; a failed or interrupted run leaves a
  draft and never changes what `install`/`update` resolve.
* **Preview vs stable.** A preview publishes as a GitHub **prerelease** and is
  excluded from `releases/latest`, so the default installer and `ember update`
  keep tracking stable.
* **Never move a tag, never clobber a published asset.** `publish.sh` aborts if
  the tag resolves elsewhere, or if the release already exists and is published.

## Channels and versions

| Channel | Version / tag | GitHub | Who triggers |
|---|---|---|---|
| preview | `<cargo-version>-preview.g<shortsha>` e.g. `0.3.0-preview.g0935221` (the `g` prevents numeric leading-zero errors) | prerelease | automatic, every successful `main` build |
| stable | `<cargo-version>` e.g. `0.2.0` | latest | automatic build, but publication **held** until the exact SHA is approved |

The version is written into the binary at build time, the tag and the archive
names, so all three agree. `main.rs` reports `env!("CARGO_PKG_VERSION")`, so
`build.sh` rewrites the isolated checkout's `Cargo.toml` **and the matching
`ember` entry in `Cargo.lock`** (in lockstep, or `cargo build --locked` rejects
the manifest) before building, then restores both files on exit — the checkout is
left pristine and nothing is committed. `build.sh` fails the build if the Linux
binary's `--version` (executed) or the macOS Mach-O image (string-scanned) does
not contain the version. A generated preview version therefore lives only in the
build checkout, its manifest and its artifacts; it is never written back to
`main`. Stable builds use the committed version unchanged.

Asset contract (must not change — `src/update.rs` and `scripts/install.sh` depend
on it):

* `ember-<version>-linux-x86_64.tar.gz` and `ember-<version>-macos-arm64.tar.gz`
* `ember-<version>-<platform>.tar.gz.sha256` — one line, **bare filename**
* `install.sh` shipped as its own asset

Each tarball contains a single regular file `ember` plus `README.md`.

## Toolchain

* **Rust**: pinned to `EMBER_RUST_TOOLCHAIN` (currently `1.100.1`), installed in
  the release image; `build.sh` refuses a toolchain mismatch. Builds are `--locked`.
* **Linux** `x86_64-unknown-linux-gnu`: built natively.
* **macOS** `aarch64-apple-darwin`: cross-compiled on the Linux VPS with
  **OSXCross + the open-source SDK** (`osxcross-open-sdk`, pinned release
  `232a9d8`, SDK `MacOSX11.3`). Apple's proprietary SDK is **never** copied to
  the non-Apple host. `MACOSX_DEPLOYMENT_TARGET=11.0` (Big Sur, the first Apple
  Silicon macOS and Rust's minimum for the target); `build.sh` fails the build if
  the Mach-O `minos` is not exactly `11.0` — the floor is never raised silently.
* RAM: the VPS has ~2.5 GiB headroom, so builds are sequential and
  `CARGO_BUILD_JOBS` is bounded (`EMBER_BUILD_JOBS`, default 3).

A native Big Sur smoke test of the produced artifact is a **separate pilot gate
and is not performed here**.

## Environment variables

Set in the Dokploy project environment (never in git). Defaults in
`scripts/release/lib.sh`.

| Variable | Default | Meaning |
|---|---|---|
| `EMBER_REPO` | `Freeman-death/Ember` | GitHub repo slug |
| `EMBER_REMOTE` | `https://github.com/$EMBER_REPO.git` | git remote |
| `EMBER_MAIN_REF` | `refs/heads/main` | branch to watch |
| `EMBER_STATE_DIR` | `/var/lib/ember-release` | lock, state, pending records |
| `EMBER_WORK_DIR` | `$EMBER_STATE_DIR/work` | checkouts + staging |
| `EMBER_DIST_DIR` | `$EMBER_STATE_DIR/dist` | built archives |
| `EMBER_RUST_TOOLCHAIN` | `1.100.1` | pinned rustc |
| `EMBER_BUILD_JOBS` | `3` | cargo job cap |
| `EMBER_MACOS_FLOOR` | `11.0` | minimum macOS version (do not raise) |
| `EMBER_OSXCROSS_DIR` | – | osxcross install **root** (requ. for macOS build); wrappers resolved from `<root>/bin` (packaged image) or `<root>/target/bin` (raw source checkout) |
| `EMBER_OSXCROSS_TRIPLE` | `aarch64-apple-darwin20.4` | osxcross wrapper prefix |
| `EMBER_PUBLISH_ENABLED` | `0` | `1` enables the publisher |
| `EMBER_PUBLISH_TOKEN_FILE` | – | path to the 0600 token file |
| `EMBER_PUBLISH_TOKEN` | – | token via env (alternative to file) |
| `EMBER_STABLE_APPROVAL_FILE` | `$EMBER_STATE_DIR/stable-approved-sha` | holds the approved SHA |
| `EMBER_POLL_INTERVAL` | `300` | seconds between ticks (`--loop`) |
| `EMBER_COALESCE_SECONDS` | `0` | settle delay before latching the tip |
| `EMBER_PUBLISH_RETRIES` | `3` | transient-network retries |

## Operator: provision the publisher token (0600)

Publishing stays **fail-closed** until a scoped credential exists. Do not reuse a
broad personal token.

1. Create a **fine-grained PAT** (or a GitHub App installation token) scoped to
   `Freeman-death/Ember` only, with **Contents: Read and write** (needed to create
   tags/releases and upload assets). No other permissions.
2. Write it to a root-only file on the VPS:
   ```sh
   install -m 0600 -o root -g root /dev/stdin \
     /etc/dokploy/ember-release/publish-token <<< '<token>'
   ```
   (`publish.sh` refuses any token file whose mode is not `600`/`400`.)
3. In the Dokploy project env set `EMBER_PUBLISH_TOKEN_FILE` to that path and
   `EMBER_PUBLISH_ENABLED=1`, then redeploy the publisher service.

## Operator: approve a stable release

Stable publication is held until the **exact SHA** is approved:

```sh
printf '%s\n' '<full-40-char-sha>' > /var/lib/ember-release/stable-approved-sha
```

Only a SHA whose committed `Cargo.toml` version is strictly higher than the
latest published stable is eligible; otherwise the watcher downgrades it to a
preview and logs why. Clear the file (`: > ...`) to revoke approval.

## Operator: pause / disable

* **Stop the whole pipeline**: `docker compose -f deploy/releases/docker-compose.yml stop`
  (or stop both services in Dokploy). Or point the scheduler at nothing.
* **Disable publishing only** (keep building): set `EMBER_PUBLISH_ENABLED=0` and
  redeploy the publisher. The builder keeps producing artifacts; nothing is
  uploaded.
* **Disable previews too**: also stop the builder service.
* Records already in `/var/lib/ember-release/pending/` are inert while publishing
  is disabled.

## Verification / evidence

Before approving a release SHA, run both checks on that exact checkout.

```sh
EMBER_NO_SPLASH=1 EMBER_CI_MODE=native ./scripts/ci.sh --full &&
  ./scripts/check-coverage.sh
```

Require both commands to succeed and record the coverage summary. The second
command exits 127 if the Cargo coverage tool is unavailable and propagates
a failed `cargo llvm-cov --locked --summary-only` exit code. A successful run
records a measurement without imposing a percentage threshold. Keep
`scripts/quality.sh` for informational reporting only. Its exit status cannot
certify coverage. Run `./scripts/test-check-coverage.sh` to exercise all three
outcomes offline.

* `scripts/ci.sh` (native mode) runs `cargo fmt --all --check`,
  `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked`.
* `build.sh` writes `build-manifest.json` next to the archives with the SHA,
  toolchain versions and per-asset digests.
* `publish.sh` re-downloads every asset from the draft and verifies its checksum
  before flipping to published, then reads the release back.
* The macOS binary is checked for `arm64` + `minos 11.0` from its load commands;
  this is a format check, not a runtime test.

## Rollback

* **Pause** the schedule and disable the publisher (above); the last known-good
  release tag stays installable.
* **Correct a bad release with a newer version**, never by replacing its assets:
  bump `Cargo.toml`, approve the new SHA, publish. Published assets are never
  overwritten (`publish.sh` refuses to clobber a published release).
* **Pin back clients**: `EMBER_VERSION=v0.1.0 ./scripts/install.sh` (or
  `ember update` from that tag) points a machine at a known-good release without
  touching the release objects.

## Files

| Path | Role |
|---|---|
| `scripts/release/lib.sh` | shared config + helpers |
| `scripts/release/build.sh` | build + package both platforms from one SHA |
| `scripts/release/watch.sh` | watcher tick / loop |
| `scripts/release/publish.sh` | isolated publish step (draft → verify → publish) |
| `scripts/release/publish-pending.sh` | publisher worker consuming pending records |
| `scripts/ci.sh` | CI gate (native or docker) |
| `deploy/releases/Dockerfile` | builder/publisher image (osxcross open SDK) |
| `deploy/releases/docker-compose.yml` | Dokploy services wiring |
| `deploy/releases/.env.example` | Dokploy env template |

### Concurrent native verification (#171)

Native CI builds under `$CARGO_TARGET_DIR/ci/{default,security,http-ingress}`
(the parent defaults to the checkout's `target`). Keep ordinary stress jobs
outside these directories. Use separate checkouts for concurrent full gates
because the screenshot manifests also share paths. Leave `EMBER_BIN` unset
so both screenshot modes use the default gate build. Run
`bash scripts/test-ci-target.sh` to check screenshot selection.

Record the commit, feature set and CLI SHA-256 before and after each test
phase. The native gate rejects a digest change. Matching endpoints cannot
exclude a temporary replacement, so each concurrent job still needs its own
output directory. For example, use `CARGO_TARGET_DIR=target/stress-default
cargo test --locked` alongside native CI. Retain failed runs separately.
