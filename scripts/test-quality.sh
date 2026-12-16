#!/usr/bin/env bash
# Exercise the scorecard on a small, isolated Rust source tree.
set -eu
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
mkdir -p "$root/scripts" "$root/src/provider"
cp "$(dirname "$0")/quality.sh" "$root/scripts/"
cd "$root"
cat >src/example.rs <<'RS'
impl Db {
    pub fn one() { let _ = x.prepare("a").unwrap_or_default(); }
    fn private() { sleep(1 as u64); }
}
#[cfg(test)]
mod tests {
    fn hidden() { sleep(2); }
}
impl Db {
    pub fn two() { x.prepare_cached("b"); }
}
RS
cp src/example.rs src/security.rs
cp src/example.rs src/tests.rs
echo 'fn scripted() { sleep(3); }' >src/provider/scripted_stream.rs
scripts/quality.sh --counters >actual
diff -u - actual <<'EXPECTED'
## Production counters (lexical estimates)
db_public_methods src/example.rs 2
let_underscore_results 1
unwrap_or_default 1
as_casts 1
sleep_poll_prod 1
prepare_uncached 1
prepare_cached 1
EXPECTED
