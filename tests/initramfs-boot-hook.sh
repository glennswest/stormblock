#!/bin/sh
# The initramfs boot hook: what /init does with what a hook says (#109).
#
# The hook answers three questions the local-slab probe cannot — the slab may
# be on a disk the cmdline does not name, a slab is not the same as a bootable
# disk, and nothing in a superblock says whose disk it is — so it runs first
# and /init honours it. This pins the honouring.
#
# The sharpest case here is the one that looks like paperwork: a hook's stdout
# is `KEY='value'` lines, and /init is PID 1. Hand that to `eval` and a stray
# log line becomes a command run as root before there is a system to run it
# on. So the test installs a hook that prints one and checks it did not run.
#
# Runs the real code: the block is extracted from the init script this repo
# generates, between its two marker comments, so the test cannot drift from
# what ships.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
GEN="$HERE/../scripts/build-stormblock-initramfs.sh"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

sed -n '/# --- BEGIN boot hook/,/# --- END boot hook/p' "$GEN" > "$WORK/hook.sh"
[ -s "$WORK/hook.sh" ] || { echo "FAIL: could not extract the boot hook block"; exit 1; }
# The node's two drives (#402) first: the probe and the survey both ask.
sed -n '/# --- BEGIN node halves/,/# --- END node halves/p' "$GEN" > "$WORK/halves.sh"
[ -s "$WORK/halves.sh" ] || { echo "FAIL: could not extract the node halves block"; exit 1; }
cp "$WORK/halves.sh" "$WORK/probe.sh"
# A test's own look between tries of the data half wait (#775), over the
# block's: sourced after the halves, before the probe runs.
echo '[ -n "${RESCAN_OVERRIDE:-}" ] && . "$RESCAN_OVERRIDE"' >> "$WORK/probe.sh"
sed -n '/# --- BEGIN local-slab probe/,/# --- END local-slab probe/p' "$GEN" >> "$WORK/probe.sh"
[ -s "$WORK/probe.sh" ] || { echo "FAIL: could not extract the local-slab probe"; exit 1; }
sed -n '/# --- BEGIN hook takeable/,/# --- END hook takeable/p' "$GEN" > "$WORK/takeable.sh"
[ -s "$WORK/takeable.sh" ] || { echo "FAIL: could not extract the takeable block"; exit 1; }
# The shelves (#347) first: the survey decides by a shelf's position.
cp "$WORK/halves.sh" "$WORK/survey.sh"
sed -n '/# --- BEGIN shelves/,/# --- END shelves/p' "$GEN" >> "$WORK/survey.sh"
sed -n '/# --- BEGIN assimilate survey/,/# --- END assimilate survey/p' "$GEN" >> "$WORK/survey.sh"
sed -n '/# --- BEGIN system drive/,/# --- END system drive/p' "$GEN" >> "$WORK/survey.sh"
grep -q 'END system drive' "$WORK/survey.sh" || { echo "FAIL: could not extract the system drive block"; exit 1; }
[ -s "$WORK/survey.sh" ] || { echo "FAIL: could not extract the assimilate survey"; exit 1; }
sed -n '/# --- BEGIN boothost claim/,/# --- END boothost claim/p' "$GEN" > "$WORK/claim.sh"
[ -s "$WORK/claim.sh" ] || { echo "FAIL: could not extract the boothost claim"; exit 1; }
# The install-config and the diagnostic mode (#629): read before the probe.
sed -n '/# --- BEGIN install config read/,/# --- END install config read/p' "$GEN" > "$WORK/diag.sh"
sed -n '/# --- BEGIN diagnostic mode/,/# --- END diagnostic mode/p' "$GEN" >> "$WORK/diag.sh"
grep -q 'END diagnostic mode' "$WORK/diag.sh" || { echo "FAIL: could not extract the diagnostic mode block"; exit 1; }
sed -n '/# --- BEGIN boot identity/,/# --- END boot identity/p' "$GEN" > "$WORK/identity.sh"
[ -s "$WORK/identity.sh" ] || { echo "FAIL: could not extract the boot identity block"; exit 1; }
GUID=$(sed -n 's/^STORMBOOT_GUID="\(.*\)"$/\1/p' "$WORK/identity.sh")
[ -n "$GUID" ] || { echo "FAIL: no STORMBOOT_GUID in the boot identity block"; exit 1; }

# A fake SMBIOS: the MicroCloud chassis serial every X9 blade reports.
DMI="$WORK/dmi"; mkdir -p "$DMI"
echo "S11075924402016" > "$DMI/product_serial"
echo "00000000-0000-0000-0000-0cc47a000008" > "$DMI/product_uuid"
NOVARS="$WORK/efivars.none"; mkdir -p "$NOVARS"

fail=0
check() { # name expected actual
    if [ "$2" = "$3" ]; then
        echo "  ok    $1"
    else
        echo "  FAIL  $1: expected '$2', got '$3'"
        # SURVEY_DEBUG=1: the survey's own words for the first failure.
        if [ -n "${SURVEY_DEBUG:-}" ] && [ "$fail" = 0 ]; then
            for _l in "$WORK/msurvey.log" "$WORK/survey.log"; do
                [ -s "$_l" ] && { echo "  --- $_l"; tail -40 "$_l" | sed 's/^/  | /'; }
            done
        fi
        fail=1
    fi
}

hooks_dir() { # name -> a fresh, empty hook directory
    d="$WORK/hooks.$1"
    rm -rf "$d"; mkdir -p "$d"
    echo "$d"
}

install_hook() { # dir name body...
    d=$1; n=$2; shift 2
    printf '#!/bin/sh\n%s\n' "$*" > "$d/$n"
    chmod +x "$d/$n"
}

# Sources the shipped block and reports what it decided:
#   <HOOK_DECIDED>|<SLAB>|<VOLUME>
decide() { # hooks-dir [initial SLAB] [initial VOLUME] [legacy hook path]
    (
        set +e
        STORM_BOOT_HOOK_DIR="$1"
        STORM_BOOT_HOOK_LEGACY="${4:-$WORK/no-such-legacy-hook}"
        export STORM_BOOT_HOOK_DIR STORM_BOOT_HOOK_LEGACY
        SLAB="${2:-}"
        VOLUME="${3:-}"
        . "$WORK/hook.sh" >/dev/null 2>&1
        echo "${HOOK_DECIDED:-}|$SLAB|$VOLUME"
    )
}

# A device that is really there, since a hook naming one that is not must be
# ignored rather than believed.
REAL="$WORK/real-slab.img"
: > "$REAL"

# The same, reporting the drive the hook offered to assimilate onto.
offered() { # hooks-dir -> HOOK_TAKEABLE
    (
        set +e
        STORM_BOOT_HOOK_DIR="$1"
        STORM_BOOT_HOOK_LEGACY="$WORK/no-such-legacy-hook"
        export STORM_BOOT_HOOK_DIR STORM_BOOT_HOOK_LEGACY
        SLAB=""
        VOLUME=""
        . "$WORK/hook.sh" >/dev/null 2>&1
        echo "${HOOK_TAKEABLE:-}"
    )
}

echo "initramfs boot hook:"

# Nothing installed: /init behaves exactly as it did before the hook existed.
d=$(hooks_dir none)
check "no hook installed leaves the cmdline slab alone" "|/dev/sda2|" \
    "$(decide "$d" /dev/sda2)"

# boot-local, with a slab that exists.
d=$(hooks_dir local)
install_hook "$d" 10-yes "printf \"ZB_ACTION='boot-local'\nZB_SLAB='$REAL'\nZB_DRIVE='/dev/sdb'\n\"; exit 0"
check "boot-local replaces the cmdline's guess" "local|$REAL|" \
    "$(decide "$d" /dev/sda2)"

# ask-appliance clears the slab, which is what sends /init to boot-claim.
d=$(hooks_dir ask)
install_hook "$d" 10-ask "printf \"ZB_ACTION='ask-appliance'\nZB_REASON='no loader entry'\n\"; exit 2"
check "ask-appliance clears the slab" "appliance||" "$(decide "$d" /dev/sda2)"

# An error is not a decision: the probe below still gets to decide.
d=$(hooks_dir err)
install_hook "$d" 10-err "printf \"ZB_ACTION='error'\nZB_REASON='cannot read /sys/block'\n\"; exit 1"
check "an erroring hook falls through to the probe" "|/dev/sda2|" \
    "$(decide "$d" /dev/sda2)"

# **Nothing the hook prints is executed.** A hook that logs to stdout by
# mistake is ignored, not run.
d=$(hooks_dir evil)
install_hook "$d" 10-chatty \
    "printf \"probing disks...\ntouch $WORK/EXECUTED\nZB_ACTION='boot-local'\nZB_SLAB='$REAL'\n\"; exit 0"
got=$(decide "$d" /dev/sda2)
check "a stray line on stdout is not executed by PID 1" "no" \
    "$([ -e "$WORK/EXECUTED" ] && echo yes || echo no)"
check "and the assignments around it are still read" "local|$REAL|" "$got"

# A hook that says boot-local and names nothing, or names a device that is not
# on this machine, is ignored — believing it would trade the appliance
# fallback for a drop to an initramfs shell.
d=$(hooks_dir noslab)
install_hook "$d" 10-empty "printf \"ZB_ACTION='boot-local'\n\"; exit 0"
check "boot-local with no slab is ignored" "|/dev/sda2|" "$(decide "$d" /dev/sda2)"

d=$(hooks_dir ghost)
install_hook "$d" 10-ghost "printf \"ZB_ACTION='boot-local'\nZB_SLAB='$WORK/not-here'\n\"; exit 0"
check "boot-local naming a device that is not here is ignored" "|/dev/sda2|" \
    "$(decide "$d" /dev/sda2)"

# An exit code and an action that disagree: the code is not enough on its own.
d=$(hooks_dir liar)
install_hook "$d" 10-liar "printf \"ZB_ACTION='ask-appliance'\nZB_SLAB='$REAL'\n\"; exit 0"
check "exit 0 claiming ask-appliance is ignored" "|/dev/sda2|" "$(decide "$d" /dev/sda2)"

# A remote slab is a URI, never a path, and must not be tested for existence.
d=$(hooks_dir remote)
install_hook "$d" 10-remote \
    "printf \"ZB_ACTION='boot-local'\nZB_SLAB='nvme-tcp://10.0.0.1:4420/nqn.x?nsid=1'\n\"; exit 0"
check "a fabric URI is taken as it stands" "local|nvme-tcp://10.0.0.1:4420/nqn.x?nsid=1|" \
    "$(decide "$d")"

# Order, and stopping at the first decision.
d=$(hooks_dir order)
install_hook "$d" 10-err "printf \"ZB_ACTION='error'\nZB_REASON='not my problem'\n\"; exit 1"
install_hook "$d" 20-yes "printf \"ZB_ACTION='boot-local'\nZB_SLAB='$REAL'\n\"; exit 0"
install_hook "$d" 30-ask "printf \"ZB_ACTION='ask-appliance'\n\"; exit 2"
check "runs in order, past an error, and stops at the first decision" "local|$REAL|" \
    "$(decide "$d" /dev/sda2)"

