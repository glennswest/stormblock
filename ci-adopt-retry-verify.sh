#!/usr/bin/env bash
# ci-adopt-retry-verify.sh — adopt-ublk when its restore fails after the
# incumbent has exited (#190). Unprivileged on dev: the engine runs as root
# inside a QEMU guest, where ublk_drv is its own.
#
# In the guest, a volume with known bytes on /dev/vda is served as
# /dev/ublkb0 by `boot-local` (the incumbent), then:
#
#   retry      adopt-ublk whose first two restores fail (the test hook
#              STORMBLOCK_ADOPT_TEST_FAIL_RESTORES=2): it says so on the
#              console, takes the device on the third, and a read started
#              while nothing served it completes with the right bytes
#   give up    a second adopt-ublk whose restores always fail, with a 5 s
#              budget: exit 75, /run/stormblock/adopt-failed.json, the device
#              still there and held — a read started then waits, not fails
#   rerun      adopt-ublk again: it takes the held device, the waiting read
#              completes with the right bytes, the failure record is gone
#   refused    adopt-ublk told to read a slab on /dev/ublkb0: refused before
#              the stand-down, and the server it would have replaced still
#              serves
#   standdown  (#538) with reads in flight, under 1 s from asking to quiesced
#   timing     (#303) the handover's steps on the console ([adopt +T s] …,
#              the slab devices attached before the stand-down is asked for,
#              [boot-local stop +T s] …) and handover-state.json `serving`
#   sigterm-handover  (#144) the adopter the next one stands down gets
#              SIGTERM and stops in order (exit 0); the next one serves
#   sigterm-capture   (#144) a file written to the engine's state dir just
#              before SIGTERM is in the next adopter's: only the final
#              state capture can have put it there
#   memfd      (#805) adopt-ublk started from an ext4 disk (/dev/vdb) takes
#              the device: it says its code runs from memory, keeps its pid
#              (/proc/<pid>/exe a memfd), health says engine_code memory, and
#              it serves the same bytes
#   version    (#189) boot-local records its engine version; the first
#              adopter says it is the same, and rewrites the record as its own
#   version-refused   the record made to say 16.1.0: an adopter with
#              --version-mismatch refuse exits before the stand-down, and the
#              incumbent serves on
#   version-warn      the next adopter (default warn) says WARNING with both
#              versions, takes over, and records its own version
#
#   attached   (#866) devices attached after boot are in the handover record;
#              one with an ext4 mounted and written with fsync all through the
#              hand-over has no write fail; one attached, and one detached and
#              deleted, between the adopter's checks and the stand-down are
#              taken as they are then
#   second-refused / restart-refused  (#866) another adopter while a
#              hand-over runs, before the stand-down and the moment the
#              incumbent has exited, is refused, naming the first's pid
#   adopted-detach / handed-on  (#866) the successor detaches one of them,
#              and hands the other on to its own successor
#   detach-now  (#866) a detach the moment after a mount is refused, naming
#              it, and the moment after the umount is taken
#   volume-gone  (#866) an attached device whose volume is gone is left out,
#              said; the node's root is served all the same
#
# Needs: cargo, qemu-system-x86_64, /boot/vmlinuz-$(uname -r) and its
# ublk_drv module, a static busybox and curl. Run on dev through sc-build:
#   sc-build 'sh ci-adopt-retry-verify.sh'
set -uo pipefail

KVER=${KVER:-$(uname -r)}
KERNEL=${KERNEL:-/boot/vmlinuz-$KVER}
BUSYBOX=${BUSYBOX:-$(command -v busybox.musl.static || command -v busybox)}
CURL=$(command -v curl || true)
ROOT=$(pwd)
mkdir -p "$ROOT/tmp"
export TMPDIR="$ROOT/tmp"
W=$(mktemp -d "$TMPDIR/ci-adopt.XXXXXX")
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
         awk cut tr kill seq mkdir rm timeout pidof ps touch readlink umount sync cp rm; do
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
  ps | sed 's/^/PS /'
  poweroff -f ) &

