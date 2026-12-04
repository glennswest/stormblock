#!/bin/sh
# A node-data set the boot's system half does not pair with is let go (#787):
# pvetest3 14.12 served the old layout's set from drives a reinstall did not
# take. Runs the real block, extracted from the init script between its
# marker comments, with the set's serving process faked.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
GEN="$HERE/../scripts/build-stormblock-initramfs.sh"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

sed -n '/# --- BEGIN stale set/,/# --- END stale set/p' "$GEN" > "$WORK/block.sh"
grep -q 'END stale set' "$WORK/block.sh" || { echo "FAIL: could not extract the stale-set block"; exit 1; }

fail=0
has() { # name file pattern
    if grep -q -- "$3" "$2" 2>/dev/null; then echo "  ok    $1"; else
        echo "  FAIL  $1: no '$3' in $(basename "$2")"; sed 's/^/  | /' "$2"; fail=1; fi
}
hasnt() {
    if grep -q -- "$3" "$2" 2>/dev/null; then
        echo "  FAIL  $1: '$3' in $(basename "$2")"; sed 's/^/  | /' "$2"; fail=1; else echo "  ok    $1"; fi
}

run() { # out vars...
    _out=$1; shift
    {
        echo 'storage_unserve() { echo "UNSERVED: $1"; STORAGE_SERVED=""; STORAGE_SERVE_MEMBERS=""; STORAGE_MEMBER_DISKS=""; }'
        for v in "$@"; do echo "$v"; done
        cat "$WORK/block.sh"
        echo 'echo "after: served=[$STORAGE_SERVED] stale=[$STORAGE_STALE_DISKS]"'
    } > "$WORK/run.sh"
    sh "$WORK/run.sh" > "$_out" 2>&1
}

echo "pvetest3: sda's system half pairs with its plain region, the set is the old layout's"
run "$WORK/a" SLAB=/dev/sda2 PARTNER=/dev/sda4 STORAGE_SERVED=/dev/ublkb65535 \
    "STORAGE_SERVE_MEMBERS='/dev/vda4 /dev/vdb4 /dev/vdc4'" "STORAGE_MEMBER_DISKS='/dev/vda /dev/vdb /dev/vdc'"
has "said, with the set's drives" "$WORK/a" "is not this node's"
has "the drives named" "$WORK/a" "/dev/vda /dev/vdb /dev/vdc by an install"
has "let go" "$WORK/a" "UNSERVED: it is another layout's (#787)"
has "not served after" "$WORK/a" "after: served=\[\] stale=\[/dev/vda /dev/vdb /dev/vdc\]"

echo "a node whose system half pairs with the set: served"
run "$WORK/b" SLAB=/dev/sda2 PARTNER=/dev/ublkb65535 STORAGE_SERVED=/dev/ublkb65535 \
    "STORAGE_SERVE_MEMBERS='/dev/sda4 /dev/sdb4'" "STORAGE_MEMBER_DISKS='/dev/sda /dev/sdb'"
hasnt "nothing said" "$WORK/b" "not this node's"
has "still served" "$WORK/b" "after: served=\[/dev/ublkb65535\] stale=\[\]"

echo "no partner known (the data half not found, or a hook decided): left as it was"
run "$WORK/c" SLAB=/dev/sda2 PARTNER= STORAGE_SERVED=/dev/ublkb65535 "STORAGE_MEMBER_DISKS='/dev/vda'"
hasnt "nothing said" "$WORK/c" "not this node's"
has "still served" "$WORK/c" "served=\[/dev/ublkb65535\]"

echo "no set served: nothing to judge"
run "$WORK/d" SLAB=/dev/sda2 PARTNER=/dev/sda4 STORAGE_SERVED=
hasnt "nothing said" "$WORK/d" "not this node's"

[ "$fail" = 0 ] && echo "PASS" || { echo "FAIL"; exit 1; }