# A file that is not executable is not a hook.
d=$(hooks_dir notexec)
install_hook "$d" 10-yes "printf \"ZB_ACTION='boot-local'\nZB_SLAB='$REAL'\n\"; exit 0"
chmod -x "$d/10-yes"
check "a non-executable file in boot.d is skipped" "|/dev/sda2|" "$(decide "$d" /dev/sda2)"

# /sbin/zeroboot is tried last, so the hook that exists today works with
# nothing installed in boot.d.
d=$(hooks_dir legacyempty)
legacy="$WORK/zeroboot"
cat > "$legacy" <<LEGACY
#!/bin/sh
echo "ZB_ACTION='boot-local'"
echo "ZB_SLAB='$REAL'"
exit 0
LEGACY
chmod +x "$legacy"
check "the legacy /sbin/zeroboot path is tried" "local|$REAL|" \
    "$(decide "$d" /dev/sda2 "" "$legacy")"

# The hook says where; the cmdline says which. An operator who named a volume
# keeps it.
d=$(hooks_dir vol)
install_hook "$d" 10-vol \
    "printf \"ZB_ACTION='boot-local'\nZB_SLAB='$REAL'\nZB_VOLUME='stormpump'\n\"; exit 0"
check "the hook names the boot volume when nothing else did" "local|$REAL|stormpump" \
    "$(decide "$d")"
check "and the cmdline's volume wins when there is one" "local|$REAL|myroot" \
    "$(decide "$d" "" myroot)"

# A drive to assimilate onto travels with either decision (#109). In practice
# it comes with ask-appliance: a node with nothing of its own boots from the
# appliance and takes the blank drive on the way, which is one boot, not two.
d=$(hooks_dir offer)
install_hook "$d" 10-offer \
    "printf \"ZB_ACTION='ask-appliance'\nZB_REASON='nothing of ours here yet'\nZB_TAKEABLE='/dev/sdb'\n\"; exit 2"
check "ask-appliance can still name a drive to take" "/dev/sdb" "$(offered "$d")"

d=$(hooks_dir offer2)
install_hook "$d" 10-offer \
    "printf \"ZB_ACTION='boot-local'\nZB_SLAB='$REAL'\nZB_TAKEABLE='/dev/sdb'\n\"; exit 0"
check "and so can boot-local" "/dev/sdb" "$(offered "$d")"

# A hook that failed is not a hook that offered.
d=$(hooks_dir offer3)
install_hook "$d" 10-offer \
    "printf \"ZB_ACTION='error'\nZB_REASON='could not read /sys/block'\nZB_TAKEABLE='/dev/sdb'\n\"; exit 1"
check "an erroring hook offers nothing" "" "$(offered "$d")"

# ---------------------------------------------------------------------------
# The probe the hook runs ahead of: what /init does when no hook decided.
# ---------------------------------------------------------------------------

# A stub `stormblock`, so the probe can be driven without a slab or a kernel.
# `slab list` answers from the file's first line, `slab volumes` from the rest.
STUB="$WORK/stormblock"
cat > "$STUB" <<'STUBEOF'
#!/bin/sh
# $1 = slab, $2 = list|volumes|holds, $3 = device; or $1 = boot-claim
if [ "$1" = boot-claim ]; then
    # forge's install-config for this host, staged by the claim (#459, #629).
    [ -n "${STUB_CLAIM_CONFIG:-}" ] && cp "$STUB_CLAIM_CONFIG" "$STORM_RUN/install-config.forge.yaml"
    [ -n "${STUB_CLAIM:-}" ] && echo "$STUB_CLAIM"
    exit 0
fi
answers="$STUB_ANSWERS/$(basename "$3")"
case "$2" in
list)    sed -n '1p' "$answers" 2>/dev/null ;;
volumes) shift 2; for d in "$@"; do sed -n '2,$p' "$STUB_ANSWERS/$(basename "$d")" 2>/dev/null; done ;;
holds)   echo "$*" > "$STUB_ANSWERS/holds.args"; echo "holds? (stub)"; exit "${STUB_HOLDS:-2}" ;;
# `slab partner` (#402): the drive named in <device>.partner, else none.
# <device>.partner-gone (#775): the slab its records name, on no drive here.
partner) if [ ! -s "$answers.partner" ]; then
             [ -s "$answers.partner-gone" ] && echo "$3: its partner (slab $(cat "$answers.partner-gone")) is on no drive here"
             exit 1
         fi
         cat "$answers.partner" ;;
# `slab moved` (#350): the drive named in <device>.moved, else not moved (1).
moved)   [ -s "$answers.moved" ] || { echo "$3: the system did not move off it"; exit 1; }; cat "$answers.moved" ;;
esac
exit 0
STUBEOF
chmod +x "$STUB"

answer_for() { # device-basename first-line rest...
    mkdir -p "$WORK/answers"
    f="$WORK/answers/$1"; shift
    printf '%s\n' "$@" > "$f"
}

probe() { # slab-path [VOLUME] [META] -> the SLAB the probe leaves behind
    (
        set +e
        STORM_STORMBLOCK="$STUB"
        STUB_ANSWERS="$WORK/answers"
        export STORM_STORMBLOCK STUB_ANSWERS
        HOOK_DECIDED=""
        SLAB="$1"
        VOLUME="${2:-}"
        META="${3:-}"
        MOUNTS_CMDLINE="${MOUNTS_T:-}"
        MOUNTS="${MOUNTS_T:-}"
        BOOTHOST="http://boothost:9090"
        # GUESS=1: nothing handed a name down, so SMBIOS is read (#249).
        if [ -n "${GUESS:-}" ]; then BOOTTAG=""; HOSTNQN=""; else BOOTTAG="TESTTAG"; HOSTNQN="nqn.test"; fi
        BOOTTAG_FROM=""; TRUST_SMBIOS="${TRUST:-}"
        STORM_EFIVARS="$NOVARS"; STORM_DMI="$DMI"
        STORM_INSTALL_TICKET="${TICKET:-$WORK/no-ticket}"; export STORM_INSTALL_TICKET
        STORM_BOOT_OVERRIDE="${OVR:-$WORK/no-override}"; export STORM_BOOT_OVERRIDE
        ASSIMILATE="${ASSIM:-${ASSIMILATE:-}}"
        STORAGE_SERVE_PID="${SERVED_T:-}"
        [ -n "${HOOK_T:-}" ] && HOOK_DECIDED=1
        STORM_RUN="$WORK/run.probe"; rm -rf "$STORM_RUN"; mkdir -p "$STORM_RUN"; export STORM_RUN
        [ -n "${MEDIA_CONFIG:-}" ] && cp "$MEDIA_CONFIG" "$STORM_RUN/install-config.forge.yaml"
        storage_unserve() { [ -n "${STORAGE_SERVE_PID:-}" ] || return 0; echo "unserved: $*" >> "$STORM_RUN/unserve"; }
        . "$WORK/identity.sh" >/dev/null 2>&1
        . "$WORK/diag.sh" >/dev/null 2>&1
        . "$WORK/claim.sh" >/dev/null 2>&1
        DATA_WAIT="${DATA_WAIT_T:-0}"; DATA_WAIT_STEP=0
        RESCAN_OVERRIDE="$WORK/rescan.sh"
        . "$WORK/probe.sh" > "$WORK/probe.out" 2>&1
        if [ -n "${SHOW_DIAG:-}" ]; then
            echo "$SLAB|$(cat "$STORM_RUN/mode" 2>/dev/null)|$([ -s "$STORM_RUN/unserve" ] && echo unserved)"
            return
        fi
        if [ -n "${SHOW_STOP:-}" ]; then
            echo "$SLAB|${PARTNER:-}|${DATA_HALF_STOP:-}|${PROBE_STOP:-}"
            return
        fi
        if [ -n "${SHOW_HANDED:-}" ]; then
            # What boot-local is handed for finishing a flow-over (#259).
            echo "${STORMBLOCK_BOOT_TAG:-}|${STORMBLOCK_RESUME_SOURCE:-}"
        else
            echo "$SLAB${INSTALL_OVER:+|$INSTALL_OVER}"
        fi
    )
}

# The drive that comes late (#775): the partner answer appears on the
# second look.
cat > "$WORK/rescan.sh" <<'RESCAN'
data_half_rescan() {
    [ -n "${LATE_T:-}" ] || return 0
    _n=$(cat "$STUB_ANSWERS/late.n" 2>/dev/null || echo 0); _n=$((_n + 1)); echo "$_n" > "$STUB_ANSWERS/late.n"
    [ "$_n" -ge 2 ] && echo "$LATE_T" > "$STUB_ANSWERS/ssd.partner"
    return 0
}
RESCAN

echo "local-slab probe:"

# The partition case, which is what a loader entry names. Before #108 this
# ran `image inspect`, which wants a GPT and fails on a partition — so a node
# whose cmdline named /dev/sda2 asked the appliance every boot, however good
# its disk was.
part="$WORK/sda2"; : > "$part"
answer_for sda2 "$part: slab 88d5da3f-1111-2222-3333-444455556666" \
    "$part: volume stormpump (2.1 GB, 540 slots) 9f1c0000-0000-0000-0000-000000000001"
check "a partition holding the boot volume is kept" "$part" "$(probe "$part")"

# The volume can be named by uuid as well as by name.
check "the boot volume may be named by uuid" "$part" \
    "$(probe "$part" 9f1c0000-0000-0000-0000-000000000001)"

# A slab formatted and never filled: the failure #108 was filed for. It passes
# `slab list` and boots nothing.
empty="$WORK/sdb2"; : > "$empty"
answer_for sdb2 "$empty: slab 77770000-1111-2222-3333-444455556666" \
    "$empty: slab 77770000-1111-2222-3333-444455556666 holds no volumes"
check "a slab with no volumes sends the node to the appliance" "" "$(probe "$empty")"

# A slab holding somebody else's volumes is not this node's boot disk.
other="$WORK/sdc2"; : > "$other"
answer_for sdc2 "$other: slab 66660000-1111-2222-3333-444455556666" \
    "$other: volume something-else (8.4 GB, 2100 slots) 9f1c0000-0000-0000-0000-000000000002"
check "a slab without the named volume goes to the appliance" "" "$(probe "$other")"

# Cannot answer is not the same as answering no. A slab that keeps no metadata
# is trusted only when the cmdline says where the records are instead.
nometa="$WORK/sdd2"; : > "$nometa"
answer_for sdd2 "$nometa: slab 55550000-1111-2222-3333-444455556666" \
    "$nometa: slab 55550000-1111-2222-3333-444455556666 keeps no volume metadata"
check "a slab that cannot answer, with rd.stormblock.meta=, is kept" "$nometa" \
    "$(probe "$nometa" "" /var/lib/stormblock)"
check "and without one, the appliance decides" "" "$(probe "$nometa")"