# 1. A volume with known bytes, written through the daemon, then laid down.
mkdir -p /run/sb
cat > /run/sb.toml <<EOT
[management]
api_token = "t"
listen_addr = "127.0.0.1:9091"
data_dir = "/run/sb"
node_name = "ci-adopt"
discovery_disabled = true
EOT
# The node token may format a slab here (#274's gate, audit mode).
STORMBLOCK_ADMIN_GATE=audit stormblock --config /run/sb.toml --data-dir /run/sb --no-iscsi > /run/daemon.log 2>&1 &
d=$!
for i in $(seq 1 100); do api http://127.0.0.1:9091/api/v1/health 2>/dev/null | grep '"status":"' | grep -qv '"status":"starting"' && break; sleep 0.2; done
api -X POST http://127.0.0.1:9091/api/v1/slabs -d '{"device_path":"/dev/vda","role":"system"}' >/dev/null \
    || { r setup "FAIL (slab)"; log daemon /run/daemon.log; poweroff -f; }
id=$(api -X POST http://127.0.0.1:9091/api/v1/volumes -d '{"name":"root","size":"64M"}' \
    | sed -n 's/.*"id":"\([0-9a-f-]*\)".*/\1/p' | head -1)
dev=$(api -X POST http://127.0.0.1:9091/api/v1/volumes/$id/attach -d '{"transport":"ublk"}' \
    | sed -n 's/.*"device_hint":"\([^"]*\)".*/\1/p')
[ -b "$dev" ] || { r setup "FAIL (attach '$dev')"; log daemon /run/daemon.log; poweroff -f; }
dd if=/dev/urandom of=/tmp/pat bs=1M count=4 2>/dev/null
dd if=/tmp/pat of=$dev bs=1M count=4 oflag=direct 2>/dev/null
api -X DELETE http://127.0.0.1:9091/api/v1/volumes/$id/attach >/dev/null
# The engine's own state volume (#144): an ext4 blank, cloned under its name.
api -X POST http://127.0.0.1:9091/api/v1/fstemplates -d '{"name":"stateblank","size":"16M"}' >/dev/null \
    || { r setup "FAIL (state blank)"; log daemon /run/daemon.log; poweroff -f; }
api -X POST http://127.0.0.1:9091/api/v1/volumes -d '{"name":"stormblock-state","from_template":"stateblank"}' >/dev/null \
    || { r setup "FAIL (state volume)"; log daemon /run/daemon.log; poweroff -f; }
kill -TERM $d; wait $d
echo "GUEST volume root ($id) written; daemon stopped"

# Where boot-local finds the records: in the slab, else the daemon's dir.
META=
stormblock boot-local --slab /dev/vda --volume root --check > /run/check.log 2>&1 \
    || META="--meta /run/sb"
echo "GUEST boot-local ${META:-with the slab's own records}"

# 2. The incumbent.
stormblock boot-local --slab /dev/vda $META --volume root > /run/boot-local.log 2>&1 &
inc=$!
for i in $(seq 1 100); do [ -b /dev/ublkb0 ] && [ -e /run/stormblock/handover.json ] && break; sleep 0.2; done
dd if=/dev/ublkb0 of=/tmp/b0 bs=1M count=4 iflag=direct 2>/dev/null
cmp -s /tmp/pat /tmp/b0 && r incumbent-serves PASS || { r incumbent-serves FAIL; log boot-local /run/boot-local.log; poweroff -f; }

# A read the moment the server is gone: it must wait, then get the bytes.
# Not in $(...): the reader must be this shell's child to be waited for.
read_in_gap() {
    srv=$1; out=$2
    for i in $(seq 1 600); do alive $srv || break; sleep 0.05; done
    dd if=/dev/ublkb0 of=$out bs=1M count=4 iflag=direct >/dev/null 2>&1 &
    RD=$!
}

# Requests in flight as the stand-down is asked for (#538).
( while :; do dd if=/dev/ublkb0 of=/dev/null bs=64k count=64 iflag=direct 2>/dev/null; done ) & busy=$!

# 3. retry: two failed restores, then the device is taken.
STORMBLOCK_ADOPT_TEST_FAIL_RESTORES=2 stormblock adopt-ublk > /run/adopt-a.log 2>&1 &
a=$!
read_in_gap $inc /tmp/ra; rd=$RD
for i in $(seq 1 200); do grep -q "Adopted\|adopted" /run/adopt-a.log && break; alive $a || break; sleep 0.1; done
sleep 1
kill $busy 2>/dev/null; wait $busy 2>/dev/null
wait $rd 2>/dev/null
# The console line (the log has its own ERROR line for each).
said=$(grep -c "restore attempt [0-9]* failed (" /run/adopt-a.log)
echo "GUEST retry: failures on the console: $said"
if alive $a && cmp -s /tmp/pat /tmp/ra && [ "$said" = 2 ]; then
    r retry PASS
