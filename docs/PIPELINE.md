# Development pipeline

Ember has no GitHub Actions. Everything runs locally, on the maintainer's
machine, with Docker doing the Linux work:

```text
DESIGN -> BUILD+TEST LOCALLY (Docker) -> SHIP LOCALLY (Docker + host + gh)
```

- **DESIGN** — plan the change and, for a release, bump the version
  (commit and push the branch; do not tag yet).
- **BUILD+TEST LOCALLY** — `scripts/ci.sh` runs `docker build --target test`:
  formatting, lint, and the full test suite (including the P0 restart test)
  inside a `rust:1-slim` container. This is the quality gate, and it runs
  *before* the release tag is created and pushed.
- **SHIP LOCALLY** — `scripts/release.sh` cross-builds the Linux x86_64
  binary in Docker, builds the macOS arm64 binary with host cargo (Docker
  cannot emit macOS binaries), packages tarballs with SHA-256 checksums
  into `dist/`, and publishes them with `gh release` from this machine.

Pushing branches or tags to GitHub runs nothing automatically. If
`scripts/ci.sh` has not been run, nothing has been checked.

Prerequisites for the steps below: a running Docker daemon, an
authenticated `gh` CLI (`gh auth status`), and — for the macOS build in
SHIP — a host Rust toolchain on an Apple Silicon Mac.

Below, `VERSION` is a version string such as `0.1.1`; the corresponding
git tag is `vVERSION` (for example `v0.1.1`).

## Stage 1: DESIGN

Plan the change. For a release change, bump the version in the
`[package]` section of `Cargo.toml`:

```toml
[package]
name = "ember"
version = "0.1.1"   # VERSION, without the leading "v"
```

Then refresh `Cargo.lock` so the lockfile records the new version:

```sh
cargo update -p ember
```

Commit both files and push the branch:

```sh
git add Cargo.toml Cargo.lock
git commit -m "Bump version to VERSION"
git push origin main
```

Do not create or push the tag yet: the local gate (Stage 2) must pass
first. Once it is green, tag and push the tag:

```sh
git tag vVERSION
git push origin vVERSION
```

For example, version `0.1.1` is tagged `v0.1.1`. A hyphenated tag such as
`v0.2.0-rc.1` makes the GitHub Release a prerelease (see SHIP).

## Stage 2: BUILD+TEST LOCALLY

```sh
./scripts/ci.sh
```

This runs `docker build --target test .`. Inside the `rust:1-slim`
container it runs, in order:

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

That includes the P0 restart integration test, which can also be run on
its own inside a container:

```sh
cargo test --test p0_restart   # kill during job -> --resume -> executions == 1, delivered once
```