# Not a slab at all, and not there at all.
notslab="$WORK/sde2"; : > "$notslab"
answer_for sde2 "$notslab: not a slab (bad slab magic)"
check "a device that is not a slab goes to the appliance" "" "$(probe "$notslab")"
check "a device that is not on this machine goes to the appliance" "" \
    "$(probe "$WORK/not-here")"

# A fabric URI is not probed at all: there is no local device to ask about.
check "a remote slab is left alone" "nvme-tcp://10.0.0.1:4420/nqn.x" \
    "$(probe nvme-tcp://10.0.0.1:4420/nqn.x)"

# A bootable local disk and a release (#236). Without a boot intent a netboot
# says nothing about install vs reboot; the release does.
URI="nvme-tcp://10.0.0.1:4420/nqn.x:boothost-TESTTAG?nsid=1"
check "no image from the appliance: the local disk boots" "$part" \
    "$(STUB_CLAIM="" STUB_HOLDS=1 probe "$part")"
check "the disk holds the assigned release: a reboot, the disk boots" "$part" \
    "$(STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
check "a release the disk does not hold: an install, over this disk" "$URI|$part" \
    "$(STUB_CLAIM="$URI" STUB_HOLDS=1 probe "$part")"
check "the same release, its flow-over cut short: the disk boots (#258)" "$part" \
    "$(STUB_CLAIM="$URI" STUB_HOLDS=3 probe "$part")"
check "cannot tell which release: the disk boots as before" "$part" \
    "$(STUB_CLAIM="$URI" STUB_HOLDS=2 probe "$part")"
# #259: the engine finishes the flow-over as this machine, from the clone the
# probe just compared - never by a second claim under the SMBIOS serial.
check "cut short: boot-local is handed the name and the clone just claimed" "TESTTAG|$URI" \
    "$(SHOW_HANDED=1 STUB_CLAIM="$URI" STUB_HOLDS=3 probe "$part")"
check "held: the name is handed down, no clone to resume from" "TESTTAG|" \
    "$(SHOW_HANDED=1 STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
TICKET="$WORK/install.json"; echo '{}' > "$TICKET"
check "an install the appliance asked for installs whatever the disk holds" "$URI|$part" \
    "$(STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
TICKET=""
check "assimilate=off: the disk boots and nothing is asked" "$part" \
    "$(ASSIMILATE=off STUB_CLAIM="$URI" STUB_HOLDS=1 probe "$part")"
# #249: a name guessed from SMBIOS may be another machine's, and so may the
# release it claimed. The disk boots; nothing is installed over it.
check "a guessed name's release the disk does not hold: the disk boots" "$part" \
    "$(GUESS=1 STUB_CLAIM="$URI" STUB_HOLDS=1 probe "$part")"
TICKET="$WORK/install.json"; echo '{}' > "$TICKET"
check "a guessed name's install ticket: the disk boots" "$part" \
    "$(GUESS=1 STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
TICKET=""
check "rd.stormblock.trust-smbios=1: a guess installs as before" "$URI|$part" \
    "$(GUESS=1 TRUST=1 STUB_CLAIM="$URI" STUB_HOLDS=1 probe "$part")"
# #354: a boot override (stormipmi's, read by forge, written by boot-claim).
echo local > "$WORK/override"
check "override local: a release the disk does not hold, and the disk boots" "$part" \
    "$(OVR="$WORK/override" STUB_CLAIM="$URI" STUB_HOLDS=1 probe "$part")"
TICKET="$WORK/install.json"; echo '{}' > "$TICKET"
check "override local wins over an install ticket" "$part" \
    "$(OVR="$WORK/override" STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
TICKET=""
echo recovery > "$WORK/override"
check "override recovery: the claimed image boots, nothing installed over the disk" "$URI" \
    "$(OVR="$WORK/override" STUB_CLAIM="$URI" STUB_HOLDS=1 probe "$part")"

# #629: the diagnostic boot. forge's install-config, staged by the claim,
# says `mode: diagnostic`: the claimed image boots whatever the disk holds,
# the node-data set is let go, the mode is handed to the node.
printf 'pullSecret: x\nmode: diagnostic   # drive tests\nstorage:\n  drives: all\n' > "$WORK/diag.yaml"
check "diagnostic (forge's install-config): the claimed image boots, the disk is not touched" "$URI|diagnostic|unserved" \
    "$(SHOW_DIAG=1 SERVED_T=1 STUB_CLAIM_CONFIG="$WORK/diag.yaml" STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
TICKET="$WORK/install.json"; echo '{}' > "$TICKET"
check "diagnostic wins over an install ticket" "$URI|diagnostic|unserved" \
    "$(SHOW_DIAG=1 SERVED_T=1 STUB_CLAIM_CONFIG="$WORK/diag.yaml" STUB_CLAIM="$URI" STUB_HOLDS=1 probe "$part")"
check "the ticket set aside" "gone|kept" "$([ -e "$TICKET" ] && echo there || echo gone)|$([ -e "$TICKET.diagnostic" ] && echo kept)"
rm -f "$TICKET.diagnostic"; TICKET=""
echo local > "$WORK/override"
check "diagnostic wins over an override local" "$URI|diagnostic|unserved" \
    "$(SHOW_DIAG=1 SERVED_T=1 OVR="$WORK/override" STUB_CLAIM_CONFIG="$WORK/diag.yaml" STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
check "diagnostic known before the probe (the media's): a hook's local decision does not stop the claim" "$URI|diagnostic|" \
    "$(SHOW_DIAG=1 HOOK_T=1 MEDIA_CONFIG="$WORK/diag.yaml" STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
check "diagnostic known before the probe: rd.stormblock.assimilate=off does not stop the claim" "$URI|diagnostic|" \
    "$(SHOW_DIAG=1 ASSIM=off MEDIA_CONFIG="$WORK/diag.yaml" STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
printf 'mode: install\n' > "$WORK/diag-install.yaml"
check "mode: install is an ordinary boot" "$part||" \
    "$(SHOW_DIAG=1 SERVED_T=1 STUB_CLAIM_CONFIG="$WORK/diag-install.yaml" STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
printf "mode: 'diagnostics'\n" > "$WORK/diag-typo.yaml"
check "a mode it does not know is taken as diagnostic, the side that writes nothing" "$URI|diagnostic|unserved" \
    "$(SHOW_DIAG=1 SERVED_T=1 STUB_CLAIM_CONFIG="$WORK/diag-typo.yaml" STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"
printf 'storage:\n  mode: diagnostic\n' > "$WORK/diag-nested.yaml"
check "only the top-level key counts" "$part||" \
    "$(SHOW_DIAG=1 SERVED_T=1 STUB_CLAIM_CONFIG="$WORK/diag-nested.yaml" STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$part")"

# #402: the node on two drives. The SSD holds the system half (the root),
# the HDD the data half; either may be the one the command line names.
ssd="$WORK/ssd"; hdd="$WORK/hdd"; : > "$ssd"; : > "$hdd"
answer_for ssd "$ssd: slab 66666666-7777-8888-9999-000000000000 (role=system, tier=hot, in stormblock)" \
    "$ssd: volume stormpump (2.1 GB, 540 slots) 9f1c0000-0000-0000-0000-000000000001"
answer_for hdd "$hdd: slab 11111111-2222-3333-4444-555555555555 (role=data, tier=hot, in stormblock-data)" \
    "$hdd: volume state (1.0 GB, 256 slots) 9f1c0000-0000-0000-0000-000000000003"
echo "$hdd" > "$WORK/answers/ssd.partner"; echo "$ssd" > "$WORK/answers/hdd.partner"
check "two drives, the system drive named: it boots" "$ssd" \
    "$(MOUNTS_T=state:/var/lib/state probe "$ssd")"
check "two drives, the data drive named: the boot goes through the system drive" "$ssd" \
    "$(MOUNTS_T=state:/var/lib/state probe "$hdd")"
rm -f "$WORK/answers/hdd.partner" "$WORK/answers/ssd.partner"
check "the data drive alone, its partner gone: the appliance decides" "" \
    "$(MOUNTS_T=state:/var/lib/state probe "$hdd")"
check "the system drive alone: a mounted data volume is missing" "" \
    "$(MOUNTS_T=state:/var/lib/state probe "$ssd")"
echo "$hdd" > "$WORK/answers/ssd.partner"; echo "$ssd" > "$WORK/answers/hdd.partner"
# #775: forge1's cold power-on. The system half names its data half, and the
# data half is on no drive here: never the appliance's image in its place
# (diskless, every kept volume a blank), never a fresh one. Waited for,
# bounded and said, then a stop by name.
rm -f "$WORK/answers/hdd.partner" "$WORK/answers/ssd.partner"
echo "11111111-2222-3333-4444-555555555555" > "$WORK/answers/ssd.partner-gone"
r=$(SHOW_STOP=1 MOUNTS_T=state:/var/lib/state probe "$ssd")
case "$r" in
*"||1|missing data half: $ssd's data half (slab 11111111-2222-3333-4444-555555555555) is on no drive here after 0s")
    check "the data half missing on a local boot: a stop by name, no appliance image" yes yes ;;
*) check "the data half missing on a local boot: a stop by name, no appliance image ($r)" yes no ;;
esac
grep -q "WAITING FOR THE DATA HALF" "$WORK/probe.out" && grep -q "MISSING DATA HALF" "$WORK/probe.out" \
    && check "  the wait and the stop are said" yes yes || check "  the wait and the stop are said" yes no
rm -f "$WORK/answers/late.n"
check "the data half late (a cold power-on's SAS drives): waited for, then booted with it" "$ssd|$hdd||" \
    "$(SHOW_STOP=1 LATE_T="$hdd" DATA_WAIT_T=30 MOUNTS_T=state:/var/lib/state probe "$ssd")"
grep -q "data half: $hdd, after" "$WORK/probe.out" && check "  its arrival is said" yes yes || check "  its arrival is said" yes no
rm -f "$WORK/answers/ssd.partner" "$WORK/answers/late.n"
printf '{"install": true}\n' > "$WORK/ticket"
r=$(SHOW_STOP=1 TICKET="$WORK/ticket" STUB_CLAIM="$URI" MOUNTS_T=state:/var/lib/state probe "$ssd")
case "$r" in *"||") check "an install asked for by the appliance goes on: it lays the data half" yes yes ;;
*) check "an install asked for by the appliance goes on ($r)" yes no ;; esac
rm -f "$WORK/answers/ssd.partner-gone" "$WORK/ticket"
echo "$hdd" > "$WORK/answers/ssd.partner"; echo "$ssd" > "$WORK/answers/hdd.partner"
check "two drives, another release: an install over the data drive" "$URI|$hdd" \
    "$(STUB_CLAIM="$URI" STUB_HOLDS=1 probe "$hdd")"
case "$(cat "$WORK/answers/holds.args" 2>/dev/null)" in
*"$ssd"*"--with $hdd"*) check "  the release asked of both drives" yes yes ;;
*) check "  the release asked of both drives: $(cat "$WORK/answers/holds.args")" yes no ;;
esac
check "two drives, the same release: the system drive boots" "$ssd" \
    "$(STUB_CLAIM="$URI" STUB_HOLDS=0 probe "$hdd")"
