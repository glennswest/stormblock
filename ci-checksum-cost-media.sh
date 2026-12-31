#!/bin/bash
# Boot media that measures what the checksums under a slab cost on a machine's
# own drive (#869), for a machine nobody has a shell on: it boots, runs
# examples/checksum_cost.rs on one drive, and says the result.
#
#   ci-checksum-cost-media.sh OUT.img
#
# **It erases that drive.** So it is made for one machine and one drive:
#   MAC      a network address the machine has (server1's)
#   MODEL    how the drive's model begins (its 2 TB SATA disk)
# Without both it writes nothing and says why. A USB or removable drive, and a
# drive that is not local (NVMe over fabrics), is never taken; nor is any, if
# more than one fits.
#
# OUT is a GPT disk at 4096-byte blocks with one ESP holding a unified kernel
# image as \EFI\BOOT\BOOTX64.EFI: what stormbootx boots from a claimed volume,
# as baremetalservices-maint is. Everything runs from memory. The result is on
# every console, again each minute; at http://<machine>/; and sent by syslog.
# At the end the drive's first and last MiB are zeroed, so nothing takes it for a slab.
#
# Then it is booted in QEMU, by OVMF, as the machine it is for and as another
# one, which must refuse and leave the drive as it was.
#   SC_BUILD_OUT=cost.img SC_BUILD_OUT_TO=… sc-build 'bash ci-checksum-cost-media.sh cost.img'
set -uo pipefail

OUT=$(realpath -m "${1:?usage: ci-checksum-cost-media.sh OUT.img}")
MAC=${MAC:-ac:1f:6b:8a:a7:9c}
MODEL=${MODEL:-ST2000DM008}
MIB=${MIB:-4096}
# 20 minutes of runs, about 35 with the write-backs: a hardware boot is ended,
# and the machine powered off, 3600 s after power-on.
ROUNDS=${ROUNDS:-5}
SECS=${SECS:-10}
LOGHOST=${LOGHOST:-192.168.8.170}
KVER=${KVER:-$(uname -r)}
KERNEL=${KERNEL:-/boot/vmlinuz-$KVER}
BUSYBOX=${BUSYBOX:-$(command -v busybox.musl.static || command -v busybox)}
OVMF_CODE=${OVMF_CODE:-/usr/share/edk2/ovmf/OVMF_CODE.fd}
OVMF_VARS=${OVMF_VARS:-/usr/share/edk2/ovmf/OVMF_VARS.fd}
STUB=${UKI_STUB:-/usr/lib/systemd/boot/efi/linuxx64.efi.stub}
ROOT=$(pwd)
mkdir -p "$ROOT/tmp"
W=$(mktemp -d "$ROOT/tmp/ci-cost-media.XXXXXX")
trap 'rm -rf "$W"' EXIT
FAILS=0
say() { echo "== $*"; }
fail() { echo "FAIL: $*"; FAILS=$((FAILS + 1)); }
die() { echo "FAIL: $*"; exit 1; }

if [ ! -r "$STUB" ]; then
    say "the EFI stub, from systemd-boot's package"
    (cd "$W" && dnf -q --setopt=cachedir="$W/dc" --setopt=logdir="$W/dl" --setopt=persistdir="$W/dp" download systemd-boot-unsigned \
        && rpm2cpio systemd-boot-unsigned*.rpm | cpio -idm --quiet) || die "no EFI stub"
    STUB=$W/usr/lib/systemd/boot/efi/linuxx64.efi.stub
fi
for f in "$KERNEL" "$BUSYBOX" "$STUB" "$OVMF_CODE" "$OVMF_VARS"; do [ -r "$f" ] || die "missing $f"; done
for c in objcopy objdump mkfs.fat mmd mcopy sfdisk qemu-system-x86_64 modprobe; do command -v $c >/dev/null || die "no $c"; done

say "build"
cargo build --release --locked --example checksum_cost 2>&1 | tail -2
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release/examples/checksum_cost"
[ -x "$BIN" ] || die "no binary"

