#!/usr/bin/env bash
# ci-containers-verify.sh — container storage on a real kernel (#877).
# Unprivileged on a build VM: the engine runs as root in a QEMU guest, set up
# as StormCOS Lite sets it up (deploy/lite's config, `[containers] store` a
# file on the guest's ext4), its volumes local ublk devices.
#
# A layer built from a tar and sealed; 100 roots of it, each clone timed, the
# space they take; two mounted and a program of one run chroot'ed from its
# ublk device; a mounted root committed while it is written to; sizes; the
# engine stopped and started: everything still there.
#
# Needs: cargo, qemu-system-x86_64, /boot/vmlinuz-$(uname -r) with its
# ublk_drv, mkfs.ext4, a static busybox and curl. Run through sc-build:
#   sc-build 'bash ci-containers-verify.sh'
set -uo pipefail

KVER=${KVER:-$(uname -r)}
KERNEL=${KERNEL:-/boot/vmlinuz-$KVER}
BUSYBOX=${BUSYBOX:-$(command -v busybox.musl.static || command -v busybox)}
CURL=$(command -v curl || true)
ROOT=$(pwd)
mkdir -p "$ROOT/tmp"
export TMPDIR="$ROOT/tmp"
W=$(mktemp -d "$TMPDIR/ci-containers.XXXXXX")
FAILS=0

say()  { echo "== $*"; }
fail() { echo "FAIL: $*"; FAILS=$((FAILS + 1)); }
trap 'rm -rf "$W"' EXIT

for need in "$KERNEL" "$BUSYBOX" "$CURL"; do
    [ -n "$need" ] && [ -r "$need" ] || { echo "SKIP: missing $need"; exit 2; }
done
command -v qemu-system-x86_64 >/dev/null || { echo "SKIP: no qemu-system-x86_64"; exit 2; }

say "build"
cargo build --release --locked 2>&1 | tail -2
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release/stormblock"
[ -x "$BIN" ] || { echo "FAIL: no binary"; exit 1; }

say "guest initramfs: busybox, stormblock, curl, ublk_drv"
I="$W/initrd"
mkdir -p "$I"/{bin,dev,proc,sys,run,tmp,etc,lib/mods}
cp "$BUSYBOX" "$I/bin/busybox"
for a in sh mount insmod ip sleep cat echo ls grep dd cmp sort touch poweroff head tail sed awk cut tr seq mkdir rm timeout wc sync printf umount chroot kill date tar gzip df sha256sum lsblk blkid; do
    ln -sf busybox "$I/bin/$a"
done
for b in "$BIN" "$CURL"; do
    cp "$b" "$I/bin/$(basename "$b")"
    ldd "$b" | grep -o '/[^ ]*' | while read -r lib; do
        mkdir -p "$I$(dirname "$lib")"; cp -L "$lib" "$I$lib"
    done
done
: > "$I/lib/mods/order"
modprobe -S "$KVER" --show-depends ublk_drv 2>/dev/null | awk '$1=="insmod"{print $2}' \
    | awk '!seen[$0]++' | while read -r ko; do
    base=$(basename "$ko" | sed 's/\.xz$//; s/\.zst$//')
    case "$ko" in
        *.xz) xz -dc "$ko" > "$I/lib/mods/$base" ;;
        *.zst) zstd -dcq "$ko" > "$I/lib/mods/$base" ;;
        *) cp "$ko" "$I/lib/mods/$base" ;;
    esac
    echo "$base" >> "$I/lib/mods/order"
