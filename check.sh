#!/bin/sh
# check.sh — the routine check of a stormblock commit (#357).
#
#   sc-build 'sh check.sh'
#
# What a commit must pass before it is called done, in one command, so no part
# of it is skipped by accident:
#   0. a finished commit (#492): a head whose subject starts `WIP` is not done
#      (main's head is the next release; 12.39 shipped c2fdcce, `WIP(#474)`).
#      `CHECK_ALLOW_WIP=1` runs the rest on a branch's WIP head. And the
#      pre-push hook that keeps such a head off main (tests/githooks-wip.sh).
#   1. the musl release build of `stormblock`, the static binary nodes and
#      stormblock-test's image run. 87d2d99 reached main not compiling; the
#      test machines found it. The suites themselves live in
#      glennswest/stormblock-test (#371): with STORMBLOCK_TEST_DIR set to a
#      checkout of it, its own check (test/check.sh, `short`) runs against
#      this checkout too.
#   1b. clippy over every target of the workspace with -D warnings (#584,
#      #398; owner, stormcentral#193: zero build warnings). Three style lints
#      are allowed in Cargo.toml's [lints.clippy], each with its reason.
#   2. every initramfs shell test, under sh and busybox sh where it is there.
#   3. the whole suite with cargo-nextest (installed when the build VM has
#      none, stormcentral#534), every workspace crate's own tests with it
#      (#725: stormblock-nvmeof, pallet-format, screen-spec); the runtime
#      tests are stage 4's, the benches have none.
#   4. the runtime tests against this commit's binary (ci-runtime-tests.sh).
# Stops at the first stage that fails.
set -eu
root=$(cd "$(dirname "$0")" && pwd)
cd "$root"
mkdir -p tmp
export TMPDIR="$root/tmp"

echo "== check: a finished commit (#492)"
if command -v git >/dev/null 2>&1 && head_subject=$(git log -1 --format=%s 2>/dev/null); then
    case "$head_subject" in
    WIP*|wip*)
        if [ "${CHECK_ALLOW_WIP:-}" = 1 ]; then
            echo "  the head is '$head_subject' (CHECK_ALLOW_WIP=1: checked anyway; not done)"
        else
            echo "FAIL: the head is '$head_subject': a WIP commit is not done (#492; CHECK_ALLOW_WIP=1 checks it anyway)"
            exit 1
        fi
        ;;
    esac
fi
sh tests/githooks-wip.sh >"$TMPDIR/check.out" 2>&1 || { cat "$TMPDIR/check.out"; echo "FAIL: tests/githooks-wip.sh"; exit 1; }

echo "== check: the musl release build"
command -v rustup >/dev/null 2>&1 && rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true
cargo build --release --locked --target x86_64-unknown-linux-musl -p stormblock
if [ -n "${STORMBLOCK_TEST_DIR:-}" ]; then
    echo "== check: stormblock-test's short suite against this checkout"
    STORM_COMPONENT_DIR="$root" sh "$STORMBLOCK_TEST_DIR/test/check.sh"
fi

echo "== check: clippy, every target, -D warnings (#584)"
cargo clippy --all-targets --locked --workspace -- -D warnings

echo "== check: initramfs tests"
# The node name test asks busybox's real nslookup (#559): never skipped here.
export STORM_REQUIRE_REAL_DNS=1
shells=sh
command -v busybox >/dev/null 2>&1 && shells="sh busybox_sh"
for t in tests/initramfs-*.sh; do
    for s in $shells; do
        if [ "$s" = busybox_sh ]; then busybox sh "$t" >"$TMPDIR/check.out" 2>&1
        else sh "$t" >"$TMPDIR/check.out" 2>&1; fi || {
            cat "$TMPDIR/check.out"; echo "FAIL: $t under $s"; exit 1; }
    done
    echo "  ok    $t ($shells)"
done

echo "== check: cargo nextest"
command -v cargo-nextest >/dev/null 2>&1 || cargo install cargo-nextest --locked --quiet
cargo nextest run --workspace --exclude stormblock-runtime-tests --exclude stormblock-benches --locked --no-fail-fast

echo "== check: runtime tests"
sh ci-runtime-tests.sh
echo "== check: ALL PASS"