else
    r retry "FAIL (adopter $(alive $a && echo up || echo down), gap read $(cmp -s /tmp/pat /tmp/ra && echo right || echo wrong))"
    log adopt-a /run/adopt-a.log 20
fi

# 3a0. standdown (#538): a request in flight holds nothing up. A blocking join
# of the queue workers on the export's one thread made this 5 s.
sd=$(awk '/^\[adopt \+.*asking the incumbent/ { gsub(/[^0-9.]/,"",$2); a=$2 }
          /^\[adopt \+.*quiesced/ { gsub(/[^0-9.]/,"",$2); print $2 - a; exit }' /run/adopt-a.log)
stuck=$(grep -c 'still running at exit' /run/boot-local.log)
echo "GUEST standdown: ${sd:-?} s from asking to quiesced; requests left running: $stuck"
if [ -n "$sd" ] && awk -v s="$sd" 'BEGIN { exit !(s < 1) }' && [ "$stuck" = 0 ]; then
    r standdown PASS
else
    r standdown "FAIL (${sd:-?} s, $stuck left running)"
fi

# 3a. version (#189): the incumbent's version recorded, compared, rewritten.
ver=$(stormblock --version 2>/dev/null | awk '{print $NF}')
recv=$(sed -n 's/.*"engine_version": *"\([^"]*\)".*/\1/p' /run/stormblock/handover.json)
echo "GUEST version: binary $ver, record $recv"
if [ -n "$ver" ] && [ "$recv" = "$ver" ] && grep -q "adopt: the incumbent engine is v$ver, the same as this one" /run/adopt-a.log; then
    r version PASS
else
    r version "FAIL (binary '$ver', record '$recv')"; log adopt-a /run/adopt-a.log 10
fi

# 3b. timing (#303): the handover's steps on the console, and its state.
grep -h '^\[slabs +\|^\[adopt +' /run/adopt-a.log | sed 's/^/GUEST timing: /'
grep -h '^\[boot-local stop +' /run/boot-local.log | sed 's/^/GUEST timing: /'
hs=$(sed -n 's/.*"state": *"\([a-z]*\)".*/\1/p' /run/stormblock/handover-state.json 2>/dev/null)
# The devices attached before the stand-down is asked for (#303, owner: A).
att=$(grep -n 'attached before the stand-down' /run/adopt-a.log | head -1 | cut -d: -f1)
ask=$(grep -n 'asking the incumbent to stand down' /run/adopt-a.log | head -1 | cut -d: -f1)
if [ "$hs" = serving ] && grep -q '^\[adopt +.*live again' /run/adopt-a.log \
   && grep -q '^\[adopt +.*the incumbent has exited' /run/adopt-a.log \
   && [ -n "$att" ] && [ -n "$ask" ] && [ "$att" -lt "$ask" ] \
   && grep -q '^\[boot-local stop +.*released' /run/boot-local.log; then
    r timing PASS
else
    r timing "FAIL (state '$hs')"
fi
sed 's/^/GUEST handover-state: /' /run/stormblock/handover-state.json 2>/dev/null | tr -d '\n'; echo

# 4. give up: every restore fails, 5 s budget.
STORMBLOCK_ADOPT_TEST_FAIL_RESTORES=1000 STORMBLOCK_ADOPT_RESTORE_SECS=5 \
    stormblock adopt-ublk > /run/adopt-b.log 2>&1 &
b=$!
read_in_gap $a /tmp/rb; held=$RD
wait $b; rc=$?
echo "GUEST give-up: exit $rc"
sleep 2
if [ "$rc" = 75 ] && [ -e /run/stormblock/adopt-failed.json ] && [ -b /dev/ublkb0 ] && alive $held \
   && grep -q "FATAL: adopt-ublk gave up" /run/adopt-b.log; then
    r give-up PASS
else
    r give-up "FAIL (exit $rc, marker $([ -e /run/stormblock/adopt-failed.json ] && echo yes || echo no), read $(alive $held && echo waiting || echo ended))"
    log adopt-b /run/adopt-b.log 20
fi
sed 's/^/GUEST marker: /' /run/stormblock/adopt-failed.json 2>/dev/null | head -12; echo

# 5. rerun: takes the held device; the waiting read completes.
stormblock adopt-ublk > /run/adopt-c.log 2>&1 &
c=$!
wait $held 2>/dev/null
sleep 1
if alive $c && cmp -s /tmp/pat /tmp/rb && [ ! -e /run/stormblock/adopt-failed.json ]; then
    r rerun PASS
else
    r rerun "FAIL (adopter $(alive $c && echo up || echo down), marker $([ -e /run/stormblock/adopt-failed.json ] && echo left || echo gone))"
    log adopt-c /run/adopt-c.log 20
fi

# 6. refused: a slab on the ublk device itself is refused before the stand-down.
stormblock adopt-ublk --slab /dev/ublkb0 > /run/adopt-d.log 2>&1
rc=$?
dd if=/dev/ublkb0 of=/tmp/rd bs=1M count=4 iflag=direct 2>/dev/null
if [ "$rc" != 0 ] && [ "$rc" != 75 ] && alive $c && cmp -s /tmp/pat /tmp/rd \
   && grep -q "is on ublk device" /run/adopt-d.log; then
    r refused PASS
else
    r refused "FAIL (exit $rc)"; log adopt-d /run/adopt-d.log 20
fi
grep -h "is on ublk device" /run/adopt-d.log | head -1 | sed 's/^/GUEST refused: /'

# 6b. version-refused (#189): the record says an older engine; refuse means
#     nothing is stood down.
sed -i 's/"engine_version": *"[^"]*"/"engine_version": "16.1.0"/' /run/stormblock/handover.json
stormblock adopt-ublk --version-mismatch refuse > /run/adopt-v.log 2>&1
rc=$?
dd if=/dev/ublkb0 of=/tmp/rv bs=1M count=4 iflag=direct 2>/dev/null
if [ "$rc" != 0 ] && [ "$rc" != 75 ] && alive $c && cmp -s /tmp/pat /tmp/rv \
   && grep -q "refused (--version-mismatch refuse): the incumbent engine is v16.1.0" /run/adopt-v.log; then
    r version-refused PASS
else
    r version-refused "FAIL (exit $rc)"; log adopt-v /run/adopt-v.log 10
fi

# 7. sigterm-handover (#144): the adopter stood down by the next one gets
#    SIGTERM and stops in order (exit 0, devices released, not deleted); the
#    next one serves the same bytes.
stormblock adopt-ublk --api 127.0.0.1:9095 --data-dir /run/eng1 > /run/adopt-e.log 2>&1 &
e=$!
wait $c; crc=$?
for i in $(seq 1 200); do grep -q "Adopted" /run/adopt-e.log && break; alive $e || break; sleep 0.1; done
for i in $(seq 1 100); do curl -s -m 2 http://127.0.0.1:9095/api/v1/health 2>/dev/null | grep '"status":"' | grep -qv '"status":"starting"' && break; sleep 0.2; done
dd if=/dev/ublkb0 of=/tmp/re bs=1M count=4 iflag=direct 2>/dev/null
if [ "$crc" = 0 ] && grep -q "adopt: SIGTERM" /run/adopt-c.log && grep -q "adopt: stopped" /run/adopt-c.log \
   && alive $e && cmp -s /tmp/pat /tmp/re; then
    r sigterm-handover PASS
else
    r sigterm-handover "FAIL (old adopter exit $crc)"; log adopt-c /run/adopt-c.log 10; log adopt-e /run/adopt-e.log 10
fi
# 7b. version-warn (#189): the adopter that took over from the "16.1.0"
#     incumbent said so, and recorded its own version.
recv=$(sed -n 's/.*"engine_version": *"\([^"]*\)".*/\1/p' /run/stormblock/handover.json)
grep -h "WARNING: adopt:" /run/adopt-e.log | head -1 | sed 's/^/GUEST version-warn: /'
if grep -q "WARNING: adopt: the incumbent engine is v16.1.0 and this one is v$ver" /run/adopt-e.log \
   && [ "$recv" = "$ver" ] && alive $e; then
    r version-warn PASS
else
    r version-warn "FAIL (record '$recv')"; log adopt-e /run/adopt-e.log 10
fi

# 8. sigterm-capture (#144): what the engine wrote just before a SIGTERM is
#    in its state volume for the next one — only the final capture puts it
#    there (the periodic one runs every 10 s).
echo "written at $(cut -d' ' -f1 /proc/uptime)" > /run/eng1/marker-144
kill -TERM $e
wait $e; erc=$?
stormblock adopt-ublk --api 127.0.0.1:9096 --data-dir /run/eng2 > /run/adopt-f.log 2>&1 &
f=$!
for i in $(seq 1 200); do grep -q "Adopted" /run/adopt-f.log && break; alive $f || break; sleep 0.1; done
dd if=/dev/ublkb0 of=/tmp/rf bs=1M count=4 iflag=direct 2>/dev/null
# The state is restored after "Adopted" is said, before the API is up.
for i in $(seq 1 100); do [ -e /run/eng2/marker-144 ] && break; alive $f || break; sleep 0.1; done
grep -h "final state capture" /run/adopt-e.log | sed 's/^/GUEST sigterm: /'
if [ "$erc" = 0 ] && cmp -s /run/eng1/marker-144 /run/eng2/marker-144 && [ -b /dev/ublkb0 ] \
   && alive $f && cmp -s /tmp/pat /tmp/rf; then
    r sigterm-capture PASS
else
    r sigterm-capture "FAIL (exit $erc, marker $([ -e /run/eng2/marker-144 ] && echo restored || echo missing))"
    log adopt-e /run/adopt-e.log 15; log adopt-f /run/adopt-f.log 15
fi

# 9. memfd (#805): an adopter started from a file on a disk (ext4 on
#    /dev/vdb, as a node's is on a volume) runs from a memfd copy, same pid.
mkdir -p /mnt/bin && mount -t ext4 -o ro /dev/vdb /mnt/bin 2>&1 | sed 's/^/LOG mount vdb: /'
/mnt/bin/stormblock adopt-ublk --api 127.0.0.1:9097 --data-dir /run/eng3 > /run/adopt-g.log 2>&1 &
g=$!
wait $f
for i in $(seq 1 200); do grep -q "Adopted" /run/adopt-g.log && break; alive $g || break; sleep 0.1; done
h=""
for i in $(seq 1 100); do h=$(curl -s -m 2 http://127.0.0.1:9097/api/v1/health) && case "$h" in ''|*'"status":"starting"'*) false ;; esac && break; sleep 0.2; done
gexe=$(readlink /proc/$g/exe)
dd if=/dev/ublkb0 of=/tmp/rg bs=1M count=4 iflag=direct 2>/dev/null
# The INFO line is in the engine's record; the console (stderr) has WARN.
grep -h "its code runs from" /run/adopt-g.log /run/stormblock/stormblock.log 2>/dev/null | tail -1 | sed 's/^/GUEST memfd: /'
echo "GUEST memfd: pid $g runs $gexe"
if alive $g && grep -h "its code runs from" /run/adopt-g.log /run/stormblock/stormblock.log 2>/dev/null | tail -1 \
       | grep -q "its code runs from memory, .* copied from /mnt/bin/stormblock into a sealed memfd" \
   && case "$gexe" in /memfd:stormblock*) true ;; *) false ;; esac \
   && echo "$h" | grep -q '"engine_code":"memory"' && cmp -s /tmp/pat /tmp/rg; then
    r memfd PASS
else
    r memfd "FAIL (exe '$gexe')"; log adopt-g /run/adopt-g.log 15
fi

# 10. attached (#866): devices attached after boot go through a hand-over
#     with a filesystem mounted and written on; what is attached and detached
#     between the adopter's checks and the stand-down is taken as it is then;
#     a second adopter is refused, before the stand-down and after it.
tok="--config /run/sb.toml"
mkvol() { api -X POST http://127.0.0.1:$1/api/v1/volumes -d "$2" | sed -n 's/.*"id":"\([0-9a-f-]*\)".*/\1/p' | head -1; }
attach() { api -X POST http://127.0.0.1:$1/api/v1/volumes/$2/attach -d '{"transport":"ublk"}' | sed -n 's/.*"device_hint":"\([^"]*\)".*/\1/p'; }
adopted() { # log pid port
    for i in $(seq 1 300); do grep -q "^Adopted" $1 && break; alive $2 || break; sleep 0.1; done
    for i in $(seq 1 100); do api http://127.0.0.1:$3/api/v1/health 2>/dev/null | grep '"status":"' | grep -qv '"status":"starting"' && break; alive $2 || break; sleep 0.2; done
}
gone() { for i in $(seq 1 100); do [ -b $1 ] || return 0; sleep 0.1; done; return 1; }
rec() { tr -d ' \n' < /run/stormblock/handover.json; }
has() { rec | grep -q "\"dev_id\":${1#/dev/ublkb},\"volume\":\"$2\",\"attached\""; }
STORMBLOCK_ADMIN_GATE=audit; export STORMBLOCK_ADMIN_GATE

stormblock $tok adopt-ublk --api 127.0.0.1:9098 --data-dir /run/eng4 > /run/adopt-h.log 2>&1 &
h=$!
wait $g
adopted /run/adopt-h.log $h 9098
api -X POST http://127.0.0.1:9098/api/v1/fstemplates -d '{"name":"ctrblank","size":"32M"}' >/dev/null || echo "LOG no ctrblank"
v1=$(mkvol 9098 '{"name":"ctr1","from_template":"ctrblank"}'); d1=$(attach 9098 $v1)
v2=$(mkvol 9098 '{"name":"ctr2","size":"16M"}'); d2=$(attach 9098 $v2)
echo "GUEST attached: ctr1 $d1, ctr2 $d2"
mkdir -p /mnt/c1; mount -t ext4 $d1 /mnt/c1 2>&1 | sed 's/^/LOG mount ctr1: /'
if [ -b "$d1" ] && [ -b "$d2" ] && grep -q " /mnt/c1 " /proc/mounts && has $d1 $v1 && has $d2 $v2; then
    r attached-recorded PASS
else
    r attached-recorded "FAIL"; rec | sed 's/^/LOG record: /'; echo; log adopt-h /run/adopt-h.log 15
fi
cp /tmp/pat /mnt/c1/pat; sync
# How long 10 writes with fsync take: a disk of the guest's own (/dev/vdc, what
# this machine's storage costs), and the mounted volume before and after.
ten() { # file|device
    t0=$(cut -d' ' -f1 /proc/uptime)
    for k in 1 2 3 4 5 6 7 8 9 10; do dd if=/tmp/pat of=$1 bs=4k count=1 seek=$k conv=notrunc,fsync 2>/dev/null; done
    awk -v a=$t0 -v b=$(cut -d' ' -f1 /proc/uptime) 'BEGIN { printf "%d", (b-a)*1000 }'
}
echo "GUEST ten fsyncs before: disk $(ten /dev/vdc) ms, mounted volume $(ten /mnt/c1/t) ms, raw volume $(ten $d2) ms"
( n=0; while [ ! -e /tmp/stopw ]; do
      n=$((n+1)); dd if=/tmp/pat of=/mnt/c1/w bs=4k count=1 seek=$((n % 256)) conv=notrunc,fsync 2>/dev/null \
          || { echo "write $n" >> /tmp/werr; sleep 1; }
      echo $n > /tmp/wn; echo "$n $(cut -d' ' -f1 /proc/uptime)" >> /tmp/wt
  done ) & w=$!

STORMBLOCK_ADOPT_TEST_PAUSE_MS=6000 STORMBLOCK_ADOPT_TEST_FAIL_RESTORES=2 \
    stormblock $tok adopt-ublk --api 127.0.0.1:9099 --data-dir /run/eng5 > /run/adopt-i.log 2>&1 &
i1=$!
for i in $(seq 1 100); do grep -q "ms before the stand-down" /run/adopt-i.log && break; sleep 0.1; done
# Before the stand-down: another adopter, by hand.
stormblock $tok adopt-ublk > /run/adopt-j.log 2>&1; rc=$?
if [ "$rc" != 0 ] && grep -q "another hand-over is in progress (pid $i1).*Nothing was stood down" /run/adopt-j.log && alive $h; then
    r second-refused PASS
else
    r second-refused "FAIL (exit $rc)"; log adopt-j /run/adopt-j.log 8
fi
# And the incumbent goes on: one attached, one detached and deleted.
v3=$(mkvol 9098 '{"name":"ctr3","size":"16M"}'); d3=$(attach 9098 $v3)
dd if=/tmp/pat of=$d3 bs=1M count=4 oflag=direct 2>/dev/null
api -X DELETE http://127.0.0.1:9098/api/v1/volumes/$v2/attach >/dev/null; gone $d2 || echo "LOG $d2 still there"
api -X DELETE http://127.0.0.1:9098/api/v1/volumes/$v2 >/dev/null || echo "LOG ctr2 not deleted"
alive $h && ! grep -q "asking the incumbent" /run/adopt-i.log && echo "GUEST changed before the stand-down: ctr3 $d3 attached, ctr2 deleted" \
    || r window "FAIL (the stand-down came first)"
# After it: the boot unit starting the engine again the moment it exits.
wait $h
stormblock $tok adopt-ublk > /run/adopt-k.log 2>&1; rc=$?
if [ "$rc" != 0 ] && grep -q "another hand-over is in progress (pid $i1)" /run/adopt-k.log && alive $i1; then
    r restart-refused PASS
else
    r restart-refused "FAIL (exit $rc)"; log adopt-k /run/adopt-k.log 8
fi
n0=$(cat /tmp/wn)
adopted /run/adopt-i.log $i1 9099
# Writes go on, not one let through: five more within 60 s.
up=$(cut -d' ' -f1 /proc/uptime)
for i in $(seq 1 600); do n1=$(cat /tmp/wn); [ "$n1" -ge $((n0 + 5)) ] && break; sleep 0.1; done
echo "GUEST serving again at $up; writes (number, uptime): $(tail -20 /tmp/wt | tr '\n' ';')"
echo "GUEST ten fsyncs after: disk $(ten /dev/vdc) ms, mounted volume $(ten /mnt/c1/t) ms"
echo 3 > /proc/sys/vm/drop_caches
dd if=$d3 of=/tmp/r3 bs=1M count=4 iflag=direct 2>/dev/null
dd if=/dev/ublkb0 of=/tmp/ri bs=1M count=4 iflag=direct 2>/dev/null
grep -hE "attached after boot|adopting /dev|not adopted|^Adopted" /run/adopt-i.log | sed 's/^/GUEST attached: /'
echo "GUEST attached: writes $n0 before, $n1 after; failed: $(cat /tmp/werr 2>/dev/null | wc -l)"
if alive $i1 && [ ! -e /tmp/werr ] && [ "$n1" -ge $((n0 + 5)) ] && cmp -s /tmp/pat /mnt/c1/pat \
   && cmp -s /tmp/pat /tmp/ri && ! grep -q " /mnt/c1 ext4 ro" /proc/mounts; then
    r attached-mounted PASS
else
    r attached-mounted FAIL; log adopt-i /run/adopt-i.log 25; dmesg | tail -8 | sed 's/^/LOG dmesg: /'
fi
if cmp -s /tmp/pat /tmp/r3 && [ ! -b $d2 ] && has $d1 $v1 && has $d3 $v3 && ! rec | grep -q "$v2"; then
    r attached-window PASS
else
    r attached-window FAIL; rec | sed 's/^/LOG record: /'; echo; log adopt-i /run/adopt-i.log 25
fi

# 11. The adopted devices are the new engine's exports: a detach takes one
#     down, and the other goes through the next hand-over.
touch /tmp/stopw; wait $w
del() { curl -s -m 60 -w ' HTTP %{http_code}' -H 'Authorization: Bearer t' -X DELETE http://127.0.0.1:9099/api/v1/volumes/$1 2>&1 | tr -d '\n'; }
um=$(umount /mnt/c1 2>&1; echo "exit $?")
a1=$(del $v1/attach); gone $d1; g1=$?
has $d1 $v1; h1=$?
a2=$(del $v1)
echo "GUEST adopted-detach: umount: $um; detach: $a1; device gone: $g1; in the record: $h1; delete: $a2"
case "$um|$a1|$g1|$h1|$a2" in
"exit 0|"*"HTTP 200|0|1|"*"HTTP 2"??) r adopted-detach PASS ;;
*) r adopted-detach FAIL; log adopt-i /run/adopt-i.log 10
   for m in /proc/[0-9]*/mountinfo; do grep -q "$d1" $m 2>/dev/null && echo "LOG still mounted in ${m%/mountinfo}"; done ;;
esac
# 11b. A detach asks the kernel, not a mount table up to 2 s old: refused the
#      moment after a mount, taken the moment after the umount.
v4=$(mkvol 9099 '{"name":"ctr4","from_template":"ctrblank"}'); d4=$(attach 9099 $v4)
bad=
for i in 1 2 3; do
    mount -t ext4 $d4 /mnt/c1; m1=$(del $v4/attach)
    case "$m1" in *"is mounted at /mnt/c1"*"HTTP 409") ;; *) bad="$bad mounted: $m1;" ;; esac
    umount /mnt/c1