done
# The image: a busybox root, as a tar.
R="$W/rootfs"; mkdir -p "$R"/{bin,etc,tmp,proc}
cp "$BUSYBOX" "$R/bin/busybox"; for a in sh echo cat dd sync; do ln -s busybox "$R/bin/$a"; done
echo storm > "$R/etc/os"; head -c 20000000 /dev/urandom > "$R/big"
tar -C "$R" --owner=0 --group=0 -czf "$I/image.tar.gz" .
mkdir -p "$I/etc/stormblock"
sed 's/^image_size.*/image_size = "8G"/' deploy/lite/stormblock.toml > "$I/etc/stormblock/stormblock.toml"
cat > "$I/init" <<'EOF'
#!/bin/sh
export PATH=/bin
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
mount -t tmpfs run /run; mount -t tmpfs tmp /tmp
for m in $(cat /lib/mods/order); do insmod /lib/mods/$m 2>&1 | sed "s/^/LOG insmod $m: /"; done
ip link set lo up
r() { echo "RESULT $1 $2"; }
echo "GUEST kernel $(cat /proc/sys/kernel/osrelease)"
[ -e /dev/ublk-control ] || { r ublk_drv FAIL; poweroff -f; }
mkdir -p /var/lib/stormblock /mnt/a /mnt/b
mount -t ext4 /dev/vda /var/lib/stormblock || { r data-disk FAIL; poweroff -f; }
A=http://127.0.0.1:9090/api/v1/container-storage
T=/var/lib/stormblock/api_token
start() {
    RUST_LOG=stormblock=info stormblock --config /etc/stormblock/stormblock.toml --no-iscsi --no-nvmeof >> /run/sb.log 2>&1 &
    E=$!
    for i in $(seq 1 200); do [ -s $T ] && api $A | grep -q '"driver"' && return; sleep 0.1; done
    r start FAIL; tail -20 /run/sb.log | sed 's/^/LOG /'; poweroff -f
}
api() { curl -s -m 120 -H "Authorization: Bearer $(cat $T)" -H 'Content-Type: application/json' "$@"; }
code() { curl -s -o /tmp/body -w '%{http_code}' -m 120 -H "Authorization: Bearer $(cat $T)" -H 'Content-Type: application/json' "$@"; }
want() { # NAME CODE curl-args…
    n=$1; c=$2; shift 2
    g=$(code "$@"); [ "$g" = "$c" ] && r $n PASS || r $n "FAIL ($g $(head -c 400 /tmp/body))"
}
num() { sed -n "s/.*\"$1\":\([0-9]*\).*/\1/p" | head -1; }
dev() { api -X POST $A/layers/$1/attach -d '{}' | sed -n 's/.*"device_hint":"\([^"]*\)".*/\1/p'; }
# What one durable write costs on this disk: a clone is a handful of them.
up() { cut -d' ' -f1 /proc/uptime; }
t0=$(up); i=0; while [ $i -lt 100 ]; do dd if=/dev/zero of=/var/lib/stormblock/t bs=4096 count=1 conv=fsync 2>/dev/null; i=$((i+1)); done; t1=$(up)
flush=$(awk "BEGIN{print ($t1-$t0)*10}"); rm /var/lib/stormblock/t
echo "GUEST a durable 4 KiB write: $flush ms"
start
[ -f /var/lib/stormblock/containers.img ] && r store-made PASS || r store-made FAIL
api $A | grep -q '"transport":"ublk"' && r ublk PASS || r ublk "FAIL ($(api $A))"

want layer 201 -X POST $A/layers -d '{"id":"base","kind":"layer"}'
want diff 200 -X PUT -T /image.tar.gz $A/layers/base/diff
want seal 200 -X POST $A/layers/base/seal -d '{}'
free0=$(api $A | num free_bytes)
i=0; : > /tmp/times
while [ $i -lt 100 ]; do
    curl -s -o /tmp/body -w '%{http_code} %{time_total}\n' -H "Authorization: Bearer $(cat $T)" -H 'Content-Type: application/json' \
        -X POST $A/layers -d "{\"id\":\"c$i\",\"parent\":\"base\"}" >> /tmp/times
    i=$((i+1))
done
[ "$(grep -c '^201 ' /tmp/times)" = 100 ] && r hundred-roots PASS || r hundred-roots "FAIL ($(head -c 300 /tmp/body))"
cut -d' ' -f2 /tmp/times | awk '{print $1*1000}' | sort -n > /tmp/ms
grep "api: POST /api/v1/container-storage/layers 201" /run/sb.log | tail -5 | sed 's/^/LOG /'
echo "GUEST clone ms: median $(sed -n 50p /tmp/ms), 99th $(sed -n 99p /tmp/ms), first $(head -1 /tmp/times | awk '{print $2*1000}')"
# Milliseconds of its own; the rest is the disk's, counted in its writes.
awk -v f=$flush 'NR==50 { exit !($1 < 50 + 12 * f) }' /tmp/ms && r clone-in-ms PASS || r clone-in-ms FAIL
used=$(( free0 - $(api $A | num free_bytes) ))
echo "GUEST 100 roots took $used bytes; the image has 20 MB of its own"
[ $used -lt 1100000000 ] && r roots-share PASS || r roots-share FAIL

