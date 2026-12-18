#!/usr/bin/env bash
# inject_version <Cargo.toml> <Cargo.lock> <version>
#
# Sets the [package] version and the matching `ember` entry in Cargo.lock so a
# `cargo build --locked` sees a coherent manifest, producing a preview binary
# whose embedded version matches its tag and archive names. Semantics match
# scripts/release/lib.sh::inject_version, but implemented with awk only so it is
# portable across GNU (Linux) and BSD (macOS) userlands — `sed -i` and the GNU
# `0,/re/` addressing are NOT available on the macOS (BSD) runners.
#
# Only the local build checkout is edited; nothing is committed or pushed. A
# stable build passes the already-committed version, which is a no-op.
inject_version() {
  local toml="$1" lock="$2" new="$3" cur
  [ -n "$new" ] || { echo "inject_version: no version given" >&2; return 1; }
  cur="$(awk -F'"' '/^version[[:space:]]*=/ { print $2; exit }' "$toml")"
  [ -n "$cur" ] || { echo "inject_version: no [package] version in $toml" >&2; return 1; }
  [ "$cur" = "$new" ] && return 0

  # Cargo.toml: replace only the first top-level `version = "..."` (the
  # [package] one; dependency versions are inline `{ version = "..." }` and do
  # not match `^version`). Rewrite via a temp file — no in-place sed.
  awk -v new="$new" '
    !done && /^version[[:space:]]*=/ { sub(/"[^"]*"/, "\"" new "\""); done=1 }
    { print }
  ' "$toml" > "${toml}.inj.$$" && mv -f "${toml}.inj.$$" "$toml"

  # Cargo.lock: replace the version inside the ember package block only.
  if [ -f "$lock" ]; then
    awk -v new="$new" '
      /^\[\[package\]\]/ { in_pkg=0 }
      /^name = "ember"$/ { in_pkg=1 }
      in_pkg && /^version = / { sub(/version = ".*"/, "version = \"" new "\""); in_pkg=0 }
      { print }
    ' "$lock" > "${lock}.inj.$$" && mv -f "${lock}.inj.$$" "$lock"
  fi

  cur="$(awk -F'"' '/^version[[:space:]]*=/ { print $2; exit }' "$toml")"
  [ "$cur" = "$new" ] || { echo "inject_version: failed to set ${new} in $toml" >&2; return 1; }
}