If any step fails, the Docker build fails and `ci.sh` exits non-zero.
That result is the gate: a failing build blocks SHIP (see
[Failure semantics](#failure-semantics)). Run this gate *before* creating
or pushing the release tag, so a red gate never leaves a stray tag on
`origin`.

**Expected duration:** plan for several minutes on a cold cache — the base
image pull plus compiling all dependencies from scratch inside the
container. Repeat runs reuse Docker's layer cache and are noticeably
faster, but a code change still recompiles the crate. A fast host
`cargo test` does not substitute for this gate; the container result is
what counts.

## Stage 3: SHIP LOCALLY

```sh
./scripts/release.sh vVERSION            # build, package, publish
./scripts/release.sh vVERSION --dry-run  # build + package + checksum-verify locally; publish nothing
```

Run `--dry-run` first while preparing a release: it builds and packages
everything into `dist/`, checksum-verifies the tarballs locally, and
skips publishing — nothing is uploaded and no GitHub Release is created.

### Prerequisites

`release.sh` refuses to run until all of these hold:

- **Clean tree.** No uncommitted changes (`git status` is clean), so the
  release corresponds exactly to committed code.
- **Version bumped and matching.** `[package] version` in `Cargo.toml` is
  `VERSION`, so the tag `vVERSION` matches it.
- **Local gate green.** `./scripts/ci.sh` passes — run it before creating
  or pushing the tag (and `release.sh` runs it again as part of SHIP).
- **Tag pushed.** The `vVERSION` tag (and the branch it points to) has been
  pushed to `origin`, and the remote tag commit matches `HEAD`. Pushing
  the branch alone is not enough. (An undocumented testing override,
  `EMBER_RELEASE_SKIP_TAGCHECK=1`, is only permitted together with
  `--dry-run` — never on a publishing run.)

### What it does

1. **Linux x86_64 via Docker.** Cross-builds `x86_64-unknown-linux-gnu`
   inside a Linux container — Docker produces the Linux binary.
2. **macOS arm64 via host cargo.** Builds natively on this Apple Silicon
   host, because Docker cannot emit macOS binaries.
3. **Packages into `dist/`.** Each platform becomes
   `ember-VERSION-<platform>.tar.gz`, plus a `<tarball>.sha256` checksum
   file for each: `ember-VERSION-linux-x86_64.tar.gz` and
   `ember-VERSION-macos-arm64.tar.gz`. There is no versioned folder
   inside the archive — extracting a tarball yields the files at the
   archive root: `./ember`, `./README.md`, and `./LICENSE` (the
   Apache-2.0 license text ships in every tarball). Each `.sha256` file
   records the bare tarball filename (no directory prefix), so
   `shasum -a 256 -c <tarball>.sha256` works from the directory
   containing the tarball. `release.sh` checksum-verifies the tarballs
   locally before publishing — and also under `--dry-run`, where it then
   skips publishing.
4. **Publishes with `gh`, from this machine.**
   - If no GitHub Release exists for `vVERSION` yet, it creates one
     (`gh release create`) with all four files as assets.
   - If the release already exists, it uploads the assets with
     `gh release upload --clobber`, replacing same-named assets. This is
     what makes a rerun safe after a partial failure.
   - A hyphenated tag (contains `-`, e.g. `v0.2.0-rc.1`) is published as a
     **prerelease**.

### Verifying a release

Confirm the GitHub Release for `vVERSION` has the expected assets —
`ember-VERSION-macos-arm64.tar.gz`, `ember-VERSION-linux-x86_64.tar.gz`,
and each one's `.sha256` file — then download a tarball and its checksum
file and check the checksum, from the directory containing both files
(the same commands work on the freshly built files in `dist/`):

```sh
# macOS:
shasum -a 256 -c ember-VERSION-macos-arm64.tar.gz.sha256

# Linux:
sha256sum -c ember-VERSION-linux-x86_64.tar.gz.sha256
```

Use the tarball for your platform. The check must report `OK` before the
tarball is used.

## Cutting a release

Step by step:

1. **Bump the version** in `[package]` `version` in `Cargo.toml`
   (e.g. `version = "VERSION"`), without a leading `v`, and refresh the
   lockfile with `cargo update -p ember`.

2. **Commit and push the branch** (do not tag yet):

   ```sh
   git add Cargo.toml Cargo.lock
   git commit -m "Bump version to VERSION"
   git push origin main
   ```

3. **Run the local gate** until it is green — before creating or pushing
   the tag:

   ```sh
   ./scripts/ci.sh
   ```

4. **Tag and push the tag:**

   ```sh
   git tag vVERSION
   git push origin vVERSION
   ```

5. **Dry-run the ship** and inspect `dist/`. This builds, packages, and
   checksum-verifies locally, and skips publishing:

   ```sh
   ./scripts/release.sh vVERSION --dry-run
   ```

6. **Ship:**

   ```sh
   ./scripts/release.sh vVERSION
   ```

7. **Verify the release** as above: assets present on the GitHub Release,
   checksums report `OK` after download. Smoke-test the Linux x86_64
   binary too if you can (see [Limitations](#limitations)).

## Failure semantics

- **Docker build failure blocks SHIP.** If the test-target build (fmt,
  clippy, or any test, including the P0 restart test) or the Linux
  cross-build fails, shipping stops before anything is published. Fix the
  cause, get `./scripts/ci.sh` green again, and rerun `release.sh`.
- **Version mismatch aborts.** If the tag `vVERSION` does not match
  `[package]` `version` in `Cargo.toml`, `release.sh` aborts and nothing
  is published. Correct the version so the tag and `Cargo.toml` agree.
- **Dirty tree aborts.** Uncommitted changes stop `release.sh` before any
  build; commit them (or finish the change) first. The same goes for a
  tag that has not been pushed.
- **Rerunning is safe.** If publishing fails part-way, fix the cause and
  rerun `./scripts/release.sh vVERSION`: for an already-existing release
  it uploads with `--clobber`, replacing the assets instead of failing on
  duplicates. Fixing code still requires a new commit and a green
  `./scripts/ci.sh` run — the gate is never bypassed.

## Installing from a release tarball

1. Download the tarball for your platform and its `.sha256` file from
   the GitHub Release, and verify it as above
   (`shasum -a 256 -c` on macOS, `sha256sum -c` on Linux).

2. Extract it — the tarball has no versioned folder, so this yields
   `./ember`, `./README.md`, and `./LICENSE` at the archive root (in the
   current directory):

   ```sh
   # macOS:
   tar -xzf ember-VERSION-macos-arm64.tar.gz
   # Linux:
   tar -xzf ember-VERSION-linux-x86_64.tar.gz
   ```

3. Put the `ember` binary on your `PATH` — for example into a
   directory that is already on `PATH`:

   ```sh
   mkdir -p ~/.local/bin
   install -m 0755 ember ~/.local/bin/ember
   # If ~/.local/bin is not on your PATH, add it, e.g. to ~/.zshrc / ~/.bashrc:
   # export PATH="$HOME/.local/bin:$PATH"
   ```

4. Smoke-test the installation:

   ```sh
   ember --doctor
   ```

   `ember --doctor` should run and report the environment/provider
   checks without errors about the binary itself.

## Limitations

- **Docker makes Linux binaries only.** There is no way to emit a macOS
  binary from a container, so the macOS arm64 binary is built by host
  cargo on the Apple Silicon maintainer machine. That host is a hard
  requirement for shipping.
- **Linux glibc floor.** The shipped Linux x86_64 binary requires
  glibc 2.36 or newer — i.e. Debian 12 / Ubuntu 23.04-class systems or
  newer — because the pipeline pins bookworm. On older systems the
  binary will refuse to start with a missing-symbol/version error;
  build from source there instead.
- **The shipped x86_64 binary is not execution-tested by the pipeline.**
  Tests run inside the (linux/arm64, on Apple Silicon) Docker container,
  while the Linux release binary is cross-compiled for x86_64 and never
  executed during build/test. Smoke-test the x86_64 binary — for example
  `ember --doctor` — under `linux/amd64` emulation or on a real Linux
  x86_64 host when one is available.
- **No Intel macOS binaries** — only macOS arm64 is built. There are no
  Linux arm64 binaries either; only Linux x86_64 is shipped.
- **No automatic gate.** With no GitHub Actions, nothing runs on push,
  pull request, or tag. `./scripts/ci.sh` is the gate only because the
  maintainer runs it; skipping it skips the check entirely.
- Everyone on other platforms should build from source with
  `cargo build` (see the README quick start).