a=$(dev c0); b=$(dev c1)
mount -t ext4 $a /mnt/a && mount -t ext4 $b /mnt/b && r mounts PASS || r mounts "FAIL ($a $b)"
[ "$(chroot /mnt/a /bin/cat /etc/os)" = storm ] && r chroot PASS || r chroot FAIL
cmp -s /mnt/a/big /mnt/b/big && r same PASS || r same FAIL
echo mine > /mnt/a/mine; [ -e /mnt/b/mine ] && r apart FAIL || r apart PASS
want in-use 409 -X DELETE $A/layers/c0

# Committed while a program writes to it; what was written before is in it.
( i=0; while [ ! -e /tmp/stop ]; do echo $i > /mnt/a/tmp/$((i % 50)); i=$((i+1)); done ) &
want commit 201 -X POST $A/layers/c0/commit -d '{"id":"new","reference":"localhost/new:1","config":{"os":"linux","architecture":"amd64"}}'
grep -q '"consistency":"frozen"' /tmp/body && r frozen PASS || r frozen "FAIL ($(cat /tmp/body))"
echo "GUEST writes held $(num held_ms < /tmp/body) ms by the commit"
touch /tmp/stop; wait $!
want from-commit 201 -X POST $A/layers -d '{"id":"d","image":"localhost/new:1"}'
d=$(dev d); umount /mnt/b
mount -t ext4 $d /mnt/b && [ "$(cat /mnt/b/mine)" = mine ] && r commit-holds PASS || r commit-holds "FAIL ($d)"
umount /mnt/b

# Larger than its image: the filesystem follows once it is mounted.
want larger 201 -X POST $A/layers -d '{"id":"e","parent":"base","size":"12G"}'
e=$(dev e); mount -t ext4 $e /mnt/b
want grow 200 -X PUT $A/layers/e/size -d '{"size":"12G"}'
kb=$(df -k /mnt/b | awk 'END{print $2}'); [ "$kb" -gt 11000000 ] && r grown PASS || r grown "FAIL ($kb KiB, $(cat /tmp/body))"
umount /mnt/b; umount /mnt/a

kill -TERM $E; wait $E
start
[ "$(api "$A/layers?kind=root" | num count)" = 102 ] && r restart PASS || r restart "FAIL ($(api $A))"
c=$(dev c0); mount -t ext4 $c /mnt/a && [ "$(cat /mnt/a/mine)" = mine ] && r restart-data PASS || r restart-data "FAIL ($c)"
umount /mnt/a
want detach 200 -X DELETE $A/layers/c0/attach
want delete 200 -X DELETE $A/layers/c0
grep -E 'ERROR|WARN|panic|committed as' /run/sb.log | tail -10 | sed 's/^/LOG /'
echo "GUEST done"
kill -TERM $E; wait $E; umount /var/lib/stormblock; poweroff -f
EOF
chmod +x "$I/init"
(cd "$I" && find . | cpio -o -H newc 2>/dev/null | gzip -1) > "$W/initrd.gz"
# Twice: on the disk as it is, then with its flushes free, which leaves what a
# clone costs in the engine itself.
ACCEL=tcg; [ -w /dev/kvm ] && ACCEL=kvm
for cache in none unsafe; do
rm -f "$W/a.img"; truncate -s 12G "$W/a.img"; mkfs.ext4 -q "$W/a.img"
say "boot $KERNEL in QEMU, the disk cache=$cache"
timeout 900 qemu-system-x86_64 -machine q35,accel=$ACCEL -cpu max -m 2048 -smp 4 \
    -nographic -no-reboot -kernel "$KERNEL" -initrd "$W/initrd.gz" \
    -append "console=ttyS0 panic=-1 loglevel=4" \
    -drive file="$W/a.img",if=virtio,format=raw,cache=$cache > "$W/guest.log" 2>&1
tr -d '\r' < "$W/guest.log" | grep -aE '^(RESULT|GUEST|LOG)|panick'

for m in store-made ublk layer diff seal hundred-roots clone-in-ms roots-share mounts chroot same apart in-use commit frozen from-commit commit-holds larger grow grown restart restart-data detach delete; do
    grep -q "^RESULT $m PASS" <(tr -d '\r' < "$W/guest.log") || fail "$m (cache=$cache)"
done
done
if [ "$FAILS" = 0 ]; then echo "ALL PASS"; exit 0; fi
echo "FAILURES: $FAILS"; exit 1
