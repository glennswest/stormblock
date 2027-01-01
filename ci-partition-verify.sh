#!/usr/bin/env bash
# ci-partition-verify.sh — one partition of a shared disk as the engine's
# drive (#894): EFI, /boot, an ext4 root and a partition named `stormblock`,
# in a QEMU guest with no udev. The engine runs as root there.
#
# Boot 1: names and refusals (a whole disk with partitions, a mounted one,
#         one with a filesystem, one that is a slab already, one an engine
#         has open), the format, a mounted ext4 volume written.
# Boot 2: the partition made longer before the boot (the slab grows at the
#         start), then again under the running engine (POST …/grow).
# Boot 3: the partition made shorter than its slab: not served, not written.
# Boot 4: its length given back: the volume reads as written.
# After each boot the other partitions, and after 1 and 3 every byte outside
# ours, are as they were.
#
# Needs: cargo, qemu-system-x86_64, a readable /boot/vmlinuz, ublk_drv, a
# static busybox, curl, sfdisk, partx, mke2fs. Unprivileged.
# Run: sc-build 'bash ci-partition-verify.sh'
set -uo pipefail
export PATH="$PATH:/usr/sbin:/sbin"
KVER=${KVER:-$(uname -r)}
KERNEL=${KERNEL:-/boot/vmlinuz-$KVER}
BUSYBOX=${BUSYBOX:-$(command -v busybox.musl.static || command -v busybox)}
ROOT=$(pwd)
mkdir -p "$ROOT/tmp"
export TMPDIR="$ROOT/tmp"
W=$(mktemp -d "$TMPDIR/ci-part.XXXXXX")
trap 'rm -rf "${W:?}"' EXIT
FAILS=0
say()  { echo "== $*"; }
fail() { echo "FAIL: $*"; FAILS=$((FAILS + 1)); }

[ -r "$KERNEL" ] || { echo "SKIP: no $KERNEL"; exit 2; }
for need in "$BUSYBOX" qemu-system-x86_64 curl sfdisk partx mke2fs; do
    [ -n "$need" ] && command -v "$need" >/dev/null || { echo "SKIP: missing $need"; exit 2; }
done

say "build"
cargo build --release --locked 2>&1 | tail -2
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release/stormblock"
[ -x "$BIN" ] || { echo "FAIL: no binary"; exit 1; }

say "the disk: EFI, /boot, root, stormblock, and room after it"
D="$W/disk.img"
truncate -s 3G "$D"
sfdisk -q "$D" <<'EOF' || { echo "FAIL: sfdisk"; exit 1; }
label: gpt
size=64M,  type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name="EFI"
size=128M, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="boot"
size=256M, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="root"
size=1000M, type=7D3E5A91-6C24-4B8F-A05D-2E9147BC6F38, name="stormblock"
EOF
start() { sfdisk -d "$D" | sed -n "s/.*img$1 : start= *\([0-9]*\), size= *\([0-9]*\).*/\1/p"; }
size()  { sfdisk -d "$D" | sed -n "s/.*img$1 : start= *\([0-9]*\), size= *\([0-9]*\).*/\2/p"; }
put() { dd if="$1" of="$D" bs=512 seek="$(start $2)" conv=notrunc status=none; }
head -c 64M /dev/urandom > "$W/p1"; put "$W/p1" 1
head -c 128M /dev/urandom > "$W/p2"; put "$W/p2" 2
mkdir -p "$W/root"; head -c 20M /dev/urandom > "$W/root/file"
mke2fs -q -t ext4 -d "$W/root" "$W/p3" 256M || { echo "FAIL: mke2fs"; exit 1; }
put "$W/p3" 3
# Something in the free space after ours as well.
head -c 8M /dev/urandom | dd of="$D" bs=1M seek=2900 conv=notrunc status=none
range() { dd if="$D" iflag=skip_bytes,count_bytes bs=1M skip=$(($1 * 512)) count=$(($2 * 512)) status=none; }
others()  { range "$(start 1)" $(( $(start 3) + $(size 3) - $(start 1) )) | sha256sum; }
outside() { { range 0 "$(start 4)"; e=$(( $(start 4) + $(size 4) )); range $e $((3 * 2097152 - e)); } | sha256sum; }
ours()    { range "$(start 4)" "$(size 4)" | sha256sum; }

