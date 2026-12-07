# Development pipeline

Ember ships through four stages, in order:

```text
DESIGN -> BUILD -> TEST -> SHIP
```

- **DESIGN** — plan the change and, for a release, bump the version.
- **BUILD** — compile the crate.
- **TEST** — formatting, lint, and the full test suite, including the P0
  restart integration test. This runs on every push and pull request, and
  again as the gate before a release.
- **SHIP** — publish binaries, but only from a version tag that matches
  the version in `Cargo.toml`, and only after TEST passes.

`scripts/ci.sh` mirrors the CI checks locally, so the same commands can
be run before pushing.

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

## Stage 2: BUILD

```sh
cargo build
```

## Stage 3: TEST

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

`cargo test` includes the P0 restart integration test, which can also be
run on its own:

```sh
cargo test --test p0_restart   # kill during job -> --resume -> executions == 1, delivered once
```

TEST runs automatically on every push to `main` and every pull request.
It runs again as the release gate for a tagged release: if it is not
green, SHIP does not happen (see [Failure semantics](#failure-semantics)).

Run the local mirror before pushing:

```sh
./scripts/ci.sh
```

## Stage 4: SHIP

SHIP runs only from a git version tag whose version matches `[package]`
`version` in `Cargo.toml`, and only after TEST passes. It builds:

- a macOS arm64 binary,
- a Linux x86_64 binary,

packages each as `ember-VERSION-macos-arm64.tar.gz` and
`ember-VERSION-linux-x86_64.tar.gz` (each archive contains an
`ember-VERSION-<platform>/` folder with the `ember` binary and
`README.md`), writes a `<tarball>.sha256` checksum file for each, and
publishes all four files as assets on a GitHub Release for the tag.

## Cutting a release

Step by step:

1. **Bump the version** in `[package]` `version` in `Cargo.toml`
   (e.g. `version = "VERSION"`), without a leading `v`.

2. **Refresh the lockfile**:

   ```sh
   cargo update -p ember
   ```

3. **Commit** both `Cargo.toml` and `Cargo.lock`:

   ```sh
   git add Cargo.toml Cargo.lock
   git commit -m "Bump version to VERSION"
   ```

4. **Push to `main` and let CI go green.** TEST runs on the push; do not
   tag a release until the run on `main` passes.

   ```sh
   git push origin main
   ```

5. **Tag the release** and push the tag (not just the branch — releases
   are tag-only):

   ```sh
   git tag vVERSION
   git push origin vVERSION
   ```

   For example, version `0.1.1` is tagged `v0.1.1`.

6. **Watch the run** until it finishes:

   ```sh
   gh run watch
   ```

7. **Verify the release.** Confirm the GitHub Release for `vVERSION` has
   the expected assets — `ember-VERSION-macos-arm64.tar.gz`,
   `ember-VERSION-linux-x86_64.tar.gz`, and each one's `.tar.gz.sha256`
   file — then download a tarball and its checksum file and check the
   checksum:

   ```sh
   # macOS:
   shasum -a 256 -c ember-VERSION-macos-arm64.tar.gz.sha256

   # Linux:
   sha256sum -c ember-VERSION-linux-x86_64.tar.gz.sha256
   ```

   Use the tarball for your platform (and run the check from the
   directory containing both files). The check must report `OK` before
   the tarball is used.

## Failure semantics

- **Red gate means no release.** If fmt, clippy, or any test fails —
  on a push/PR, on `main`, or in the release-gate run — the pipeline
  stops before SHIP and no release is published. Fix the cause, push,
  and let TEST go green again.
- **Version mismatch aborts.** If the git tag does not match the
  version in `Cargo.toml` (tag `vVERSION` vs. `[package]` `version`),
  SHIP aborts and nothing is published. Correct the version so the tag
  and `Cargo.toml` agree, get `main` green, and tag again.
- **Rerun a failed run** (for example after a transient failure) with:

  ```sh
  gh run rerun
  ```

  Fixing code still requires a new commit and a green TEST run; a rerun
  does not bypass the gate.

## Installing from a release tarball

1. Download the tarball for your platform and its `.sha256` file from
   the GitHub Release, and verify it as above
   (`shasum -a 256 -c` on macOS, `sha256sum -c` on Linux).

2. Extract it — this creates an `ember-VERSION-<platform>/` folder
   containing the `ember` binary and `README.md`:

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
   install -m 0755 ember-VERSION-<platform>/ember ~/.local/bin/ember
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

- **No Intel macOS binaries yet** — only macOS arm64 is built.
- **No Linux arm64 binaries yet** — only Linux x86_64 is built.
- **Releases are tag-only.** Pushing or merging to `main` runs TEST but
  publishes nothing; a release is published only by pushing a
  `vVERSION` tag that matches `Cargo.toml`, after TEST passes.
- Only the platforms above are shipped; everyone else should build
  from source with `cargo build` (see the README quick start).