rm -f "$WORK/answers/hdd.partner" "$WORK/answers/ssd.partner"

# ---------------------------------------------------------------------------
# The machine's name: handed down by the firmware, or guessed (#249).
# ---------------------------------------------------------------------------

echo "boot identity:"

efivars() { # dir tag [nqn] -> a fake efivarfs with stormbootx's variables
    rm -rf "$1"; mkdir -p "$1"
    [ -n "$2" ] && printf '\006\000\000\000%s' "$2" > "$1/StormBootTag-$GUID"
    [ -n "${3:-}" ] && printf '\006\000\000\000%s' "$3" > "$1/StormBootHostNqn-$GUID"
    return 0
}

# #524: the engine the firmware reached, for the appliance discovery.
fw_engine() { # value
    (
        set +e
        rm -rf "$WORK/fe"; mkdir -p "$WORK/fe"
        printf '\006\000\000\000%s' "$1" > "$WORK/fe/StormBootEngine-$GUID"
        STORM_EFIVARS="$WORK/fe"; STORM_DMI="$DMI"; BOOTTAG=""; HOSTNQN=""; BOOTTAG_FROM=""
        . "$WORK/identity.sh" >/dev/null 2>&1
        echo "$FW_ENGINE"
    )
}
[ "$(fw_engine 192.168.8.10:9089)" = "192.168.8.10:9089" ] && echo "  ok    StormBootEngine is read" \
    || { echo "  FAIL  StormBootEngine: '$(fw_engine 192.168.8.10:9089)'"; fail=1; }
[ -z "$(fw_engine 'x/$(reboot)')" ] && echo "  ok    and what is not an address is not used" \
    || { echo "  FAIL  StormBootEngine took a value that is no address"; fail=1; }

# #804: stormbootx's syslog collector, logcast's last fallback, in
# logcast.firmware beside init.log.
fw_syslog() { # value -> what logcast.firmware holds
    (
        set +e
        rm -rf "$WORK/fs"; mkdir -p "$WORK/fs/efi" "$WORK/fs/run"
        printf '\006\000\000\000%s' "$1" > "$WORK/fs/efi/StormBootSyslog-$GUID"
        STORM_EFIVARS="$WORK/fs/efi"; STORM_DMI="$DMI"; BOOTTAG=""; HOSTNQN=""; BOOTTAG_FROM=""
        INIT_LOG="$WORK/fs/run/init.log"
        . "$WORK/identity.sh" >/dev/null 2>&1
        cat "$WORK/fs/run/logcast.firmware" 2>/dev/null
    )
}
check "StormBootSyslog is left for logcast" "stormcentral.g8.lo:5514" "$(fw_syslog stormcentral.g8.lo:5514)"
check "and what is not an address is not" "" "$(fw_syslog 'x;reboot')"

# What boothost_claim claims as: <tag>|<source>|<host NQN>|<what boot-claim was asked>
identity() { # efivars-dir [cmdline tag] [cmdline nqn]
    (
        set +e
        STORM_EFIVARS="$1"; STORM_DMI="$DMI"
        BOOTTAG="${2:-}"; HOSTNQN="${3:-}"; BOOTTAG_FROM=""; TRUST_SMBIOS=""
        BOOTHOST="http://boothost:9090"
        ASKED="$WORK/asked"; rm -f "$ASKED"
        cat > "$WORK/stormblock-claim" <<STUBEOF
#!/bin/sh
echo "\$*" > "$ASKED"
echo "nvme-tcp://10.0.0.1:4420/nqn.x?nsid=1"
STUBEOF
        chmod +x "$WORK/stormblock-claim"
        STORM_STORMBLOCK="$WORK/stormblock-claim"
        . "$WORK/identity.sh" >/dev/null 2>&1
        . "$WORK/claim.sh" >/dev/null 2>&1
        boothost_claim >/dev/null 2>&1
        [ "${STORMBLOCK_BOOT_TAG:-}" = "$BOOTTAG" ] || { echo "exported '${STORMBLOCK_BOOT_TAG:-}', not '$BOOTTAG'"; return; }
        echo "$BOOTTAG|$BOOTTAG_FROM|$HOSTNQN|$(cat "$ASKED" 2>/dev/null)"
    )
}

V="$WORK/efivars"
efivars "$V" server8 nqn.2026-09.lo.storm:host-server8
check "the firmware's name and NQN are what Linux claims and connects as" \
    "server8|firmware|nqn.2026-09.lo.storm:host-server8|boot-claim --boothost http://boothost:9090 --tag server8" \
    "$(identity "$V")"
efivars "$V" server8
check "a name without an NQN: the NQN follows the name" \
    "server8|firmware|nqn.2026-09.lo.storm:host-server8|boot-claim --boothost http://boothost:9090 --tag server8" \
    "$(identity "$V")"
check "the firmware's name wins over a different rd.stormblock.tag=" \
    "server8|firmware|nqn.2026-09.lo.storm:host-server8|boot-claim --boothost http://boothost:9090 --tag server8" \
    "$(identity "$V" server1)"
efivars "$V" server8 nqn.2026-09.lo.storm:host-server8
check "and its NQN over a different rd.stormblock.hostnqn=" \
    "server8|firmware|nqn.2026-09.lo.storm:host-server8|boot-claim --boothost http://boothost:9090 --tag server8" \
    "$(identity "$V" "" nqn.other)"
check "no variable: rd.stormblock.tag= is used, and is not a guess" \
    "flow-1|cmdline|nqn.2026-09.lo.storm:host-flow-1|boot-claim --boothost http://boothost:9090 --tag flow-1" \
    "$(identity "$NOVARS" flow-1)"
check "nothing handed down: the SMBIOS serial, marked a guess" \
    "S11075924402016|smbios|nqn.2026-09.lo.storm:host-S11075924402016|boot-claim --boothost http://boothost:9090 --tag S11075924402016" \
    "$(identity "$NOVARS")"
efivars "$V" 'server8;reboot'
check "a variable that is not a name is ignored" \
    "S11075924402016|smbios|nqn.2026-09.lo.storm:host-S11075924402016|boot-claim --boothost http://boothost:9090 --tag S11075924402016" \
    "$(identity "$V")"

# ---------------------------------------------------------------------------
# The drive a hook offers to assimilate onto (ZB_TAKEABLE).
# ---------------------------------------------------------------------------

takeable() { # HOOK_TAKEABLE LOCAL_DISK ASSIMILATE SLAB -> the LOCAL_DISK left behind
    (
        set +e
        HOOK_TAKEABLE="$1"
        LOCAL_DISK="${2:-}"
        ASSIMILATE="${3:-}"
        SLAB="${4:-}"
        . "$WORK/takeable.sh" >/dev/null 2>&1
        echo "$LOCAL_DISK"
    )
}

echo "hook takeable:"

drive="$WORK/sdb"; : > "$drive"

# The case from the issue: nothing of ours on this machine, a blank drive
# beside it, so the node boots from the appliance and assimilates on the way.
check "an offered drive becomes the flow-over target" "$drive" "$(takeable "$drive")"

# `off` is the one way an operator says no, so it has to mean no.
check "rd.stormblock.assimilate=off refuses the offer" "" "$(takeable "$drive" "" off)"

# A policy *named on the command line* is more specific than the hook: it is a
# scan the operator asked for, on this machine.
check "a drive an explicit policy chose is kept" "/dev/sdc" \
    "$(takeable "$drive" /dev/sdc any)"

# The default policy is not an instruction, and its scan can only ask whether a
# drive is one of ours. The hook read the drive, so its offer wins.
check "the hook beats the default scan's pick" "$drive" "$(takeable "$drive" /dev/sdc)"

# A policy that found nothing leaves the offer standing.
check "a policy that found nothing still takes the offer" "$drive" \
    "$(takeable "$drive" "" any)"

# Offered a drive that is not here.
check "a drive that is not on this machine is refused" "" \
    "$(takeable "$WORK/not-here" "" any)"

# Offered the drive this boot is running from — the one mistake that costs the
# node its root. `/dev/sda2` came from `/dev/sda`.
check "the boot drive is never taken as its own flow-over target" "" \
    "$(takeable /dev/sda "" any /dev/sda2)"

# No offer at all is what every boot without a hook looks like.
check "no offer changes nothing" "/dev/sdc" "$(takeable "" /dev/sdc any)"

echo "assimilate survey:"

# A fake /sys/block and a stub whose `slab list` prints a whole canned answer,
# so a drive can report both halves on two lines the way the real one does.
SVSTUB="$WORK/stormblock-survey"
cat > "$SVSTUB" <<'STUBEOF'
#!/bin/sh
# `slab holds`: the release check (#261), answered by STUB_HOLDS (2 = cannot say)
if [ "$2" = holds ]; then echo "$*" > "$SURVEY_ANSWERS/holds.args"; echo "holds? (stub)"; exit "${STUB_HOLDS:-2}"; fi
# `slab partner` (#402): <device>.partner; `slab designated`: STUB_DESIGNATED.
if [ "$2" = partner ]; then
    [ -s "$SURVEY_ANSWERS/$(basename "$3").partner" ] || exit 1
    cat "$SURVEY_ANSWERS/$(basename "$3").partner"; exit 0
fi
if [ "$2" = designated ]; then
    [ -n "${STUB_DESIGNATED:-}" ] || { echo "no system drive designated"; exit 1; }
    echo "designated (stub): $STUB_DESIGNATED"; echo "$STUB_DESIGNATED"; exit 0
fi
cat "$SURVEY_ANSWERS/$(basename "$3")" 2>/dev/null
exit 0
STUBEOF
chmod +x "$SVSTUB"

survey() { # policy slab-list-output... -> the LOCAL_DISK the survey leaves behind
    (
        set +e
        STORM_INSTALL_TICKET="${TICKET:-$WORK/no-ticket}"; export STORM_INSTALL_TICKET
        STORM_BOOT_OVERRIDE="${OVR:-$WORK/no-override}"; export STORM_BOOT_OVERRIDE
        sys="$WORK/sys"; rm -rf "$sys"; mkdir -p "$sys/sda" "$WORK/survey"
        echo 0 > "$sys/sda/removable"; echo 3907029168 > "$sys/sda/size"
        ASSIMILATE="$1"; shift
        printf '%s\n' "$@" > "$WORK/survey/sda"
        # The drive itself, for the blank check (#273): zeros.
        mkdir -p "$WORK/dev"; dd if=/dev/zero of="$WORK/dev/sda" bs=1048576 count=2 2>/dev/null
        STORM_STORMBLOCK="$SVSTUB"; STORM_SYS_BLOCK="$sys"; SURVEY_ANSWERS="$WORK/survey"
        STORM_DEV="$WORK/dev"
        export STORM_STORMBLOCK STORM_SYS_BLOCK SURVEY_ANSWERS STORM_DEV
        STORM_NO_INTENT="${NOINTENT:-$WORK/no-marker}"; export STORM_NO_INTENT
        SLAB_NAMED="${NAMED:-}"
        SLAB="${BOOTING:-nvme-tcp://10.0.0.1:4420/nqn.x:vol-1?nsid=1}"
        CLAIMED="${CLAIMED_T:-}"
        INSTALL_OVER="${OVER:-}"
        BOOTTAG="TESTTAG"; BOOTTAG_FROM="${FROM:-firmware}"; TRUST_SMBIOS="${TRUST:-}"
        STORM_EFIVARS="$NOVARS"
        . "$WORK/identity.sh" >/dev/null 2>&1
        BOOTTAG_FROM="${FROM:-firmware}"
        STORM_RUN="$WORK/run.survey"; rm -rf "$STORM_RUN"; mkdir -p "$STORM_RUN"; export STORM_RUN
        [ -n "${DIAG_CONFIG:-}" ] && cp "$DIAG_CONFIG" "$STORM_RUN/install-config.forge.yaml"
        . "$WORK/diag.sh" > "$WORK/diag.out" 2>&1
        . "$WORK/survey.sh" >/dev/null 2>&1
        echo "$LOCAL_DISK${FORCE_LOCAL:+ force}"
    )
}