say "guest initramfs"
I="$W/initrd"
mkdir -p "$I"/{bin,dev,proc,sys,run,tmp,etc,mnt,lib/mods}
cp "$BUSYBOX" "$I/bin/busybox"
for a in sh mount insmod ip sleep cat echo ls grep dd poweroff dmesg head tail sed cut tr kill mkdir rm umount sync seq cksum; do
    ln -sf busybox "$I/bin/$a"
done
for b in "$BIN" "$(command -v curl)" "$(command -v sfdisk)" "$(command -v partx)"; do
    cp "$b" "$I/bin/$(basename "$b")"
    ldd "$b" | grep -o '/[^ ]*' | while read -r lib; do mkdir -p "$I$(dirname "$lib")"; cp -L "$lib" "$I$lib"; done
done
for mod in ublk_drv ext4 virtio_blk; do
    modprobe -S "$KVER" --show-depends "$mod" 2>/dev/null | awk '$1=="insmod"{print $2}'
done | awk '!seen[$0]++' | while read -r ko; do
    base=$(basename "$ko" | sed 's/\.xz$//; s/\.zst$//')
    case "$ko" in
        *.xz) xz -dc "$ko" > "$I/lib/mods/$base" ;;
        *.zst) zstd -dcq "$ko" > "$I/lib/mods/$base" ;;
        *) cp "$ko" "$I/lib/mods/$base" ;;
    esac
    echo "$base" >> "$I/lib/mods/order"
done
cat > "$I/init" <<'EOF'
#!/bin/sh
export PATH=/bin
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
mount -t tmpfs run /run; mount -t tmpfs tmp /tmp
for m in $(cat /lib/mods/order); do insmod /lib/mods/$m 2>&1 | sed "s/^/LOG insmod $m: /"; done
ip link set lo up
B=$(sed -n 's/.*boot=\([0-9]\).*/\1/p' /proc/cmdline)
r() { echo "RESULT $B-$1 $2"; }
# no NAME TEXT CMD…: it fails, and says TEXT.
no() { n=$1; t=$2; shift 2; if "$@" > /tmp/o 2>&1; then r $n "FAIL (it ran)"; elif grep -q "$t" /tmp/o; then r $n PASS; else r $n FAIL; fi; sed "s/^/LOG $n: /" /tmp/o | head -4; }
api() { curl -sf -m 60 -H 'Authorization: Bearer t' -H 'Content-Type: application/json' "$@"; }
A=http://127.0.0.1:9091/api/v1
( sleep 240; echo WATCHDOG; sed 's/^/LOG engine: /' /run/engine.log | tail -20; poweroff -f ) &
mkdir -p /run/sb
cat > /run/sb.toml <<EOT
[management]
api_token = "t"
listen_addr = "127.0.0.1:9091"
data_dir = "/run/sb"
discovery_disabled = true
[[drives]]
path = "PARTTYPE=7d3e5a91-6c24-4b8f-a05d-2e9147bc6f38"
EOT
STORMBLOCK_ADMIN_GATE=audit; export STORMBLOCK_ADMIN_GATE
up() {
    stormblock --config /run/sb.toml --data-dir /run/sb > /run/engine.log 2>&1 &
    E=$!
    for i in $(seq 1 150); do
        api $A/health 2>/dev/null | grep '"status":"' | grep -qv '"status":"starting"' && return 0
        [ -d /proc/$E ] || break; sleep 0.2
    done
    r engine FAIL; sed 's/^/LOG engine: /' /run/engine.log | tail -20; return 1
}
down() { kill -TERM $E; wait $E; }
slots() { api $A/slabs | grep -o '"total_slots":[0-9]*' | cut -d: -f2; }
attach() { api -X POST $A/volumes/$1/attach -d '{"transport":"ublk"}' | sed -n 's/.*"device_hint":"\([^"]*\)".*/\1/p'; }
volume() { api $A/volumes | tr '{' '\n' | sed -n 's/.*"id":"\([0-9a-f-]*\)".*"name":"pod".*/\1/p' | head -1; }
reads() { # the volume mounts and its file is what boot 1 wrote
    v=$(volume); d=$(attach "$v")
    if [ -b "$d" ] && mount -t ext4 "$d" /mnt && (cd /mnt && [ "$(cksum < file)" = "$(cat sum)" ]); then r $1 PASS; else r $1 "FAIL (volume '$v' device '$d')"; fi
}
letgo() { umount /mnt; curl -s -m 30 -o /dev/null -H 'Authorization: Bearer t' -X DELETE $A/volumes/$v/attach; }