say "the initramfs"
I="$W/i"
mkdir -p "$I"/{bin,dev,proc,sys,run,tmp,www,usr/share/udhcpc,lib/modules/$KVER}
cp "$BUSYBOX" "$I/bin/busybox"
"$BUSYBOX" --list > "$W/applets"  # not piped to grep -q: under pipefail that fails at random
for a in sh mount cat echo sleep ls grep sed head tail dd sync ip udhcpc httpd logger syslogd modprobe basename readlink tr cut date hostname; do
    grep -qx "$a" "$W/applets" || die "busybox has no $a"
    ln -sf busybox "$I/bin/$a"
done
cp "$BIN" "$I/bin/checksum_cost"
ldd "$BIN" | grep -o '/[^ ]*' | while read -r lib; do mkdir -p "$I$(dirname "$lib")"; cp -L "$lib" "$I$lib"; done
# The X9's and the Dell's network cards and disk controllers, and QEMU's.
for m in igb e1000e tg3 ixgbe mlx4_en mlx5_core e1000 ahci mpt3sas megaraid_sas nvme sd_mod usb_storage; do
    modprobe -S "$KVER" --show-depends "$m" 2>/dev/null | awk '$1 == "insmod" { print $2 }'
done | sort -u > "$W/mods"
while read -r m; do mkdir -p "$I$(dirname "$m")"; cp "$m" "$I$m"; done < "$W/mods"
find "$I" -name '*.ko.xz' -exec xz -d {} + ; find "$I" -name '*.ko.zst' -exec zstd -q -d --rm {} +
cp "/lib/modules/$KVER/modules.builtin" "/lib/modules/$KVER/modules.order" "$I/lib/modules/$KVER/" 2>/dev/null
[ -d "$I/usr/lib/modules" ] && { cp -rn "$I/usr/lib/modules/." "$I/lib/modules/"; rm -rf "$I/usr/lib/modules"; }
depmod -b "$I" "$KVER" || die depmod
for m in igb e1000e; do
    find "$I/lib/modules" -name "$m.ko" | grep -q . || grep -q "/$m.ko" "/lib/modules/$KVER/modules.builtin" || die "no $m: the machine could not be told"
done
cat > "$I/usr/share/udhcpc/default.script" <<'EOS'
#!/bin/sh
[ "$1" = bound ] || exit 0
ip addr add "$ip/${mask:-24}" dev "$interface"
for r in $router; do ip route add default via "$r"; break; done
echo "$interface $ip" >> /run/leases
EOS
cat > "$I/init" <<EOS
#!/bin/sh
export PATH=/bin
MAC=$MAC; MODEL=$MODEL; MIB=$MIB; ROUNDS=$ROUNDS; SECS=$SECS; LOGHOST=$LOGHOST
COMMIT=$(git rev-parse --short=12 HEAD)
EOS
cat >> "$I/init" <<'EOS'
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
mount -t tmpfs run /run; mount -t tmpfs tmp /tmp
: > /www/index.html
# On every console (the kernel's), at http://<machine>/, and by syslog.
say() {
    echo "<5>COST $*" > /dev/kmsg
    echo "$*" >> /www/index.html
    [ -e /run/leases ] && logger -t checksum-cost "$*"
}
# The end: said again each minute, for a console that was not being read.
stay() { while :; do sleep 60; while IFS= read -r l; do echo "<5>COST $l" > /dev/kmsg; done < /www/index.html; done; }
refuse() { say "REFUSED: $*: nothing was written"; stay; }
for m in ahci sd_mod nvme mpt3sas megaraid_sas usb_storage igb e1000e e1000 tg3 ixgbe mlx4_en mlx5_core; do modprobe $m 2>/dev/null; done
sleep 15
# Its own test, on QEMU: the same bytes, one short round.
[ "$(cat /sys/class/dmi/id/sys_vendor 2>/dev/null)" = QEMU ] && { ROUNDS=1; SECS=1; MIB=512; }
say "checksum cost, stormblock $COMMIT, kernel $(cat /proc/sys/kernel/osrelease)"
macs=$(cat /sys/class/net/*/address | tr '\n' ' ')
for n in /sys/class/net/*; do
    n=${n##*/}; [ "$n" = lo ] && continue
    ip link set "$n" up; udhcpc -i "$n" -s /usr/share/udhcpc/default.script -b -t 8 -T 3 >/dev/null 2>&1 &
