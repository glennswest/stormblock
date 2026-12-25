#!/bin/bash
# What the checksums under a slab cost on the drive under this machine (#869):
# examples/checksum_cost.rs in a QEMU guest whose disk is a file opened
# O_DIRECT (cache=none), so every I/O goes to the drive the file is on and
# none to a page cache. Nothing but that file is overwritten.
#
# The drive is still seen through a guest's virtio disk, and through the build
# VM's own: a drive of its own (`checksum_cost /dev/X 4096 --destroy` on the
# machine) is the better figure.
#
# MIB (3072 a side), ROUNDS (7). Two passes: the checksums in memory, and a
# 1 MiB cache, where most reads fetch their checksums first.
#   sc-build 'bash ci-checksum-cost.sh'
set -uo pipefail

KVER=${KVER:-$(uname -r)}
KERNEL=${KERNEL:-/boot/vmlinuz-$KVER}
BUSYBOX=${BUSYBOX:-$(command -v busybox.musl.static || command -v busybox)}
MIB=${MIB:-3072}
ROUNDS=${ROUNDS:-7}
ROOT=$(pwd)
mkdir -p "$ROOT/tmp"
W=$(mktemp -d "$ROOT/tmp/ci-checksum-cost.XXXXXX")
trap 'rm -rf "$W"' EXIT

for need in "$KERNEL" "$BUSYBOX"; do
    [ -n "$need" ] && [ -r "$need" ] || { echo "SKIP: missing $need"; exit 2; }
done
command -v qemu-system-x86_64 >/dev/null || { echo "SKIP: no qemu-system-x86_64"; exit 2; }
[ -w /dev/kvm ] || { echo "SKIP: no /dev/kvm: emulated CPUs would be measured, not the drive"; exit 2; }

echo "== build"
cargo build --release --locked --example checksum_cost 2>&1 | tail -2
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release/examples/checksum_cost"
[ -x "$BIN" ] || { echo "FAIL: no binary"; exit 1; }

I="$W/initrd"
mkdir -p "$I"/{bin,dev,proc,sys,run,tmp}
cp "$BUSYBOX" "$I/bin/busybox"
for a in sh mount cat echo poweroff; do ln -sf busybox "$I/bin/$a"; done
cp "$BIN" "$I/bin/checksum_cost"
ldd "$BIN" | grep -o '/[^ ]*' | while read -r lib; do
    mkdir -p "$I$(dirname "$lib")"; cp -L "$lib" "$I$lib"
done
cat > "$I/init" <<EOF
#!/bin/sh
export PATH=/bin
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
mount -t tmpfs run /run; mount -t tmpfs tmp /tmp
echo "GUEST kernel \$(cat /proc/sys/kernel/osrelease)"
for mb in 64 1; do
    echo "GUEST == checksum cache \$mb MiB"
    STORMBLOCK_SUMS_CACHE_MB=\$mb checksum_cost /dev/vda $MIB $ROUNDS --destroy > /tmp/out 2>&1
    rc=\$?
    while IFS= read -r l; do echo "GUEST \$l"; done < /tmp/out
    echo "RESULT cache-\$mb \$rc"
done
poweroff -f
EOF
chmod +x "$I/init"
(cd "$I" && find . | cpio -o -H newc 2>/dev/null | gzip -1) > "$W/initrd.gz"
truncate -s $((MIB * 2 + 512))M "$W/disk.img"

echo "== the drive under it"
df -h "$W" | tail -1
lsblk -o NAME,SIZE,ROTA,MODEL,TYPE 2>/dev/null

echo "== boot $KERNEL in QEMU"
timeout 2400 qemu-system-x86_64 -machine q35,accel=kvm -cpu host -m 2048 -smp 4 \
    -nographic -no-reboot -kernel "$KERNEL" -initrd "$W/initrd.gz" \
    -append "console=ttyS0 panic=-1 loglevel=4" \
    -drive file="$W/disk.img",if=virtio,format=raw,cache=none,aio=native > "$W/guest.log" 2>&1
tr -d '\r' < "$W/guest.log" > "$W/log"
grep -E '^(GUEST|RESULT)|panick' "$W/log"
for mb in 64 1; do
    grep -q "^RESULT cache-$mb 0" "$W/log" || { echo "FAIL: cache $mb MiB"; tail -20 "$W/log"; exit 1; }
done
echo "MEASURED"