case $B in
1)  [ -e /dev/disk ] && r no-udev FAIL || r no-udev PASS
    no whole-disk 'partition table' stormblock slab format /dev/vda --role data
    mount -t ext4 -o ro /dev/vda3 /mnt || r mount-root FAIL
    no mounted 'mounted at /mnt' stormblock slab format /dev/vda3 --role data --force
    umount /mnt
    no filesystem 'ext2/3/4' stormblock slab format PARTLABEL=root --role data
    no no-such 'no partition' stormblock slab format PARTLABEL=pods --role data
    stormblock slab format PARTLABEL=stormblock --role data > /tmp/o 2>&1 && r format PASS || r format FAIL
    sed 's/^/LOG format: /' /tmp/o
    no again 'StormBlock slab' stormblock slab format /dev/disk/by-partlabel/stormblock --role data
    stormblock slab info /dev/disk/by-partlabel/stormblock > /tmp/o 2>&1 && grep -q 'number 4 (stormblock) of /dev/vda' /tmp/o && r info PASS || r info FAIL
    sed 's/^/LOG info: /' /tmp/o
    up || poweroff -f
    grep -q 'No device to export' /run/engine.log && r not-raw PASS || r not-raw FAIL
    api $A/drives > /tmp/o && grep -q '"partition":{"disk":"/dev/vda"' /tmp/o && grep -q '"number":4,"name":"stormblock"' /tmp/o && r drives PASS || r drives FAIL
    sed 's/^/LOG drives: /' /tmp/o; echo
    no engine-has-it 'open' stormblock slab format PARTLABEL=stormblock --role data --force
    no engine-grows 'ask that engine' stormblock slab grow PARTLABEL=stormblock
    api -X POST $A/fstemplates -d '{"name":"blank","size":"256M"}' > /tmp/o || r blank FAIL
    api -X POST $A/volumes -d '{"name":"pod","from_template":"blank"}' > /tmp/o || r volume FAIL
    v=$(volume); d=$(attach "$v")
    if [ -b "$d" ] && mount -t ext4 "$d" /mnt; then
        dd if=/dev/urandom of=/mnt/file bs=1M count=100 2>/dev/null; cksum < /mnt/file > /mnt/sum; sync
        r written PASS; letgo
    else r written "FAIL (volume '$v' device '$d')"; fi
    down ;;