SYS_ONLY="/dev/sda: slab 8dd28347-44b4-48e4-82d2-9624e8b5ac07 (role=system, tier=hot, 1841822 slots, 1841740 free, in stormblock)"
DATA_ONLY="/dev/sda: slab 11111111-2222-3333-4444-555555555555 (role=data, tier=hot, 8189 slots, 8000 free, in stormblock-data)"
SYS_HALF="/dev/sda: slab 66666666-7777-8888-9999-000000000000 (role=system, tier=hot, 16258 slots, 8000 free, in stormblock)"

# The drive stormblock#118 was about: an older flow-over left one system slab
# across the whole disk and the survey refused it on every boot.
check "a lone system slab carries no identity and is taken" "/dev/sda" \
    "$(survey any "$SYS_ONLY")"
check "a blank drive is taken" "/dev/sda" \
    "$(survey any "/dev/sda: not a slab (bad slab magic)")"
check "this node's own layout is taken" "/dev/sda" \
    "$(survey any "$DATA_ONLY" "$SYS_HALF")"
check "a lone data slab is an identity and is left" "" \
    "$(survey any "$DATA_ONLY")"
check "'blank' leaves a drive that carries any slab" "" \
    "$(survey blank "$SYS_ONLY")"
check "'off' takes nothing" "" "$(survey off "$SYS_ONLY")"
# #354: override recovery - no local drive is touched, whatever it carries.
echo recovery > "$WORK/override-s"
check "override recovery: a takeable layout is left alone" "" \
    "$(OVR="$WORK/override-s" survey any "$DATA_ONLY" "$SYS_HALF")"
check "override recovery: a blank drive is left alone" "" \
    "$(OVR="$WORK/override-s" survey any "/dev/sda: not a slab (bad slab magic)")"
TICKET="$WORK/install.json"; echo '{}' > "$TICKET"
check "override recovery wins over an install ticket" "" \
    "$(OVR="$WORK/override-s" CLAIMED_T="$URI" BOOTING="$URI" survey any "$DATA_ONLY" "$SYS_HALF")"
TICKET=""
# #629: a diagnostic boot takes no drive, whatever the drives carry.
check "diagnostic: a takeable layout is left alone" "" \
    "$(DIAG_CONFIG="$WORK/diag.yaml" CLAIMED_T="$URI" BOOTING="$URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "diagnostic: a blank drive is left alone" "" \
    "$(DIAG_CONFIG="$WORK/diag.yaml" survey any "/dev/sda: not a slab (bad slab magic)")"
check "diagnostic: said" "1" "$(grep -c '^DIAGNOSTIC BOOT: mode: diagnostic in the install-config (install-config.forge.yaml, #629)' "$WORK/diag.out")"
check "'force' over a lone data slab: taken, never forced (#311; boot-local refuses it)" "/dev/sda" "$(survey force "$DATA_ONLY")"

# An install the appliance asked for (#148) is `force` only over a drive with
# no data slab (#311), and never when this machine's cmdline says off.
TICKET="$WORK/install.json"; echo '{}' > "$TICKET"
check "an install ticket over a lone data slab: never forced (#311)" "/dev/sda" \
    "$(survey any "$DATA_ONLY")"
check "an install ticket under the default policy: never forced over data (#311)" "/dev/sda" \
    "$(survey "" "$DATA_ONLY")"
check "'off' still refuses an install" "" "$(survey off "$DATA_ONLY")"
TICKET=""
check "no ticket, no force" "/dev/sda" "$(survey any "$SYS_ONLY")"