done
m2=$(del $v4/attach)
case "$m2" in *"HTTP 200") ;; *) bad="$bad unmounted: $m2;" ;; esac
[ -z "$bad" ] && gone $d4 && r detach-now PASS || r detach-now "FAIL ($bad)"

stormblock $tok adopt-ublk --api 127.0.0.1:9100 --data-dir /run/eng6 > /run/adopt-l.log 2>&1 &
l1=$!
wait $i1
adopted /run/adopt-l.log $l1 9100
rm -f /tmp/r3; dd if=$d3 of=/tmp/r3 bs=1M count=4 iflag=direct 2>/dev/null
if alive $l1 && cmp -s /tmp/pat /tmp/r3 && has $d3 $v3; then
    r handed-on PASS
else
    r handed-on FAIL; log adopt-l /run/adopt-l.log 20
fi

# 12. An attached device whose volume is gone costs that device, not the node.
sed -i "s/$v3/00000000-0000-4000-8000-000000000866/" /run/stormblock/handover.json
stormblock $tok adopt-ublk --api 127.0.0.1:9101 --data-dir /run/eng7 > /run/adopt-m.log 2>&1 &
m1=$!
wait $l1
adopted /run/adopt-m.log $m1 9101
rm -f /tmp/rm; dd if=/dev/ublkb0 of=/tmp/rm bs=1M count=4 iflag=direct 2>/dev/null
timeout 20 stormblock ublk-clear-orphans 2>&1 | sed 's/^/GUEST orphans: /'
if alive $m1 && cmp -s /tmp/pat /tmp/rm && grep -q "WARNING: adopt: $d3 not adopted, its volume" /run/adopt-m.log && gone $d3; then
    r volume-gone PASS