2)  was=$(stormblock slab info PARTLABEL=stormblock | sed -n 's/.*total slots: //p')
    up || poweroff -f
    n=$(slots); [ "$n" -ge $((was + 395)) ] && r grown-at-start PASS || r grown-at-start "FAIL ($was -> $n)"
    reads kept
    echo ', 1800M' | sfdisk -q --no-reread --no-tell-kernel -N 4 /dev/vda 2>&1 | sed 's/^/LOG sfdisk: /'
    partx -u -n 4 /dev/vda 2>&1 | sed 's/^/LOG partx: /'
    id=$(api $A/slabs | grep -o '"id":"[0-9a-f-]*"' | head -1 | cut -d'"' -f4)
    api -X POST $A/slabs/$id/grow | sed 's/^/LOG grow: /'; echo
    m=$(slots); [ "$m" -ge $((n + 395)) ] && r grown-online PASS || r grown-online "FAIL ($n -> $m)"
    dd if=/dev/urandom of=/mnt/more bs=1M count=60 conv=fsync 2>/dev/null && r still-writes PASS || r still-writes FAIL
    letgo; down
    stormblock slab grow PARTLABEL=stormblock | grep -q 'nothing to grow' && r grow-offline PASS || r grow-offline FAIL ;;
3)  no smaller 'made smaller' stormblock slab info PARTLABEL=stormblock
    no smaller-grow 'made smaller' stormblock slab grow PARTLABEL=stormblock
    no smaller-format 'does not open' stormblock slab format PARTLABEL=stormblock --role data
    up || poweroff -f
    [ -z "$(slots)" ] && grep -q 'not served: .*made smaller' /run/engine.log && r not-served PASS || r not-served FAIL
    grep -q 'No device to export' /run/engine.log && r not-raw PASS || r not-raw FAIL
    down ;;
4)  up || poweroff -f
    reads back; letgo; down ;;
esac
dmesg | grep -iE "ext4-fs|I/O error" | tail -5 | sed 's/^/LOG dmesg: /'
echo "GUEST done"
poweroff -f
EOF
chmod +x "$I/init"
(cd "$I" && find . | cpio -o -H newc 2>/dev/null | gzip -1) > "$W/initrd.gz"

ACCEL=tcg; [ -w /dev/kvm ] && ACCEL=kvm
boot() { # NUMBER RESULT…
    local n=$1; shift
    say "boot $n"
    timeout 420 qemu-system-x86_64 -machine q35,accel=$ACCEL -cpu max -m 2048 -smp 4 -nographic -no-reboot \
        -kernel "$KERNEL" -initrd "$W/initrd.gz" -append "console=ttyS0 panic=-1 loglevel=4 boot=$n" \
        -drive file="$D",if=virtio,format=raw,cache=writeback > "$W/guest.log" 2>&1
    tr -d '\r' < "$W/guest.log" | grep -aE '^(RESULT|GUEST|LOG|WATCHDOG)|panick'
    for m in "$@"; do tr -d '\r' < "$W/guest.log" | grep -qa "^RESULT $n-$m PASS" || fail "$n-$m"; done
}
same() { [ "$2" = "$3" ] && echo "  ok    $1" || fail "$1: changed"; }

O=$(others); X=$(outside)
boot 1 no-udev whole-disk mounted filesystem no-such format again info not-raw drives engine-has-it engine-grows written
same "every byte outside the partition after boot 1" "$X" "$(outside)"
echo ', 1400M' | sfdisk -q -N 4 "$D" || fail "sfdisk: longer"
boot 2 grown-at-start kept grown-online still-writes grow-offline
same "the other partitions after boot 2" "$O" "$(others)"
echo ', 600M' | sfdisk -q -N 4 "$D" || fail "sfdisk: shorter"
X=$(outside); S=$(ours)
boot 3 smaller smaller-grow smaller-format not-served not-raw
same "the partition too short for its slab" "$S" "$(ours)"
same "every byte outside it after boot 3" "$X" "$(outside)"
echo ', 1800M' | sfdisk -q -N 4 "$D" || fail "sfdisk: its length back"
boot 4 back
same "the other partitions at the end" "$O" "$(others)"
dd if="$D" bs=512 skip="$(start 3)" count="$(size 3)" of="$W/p3b" status=none
e2fsck -fn "$W/p3b" >/dev/null 2>&1 && echo "  ok    root checks clean" || fail "root does not check clean"

if [ "$FAILS" = 0 ]; then echo "ALL PASS"; exit 0; fi
echo "FAILURES: $FAILS"; exit 1