# An install without an intent (#236): the appliance stated none, and this boot
# runs from the image it claimed. The old layout is not updated in place (its
# data half belongs to the release being replaced): it is forced, fresh.
CLAIM_URI="nvme-tcp://10.0.0.1:4420/nqn.x:vol-1?nsid=1"
NOINTENT="$WORK/no-intent"; : > "$NOINTENT"
# #311 (owner, 2026-10-06, superseding #261's install = wipe): the release on
# the drive decides. Another release is an install: the system half laid
# again, the data half kept (never forced); the same release, or the same
# release cut short (#258), is kept; when it cannot be told, the drive is left
# alone.
check "no intent, the disk holds another release: system half laid again, data kept (#311)" "/dev/sda" \
    "$(STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "no intent, another release on a lone data slab: not wiped (#311)" "/dev/sda" \
    "$(STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey "" "$DATA_ONLY")"
check "no intent, the same release cut short: kept, not forced (#258)" "/dev/sda" \
    "$(STUB_HOLDS=3 CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "no intent, the same release: kept, not forced (#261)" "/dev/sda" \
    "$(STUB_HOLDS=0 CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "no intent, the same release on a lone data slab: left, not forced (#258)" "" \
    "$(STUB_HOLDS=0 CLAIMED_T="$CLAIM_URI" survey "" "$DATA_ONLY")"
check "no intent, cannot tell the release: the node's layout is left alone (#261)" "" \
    "$(STUB_HOLDS=2 CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "cannot tell the release: even 'force' on the cmdline merges nothing" "" \
    "$(STUB_HOLDS=2 CLAIMED_T="$CLAIM_URI" survey force "$DATA_ONLY" "$SYS_HALF")"
check "a guessed name, another release: still left (#249)" "" \
    "$(STUB_HOLDS=1 FROM=smbios CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "no intent, the probe ruled an install over the node's layout: data kept (#311)" "/dev/sda" \
    "$(CLAIMED_T="$CLAIM_URI" OVER=/dev/sda survey any "$DATA_ONLY" "$SYS_HALF")"
check "no intent, a drive with no data slab: forced, nothing to keep" "/dev/sda force" \
    "$(CLAIMED_T="$CLAIM_URI" survey any "$SYS_ONLY")"
check "no intent, an install ticket: the node's layout taken, data kept (#311)" "/dev/sda" \
    "$(TICKET="$WORK/install.json" CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "no intent stated, but 'off': nothing is taken" "" \
    "$(CLAIMED_T="$CLAIM_URI" survey off "$DATA_ONLY" "$SYS_HALF")"
check "no intent stated, but booting the local disk: no force" "" \
    "$(CLAIMED_T="$CLAIM_URI" BOOTING=/dev/sda survey any "$DATA_ONLY" "$SYS_HALF")"
over="$WORK/sdz"; : > "$over"
check "the disk the probe ruled an install over is the one taken" "$over force" \
    "$(CLAIMED_T="$CLAIM_URI" OVER="$over" survey any "$SYS_ONLY")"
# #249: under a guessed name the claim, and the appliance's silence about an
# intent, may be another machine's. Only a blank drive is taken.
check "a guessed name with no intent stated: the node's layout is left" "" \
    "$(FROM=smbios CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "a guessed name: a lone system slab is left too" "" \
    "$(FROM=smbios CLAIMED_T="$CLAIM_URI" survey any "$SYS_ONLY")"
check "a guessed name: a blank drive is still taken" "/dev/sda" \
    "$(FROM=smbios CLAIMED_T="$CLAIM_URI" survey any "/dev/sda: not a slab (bad slab magic)")"
check "a guessed name: 'force' on the cmdline is not a licence" "" \
    "$(FROM=smbios CLAIMED_T="$CLAIM_URI" survey force "$DATA_ONLY" "$SYS_HALF")"
check "a guessed name, rd.stormblock.trust-smbios=1: installed, data kept (#311)" "/dev/sda" \
    "$(FROM=smbios TRUST=1 CLAIMED_T="$CLAIM_URI" OVER=/dev/sda survey any "$DATA_ONLY" "$SYS_HALF")"
check "a name given on the cmdline is not a guess: installed, data kept (#311)" "/dev/sda" \
    "$(FROM=cmdline CLAIMED_T="$CLAIM_URI" OVER=/dev/sda survey any "$DATA_ONLY" "$SYS_HALF")"
TICKET="$WORK/install.json"; echo '{}' > "$TICKET"
check "a guessed name's install ticket forces nothing" "" \
    "$(FROM=smbios survey any "$DATA_ONLY")"
TICKET=""
NOINTENT=""
# An intent other than `install` changes nothing: another release is still an
# install, and an install keeps the data half (#311).
check "an intent was stated, another release on the disk: data kept (#311)" "/dev/sda" \
    "$(STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "an intent was stated, the same release: kept, not forced" "/dev/sda" \
    "$(STUB_HOLDS=0 CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "an intent was stated, cannot tell: left alone" "" \
    "$(STUB_HOLDS=2 CLAIMED_T="$CLAIM_URI" survey any "$DATA_ONLY" "$SYS_HALF")"
check "an intent was stated, the probe ruled an install: wiped (#261)" "$over force" \
    "$(CLAIMED_T="$CLAIM_URI" OVER="$over" survey any "$SYS_ONLY")"
check "an intent was stated, no data slab anywhere: taken, not forced" "/dev/sda" \
    "$(CLAIMED_T="$CLAIM_URI" survey any "$SYS_ONLY")"

echo "drives this install may take (#273):"

# Several drives: name|kind, kind one of
#   blank       an internal drive, all zeros, no slab
#   shelf       a blank drive in a NetApp shelf: an SES enclosure behind a SAS
#               expander (a shelf's IOMs are expanders)
#   expander    a blank drive behind a SAS expander
#   bay         a blank drive in the server's own SES backplane, no expander
#               (the Dell R230's bays on its mpt3sas HBA, #344)
#   baylayout   this node's own layout, in such a bay
# and, with real enclosures (an id, the SES device's vendor and model, #347):
#   front       the Dell's front bay: DP BP13G+, no expander
#   rear        a rear bay: DP BP13G+ Rear, component "Rear Slot 0"
#   internal    in no enclosure and behind no expander (an M.2, onboard SATA)
#   bigfront    a large front shelf behind an expander: DP BP14G+EXP
#   jbod        an external shelf: NETAPP DS224-12, behind its IOM's expander
#   stormraid   an internal drive with a stormraid superblock
#   foreign     an internal drive with a partition table (bytes in its first MiB)
#   tail        an internal drive with data in its last MiB only (md 1.0, ZFS)
#   layout      this node's own layout (data and system slab)
#   datashelf   a stormblock data slab, in a shelf (behind an expander)
survey_m() { # policy name|kind... -> the LOCAL_DISK the survey leaves behind
    (
        set +e
        STORM_INSTALL_TICKET="${TICKET:-$WORK/no-ticket}"; export STORM_INSTALL_TICKET
        sys="$WORK/msys"; dev="$WORK/mdev"; ans="$WORK/msurvey"; real="$WORK/mreal"
        rm -rf "$sys" "$dev" "$ans" "$real"; mkdir -p "$sys" "$dev" "$ans" "$real"
        ASSIMILATE="$1"; shift
        for spec in "$@"; do
            n="${spec%%|*}"; kind="${spec#*|}"
            case "$kind" in
            expander|shelf|datashelf|bigfront|jbod) mkdir -p "$real/port-0:0/expander-0:0/$n"; ln -s "$real/port-0:0/expander-0:0/$n" "$sys/$n" ;;
            # at=<path>: a blank drive at that device path (#478's order)
            at=*|usb=*|atlayout=*) mkdir -p "$real/${kind#*=}"; ln -s "$real/${kind#*=}" "$sys/$n" ;;
            *) mkdir -p "$sys/$n" ;;
            esac
            enc() { # id vendor model component: the drive's enclosure, as sysfs has it
                _ed="$real/enclosure/$1"
                mkdir -p "$_ed/device" "$_ed/$4"
                echo "$1" > "$_ed/id"; echo "$2" > "$_ed/device/vendor"; echo "$3" > "$_ed/device/model"
                mkdir -p "$sys/$n/device"
                ln -s "$_ed/$4" "$sys/$n/device/enclosure_device:$4"
            }
            case "$kind" in
            front) enc 500056b3a1b2c3d4 DP "BP13G+" "Slot 04" ;;
            rear) enc 500056b3a1b2c3e0 DP "BP13G+ Rear" "Rear Slot 0" ;;
            bigfront) enc 500056b3a1b2c4ff DP "BP14G+EXP" "Slot $n" ;;
            jbod) enc 500a098003c1d2e0 NETAPP "DS224-12" "Slot $n" ;;
            esac
            echo 0 > "$sys/$n/removable"; echo 8192 > "$sys/$n/size"
            # Who it is (#351): a model, a serial and a WWN of its own.
            mkdir -p "$sys/$n/device"
            if [ -n "${SAMEMODEL:-}" ]; then echo SAME; else echo "MODEL-$n"; fi > "$sys/$n/device/model"; echo "SER-$n " > "$sys/$n/device/serial"
            echo "naa.5000c500$n" > "$sys/$n/device/wwid"
            dd if=/dev/zero of="$dev/$n" bs=1048576 count=4 2>/dev/null
            echo "/dev/$n: not a slab (bad slab magic)" > "$ans/$n"
            case "$kind" in
            shelf|datashelf|bay|baylayout) mkdir -p "$sys/$n/device/enclosure_device:Slot 03" ;;
            esac
            case "$kind" in
            stormraid) printf 'STORMRD1' | dd of="$dev/$n" conv=notrunc 2>/dev/null ;;
            foreign) printf '\125\252' | dd of="$dev/$n" bs=1 seek=510 conv=notrunc 2>/dev/null ;;
            tail) printf 'a92b4efc' | dd of="$dev/$n" bs=1 seek=$((4 * 1048576 - 4096)) conv=notrunc 2>/dev/null ;;
            layout|baylayout|atlayout=*) printf '%s\n' "$DATA_ONLY" "$SYS_HALF" > "$ans/$n" ;;
            removable) echo 1 > "$sys/$n/removable" ;;
            # #672: a blank rotating drive, or a blank solid-state one.
            hdd) mkdir -p "$sys/$n/queue"; echo 1 > "$sys/$n/queue/rotational" ;;
            ssd) mkdir -p "$sys/$n/queue"; echo 0 > "$sys/$n/queue/rotational" ;;
            dataonly) printf '%s\n' "$DATA_ONLY" > "$ans/$n" ;;
            sysonly) printf '%s\n' "$SYS_HALF" > "$ans/$n" ;;
            datashelf) printf '%s\n' "$DATA_ONLY" > "$ans/$n" ;;
            esac
        done
        # PAIR="a:b": drives a and b hold one node's two halves (#402).
        for pr in ${PAIR:-}; do
            echo "/dev/${pr#*:}" > "$ans/${pr%%:*}.partner"
            echo "/dev/${pr%%:*}" > "$ans/${pr#*:}.partner"
        done
        SYSTEM_NAMED="${SYSNAMED:-}"
        STORM_STORMBLOCK="$SVSTUB"; STORM_SYS_BLOCK="$sys"; SURVEY_ANSWERS="$ans"; STORM_DEV="$dev"
        export STORM_STORMBLOCK STORM_SYS_BLOCK SURVEY_ANSWERS STORM_DEV
        STORM_NO_INTENT="${NOINTENT:-$WORK/no-marker}"; export STORM_NO_INTENT
        STORM_LOCAL_DISK_REPORT="$WORK/local-disk.json"; export STORM_LOCAL_DISK_REPORT
        rm -f "$STORM_LOCAL_DISK_REPORT"
        # This machine's install-config (#478): the media's, then forge's.
        INSTALL_CONFIG_STAGED="${SDMEDIA:-}"; INSTALL_CONFIG_FORGE="${SDFORGE:-$WORK/no-forge.yaml}"
        SLAB_NAMED="${NAMED:-}"; ALLOW_EXTERNAL="${EXTERNAL:-}"
        SLAB="${BOOTING:-nvme-tcp://10.0.0.1:4420/nqn.x:vol-1?nsid=1}"
        CLAIMED="${CLAIMED_T:-}"
        INSTALL_OVER="${OVER:-}"
        BOOTTAG="TESTTAG"; BOOTTAG_FROM=firmware; TRUST_SMBIOS=""
        STORM_EFIVARS="$NOVARS"
        . "$WORK/identity.sh" >/dev/null 2>&1
        BOOTTAG_FROM=firmware
        . "$WORK/survey.sh" > "$WORK/msurvey.log" 2>&1
        echo "$LOCAL_DISK_ID" > "$WORK/msurvey.id"
        echo "$SYSTEM_DISK_ID" > "$WORK/msurvey.sysid"
        echo "$PAIR_DISK_ID" > "$WORK/msurvey.pairid"
        echo "$LOCAL_DISK${FORCE_LOCAL:+ force}${SYSTEM_DISK:+ system=$SYSTEM_DISK}${PAIR_DISK:+ pair=$PAIR_DISK}"
    )
}

# The Dell with the NetApp shelf: rd.stormblock.slab=/dev/sda, a blank shelf
# beside it, a stormraid set on part of it.
check "the named drive is taken; the shelf is not" "/dev/sda" \
    "$(NAMED=/dev/sda survey_m any sda\|blank sdb\|shelf sdc\|stormraid)"
check "the named drive's old partitions are taken over, no other drive instead (#478)" "/dev/sda force" \
    "$(NAMED=/dev/sda survey_m any sda\|foreign sdb\|blank sdc\|shelf)"
grep -q "not the drive rd.stormblock.slab= names" "$WORK/msurvey.log" \
    && check "and the console says why" yes yes || check "and the console says why" yes no
check "an install over the node's layout lands on the named drive, data kept (#311)" "/dev/sda" \
    "$(NAMED=/dev/sda STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout sdb\|datashelf)"
check "'force' clears the named drive whatever it carries (#236)" "/dev/sda force" \
    "$(NAMED=/dev/sda survey_m force sda\|foreign sdb\|shelf)"
NOINTENT="$WORK/no-intent"
check "no intent, a data slab only in the shelf: the shelf is not wiped" "" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any sdb\|datashelf sdc\|shelf)"
NOINTENT=""
# No drive named here (an NVMe-only machine whose line names /dev/sda).
# #351: two drives on the machine's own shelves (a stormraid member and a
# blank one) are two choices: the install stops rather than pick.
check "none named, the first drive a stormraid member: left, no other taken in its place (#478)" "" \
    "$(NAMED=/dev/sda survey_m any sdb\|shelf sdc\|stormraid sdd\|blank)"
check "none named: one internal blank drive beside a shelf is taken (#351)" "/dev/sdd" \
    "$(NAMED=/dev/sda survey_m any sdb\|shelf sdd\|blank)"
check "none named: the single drive in all, behind a SAS expander, is taken (#351)" "/dev/sdb" \
    "$(survey_m any sdb\|expander)"
check "none named: a stormraid member is not blank" "" "$(survey_m any sdc\|stormraid)"
grep -q "a stormraid superblock" "$WORK/msurvey.log" \
    && check "and the console names it" yes yes || check "and the console names it" yes no
check "none named: the first drive's partition table is taken over (#478)" "/dev/sdc force" "$(survey_m any sdc\|foreign)"
check "none named: data in the last MiB (a RAID member) is not taken over" "" "$(survey_m any sdc\|tail)"
check "none named, 'force': a stormraid member is still left" "" "$(survey_m force sdc\|stormraid)"
check "none named, 'force': a shelf's lone data slab is never forced (#311)" "/dev/sdb" \
    "$(survey_m force sdb\|datashelf)"
check "rd.stormblock.allow-external=1: a blank drive in an enclosure is taken" "/dev/sdb" \
    "$(EXTERNAL=1 survey_m any sdb\|shelf)"

echo "the system half on a drive of its own (#402):"
# server8: the HDD (sda) holds both halves, the SSD (sdb) is blank and
# designated by stormdrive. An install moves the system half onto the SSD.
check "designated: the HDD keeps its data half, the SSD takes the system half" "/dev/sda system=/dev/sdb" \
    "$(STUB_DESIGNATED=/dev/sdb STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout sdb\|blank)"
grep -q "SYSTEM DRIVE: /dev/sdb (designated by stormdrive)" "$WORK/msurvey.log" \
    && check "  and the console says so" yes yes || check "  and the console says so" yes no
# The node on two drives, either order: the release is asked of both.
check "two drives, another release: data drive taken, its partner the system drive" "/dev/sda system=/dev/sdb" \
    "$(PAIR=sda:sdb STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|dataonly sdb\|sysonly)"
case "$(cat "$WORK/msurvey/holds.args" 2>/dev/null)" in
*"--with /dev/sdb"*) check "  the release asked of both drives" yes yes ;;
*) check "  the release asked of both drives: $(cat "$WORK/msurvey/holds.args" 2>/dev/null)" yes no ;;
esac
check "two drives, the same release: a recovery, nothing taken" "" \
    "$(PAIR=sda:sdb STUB_HOLDS=0 CLAIMED_T="$CLAIM_URI" survey_m any sda\|dataonly sdb\|sysonly)"
check "a designated drive with a data half is not laid over (the layout's drive is this node's, #351)" "/dev/sda" \
    "$(STUB_DESIGNATED=/dev/sdb STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout sdb\|dataonly)"
