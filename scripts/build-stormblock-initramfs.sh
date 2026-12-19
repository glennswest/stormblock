#!/bin/bash
# build-stormblock-initramfs.sh — Build a minimal LinuxBoot-style initramfs
#
# Creates a self-contained initramfs containing:
#   /init               — Boot init script (busybox sh)
#   /usr/sbin/stormblock — Static binary
#   /bin/busybox         — Shell + basic tools
#   /lib/modules/        — kernel modules, DECOMPRESSED, dep-ordered (#14)
#   /dev, /proc, /sys, /sysroot — mount points
#
# Usage:
#   ./scripts/build-stormblock-initramfs.sh [stormblock-binary] [kernel-version]
#
# Defaults:
#   stormblock-binary = target/x86_64-unknown-linux-musl/release/stormblock
#   kernel-version    = $(uname -r)
# Modules: **every storage and network driver**, not a list. This image is
# written to real machines and the machine decides what is in it. /init asks
# each device for the driver it names, so the same image boots a hypervisor and
# a server with an HBA it has never seen.
#
# Modules are decompressed at build time — busybox cannot read .ko.xz — and
# `depmod` builds the dependency and alias tables /init resolves against. A
# silently-failed storage driver surfaces later as a misleading "bad slab
# magic" (#14), so a depmod failure fails the build.
#
# Output: /tmp/stormblock-initramfs.img (zstd-compressed cpio)
#
# Requirements: busybox (static), cpio, zstd; xz/gzip for module decompression
#
# Another architecture (#514): the image is for the architecture of the
# stormblock binary it is given, whatever this host is. An aarch64 binary makes
# an aarch64 image on the x86_64 build VM: busybox, kmod and udev come from
# Fedora's signed aarch64 packages (INITRAMFS_SYSROOT names an unpacked set,
# else they are fetched with dnf for the kernel's Fedora release), firmware from
# the modules golden, nothing from this host's userland. Needs readelf, dnf,
# rpm2cpio, cpio and qemu-aarch64 (to ask that busybox what it has).

set -euo pipefail

STORMBLOCK_BIN="${1:-target/x86_64-unknown-linux-musl/release/stormblock}"
KVER="${2:-$(uname -r)}"
OUTPUT="${3:-/tmp/stormblock-initramfs.img}"
# Absolute: the main archive is appended after a `cd` into the staging tree,
# so a relative path would put it there, and the image would be microcode alone.
case "$OUTPUT" in /*) ;; *) OUTPUT="$PWD/$OUTPUT" ;; esac

if [ ! -f "$STORMBLOCK_BIN" ]; then
    echo "ERROR: stormblock binary not found: $STORMBLOCK_BIN"
    echo "Build it first: cargo build --release --target x86_64-unknown-linux-musl"
    exit 1
fi

# --- BEGIN target architecture (covered by tests/initramfs-arch.sh)
# What an image is for is what its stormblock is for (#514): read from the ELF
# header, so nothing has to be told and a binary cannot go in the wrong image.
# Not `uname -m`, which says what is building it.
elf_machine() { # file -> e_machine, empty when the file is not an ELF
    [ "$(head -c 4 "$1" 2>/dev/null | od -An -c | tr -d ' ')" = '177ELF' ] || return 0
    od -An -tu2 -j18 -N2 "$1" | tr -d ' '
}
machine_arch() { # e_machine -> architecture, empty when it is neither
    case "$1" in
        62) echo x86_64 ;;
        183) echo aarch64 ;;
    esac
}
# A kernel's own name says its architecture too; one that says another is a
# modules golden of the wrong kind.
kver_refused() { # kernel-version architecture -> the reason, empty when it fits
    case "$1" in
        *.x86_64|*.aarch64)
            [ "${1##*.}" = "$2" ] || echo "kernel $1 is not for $2"
            ;;
    esac
}
# --- END target architecture

TARGET_MACHINE=$(elf_machine "$STORMBLOCK_BIN")
TARGET_ARCH=$(machine_arch "$TARGET_MACHINE")
HOST_ARCH=$(uname -m)
if [ -z "$TARGET_ARCH" ]; then
    echo "ERROR: $STORMBLOCK_BIN is not an x86_64 or aarch64 ELF (e_machine '${TARGET_MACHINE}')"
    exit 1
fi
_why=$(kver_refused "$KVER" "$TARGET_ARCH")
if [ -n "$_why" ]; then
    echo "ERROR: $_why, and $STORMBLOCK_BIN is a $TARGET_ARCH binary"
    exit 1
fi

# USERLAND is where this image's programs come from: / when it is for this host,
# else an unpacked set of the architecture's packages. Every program below is
# taken from under it; nothing of another architecture can run on the machine
# and the check before the archive says so if one slips in.
USERLAND=""
QEMU_USER=""
if [ "$TARGET_ARCH" != "$HOST_ARCH" ]; then
    QEMU_USER=$(command -v "qemu-$TARGET_ARCH" || command -v "qemu-$TARGET_ARCH-static" || true)
    if [ -z "$QEMU_USER" ]; then
        echo "ERROR: no qemu-$TARGET_ARCH: this host cannot ask a $TARGET_ARCH busybox what it has"
        exit 1
    fi
    for _tool in readelf rpm2cpio cpio; do
        command -v "$_tool" >/dev/null || { echo "ERROR: $_tool is needed for a $TARGET_ARCH image on $HOST_ARCH"; exit 1; }
    done
    USERLAND_WORK=""
    if [ -n "${INITRAMFS_SYSROOT:-}" ]; then
        USERLAND=$INITRAMFS_SYSROOT
    else
        # Fedora's own packages, for the kernel's Fedora release, signatures
        # checked in a keyring of their own, as stormcos's kernel fetch does
        # (stormcos#666). dnf's state stays on this job's drive.
        _fc=$(printf '%s' "$KVER" | sed -n 's/.*\.fc\([0-9][0-9]*\).*/\1/p')
        if [ -z "$_fc" ]; then
            echo "ERROR: kernel $KVER names no Fedora release, and no INITRAMFS_SYSROOT was given"
            exit 1
        fi
        _key=/etc/pki/rpm-gpg/RPM-GPG-KEY-fedora-$_fc-$TARGET_ARCH
        if [ ! -r "$_key" ]; then
            echo "ERROR: no Fedora key at $_key: update fedora-gpg-keys on this host"
            exit 1
        fi
        USERLAND_WORK=$(mktemp -d)
        # Packages make read-only directories (usr/lib64 is 0555).
        trap 'chmod -R u+rwX "$USERLAND_WORK" 2>/dev/null; rm -rf "$USERLAND_WORK"' EXIT
        USERLAND=$USERLAND_WORK/root
        mkdir -p "$USERLAND" "$USERLAND_WORK/rpm" "$USERLAND_WORK/keys" \
                 "$USERLAND_WORK/dnf/cache" "$USERLAND_WORK/dnf/persist" "$USERLAND_WORK/dnf/log"
        echo "Fetching Fedora $_fc's $TARGET_ARCH userland..."
        if ! ( cd "$USERLAND_WORK/rpm" && dnf -q --releasever="$_fc" --forcearch="$TARGET_ARCH" \
                --setopt=cachedir="$USERLAND_WORK/dnf/cache" \
                --setopt=persistdir="$USERLAND_WORK/dnf/persist" \
                --setopt=logdir="$USERLAND_WORK/dnf/log" --setopt=countme=0 \
                download --resolve --alldeps busybox kmod systemd-udev ) > "$USERLAND_WORK/dnf.out" 2>&1; then
            tail -5 "$USERLAND_WORK/dnf.out"
            echo "ERROR: dnf could not fetch the $TARGET_ARCH userland"
            exit 1
        fi
        rpmkeys --dbpath "$USERLAND_WORK/keys" --import "$_key" || {
            echo "ERROR: cannot import $_key"; exit 1; }
        if rpmkeys --dbpath "$USERLAND_WORK/keys" -K "$USERLAND_WORK"/rpm/*.rpm | grep -v 'digests signatures OK' | grep .; then
            echo "ERROR: a $TARGET_ARCH package above is not signed by Fedora $_fc's key"
            exit 1
        fi
        for _rpm in "$USERLAND_WORK"/rpm/*.rpm; do
            # `filesystem` is the tree's top-level symlinks (lib64 -> usr/lib64),
            # which no unpacked set needs and which collide with real directories.
            case "${_rpm##*/}" in filesystem-[0-9]*) continue ;; esac
            ( cd "$USERLAND" && rpm2cpio "$_rpm" | cpio -idm --quiet --no-absolute-filenames ) 2> "$USERLAND_WORK/cpio.err" || {
                tail -3 "$USERLAND_WORK/cpio.err"; echo "ERROR: cannot unpack $_rpm"; exit 1; }
            # The next package writes into what this one made read-only.
            find "$USERLAND" -type d ! -perm -u+w -exec chmod u+w {} +
        done
        # What it came from goes in the image, for whoever asks what is in it.
        for _rpm in "$USERLAND_WORK"/rpm/*.rpm; do
            printf '%s\t%s\n' "$(basename "$_rpm")" "$(sha256sum "$_rpm" | cut -d' ' -f1)"
        done > "$USERLAND_WORK/packages.tsv"
    fi
fi

# Find busybox (static)
BUSYBOX=""
for candidate in "$USERLAND/usr/bin/busybox" "$USERLAND/bin/busybox" "$USERLAND/usr/sbin/busybox"; do
    if [ -x "$candidate" ]; then
        BUSYBOX="$candidate"
        break
    fi
done
if [ -z "$BUSYBOX" ]; then
    echo "ERROR: busybox not found"
    exit 1
fi

echo "Building stormblock-initramfs..."
echo "  stormblock: $STORMBLOCK_BIN ($(du -h "$STORMBLOCK_BIN" | cut -f1))"
echo "  busybox:    $BUSYBOX"
echo "  kernel:     $KVER"
echo "  arch:       $TARGET_ARCH${USERLAND:+ (userland from $USERLAND)}"
echo "  output:     $OUTPUT"

# Create temporary initramfs root
INITRD_DIR=$(mktemp -d)
trap 'if [ -n "${USERLAND_WORK:-}" ]; then chmod -R u+rwX "$USERLAND_WORK" 2>/dev/null; rm -rf "$USERLAND_WORK"; fi; rm -rf "$INITRD_DIR"' EXIT

mkdir -p "$INITRD_DIR"/{bin,sbin,usr/sbin,lib/modules,dev,proc,sys,sysroot,etc,run,tmp,var}
# Where a boot hook goes (#109). Created empty and always present, so an image
# that carries no hook and one that does differ by a file rather than by a
# path: /init tests for executables in here and does nothing when there are
# none.
mkdir -p "$INITRD_DIR/etc/stormblock/boot.d"
# When this image was built, in epoch seconds: the floor /init sets the clock
# to when no time server answers and the clock reads earlier (#251). A
# reproducible build says when with SOURCE_DATE_EPOCH.
BUILD_EPOCH="${SOURCE_DATE_EPOCH:-$(date -u +%s)}"
echo "$BUILD_EPOCH" > "$INITRD_DIR/etc/stormblock/build-date"
[ -n "${USERLAND_WORK:-}" ] && cp "$USERLAND_WORK/packages.tsv" "$INITRD_DIR/etc/stormblock/userland-packages.tsv"
# The release key an attached release ISO is checked with (#442): 64 hex
# digits, an Ed25519 public key, from STORMBLOCK_RELEASE_KEY. Without one the
# image boots from no ISO (rd.stormblock.iso is refused, said).
if [ -n "${STORMBLOCK_RELEASE_KEY:-}" ]; then
    case "$STORMBLOCK_RELEASE_KEY" in
    *[!0-9a-fA-F]*) echo "STORMBLOCK_RELEASE_KEY is not hex" >&2; exit 1 ;;
    esac
    [ "${#STORMBLOCK_RELEASE_KEY}" -eq 64 ] || { echo "STORMBLOCK_RELEASE_KEY is not 64 hex digits (an Ed25519 public key)" >&2; exit 1; }
    echo "$STORMBLOCK_RELEASE_KEY" > "$INITRD_DIR/etc/stormblock/release-key.pub"
    echo "Release key for an attached ISO: ${STORMBLOCK_RELEASE_KEY%"${STORMBLOCK_RELEASE_KEY#????????????????}"}…"
fi

# Busybox (static) + a symlink for **every applet it has**.
#
# Not a list. A list is a guess about what /init will need, maintained by
# whoever remembers to update it, and it fails at the worst moment: the applet
# is missing, the shell says "not found", and the node sits in an initramfs
# with no network and no disks. That happened twice here — `basename`, then
# `uname` — and the second time the *checker* for the list had the same bug as
# the list.
#
# busybox knows exactly what it can do. Asking it costs a few hundred symlinks,
# which is about 50 KB in the archive, and removes the question permanently.
cp "$BUSYBOX" "$INITRD_DIR/bin/busybox"
chmod 755 "$INITRD_DIR/bin/busybox"
APPLETS=0
for cmd in $(${QEMU_USER:+"$QEMU_USER"} "$BUSYBOX" --list); do
    # `busybox` itself is the real binary, not a link to itself.
    [ "$cmd" = "busybox" ] && continue
    ln -sf busybox "$INITRD_DIR/bin/$cmd"
    APPLETS=$((APPLETS + 1))
done
echo "  applets:    $APPLETS (everything this busybox provides)"

# The real modprobe, with its libraries.
#
# busybox has one, and it is not the one a distro uses. Everything else in
# here is busybox on purpose, but module loading is where the initramfs earns
# its keep: it has to resolve an alias like
# `virtio:d00000001v00001AF4` through modules.alias, follow modules.dep, and
# decompress whatever the module is compressed with. kmod is what every distro
# trusts to do that, and this image is written to machines whose hardware we
# have never seen.
#
# It is dynamically linked, so its libraries and the loader come too — about
# 5 MB, against 27 MB of drivers those libraries exist to load.
#
# carry_libs takes a program's libraries and loader into the image. ldd runs
# the program's own loader, which only works for this host's programs; for
# another architecture's the ELF's own NEEDED and interpreter are read and
# followed under USERLAND, and a library that is not there stops the build.
carry_libs_cross() { # elf
    local _interp _n _lib _d
    _interp=$(readelf -l "$1" 2>/dev/null | sed -n 's/.*interpreter: \(.*\)\]/\1/p')
    if [ -n "$_interp" ] && [ ! -e "$INITRD_DIR$_interp" ]; then
        _lib=""
        for _d in "$USERLAND$_interp" "$USERLAND/usr$_interp" "$USERLAND/usr/lib64/${_interp##*/}"; do
            [ -e "$_d" ] && { _lib=$_d; break; }
        done
        [ -n "$_lib" ] || { echo "ERROR: $1's loader $_interp is not in $USERLAND"; exit 1; }
        mkdir -p "$INITRD_DIR$(dirname "$_interp")"
        cp -L "$_lib" "$INITRD_DIR$_interp"
    fi
    for _n in $(readelf -d "$1" 2>/dev/null | sed -n 's/.*(NEEDED).*\[\(.*\)\].*/\1/p'); do
        [ -e "$INITRD_DIR/lib64/$_n" ] && continue
        # libc names the loader by soname; it is the interpreter, carried above.
        case "$_n" in ld-linux*) continue ;; esac
        _lib=""
        for _d in "$USERLAND/usr/lib64" "$USERLAND/lib64" "$USERLAND/usr/lib64/systemd"; do
            [ -e "$_d/$_n" ] && { _lib=$_d/$_n; break; }
        done
        [ -n "$_lib" ] || { echo "ERROR: $1 needs $_n, which is not in $USERLAND"; exit 1; }
        cp -L "$_lib" "$INITRD_DIR/lib64/$_n"
        carry_libs_cross "$INITRD_DIR/lib64/$_n"
    done
}
carry_libs() { # elf
    if [ -n "$USERLAND" ]; then
        carry_libs_cross "$1"
        return
    fi
    for lib in $(ldd "$1" 2>/dev/null | grep -oE '/[^ ]+\.so[^ ]*'); do
        cp -L "$lib" "$INITRD_DIR/lib64/" 2>/dev/null || true
    done
}
if [ -n "$USERLAND" ]; then
    KMOD=""
    for _c in "$USERLAND/usr/bin/modprobe" "$USERLAND/usr/sbin/modprobe" "$USERLAND/sbin/modprobe"; do
        [ -e "$_c" ] && { KMOD=$_c; break; }
    done
else
    KMOD="$(command -v modprobe || echo /usr/sbin/modprobe)"
fi
if [ -x "$KMOD" ]; then
    mkdir -p "$INITRD_DIR/usr/sbin" "$INITRD_DIR/lib64"
    cp -L "$KMOD" "$INITRD_DIR/usr/sbin/modprobe"
    # depmod is the same binary; carry it under its own name so a rebuild of
    # the tables is possible from inside a running node.
    cp -L "$KMOD" "$INITRD_DIR/usr/sbin/depmod"
    carry_libs "$INITRD_DIR/usr/sbin/modprobe"
    if [ -z "$USERLAND" ]; then
        cp -L /lib64/ld-linux-x86-64.so.2 "$INITRD_DIR/lib64/" 2>/dev/null || true
    fi
    echo "  modprobe:   kmod $(${QEMU_USER:+"$QEMU_USER" -L "$INITRD_DIR"} "$KMOD" --version 2>/dev/null | head -1 | awk '{print $NF}')"
else
    # Not a warning. The module tree ships compressed, and busybox's insmod
    # cannot read a compressed module — it would fail on every driver, one at
    # a time, silently, and surface as hardware that does not exist.
    echo "ERROR: no kmod modprobe on this build host."
    echo "       The module tree is bundled compressed, as the kernel package"
    echo "       ships it, and only kmod can load that. Install kmod."
    exit 1
fi

# udev, and the rules it runs on.
#
# **This is not a rescue shell, it is a node.** Device discovery on hardware
# nobody has seen is exactly the problem udev exists to solve, and every
# distro that boots on arbitrary machines ships it in the initramfs. Walking
# /sys and calling modprobe by hand gets the easy half and then quietly misses
# a NIC — which is what happened here, twice, before this.
#
# udevd handles the ordering, the retries, the buses that only appear once
# their parent's driver has bound, and the device nodes. What was a hand-rolled
# sweep with a settle loop becomes `udevadm trigger` and `udevadm settle`, run
# by the code every other distro runs.
# `ls` returns non-zero for the paths that do not exist, and with `pipefail`
# that fails the assignment and `set -e` ends the build — silently, because
# the failing command printed nothing. Hence the `|| true`.
UDEVD=""
for cand in "$USERLAND/usr/lib/systemd/systemd-udevd" "$USERLAND/lib/systemd/systemd-udevd" "$USERLAND/sbin/udevd"; do
    [ -x "$cand" ] && { UDEVD="$cand"; break; }
done
if [ -n "$USERLAND" ]; then
    UDEVADM="$USERLAND/usr/bin/udevadm"
else
    UDEVADM="$(command -v udevadm || true)"
fi
if [ -x "$UDEVD" ] && [ -x "$UDEVADM" ]; then
    mkdir -p "$INITRD_DIR/usr/lib/systemd" "$INITRD_DIR/usr/bin" \
             "$INITRD_DIR/usr/lib/udev/rules.d" "$INITRD_DIR/run/udev"
    cp -L "$UDEVADM" "$INITRD_DIR/usr/bin/udevadm"
    cp -L "$UDEVD"   "$INITRD_DIR/usr/lib/systemd/systemd-udevd"
    carry_libs "$INITRD_DIR/usr/bin/udevadm"
    carry_libs "$INITRD_DIR/usr/lib/systemd/systemd-udevd"
    # The rules, and the helpers they invoke. Rules that call a helper which is
    # not there fail silently, which is the worst way for this to go wrong.
    cp -a "$USERLAND/usr/lib/udev/rules.d/." "$INITRD_DIR/usr/lib/udev/rules.d/" 2>/dev/null || true
    for h in "$USERLAND"/usr/lib/udev/*_id "$USERLAND"/usr/lib/udev/*-id "$USERLAND/usr/lib/udev/mtd_probe"; do
        [ -x "$h" ] || continue
        cp -L "$h" "$INITRD_DIR/usr/lib/udev/" 2>/dev/null || true
        carry_libs "$INITRD_DIR/usr/lib/udev/$(basename "$h")"
    done
    echo "  udev:       $(${QEMU_USER:+"$QEMU_USER" -L "$INITRD_DIR"} "$UDEVADM" --version 2>/dev/null | head -1), $(ls "$INITRD_DIR/usr/lib/udev/rules.d" | wc -l) rules"
elif [ -n "$USERLAND" ]; then
    echo "ERROR: no udevd in $USERLAND"
    exit 1
else
    echo "  WARNING: no udevd found; /init will fall back to walking modalias"
fi

# Firmware — only what is needed to reach the root.
#
# An HBA that loads firmware at probe cannot find the disk without it, and the
# disk is where every other piece of firmware lives. That is the whole of what
# has to be here: 7.7 MB of Fibre Channel and converged-adapter blobs.
#
# Everything else went to the kernel pallet's `modules` golden — 40 MB of NIC,
# Bluetooth, SoC and vendor firmware that the root filesystem mounts moments
# later. A NIC whose firmware moved cannot come up before the root does, so
# `/init` brings the network up again after the golden is bound, for the
# machines where that matters. A disk that cannot be reached has no such second
# chance, which is why these stay.
#
# For another architecture this host's firmware is not the release's: it comes
# from the modules golden, where the rest of it is (#514).
if [ -n "$USERLAND" ]; then
    FWDIR="$(ls -d "${MODROOT:-}/lib/firmware" "${MODROOT:-}/usr/lib/firmware" 2>/dev/null | head -1 || true)"
else
    FWDIR="$(ls -d /usr/lib/firmware /lib/firmware 2>/dev/null | head -1 || true)"
fi
# Named by adapter family. Storage adapters are a small and slow-moving set —
# unlike NIC model numbers, which is why the split is drawn here.
FW_STORAGE="ql2*_fw.bin* qla*.bin* lpfc* aic94xx* mpt* qed* bnx2 bnx2x cxgb4
            phanfw.bin* vxge qlogic emulex advansys"
if [ -n "$FWDIR" ] && [ -d "$FWDIR" ]; then
    mkdir -p "$INITRD_DIR/lib/firmware"
    for pat in $FW_STORAGE; do
        for e in "$FWDIR"/$pat; do
            [ -e "$e" ] && cp -a "$e" "$INITRD_DIR/lib/firmware/" 2>/dev/null || true
        done
    done
    # --- BEGIN boot NIC firmware (covered by ci-initramfs-aarch64-verify.sh)
    # The Orion O6N's only way to its slab is its RTL8125/8126 (#514): r8169
    # asks for rtl_nic/ at probe, before the modules golden can be mounted,
    # because the modules golden is on the far side of that NIC. All of rtl_nic
    # (kilobytes each), since the chip is not confirmed on the board and r8169
    # picks by chip. On aarch64 only: x86_64's image is as it was.
    if [ "$TARGET_ARCH" = aarch64 ]; then
        if [ ! -d "$FWDIR/rtl_nic" ]; then
            echo "ERROR: no rtl_nic firmware in $FWDIR: r8169 would come up without its patch"
            exit 1
        fi
        cp -aL "$FWDIR/rtl_nic" "$INITRD_DIR/lib/firmware/"
        for _fw in rtl8125 rtl8126; do
            ls "$INITRD_DIR/lib/firmware/rtl_nic/$_fw"* >/dev/null 2>&1 || {
                echo "ERROR: no rtl_nic/$_fw* firmware in $FWDIR"; exit 1; }
        done
    fi
    # --- END boot NIC firmware
    echo "  firmware:   $(du -sh "$INITRD_DIR/lib/firmware" | cut -f1) — storage adapters only (of $(du -sh "$FWDIR" | cut -f1); the rest is in the modules golden)"
elif [ "$TARGET_ARCH" = aarch64 ]; then
    echo "ERROR: no firmware under MODROOT (${MODROOT:-unset}): the O6N's r8169 needs rtl_nic"
    exit 1
else
    echo "  WARNING: no linux-firmware on this build host — an HBA that loads"
    echo "           firmware at probe will look like a missing driver"
fi

# StormBlock binary
cp "$STORMBLOCK_BIN" "$INITRD_DIR/usr/sbin/stormblock"
chmod 755 "$INITRD_DIR/usr/sbin/stormblock"

# --- BEGIN initramfs tools (covered by tests/initramfs-tools.sh)
# The storage layout's tools (#573): `stormraid` assembles and creates the
# node's data set, `stormdrive` formats the drives. They come from their own
# repos, so the image is given them, as
# STORMBLOCK_INITRAMFS_TOOLS="stormraid=/path stormdrive=/path"
# (stormcentral#1335), and each lands at /usr/sbin/<name>. Without them the
# image builds as before and /init says a `storage:` layout cannot run.
# A tool must be a static ELF for this image's machine: there is no loader in
# the initramfs, and a binary for another machine fails at boot as "not found".
INITRAMFS_TOOL_NAMES="stormraid stormdrive"
tool_refused() { # name path machine -> the reason, empty when it may go in
    case " $INITRAMFS_TOOL_NAMES " in
        *" $1 "*) ;;
        *) echo "$1 is not a tool this image carries ($INITRAMFS_TOOL_NAMES)"; return 0 ;;
    esac
    [ -f "$2" ] || { echo "$1: $2 not found"; return 0; }
    _tm=$(elf_machine "$2")
    [ -n "$_tm" ] || { echo "$1: $2 is not an ELF binary"; return 0; }
    [ "$_tm" = "$3" ] || { echo "$1: $2 is for machine $_tm, this image is for $3"; return 0; }
    if LC_ALL=C grep -aq -e '/ld-linux' -e '/ld-musl' "$2"; then
        echo "$1: $2 is dynamically linked; there is no loader in this initramfs"
    fi
}
# --- END initramfs tools

for _tool in ${STORMBLOCK_INITRAMFS_TOOLS:-}; do
    _tname=${_tool%%=*}
    _tpath=${_tool#*=}
    [ "$_tname" != "$_tool" ] || { echo "ERROR: STORMBLOCK_INITRAMFS_TOOLS: '$_tool' is not name=path"; exit 1; }
    _why=$(tool_refused "$_tname" "$_tpath" "$TARGET_MACHINE")
    if [ -n "$_why" ]; then
        echo "ERROR: STORMBLOCK_INITRAMFS_TOOLS: $_why"
        exit 1
    fi
    install -m 755 "$_tpath" "$INITRD_DIR/usr/sbin/$_tname"
    echo "  tool:       $_tname ($(du -h "$_tpath" | cut -f1))"
done

# Kernel modules — what is needed to reach the root, and nothing else.
#
# The initramfs is loaded into RAM in full on every boot, so everything in it
# is paid for every time by every node. What it actually needs is narrow: the
# drivers that reach the disk this node boots from, and the drivers for the NIC
# it may DHCP on. Everything else — the whole 73 MB tree — is in the kernel
# pallet's `modules` golden and is bound over /lib/modules the moment the root
# is up, which is before any of it is wanted.
#
# Chosen by *purpose*, not by model. Whole subtrees, so there is no list of
# drivers to keep current and no chance of missing the one card this machine
# has: every storage driver and every network driver, not a selection of them.
#
# The dependency closure below is what makes that safe. A driver's dependencies
# are not confined to its own subtree — `net_failover` links against
# `kernel/net/core/failover.ko`, which is under no driver directory at all —
# and a missing one is silent: modprobe loads what it can, the kernel refuses
# it on unresolved symbols, and the driver that needed it never appears. So
# rather than guess which extra directories to add, ask depmod and copy what it
# names, until it names nothing that is not here.
# Where this kernel's modules live.
#
# `MODROOT` so an image can be built for a kernel the build host is not running.
# Without it the image inherits whatever the box happens to have booted, which
# makes the kernel in a release an accident of scheduling rather than a choice —
# and means two builds of the same commit can ship different kernels.
MODROOT="${MODROOT:-}"
MODDIR="$MODROOT/lib/modules/$KVER"
DEST="$INITRD_DIR/lib/modules/$KVER"
mkdir -p "$DEST"

if [ ! -d "$MODDIR/kernel" ]; then
    echo "ERROR: no modules for kernel $KVER at $MODDIR"
    exit 1
fi

# Reaching the root, and being reachable.
for tree in \
    kernel/drivers/scsi kernel/drivers/nvme kernel/drivers/ata \
    kernel/drivers/block kernel/drivers/virtio kernel/drivers/md \
    kernel/drivers/usb/storage kernel/drivers/message \
    kernel/drivers/pci/controller kernel/drivers/nvdimm \
    kernel/drivers/net \
    kernel/fs kernel/lib kernel/crypto
do
    [ -d "$MODDIR/$tree" ] || continue
    mkdir -p "$DEST/$(dirname "$tree")"
    cp -a "$MODDIR/$tree" "$DEST/$(dirname "$tree")/"
done

# On a SoC, what is between the kernel and those drivers is itself modules
# (#514). The CIX P1's PCIe host is built in, but its mailbox (`cix-mailbox`,
# SCMI's transport), its USB (Cadence, xHCI on a platform device) and their PHYs
# are not; the walk over each device's modalias, ACPI's included, can only load
# what is here. x86_64's PCI firmware needs none of it.
if [ "$TARGET_ARCH" = aarch64 ]; then
    for tree in kernel/drivers/mailbox kernel/drivers/phy kernel/drivers/firmware/arm_scmi \
        kernel/drivers/usb/host kernel/drivers/usb/cdns3
    do
        [ -d "$MODDIR/$tree" ] || continue
        mkdir -p "$DEST/$(dirname "$tree")"
        cp -a "$MODDIR/$tree" "$DEST/$(dirname "$tree")/"
    done
fi

# What a whole subtree brings that this initramfs cannot use.
#
# `kernel/drivers/net` is taken whole on purpose — a node has to DHCP on
# whatever card it has, and a list of model numbers is a list that goes stale.
# But "whole" is a promise about *the tree it is given*, and that tree grew: an
# earlier build had only `kernel-modules-core`, and adding `kernel-modules`
# put every wireless driver in Fedora under `drivers/net` as well. They came
# in, and their stacks came with them through the dependency closure below —
# 802.11, Bluetooth for the combo chips, SDIO for the ones on an MMC bus. The
# archive went from 65.7 MB to 97.5 MB, and every byte of it is read into RAM
# on every boot of every node.
#
# None of it can be a boot path. This initramfs has two jobs: reach the root
# disk, and get a lease on the wire. A node does not netboot over Wi-Fi, or
# over cellular, or over CAN. Whole *classes*, not model numbers, so nothing
# here goes stale and the promise above still holds for every card that could
# actually carry a boot.
#
# Pruned before the closure runs, deliberately: anything genuinely depended on
# by a driver that stays is copied back by the closure, so this can remove too
# much but cannot remove something needed.
PRUNE_CLASSES="wireless wwan can ieee802154 wan hamradio"
pruned_bytes=0
pruned_dirs=""
for class in $PRUNE_CLASSES; do
    d="$DEST/kernel/drivers/net/$class"
    [ -d "$d" ] || continue
    pruned_bytes=$((pruned_bytes + $(du -sk "$d" | cut -f1)))
    pruned_dirs="$pruned_dirs $class"
    rm -rf "$d"
done
if [ -n "$pruned_dirs" ]; then
    echo "  modules:    dropped$pruned_dirs — $((pruned_bytes / 1024)) MB that cannot carry a boot"
fi

for f in modules.builtin modules.builtin.modinfo modules.order; do
    [ -f "$MODDIR/$f" ] && cp "$MODDIR/$f" "$DEST/$f"
done

# Close the dependency set over the **source** tree's map, not this one's.
#
# This is subtle and it has already cost a boot twice. `depmod` records
# dependencies only between modules it can *see*: run it against a subset that
# is missing `failover.ko` and it does not report that `net_failover` needs it
# — it cannot name a file that is not there — so the generated modules.dep is
# self-consistent, complete-looking, and wrong. A closure computed from it adds
# nothing, and the node boots with no network because virtio_net's dependency
# never loaded.
#
# The full tree's modules.dep knows the real graph. Seed it with what was
# selected above and take the transitive closure there, then copy the result.
FULL_DEP="$MODDIR/modules.dep"
if [ ! -f "$FULL_DEP" ]; then
    echo "ERROR: $FULL_DEP is missing — cannot close the dependency set"
    exit 1
fi

SEED=$(mktemp)
( cd "$DEST" && find kernel -name '*.ko*' 2>/dev/null ) | sed "s|^|kernel/|;s|^kernel/kernel/|kernel/|" > "$SEED"

WANT=$(mktemp)
awk -F: '
    NR == FNR { gsub(/^[ \t]+/, "", $2); deps[$1] = $2; next }
    { want[$0] = 1 }
    END {
        changed = 1
        while (changed) {
            changed = 0
            for (m in want) {
                n = split(deps[m], d, " ")
                for (i = 1; i <= n; i++) {
                    if (!(d[i] in want)) { want[d[i]] = 1; changed = 1 }
                }
            }
        }
        for (m in want) print m
    }
' "$FULL_DEP" "$SEED" > "$WANT"

pulled=0
while IFS= read -r dep; do
    [ -n "$dep" ] || continue
    [ -f "$DEST/$dep" ] && continue
    if [ -f "$MODDIR/$dep" ]; then
        mkdir -p "$DEST/$(dirname "$dep")"
        cp -a "$MODDIR/$dep" "$DEST/$dep"
        pulled=$((pulled + 1))
    else
        echo "ERROR: $dep is required but is not in $MODDIR either"
        exit 1
    fi
done < "$WANT"
rm -f "$SEED" "$WANT"
[ "$pulled" -gt 0 ] && echo "  modules:    $pulled dependency module(s) pulled in from outside the chosen trees"

if ! depmod -b "$INITRD_DIR" "$KVER" 2>/dev/null; then
    echo "ERROR: depmod failed; /init could not resolve drivers by modalias"
    exit 1
fi

# And prove it: every module the *source* tree says is needed must be here.
# A tree that is complete against its own depmod can still be missing what it
# needs, which is the whole reason this check reads the full map.
missing=0
while IFS= read -r m; do
    [ -n "$m" ] || continue
    [ -f "$DEST/$m" ] || { echo "  MISSING dependency: $m"; missing=$((missing + 1)); }
done <<EOF
$(awk -F: -v d="$DEST" '
    { gsub(/^[ \t]+/, "", $2)
      if (system("test -f " d "/" $1) == 0) { n = split($2, x, " "); for (i=1;i<=n;i++) print x[i] } }
' "$FULL_DEP" | sort -u)
EOF
if [ "$missing" -gt 0 ]; then
    echo "ERROR: $missing module(s) required by what this image carries are absent."
    exit 1
fi

# The modules are this image's architecture (#514): a modules golden of another
# fails here, not as a boot with no drivers.
_mod_checked=0
while IFS= read -r _ko; do
    [ -n "$_ko" ] || continue
    case "$_ko" in
        *.xz)  _m=$(xz -dc "$_ko" 2>/dev/null | head -c 20 | od -An -tu2 -j18 -N2 | tr -d ' ' || true) ;;
        *.zst) _m=$(zstd -dc "$_ko" 2>/dev/null | head -c 20 | od -An -tu2 -j18 -N2 | tr -d ' ' || true) ;;
        *.gz)  _m=$(gzip -dc "$_ko" 2>/dev/null | head -c 20 | od -An -tu2 -j18 -N2 | tr -d ' ' || true) ;;
        *)     _m=$(od -An -tu2 -j18 -N2 "$_ko" | tr -d ' ') ;;
    esac
    if [ "$_m" != "$TARGET_MACHINE" ]; then
        echo "ERROR: $_ko is not a $TARGET_ARCH module (e_machine '$_m', want $TARGET_MACHINE)"
        exit 1
    fi
    _mod_checked=$((_mod_checked + 1))
done <<EOF
$(find "$DEST" -name '*.ko*' -type f)
EOF
echo "  modules:    $_mod_checked checked, all $TARGET_ARCH"

# --- BEGIN boot path (covered by tests/initramfs-arch.sh)
# What every node boots through, by name: a tree can lose a driver and still
# look whole, and its dependency set close (#514; #630: checked on x86_64 too,
# so a kernel move that drops or renames one fails the image, not the boot).
# In the image, or built into this kernel. nvme is the drives, nvme-tcp the
# claim, ublk_drv the root; the Orion O6N (aarch64) adds r8169, its NIC.
boot_path_missing() { # module-dir [arch] -> the modules of the boot path that are absent
    _bp_list="nvme/host/nvme nvme/host/nvme-tcp block/ublk_drv"
    [ "${2:-aarch64}" = aarch64 ] && _bp_list="net/ethernet/realtek/r8169 $_bp_list"
    for _bp in $_bp_list; do
        ls "$1/kernel/drivers/$_bp".ko* >/dev/null 2>&1 && continue
        grep -q "kernel/drivers/$_bp.ko" "$1/modules.builtin" 2>/dev/null && continue
        echo "$_bp"
    done
}
# --- END boot path
_absent=$(boot_path_missing "$DEST" "$TARGET_ARCH")
if [ -n "$_absent" ]; then
    echo "ERROR: the boot path ($TARGET_ARCH) needs these, absent from $MODDIR and not built into $KVER:" $_absent
    exit 1
fi
echo "  boot path:  $(boot_path_missing /nonexistent "$TARGET_ARCH" | tr '\n' ' ')in the image or built in"

printf '  modules:    %d files, %s (of %s; the rest is in the modules golden)\n' \
    "$(find "$DEST" -name '*.ko*' | wc -l)" \
    "$(du -sh "$DEST" | cut -f1)" \
    "$(du -sh "$MODDIR/kernel" | cut -f1)"

# What depmod needs to know which names are already in the kernel, so /init
# does not spend the boot asking for modules that cannot be loaded because
# they are already there.
for f in modules.builtin modules.builtin.modinfo modules.order; do
    [ -f "$MODDIR/$f" ] && cp "$MODDIR/$f" "$DEST/$f"
done


# The DHCP client's script.
#
# udhcpc configures nothing itself — it obtains a lease and execs a script with
# the values in the environment. Without one, a node takes an address from the
# server (which then shows in the server's lease table, looking exactly like
# success) and never puts it on the interface.
mkdir -p "$INITRD_DIR/usr/share/udhcpc"
cat > "$INITRD_DIR/usr/share/udhcpc/default.script" << 'DHCPSCRIPT'
#!/bin/sh
# Apply what the DHCP server offered. Called by udhcpc with $1 as the reason
# and the lease in the environment.

# --- BEGIN dhcp mtu
# The link MTU (#425): DHCP option 26 (udhcpc is started with `-O mtu`, or it
# never asks for it), or the node's declared `[network] mtu`, which wins
# (/run/declared-mtu, written by the boot nic block). Set from the bottom up,
# a bond's slaves, then the bridge's ports, then the interface itself
# (stormbr0): a bridge takes no MTU above its ports', and the NVMe/TCP root
# connects over it right after this, so this is when the path MTU is decided.
# The g16 network is 9000 end to end; at 1500 the root ran on small frames.
dhcp_mtu() { # interface lease-mtu
    _sys=${STORM_SYSFS:-/sys}
    _if=$1
    _m=$(cat /run/declared-mtu 2>/dev/null)
    _from="declared [network] mtu"
    if [ -z "$_m" ]; then
        _m=$2
        _from="from DHCP"
    fi
    case "$_m" in ''|*[!0-9]*) return 0 ;; esac
    if [ "$_m" -lt 576 ] || [ "$_m" -gt 65535 ]; then
        echo "  mtu $_m ($_from) is not a usable MTU: left as it is"
        return 0
    fi
    # A lease's MTU never lowers a port or slave already at or above it
    # (#545): that resets an mlx4 link, and a port above its bridge sends
    # nothing larger than the bridge does. A declared one is the port's own
    # statement and is set as it is.
    _set() {
        _cur=$(cat "$_sys/class/net/$1/mtu" 2>/dev/null)
        case "$_cur" in ''|*[!0-9]*) ;; *)
            [ "$_cur" = "$_m" ] && return 0
            [ "$_from" = "from DHCP" ] && [ "$_cur" -gt "$_m" ] && return 0 ;;
        esac
        ip link set "$1" mtu "$_m" 2>/dev/null || echo "  WARNING: $1 does not take mtu $_m"
    }
    for _p in $(ls "$_sys/class/net/$_if/brif" 2>/dev/null); do
        for _s in $(cat "$_sys/class/net/$_p/bonding/slaves" 2>/dev/null); do _set "$_s"; done
        _set "$_p"
    done
    for _s in $(cat "$_sys/class/net/$_if/bonding/slaves" 2>/dev/null); do _set "$_s"; done
    if ip link set "$_if" mtu "$_m" 2>/dev/null; then
        echo "  mtu $_m on $_if ($_from)"
        echo "$_m" > /run/stormblock-mtu 2>/dev/null
    else
        echo "  WARNING: $_if does not take mtu $_m ($_from): left as it is"
    fi
}
# --- END dhcp mtu

case "$1" in
    bound|renew)
        dhcp_mtu "$interface" "$mtu"
        ip addr flush dev "$interface" 2>/dev/null
        ip addr add "$ip/${mask:-24}" dev "$interface"
        ip link set "$interface" up
        # Only the first router: a node with two default routes has one it did
        # not choose, and the failure is intermittent.
        for r in $router; do
            ip route add default via "$r" dev "$interface" 2>/dev/null && break
        done
        : > /etc/resolv.conf
        # Either option: 15 is a single domain name, 119 is a search list, and
        # a server may send one, the other, or both. This network sends 119
        # only, so reading `$domain` alone found nothing — and the node then
        # asked for `boothost` unqualified, which resolves nowhere.
        dhcp_domain="$domain"
        [ -z "$dhcp_domain" ] && dhcp_domain="${search%% *}"
        if [ -n "$dhcp_domain" ]; then
            echo "search $dhcp_domain" >> /etc/resolv.conf
            # Written down as well as configured. What the resolver was told
            # and what this domain *is* are two questions, and the second one
            # should not be answered by parsing the answer to the first.
            echo "$dhcp_domain" > /run/dhcp-domain
        fi
        for d in $dns; do
            echo "nameserver $d" >> /etc/resolv.conf
        done
        # What the lease actually offered, written down so the next thing that
        # needs it does not have to infer it from a file it may not have got.
        [ -n "$dns" ] && echo "$dns" > /run/dhcp-dns
        # The lease usually carries NTP servers (DHCP option 42). Written down
        # rather than used here, because the clock is set once, after the
        # network is up, and not on every renewal.
        [ -n "$ntpsrv" ] && echo "$ntpsrv" > /run/ntp-servers
        # DHCP option 12, if the server has an opinion about what this machine
        # is called. It usually knows better than the machine does.
        [ -n "$hostname" ] && echo "$hostname" > /run/dhcp-hostname
        # Where this network keeps its images: DHCP option 17, root-path.
        #
        # A diskless node has to reach an appliance, and the address of one is
        # the single most network-specific fact there is - so it cannot be in
        # the image, and it is not this node's to guess. The network already
        # answers questions like this: the same lease says which resolver and
        # which clock to use. Only a URL is taken, because option 17 is
        # classically an NFS export and a path is not an appliance.
        case "$rootpath" in
            http://*|https://*|nvme-tcp://*) echo "$rootpath" > /run/stormblock-boothost ;;
        esac
        # Who answered, and who they named as the boot server. Written down
        # rather than acted on: on a network that says nothing else, one of
        # these two usually is the appliance, and on a network that does say
        # something they are simply not needed. Which is which is settled by
        # asking them, not by assuming.
        [ -n "$serverid" ] && echo "$serverid" > /run/dhcp-serverid
        [ -n "$siaddr" ] && echo "$siaddr" > /run/dhcp-siaddr
        ;;
    deconfig)
        ip addr flush dev "$interface" 2>/dev/null
        ip link set "$interface" up
        ;;
esac
exit 0
DHCPSCRIPT
chmod 755 "$INITRD_DIR/usr/share/udhcpc/default.script"

# A path NIC's lease (#450): a port other than the uplink, with carrier,
# leased only so the engine's NVMe/TCP connections to the appliance can leave
# by it too. An address and its subnet route, nothing else: no default route,
# no resolv.conf, no name; the subnet route below the uplink's (metric 1024),
# so nothing that is not bound to this port leaves by it. The lease is handed
# to stormpump in /run/stormblock/path-nics/<port>.json, since nothing in the
# initramfs survives switch_root to renew it.
cat > "$INITRD_DIR/usr/share/udhcpc/path.script" << 'PATHSCRIPT'
#!/bin/sh
RUN="${STORM_RUN:-/run/stormblock}"
case "$1" in
    bound|renew)
        ip addr flush dev "$interface" 2>/dev/null
        ip addr add "$ip/${mask:-24}" dev "$interface" || exit 1
        _net=$(ip route show dev "$interface" 2>/dev/null | awk '$1 ~ /\// && / src / {print $1; exit}')
        if [ -n "$_net" ]; then
            ip route del "$_net" dev "$interface" 2>/dev/null
            ip route add "$_net" dev "$interface" src "$ip" metric 1024 2>/dev/null
        fi
        # The lease's MTU, or the port's own when early ports raised it and
        # the lease names none (#545): the address is on the port itself.
        _own="${STORM_PORT_MTU_RUN:-/run/stormblock-port-mtu}/$interface"
        if [ -n "${mtu:-}" ]; then
            ip link set "$interface" mtu "$mtu" 2>/dev/null
            rm -f "$_own"
        elif [ -s "$_own" ]; then
            ip link set "$interface" mtu "$(cat "$_own")" 2>/dev/null
            rm -f "$_own"
        fi
        mkdir -p "$RUN/path-nics"
        printf '{"interface": "%s", "address": "%s", "prefix": %s, "server": "%s", "lease_secs": %s, "leased_at": %s}\n' \
            "$interface" "$ip" "${mask:-24}" "${serverid:-}" "${lease:-0}" "$(date +%s)" > "$RUN/path-nics/$interface.json"
        ;;
    deconfig)
        ip addr flush dev "$interface" 2>/dev/null
        rm -f "$RUN/path-nics/$interface.json"
        ;;
esac
exit 0
PATHSCRIPT
chmod 755 "$INITRD_DIR/usr/share/udhcpc/path.script"

# Minimal /etc
cat > "$INITRD_DIR/etc/mdev.conf" << 'MDEV'
ublk[bc].* 0:0 0660
MDEV

# Boot hooks — who decides where this node boots from (#109).
#
# `BOOT_HOOKS="/path/to/zeroboot /path/to/50-something"` installs them into
# /etc/stormblock/boot.d, where /init runs them in name order before it probes
# the device the command line names. The installer that owns a hook may also
# drop it in itself; this is here so that a build that knows about one does not
# have to unpack and repack the image to add it.
#
# **A dynamically linked hook is refused.** There is no loader in this
# initramfs, so a glibc build fails at boot as "not found" — on a file that is
# plainly there, with the executable bit set, which is as misleading as an
# error gets. Static musl, or a shell script.
for hook_src in ${BOOT_HOOKS:-}; do
    if [ ! -f "$hook_src" ]; then
        echo "ERROR: boot hook not found: $hook_src"
        exit 1
    fi
    if head -c 4 "$hook_src" | LC_ALL=C grep -aq ELF; then
        if LC_ALL=C grep -aq -e '/ld-linux' -e '/ld-musl' "$hook_src"; then
            echo "ERROR: boot hook $hook_src is dynamically linked."
            echo "  There is no loader in this initramfs: it would fail at boot as"
            echo "  'not found' on a file that is plainly there. Build it static."
            exit 1
        fi
    elif head -c 2 "$hook_src" | grep -q '#!'; then
        hook_interp=$(head -c 128 "$hook_src" | sed -n '1s|^#! *\([^ ]*\).*|\1|p')
        case "$hook_interp" in
            /bin/sh|/bin/ash|/bin/busybox) ;;
            *) echo "  WARNING: boot hook $(basename "$hook_src") wants $hook_interp, which this image may not have" ;;
        esac
    fi
    install -m 755 "$hook_src" "$INITRD_DIR/etc/stormblock/boot.d/$(basename "$hook_src")"
    echo "  boot hook:  $(basename "$hook_src") ($(du -h "$hook_src" | cut -f1))"
done

# /init script — the LinuxBoot entry point
cat > "$INITRD_DIR/init" << 'INITSCRIPT'
#!/bin/sh
# StormBlock LinuxBoot init
#
# Two boot paths:
#   local (stormcos): rd.stormblock.slab=<dev-or-file> [rd.stormblock.meta=<dir>]
#                     [stormblock.volume=<uuid-or-name>] — or the same via a
#                     baked-in /etc/stormblock/boot.toml. Attaches the slab,
#                     exports the boot volume as /dev/ublkb0, switch_root.
#   iSCSI:            rd.stormblock.portal= rd.stormblock.iqn= rd.stormblock.layout=
#                     — provisions the partitioned boot disk over the network.

# /usr/sbin first: the real modprobe lives there and busybox's link to itself
# is in /bin. Which one resolves an alias is the difference between a node
# that finds its hardware and one that reports having none.
export PATH=/usr/sbin:/bin:/sbin

mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts
mount -t devpts devpts /dev/pts
# tmpfs /run: overlay-root mounts live here so they survive switch_root
# via mount --move (#14).
mount -t tmpfs tmpfs /run

# Every console= hears the boot, not only the last one (#237).
#
# The kernel prints to every console= on its command line, but /dev/console —
# which is all this script and everything it starts write to — is the *last*
# one. With `console=tty0 console=ttyS0,115200n8` a server's screen shows the
# kernel's lines and then nothing: the install, the flow-over and a FATAL all
# go to serial alone, and on a blade whose serial-over-LAN drops at every
# reset that is nowhere anyone is looking.
#
# So when two or more consoles are there, stdout and stderr go through a fifo
# to a tee onto each of them. The order on the command line is left alone:
# serial stays what /dev/console is, for the VMs and the console capture that
# read it.
#
# The fan-out must not be a pipe that can break. The engine started below
# writes to it and serves the root device; its println! panics on EPIPE. So
# the reader ignores every signal it can, holds the fifo's read end itself,
# and runs tee again if tee is killed. It ends when the last writer closes.
# --- BEGIN console fan-out (covered by tests/initramfs-console.sh)
console_list() { # cmdline -> the console devices that exist and open, in order
    _seen=" "
    for _p in $1; do
        case "$_p" in console=*) ;; *) continue ;; esac
        _n=${_p#console=}; _n=${_n%%,*}; _n=${_n#/dev/}
        case "$_n" in ""|*/*) continue ;; esac
        _d="${STORM_CONSOLE_DEV:-/dev}/$_n"
        case "$_seen" in *" $_d "*) continue ;; esac
        [ -e "$_d" ] || continue
        # A serial port with no UART behind it: the node is there and opens,
        # and every write is EIO. The 8250 driver says so as type 0.
        [ "$(cat "${STORM_CONSOLE_SYS:-/sys/class/tty}/$_n/type" 2>/dev/null)" = 0 ] && continue
        ( : >> "$_d" ) 2>/dev/null || continue
        _seen="$_seen$_d "
        printf '%s\n' "$_d"
    done
}

console_reader() { # fifo targets... — a reader of the fifo onto each target
    _rfifo=$1; shift
    rm -f "$_rfifo"
    mkfifo "$_rfifo" 2>/dev/null || return 1
    (
        trap '' HUP INT QUIT TERM PIPE
        exec 3<"$_rfifo" </dev/null >/dev/null 2>&1
        # tee exits 0 at the end of input; anything else (killed, or a
        # console that failed a write) is run again, and at the end of input
        # the rerun reads nothing and exits 0.
        until tee -a "$@" <&3 >/dev/null; do :; done
    ) &
    CONSOLE_READER_PID=$!
}

console_fanout() { # devices... — stdout and stderr go to each of them
    [ $# -ge 2 ] || return 0
    command -v mkfifo >/dev/null 2>&1 || return 0
    _fifo="${STORM_CONSOLE_FIFO:-/run/console.fifo}"
    console_reader "$_fifo" "$@" || return 0
    CONSOLE_FANOUT_PID=$CONSOLE_READER_PID
    exec >"$_fifo" 2>&1
}

console_restore() { # back to /dev/console alone: for switch_root, for a shell
    [ -n "$CONSOLE_FANOUT_PID" ] || return 0
    exec >/dev/console 2>&1
}

# The emergency shell, on every console: /bin/sh on /dev/console as always,
# and a shell of its own on each other console, so whoever is at the screen
# gets a prompt as well as whoever is on serial.
#
# Which console /dev/console is, the kernel says: the last entry of
# /sys/class/tty/console/active. Not "the last console=": two serial ports
# share the 8250 driver's one console, so console=ttyS1 console=ttyS0 makes
# ttyS1 /dev/console (seen in ci-console-verify.sh). A VT is one console
# whatever its number (tty0 is the VT in front), so a VT /dev/console gets no
# second shell on another tty<N>: two shells reading one keyboard.
console_primary() {
    _last=""
    for _n in $(cat "${STORM_CONSOLE_ACTIVE:-/sys/class/tty/console/active}" 2>/dev/null); do
        _last="${STORM_CONSOLE_DEV:-/dev}/$_n"
    done
    [ -n "$_last" ] || for _d in $CONSOLES; do _last="$_d"; done
    printf '%s\n' "$_last"
}

# --- BEGIN install progress (covered by tests/initramfs-storage.sh)
# The install's progress as a record, not prose (#616; owner: "a web page
# with status, instead of primitive logging", on the host itself). Each step
# and stage is a line in install-progress.events; `stormblock install-status`
# builds the record from it and from the files the format and lay already
# write, and serves it with a page on :9090 until switch_root. The engine
# serves the same after. Never fatal: the record is a view.
progress() { # kind (step|stage|drive) name state [detail]
    _pgf="${STORM_RUN:-/run/stormblock}/install-progress.events"
    mkdir -p "${_pgf%/*}" 2>/dev/null || return 0
    printf '%s\t%s\t%s\t%s\t%s\n' "$(date +%s)" "$1" "$2" "$3" "$(printf '%s' "${4:-}" | tr '\t\n\r' '   ')" >> "$_pgf" 2>/dev/null || :
}
# --- END install progress

rescue_shell() {
    echo "Dropping to shell..."
    # The page says the install stopped, and why (#616).
    progress stage failed failed "$(grep -a 'FATAL:\|STOP:' "${INIT_LOG:-/dev/null}" 2>/dev/null | tail -n 1)" 2>/dev/null
    console_restore
    _primary=$(console_primary)
    if command -v setsid >/dev/null 2>&1; then
        for _d in $CONSOLES; do
            [ "$_d" = "$_primary" ] && continue
            case "${_primary##*/} ${_d##*/}" in
                tty[0-9]*" "tty[0-9]*) continue ;;
            esac
            setsid sh -c 'exec sh -i <"$1" >"$1" 2>&1' sh "$_d" &
        done
    fi
    exec /bin/sh
}

CONSOLE_FANOUT_PID=""
CONSOLES=$(console_list "$(cat "${STORM_CMDLINE:-/proc/cmdline}" 2>/dev/null)" | tr '\n' ' ')
# /init's own lines are also kept in a file (#477), which logcast follows onto
# the network: so with one console, or none named, the fan-out runs too (the
# kernel's /dev/console and the file). `STORM_INIT_LOG=` (empty) keeps none.
INIT_LOG="${STORM_INIT_LOG-/run/stormblock/init.log}"
CONSOLE_TARGETS="${CONSOLES:-${STORM_CONSOLE_DEV:-/dev}/console }"
if [ -n "$INIT_LOG" ]; then
    mkdir -p "${INIT_LOG%/*}" 2>/dev/null && : >> "$INIT_LOG" 2>/dev/null || INIT_LOG=""
fi
# shellcheck disable=SC2086
if [ -n "$INIT_LOG" ]; then
    console_fanout $CONSOLE_TARGETS "$INIT_LOG"
else
    console_fanout $CONSOLES
fi
# --- END console fan-out

# The install path's log over the network (#477). A BMC's serial-over-LAN
# that dies mid-install (server8, #476) took the installer's output with it.
# `stormblock logcast` follows /init's lines (init.log, above) and every line
# the engine writes (its whole log, not the console's collapsed view, whose
# copy in init.log it drops), keeps
# them until a NIC can reach somewhere, and sends each as a stormcast frame:
# to the group 239.255.42.1:5514 always, and to the collector
# `stormpump.syslog=<host[:port]>` names, else `syslog:` in the media's or
# forge's install-config, because multicast does not leave the subnet.
# A local boot has neither (#804, C2NR0Q2: nothing after its first local
# reboot): the collector an install-config named is kept in system-data,
# config/logcast.target (the address alone, or `off`), and taken once system
# data is mounted (below) when nothing else names one; else stormbootx's,
# from StormBootSyslog (logcast.firmware, below). Either gives way to an
# install-config that names one. Whatever is settled is left in
# /run/stormblock/logcast.target for stormpump and the node engine.
# `stormpump.syslog=off` sends nothing. It stops before switch_root, after
# sending what is left; stormpump carries the node's log from there.
# --- BEGIN logcast (covered by tests/initramfs-logcast.sh)
LOGCAST_PID=""
logcast_start() {
    [ -n "$INIT_LOG" ] || return 0
    _lcb="${STORM_LOGCAST_BIN:-/usr/sbin/stormblock}"
    [ -x "$_lcb" ] || return 0
    "$_lcb" logcast \
        --follow "$INIT_LOG=stormblock-init" \
        --follow "${STORM_ENGINE_LOG:-/run/stormblock/engine.log}=stormblock" \
        --console-copy stormblock \
        --status "${INIT_LOG%/*}/logcast.status" \
        --kept "${STORM_SYSTEM_DATA_DIR:-/run/stormblock/system-data}/config/logcast.target" \
        --firmware-syslog "${INIT_LOG%/*}/logcast.firmware" \
        </dev/null >/dev/null 2>&1 &
    LOGCAST_PID=$!
}
logcast_stop() { # what is left is sent; at most STORM_LOGCAST_STOP (5) s
    [ -n "$LOGCAST_PID" ] || return 0
    kill -TERM "$LOGCAST_PID" 2>/dev/null || { LOGCAST_PID=""; return 0; }
    _lci=0
    while [ "$_lci" -lt $(( ${STORM_LOGCAST_STOP:-5} * 10 )) ] && kill -0 "$LOGCAST_PID" 2>/dev/null; do
        # A zombie has exited: only its parent (this shell) still holds it.
        case "$(cat "/proc/$LOGCAST_PID/stat" 2>/dev/null)" in *") Z "*) break ;; esac
        sleep 0.1
        _lci=$((_lci + 1))
    done
    kill -KILL "$LOGCAST_PID" 2>/dev/null || :
    LOGCAST_PID=""
}
logcast_start
# --- END logcast

# The install's page and record on the node's own address (#616), from now
# (it answers once a NIC has an address) until switch_root, when the engine
# takes :9090. `rd.stormblock.status=off` runs none; `=<addr:port>` moves it.
STATUS_PID=""
install_status_start() {
    _isb="${STORM_STATUS_BIN:-/usr/sbin/stormblock}"
    _isl="${STATUS_LISTEN:-}"
    [ "$_isl" = off ] && return 0
    [ -x "$_isb" ] || return 0
    "$_isb" install-status --listen "${_isl:-0.0.0.0:9090}" --run "${STORM_RUN:-/run/stormblock}" \
        </dev/null >>"${STORM_RUN:-/run/stormblock}/install-status.log" 2>&1 &
    STATUS_PID=$!
    _isp="${_isl:-0.0.0.0:9090}"
    echo "  the install's page: http://<this node>:${_isp##*:}/ (#616)"
    progress stage starting running "the installer's page on port ${_isp##*:}" 2>/dev/null
}
install_status_stop() {
    [ -n "$STATUS_PID" ] || return 0
    kill -TERM "$STATUS_PID" 2>/dev/null || :
    STATUS_PID=""
}

# --- BEGIN screen start (covered by tests/initramfs-screen-start.sh)
# The power button (#635): forge1 was cut hard seven times on 2026-11-16,
# each time at the rescue shell after a FATAL, because nothing here acted on
# the ACPI button (a BMC's soft off) and stormcentral cut the power 120 s
# later. From here until switch_root a press stops the storage engine and
# the screen, syncs and powers off; the node's own init takes the button
# after switch_root. Its first line goes on the console.
POWERBUTTON_PID=""
power_button_start() {
    _pbb="${STORM_POWERBUTTON_BIN:-/usr/sbin/stormblock}"
    [ -x "$_pbb" ] || return 0
    "$_pbb" power-button --run "${STORM_RUN:-/run/stormblock}" </dev/null \
        >>"${STORM_RUN:-/run/stormblock}/power-button.log" 2>&1 &
    POWERBUTTON_PID=$!
    # Its own `power button:` line, not the binary's start-up line (#618's
    # screen echoed the wrong one on 12.91).
    _pbl="${STORM_RUN:-/run/stormblock}/power-button.log"
    _pbw=0
    while ! grep -q '^power button:' "$_pbl" 2>/dev/null && [ "$_pbw" -lt 20 ]; do
        sleep 0.1; _pbw=$((_pbw + 1))
    done
    grep '^power button:' "$_pbl" 2>/dev/null | head -n 1 | sed 's/^/  /'
}
power_button_stop() {
    [ -n "$POWERBUTTON_PID" ] || return 0
    kill -TERM "$POWERBUTTON_PID" 2>/dev/null || :
    POWERBUTTON_PID=""
}

# The boot and install screen on the machine's display (#618): the same
# record as the page, drawn through DRM on the firmware's framebuffer
# (simpledrm), F2 the log on tty2, F1 back. From here until switch_root on
# every boot; on an install boot it goes on after, to the finished or the
# failure panel. No display: it says so and exits. `rd.stormblock.screen=off`
# runs none. The serial console is not touched.
SCREEN_PID=""
screen_start() {
    _scb="${STORM_SCREEN_BIN:-/usr/sbin/stormblock}"
    [ "${SCREEN:-}" = off ] && return 0
    [ -x "$_scb" ] || return 0
    "$_scb" screen --run "${STORM_RUN:-/run/stormblock}" </dev/null \
        >>"${STORM_RUN:-/run/stormblock}/screen.log" 2>&1 &
    SCREEN_PID=$!
    # Its own line on the console (and so to stormcentral and SOL): drawing
    # on which display, or none. Its `screen:` line, not the log's first:
    # that is the binary's start-up line (12.91 on pvetest3 echoed it, and the
    # screen's own line never reached the console). Up to 3 s; the boot never
    # waits longer.
    _scl="${STORM_RUN:-/run/stormblock}/screen.log"
    _scw=0
    while ! grep -q '^screen:' "$_scl" 2>/dev/null && [ "$_scw" -lt 30 ]; do
        sleep 0.1; _scw=$((_scw + 1))
    done
    grep '^screen:' "$_scl" 2>/dev/null | head -n 1 | sed 's/^/  /'
}
screen_switch_root() { # every boot: the screen follows into the node's root (#638)
    [ -n "$SCREEN_PID" ] || return 0
    kill -0 "$SCREEN_PID" 2>/dev/null || { SCREEN_PID=""; return 0; }
    # It holds /sysroot and says so (screen.follow); stormpump ends it at
    # Ready (SIGTERM, stormpump#237). Not holding it: it is stopped here and
    # the display is given back, as before.
    _ssf="${STORM_RUN:-/run/stormblock}/screen.follow"
    rm -f "$_ssf"
    kill -USR1 "$SCREEN_PID" 2>/dev/null || :
    _ssw=0
    while [ ! -e "$_ssf" ] && [ "$_ssw" -lt 20 ]; do sleep 0.1; _ssw=$((_ssw + 1)); done
    if [ -e "$_ssf" ]; then
        echo "  the screen stays up through the hand-over, into stormpump's steps until Ready (#638)"
    else
        kill -TERM "$SCREEN_PID" 2>/dev/null || :
        echo "  the screen did not answer the hand-over: stopped, the display given back (#638)"
        SCREEN_PID=""
    fi
}
# --- END screen start

# The engine's log is followed onto the console (#294), and a console drains
# little: a 115200-baud port about sixty lines a second, server8's SOL three
# (#476). /init's own lines go to the same consoles after the follower's, so
# a flood from the engine holds PID 1 until the consoles have shown it — 4822
# per-extent warnings held server8's install short of switch_root for half an
# hour. A run of lines that differ only in their numbers, ids and quoted
# names is shown STORM_FOLLOW_KEEP (3) times, then counted, and the count is
# said when the run ends. Nothing is dropped from the log itself.
# --- BEGIN engine follower (covered by tests/initramfs-engine-follow.sh)
engine_follow_filter() { # stdin: the engine's log as it grows -> stdout: the console
    awk -v keep="${STORM_FOLLOW_KEEP:-3}" -v logf="$ENGINE_LOG" -v q="'" '
    function shape(s) {
        gsub(q "[^" q "]*" q, "Q", s)
        gsub(/[0-9a-fA-F:.-]*[0-9][0-9a-fA-FTZ:.-]*/, "N", s)
        return s
    }
    function said() {
        if (held > 0) print "  ... and " held " more line(s) like that (all of them in " logf ")"
        held = 0
    }
    {
        k = shape($0)
        if (k == last) {
            run++
            if (run > keep) { held++; next }
        } else {
            said()
            run = 1
            last = k
        }
        print
        fflush()
    }
    END { said() }'
}

# Onto the consoles through /init's own fan-out, so its lines and the
# engine's never split each other. They land in init.log too; logcast drops
# those copies, having sent the engine's log whole (#477).
engine_follow_start() {
    tail -n +1 -f "$ENGINE_LOG" 2>/dev/null | engine_follow_filter &
    FOLLOW_PID=$!
}
# --- END engine follower

# Parse kernel cmdline parameters
PORTAL=""
IQN=""
LAYOUT=""
PORT="3260"
IP_CONF=""
SLAB=""
BOOTHOST=""
ISO=""
ENGINE_LOG="${STORM_ENGINE_LOG:-/run/stormblock/engine.log}"
BOOTTAG=""
BOOTTAG_FROM=""
TRUST_SMBIOS=""
HOSTNQN=""
DISKLESS_OK=""
META=""
VOLUME=""
OVERLAY=""
IMAGE_STORE=""
WRITABLE=""
DERIVED=""
MOUNTS=""
NTP_MODE=""
SYSTEM_NAMED=""
DECLARED_NET=""
STATUS_LISTEN=""
SCREEN=""
READTEST=""
WRITECLIFF=""

for param in $(cat /proc/cmdline); do
    case "$param" in
        rd.stormblock.portal=*)      PORTAL="${param#*=}" ;;
        rd.stormblock.iqn=*)         IQN="${param#*=}" ;;
        rd.stormblock.layout=*)      LAYOUT="${param#*=}" ;;
        rd.stormblock.port=*)        PORT="${param#*=}" ;;
        rd.stormblock.slab=*)        SLAB="${param#*=}" ;;
        # The drive for the system half when it is not the slab's (#402).
        rd.stormblock.system=*)      SYSTEM_NAMED="${param#*=}" ;;
        # Diskless: ask the appliance which image this machine boots. The
        # cmdline is baked into the image and identical on every node that
        # boots it, so it names the appliance, never the namespace.
        rd.stormblock.boothost=*)    BOOTHOST="${param#*=}" ;;
        # The release from an attached stormdist ISO (#442): a device, or
        # `auto` (the first CD with media). No appliance is asked.
        rd.stormblock.iso=*)         ISO="${param#*=}" ;;
        rd.stormblock.discover=*)    DISCOVER="${param#*=}" ;;
        rd.stormblock.bootport=*)    BOOTPORT="${param#*=}" ;;
        # ASSIMILATE is rewritten below (an install ticket makes it force,
        # #148); ASSIMILATE_ASKED keeps what the command line said: only that
        # is the wipe word storage: formats a node's data under (#609).
        rd.stormblock.assimilate=*)  ASSIMILATE="${param#*=}"; ASSIMILATE_ASKED="${param#*=}" ;;
        rd.stormblock.wipe=*)        WIPE="${param#*=}" ;;
        # A guessed (SMBIOS) identity may install over a disk after all: for
        # an image whose machines are named by serial and booted without
        # stormbootx (#249).
        rd.stormblock.trust-smbios=*) TRUST_SMBIOS="${param#*=}" ;;
        # A drive behind a SAS expander or in an SES enclosure is never taken
        # by the survey (#273): a disk shelf. `1` for a server whose own bays
        # sit behind one.
        rd.stormblock.allow-external=*) ALLOW_EXTERNAL="${param#*=}" ;;
        rd.stormblock.bond=*)        BOND_MODE="${param#*=}" ;;
        # The MTU a port is raised to while it is still down (#545), or
        # `off`. Default 9000.
        rd.stormblock.port-mtu=*)    PORT_MTU="${param#*=}" ;;
        # `off`: no NTP step in the initramfs (#251); the build-date floor
        # still applies.
        rd.stormblock.ntp=*)         NTP_MODE="${param#*=}" ;;
        # `off`: the boot NIC ignores the node's declared [network] (#229).
        rd.stormblock.declared-net=*) DECLARED_NET="${param#*=}" ;;
        # Interfaces the engine's NVMe/TCP connections never leave by (#450;
        # comma-separated). Every other NIC that is up and reaches the
        # appliance carries a path of the flow-over.
        rd.stormblock.path-skip=*)   export STORMBLOCK_PATH_SKIP="${param#*=}" ;;
        # `off`: no address on the other ports for the flow-over (#450).
        rd.stormblock.path-nics=*)   PATH_NICS_MODE="${param#*=}" ;;
        rd.stormblock.tag=*)         BOOTTAG="${param#*=}" ;;
        # What to call ourselves on every NVMe connect. stormbootx composed
        # this from SMBIOS and presented it to load the kernel; presenting the
        # same name here means the appliance sees one machine across the
        # handover instead of a nameless second initiator.
        rd.stormblock.hostnqn=*)     HOSTNQN="${param#*=}" ;;
        rd.stormblock.diskless=*)    DISKLESS_OK="${param#*=}" ;;
        rd.stormblock.status=*)      STATUS_LISTEN="${param#*=}" ;;
        rd.stormblock.screen=*)      SCREEN="${param#*=}" ;;
        rd.stormblock.readtest=*)    READTEST="${param#*=}" ;;
        # The write cliff before a lay (#661): off, or the GiB to write.
        rd.stormblock.writecliff=*)  WRITECLIFF="${param#*=}" ;;
        # How long a local boot waits for a data half that is late (#775).
        rd.stormblock.data-wait=*)   DATA_WAIT="${param#*=}" ;;
        rd.stormblock.meta=*)        META="${param#*=}" ;;
        rd.stormblock.overlay=*)     OVERLAY="${param#*=}" ;;
        rd.stormblock.image-store=*) IMAGE_STORE="${param#*=}" ;;
        # Writable thin volumes, comma-separated name:mount pairs, e.g.
        # rd.stormblock.writable=var-...:/var,containers-...:/var/lib/containers
        rd.stormblock.writable=*)    WRITABLE="${param#*=}" ;;
        rd.stormblock.derived=*)     DERIVED="${param#*=}" ;;
        # Volumes this init mounts itself, for a PID 1 that is not systemd
        rd.stormblock.mount=*)       MOUNTS="${param#*=}" ;;
        stormblock.volume=*)         VOLUME="${param#*=}" ;;
        ip=*)                        IP_CONF="${param#*=}" ;;
    esac
done
install_status_start
power_button_start
screen_start

# The drive the command line names, before any probe replaces SLAB with a
# claimed image: the one local drive an install may take (#273).
SLAB_NAMED="$SLAB"

# --- BEGIN storage serve (covered by tests/initramfs-storage-serve.sh)
# A node laid by storage: (#573) keeps its data half on a stormraid set over
# every drive's `stormblock-raid` partition. On every boot the set is served
# before the probe looks for the node's halves, at the id the install served
# it at, so the system half on a leg finds its data half on it (partner_of).
# A member missing is no reason not to boot: the set opens degraded, and
# that is said loudly. A set that does not open is said too, and the boot
# goes on as if there were none (the probe then asks the appliance, or
# stops saying why).
STORAGE_SERVED=""
STORAGE_SERVE_PID=""
STORAGE_MEMBER_DISKS=""
STORAGE_SERVE_MEMBERS=""
STORAGE_SET_STATE=""
# A layout with no set (one drive, or data_raid: none) keeps the data slab on
# the plain region (#598): no superblock, a data slab. It is named to
# `slab partner` beside the set, so the system half finds its data half.
STORAGE_PLAIN=""
STORAGE_PLAIN_DISKS=""
# --- BEGIN storage pi said (covered by tests/initramfs-storage.sh)
# The set's PI, said and never silent (#647). stormraid's `--pi auto`
# lays type1 when every member has PI and the kernel has the host's
# integrity profile (DIX); an mpt3sas HBA offers DIF only, by design,
# so on it the set is `off` while every block is still PI-guarded
# from the card to the platter (the card inserts and strips, the
# drive checks). One line says which it is: type1; off and why (a
# member without PI, by name; or drives type1 with the card's DIF and
# no host DIX, naming the driver); the route to type1 is a
# DIX-capable HBA (stormcos#1016).
# On a boot that only serves the set, stormraid says nothing of its PI: the
# answer is empty, and the facts decide (a DIF-only host or a member without
# PI cannot hold a type1 set: stormraid refuses one).
storage_pi_said() { # stormraid's answer (or empty), members... -> one line
    _sp_said=$1; shift
    case "$_sp_said" in *type1*) echo "PI type1: every member 4096 + PI type 1 with the host's integrity profile"; return ;; esac
    _sp_drv=""; _sp_caps=""
    for _sp_m in "$@"; do
        # The member's disk: sda3 -> sda, nvme0n1p3 -> nvme0n1.
        _sp_n=${_sp_m##*/}
        case "$_sp_n" in nvme*p[0-9]*) _sp_n=${_sp_n%p[0-9]*} ;; *) _sp_n=${_sp_n%%[0-9]*} ;; esac
        _sp_pt=$(cat "${SURVEY_SYS:-${STORM_SYS_BLOCK:-/sys/block}}/$_sp_n"/device/scsi_disk/*/protection_type 2>/dev/null | head -n 1)
        if [ "${_sp_pt:-0}" = 0 ]; then
            _sp_w=$(cat "${SURVEY_SYS:-${STORM_SYS_BLOCK:-/sys/block}}/$_sp_n/device/wwid" 2>/dev/null)
            echo "PI off: $_sp_n${_sp_w:+ ($_sp_w)} has no PI"
            return
        fi
        _sp_h=$(ls -d "${SURVEY_SYS:-${STORM_SYS_BLOCK:-/sys/block}}/$_sp_n"/device/scsi_disk/*:* 2>/dev/null | head -n 1)
        _sp_h=${_sp_h##*/}; _sp_h=${_sp_h%%:*}
        _sp_hs="${STORM_STORAGE_SCSI_HOST:-/sys/class/scsi_host}/host$_sp_h"
        [ -n "$_sp_drv" ] || _sp_drv=$(cat "$_sp_hs/proc_name" 2>/dev/null)
        [ -n "$_sp_caps" ] || _sp_caps=$(cat "$_sp_hs/prot_capabilities" 2>/dev/null)
    done
    _sp_c=${_sp_caps:-0}
    case "$_sp_c" in *[!0-9]*) _sp_c=0 ;; esac
    # prot_capabilities: DIF types 1-3 are bits 0-2, DIX 3-6.
    if [ $((_sp_c & 7)) -ne 0 ] && [ $((_sp_c & 120)) -eq 0 ]; then
        echo "PI off: drives type1, card-inserted (DIF, no host DIX on ${_sp_drv:-the HBA}); set checksums by stormraid"
    elif [ $((_sp_c & 7)) -eq 0 ]; then
        echo "PI off: drives type1, checked by the drive only (${_sp_drv:-the HBA} offers the host no DIF); set checksums by stormraid"
    else
        # A host with DIX: the set may be either; with no answer from
        # stormraid (a boot that serves the set), the facts alone.
        if [ -z "$_sp_said" ]; then
            echo "PI: drives type1 with the host's integrity profile on ${_sp_drv:-the HBA} (the set's mode is in its superblocks)"
        else
            echo "PI off: drives type1 and ${_sp_drv:-the HBA} offers DIX, yet stormraid said: $_sp_said"
        fi
    fi
}
# --- END storage pi said
storage_serve() {
    if [ -n "${DIAGNOSTIC:-}" ]; then
        echo "storage: no node-data set is served: a diagnostic boot touches no local drive (#629)"
        return 0
    fi
    _ss_sys="${STORM_SYS_BLOCK:-/sys/block}"
    _ss_dev="${STORAGE_DEV:-/dev}"
    # Far above every id the engine numbers (#605): see the lay below.
    _ss_id="${STORAGE_UBLK_ID:-65535}"
    _ss_m=""
    for _ss_ev in "$_ss_sys"/*/*/uevent; do
        [ -f "$_ss_ev" ] || continue
        grep -qx 'PARTNAME=stormblock-raid' "$_ss_ev" 2>/dev/null || continue
        _ss_p="${_ss_ev%/uevent}"; _ss_p="$_ss_dev/${_ss_p##*/}"
        # A stormraid superblock is in block 0 or 1 (stormraid layout.rs).
        _ss_mg=$(dd if="$_ss_p" bs=4096 count=1 2>/dev/null | head -c 8)
        [ "$_ss_mg" = STORMRD1 ] || _ss_mg=$(dd if="$_ss_p" bs=4096 skip=1 count=1 2>/dev/null | head -c 8)
        if [ "$_ss_mg" = STORMRD1 ]; then
            _ss_m="$_ss_m $_ss_p"
            _ss_d="${_ss_ev%/*/uevent}"
            STORAGE_MEMBER_DISKS="$STORAGE_MEMBER_DISKS $_ss_dev/${_ss_d##*/}"
        elif "${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab list "$_ss_p" 2>/dev/null | grep -q "role=data"; then
            STORAGE_PLAIN="${STORAGE_PLAIN:+$STORAGE_PLAIN }$_ss_p"
            _ss_d="${_ss_ev%/*/uevent}"
            STORAGE_PLAIN_DISKS="${STORAGE_PLAIN_DISKS:+$STORAGE_PLAIN_DISKS }$_ss_dev/${_ss_d##*/}"
            echo "storage: $_ss_p is this node's data region, no set: its data slab is looked for there (#598)"
        else
            echo "storage: $_ss_p is named stormblock-raid and carries neither a stormraid superblock nor a data slab - left out"
        fi
    done
    _ss_m="${_ss_m# }"
    [ -n "$_ss_m" ] || return 0
    STORAGE_SERVE_MEMBERS="$_ss_m"
    STORAGE_MEMBER_DISKS="${STORAGE_MEMBER_DISKS# }"
    STORAGE_SET_STATE="not-served"
    _ss_sr="${STORM_STORMRAID:-/usr/sbin/stormraid}"
    if [ ! -x "$_ss_sr" ]; then
        echo "WARNING: this node's data is on a stormraid set ($_ss_m), and this initramfs"
        echo "  has no stormraid ($_ss_sr): it is built with it (stormcentral#1335). Not served."
        return 0
    fi
    _ss_log="${STORM_RUN:-/run/stormblock}/stormraid.log"
    mkdir -p "${_ss_log%/*}"
    # The set's shape (parity, slots, spares) for the layout report, read
    # from the superblocks before the set is opened.
    # shellcheck disable=SC2086
    "$_ss_sr" status $_ss_m > "${_ss_log%/*}/stormraid-status.txt" 2>&1 || true
    echo "storage: serving the node-data set over $_ss_m at $_ss_dev/ublkb$_ss_id (#573)"
    # shellcheck disable=SC2086
    "$_ss_sr" serve --id "$_ss_id" $_ss_m > "$_ss_log" 2>&1 &
    STORAGE_SERVE_PID=$!
    _ss_w=0
    while [ ! -b "$_ss_dev/ublkb$_ss_id" ] && [ "$_ss_w" -lt "${STORAGE_SERVE_WAIT:-30}" ]; do
        kill -0 "$STORAGE_SERVE_PID" 2>/dev/null || break
        sleep 1; _ss_w=$((_ss_w + 1))
    done
    if [ ! -b "$_ss_dev/ublkb$_ss_id" ]; then
        # Why, always (#767: pvetest3 14.12's line ended at its colon, and the
        # boot went on without a word of stormraid's): whether it exited and
        # with what, how long it was waited for, its log or that it wrote
        # none, and what the members' superblocks say.
        _ss_rc=""
        if kill -0 "$STORAGE_SERVE_PID" 2>/dev/null; then
            _ss_why="stormraid still running after ${_ss_w} s and no device yet"
            kill "$STORAGE_SERVE_PID" 2>/dev/null
        else
            # Under /init's `set -e`: a failed wait is the answer, not an exit.
            _ss_rc=0; wait "$STORAGE_SERVE_PID" 2>/dev/null || _ss_rc=$?
            _ss_why="stormraid exited (status $_ss_rc) after ${_ss_w} s"
        fi
        echo "WARNING: the node-data set did not come up as $_ss_dev/ublkb$_ss_id: $_ss_why"
        if [ -s "$_ss_log" ]; then
            sed 's/^/  /' "$_ss_log"
        else
            echo "  stormraid wrote nothing to $_ss_log"
        fi
        if [ -s "${_ss_log%/*}/stormraid-status.txt" ]; then
            echo "  the members' superblocks (stormraid status):"
            sed 's/^/    /' "${_ss_log%/*}/stormraid-status.txt"
        fi
        STORAGE_SERVE_PID=""
        return 0
    fi
    sed 's/^/  /' "$_ss_log"
    if grep -q 'is missing' "$_ss_log"; then
        echo "WARNING: NODE-DATA SET DEGRADED: a member is not on this machine:"
        grep 'is missing' "$_ss_log" | sed 's/^/  /'
        echo "  Booting on what is left; one more drive lost loses the node's data (#573)."
    fi
    STORAGE_SERVED="$_ss_dev/ublkb$_ss_id"
    # Its PI on every boot that serves it, not only the one that laid it
    # (#647): what guards the data is said each time.
    # shellcheck disable=SC2086
    echo "storage: node-data $(storage_pi_said "" $_ss_m) (#647)"
    STORAGE_SET_STATE=optimal
    grep -q 'is missing' "$_ss_log" && STORAGE_SET_STATE=degraded
    return 0
}
# Before a format or a lay over the same drives: the set is let go first.
storage_unserve() {
    [ -n "$STORAGE_SERVE_PID" ] || return 0
    echo "storage: letting go of the node-data set ($STORAGE_SERVED) ${1:-before the drives are laid again}"
    kill "$STORAGE_SERVE_PID" 2>/dev/null
    _ss_w=0
    while kill -0 "$STORAGE_SERVE_PID" 2>/dev/null && [ "$_ss_w" -lt 10 ]; do sleep 1; _ss_w=$((_ss_w + 1)); done
    STORAGE_SERVE_PID=""; STORAGE_SERVED=""; STORAGE_MEMBER_DISKS=""; STORAGE_SERVE_MEMBERS=""; STORAGE_SET_STATE=""
}
# The other system legs of a storage: layout (#573), as `--system-leg` words
# for boot-local in LEG_ARGS: the legs this install laid after the first
# (STORAGE_LAID_LEGS), or, on a boot from a leg, every other drive of the
# served set that carries a system slab. Never the drive the boot's own
# slab, system or data half is on; boot-local checks each again.
system_legs() {
    LEG_ARGS=""
    if [ -n "${STORAGE_LAID_LEGS:-}" ]; then
        _sl_c="$STORAGE_LAID_LEGS"
    elif [ -n "$STORAGE_SERVED" ]; then
        _sl_c=""
        for _sl_d in $STORAGE_MEMBER_DISKS; do
            carries_system_half "$_sl_d" && _sl_c="$_sl_c $_sl_d"
        done
    else
        return 0
    fi
    _sl_own=""
    case "${SLAB:-}" in ""|*://*) ;; *) _sl_own=$(disk_of "$SLAB") ;; esac
    for _sl_d in $_sl_c; do
        case " $_sl_own ${SYSTEM_DISK:-} ${LOCAL_DISK:-} ${PAIR_DISK:-} " in *" $_sl_d "*) continue ;; esac
        case " $LEG_ARGS " in *" $_sl_d "*) continue ;; esac
        LEG_ARGS="$LEG_ARGS --system-leg $_sl_d"
    done
    LEG_ARGS="${LEG_ARGS# }"
    [ -n "$LEG_ARGS" ] && echo "storage: the other system legs: $(printf '%s\n' "$LEG_ARGS" | sed 's/--system-leg //g') (#573)"
    progress step "system legs" done "$(echo $_sl_c)" 2>/dev/null
    return 0
}
# The layout, reported (#573, STORAGE-LAYOUT.md step 8: "drives, format
# used, mirror legs, set state"): $STORM_RUN/storage-layout.json, which the
# engine serves at /api/v1/storage/layout with each drive's block size and
# protection as the kernel has them now, and which the boot's record in
# system-data keeps (an install's record is the install's result). Written
# by the boot that laid the drives and by every boot that serves the set;
# a boot with neither leaves none.
storage_json_list() { # words -> a JSON array of strings
    _sj=""
    for _sj_w in "$@"; do _sj="$_sj,\"$(printf '%s' "$_sj_w" | sed 's/\\/\\\\/g; s/"/\\"/g')\""; done
    printf '[%s]' "${_sj#,}"
}
storage_json_num() { # text -> it, if a number, else null
    case "$1" in ''|*[!0-9]*) printf null ;; *) printf '%s' "$1" ;; esac
}
storage_report() {
    _sr_run="${STORM_RUN:-/run/stormblock}"
    _sr_out="$_sr_run/storage-layout.json"
    _sr_asked=""; _sr_regions=""
    if [ -n "${STORAGE_MEMBERS:-}" ]; then
        # This boot laid the drives.
        _sr_from=install
        _sr_drives="$STORAGE_DRIVES"; _sr_members="$STORAGE_MEMBERS"
        _sr_set="${STORAGE_SET:-}"; _sr_legs="${STORAGE_SYSTEM:-}"
        _sr_state=""; [ -n "$_sr_set" ] && _sr_state=optimal
        _sr_asked=$(printf '{"block_size": %s, "protection": "%s", "method": "%s"}' \
            "$(storage_json_num "${STORAGE_BLOCK_SIZE:-}")" "${STORAGE_PROTECTION:-}" "${STORAGE_METHOD:-}")
        _sr_regions=$(printf '{"boot_area": %s, "system": %s, "data": %s}' \
            "$(storage_json_num "${STORAGE_BOOT_AREA:-}")" "$(storage_json_num "${STORAGE_SYSTEM_REGION:-}")" "$(storage_json_num "${STORAGE_REGION:-}")")
    elif [ -n "$STORAGE_SERVE_MEMBERS" ] || [ -n "${STORAGE_PLAIN:-}" ]; then
        _sr_from=boot
        # A keep-data reinstall that found the layout already there (#573).
        [ -n "${STORAGE_KEPT:-}" ] && _sr_from=reinstall
        _sr_drives="$STORAGE_MEMBER_DISKS"; _sr_members="$STORAGE_SERVE_MEMBERS"
        _sr_set="$STORAGE_SERVED"; _sr_state="$STORAGE_SET_STATE"
        if [ -z "$STORAGE_SERVE_MEMBERS" ]; then
            # No set: the plain data regions (#598).
            _sr_drives="$STORAGE_PLAIN_DISKS"; _sr_members="$STORAGE_PLAIN"
        fi
        # The boot's own system drive, then the others it mirrors to.
        _sr_legs=""
        case "${SLAB:-}" in ""|*://*) ;; *) _sr_legs=$(disk_of "$SLAB") ;; esac
        [ -n "$_sr_legs" ] || _sr_legs="${SYSTEM_DISK:-}"
        for _sr_l in $(printf '%s\n' "${LEG_ARGS:-}" | sed 's/--system-leg //g'); do
            case " $_sr_legs " in *" $_sr_l "*) ;; *) _sr_legs="$_sr_legs $_sr_l" ;; esac
        done
    else
        rm -f "$_sr_out" 2>/dev/null
        return 0
    fi
    mkdir -p "$_sr_run" 2>/dev/null
    # Drives that arrived during this boot (#593), each with whether it is
    # in the layout; one that is not is the running node's to offer, said.
    _sr_arr=""
    if [ -f "${HOTPLUG_LOG:-}" ]; then
        while read -r _sr_a _sr_dev _sr_rest; do
            [ "$_sr_a" = add ] || continue
            _sr_in=false
            case " $_sr_drives " in *" $_sr_dev "*) _sr_in=true ;; esac
            _sr_kv() { printf '%s\n' "$_sr_rest" | tr ' ' '\n' | sed -n "s/^$1=//p" | head -1; }
            _sr_js() { _v=$(_sr_kv "$1"); if [ -z "$_v" ] || [ "$_v" = - ]; then printf null; else printf '"%s"' "$(printf '%s' "$_v" | sed 's/\\/\\\\/g; s/"/\\"/g')"; fi; }
            _sr_arr="$_sr_arr${_sr_arr:+, }{\"device\": \"$_sr_dev\", \"serial\": $(_sr_js serial), \"wwid\": $(_sr_js wwid), \"controller\": $(_sr_js controller), \"bay\": $(_sr_js bay), \"at\": $(storage_json_num "$(_sr_kv at)"), \"laid\": $_sr_in}"
            if [ "$_sr_in" = false ] && [ "$_sr_from" = install ]; then
                echo "storage: $_sr_dev (serial $(_sr_kv serial), bay $(_sr_kv bay)) arrived and is not in the layout: left to the running node, which offers it (#593)"
            fi
        done < "$HOTPLUG_LOG"
    fi
    # What the inventory saw that the layout does not have: never a silent
    # difference (#593).
    _sr_nl=""
    if [ "$_sr_from" = install ]; then
        for _sr_d in ${INV_NAMES:-}; do
            # A drive the format gave a new name is under that name now.
            [ -n "${STORAGE_RENAMED:-}" ] && command -v storage_subst >/dev/null 2>&1 && _sr_d=$(storage_subst "$_sr_d")
            case " $_sr_drives " in *" $_sr_d "*) ;; *) _sr_nl="$_sr_nl $_sr_d" ;; esac
        done
        _sr_nl="${_sr_nl# }"
        [ -n "$_sr_nl" ] && echo "storage: the inventory saw $_sr_nl, and the layout does not take them (the plan above says why) (#593)"
    fi
    _sr_st="$_sr_run/stormraid-status.txt"
    _sr_parity=$(sed -n 's/^set [^:]*: [0-9]* slots, parity \([0-9]*\),.*/\1/p' "$_sr_st" 2>/dev/null | head -1)
    [ -n "$_sr_parity" ] || { [ "$_sr_from" = install ] && _sr_parity="${STORAGE_PARITY:-}"; }
    _sr_slots=$(sed -n 's/^set [^:]*: \([0-9]*\) slots,.*/\1/p' "$_sr_st" 2>/dev/null | head -1)
    _sr_spares=$(grep -c '^  spare ' "$_sr_st" 2>/dev/null || true)
    # The members the set opened without, one string per line said.
    _sr_miss=""
    if [ -s "$_sr_run/stormraid.log" ]; then
        _sr_miss=$(sed -n 's/^stormraid: \(.*is missing\).*/\1/p' "$_sr_run/stormraid.log" \
            | sed 's/\\/\\\\/g; s/"/\\"/g' | awk '{ printf "%s\"%s\"", (NR > 1 ? "," : ""), $0 }')
    fi
    {
        printf '{"from": "%s",\n "drives": [' "$_sr_from"
        _sr_c=""
        for _sr_d in $_sr_drives; do
            _sr_f=$(cat "$_sr_run/storage-format/${_sr_d##*/}.fmt" 2>/dev/null)
            # shellcheck disable=SC2086
            set -- $_sr_f
            # The drive's WWID, by which a later boot's report finds what
            # the install did to it whatever its name is then (#573 step 8).
            _sr_w=$(head -n 1 "${SURVEY_SYS:-${STORM_SYS_BLOCK:-/sys/block}}/${_sr_d##*/}/device/wwid" 2>/dev/null | tr -d '"\\' | tr -d '\000-\037' | sed 's/^ *//; s/ *$//')
            printf '%s{"device": "%s", "wwid": %s, "format": %s, "protection": %s, "method": %s}' "$_sr_c" "$_sr_d" \
                "$([ -n "$_sr_w" ] && printf '"%s"' "$_sr_w" || printf null)" \
                "$([ -n "${1:-}" ] && printf '"%s"' "$1" || printf null)" \
                "$([ -n "${2:-}" ] && printf '"%s"' "$2" || printf null)" \
                "$([ -n "${3:-}" ] && printf '"%s"' "$3" || printf null)"
            _sr_c=", "
        done
        printf '],\n'
        printf ' "arrived": [%s],\n' "$_sr_arr"
        # shellcheck disable=SC2086
        [ "$_sr_from" = install ] && printf ' "not_laid": %s,\n' "$(storage_json_list $_sr_nl)"
        [ -n "$_sr_asked" ] && printf ' "asked": %s,\n' "$_sr_asked"
        [ -n "$_sr_regions" ] && printf ' "regions": %s,\n' "$_sr_regions"
        # shellcheck disable=SC2086
        printf ' "system_legs": %s,\n' "$(storage_json_list $_sr_legs)"
        if [ -n "$_sr_set" ] || [ -n "$_sr_state" ]; then
            # shellcheck disable=SC2086
            printf ' "set": {"device": %s, "state": "%s", "parity": %s, "slots": %s, "spares": %s, "members": %s, "missing": %s}}\n' \
                "$([ -n "$_sr_set" ] && printf '"%s"' "$_sr_set" || printf null)" "${_sr_state:-unknown}" \
                "$(storage_json_num "$_sr_parity")" "$(storage_json_num "$_sr_slots")" "$(storage_json_num "$_sr_spares")" \
                "$(storage_json_list $_sr_members)" "[$_sr_miss]"
        else
            # shellcheck disable=SC2086
            printf ' "set": null, "members": %s}\n' "$(storage_json_list $_sr_members)"
        fi
    } > "$_sr_out.tmp" && mv "$_sr_out.tmp" "$_sr_out"
    return 0
}
# --- END storage serve

# --- BEGIN node halves (covered by tests/initramfs-boot-hook.sh)
# A node whose system half has a drive of its own (#402: the X9 blades' SSD)
# keeps its data half on another (the HDD). Either one alone is half a node,
# and with two drives either may enumerate as sda. The system slab records
# its data slab's id, and `stormblock slab partner` finds the other drive by
# that id among the machine's drives - never by path or role.
disk_of() { # slab path -> its drive (a partition's disk; anything else as is)
    case "$1" in
    /dev/nvme*p[0-9]*) echo "${1%p[0-9]*}" ;;
    /dev/sd*[0-9]|/dev/vd*[0-9]) echo "${1%%[0-9]*}" ;;
    *) echo "$1" ;;
    esac
}
partner_of() { # drive -> the drive holding this node's other half; 1 when none
    # The node-data set a storage: layout serves is no disk, so it is named
    # besides them (#573): a leg's system half finds its data half on it.
    # A layout with no set names its plain data regions the same way (#598).
    _po_also=""
    for _po_a in ${STORAGE_SERVED:-} ${STORAGE_PLAIN:-}; do _po_also="$_po_also --also $_po_a"; done
    # shellcheck disable=SC2086
    _po=$("${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab partner "$1" $_po_also 2>/dev/null) || return 1
    _po=$(printf '%s\n' "$_po" | tail -n 1)
    [ -n "$_po" ] && [ "$_po" != "$1" ] || return 1
    echo "$_po"
}
carries_system_half() { # drive -> 0 when one of its slabs is a system slab
    "${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab list "$1" 2>/dev/null | grep -q "role=system"
}
# A system half whose data half is on no drive here yet (#775). Its kept
# volumes (stormcert-data, the node's records) are in that data half, and no
# local boot puts a blank in its place: the boot waits for its drives, bounded
# and said, then stops by name. Only an install lays or seeds a data half.
# The drive holds a system half and no data half of its own (a system pair's
# drive carries both, #350), and the partner its records name is not found.
data_partner_missing() { # drive -> 0 when its data half is on no drive here
    carries_system_half "$1" || return 1
    "${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab list "$1" 2>/dev/null | grep -q "role=data" && return 1
    _dm_also=""
    for _dm_a in ${STORAGE_SERVED:-} ${STORAGE_PLAIN:-}; do _dm_also="$_dm_also --also $_dm_a"; done
    # shellcheck disable=SC2086
    "${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab partner "$1" $_dm_also 2>/dev/null | grep -q "is on no drive here"
}
# What is looked at again between tries: a storage: layout's set, served once
# its members have come (late SAS drives on a cold power-on).
data_half_rescan() {
    if [ -z "${STORAGE_SERVED:-}" ] && command -v storage_serve >/dev/null 2>&1; then
        STORAGE_PLAIN=""; STORAGE_PLAIN_DISKS=""; STORAGE_MEMBER_DISKS=""
        storage_serve
    fi
}
DATA_HALF_MISSING=""
data_half_wait() { # drive -> PARTNER and 0 once its data half is here; 1 after the wait
    _dw_max="${DATA_WAIT:-180}"; _dw_step="${DATA_WAIT_STEP:-5}"; _dw=0; _dw_said=0
    case "$_dw_max" in ''|*[!0-9]*) _dw_max=180 ;; esac
    _dw_slab=$("${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab partner "$1" 2>/dev/null | sed -n 's/.*(slab \(.*\)) is on no drive here.*/\1/p' | head -n 1)
    echo "WAITING FOR THE DATA HALF: $1 holds this node's system half; its data half (slab ${_dw_slab:-?})"
    echo "  is on no drive here yet. Waiting up to ${_dw_max}s for its drives (rd.stormblock.data-wait=, #775)."
    while [ "$_dw" -lt "$_dw_max" ]; do
        sleep "$_dw_step"; _dw=$((_dw + _dw_step))
        [ "$_dw_step" -gt 0 ] || _dw=$((_dw + 1))
        data_half_rescan
        if PARTNER=$(partner_of "$1"); then
            echo "  data half: $PARTNER, after ${_dw}s"
            return 0
        fi
        if [ $((_dw - _dw_said)) -ge 10 ]; then
            echo "  still no data half for $1: ${_dw}s of ${_dw_max}s"
            _dw_said=$_dw
        fi
    done
    PARTNER=""
    DATA_HALF_MISSING="$1's data half (slab ${_dw_slab:-?}) is on no drive here after ${_dw_max}s"
    echo "MISSING DATA HALF: $DATA_HALF_MISSING"
    return 1
}
# The system drive named on the command line (#402), for a machine whose
# drives nothing has designated yet (a fresh pair): `rd.stormblock.system=`.
# --- END node halves

# --- BEGIN boot identity (covered by tests/initramfs-boot-hook.sh)
# Who this machine is, as the firmware that loaded this kernel claimed it
# (#249).
#
# stormbootx names the machine before Linux exists - by DHCP and reverse DNS
# on chassis that share a serial, by the engine's own name for it when the
# claim reply gives one - and claims `boothost/<name>`. Working the name out
# again here, from SMBIOS, gets a different answer exactly where it matters:
# the eight blades of a Supermicro MicroCloud all report the chassis serial,
# and server8 claimed server1's old synonym, booted 11.58 from the firmware
# and then laid its disk from 11.50.
#
# So the firmware hands the name down, in two volatile EFI variables it sets
# before it starts the loader (BOOTSERVICE_ACCESS | RUNTIME_ACCESS, not
# non-volatile: they die with the boot that set them, and a stale one can
# never name the next boot):
#
#   StormBootTag-<STORMBOOT_GUID>      the name it claimed boothost/<name> on
#   StormBootHostNqn-<STORMBOOT_GUID>  the host NQN it attached as
#
# efivarfs shows each as four attribute bytes and then the value. Nothing
# about the pallet's command line or the loader between the two changes.
#
# Order: the firmware's variable, then `rd.stormblock.tag=`, then (in
# boothost_claim) the SMBIOS serial and UUID. Where it came from is kept in
# BOOTTAG_FROM, because a guess is not allowed to destroy a disk (below).
STORMBOOT_GUID="ab361f54-0166-44a4-a088-1ac22e98ab76"
EFIVARS="${STORM_EFIVARS:-/sys/firmware/efi/efivars}"
if [ -z "${STORM_EFIVARS:-}" ] && [ -d /sys/firmware/efi ] \
   && [ -z "$(ls -A "$EFIVARS" 2>/dev/null)" ]; then
    modprobe -q efivarfs 2>/dev/null || true
    mount -t efivarfs efivarfs "$EFIVARS" 2>/dev/null || true
fi
efi_value() { # name -> the variable's value, if it is set and plausible
    _f="$EFIVARS/$1-$STORMBOOT_GUID"
    [ -r "$_f" ] || return 0
    _v=$(tail -c +5 "$_f" 2>/dev/null | tr -d '\000\n\r ')
    # A name goes into a URL path, an NQN and a volume name: anything outside
    # this set is not one stormbootx would set, and is not used.
    case "$_v" in
    "") ;;
    *[!A-Za-z0-9._:-]*) echo "  ignoring $1: '$_v' is not a name" >&2 ;;
    *) printf '%s\n' "$_v" ;;
    esac
}
FW_TAG=$(efi_value StormBootTag)
FW_NQN=$(efi_value StormBootHostNqn)
# <addr>:<port> of the engine whose health answered the firmware on this boot
# (stormbootx#183): the appliance discovery asks it first.
FW_ENGINE=$(efi_value StormBootEngine)
# The collector stormbootx sends its own lines to (#804): `syslog` in
# \stormboot\stormboot.conf. logcast's last fallback, for a node that was
# never installed from a claim: kept, an install-config's or the command
# line's come first.
FW_SYSLOG=$(efi_value StormBootSyslog)
if [ -n "$FW_SYSLOG" ] && [ -n "${INIT_LOG:-}" ]; then
    printf '%s\n' "$FW_SYSLOG" > "${INIT_LOG%/*}/logcast.firmware" 2>/dev/null || :
fi
if [ -n "$FW_TAG" ]; then
    if [ -n "$BOOTTAG" ] && [ "$BOOTTAG" != "$FW_TAG" ]; then
        echo "WARNING: rd.stormblock.tag=$BOOTTAG, but the firmware claimed as $FW_TAG - using $FW_TAG"
    fi
    BOOTTAG="$FW_TAG"
    BOOTTAG_FROM=firmware
    echo "Machine name from the firmware: $BOOTTAG"
elif [ -n "$BOOTTAG" ]; then
    BOOTTAG_FROM=cmdline
fi
# The engine claims again to finish a cut-short flow-over (#171): it must
# claim as this machine, not work the name out again from SMBIOS (#259).
[ -n "$BOOTTAG" ] && export STORMBLOCK_BOOT_TAG="$BOOTTAG"
if [ -n "$FW_NQN" ]; then
    if [ -n "$HOSTNQN" ] && [ "$HOSTNQN" != "$FW_NQN" ]; then
        echo "WARNING: rd.stormblock.hostnqn=$HOSTNQN, but the firmware attached as $FW_NQN - using $FW_NQN"
    fi
    HOSTNQN="$FW_NQN"
fi
# Whether this boot's identity is a guess: SMBIOS read here, not a name the
# firmware or the operator gave. A guess may claim an image to boot - there
# is nothing better to boot - but never installs over a disk that carries a
# slab: a wrong guess there is another machine's release laid over this one's.
identity_guessed() {
    [ "$BOOTTAG_FROM" = smbios ] && [ "${TRUST_SMBIOS:-}" != 1 ]
}
# --- END boot identity

# --- BEGIN install config read (covered by tests/initramfs-install-config.sh)
# The node's install-config.yaml, from the boot media (#275, stormbootx#79,
# stormcos#82). storminstall writes it on the ISO's ESP; stormbootx hands it
# down in volatile EFI variables under STORMBOOT_GUID:
#
#   StormBootInstallConfig          v1:<length>:<chunks>:<sha256, hex>
#   StormBootInstallConfig0..N-1    the bytes, 768 per chunk
#
# The header is set last, so no header means nothing was handed down. The
# file is used only when its length and digest match the header, staged in
# RAM (0600) until /state is mounted (below), and every variable is deleted
# now whatever came of it: efivarfs files are world-readable, and this one
# carries pullSecret and apiToken. Its content is never printed.
INSTALL_CONFIG_STAGED=""
install_config_forget() { # delete every StormBootInstallConfig variable
    for _icf in "$EFIVARS"/StormBootInstallConfig*-"$STORMBOOT_GUID"; do
        [ -e "$_icf" ] || continue
        chattr -i "$_icf" 2>/dev/null
        rm -f "$_icf" 2>/dev/null
    done
}
install_config_read() {
    _ich=$(efi_value StormBootInstallConfig 2>/dev/null)
    if [ -z "$_ich" ]; then
        # Set but not a header this reads (efi_value refused it): its chunks
        # still carry secrets.
        if [ -e "$EFIVARS/StormBootInstallConfig-$STORMBOOT_GUID" ]; then
            echo "install-config: the firmware's header is not one this initramfs reads - ignored"
            install_config_forget
        fi
        return 0
    fi
    _icv=$(printf '%s' "$_ich" | cut -d: -f1)
    _icl=$(printf '%s' "$_ich" | cut -d: -f2)
    _icn=$(printf '%s' "$_ich" | cut -d: -f3)
    _ics=$(printf '%s' "$_ich" | cut -d: -f4)
    case "$_icl" in ''|*[!0-9]*) _icv=bad ;; esac
    case "$_icn" in ''|*[!0-9]*) _icv=bad ;; esac
    case "$_ics" in *[!0-9a-f]*) _icv=bad ;; esac
    if [ "$_icv" != v1 ] || [ "${#_ics}" -ne 64 ] || [ "$_icn" -lt 1 ] || [ "$_icn" -gt 1024 ] \
       || [ "$(printf '%s' "$_ich" | tr -cd ':' | wc -c)" -ne 3 ]; then
        echo "install-config: the firmware's header is not one this initramfs reads - ignored"
        install_config_forget
        return 0
    fi
    _ico="${STORM_RUN:-/run/stormblock}/install-config.yaml"
    mkdir -p "${_ico%/*}"
    rm -f "$_ico"
    ( umask 077; : > "$_ico" )
    _ici=0
    while [ "$_ici" -lt "$_icn" ]; do
        _icc="$EFIVARS/StormBootInstallConfig$_ici-$STORMBOOT_GUID"
        if [ ! -r "$_icc" ]; then
            echo "install-config: chunk $_ici of $_icn is missing - not used"
            rm -f "$_ico"
            install_config_forget
            return 0
        fi
        tail -c +5 "$_icc" >> "$_ico"
        _ici=$((_ici + 1))
    done
    _icg=$(wc -c < "$_ico" | tr -d ' ')
    _icd=$(sha256sum "$_ico" | cut -d' ' -f1)
    if [ "$_icg" != "$_icl" ] || [ "$_icd" != "$_ics" ]; then
        echo "install-config: $_icg byte(s) with sha256 $_icd, but the firmware said $_icl and $_ics - not used"
        rm -f "$_ico"
        install_config_forget
        return 0
    fi
    INSTALL_CONFIG_STAGED="$_ico"
    echo "install-config: $_icl bytes from the boot media, sha256 $_ics (verified)"
    install_config_forget
}
install_config_read
# Which install-config this boot takes (#459): the boot media's when it
# handed one down, else forge's, which boot-claim staged from this host's
# claim (`install_config`), else none. Media first, as stormcos#604 asks.
INSTALL_CONFIG_FORGE="${STORM_RUN:-/run/stormblock}/install-config.forge.yaml"
install_config_source() {
    if [ -n "${INSTALL_CONFIG_STAGED:-}" ] && [ -f "$INSTALL_CONFIG_STAGED" ]; then
        echo media
    elif [ -f "$INSTALL_CONFIG_FORGE" ]; then
        echo forge
    else
        echo none
    fi
}
# --- END install config read

# --- BEGIN diagnostic mode (covered by tests/initramfs-boot-hook.sh)
# The diagnostic boot (#629; owner, 2026-11-16: "can you get the stormcos
# that can boot just on nvme over tcp but not do flow over. So we can do
# drive diagnostics without install/flow over. A install config could select
# that."). The install-config's top-level `mode: diagnostic` boots the
# claimed image as a full node and touches no local drive: no layout, no
# flow-over, no node-data set served, no reboot to local. The install ticket
# is moved aside (`install.json.diagnostic`), so nothing after reads this boot
# as an install; `storage:`, `system_drive` and the wipe word are not acted
# on (ASSIMILATE=off, below). The boot's install-config is the one
# install_config_source names: the media's, read before any drive is looked
# at, else forge's, read once the claim has staged it. Only this key is read
# (#275). A value this initramfs does not know is taken as diagnostic, the
# side that writes nothing, and said. `${STORM_RUN}/mode` tells the node.
DIAGNOSTIC=""
OFF_WHY="rd.stormblock.assimilate=off"
mode_of() { # install-config -> the value of its top-level mode
    awk -v q="'" '/^mode:/ {
        v = $0; sub(/^mode:[ \t]*/, "", v); sub(/[ \t]+#.*$/, "", v); sub(/^#.*$/, "", v); sub(/[ \t]+$/, "", v)
        if (v ~ /^".*"$/ || v ~ ("^" q ".*" q "$")) v = substr(v, 2, length(v) - 2)
        print v; exit }' "$1" 2>/dev/null
}
diag_read() { # -> 0 when this is a diagnostic boot
    if [ -z "$DIAGNOSTIC" ]; then
        case "$(install_config_source)" in
        media) _dmf="$INSTALL_CONFIG_STAGED" ;;
        forge) _dmf="$INSTALL_CONFIG_FORGE" ;;
        *) return 1 ;;
        esac
        _dm=$(mode_of "$_dmf")
        case "$_dm" in
        ''|install) return 1 ;;
        diagnostic) echo "DIAGNOSTIC BOOT: mode: diagnostic in the install-config (${_dmf##*/}, #629)" ;;
        *) echo "DIAGNOSTIC BOOT: mode: '$_dm' in the install-config (${_dmf##*/}) is none this initramfs knows"
           echo "  (diagnostic, install): taken as diagnostic, the side that touches no drive (#629)" ;;
        esac
        DIAGNOSTIC=1
        OFF_WHY="mode: diagnostic"
        echo "  the claimed image boots as a full node and no local drive is touched: no layout,"
        echo "  no flow-over, no reboot to local; storage:, system_drive and the wipe word are not acted on."
        echo "  To install, clear the mode and boot again."
        mkdir -p "${STORM_RUN:-/run/stormblock}"
        echo diagnostic > "${STORM_RUN:-/run/stormblock}/mode"
    fi
    _dmt="${STORM_INSTALL_TICKET:-/run/stormblock/install.json}"
    if [ -e "$_dmt" ]; then
        mv -f "$_dmt" "$_dmt.diagnostic" 2>/dev/null || rm -f "$_dmt"
        echo "  DIAGNOSTIC: the appliance's install ticket is set aside: no install this boot (#629)"
    fi
    return 0
}
diag_read || :
# --- END diagnostic mode

# --- BEGIN mount list (covered by tests/initramfs-mounts.sh)
# Which volumes this init mounts, and where (#262).
#
# This used to be the command line alone, `rd.stormblock.mount=<vol>:<path>,…`:
# one word of ~1.8 KB on a line x86 caps at 2048 bytes. Past the cap the EFI
# stub truncates and boots anyway, and 11.68 came up with nothing mounted at
# all (stormcos#236). So the list lives with the release, in its root volume:
#
#   /etc/stormblock/mounts      one `<vol>:<path>` per line, `#` comments
#
# read out of the slab with `stormblock slab cat` before anything is exported
# - nothing is attached to read it. `rd.stormblock.mount=` still works, and
# wins when it is there: an older image carries its list nowhere else.
MOUNTS_CMDLINE="$MOUNTS"
MOUNTS_FROM=""
mounts_from() { # slab [partner drive, #402] -> MOUNTS (comma-separated) and MOUNTS_FROM
    MOUNTS="$MOUNTS_CMDLINE"
    if [ -n "$MOUNTS" ]; then
        MOUNTS_FROM="the command line"
        return 0
    fi
    MOUNTS_FROM=""
    MOUNTS_ERR=""
    if [ -z "${1:-}" ]; then
        MOUNTS_ERR="no slab to read it from"
        return 0
    fi
    _ml_out="${STORM_RUN:-/run/stormblock}/mounts.list"
    mkdir -p "${_ml_out%/*}" 2>/dev/null
    rm -f "$_ml_out"
    # A disk whose flow-over was cut short holds part of the root volume;
    # the rest is on the clone this boot resumes from (#427): `slab cat`
    # opens both when STORMBLOCK_RESUME_SOURCE names it, as boot-local does.
    _ml_said=$("${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab cat --slab "$1" ${2:+--slab "$2"} \
            --volume "${VOLUME:-stormpump}" --out "$_ml_out" /etc/stormblock/mounts 2>&1)
    _ml_rc=$?
    if [ "$_ml_rc" = 0 ] && [ -r "$_ml_out" ]; then
        MOUNTS=$(sed -e 's/#.*//' -e 's/[[:space:]]//g' "$_ml_out" | grep -v '^$' | tr '\n' ',' | sed 's/,$//')
        MOUNTS_FROM="/etc/stormblock/mounts in ${VOLUME:-stormpump}"
    elif [ "$_ml_rc" = 1 ]; then
        MOUNTS_ERR="no /etc/stormblock/mounts in ${VOLUME:-stormpump}"
    else
        # Not "none": the list was not read (#427). On the Dell a cut-short
        # disk answered this, and the boot went on with nothing mounted.
        MOUNTS_ERR="could not be read from $1: $(printf '%s\n' "$_ml_said" | grep -v '^$' | tail -1)"
    fi
    return 0
}

# Optional entries (#288, stormcos#208): `?<vol>:<path>`.
#
# One stormpump golden serves every flavor of a release (cilium, flowsdn), so
# its list names volumes a given release does not carry. A plain entry is
# required, as before: missing, the disk cannot boot this node (the probe) and
# the engine dies on "volume not found". A `?` entry is mounted when the slab
# has the volume and left out when it does not - before the ublk numbers are
# handed out, so the devices and the mount points stay in step.
#
# Which volumes the slab has comes from `slab volumes`, read once and only
# when the list has a `?` in it. A slab that cannot say (no metadata on it,
# unreadable) leaves its optional entries out too, and says so: a mount left
# out costs one service, a volume asked for and not there costs the boot.
slab_has_volume() { # listing name
    printf '%s\n' "$1" | grep -qE ": volume $2 | $2\$"
}
MOUNTS_SKIPPED=""
mounts_optional() { # slab [partner drive]; MOUNTS -> MOUNTS without `?`, MOUNTS_SKIPPED
    MOUNTS_SKIPPED=""
    case ",$MOUNTS" in *",?"*) ;; *) return 0 ;; esac
    _mo_vols=""
    _mo_why=""
    if [ -n "${1:-}" ]; then
        _mo_vols=$("${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab volumes "$1" ${2:-} 2>/dev/null)
    fi
    if ! printf '%s\n' "$_mo_vols" | grep -q ': volume '; then
        _mo_why="${1:-no slab} cannot list its volumes"
    fi
    _mo_keep=""
    OIFS_MO=$IFS; IFS=,
    for _mo_e in $MOUNTS; do
        IFS=$OIFS_MO
        case "$_mo_e" in
        \?*)
            _mo_e="${_mo_e#?}"
            _mo_n="${_mo_e%%:*}"
            if [ -z "$_mo_why" ] && slab_has_volume "$_mo_vols" "$_mo_n"; then
                _mo_keep="$_mo_keep${_mo_keep:+,}$_mo_e"
            else
                MOUNTS_SKIPPED="$MOUNTS_SKIPPED${MOUNTS_SKIPPED:+,}$_mo_e"
                if [ -n "$_mo_why" ]; then
                    echo "  optional, left out: $_mo_n (${_mo_e#*:}): $_mo_why"
                else
                    echo "  optional, not in this release: $_mo_n (${_mo_e#*:})"
                fi
            fi
            ;;
        *) _mo_keep="$_mo_keep${_mo_keep:+,}$_mo_e" ;;
        esac
        IFS=,
    done
    IFS=$OIFS_MO
    MOUNTS="$_mo_keep"
    return 0
}

# What release a disk holds, for a message (#294): its root volume's
# os-release, read with nothing attached. "unknown" when it does not say.
disk_release() { # slab
    _dr="${STORM_RUN:-/run}/stormblock-disk-os-release"
    if "${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab cat --slab "$1" \
           --volume "${VOLUME:-stormpump}" --out "$_dr" /etc/os-release >/dev/null 2>&1 \
       && [ -s "$_dr" ]; then
        _rel=$(sed -n 's/^PRETTY_NAME="\{0,1\}\([^"]*\)"\{0,1\}$/\1/p' "$_dr" | head -1)
        [ -n "$_rel" ] || _rel=$(sed -n 's/^VERSION_ID="\{0,1\}\([^"]*\)"\{0,1\}$/\1/p' "$_dr" | head -1)
        rm -f "$_dr"
        printf '%s\n' "${_rel:-unknown (its os-release names none)}"
    else
        echo "unknown (no /etc/os-release in its '${VOLUME:-stormpump}' volume)"
    fi
}
# --- END mount list

# Local-slab boot (stormcos) when a slab is named on the cmdline, or when the
# initramfs carries a boot.toml handoff and no iSCSI portal was given.
#
# iSCSI is the mode that has to be *asked for*, because it needs a portal, an
# IQN and a layout and none of those can be discovered. Everything else is a
# stormblock boot.
#
# This used to require a slab or an appliance named on the command line, and
# defaulted to iSCSI when neither was there. Both are discovered now — the
# slab from the local disk, the appliance from DHCP — and discovery runs
# *after* this point, so an image that names neither chose iSCSI, failed
# validation for want of a portal, and never reached the code that would have
# found what it needed.
BOOT_MODE="local"
if [ -n "$PORTAL" ] && [ -z "$SLAB" ] && [ -z "$BOOTHOST" ]; then
    BOOT_MODE="iscsi"
fi
if [ -n "$SLAB" ]; then
    BOOT_MODE="local"
elif [ -n "$BOOTHOST" ]; then
    # Same path as a local slab from here on: only *where the slab is* differs,
    # and stormblock opens a fabric URI wherever it opens a device path. The
    # claim itself has to wait for the network, so it happens after that is up.
    BOOT_MODE="local"
elif [ -z "$PORTAL" ] && [ -f /etc/stormblock/boot.toml ] && [ -f /etc/stormblock/slab ]; then
    # /etc/stormblock/slab: one line naming the slab device/file
    SLAB=$(cat /etc/stormblock/slab)
    BOOT_MODE="local"
fi

# Validate required parameters
if [ "$BOOT_MODE" = "iscsi" ] && { [ -z "$PORTAL" ] || [ -z "$IQN" ] || [ -z "$LAYOUT" ]; }; then
    echo "FATAL: Missing required kernel parameters:"
    echo "  rd.stormblock.portal=$PORTAL"
    echo "  rd.stormblock.iqn=$IQN"
    echo "  rd.stormblock.layout=$LAYOUT"
    echo "  (or rd.stormblock.slab=<dev> for local-slab boot)"
    rescue_shell
fi

echo "StormBlock LinuxBoot init ($BOOT_MODE)"

# Where the boot time goes.
#
# A number nobody can break down is a number nobody can improve. Each stage
# prints what it cost and where it sits in the boot, from /proc/uptime — which
# starts at kernel entry, so the first stamp also says what firmware and the
# kernel spent before this script existed.
#
# Permanent, not instrumentation added for one investigation: the cost of a
# boot changes when a driver is added or a golden grows, and the only way that
# is noticed is if every boot says so.
T_LAST=0
stamp() {
    read -r up _ < /proc/uptime
    echo "  [+$(awk -v a="$up" -v b="$T_LAST" 'BEGIN{printf "%.1f", a-b}')s | ${up}s] $*"
    T_LAST="$up"
}
stamp "kernel handed over (firmware + kernel init before this)"
if [ "$BOOT_MODE" = "local" ]; then
    echo "  Slab:   $SLAB"
    [ -n "$META" ] && echo "  Meta:   $META"
    [ -n "$VOLUME" ] && echo "  Volume: $VOLUME"
else
    echo "  Portal: $PORTAL:$PORT"
    echo "  IQN:    $IQN"
    echo "  Layout: $LAYOUT"
fi

# Find the hardware.
#
# Two mechanisms, deliberately, because they fail differently. The walk is
# deterministic and needs no daemon: every device names the driver it wants in
# its modalias, and kmod resolves that through modules.alias — verified to
# turn `virtio:d00000001v00001AF4` into net_failover + virtio_net. It repeats
# until nothing new loads, because a bus driver creates the devices behind it
# and one sweep finds the bridge and misses what is across it.
#
# udev runs after, for what rules do beyond loading modules and for anything
# the walk did not reach. Its errors are *not* hidden: a daemon that fails to
# start silently is how this came to load nothing at all while reporting
# success.
echo "Discovering hardware..."
MODTREE=""
for d in /lib/modules/*/; do
    [ -f "$d/modules.dep" ] && MODTREE="$d"
done
LOADED=0
if [ -n "$MODTREE" ]; then
    PASS=0
    BEFORE=$(lsmod 2>/dev/null | tail -n +2 | wc -l)
    NOW_BEFORE="$BEFORE"
    while [ $PASS -lt 5 ]; do
        PASS=$((PASS + 1))
        for ma in /sys/bus/*/devices/*/modalias; do
            [ -f "$ma" ] || continue
            modprobe -q "$(cat "$ma")" 2>/dev/null || true
        done
        AFTER=$(lsmod 2>/dev/null | tail -n +2 | wc -l)
        LOADED=$((AFTER - BEFORE))
        # Stop when a pass loads nothing new.
        #
        # The previous test counted modprobe *successes*, and modprobe succeeds
        # for a module that is already loaded — so every pass "found" something
        # and the loop always ran its full five, sleeping a second between each.
        # Four seconds of a thirteen-second initramfs, spent asking for drivers
        # that were already there. The count of loaded modules is the honest
        # measure of whether another pass is worth taking.
        [ "$AFTER" -eq "$NOW_BEFORE" ] && break
        NOW_BEFORE="$AFTER"
        [ $PASS -ge 5 ] && break
        sleep 1
    done
    echo "  $LOADED driver(s) loaded in $PASS pass(es)"
    stamp "drivers discovered"

    # A module the kernel *rejected* is not a module that failed to match, and
    # the difference matters: the first means the driver is here and broken,
    # the second means this machine does not need it. modprobe reports both the
    # same way, so ask the kernel instead. This is how a missing dependency
    # announced itself for a whole boot while discovery reported success.
    REJECTED="$(dmesg 2>/dev/null | grep -c 'Unknown symbol' || true)"
    if [ "${REJECTED:-0}" -gt 0 ]; then
        echo "  WARNING: the kernel rejected $REJECTED module load(s) on unresolved"
        echo "           symbols - a driver is present but its dependency is not:"
        dmesg | grep 'Unknown symbol' | sed 's/^/    /' | head -5
    fi
else
    echo "  WARNING: no module tree found under /lib/modules"
fi

mkdir -p /run/udev
# `-x` is not enough: udevadm is dynamically linked, and a copy made without
# its libraries is executable and still fails as "udevadm: not found". That
# happened here — udevd started, every udevadm call failed, and nothing could
# trigger, settle or *stop* it. A udevd that cannot be controlled is worse than
# no udevd, so this asks it to run before relying on it.
if [ -x /usr/lib/systemd/systemd-udevd ] && udevadm --version >/dev/null 2>&1; then
    /usr/lib/systemd/systemd-udevd --daemon
    udevadm trigger --type=subsystems --action=add
    udevadm trigger --type=devices --action=add
    # A settle that ends on its timeout leaves devices udev had not reached
    # yet, and said nothing (#89): say so.
    if udevadm settle --timeout=30; then
        echo "  udev settled; $(lsmod 2>/dev/null | tail -n +2 | wc -l) module(s) now loaded"
    else
        echo "  WARNING: udev did not settle within 30 s - devices it had not reached may be left without a driver (#89)"
    fi
    stamp "udev settled"
else
    echo "  udev not present in this image"
fi

# --- BEGIN protocol halves (covered by tests/initramfs-netdev.sh)
# The network half of a driver that comes in two (#250).
#
# The walk above loads what a device's modalias names, and for most NICs that
# is the whole driver. Not for the ConnectX-3: its PCI ID (15b3:1003) names
# `mlx4_core`, and the Ethernet ports are `mlx4_en`, which matches only
# `auxiliary:mlx4_core.eth` - a device mlx4_core creates at the *end* of a
# probe that talks to the card's firmware for seconds. By then the walk has
# had a pass that loaded nothing new and stopped, so the X9 blades booted with
# the Intel port alone while stormbootx had just DHCP'd over the Mellanox.
#
# So: core loaded -> its network half, asked for by name. Checked against the
# 6.17 modules: mlx5_core, qede, bnxt_en, ice and i40e each carry their own
# netdev or match a PCI ID, so mlx4 is the one pair today. Loading the half
# before the core's devices exist is fine: it binds them when they appear.
PROTO_HALVES="${STORM_PROTO_HALVES:-mlx4_core:mlx4_en}"
SYS_MODULE="${STORM_SYS_MODULE:-/sys/module}"
MODPROBE="${STORM_MODPROBE:-modprobe}"
for pair in $PROTO_HALVES; do
    core="${pair%%:*}"; half="${pair#*:}"
    [ -d "$SYS_MODULE/$core" ] || continue
    [ -d "$SYS_MODULE/$half" ] && continue
    if $MODPROBE -q "$half" 2>/dev/null; then
        echo "  $half loaded: the network half of $core"
    else
        echo "  WARNING: $core is loaded but $half would not load - its ports will not appear"
    fi
done
# --- END protocol halves

# --- BEGIN unbound controllers (covered by tests/initramfs-unbound.sh)
# Every PCI storage (01xx) or network (02xx) function left with no driver,
# found, given a second chance, and named (#89). On a Dell with a SAS3008 and
# a BCM5720, mpt3sas and tg3 were in the image, their dependencies met, and
# neither bound: the HBA's disks and both onboard ports did not exist, and
# nothing said so - it read as cabling, or as a machine that cannot netboot.
# A second chance: the module the function's modalias names is loaded, and
# the kernel asked to match it again (drivers_probe), which binds a driver
# that loaded after the device was announced. Still nothing is a WARNING
# with the reason: no module in this image matches, or one matches and is
# loaded and did not take it (a failed probe: the kernel's last word on the
# device follows). Runs on every boot, whatever the boot mode.
UB_PCI="${STORM_PCI_SYSFS:-/sys/bus/pci/devices}"
UB_PROBE="${STORM_PCI_PROBE:-/sys/bus/pci/drivers_probe}"
UB_MODULES="${STORM_MODULE_SYSFS:-/sys/module}"
UB_WAIT="${STORM_UNBOUND_WAIT:-2}"
unbound_functions() { # -> "bdf class" per storage/network function with no driver
    for _d in "$UB_PCI"/*; do
        _cls=$(cat "$_d/class" 2>/dev/null)
        case "$_cls" in 0x01*|0x02*) ;; *) continue ;; esac
        [ -e "$_d/driver" ] && continue
        echo "${_d##*/} $_cls"
    done
}
UNBOUND=$(unbound_functions)
if [ -n "$UNBOUND" ]; then
    echo "$UNBOUND" | while read -r _b _cls; do
        _ma=$(cat "$UB_PCI/$_b/modalias" 2>/dev/null)
        [ -n "$_ma" ] && ${MODPROBE:-modprobe} -q "$_ma" 2>/dev/null
        echo "$_b" > "$UB_PROBE" 2>/dev/null
    done
    _uw=0
    while [ -n "$(unbound_functions)" ] && [ "$_uw" -lt "$UB_WAIT" ]; do
        sleep 1
        _uw=$((_uw + 1))
    done
    echo "$UNBOUND" | while read -r _b _cls; do
        _d="$UB_PCI/$_b"
        _id="$(cat "$_d/vendor" 2>/dev/null | sed 's/^0x//'):$(cat "$_d/device" 2>/dev/null | sed 's/^0x//')"
        case "$_cls" in 0x01*) _what=storage ;; *) _what=network ;; esac
        if [ -e "$_d/driver" ]; then
            echo "  $_what controller $_b [$_id]: bound to $(basename "$(readlink "$_d/driver")") on a second probe (#89)"
            continue
        fi
        _ma=$(cat "$_d/modalias" 2>/dev/null)
        _mods=$(${MODPROBE:-modprobe} -R "$_ma" 2>/dev/null | tr '\n' ' ' | sed 's/ *$//')
        if [ -z "$_mods" ]; then
            echo "WARNING: $_what controller $_b [$_id] (class $_cls) has no driver: no module in this image matches it (#89)"
            continue
        fi
        _loaded=""
        for _m in $_mods; do
            [ -d "$UB_MODULES/$_m" ] && _loaded="$_loaded${_loaded:+ }$_m"
        done
        if [ -n "$_loaded" ]; then
            echo "WARNING: $_what controller $_b [$_id] (class $_cls) has no driver: $_loaded is loaded and did not take it - its probe failed (#89)"
            dmesg 2>/dev/null | grep -F "$_b" | tail -3 | sed 's/^/    /'
        else
            echo "WARNING: $_what controller $_b [$_id] (class $_cls) has no driver: $_mods would match and did not load (#89)"
        fi
    done
fi
# --- END unbound controllers

# The ones no device announces: filesystems, the block driver this image
# exports its root through, and sg: the door to a SCSI drive sd gave no
# block device (an unformatted drive, #595), which storage: formats.
for m in ublk_drv erofs overlay ext4 xfs vfat sg; do
    modprobe -q "$m" 2>/dev/null || true
done

if [ ! -c /dev/ublk-control ]; then
    echo "WARNING: /dev/ublk-control not found - ublk_drv may not be loaded"
fi

# RHEL10 ships kernel.io_uring_disabled=2 (hardening); ublk IS io_uring,
# so re-enable it before starting the server (#14). Installed nodes must
# also persist this via /etc/sysctl.d/ — see systemd/95-stormblock-iouring.conf.
if [ -e /proc/sys/kernel/io_uring_disabled ]; then
    echo 0 > /proc/sys/kernel/io_uring_disabled
fi

# Network setup.
#
# An iSCSI boot cannot proceed without it — the root is across it. A local boot
# does not *need* it to reach its root, which is why this used to be skipped
# entirely; but the node it hands over to does. Nothing after switch_root
# configures an interface: stormpump is PID 1 and starts containers, and a
# container on host networking inherits whatever the host has, which was
# nothing. The symptom is every service coming up healthy and unreachable —
# "Network unreachable" from a registry talking to an engine one process away.
#
# So a local boot brings the network up too, when the command line asks for it
# with `ip=dhcp` or `ip=<addr>::<gw>:<mask>::<iface>:none`. Without `ip=` it
# stays as it was: loopback only, and nothing waits on DHCP that did not ask.
if [ "$BOOT_MODE" = "local" ] && [ -z "$IP_CONF" ] && [ -z "$BOOTHOST" ]; then
    # No network asked for. Load ublk and jump straight to the local attach.
    ip link set lo up 2>/dev/null || true
    :
else
echo "Configuring network..."
ip link set lo up
# The instance metadata address.
#
# 169.254.169.254 is where every cloud image asks who it is — cloud-init,
# Afterburn and tinycloudinit all probe it before anything else — and it has
# to exist before the service that answers can bind it.
#
# On loopback, not on a NIC. The address is link-local and identical on every
# cloud by design, so putting it on an interface would answer for it on that
# segment, for machines this node does not run. Guests reach it because the
# node routes to its own loopback.
ip addr add 169.254.169.254/32 dev lo 2>/dev/null || true

# --- BEGIN early ports (covered by tests/initramfs-early-ports.sh)
# Every physical port up now, before the node state read and the storage
# inventory (#545): an X9's switch forwards ~3.5 s after a port comes up, and
# that wait was in DHCP's time (five discovers) when the ports went up only
# at the uplink selection.
#
# A port still down is raised to PORT_MTU (9000) first. A down port takes a
# new MTU without a reset; an up mlx4 port resets its link for one, and a
# 9000 lease applied after DHCP did exactly that on server8, right before the
# DNS name lookup: three lost answers (3 s) and the node named after its MAC.
# The port's own MTU is kept in PORT_MTU_RUN/<port>: the bridge is pinned to
# it until a lease or [network] says otherwise, and an address put on the
# port itself (no bridge, a path NIC whose lease names no MTU) puts it back.
# A port above its bridge sends nothing larger than the bridge does.
# Not with a bond: enslaving sets a slave to the bond's MTU, a reset of its own.
PORT_MTU="${PORT_MTU:-9000}"
PORT_MTU_RUN="${STORM_PORT_MTU_RUN:-/run/stormblock-port-mtu}"
early_ports() {
    _es="${STORM_SYSFS:-/sys}/class/net"
    _eu=""; _er=""
    for _ed in "$_es"/*; do
        _en=${_ed##*/}
        [ "$_en" = lo ] && continue
        [ -e "$_ed/device" ] || continue
        case "$PORT_MTU" in ''|off|*[!0-9]*) ;; *)
            if [ "${BOND_MODE:-off}" = off ]; then
                _em=$(cat "$_ed/mtu" 2>/dev/null)
                _ef=$(cat "$_ed/flags" 2>/dev/null)
                case "$_ef" in 0x*) ;; *) _ef=0x1 ;; esac
                case "$_em" in ''|*[!0-9]*) ;; *)
                    if [ "$_em" -lt "$PORT_MTU" ] && [ $(( $_ef & 1 )) -eq 0 ] \
                       && ip link set "$_en" mtu "$PORT_MTU" 2>/dev/null; then
                        mkdir -p "$PORT_MTU_RUN" 2>/dev/null
                        echo "$_em" > "$PORT_MTU_RUN/$_en" 2>/dev/null
                        _er="$_er $_en"
                    fi ;;
                esac
            fi ;;
        esac
        ip link set "$_en" up 2>/dev/null && _eu="$_eu $_en"
    done
    [ -n "$_eu" ] && echo "  ports up:$_eu (the switch's wait runs beside the rest, #545)"
    [ -n "$_er" ] && echo "  mtu $PORT_MTU on$_er while down: a jumbo lease resets no link; each holds its own MTU on the bridge until a lease or [network] gives one (#545)"
    return 0
}
# A port's own MTU, from before early_ports raised it; nothing if it did not.
port_mtu_own() { cat "$PORT_MTU_RUN/$1" 2>/dev/null; }
# An address goes on the port itself: back to its own MTU.
port_mtu_restore() {
    _pm=$(port_mtu_own "$1")
    [ -n "$_pm" ] || return 0
    rm -f "$PORT_MTU_RUN/$1"
    ip link set "$1" mtu "$_pm" 2>/dev/null && echo "  mtu $_pm back on $1: the address is on the port itself"
    return 0
}
early_ports
# --- END early ports

# Pick an uplink: carrier first, then speed.
#
# This used to take the first non-loopback interface. "First" is a kernel
# enumeration order, not a statement about which port has a cable in it. On a
# Dell R230 booting over NVMe/TCP it picked eth0 of a two-port Mellanox while
# the cable was in eth1, bridged the dead port, and sat in DHCP for four
# minutes with nothing on the console (stormpump#17). stormbootx, one stage
# earlier and with no drivers at all, had already enumerated the same four
# NICs, filtered to link up, and confirmed one answered before committing.
# Running after Linux has enumerated the same hardware, this should not know
# less than the firmware did.
#
# Carrier cannot be read from a down interface, so every candidate is brought
# up first and the link is given time to negotiate. That wait is not a fixed
# sleep: it ends as soon as anything reports carrier, so a machine whose link
# is already up does not pay for one that is slow.
# --- BEGIN netdev wait (covered by tests/initramfs-netdev.sh)
# Every NIC a driver took has to be a network interface before the ports are
# counted (#250). A driver can bind a PCI function and make its netdev
# seconds later - mlx4_en's ports appear only once mlx4_core has finished
# with the card's firmware - and the uplink selection below enumerates once.
# So wait, bounded, until every network-class PCI function with a driver has
# a netdev under it, walking the auxiliary bus's modaliases each second for a
# split driver whose device came late. A function that never gets one is
# named: a ConnectX-3 port set to InfiniBand is one, and says why the wait
# took its full length.
PCI_SYSFS="${STORM_PCI_SYSFS:-/sys/bus/pci/devices}"
AUX_SYSFS="${STORM_AUX_SYSFS:-/sys/bus/auxiliary/devices}"
NETDEV_WAIT="${STORM_NETDEV_WAIT:-15}"
netdev_missing() {
    for _d in "$PCI_SYSFS"/*; do
        case "$(cat "$_d/class" 2>/dev/null)" in 0x02*) ;; *) continue ;; esac
        [ -e "$_d/driver" ] || continue
        # Its interface is under the function (`net/eth0`), or one level
        # down for a driver that makes a device of its own: virtio-pci's
        # `virtio0/net/eth0` (#414: every pve boot waited 15 s for it).
        _has=""
        for _n in "$_d"/net "$_d"/*/net; do
            [ -n "$(ls "$_n" 2>/dev/null)" ] && _has=1 && break
        done
        [ -n "$_has" ] && continue
        printf '%s ' "$(basename "$_d")"
    done
}
nd_waited=0
MISSING_NET=$(netdev_missing)
while [ -n "$MISSING_NET" ] && [ "$nd_waited" -lt "$NETDEV_WAIT" ]; do
    [ "$nd_waited" -eq 0 ] && echo "  waiting for the network interfaces of: $MISSING_NET"
    for _ma in "$AUX_SYSFS"/*/modalias; do
        [ -f "$_ma" ] && ${MODPROBE:-modprobe} -q "$(cat "$_ma")" 2>/dev/null
    done
    sleep 1
    nd_waited=$((nd_waited + 1))
    MISSING_NET=$(netdev_missing)
done
if [ -n "$MISSING_NET" ]; then
    echo "  WARNING: no network interface after ${nd_waited}s for: $MISSING_NET"
    for _d in $MISSING_NET; do
        echo "    $_d driver $(basename "$(readlink "$PCI_SYSFS/$_d/driver" 2>/dev/null)") $(cat "$PCI_SYSFS/$_d/modalias" 2>/dev/null)"
    done
elif [ "$nd_waited" -gt 0 ]; then
    echo "  every network port is an interface after ${nd_waited}s"
fi
# --- END netdev wait

# --- BEGIN shelves (covered by tests/initramfs-boot-hook.sh, tests/initramfs-storage-inventory.sh)
# Every SES enclosure is a shelf (#347, owner): that is where a bay, a slot,
# the locate and fault LEDs and presence come from. A server has several,
# each its own shelf with its own id (the enclosure's logical id), position
# and bays:
#   internal  inside the chassis (a mid-plane, an M.2 carrier; a drive in no
#             enclosure at all is internal too)
#   front     the outward-facing hot-plug bays
#   rear      the back bays some models have
#   external  a JBOD or disk shelf on its own IOMs (the NetApp)
# Shelf membership is never a reason to refuse a drive. Position is: the
# system half may go on the machine's own shelves (internal, front, rear)
# with nothing named; an external shelf's drives only when named. How
# position is told:
#   - an enclosure not behind a SAS expander is the machine's own (the Dell
#     R230's front bays on its mpt3sas HBA);
#   - behind an expander it is external, unless its SES identity is a known
#     server backplane (Dell's `DP` `BP..` backplanes: the large front shelf
#     of a Dell with many bays). When in doubt, external (owner);
#   - an own shelf is rear or internal when its component or enclosure says
#     so, else front;
#   - a drive behind an expander with no enclosure at all is external.
shelf_clean() { tr -d '"\\' | tr '\000-\037' ' ' | sed 's/^ *//; s/ *$//'; }
shelf_of() { # /sys/block/X -> "id|position|bay|identity"
    _sb="$1"
    _sbpath=$(readlink -f "$_sb" 2>/dev/null)
    _comp=""
    for _se in "$_sb"/device/enclosure_device:*; do
        [ -e "$_se" ] && _comp="$_se"
    done
    if [ -z "$_comp" ]; then
        case "$_sbpath" in
        */expander-*) echo "-|external||" ;;
        *) echo "-|internal||" ;;
        esac
        return 0
    fi
    _bay="${_comp##*enclosure_device:}"
    _cdir=$(readlink -f "$_comp" 2>/dev/null)
    _edir=$(dirname "$_cdir")
    _eid=$(cat "$_edir/id" 2>/dev/null | shelf_clean)
    [ -n "$_eid" ] || _eid="${_edir##*/}"
    _ident="$(cat "$_edir/device/vendor" 2>/dev/null | shelf_clean) $(cat "$_edir/device/model" 2>/dev/null | shelf_clean)"
    _ident=$(printf '%s' "$_ident" | shelf_clean)
    _pos=""
    case "$_sbpath" in
    */expander-*)
        case "$_ident" in
        DP\ BP*|DELL\ BP*) ;;
        *) _pos=external ;;
        esac
        ;;
    esac
    if [ -z "$_pos" ]; then
        case "$_bay $_ident" in
        *[Rr]ear*|*REAR*) _pos=rear ;;
        *[Ii]nternal*|*INTERNAL*|*M.2*|*BOSS*) _pos=internal ;;
        *) _pos=front ;;
        esac
    fi
    echo "$_eid|$_pos|$_bay|$_ident"
}
shelf_json() { # /sys/block/X -> {"id": …, "position": …, "bay": …, "identity": …}
    _sj=$(shelf_of "$1")
    _sid=${_sj%%|*}; _sj=${_sj#*|}
    _spos=${_sj%%|*}; _sj=${_sj#*|}
    _sbay=${_sj%%|*}; _sident=${_sj#*|}
    printf '{"id": %s, "position": "%s", "bay": %s, "identity": %s}' \
        "$( [ "$_sid" = - ] && printf null || printf '"%s"' "$_sid")" "$_spos" \
        "$( [ -n "$_sbay" ] && printf '"%s"' "$_sbay" || printf null)" \
        "$( [ -n "$_sident" ] && printf '"%s"' "$_sident" || printf null)"
}
# --- END shelves

# --- BEGIN storage inventory (covered by tests/initramfs-storage-inventory.sh)
# What storage this machine has, said before anything decides about a disk
# (#345, owner: "a check during the boot, that we see if controller and drive
# is there"). Every PCI mass-storage controller (class 01xx: AHCI, SAS HBA or
# RAID, NVMe, virtio), its driver and whether one bound, and the drives under
# each. A controller with no driver is a WARNING naming its PCI id: its drives
# cannot be seen at all. A SAS/RAID/NVMe/SCSI controller whose driver bound
# and that shows no drive yet is waited for (bounded, STORM_STORAGE_WAIT, 30 s:
# SAS and expander discovery runs on after the driver loads), not skipped; a
# SAS/RAID controller's drive count must then hold still for
# STORM_STORAGE_SETTLE (5 s), and a drive the SAS layer already found is
# waited for up to STORM_STORAGE_PENDING_WAIT (90 s: a not-ready disk can
# take 30-90 s to spin up; #592, #595), every SAS/RAID host asked to scan
# again (STORM_STORAGE_RESCAN). The
# inventory goes into /run/stormblock/local-disk.json (`controllers`,
# `drives`), which the slab decision's verdict (#344) keeps, and from there
# into the engine's health for stormcentral to hold against what it knows the
# machine has (stormcentral#566).
INV_PCI="${STORM_PCI_SYS:-/sys/bus/pci/devices}"
INV_BLOCK="${STORM_INV_BLOCK:-/sys/block}"
INV_WAIT="${STORM_STORAGE_WAIT:-30}"
INV_REPORT="${STORM_LOCAL_DISK_REPORT:-/run/stormblock/local-disk.json}"
inv_clean() { tr -d '"\\' | tr '\000-\037' ' ' | sed 's/^ *//; s/ *$//'; }
inv_read() { [ -r "$1" ] && head -c 128 "$1" 2>/dev/null | inv_clean; }
inv_controllers() { # -> "pci class vendor:device driver|-" per controller
    for _c in "$INV_PCI"/*; do
        [ -r "$_c/class" ] || continue
        _cls=$(cat "$_c/class" 2>/dev/null)
        case "$_cls" in 0x01*) ;; *) continue ;; esac
        _drv=-
        [ -e "$_c/driver" ] && _drv=$(basename "$(readlink -f "$_c/driver")")
        _v=$(cat "$_c/vendor" 2>/dev/null); _d=$(cat "$_c/device" 2>/dev/null)
        echo "${_c##*/} $_cls ${_v#0x}:${_d#0x} $_drv"
    done
}
inv_disks() { # -> every whole disk a driver made
    for _b in "$INV_BLOCK"/*; do
        _n=${_b##*/}
        case "$_n" in loop*|ram*|zram*|ublkb*|nbd*|dm-*|md*|sr*|fd*) continue ;; esac
        [ -e "$_b/device" ] || continue
        echo "$_n"
    done
}
inv_disks_of() { # pci -> the disks under that controller
    for _n in $(inv_disks); do
        case "$(readlink -f "$INV_BLOCK/$_n")" in */"$1"/*) echo "$_n" ;; esac
    done
}
inv_waiting() { # -> bound SAS/RAID/NVMe/SCSI controllers with no drive yet
    inv_controllers | while read -r _p _cls _id _drv; do
        [ "$_drv" = - ] && continue
        case "$_cls" in 0x0100*|0x0104*|0x0107*|0x0108*) ;; *) continue ;; esac
        [ -n "$(inv_disks_of "$_p")" ] || echo "$_p"
    done
}
# A SAS HBA or RAID card finds its drives one by one after its driver loads
# (#592: forge1's mpt3sas showed 1 of 4 when the first one ended the wait).
# So the drive count of each such controller must also hold still for
# INV_SETTLE seconds, and a drive the SAS layer already knows (an end device
# with no SCSI target yet, or a disk-type SCSI device under an end device with
# no block device yet: sd is still spinning it up) is waited for up to
# INV_PENDING_WAIT seconds in all.
INV_SCSI="${STORM_INV_SCSI:-/sys/bus/scsi/devices}"
INV_SAS_END="${STORM_INV_SAS_END:-/sys/class/sas_end_device}"
INV_SETTLE="${STORM_STORAGE_SETTLE:-5}"
INV_PENDING_WAIT="${STORM_STORAGE_PENDING_WAIT:-90}"
inv_settling() { # -> bound SAS/RAID controllers (their drives arrive one by one)
    inv_controllers | while read -r _p _cls _id _drv; do
        [ "$_drv" = - ] && continue
        case "$_cls" in 0x0104*|0x0107*) echo "$_p" ;; esac
    done
}
inv_counts() { # -> "pci=N" for every bound SAS/RAID/NVMe/SCSI controller
    inv_controllers | while read -r _p _cls _id _drv; do
        [ "$_drv" = - ] && continue
        case "$_cls" in 0x0100*|0x0104*|0x0107*|0x0108*) ;; *) continue ;; esac
        echo "$_p=$(inv_disks_of "$_p" | wc -l | tr -d ' ')"
    done
}
inv_pending() { # -> "pci:what" for each drive the SAS layer knows and no block device shows yet
    for _e in "$INV_SAS_END"/end_device-*; do
        [ -e "$_e" ] || continue
        _ed=$(readlink -f "$_e")
        _ed=${_ed%/sas_end_device/*}
        _et=""
        for _t in "$_ed"/target*; do [ -e "$_t" ] && _et=1; done
        [ -n "$_et" ] && continue
        for _p in $(inv_settling); do
            case "$_ed" in */"$_p"/*) echo "$_p:${_ed##*/}" ;; esac
        done
    done
    for _s in "$INV_SCSI"/*:*:*:*; do
        [ -e "$_s" ] || continue
        [ "$(cat "$_s/type" 2>/dev/null)" = 0 ] || continue
        _sp=$(readlink -f "$_s")
        case "$_sp" in */end_device-*) ;; *) continue ;; esac
        _sb=""
        for _b in "$_s"/block/*; do [ -e "$_b" ] && _sb=1; done
        [ -n "$_sb" ] && continue
        for _p in $(inv_settling); do
            case "$_sp" in */"$_p"/*) echo "$_p:${_s##*/}" ;; esac
        done
    done
    for _p in $(inv_settling); do inv_hba_pending "$_p"; done
    # The drives the card itself lists that Linux has no SCSI device for
    # (#611: the card is the source of presence, Linux the second column).
    _cpend=$(inv_card pending)
    for _p in $(inv_settling); do echo "$_cpend" | grep "^$_p:" || true; done
}
# The card's own rows (#611, #595): `stormblock hba` reads the mpt card's
# MPI2 pages through /dev/mpt3ctl and matches each drive to Linux by SAS
# address. Nothing when there is no mpt card or no binary.
INV_HBA="${STORM_INV_HBA:-${STORM_STORMBLOCK:-/usr/sbin/stormblock} hba}"
inv_card() { $INV_HBA "$@" 2>/dev/null || true; }
inv_card_act() { $INV_HBA act "$@"; } # its exit code and stderr are the format's
inv_card_linkrate() { $INV_HBA linkrate "$@"; } # the link-rate policy (#642): its line on stdout
inv_card_readtest() { RUST_LOG=warn $INV_HBA read-test "$@"; } # the read test (#652): a line a step, `read-test …`; the CLI's INFO lines (StormBlock starting, no config file) are no storage warnings (#667)
inv_card_writecliff() { $INV_HBA write-cliff "$@"; } # the write cliff (#661): destructive, before a lay only
inv_card_ready() { $INV_HBA ready "$@"; } # one round after a format (#620): one line; 0 Linux has it, 2 ready on the card, 3 not ready
# A drive that answers and has no readable format (#595: forge1's three SAS
# drives, left by an interrupted format, answer NOT READY / medium format
# corrupted): a disk-type SCSI device with no block device, or one of 0
# bytes. It is a drive all the same: listed, and storage: formats it.
INV_SG="${STORM_INV_SG:-/sys/class/scsi_generic}"
inv_unready() { # -> "dev sysdir" per not-ready SCSI disk (sysdir/device is its SCSI device)
    for _s in "$INV_SCSI"/*:*:*:*; do
        [ -e "$_s" ] || continue
        [ "$(cat "$_s/type" 2>/dev/null)" = 0 ] || continue
        case "$(readlink -f "$_s")" in */usb*) continue ;; esac
        _ub=""
        for _b in "$_s"/block/*; do [ -e "$_b" ] && _ub=${_b##*/}; done
        if [ -n "$_ub" ]; then
            [ "$(cat "$INV_BLOCK/$_ub/removable" 2>/dev/null)" = 1 ] && continue
            [ "$(cat "$INV_BLOCK/$_ub/size" 2>/dev/null || echo 0)" -gt 0 ] && continue
            echo "/dev/$_ub $INV_BLOCK/$_ub"
        else
            _ug=""
            for _g in "$_s"/scsi_generic/sg*; do [ -e "$_g" ] && _ug=${_g##*/}; done
            if [ -n "$_ug" ]; then echo "/dev/$_ug $INV_SG/$_ug"; else echo "- $_s"; fi
        fi
    done
}
# The HBA's own view (#595, reopened: forge1's 12.86 install saw one drive of
# four and the console could not say whether the HBA saw the other three):
# every SAS phy of a controller, its negotiated link, the port it is in and
# what the SAS layer added there (end device and SAS address, its SCSI
# device, sd disk or sg node; or an expander). A host phy that has a link
# and no device is a drive the HBA links to and did not add: it is waited
# for like a pending drive, and named in the WARNING if it never comes.
INV_SAS_PHY="${STORM_INV_SAS_PHY:-/sys/class/sas_phy}"
INV_SAS_DEV="${STORM_INV_SAS_DEV:-/sys/class/sas_device}"
INV_DMESG="${STORM_INV_DMESG:-dmesg}"
inv_phys() { # pci -> "name rate|... devdir" per SAS phy under that controller
    for _ph in "$INV_SAS_PHY"/phy-*; do
        [ -e "$_ph" ] || continue
        _phd=$(readlink -f "$_ph")
        _phd=${_phd%/sas_phy/*}
        case "$_phd" in */"$1"/*) ;; *) continue ;; esac
        echo "${_ph##*/} $_phd"
    done
}
inv_phy_port() { # phy-devdir -> the port it is in, or nothing
    _pn=${1##*/}
    for _pp in "${1%/*}"/port-*; do
        [ -e "$_pp/$_pn" ] && { echo "$_pp"; return 0; }
    done
    return 0
}
inv_phy_linked() { # rate -> 0 when it names a link speed
    case "$1" in *Gbit*) return 0 ;; esac
    return 1
}
inv_phy_rate() { inv_read "$INV_SAS_PHY/$1/negotiated_linkrate"; }
inv_phy_what() { # port -> what the SAS layer added there, or nothing
    [ -n "$1" ] || return 0
    _pw=""
    for _pd in "$1"/end_device-* "$1"/expander-*; do
        [ -e "$_pd" ] || continue
        _pdn=${_pd##*/}
        _pa=$(inv_read "$INV_SAS_DEV/$_pdn/sas_address")
        _pw="$_pw${_pw:+; }$_pdn${_pa:+ sas $_pa}"
        case "$_pdn" in expander-*) continue ;; esac
        _ps=""
        for _sd in "$_pd"/target*/*:*:*:*; do
            [ -e "$_sd" ] || continue
            _psb=""; _psg=""
            for _b in "$_sd"/block/*; do [ -e "$_b" ] && _psb=${_b##*/}; done
            for _g in "$_sd"/scsi_generic/sg*; do [ -e "$_g" ] && _psg=${_g##*/}; done
            _ps="$_ps${_ps:+, }${_sd##*/}${_psb:+ $_psb}${_psg:+ $_psg}"
            [ -n "$_psb" ] || _ps="$_ps (no block device)"
        done
        _pw="$_pw, ${_ps:-no SCSI device}"
    done
    echo "$_pw"
}
inv_hba_pending() { # pci -> "pci:phy" per host phy with a link and no device
    inv_phys "$1" | while read -r _hn _hd; do
        case "${_hd%/*}" in */host[0-9]*) ;; *) continue ;; esac
        case "${_hd%/*}" in */expander-*|*/port-*) continue ;; esac
        inv_phy_linked "$(inv_phy_rate "$_hn")" || continue
        [ -n "$(inv_phy_what "$(inv_phy_port "$_hd")")" ] && continue
        echo "$1:$_hn"
    done
}
inv_hba_view() { # pci driver -> the HBA's view, on the console
    inv_card view --pci "$1" | inv_clean_lines | sed 's/^/    /'
    _hv=$(inv_phys "$1")
    [ -n "$_hv" ] || { echo "    hba: no SAS phy in sysfs (not a SAS transport driver, or its phys are not up)"; return 0; }
    _hp=0; _hl=0; _hdown=""
    _he=$(for _x in "$INV_SAS_DEV"/end_device-*; do [ -e "$_x" ] || continue; case "$(readlink -f "$_x")" in */"$1"/*) echo x ;; esac; done | wc -l | tr -d ' ')
    _hx=$(for _x in "$INV_SAS_DEV"/expander-*; do [ -e "$_x" ] || continue; case "$(readlink -f "$_x")" in */"$1"/*) echo x ;; esac; done | wc -l | tr -d ' ')
    _hlines=$(echo "$_hv" | while read -r _hn _hd; do
        _hr=$(inv_phy_rate "$_hn")
        if inv_phy_linked "$_hr"; then
            _hw=$(inv_phy_what "$(inv_phy_port "$_hd")")
            echo "L $_hn: $_hr, ${_hw:-linked, no device added (the HBA links to something it did not add)}"
        else
            echo "D $_hn ${_hr:-?}"
        fi
    done)
    _hp=$(echo "$_hv" | wc -l | tr -d ' ')
    _hl=$(echo "$_hlines" | grep -c '^L' || true)
    echo "    hba: $_hp phys, $_hl with a link, $_he end device(s), $_hx expander(s) (the SAS layer's view)"
    echo "$_hlines" | sed -n 's/^L /    hba: /p'
    _hdown=$(echo "$_hlines" | awk '$1 == "D" { n = $2; $1 = ""; $2 = ""; sub(/^ */, ""); s[$0] = s[$0] (s[$0] ? " " : "") n } END { for (k in s) print k ": " s[k] }')
    [ -n "$_hdown" ] && echo "$_hdown" | sed 's/^/    hba: no link, /'
    # The driver's own words about its devices: what it added and what it
    # refused (mpt3sas: access status, failure at add, device blocked).
    _hh=$(echo "$_hv" | sed -n 's#.*/host\([0-9][0-9]*\)/.*#\1#p' | sort -u)
    _hre="$2"
    for _x in $_hh; do _hre="$_hre|scsi $_x:|target$_x:|end_device-$_x:|expander-$_x:|port-$_x:"; done
    $INV_DMESG 2>/dev/null | grep -E "$_hre" \
        | grep -iE 'sas_addr|access status|failure|fail|not ready|blocked|removing|reject|timeout|fault|unsupported|hidden|spin' \
        | tail -n 40 | inv_clean_lines | sed 's/^/    hba-log: /'
    return 0
}
inv_clean_lines() { tr -d '"\\' | tr '\000-\011\013-\037' ' '; }
# Asking the HBA again (#595, owner: "It will not appear, at the linux level,
# because the drives are not ready!"). A drive that was not ready when the
# driver's own scan ran may never get a SCSI target unless someone asks: so
# every SAS/RAID host is asked to scan again once at the start (the user scan,
# `- - -` into its scsi_host's scan), and again every STORM_STORAGE_RESCAN
# (10 s) while a drive is pending. A host phy that links and still has no
# device at the second ask is given one link reset: nothing in Linux sits on
# it, so nothing is cut off. Each write runs in the background: a drive slow
# to answer INQUIRY holds the scan, never the boot.
INV_SCSI_HOST="${STORM_INV_SCSI_HOST:-/sys/class/scsi_host}"
INV_RESCAN="${STORM_STORAGE_RESCAN:-10}"
inv_write() { ( printf '%s\n' "$2" > "$1" ) >/dev/null 2>&1 & } # its own stdout: a $( ) never waits on it
inv_hosts_of() { # pci -> the scsi_host dirs under that controller
    for _h in "$INV_SCSI_HOST"/host*; do
        [ -e "$_h/scan" ] || continue
        case "$(readlink -f "$_h")" in */"$1"/*) echo "$_h" ;; esac
    done
}
inv_rescan() { # "pci..." -> asks each of their hosts to scan again; says which
    _rs=""
    for _rp in $1; do
        for _rh in $(inv_hosts_of "$_rp"); do
            inv_write "$_rh/scan" "- - -"
            _rs="$_rs ${_rh##*/}($_rp)"
        done
    done
    echo "$_rs"
}
inv_pending_pcis() { echo "$1" | tr ' ' '\n' | cut -c1-12 | sort -u | tr '\n' ' '; }
inv_link_reset() { # pending list -> one link reset per host phy pending; says which
    _lr=""
    for _lx in $1; do
        case "$_lx" in ????:??:??.?:phy-*) ;; *) continue ;; esac
        _ln=${_lx#????:??:??.?:}
        [ -e "$INV_SAS_PHY/$_ln/link_reset" ] || continue
        inv_write "$INV_SAS_PHY/$_ln/link_reset" 1
        _lr="$_lr $_ln"
    done
    echo "$_lr"
}
_iw=0
_iwhat=$(inv_waiting)
_ipend=$(inv_pending)
_icounts0=$(inv_counts)
_icounts=$_icounts0
_istable=0
_ilast=0
_iset=$(inv_settling)
_isaid=""
_iasked=0
_ilastask=0
_ireset=""
if [ -n "$_iset" ] && [ "$INV_RESCAN" -gt 0 ]; then
    _irs=$(inv_rescan "$_iset")
    [ -n "$_irs" ] && { _iasked=1; echo "  storage: asked each SAS/RAID host to scan again:$_irs (a drive not ready at the driver's scan, #595)"; }
fi
while :; do
    _ibound=$INV_WAIT
    [ -n "$_ipend" ] && [ "$INV_PENDING_WAIT" -gt "$_ibound" ] && _ibound=$INV_PENDING_WAIT
    [ "$_iw" -lt "$_ibound" ] || break
    if [ -z "$_iwhat" ] && [ -z "$_ipend" ]; then
        # Nothing known to be missing: done, unless a SAS/RAID controller's
        # count has not held still for INV_SETTLE seconds yet.
        [ -z "$_iset" ] && break
        [ "$_istable" -ge "$INV_SETTLE" ] && break
    elif [ -z "$_isaid" ]; then
        _isaid=1
        [ -n "$_iwhat" ] && echo "  storage: waiting up to ${INV_WAIT}s for drives on $(echo $_iwhat)"
        [ -n "$_ipend" ] && echo "  storage: waiting up to ${_ibound}s for drives still coming up: $(echo $_ipend)"
    fi
    sleep 1
    _iw=$((_iw + 1))
    _inew=$(inv_counts)
    if [ "$_inew" = "$_icounts" ]; then
        _istable=$((_istable + 1))
    else
        _istable=0
        _icounts=$_inew
        _ilast=$_iw
    fi
    _iwas=$_iwhat
    _iwhat=$(inv_waiting)
    [ -n "$_iwas" ] && [ -z "$_iwhat" ] && echo "  storage: drives appeared after ${_iw}s"
    _ipend=$(inv_pending)
    if [ -n "$_ipend" ] && [ "$INV_RESCAN" -gt 0 ] && [ $((_iw - _ilastask)) -ge "$INV_RESCAN" ]; then
        _ilastask=$_iw
        _irs=$(inv_rescan "$(inv_pending_pcis "$_ipend")")
        [ -n "$_irs" ] && _iasked=$((_iasked + 1))
        if [ -z "$_ireset" ]; then
            _ireset=$(inv_link_reset "$_ipend")
            [ -n "$_ireset" ] && echo "  storage: after ${_iw}s a link reset on the phys that link and have no device:$_ireset (#595)"
            _ireset=${_ireset:-none}
        fi
    fi
done
[ "$_iasked" -gt 1 ] && echo "  storage: the hosts were asked to scan $_iasked times in ${_iw}s"
# Each controller whose drives kept arriving is said with what it went from
# and to, and when the last one came (#592).
for _ic in $_icounts; do
    _ip=${_ic%=*}; _in=${_ic#*=}
    _io=0
    for _ic0 in $_icounts0; do [ "${_ic0%=*}" = "$_ip" ] && _io=${_ic0#*=}; done
    [ "$_io" = "$_in" ] || echo "  storage: $_io -> $_in drives on $_ip after ${_ilast}s"
done
[ -n "$_iwhat" ] && echo "  storage: after ${_iw}s still no drive on $(echo $_iwhat)"
# The settle wait said whether or not anything moved (#595: forge1's console
# could not show that one was made).
[ -n "$_iset" ] && echo "  storage: SAS/RAID drive counts held ${_istable}s (settle ${INV_SETTLE}s), ${_iw}s waited in all: $(echo $_icounts)"
if [ -n "$_ipend" ]; then
    echo "WARNING: storage: after ${_iw}s these drives the SAS layer found still have no block device: $(echo $_ipend) (#592; a phy-N is a link the HBA added no device for, #595)"
fi
INV_CONTROLLERS=""
INV_DRIVES=""
_ij() { [ -n "$1" ] && printf '"%s"' "$1" || printf null; }
echo "storage inventory:"
_seen=""
while read -r _p _cls _id _drv; do
    [ -n "$_p" ] || continue
    _ds=$(inv_disks_of "$_p")
    _dj=""
    for _n in $_ds; do _dj="$_dj${_dj:+, }\"$_n\""; done
    INV_CONTROLLERS="$INV_CONTROLLERS${INV_CONTROLLERS:+, }{\"pci\": \"$_p\", \"id\": \"$_id\", \"class\": \"$_cls\", \"driver\": $( [ "$_drv" = - ] && printf null || printf '"%s"' "$_drv"), \"drives\": [$_dj]}"
    if [ "$_drv" = - ]; then
        echo "  $_p [$_id] class $_cls: no driver bound"
        echo "WARNING: storage controller $_p [$_id] (class $_cls) has no driver bound - its drives cannot be seen (#345)"
    else
        # The card's count beside the kernel's (#611, forge1 12.87: the line
        # said "1 drive(s)" over the card's four rows): the card is the
        # source of presence, Linux the second column.
        _icn=$(echo $_ds | wc -w | tr -d ' ')
        _icc=""
        case "$_cls" in 0x0104*|0x0107*) _icc=$(inv_card count | sed -n "s/^$_p //p" | head -n 1) ;; esac
        if [ -n "$_icc" ] && [ "$_icc" != "$_icn" ]; then
            echo "  $_p [$_id] class $_cls: $_drv, $_icc drive(s) on the card, $_icn with a Linux device"
        else
            echo "  $_p [$_id] class $_cls: $_drv, $_icn drive(s)"
        fi
        case "$_cls" in 0x0104*|0x0107*) inv_hba_view "$_p" "$_drv" ;; esac
    fi
    _seen="$_seen $_ds"
done <<INVEOF
$(inv_controllers)
INVEOF
for _n in $(inv_disks); do
    _b="$INV_BLOCK/$_n"
    _path=$(readlink -f "$_b")
    _ctl=""
    for _c in $(inv_controllers | awk '{print $1}'); do
        case "$_path" in */"$_c"/*) _ctl="$_c" ;; esac
    done
    _model=$(inv_read "$_b/device/model")
    _serial=$(inv_read "$_b/device/serial")
    if [ -z "$_serial" ] && [ -r "$_b/device/vpd_pg80" ]; then
        _serial=$(tail -c +5 "$_b/device/vpd_pg80" 2>/dev/null | inv_clean)
    fi
    _bytes=$(( $(cat "$_b/size" 2>/dev/null || echo 0) * 512 ))
    case "$_n:$_path" in
    nvme*) _tr=nvme ;;
    vd*) _tr=virtio ;;
    *"/usb"*) _tr=usb ;;
    *"/ata"*) _tr=sata ;;
    *"/end_device-"*|*"/expander-"*|*"/port-"*) _tr=sas ;;
    *) _tr=scsi ;;
    esac
    # Controllers -> shelves -> bays -> drives (#347).
    _sh=$(shelf_of "$_b")
    _shid=${_sh%%|*}; _sh=${_sh#*|}; _shpos=${_sh%%|*}; _sh=${_sh#*|}; _bay=${_sh%%|*}
    _wwid=$(inv_read "$_b/device/wwid")
    [ -n "$_wwid" ] || _wwid=$(inv_read "$_b/wwid")
    _ready=true; _rs="$((_bytes / 1000000000)) GB"
    if [ "$_bytes" = 0 ] && [ "$(cat "$_b/removable" 2>/dev/null)" != 1 ]; then
        _ready=false; _rs="NOT READY: no readable format (0 bytes)"
    fi
    # What kind of drive (#672): rotational, the kernel's zoned model
    # (drive-managed SMR reads `none`: stormdrive's ATA IDENTIFY says it),
    # and its block sizes (a SATA 512e drive is taken at 512, never
    # formatted).
    _rot=false; [ "$(cat "$_b/queue/rotational" 2>/dev/null)" = 1 ] && _rot=true
    _zon=$(cat "$_b/queue/zoned" 2>/dev/null); _zon=${_zon:-none}
    _lbs=$(cat "$_b/queue/logical_block_size" 2>/dev/null); _lbs=${_lbs:-0}
    _pbs=$(cat "$_b/queue/physical_block_size" 2>/dev/null); _pbs=${_pbs:-0}
    case "$_lbs$_pbs" in *[!0-9]*) _lbs=0; _pbs=0 ;; esac
    INV_DRIVES="$INV_DRIVES${INV_DRIVES:+, }{\"name\": \"$_n\", \"model\": $(_ij "$_model"), \"serial\": $(_ij "$_serial"), \"wwid\": $(_ij "$_wwid"), \"size_bytes\": $_bytes, \"ready\": $_ready, \"transport\": \"$_tr\", \"rotational\": $_rot, \"zoned\": $(_ij "$_zon"), \"logical_block\": $_lbs, \"physical_block\": $_pbs, \"controller\": $(_ij "$_ctl"), \"shelf\": $(shelf_json "$_b"), \"bay\": $(_ij "$_bay")}"
    echo "    $_n: ${_model:-?} serial ${_serial:-?}${_wwid:+ $_wwid}, $_rs, $_tr${_ctl:+ on $_ctl}, $_shpos shelf${_shid:+ $_shid}${_bay:+, bay $_bay}"
    INV_NAMES="${INV_NAMES:-}${INV_NAMES:+ }/dev/$_n"
done
# The not-ready drives sd made no block device for (#595), by their sg node
# (or SCSI address): what they are comes from their SCSI device, VPD 0x83's
# WWID among it, which an unformatted drive still answers.
while read -r _udev _usys; do
    case "$_udev" in /dev/*) ;; -) ;; *) continue ;; esac
    case "$_usys" in "$INV_BLOCK"/*) continue ;; esac
    if [ "$_udev" = - ]; then _ud="$_usys"; _un="${_usys##*/}"; else _ud="$_usys/device"; _un="${_udev#/dev/}"; fi
    _upath=$(readlink -f "$_ud")
    _ctl=""
    for _c in $(inv_controllers | awk '{print $1}'); do
        case "$_upath" in */"$_c"/*) _ctl="$_c" ;; esac
    done
    _model=$(inv_read "$_ud/model")
    _serial=""
    [ -r "$_ud/vpd_pg80" ] && _serial=$(tail -c +5 "$_ud/vpd_pg80" 2>/dev/null | inv_clean)
    _wwid=$(inv_read "$_ud/wwid")
    INV_DRIVES="$INV_DRIVES${INV_DRIVES:+, }{\"name\": \"$_un\", \"model\": $(_ij "$_model"), \"serial\": $(_ij "$_serial"), \"wwid\": $(_ij "$_wwid"), \"size_bytes\": 0, \"ready\": false, \"transport\": \"sas\", \"controller\": $(_ij "$_ctl"), \"shelf\": null, \"bay\": null}"
    echo "    $_un (${_upath##*/}, no block device): ${_model:-?} serial ${_serial:-?}${_wwid:+ $_wwid}, NOT READY: no readable format${_ctl:+, on $_ctl} (#595)"
    [ "$_udev" != - ] && INV_NAMES="${INV_NAMES:-}${INV_NAMES:+ }$_udev"
    [ "$_udev" = - ] && echo "WARNING: storage: ${_upath##*/} is a disk with no block device and no sg node - nothing can format it (#595)"
done <<INVEOF
$(inv_unready)
INVEOF
# The expected count is the card's (#595, #611): every drive it lists is in
# the inventory, or the WARNING names the ones Linux never made a device of.
while read -r _cp _cn; do
    [ -n "$_cp" ] || continue
    _cm=$(echo "$INV_DRIVES" | grep -o "\"controller\": \"$_cp\"" | wc -l | tr -d ' ')
    if [ "$_cm" -ge "$_cn" ]; then
        echo "  storage: the card on $_cp lists $_cn drive(s), $_cm in the inventory (#611)"
    else
        echo "WARNING: storage: the card on $_cp lists $_cn drive(s), the inventory has $_cm: Linux made no device of $(inv_card pending | grep "^$_cp:" | sed "s/^$_cp://" | tr '\n' ' ')(#611; the card's lines above say what each answers)"
    fi
done <<INVEOF
$(inv_card count)
INVEOF
[ -n "$INV_CONTROLLERS" ] || echo "  no storage controller on PCI"
[ -n "$INV_DRIVES" ] || echo "  no drive"
INV_CONTROLLERS="[$INV_CONTROLLERS]"
INV_DRIVES="[$INV_DRIVES]"
# The verdict starts unknown; the slab decision fills it in (#344), and keeps
# the inventory.
mkdir -p "$(dirname "$INV_REPORT")" 2>/dev/null
# The card's rows (#611): every drive the card lists, matched to Linux.
INV_CARD_ROWS=$(inv_card json | tail -n 1)
case "$INV_CARD_ROWS" in "["*"]") ;; *) INV_CARD_ROWS="[]" ;; esac
printf '{"state": "unknown", "drive": null, "reason": null, "from": "initramfs", "controllers": %s, "drives": %s, "card_rows": %s}\n' \
    "$INV_CONTROLLERS" "$INV_DRIVES" "$INV_CARD_ROWS" > "$INV_REPORT" 2>/dev/null || true
progress step inventory done "$(printf '%s' "$INV_DRIVES" | grep -o '"name"' | wc -l | tr -d ' ') drive(s) with a Linux device$(_ipc=$(inv_card pending | grep -c . ); [ "${_ipc:-0}" -gt 0 ] && echo ", $_ipc more on the card only")" 2>/dev/null
# --- END storage inventory

# --- BEGIN storage watch (covered by tests/initramfs-storage-hotplug.sh)
# Drives that arrive after the inventory (#593; owner: "You need to watch for
# hot plug even after boot"): a slow spin-up, a drive swapped for a failed
# one. `stormblock hotplug watch` listens to the kernel's uevents (there is no
# udev here) from now until switch_root, says each whole drive added or
# removed on the console with its serial, controller and bay, and appends it
# to $HOTPLUG_LOG. The storage layout reads it before it writes anything
# (storage arrivals); the running node's engine watches after it.
HOTPLUG_LOG="${STORM_HOTPLUG_LOG:-/run/stormblock/hotplug.log}"
HOTPLUG_PID=""
_hp_sb="${STORM_STORMBLOCK:-/usr/sbin/stormblock}"
if [ -x "$_hp_sb" ]; then
    mkdir -p "$(dirname "$HOTPLUG_LOG")" 2>/dev/null
    : > "$HOTPLUG_LOG" 2>/dev/null
    "$_hp_sb" hotplug watch --out "$HOTPLUG_LOG" --say &
    HOTPLUG_PID=$!
fi
hotplug_stop() {
    [ -n "$HOTPLUG_PID" ] || return 0
    kill "$HOTPLUG_PID" 2>/dev/null
    HOTPLUG_PID=""
}
# --- END storage watch

# --- BEGIN node state read (covered by tests/initramfs-boot-nic.sh)
# What this machine's installed system says about itself, read before the
# network (#229, #238): `/config/stormcos.toml` and `/config/install-node.toml`
# (#78) on the local disk's `stormcos-state` volume. The boot NIC's declared
# address and the name DHCP is asked under both come from here.
#
# Before the network `$SLAB` is set only by `rd.stormblock.slab=`, so the
# disk is looked for: the one the command line names, when it names one (and
# only that one, #273); otherwise the first internal, non-removable disk that
# holds the volume. Never a drive in a shelf, and never a fabric URI (there is
# no network yet). Read-only: `slab cat` opens nothing for writing.
STATE_DIR="${STORM_RUN:-/run}/stormblock-node-state"
STATE_TOML="$STATE_DIR/stormcos.toml"
STATE_NODE="$STATE_DIR/install-node.toml"
STATE_DISK=""
_ss="${STORM_STATE_SYS:-/sys/block}"
mkdir -p "$STATE_DIR" 2>/dev/null || true
rm -f "${STATE_TOML:?}" "${STATE_NODE:?}"
state_read() { # disk -> 0 when it holds stormcos-state (either file may be absent)
    _held=1
    for _f in stormcos.toml install-node.toml; do
        "${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab cat --slab "$1" --volume stormcos-state \
            --out "$STATE_DIR/$_f" "/config/$_f" >/dev/null 2>&1
        case $? in
        0) _held=0 ;;
        1) _held=0; rm -f "${STATE_DIR:?}/${_f:?}" ;;   # the volume is there, the file is not
        *) rm -f "${STATE_DIR:?}/${_f:?}"; return 1 ;;  # not a slab, or no such volume
        esac
    done
    return $_held
}
state_disks() {
    case "$SLAB" in
    *://*) return 0 ;;
    /*) [ -e "$SLAB" ] && echo "$SLAB"; return 0 ;;
    esac
    for _d in "$_ss"/sd? "$_ss"/sd?? "$_ss"/nvme*n? "$_ss"/nvme*n?? "$_ss"/vd?; do
        [ -e "$_d" ] || continue
        [ "$(cat "$_d/removable" 2>/dev/null)" = "1" ] && continue
        if [ "${ALLOW_EXTERNAL:-}" != 1 ]; then
            case "$(readlink -f "$_d" 2>/dev/null)" in */expander-*) continue ;; esac
            _encl=""
            for _e in "$_d"/device/enclosure_device:*; do [ -e "$_e" ] && _encl=1; done
            [ -n "$_encl" ] && continue
        fi
        echo "${STORM_STATE_DEV:-/dev}/${_d##*/}"
    done
}
for _sd in $(state_disks); do
    if state_read "$_sd"; then
        STATE_DISK="$_sd"
        break
    fi
done
if [ -n "$STATE_DISK" ]; then
    echo "  node state: stormcos-state on $STATE_DISK ($(cd "$STATE_DIR" && ls | tr '\n' ' '))"
fi
# --- END node state read

# --- BEGIN uplink selection (covered by tests/initramfs-nic-selection.sh)
LINK_WAIT="${STORM_LINK_WAIT:-10}"
# Injectable only so the selection can be tested against a fake tree; nothing
# on a node ever sets it.
NET_SYSFS="${NET_SYSFS:-/sys/class/net}"

net_speed() {
    _s=$(cat "$NET_SYSFS/$1/speed" 2>/dev/null) || _s=0
    case "$_s" in ''|*[!0-9]*) _s=0 ;; esac
    echo "$_s"
}

net_carrier() {
    cat "$NET_SYSFS/$1/carrier" 2>/dev/null || echo 0
}

# Physical ports only. A real one has a device symlink, which skips lo, the
# bridge this script is about to create, and any veth or ublk device.
ALL_PHYS=""
for dev in "$NET_SYSFS"/*; do
    name=$(basename "$dev")
    [ "$name" = "lo" ] && continue
    [ -e "$dev/device" ] || continue
    ALL_PHYS="$ALL_PHYS $name"
    ip link set "$name" up 2>/dev/null || true
done

waited=0
while [ "$waited" -lt "$LINK_WAIT" ]; do
    for name in $ALL_PHYS; do
        [ "$(net_carrier "$name")" = "1" ] && break 2
    done
    sleep 1
    waited=$((waited + 1))
done

# What it saw, always — on a machine that will not boot this console is all
# anyone gets, and "no network" without the evidence is not a diagnosis.
if [ -n "$ALL_PHYS" ]; then
    echo "  interfaces after ${waited}s:"
    for name in $ALL_PHYS; do
        echo "    $name  mac $(cat "$NET_SYSFS/$name/address" 2>/dev/null)  speed $(net_speed "$name")  carrier $(net_carrier "$name")"
    done
fi

# Fastest first, same rule stormbootx uses.
CANDIDATES=$(
    for name in $ALL_PHYS; do
        [ "$(net_carrier "$name")" = "1" ] || continue
        printf '%012d %s\n' "$(net_speed "$name")" "$name"
    done | sort -r | awk '{print $2}'
)

if [ -z "$CANDIDATES" ] && [ -n "$ALL_PHYS" ]; then
    # Nothing reported a cable. Still try: carrier can be wrong, and a node
    # that refuses to try is worse than one that fails a DHCP and says so.
    echo "WARNING: no interface reported carrier after ${LINK_WAIT}s - trying all of them"
    CANDIDATES="$ALL_PHYS"
fi

IFACE=$(echo $CANDIDATES | awk '{print $1}')
# --- END uplink selection

if [ -z "$IFACE" ]; then
    if [ "$BOOT_MODE" = "local" ]; then
        # The root is on this disk; the network is for what runs later. A node
        # that boots without an address is degraded and can be looked at. One
        # that drops to a shell in the initramfs cannot be looked at at all.
        echo "WARNING: no network interface found - continuing without one"
        # What it did see, because "not found" on its own is not a diagnosis
        # and this console is all anyone gets on a machine that will not boot.
        echo "  /sys/class/net: $(ls /sys/class/net 2>/dev/null | tr '\n' ' ')"
        echo "  net drivers loaded: $(lsmod 2>/dev/null | grep -cE '^(virtio_net|e1000|e1000e|igb|ixgbe|bnx2|tg3|r8169|mlx)')"
        echo "  network PCI devices:"
        for d in /sys/bus/pci/devices/*/; do
            cls=$(cat "$d/class" 2>/dev/null)
            case "$cls" in 0x02*) echo "    $(basename "$d") $(cat "$d/modalias" 2>/dev/null)" ;; esac
        done
        NO_NETWORK=1
    else
        echo "FATAL: No network interface found"
        rescue_shell
    fi
fi
if [ -z "${NO_NETWORK:-}" ]; then

# Bring the node up **on a bridge**, the way every hypervisor does.
#
# A VM's NIC is a tap, and a tap has to hang off something. Attaching one
# straight to the interface that carries the node's own address is not
# possible — a tap is not a port of a physical NIC — so without a bridge the
# only options are NAT (a private network the LAN cannot reach) or macvtap
# (which deliberately stops the node talking to its own guests). Both are
# worse than moving the node's address onto a bridge that its uplink is a port
# of, which is what Proxmox, libvirt and every other hypervisor does.
#
# **With a fallback, because this is the one step that can strand a node.** If
# any part of it fails the interface is left exactly as it was and the boot
# carries on with plain DHCP on the uplink — a node with no VM networking is a
# node; a node with no networking is a recovery job.
BRIDGE="${STORM_BRIDGE:-stormbr0}"

# What the network step decided, written where the booted system can read it.
#
# Everything here is echoed to the console, and on a machine whose console is
# not wired to anything that is the same as not saying it. A node came up with
# its address on the raw uplink and no bridge, Cilium died for want of
# `stormbr0`, and there was no way to find out *why* without rebooting with a
# serial capture — which the BIOS was not redirecting anyway.
#
# `/run` survives the switch_root, so this is readable from the running system
# for as long as it matters.
NETLOG=/run/stormblock/network.log
mkdir -p /run/stormblock 2>/dev/null || true
: > "$NETLOG" 2>/dev/null || true
netsay() {
    echo "$@"
    echo "$@" >> "$NETLOG" 2>/dev/null || true
}

# Bond the uplinks that are alike, so a node with two cables has two paths.
#
# A node was running on one port with a second cabled and idle, and `bond0`
# existed, was down, and had no members — because loading the `bonding` module
# creates one empty bond by default and nothing had ever put anything in it.
# Two cables into a machine mean somebody intended redundancy.
#
# **active-backup by default, and that is a safety decision rather than a
# preference.** 802.3ad needs a LAG configured on the switch; point an LACP
# bond at a switch that has none and the ports do not come up reliably — on
# the one step of the boot that can strand a node, from an initramfs with no
# way to ask. active-backup needs nothing of the switch, survives one cable
# being pulled, and is right on any switch anyone might plug this into.
# `rd.stormblock.bond=802.3ad` asks for the other, deliberately, on a node
# whose switch is known.
#
# `rd.stormblock.bond=off` turns it off entirely.
BOND="${STORM_BOND_DEV:-bond0}"
# **Off by default, until it has earned a default.**
#
# It broke the network twice in one evening and in two different ways, and it
# is not load-bearing: every release before it ran on a single uplink. A
# feature that costs a node its pod network is not one to leave on while it is
# still being proven, so it is opt-in with `rd.stormblock.bond=active-backup`
# (or `802.3ad` on a switch with a LAG) and the single-uplink path — the one
# that has worked all along — is what a node does unless told otherwise.
BOND_MODE="${BOND_MODE:-off}"

# Which uplinks to bond: the ones at the top speed, and only those.
#
# Bonding a 10G port with a 1G one gives a 1G bond in active-backup and a
# confusing one in 802.3ad. A slow port is a fallback, not a peer.
net_bond_members() {
    _top=""
    for _c in $CANDIDATES; do
        _s=$(net_speed "$_c")
        [ -z "$_top" ] && _top="$_s"
        [ "$_s" = "$_top" ] && printf '%s ' "$_c"
    done
}

# Build the bond. Prints the device on success, nothing on failure.
net_make_bond() {
    _members="$(net_bond_members)"
    set -- $_members
    # One port is not a bond. Two cables are the reason this exists.
    [ $# -ge 2 ] || return 1

    # The module may have made an empty bond0 already; reuse it rather than
    # fight it, but take it down first — mode cannot be set on a live bond,
    # and a mode that silently did not apply is worse than no bond.
    ip link add name "$BOND" type bond 2>/dev/null || true
    ip link set "$BOND" down 2>/dev/null || true
    if ! echo "$BOND_MODE" > "/sys/class/net/$BOND/bonding/mode" 2>/dev/null; then
        echo "WARNING: $BOND does not take mode $BOND_MODE" >&2
        return 1
    fi
    # Without a link monitor a bond never notices a cable being pulled, which
    # is the entire thing it was made for.
    echo 100 > "/sys/class/net/$BOND/bonding/miimon" 2>/dev/null || true

    _joined=0
    for _m in $_members; do
        # A port must be down to be enslaved, and must carry no address of
        # its own once it is.
        ip addr flush dev "$_m" 2>/dev/null || true
        ip link set "$_m" down 2>/dev/null || true
        if ip link set "$_m" master "$BOND" 2>/dev/null; then
            _joined=$((_joined + 1))
        else
            echo "WARNING: $_m would not join $BOND" >&2
            ip link set "$_m" up 2>/dev/null || true
        fi
    done
    if [ "$_joined" -lt 2 ]; then
        echo "WARNING: only $_joined port(s) joined $BOND - not bonding" >&2
        net_unbond
        return 1
    fi
    ip link set "$BOND" up 2>/dev/null || { net_unbond; return 1; }
    echo "  bonded: $_members as $BOND ($BOND_MODE)" >&2
    printf '%s' "$BOND"
}

# Put it back exactly as it was, so a failed bond costs nothing.
net_unbond() {
    for _m in $(net_bond_members); do
        ip link set "$_m" nomaster 2>/dev/null || true
        ip link set "$_m" up 2>/dev/null || true
    done
    ip link set "$BOND" down 2>/dev/null || true
    ip link del "$BOND" 2>/dev/null || true
}

# --- BEGIN bridge bring-up (covered by ci-boot-nic-verify.sh)
# Put one uplink on the bridge and leave $IFACE naming whatever now holds the
# address. A function because a lease has to be able to fail and be retried on
# the next candidate, and each attempt has to start from the same state.
net_bring_up() {
    _up="$1"
    ip link set "$_up" up
    IFACE="$_up"
    # Load the bridge module before asking for a bridge.
    #
    # `ip link add type bridge` does not autoload it here, and the kernel then
    # answers **"RTNETLINK answers: Not supported"** — which reads like the
    # kernel lacking bridge support rather than a module nobody loaded. The
    # node came up with its address on the raw uplink, no `stormbr0`, and
    # Cilium dead at "unable to determine direct routing device", because it
    # is configured with `devices: stormbr0`.
    #
    # `bridge.ko` is in this initramfs — `kernel/net/bridge/` is shipped — so
    # this is a modprobe that was never called, not a module that is missing.
    # Silent and unconditional: it is already loaded on a kernel that builds
    # it in, and a failure here shows up as the warning below with the real
    # reason attached.
    modprobe bridge 2>/dev/null || true
    # Create the bridge, or use the one that is already there.
    #
    # This was `ip link add … && …`, which is false when the bridge *exists* —
    # so a second call, after a first attempt had created it and a teardown
    # had not fully removed it, silently skipped bridging altogether. The
    # address then went straight onto the uplink, there was no `stormbr0`, and
    # Cilium — which is configured with `devices: stormbr0` because
    # auto-detection skips bridges — died at "unable to determine direct
    # routing device". A node with a working DHCP lease and no pod network.
    if [ -n "${NO_BRIDGE:-}" ]; then
        netsay "  no bridge: NO_BRIDGE is set"
    elif ! ip link add name "$BRIDGE" type bridge 2>/dev/null \
         && [ ! -d "/sys/class/net/$BRIDGE" ]; then
        # Neither created nor already present: say which, because a node with
        # no bridge has no pod network and this is the only place that knows.
        netsay "WARNING: could not create $BRIDGE ($(ip link add name "$BRIDGE" type bridge 2>&1 | head -1)) - no VM networking"
    fi
    if [ -z "${NO_BRIDGE:-}" ] && [ -d "/sys/class/net/$BRIDGE" ]; then
        if ip link set "$_up" master "$BRIDGE" 2>/dev/null && ip link set "$BRIDGE" up; then
            # Everything below configures the bridge instead: it is the
            # interface that now holds the address, and the uplink is one of
            # its ports.
            netsay "  bridged: $_up is a port of $BRIDGE"
            IFACE="$BRIDGE"
            # The port was raised while down (#545, early ports): the bridge
            # holds the port's own MTU, not the raised one, until a lease or
            # [network] gives it one. Set by hand, it no longer follows its
            # ports.
            _bo=$(port_mtu_own "$_up")
            [ -n "$_bo" ] && ip link set "$BRIDGE" mtu "$_bo" 2>/dev/null
        else
            netsay "WARNING: could not enslave $_up to $BRIDGE - no VM networking"
            ip link del "$BRIDGE" 2>/dev/null || true
        fi
    fi
    [ "$IFACE" = "$_up" ] && port_mtu_restore "$_up"
    return 0
}

# Undo a failed attempt, so the next candidate starts clean rather than
# inheriting a bridge with a dead port still in it.
net_teardown() {
    ip addr flush dev "$BRIDGE" 2>/dev/null || true
    ip link set "$1" nomaster 2>/dev/null || true
    ip link del "$BRIDGE" 2>/dev/null || true
    ip addr flush dev "$1" 2>/dev/null || true
}
# --- END bridge bring-up

# --- BEGIN boot nic (covered by tests/initramfs-boot-nic.sh)
# Which port the node's address goes on, and whether it is static (#229).
#
# Every release's command line says `ip=dhcp` (one line boots every node,
# stormcos#182), so what one node declares has to win here: stormpump never
# addresses a bridge port after switch_root (stormpump#33), and the boot NIC
# is one. The declaration is read the way stormpump's `plan_for` reads it:
# stormcos.toml when it declares any interface, else install-node.toml (#78),
# whole, never merged. Its `[network]` single form is the node's primary
# interface, the one it boots on:
#   static, an exact name, present, with carrier -> its addresses, gateway,
#     dns, domain and mtu, on the bridge, instead of DHCP;
#   dhcp with an exact name -> that port is tried first.
# A declared port with no carrier, or not on this machine, is said and the
# boot goes on with DHCP as before: a node that cannot reach its appliance
# cannot boot. A static `ip=` on the command line wins over the declaration,
# and its `<device>` field names the port. `rd.stormblock.declared-net=off`
# ignores the declaration. Values are read from one line each (arrays on one
# line), which is how stormpump writes install-node.toml.
BOOT_NIC=""
BOOT_ADDRS=""
BOOT_GW=""
BOOT_DNS=""
BOOT_DOMAIN=""
BOOT_MTU=""
BOOT_FROM=""
nic_present() { # name -> 0 when it is one of this machine's ports
    for _p in $ALL_PHYS; do [ "$_p" = "$1" ] && return 0; done
    return 1
}
mask_prefix() { # 24 | 255.255.255.0 -> 24; nothing when it is neither
    case "$1" in
    *.*.*.*) echo "$1" | awk -F. '{
        n = 0
        for (i = 1; i <= 4; i++) { v = $i + 0; while (v > 0) { n += v % 2; v = int(v / 2) } }
        print n }' ;;
    *[!0-9]*|'') ;;
    *) echo "$1" ;;
    esac
}
toml_declares() { # file -> 0 when it declares any interface (stormpump's rule)
    [ -s "$1" ] || return 1
    awk '
        /^[[:space:]]*\[\[[[:space:]]*network\.interfaces[[:space:]]*\]\]/ { s = 2; next }
        /^[[:space:]]*\[[[:space:]]*network[[:space:]]*\][[:space:]]*(#.*)?$/ { s = 1; next }
        /^[[:space:]]*\[/ { s = 0; next }
        s == 1 && /^[[:space:]]*(interface|name)[[:space:]]*=/ { f = 1 }
        s == 2 && /^[[:space:]]*(name|driver)[[:space:]]*=/ { f = 1 }
        END { exit !f }' "$1"
}
toml_network() { # file key -> the value under [network], quotes and brackets gone
    awk -v want="$2" '
        /^[[:space:]]*\[/ { s = ($0 ~ /^[[:space:]]*\[[[:space:]]*network[[:space:]]*\][[:space:]]*(#.*)?$/); next }
        s && /=/ {
            k = $0; sub(/[[:space:]]*=.*/, "", k); gsub(/[[:space:]]/, "", k)
            if (k != want) next
            v = $0; sub(/^[^=]*=[[:space:]]*/, "", v); sub(/[[:space:]]*#.*$/, "", v)
            gsub(/[]["\047,]/, " ", v); gsub(/[[:space:]]+/, " ", v); sub(/^ /, "", v); sub(/ $/, "", v)
            print v; exit
        }' "$1"
}

# The command line first: a static `ip=<addr>::<gw>:<mask>::<device>:none`.
_ipa=$(echo "$IP_CONF" | cut -d: -f1)
_ipdev=$(echo "$IP_CONF" | cut -d: -f6)
case "$IP_CONF" in
''|dhcp|on|any|dhcp6|auto6|off|none) _ipa="" ;;
esac
DECL_FILE=""
DECL_FROM=""
if [ "${DECLARED_NET:-}" != off ]; then
    if toml_declares "${STATE_TOML:-}"; then
        DECL_FILE="$STATE_TOML"; DECL_FROM="stormcos.toml on ${STATE_DISK:-the local disk}"
    elif toml_declares "${STATE_NODE:-}"; then
        DECL_FILE="$STATE_NODE"; DECL_FROM="install-node.toml on ${STATE_DISK:-the local disk}"
    fi
elif toml_declares "${STATE_TOML:-}" || toml_declares "${STATE_NODE:-}"; then
    netsay "  boot NIC: the node's declared network is ignored (rd.stormblock.declared-net=off)"
fi

if [ -n "$_ipa" ]; then
    _ipgw=$(echo "$IP_CONF" | cut -d: -f3)
    _ippre=$(mask_prefix "$(echo "$IP_CONF" | cut -d: -f4)")
    BOOT_NIC="$IFACE"
    if [ -n "$_ipdev" ]; then
        if nic_present "$_ipdev"; then
            BOOT_NIC="$_ipdev"
        else
            netsay "WARNING: ip= names $_ipdev, which this machine does not have (ports:$ALL_PHYS) - using $IFACE"
        fi
    fi
    case "$_ipa" in */*) BOOT_ADDRS="$_ipa" ;; *) BOOT_ADDRS="$_ipa${_ippre:+/$_ippre}" ;; esac
    BOOT_GW="$_ipgw"
    BOOT_FROM="the command line (ip=)"
    [ -n "$DECL_FILE" ] && netsay "  boot NIC: ip= on the command line wins over the declaration in $DECL_FROM"
elif [ -n "$DECL_FILE" ]; then
    _dn=$(toml_network "$DECL_FILE" name)
    [ -n "$_dn" ] || _dn=$(toml_network "$DECL_FILE" interface)
    _dm=$(toml_network "$DECL_FILE" mode)
    _da="$(toml_network "$DECL_FILE" address) $(toml_network "$DECL_FILE" addresses)"
    case "${_dm:-dhcp}" in
    static|dhcp) ;;
    *) _dn="" ;;   # `up`: something else addresses it; nothing for the boot to do
    esac
    case "$_dn" in
    '') ;;
    *'*'*)
        netsay "  boot NIC: [network] in $DECL_FROM names '$_dn', a pattern, not one port - the usual selection"
        ;;
    *)
        if ! nic_present "$_dn"; then
            netsay "WARNING: [network] in $DECL_FROM names $_dn, which this machine does not have (ports:$ALL_PHYS) - DHCP as usual"
        elif [ "${_dm:-dhcp}" = dhcp ]; then
            if [ "$(net_carrier "$_dn")" = 1 ]; then
                CANDIDATES="$_dn $(for _c in $CANDIDATES; do [ "$_c" = "$_dn" ] || printf '%s ' "$_c"; done)"
                CANDIDATES="${CANDIDATES% }"
                IFACE="$_dn"
                netsay "  boot NIC: $_dn first, as [network] in $DECL_FROM declares (dhcp)"
                # Its MTU too, which the lease's does not override (#425).
                _dmtu=$(toml_network "$DECL_FILE" mtu)
                case "$_dmtu" in ''|*[!0-9]*) ;; *) echo "$_dmtu" > /run/declared-mtu ;; esac
            else
                netsay "WARNING: [network] in $DECL_FROM names $_dn, which has no carrier - DHCP on the others"
            fi
        else
            _good=""
            for _a in $_da; do
                case "$_a" in
                */[0-9]*) _good="$_good $_a" ;;
                *) netsay "WARNING: [network] in $DECL_FROM: address '$_a' states no prefix - not applied" ;;
                esac
            done
            _good="${_good# }"
            if [ -z "$_good" ]; then
                netsay "WARNING: [network] in $DECL_FROM is static on $_dn with no usable address - DHCP as usual"
            elif [ "$(net_carrier "$_dn")" != 1 ]; then
                # Static on a port with no cable is a node nobody can reach,
                # and one that cannot reach its appliance to boot. DHCP
                # elsewhere is at least a node that can be looked at.
                netsay "WARNING: [network] in $DECL_FROM puts $_good on $_dn, which has no carrier - DHCP on the others instead"
            else
                BOOT_NIC="$_dn"
                BOOT_ADDRS="$_good"
                BOOT_GW=$(toml_network "$DECL_FILE" gateway)
                BOOT_DNS=$(toml_network "$DECL_FILE" dns)
                BOOT_DOMAIN=$(toml_network "$DECL_FILE" domain)
                BOOT_MTU=$(toml_network "$DECL_FILE" mtu)
                case "$BOOT_MTU" in *[!0-9]*) BOOT_MTU="" ;; esac
                BOOT_FROM="[network] in $DECL_FROM"
            fi
        fi
        ;;
    esac
fi
# Put the static address on: the port onto the bridge (net_bring_up), the
# addresses on whatever holds them, the gateway, and the resolver a lease would
# have written, so appliance discovery and the node name read the same files.
static_apply() {
    # A static address: from the command line, or declared by the node (the
    # boot nic block). One port only: the address was chosen for a particular
    # port, and putting it on a different one is not a fallback, it is a
    # wrong answer.
    netsay "  static: $BOOT_ADDRS on $BOOT_NIC${BOOT_GW:+, gateway $BOOT_GW}, from $BOOT_FROM"
    # The declared MTU is the port's (a no-op, so no link reset, when early
    # ports already raised it to it, #545), and then on whatever holds the
    # address: a bridge raised over an early port is pinned below it.
    if [ -n "$BOOT_MTU" ]; then
        ip link set "$BOOT_NIC" mtu "$BOOT_MTU" 2>/dev/null \
            || netsay "WARNING: $BOOT_NIC does not take mtu $BOOT_MTU"
        rm -f "$PORT_MTU_RUN/$BOOT_NIC" 2>/dev/null
    fi
    net_bring_up "$BOOT_NIC"
    if [ -n "$BOOT_MTU" ]; then
        ip link set "$IFACE" mtu "$BOOT_MTU" 2>/dev/null \
            || netsay "WARNING: $IFACE does not take mtu $BOOT_MTU"
    fi
    for _a in $BOOT_ADDRS; do
        ip addr add "$_a" dev "$IFACE" || netsay "WARNING: could not add $_a to $IFACE"
    done
    if [ -n "$BOOT_GW" ]; then
        ip route add default via "$BOOT_GW" || netsay "WARNING: no default route via $BOOT_GW"
    fi
    # What a lease would have written, so appliance discovery and the node
    # name read the same files either way.
    if [ -n "$BOOT_DNS$BOOT_DOMAIN" ]; then
        : > /etc/resolv.conf
        [ -n "$BOOT_DOMAIN" ] && echo "search $BOOT_DOMAIN" >> /etc/resolv.conf
        for _d in $BOOT_DNS; do echo "nameserver $_d" >> /etc/resolv.conf; done
    fi
    [ -n "$BOOT_DOMAIN" ] && echo "$BOOT_DOMAIN" > /run/dhcp-domain
    [ -n "$BOOT_DNS" ] && echo "$BOOT_DNS" > /run/dhcp-dns
}
# --- END boot nic

if [ -n "$BOOT_ADDRS" ]; then
    static_apply
else
    # DHCP, over each candidate in turn until one answers.
    #
    # Carrier says a cable is in the port. It does not say the port reaches a
    # DHCP server — a link to a switch with no route to one has carrier and
    # no lease. So a lease is the actual test, and failing it moves to the
    # next candidate instead of falling to link-local with three good ports
    # untried.
    #
    # udhcpc does not configure anything itself: it obtains a lease and hands
    # the values to a script, and everything an interface needs happens there.
    # This was `-s /bin/true`, so every boot took a lease from the server —
    # visible in the server's lease table, which made it look like it had
    # worked — and applied none of it. The node came up with an address
    # allocated to it and no address on it.
    #
    # Fewer retries per candidate when there is more than one, so trying four
    # ports does not take four times as long as trying the only one there is.
    # One second between discovers, as many of them as the three seconds' worth
    # there were (#545): a port just up often loses the first, and that wait
    # was 2.6 s of an X9's boot.
    DHCP_TRIES=15
    [ "$(echo $CANDIDATES | wc -w)" -le 1 ] && DHCP_TRIES=30

    # --- BEGIN dhcp name hint (covered by tests/initramfs-node-name.sh)
    # The name this node asks for its lease under (option 12, #238), so the
    # server's lease table says who holds each lease. Before the lease the
    # network has not said what the node is called, so the hint comes from
    # what this machine already knows:
    #   1. its declared name, `[node] hostname` in /config/stormcos.toml, else
    #      install-node.toml, on the local disk's `stormcos-state` volume (a
    #      node installed before; copied by the node state read block, #229);
    #   2. the name its firmware claimed its boot image on (`StormBootTag`,
    #      #249), which stormbootx took from DHCP and reverse DNS a stage
    #      earlier. Never an SMBIOS guess, and never a `mac-` placeholder.
    # Without one, nothing is sent and the server names the lease as before.
    DHCP_NAME=""
    DHCP_NAME_FROM=""
    DHCP_HOST_ARGS=""
    # Read by the node state read block; stormcos.toml wins, as in stormpump.
    for _hint_toml in "${STATE_TOML:-}" "${STATE_NODE:-}"; do
        [ -s "$_hint_toml" ] || continue
        DHCP_NAME=$(awk '
            /^[[:space:]]*\[/ { s = ($0 ~ /^[[:space:]]*\[node\][[:space:]]*(#.*)?$/) ; next }
            s && /^[[:space:]]*hostname[[:space:]]*=/ {
                sub(/^[^=]*=[[:space:]]*/, ""); sub(/[[:space:]]*#.*$/, ""); gsub(/"/, ""); print; exit
            }' "$_hint_toml")
        if [ -n "$DHCP_NAME" ]; then
            DHCP_NAME_FROM="its declared name (${_hint_toml##*/} on ${STATE_DISK:-the local disk})"
            break
        fi
    done
    if [ -z "$DHCP_NAME" ] && [ "${BOOTTAG_FROM:-}" = firmware ]; then
        case "$BOOTTAG" in
        ""|mac-*) ;;
        *) DHCP_NAME="$BOOTTAG"; DHCP_NAME_FROM="the name its firmware booted as" ;;
        esac
    fi
    # A hostname, short: letters, digits and dashes (RFC 1123), or nothing.
    DHCP_NAME=$(printf '%s' "${DHCP_NAME%%.*}" | tr 'A-Z' 'a-z' | tr -c 'a-z0-9-' '-' | sed 's/^-*//; s/-*$//')
    if [ -n "$DHCP_NAME" ]; then
        DHCP_HOST_ARGS="-x hostname:$DHCP_NAME"
        echo "  asking DHCP as '$DHCP_NAME', $DHCP_NAME_FROM"
    fi
    # --- END dhcp name hint

    # The bond first, when there is one to make.
    #
    # Tried ahead of the single ports and falls back to them: a bond that
    # cannot get a lease is a bond pointed at a switch that is not expecting
    # one, and the answer to that is the port that worked before, not a node
    # that will not boot.
    LEASED=""
    if [ "$BOND_MODE" != "off" ] && [ -z "${NO_BRIDGE:-}" ]; then
        BONDED=$(net_make_bond) || BONDED=""
        # Only if it named a real interface.
        #
        # Belt and braces after a warning printed to stdout inside that
        # function was captured as the device name, and the boot then tried to
        # bring up an interface called "WARNING: ...". Anything that is not a
        # device in /sys is not a device, whatever it says.
        if [ -n "$BONDED" ] && [ ! -d "/sys/class/net/$BONDED" ]; then
            echo "WARNING: the bond step returned '$BONDED', which is not an interface" >&2
            BONDED=""
            net_unbond
        fi
        if [ -n "$BONDED" ]; then
            net_bring_up "$BONDED"
            if udhcpc -i "$IFACE" -O mtu -s /usr/share/udhcpc/default.script -q -n -T 1 -t "$DHCP_TRIES" $DHCP_HOST_ARGS; then
                LEASED="$BONDED"
            else
                echo "  no lease on $BONDED - falling back to single ports"
                net_teardown "$BONDED"
                net_unbond
            fi
        fi
    fi

    [ -n "$LEASED" ] || for UPLINK in $CANDIDATES; do
        netsay "  trying $UPLINK (speed $(net_speed "$UPLINK"), carrier $(net_carrier "$UPLINK"))"
        net_bring_up "$UPLINK"
        if udhcpc -i "$IFACE" -O mtu -s /usr/share/udhcpc/default.script -q -n -T 1 -t "$DHCP_TRIES" $DHCP_HOST_ARGS; then
            LEASED="$UPLINK"
            break
        fi
        netsay "  no lease on $UPLINK"
        net_teardown "$UPLINK"
    done

    if [ -z "$LEASED" ]; then
        # Name every port that was tried. The old message said only "DHCP
        # failed", which on a four-port machine does not say whether it tried
        # one port or all of them — the difference between a dead switch and
        # a cable in the wrong socket.
        echo "WARNING: DHCP failed on every candidate ($CANDIDATES), trying link-local..."
        net_bring_up "$(echo $CANDIDATES | awk '{print $1}')"
        ip addr add 169.254.1.1/16 dev "$IFACE"
    fi
fi

NETADDR="$(ip addr show "$IFACE" | grep 'inet ' | awk '{print $2}')"
if [ -n "$NETADDR" ]; then
    echo "Network: $IFACE $NETADDR $(ip route show default | head -1)"
    stamp "network up"

    # --- BEGIN path nics (covered by tests/initramfs-path-nics.sh)
    # Every other port that is up gets an address too (#450, the master's A
    # for the owner: "use both nics in flowover if they're up"), so the
    # engine's NVMe/TCP connections to the appliance have a path by each NIC
    # on its subnet. Not a bond or bridge port, not one `rd.stormblock.
    # path-skip=` names, only one with carrier; `rd.stormblock.path-nics=off`
    # turns it off. Two NICs on one subnet answer ARP each for its own
    # address only (arp_ignore=1, arp_announce=2, #90's rule). No hostname is
    # sent: the node's name is its uplink's.
    #
    # Beside the rest of the boot, not in front of it (#545: 3.2 s of an X9's
    # reboot, for a port only the appliance's NVMe/TCP uses). Joined before an
    # engine connects to the appliance for its data, and before switch_root,
    # since the lease files go to stormpump.
    _pn_job=""
    path_nics_join() {
        if [ -n "$_pn_job" ]; then
            wait "$_pn_job" 2>/dev/null
            _pn_job=""
        fi
    }
    _pn_sysctl="${STORM_SYSCTL_NET:-/proc/sys/net/ipv4/conf}"
    _pn_script="${STORM_PATH_SCRIPT:-/usr/share/udhcpc/path.script}"
    if [ "${PATH_NICS_MODE:-on}" = off ]; then
        netsay "  path NICs: off (rd.stormblock.path-nics=off)"
    else
        _pn_cand=""
        for _p in $ALL_PHYS; do
            [ "$_p" = "${LEASED:-}" ] && continue
            [ "$_p" = "$IFACE" ] && continue
            [ -e "$NET_SYSFS/$_p/master" ] && continue
            case ",${STORMBLOCK_PATH_SKIP:-}," in
                *",$_p,"*) netsay "  path NIC $_p: skipped (rd.stormblock.path-skip)"; continue ;;
            esac
            [ "$(net_carrier "$_p")" = 1 ] || continue
            _pn_cand="$_pn_cand $_p"
        done
        if [ -n "$_pn_cand" ]; then
            for _f in all $_pn_cand ${IFACE}; do
                [ -d "$_pn_sysctl/$_f" ] || continue
                echo 1 > "$_pn_sysctl/$_f/arp_ignore" 2>/dev/null
                echo 2 > "$_pn_sysctl/$_f/arp_announce" 2>/dev/null
            done
        fi
        if [ -n "$_pn_cand" ]; then
            (
                for _p in $_pn_cand; do
                    if udhcpc -i "$_p" -O mtu -s "$_pn_script" -q -n -t 3 >/dev/null 2>&1; then
                        _pa=$(ip -4 -o addr show dev "$_p" 2>/dev/null | awk '{print $4}' | head -1)
                        netsay "  path NIC $_p: ${_pa:-leased} (an NVMe/TCP path to the appliance when it is on its subnet)"
                    else
                        netsay "  path NIC $_p: no lease - not used"
                    fi
                done
            ) &
            _pn_job=$!
        fi
    fi
    # --- END path nics

    # A name, so this node is distinguishable from the next one.
    #
    # Without it the kernel's hostname is "(none)", and every node on the
    # multicast stream says so — which is fine for one node and useless for
    # the second. DHCP's own name wins when it offers one, because a site that
    # names its machines has already decided. Then DNS, which holds the same
    # decision in the other direction. Only then the MAC — the one identifier
    # a machine has before anyone has told it anything, and a name nobody
    # chose.
    # --- BEGIN node name (covered by tests/initramfs-node-name.sh)
    # Every step says why it gave no name (#238): C2NR0Q2 registered as
    # `storm-06f96d` with a reservation and a confirmed PTR naming it
    # `stormblock1`, and nothing on the console said which step had failed.
    _nr="${STORM_NAME_RUN:-/run}"
    _resolv="${STORM_RESOLV:-/etc/resolv.conf}"
    NODE_NAME=""
    NODE_DOMAIN="$(cat "$_nr/dhcp-domain" 2>/dev/null || true)"
    _opt12="$(cat "$_nr/dhcp-hostname" 2>/dev/null || true)"
    if [ -n "$_opt12" ]; then
        NODE_NAME="${_opt12%%.*}"
        # A server that sends the FQDN in option 12 has said the domain too.
        case "$_opt12" in *.*) [ -n "$NODE_DOMAIN" ] || NODE_DOMAIN="${_opt12#*.}" ;; esac
        echo "  name from DHCP: $NODE_NAME (option 12)"
    else
        echo "  the lease names no host (no option 12)"
    fi

    # Then ask DNS what this address is called.
    #
    # A name is a fact about a network, not about a machine, and the network
    # already holds it: the address this node was just leased has a PTR. A
    # site that names its machines has named this one, and asking is how the
    # node finds out — `storm-<mac>` below is a name nobody chose, which the
    # node made up because it had not asked.
    #
    # The short form, not the FQDN: the domain travels separately, and a
    # hostname carrying it turns up doubled in every certificate subject and
    # log line that appends one.
    if [ -z "$NODE_NAME" ]; then
        MYIP=$(ip -4 -o addr show dev "$IFACE" 2>/dev/null \
               | awk '{ print $4 }' | cut -d/ -f1 | head -1)
        if [ -z "$MYIP" ]; then
            echo "  no IPv4 address on $IFACE: cannot ask DNS what this node is called"
        elif ! grep -q '^nameserver' "$_resolv" 2>/dev/null; then
            # The lease carried no option 6 (microdns#14 on the g16 pool).
            echo "  no DNS server in the lease: cannot ask DNS what $MYIP is called"
        else
            # A second each, three times, with a fresh query (#545): a lost
            # answer was a 5 s wait in nslookup itself, on an X9's every boot.
            # What DNS did answer, even "no such name", is not asked again.
            # Three tries that all timed out leave `$_nr/dns-silent`: no
            # answer is not "no such name" (#545: server8's three were lost
            # to its own link reset, and the console said "no PTR record").
            rm -f "$_nr/dns-silent"
            ns_ask() {
                for _na in 1 2 3; do
                    _no=$(${STORM_DNS_TIMEOUT-timeout 1} nslookup "$1" 2>/dev/null); _nc=$?
                    [ "$_nc" -lt 124 ] && break
                done
                [ "$_nc" -ge 124 ] && : > "$_nr/dns-silent"
                printf '%s\n' "$_no"
            }
            # With or without the root's dot (#559): bind's nslookup prints
            # `name = node1.g16.lo.`, busybox's (the one this image carries)
            # `name = node1.g16.lo`. Taking only the first form named no node
            # from DNS in any release.
            PTRNAME=$(ns_ask "$MYIP" \
                      | sed -n 's/.*name = \([^[:space:]]*\).*$/\1/p' | head -1)
            PTRNAME=${PTRNAME%.}
            # Forward-confirmed, or not at all.
            #
            # A reverse record outlives whatever held the address. This pool
            # hands out 192.168.30.1 and its PTR still said
            # `minint-fsmpc1o.g16.lo` hours after a stormcos node had the
            # lease — a Windows box that held it previously, whose own A
            # record points at .2. Taking a name on the strength of a PTR
            # alone would have named this node after that machine.
            #
            # So the name has to round-trip: whatever the PTR says must
            # resolve back to the address asking. A stale record fails that,
            # and the node falls through to naming itself.
            if [ -z "$PTRNAME" ] && [ -e "$_nr/dns-silent" ]; then
                echo "  DNS did not answer for $MYIP (3 tries of 1 s to $(awk '/^nameserver/ { printf "%s%s", sep, $2; sep = " " }' "$_resolv" 2>/dev/null)): no name from DNS"
            elif [ -z "$PTRNAME" ]; then
                echo "  DNS has no name for $MYIP (no PTR record from $(awk '/^nameserver/ { printf "%s%s", sep, $2; sep = " " }' "$_resolv" 2>/dev/null))"
            else
                # Among its addresses, not equal to the last of them.
                #
                # A node with two NICs on one network has one name and two A
                # records, which is the ordinary arrangement and not a
                # mistake: `stormblock1.g16.lo` answers 192.168.30.1 and
                # 192.168.30.2. Membership is the question forward-confirmed
                # reverse DNS actually asks: does the name the PTR gave resolve
                # back to the address that asked.
                BACK=$(ns_ask "$PTRNAME" \
                       | awk '/^Address: /{ print $2 }')
                if printf '%s\n' "$BACK" | grep -qxF "$MYIP"; then
                    NODE_NAME=${PTRNAME%%.*}
                    case "$PTRNAME" in *.*) [ -n "$NODE_DOMAIN" ] || NODE_DOMAIN="${PTRNAME#*.}" ;; esac
                    echo "  name from DNS: $NODE_NAME ($MYIP, confirmed)"
                else
                    echo "  DNS calls $MYIP '$PTRNAME', which resolves to '$(printf '%s' "${BACK:-nothing}" | tr '\n' ' ')' - ignoring"
                fi
            fi
        fi
    fi

    if [ -z "$NODE_NAME" ]; then
        # The *uplink's* MAC, not the bridge's: a bridge takes a random
        # address until it has a port, so naming a node after it would give
        # the same machine a different name every boot.
        MAC="$(cat "${STORM_SYSNET:-/sys/class/net}/${UPLINK:-$IFACE}/address" 2>/dev/null | tr -d ':')"
        if [ -n "$MAC" ]; then
            NODE_NAME="storm-$(echo "$MAC" | tail -c 7)"
            echo "  nothing named this node: $NODE_NAME, made up from the MAC"
        fi
    fi
    if [ -n "$NODE_NAME" ]; then
        echo "$NODE_NAME" > "${STORM_PROC_SYS:-/proc/sys}/kernel/hostname" 2>/dev/null || true
        echo "  hostname: $NODE_NAME"
        if [ -n "$NODE_DOMAIN" ]; then
            # The node can state its FQDN: the kernel keeps the domain across
            # switch_root, and the running node reads it from there (#238).
            echo "$NODE_DOMAIN" > "${STORM_PROC_SYS:-/proc/sys}/kernel/domainname" 2>/dev/null || true
            echo "  fqdn: $NODE_NAME.$NODE_DOMAIN"
        fi
    fi
    # --- END node name
else
    # An empty summary is the symptom that hid a broken DHCP script for as
    # long as it did; say what it means instead of printing a blank.
    echo "WARNING: $IFACE has no address - nothing on this node will be reachable"
fi

# The clock is stepped once below (the clock step block), after this branch,
# from what the lease offered:
#   /run/ntp-servers   DHCP option 42, if any

fi
fi

# The node's own config, copied for the network step: not kept past it. Set
# only when the boot took the network branch: a boot with no network (a local
# disk, no ip=, no appliance) never read it, and `${STATE_TOML:?}` here
# aborted /init and panicked the kernel (found by ci-no-appliance-verify.sh
# with #427; broken since #229).
[ -n "${STATE_TOML:-}" ] && rm -f "$STATE_TOML" "${STATE_NODE:-}"

# --- BEGIN clock step (covered by tests/initramfs-clock.sh)
# Set the clock once, bounded, before anything reads it (#251).
#
# The X9 blades have no RTC battery: after a power cut the kernel starts at
# whatever the RTC says, which is 2000. The node's own `timesync` keeps the
# clock, but nothing orders it before stormcert's one-shots and fastetcd, and
# they check certificates against it. So the initramfs steps it here, where
# everything after it waits by construction.
#
# It once cost 50 s of a 74 s boot, waiting on a name that would not resolve.
# So: no names. The lease's option-42 servers (addresses by definition), then
# fixed addresses, each try under `timeout`. Worst case is two waits of
# STORM_NTP_WAIT seconds, on a network with no time at all. Never fatal.
#
# A step is written to the RTC, so the next boot of a machine that has one
# starts right. Without a step, a clock before this image was built is
# certainly wrong, and the build date is a better guess than 2000.
#
# stormbootx (v0.12.0+) sets the RTC from NTP itself and says so in a volatile
# EFI variable, StormBootClock (`synced:<server>` or `unsynced`; absent when
# not chain-loaded by it) (#253). When it synced, the clock is not stepped a
# second time, which saves up to STORM_NTP_WAIT seconds per try — unless the
# clock still reads before this image was built, which no synced clock can,
# or rd.stormblock.ntp=always asks for the step anyway. How the clock was set
# is kept in /run/stormblock/clock, one line, for the node.
NTP_FALLBACK="${STORM_NTP_FALLBACK:-162.159.200.1 216.239.35.0}"
NTP_WAIT="${STORM_NTP_WAIT:-3}"
# Wall-clock seconds less uptime: changes only when the clock is set, so the
# difference across a try is the step, not the time the try took.
clock_base() {
    _up=$(cut -d. -f1 "${STORM_UPTIME:-/proc/uptime}" 2>/dev/null)
    echo $(( $(date +%s) - ${_up:-0} ))
}
# servers... -> 0 when ntpd set the clock; CLOCK_FROM = who answered
clock_try() {
    [ $# -gt 0 ] || return 1
    _args=""
    for _s in "$@"; do _args="$_args -p $_s"; done
    # The group's stderr to /dev/null: ash says "Terminated" when timeout
    # kills ntpd, and that is not news for the console.
    { _out=$(timeout "$NTP_WAIT" ntpd -n -q -d $_args 2>&1); _rc=$?; } 2>/dev/null
    [ "$_rc" = 0 ] || return 1
    CLOCK_FROM=$(printf '%s\n' "$_out" | sed -n 's/.*reply from \([^: ]*\).*/\1/p' | tail -1)
    [ -n "$CLOCK_FROM" ] || CLOCK_FROM=$(echo "$*" | tr ' ' ',')
    return 0
}
# What stormbootx said about the clock: "synced <server>", "unsynced" or
# nothing (#253).
clock_firmware() {
    _f="${EFIVARS:-${STORM_EFIVARS:-/sys/firmware/efi/efivars}}/StormBootClock-${STORMBOOT_GUID:-ab361f54-0166-44a4-a088-1ac22e98ab76}"
    [ -r "$_f" ] || return 0
    _v=$(tail -c +5 "$_f" 2>/dev/null | tr -d '\000\n\r ')
    case "$_v" in
        unsynced) echo unsynced ;;
        synced:*[!A-Za-z0-9._:-]*) echo "  ignoring StormBootClock: '$_v' is not a server" >&2 ;;
        synced:?*) echo "synced ${_v#synced:}" ;;
        "") ;;
        *) echo "  ignoring StormBootClock: '$_v'" >&2 ;;
    esac
}
clock_note() { # one line: how this boot's clock was set, for the node (#253)
    _st="${STORM_CLOCK_STATE:-/run/stormblock/clock}"
    mkdir -p "$(dirname "$_st")" 2>/dev/null
    echo "$*" > "$_st" 2>/dev/null || true
}
clock_step() { # $1 = the node's address, empty when there is no network
    CLOCK_FROM=""
    _stepped=""
    _dhcp=$(cat "${STORM_NTP_SERVERS:-/run/ntp-servers}" 2>/dev/null)
    _fw=$(clock_firmware)
    _fwfloor=$(cat "${STORM_BUILD_DATE:-/etc/stormblock/build-date}" 2>/dev/null)
    case "$_fw" in
        synced\ *)
            echo "clock: firmware synced from ${_fw#synced } ($(date -u '+%Y-%m-%d %H:%M:%S') UTC)"
            case "$_fwfloor" in ''|*[!0-9]*) _fwfloor=0 ;; esac
            if [ "${NTP_MODE:-}" = always ]; then
                echo "  stepped again anyway (rd.stormblock.ntp=always)"
            elif [ "$(date +%s)" -lt "$_fwfloor" ]; then
                echo "  WARNING: but the clock reads before this image was built: stepping it"
            else
                clock_note "firmware ${_fw#synced }"
                return 0
            fi ;;
        unsynced) echo "clock: firmware did not sync" ;;
    esac
    case "${NTP_MODE:-}:$1" in
        off:*|0:*|no:*) echo "Clock: not stepped (rd.stormblock.ntp=$NTP_MODE)" ;;
        *:)             echo "Clock: not stepped (no network)" ;;
        *:169.254.*)    echo "Clock: not stepped (link-local address only)" ;;
        *)
            _before=$(clock_base)
            # shellcheck disable=SC2086 # word lists on purpose
            if { [ -n "$_dhcp" ] && clock_try $_dhcp; } || clock_try $NTP_FALLBACK; then
                _d=$(( $(clock_base) - _before ))
                [ "$_d" -ge 0 ] && _d="+$_d"
                echo "clock stepped by $_d s from $CLOCK_FROM ($(date -u '+%Y-%m-%d %H:%M:%S') UTC)"
                clock_note "ntp $CLOCK_FROM"
                if hwclock -w -u >/dev/null 2>&1; then
                    echo "  RTC written (UTC)"
                else
                    echo "  RTC not written (no RTC, or it refused)"
                fi
                _stepped=1
            else
                echo "WARNING: no time server answered within ${NTP_WAIT}s each (${_dhcp:+$_dhcp; }$NTP_FALLBACK)"
            fi ;;
    esac
    [ -n "$_stepped" ] && return 0
    clock_note "unset"
    _floor=$(cat "${STORM_BUILD_DATE:-/etc/stormblock/build-date}" 2>/dev/null)
    case "$_floor" in ''|*[!0-9]*) return 0 ;; esac
    _now=$(date +%s)
    [ "$_now" -lt "$_floor" ] || return 0
    _was=$(date -u -d "@$_now" '+%Y-%m-%d %H:%M:%S' 2>/dev/null || echo "$_now")
    if date -u -s "@$_floor" >/dev/null 2>&1; then
        clock_note "build-date"
        echo "WARNING: ************************************************************"
        echo "WARNING: CLOCK WAS $_was UTC, BEFORE THIS IMAGE WAS BUILT."
        echo "WARNING: SET TO THE BUILD DATE $(date -u '+%Y-%m-%d %H:%M:%S') UTC - NOT THE REAL TIME."
        echo "WARNING: ************************************************************"
    else
        echo "WARNING: clock is $_was UTC, before this image was built, and could not be set"
    fi
    return 0
}
# --- END clock step
# What came after "network up": this boot's name, and any wait for its DNS.
stamp "node named"
clock_step "${NETADDR:-}"
stamp "clock"

# Start stormblock with ublk export
echo "Starting StormBlock..."
if [ "$BOOT_MODE" = "local" ]; then
    # One identity for every connect this boot makes, rather than threading it
    # through each call. Composed by the firmware, echoed here: the format
    # lives in stormbootx and nothing re-derives it.
    if [ -n "$HOSTNQN" ]; then
        export STORMBLOCK_HOST_NQN="$HOSTNQN"
        echo "Host NQN: $HOSTNQN"
    fi

    # Which appliance to ask, when this machine has no slab of its own.
    #
    # Never baked into the image. An address in a pallet member is an image
    # that belongs to one network, and the moment there are two networks it
    # is an image per network - the same mistake as a service tag on the
    # command line, one level up.
    #
    # So the node asks the network it is actually on, and every source it
    # tries is one a network either already provides or can provide without
    # being rebuilt:
    #
    #   rd.stormblock.boothost=   an operator overriding, or a lab with no DHCP
    #   StormBootEngine           the engine that answered the firmware on this
    #                             boot (an EFI variable, stormbootx#183)
    #   DHCP option 17            root-path, when the lease carries a URL
    #   boothost.<search domain>  one A record, and the name is the same
    #                             everywhere - each network answers with its own
    #   the DHCP next-server      what the lease named for booting
    #   the DHCP server itself    the last thing known to be up and listening
    #   a multicast query         only with rd.stormblock.discover=on (#104):
    #                             whatever engine serving boot claims answers
    #
    # None of them is trusted on sight: each is *asked*, and the first that
    # answers as an engine is the appliance. A candidate that is right by
    # coincidence and one that is right by configuration are the same thing
    # to a node that has to boot, and a candidate that is wrong costs three
    # seconds. That is what makes this work on a network nobody prepared:
    # with no record and no option 17, the DHCP server is tried, and on a
    # small network it is very often the appliance.
    # --- BEGIN appliance discovery (covered by tests/initramfs-no-appliance.sh)
    # Why there is no appliance, when there is none: said again wherever it
    # matters (the release check it skips, a disk that cannot boot, #294).
    BOOTHOST_WHY=""
    if [ -n "${ISO:-}" ] && [ -z "$BOOTHOST" ]; then
        BOOTHOST_WHY="booting the release from the ISO (rd.stormblock.iso=$ISO): no appliance is asked"
        echo "No appliance: $BOOTHOST_WHY (#442)"
    fi
    if [ -z "$BOOTHOST" ] && [ -z "${ISO:-}" ]; then
        # The boot port first (#524): :9090 goes TLS, which this cannot speak,
        # and an engine with no boot port still answers plain there.
        BOOTPORTS="${BOOTPORT:-9089 9090}"
        at_bootports() { # host -> its URLs, one per port
            for _p in $BOOTPORTS; do printf ' http://%s:%s' "$1" "$_p"; done
        }
        CANDIDATE_HOSTS=""
        [ -s "${STORM_BOOTHOST_FILE:-/run/stormblock-boothost}" ] \
            && CANDIDATE_HOSTS="$(cat "${STORM_BOOTHOST_FILE:-/run/stormblock-boothost}")"
        [ -n "${FW_ENGINE:-}" ] && CANDIDATE_HOSTS="http://$FW_ENGINE $CANDIDATE_HOSTS"
        # The network named its boothost: it is there to be asked, so a
        # silence is a link that has just come up (server8's ConnectX-3:
        # carrier, then ARP, then forge), not an answer. Ask again for a
        # while before going on without it (#294).
        NAMED_HOST="$CANDIDATE_HOSTS"
        # Qualified from the lease's own search domain rather than left to the
        # resolver: a short name that fails to resolve looks exactly like an
        # appliance that is down, and the two want different answers.
        # Say what is actually known before guessing from it.
        #
        # The last two boots failed here and the message named the candidates
        # without naming what they were built from, so the same wrong theory
        # was fixed twice. A resolver that was never configured and a domain
        # that was never offered produce the same symptom — a name that does
        # not resolve — and they need different fixes.
        echo "  resolver:  $(tr '\n' ' ' < /etc/resolv.conf 2>/dev/null || echo 'no /etc/resolv.conf')"
        echo "  from DHCP: domain='$(cat /run/dhcp-domain 2>/dev/null)' dns='$(cat /run/dhcp-dns 2>/dev/null)'"

        BOOTDOM=$(cat /run/dhcp-domain 2>/dev/null)
        [ -n "$BOOTDOM" ] || BOOTDOM=$(awk '/^search/ { print $2; exit }' /etc/resolv.conf 2>/dev/null)
        # Failing that, ask the resolver what it calls itself. A nameserver's
        # own address is the one piece of DNS configuration every lease
        # carries, and its PTR names the domain it serves — `192.168.31.252`
        # is `dns.g16.lo`, so the domain is there for the asking without the
        # server having to offer option 15 or 119 at all.
        if [ -z "$BOOTDOM" ]; then
            for ns in $(awk '/^nameserver/ { print $2 }' /etc/resolv.conf 2>/dev/null); do
                # The dot is optional, as in the node name's PTR (#559).
                BOOTDOM=$(nslookup "$ns" 2>/dev/null | sed -n 's/.*name = [^.[:space:]]*\.\([^[:space:]]*\).*$/\1/p' | head -1)
                BOOTDOM=${BOOTDOM%.}
                [ -n "$BOOTDOM" ] && { echo "  domain from the resolver's own PTR: $BOOTDOM"; break; }
            done
        fi
        [ -n "$BOOTDOM" ] && CANDIDATE_HOSTS="$CANDIDATE_HOSTS$(at_bootports "boothost.$BOOTDOM")"
        CANDIDATE_HOSTS="$CANDIDATE_HOSTS$(at_bootports boothost)"
        for f in /run/dhcp-siaddr /run/dhcp-serverid; do
            [ -s "$f" ] && CANDIDATE_HOSTS="$CANDIDATE_HOSTS$(at_bootports "$(cat "$f")")"
        done
        # Last, and only when asked (#104, the master's decision B): what
        # answers a query on the multicast group. Unauthenticated - anyone
        # on the segment can answer - so never without
        # rd.stormblock.discover=on, and asked /api/v1/health like the rest.
        if [ "${DISCOVER:-}" = on ]; then
            FOUND=$("${STORM_STORMBLOCK:-/usr/sbin/stormblock}" discover 2>/dev/null | tr '\n' ' ')
            if [ -n "${FOUND% }" ]; then
                echo "  multicast discovery (rd.stormblock.discover=on) heard: $FOUND"
                CANDIDATE_HOSTS="$CANDIDATE_HOSTS $FOUND"
            else
                echo "  multicast discovery (rd.stormblock.discover=on): nothing answered"
            fi
        fi
        BH_WAIT=0
        [ -n "$NAMED_HOST" ] && BH_WAIT="${STORM_BOOTHOST_WAIT:-90}"
        BH_START=$(date +%s)
        BH_PASS=0
        while :; do
            BH_PASS=$((BH_PASS + 1))
            for c in $CANDIDATE_HOSTS; do
                case "$c" in
                nvme-tcp://*) BOOTHOST="$c"; break ;;
                esac
                # Two paths, because an appliance that predates the health
                # endpoint answers 404 to it and would be passed over. `slabs`
                # is not a health check — it reads state — but it is
                # engine-specific and it exists everywhere, so it settles the
                # question for an appliance that has not been updated yet.
                if wget -q -T 3 -O /dev/null "$c/api/v1/health" 2>/dev/null \
                   || wget -q -T 3 -O /dev/null "$c/api/v1/slabs" 2>/dev/null; then
                    BOOTHOST="$c"
                    break
                fi
                [ "$BH_PASS" = 1 ] && echo "  no engine at $c"
            done
            [ -n "$BOOTHOST" ] && break
            BH_ELAPSED=$(( $(date +%s) - BH_START ))
            [ "$BH_ELAPSED" -ge "$BH_WAIT" ] && break
            [ "$BH_PASS" = 1 ] && echo "  the network names $NAMED_HOST as its boothost and it did not answer;" \
                                     "asking again for up to ${BH_WAIT}s"
            sleep "${STORM_BOOTHOST_RETRY:-3}"
        done
        if [ -n "$BOOTHOST" ]; then
            [ "$BH_PASS" -gt 1 ] && echo "  $BOOTHOST answered after $(( $(date +%s) - BH_START ))s ($BH_PASS tries)"
            echo "Appliance: $BOOTHOST"
            # boot-local claims a fresh clone from it when this disk's
            # records name extents a cut-short flow-over never moved (#171).
            export STORMBLOCK_BOOTHOST="$BOOTHOST"
        else
            if [ -n "$NAMED_HOST" ]; then
                BOOTHOST_WHY="the boothost the network names ($NAMED_HOST) did not answer in $(( $(date +%s) - BH_START ))s ($BH_PASS tries)"
            else
                BOOTHOST_WHY="no appliance answered (tried:$CANDIDATE_HOSTS)"
            fi
            echo "No appliance: $BOOTHOST_WHY"
        fi
    fi
    # Left for the running node, whichever way it was found (#506). PID 1 asks
    # it for the boot intent before a kexec reboot (stormpump#186), and its own
    # rule cannot find an appliance that option 17 or the DHCP server named.
    # /run survives switch_root. The URL alone, one line; only http://, which is
    # all the reader takes: an nvme-tcp:// boothost has no API to ask. With no
    # appliance, no file. A failure here costs a slower reboot, never this boot.
    case "$BOOTHOST" in
    http://*)
        { mkdir -p "${STORM_RUN:-/run/stormblock}" \
            && echo "$BOOTHOST" > "${STORM_RUN:-/run/stormblock}/appliance"; } 2>/dev/null \
            || echo "  WARNING: could not leave $BOOTHOST in ${STORM_RUN:-/run/stormblock}/appliance"
        ;;
    esac
    # --- END appliance discovery

    # An explicit, one-shot wipe.
    #
    # There is no other way to clear a drive. `/dev` inside a container is
    # minimal — `/dev/sda` there is a regular empty file, so a shell on the
    # running node reads zero bytes from it and `blockdev` answers
    # "Inappropriate ioctl for device". The initramfs is the only place with
    # the real device.
    #
    # It has to be asked for by name, every time, and it is never a policy:
    # this clears the front and back of a disk, which is the partition table
    # and the first slab superblock. Nothing infers it and nothing retries it.
    if [ -n "${WIPE:-}" ] && [ -n "${WIPE_DONE:-}" ]; then
        : # a wipe runs once per boot, never per retry
    elif [ -n "${WIPE:-}" ] && [ -b "$WIPE" ]; then
        WIPE_DONE=1
        # Say which device, by size, before touching it. `/dev/sda` is not a
        # stable identity on this hardware — it has been the 2 TB disk and it
        # has been the iDRAC virtual floppy — and a wipe that reports success
        # against the wrong one is the worst outcome available here.
        echo "Wiping the partition table and slab headers on $WIPE (rd.stormblock.wipe)"
        echo "  device:  $(blockdev --getsize64 "$WIPE" 2>/dev/null || echo "size unknown") bytes"
        dd if=/dev/zero of="$WIPE" bs=1M count=8 conv=fsync 2>/dev/null \
            && echo "  front cleared"
        END=$(( $(blockdev --getsize64 "$WIPE" 2>/dev/null || echo 0) / 1048576 - 8 ))
        [ "$END" -gt 0 ] && dd if=/dev/zero of="$WIPE" bs=1M count=8 seek="$END" conv=fsync \
            2>/dev/null && echo "  back cleared (the mirror GPT)"
        # Read it back, because "dd exited 0" is not "the bytes are gone".
        #
        # The first wipe printed `front cleared` and `back cleared` and the
        # very next boot still found a GPT on the drive with a data slab in
        # partition 1 — read off the device itself, not out of the kernel's
        # cached table. One of those two statements was false and nothing in
        # the log said which. So: count the non-zero bytes in the sector the
        # GPT header lives in, and in the protective MBR before it.
        for probe in 0 1; do
            left=$(dd if="$WIPE" bs=512 skip="$probe" count=1 2>/dev/null \
                   | tr -d '\000' | wc -c)
            if [ "${left:-1}" -eq 0 ]; then
                echo "  LBA $probe: clear"
            else
                echo "  LBA $probe: $left byte(s) still set — THE WIPE DID NOT TAKE"
            fi
        done
        # Clearing the bytes is not clearing the partition table.
        #
        # The kernel read that table when it saw the disk, and it keeps it:
        # /dev/sda1 and /dev/sda2 stay, `blkid` still names them, and anything
        # that asks the *kernel* what is on this drive gets the answer from
        # before the wipe. So the wipe ran, reported "front cleared", and the
        # very next step still refused the drive:
        #
        #     refusing to format /dev/sda for flow-over: /dev/sda partition 1
        #     (stormblock-data) is typed as a stormblock data slab
        #
        # naming a partition that no longer existed on the disk it named.
        if blockdev --rereadpt "$WIPE" 2>/dev/null; then
            echo "  partition table re-read - the kernel now sees a blank drive"
        else
            # A drive with something open on it refuses the re-read, and then
            # the stale table is still live: say so rather than let the next
            # step fail describing partitions that are already gone.
            echo "  WARNING: the kernel would not re-read $WIPE's partition table."
            echo "           Its old partitions are still live; a reboot clears them."
        fi
    elif [ -n "${WIPE:-}" ]; then
        echo "rd.stormblock.wipe=$WIPE is not a block device - ignoring"
    fi

    # --- BEGIN boothost claim
    # Ask the appliance which image this machine boots, and claim it: sets
    # CLAIMED to the attach URI. A function because two places ask (#236): the
    # diskless path below, and the local-slab probe, which has to know what
    # this machine is assigned before it can tell an install from a reboot.
    # Returns non-zero, having said why, rather than dropping to a shell: the
    # probe's caller still has a local disk to boot.
    CLAIMED=""
    # --- BEGIN iso claim (covered by tests/initramfs-iso.sh)
    # An install from an attached release ISO (#442; owner's option 1): the
    # flavour's composed disk on it is the claim, read off the ISO as a drive
    # (`stormdist://`, every chunk checked against the release key built into
    # this image) and flowed over exactly as a forge clone is. The flavour is
    # the install-config's networking.networkType, cilium when it says none.
    iso_flavour() {
        _ifc=""
        for _f in "${INSTALL_CONFIG_STAGED:-}" "${INSTALL_CONFIG_FORGE:-}"; do
            [ -n "$_f" ] && [ -f "$_f" ] && { _ifc="$_f"; break; }
        done
        _ifv=""
        [ -n "$_ifc" ] && _ifv=$(awk '
            /^[^ \t#]/ { net = ($0 ~ /^networking:/) }
            net && /^[ \t]+networkType:/ { v = $0; sub(/^[ \t]+networkType:[ \t]*/, "", v); sub(/[ \t]+#.*$/, "", v)
                gsub(/["'"'"']/, "", v); print v; exit }' "$_ifc")
        case "$_ifv" in ''|*[!a-z0-9-]*) echo cilium ;; *) echo "$_ifv" ;; esac
    }
    iso_claim() {
        _ik="${STORM_RELEASE_KEY:-/etc/stormblock/release-key.pub}"
        if [ ! -s "$_ik" ]; then
            echo "ISO: this initramfs carries no release key - an ISO is never read unchecked (#442)"
            return 1
        fi
        _idev="$ISO"
        if [ "$_idev" = auto ]; then
            _idev=""
            for _s in "${STORM_SYS_BLOCK:-/sys/block}"/sr*; do
                [ -e "$_s/size" ] || continue
                [ "$(cat "$_s/size" 2>/dev/null || echo 0)" -gt 0 ] || continue
                _idev="${STORM_DEV:-/dev}/${_s##*/}"
                break
            done
            if [ -z "$_idev" ]; then
                echo "ISO: no CD with media (rd.stormblock.iso=auto); name the device: rd.stormblock.iso=/dev/sdX"
                return 1
            fi
        fi
        _ifl=$(iso_flavour)
        CLAIMED="stormdist://$_idev?flavour=$_ifl&key=$_ik"
        echo "ISO: the release on $_idev, flavour $_ifl: its disk is read off the ISO and flowed over;"
        echo "  the ISO stays attached until the flow-over ends (#442)"
    }
    # --- END iso claim
    boothost_claim() {
        [ -n "$CLAIMED" ] && return 0
        if [ -n "${ISO:-}" ]; then
            iso_claim
            return $?
        fi
        # The identity is not worked out here. stormbootx named the machine
        # and claimed on it before Linux existed; this asks again in its own
        # right — the firmware's block device went with the UEFI that
        # published it — but on the *same* name, handed down rather than
        # rediscovered (the boot identity block, #249). Two implementations
        # of "who is this machine" drift, and they did: on a MicroCloud blade
        # the firmware's name is server8 and SMBIOS says the chassis serial.
        if [ "$BOOTTAG_FROM" = firmware ] && [ -r "${STORM_DMI:-/sys/class/dmi/id}/product_serial" ]; then
            _serial=$(tr -d " \n" < "${STORM_DMI:-/sys/class/dmi/id}/product_serial")
            [ -n "$_serial" ] && [ "$_serial" != "$BOOTTAG" ] \
                && echo "  SMBIOS serial $_serial is not used: the firmware claimed as $BOOTTAG"
        fi
        #
        # When nothing handed it down - a loader older than #249, or no
        # stormbootx at all - read it where the old firmware read it, and
        # say that it is a guess. SMBIOS type 1 serial is the Dell service
        # tag. It is not a machine's identity on a chassis that shares one.
        if [ -z "$BOOTTAG" ] && [ -r "${STORM_DMI:-/sys/class/dmi/id}/product_serial" ]; then
            BOOTTAG=$(tr -d " \n" < "${STORM_DMI:-/sys/class/dmi/id}/product_serial")
            # "Not Specified" and friends are what firmware writes when it has
            # nothing to say, and they are not a machine's identity: every VM
            # from one hypervisor would answer the same string and claim each
            # other's images.
            case "$BOOTTAG" in
            NotSpecified|Default*|None|Unknown|ToBeFilledByO.E.M.|"") BOOTTAG="" ;;
            esac
            [ -n "$BOOTTAG" ] && BOOTTAG_FROM=smbios \
                && echo "Service tag from SMBIOS: $BOOTTAG (a guess: the firmware handed no name down)"
        fi
        # No serial? Use the SMBIOS UUID (stormcos#46).
        #
        # A Dell has a service tag and a VM has none — Proxmox sets `uuid=`
        # and leaves `serial=` empty — so a machine that is not hardware could
        # not be told which image was its own at all. It dropped to a shell
        # saying SMBIOS had no tag, which is true and not useful.
        #
        # The UUID is the same *kind* of fact: one per machine rather than per
        # interface, stable across a NIC being replaced, and already set by
        # every hypervisor. A MAC was the other candidate and is worse on both
        # counts — a machine with two NICs has two identities, and replacing a
        # card changes who the machine is for no reason anyone would expect.
        #
        # Serial first, so a deliberately-assigned name wins over a generated
        # hex string: `boothost/flow-1` is readable and `boothost/28bae105-…`
        # is not, and on hardware the serial *is* the service tag, so nothing
        # about the Dell path changes.
        if [ -z "$BOOTTAG" ] && [ -r "${STORM_DMI:-/sys/class/dmi/id}/product_uuid" ]; then
            BOOTTAG=$(tr -d " \n" < "${STORM_DMI:-/sys/class/dmi/id}/product_uuid")
            [ -n "$BOOTTAG" ] && BOOTTAG_FROM=smbios \
                && echo "Machine UUID from SMBIOS: $BOOTTAG (a guess: the firmware handed no name down)"
        fi
        if identity_guessed; then
            echo "  a guessed name boots, and installs over no disk that carries a slab (#249)"
        fi
        [ -n "$BOOTTAG" ] && export STORMBLOCK_BOOT_TAG="$BOOTTAG"
        if [ -z "$BOOTTAG" ]; then
            echo "Nothing identifies this machine to $BOOTHOST:"
            echo "  not on the command line (rd.stormblock.tag=), no SMBIOS serial,"
            echo "  and no SMBIOS UUID. On a VM, set one:"
            echo "    qm set <id> --smbios1 serial=\$(printf %s <name> | base64),base64=1"
            return 1
        fi
        # The host NQN follows the tag the same way, in the format stormbootx
        # composes (src/main.rs): what the firmware presented on its connect
        # is what Linux presents on its own.
        if [ -z "$HOSTNQN" ]; then
            HOSTNQN="nqn.2026-09.lo.storm:host-$BOOTTAG"
            export STORMBLOCK_HOST_NQN="$HOSTNQN"
            echo "Host NQN: $HOSTNQN (from the machine's name)"
        fi
        echo "Asking $BOOTHOST which image $BOOTTAG boots..."
        CLAIMED=$("${STORM_STORMBLOCK:-/usr/sbin/stormblock}" boot-claim --boothost "$BOOTHOST" --tag "$BOOTTAG")
        if [ -z "$CLAIMED" ]; then
            echo "No image is assigned to $BOOTTAG on $BOOTHOST"
            return 1
        fi
        echo "  claimed: $CLAIMED"
    }
    # --- END boothost claim

    # --- BEGIN boot hook (covered by tests/initramfs-boot-hook.sh)
    #
    # Ask an installed hook where this node boots from, *before* probing the
    # device the command line names (#109).
    #
    # The probe below is deliberately narrow: it asks whether the one device
    # the cmdline names is a slab this node can boot. That is the right
    # question for the image the cmdline belongs to and the wrong one for a
    # machine, three ways, all of them seen on hardware:
    #
    #   - The cmdline is a pallet member and is identical on every machine
    #     that boots the image, so `rd.stormblock.slab=/dev/sda2` is a guess
    #     about enumeration order. The slab may be on another disk entirely.
    #   - A slab is not the same thing as a bootable disk. One formatted and
    #     never filled answers "2047 slots, 2047 free" and boots nothing.
    #   - Nothing in a slab superblock records an owner, so a disk moved
    #     between chassis is indistinguishable from one that was always here
    #     — and the hostname on it is the node CA's subject CN.
    #
    # A hook can answer all three, because it may look wherever it likes.
    # This takes a dependency on no particular one: anything executable in
    # /etc/stormblock/boot.d runs, in order, and /sbin/zeroboot is tried last
    # because that is the hook that exists today. Install nothing and this
    # loop does nothing — the probe below decides exactly as it always has.
    #
    #   exit 0   ZB_ACTION=boot-local, with ZB_SLAB (and ZB_SLAB_ID,
    #            ZB_VOLUME, ZB_DRIVE, which are reported)
    #   exit 2   ZB_ACTION=ask-appliance, with ZB_REASON
    #   exit 1   ZB_ACTION=error, with ZB_REASON
    #
    # A deciding hook may also name a drive this node could take, in
    # ZB_TAKEABLE — see the assimilation policy further down. It travels with
    # *either* decision, and in practice with `ask-appliance`: a node with
    # nothing of its own boots from the appliance and assimilates a blank
    # drive on the way, which is one boot, not two.
    #
    # Anything else — a hook that exits 0 and names no slab, or names one
    # that is not here — is treated as an error: the next hook runs, and with
    # none left the probe decides. A hook is asked, never obeyed blindly.
    #
    # **Nothing a hook prints is executed.** The contract is `KEY='value'`
    # lines because the consumer is busybox `sh` with no `jq`, and the
    # obvious reading of that is `eval "$(hook boot)"` — but this is PID 1,
    # and there `eval` makes a stray log line on stdout a command this shell
    # runs as root before there is a system to run it on. The four values
    # wanted are read out with `sed` instead. The worst a misbehaving hook
    # can do is be ignored.
    hook_value() { # key -> the last value the hook printed for it
        printf '%s\n' "$HOOK_OUT" \
            | sed -n "s/^$1=//p" \
            | tail -n 1 \
            | sed "s/^'//; s/'$//; s/'\\\\''/'/g"
    }
    HOOK_DECIDED=""
    HOOK_TAKEABLE=""
    for hook in "${STORM_BOOT_HOOK_DIR:-/etc/stormblock/boot.d}"/* \
                "${STORM_BOOT_HOOK_LEGACY:-/sbin/zeroboot}"; do
        [ -n "$HOOK_DECIDED" ] && break
        [ -f "$hook" ] && [ -x "$hook" ] || continue
        echo "Boot hook: $hook"
        # stdout is captured; stderr and /dev/kmsg are the hook's own voice
        # and go straight to the console, which is where its progress belongs.
        HOOK_OUT=$("$hook" boot)
        HOOK_RC=$?
        ZB_ACTION=$(hook_value ZB_ACTION)
        ZB_REASON=$(hook_value ZB_REASON)
        case "$HOOK_RC" in
        0)
            case "$ZB_ACTION" in
            ""|boot-local) ;;
            *)
                echo "  exited 0 but said '$ZB_ACTION' - ignoring it"
                continue
                ;;
            esac
            ZB_SLAB=$(hook_value ZB_SLAB)
            if [ -z "$ZB_SLAB" ]; then
                echo "  says boot-local and names no slab - ignoring it"
                continue
            fi
            case "$ZB_SLAB" in
            *://*) ;;
            *)
                if [ ! -e "$ZB_SLAB" ]; then
                    echo "  says boot from $ZB_SLAB, which is not on this machine - ignoring it"
                    continue
                fi
                ;;
            esac
            SLAB="$ZB_SLAB"
            HOOK_DECIDED="local"
            HOOK_TAKEABLE=$(hook_value ZB_TAKEABLE)
            ZB_SLAB_ID=$(hook_value ZB_SLAB_ID)
            ZB_DRIVE=$(hook_value ZB_DRIVE)
            ZB_VOLUME=$(hook_value ZB_VOLUME)
            echo "  boot local: $SLAB${ZB_DRIVE:+ (drive $ZB_DRIVE)}${ZB_SLAB_ID:+ slab $ZB_SLAB_ID}"
            # The cmdline wins when it named a volume: that is an operator
            # saying *which*, and the hook is answering *where*.
            if [ -n "$ZB_VOLUME" ] && [ -z "$VOLUME" ]; then
                VOLUME="$ZB_VOLUME"
                echo "  boot volume: $VOLUME (named by the hook)"
            fi
            ;;
        2)
            SLAB=""
            HOOK_DECIDED="appliance"
            HOOK_TAKEABLE=$(hook_value ZB_TAKEABLE)
            echo "  ask the appliance${ZB_REASON:+: $ZB_REASON}"
            ;;
        *)
            echo "  failed (exit $HOOK_RC)${ZB_REASON:+: $ZB_REASON} - carrying on without it"
            ;;
        esac
    done
    # --- END boot hook

    # One image, two lives, one command line.
    #
    # A node netboots once to install itself and then boots from the disk it
    # installed onto — with the same cmdline, because the cmdline is a pallet
    # member and there is only one of it. So the local slab is tried first and
    # the appliance is the fallback: on the bootstrap boot the disk holds no
    # slab and the node asks, and after the install it does, so the node stops
    # asking. Nothing has to be rewritten between the two.
    #
    # Existence is not the test. The R230 that found this has a 2 TB disk with
    # four partitions on it from a previous life, so /dev/sda is very much
    # there and is not a slab.
    # A hook that decided is not second-guessed here: it looked at more than
    # this can — the whole of /sys/block, the ESP, the loader entry, whose
    # disk it is — and a probe that can only re-ask the narrower question
    # would overrule a better answer with a worse one.
    storage_serve
    # --- BEGIN local-slab probe (covered by tests/initramfs-boot-hook.sh)
    SB="${STORM_STORMBLOCK:-/usr/sbin/stormblock}"
    # A disk this node cannot boot: with an appliance, ask it instead; with
    # none, stop here and say why (#294) — handing it to `boot-local` ended
    # in an engine exit whose error scrolled off the screen.
    PROBE_STOP=""
    probe_fallback() { # what is wrong with the disk
        if [ -n "$BOOTHOST" ]; then
            echo "$1 - asking $BOOTHOST instead"
            SLAB=""
        else
            PROBE_STOP="$1"
        fi
    }
    # --- BEGIN system moved (covered by tests/initramfs-system-moved.sh)
    # A drive this node's system was moved off (#350, stormdrive's
    # move-system) keeps a pointer to the drive it went to. Booted from it
    # (the BIOS boot order not changed yet), the boot follows the pointer and
    # boots the moved system, never the stale drive, and says it urgently;
    # health carries it until a boot comes from the new drive.
    BOOT_ORDER_FILE="${STORM_RUN:-/run/stormblock}/boot-order.json"
    if [ -z "$HOOK_DECIDED" ] && [ -n "$SLAB" ]; then
        case "$SLAB" in
        *://*) ;;
        *)
            _md=$(disk_of "$SLAB")
            _mto=$("${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab moved "$_md" 2>/dev/null); _mrc=$?
            if [ "$_mrc" -eq 0 ]; then
                _mto=$(printf '%s\n' "$_mto" | tail -n 1)
                echo "URGENT: this node's system was moved off $_md to $_mto (#350)."
                echo "URGENT: SET THE BIOS BOOT ORDER TO $_mto. Booting the moved system from it now."
                mkdir -p "${BOOT_ORDER_FILE%/*}"
                printf '{"set_to": "%s", "booted_from": "%s", "message": "set BIOS boot order to %s"}\n' \
                    "$_mto" "$_md" "$_mto" > "$BOOT_ORDER_FILE"
                SLAB="$_mto"
            elif [ "$_mrc" -eq 2 ]; then
                echo "URGENT: this node's system was moved off $_md, to a drive that is not on this machine (#350):"
                printf '%s\n' "$_mto" | sed 's/^/  /'
                mkdir -p "${BOOT_ORDER_FILE%/*}"
                printf '{"set_to": null, "booted_from": "%s", "message": "the system moved off %s to a drive not here"}\n' \
                    "$_md" "$_md" > "$BOOT_ORDER_FILE"
                probe_fallback "$_md is a drive the system moved off, and the drive it went to is not here"
            fi
            ;;
        esac
    fi
    # --- END system moved
    # The node's two drives (#402): the drive named and the one holding its
    # other half, each found from the other by slab id. The boot goes through
    # the drive with the system half (where the root is), the other beside it
    # (PARTNER). A named drive with only a data half boots via its partner.
    PARTNER=""
    PAIRED_SLAB=""
    if [ -z "$HOOK_DECIDED" ] && [ -n "$SLAB" ]; then
        case "$SLAB" in
        *://*) ;;
        *)
            _pd=$(disk_of "$SLAB")
            if PARTNER=$(partner_of "$_pd"); then
                if carries_system_half "$_pd" && carries_system_half "$PARTNER"; then
                    echo "$_pd and $PARTNER are this node's system pair, each a whole node disk: booting through $_pd (#350)"
                elif carries_system_half "$_pd"; then
                    echo "$_pd holds this node's system half, $PARTNER its data half (#402)"
                else
                    echo "$_pd holds this node's data half, $PARTNER its system half: booting through $PARTNER (#402)"
                    SLAB="$PARTNER"
                    PARTNER="$_pd"
                fi
                PAIRED_SLAB="$SLAB"
            elif data_partner_missing "$_pd" && data_half_wait "$_pd"; then
                # Late, and here now (#775): the boot goes on as with it.
                echo "$_pd holds this node's system half, $PARTNER its data half (#402)"
                PAIRED_SLAB="$SLAB"
            else
                PARTNER=""
                # One drive of a system pair, its other missing (#350): it
                # boots alone, and says so - never silently.
                if carries_system_half "$_pd" && "${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab list "$_pd" 2>/dev/null | grep -q "role=data" \
                   && "${STORM_STORMBLOCK:-/usr/sbin/stormblock}" slab partner "$_pd" 2>/dev/null | grep -q "is on no drive here"; then
                    echo "WARNING: SYSTEM PAIR DEGRADED: the other drive of $_pd's pair is not on this machine."
                    echo "  Booting from $_pd alone; every volume runs on one copy until it is back or replaced (#350)."
                fi
            fi
            ;;
        esac
    fi
    # --- BEGIN stale set (covered by tests/initramfs-stale-set.sh)
    # A node-data set this boot's system half does not pair with (#787):
    # pvetest3 14.12, a reinstall took sda alone (its data on a plain region
    # there) and vda/vdb/vdc kept the old layout's set members, which the
    # next boot served, degraded, with 126 unrecoverable rows. The system
    # half names its data half by slab id; a set it does not name is another
    # layout's, let go before anything reads it and left to the running node
    # to offer (blank, replacement, spare).
    STORAGE_STALE_DISKS=""
    if [ -n "${STORAGE_SERVED:-}" ] && [ -n "${PARTNER:-}" ] && [ "$PARTNER" != "$STORAGE_SERVED" ]; then
        STORAGE_STALE_DISKS="${STORAGE_MEMBER_DISKS:-}"
        echo "WARNING: the node-data set over ${STORAGE_SERVE_MEMBERS:-?} is not this node's: $SLAB's system half"
        echo "  pairs with $PARTNER, not with the set ($STORAGE_SERVED). It is another layout's, left on"
        echo "  ${STORAGE_STALE_DISKS:-its drives} by an install that did not take them (#787): not served, never read."
        echo "  The running node offers those drives (blank, replacement, spare); an install that takes them lays them again."
        storage_unserve "it is another layout's (#787)"
    fi
    # --- END stale set
    # Run with or without an appliance (#294): without one, the checks are
    # what stops a disk that cannot boot this node before it is handed over.
    if [ -z "$HOOK_DECIDED" ] && [ -n "$SLAB" ]; then
        case "$SLAB" in
        *://*) ;;
        *)
            # Positive evidence, not absence of a known error. A device that
            # is a slab says so:
            #
            #   /dev/sdb: slab 7661cf8b-... (role=data, tier=hot, ...)
            #
            # Anything else — "not a slab", "cannot open", an empty removable
            # drive — means ask. The first version of this looked for the
            # words "not a slab" and was caught out immediately: on the R230
            # /dev/sda is sometimes the WD disk and sometimes the iDRAC
            # virtual floppy, and an empty floppy answers ENOMEDIUM rather
            # than "not a slab", so the probe passed and the boot died on
            # "No medium found". A device path is not a stable identity.
            if [ ! -e "$SLAB" ]; then
                probe_fallback "No $SLAB on this machine"
            elif ! $SB slab list "$SLAB" 2>/dev/null \
                 | grep -qE ": slab [0-9a-f-]{36}"; then
                probe_fallback "$SLAB is not a slab"
            else
                # A slab is not the same thing as a slab this node can boot.
                #
                # The test was "is there a slab here", and a *half* slab
                # passes it. This machine took its drive over, the flow-over
                # was still copying goldens onto it when it was rebooted, and
                # the next boot found the incomplete slab, believed it, and
                # came up with a login prompt and no services. Nothing said
                # what was wrong, because from the probe's point of view
                # nothing was.
                #
                # So the evidence has to be the thing actually needed: the
                # root volume, by the name the command line asks for. A slab
                # that cannot answer that is not this node's boot disk, and
                # the appliance is - which is the same fallback that already
                # covers a disk with no slab at all.
                #
                # `slab volumes` rather than `image inspect` (#108). Inspect
                # reads a *disk*: it wants a GPT, finds the slab partitions in
                # it and reports what each holds. Handed the partition itself
                # — which is what a loader entry names, `rd.stormblock.slab=
                # /dev/sda2` — it fails with "no usable GPT on this device",
                # and this branch read that as "no boot volume" and sent every
                # such node to the appliance. `slab volumes` asks the slab in
                # front of it, whether that is a partition, a whole disk or a
                # file.
                VOL="${VOLUME:-stormpump}"
                VOLS=$($SB slab volumes "$SLAB" $PARTNER 2>/dev/null)
                case "$VOLS" in
                *"keeps no volume metadata"*)
                    # The slab cannot answer, which is not the same as
                    # answering no. Old slabs keep their records beside them
                    # rather than on them, and `rd.stormblock.meta=` is the
                    # node saying where. With nowhere named there is nothing
                    # to check and nothing to trust, so the appliance decides.
                    if [ -n "$META" ]; then
                        echo "$SLAB keeps no volume metadata - trusting rd.stormblock.meta=$META"
                    else
                        probe_fallback "$SLAB keeps no volume metadata and no rd.stormblock.meta="
                    fi
                    ;;
                *)
                    # By name or by uuid, because `stormblock.volume=` takes
                    # either and the line carries both — the name after
                    # ": volume " and the uuid at the end.
                    if ! printf '%s\n' "$VOLS" | grep -qE ": volume $VOL | $VOL\$"; then
                        probe_fallback "$SLAB has no '$VOL' volume"
                    else
                        # The root is not the whole boot.
                        #
                        # A flow-over moves the *system* half — the goldens —
                        # and deliberately leaves the data half where it is,
                        # because migrating a slab that is being written
                        # corrupts it. So a drive part-way through is a drive
                        # that has `stormpump` and every golden on it and none
                        # of the writable volumes, and answering this probe on
                        # the root volume alone declared it bootable.
                        #
                        # It was not. The node attached its own disk, restored
                        # 75 volumes, dropped 5712 extent mappings that pointed
                        # into the appliance's slabs, and died on
                        #
                        #   Error: volume 'stormcert-data' not found in slab
                        #   metadata
                        #
                        # after listing the seventy-five it did have. Every
                        # volume the command line mounts has to be here, or
                        # this disk cannot boot this node yet.
                        # This disk's own release says what it mounts (#262).
                        mounts_from "$SLAB" "$PARTNER"
                        MISSING=""
                        for entry in $(printf '%s' "$MOUNTS" | tr ',' ' '); do
                            # Optional (#288): absent is not missing.
                            case "$entry" in \?*) continue ;; esac
                            name="${entry%%:*}"
                            [ -n "$name" ] || continue
                            printf '%s\n' "$VOLS" \
                                | grep -qE ": volume $name | $name\$" && continue
                            MISSING="$MISSING $name"
                        done
                        if [ -n "$MISSING" ]; then
                            set -- $MISSING
                            PROBE_MISSING="$MISSING"
                            echo "  ${MOUNTS_FROM:+the mount list ($MOUNTS_FROM) names }$# volume(s) $SLAB does not have:$(printf '%s' "$MISSING" | cut -c1-120)"
                            probe_fallback "$SLAB has '$VOL' but is missing $# mounted volume(s)"
                        fi
                    fi
                    ;;
                esac
            fi
            ;;
        esac
    fi
    # A local disk that can boot is not yet a reason to boot it (#236).
    #
    # stormbootx claims on every boot until the appliance serves boot intents
    # (forge on stormblock < 20, #235), so the network image this kernel came
    # from says nothing about whether the machine is being reinstalled or
    # just rebooted - and the probe above booted the old disk either way. A
    # new release never went on: the old one came back up under the new
    # kernel, or, once the disk had been wiped by hand, the new goldens came
    # up on the old data half (11.53 on 11.51's fastetcd, stormcentral#196).
    #
    # What tells the two apart is the release. Ask the appliance what this
    # machine is assigned and whether the local disk already holds it: held
    # is a reboot and boots the disk as before; not held is an install, which
    # boots the claimed image and lays a fresh slab over this disk (the
    # survey below). An install the appliance asked for (the ticket, #148)
    # installs whatever the disk holds. No answer, or one that cannot say,
    # boots the disk: the network this kernel came over is not a reason to
    # drop a node that can boot to a shell.
    INSTALL_OVER=""
    # A diagnostic boot (#629) always asks: it boots the claimed image.
    if [ -n "$SLAB" ] && { [ -n "$BOOTHOST" ] || [ -n "${ISO:-}" ]; } \
       && { [ -n "${DIAGNOSTIC:-}" ] || { [ -z "$HOOK_DECIDED" ] && [ "${ASSIMILATE:-}" != off ]; }; }; then
        case "$SLAB" in
        *://*) ;;
        *)
            echo "$SLAB can boot this node; asking $BOOTHOST whether it holds the release assigned here"
            if boothost_claim; then
                # A boot override (#354, stormipmi's, read by forge): local
                # boots this disk whatever release it holds; recovery boots
                # the claimed image and touches no local drive.
                OVERRIDE=$(cat "${STORM_BOOT_OVERRIDE:-/run/stormblock/override}" 2>/dev/null)
                # The diagnostic word may have come with the claim (forge's
                # install-config): read again, before anything is decided.
                if diag_read; then
                    storage_unserve "now: a diagnostic boot touches no local drive (#629)"
                    echo "  DIAGNOSTIC: booting the claimed image; $SLAB is not touched"
                    HELD_RC=recovery
                elif [ "$OVERRIDE" = local ]; then
                    echo "  a boot override says local: booting $SLAB, no install"
                    HELD_RC=0
                elif [ "$OVERRIDE" = recovery ]; then
                    echo "  RECOVERY: a boot override says boot the claimed image; $SLAB is not touched"
                    HELD_RC=recovery
                elif [ -e "${STORM_INSTALL_TICKET:-/run/stormblock/install.json}" ]; then
                    echo "  $BOOTHOST asks for an install: booting the claimed image, installing over $SLAB"
                    HELD_RC=1
                else
                    HELD=$($SB slab holds "$SLAB" "$CLAIMED" ${PARTNER:+--with "$PARTNER"} 2>&1)
                    HELD_RC=$?
                    echo "  $HELD"
                fi
                # A guessed name's image is not a reason to replace this disk:
                # it may be another machine's (#249). The disk boots.
                if [ "$HELD_RC" = 1 ] && identity_guessed; then
                    echo "  NOT INSTALLING: $BOOTTAG is a guess from SMBIOS, and its image may be"
                    echo "  another machine's - booting $SLAB as before (rd.stormblock.trust-smbios=1 to allow)"
                    HELD_RC=guess
                fi
                case "$HELD_RC" in
                0) echo "  the same release: booting $SLAB, its data kept" ;;
                3)
                    # The same release, its flow-over cut short (a power cut
                    # during the install, #258): the disk boots and the
                    # engine finishes the flow-over from a fresh clone (#171).
                    # Installing over it lost every object on 11.63.
                    echo "  the same release, its install cut short: booting $SLAB, its data kept;"
                    echo "  the engine finishes the flow-over from the clone just claimed as $BOOTTAG"
                    # That clone, not a second claim: the one `slab holds`
                    # just compared is the one known to be this release (#259).
                    export STORMBLOCK_RESUME_SOURCE="$CLAIMED"
                    ;;
                guess) ;;
                recovery) SLAB="$CLAIMED" ;;
                1)
                    echo "  INSTALL: a release $SLAB does not hold - booting the claimed image;"
                    echo "  the system half of its disk is laid again, its data half kept (#311)"
                    # The disk, not the partition the cmdline named.
                    case "$SLAB" in
                    /dev/nvme*p[0-9]*) INSTALL_OVER="${SLAB%p[0-9]*}" ;;
                    /dev/sd*[0-9])     INSTALL_OVER="${SLAB%%[0-9]*}" ;;
                    *)                 INSTALL_OVER="$SLAB" ;;
                    esac
                    # Two drives (#402): the install is over the data drive,
                    # which keeps its half; the system drive is found again
                    # by the survey (designated, else the partner).
                    [ -n "$PARTNER" ] && INSTALL_OVER="$PARTNER"
                    SLAB="$CLAIMED"
                    ;;
                *) echo "  cannot tell which release $SLAB holds - booting it as before" ;;
                esac
            else
                echo "  no image from $BOOTHOST - booting $SLAB as before"
            fi
            ;;
        esac
    fi
    # Never skipped without a word (#294): with no appliance there is nobody
    # to say which release this machine is assigned, so a disk that holds an
    # older one boots as it is.
    if [ -z "$HOOK_DECIDED" ] && [ -n "$SLAB" ] && [ -z "$BOOTHOST" ] && [ -z "$PROBE_STOP" ] \
       && [ "${ASSIMILATE:-}" != off ]; then
        case "$SLAB" in
        *://*) ;;
        *)
            echo "RELEASE CHECK SKIPPED: ${BOOTHOST_WHY:-no appliance}."
            echo "  Booting $SLAB as it is, without asking which release is assigned to this machine:"
            echo "  if this boot was meant to install another release, it has not."
            ;;
        esac
    fi
    # A local boot never runs without its data half (#775): neither the
    # appliance's image in its place (diskless: every kept volume a blank)
    # nor a fresh one laid. Only an install the appliance asks for (its
    # ticket), a diagnostic boot or a recovery override (both touch no
    # drive) go on, and say so.
    if [ -n "${DATA_HALF_MISSING:-}" ]; then
        if [ -e "${STORM_INSTALL_TICKET:-/run/stormblock/install.json}" ]; then
            echo "  MISSING DATA HALF, and ${BOOTHOST:-the appliance} asks for an install: the install lays one (#775)"
        elif [ -n "${DIAGNOSTIC:-}" ] || [ "${OVERRIDE:-}" = recovery ]; then
            echo "  MISSING DATA HALF: this boot touches no local drive and runs the claimed image (#775)"
        else
            PROBE_STOP="missing data half: $DATA_HALF_MISSING"
            DATA_HALF_STOP=1
        fi
    fi
    # --- END local-slab probe

    # The disk cannot boot this node and there is no appliance to boot from
    # instead (#294): say so, with what the disk holds, rather than handing
    # it to `boot-local` to fail on the first missing volume.
    if [ -n "${DATA_HALF_STOP:-}" ]; then
        echo "FATAL: $PROBE_STOP."
        echo "  Nothing is put in its place: no blank, no image from the appliance (#775)."
        echo "  Bring its drives back and boot again; an install (intent install) lays a new one."
        rescue_shell
    fi
    if [ -n "$PROBE_STOP" ]; then
        echo "FATAL: $PROBE_STOP."
        echo "  ${SLAB} holds: $(disk_release "$SLAB")"
        [ -n "${PROBE_MISSING:-}" ] && echo "  missing:$PROBE_MISSING"
        echo "  No appliance to boot from instead: ${BOOTHOST_WHY:-none was found}."
        echo "  This boot may have been meant to install another release; nothing was installed."
        rescue_shell
    fi

    # Everything from here to the engine's start runs again when a local
    # disk's root does not come up and the boot falls back to the claimed
    # image (#244, `root_fallback` below): the survey decides the disk
    # afresh, and the mounts are numbered for the image that boots.
    launch_local() {
        # Its data over NVMe/TCP: by every path it has (#450, #545).
        case "${SLAB:-}" in nvme-tcp://*) command -v path_nics_join >/dev/null 2>&1 && path_nics_join ;; esac
    # Diskless: this machine's slab is a namespace on the appliance, and which
    # one is a per-machine fact the baked-in cmdline cannot carry. Ask, keyed
    # on the service tag. The firmware made the same claim a stage earlier to
    # load the kernel, but what it published was a UEFI block device and that
    # ceased to exist when the kernel started, so the node asks in its own
    # right rather than inheriting anything.
    if [ -z "$SLAB" ] && { [ -n "$BOOTHOST" ] || [ -n "${ISO:-}" ]; }; then
        if ! boothost_claim; then
            echo "FATAL: $BOOTHOST gave this machine no image to boot"
            rescue_shell
        fi
        SLAB="$CLAIMED"
        echo "  slab: $SLAB"
        diag_read || :
    fi

    # A fabric URI is not a path and will never appear as one. stormblock
    # opens `nvme-tcp://` wherever it opens a device path, so there is nothing
    # to wait for — waiting is what turned a diskless boot into 30 seconds and
    # an initramfs shell.
    case "$SLAB" in
    *://*)
        echo "Slab is remote: $SLAB"
        ;;
    *)
        # The slab device appears asynchronously after its driver loads — wait
        # bounded instead of letting boot-local open a nonexistent path (#14).
        if [ ! -e "$SLAB" ]; then
            echo "Waiting for slab device $SLAB..."
            TIMEOUT=30
            while [ ! -e "$SLAB" ] && [ $TIMEOUT -gt 0 ]; do
                sleep 1
                TIMEOUT=$((TIMEOUT - 1))
            done
        fi
        if [ ! -e "$SLAB" ]; then
            echo "FATAL: slab device $SLAB never appeared (storage driver missing?)"
            echo "Loaded modules:"; cat /proc/modules 2>/dev/null | cut -d' ' -f1
            rescue_shell
        fi
        ;;
    esac

    # Writable thin volumes: each becomes a --writable to boot-local, exported
    # at the next ublk index after root (0) and image-store (1 if present).
    # Build the arg list and the device->mount map in the SAME order so indices
    # line up deterministically.
    WR_ARGS=""
    WR_IDX=1
    [ -n "$IMAGE_STORE" ] && WR_IDX=2
    WRITABLE_MAP=""
    if [ -n "$WRITABLE" ]; then
        OIFS=$IFS; IFS=,
        for entry in $WRITABLE; do
            IFS=$OIFS
            wname="${entry%%:*}"
            wmnt="${entry#*:}"
            [ -z "$wname" ] && { IFS=,; continue; }
            [ "$wname" = "$entry" ] && wmnt=""   # no ':' -> no mount hint
            WR_ARGS="$WR_ARGS --writable $wname"
            [ -n "$wmnt" ] && WRITABLE_MAP="$WRITABLE_MAP/dev/ublkb$WR_IDX $wmnt
"
            WR_IDX=$((WR_IDX + 1))
            IFS=,
        done
        IFS=$OIFS
    fi

    # Only stormcos marks disposable clones. A derived name is checked and
    # repaired by boot-local before the matching writable device is exported.
    DERIVED_ARGS=""
    if [ -n "$DERIVED" ]; then
        OIFS=$IFS; IFS=,
        for entry in $DERIVED; do
            IFS=$OIFS
            [ -n "$entry" ] && DERIVED_ARGS="$DERIVED_ARGS --derived $entry"
            IFS=,
        done
        IFS=$OIFS
    fi

    # Volumes this init **mounts**, rather than leaving to the real root's
    # init. `rd.stormblock.writable=` writes fstab, which only helps a node
    # whose PID 1 is systemd; a stormpump node never reads it, and its boot
    # manifest registers *directories* — so a container's volume has to be
    # mounted before PID 1 starts or there is nothing for it to chroot into.
    #
    #   rd.stormblock.mount=stormblock:/pallets/stormblock,fedora:/pallets/fedora
    #
    # Same ublk numbering as the writables, continuing after them, and the map
    # is built in the same pass so the indices cannot drift apart.
    # The release this boot runs says what it mounts (#262): read again, since
    # the slab may have changed since the probe (a claimed image, an install).
    # The other drive of a node on two (#402), when this boot is the one the
    # probe paired: never beside a claimed image.
    BOOT_PARTNER=""
    if [ -n "${PARTNER:-}" ] && [ "$SLAB" = "${PAIRED_SLAB:-}" ]; then
        BOOT_PARTNER="$PARTNER"
    fi
    mounts_from "$SLAB" "$BOOT_PARTNER"
    mounts_optional "$SLAB" "$BOOT_PARTNER"
    if [ -n "$MOUNTS" ]; then
        echo "Mount list: $(printf '%s' "$MOUNTS" | tr ',' '\n' | grep -c .) volume(s), from $MOUNTS_FROM"
    else
        echo "Mount list: none (no rd.stormblock.mount=; ${MOUNTS_ERR:-no /etc/stormblock/mounts in ${VOLUME:-stormpump}})"
    fi
    MOUNT_MAP=""
    if [ -n "$MOUNTS" ]; then
        OIFS=$IFS; IFS=,
        for entry in $MOUNTS; do
            IFS=$OIFS
            mname="${entry%%:*}"
            mmnt="${entry#*:}"
            if [ -z "$mname" ] || [ "$mname" = "$entry" ]; then
                echo "  WARNING: rd.stormblock.mount entry '$entry' has no :<path> - ignored"
                IFS=,; continue
            fi
            WR_ARGS="$WR_ARGS --writable $mname"
            MOUNT_MAP="$MOUNT_MAP/dev/ublkb$WR_IDX $mmnt
"
            WR_IDX=$((WR_IDX + 1))
            IFS=,
        done
        IFS=$OIFS
    fi

    # Is there a local drive worth putting this node's writes on?
    #
    # A netbooted node's writable volumes are clones served from the
    # appliance: writable, and not durable, because a fresh clone is minted
    # every boot. `stormcos-state` makes it concrete — PID 1 reads the
    # hostname out of it and that hostname is the node CA's subject CN, so a
    # node whose state is remote cannot keep its own identity across a
    # reboot. And twenty nodes writing their logs across the network land on
    # one appliance.
    #
    # Looking comes before taking. A drive is only a candidate if it says
    # what it is: `stormblock slab list` prints `: slab <uuid>` for a slab and
    # names the role, and anything else - a foreign partition table, an empty
    # removable bay answering ENOMEDIUM - is not evidence of emptiness. The
    # policy decides what to do with that:
    #
    #   any    (default) take any drive that is not already a stormblock slab
    #   blank  take a drive that carries no slab and no partition table
    #   off    never take a drive
    #   force  take it even when it is one of ours, destroying the identity
    #
    # **The default is to take one, because this image is an installer.** It
    # was `off`, which made the common case - a machine with one drive, booted
    # from the network to be installed - do nothing and keep every write on the
    # appliance, until somebody knew to add a cmdline parameter. Booting this
    # image *is* the decision: nobody netboots an installer at a machine whose
    # disk they mean to keep, and a node that must not touch its drive says
    # `off`.
    #
    # And a drive with somebody else's ext4 or a previous life's partition
    # table is not a reason to stop. Garbage cannot be interpreted safely -
    # a stale backup GPT, an LVM label, an mdraid superblock at the end of the
    # device are each read by something that scans rather than asks - so
    # `lay_node_slabs` destroys the ends of the drive before it lays the
    # table. The alternative to installing over it is a setup API and a remote
    # UI to drive it, which is a great deal of machinery to decide something
    # the boot already decided.
    #
    # `any` still refuses a drive that carries one of *our* slabs. That is not
    # caution about garbage, it is the node's identity: the data partition
    # holds the CA key and the ServiceAccount signing key, and nothing can
    # mint those again. `force` is the deliberate act for a drive whose
    # identity is spent.
    #
    # `any` is a fleet-wide statement that local drives are ours to use, not a
    # fact about one machine. A drive that already carries a *data* slab is
    # refused by boot-local itself, whatever the policy says, because that
    # partition holds this node's CA key and nothing can mint it again.
    #
    # `force` is the exception, and it is a different kind of statement: not
    # "local drives are ours" but "this drive is spent". It is what recovers a
    # machine whose drive carries an install that was abandoned half-written,
    # which is otherwise refused by the survey and by boot-local both, on
    # every boot, with no way out — the guard cannot tell a dead identity from
    # a live one, so it protects both.
    # --- BEGIN assimilate survey (covered by tests/initramfs-boot-hook.sh)
    # An install the appliance asked for (#148): `boot-claim` leaves a ticket
    # when the claim answered `intent: install`. That is the operator saying
    # "this drive is spent", so it is `force` - except that an explicit
    # `rd.stormblock.assimilate=off` on this machine still means no.
    #
    # Neither install, and no drive that carries a slab, when this machine's
    # name is a guess (#249): the image it claimed, and the intent the
    # appliance stated, may be another machine's. A blank drive is still
    # taken - nothing on it is lost, and the next boot under the right name
    # finds the release not held and installs it.
    GUESSED=""
    if identity_guessed 2>/dev/null; then
        GUESSED=1
    fi
    # A diagnostic boot (#629): every local drive left alone, as
    # rd.stormblock.assimilate=off leaves them.
    if [ -n "${DIAGNOSTIC:-}" ]; then
        ASSIMILATE=off
        case "$SLAB" in
        *://*) echo "  DIAGNOSTIC: booting $SLAB; every local drive is left alone (#629)" ;;
        *) echo "  WARNING: DIAGNOSTIC, but no appliance gave this boot an image: booting $SLAB as it is;"
           echo "  every other local drive is left alone (#629)" ;;
        esac
    fi
    # A boot override's recovery (#354): every local drive left alone.
    OVERRIDE=$(cat "${STORM_BOOT_OVERRIDE:-/run/stormblock/override}" 2>/dev/null)
    if [ "$OVERRIDE" = recovery ]; then
        echo "  RECOVERY: a boot override says boot the claimed image; every local drive is left alone"
        ASSIMILATE=held
    elif [ -n "$GUESSED" ] && [ "${ASSIMILATE:-}" != off ]; then
        echo "  $BOOTTAG is a guess from SMBIOS: only a blank drive is taken (#249)"
        ASSIMILATE=blank
    elif [ -e "${STORM_INSTALL_TICKET:-/run/stormblock/install.json}" ]; then
        if [ "${ASSIMILATE:-}" = off ]; then
            echo "  an install was requested, and ${OFF_WHY:-rd.stormblock.assimilate=off} says no"
        else
            ASSIMILATE=force
            echo "  an install was requested: the local disk is taken whatever it carries"
        fi
    fi
    # An install lays the system half again and keeps the data half; the same
    # release is a recovery (#311, owner 2026-10-06: "How can you wipe a
    # production node data?" - superseding #261's install = wipe).
    #
    # This boot runs from the image it claimed, and a local drive may carry
    # this node's data slab. Which release that drive holds decides, with or
    # without a boot intent from the appliance:
    #
    #   another release (`slab holds` exit 1), the probe ruled the disk an
    #       install (`INSTALL_OVER`), or the appliance asked for an install:
    #       an INSTALL. With a data slab on the disk, never `force`d:
    #       `boot-local` lays the system half again and adopts the data half,
    #       and the release's /etc/stormblock/data-volumes says what happens to
    #       each data volume it names (keep, replace, migrate; #122). A
    #       release that adds a data volume brings it (stormcos#236's
    #       kubelet-data). With no data slab, the drive is laid fresh.
    #   the same release (0), or the same release cut short (3, a power cut
    #       during the install's flow-over, #258/#259): RECOVERY. The disk is
    #       kept, its data half untouched.
    #   cannot say (2): neither. Every local drive is left alone this boot
    #       and it runs from the appliance.
    #
    # Updating a running node to a new release is stormupdate's (stormupdate#1):
    # it stages the new volumes and reboots, and that boot is a same-release
    # boot.
    #
    # With no data slab anywhere and no intent stated (#236), a drive is laid
    # fresh (forced) as well: there is nothing to keep, and a partition table
    # from an abandoned install must not stop it. An intent of `install` (the
    # ticket) lays fresh only a drive with no data slab; `off` on this machine
    # still means no.
    SURVEY_SB="${STORM_STORMBLOCK:-/usr/sbin/stormblock}"
    SURVEY_SYS="${STORM_SYS_BLOCK:-/sys/block}"
    SURVEY_DEV="${STORM_DEV:-/dev}"
    # Which drive an install may take (#273: a NetApp shelf on the Dell, for
    # stormraid; #351, the owner's install rules 3-5): the system drive is
    # KNOWN, never guessed. In order:
    #
    #   1. The drive that already holds this node (install-over: the probe's
    #      INSTALL_OVER, the one drive with a data slab, the drive this boot
    #      runs from). Two drives with data slabs are not "this node's": the
    #      install stops and names them.
    #   2. The drive rd.stormblock.slab= names, when it is on this machine: the
    #      only one, wherever it is. (stormdrive's designation decides where
    #      the system half goes, #402: the system drive block below.)
    #   3. Else only when unambiguous: the one drive on the machine's own
    #      shelves (internal, front, rear: #347's positions), or the single
    #      drive in all, an external shelf's too. Counted as drives, not as
    #      the ones an install could write: two drives is two choices.
    #   4. Anything else STOPS (no drive is taken, #427's diskless refusal
    #      follows) and names every drive by shelf, bay, model and serial.
    #      It never picks one out of hundreds.
    #
    # And of the one chosen: "nobody's" means blank (its first and last MiB
    # are zeros) or one of ours. Anything else - a partition table, a
    # stormraid member, md, LVM, ZFS, a filesystem - is somebody's, and left.
    # The drive's identity (WWN, serial, model, size) goes to boot-local,
    # which proves the device is that drive before writing a byte (rule 5).
    named_disk() { # -> the named slab's disk, as a /sys/block name
        case "${SLAB_NAMED:-}" in
        /dev/nvme*p[0-9]*) _nd="${SLAB_NAMED%p[0-9]*}" ;;
        /dev/sd*[0-9])     _nd="${SLAB_NAMED%%[0-9]*}" ;;
        /dev/*)            _nd="$SLAB_NAMED" ;;
        *)                 return 0 ;;
        esac
        _nd="${_nd##*/}"
        [ -e "$SURVEY_SYS/$_nd" ] && echo "$_nd"
        return 0
    }
    NAMED_DISK=$(named_disk)
    drive_external() { # /sys/block/X -> 0 when the drive is on an external shelf (#347)
        [ "${ALLOW_EXTERNAL:-}" = 1 ] && return 1
        _de=$(shelf_of "$1")
        _de=${_de#*|}
        [ "${_de%%|*}" = external ]
    }
    # What this boot did with the machine's own disk (#344), for the engine's
    # health once the node runs: `taken` (the disk chosen), `refused` (a
    # drive carrying stormblock slabs that was not taken, and why), or
    # `none` (no local drive carries slabs). A node that runs diskless with
    # slabs on its own drive says which drive and why, never a bare
    # `remote`. /run survives switch_root; boot-local updates it when it
    # takes the disk or fails to.
    LD_REPORT="${STORM_LOCAL_DISK_REPORT:-/run/stormblock/local-disk.json}"
    LD_DRIVE=""
    LD_WHY=""
    # A drive that is not (readably) a stormblock slab and was left: reported
    # when no slab-carrying drive was, because a slab that cannot be read
    # (media errors) looks exactly like that, and is the fault to name.
    LD_ODRIVE=""
    LD_OWHY=""
    # Every drive the survey left, and why (#427): "<dev>: <why>" lines.
    LD_SKIPS=""
    RUNNING_FROM=""
    ld_skip() { # dev why
        LD_SKIPS="$LD_SKIPS
    $1: $2"
    }
    ld_refused() { # dev why -> remembered when dev carries stormblock slabs
        [ -n "$LD_DRIVE" ] && return 0
        "$SURVEY_SB" slab list "$1" 2>/dev/null | grep -q ": slab \|role=" || return 0
        LD_DRIVE="$1"
        LD_WHY="$2"
    }
    ld_write() { # state drive reason
        mkdir -p "$(dirname "$LD_REPORT")" 2>/dev/null
        _r=$(printf '%s' "$3" | tr '"\\\n' "'' ")
        _ldsh=null
        [ -n "$2" ] && [ -e "$SURVEY_SYS/${2##*/}" ] && _ldsh=$(shelf_json "$SURVEY_SYS/${2##*/}")
        _ldid=null
        [ -n "$2" ] && [ -e "$SURVEY_SYS/${2##*/}" ] && _ldid="\"$(drive_ident "$SURVEY_SYS/${2##*/}")\""
        printf '{"state": "%s", "drive": %s, "reason": %s, "shelf": %s, "identity": %s, "from": "initramfs", "controllers": %s, "drives": %s}\n' "$1" \
            "$( [ -n "$2" ] && printf '"%s"' "$2" || printf null)" \
            "$( [ -n "$_r" ] && printf '"%s"' "$_r" || printf null)" "$_ldsh" "$_ldid" \
            "${INV_CONTROLLERS:-[]}" "${INV_DRIVES:-[]}" > "$LD_REPORT" 2>/dev/null || true
    }
    drive_signature() { # dev /sys/block/X -> what it carries; nothing when blank
        _got=$(dd if="$1" bs=1048576 count=1 2>/dev/null | wc -c)
        if [ "${_got:-0}" -eq 0 ]; then
            echo "nothing that can be read"
            return 0
        fi
        case "$(dd if="$1" bs=8 count=1 2>/dev/null)" in
        STORMRD1*) echo "a stormraid superblock"; return 0 ;;
        esac
        if [ "$(dd if="$1" bs=1048576 count=1 2>/dev/null | tr -d '\000' | wc -c)" -ne 0 ]; then
            echo "data in its first MiB"
            return 0
        fi
        _sec=$(cat "$2/size" 2>/dev/null || echo 0)
        if [ "$_sec" -ge 4096 ] && [ "$(dd if="$1" bs=1048576 skip=$((_sec / 2048 - 1)) count=1 2>/dev/null \
                | tr -d '\000' | wc -c)" -ne 0 ]; then
            echo "data in its last MiB"
        fi
        return 0
    }
    chosen_how() { # -> how the chosen drive was chosen, for the console
        case "${CHOSEN_BY:-named}" in
        system_drive) echo "the drive system_drive names" ;;
        storage) echo "the first drive storage: lays" ;;
        first) echo "this machine's first drive" ;;
        node) echo "the drive holding this node" ;;
        *) echo "the drive rd.stormblock.slab= names" ;;
        esac
    }
    may_take() { # /sys/block/X dev -> 0 when the drive is the one chosen (#478)
        if [ -n "$NAMED_DISK" ] && [ "${1##*/}" != "$NAMED_DISK" ]; then
            echo "  $2 is not $(chosen_how) (/dev/$NAMED_DISK) - leaving it (#273, #478)"
            ld_refused "$2" "not $(chosen_how) (/dev/$NAMED_DISK)"
            return 1
        fi
        # A drive on an external shelf is not refused for being there (#351,
        # owner: "the system may live on an external shelf"); where it is
        # counts in the choice below.
        return 0
    }
    drive_serial() { # /sys/block/X -> its serial (device/serial, a virtio disk's serial, else VPD page 0x80)
        _dsr=$(cat "$1/device/serial" 2>/dev/null)
        [ -n "$_dsr" ] || _dsr=$(cat "$1/serial" 2>/dev/null)
        if [ -z "$_dsr" ] && [ -r "$1/device/vpd_pg80" ]; then
            _dsr=$(tail -c +5 "$1/device/vpd_pg80" 2>/dev/null)
        fi
        printf '%s' "$_dsr" | tr -d '"\\;' | tr '\000-\037' ' ' | sed 's/^ *//; s/ *$//'
    }
    drive_model() { # /sys/block/X -> its model
        cat "$1/device/model" 2>/dev/null | tr -d '"\\;' | tr '\000-\037' ' ' | sed 's/^ *//; s/ *$//'
    }
    drive_wwn() { # /sys/block/X -> its WWN (wwid on an NVMe namespace, device/wwid on SCSI)
        { cat "$1/wwid" 2>/dev/null || cat "$1/device/wwid" 2>/dev/null; } | head -n 1 \
            | tr -d '"\\;' | tr '\000-\037' ' ' | sed 's/^ *//; s/ *$//'
    }
    drive_ident() { # /sys/block/X -> "wwn=..;serial=..;model=..;size=<bytes>", for boot-local (#351)
        printf 'wwn=%s;serial=%s;model=%s;size=%s' "$(drive_wwn "$1")" "$(drive_serial "$1")" \
            "$(drive_model "$1")" "$(( $(cat "$1/size" 2>/dev/null || echo 0) * 512 ))"
    }
    drive_desc() { # /sys/block/X dev -> "dev: <position> shelf <id>, bay <bay>, <model>, serial <serial>, <GB> GB"
        _dd=$(shelf_of "$1")
        _ddid=${_dd%%|*}; _dd=${_dd#*|}; _ddpos=${_dd%%|*}; _dd=${_dd#*|}; _ddbay=${_dd%%|*}
        [ "$_ddid" = - ] && _ddid=""
        _ddm=$(drive_model "$1"); _dds=$(drive_serial "$1")
        printf '%s: %s shelf%s, bay %s, %s, serial %s, %s GB' "$2" "$_ddpos" "${_ddid:+ $_ddid}" \
            "${_ddbay:-none}" "${_ddm:-model unknown}" "${_dds:-unknown}" \
            "$(( $(cat "$1/size" 2>/dev/null || echo 0) / 1953125 ))"
    }
    # --- BEGIN drive choice (covered by tests/initramfs-boot-hook.sh)
    # Which drive an install takes (#478, the owner's rules of 2026-10-21,
    # replacing #351's "never guessed"), in order:
    #
    #   1. `system_drive:` in this machine's install-config (the boot media's,
    #      else forge's per-host one, #459): a mapping of `serial`, `wwn`,
    #      `model` and `shelf` + `bay`, every key given matching. Exactly one
    #      drive must match; none or several STOPS, naming every drive. It
    #      outranks everything below, the drive this node is on now included:
    #      it is how the system is moved to another drive, and it is the only
    #      drive taken (no #402 split). Never a /dev name: they move.
    #   2. The drive rd.stormblock.slab= names (release-wide; stormcos drops
    #      it once every machine can say system_drive).
    #   3. The drive that holds this node: the probe's install-over, or the one
    #      drive with this node's data slab (an install goes over an existing
    #      install).
    #   4. The machine's first drive: the first non-removable, non-USB drive
    #      by controller and port order (the by-path order), the machine's own
    #      shelves before external ones, a rotating drive before a solid-state
    #      one (#672), then the lowest bay. Not `/dev/sda`: a name is the order
    #      the kernel met them in. The rotating drive first is the owner's
    #      rule for the blades (2026-11-18: "put the system on the rotating,
    #      and have the option of putting stuff on the ssd"): server8's small
    #      SATA SSD beside its 2 TB HDD is left for the `fast` tier, and the
    #      node lays out as server1-7, which have only the HDD.
    #
    # Old stormcos installs, slabs and partitions on the chosen drive are
    # taken over (its data half kept, #311). A RAID member (stormraid, md,
    # ZFS) is not an old install and is left, said why.
    SD_KEYS="serial wwn model shelf bay"
    sd_spec() { # install-config -> "key=value" lines of its top-level system_drive mapping
        awk -v q="'" '
            /^system_drive:/ {
                v = $0; sub(/^system_drive:[ \t]*/, "", v); sub(/[ \t]+#.*$/, "", v); sub(/^#.*$/, "", v)
                if (v != "") { print "=" v; exit }
                ins = 1; next
            }
            ins && /^[^ \t#]/ { exit }
            # A list of two mappings is a system pair (#350): each item
            # starts with "- ", the items said apart by a "--" line.
            ins && /^[ \t]+-[ \t]+/ {
                if (items++) print "--"
                sub(/-[ \t]+/, "  ")
            }
            ins && /^[ \t]+[A-Za-z_]+:/ {
                l = $0; sub(/^[ \t]+/, "", l)
                k = l; sub(/:.*/, "", k)
                v = l; sub(/^[^:]*:[ \t]*/, "", v); sub(/[ \t]+#.*$/, "", v)
                if (v ~ /^".*"$/ || v ~ ("^" q ".*" q "$")) v = substr(v, 2, length(v) - 2)
                print tolower(k) "=" v
            }' "$1" 2>/dev/null
    }
    sd_norm() { tr 'A-Z' 'a-z' | sed 's/^ *//; s/ *$//'; }
    sd_digits() { printf '%s' "$1" | tr -cd '0-9' | sed 's/^0*//'; }
    sd_matches() { # /sys/block/X spec-lines -> 0 when every key given matches the drive
        printf '%s\n' "$2" | while IFS= read -r _kv; do
            [ -n "$_kv" ] || continue
            _k=${_kv%%=*}; _v=$(printf '%s' "${_kv#*=}" | sd_norm)
            case "$_k" in
            serial) [ "$(drive_serial "$1" | sd_norm)" = "$_v" ] || exit 1 ;;
            model)  [ "$(drive_model "$1" | sd_norm)" = "$_v" ] || exit 1 ;;
            wwn)
                _w=$(drive_wwn "$1" | sd_norm); _v=${_v#0x}
                [ -n "$_w" ] || exit 1
                case "$_w" in "$_v"|*".$_v"|*"$_v") ;; *) exit 1 ;; esac ;;
            shelf)
                _s=$(shelf_of "$1"); _sid=$(printf '%s' "${_s%%|*}" | sd_norm); _s=${_s#*|}
                [ "$_sid" = "$_v" ] || [ "${_s%%|*}" = "$_v" ] || exit 1 ;;
            bay)
                _s=$(shelf_of "$1"); _s=${_s#*|}; _s=${_s#*|}; _b=$(printf '%s' "${_s%%|*}" | sd_norm)
                [ -n "$_b" ] || exit 1
                [ "$_b" = "$_v" ] || { [ -n "$(sd_digits "$_v")" ] && [ "$(sd_digits "$_b")" = "$(sd_digits "$_v")" ]; } || exit 1 ;;
            esac
        done
    }
    sd_drives() { # every drive with media: /sys/block paths (removable ones too: a name may mean one)
        for _d in "$SURVEY_SYS"/sd* "$SURVEY_SYS"/nvme*n*; do
            [ -e "$_d" ] || continue
            [ "$(cat "$_d/size" 2>/dev/null || echo 0)" -gt 0 ] || continue
            echo "$_d"
        done
    }
    sd_list() { # every drive, described, one a line
        for _d in $(sd_drives); do echo "    $(drive_desc "$_d" "/dev/${_d##*/}")"; done
    }
    first_drive() { # -> the machine's first drive (rule 4), and why, as "dev|why"
        for _d in $(sd_drives); do
            [ "$(cat "$_d/removable" 2>/dev/null)" = 1 ] && continue
            _p=$(readlink -f "$_d" 2>/dev/null); [ -n "$_p" ] || _p="$_d"
            case "$_p" in */usb*) continue ;; esac
            if drive_external "$_d"; then _x=1; else _x=0; fi
            # Rotating first (#672): 0 for an HDD, 1 for a solid-state drive.
            if [ "$(cat "$_d/queue/rotational" 2>/dev/null)" = 1 ]; then _r=0; else _r=1; fi
            _s=$(shelf_of "$_d"); _s=${_s#*|}; _s=${_s#*|}
            printf '%s %s %s %s\t/dev/%s\t%s\n' "$_x" "$_r" "$_p" "${_s%%|*}" "${_d##*/}" "$_p"
        done | awk -F '\t' '
            # PCI addresses are hex, every other number decimal: each made a
            # fixed-width decimal so that a plain sort is controller, port
            # and bay order (ata2 before ata10, 00:1f.2 after 00:02.0).
            function hex(h,   i, n) { n = 0; h = tolower(h)
                for (i = 1; i <= length(h); i++) n = n * 16 + index("0123456789abcdef", substr(h, i, 1)) - 1
                return n }
            { k = $1; out = ""
              while (match(k, /[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]:[0-9a-f][0-9a-f]\.[0-7]/)) {
                  pre = substr(k, 1, RSTART - 1); b = substr(k, RSTART, RLENGTH); k = substr(k, RSTART + RLENGTH)
                  out = out pre sprintf("%05d%03d%03d%02d", hex(substr(b, 1, 4)), hex(substr(b, 6, 2)), hex(substr(b, 9, 2)), substr(b, 12, 1) + 0)
              }
              k = out k; out = ""
              while (match(k, /[0-9]+/)) { out = out substr(k, 1, RSTART - 1) sprintf("%012d", substr(k, RSTART, RLENGTH) + 0); k = substr(k, RSTART + RLENGTH) }
              print out k "\t" $2 "\t" $3 }' | sort | head -n 1 | cut -f 2-
    }
    # Why this boot could not say which drive is the system drive (#478).
    SV_WHY=""
    SD_FROM=""          # which install-config gave the system_drive
    SD_SPEC=""
    SD_CHOSEN=""        # the drive system_drive names
    SD_PAIR=""          # the second drive, when system_drive is a pair (#350)
    CHOSEN_BY=""        # system_drive | storage | named | node | first
    for _icf in "${INSTALL_CONFIG_STAGED:-}" "${INSTALL_CONFIG_FORGE:-${STORM_RUN:-/run/stormblock}/install-config.forge.yaml}"; do
        [ -n "$_icf" ] && [ -f "$_icf" ] || continue
        # Only this one key is read and said: the file carries secrets (#275).
        SD_SPEC=$(sd_spec "$_icf")
        if [ -n "$SD_SPEC" ]; then SD_FROM="$_icf"; break; fi
    done
    SD_STOP=""
    if [ -n "$SD_SPEC" ]; then
        _sd_said=$(printf '%s\n' "$SD_SPEC" | grep . | tr '\n' ' ' | sed 's/ $//')
        case "$SD_SPEC" in
        =*) SD_STOP="system_drive in ${SD_FROM##*/} is '${SD_SPEC#=}': it is a mapping of serial, wwn, model or shelf + bay, never a device name (they move)" ;;
        esac
        if [ -z "$SD_STOP" ]; then
            for _kv in $(printf '%s\n' "$SD_SPEC" | grep -v '^--$' | cut -d= -f1); do
                case " $SD_KEYS " in *" $_kv "*) ;; *) SD_STOP="system_drive in ${SD_FROM##*/} has '$_kv', which is none of: $SD_KEYS" ;; esac
            done
        fi
        # A system pair (#350): system_drive as a list of two mappings, each
        # naming exactly one drive, the two drives different.
        if [ -z "$SD_STOP" ] && printf '%s\n' "$SD_SPEC" | grep -q '^--$'; then
            _sd_n=$(( $(printf '%s\n' "$SD_SPEC" | grep -c '^--$') + 1 ))
            if [ "$_sd_n" -ne 2 ]; then
                SD_STOP="system_drive in ${SD_FROM##*/} lists $_sd_n drives: a system pair is two (#350)"
            else
                _sd_a=$(printf '%s\n' "$SD_SPEC" | sed '/^--$/,$d')
                _sd_b=$(printf '%s\n' "$SD_SPEC" | sed '1,/^--$/d')
                for _sd_which in a b; do
                    if [ "$_sd_which" = a ]; then _sd_s="$_sd_a"; else _sd_s="$_sd_b"; fi
                    _sdm=""
                    for _d in $(sd_drives); do
                        sd_matches "$_d" "$_sd_s" && _sdm="$_sdm /dev/${_d##*/}"
                    done
                    _sd_said_i=$(printf '%s\n' "$_sd_s" | grep . | tr '\n' ' ' | sed 's/ $//')
                    case "$(echo $_sdm | wc -w)" in
                    1) if [ "$_sd_which" = a ]; then SD_CHOSEN="${_sdm# }"; else SD_PAIR="${_sdm# }"; fi ;;
                    0) SD_STOP="system_drive's pair entry ($_sd_said_i, from ${SD_FROM##*/}) matches no drive on this machine" ;;
                    *) SD_STOP="system_drive's pair entry ($_sd_said_i, from ${SD_FROM##*/}) matches more than one drive:$_sdm" ;;
                    esac
                    [ -n "$SD_STOP" ] && break
                done
                if [ -z "$SD_STOP" ] && [ "$SD_CHOSEN" = "$SD_PAIR" ]; then
                    SD_STOP="system_drive's two entries name the same drive, $SD_CHOSEN: a system pair is two drives (#350)"
                fi
                [ -n "$SD_STOP" ] && SD_CHOSEN="" && SD_PAIR=""
            fi
            SD_SPEC_DONE=1
        fi
        if [ -z "$SD_STOP" ] && [ -z "${SD_SPEC_DONE:-}" ]; then
            _sdm=""
            for _d in $(sd_drives); do
                sd_matches "$_d" "$SD_SPEC" && _sdm="$_sdm /dev/${_d##*/}"
            done
            case "$(echo $_sdm | wc -w)" in
            1) SD_CHOSEN="${_sdm# }" ;;
            0) SD_STOP="system_drive ($_sd_said, from ${SD_FROM##*/}) matches no drive on this machine" ;;
            *) SD_STOP="system_drive ($_sd_said, from ${SD_FROM##*/}) matches more than one drive:$_sdm" ;;
            esac
        fi
    fi
    if [ -n "$SD_STOP" ] && [ "$OVERRIDE" != recovery ] && [ "${ASSIMILATE:-}" != off ]; then
        echo "  STOP: $SD_STOP (#478). No drive is taken. The drives:"
        sd_list
        SV_WHY="$SD_STOP"
        for _d in $(sd_drives); do ld_skip "/dev/${_d##*/}" "system_drive names it not, or not it alone (#478)"; done
        ASSIMILATE=ambiguous
    elif [ -n "$SD_CHOSEN" ]; then
        if [ -n "$NAMED_DISK" ] && [ "/dev/$NAMED_DISK" != "$SD_CHOSEN" ]; then
            echo "  system_drive names $SD_CHOSEN; rd.stormblock.slab= names /dev/$NAMED_DISK - this machine's own setting wins (#478)"
        fi
        NAMED_DISK="${SD_CHOSEN##*/}"
        CHOSEN_BY=system_drive
        if [ -n "$SD_PAIR" ]; then
            echo "  SYSTEM PAIR: $SD_CHOSEN and $SD_PAIR, as system_drive in ${SD_FROM##*/} names them (#350):"
            echo "  each laid as a whole node disk, every volume mirrored across the two; either boots alone"
        else
            echo "  SYSTEM DRIVE: $SD_CHOSEN, as system_drive ($_sd_said) in ${SD_FROM##*/} names it (#478)"
        fi
        if [ -n "${INSTALL_OVER:-}" ] && [ "$(disk_of "$INSTALL_OVER")" != "$SD_CHOSEN" ]; then
            echo "  this node is on $INSTALL_OVER now; system_drive moves the install to $SD_CHOSEN"
            INSTALL_OVER=""
        fi
        for _d in $(sd_drives); do
            [ "/dev/${_d##*/}" = "$SD_CHOSEN" ] && continue
            [ "/dev/${_d##*/}" = "$SD_PAIR" ] && continue
            if "$SURVEY_SB" slab list "/dev/${_d##*/}" 2>/dev/null | grep -q "role=data"; then
                echo "  /dev/${_d##*/} carries a data half; it is left as it is. Move what it holds with"
                echo "  stormdrive's move-system (stormdrive#62) - this install does not take it"
            fi
        done
    elif [ -n "$NAMED_DISK" ]; then
        CHOSEN_BY=named
    fi
    # --- END drive choice
    # --- BEGIN storage format tools (covered by tests/initramfs-storage.sh)
    # How storage: formats drives (#573, #595), for the not-ready drives the
    # layout formats before it plans and for every drive the format block
    # takes. Every drive is formatted to the block size and PI the section
    # names (owner, #595: "It need to format all the drives", "4k with pi"),
    # whatever it is at now: never skipped as already there, and a refusal is
    # never answered with another format (the Nov 7 fallback to 512 + PI, or
    # 4096 without PI). Afterwards the kernel must read each drive at that
    # block size with that P_TYPE (READ CAPACITY 16, as sd saw it), else the
    # install fails with what the drive said.
    STORAGE_FORMATTED=""; STORAGE_EARLY=""; STORAGE_RENAMED=""
    _st_tool="${STORM_STORMDRIVE:-/usr/sbin/stormdrive}"
    _st_dir="${STORM_RUN:-/run/stormblock}/storage-format"
    _st_sg="${STORM_INV_SG:-/sys/class/scsi_generic}"
    storage_fail() { # why
        echo "FATAL: $1 (#573)"
        ld_write failed "${LOCAL_DISK:-}" "storage: $1"
        rescue_shell
    }
    storage_sys() { # dev -> its sysfs directory (/sys/block/X, or the sg node's for a drive sd made no disk of)
        case "$1" in /dev/sg*) echo "$_st_sg/${1##*/}" ;; *) echo "$SURVEY_SYS/${1##*/}" ;; esac
    }
    # After a format the kernel is asked to read the drive again (#611, owner:
    # Linux must find it without a reboot): a disk it has is rescanned (its
    # new block size and PI), a SCSI device sd made no disk of is bound to
    # sd, and with no SCSI device at all every SCSI host is scanned. Asked at
    # once and every 10 s while the disk is not there; said on stderr, since
    # storage_find's stdout is the device.
    STORAGE_SCSI="${STORM_STORAGE_SCSI:-/sys/bus/scsi/devices}"
    STORAGE_SD_BIND="${STORM_STORAGE_SD_BIND:-/sys/bus/scsi/drivers/sd/bind}"
    STORAGE_SCSI_HOST="${STORM_STORAGE_SCSI_HOST:-/sys/class/scsi_host}"
    storage_wwid_of() { head -n 1 "$1" 2>/dev/null | tr -d '"\\;' | tr '\000-\037' ' ' | sed 's/^ *//; s/ *$//'; }
    storage_kick() { # wwid -> asks the kernel to read that drive again; says what it asked
        for _skd in "$STORAGE_SCSI"/*:*:*:*; do
            [ -r "$_skd/wwid" ] || continue
            [ "$(storage_wwid_of "$_skd/wwid")" = "$1" ] || continue
            _skb=""
            for _skx in "$_skd"/block/*; do [ -e "$_skx" ] && _skb=1; done
            _sksz=0
            for _skx in "$_skd"/block/*/size; do [ -r "$_skx" ] && _sksz=$(cat "$_skx" 2>/dev/null); done
            if [ -n "$_skb" ] && [ "${_sksz:-0}" -le 0 ]; then
                # sd kept the 0 bytes it read before the format: made anew.
                { echo 1 > "$_skd/delete"; } 2>/dev/null
                for _skh in "$STORAGE_SCSI_HOST"/host*; do
                    [ -e "$_skh/scan" ] && { echo "- - -" > "$_skh/scan"; } 2>/dev/null
                done
                echo "${_skd##*/} deleted (0 bytes) and every SCSI host scanned"
            elif [ -n "$_skb" ]; then
                { echo 1 > "$_skd/rescan"; } 2>/dev/null
                echo "a rescan of ${_skd##*/}"
            else
                { echo "${_skd##*/}" > "$STORAGE_SD_BIND"; } 2>/dev/null
                echo "sd bound to ${_skd##*/}"
            fi
            return 0
        done
        for _skh in "$STORAGE_SCSI_HOST"/host*; do
            [ -e "$_skh/scan" ] && { echo "- - -" > "$_skh/scan"; } 2>/dev/null
        done
        echo "a scan of every SCSI host (no SCSI device has it)"
    }
    storage_find() { # wwid -> the block device that has it and a size, waited for up to STORAGE_FIND_SECS
        _sfw=0
        while :; do
            if [ $((_sfw % 10)) = 0 ]; then
                echo "  storage: after ${_sfw}s the kernel asked to read $1 again: $(storage_kick "$1") (#611)" >&2
            fi
            for _sfb in "$SURVEY_SYS"/*; do
                [ -e "$_sfb/device" ] || continue
                [ "$(drive_wwn "$_sfb")" = "$1" ] || continue
                [ "$(cat "$_sfb/size" 2>/dev/null || echo 0)" -gt 0 ] || continue
                echo "/dev/${_sfb##*/}"
                return 0
            done
            [ "$_sfw" -lt "${STORAGE_FIND_SECS:-60}" ] || return 1
            sleep 1
            _sfw=$((_sfw + 1))
        done
    }
    storage_subst() { # words -> each renamed by STORAGE_RENAMED ("old=new ...")
        _ssr=""
        for _ssw in $1; do
            for _ssp in $STORAGE_RENAMED; do [ "${_ssp%%=*}" = "$_ssw" ] && _ssw="${_ssp#*=}"; done
            _ssr="$_ssr $_ssw"
        done
        echo "${_ssr# }"
    }
    # Each drive's lines reach the console as they come (a shell echo,
    # not sed, which may hold them in a buffer for hours), and its log
    # keeps them: the heartbeat says the last, a failure quotes it.
    # `auto` is the fast format (FFMT), else a full FORMAT UNIT: stormdrive's
    # own auto sends nothing to a drive already at the format.
    storage_format() { # dev -> its exit code in $_st_dir/<name>.rc
        _sfn="${1##*/}"
        : > "$_st_dir/$_sfn.log"
        {
            _sfm="$STORAGE_METHOD"
            [ "$_sfm" = auto ] && _sfm=fast
            "$_st_tool" format --device "$1" --block-size "$STORAGE_BLOCK_SIZE" \
                --protection "$STORAGE_PROTECTION" --method "$_sfm" --poll-secs "${STORAGE_POLL_SECS:-60}" 2>&1
            _sfrc=$?
            # Refused fast: the full format, same block size and PI. A drive
            # that refused the block size or the PI refuses it again.
            if [ "$_sfrc" = 3 ] && [ "$STORAGE_METHOD" = auto ]; then
                echo "the fast format was refused: a full FORMAT UNIT to the same format instead"
                "$_st_tool" format --device "$1" --block-size "$STORAGE_BLOCK_SIZE" \
                    --protection "$STORAGE_PROTECTION" --method full --poll-secs "${STORAGE_POLL_SECS:-60}" 2>&1
                _sfrc=$?
            fi
            echo "$_sfrc" > "$_st_dir/$_sfn.rc"
        } | while IFS= read -r _l; do
            # stormdrive names the drive itself on most lines: one name (#597).
            case "$_l" in "$_sfn: "*|"$1: "*) echo "  $_l" ;; *) echo "  $_sfn: $_l" ;; esac
            printf '%s\n' "$_l" >> "$_st_dir/$_sfn.log"
        done
    }
    # Once a minute while drives format (owner: "i need to be able watch
    # progress"): each drive's last line and the time so far on the
    # console, local-disk.json in state formatting, and the install's
    # record on the appliance (`install-report`, one try, never fatal) -
    # a full FORMAT UNIT is ~19 h and must read as the install's stage,
    # not a hang. A drive whose format blocks (IMMED refused) says
    # nothing itself; this line still does.
    storage_beat() { # drives start -> until $_st_dir/beat.stop
        while :; do
            _bi=0
            while [ "$_bi" -lt "${STORAGE_BEAT_SECS:-60}" ]; do
                sleep 1
                [ -e "$_st_dir/beat.stop" ] && return 0
                _bi=$((_bi + 1))
            done
            _bt=$(( ($(date +%s) - $2) / 60 ))
            _bs=""
            for _bd in $1; do
                _bn="${_bd##*/}"
                if [ -e "$_st_dir/$_bn.rc" ]; then _bl="ended"
                else _bl=$(tail -n 1 "$_st_dir/$_bn.log" 2>/dev/null); _bl="${_bl#"$_bd": }"; fi
                _bs="$_bs $_bn: ${_bl:-started};"
            done
            _bs="${_bs# }"
            echo "  FORMAT: ${_bt} min so far - ${_bs%;}"
            ld_write formatting "${LOCAL_DISK:-}" "storage: formatting, ${_bt} min so far - ${_bs%;}"
            "$SURVEY_SB" install-report --stage formatting --detail "${_bt} min so far - ${_bs%;}" >/dev/null 2>&1 &
        done
    }
    storage_said() { # dev -> its last lines, the sense among them
        tail -n 3 "$_st_dir/${1##*/}.log" 2>/dev/null | sed "s|^$1: ||" | tr '\n' ' ' | sed 's/ *$//'
    }
    storage_pi() { # protection word -> the P_TYPE sd reports (protection_type)
        case "$1" in none) echo 0 ;; type1) echo 1 ;; type2) echo 2 ;; type3) echo 3 ;; *) echo "?" ;; esac
    }
    storage_at_format() { # dev -> 0 when the kernel reads it at the asked block size and PI already
        # What sd read with READ CAPACITY 16: the logical block size, and
        # the P_TYPE (protection_type; 0 is PROT_EN=0). A drive with no
        # size, no SCSI disk or no protection_type is not known to be at it.
        _af="$SURVEY_SYS/${1##*/}"
        [ "$(cat "$_af/size" 2>/dev/null || echo 0)" -gt 0 ] || return 1
        [ "$(cat "$_af/queue/logical_block_size" 2>/dev/null)" = "$STORAGE_BLOCK_SIZE" ] || return 1
        _afp=""
        for _sd in "$_af"/device/scsi_disk/*/protection_type; do [ -r "$_sd" ] && _afp=$(cat "$_sd" 2>/dev/null); done
        [ -n "$_afp" ] && [ "$_afp" = "$(storage_pi "$STORAGE_PROTECTION")" ]
    }
    storage_format_run() { # drives -> every one formatted at once, found again and checked
        mkdir -p "$_st_dir"
        _sr_todo="$1"
        # A drive the kernel already reads at the asked format gets no FORMAT
        # UNIT (owner, #614: "skip the format on drives already at 4096 +
        # PI"): forge1's 10 TB sda took 14 h 25 m to get there. It is still
        # laid afresh - what it holds is lost to the lay - and read back below
        # like the rest.
        _sr_fmt=""; _sr_skip=""
        for _dev in $_sr_todo; do
            if storage_at_format "$_dev"; then
                _sr_skip="$_sr_skip $_dev"
                if [ "$STORAGE_PROTECTION" = none ]; then _afs="no PI"; else _afs="PI $STORAGE_PROTECTION"; fi
                echo "  ${_dev##*/}: already $STORAGE_BLOCK_SIZE + $_afs (READ CAPACITY 16), not formatted again (#614)"
            else
                _sr_fmt="$_sr_fmt $_dev"
            fi
        done
        _sr_fmt="${_sr_fmt# }"
        for _dev in $_sr_todo; do drive_wwn "$(storage_sys "$_dev")" > "$_st_dir/${_dev##*/}.wwid"; done
        rm -f "$_st_dir"/*.rc "$_st_dir/beat.stop"
        if [ -n "$_sr_fmt" ]; then
            [ -x "$_st_tool" ] || storage_fail "storage: in ${STORAGE_FROM##*/} formats every drive, and this initramfs has no stormdrive ($_st_tool): it is built with STORMDRIVE_BIN (stormcentral#1335)"
            echo "  FORMAT: $_sr_fmt to $STORAGE_BLOCK_SIZE + PI $STORAGE_PROTECTION ($STORAGE_METHOD), all at once - every byte on them is lost"
            progress step format running "$_sr_fmt to $STORAGE_BLOCK_SIZE + PI $STORAGE_PROTECTION" 2>/dev/null
            progress stage formatting running "$_sr_fmt" 2>/dev/null
            _st_pids=""
            for _dev in $_sr_fmt; do storage_format "$_dev" & _st_pids="$_st_pids $!"; done
            storage_beat "$_sr_fmt" "$(date +%s)" &
            _st_beat=$!
            for _p in $_st_pids; do wait "$_p"; done
            # The beat ends within a second (no sleep left holding the console).
            touch "$_st_dir/beat.stop"; wait "$_st_beat"
        fi
        for _dev in $_sr_skip; do echo 0 > "$_st_dir/${_dev##*/}.rc"; : >> "$_st_dir/${_dev##*/}.log"; done
        _st_bad=""
        for _dev in $_sr_todo; do
            _rc=$(cat "$_st_dir/${_dev##*/}.rc" 2>/dev/null || echo 1)
            case "$_rc" in
            0|4) ;;
            3) _st_bad="$_st_bad $_dev(refused $STORAGE_BLOCK_SIZE + PI $STORAGE_PROTECTION: $(storage_said "$_dev"))"
               echo "refused $STORAGE_PROTECTION: $(storage_said "$_dev")" > "$_st_dir/${_dev##*/}.fmt" ;;
            *) _st_bad="$_st_bad $_dev(exit $_rc: $(storage_said "$_dev"))"
               echo "failed: $(storage_said "$_dev")" > "$_st_dir/${_dev##*/}.fmt" ;;
            esac
        done
        if [ -n "$_st_bad" ]; then
            progress step format failed "failed on${_st_bad}" 2>/dev/null
            storage_fail "the format to $STORAGE_BLOCK_SIZE + PI $STORAGE_PROTECTION failed on${_st_bad}; nothing is laid, and no other format is tried (#595)"
        fi
        progress step format done "${_sr_fmt:-none needed}${_sr_skip:+; already at the format:$_sr_skip}" 2>/dev/null
        # Each drive as the kernel reads it now: by its WWID, since sd may
        # make a new disk of it (a drive it had none for, or one of 0 bytes).
        _pt_want=$(storage_pi "$STORAGE_PROTECTION")
        for _dev in $_sr_todo; do
            _ww=$(cat "$_st_dir/${_dev##*/}.wwid" 2>/dev/null)
            _now="$_dev"
            if [ -n "$_ww" ]; then
                _now=$(storage_find "$_ww") || storage_fail "$_dev ($_ww) was formatted and no disk with its WWID came up"
            elif [ "$(cat "$SURVEY_SYS/${_dev##*/}/size" 2>/dev/null || echo 0)" -le 0 ]; then
                storage_fail "$_dev was formatted and reads no size, and has no WWID to find it again by"
            fi
            [ "$_now" != "$_dev" ] && { STORAGE_RENAMED="$STORAGE_RENAMED $_dev=$_now"; echo "  $_dev is $_now now (WWID $_ww)"; }
            _nsys="$SURVEY_SYS/${_now##*/}"
            _lb=$(cat "$_nsys/queue/logical_block_size" 2>/dev/null)
            _pt=""
            for _sd in "$_nsys"/device/scsi_disk/*/protection_type; do [ -r "$_sd" ] && _pt=$(cat "$_sd" 2>/dev/null); done
            [ "$_lb" = "$STORAGE_BLOCK_SIZE" ] || storage_fail "$_now reads ${_lb:-unknown}-byte blocks after its format to $STORAGE_BLOCK_SIZE: $(storage_said "$_dev")"
            if [ -n "$_pt" ]; then
                [ "$_pt" = "$_pt_want" ] || storage_fail "$_now reads P_TYPE ${_pt} (protection_type) after its format to PI $STORAGE_PROTECTION: $(storage_said "$_dev")"
                if [ "$_pt" = 0 ]; then _pts="PROT_EN=0"; else _pts="PROT_EN=1 P_TYPE $_pt"; fi
            else
                _pts="PI not shown by the kernel (no SCSI disk)"
            fi
            echo "  FORMATTED: $_now ${_ww:+($_ww) }reads $_lb-byte blocks, $_pts (READ CAPACITY 16)"
            [ "$_now" != "$_dev" ] && mv -f "$_st_dir/${_dev##*/}.log" "$_st_dir/${_now##*/}.log" 2>/dev/null
            case " $_sr_skip " in
            *" $_dev "*) echo "already $STORAGE_PROTECTION none" > "$_st_dir/${_now##*/}.fmt" ;;
            *) echo "formatted $STORAGE_PROTECTION $STORAGE_METHOD" > "$_st_dir/${_now##*/}.fmt" ;;
            esac
            STORAGE_FORMATTED="${STORAGE_FORMATTED:+$STORAGE_FORMATTED }$_now"
        done
    }
    # --- END storage format tools
    # --- BEGIN storage layout (covered by tests/initramfs-storage.sh)
    # The install-config's `storage:` (#573; stormcos docs/STORAGE-LAYOUT.md):
    # every drive it takes laid alike - formatted, an ESP, the boot pallets, a
    # system leg, a data region. Read only when the config has the section
    # (option A on #573): without it, the rules above stand unchanged. The
    # plan is the engine's (`image storage-plan`); this block tells it what
    # each drive is and does what it prints. Only `storage:` and
    # `system_drive:` are read from the file, never printed (#275).
    STORAGE_FROM=""; STORAGE_DRIVES=""; STORAGE_SYSTEM=""; STORAGE_STOP=""; STORAGE_SAID=""
    STORAGE_LINKRATE=""
    # The link-rate policy (#642, #646): `linkRate` on a storage.drives entry
    # raises the drive's own programmed maximum to it when the drive programs
    # less (mode page 0x19/1), and holds the HBA phy facing that drive at that rate (a marginal link, at the
    # owner's word, until the drive is replaced), set before anything is
    # formatted or laid, and kept for the node's engine, which applies it
    # again on every boot (a sysfs write does not persist).
    storage_linkrate() {
        _slp="${STORM_RUN:-/run/stormblock}/link-policy"
        rm -f "$_slp" 2>/dev/null
        for _slr in ${STORAGE_LINKRATE:-}; do
            _sld=${_slr%%=*}; _slg=${_slr#*=}
            case "$_sld" in
                */sg*) _sls=$(cat "${STORM_INV_SG:-/sys/class/scsi_generic}/${_sld##*/}/device/sas_address" 2>/dev/null) ;;
                *) _sls=$(cat "$SURVEY_SYS/${_sld##*/}/device/sas_address" 2>/dev/null) ;;
            esac
            # A line a step (#646): the drive's own programmed maximum, the
            # HBA phy's, the rate negotiated after the reset, and a minute of
            # the link's counters, both sides.
            if _slo=$(inv_card_linkrate --dev "$_sld" --max "$_slg" 2>&1); then
                printf '%s\n' "$_slo" | sed "s|^|  storage: $_sld: |"
            else
                printf '%s\n' "$_slo" | sed "s|^|  WARNING: storage: $_sld: its link not held at $_slg Gbit: |"
            fi
            [ -n "$_sls" ] && { mkdir -p "${_slp%/*}"; echo "$_sls $_slg" >> "$_slp"; }
        done
    }
    # The read test (#652): every sd drive storage: takes, read at once,
    # read only (256 MiB a pass, both paths: the block device and sg),
    # before anything is formatted or laid, while the drives are quiet: a
    # line a step on the console, each drive's level against its class, the
    # results kept for the engine's rows. `rd.stormblock.readtest=off` skips it.
    storage_readtest() {
        [ "${READTEST:-on}" = off ] && return 0
        _srd=""
        for _d in ${STORAGE_DRIVES:-}; do
            case "$_d" in /dev/sd*) _srd="$_srd --dev-name $_d" ;; esac
        done
        [ -n "$_srd" ] || return 0
        _srt="${STORM_RUN:-/run/stormblock}/read-test.json"
        mkdir -p "${_srt%/*}"
        # shellcheck disable=SC2086 # one word an option
        if _sro=$(inv_card_readtest $_srd --mib 256 --secs 5 --out "$_srt" 2>&1); then
            printf '%s\n' "$_sro" | sed 's/^/  storage: /'
        else
            printf '%s\n' "${_sro:-the read test did not run (#652)}" | sed 's/^/  WARNING: storage: /'
        fi
    }
    STORAGE_FORCE=""; STORAGE_WIPE=""
    for _icf in "${INSTALL_CONFIG_STAGED:-}" "${INSTALL_CONFIG_FORGE:-${STORM_RUN:-/run/stormblock}/install-config.forge.yaml}"; do
        [ -n "$_icf" ] && [ -f "$_icf" ] || continue
        if grep -q '^storage:' "$_icf"; then STORAGE_FROM="$_icf"; break; fi
    done
    storage_disks() { # every whole disk with media, as the inventory lists them (#597)
        # Not sd_drives (sd and nvme only): `drives: all` is every drive the
        # survey found - virtio (vd*), xvd, mmcblk as well - and the engine's
        # plan says of each why it is taken or not.
        for _d in "$SURVEY_SYS"/*; do
            _n=${_d##*/}
            case "$_n" in loop*|ram*|zram*|ublkb*|ublkc*|nbd*|dm-*|md*|sr*|fd*) continue ;; esac
            [ -e "$_d/device" ] || continue
            [ "$(cat "$_d/size" 2>/dev/null || echo 0)" -gt 0 ] || continue
            echo "$_d"
        done
    }
    storage_plan() { # -> the engine's plan, as shell; the drives are its arguments
        # Its own positional parameters: /init's are not touched.
        set --
        [ -n "$STORAGE_FORCE" ] && set -- --force
        _st_over=""
        [ -n "${INSTALL_OVER:-}" ] && _st_over=$(disk_of "$INSTALL_OVER")
        for _d in $(storage_disks); do
            _dev="/dev/${_d##*/}"
            _s=$(shelf_of "$_d"); _sid=${_s%%|*}; _s=${_s#*|}; _spos=${_s%%|*}; _s=${_s#*|}; _sbay=${_s%%|*}
            _p=$(readlink -f "$_d" 2>/dev/null); _usb=0
            case "$_p" in */usb*) _usb=1 ;; esac
            _rm=$(cat "$_d/removable" 2>/dev/null || echo 0)
            # What it carries, said by name when it is refused: this node's
            # own drive carries this node, which is no refusal.
            _car=""
            # The drives of the node-data set this boot serves are this
            # node's own: a keep-data reinstall finds them carrying it (#573).
            _st_own=""
            case " ${STORAGE_MEMBER_DISKS:-} ${STORAGE_PLAIN_DISKS:-} " in *" $_dev "*) _st_own=1 ;; esac
            if [ "$_dev" != "$_st_over" ] && [ -z "$_st_own" ]; then
                if "$SURVEY_SB" slab list "$_dev" 2>/dev/null | grep -q ': slab \|data slab'; then
                    _car="stormblock slabs (an install)"
                else
                    _car=$(drive_signature "$_dev" "$_d")
                fi
            fi
            set -- "$@" --drive "dev=$_dev;serial=$(drive_serial "$_d");wwn=$(drive_wwn "$_d");model=$(drive_model "$_d");shelf=$_sid;position=$_spos;bay=$_sbay;bytes=$(( $(cat "$_d/size" 2>/dev/null || echo 0) * 512 ));removable=${_rm:-0};usb=$_usb;carries=$_car;running=0"
        done
        # The drives that answer with no readable format (#595), when they
        # may be formatted: they carry nothing anything can read.
        if [ -n "$STORAGE_EARLY_OK" ]; then
            while read -r _dev _d; do
                case "$_dev" in /dev/*) ;; *) continue ;; esac
                _s=$(shelf_of "$_d"); _sid=${_s%%|*}; _s=${_s#*|}; _spos=${_s%%|*}; _s=${_s#*|}; _sbay=${_s%%|*}
                set -- "$@" --drive "dev=$_dev;serial=$(drive_serial "$_d");wwn=$(drive_wwn "$_d");model=$(drive_model "$_d");shelf=$_sid;position=$_spos;bay=$_sbay;bytes=0;removable=0;usb=0;carries=;running=0;ready=0"
            done <<STEOF
$(inv_unready)
STEOF
        fi
        "$SURVEY_SB" image storage-plan --config "$STORAGE_FROM" "$@"
    }
    case "${SLAB:-}" in /dev/*) _st_local=1 ;; *) _st_local="" ;; esac
    if [ -n "$STORAGE_FROM" ] && [ -n "$_st_local" ]; then
        echo "  storage: in ${STORAGE_FROM##*/} - this boot runs from $SLAB, nothing is laid (#573)"
        STORAGE_FROM=""
    fi
    # storage: lays drives on an install only (#598): the appliance asked for
    # one (the install ticket), the probe rules this disk installed over, or
    # the boot media hands its own install-config down. forge stages this
    # host's install-config on every claim, so an ordinary boot - a reboot,
    # a power cut - has it too, and must boot what the install laid (the
    # set and the legs are served above), never select drives again.
    if [ -n "$STORAGE_FROM" ] && [ ! -e "${STORM_INSTALL_TICKET:-/run/stormblock/install.json}" ] \
       && [ -z "${INSTALL_OVER:-}" ] && [ "$STORAGE_FROM" != "${INSTALL_CONFIG_STAGED:-}" ]; then
        echo "  storage: in ${STORAGE_FROM##*/} - this boot is no install: the drives are booted as laid, none is selected (#598)"
        STORAGE_FROM=""
    fi
    # The kernel's own words on the console while an install formats, lays
    # and fills its drives (#625: forge1 sdb's write failed with no sense on
    # the serial console). Every install: one that storage: lays, or one an
    # install ticket asks for (a single drive, laid by boot-local later).
    # Console loglevel 7 shows KERN_INFO, where sd prints a failed command's
    # sense; put back just before switch_root. An ordinary boot: untouched.
    STORAGE_PRINTK="${STORM_PRINTK:-/proc/sys/kernel/printk}"
    STORAGE_PRINTK_WAS=""
    if [ -n "$STORAGE_FROM" ] || [ -e "${STORM_INSTALL_TICKET:-/run/stormblock/install.json}" ] || [ -n "${INSTALL_OVER:-}" ]; then
        STORAGE_PRINTK_WAS=$(cut -f1 "$STORAGE_PRINTK" 2>/dev/null | tr -dc 0-9)
        if [ -n "$STORAGE_PRINTK_WAS" ] && [ "$STORAGE_PRINTK_WAS" -lt 7 ]; then
            if echo 7 > "$STORAGE_PRINTK" 2>/dev/null; then
                echo "  install: console loglevel 7 (was $STORAGE_PRINTK_WAS): the kernel's messages, SCSI sense included, on the console until switch_root (#625)"
            else
                echo "  install: console loglevel $STORAGE_PRINTK_WAS, not raised: the kernel's SCSI sense is not on the console (#625)"
            fi
        elif [ -n "$STORAGE_PRINTK_WAS" ]; then
            echo "  install: console loglevel $STORAGE_PRINTK_WAS: the kernel's messages, SCSI sense included, on the console (#625)"
        fi
    fi
    if [ -n "$STORAGE_FROM" ] && [ "$OVERRIDE" != recovery ] && [ "${ASSIMILATE:-}" != off ] \
       && [ "${ASSIMILATE:-}" != ambiguous ]; then
        # The wipe word: rd.stormblock.assimilate=force on this boot's
        # command line, never the force an install ticket makes of ASSIMILATE
        # (#148). An install the appliance asks for keeps the data half
        # (#311): on forge1 12.86 the ticket's force passed for the wipe word
        # and a keep-data reinstall formatted its 10 TB drive (#609).
        [ "${ASSIMILATE:-}" = force ] && [ "${ASSIMILATE_ASKED:-}" = force ] && STORAGE_FORCE=1
        # A drive with no readable format (#595) is formatted before the
        # plan that lays it: on an install (no node-data set served yet) or
        # with the wipe word. A node already laid leaves it to the operator
        # (#593), said below.
        STORAGE_EARLY_OK=""
        { [ -z "${STORAGE_SERVED:-}" ] || [ -n "$STORAGE_FORCE" ]; } && STORAGE_EARLY_OK=1
        _st_pass=1
        while :; do
            STORAGE_UNREADY=""
            # Only its stdout is shell: the engine's log lines (stderr) are
            # kept apart, never eval'd (#597: "/init: eval: … not found").
            mkdir -p "$_st_dir"
            _st_wipe_was="$STORAGE_WIPE"; STORAGE_WIPE=""
            if _st_out=$(storage_plan 2>"$_st_dir/plan.err"); then
                eval "$_st_out"
            else
                STORAGE_STOP="the engine could not plan storage: ($( { printf '%s\n' "$_st_out"; cat "$_st_dir/plan.err"; } | grep . | tail -n 1))"
            fi
            [ -z "$STORAGE_WIPE" ] && STORAGE_WIPE="$_st_wipe_was"
            # The wipe word for this install (#614): `storage.wipe` in the
            # install-config, written by the operator's tool for one install
            # (stormcentral's `testhost install --force`). It is
            # STORAGE_FORCE, as rd.stormblock.assimilate=force is; recovery
            # and assimilate=off never reach here. Planned again with it, so
            # the drives with no readable format are in the plan too.
            if [ -z "$STORAGE_STOP" ] && [ -n "$STORAGE_WIPE" ] && [ -z "$STORAGE_FORCE" ]; then
                STORAGE_FORCE=1
                echo "  storage: wipe asked by $STORAGE_WIPE: every drive storage: takes is formatted and laid, whatever it holds (#614)"
                if [ -z "$STORAGE_EARLY_OK" ]; then
                    STORAGE_EARLY_OK=1
                    continue
                fi
            fi
            # A drive the card lists and the kernel never made a SCSI device
            # of (#611): formatted through the card's own pass-through, then
            # the kernel asked to look again, and planned again with the rest.
            if [ -z "$STORAGE_STOP" ] && [ -n "$STORAGE_EARLY_OK" ] && [ -z "${_st_card_done:-}" ]; then
                _st_card_done=1
                _st_cards=$(inv_card pending | sed 's/^.*:sas-//')
                if [ -n "$_st_cards" ] && ! grep -qE '^[[:space:]]*drives:[[:space:]]*all' "$STORAGE_FROM" 2>/dev/null; then
                    echo "WARNING: storage: the card lists drives the kernel has no device for: $(echo $_st_cards); only drives: all takes them (#611)"
                elif [ -n "$_st_cards" ]; then
                    echo "  storage: $(echo $_st_cards) listed by the card with no SCSI device - formatted through the card to $STORAGE_BLOCK_SIZE + PI $STORAGE_PROTECTION (a full FORMAT UNIT), then found again (#611)"
                    # The card's rows as found, before anything is sent (#595).
                    inv_card view | sed 's/^/    /'
                    # Reported as the sg path is (#595, owner on forge1: "No
                    # way to monitor progress"): each drive's lines on the
                    # console as they come (a shell echo, never a buffer), a
                    # line a minute with %, ETA and time so far from the
                    # binary, and the minute beat (`FORMAT: N min so far`,
                    # local-disk.json and the install record in `formatting`)
                    # over the card's drives too.
                    mkdir -p "$_st_dir"
                    rm -f "$_st_dir/beat.stop"
                    _st_cp=""
                    for _sc in $_st_cards; do
                        rm -f "$_st_dir/$_sc.rc"; : > "$_st_dir/$_sc.log"
                        { inv_card_act --sas "$_sc" --action format --block-size "$STORAGE_BLOCK_SIZE" --pi "$STORAGE_PROTECTION" --wait 2>&1
                            echo $? > "$_st_dir/$_sc.rc"; } | while IFS= read -r _l; do
                            case "$_l" in "$_sc: "*) echo "  storage: $_l" ;; *) echo "  storage: $_sc: $_l" ;; esac
                            printf '%s\n' "$_l" >> "$_st_dir/$_sc.log"
                        done &
                        _st_cp="$_st_cp $!"
                    done
                    progress step format running "$(echo $_st_cards) through the card" 2>/dev/null
                    progress stage formatting running "through the card: $(echo $_st_cards)" 2>/dev/null
                    storage_beat "$_st_cards" "$(date +%s)" &
                    _st_beat=$!
                    for _p in $_st_cp; do wait "$_p" 2>/dev/null; done
                    touch "$_st_dir/beat.stop"; wait "$_st_beat" 2>/dev/null
                    _st_cbad=""
                    for _sc in $_st_cards; do
                        [ "$(cat "$_st_dir/$_sc.rc" 2>/dev/null || echo 1)" = 0 ] || _st_cbad="$_st_cbad $_sc($(storage_said "$_sc"))"
                    done
                    if [ -n "$_st_cbad" ]; then
                        progress step format failed "through the card:$_st_cbad" 2>/dev/null
                        storage_fail "the format through the card failed on$_st_cbad (#611); nothing is laid"
                    fi
                    # Found again (#620: forge1's three drives, 850 min of
                    # FORMAT UNIT, and the install gave up 9 s later). A
                    # format that succeeded is never thrown away: while the
                    # card still lists a drive with no SCSI device, each is
                    # asked through the card every 10 s (TEST UNIT READY,
                    # START UNIT when it asks for one, READ CAPACITY 16) and
                    # Linux asked to find it (its host scanned, its phy's link
                    # reset). A line a minute and the install record's beat
                    # while it waits; after STORAGE_FIND_SECS (600) a drive
                    # ready on the card that Linux still has no device for is
                    # said with the card's words and the kernel's, and the
                    # install goes on waiting: a power cycle finds them, and
                    # the next install formats nothing (#614).
                    _st_cw=0
                    _st_t0=$(date +%s)
                    while [ -n "$(inv_card pending)" ]; do
                        if [ $((_st_cw % ${STORAGE_KICK_SECS:-10})) = 0 ]; then
                            inv_rescan "$(inv_settling)" >/dev/null
                            _st_wait=""
                            for _sc in $(inv_card pending | sed 's/^.*:sas-//'); do
                                _sr=$(inv_card_ready --sas "$_sc" --kick 2>&1)
                                _st_wait="$_st_wait $_sc"
                                [ $((_st_cw % ${STORAGE_BEAT_SECS:-60})) = 0 ] && echo "  storage: ${_sr} - waiting for Linux to find it ($(( ($(date +%s) - _st_t0) / 60 )) min) (#620)"
                            done
                            if [ $((_st_cw % ${STORAGE_BEAT_SECS:-60})) = 0 ] && [ "$_st_cw" -gt 0 ]; then
                                "$SURVEY_SB" install-report --stage formatting --detail "formatted through the card; waiting for Linux to find$_st_wait ($(( ($(date +%s) - _st_t0) / 60 )) min)" >/dev/null 2>&1 &
                                progress stage formatting running "formatted; waiting for Linux to find$_st_wait" 2>/dev/null
                            fi
                        fi
                        if [ "$_st_cw" -ge "${STORAGE_FIND_SECS:-600}" ] && [ $(( (_st_cw - ${STORAGE_FIND_SECS:-600}) % 600 )) = 0 ]; then
                            echo "  STORAGE: formatted through the card, and after $(( ($(date +%s) - _st_t0) / 60 )) min Linux has no device for:$(echo " $(inv_card pending | sed 's/^.*:sas-//')") (#620)"
                            echo "  what the card says now:"
                            inv_card view | sed 's/^/    /'
                            for _sc in $(inv_card pending | sed 's/^.*:sas-0x//'); do
                                dmesg 2>/dev/null | grep -i "$_sc" | tail -n 4 | sed 's/^/    kernel: /'
                            done
                            echo "  The formats are kept. Power-cycle the machine: the card enumerates the drives from power-on,"
                            echo "  and the next install finds them at $STORAGE_BLOCK_SIZE + PI $STORAGE_PROTECTION and formats nothing (#614)."
                            echo "  This install waits for them; it never drops a finished format to a shell."
                            progress stage formatting running "formatted; Linux has no device for$_st_wait: power-cycle (the formats are kept)" 2>/dev/null
                        fi
                        sleep 1; _st_cw=$((_st_cw + 1))
                    done
                    echo "  storage: every drive the card formatted has a Linux device again, after $(( ($(date +%s) - _st_t0) / 60 )) min (#620)"
                    inv_card view | sed 's/^/    /'
                    continue
                fi
            fi
            [ -z "$STORAGE_STOP" ] && [ -n "$STORAGE_UNREADY" ] || break
            if [ "$_st_pass" != 1 ]; then
                STORAGE_STOP="$STORAGE_UNREADY still not ready after the format"
                break
            fi
            printf '%s\n' "$STORAGE_SAID" | sed 's/^/  /'
            echo "  storage: $STORAGE_UNREADY not ready (no readable format) - formatted first, then planned again (#595)"
            storage_format_run "$STORAGE_UNREADY"
            STORAGE_EARLY="$STORAGE_FORMATTED"
            _st_pass=2
        done
        if [ -z "$STORAGE_EARLY_OK" ]; then
            _st_un=$(inv_unready | awk '$1 ~ /^\/dev\// {print $1}' | tr '\n' ' ')
            [ -n "$_st_un" ] && echo "WARNING: storage: ${_st_un% } not ready (no readable format) and this node's set is served: not formatted on this boot; install with the wipe word to take them (#595, #593)"
        fi
        if [ -n "$STORAGE_STOP" ]; then
            echo "  STOP: storage: in ${STORAGE_FROM##*/}: $STORAGE_STOP (#573). No drive is taken. The drives:"
            sd_list
            SV_WHY="$STORAGE_STOP"
            for _d in $(sd_drives); do ld_skip "/dev/${_d##*/}" "storage: in ${STORAGE_FROM##*/} is refused (#573)"; done
            ASSIMILATE=ambiguous
            STORAGE_DRIVES=""
            NAMED_DISK=""
        elif [ -n "$STORAGE_DRIVES" ]; then
            printf '%s\n' "$STORAGE_SAID" | sed 's/^/  /'
            storage_linkrate
            storage_readtest
            _st_first=${STORAGE_SYSTEM%% *}
            if [ -n "$NAMED_DISK" ] && [ "/dev/$NAMED_DISK" != "$_st_first" ]; then
                echo "  rd.stormblock.slab= names /dev/$NAMED_DISK; storage: lays every drive, $_st_first first (#573)"
            fi
            NAMED_DISK="${_st_first##*/}"
            CHOSEN_BY=storage
            # The node-data set this boot serves is no drive storage: names,
            # and it is this node's data half (#689: forge1's install over it
            # was taken for a fresh one, and every release since 11-17 laid
            # the drives again and lost it). It stays what the install is
            # over: the format below keeps it, or stops.
            if [ -n "${INSTALL_OVER:-}" ] && [ -n "${STORAGE_SERVED:-}" ] && [ "$INSTALL_OVER" = "$STORAGE_SERVED" ]; then
                echo "  this node's data half is on $INSTALL_OVER, the node-data set over ${STORAGE_MEMBER_DISKS:-its drives}: an install keeps it (#689)"
            elif [ -n "${INSTALL_OVER:-}" ] && ! printf ' %s ' "$STORAGE_DRIVES" | grep -q " $(disk_of "$INSTALL_OVER") "; then
                echo "  this node is on $INSTALL_OVER now; storage: does not take it"
                INSTALL_OVER=""
            fi
        fi
    fi
    # --- END storage layout
    # The drive that already holds this node's data half (#351, rule 1),
    # found once: the named drive's, else one on the machine's own shelves,
    # else (no own drive carries one) an external shelf's. Two of them at
    # either step is not "this node's" - nothing says which - and the install
    # stops, naming them (never the first one the bus listed).
    DATA_SLAB_DRIVE=""
    DATA_SLAB_MANY=""
    _lds_own=""
    _lds_ext=""
    for d in "$SURVEY_SYS"/sd* "$SURVEY_SYS"/nvme*n*; do
        [ -e "$d" ] || continue
        [ "$(cat "$d/removable" 2>/dev/null)" = "1" ] && continue
        if [ -n "$NAMED_DISK" ]; then
            [ "${d##*/}" = "$NAMED_DISK" ] || continue
        fi
        "$SURVEY_SB" slab list "/dev/${d##*/}" 2>/dev/null | grep -q "role=data" || continue
        if drive_external "$d"; then
            _lds_ext="$_lds_ext /dev/${d##*/}"
        else
            _lds_own="$_lds_own /dev/${d##*/}"
        fi
    done
    for _lds in "$_lds_own" "$_lds_ext"; do
        case "$(echo $_lds | wc -w)" in
        0) continue ;;
        1) DATA_SLAB_DRIVE="${_lds# }" ;;
        *)
            # Rule 1 names the drive holding this node's *system* slab: of
            # several data slabs, the one whose drive (or #402 partner)
            # carries the system half too is this node's, when it is the
            # only one.
            _lds_sys=""
            for _l in $_lds; do
                if carries_system_half "$_l" || partner_of "$_l" >/dev/null; then
                    _lds_sys="$_lds_sys $_l"
                fi
            done
            if [ "$(echo $_lds_sys | wc -w)" -eq 1 ]; then
                DATA_SLAB_DRIVE="${_lds_sys# }"
            else
                DATA_SLAB_MANY="${_lds# }"
            fi ;;
        esac
        break
    done
    # Rule 4 (#478): nothing names a drive and none holds this node - or
    # several hold a node and none can be told this one - the machine's first
    # drive. Not when this boot runs from a local disk: that is the system
    # drive, and nothing else is taken.
    case "$SLAB" in /dev/*) _sd_local="$(disk_of "$SLAB")" ;; *) _sd_local="" ;; esac
    if [ -z "$NAMED_DISK" ] && [ -z "${INSTALL_OVER:-}" ] && [ -z "$DATA_SLAB_DRIVE" ] && [ -z "$_sd_local" ] \
       && [ "${ASSIMILATE:-}" != ambiguous ]; then
        _fd=$(first_drive)
        if [ -n "$_fd" ]; then
            NAMED_DISK="${_fd%%	*}"; NAMED_DISK="${NAMED_DISK##*/}"
            CHOSEN_BY=first
            if [ -n "$DATA_SLAB_MANY" ]; then
                echo "  more than one drive carries a stormblock data slab ($DATA_SLAB_MANY) and none"
                echo "  can be told this node's; the first drive is taken, the others left (#478)"
                case " $DATA_SLAB_MANY " in *" /dev/$NAMED_DISK "*) DATA_SLAB_DRIVE="/dev/$NAMED_DISK" ;; esac
                DATA_SLAB_MANY=""
            fi
            echo "  SYSTEM DRIVE: /dev/$NAMED_DISK, this machine's first drive (no system_drive in its"
            echo "  install-config; first by controller and port order: ${_fd#*	}) (#478)"
            if [ "$(cat "$SURVEY_SYS/$NAMED_DISK/queue/rotational" 2>/dev/null)" = 1 ]; then
                for _fd_s in $(sd_drives); do
                    [ "${_fd_s##*/}" = "$NAMED_DISK" ] && continue
                    [ "$(cat "$_fd_s/queue/rotational" 2>/dev/null)" = 1 ] && continue
                    [ "$(cat "$_fd_s/removable" 2>/dev/null)" = 1 ] && continue
                    case "$(readlink -f "$_fd_s" 2>/dev/null)" in */usb*) continue ;; esac
                    drive_external "$_fd_s" && continue
                    echo "  the rotating drive before the solid-state ${_fd_s##*/}, which is left for the fast tier (#672)"
                done
            fi
        fi
    fi
    # Rule 3: the drive holding this node is the one considered, so a blank
    # drive beside it is never taken in its place.
    if [ -z "$NAMED_DISK" ] && [ -n "$DATA_SLAB_DRIVE" ] && [ -z "$_sd_local" ]; then
        NAMED_DISK="${DATA_SLAB_DRIVE##*/}"
        CHOSEN_BY=node
    fi
    local_data_slab() { # -> the one local drive that carries this node's data slab
        [ -n "$DATA_SLAB_DRIVE" ] && echo "$DATA_SLAB_DRIVE"
    }
    release_on() { # disk -> sets RELEASE_ON: another | same | cut | unknown
        # A node on two drives holds its release on both (#402).
        _ro_with=$(partner_of "$1") || _ro_with=""
        R_OUT=$("$SURVEY_SB" slab holds "$1" "$CLAIMED" ${_ro_with:+--with "$_ro_with"} 2>&1)
        R_RC=$?
        [ -n "$R_OUT" ] && echo "  $R_OUT"
        case "$R_RC" in
        1) RELEASE_ON=another ;;
        0) RELEASE_ON=same ;;
        3) RELEASE_ON=cut ;;
        *) RELEASE_ON=unknown ;;
        esac
    }
    # An install never wipes data (#311, owner 2026-10-06): it touches the
    # system drive only, and only its system half. A disk that carries a data
    # slab is installed over without `force`: `boot-local` lays the system half
    # again and adopts the data half, the release's keep/replace/migrate policy
    # deciding each data volume it names. `force` is left for a drive with no
    # data slab on it.
    has_data_slab() { # disk -> 0 when it carries a stormblock data slab
        "$SURVEY_SB" slab list "$1" 2>/dev/null | grep -q "role=data"
    }
    INSTALL_KEEP=""
    install_keeping() { # disk why
        INSTALL_OVER="$1"
        INSTALL_KEEP=1
        INSTALL_FRESH=1
        ASSIMILATE=any
        echo "  INSTALL: $1 $2 - laying its system half again for this"
        echo "  release; its data half is kept, every volume on it adopted (#311)"
    }
    INSTALL_FRESH=""
    KEPT=""
    RELEASE_ON=""
    if [ "${ASSIMILATE:-}" = ambiguous ] || [ -n "$GUESSED" ] || [ "$OVERRIDE" = recovery ]; then
        :
    elif [ -e "${STORM_INSTALL_TICKET:-/run/stormblock/install.json}" ] \
       && [ "${ASSIMILATE:-}" = force ]; then
        if [ -n "${INSTALL_OVER:-}" ] && has_data_slab "$INSTALL_OVER"; then
            install_keeping "$INSTALL_OVER" "is to be installed (asked by the appliance)"
        elif KEPT=$(local_data_slab); then
            install_keeping "$KEPT" "is to be installed (asked by the appliance)"
        else
            INSTALL_FRESH=1
        fi
    elif [ -n "${CLAIMED:-}" ] && [ "$SLAB" = "$CLAIMED" ]; then
        if [ "${ASSIMILATE:-}" = off ]; then
            echo "  booting the claimed image, and ${OFF_WHY:-rd.stormblock.assimilate=off}: no local drive is touched"
            KEPT=$(local_data_slab) && ld_refused "$KEPT" "${OFF_WHY:-rd.stormblock.assimilate=off}"
        elif [ -n "${INSTALL_OVER:-}" ] && has_data_slab "$INSTALL_OVER"; then
            install_keeping "$INSTALL_OVER" "does not hold the claimed release"
        elif [ -n "${INSTALL_OVER:-}" ]; then
            ASSIMILATE=force
            INSTALL_FRESH=1
            echo "  INSTALL: $INSTALL_OVER does not hold the claimed release and carries no data"
            echo "  slab - laying the release fresh on it"
        elif KEPT=$(local_data_slab); then
            release_on "$KEPT"
            case "$RELEASE_ON" in
            another)
                install_keeping "$KEPT" "holds another release than the one claimed"
                ;;
            same)
                echo "  RECOVERY: $KEPT holds the release claimed - kept, its data half untouched (#261)"
                ;;
            cut)
                echo "  RECOVERY: $KEPT holds the release claimed, its install cut short -"
                echo "  kept, its data half untouched (#258)"
                ;;
            *)
                ASSIMILATE=held
                echo "  LEFT ALONE: cannot tell which release $KEPT holds - neither wiped nor"
                echo "  merged; every local drive is left alone and this boot runs from the appliance (#261)"
                ld_refused "$KEPT" "cannot tell which release it holds (slab holds: ${R_OUT:-no answer})"
                ;;
            esac
        elif [ -e "${STORM_NO_INTENT:-/run/stormblock/no-intent}" ]; then
            ASSIMILATE=force
            INSTALL_FRESH=1
            echo "  INSTALL: no local drive carries a data slab, so a fresh slab is laid (#236)"
        fi
    fi
    LOCAL_DISK=""
    # The disk the probe found bootable and ruled an install over: that is
    # the one to install onto, not whichever drive the scan meets first.
    if [ -n "$INSTALL_FRESH" ] && [ -n "${INSTALL_OVER:-}" ] \
       && { [ -e "$INSTALL_OVER" ] || [ -e "$SURVEY_DEV/${INSTALL_OVER#/dev/}" ]; }; then
        LOCAL_DISK="$INSTALL_OVER"
        echo "  installing over $INSTALL_OVER, the disk this machine booted from until now"
    fi
    if [ -n "$INSTALL_KEEP" ] && [ -z "$LOCAL_DISK" ]; then
        echo "  $INSTALL_OVER is not here to install over - every local drive is left alone"
        ASSIMILATE=held
    fi
    case "${ASSIMILATE:-any}" in
    off) echo "  ${OFF_WHY:-rd.stormblock.assimilate=off}: leaving every local drive alone" ;;
    held) echo "  leaving every local drive alone this boot; writes stay on the appliance (#261)" ;;
    ambiguous) echo "  the system drive is not known: every local drive is left alone (#351)" ;;
    blank|any|force)
        # Every drive is looked at; the ones an install could write are
        # candidates, "dev|own|why" or "dev|external|why" lines, and the
        # choice is made once all are known (#351): never the first one the
        # bus happened to list.
        SV_CANDS=""
        SV_TAKEOVER=""
        SV_OWN=0
        SV_EXT=0
        SV_DRIVES=""
        sv_cand() { # dev /sys/block/X why
            if drive_external "$2"; then _svp=external; else _svp=own; fi
            SV_CANDS="$SV_CANDS
$1|$_svp|$3"
        }
        for d in "$SURVEY_SYS"/sd* "$SURVEY_SYS"/nvme*n*; do
            [ -n "$LOCAL_DISK" ] && break
            [ -e "$d" ] || continue
            dev="/dev/$(basename "$d")"
            # Every drive left is said why, for the diskless verdict (#427):
            # the Dell's "no local drive to take" named none of its reasons.
            if [ "$(cat "$d/removable" 2>/dev/null)" = "1" ]; then
                ld_skip "$dev" "removable"; continue
            fi
            if ! [ "$(cat "$d/size" 2>/dev/null || echo 0)" -gt 0 ]; then
                ld_skip "$dev" "no media (size 0)"; continue
            fi
            # Do not eat the disk this boot is running from: it is the
            # system drive, and no other is taken beside it (#351).
            case "$SLAB" in /dev/*)
                if [ "$(disk_of "$SLAB")" = "$dev" ]; then
                    RUNNING_FROM="$dev"
                    ld_skip "$dev" "this boot runs from it"
                    continue
                fi ;;
            esac
            if drive_external "$d"; then SV_EXT=$((SV_EXT + 1)); else SV_OWN=$((SV_OWN + 1)); fi
            SV_DRIVES="$SV_DRIVES
    $(drive_desc "$d" "$dev")"
            may_take "$d" "$dev" || { ld_skip "$dev" "${LD_WHY:-not the drive named}"; continue; }
            # One half of a node on two drives (#402): its system slab names
            # the other's data slab. Never laid over by the scan - "system
            # slabs only, no identity" is true of the SSD and its partner holds
            # the identity. An install of such a node takes its data drive
            # above and finds the system drive by the pairing.
            if [ "$CHOSEN_BY" != system_drive ] && [ "$CHOSEN_BY" != storage ] && _sv_pp=$(partner_of "$dev"); then
                echo "  $dev holds one half of this node, $_sv_pp the other - not taken by the scan (#402)"
                ld_skip "$dev" "one half of this node on two drives, with $_sv_pp (#402)"
                continue
            fi
            probe=$("$SURVEY_SB" slab list "$dev" 2>&1)
            case "$probe" in
                *": slab "*|*"data slab"*)
                    # `force` is the one policy that answers "and take it
                    # anyway". A drive carrying a slab from an install that
                    # was abandoned is indistinguishable from one carrying a
                    # live node's identity, and under every other policy that
                    # drive is refused for the life of the machine — here by
                    # the survey, and again by `boot-local`'s own guard.
                    if [ "$ASSIMILATE" = force ]; then
                        sv_cand "$dev" "$d" "$dev already carries a stormblock slab - taking it anyway (force)"
                        continue
                    fi
                    # A drive that is *this node's own layout* — both halves,
                    # data and system — is taken and updated rather than left
                    # alone. That is what an install is: `boot-local` replaces
                    # the system half, where the goldens live, and keeps the
                    # data half, which holds the CA key and the ServiceAccount
                    # signing key. Nothing irreplaceable is destroyed, so this
                    # needs no `force`.
                    #
                    # Leaving it alone is what made a reinstall a dead end: the
                    # node booted the fresh image, refused its own disk, and
                    # ran from the appliance for the rest of its life.
                    #
                    # Both halves are required. A lone data slab is an
                    # abandoned install and only `force` answers for it.
                    if [ "$ASSIMILATE" != blank ] \
                       && printf '%s\n' "$probe" | grep -q "role=data" \
                       && printf '%s\n' "$probe" | grep -q "role=system"; then
                        sv_cand "$dev" "$d" "$dev is this node's own layout - taking it to replace the system half"
                        continue
                    fi
                    # **No data slab, no identity.** A drive whose slabs are
                    # all system-role holds goldens at most. Those are what
                    # every install replaces, and nothing on such a drive is
                    # this node's CA key or its ServiceAccount signing key,
                    # because those live only in a data slab. `boot-local`'s
                    # own guard (`data_slab_on`) already takes this view and
                    # lays fresh slabs over it. Only the survey refused.
                    #
                    # It refused on every boot. A 2 TB drive left by an older
                    # flow-over, one system slab across the whole disk with
                    # nothing in it, was "somebody else's arrangement". So the
                    # node claimed a fresh clone from the appliance every boot
                    # and nothing written to a -data volume survived a reboot
                    # (stormblock#118):
                    #
                    #   /dev/sda is already a stormblock slab - leaving it
                    #   no local drive to take; writes stay on the appliance
                    #
                    # `blank` still leaves it: that policy asks for a drive
                    # that carries nothing at all.
                    if [ "$ASSIMILATE" != blank ] \
                       && ! printf '%s\n' "$probe" | grep -q "role=data"; then
                        sv_cand "$dev" "$d" "$dev carries system slabs only - no identity on it; this node will take it"
                        continue
                    fi
                    echo "  $dev is already a stormblock slab - leaving it"
                    ld_skip "$dev" "carries stormblock slabs that rd.stormblock.assimilate=$ASSIMILATE does not take"
                    ld_refused "$dev" "carries stormblock slabs that rd.stormblock.assimilate=$ASSIMILATE does not take" ;;
                *)
                    # Not a stormblock slab: taken only when blank (#273).
                    # `force` may still clear the drive the command line
                    # names, whatever it carries; never another.
                    sig=$(drive_signature "$SURVEY_DEV/${d##*/}" "$d")
                    # The chosen drive is taken over when what it carries is a
                    # partition table, a filesystem or an old install (#478,
                    # owner: "an install must go over an existing system
                    # install"). A RAID member is not one: left.
                    if [ "$sig" = "data in its first MiB" ] && [ "${d##*/}" = "$NAMED_DISK" ] \
                       && [ "$ASSIMILATE" != blank ]; then
                        SV_TAKEOVER="$dev"
                        sv_cand "$dev" "$d" "$dev carries $sig (an old install, partitions) - taken over (#478)"
                    # `force` clears anything else only on a drive named
                    # outright (rd.stormblock.slab=, system_drive), never on
                    # the first drive or the node's by default (#478).
                    elif [ -n "$sig" ] && ! { [ "$ASSIMILATE" = force ] && [ "${d##*/}" = "$NAMED_DISK" ] \
                            && { [ "$CHOSEN_BY" = named ] || [ "$CHOSEN_BY" = system_drive ] || [ "$CHOSEN_BY" = storage ]; }; }; then
                        echo "  $dev carries $sig - not ours and not blank, leaving it (#273)"
                        ld_skip "$dev" "carries $sig, not ours and not blank (#273)"
                        if [ -z "$LD_ODRIVE" ]; then
                            LD_ODRIVE="$dev"
                            LD_OWHY="carries $sig and is not a readable stormblock slab ($(printf '%s' "$probe" | head -1))"
                        fi
                    elif [ "$ASSIMILATE" = blank ] && \
                       "$SURVEY_SB" slab list "$dev" 2>&1 | grep -q "partition"; then
                        echo "  $dev carries partitions and the policy is 'blank' - leaving it"
                        ld_skip "$dev" "carries partitions and the policy is 'blank'"
                    else
                        sv_cand "$dev" "$d" "$dev is nobody's - this node will take it"
                    fi ;;
            esac
        done
        # The choice (#351): the named drive; else the one drive on the
        # machine's own shelves; else the single drive in all. Never with
        # this boot running from a local disk: that disk is the system drive.
        # The choice was made above (#478): the one drive considered is the
        # one taken, when it may be. Nothing else is ever taken in its place.
        SV_PICK=""
        if [ -z "$LOCAL_DISK" ] && [ -z "$RUNNING_FROM" ] && [ -n "$SV_CANDS" ] && [ -n "$NAMED_DISK" ]; then
            SV_PICK=$(printf '%s\n' "$SV_CANDS" | grep . | head -n 1)
            if [ -n "$SV_PICK" ]; then
                LOCAL_DISK="${SV_PICK%%|*}"
                echo "  ${SV_PICK##*|}"
                echo "  ($(chosen_how), #478)"
                if [ "$SV_TAKEOVER" = "$LOCAL_DISK" ] && [ "$ASSIMILATE" != force ]; then
                    ASSIMILATE=force
                fi
            fi
        fi
        if [ -z "$LOCAL_DISK" ] && [ -z "$RUNNING_FROM" ] && [ -n "$NAMED_DISK" ]; then
            echo "  /dev/$NAMED_DISK ($(chosen_how)) cannot be taken; no other drive is taken in its place"
        fi
        if [ -z "$LOCAL_DISK" ] && [ -n "$RUNNING_FROM" ]; then
            # Not diskless: the boot runs from the node's own disk (#427).
            # "No local drive to take" here read as a node on the appliance.
            echo "  booting from $RUNNING_FROM, this node's own disk: no other drive to take"
        elif [ -z "$LOCAL_DISK" ] && [ -z "$SV_WHY" ]; then
            echo "  no local drive to take; writes stay on the appliance"
        fi
        # The override travels with the policy, not with the branch that
        # picked the drive.
        #
        # `slab list` and `boot-local` do not ask the same question. This
        # drive answered "not a slab" here — no whole-device slab magic — and
        # was chosen as nobody's, and then boot-local read its GPT, found a
        # partition typed as a data slab, and refused it. Setting the flag
        # only where the survey *saw* a slab left the common case, a drive
        # with a partition table from an abandoned install, still stuck.
        # Never over a data slab (#311): whatever path chose this drive, a
        # node's data half is not destroyed by an install. Without force a
        # drive with both halves has its system half laid again; one with a
        # data slab alone is refused by `boot-local`, and the node runs from
        # the appliance with the drive untouched.
        if [ "$ASSIMILATE" = force ] && [ -n "$LOCAL_DISK" ] && has_data_slab "$LOCAL_DISK"; then
            echo "  $LOCAL_DISK carries a data slab - not destroying it: an install"
            echo "  never wipes data (#311); its system half is laid again, the data kept"
            ASSIMILATE=any
        fi
        if [ "$ASSIMILATE" = force ] && [ -n "$LOCAL_DISK" ]; then
            FORCE_LOCAL=1
            echo "  policy is 'force': whatever $LOCAL_DISK carries will be destroyed"
            if [ -n "$INSTALL_FRESH" ]; then
                echo "  INSTALL: the old slab on $LOCAL_DISK is discarded - nothing of the"
                echo "  previous install is kept; a fresh slab is laid for this release"
            fi
        fi
        ;;
    *) echo "  unknown rd.stormblock.assimilate='$ASSIMILATE' (off|blank|any|force)" ;;
    esac
    # The verdict, for the engine's health (#344). A drive with slabs that
    # this boot leaves alone is said loudly: the flow-over onto the node's own
    # disk is mandatory (owner, 2026-10-08), and a node quietly running from
    # forge with its slabs on its own drive is the failure to name.
    if [ -n "$LOCAL_DISK" ]; then
        # Why this drive (#478: shown back by the app and in health).
        case "$CHOSEN_BY" in
            system_drive) _ldw="system_drive (${_sd_said:-}) in ${SD_FROM##*/}" ;;
            storage) _ldw="storage: in ${STORAGE_FROM##*/} lays $STORAGE_DRIVES, this one first" ;;
            named) _ldw="rd.stormblock.slab= names it" ;;
            node) _ldw="it carries this node" ;;
            first) _ldw="this machine's first drive (no system_drive set)" ;;
            *) _ldw="" ;;
        esac
        ld_write taken "$LOCAL_DISK" "$_ldw"
    elif [ -n "$RUNNING_FROM" ]; then
        ld_write taken "$RUNNING_FROM" "this boot runs from it"
    elif [ -n "$SV_WHY" ]; then
        ld_write ambiguous "" "$SV_WHY"
        echo "WARNING: no local drive taken: $SV_WHY (#351)"
    elif [ -n "$LD_DRIVE" ]; then
        ld_write refused "$LD_DRIVE" "$LD_WHY"
        echo "WARNING: this node runs from the appliance although $LD_DRIVE carries"
        echo "WARNING: stormblock slabs: $LD_WHY (#344)"
    elif [ -n "$LD_ODRIVE" ]; then
        ld_write refused "$LD_ODRIVE" "$LD_OWHY"
        echo "WARNING: this node runs from the appliance; $LD_ODRIVE was not taken:"
        echo "WARNING: $LD_OWHY (#344)"
    else
        ld_write none "" "no local drive carries stormblock slabs"
    fi
    # --- END assimilate survey

    # --- BEGIN hook takeable (covered by tests/initramfs-boot-hook.sh)
    # A hook may name the drive instead (#109).
    #
    # The policies above are a *fleet* statement — "local drives are ours" —
    # applied by a scan that can only ask `slab list` whether a drive is one
    # of ours. That is the right question for a policy and a weak one for a
    # drive: a foreign ext4, or the four partitions from a previous life that
    # a second-hand R230 actually carries, answers "not a slab" and is taken.
    # An operator typing `--local-disk /dev/sda` has looked at the drive,
    # which is the premise that makes the policy safe; the moment the path is
    # chosen by something other than a person, that premise is gone.
    #
    # A hook closes that: `ZB_TAKEABLE` is offered only for a drive it judged
    # blank — no table, no filesystem signature, no slab, nothing over the
    # network, nothing removable, and read back zero. That is strictly
    # stronger than "carries no data slab", so nothing offered here can trip
    # `boot-local`'s own guard, and the guard stays the last word.
    #
    # Precedence, most specific first:
    #
    #   assimilate=off      an operator saying no, and it means no
    #   a policy *named on the cmdline*, and the drive its scan chose
    #   the hook's offer    which beats the default scan, because the default
    #                       is not an instruction and the hook looked harder:
    #                       the scan can only ask `slab list` whether a drive
    #                       is ours, and the hook read the drive
    #
    # Never with `--local-disk-force`: force destroys whatever a drive
    # carries, and a drive that had to be forced is by definition not the
    # blank one a hook offered.
    if [ -n "$HOOK_TAKEABLE" ]; then
        # Offering the drive this boot is reading from would hand the node its
        # own root to reformat. zeroboot does not, and this is not the place to
        # find out that something else does. Matched the way the scan above
        # matches, so `/dev/sda` is recognised as where `/dev/sda2` came from.
        takeable_is_root=""
        case "$SLAB" in
        *"$(basename "$HOOK_TAKEABLE")"*) takeable_is_root=1 ;;
        esac
        if [ "${ASSIMILATE:-}" = off ]; then
            echo "  hook offers $HOOK_TAKEABLE, and rd.stormblock.assimilate=off says no"
        elif [ -n "$LOCAL_DISK" ] && [ -n "${ASSIMILATE:-}" ]; then
            echo "  hook offers $HOOK_TAKEABLE; keeping $LOCAL_DISK, which rd.stormblock.assimilate=$ASSIMILATE chose"
        elif [ ! -b "$HOOK_TAKEABLE" ] && [ ! -f "$HOOK_TAKEABLE" ]; then
            echo "  hook offers $HOOK_TAKEABLE, which is not on this machine - ignoring it"
        elif [ -n "$takeable_is_root" ]; then
            echo "  hook offers $HOOK_TAKEABLE, which is where this boot is coming from - ignoring it"
        else
            LOCAL_DISK="$HOOK_TAKEABLE"
            echo "  hook offers $LOCAL_DISK to assimilate onto - taking it"
        fi
    fi
    # --- END hook takeable

    # --- BEGIN system drive (covered by tests/initramfs-boot-hook.sh)
    # Which drive takes the system half of an install (#402, owner's A): a
    # drive of its own when one is named or designated, the data half staying
    # on LOCAL_DISK. In order:
    #
    #   1. rd.stormblock.system= (a fresh pair that nothing designated yet);
    #   2. the drive stormdrive designates `system`, read from the node's data
    #      half (`slab designated`): it outranks the drive the system half is
    #      on now, which is retired - the move onto the SSD;
    #   3. the drive already holding this node's system half alone (`slab
    #      partner`): an install over a node on two drives.
    #
    # None of them: one drive takes both halves, as before. A system drive
    # that carries a data half is never laid over (the engine refuses too).
    SYSTEM_DISK=""
    # A system pair (#350): named by system_drive (a list of two), or the
    # drive holding this node's other whole half - a drive that carries both
    # a system and a data slab and that this node's data slab names. Each
    # drive is a whole node disk; nothing is split.
    PAIR_DISK=""
    if [ -n "$LOCAL_DISK" ] && [ -n "${SD_PAIR:-}" ]; then
        PAIR_DISK="$SD_PAIR"
    elif [ -n "$LOCAL_DISK" ] && [ "${CHOSEN_BY:-}" != system_drive ] && [ "${CHOSEN_BY:-}" != storage ] \
       && _pd2=$(partner_of "$LOCAL_DISK") && carries_system_half "$_pd2" && has_data_slab "$_pd2"; then
        PAIR_DISK="$_pd2"
        echo "  SYSTEM PAIR: $LOCAL_DISK and $PAIR_DISK hold this node, each a whole node disk (#350)"
    fi
    if [ -n "$PAIR_DISK" ]; then
        # A pair's data halves are kept, never forced over.
        if [ -n "${FORCE_LOCAL:-}" ] && has_data_slab "$LOCAL_DISK"; then
            FORCE_LOCAL=""
        fi
    elif [ -n "$LOCAL_DISK" ] && { [ "${CHOSEN_BY:-}" = system_drive ] || [ "${CHOSEN_BY:-}" = storage ]; }; then
        # system_drive names the only drive taken (#478): both halves on it,
        # whatever stormdrive designated or a partner holds. storage: (#573)
        # the same, until its system legs and set land (increments C-H).
        :
    elif [ -n "$LOCAL_DISK" ]; then
        _sd_from=""
        if [ -n "${SYSTEM_NAMED:-}" ]; then
            SYSTEM_DISK=$(disk_of "$SYSTEM_NAMED")
            _sd_from="rd.stormblock.system="
        elif has_data_slab "$LOCAL_DISK" \
           && _sd=$("$SURVEY_SB" slab designated --slab "$LOCAL_DISK" 2>/dev/null); then
            SYSTEM_DISK=$(printf '%s\n' "$_sd" | tail -n 1)
            _sd_from="designated by stormdrive"
        elif _sd=$(partner_of "$LOCAL_DISK"); then
            SYSTEM_DISK="$_sd"
            _sd_from="it holds this node's system half"
        fi
        if [ "$SYSTEM_DISK" = "$LOCAL_DISK" ]; then
            SYSTEM_DISK=""
        elif [ -n "$SYSTEM_DISK" ] && [ ! -e "$SURVEY_DEV/${SYSTEM_DISK##*/}" ]; then
            echo "  the system drive $SYSTEM_DISK ($_sd_from) is not on this machine - $LOCAL_DISK takes both halves"
            SYSTEM_DISK=""
        elif [ -n "$SYSTEM_DISK" ] && has_data_slab "$SYSTEM_DISK"; then
            echo "  the system drive $SYSTEM_DISK ($_sd_from) carries a data half - not laying over it;"
            echo "  $LOCAL_DISK takes both halves (#402)"
            SYSTEM_DISK=""
        fi
        if [ -n "$SYSTEM_DISK" ]; then
            echo "  SYSTEM DRIVE: $SYSTEM_DISK ($_sd_from) takes the system half, sized to it with"
            echo "  room for an update; $LOCAL_DISK keeps (or is laid with) the data half (#402)"
            # A data half on the data drive is kept, never forced over.
            if [ -n "${FORCE_LOCAL:-}" ] && has_data_slab "$LOCAL_DISK"; then
                FORCE_LOCAL=""
            fi
        fi
    fi
    # Who the chosen drives are (#351, rule 5): boot-local proves the device
    # it is about to write is the drive chosen here, by WWN, else model and
    # serial, and size, and writes nothing to one that is not.
    LOCAL_DISK_ID=""
    SYSTEM_DISK_ID=""
    if [ -n "$LOCAL_DISK" ] && [ -e "$SURVEY_SYS/${LOCAL_DISK##*/}" ]; then
        LOCAL_DISK_ID=$(drive_ident "$SURVEY_SYS/${LOCAL_DISK##*/}")
        echo "  $LOCAL_DISK is $(drive_desc "$SURVEY_SYS/${LOCAL_DISK##*/}" "$LOCAL_DISK" | cut -d: -f2-)"
    fi
    if [ -n "$SYSTEM_DISK" ] && [ -e "$SURVEY_SYS/${SYSTEM_DISK##*/}" ]; then
        SYSTEM_DISK_ID=$(drive_ident "$SURVEY_SYS/${SYSTEM_DISK##*/}")
        echo "  $SYSTEM_DISK is $(drive_desc "$SURVEY_SYS/${SYSTEM_DISK##*/}" "$SYSTEM_DISK" | cut -d: -f2-)"
    fi
    PAIR_DISK_ID=""
    if [ -n "$PAIR_DISK" ] && [ -e "$SURVEY_SYS/${PAIR_DISK##*/}" ]; then
        PAIR_DISK_ID=$(drive_ident "$SURVEY_SYS/${PAIR_DISK##*/}")
        echo "  $PAIR_DISK is $(drive_desc "$SURVEY_SYS/${PAIR_DISK##*/}" "$PAIR_DISK" | cut -d: -f2-)"
    fi
    # --- END system drive

    # --- BEGIN drives not taken (covered by tests/initramfs-drives-not-taken.sh)
    # Every whole drive this boot's layout does not take is said, with what
    # it is and why (#672; the no-empty-states rule): server8's 2 TB SATA
    # HDD sat `out` with no word. The install lays the node on the drives
    # above (its local disk, a system drive, a pair, storage:'s); a data
    # drive beyond them is stormdrive's to enroll after the boot, by its
    # DrivePolicy, and its Drive object says what it decided. A solid-state
    # drive beside a rotating system drive (server8's SSD, the owner's shape
    # on #672) is for the `fast` tier: a data slab only a volume or claim
    # that asks for `fast` uses.
    if [ -n "${LOCAL_DISK:-}" ]; then
        _nt_taken=" $(disk_of "$LOCAL_DISK") ${SYSTEM_DISK:-} ${PAIR_DISK:-} ${STORAGE_DRIVES:-} "
        for _nt in "$SURVEY_SYS"/sd* "$SURVEY_SYS"/nvme*n* "$SURVEY_SYS"/vd*; do
            [ -e "$_nt" ] || continue
            _ntn=${_nt##*/}
            case "$_nt_taken" in *" /dev/$_ntn "*) continue ;; esac
            _ntm=$(sed 's/  */ /g; s/ *$//' "$_nt/device/model" 2>/dev/null)
            _ntb=$(( $(cat "$_nt/size" 2>/dev/null || echo 0) * 512 ))
            _ntk=SSD
            [ "$(cat "$_nt/queue/rotational" 2>/dev/null)" = 1 ] && _ntk=HDD
            _ntz=$(cat "$_nt/queue/zoned" 2>/dev/null)
            [ -n "$_ntz" ] && [ "$_ntz" != none ] && _ntk="$_ntk, zoned $_ntz"
            _ntl=$(cat "$_nt/queue/logical_block_size" 2>/dev/null)
            _ntp=$(cat "$_nt/queue/physical_block_size" 2>/dev/null)
            if [ "$_ntl" = 512 ] && [ "$_ntp" = 4096 ]; then _ntk="$_ntk, 512e"
            elif [ "$_ntl" = 4096 ]; then _ntk="$_ntk, 4Kn"
            elif [ -n "$_ntl" ]; then _ntk="$_ntk, $_ntl-byte sectors"; fi
            case "$(readlink -f "$_nt")" in
            *"/usb"*) _ntk="USB"; _ntw="a USB drive: an install never takes one" ;;
            *)
                case "$(readlink -f "$_nt")" in *"/ata"*) _ntk="SATA $_ntk" ;; esac
                if [ "$(cat "$_nt/removable" 2>/dev/null)" = 1 ]; then
                    _ntw="removable: an install never takes one"
                elif [ "$_ntb" = 0 ]; then
                    _ntw="no media (0 bytes)"
                else
                    _ntw="the install lays the node on $(printf '%s' "$_nt_taken" | tr -s ' ' | sed 's/^ //; s/ $//'); a data drive beyond them is enrolled by stormdrive's DrivePolicy after the boot, and its Drive object says what it decided"
                    _nt_sys=$(disk_of "$LOCAL_DISK"); _nt_sys=${_nt_sys##*/}
                    if [ "$(cat "$_nt/queue/rotational" 2>/dev/null)" != 1 ] \
                       && [ "$(cat "$SURVEY_SYS/$_nt_sys/queue/rotational" 2>/dev/null)" = 1 ]; then
                        _ntw="left for the fast tier: the node is on the rotating /dev/$_nt_sys; stormdrive's DrivePolicy enrolls this drive as a \`fast\` data slab, which only a volume or claim that asks for \`fast\` uses, and its Drive object says what it decided"
                    fi
                fi
                ;;
            esac
            echo "  not taken: $_ntn (${_ntm:-?}, $((_ntb / 1000000000)) GB, $_ntk): $_ntw (#672)"
        done
    fi
    # --- END drives not taken

    # --- BEGIN storage format (covered by tests/initramfs-storage.sh)
    # Every drive storage: takes, formatted to its block size and protection
    # at once (#573; owner: "why not get them done in parallel" - a full
    # FORMAT UNIT on a 10 TB drive is hours, four in a row a day). A drive
    # already at the format is formatted all the same (#595), with the tools
    # above: 4096 + the PI asked, or the install fails. A format is destructive: it runs on a
    # fresh install, or with the wipe word over a node's data - never on a
    # keep-data reinstall, which stops here naming the drives and writes
    # nothing (STORAGE-LAYOUT.md: a layout change is never automatic).
    # A keep-data reinstall over the layout storage: asks keeps it (#573,
    # STORAGE-LAYOUT.md: "a keep-data reinstall never relays a drive"): the
    # drives taken are the node-data set's members this boot serves, each at
    # the block size asked. Then nothing is formatted or laid; the set stays
    # served and the node's halves on it are kept. Anything else is a layout
    # change, stopped below unless the wipe word is given.
    STORAGE_KEPT=""
    if [ -n "$STORAGE_DRIVES" ] && [ -n "$LOCAL_DISK" ] && [ -z "$STORAGE_FORCE" ] \
       && [ -n "${STORAGE_SERVED:-}" ] && { [ -z "${INSTALL_FRESH:-}" ] || [ -n "$INSTALL_KEEP" ]; }; then
        _sk_off=""
        for _dev in $STORAGE_DRIVES; do
            case " $STORAGE_MEMBER_DISKS " in
            *" $_dev "*) ;;
            *) _sk_off="$_sk_off $_dev(not in the node's set)"; continue ;;
            esac
            _lb=$(cat "$SURVEY_SYS/${_dev##*/}/queue/logical_block_size" 2>/dev/null)
            [ "$_lb" = "$STORAGE_BLOCK_SIZE" ] || _sk_off="$_sk_off $_dev(${_lb:-unknown}-byte blocks)"
        done
        for _dev in $STORAGE_MEMBER_DISKS; do
            case " $STORAGE_DRIVES " in *" $_dev "*) ;; *) _sk_off="$_sk_off $_dev(in the set, not taken)" ;; esac
        done
        if [ -z "$_sk_off" ]; then
            STORAGE_KEPT=1
            echo "  KEEP: $STORAGE_DRIVES carry this node's layout ($STORAGE_BLOCK_SIZE-byte blocks, the set at $STORAGE_SERVED): nothing is formatted or laid"
            # What a lay would have handed boot-local (#689): the data half
            # on the set, kept; the system half on the first leg, laid again;
            # the other legs found by system_legs. Never forced.
            LOCAL_DISK="$STORAGE_SERVED"; LOCAL_DISK_ID=""
            SYSTEM_DISK=${STORAGE_SYSTEM%% *}; SYSTEM_DISK_ID=""
            [ -n "$SYSTEM_DISK" ] && [ -e "$SURVEY_SYS/${SYSTEM_DISK##*/}" ] && command -v drive_ident >/dev/null 2>&1 \
                && SYSTEM_DISK_ID=$(drive_ident "$SURVEY_SYS/${SYSTEM_DISK##*/}")
            PAIR_DISK=""; PAIR_DISK_ID=""
            FORCE_LOCAL=""
            echo "  the data half kept on $LOCAL_DISK; the system half laid again on ${SYSTEM_DISK:-the set} (#689)"
        else
            echo "  storage: in ${STORAGE_FROM##*/} differs from what the drives carry:$_sk_off"
        fi
    fi
    # This node's data half, served on the drives storage: takes (#689):
    # kept, or the wipe word, whatever the install's intent. Known before the
    # set is let go, which forgets it.
    STORAGE_NODE_DATA="${STORAGE_SERVED:-}${STORAGE_PLAIN:+ $STORAGE_PLAIN}"
    STORAGE_NODE_DATA="${STORAGE_NODE_DATA# }"
    # The install done by the running node (#623; owner, 2026-11-16: "That
    # the way it should be"): `storage.runtime: true` on a fresh install over
    # drives that hold nothing, from an image the appliance or the media gave
    # this boot. Nothing is formatted or laid here: the claimed image boots
    # with every local drive left alone, and its engine formats, lays, makes
    # the set and flows over, with the console, the screen and the page up
    # (mgmt::node_install). A keep-data reinstall, the node's own data half,
    # and the wipe word stay with /init (option 1 on #623), as below.
    RUNTIME_INSTALL=""
    if [ -n "${STORAGE_RUNTIME:-}" ] && [ -n "$STORAGE_DRIVES" ] && [ -n "$LOCAL_DISK" ] && [ -z "$STORAGE_KEPT" ]; then
        _rt_no=""
        case "${SLAB:-}" in *://*) ;; *) _rt_no="this boot has no image from an appliance or the media to run from" ;; esac
        [ -n "$STORAGE_NODE_DATA" ] && _rt_no="this node's data half is served from them ($STORAGE_NODE_DATA)"
        { [ -n "$STORAGE_FORCE" ] || [ -n "${STORAGE_WIPE:-}" ]; } && _rt_no="the wipe word is given: what the drives hold is laid over here"
        if [ -z "$_rt_no" ]; then
            for _dev in $STORAGE_DRIVES; do
                case " ${STORAGE_EARLY:-} " in *" $_dev "*) continue ;; esac
                if "$SURVEY_SB" slab list "$_dev" 2>/dev/null | grep -q ': slab \|data slab'; then
                    _rt_no="$_rt_no $_dev(stormblock slabs)"
                else
                    _st_sig=$(drive_signature "$_dev" "$SURVEY_SYS/${_dev##*/}")
                    [ -n "$_st_sig" ] && _rt_no="$_rt_no $_dev($_st_sig)"
                fi
            done
            [ -n "$_rt_no" ] && _rt_no="the drives hold something:$_rt_no"
        fi
        if [ -n "$_rt_no" ]; then
            echo "  storage.runtime: not this boot, $_rt_no: /init goes on as without it (#623)"
        else
            RUNTIME_INSTALL=1
            echo "  RUNTIME INSTALL: storage.runtime in ${STORAGE_FROM##*/}: the running node formats and lays"
            echo "  $STORAGE_DRIVES, makes the set and flows over (#623); this boot runs from $SLAB"
            echo "  and every local drive is left alone here"
            command -v storage_unserve >/dev/null 2>&1 && storage_unserve "now: the running node lays the drives (#623)"
            mkdir -p "${STORM_RUN:-/run/stormblock}"
            printf '%s\n' "$STORAGE_DRIVES" > "${STORM_RUN:-/run/stormblock}/runtime-install"
            progress stage install running "from the running node: $STORAGE_DRIVES (#623)" 2>/dev/null
            STORAGE_DRIVES=""; STORAGE_SYSTEM=""; STORAGE_LAID_LEGS=""
            LOCAL_DISK=""; LOCAL_DISK_ID=""; SYSTEM_DISK=""; SYSTEM_DISK_ID=""
            PAIR_DISK=""; PAIR_DISK_ID=""; FORCE_LOCAL=""
            ASSIMILATE=off; OFF_WHY="storage.runtime (the running node installs, #623)"
        fi
    fi
    if [ -n "$STORAGE_DRIVES" ] && [ -n "$LOCAL_DISK" ] && [ -z "$STORAGE_KEPT" ]; then
        # Every drive taken, whatever it is at (owner, #595: "It need to
        # format all the drives"), but those the layout formatted this boot.
        _st_todo=""
        for _dev in $STORAGE_DRIVES; do
            case " $STORAGE_EARLY " in
            *" $_dev "*) echo "  $_dev was formatted this boot (it had no readable format) - not again" ;;
            *) _st_todo="$_st_todo $_dev" ;;
            esac
        done
        _st_todo="${_st_todo# }"
        # The go-ahead: the wipe word, or a fresh install that keeps nothing.
        # Any other boot formats only drives that carry nothing at all. The
        # install-config's wipe word (#614) names what it loses.
        _st_full=""
        # A fresh install over this node's served data half is no fresh
        # install (#689): what the drives hold is looked at as on any other.
        if [ -n "$_st_todo" ] && { [ -n "${STORAGE_WIPE:-}" ] || { [ -z "$STORAGE_FORCE" ] && { [ -z "${INSTALL_FRESH:-}" ] || [ -n "$INSTALL_KEEP" ] || [ -n "$STORAGE_NODE_DATA" ]; }; }; }; then
            for _dev in $_st_todo; do
                if "$SURVEY_SB" slab list "$_dev" 2>/dev/null | grep -q ': slab \|data slab'; then
                    _st_full="$_st_full $_dev(stormblock slabs)"
                else
                    _st_sig=$(drive_signature "$_dev" "$SURVEY_SYS/${_dev##*/}")
                    [ -n "$_st_sig" ] && _st_full="$_st_full $_dev($_st_sig)"
                fi
            done
            if [ -n "$_st_full" ] && [ -n "${STORAGE_WIPE:-}" ] && [ -n "$STORAGE_FORCE" ]; then
                echo "  storage: wipe asked by $STORAGE_WIPE:$_st_full laid afresh at $STORAGE_BLOCK_SIZE + PI $STORAGE_PROTECTION, what it holds is lost (#614)"
            elif [ -n "$_st_full" ] && [ -z "$STORAGE_FORCE" ]; then
                echo "  STOP: storage: in ${STORAGE_FROM##*/} formats $_st_todo to $STORAGE_BLOCK_SIZE + PI $STORAGE_PROTECTION,"
                echo "  and what they hold is not to be lost:$_st_full. A layout change is never made on"
                echo "  a keep-data reinstall or an ordinary boot. Nothing was written. Install with"
                echo "  storage.wipe: all in this install's install-config, or rd.stormblock.assimilate=force"
                echo "  (what they hold is lost), or leave storage: out."
                storage_fail "a layout change over what the drives hold, without the wipe word:$_st_full"
            fi
        fi
        # Let go of the set only now: a STOP above leaves it served (#689).
        command -v storage_unserve >/dev/null 2>&1 && storage_unserve
        if [ -n "$_st_todo" ]; then
            storage_format_run "$_st_todo"
            if [ -n "$STORAGE_RENAMED" ]; then
                STORAGE_DRIVES=$(storage_subst "$STORAGE_DRIVES")
                STORAGE_SYSTEM=$(storage_subst "$STORAGE_SYSTEM")
            fi
        fi
        STORAGE_FORMATTED="${STORAGE_FORMATTED# }"
        if [ -n "$STORAGE_FORMATTED" ]; then
            # The drives are blank now: what the survey saw on them is gone.
            INSTALL_KEEP=""
            FORCE_LOCAL=1
        fi
    fi
    # --- END storage format

    # --- BEGIN storage arrivals (covered by tests/initramfs-storage-hotplug.sh)
    # A drive that arrived after the inventory and before the layout is
    # written is in it (#593): the plan above was made from the drives seen
    # then. Here, just before the tables are written, every drive the watch
    # saw arrive since makes the engine plan again over all of them; a drive
    # the new plan takes is formatted like the rest, and the check is made
    # again (STORAGE_ARRIVAL_ROUNDS, 3: a shelf still filling up is left to
    # the running node after that). A new plan that stops, or that takes a
    # drive that holds something without the wipe word, is not used: the
    # layout goes on with the drives it had, and the arrival is said with
    # why. A drive that arrives after this is said after the lay, left to the
    # running node.
    STORAGE_HOTPLUG_SEEN=${STORAGE_HOTPLUG_SEEN:-0}
    storage_arrivals() { # -> each device the watch saw added since the last call
        [ -f "${HOTPLUG_LOG:-}" ] || return 0
        _sa_n=$(wc -l < "$HOTPLUG_LOG" | tr -d ' ')
        [ "$_sa_n" -gt "$STORAGE_HOTPLUG_SEEN" ] || return 0
        sed -n "$((STORAGE_HOTPLUG_SEEN + 1)),${_sa_n}p" "$HOTPLUG_LOG" | awk '$1 == "add" {print $2}'
        STORAGE_HOTPLUG_SEEN=$_sa_n
    }
    storage_plan_keep() { # save | back: the plan's variables
        if [ "$1" = save ]; then
            _sk_v="$STORAGE_DRIVES|$STORAGE_SYSTEM|$STORAGE_SAID|${STORAGE_SYSTEM_BYTES:-}|${STORAGE_RAID:-}|${STORAGE_PARITY:-}|${STORAGE_SPARES:-}|${STORAGE_SMALLEST:-}"
        else
            _sk_r="$_sk_v"
            STORAGE_DRIVES=${_sk_r%%|*}; _sk_r=${_sk_r#*|}
            STORAGE_SYSTEM=${_sk_r%%|*}; _sk_r=${_sk_r#*|}
            STORAGE_SAID=${_sk_r%%|*}; _sk_r=${_sk_r#*|}
            STORAGE_SYSTEM_BYTES=${_sk_r%%|*}; _sk_r=${_sk_r#*|}
            STORAGE_RAID=${_sk_r%%|*}; _sk_r=${_sk_r#*|}
            STORAGE_PARITY=${_sk_r%%|*}; _sk_r=${_sk_r#*|}
            STORAGE_SPARES=${_sk_r%%|*}; _sk_r=${_sk_r#*|}
            STORAGE_SMALLEST=$_sk_r
        fi
    }
    STORAGE_ARRIVED=""; STORAGE_LEFT=""
    if [ -n "$STORAGE_DRIVES" ] && [ -n "$LOCAL_DISK" ] && [ -z "${STORAGE_KEPT:-}" ]; then
        _sa_dir="${_st_dir:-${STORM_RUN:-/run/stormblock}/storage-format}"
        mkdir -p "$_sa_dir"
        _sa_round=0; _sa_again=""
        while [ "$_sa_round" -lt "${STORAGE_ARRIVAL_ROUNDS:-3}" ]; do
            storage_arrivals > "$_sa_dir/arrivals"
            _sa_new=$(tr '\n' ' ' < "$_sa_dir/arrivals"); _sa_new="${_sa_new% }"
            [ -n "$_sa_new" ] || [ -n "$_sa_again" ] || break
            _sa_again=""
            _sa_round=$((_sa_round + 1))
            [ -n "$_sa_new" ] && echo "  storage: $_sa_new arrived after the inventory - planned again before anything is laid (#593)"
            storage_plan_keep save
            _sa_was="$STORAGE_DRIVES"
            STORAGE_STOP=""; STORAGE_UNREADY=""
            # Only stdout is shell (#597): the engine's log lines are not eval'd.
            if _st_out=$(storage_plan 2>"$_sa_dir/plan.err"); then
                eval "$_st_out"
            else
                STORAGE_STOP="the engine could not plan storage: ($( { printf '%s\n' "$_st_out"; cat "$_sa_dir/plan.err"; } | grep . | tail -n 1))"
            fi
            if [ -n "$STORAGE_STOP" ]; then
                echo "  storage: the plan with ${_sa_new:-them} stops ($STORAGE_STOP): laid as planned before, without ${_sa_new:-them} (#593)"
                STORAGE_LEFT="$STORAGE_LEFT $_sa_new"
                storage_plan_keep back
                continue
            fi
            if [ -n "$STORAGE_UNREADY" ]; then
                if [ -n "${STORAGE_EARLY_OK:-}" ]; then
                    echo "  storage: $STORAGE_UNREADY not ready (no readable format) - formatted first, then planned again (#595, #593)"
                    storage_format_run "$STORAGE_UNREADY"
                    STORAGE_EARLY="${STORAGE_EARLY:-} $STORAGE_FORMATTED"
                    storage_plan_keep back
                    _sa_again=1
                else
                    echo "  storage: $STORAGE_UNREADY not ready (no readable format), and this node's set is served: not taken (#593)"
                    STORAGE_LEFT="$STORAGE_LEFT $STORAGE_UNREADY"
                    storage_plan_keep back
                fi
                continue
            fi
            # The drives the new plan takes that the old did not.
            _sa_add=""
            for _dev in $STORAGE_DRIVES; do
                case " $_sa_was " in *" $_dev "*) ;; *) _sa_add="$_sa_add $_dev" ;; esac
            done
            _sa_add="${_sa_add# }"
            if [ -z "$_sa_add" ]; then
                [ -n "$_sa_new" ] && echo "  storage: the plan does not take $_sa_new: laid as planned (#593)"
                STORAGE_LEFT="$STORAGE_LEFT $_sa_new"
                continue
            fi
            # The format's go-ahead, as for the others: the wipe word, a
            # fresh install that keeps nothing, or a drive that carries nothing.
            _sa_full=""
            if [ -z "${STORAGE_FORCE:-}" ] && { [ -z "${INSTALL_FRESH:-}" ] || [ -n "${INSTALL_KEEP:-}" ]; }; then
                for _dev in $_sa_add; do
                    case " ${STORAGE_EARLY:-} " in *" $_dev "*) continue ;; esac
                    if "$SURVEY_SB" slab list "$_dev" 2>/dev/null | grep -q ': slab \|data slab'; then
                        _sa_full="$_sa_full $_dev(stormblock slabs)"
                    else
                        _st_sig=$(drive_signature "$_dev" "$SURVEY_SYS/${_dev##*/}")
                        [ -n "$_st_sig" ] && _sa_full="$_sa_full $_dev($_st_sig)"
                    fi
                done
            fi
            if [ -n "$_sa_full" ]; then
                echo "  storage: the new plan takes$_sa_full, which hold what is not to be lost: laid as planned before, without them (#593)"
                STORAGE_LEFT="$STORAGE_LEFT $_sa_add"
                storage_plan_keep back
                continue
            fi
            printf '%s\n' "$STORAGE_SAID" | sed 's/^/  /'
            _sa_fmt=""
            for _dev in $_sa_add; do
                case " ${STORAGE_EARLY:-} " in *" $_dev "*) ;; *) _sa_fmt="$_sa_fmt $_dev" ;; esac
            done
            _sa_fmt="${_sa_fmt# }"
            if [ -n "$_sa_fmt" ]; then
                storage_format_run "$_sa_fmt"
                if [ -n "$STORAGE_RENAMED" ]; then
                    STORAGE_DRIVES=$(storage_subst "$STORAGE_DRIVES")
                    STORAGE_SYSTEM=$(storage_subst "$STORAGE_SYSTEM")
                    _sa_add=$(storage_subst "$_sa_add")
                fi
            fi
            STORAGE_ARRIVED="${STORAGE_ARRIVED:+$STORAGE_ARRIVED }$_sa_add"
            echo "  storage: $_sa_add taken into the layout: $STORAGE_DRIVES - legs: ${STORAGE_SYSTEM:-none} (#593)"
        done
        # Rounds used up with drives still coming: those are the running node's.
        storage_arrivals > "$_sa_dir/arrivals"
        _sa_late=$(tr '\n' ' ' < "$_sa_dir/arrivals")
        if [ -n "$_sa_late" ]; then
            STORAGE_LEFT="$STORAGE_LEFT $_sa_late"
            echo "  storage: ${_sa_late% } still arriving after ${STORAGE_ARRIVAL_ROUNDS:-3} plans: left to the running node (#593)"
        fi
        STORAGE_LEFT=$(echo $STORAGE_LEFT)
        STORAGE_EARLY=$(echo ${STORAGE_EARLY:-})
    fi
    # --- END storage arrivals

    # --- BEGIN storage lay (covered by tests/initramfs-storage.sh)
    # Every drive laid alike (#573): the same regions at the same offsets,
    # the smallest drive's size; the system region a leg on the first
    # system_mirror drives; the data regions one stormraid set (parity 1 by
    # default: four drives are three data and one parity). The set is served
    # at /dev/ublkb$STORAGE_UBLK_ID, clear of the engine's own devices, and
    # boot-local lays the node's data half on it and its system half on the
    # first leg. The engine numbers its devices 0, 1, 2, ... one a volume of
    # the release, in the order /init mounts them (MOUNT_MAP), so it cannot
    # skip one: 64 was reached by 12.84's 81 volumes and stormcluster got the
    # set's device (#605). 65535 is far above any release (the kernel takes
    # ids below 1<<20), and boot-local refuses an id already live.
    # Destructive: only over drives this boot formatted, with the wipe word,
    # on a fresh install, or over drives that carry nothing.
    STORAGE_UBLK_ID=${STORAGE_UBLK_ID:-65535}
    STORAGE_DEV=${STORAGE_DEV:-/dev}
    STORAGE_MEMBERS=""; STORAGE_SET=""
    if [ -n "$STORAGE_DRIVES" ] && [ -n "$LOCAL_DISK" ] && [ -z "${STORAGE_KEPT:-}" ]; then
        _sl_full=""
        if [ -z "$STORAGE_FORCE" ] && { [ -z "${INSTALL_FRESH:-}" ] || [ -n "$INSTALL_KEEP" ] || [ -n "${STORAGE_NODE_DATA:-}" ]; }; then
            for _dev in $STORAGE_DRIVES; do
                case " $STORAGE_FORMATTED " in *" $_dev "*) continue ;; esac
                if "$SURVEY_SB" slab list "$_dev" 2>/dev/null | grep -q ': slab \|data slab'; then
                    _sl_full="$_sl_full $_dev(stormblock slabs)"
                else
                    _st_sig=$(drive_signature "$_dev" "$SURVEY_SYS/${_dev##*/}")
                    [ -n "$_st_sig" ] && _sl_full="$_sl_full $_dev($_st_sig)"
                fi
            done
        fi
        if [ -n "$_sl_full" ]; then
            echo "  STOP: storage: in ${STORAGE_FROM##*/} lays $STORAGE_DRIVES afresh, and what they hold is"
            echo "  not to be lost:$_sl_full. Nothing was written. Install with storage.wipe: all in"
            echo "  this install's install-config or rd.stormblock.assimilate=force (what they hold is"
            echo "  lost), or leave storage: out."
            storage_fail "laying storage: over what the drives hold, without the wipe word:$_sl_full"
        fi
        # The write cliff (#661): every solid-state drive about to be laid is
        # written for a sustained range (4 GiB by default, from half-way in)
        # in synced steps, so a DRAM-less SSD's cliff (its SLC cache full) is
        # measured on the install that is about to lay over it anyway, never
        # on a drive in use. Only here: past the go-ahead above (the wipe
        # word, a fresh install that keeps nothing, or drives this boot
        # formatted or found blank), and before anything is laid. A rotating
        # drive is left out. `rd.stormblock.writecliff=off` skips it,
        # `=<GiB>` writes that much (1-64). A failure is said, never fatal.
        case "${WRITECLIFF:-on}" in
            off|0|no) ;;
            *)
                _wc_gib=4
                case "${WRITECLIFF:-}" in ''|on|yes) ;; *[!0-9]*) echo "  WARNING: rd.stormblock.writecliff=$WRITECLIFF is neither off nor a GiB count: 4 GiB" ;; *) _wc_gib=$WRITECLIFF ;; esac
                for _dev in $STORAGE_DRIVES; do
                    case "$_dev" in /dev/sd*|/dev/nvme*) ;; *) continue ;; esac
                    [ "$(cat "$SURVEY_SYS/${_dev##*/}/queue/rotational" 2>/dev/null || echo 1)" = 0 ] || continue
                    if _wco=$(inv_card_writecliff --dev "$_dev" --confirm "$_dev" --gib "$_wc_gib" 2>&1); then
                        printf '%s\n' "$_wco" | sed 's/^/  storage: /'
                    else
                        printf '%s\n' "${_wco:-the write cliff did not run}" | sed "s|^|  WARNING: storage: $_dev: write cliff (#661): |"
                    fi
                done
                ;;
        esac
        # Device paths carry no spaces: the words below are split on purpose
        # (positional parameters are /init's own, never reset here).
        _sl_legs=""
        for _dev in $STORAGE_SYSTEM; do _sl_legs="$_sl_legs --leg $_dev"; done
        _st_dir="${_st_dir:-${STORM_RUN:-/run/stormblock}/storage-format}"
        mkdir -p "$_st_dir"
        echo "  LAY: $STORAGE_DRIVES, all at once - legs: ${STORAGE_SYSTEM:-none}"
        progress step lay running "$STORAGE_DRIVES" 2>/dev/null
        progress stage laying running "$STORAGE_DRIVES" 2>/dev/null
        # shellcheck disable=SC2086
        if ! _sl_out=$("$SURVEY_SB" image storage-lay --system-bytes "${STORAGE_SYSTEM_BYTES:-0}" $_sl_legs $STORAGE_DRIVES 2>"$_st_dir/lay.log"); then
            sed 's/^/  /' "$_st_dir/lay.log"
            storage_fail "laying the drives failed: $(tail -n 1 "$_st_dir/lay.log")"
        fi
        sed 's/^/  /' "$_st_dir/lay.log"
        STORAGE_LAID=""; STORAGE_LAY_FAILED=""; STORAGE_LAY_WHY=""
        eval "$_sl_out"
        # A drive that could not be laid (#625: forge1 sdb, EIO at LBA 0):
        # the engine laid the others, explained it above (its sense, PI, a
        # write without PI, the kernel's lines) and named it. The install
        # stops on it unless storage.on_drive_failure is continue, and goes
        # on without it only while the plan still holds: a system leg left,
        # a spare taking its place, the set at its parity.
        if [ -n "$STORAGE_LAY_FAILED" ]; then
            for _dev in $STORAGE_LAY_FAILED; do
                progress drive "$_dev" failed "not laid: $STORAGE_LAY_WHY" 2>/dev/null
            done
            if [ "${STORAGE_ON_DRIVE_FAILURE:-stop}" != continue ]; then
                echo "  STOP: $STORAGE_LAY_FAILED could not be laid (its answers are above); $STORAGE_LAID laid."
                echo "  storage.on_drive_failure: continue in this install's install-config lays the install"
                echo "  without it while the plan still holds; or replace the drive, or leave it out of storage.drives."
                storage_fail "laying $STORAGE_LAY_FAILED failed: $STORAGE_LAY_WHY"
            fi
            _sl_lost=0; _sl_legs=""
            for _dev in $STORAGE_LAY_FAILED; do _sl_lost=$((_sl_lost + 1)); done
            for _dev in $STORAGE_SYSTEM; do
                case " $STORAGE_LAY_FAILED " in *" $_dev "*) ;; *) _sl_legs="$_sl_legs $_dev" ;; esac
            done
            _sl_legs=${_sl_legs# }
            [ -n "$_sl_legs" ] || storage_fail "every system leg ($STORAGE_SYSTEM) failed to lay: $STORAGE_LAY_WHY"
            _sl_left=0
            for _dev in $STORAGE_LAID; do _sl_left=$((_sl_left + 1)); done
            if [ "$STORAGE_RAID" = yes ] && [ "$_sl_left" -gt 1 ]; then
                # A spare takes the lost drive's place: the set keeps its width.
                _sl_sp=$(( ${STORAGE_SPARES:-0} - _sl_lost ))
                [ "$_sl_sp" -ge 0 ] || _sl_sp=0
                _sl_data=$((_sl_left - _sl_sp))
                if [ "$_sl_data" -lt $(( ${STORAGE_PARITY:-1} + 1 )) ] || { [ "${STORAGE_PARITY:-1}" = 0 ] && [ "$_sl_data" -lt 2 ]; }; then
                    storage_fail "without $STORAGE_LAY_FAILED, $_sl_left drive(s) cannot hold a parity ${STORAGE_PARITY:-1} set: $STORAGE_LAY_WHY"
                fi
                STORAGE_SPARES=$_sl_sp
            fi
            echo "  WARNING: storage: $STORAGE_LAY_FAILED left out (storage.on_drive_failure: continue): the install goes on"
            echo "  with $STORAGE_LAID - legs: $_sl_legs$([ "$STORAGE_RAID" = yes ] && [ "$_sl_left" -gt 1 ] && echo ", the set $((_sl_left - STORAGE_SPARES - STORAGE_PARITY)) data + $STORAGE_PARITY parity$([ "$STORAGE_SPARES" -gt 0 ] && echo " + $STORAGE_SPARES spare")") (#625)"
            [ "$_sl_left" = 1 ] && [ "$STORAGE_RAID" = yes ] && echo "  WARNING: one drive left: no set, the data half on its region alone"
            STORAGE_DRIVES="$STORAGE_LAID"
            STORAGE_SYSTEM="$_sl_legs"
        fi
        echo "  every drive: a ${STORAGE_BOOT_AREA}-byte boot area, a ${STORAGE_SYSTEM_REGION}-byte system region, a ${STORAGE_REGION}-byte data region"
        # The partitions' nodes, from the tables just re-read.
        for _m in $STORAGE_MEMBERS; do
            _w=0
            while [ ! -b "$_m" ] && [ "$_w" -lt 10 ]; do sleep 1; _w=$((_w + 1)); done
            [ -b "$_m" ] || storage_fail "$_m did not appear after its drive was laid"
        done
        progress step lay done "ESP, system region and data region on $STORAGE_DRIVES" 2>/dev/null
        _sl_first=${STORAGE_MEMBERS%% *}
        _sl_n=$(printf '%s\n' $STORAGE_MEMBERS | grep -c .)
        if [ "$STORAGE_RAID" = yes ] && [ "$_sl_n" -gt 1 ]; then
            _sr="${STORM_STORMRAID:-/usr/sbin/stormraid}"
            [ -x "$_sr" ] || storage_fail "storage: in ${STORAGE_FROM##*/} makes a raid set, and this initramfs has no stormraid ($_sr): it is built with it (stormcentral#1335)"
            # The last STORAGE_SPARES members are hot spares.
            _sl_i=0; _sl_keep=$((_sl_n - ${STORAGE_SPARES:-0})); _sl_args=""
            for _m in $STORAGE_MEMBERS; do
                _sl_i=$((_sl_i + 1))
                if [ "$_sl_i" -gt "$_sl_keep" ]; then _sl_args="--spare $_m $_sl_args"; else _sl_args="$_sl_args $_m"; fi
            done
            echo "  RAID: node-data over $STORAGE_MEMBERS, parity $STORAGE_PARITY$([ "${STORAGE_SPARES:-0}" -gt 0 ] && echo ", $STORAGE_SPARES spare(s)")"
            # shellcheck disable=SC2086
            if ! "$_sr" create --role node-data --name node-data --parity "$STORAGE_PARITY" --pi auto --force $_sl_args \
                    > "$_st_dir/raid-create.log" 2>&1; then
                sed 's/^/  /' "$_st_dir/raid-create.log"
                storage_fail "stormraid create failed: $(tail -n 1 "$_st_dir/raid-create.log")"
            fi
            sed 's/^/  /' "$_st_dir/raid-create.log"
            # shellcheck disable=SC2086
            echo "  storage: node-data $(storage_pi_said "$(grep -o 'PI [a-z0-9]*' "$_st_dir/raid-create.log" | head -n 1)" $STORAGE_MEMBERS) (#647)"
            # The set's shape for the layout report (#573 step 8).
            # shellcheck disable=SC2086
            "$_sr" status $STORAGE_MEMBERS > "${STORM_RUN:-/run/stormblock}/stormraid-status.txt" 2>&1 || true
            # Served at a fixed id (stormraid assemble picks the first free
            # one, the engine's /dev/ublkb0: stormraid#76). This process
            # serves it until the node's stormraid daemon takes it over.
            STORAGE_SET="$STORAGE_DEV/ublkb$STORAGE_UBLK_ID"
            # shellcheck disable=SC2086
            "$_sr" serve --id "$STORAGE_UBLK_ID" $STORAGE_MEMBERS > "${STORM_RUN:-/run/stormblock}/stormraid.log" 2>&1 &
            _w=0
            while [ ! -b "$STORAGE_SET" ] && [ "$_w" -lt 30 ]; do sleep 1; _w=$((_w + 1)); done
            if [ ! -b "$STORAGE_SET" ]; then
                sed 's/^/  /' "${STORM_RUN:-/run/stormblock}/stormraid.log"
                storage_fail "the node-data set did not come up as $STORAGE_SET"
            fi
            echo "  the node-data set is $STORAGE_SET: the node's data half goes on it"
            progress step set done "node-data $STORAGE_SET, parity $STORAGE_PARITY over $_sl_n" 2>/dev/null
            LOCAL_DISK="$STORAGE_SET"
        else
            [ "$_sl_n" -gt 1 ] && echo "  data_raid: none - the data half on $_sl_first; the other drives' data regions are left laid and empty"
            progress step set skipped "no data_raid: the data half on $_sl_first" 2>/dev/null
            LOCAL_DISK="$_sl_first"
        fi
        LOCAL_DISK_ID=""
        SYSTEM_DISK=${STORAGE_SYSTEM%% *}
        STORAGE_LAID_LEGS=""
        case "$STORAGE_SYSTEM" in *" "*) STORAGE_LAID_LEGS=${STORAGE_SYSTEM#* } ;; esac
        SYSTEM_DISK_ID=""
        [ -n "$SYSTEM_DISK" ] && SYSTEM_DISK_ID=$(drive_ident "$SURVEY_SYS/${SYSTEM_DISK##*/}")
        PAIR_DISK=""; PAIR_DISK_ID=""
        INSTALL_KEEP=""
        FORCE_LOCAL=1
    fi
    # --- END storage lay

    # --- BEGIN diskless refused (covered by tests/initramfs-diskless.sh)
    # A node never runs diskless by default (#427; owner, #344: the
    # flow-over onto the node's own disk is mandatory). A boot from the
    # appliance's clone that takes no local drive is a fault to fix - a
    # drive not seen, refused, on the wrong shelf, a release it cannot tell
    # - and the node stops here naming every drive and why, instead of
    # running from forge with nothing it writes surviving it.
    # `rd.stormblock.assimilate=off` (an operator's word that no drive is
    # touched) and `rd.stormblock.diskless=1` (diskless on purpose) run it,
    # said.
    case "$SLAB" in
    *://*)
        if [ -z "$LOCAL_DISK" ]; then
            if [ "${ASSIMILATE:-}" = off ]; then
                echo "  DISKLESS, as ${OFF_WHY:-rd.stormblock.assimilate=off} asks: nothing written survives a reboot"
            elif [ "${DISKLESS_OK:-}" = 1 ]; then
                echo "  DISKLESS, as rd.stormblock.diskless=1 asks: nothing written survives a reboot"
            else
                echo "FATAL: this node would run diskless from the appliance: it took no local drive."
                echo "  The flow-over onto its own disk is mandatory (#344, #427)."
                if [ -n "$LD_SKIPS" ]; then
                    echo "  Drives left, and why:$LD_SKIPS"
                else
                    echo "  No drive was seen: see the storage inventory above (a controller with no driver, a drive with no media)."
                fi
                [ -n "$LD_DRIVE" ] && echo "  $LD_DRIVE carries stormblock slabs: $LD_WHY"
                echo "  To run diskless on purpose: rd.stormblock.diskless=1."
                [ -n "${SV_WHY:-}" ] && echo "  $SV_WHY (#351)."
                ld_write failed "${LD_DRIVE:-${LD_ODRIVE:-}}" "diskless refused: ${SV_WHY:-no local drive taken}"
                rescue_shell
            fi
        fi
        ;;
    esac
    # --- END diskless refused

    # Attach the existing slab (no reformat), export boot volume as ublkb0.
    # Volume comes from --volume if given, else /etc/stormblock/boot.toml.
    # shellcheck disable=SC2086
    #
    # Its output goes to a log and is followed onto the console (#294): when
    # it exits, the root wait below repeats the end of it, which had scrolled
    # off the screen. The engine writing a file also cannot meet a broken
    # pipe, which its own messages panic on.
    mkdir -p /run/stormblock
    : > "$ENGINE_LOG"
    system_legs
    storage_report
    # A runtime install's flow-over is the running node's (#623).
    if [ -z "${RUNTIME_INSTALL:-}" ]; then
        progress step flow-over running "the system onto ${SYSTEM_DISK:-${LOCAL_DISK:-this disk}}" 2>/dev/null
        progress stage flow-over running "" 2>/dev/null
    fi
    # shellcheck disable=SC2086
    /usr/sbin/stormblock boot-local \
        --slab "$SLAB" \
        ${BOOT_PARTNER:+--slab "$BOOT_PARTNER"} \
        ${LOCAL_DISK:+--local-disk "$LOCAL_DISK"} \
        ${LOCAL_DISK_ID:+--local-disk-id "$LOCAL_DISK_ID"} \
        ${SYSTEM_DISK:+--system-disk "$SYSTEM_DISK"} \
        ${SYSTEM_DISK_ID:+--system-disk-id "$SYSTEM_DISK_ID"} \
        ${PAIR_DISK:+--pair-disk "$PAIR_DISK"} \
        ${PAIR_DISK_ID:+--pair-disk-id "$PAIR_DISK_ID"} \
        ${LOCAL_DISK:+${FORCE_LOCAL:+--local-disk-force}} \
        ${META:+--meta "$META"} \
        ${IMAGE_STORE:+--image-store "$IMAGE_STORE"} \
        ${VOLUME:+--volume "$VOLUME"} \
        $LEG_ARGS \
        $DERIVED_ARGS \
        $WR_ARGS >> "$ENGINE_LOG" 2>&1 &
    ROOTDEV=/dev/ublkb0
    }
    # The disk this boot's root comes from, when it is a local one: what a
    # root that does not come up falls back from (#244).
    LOCAL_ROOT_SLAB=""
    case "$SLAB" in
    ""|*://*) ;;
    *) [ -z "$HOOK_DECIDED" ] && LOCAL_ROOT_SLAB="$SLAB" ;;
    esac
    launch_local
else
    mkdir -p /run/stormblock
    : > "$ENGINE_LOG"
    /usr/sbin/stormblock boot-iscsi \
        --portal "$PORTAL" --port "$PORT" \
        --iqn "$IQN" --layout "$LAYOUT" --ublk >> "$ENGINE_LOG" 2>&1 &
    ROOTDEV=/dev/ublkb2   # partition index 2 = root
fi
STORMBLOCK_PID=$!
# The engine's output on the console as it comes (and kept in the log), with
# floods collapsed (#476): see the engine follower above.
engine_follow_start

# Long enough for a first boot that is also doing work.
#
# Thirty seconds was the whole budget, and it was set when the only thing
# between here and the root device was opening a slab. A node taking its local
# disk now seeds the writable half *before* exporting anything — deliberately,
# because that is the one moment when nothing is mounted and not a byte has
# been written — and on this hardware that took 28.3 seconds for 3041 extents.
# The boot gave up 1.7 seconds before the work it was waiting for landed:
#
#   Flow-over: seeding the data half of /dev/sda - 32 volume(s), 3041 extent(s)
#   FATAL: root device /dev/ublkb0 not found after 30s
#   Flow-over: data half seeded - 3041 extent(s) onto /dev/sda in 28.3s
#
# A copy proportional to what a node stores cannot share a deadline with
# "opening a device took too long". The failure this guards against — an
# engine that died, a slab that will not open — is not more likely at five
# minutes than at thirty seconds, it just takes longer to say so, and it says
# so on a machine that would otherwise sit at a prompt forever.
#
# **And a deadline is not the signal; the engine is.** 300 s gave up on a
# boot whose engine was alive and one minute from done — seeding took 382.6 s
# on the R230, PID 1 dropped to a shell, and every device then came up behind
# it with nothing left to use them (#118). An engine that is still running is
# working; one that has exited has failed, and that is known at once. So the
# wait ends when the root appears or the engine dies, and the deadline only
# bounds an engine that is alive and stuck — generously, since a first boot's
# copy grows with what the node stores.
wait_root() {
echo "Waiting for root device $ROOTDEV..."
TIMEOUT=${ROOT_TIMEOUT:-1800}
WAITED=0
while [ ! -b "$ROOTDEV" ] && [ $TIMEOUT -gt 0 ]; do
    if ! kill -0 "$STORMBLOCK_PID" 2>/dev/null; then
        echo "  the storage engine (PID $STORMBLOCK_PID) exited before $ROOTDEV appeared"
        break
    fi
    sleep 1
    TIMEOUT=$((TIMEOUT - 1))
    WAITED=$((WAITED + 1))
    # Say something while a long first boot is working, so a wait that is
    # doing something is distinguishable from one that is not.
    case $WAITED in 30|60|120|180|240|300|600|900|1200|1500)
        echo "  still waiting for $ROOTDEV (${WAITED}s) - the engine is alive; a first boot may be copying to local disk" ;;
    esac
done
}
wait_root

# --- BEGIN engine report (covered by tests/initramfs-no-appliance.sh)
# What the engine said last, repeated where it is read: after the FATAL, not
# a screen above it (#294).
engine_report() { # lines
    echo "The storage engine's last ${1:-25} line(s) ($ENGINE_LOG):"
    if [ -s "$ENGINE_LOG" ]; then
        tail -n "${1:-25}" "$ENGINE_LOG" | sed 's/^/  | /'
    else
        echo "  (it wrote nothing)"
    fi
    # The console gets the engine's warnings and stage lines; everything it
    # logged is in its record (#243).
    _rec="${STORM_ENGINE_RECORD:-/run/stormblock/stormblock.log}"
    [ -s "$_rec" ] && echo "  Everything it logged, INFO included: $_rec"
    return 0
}
# --- END engine report

# --- BEGIN root fallback (covered by tests/initramfs-root-fallback.sh)
# A local disk whose root does not come up (#244). server1 on 11.56: the
# disk was held - the release the appliance assigns, by volume id - so it
# booted, and its root would not mount (`erofs: cannot find valid erofs
# superblock`): the boot stopped at a shell with the release one claim away.
#
# Once per boot, when this boot came from a local disk (not a hook's
# decision), an appliance is known and the machine's name is not a guess
# (#249: a guessed name's image may be another machine's): stop the engine,
# boot the image claimed for this machine, and install it over the disk the
# way a release it does not hold is installed. Its system half is laid
# again whatever the ids say (`STORMBLOCK_RELAY_SYSTEM_HALF`); its data half
# is kept (#311). A second failure stops as before. Answers 0 when a new
# engine is running, 1 (with why) when this boot does not fall back.
ROOT_FALLBACK_DONE=""
ROOT_FAILED_AS=""
# Running, as opposed to gone or exited and not yet waited for: `kill -0`
# answers yes for a zombie, and nothing here waits for the engine.
pid_alive() { # pid
    _st=$(sed 's/^.*) //' "/proc/$1/stat" 2>/dev/null) || return 1
    [ -n "$_st" ] && [ "${_st%% *}" != Z ]
}
root_fallback() { # why
    echo "ROOT FAILED: $1"
    # A data half whose records do not read is no reason to install (#775).
    # forge1 on 2026-12-03: the install refused it (#756), the node ran
    # diskless from the claimed image, and its kept stormcert-data was that
    # image's blank - a new node CA. Stopped here by name, with the data half
    # and its volumes untouched: what it holds is recovered, never replaced.
    if grep -q 'DATA HALF UNREADABLE' "$ENGINE_LOG" 2>/dev/null; then
        ROOT_FAILED_AS="data half unreadable"
        echo "  NOT FALLING BACK: this node's data half does not read:"
        grep 'DATA HALF UNREADABLE' "$ENGINE_LOG" | tail -n 1 | sed 's/^/  /'
        echo "  An install would refuse it and run this node diskless, every kept volume"
        echo "  a blank. Nothing was written to it; its records are to be recovered (#775)."
        return 1
    fi
    if [ -n "$ROOT_FALLBACK_DONE" ]; then
        echo "  already the fallback this boot - stopping here"; return 1
    fi
    if [ "${BOOT_MODE:-}" != local ] || [ -z "${LOCAL_ROOT_SLAB:-}" ]; then
        echo "  this root was not a local disk's - nothing to fall back to"; return 1
    fi
    if [ -z "${BOOTHOST:-}" ] && [ -z "${ISO:-}" ]; then
        echo "  no appliance (${BOOTHOST_WHY:-none was found}) - nothing to fall back to"; return 1
    fi
    if identity_guessed 2>/dev/null; then
        echo "  NOT FALLING BACK: $BOOTTAG is a guess from SMBIOS, and its image may be another"
        echo "  machine's (#249)"
        return 1
    fi
    ROOT_FALLBACK_DONE=1
    if [ -z "${CLAIMED:-}" ] && ! boothost_claim; then
        echo "  $BOOTHOST gave this machine no image - stopping here"; return 1
    fi
    case "$LOCAL_ROOT_SLAB" in
    /dev/nvme*p[0-9]*) INSTALL_OVER="${LOCAL_ROOT_SLAB%p[0-9]*}" ;;
    /dev/sd*[0-9])     INSTALL_OVER="${LOCAL_ROOT_SLAB%%[0-9]*}" ;;
    *)                 INSTALL_OVER="$LOCAL_ROOT_SLAB" ;;
    esac
    # Two drives (#402): over the data drive, which keeps its half.
    [ -n "${BOOT_PARTNER:-}" ] && INSTALL_OVER="$BOOT_PARTNER"
    PARTNER=""
    # Never diskless (#775): this install keeps the data half or stops. A
    # flow-over refused under it is fatal in boot-local, never a node on the
    # claimed image's blank kept volumes.
    export STORMBLOCK_KEEP_DATA_HALF=1
    echo "  FALLING BACK: booting the image $BOOTHOST assigns ($CLAIMED) and installing"
    echo "  it over $INSTALL_OVER: its system half laid again, its data half kept (#244, #311)"
    # The engine that served the failed root stands down first: its devices
    # go (SIGTERM tears the ublk exports down, #105), and the new engine
    # numbers its own from 0.
    kill "$STORMBLOCK_PID" 2>/dev/null
    _w=0
    while pid_alive "$STORMBLOCK_PID" && [ $_w -lt 15 ]; do sleep 1; _w=$((_w + 1)); done
    kill -9 "$STORMBLOCK_PID" 2>/dev/null
    _w=0
    while [ -e "$ROOTDEV" ] && [ $_w -lt "${ROOT_GONE_WAIT:-15}" ]; do sleep 1; _w=$((_w + 1)); done
    # Its devices were released for recovery, not deleted (#763: pvetest1
    # 14.11): /dev/ublkb0 stayed, the wait below took it for the claimed
    # image's root, and the next engine died on every id. With their server
    # gone nothing adopts them: removed here, by the kernel's own word on who
    # serves each (a live process's, the node-data set's, is left).
    if [ -e "$ROOTDEV" ]; then
        echo "  $ROOTDEV is still there after the engine stopped: removing the devices it left (#763)"
        "${STORM_UBLK_BIN:-/usr/sbin/stormblock}" ublk-clear-orphans 2>&1 | sed 's/^/  /'
        [ -e "$ROOTDEV" ] && echo "  WARNING: $ROOTDEV is still there after the engine stopped"
    fi
    kill "$FOLLOW_PID" 2>/dev/null
    unset STORMBLOCK_RESUME_SOURCE
    export STORMBLOCK_RELAY_SYSTEM_HALF=1
    SLAB="$CLAIMED"
    LOCAL_ROOT_SLAB=""
    launch_local
    STORMBLOCK_PID=$!
    engine_follow_start
    return 0
}
# --- END root fallback

if [ ! -b "$ROOTDEV" ]; then
    root_fallback "root device $ROOTDEV did not appear" && wait_root
fi

if [ ! -b "$ROOTDEV" ]; then
    sleep 1   # the follower's last lines first
    if [ -n "${ROOT_FAILED_AS:-}" ]; then
        echo "FATAL: $ROOT_FAILED_AS - this boot stops by name, nothing put in its place (#775)"
    fi
    echo "FATAL: root device $ROOTDEV not found after ${WAITED}s"
    echo "StormBlock PID: $STORMBLOCK_PID"
    echo "Available block devices:"
    ls -la /dev/ublk* 2>/dev/null || echo "  (none)"
    engine_report 25
    rescue_shell
fi

echo "Root device ready: $ROOTDEV"

# Mount filesystems (stormcos local root is erofs; fall back to ext4/auto)
echo "Mounting filesystems..."
# --- BEGIN root mode (covered by tests/initramfs-root-ro.sh)
# `ro` / `rw` on the command line, as the kernel reads them: the last one
# given wins, neither leaves the default (read-write). A stormcos node's root
# is read-only (stormcos#470): the root clone stays equal to its golden, so a
# running node can be verified against its supply chain. Mounted `ro`, ext4
# writes nothing, not even the mount count or times.
root_ro_from() { # cmdline -> "1" when the root is to be read-only
    _rr=""
    for _a in $1; do
        case "$_a" in
            ro) _rr=1 ;;
            rw) _rr="" ;;
        esac
    done
    echo "$_rr"
}
ROOT_RO=$(root_ro_from "$(cat "${STORM_CMDLINE:-/proc/cmdline}" 2>/dev/null)")
mount_root() {
    # $1 = device, $2 = mountpoint
    if [ -n "$ROOT_RO" ]; then
        ${STORM_MOUNT:-mount} -t erofs -o ro "$1" "$2" 2>/dev/null \
            || ${STORM_MOUNT:-mount} -t ext4 -o ro "$1" "$2" 2>/dev/null \
            || ${STORM_MOUNT:-mount} -o ro "$1" "$2"
    else
        ${STORM_MOUNT:-mount} -t erofs -o ro "$1" "$2" 2>/dev/null \
            || ${STORM_MOUNT:-mount} -t ext4 "$1" "$2" 2>/dev/null \
            || ${STORM_MOUNT:-mount} "$1" "$2"
    fi
}
if [ -n "$ROOT_RO" ]; then
    echo "  the root is mounted read-only (ro on the command line)"
fi
# What a root that would not mount holds (#763: pvetest1 14.11 said only
# "Invalid argument", pvetest2 14.12 "No such device or address"): its
# size and block size as the kernel has them, the bytes where erofs and
# ext4 keep their magic, and the kernel's last lines.
root_mount_report() { # device
    _rn="${1##*/}"
    echo "  $1: $(cat /sys/block/$_rn/size 2>/dev/null || echo '?') sectors, logical block $(cat /sys/block/$_rn/queue/logical_block_size 2>/dev/null || echo '?') B"
    echo "  $1 at 1024 (erofs magic e2 e1 f5 e0): $(dd if="$1" bs=1 skip=1024 count=4 2>/dev/null | od -An -tx1 2>/dev/null | tr -s ' ' || echo unreadable)"
    echo "  $1 at 1080 (ext4 magic 53 ef): $(dd if="$1" bs=1 skip=1080 count=2 2>/dev/null | od -An -tx1 2>/dev/null | tr -s ' ' || echo unreadable)"
    dmesg 2>/dev/null | tail -n 5 | sed 's/^/  kernel: /'
}
# --- END root mode

if [ -n "$OVERLAY" ]; then
    # Immutable-OS mode (#14): read-only root as overlay lowerdir, writable
    # upper on tmpfs or a block device.
    #   rd.stormblock.overlay=tmpfs[:SIZE]   e.g. tmpfs:1G (default 512m)
    #   rd.stormblock.overlay=/dev/ublkb1    pre-formatted writable volume
    echo "Overlay root: lower=$ROOTDEV upper=$OVERLAY"
    mkdir -p /run/stormblock/lower /run/stormblock/rw
    if ! mount_root "$ROOTDEV" /run/stormblock/lower; then
        root_mount_report "$ROOTDEV"
        if root_fallback "$ROOTDEV would not mount" && wait_root && [ -b "$ROOTDEV" ]; then
            mount_root "$ROOTDEV" /run/stormblock/lower \
                || { echo "FATAL: Failed to mount overlay lower (the claimed image too)"; rescue_shell; }
        else
            echo "FATAL: Failed to mount overlay lower"; rescue_shell
        fi
    fi

    case "$OVERLAY" in
        tmpfs|tmpfs:*)
            SIZE="${OVERLAY#tmpfs}"; SIZE="${SIZE#:}"
            mount -t tmpfs -o "size=${SIZE:-512m}" tmpfs /run/stormblock/rw \
                || { echo "FATAL: Failed to mount overlay tmpfs"; rescue_shell; }
            ;;
        *)
            TIMEOUT=15
            while [ ! -b "$OVERLAY" ] && [ $TIMEOUT -gt 0 ]; do
                sleep 1; TIMEOUT=$((TIMEOUT - 1))
            done
            mount "$OVERLAY" /run/stormblock/rw \
                || { echo "FATAL: Failed to mount overlay upper $OVERLAY"; rescue_shell; }
            ;;
    esac
    mkdir -p /run/stormblock/rw/upper /run/stormblock/rw/work
    mount -t overlay overlay \
        -o lowerdir=/run/stormblock/lower,upperdir=/run/stormblock/rw/upper,workdir=/run/stormblock/rw/work \
        /sysroot \
        || { echo "FATAL: Failed to mount overlay root"; rescue_shell; }
else
    if ! mount_root "$ROOTDEV" /sysroot; then
        # A root that is there and will not mount (#244).
        root_mount_report "$ROOTDEV"
        if root_fallback "$ROOTDEV would not mount" && wait_root && [ -b "$ROOTDEV" ]; then
            echo "Root device ready: $ROOTDEV (the claimed image)"
            mount_root "$ROOTDEV" /sysroot \
                || { echo "FATAL: Failed to mount root (the claimed image too)"; rescue_shell; }
        else
            echo "FATAL: Failed to mount root"; rescue_shell
        fi
    fi
fi

if [ "$BOOT_MODE" = "iscsi" ]; then
    # Mount boot if partition exists
    if [ -b /dev/ublkb1 ]; then
        mkdir -p /sysroot/boot
        mount -t ext4 /dev/ublkb1 /sysroot/boot
    fi

    # Mount ESP if partition exists
    if [ -b /dev/ublkb0 ]; then
        mkdir -p /sysroot/boot/efi
        mount -t vfat /dev/ublkb0 /sysroot/boot/efi
    fi

    # Mount home if partition exists
    if [ -b /dev/ublkb4 ]; then
        mkdir -p /sysroot/home
        mount -t ext4 /dev/ublkb4 /sysroot/home
    fi

    # Enable swap
    if [ -b /dev/ublkb3 ]; then
        swapon /dev/ublkb3 2>/dev/null
    fi
fi

# Writable thin volumes (var, containers): boot-local exported them as ublk
# devices after root. We can't mkfs.xfs here (busybox has no mkfs.xfs), so hand
# them to systemd via fstab in the real root — x-systemd.makefs formats the
# empty volume on first boot, x-systemd.growfs grows the fs after auto-expand,
# and the mounts land over the read-only erofs root. Writing /sysroot/etc/fstab
# copies-up into the overlay upper (regenerated every boot, which is fine).
# --- BEGIN root mount guard (covered by tests/initramfs-mounts.sh)
# A root that names volumes to mount, and a boot that mounts none (#427):
# PID 1 starts with nothing to run, and the node hangs before any service,
# console or port (12.21 on the Dell, a cut-short disk whose list read
# failed and was taken for "none"). Never switch root into that: say what
# the list is and why it was not read, and stop.
_mlc_root="${STORM_SYSROOT:-/sysroot}"
_mlc_file="$_mlc_root/etc/stormblock/mounts"
if [ -z "${MOUNTS:-}" ] && [ -f "$_mlc_file" ]; then
    _mlc_n=$(sed -e 's/#.*//' -e 's/[[:space:]]//g' "$_mlc_file" | grep -vc '^$')
    if [ "${_mlc_n:-0}" -gt 0 ]; then
        echo "FATAL: this release's root names $_mlc_n volume(s) to mount (/etc/stormblock/mounts),"
        echo "  and this boot mounted none: the list ${MOUNTS_ERR:-was not read before the engine started}."
        echo "  PID 1 would start with nothing to run (#427): not switching root."
        rescue_shell
    fi
fi
# --- END root mount guard

# Mount what this init was told to mount, into the real root, before PID 1
# starts. A stormpump node's boot manifest registers directories, so a
# container's volume has to be a mounted directory by the time PID 1 reads the
# manifest — there is no later moment, and nothing else on the node will do it.
#
# A volume that will not mount is reported and skipped rather than fatal: one
# container that cannot start is worth less than a node that does not boot, and
# the supervisor says which one is missing.
# --- BEGIN container mounts (covered by tests/initramfs-container-mounts.sh)
# In parallel (#302): they were mounted one at a time, ~130-200 ms each, 8.6-
# 10.5 s of every boot for 63 volumes (stormcos#300). Each entry is its own
# ublk device and its own mount point, so nothing orders them but nesting: a
# mount point inside another is mounted in a later wave than its parent
# (waves by depth), never over it. At most STORM_MOUNT_PARALLEL at once. The
# devices are waited for once, for the whole list. `-t ext4` first (every
# list volume is ext4 today, and probing tries erofs and the rest first), a
# probing mount if that fails (an XFS volume).
if [ -n "$MOUNT_MAP" ]; then
    echo "Mounting container volumes..."
    _cm_root="${STORM_SYSROOT:-/sysroot}"
    _cm_par="${STORM_MOUNT_PARALLEL:-16}"
    _cm_wait="${STORM_MOUNT_WAIT:-15}"
    _cm_mount="${STORM_MOUNT:-mount}"
    _cm_dt="${STORM_DEV_TEST:--b}"
    _cm_dir="${STORM_RUN:-/run}/stormblock-mounts"
    mkdir -p "$_cm_dir"
    # What did not mount, and what was repaired, for health (#532): one line
    # each, `<failed|repaired> <device> <mount point> <why>`. /run survives the
    # switch_root; a console line does not reach whoever asks the node later.
    _cm_report="${STORM_RUN:-/run}/stormblock/boot-mounts"
    mkdir -p "${_cm_report%/*}"
    : > "$_cm_report"
    _cm_repair="${STORM_MOUNT_REPAIR:-stormblock ext4-repair}"
    case " $(cat "${STORM_CMDLINE:-/proc/cmdline}" 2>/dev/null) " in
        *" rd.stormblock.mount-repair=off "*) _cm_repair="" ;;
    esac
    printf '%s\n' "$MOUNT_MAP" | awk 'NF >= 2 { print $1, $2 }' > "$_cm_dir/list"
    _cm_t0=$(cut -d' ' -f1 /proc/uptime 2>/dev/null)

    # Every device, once: present, or the wait has run out.
    _cm_n=0
    while :; do
        _cm_missing=0
        while read -r mdev mmnt; do
            [ "$_cm_dt" "$mdev" ] || _cm_missing=$((_cm_missing + 1))
        done < "$_cm_dir/list"
        [ "$_cm_missing" -eq 0 ] && break
        [ "$_cm_n" -ge "$_cm_wait" ] && break
        sleep 1
        _cm_n=$((_cm_n + 1))
    done

    # The ones present, by depth (the number of / in the mount point).
    : > "$_cm_dir/present"
    while read -r mdev mmnt; do
        if [ "$_cm_dt" "$mdev" ]; then
            echo "$mdev $mmnt" >> "$_cm_dir/present"
        else
            echo "  WARNING: $mdev never appeared; $mmnt will be empty"
            echo "failed $mdev $mmnt the device never appeared" >> "$_cm_report"
        fi
    done < "$_cm_dir/list"
    awk '{ d = gsub("/", "/", $2); print d, $1, $2 }' "$_cm_dir/present" \
        | sort -n -k1,1 > "$_cm_dir/waves"

    cm_one() { # dev mountpoint
        # On a read-only root (stormcos#470) the mount point has to be in the
        # image: a missing one cannot be made, and is named.
        mkdir -p "$_cm_root$2" 2>/dev/null
        if [ ! -d "$_cm_root$2" ]; then
            echo "  WARNING: $1 would not mount at $2: no such mount point, and the root cannot make one"
            echo "failed $1 $2 no such mount point, and the root cannot make one" >> "$_cm_report"
        elif $_cm_mount -t ext4 "$1" "$_cm_root$2" 2>/dev/null \
            || $_cm_mount "$1" "$_cm_root$2" 2>/dev/null; then
            echo "  mounted: $1 -> $2"
        else
            echo "  WARNING: $1 would not mount at $2"
            # Only what the kernel refused is repaired (#532): one left as it
            # is fails every mount of every boot, and a repair writes, so a
            # filesystem that mounts is never touched here.
            if [ -z "$_cm_repair" ]; then
                echo "failed $1 $2 the kernel refused it; repair is off (rd.stormblock.mount-repair=off)" >> "$_cm_report"
            elif RUST_LOG=warn $_cm_repair "$1" > "$_cm_dir/repair.${1##*/}" 2>&1; then
                sed 's/^/  /' "$_cm_dir/repair.${1##*/}"
                if $_cm_mount -t ext4 "$1" "$_cm_root$2" 2>/dev/null; then
                    echo "  mounted: $1 -> $2 (after a repair)"
                    echo "repaired $1 $2 see the boot's console" >> "$_cm_report"
                else
                    echo "failed $1 $2 the kernel refused it again after a repair" >> "$_cm_report"
                fi
            else
                sed 's/^/  /' "$_cm_dir/repair.${1##*/}"
                echo "failed $1 $2 the kernel refused it and it could not be repaired: $(tail -1 "$_cm_dir/repair.${1##*/}")" >> "$_cm_report"
            fi
        fi
    }
    # Named pids: this shell is PID 1, and a bare `wait` would wait for the
    # engine too.
    _cm_jobs=""; _cm_run=0; _cm_depth=""; _cm_total=0
    while read -r depth mdev mmnt; do
        if [ "$depth" != "$_cm_depth" ] || [ "$_cm_run" -ge "$_cm_par" ]; then
            [ -n "$_cm_jobs" ] && wait $_cm_jobs
            _cm_jobs=""; _cm_run=0; _cm_depth="$depth"
        fi
        cm_one "$mdev" "$mmnt" &
        _cm_jobs="$_cm_jobs $!"
        _cm_run=$((_cm_run + 1))
        _cm_total=$((_cm_total + 1))
    done < "$_cm_dir/waves"
    [ -n "$_cm_jobs" ] && wait $_cm_jobs
    _cm_t1=$(cut -d' ' -f1 /proc/uptime 2>/dev/null)
    if [ -n "$_cm_t0" ] && [ -n "$_cm_t1" ]; then
        echo "  $_cm_total volume(s) mounted in $(awk -v a="$_cm_t0" -v b="$_cm_t1" 'BEGIN { printf "%.1f", b - a }') s ($_cm_par at a time)"
    fi
    # Said last, and as what it is (#532): a service on these mount points
    # writes to the read-only image's empty directory, and fails far from here.
    if grep -q '^failed ' "$_cm_report"; then
        echo "FATAL: $(grep -c '^failed ' "$_cm_report") volume(s) of the mount list are not mounted; this node's services will not work, and health says failed (#532):"
        grep '^failed ' "$_cm_report" | sed 's/^failed /  /'
    fi
    rm -rf "$_cm_dir"
fi
# --- END container mounts

# --- BEGIN boot read-ahead (covered by tests/initramfs-boot-readahead.sh)
# What the node needs to reach Ready is read into the page cache here, by one
# reader, before any unit starts (#484). A boot's major fault costs 70-124 ms
# (3.5 ms quiet): nearly all of it queueing on a disk that 34 units are paging
# in from at once, and nothing in the engine (ci-boot-pagein-verify.sh: a read
# through ublk takes what the disk takes). The engine paged itself in for 16 s
# on a SAS HDD; here the page is there and the fault is a minor one, also while
# a handover holds the devices' I/O. The cache belongs to the kernel, so it
# survives the switch_root and the handover.
# The list: <root>/etc/stormblock/boot-readahead (a path per line, from the
# root, a directory for every regular file under it on its own filesystem, `#`
# a comment; empty means nothing), else the defaults below. What is not there
# is skipped. Bounded by STORM_READAHEAD_SECS and STORM_READAHEAD_MIB, and by a
# quarter of the memory available: a file bigger than what is left is skipped
# and named, never the end of the walk (#661: one big file ended it on every
# node, so it read nothing anywhere); the time bound stops it where it is, and
# what it read is still cached.
# Scaled to the node (#661): with 64 GiB or more, the bounds are MemTotal/32
# and 15 s, and after the defaults every other volume under /p (the mount
# list's) is read too, so a container start touches the disk once.
# `rd.stormblock.readahead=off` turns it off.
_ra_root="${STORM_SYSROOT:-/sysroot}"
_ra_cat="${STORM_READAHEAD_CAT:-cat}"
_ra_list="$_ra_root/etc/stormblock/boot-readahead"
_ra_meminfo="${STORM_MEMINFO:-/proc/meminfo}"
case " $(cat "${STORM_CMDLINE:-/proc/cmdline}" 2>/dev/null) " in
    *" rd.stormblock.readahead=off "*) echo "Boot read-ahead: off (rd.stormblock.readahead=off)" ;;
    *)
        # KiB throughout from awk: a byte count past 2^31 is not safe in
        # every awk's printf %d.
        _ra_total_kib=$(awk '$1 == "MemTotal:" { printf "%d", $2 }' "$_ra_meminfo" 2>/dev/null)
        _ra_total_kib=${_ra_total_kib:-0}
        _ra_big=""
        [ "$_ra_total_kib" -ge 67108864 ] && _ra_big=1
        if [ -n "$_ra_big" ]; then
            _ra_mib_def=$((_ra_total_kib / 1024 / 32)); _ra_secs_def=15
        else
            _ra_mib_def=512; _ra_secs_def=5
        fi
        _ra_from=default
        if [ -r "$_ra_list" ]; then
            _ra_from="/etc/stormblock/boot-readahead"
            _ra_paths=$(sed 's/#.*//' "$_ra_list")
        else
            # The engine, then the kubelet, then what the apiserver needs,
            # then the root's own binaries.
            _ra_paths="/p/stormblock /p/rustkube-node /p/fastetcd /p/rustkube-apiserver /p/rustkube-controller-manager /p/rustkube-scheduler /sbin"
            if [ -n "$_ra_big" ]; then
                for _ra_v in "$_ra_root"/p/*; do
                    [ -d "$_ra_v" ] || continue
                    _ra_v="/p/${_ra_v##*/}"
                    case " $_ra_paths " in *" $_ra_v "*) ;; *) _ra_paths="$_ra_paths $_ra_v" ;; esac
                done
                _ra_from="default + every volume under /p"
            fi
        fi
        _ra_mib="${STORM_READAHEAD_MIB:-$_ra_mib_def}"
        _ra_left=$((_ra_mib * 1048576))
        _ra_avail_kib=$(awk '$1 == "MemAvailable:" { printf "%d", $2 / 4 }' "$_ra_meminfo" 2>/dev/null)
        if [ -n "$_ra_avail_kib" ] && [ $((_ra_avail_kib * 1024)) -lt "$_ra_left" ]; then
            _ra_left=$((_ra_avail_kib * 1024))
        fi
        _ra_bound=$((_ra_left / 1048576))
        _ra_t0=$(cut -d' ' -f1 /proc/uptime)
        _ra_secs="${STORM_READAHEAD_SECS:-$_ra_secs_def}"
        _ra_n=0; _ra_bytes=0; _ra_stop=""; _ra_skip=0; _ra_skip_max=0; _ra_skip_name=""
        for _ra_p in $_ra_paths; do
            [ -e "$_ra_root$_ra_p" ] || continue
            for _ra_f in $(find "$_ra_root$_ra_p" -xdev -type f 2>/dev/null); do
                _ra_gone=$(awk -v a="$_ra_t0" -v b="$(cut -d' ' -f1 /proc/uptime)" 'BEGIN { printf "%d", b - a }')
                _ra_more=$((_ra_secs - _ra_gone))
                if [ "$_ra_more" -le 0 ]; then _ra_stop="its $_ra_secs s"; break 2; fi
                _ra_size=$(ls -lnL "$_ra_f" 2>/dev/null | awk '{ print $5 + 0 }')
                _ra_size=${_ra_size:-0}
                if [ "$_ra_size" -gt "$_ra_left" ]; then
                    _ra_skip=$((_ra_skip + 1))
                    if [ "$_ra_size" -gt "$_ra_skip_max" ]; then
                        _ra_skip_max=$_ra_size; _ra_skip_name=${_ra_f#"$_ra_root"}
                    fi
                    continue
                fi
                # A file the time runs out in is cut there, not waited for.
                timeout "$_ra_more" $_ra_cat "$_ra_f" > /dev/null 2>&1
                _ra_left=$((_ra_left - _ra_size))
                _ra_bytes=$((_ra_bytes + _ra_size))
                _ra_n=$((_ra_n + 1))
            done
        done
        _ra_t1=$(cut -d' ' -f1 /proc/uptime)
        _ra_took=$(awk -v a="$_ra_t0" -v b="$_ra_t1" 'BEGIN { printf "%.2f", b - a }')
        _ra_rate=$(awk -v m="$((_ra_bytes / 1048576))" -v a="$_ra_t0" -v b="$_ra_t1" 'BEGIN { d = b - a; if (d > 0) printf "%d", m / d; else printf "0" }')
        _ra_said=""
        [ "$_ra_skip" -gt 0 ] && _ra_said="; skipped $_ra_skip file(s) over what was left, the largest $((_ra_skip_max / 1048576)) MiB: $_ra_skip_name"
        echo "Boot read-ahead: $_ra_n file(s), $((_ra_bytes / 1048576)) MiB in $_ra_took s, $_ra_rate MiB/s (list: $_ra_from; bound $_ra_bound MiB, $_ra_secs s, memory $((_ra_total_kib / 1048576)) GiB$_ra_said${_ra_stop:+; stopped at $_ra_stop})"
        ;;
esac
# --- END boot read-ahead

# --- BEGIN system data (covered by tests/initramfs-system-data.sh)
# The node's own record of itself (#355, stormcos docs/SYSTEM-DATA.md): the
# `system-data` volume in the data half, which every install keeps and only a
# node reset wipes. boot-local made it (when this boot has a local data half)
# and exported it as one more ublk device, named in system-data.dev. Mounted
# here, where it stays: /run survives the switch_root, and the services that
# write their parts (stormpump, stormdrive) get it from there. The kernel
# replays its journal at this mount, which is why the records are written
# through it and not into the volume offline.
#   config/           the release's mount list (mounts.release, its source)
#   history/boots/    one record per boot: release, tag, the node's name
#                     (#560), cmdline, the disk verdict and inventory
#                     (local-disk.json), the handover
#   history/installs/ one record per boot that installed (the handover's
#                     `installed`)
SD_DEV_FILE="${STORM_SYSTEM_DATA_DEV:-/run/stormblock/system-data.dev}"
SD_DIR="${STORM_SYSTEM_DATA_DIR:-/run/stormblock/system-data}"
SD_KEEP="${STORM_SYSTEM_DATA_KEEP:-500}"
SD_ROOT="${STORM_SYSTEM_DATA_ROOT:-/sysroot}"
SD_RUN="${STORM_SYSTEM_DATA_RUN:-/run/stormblock}"
SD_CMDLINE="${STORM_CMDLINE:-/proc/cmdline}"
SD_HOSTNAME="${STORM_SYSTEM_DATA_HOSTNAME:-/proc/sys/kernel/hostname}"
sd_json() { # file -> its contents, or null
    if [ -s "$1" ]; then cat "$1"; else printf null; fi
}
sd_str() { # text -> a JSON string (quotes and backslashes dropped)
    printf '"%s"' "$(printf '%s' "$1" | tr -d '"\\' | tr '\n\t' '  ')"
}
if [ -s "$SD_DEV_FILE" ]; then
    sd_dev=$(head -1 "$SD_DEV_FILE")
    _sw=0
    while [ ! -b "$sd_dev" ] && [ "$_sw" -lt "${STORM_SYSTEM_DATA_WAIT:-15}" ]; do
        sleep 1
        _sw=$((_sw + 1))
    done
    mkdir -p "$SD_DIR"
    if mount -t ext4 "$sd_dev" "$SD_DIR" 2>/tmp/sd.err; then
        mkdir -p "$SD_DIR/config" "$SD_DIR/history/boots" "$SD_DIR/history/installs"
        sd_at=$(date -u +%Y%m%dT%H%M%SZ)
        sd_release=$(sed -n 's/^VERSION_ID=//p' "$SD_ROOT/etc/os-release" 2>/dev/null | tr -d '"' | head -1)
        # The release's mount list, as this boot read it (#262, stormcos#259).
        if [ -n "${MOUNTS:-}" ]; then
            printf '%s\n' "$MOUNTS" | tr ',' '\n' > "$SD_DIR/config/mounts.release"
            printf '%s\n' "${MOUNTS_FROM:-}" > "$SD_DIR/config/mounts.release.from"
        fi
        sd_boot="$SD_DIR/history/boots/$sd_at.json"
        # The node's name, and whether it changed (#560): a node renamed (by
        # its PTR, its reservation, its declaration) registers as a new Node
        # beside the old one, so the console says what it was. Records from
        # before #560 carry no name: nothing is said against those.
        sd_name=$(head -1 "$SD_HOSTNAME" 2>/dev/null)
        sd_last=$(ls "$SD_DIR/history/boots" 2>/dev/null | sort | tail -1)
        sd_was=""
        [ -n "$sd_last" ] && sd_was=$(sed -n 's/.*"hostname": "\([^"]*\)".*/\1/p' "$SD_DIR/history/boots/$sd_last" 2>/dev/null | head -1)
        if [ -n "$sd_name" ] && [ -n "$sd_was" ] && [ "$sd_name" != "$sd_was" ]; then
            echo "  node name: $sd_name (was $sd_was on the last boot): it registers as a new node"
        fi
        {
            printf '{"at": "%s", "release": %s, "tag": %s, "hostname": %s, "cmdline": %s,\n' \
                "$sd_at" "$(sd_str "$sd_release")" "$(sd_str "${BOOTTAG:-}")" "$(sd_str "$sd_name")" "$(sd_str "$(cat "$SD_CMDLINE" 2>/dev/null)")"
            printf ' "local_disk": %s,\n' "$(sd_json "$SD_RUN/local-disk.json")"
            # The drives' layout (#573 step 8): an install's record is its result.
            printf ' "storage_layout": %s,\n' "$(sd_json "$SD_RUN/storage-layout.json")"
            # Which install-config this boot takes (#459), never its bytes.
            printf ' "install_config": %s,\n' "$(sd_str "$(install_config_source 2>/dev/null || echo none)")"
            printf ' "handover": %s}\n' "$(sd_json "$SD_RUN/handover.json")"
        } > "$sd_boot"
        # The install's drive layout, kept (#573 step 8): every later boot
        # puts it beside its own report, so the engine still says what the
        # install formatted after the node has rebooted.
        if grep -q '"from": "install"' "$SD_RUN/storage-layout.json" 2>/dev/null; then
            cp "$SD_RUN/storage-layout.json" "$SD_DIR/config/storage-layout.install.json" \
                && echo "  system-data: the drive layout recorded (#573)"
        fi
        # The syslog collector an install named (#804): logcast keeps it here
        # and takes it when this boot names none.
        if [ -s "$SD_DIR/config/logcast.target" ]; then
            echo "  system-data: the syslog collector kept from an install: $(head -1 "$SD_DIR/config/logcast.target" | tr -cd 'A-Za-z0-9.:_-') (#804)"
        fi
        if [ -s "$SD_DIR/config/storage-layout.install.json" ]; then
            cp "$SD_DIR/config/storage-layout.install.json" "$SD_RUN/storage-layout.install.json" 2>/dev/null || :
        fi
        if grep -q '"installed"' "$SD_RUN/handover.json" 2>/dev/null; then
            cp "$sd_boot" "$SD_DIR/history/installs/$sd_at.json"
            echo "  system-data: install recorded ($sd_at, ${sd_release:-release unknown})"
            # The drive this install chose, as stormdrive's designation (#478),
            # so the node keeps it: stormdrive shows it as the system drive,
            # and the next install's #402 rules read it. Written only when
            # stormdrive has none: the file is stormdrive's, never rewritten
            # under it.
            sd_des="$SD_DIR/stormdrive/system-drives.json"
            sd_id="${SYSTEM_DISK_ID:-${LOCAL_DISK_ID:-}}"
            if [ -n "$sd_id" ] && [ ! -e "$sd_des" ]; then
                sd_f() { printf '%s' "$sd_id" | tr ';' '\n' | sed -n "s/^$1=//p" | head -1; }
                mkdir -p "$SD_DIR/stormdrive"
                printf '{"version": 1, "node": %s, "updated": "%s", "by": "stormblock-initramfs", "drives": [{"wwn": %s, "serial": %s, "model": %s, "path": %s, "chosen_by": %s}]}\n' \
                    "$(sd_str "${BOOTTAG:-}")" "$sd_at" "$(sd_str "$(sd_f wwn)")" "$(sd_str "$(sd_f serial)")" \
                    "$(sd_str "$(sd_f model)")" "$(sd_str "${SYSTEM_DISK:-${LOCAL_DISK:-}}")" \
                    "$(sd_str "${CHOSEN_BY:-}")" > "$sd_des.tmp" && mv "$sd_des.tmp" "$sd_des"
                echo "  system-data: ${SYSTEM_DISK:-$LOCAL_DISK} recorded as the system drive for stormdrive (#478)"
            fi
        fi
        # The newest $SD_KEEP boot records.
        _sn=$(ls "$SD_DIR/history/boots" 2>/dev/null | wc -l)
        if [ "$_sn" -gt "$SD_KEEP" ]; then
            ls "$SD_DIR/history/boots" | sort | head -n "$((_sn - SD_KEEP))" \
                | while read -r _old; do rm -f "$SD_DIR/history/boots/$_old"; done
        fi
        sync
        echo "  system-data: $sd_dev on $SD_DIR, boot recorded ($sd_at)"
    else
        echo "WARNING: system-data: $sd_dev would not mount on $SD_DIR ($(head -1 /tmp/sd.err)); this boot keeps no record (#355)"
    fi
fi
# --- END system data


if [ -n "$WRITABLE_MAP" ]; then
    echo "Registering writable thin volumes in fstab..."
    printf '%s' "$WRITABLE_MAP" | while read -r wdev wmnt; do
        [ -z "$wdev" ] && continue
        n=0
        while [ ! -b "$wdev" ] && [ $n -lt 15 ]; do sleep 1; n=$((n + 1)); done
        if [ -b "$wdev" ]; then
            if echo "$wdev $wmnt xfs defaults,x-systemd.makefs,x-systemd.growfs,nofail 0 0" \
                >> /sysroot/etc/fstab 2>/dev/null; then
                echo "  writable: $wdev -> $wmnt"
            else
                echo "  WARNING: $wdev -> $wmnt not registered: /sysroot/etc/fstab is not writable (a read-only root)"
            fi
        else
            echo "  WARNING: $wdev never appeared; $wmnt falls back to overlay (ephemeral)"
        fi
    done
fi

# Preloaded image store: boot-local exported it as ublkb1 (right after root).
# It is an erofs filesystem image, mounted READ-ONLY — it is the build-time
# preload that CRI-O/rspacefs serve from, so a zeroboot node never has to pull.
# Registered in fstab like the writable volumes so systemd owns the mount
# ordering (it sits under /var, which must mount first).
if [ -n "$IMAGE_STORE" ]; then
    ISDEV=/dev/ublkb1
    ISMNT="${IMAGE_STORE_MOUNT:-/var/lib/stormcos/image-store}"
    n=0
    while [ ! -b "$ISDEV" ] && [ $n -lt 15 ]; do sleep 1; n=$((n + 1)); done
    if [ -b "$ISDEV" ]; then
        mkdir -p "/sysroot$ISMNT" 2>/dev/null
        if echo "$ISDEV $ISMNT erofs ro,nofail 0 0" >> /sysroot/etc/fstab 2>/dev/null; then
            echo "  image-store: $ISDEV -> $ISMNT (ro)"
        else
            echo "  WARNING: image-store $ISDEV not registered: /sysroot/etc/fstab is not writable (a read-only root)"
        fi
    else
        echo "  WARNING: $ISDEV never appeared - preloaded images will NOT be available"
    fi
fi

# Verify systemd exists in the new root
if [ ! -x /sysroot/sbin/init ] && [ ! -x /sysroot/usr/lib/systemd/systemd ]; then
    echo "FATAL: No init found in /sysroot"
    rescue_shell
fi

# --- BEGIN install config write (covered by tests/initramfs-install-config.sh)
# The install-config this boot takes goes to /state (stormpump applies it
# from there, stormpump#78), and which one is written down, never its bytes.
# - **The boot media's** (#275): on a first boot only, when /state holds
#   none yet, so booting old media again never overwrites a node's applied
#   config. Forge's is then not used.
# - **Forge's** (#459, staged by boot-claim): on an install, it replaces what
#   /state has, so every install rotates the secrets in it (stormcentral
#   mints a new stormupdate token per install). On any other boot, only when
#   /state has none. An install is this boot's install ticket (intent
#   `install`) or a disk the probe installs over.
# The staged copies are removed either way: /run moves into the real root
# at switch_root.
_icsrc=$(install_config_source)
_icfile=""
case "$_icsrc" in
    media) _icfile="$INSTALL_CONFIG_STAGED"
           [ -f "$INSTALL_CONFIG_FORGE" ] && echo "install-config: the boot media's is used; forge's is not" ;;
    forge) _icfile="$INSTALL_CONFIG_FORGE" ;;
esac
_icinstall=""
if [ -e "${STORM_INSTALL_TICKET:-/run/stormblock/install.json}" ] || [ -n "${INSTALL_OVER:-}" ]; then
    _icinstall=yes
fi
_icst="${STORM_SYSROOT:-/sysroot}/state"
if [ -n "$_icfile" ]; then
    if ! awk -v m="$_icst" '$2 == m { f = 1 } END { exit !f }' "${STORM_MOUNTS_FILE:-/proc/mounts}"; then
        if [ "$_icsrc" = media ]; then
            echo "install-config: /state is not mounted - not written (the boot media still has it)"
        else
            echo "install-config: /state is not mounted - not written (forge still has it)"
        fi
        _icsrc="$_icsrc, not written"
    elif [ -e "$_icst/config/install-config.yaml" ] && { [ "$_icsrc" = media ] || [ -z "$_icinstall" ]; }; then
        if [ "$_icsrc" = media ]; then
            echo "install-config: /state already has one - kept, the media's is not applied again"
        else
            echo "install-config: /state already has one - kept (not an install), forge's is not applied"
        fi
        _icsrc="$_icsrc, kept"
    elif mkdir -p "$_icst/config" && ( umask 077; cp "$_icfile" "$_icst/config/.install-config.yaml.new" ) \
         && chmod 600 "$_icst/config/.install-config.yaml.new" \
         && mv -f "$_icst/config/.install-config.yaml.new" "$_icst/config/install-config.yaml"; then
        if [ "$_icsrc" = forge ] && [ -n "$_icinstall" ]; then
            echo "install-config: written to /state/config/install-config.yaml from forge (install: replaces what was there)"
        elif [ "$_icsrc" = forge ]; then
            echo "install-config: written to /state/config/install-config.yaml from forge (first boot)"
        else
            echo "install-config: written to /state/config/install-config.yaml (first boot)"
        fi
    else
        echo "install-config: could not write /state/config/install-config.yaml"
        rm -f "$_icst/config/.install-config.yaml.new"
        _icsrc="$_icsrc, not written"
    fi
fi
mkdir -p "${STORM_RUN:-/run/stormblock}" 2>/dev/null
printf '%s\n' "${_icsrc%%,*}" > "${STORM_RUN:-/run/stormblock}/install-config.source" 2>/dev/null || true
# The words the running node plans an install with (#623): mode,
# system_drive and storage: without its wipe word, nothing else (the engine's
# NodeInstall shows its plan). Written from this boot's copy before it goes.
if [ -n "$_icfile" ] && [ -f "$_icfile" ]; then
    if ! _icw=$("${STORM_STORMBLOCK:-/usr/sbin/stormblock}" image install-intent --config "$_icfile" \
            --out "${STORM_RUN:-/run/stormblock}/install-intent.yaml" 2>&1); then
        echo "install-config: its install words are not kept for the node (#623): $(printf '%s' "$_icw" | head -c 200)"
    fi
fi
rm -f "${INSTALL_CONFIG_STAGED:-}" "$INSTALL_CONFIG_FORGE" 2>/dev/null
# --- END install config write

stamp "root ready"
echo "Switching to real root..."
# The console loglevel an install raised (#625), as it was.
if [ -n "${STORAGE_PRINTK_WAS:-}" ] && [ "$STORAGE_PRINTK_WAS" -lt 7 ]; then
    echo "$STORAGE_PRINTK_WAS" > "$STORAGE_PRINTK" 2>/dev/null || :
fi

# The kernel's own drivers and firmware, from the golden that carries them.
#
# The initramfs holds only what is needed to *reach* the root. Everything else
# — the full module tree and the firmware for anything this machine turns out
# to have — is a golden in the kernel pallet, mounted by the command line at
# /usr/lib/kernel. Binding it over /lib/modules and /lib/firmware is what makes
# the root filesystem find it: the kernel's firmware loader and modprobe both
# look there, and neither knows or cares that it came from a separate volume.
#
# Best effort. A node whose modules golden did not mount still has whatever the
# initramfs brought, which is enough to be running and to be fixed.
if [ -d /sysroot/usr/lib/kernel/lib/modules ]; then
    mkdir -p /sysroot/lib/modules /sysroot/lib/firmware
    mount --bind /sysroot/usr/lib/kernel/lib/modules /sysroot/lib/modules 2>/dev/null \
        && echo "  modules: /usr/lib/kernel -> /lib/modules"
    if [ -d /sysroot/usr/lib/kernel/lib/firmware ]; then
        mount --bind /sysroot/usr/lib/kernel/lib/firmware /sysroot/lib/firmware 2>/dev/null \
            && echo "  firmware: /usr/lib/kernel -> /lib/firmware"
    fi
else
    echo "  WARNING: no modules golden at /usr/lib/kernel - this node has only the"
    echo "           drivers the initramfs carried"
fi

# A second chance at the network, now that all the firmware is here.
#
# The initramfs carries only the firmware that reaches the *root*; a NIC whose
# blob lives in the modules golden could not come up before the golden was
# mounted, and it has just been mounted. Binding it over the initramfs's own
# /lib/firmware as well is what lets the kernel find it, and then one more
# discovery pass and one more DHCP attempt is all it takes.
#
# Only when there is no address: on the overwhelming majority of machines the
# network came up long ago and this does nothing.
if [ -z "$(ip -4 addr show scope global 2>/dev/null | grep -m1 'inet ')" ] \
   && [ -d /sysroot/usr/lib/kernel/lib/firmware ]; then
    echo "No address yet - retrying with the full firmware set"
    mount --bind /sysroot/usr/lib/kernel/lib/firmware /lib/firmware 2>/dev/null || true
    for ma in /sys/bus/*/devices/*/modalias; do
        [ -f "$ma" ] || continue
        modprobe -q "$(cat "$ma")" 2>/dev/null || true
    done
    for dev in /sys/class/net/*; do
        n=$(basename "$dev"); [ "$n" = "lo" ] && continue
        ip link set "$n" up 2>/dev/null
        udhcpc -i "$n" -O mtu -s /usr/share/udhcpc/default.script -q -n -t 5 ${DHCP_HOST_ARGS:-} >/dev/null 2>&1 && break
    done
    stamp "network retried: $(ip -4 addr show scope global 2>/dev/null | grep -m1 'inet ' | awk '{print $2}')"
fi

# --- BEGIN network handoff (covered by tests/initramfs-root-ro.sh)
# What the initramfs learned about the network, handed to the root that will
# use it. Nothing after switch_root runs a DHCP client, so a node whose
# resolver was configured here and not carried over resolves nothing.
#
# Into /run, never through the root (stormcos#470): /run becomes the root's
# at switch_root, and a stormcos golden's /etc/hostname and /etc/resolv.conf
# are links to /run/hostname and /run/resolv.conf. Written there directly: a
# copy through a link that does not resolve yet writes nothing (busybox cp).
# A read-write root whose files are not links (an older golden, the iSCSI
# root) gets them in /etc as before.
_nh_run="${STORM_RUN:-/run}"
_nh_root="${STORM_SYSROOT:-/sysroot}"
_nh_resolv="${STORM_RESOLV:-/etc/resolv.conf}"
mkdir -p "$_nh_run" 2>/dev/null
if [ -n "$NODE_NAME" ]; then
    echo "$NODE_NAME" > "$_nh_run/hostname" 2>/dev/null || echo "  WARNING: $_nh_run/hostname not written"
fi
if [ -s "$_nh_resolv" ]; then
    cat "$_nh_resolv" > "$_nh_run/resolv.conf" 2>/dev/null || echo "  WARNING: $_nh_run/resolv.conf not written"
fi
if [ -z "${ROOT_RO:-}" ] && [ -d "$_nh_root/etc" ]; then
    if [ -n "$NODE_NAME" ] && [ ! -L "$_nh_root/etc/hostname" ]; then
        echo "$NODE_NAME" > "$_nh_root/etc/hostname" 2>/dev/null || true
    fi
    if [ -s "$_nh_resolv" ] && [ ! -L "$_nh_root/etc/resolv.conf" ]; then
        cat "$_nh_resolv" > "$_nh_root/etc/resolv.conf" 2>/dev/null || true
    fi
fi
# --- END network handoff

# The engine serves the install's page and record from here (#616): said
# while /run is still this root's (after the move below it is not).
progress stage switch_root done "the node's engine serves this page from here" 2>/dev/null
# The screen follows into the node's root (#638), told while /run and /sysroot
# are both still where it can see them.
screen_switch_root

# Move virtual filesystems
mount --move /proc /sysroot/proc
mount --move /sys /sysroot/sys
mount --move /dev /sysroot/dev
# Every lease is in its file before stormpump looks for them (#450, #545).
command -v path_nics_join >/dev/null 2>&1 && path_nics_join

# Carry /run (holds the overlay lower/upper mounts) into the new root
mkdir -p /sysroot/run
mount --move /run /sysroot/run 2>/dev/null || true

# Stop udev before handing over.
#
# **A udevd started here keeps running across switch_root**, against a root
# that is about to disappear, with rules and helpers that are about to go with
# it. It sits harmless for exactly as long as nothing generates a uevent — and
# then the first kernel module loaded on the real root produced 14,000
# udev-workers and OOM-killed the node at 16 seconds. The failure looks like
# whatever ran last, not like the initramfs that left this behind.
#
# Every distribution's initramfs stops udev before switch_root. This one did
# not, and could not: udevadm was unusable, so even `udevadm control --exit`
# was unavailable. Both doors are tried, because the point is that udevd does
# not survive this line.
if udevadm --version >/dev/null 2>&1; then
    udevadm control --exit 2>/dev/null || true
fi
for _p in $(pidof systemd-udevd udevd 2>/dev/null); do
    kill "$_p" 2>/dev/null || true
done

# The engine watches drives from here on (#593).
hotplug_stop

# What is left of the boot's log goes out before the hand-over (#477).
logcast_stop
install_status_stop
power_button_stop

# The init that follows gets /dev/console, as it always did; the fan-out goes
# on for as long as the engine writes to it.
console_restore

# switch_root — PID 1 becomes /sbin/init, stormblock continues in background
exec switch_root /sysroot /sbin/init
INITSCRIPT
chmod +x "$INITRD_DIR/init"

# CPU microcode, as an early uncompressed cpio ahead of the real one.
#
# The kernel applies microcode before it brings up the other CPUs, and the
# only way to hand it any that early is a plain cpio prepended to the
# initramfs holding `kernel/x86/microcode/{GenuineIntel,AuthenticAMD}.bin`.
# It must be uncompressed and it must be first; the kernel consumes it and
# hands the remainder to the real initramfs, so nothing else changes.
#
# Without it a node runs whatever its BIOS shipped, for the life of the
# machine. The R230 this was written for reported:
#
#   x86/CPU: Running old microcode        (BIOS 2.4.3, 31 Jan 2018)
#   MDS/TAA/SRBDS/MMIO Stale Data/GDS: Vulnerable ... no microcode
#
# — five mitigations the CPU cannot apply, every one of them shipped after
# that BIOS. Updating firmware fixes one machine once; this fixes every node
# that boots the image, and versions the microcode with the image.
#
# Absent on the build host it is skipped with a warning rather than failing:
# an image without microcode still boots, and a build that stops because a
# firmware package is missing helps nobody.
UCODE_DIR="$INITRD_DIR.ucode"
rm -rf "$UCODE_DIR"
mkdir -p "$UCODE_DIR/kernel/x86/microcode"
UCODE_FOUND=""
# --- BEGIN no foreign binaries (covered by tests/initramfs-arch.sh)
# Nothing in the image is another architecture's, whatever a path above did
# (#514): a symlink out of the package set copies this host's file, and a
# program of the wrong architecture fails on the machine as "not found".
# Firmware is not the kernel's to run and the modules are checked above.
foreign_elfs() { # image-root e_machine -> the paths of ELFs for another machine
    find "$1" -type f ! -path '*/lib/firmware/*' ! -name '*.ko*' | while IFS= read -r _f; do
        _m=$(elf_machine "$_f")
        [ -z "$_m" ] || [ "$_m" = "$2" ] || echo "$_f"
    done
}
# --- END no foreign binaries
_foreign=$(foreign_elfs "$INITRD_DIR" "$TARGET_MACHINE")
if [ -n "$_foreign" ]; then
    echo "ERROR: not $TARGET_ARCH, in a $TARGET_ARCH image:"
    echo "$_foreign" | sed "s|^$INITRD_DIR|  |"
    exit 1
fi
if [ "$TARGET_ARCH" != x86_64 ]; then
    # x86's microcode loader is what reads that early cpio. An arm64 kernel has
    # none, and a host's Intel blobs have no business on the machine.
    :
elif ls /lib/firmware/intel-ucode/* >/dev/null 2>&1; then
    # Every file concatenated: the kernel walks the blob and picks the one
    # matching this CPU's family/model/stepping, so one image serves any of
    # them. It is ~5 MB, and it is not compressed on purpose.
    cat /lib/firmware/intel-ucode/* > "$UCODE_DIR/kernel/x86/microcode/GenuineIntel.bin"
    UCODE_FOUND="$UCODE_FOUND Intel($(ls /lib/firmware/intel-ucode | wc -l) revisions)"
fi
if [ "$TARGET_ARCH" = x86_64 ] && ls /lib/firmware/amd-ucode/*.bin >/dev/null 2>&1; then
    cat /lib/firmware/amd-ucode/*.bin > "$UCODE_DIR/kernel/x86/microcode/AuthenticAMD.bin"
    UCODE_FOUND="$UCODE_FOUND AMD"
fi

echo ""
echo "Building cpio archive..."
if [ -n "$UCODE_FOUND" ]; then
    echo "  early microcode:$UCODE_FOUND"
    ( cd "$UCODE_DIR" && find . | cpio -o -H newc --quiet 2>/dev/null ) > "$OUTPUT"
elif [ "$TARGET_ARCH" = x86_64 ]; then
    echo "  WARNING: no CPU microcode on this build host — nodes will run whatever"
    echo "           their BIOS shipped. Install microcode_ctl and amd-ucode-firmware."
    : > "$OUTPUT"
else
    : > "$OUTPUT"
fi
cd "$INITRD_DIR"
find . | cpio -o -H newc --quiet 2>/dev/null | zstd -19 -T0 >> "$OUTPUT"
rm -rf "$UCODE_DIR"

echo ""
echo "Built: $OUTPUT"
echo "  Size: $(du -h "$OUTPUT" | cut -f1)"
echo ""
echo "Contents:"
echo "  /init                      — LinuxBoot init script"
if ls "$INITRD_DIR/etc/stormblock/boot.d/"* >/dev/null 2>&1; then
    for h in "$INITRD_DIR/etc/stormblock/boot.d/"*; do
        echo "  /etc/stormblock/boot.d/$(basename "$h") — boot hook, asked before the local-slab probe"
    done
else
    echo "  /etc/stormblock/boot.d/    — empty: no boot hook, the local-slab probe decides"
fi
echo "  /usr/sbin/stormblock       — $(du -h "$INITRD_DIR/usr/sbin/stormblock" | cut -f1) static binary"
echo "  /bin/busybox               — $(du -h "$INITRD_DIR/bin/busybox" | cut -f1) shell + tools"
if ls "$INITRD_DIR/lib/modules/"*ublk_drv* >/dev/null 2>&1; then
    echo "  /lib/modules/*ublk_drv*    — kernel module"
fi
echo ""
echo "Boot kernel cmdline:"
echo "  iSCSI: rd.stormblock.portal=<ip> rd.stormblock.iqn=<iqn> rd.stormblock.layout=esp:256M,boot:512M,root:7G,swap:1G,home:rest"
echo "  netboot: root=/dev/ublkb0   — both parameters below are optional:"
echo "           rd.stormblock.boothost=<url>  overrides the firmware's StormBootEngine, DHCP option 17, then boothost on 9089 and 9090 (rd.stormblock.bootport=<one port>)"
echo "           [rd.stormblock.discover=on]   also ask the network (multicast), last (#104)"
echo "           the name: the firmware's StormBootTag EFI variable (stormbootx), else"
echo "           rd.stormblock.tag=<tag>, else the SMBIOS serial/UUID - a guess, which"
echo "           installs over no disk carrying a slab unless rd.stormblock.trust-smbios=1"
echo "           [rd.stormblock.hostnqn=<nqn>]  — the name firmware presented, echoed on every connect"
echo "           [rd.stormblock.diskless=1]      — run from the appliance on purpose (otherwise a boot that takes no local drive stops, #427)"
echo "           — claims boothost/<tag> and uses the namespace it names as the slab"
echo "  local: root=/dev/ublkb0 rd.stormblock.slab=<dev-or-file-or-nvme-tcp://...> [rd.stormblock.meta=<dir>] [stormblock.volume=<uuid-or-name>]"
echo "         [rd.stormblock.derived=<disposable-volume>,...] — verify and reseed clones against their sealed goldens before export"
echo "         — a hook in /etc/stormblock/boot.d may answer this instead: see docs/boot-hooks.md,"
echo "           and BOOT_HOOKS=\"/path/to/hook ...\" to install one into this image"
echo "         [rd.stormblock.overlay=tmpfs[:SIZE]|<blockdev>]  — writable overlay over a read-only (erofs) root"
echo "         [rd.stormblock.mount=<vol>:<path>,...]  — export and MOUNT these into the real root"
echo "                 for a PID 1 that is not systemd (stormpump reads directories, not fstab)"