done
sleep 20
syslogd -R "$LOGHOST:514" 2>/dev/null; httpd -h /www
say "network: $(cat /run/leases 2>/dev/null | tr '\n' ' ')"
case " $macs " in *" $MAC "*) ;; *) refuse "this is not the machine with $MAC (it has $macs)";; esac
found=
for d in /sys/block/sd* /sys/block/nvme*; do
    [ -e "$d/device" ] || continue
    b=${d##*/}; model=$(cat "$d/device/model" 2>/dev/null | sed 's/ *$//')
    why=
    [ "$(cat "$d/removable")" = 0 ] || why="removable"
    case "$(readlink -f "$d")" in */usb*) why="on USB";; esac
    case "$b" in nvme*) [ "$(cat "$d/device/transport" 2>/dev/null)" = pcie ] || why="not a local NVMe drive";; esac
    case "$model" in "$MODEL"*) ;; *) why=${why:-"not a $MODEL"};; esac
    say "drive $b: $model, $(( $(cat "$d/size") / 1953125 )) GB, rotational $(cat "$d/queue/rotational"), blocks $(cat "$d/queue/logical_block_size")/$(cat "$d/queue/physical_block_size"), write cache $(cat "$d/queue/write_cache")${why:+: left alone, $why}"
    [ -n "$why" ] || found="$found $b"