check "a designated drive not on this machine: one drive, as before" "/dev/sda" \
    "$(STUB_DESIGNATED=/dev/sdz STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout sdb\|blank)"
NOINTENT="$WORK/no-intent"; : > "$NOINTENT"
check "a fresh pair, rd.stormblock.system= names the SSD" "/dev/sda force system=/dev/sdb" \
    "$(NAMED=/dev/sda SYSNAMED=/dev/sdb CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank)"
check "no designation, no name: one drive takes both halves" "/dev/sda force" \
    "$(NAMED=/dev/sda CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank)"
NOINTENT=""

echo "the machine's own disk, and what the boot says about it (#344):"
ld() { tr -d '\n' < "$WORK/local-disk.json" 2>/dev/null; }
# The Dell on 11.95: no drive named, no boot intent, its own layout in a bay
# of its own SES backplane. It was taken for a shelf and the node ran from
# forge with its slabs on sda.
NOINTENT="$WORK/no-intent"; : > "$NOINTENT"
check "the Dell: its own layout in its own SES bay is installed over, data kept" "/dev/sda" \
    "$(STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|baylayout)"
case "$(ld)" in *'"state": "taken"'*'"drive": "/dev/sda"'*) check "  and the verdict is taken, sda" yes yes ;;
*) check "  and the verdict is taken, sda: $(ld)" yes no ;; esac
check "the same release in its own bay: kept (recovery)" "/dev/sda" \
    "$(STUB_HOLDS=0 CLAIMED_T="$CLAIM_URI" survey_m any sda\|baylayout)"
# #346: the Dell with a zeroed disk in its bay, no drive named, no intent:
# laid fresh (force; boot-local then lays both halves, the engine's half of
# #346), and the verdict says so.
check "the Dell, a zeroed disk in its own SES bay, no intent: laid fresh" "/dev/sda force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any sda\|bay)"
case "$(ld)" in *'"state": "taken"'*'"drive": "/dev/sda"'*) check "  and the verdict is taken, sda" yes yes ;;
*) check "  and the verdict is taken, sda: $(ld)" yes no ;; esac
NOINTENT=""
check "a blank drive in the server's own SES bay is taken" "/dev/sdb" "$(survey_m any sdb\|bay)"

echo "shelves, by position (#347):"
shpos() { python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); s=d.get("shelf") or {}; print(d["state"], s.get("position"), s.get("bay"), s.get("identity"))' "$WORK/local-disk.json" 2>&1; }
if command -v python3 >/dev/null 2>&1; then HAVE_PY=1; else HAVE_PY=""; fi
# A server with front, rear and internal shelves: each is its own, each the
# machine's own, and the system half may go on any of them unnamed.
# #478 (replacing #351's stop): three drives on its own shelves and nothing
# named: the machine's first drive, said which and why.
check "front + rear + internal, nothing named: the first drive (#478)" "/dev/sda" \
    "$(survey_m any sda\|internal sdb\|front sdc\|rear)"
[ -n "$HAVE_PY" ] && check "  the verdict: taken, internal" "taken internal None None" "$(shpos)"
grep -q "SYSTEM DRIVE: /dev/sda, this machine's first drive" "$WORK/msurvey.log" \
    && check "  the console says which and why" yes yes || check "  the console says which and why" yes no
check "a single internal drive is taken" "/dev/sda" "$(survey_m any sda\|internal)"
[ -n "$HAVE_PY" ] && check "  the verdict names its shelf: internal" "taken internal None None" "$(shpos)"
check "a front shelf's drive is taken unnamed" "/dev/sdb" "$(survey_m any sdb\|front)"
[ -n "$HAVE_PY" ] && check "  the verdict: front, bay Slot 04, DP BP13G+" "taken front Slot 04 DP BP13G+" "$(shpos)"
check "a rear shelf's drive is taken unnamed" "/dev/sdc" "$(survey_m any sdc\|rear)"
[ -n "$HAVE_PY" ] && check "  the verdict: rear" "taken rear Rear Slot 0 DP BP13G+ Rear" "$(shpos)"
# The owner's other Dell: a large front shelf behind an expander.
big=""
for n in b c d e f g h i j k l m n o p q r s t u v w x y; do big="$big sd$n|bigfront"; done
check "a large front shelf behind an expander (DP BP14G+EXP), nothing named: its first drive (#478)" "/dev/sdb" \
    "$(survey_m any $big)"
check "  but the drive named is taken" "/dev/sdk" "$(NAMED=/dev/sdk survey_m any $big)"
[ -n "$HAVE_PY" ] && check "  the verdict: front, bay Slot sdk, DP BP14G+EXP" "taken front Slot sdk DP BP14G+EXP" "$(shpos)"
# An external JBOD (#351: "the system may live on an external shelf").
check "an external JBOD's single drive, the only drive: taken (#351)" "/dev/sdb" "$(survey_m any sdb\|jbod)"
grep -q "this machine's first drive" "$WORK/msurvey.log" \
    && check "  and the console says why" yes yes || check "  and the console says why" yes no
check "  and taken when named" "/dev/sdb" "$(NAMED=/dev/sdb survey_m any sdb\|jbod)"
check "an external JBOD beside a front bay: the front bay is taken" "/dev/sdc" \
    "$(survey_m any sdb\|jbod sdc\|front)"
# The Dell's single front bay, a blank disk (its new SAS drives), no intent,
# nothing named: laid fresh, and the verdict names the front shelf.
NOINTENT="$WORK/no-intent"; : > "$NOINTENT"
check "the Dell's single front bay, a blank disk, no intent: laid fresh" "/dev/sda force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any sda\|front)"
[ -n "$HAVE_PY" ] && check "  the verdict: taken, front, Slot 04" "taken front Slot 04 DP BP13G+" "$(shpos)"
NOINTENT=""
# A drive with slabs left alone says which and why, and the console says it.
check "a lone data slab in a shelf is left" "" "$(survey_m any sdb\|datashelf)"
case "$(ld)" in *'"state": "refused"'*'"drive": "/dev/sdb"'*'"position": "external"'*) check "  the verdict names the drive and the shelf" yes yes ;;
*) check "  the verdict names the drive and the shelf: $(ld)" yes no ;; esac
grep -q "WARNING: this node runs from the appliance although /dev/sdb" "$WORK/msurvey.log" \
    && check "  and the console says it" yes yes || check "  and the console says it" yes no
check "cannot tell which release: left alone" "" \
    "$(STUB_HOLDS=2 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout)"
case "$(ld)" in *'"state": "refused"'*'cannot tell which release'*) check "  the verdict says why" yes yes ;;
*) check "  the verdict says why: $(ld)" yes no ;; esac
# A drive whose slabs cannot be read looks like somebody else's disk. As the
# chosen drive it is taken over (#478); boot-local still refuses a node data
# partition whose slab is there and will not open (#346), whatever force says.
check "the first drive, not a readable slab: taken over (#478)" "/dev/sdc force" "$(survey_m any sdc\|foreign)"
check "no drive at all: the verdict is none" "" "$(survey_m any)"
case "$(ld)" in *'"state": "none"'*) check "  none" yes yes ;; *) check "  none: $(ld)" yes no ;; esac

# #427: the Dell booted 12.21 from its own sda (a flow-over being finished)
# and the survey said "no local drive to take; writes stay on the appliance",
# which read as a node running diskless. It is the node's own disk.
check "booting from sda itself: no other drive taken" "" "$(BOOTING=/dev/sda4 survey_m any sda\|layout)"
case "$(cat "$WORK/msurvey.log")" in
*"booting from /dev/sda, this node's own disk"*) check "  said as its own disk, not the appliance" yes yes ;;
*) check "  said as its own disk: $(cat "$WORK/msurvey.log")" yes no ;;
esac
case "$(ld)" in *'"state": "taken"'*'"drive": "/dev/sda"'*) check "  the verdict: taken, sda" yes yes ;;
*) check "  the verdict: $(ld)" yes no ;; esac

echo "the system drive: system_drive, the drive holding this node, else the first (#478):"
NOINTENT="$WORK/no-intent"; : > "$NOINTENT"
check "two data slabs, neither this node's layout, nothing named: the first drive, data kept" "/dev/sda" \
    "$(STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|dataonly sdb\|dataonly sdc\|blank)"
grep -q "the first drive is taken, the others left (#478)" "$WORK/msurvey.log" \
    && check "  and the console says so" yes yes || check "  and the console says so" yes no
check "two data slabs, one of them the node's layout: that one (rule 3)" "/dev/sda" \
    "$(STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout sdb\|dataonly)"
check "two data slabs, the probe ruled an install over one: that one" "$WORK/mdev/sdb" \
    "$(OVER="$WORK/mdev/sdb" STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|dataonly sdb\|dataonly)"
check "two blank internal drives, no intent: the first, laid fresh (#478)" "/dev/sda force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank)"
check "two blank internal drives, one named: that one, forced" "/dev/sdb force" \
    "$(NAMED=/dev/sdb CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank)"
# server8 (#476): two drives, each with an older install of its own. Nothing
# named: the first drive, its data half kept. system_drive names the SSD
# (sdb): that one, both halves on it, the other's data half left and said.
check "server8, two older installs, nothing named: the first drive (#478)" "/dev/sda" \
    "$(STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout sdb\|layout)"
case "$(ld)" in *'"state": "taken"'*'"drive": "/dev/sda"'*"this machine's first drive (no system_drive set)"*) check "  the verdict says why: the first drive" yes yes ;;
*) check "  the verdict says why: the first drive: $(ld)" yes no ;; esac
printf 'apiVersion: v1\npullSecret: "s3cret"\nsystem_drive:\n  serial: "SER-sdb"   # the SSD\n  model: MODEL-sdb\nsshKey: x\n' > "$WORK/ic-ssd.yaml"
check "server8, system_drive names the SSD by serial and model: that one (#478)" "/dev/sdb" \
    "$(SDMEDIA="$WORK/ic-ssd.yaml" STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout sdb\|layout)"
case "$(ld)" in *'"drive": "/dev/sdb"'*"system_drive (serial=SER-sdb model=MODEL-sdb) in ic-ssd.yaml"*) check "  the verdict says why: system_drive" yes yes ;;
*) check "  the verdict says why: system_drive: $(ld)" yes no ;; esac
grep -q "SYSTEM DRIVE: /dev/sdb, as system_drive (serial=SER-sdb model=MODEL-sdb) in ic-ssd.yaml names it" "$WORK/msurvey.log" \
    && check "  the console says which and why" yes yes || check "  the console says which and why: $(grep SYSTEM "$WORK/msurvey.log")" yes no
grep -q "/dev/sda carries a data half; it is left as it is" "$WORK/msurvey.log" \
    && check "  and that sda's data half is left (stormdrive#62)" yes yes || check "  and that sda's data half is left" yes no
grep -q "s3cret" "$WORK/msurvey.log" && check "  the install-config's secrets are never said" yes no \
    || check "  the install-config's secrets are never said" yes yes
