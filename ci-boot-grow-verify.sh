#!/usr/bin/env bash
# ci-boot-grow-verify.sh — a node's own volume grown to its mounted filesystem
# (#883). The engine runs as root inside a QEMU guest with its own ublk_drv.
#
# Volumes cloned from a sealed 512 MiB ext4 blank are served by `boot-local`,
# as an initramfs does, and taken over by `adopt-ublk`, as a node's engine
# does. They are boot devices then, not attached ones. What counts is what
# `df` says of the mounted filesystem:
#
#   behind-said    a volume of 6 GiB under a 512 MiB ext4 says so on its object
#   policy         `data` (spec.grow max 8G, step 1G, set before the boot),
#                  filled past 80 %: its mounted ext4 is a step larger, what
#                  was written reads back, and the new room takes data
#   behind-step    the 6 GiB volume, filled past 80 %: its ext4 takes one
#                  step, not all of the volume, and the volume stays 6 GiB
#   patch          `plain` (no policy) by spec.sizeBytes: its ext4 follows
#   no-policy      and before that it was left alone
#   handed-on      after another hand-over, the next engine grows it again
#
# Needs what ci-adopt-retry-verify.sh needs. Run: sc-build 'bash ci-boot-grow-verify.sh'
set -uo pipefail

KVER=${KVER:-$(uname -r)}
KERNEL=${KERNEL:-/boot/vmlinuz-$KVER}
BUSYBOX=${BUSYBOX:-$(command -v busybox.musl.static || command -v busybox)}
CURL=$(command -v curl || true)
ROOT=$(pwd)
mkdir -p "$ROOT/tmp"
export TMPDIR="$ROOT/tmp"
W=$(mktemp -d "$TMPDIR/ci-boot-grow.XXXXXX")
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
for a in sh mount insmod ip sleep cat echo ls grep dd cmp poweroff dmesg head tail wc sed \
         awk cut tr kill seq mkdir rm timeout pidof ps touch readlink umount sync cp rm df cksum; do
    ln -sf busybox "$I/bin/$a"
done
for b in "$BIN" "$CURL"; do
    cp "$b" "$I/bin/$(basename "$b")"
    ldd "$b" | grep -o '/[^ ]*' | while read -r lib; do
        mkdir -p "$I$(dirname "$lib")"; cp -L "$lib" "$I$lib"
    done
done
: > "$I/lib/mods/order"
for mod in ublk_drv ext4; do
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
r() { echo "RESULT $1 $2"; }
echo "GUEST kernel $(cat /proc/sys/kernel/osrelease)"
[ -e /dev/ublk-control ] || { r ublk_drv FAIL; poweroff -f; }
api() { curl -sf -m 60 -H 'Authorization: Bearer t' -H 'Content-Type: application/json' "$@"; }
log() { sed "s/^/LOG $1: /" "$2" | tail -${3:-12}; }
# Running, not a zombie: this shell is PID 1 and reaps only what it waits for.
alive() { [ -r /proc/$1/stat ] && ! grep -q '^[0-9]* ([^)]*) Z' /proc/$1/stat; }


( sleep ${WATCHDOG:-540}
  echo "WATCHDOG fired"
  for l in /run/*.log; do log "${l##*/}" "$l" 15; done
  poweroff -f ) &