done
set -- $found
[ $# = 1 ] || refuse "$# drives fit, one is needed"
D=/dev/$1
say "ERASING $D"
rcs=
for mb in 64 1; do
    say "== checksum cache $mb MiB"
    STORMBLOCK_COST_SECS=$SECS STORMBLOCK_SUMS_CACHE_MB=$mb checksum_cost $D $MIB $ROUNDS --destroy > /tmp/out 2>&1
    rc=$?; rcs="$rcs $rc"
    while IFS= read -r l; do say "$l"; done < /tmp/out
done
dd if=/dev/zero of=$D bs=1M count=1 2>/dev/null
dd if=/dev/zero of=$D bs=512 seek=$(( $(cat /sys/block/$1/size) - 2048 )) count=2048 2>/dev/null
sync
say "DONE, exit$rcs"
stay
EOS
chmod +x "$I/init" "$I/usr/share/udhcpc/default.script"
sh -n "$I/init" || die "init does not parse"
(cd "$I" && find . | cpio -o -H newc --quiet | gzip -6) > "$W/initrd.gz"

say "the media"
printf 'NAME="checksum-cost"\nID=checksum-cost\n' > "$W/osrel"
printf 'console=tty0 console=ttyS0,115200n8 console=ttyS1,115200n8 loglevel=6 printk.devkmsg=on panic=60' > "$W/cmdline"
align=$((16#$(objdump -p "$STUB" | awk '$1 == "SectionAlignment" {print $2}')))
next=$(objdump -h "$STUB" | awk 'NF == 7 && $1 ~ /^[0-9]+$/ {e = strtonum("0x" $3) + strtonum("0x" $4); if (e > m) m = e} END {print m}')
args=()
for s in osrel:"$W/osrel" cmdline:"$W/cmdline" linux:"$KERNEL" initrd:"$W/initrd.gz"; do
    f=${s#*:}; at=$(( (next + align - 1) / align * align ))
    args+=(--add-section ".${s%%:*}=$f" --change-section-vma ".${s%%:*}=$(printf 0x%x $at)")
    next=$((at + $(stat -Lc%s "$f")))
done
objcopy "${args[@]}" "$STUB" "$W/BOOTX64.EFI" || die objcopy
mib=$(( $(stat -c%s "$W/BOOTX64.EFI") / 1048576 + 16 )); fat=16; [ $mib -le 240 ] || { fat=32; [ $mib -ge 300 ] || mib=300; }
mkfs.fat -C -S 4096 -s 1 -F $fat -n CSUMCOST "$W/esp" $((mib * 1024)) >/dev/null || die mkfs.fat
mmd -i "$W/esp" ::/EFI ::/EFI/BOOT && mcopy -i "$W/esp" "$W/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI || die mcopy
python3 - "$W/esp" "$OUT" <<'PY' || die "the GPT"
import os, struct, sys, uuid, zlib
esp, out = sys.argv[1:]
bs, n = 4096, os.path.getsize(sys.argv[1])
first = (1 << 20) // bs; last = first + -(-n // bs) - 1; total = last + 6
ent = bytearray(16384)
ent[:128] = uuid.UUID('C12A7328-F81F-11D2-BA4B-00A0C93EC93B').bytes_le + uuid.uuid4().bytes_le \
    + struct.pack('<QQQ', first, last, 0) + 'EFI system partition'.encode('utf-16-le').ljust(72, b'\0')
g = uuid.uuid4().bytes_le
def head(me, alt, table):
    h = struct.pack('<8sIIIIQQQQ16sQIII', b'EFI PART', 0x10000, 92, 0, 0, me, alt, 6, total - 6, g, table, 128, 128, zlib.crc32(ent))
    return h[:16] + struct.pack('<I', zlib.crc32(h)) + h[20:]
with open(out, 'wb') as f:
    f.truncate(total * bs)
    m = bytearray(512); m[446:462] = struct.pack('<BBBBBBBBII', 0, 0, 2, 0, 0xEE, 255, 255, 255, 1, total - 1); m[510:] = b'\x55\xaa'
    for at, b in ((0, m), (bs, head(1, total - 1, 2)), (2 * bs, ent), (first * bs, open(esp, 'rb').read()),
                  ((total - 5) * bs, ent), ((total - 1) * bs, head(total - 1, 1, total - 5))):
        f.seek(at); f.write(b)
PY
ls -lh "$OUT"; sha256sum "$OUT"

# ------------------------------------------------------------- booted, twice
[ -w /dev/kvm ] || die "no /dev/kvm: not booted, not to be used"
boot() { # name mac seconds until
    cp "$OVMF_VARS" "$W/vars.fd"; cp "$OUT" "$W/boot.img"
    timeout "$3" qemu-system-x86_64 -machine q35,accel=kvm -cpu host -m 4096 -smp 4 -display none -no-reboot \
        -drive if=pflash,format=raw,readonly=on,file="$OVMF_CODE" -drive if=pflash,format=raw,file="$W/vars.fd" \
        -drive if=none,id=b,format=raw,file="$W/boot.img" -device nvme,drive=b,serial=boot,logical_block_size=4096,physical_block_size=4096,bootindex=0 \
        -drive if=none,id=d,format=raw,cache=none,file="$W/disk" -device ide-hd,bus=ide.0,drive=d,model="${MODEL}-2UB102" \
        -device qemu-xhci -drive if=none,id=u,format=raw,file="$W/usb" -device usb-storage,drive=u,removable=on \
        -nic user,model=e1000e,mac="$2" -serial file:"$W/$1.log" &
    q=$!
    while kill -0 $q 2>/dev/null; do grep -aqE "$4" "$W/$1.log" 2>/dev/null && { sleep 2; break; }; sleep 2; done
    kill $q 2>/dev/null; wait $q 2>/dev/null
    tr -d '\r' < "$W/$1.log" | grep -a "COST" | sed "s/^/$1: /" | cut -c1-200 | head -60
}
fresh() { rm -f "$W/disk"; truncate -s 40G "$W/disk"; printf 'STICK' > "$W/usb"; truncate -s 64M "$W/usb"; printf 'PRECIOUS' | dd of="$W/disk" bs=1M seek=100 conv=notrunc 2>/dev/null; }
at100() { dd if="$W/disk" bs=1M skip=100 count=1 2>/dev/null | head -c 8 | tr -d '\0'; }

say "as another machine"
fresh
boot other 52:54:00:00:00:01 300 'REFUSED|ERASING'
grep -aq "COST REFUSED: this is not the machine" "$W/other.log" && ! grep -aq ERASING "$W/other.log" || fail "another machine was not refused"
[ "$(at100)" = PRECIOUS ] || fail "another machine's drive was written"

say "as the machine it is for"
boot machine "$MAC" "900" 'COST DONE'
grep -aq "COST DONE, exit 0 0" "$W/machine.log" || fail "the run did not end well"
grep -aq "left alone, on USB" "$W/machine.log" || fail "the stick was not left alone"
[ "$(head -c 5 "$W/usb")" = STICK ] || fail "the stick was written"
[ "$(head -c 1048576 "$W/disk" | tr -d '\0' | wc -c)" = 0 ] || fail "the slab's header is still there"
[ "$FAILS" = 0 ] && { echo "ALL PASS"; exit 0; }
echo "FAILURES: $FAILS"; exit 1
