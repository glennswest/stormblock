#!/bin/bash
# ci-legs-mend-scale.sh — how long the legs mend keeps others waiting for the
# engine's locks at forge1's size (#866): 12,930 shared legs added to maps of
# about a million extents, in a release build.
#
#   sc-build 'bash ci-legs-mend-scale.sh'
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p tmp
export TMPDIR="$PWD/tmp"
LOG=$(mktemp "$TMPDIR/ci-legs-mend.XXXXXX")
trap 'rm -f "$LOG"' EXIT
cargo test --locked --release --lib pair::tests::the_mend_at_forge1s_size_lets_every_lock_go -- \
    --exact --ignored --nocapture 2>&1 | tee "$LOG"
grep -q '^test result: ok. 1 passed' "$LOG" || { echo "FAIL: the mend at forge1's size"; exit 1; }
echo "ALL PASS"