mkdir -p /run/sb
cat > /run/sb.toml <<EOT
[management]
api_token = "t"
listen_addr = "127.0.0.1:9091"
data_dir = "/run/sb"
node_name = "ci-boot-grow"
discovery_disabled = true
EOT
STORMBLOCK_ADMIN_GATE=audit; export STORMBLOCK_ADMIN_GATE
up() { # port pid
    for i in $(seq 1 200); do
        api http://127.0.0.1:$1/api/v1/health 2>/dev/null | grep '"status":"' | grep -qv '"status":"starting"' && return 0
        alive $2 || return 1; sleep 0.2
    done; return 1
}
die() { r setup "FAIL ($1)"; for l in /run/*.log; do log "${l##*/}" "$l" 15; done; poweroff -f; }
mk() { api -X POST http://127.0.0.1:9091/api/v1/volumes -d "$1" >/dev/null || die "volume $1"; }
patch() { curl -s -m 60 -H 'Authorization: Bearer t' -H 'Content-Type: application/json' -X PATCH http://127.0.0.1:$1/apis/storage.storm.io/v1/volumes/$2 -d "{\"spec\":$3}"; }
obj() { api http://127.0.0.1:$1/apis/storage.storm.io/v1/volumes/$2; }
capacity() { obj $1 $2 | sed -n 's/.*"capacityBytes":\([0-9]*\).*/\1/p'; }
mib() { df -k $1 | awk 'NR>1 { print int($2/1024); exit }'; }

# 1. The volumes, as an image lays them: clones of a sealed ext4 blank.
stormblock --config /run/sb.toml --data-dir /run/sb --no-iscsi > /run/daemon.log 2>&1 &
d=$!
up 9091 $d || die daemon
api -X POST http://127.0.0.1:9091/api/v1/slabs -d '{"device_path":"/dev/vda","role":"system"}' >/dev/null || die slab
api -X POST http://127.0.0.1:9091/api/v1/fstemplates -d '{"name":"datablank","size":"512M"}' >/dev/null || die blank
mk '{"name":"root","size":"64M"}'
for v in data behind plain; do mk "{\"name\":\"$v\",\"from_template\":\"datablank\"}"; done
for v in data behind; do patch 9091 $v '{"grow":{"max":"8G","step":"1G"}}' | grep -q '"kind":"Volume"' || die "grow on $v"; done
patch 9091 behind '{"sizeBytes":6442450944}' | grep -q '"kind":"Volume"' || die "behind made larger"
kill -TERM $d; wait $d

# 2. Booted: served by boot-local, taken over by adopt-ublk.
META=
stormblock boot-local --slab /dev/vda --volume root --check > /run/check.log 2>&1 || META="--meta /run/sb"
stormblock boot-local --slab /dev/vda $META --volume root --writable data --writable behind --writable plain > /run/boot-local.log 2>&1 &
for i in $(seq 1 100); do [ -b /dev/ublkb3 ] && [ -e /run/stormblock/handover.json ] && break; sleep 0.2; done
[ -b /dev/ublkb3 ] || die boot-local
stormblock --config /run/sb.toml adopt-ublk --api 127.0.0.1:9095 --data-dir /run/eng1 > /run/adopt-a.log 2>&1 &
a=$!
for i in $(seq 1 300); do grep -q "^Adopted" /run/adopt-a.log && break; alive $a || die adopt; sleep 0.1; done
up 9095 $a || die "adopt's API"
n=1
for v in data behind plain; do
    mkdir -p /mnt/$v; mount -t ext4 /dev/ublkb$n /mnt/$v || die "mount $v"; n=$((n+1))
done
d0=$(mib /mnt/data); b0=$(mib /mnt/behind); p0=$(mib /mnt/plain)
echo "GUEST mounted: data $d0 MiB, behind $b0 MiB (volume $(capacity 9095 behind)), plain $p0 MiB"

# 3. A volume far larger than its filesystem says so.
for i in $(seq 1 80); do obj 9095 behind | grep -q '"behind":{' && break; sleep 0.5; done
obj 9095 behind | grep -q '"filesystemBytes":536870912' && r behind-said PASS \
    || { r behind-said FAIL; obj 9095 behind | sed 's/^/LOG behind: /'; echo; }

# 4. Filled past 80 %.
for v in data behind plain; do dd if=/dev/urandom of=/mnt/$v/fill bs=1M count=420 2>/dev/null; done
sync
sum=$(cksum < /mnt/data/fill)
df -k | grep /mnt | sed 's/^/GUEST filled: /'
for i in $(seq 1 180); do [ "$(mib /mnt/data)" -gt $((d0 + 900)) ] && [ "$(mib /mnt/behind)" -gt $((b0 + 900)) ] && break; sleep 0.5; done
d1=$(mib /mnt/data); b1=$(mib /mnt/behind); p1=$(mib /mnt/plain)
echo "GUEST grown: data $d0 -> $d1 MiB (volume $(capacity 9095 data)), behind $b0 -> $b1 MiB (volume $(capacity 9095 behind)), plain $p0 -> $p1 MiB"
dd if=/dev/zero of=/mnt/data/more bs=1M count=600 conv=fsync 2>/dev/null; more=$?
echo 3 > /proc/sys/vm/drop_caches
if [ "$d1" -gt $((d0 + 900)) ] && [ "$d1" -lt $((d0 + 1100)) ] && [ "$more" = 0 ] && [ "$(cksum < /mnt/data/fill)" = "$sum" ] \
   && [ "$(capacity 9095 data)" = 1610612736 ] && obj 9095 data | grep -q '"grown":\['; then
    r policy PASS
else
    r policy "FAIL (write into the new room: $more)"; obj 9095 data | sed 's/^/LOG data: /'; echo
fi
if [ "$b1" -gt $((b0 + 900)) ] && [ "$b1" -lt $((b0 + 1100)) ] && [ "$(capacity 9095 behind)" = 6442450944 ]; then
    r behind-step PASS
else
    r behind-step FAIL; obj 9095 behind | sed 's/^/LOG behind: /'; echo
fi
[ "$p1" = "$p0" ] && r no-policy PASS || r no-policy "FAIL ($p0 -> $p1)"

# 5. By spec.sizeBytes, mounted.
patch 9095 plain '{"sizeBytes":2147483648}' > /tmp/patch
sed -n 's/.*"lastResize":\({[^}]*}\).*/GUEST patch: \1/p' /tmp/patch; echo
p2=$(mib /mnt/plain)
[ "$p2" -gt 1900 ] && r patch PASS || { r patch "FAIL ($p1 -> $p2 MiB)"; sed 's/^/LOG patch: /' /tmp/patch; echo; }

# 6. The next engine takes the same devices over and grows one again.
stormblock --config /run/sb.toml adopt-ublk --api 127.0.0.1:9096 --data-dir /run/eng2 > /run/adopt-b.log 2>&1 &
b=$!
wait $a
for i in $(seq 1 300); do grep -q "^Adopted" /run/adopt-b.log && break; alive $b || break; sleep 0.1; done
up 9096 $b
patch 9096 plain '{"sizeBytes":3221225472}' > /tmp/patch
sed -n 's/.*"lastResize":\({[^}]*}\).*/GUEST handed-on: \1/p' /tmp/patch; echo
p3=$(mib /mnt/plain)
if alive $b && [ "$p3" -gt 2900 ] && [ "$(cksum < /mnt/data/fill)" = "$sum" ] && ! grep -q " /mnt/[a-z]* ext4 ro" /proc/mounts; then
    r handed-on PASS
else
    r handed-on "FAIL ($p2 -> $p3 MiB)"; sed 's/^/LOG patch: /' /tmp/patch; echo; log adopt-b /run/adopt-b.log 20
fi
dmesg | grep -iE "ext4-fs|ublk|I/O error" | tail -12 | sed 's/^/GUEST dmesg: /'
for v in data behind plain; do umount /mnt/$v; done
kill -TERM $b; wait $b
echo "GUEST done"
poweroff -f
EOF
chmod +x "$I/init"
(cd "$I" && find . | cpio -o -H newc 2>/dev/null | gzip -1) > "$W/initrd.gz"
truncate -s 24G "$W/a.img"

say "boot $KERNEL in QEMU"
ACCEL=tcg; [ -w /dev/kvm ] && ACCEL=kvm
timeout 780 qemu-system-x86_64 -machine q35,accel=$ACCEL -cpu max -m 3072 -smp 4 \
    -nographic -no-reboot -kernel "$KERNEL" -initrd "$W/initrd.gz" \
    -append "console=ttyS0 panic=-1 loglevel=4" \
    -drive file="$W/a.img",if=virtio,format=raw > "$W/guest.log" 2>&1
tr -d '\r' < "$W/guest.log" | grep -aE '^(RESULT|GUEST|LOG|WATCHDOG)|panick'

for m in behind-said policy behind-step no-policy patch handed-on; do
    grep -qa "^RESULT $m PASS" <(tr -d '\r' < "$W/guest.log") || fail "$m"
done
if [ "$FAILS" = 0 ]; then echo "ALL PASS"; exit 0; fi
echo "FAILURES: $FAILS"; exit 1