else
    r volume-gone FAIL; log adopt-m /run/adopt-m.log 20
fi
grep -h "asking the incumbent\|has exited; reading\|live again" /run/adopt-i.log | sed 's/^/GUEST timing attached: /'

kill -TERM $m1 2>/dev/null; wait $m1
echo "GUEST done"
poweroff -f
EOF
chmod +x "$I/init"
(cd "$I" && find . | cpio -o -H newc 2>/dev/null | gzip -1) > "$W/initrd.gz"
truncate -s 1G "$W/a.img"
truncate -s 64M "$W/c.img"
# #805: the binary on a disk of its own, ext4, as a node's is on a volume.
mkdir -p "$W/bindisk" && cp "$BIN" "$W/bindisk/stormblock"
mkfs.ext4 -q -F -d "$W/bindisk" "$W/b.img" 512M || { echo "FAIL: mkfs.ext4 -d for the binary's disk"; exit 1; }

say "boot $KERNEL in QEMU"
ACCEL=tcg; [ -w /dev/kvm ] && ACCEL=kvm
timeout 780 qemu-system-x86_64 -machine q35,accel=$ACCEL -cpu max -m 2048 -smp 4 \
    -nographic -no-reboot -kernel "$KERNEL" -initrd "$W/initrd.gz" \
    -append "console=ttyS0 panic=-1 loglevel=4" \
    -drive file="$W/a.img",if=virtio,format=raw \
    -drive file="$W/b.img",if=virtio,format=raw \
    -drive file="$W/c.img",if=virtio,format=raw > "$W/guest.log" 2>&1
tr -d '\r' < "$W/guest.log" | grep -E '^(RESULT|GUEST|LOG|PS|WATCHDOG)|panick'

for m in incumbent-serves retry standdown version timing give-up rerun refused version-refused sigterm-handover version-warn sigterm-capture memfd \
         attached-recorded second-refused restart-refused attached-mounted attached-window adopted-detach detach-now handed-on volume-gone; do
    grep -q "^RESULT $m PASS" <(tr -d '\r' < "$W/guest.log") || fail "$m"
done
if [ "$FAILS" = 0 ]; then echo "ALL PASS"; exit 0; fi
echo "FAILURES: $FAILS"; exit 1