check "  its identity goes to boot-local" "wwn=naa.5000c500sdb;serial=SER-sdb;model=MODEL-sdb;size=4194304" \
    "$(cat "$WORK/msurvey.id")"
check "system_drive outranks the probe's install-over and the cmdline's name" "/dev/sdb force" \
    "$(SDMEDIA="$WORK/ic-ssd.yaml" NAMED=/dev/sda OVER=/dev/sda CLAIMED_T="$CLAIM_URI" survey_m any sda\|sysonly sdb\|blank)"
check "system_drive names a drive with partitions: taken over (#478)" "/dev/sdb force" \
    "$(SDMEDIA="$WORK/ic-ssd.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|foreign)"
check "system_drive names a #402 pair's SSD: the only drive taken, no split" "/dev/sdb force" \
    "$(SDMEDIA="$WORK/ic-ssd.yaml" PAIR=sda:sdb STUB_DESIGNATED=/dev/sda STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|dataonly sdb\|sysonly)"
# #350: a system pair, named as a list of two in system_drive; or found as
# this node's two whole node disks, each data slab naming the other.
printf 'system_drive:\n  - serial: SER-sdb\n  - serial: SER-sdc\n    model: MODEL-sdc\n' > "$WORK/ic-pair.yaml"
check "system_drive lists two drives: a system pair, both taken (#350)" "/dev/sdb force pair=/dev/sdc" \
    "$(SDMEDIA="$WORK/ic-pair.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank sdc\|blank)"
grep -q "SYSTEM PAIR: /dev/sdb and /dev/sdc, as system_drive in ic-pair.yaml names them" "$WORK/msurvey.log" \
    && check "  the console says so" yes yes || check "  the console says so: $(grep -i pair "$WORK/msurvey.log")" yes no
check "  the second drive's identity goes to boot-local" "wwn=naa.5000c500sdc;serial=SER-sdc;model=MODEL-sdc;size=4194304" \
    "$(cat "$WORK/msurvey.pairid")"
printf 'system_drive:\n  - serial: SER-sda\n  - serial: SER-sdb\n  - serial: SER-sdc\n' > "$WORK/ic-three.yaml"
check "system_drive lists three drives: STOP, nothing taken" "" \
    "$(SDMEDIA="$WORK/ic-three.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank sdc\|blank)"
grep -q "lists 3 drives: a system pair is two" "$WORK/msurvey.log" \
    && check "  said why" yes yes || check "  said why" yes no
printf 'system_drive:\n  - serial: SER-sda\n  - model: MODEL-sda\n' > "$WORK/ic-same.yaml"
check "system_drive's two entries name one drive: STOP" "" \
    "$(SDMEDIA="$WORK/ic-same.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank)"
printf 'system_drive:\n  - serial: SER-sda\n  - serial: NOSUCH\n' > "$WORK/ic-half.yaml"
check "system_drive's pair entry matching no drive: STOP" "" \
    "$(SDMEDIA="$WORK/ic-half.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank)"
check "an existing pair (two whole node disks naming each other): both, data kept" "/dev/sda pair=/dev/sdb" \
    "$(PAIR=sda:sdb STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout sdb\|layout)"
grep -q "SYSTEM PAIR: /dev/sda and /dev/sdb hold this node" "$WORK/msurvey.log" \
    && check "  the console says so" yes yes || check "  the console says so" yes no
check "a #402 split is not a pair (the partner holds no data half)" "/dev/sda system=/dev/sdb" \
    "$(PAIR=sda:sdb STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|dataonly sdb\|sysonly)"
printf 'system_drive:\n  wwn: 5000C500SDC\n' > "$WORK/ic-wwn.yaml"
check "system_drive by WWN, any case, no naa. prefix" "/dev/sdc force" \
    "$(SDFORGE="$WORK/ic-wwn.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank sdc\|blank)"
check "the media's install-config before forge's" "/dev/sdb force" \
    "$(SDMEDIA="$WORK/ic-ssd.yaml" SDFORGE="$WORK/ic-wwn.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank sdc\|blank)"
printf 'system_drive:\n  shelf: front\n  bay: 4\n' > "$WORK/ic-bay.yaml"
check "system_drive by shelf and bay (bay 4 is Slot 04)" "/dev/sdc force" \
    "$(SDFORGE="$WORK/ic-bay.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|internal sdb\|rear sdc\|front)"
printf 'system_drive:\n  serial: NOSUCH\n' > "$WORK/ic-none.yaml"
check "system_drive matching no drive: STOP, nothing taken" "" \
    "$(SDFORGE="$WORK/ic-none.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|front)"
grep -q "STOP: system_drive (serial=NOSUCH, from ic-none.yaml) matches no drive on this machine" "$WORK/msurvey.log" \
    && check "  the console says why" yes yes || check "  the console says why" yes no
grep -qF "/dev/sdb: front shelf 500056b3a1b2c3d4, bay Slot 04, MODEL-sdb, serial SER-sdb" "$WORK/msurvey.log" \
    && check "  and names every drive by shelf, bay, model, serial" yes yes || check "  and names every drive" yes no
case "$(ld)" in *'"state": "ambiguous"'*'matches no drive'*) check "  verdict ambiguous" yes yes ;;
*) check "  verdict ambiguous: $(ld)" yes no ;; esac
printf 'system_drive:\n  model: SAME\n' > "$WORK/ic-many.yaml"
check "system_drive matching two drives: STOP, nothing taken" "" \
    "$(SDFORGE="$WORK/ic-many.yaml" SAMEMODEL=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank)"
grep -q "matches more than one drive: /dev/sda /dev/sdb" "$WORK/msurvey.log" \
    && check "  the console names them" yes yes || check "  the console names them" yes no
printf 'system_drive: /dev/sdb\n' > "$WORK/ic-dev.yaml"
check "system_drive as a device name: STOP (names move)" "" \
    "$(SDFORGE="$WORK/ic-dev.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank)"
grep -q "never a device name" "$WORK/msurvey.log" && check "  said so" yes yes || check "  said so" yes no
printf 'system_drive:\n  slot: 3\n' > "$WORK/ic-key.yaml"
check "system_drive with a key it does not know: STOP" "" \
    "$(SDFORGE="$WORK/ic-key.yaml" CLAIMED_T="$CLAIM_URI" survey_m any sda\|blank sdb\|blank)"
# The first drive, by controller and port order, never by name (#478).
P=pci0000:00
check "the first drive is by port order: ata2 before ata10, not sda" "/dev/sdb force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any "sda|at=$P/0000:00:1f.2/ata10/host9/target9:0:0/9:0:0:0/block/sda" \
        "sdb|at=$P/0000:00:1f.2/ata2/host1/target1:0:0/1:0:0:0/block/sdb")"
check "an NVMe on 00:1c.4 before SATA on 00:1f.2 (PCI order, hex)" "/dev/nvme0n1 force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any "sda|at=$P/0000:00:1f.2/ata1/host0/target0:0:0/0:0:0:0/block/sda" \
        "nvme0n1|at=$P/0000:00:1c.4/0000:03:00.0/nvme/nvme0/nvme0n1")"
check "00:02.0 before 00:1f.2 (hex, not text)" "/dev/sdb force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any "sda|at=$P/0000:00:1f.2/ata1/host0/target0:0:0/0:0:0:0/block/sda" \
        "sdb|at=$P/0000:00:02.0/host2/target2:0:0/2:0:0:0/block/sdb")"
check "a USB stick is never the first drive" "/dev/sdb force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any "sda|usb=$P/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sda" \
        "sdb|at=$P/0000:00:1f.2/ata3/host2/target2:0:0/2:0:0:0/block/sdb")"
check "a removable drive is never the first drive" "/dev/sdb force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any sda\|removable sdb\|blank)"
check "the machine's own shelves before an external one" "/dev/sdc force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any sda\|jbod sdb\|jbod sdc\|internal)"
# #672 (owner, 2026-11-18: "put the system on the rotating, and have the
# option of putting stuff on the ssd"): server8 blank, its SSD first by port,
# its HDD second: the HDD, the SSD left for the fast tier.
check "server8 blank, nothing named: the rotating drive before the SSD (#672)" "/dev/sdb force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any sda\|ssd sdb\|hdd)"
grep -q "SYSTEM DRIVE: /dev/sdb, this machine's first drive" "$WORK/msurvey.log" \
    && check "  the console says the HDD" yes yes || check "  the console says the HDD: $(grep SYSTEM "$WORK/msurvey.log")" yes no
grep -q "the rotating drive before the solid-state sda, which is left for the fast tier (#672)" "$WORK/msurvey.log" \
    && check "  and that the SSD is left for the fast tier" yes yes || check "  and that the SSD is left for the fast tier" yes no
check "two SSDs: port order as before (#672)" "/dev/sda force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any sda\|ssd sdb\|ssd)"
check "an HDD on an external shelf is not before the machine's own SSD (#672)" "/dev/sdb force" \
    "$(CLAIMED_T="$CLAIM_URI" survey_m any sda\|jbod sdb\|ssd)"
NOINTENT=""
# A booting machine runs from a local disk: that is its system drive, and a
# blank drive beside it is never taken (it was, before #351).
check "booting from sda, a blank sdb beside it: sdb is not taken" "" \
    "$(BOOTING=/dev/sda4 survey_m any sda\|layout sdb\|blank)"
# Rule 5's shelf of 100: one front-bay drive and a 100-drive external JBOD,
# all blank. Only the front drive is chosen, and its identity is what goes to
# boot-local; with nothing named and no front drive, nothing at all.
hundred=""
for a in a b c d; do for b in a b c d e f g h i j k l m n o p q r s t u v w x y; do
    hundred="$hundred sd$a$b|jbod"
done; done
check "100-drive external shelf + one front bay: the front bay drive" "/dev/sdb" \
    "$(survey_m any sdb\|front $hundred)"
check "  its identity goes to boot-local" "wwn=naa.5000c500sdb;serial=SER-sdb;model=MODEL-sdb;size=4194304" \
    "$(cat "$WORK/msurvey.id")"
check "100-drive external shelf alone, nothing named: its first drive (#478)" "/dev/sdaa" "$(survey_m any $hundred)"
check "100-drive external shelf, one named: that one" "/dev/sdcm" "$(NAMED=/dev/sdcm survey_m any $hundred)"
check "  its identity" "wwn=naa.5000c500sdcm;serial=SER-sdcm;model=MODEL-sdcm;size=4194304" \
    "$(cat "$WORK/msurvey.id")"
check "a designated system drive's identity goes to boot-local too" "wwn=naa.5000c500sdb;serial=SER-sdb;model=MODEL-sdb;size=4194304" \
    "$(STUB_DESIGNATED=/dev/sdb STUB_HOLDS=1 CLAIMED_T="$CLAIM_URI" survey_m any sda\|layout sdb\|blank >/dev/null; cat "$WORK/msurvey.sysid")"

[ "$fail" -eq 0 ] && echo "all boot hook, probe, identity, takeable and survey checks passed"
exit "$fail"
