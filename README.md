# StormBlock

**The block storage engine of the Storm stack, in Rust.** It turns drives and
files into slabs of 1 MiB slots, carves thin copy-on-write volumes out of them
with per-volume redundancy, and serves those volumes as local block devices
(ublk), over NVMe-oF/TCP and over iSCSI. It also builds and boots the disks
stormcos nodes run from: sealed goldens, pallets, GPT disk images, and the
claim a machine makes for its boot image.

One binary, `stormblock` (v24.47.0). It is a daemon, an initramfs boot agent
and a set of offline tools, chosen by subcommand.

```
drives / files / nvme-tcp:// / iscsi://          (the drive layer)
        │
   slabs: 1 MiB slots, a role (system | data), a tier, a failure domain
        │
   global extent map: volume → extents → legs (mirror / parity per volume)
        │
   thin volumes: CoW clones, sealed goldens, filesystem templates (ext4, XFS)
        │
   ublk /dev/ublkbN · NVMe-oF/TCP (per-host subsystems, a shared subsystem
   closed by default, per-volume subsystems; DH-HMAC-CHAP)
   · iSCSI (shared target, per-export portals)
        │
   management API :9090 — /api/v1, /v1 (CSI contract), /serve/v1,
   /apis/storage.storm.io/v1, /metrics
```

## Where it runs

| where | how it is started | what it does there |
|---|---|---|
| **a stormcos node** | the stormpump boot unit `00-stormblock` runs `stormblock adopt-ublk --api 0.0.0.0:9090 --data-dir /run/stormblock/engine` | takes over the ublk devices the initramfs engine created (root and the mounted volumes) without them disappearing: it stands that engine down, waits for it to exit, and only then reads the slabs, while ublk recovery holds the I/O in between (#171). Before it stands the engine down, it refuses (leaving the engine serving) if any local path the restore reads is on a ublk device this handover stands down, a ublk device with no live server of its own, or an overlay; a slab on a ublk device another live process serves (stormraid's node-data set at `/dev/ublkb65535`) is read through the handover, and the console says so (#607). Each slab device is attached (the block device opened, the NVMe/TCP namespace connected) before the stand-down, reading nothing; a device that will not attach leaves the engine serving (#303). It also compares the incumbent's engine version, written in the handover record (`engine_version`, #189), with its own. The same version is said on the console. Another version, or a record with none (an engine older than #189), is a `WARNING:` naming both. With `--version-mismatch refuse` (`STORMBLOCK_ADOPT_VERSION_MISMATCH=refuse`) it is a refusal, and the engine serves on. Once serving, it writes its own version into the record for the next handover. A restore that fails after the stand-down is retried for two minutes. Then it exits **75** with the devices still held, writes `/run/stormblock/adopt-failed.json`, and running it again takes them (#190). SIGINT or SIGTERM (a supervisor's stop, or the next `adopt-ublk` standing it down) stops it in order within ~10 s: the devices are released for recovery, and the last state capture and the metadata are written (#144). **One hand-over at a time** (#866): an adopter takes an flock on `/run/stormblock/handover.lock` (its pid in it) before anything is stood down and holds it until it serves; a second adopter (a boot unit restarting the engine the moment the incumbent exits, beside one started by hand) refuses, standing nothing down. **Devices attached after boot are handed over too** (#866): an attach makes its ublk device recoverable (`UBLK_F_USER_RECOVERY`, so, as on the boot devices, no batch I/O or zero copy unless `STORMBLOCK_UBLK_BATCH`/`STORMBLOCK_UBLK_ZERO_COPY=always`), the engine keeps every attached device in the handover record (`devices[]` with `attached`, the export's key, and the volume's id) as they come and go, a stop releases them for recovery like the boot's, and the successor adopts them by their own ids and serves them as exports a detach stops and deletes; no new device is made once the stop began. Every handover step is timed on the console (`[adopt +T s] … (Δ s)`: stand-down asked, devices quiesced, incumbent exited, each slab path attached and opened, records read, restored, devices live; and `[boot-local stop +T s]` in the incumbent). `/run/stormblock/handover-state.json` says `adopting` from just before the stand-down (I/O on the adopted devices waits from then) and `serving` with `took_ms` once they are live again (#303). It restores its state from the `stormblock-state` volume, serves the API and the per-export portals (`/serve/v1`). No shared :3260 target, no discovery beacon, no cluster in this mode. **Forge mode is on by default** (#287): the shared NVMe/TCP target on `0.0.0.0:4420` (NQN `nqn.2026-08.lo.storm:<node name>`, #210's closed policy) answers boot claims, unless the node's state says off (`DELETE /api/v1/forge`, kept in `forge.json`). An `[nvmeof]` section in `--config` (#206) or a `PUT /api/v1/forge` (#272) sets other settings. |
| **the stormcos initramfs** | `/init` (built by `scripts/build-stormblock-initramfs.sh`) runs `boot-claim` then `boot-local`, or `boot-local` on a local slab | claims the machine's image from an appliance (`boothost/<tag>`), attaches it, exports root as `/dev/ublkb0`, and flows it over onto a local disk in the background (`--local-disk`). Boot hooks decide local vs appliance (`docs/boot-hooks.md`). With a `storage:` section in the install-config every drive is laid alike (`docs/storage-layout.md`, #573). The Linux interfaces this path needs, for a StormKernel initramfs: `docs/stormkernel-abi.md` (#766). |
| **an appliance (forge)** | `stormblock --config …` (the daemon) | serves goldens and host clones over NVMe-oF/TCP, answers boot claims, builds images and pallets. |
| **anywhere else** | the daemon, or a subcommand | a standalone storage node; `image`, `pallet`, `slab`, `golden`, `attach`, `must-gather` work offline on files and drives. |

## PVCs on stormcos

stormcos has a **built-in PVC driver**: the StorageClass `stormblock`
(provisioner `stormblock.storm.io`). A claim is rounded up to a size class, and
the kubelet (rustkube-node) CoW-clones the sealed, pre-formatted **blank** of
that class — `pvc-ext4j-<MiB>m`, a `/api/v1/fstemplates` template — through
`POST /api/v1/fstemplates/{id}/clone`, attaches the clone over ublk
(`POST /api/v1/volumes/{id}/attach`), and hands it to stormpump to mount. No
mkfs, no copy, no CSI; a missing blank is minted and sealed on first use. The
claim's volume is named `pvc-<namespace>-<claim>`.

CSI exists only for **third-party drivers**: `/v1` is the contract
stormblock-csi speaks (volumes, snapshots and group snapshots, attach, fence
and promote, dual-attach), and orchestrators such as stormstorage use it too.
`/v1/snapshots` and `/v1/group-snapshots` also take **engine volumes** (by id
or name), such as a VM's root disk cloned through `/api/v1`. A group is one
consistency point across its members: a copy-on-write snapshot, sealed, with
no identity restamped. A snapshot is `ready` only where this node holds the
data. A restore is `POST /v1/volumes` with `source: {kind: snapshot}` (#130).

## What it does

**Storage.**
- **Drives** are raw block devices opened `O_DIRECT` — an io_uring on a thread
  of its own, or `pread`/`pwrite` on the blocking pool where io_uring is
  unavailable (RouterOS) — plus `nvme-tcp://` and `iscsi://` initiators, and
  files (tests and development only). The ring's thread keeps its eventfd
  read armed before any request takes a slot, keeps the requests in flight
  under its completion queue's size, and never waits more than 1 s, so a lost
  wake costs a second, never the drive (#752). Like the `O_DIRECT` device, the
  `nvme-tcp://` initiator takes I/O that is not whole blocks: it reads the
  covering blocks, and read-modify-writes them under one hold of its
  connection (#301). Every NVMe/TCP command and connect is bounded
  (`STORMBLOCK_NVME_TCP_IO_TIMEOUT_SECS`, 30 s) and its sockets carry TCP
  keepalive: a connection that went silent fails the command, is dropped,
  and the next command reconnects (#358). Both initiators make every
  connection on one runtime of their own that lives as long as the process
  (#628): a connection is shared by every ublk export's runtime and outlives
  any of them stopping. An I/O that fails because this process is stopping
  ("Tokio context … being shutdown") marks no leg failed and no path down,
  and a stop whose volume records were not written says `FATAL: … stop:
  DURABILITY: …` and exits non-zero. An answer is checked against its
  command (its CID and data offset, and a read's length): one that is not the
  command's, or is short, drops the connection and the command is retried on
  a new one, by another path when there is one; a command its caller gave up
  on before the answer closes its connection, so the answer never reaches the
  next command (#574). Once a flow-over has moved
  everything, the appliance's slabs are taken out of the engine, so no
  persist flushes them again (#358). Drives open and close at runtime
  (`POST /api/v1/drives`), carry their identity (serial, WWN) and labels
  (`shelf`, `bay`, `hba` from stormdrive), and can be drained and reported
  failing over HTTP. A drive's `uuid` is derived from who it is, so it is the
  same at every open and after a restart (#65). In order of preference:
  - its WWN;
  - else its model and serial, plus the namespace id on NVMe;
  - else its path. A file's is its canonical path, an `nvme-tcp://` or
    `iscsi://` drive's is its URI, and a partition adds its number or offset.
- **Slabs** are the unit of storage: 1 MiB slots, a slot table (committed a
  64 MiB step at a time, so formatting and opening a slab cost what it holds,
  not what the drive could hold, #363), and optionally
  the volume records themselves, so a slab is self-describing and can be
  adopted by another engine. Each has a **role** — `system` (goldens, replaced
  by an install) or `data` (identity and state, never formatted by an install)
  — a tier, and a failure domain (`site/…/rack/node/hba/shelf/set/bay/drive`).
- **Thin volumes** allocate on write and give space back on discard (iSCSI
  UNMAP / WRITE SAME, NVMe DSM). Reads, writes, zero writes and discards beyond
  the advertised virtual capacity fail without changing the extent map, including
  requests that take the direct in-place I/O path; an
  unaligned final block remains accessible within that capacity.
  **Copy-on-write clones** share extents by
  refcount. Clone creation and reset prepare slot entries outside the global
  map and slab-registry write guards; a changed table generation is reread
  before retry, and reset finishes table writes and discards after those
  guards are released. The old direct clone/reset helpers that could perform
  table I/O under caller-held guards are available only to unit tests. A
  `/v1` plain clone reads its source's slot entries before taking the volume
  manager; a filesystem-template clone reports a failed preread rather than
  retrying the device read while holding that manager. A
  **sealed** volume takes no writes and is what clones come from.
  Sealed volumes also refuse size changes, clone resets and direct StormFS
  chunk or versioned-map mutations. Sealing waits for
  writes, mirrored copies and discards already in flight,
  then flushes their data before it records the seal. A digest read fails on
  a short device read rather than hashing bytes the device did not return;
  fresh digest checks and sealed content downloads bypass the sealed slot read
  cache. A background digest or integrity verdict is recorded only if the
  volume still has the same seal and expected digest when the read finishes.
- **Redundancy is per volume** — `none`, `mirror:N`, `raid5:D+1`, `raid6:D+2`,
  `ec:K+M` (Reed–Solomon, M 3–4, off unless `[redundancy] erasure_coding`, #159),
  each with the failure-domain rung its legs are kept apart at
  (`mirror:2@shelf`). A failed drive's volumes are **rebuilt automatically**,
  most endangered first, several at once, under one byte budget
  (`/api/v1/rebuilds`). See `docs/redundancy.md`, `docs/multi-drive.md`.
- **Drive-level RAID 1/5/6/10 sets with hot spares** (`/api/v1/arrays`,
  `/api/v1/shelves`, `/api/v1/spares`; `docs/raid-sets.md`, #252). A shelf
  is laid out as several sets, each its own failure domain
  (`shelf=…/set=…`), with spares per shelf or global. A failed member takes
  a spare and rebuilds in the background. A `failing` one is replaced by a
  spare while it still serves, and a `missing` one that comes back is
  re-added from the bitmap (#256). The sets are reassembled from
  their members' superblocks at startup, and a write-intent bitmap limits
  the resync after a crash to the chunks being written. Volumes are
  allocated onto the sets' slabs. A RAID 1 across NVMe/TCP legs is how
  stormstorage builds a distributed volume: an API-created array is
  *dedicated* by default, and a volume created with its `array_id` lives
  only on it.

**Filesystems.** Templates formatted in-process — ext2/3/4 with
[`mkfs-ext4`](https://github.com/glennswest/mkfs.ext4.rs), XFS with
[`mkfs-xfs`](https://github.com/glennswest/mkfs.xfs.rs) — sealed after a check,
and cloned with a fresh filesystem UUID each time. Files are written into ext4
volumes and read out of ext4 and XFS ones in userspace (`fio-ext4`,
`fio-xfs`), with no mount.
Unaligned thin-volume writes preserve the surrounding block bytes only after
a complete read; padded writes and mapped-range zeroing report an error if a
device transfer is short.

**Images and boot.** `import` turns a raw, qcow2, VMDK or OVA image (or an
ISO) into a sealed golden and reads the filesystems inside it. The golden is
presented at the block its image was authored for: a GPT at its own LBA, an
MBR disk or an ISO at 512, else 4096 (#110, `docs/redundancy.md`). `image build`
lays GPT disks and ISOs out of **pallets** — sealed, versioned sets of boot
members that stormuefi selects at boot (`docs/pallets.md`, `docs/images.md`).
`compose` builds a bootable disk as a map over shared goldens with nothing
written (`docs/composed-disks.md`). **Synonyms** name volumes and re-point the
name at a new version; `boothost/<tag>` is how a machine claims its own boot
image, the one write that needs no token (the health and readiness probes are
the only other open requests; `docs/auth.md`).

**Serving.** ublk devices for the local node, each request served as it
arrives, not one at a time (#264), over one hardware queue per CPU up to four when
the volume's slabs are on SSDs and one when they are on a spinning disk
(`STORMBLOCK_UBLK_QUEUES`, 1–16, overrides; 128 in flight shared out, at
least 32 a queue; an adopted device keeps the count it was created with), and FUA
writes taken as FUA: durable on their own, with no device-wide flush when
their slot is already on the drive (#409, `docs/durability.md` rule 15). Each
queue's io_uring ring, and each O_DIRECT drive's, is set up with
`SINGLE_ISSUER` + `DEFER_TASKRUN` when the kernel takes them (Linux 6.1+;
`STORMBLOCK_URING_PLAIN=1` builds them as before), and a device a daemon
attaches uses ublk **batch I/O** when the kernel offers it (Linux 7.0+: one
PREP, a multishot FETCH into a buffer ring, one COMMIT for every request
finished since the last; `STORMBLOCK_UBLK_BATCH=0` off, `=always` also on
recoverable devices, which a successor of another build would have
to serve the same way: a node's boot devices, #189, and since #866 every
device a node's engine attaches); without batch I/O,
`STORMBLOCK_UBLK_QUEUE_THREADS` (1–8, default 1) serves each queue's tags
from that many threads (PER_IO_DAEMON, which 7.2 grants on every device and
batch I/O excludes). Those devices also use **zero copy** when the kernel
offers `AUTO_BUF_REG` and `USER_COPY`, decided per request: a read or plain
write on one unreplicated extent (for a write, on a slot it alone owns and
already on the drive) of an `O_DIRECT` drive goes straight between the
kernel's pages and the drive on the queue's ring; anything else (copy-on-write,
a first write, FUA, parity, mirrors, NVMe/TCP, a slab being emptied, a drive
being ridden through, any error) is copied by `pread`/`pwrite` of `/dev/ublkcN`
and served the ordinary way, with the same rules (`docs/durability.md` rule 21).
`STORMBLOCK_UBLK_ZERO_COPY=0` off, `=always` also on recoverable devices;
#505. Health `ublk_features` says what the
kernel offers, what the devices use, how the rings were built and how many
requests went in place. A shared NVMe-oF/TCP subsystem
with namespace hot-add, and per-volume subsystems; a shared iSCSI target
(CHAP, MC/S, ALUA, thousands of LUNs). `/serve/v1`'s NVMe exports are each
a subsystem of their own (`<nqn_prefix>:vol-<uuid>`, the volume as namespace
1) on one listener at `[serve] portal_base`, so a node serves as many as it
has volumes. Each one drains on its own: it refuses new Connects and is
withdrawn when its own connections end (#188). iSCSI exports keep a portal
port each, from the span. `/serve/v1`
(the serving layer: exports, readiness, tar in/out, raw import, trim) is
mounted by the engine whenever it has a data directory.

**Cluster (optional).** openraft membership, heartbeats and volume
replication behind the `cluster` feature, which is **not in the default build**
since #209 (`--features cluster`); even then off unless
`[cluster] enabled = true`. UDP-multicast node discovery is in every build. Single-node is the design point: nothing needs a
cluster.

## Building

Build and test **on a build VM, never on a workstation**: the storage path
(`io_uring`, `ublk`, `O_DIRECT`, `/dev/kmsg`) is `cfg(target_os = "linux")`,
so another OS compiles a different, smaller program. From this repo's
sessions that means `sc-build` after `git push` — it clones a fresh build VM
(dev.g8.lo is retired), fetches the pushed commit as an unprivileged user,
builds on a drive of its own and destroys the VM when the job ends.
Nothing here needs root.

```bash
sc-build 'cargo nextest run --locked'                        # the routine check
sc-build 'cargo nextest run --locked -E "test(multidrive)"'  # some of it
sc-build 'cargo build --locked --profile dist --target x86_64-unknown-linux-musl'
sc-build 'cargo check --locked --features cluster'           # the Raft layer, opt-in
```

**Tests** (#209). `tests/it/` is one in-process integration-test binary, each
former file a module; cargo-nextest gives every test its own process.
`tests-runtime/` (crate `stormblock-runtime-tests`) holds the tests that need
the built binary (`STORMBLOCK_BIN`), a kernel device or privileges.
`ci-runtime-tests.sh` runs every one that needs no root against the commit's
binary, as part of the routine check (#222); `ublk_resize` (#342) and the two
tests that need an external iSCSI target (#343) are listed, not run. `src/main.rs` is
a wrapper around `stormblock::cli`. The `ci-*.sh` scripts run whole scenarios on
dev (`sc-build 'bash ci-….sh'`), e.g. `ci-nvme-hosts-verify.sh`: the Linux
kernel as NVMe/TCP initiator, unprivileged, in QEMU (#210).

**Build profiles.** `dev`/`test`: line tables only, no debug info for
dependencies. `release`: thin LTO, 16 codegen units. `dist`: fat LTO, one
codegen unit: what the `stormblock` golden ships, built by this repo's
`deploy/build-image.sh` ("How it ships", #755).

Tests that write files need `TMPDIR` inside the scratch tree
(`mkdir -p tmp && export TMPDIR=$PWD/tmp`). `Cargo.lock` is committed and every
golden is built `--locked`; `cargo update` is a commit of its own.

### The test container (short, medium, long)

stormblock's test container lives in its own repo,
**glennswest/stormblock-test** (#371, stormcentral#601), under stormcentral's
`docs/test-standard.md`. It builds against stormblock's `main`, or a commit
the runner names, and runs the `stormblock` of that commit inside the pod with
no privileges. It has three suites:
- `short`: create, attach, write, claim, delete;
- `medium`: auth, restarts, snapshots, a failed mirror leg, discard;
- `long`: waves until the night ends.

`stormcentral test run stormblock short` runs it on a test machine (first
passed on C2NR0Q2 in run 35325a71aa, stormblock-test#3).

**What it relies on from this repo:**
- `stormblock::http::Client`;
- `stormblock::drive::BlockDevice` (the userspace NVMe/TCP initiator);
- `.cargo/config.toml`'s rustflags;
- `admin_token_file` (#274);
- the `stormblock` binary.

A change to any of these needs a stormblock-test issue.

`check.sh` builds the static (musl) `stormblock` the image carries. With
`STORMBLOCK_TEST_DIR=<a stormblock-test checkout>`, it also runs that repo's
own check (`test/check.sh`, the `short` suite) against this checkout.
It then runs `cargo clippy --all-targets --workspace -- -D warnings`
(#584): zero warnings, rustc's or clippy's. `Cargo.toml`'s `[lints.clippy]`
allows three style lints, each with its reason.

**Features** (`Cargo.toml`): `default = ["iscsi", "stormfs-data"]`;
`cluster` is opt-in since #209. NVMe-oF/TCP is not a feature: it is always
built (#161), since every node, forge and `/serve/v1` serve over it.

| feature | adds |
|---|---|
| `iscsi` | the iSCSI target, `--iscsi-*`/`--chap-*` flags, `boot-iscsi`, `migrate-boot`, `[iscsi]`, `/api/v1/luns`, `/api/v1/sessions` |
| `cluster` (opt-in) | openraft membership, heartbeats, replication, `[cluster]`, `/api/v1/cluster`, `/raft/*` |
| `stormfs-data` | the StormFS data path, `/api/v1/stormfs` (`docs/stormfs-api.md`) |
| `ui` | the old embedded web UI at `/ui` (off since v12.2.0; stormview is the UI) |

Profiles:

```bash
cargo build --release --locked --target x86_64-unknown-linux-musl                 # a full node
cargo build --release --locked --target aarch64-unknown-linux-musl \
    --no-default-features                                                         # RouterOS (NVMe-TCP only)
```

**Nothing ships for RouterOS** (owner, 2026-09-28): the RouterOS profile is
no longer built or checked, and the command above is kept for reference only.
The `arm64` and `mikrotik` feature names it used to carry gated no code and
are gone (#169).
When it did ship it served containers, PVCs and sbregistry over NVMe-TCP; iSCSI
sharing and PXE boot on RouterOS are mkube's.

## Running

With no subcommand, `stormblock` is the storage daemon. It loads
`/etc/stormblock/stormblock.toml` (defaults if the file is missing, an error if
it does not parse), then, in order:

1. starts the volume manager (with `--data-dir` or `[management] data_dir`,
   metadata survives a restart);
2. starts node discovery (unless `discovery_disabled`), the extent GC (`[gc]`),
   the eraser (`[erase]`, #286; `adopt-ublk` starts it too)
   and the pool-pressure watcher (`[pressure]`, off by default);
3. opens the drives (`-d` or `[[drives]]`) and **adopts the slabs already on
   them**, their volumes included; makes the `[[arrays]]` and `[[volumes]]`
   the config declares that are not there yet (`--raid` and `--volume` are
   the command line's way of declaring them, #165); with neither, every
   drive becomes a raw NVMe namespace;
4. starts the cluster engine (`[cluster] enabled`, with `--features cluster`) and the registration
   with stormstorage (`[registration] enabled`, #170);
5. starts the **iSCSI target** (unless `--no-iscsi`) and the **NVMe-oF/TCP
   target** — the latter only when there is something to export at startup
   (a drive, an array or a volume); with no drives there is no :4420 listener;
6. mounts `/serve/v1` if there is a data directory (`[serve] data_dir`, or
   `<management.data_dir>/serve`) and starts its reconciler;
7. starts the management API on `[management] listen_addr` (HTTPS with
   `tls_cert` + `tls_key`), resolving or minting its token first.

SIGINT or SIGTERM stops it: ublk exports are told to stop first, then the
metadata flush and the ublk teardown run together, bounded at about 13 s so a
unit's `TimeoutStopSec` (30 s in `systemd/stormblock-target.service`) is never
reached mid-teardown. `RUST_LOG` sets the log filter (default `info`); logs go
to stderr.

**On a node the console gets warnings only** (#243). In `boot-local`,
`adopt-ublk` and `boot-iscsi`, stderr is every console of the machine (the
initramfs follows it; stormpump echoes it), and at INFO a shutdown printed
two or three lines per volume. So there:
- **The record** (INFO, or `RUST_LOG`, or `stormblock.log=` on the kernel
  line) goes to `/run/stormblock/stormblock.log` (`STORMBLOCK_LOG_FILE`).
  `/run` moves into the real root, so it is one file for the boot, the
  initramfs engine's lines and the node's.
- **The console** (stderr) gets WARN and above. `stormblock.console_log=info`
  on the kernel line, or `STORMBLOCK_CONSOLE_LOG`, raises it without a
  rebuild.
- **The stage lines** (`Flow-over: …`, `Boot volume: …`) are printed and
  always shown.
- **Refused requests** (`unauthorized GET …`) are warned once a minute; the
  rest are counted and said with the next one.

Every other command logs to stderr as before.

### Subcommands

| subcommand | what it does |
|---|---|
| `slab format\|grow\|list\|info\|volumes\|holds\|cat\|upgrade` | `upgrade` migrates a slab's metadata to format 2 in place (#158); format a device as a slab (`--role system\|data`, `--tier`, `--metadata-bytes`), grow a node disk's data half, and read slabs offline — `volumes` lists what a slab says it holds without attaching it; `holds <local> <image>` says whether a local drive already holds a release (exit 0 held, 1 not, 2 cannot say, 3 held with its flow-over cut short; #236, #239, #258); `cat --slab <s>… --volume <v> --out <file> <path>` copies a file out of a volume's filesystem with nothing attached (exit 0 read, 1 no such file, 2 the volume cannot be read; #262) |
| `image build\|convert\|inspect\|formats\|lay-node\|local-boot` | build disk images and ISOs out of pallets from a TOML spec (`docs/images.md`); `lay-node` lays a node's disk layout (destroys the drive); `local-boot` copies an ESP and boot pallets onto an installed disk |
| `pallet …` (22 actions) | the pallet lifecycle on drives given with `--drive`: `init-gpt`, `list`, `info`, `status`, `chain`, `verify`, `publish`, `activate`, `successful`, `rollback`, `copy`, `move`, `add-member`/`remove-member`/`copy-member`/`move-member`, `read-only`, `sealed`, `delete`, `prune`, `convert`, `adopt` (`docs/pallets.md`) |
| `golden` | build an ext4 image from tar archives, with no mount or privilege (`--out --size --tar … [--label] [--uuid UUID] [--time UNIX_SECONDS] [--read-only]`; `--whiteouts` and `--fsck` are on by default and take a value, e.g. `--fsck false`) — how stormcentral builds service goldens. `--uuid` fixes the filesystem UUID and directory hash seed; `--time` fixes format and import mutation times. Both apply to tar builds only; without them UUID and time retain their random and current-time defaults. The tar's own member timestamps still come from the archive. A check that fails names its findings (the first 20, each with the paths of the inodes it names, logged at WARN, which this command prints on stderr) and the error counts them per code (#86). Known false findings: an entry whose xattrs need a block of their own (SELinux label + ACL) reads `i-blocks-wrong` (mkfs.ext4.rs#25); ACLs from a tar are stored in a form the kernel cannot read (fio.ext4.rs#14) |
| `golden --from-volume` | write a volume of a slab out as a golden image, with no engine (`--slab … --from-volume <v> --out <file> [--seal] [--fsck false]`, #87): sparse, an ext4 volume checked first, `--seal` seals it in the slab too. `--size` is only for the tar path |
| `clone` | import a golden into a slab and CoW-clone it, with no engine (`--slab … --golden <image or sealed volume> --name <clone> [--size]`, #87): see *A golden into a slab, offline* |
| `attach` | attach a slab offline and export (and optionally mount) volumes in it; with no `--volume`, list them. A writable attach writes the volume records back to the slab when it is released |
| `boot-claim` | ask an appliance which image this machine boots (`--boothost URL --tag <host name or alias>`; the SMBIOS serial by default), print the attach URI. One request is waited for up to `--timeout-secs` (a claim makes clones: seconds on a busy appliance), with a `still waiting` line every 10 s; a refused or dropped connection is retried every 3 s until then (#424) |
| `boot-local` | attach local slabs non-destructively, export the boot volume as `/dev/ublkb0` (plus `--image-store`, `--writable`), optionally flow over to `--local-disk`; `--derived NAME` checks a disposable clone against its sealed golden before export and reseeds a mismatch; `--check` validates and exits |
| `adopt-ublk` | take over the ublk devices an earlier engine (the initramfs one) created; `--api` serves the management API too — what stormcos runs. With an `[nvmeof]` section in `--config` (`listen_addr`, `nqn`, the #210 host policy) it also serves the shared NVMe/TCP target, so boot claims get an attach (forge mode, #206); without one, what the node was told (`forge.json`: the settings of a `PUT /api/v1/forge`, #272, or off after a `DELETE`); with nothing kept, forge mode **on with the node's defaults** (`0.0.0.0:4420`, `nqn.2026-08.lo.storm:<node name>`, the #210 closed policy, #287). Never the slab's drive raw |
| `must-gather` | collect what is needed to debug a node into one directory, read-only |
| `boot-iscsi` | a partitioned disk on a remote iSCSI target, exported over ublk. A blank target is formatted (a slab with volume records); a slab already there is opened and every partition's volume kept by name; anything else is refused unless `--format`, which destroys it (#162, #366). The records are written at creation and at a stop |
| `migrate-boot` | copy boot volumes from an iSCSI slab onto a local disk |

`stormblock <subcommand> --help` lists each one's flags.

## Configuration

### Command line (daemon)

| flag | default | |
|---|---|---|
| `-c, --config` | `/etc/stormblock/stormblock.toml` | config file; parsed even when a subcommand runs |
| `-d, --device` | — | drives to open (repeatable); replaces `[[drives]]` |
| `--raid` | — | build an array from the drives: `1`/`raid1`/`mirror`, `5`, `6`, `10` |
| `--stripe-kb` | `64` | stripe size for RAID 5/6/10 |
| `--volume` | — | `name:size[:redundancy]` to create on the array (repeatable) |
| `--data-dir` | `[management] data_dir` | the node's data directory: volume metadata, the token file, templates, synonyms, `/v1` state, `/serve/v1` and discovery (#163: it used to reach only the volume manager) |
| `--iscsi-addr` | `[iscsi] listen_addr`, else `0.0.0.0:3260` | iSCSI listen address (`iscsi`) |
| `--iscsi-target-name` | `[iscsi] target_name`, else `iqn.2024.io.stormblock:default` | iSCSI target IQN (`iscsi`) |
| `--chap-user`, `--chap-secret` | `[iscsi] chap_user`/`chap_secret` | CHAP for the iSCSI target; both or neither (`iscsi`) |
| `--no-iscsi` | off | do not start the iSCSI target (`iscsi`) |
| `--nvmeof-addr` | `[nvmeof] listen_addr`, else `0.0.0.0:4420` | NVMe-oF/TCP listen address |
| `--nvmeof-nqn` | `[nvmeof] nqn`, else `nqn.2024.io.stormblock:default` | NVMe-oF subsystem NQN |
| `--no-nvmeof` | off | do not start the NVMe-oF target |
| `--reactor-cores` | `0` | per-core reactor threads for the targets; 0 = one per core |

**A flag wins over the file, the file over the default** (#164). Until #164
the flags' defaults overwrote `[iscsi]` and `[nvmeof]` in the file, so CHAP
set only in the file ran a target with no authentication. Now:
- **CHAP is enforced.** When it is configured (by either), the iSCSI target
  admits only a CHAP login; an initiator offering `AuthMethod=None` is
  refused.
- **Half a pair is refused.** A user without a secret, or the reverse, stops
  the daemon at start.
- **No CHAP is logged.** A target with no CHAP says so at start (WARN).

### Environment

| variable | used for | when unset |
|---|---|---|
| `RUST_LOG` | log filter (on a node: the record's) | `info`, or `stormblock.log=` on the kernel line |
| `STORMBLOCK_ADOPT_RESTORE_SECS` | `adopt-ublk`: how long a restore after the stand-down is retried before exit 75 (#190) | `120` |
| `STORMBLOCK_ADOPT_VERSION_MISMATCH` | `adopt-ublk --version-mismatch`: `warn` or `refuse` when the incumbent's engine version is not its own, or unrecorded (#189) | `warn` |
| `STORMBLOCK_LEGS_MEND_SECS` | `adopt-ublk`: how often the system legs are mended again while the engine runs; `0` at start only (#866) | `1800` |
| `STORMBLOCK_CONSOLE_LOG` | on a node (`boot-local`, `adopt-ublk`, `boot-iscsi`): what reaches stderr, every console (#243) | `warn`, or `stormblock.console_log=` on the kernel line |
| `STORMBLOCK_LOG_FILE` | on a node: the record, everything at `RUST_LOG` | `/run/stormblock/stormblock.log` |
| `STORMBLOCK_API_TOKEN` | the API token, after `[management] api_token`; also `boot-claim --token` | token file, else minted |
| `STORMBLOCK_ADMIN_TOKEN` | the admin token, after `[management] admin_token` | no admin tier |
| `STORMBLOCK_TOKEN_FILE` | where CLI tools look for a local engine's token, before `/etc/stormblock/api_token` and `/var/lib/stormblock/api_token` | those two |
| `STORMBLOCK_METADATA_CACHE_MB` | tests: evict every idle extent map at the end of every persist (#158), so a path that reads a map without loading it panics | unset |
| `STORMBLOCK_METADATA_FORMAT` | `1` keeps new slabs (and the data directory) in metadata format 1 and migrates nothing (#158), where no `[metadata] format` is read | `2` |
| `STORMBLOCK_NODE`, `HOSTNAME` | node name, after `[management] node_name` | kernel hostname, else `localhost` |
| `STORMBLOCK_ADVERTISED_ADDR` | the address reported to consumers, after `[management] advertised_addr` | derived from the listen address or the default route |
| `STORMBLOCK_STORAGE_INTERFACE` | the storage network's interfaces, comma-separated, before `[storage] interface(s)` (#85, #90). A process with no configuration (a CLI command, `boot-local` in the initramfs) binds its NVMe/TCP paths to them | one network |
| `STORMBLOCK_CLAIM_GRACE_SECS` | how long a superseded boot clone is kept | `600` |
| `STORMBLOCK_DHCHAP_SECRET` | the DH-HMAC-CHAP secret (`DHHC-1:…`) the engine's NVMe/TCP initiator answers with when a target asks and the drive was given none (`dhchap_secret`, #213) (#210) | no secret: a target that requires one refuses |
| `STORMBLOCK_NVME_TLS_KEY` | the TLS PSK (`NVMeTLSkey-1:…`, under `china-sm` `StormSM3TLSkey-1:…`) the engine's NVMe/TCP initiator opens every connection with when the drive was given none (`tls_psk`, #822); one that does not parse is an error | in the clear |
| `STORMBLOCK_CRYPTO_PROFILE` | the initiator's `[management] crypto_profile` where there is no configuration (#822); a word that is not a profile refuses NVMe/TCP | `default` |
| `STORMBLOCK_NVME_TCP_IO_TIMEOUT_SECS` | how long one NVMe/TCP command (or connect) of the engine's initiator may take before the connection is dropped and the command fails (#358) | `30`, like Linux's `nvme_core.io_timeout` |
| `STORMBLOCK_HOST_NQN` | host NQN the NVMe/TCP initiator connects as | `nqn.2024.io.stormblock:initiator`; when `boot-local` claims a fresh clone to resume a flow-over, `nqn.2026-09.lo.storm:host-<tag>` |
| `STORMBLOCK_ENGINE` | `image build --engine` (engine holding `volume:` goldens) | — |
| `STORMBLOCK_SEED_DATA`, `STORMBLOCK_NO_SEED_DATA` | whether `boot-local` flow-over seeds a **kept** data half (the update path) | policy decides |
| `STORMBLOCK_SLOT_CACHE_MB` | bound of each slab's cache of slot table pages; nothing else of the table is kept in memory (#155) | `16` |
| `STORMBLOCK_FLOW_BOOT_GRACE_SECS` | the most a successor's flow-over waits for the node's boot: until volume I/O is still for 10 s (#278) | `90`; `0` starts at once |
| `STORMBLOCK_FLOW_INSTALL_GRACE_SECS` | the same on an install boot (#448) | `20`; `0` starts at once |
| `STORMBLOCK_FLOW_WINDOW` | extents a flow-over window holds at most (and at most 64 MiB of them); the pacing shrinks it (#331, #410) | `64` |
| `STORMBLOCK_FLOW_BATCH` | moves a flow-over makes between persists, across windows (#410; it was the window, one persist each, #331) | `256` |
| `STORMBLOCK_FLOW_PERSIST_SECS` | the longest a flow-over goes without a persist while anything is unpersisted: what a cut can make it move again (#410) | `10` |
| `STORMBLOCK_FLOW_PARALLEL` | sources a flow-over reads at once, and moves at once for slots it cannot take in a window (#331, #410) | `16` |
| `STORMBLOCK_FLOW_RUN_MB` | the largest write a flow-over makes on its destination: neighbouring slots merged into one (#401) | `32`, `64` on a rotating disk (#490) |
| `STORMBLOCK_FLOW_OVERLAP` | `0`: a flow-over window reads all its sources before writing, as before #490 (for measuring) | on |
| `STORMBLOCK_FLOW_READBACK` | `1`: a flow-over reads each copy back as it writes it, though #412's validation checks every moved extent (#490) | off |
| `STORMBLOCK_FLOW_COALESCE` | `0`: one write and read-back per extent, as before #401, for measuring | on |
| `STORMBLOCK_FLOW_FG_IO_MS`, `STORMBLOCK_FLOW_FG_FLUSH_MS`, `STORMBLOCK_FLOW_FG_RATIO` | the node's own read/write and flush p90 while a flow-over moves above which, and above that ratio of its p90 without it, the flow-over halves its window and pauses (#410; replaces `STORMBLOCK_FLOW_FLUSH_BOUND_MS`, #282) | `25`, `100`, `3` |
| `STORMBLOCK_FLOW_PACE` | `0`: a flow-over never paces itself (#410) | on |
| `STORMBLOCK_NVME_MAX_TRANSFER` | The most one NVMe/TCP command carries, in bytes (a power of two, 4096 to 32 MiB): what a target advertises as MDTS and maxh2cdata, and what the initiator sends at most (#407). 131072 is what every engine did before | `8388608` |
| `STORMBLOCK_PATH_SKIP` | interfaces NVMe/TCP paths never leave by, comma-separated, beside `[storage] path_skip` (#450) | none |
| `STORMBLOCK_AUTO_PATHS` | `off`: no path by each of the node's own NICs when no storage interface is configured (#450) | on |
| `STORMBLOCK_NVME_TCP_QUEUES` | I/O connections per path of an attached NVMe/TCP namespace, each one command at a time (#331, #90, #410) | `8` |
| `STORMBLOCK_SEED_DATA_SYNC` | seed a freshly laid data half before exporting, as before #285 | the successor moves it in the background |
| `STORMBLOCK_BOOTHOST` | the appliance `boot-local` claims a fresh clone from when the local records name a slab that is not here (a flow-over cut short, #171); the initramfs exports the appliance it found | no claim; `boot-local` refuses to boot if extents are left with no leg (#259) |
| `STORMBLOCK_BOOT_TAG` | this machine's name for that claim; the initramfs exports the name it resolved (#259) | the firmware's `StormBootTag` EFI variable, else SMBIOS serial, else SMBIOS UUID (#249) |
| `STORMBLOCK_RELAY_SYSTEM_HALF` | `1`: lay the local disk's system half again even when it already holds every volume of the image by id. The initramfs sets it when a local disk's root did not come up and it falls back to the claimed image (#244) | the "already up to date" shortcut |
| `STORMBLOCK_KEEP_DATA_HALF` | `1`: an install that keeps the local disk's data half or stops: a refused flow-over is fatal (`DATA HALF UNREADABLE`), never a node run diskless on the claimed image's blank kept volumes. The initramfs sets it on the root fallback (#775) | a refused flow-over runs the node from the appliance (#344) |
| `STORMBLOCK_RESUME_SOURCE` | the clone to finish a cut-short flow-over from, instead of a claim; the initramfs exports the clone its probe claimed when `slab holds` exits 3 (#259) | a claim from `STORMBLOCK_BOOTHOST` |
| `STORMBLOCK_RESUME_SOURCE` | a device path or `nvme-tcp://` URI used instead of claiming (tests, recovery by hand) | claim through `STORMBLOCK_BOOTHOST` |

### The config file

Every section is optional; unknown keys are ignored silently. Sizes take
`K`/`M`/`G`/`T` (base 1024). `stormblock.example.toml` is a commented example.

**`[management]`**

| key | default | |
|---|---|---|
| `listen_addr` | `0.0.0.0:9090` | API address (an IP, not a hostname) |
| `tls_cert`, `tls_key` | — | HTTPS; both or neither. Not there yet: plain HTTP until both are, then HTTPS with no restart (#483, [docs/auth.md](docs/auth.md#tls)); `/api/v1/health` `tls {serving, missing, mode}` |
| `boot_listen` | — | a plain listener for the boot verbs alone (#524; 9089 by convention, stormbootx asks it first); anything else there is 404, and what a claim answers crosses it in the clear ([docs/auth.md](docs/auth.md#tls)); `/api/v1/health` `boot_listen {addr, listening}` |
| `tls_mode` | `required` | `optional`: plain and TLS on one port by a connection's first byte, while callers move (#525, [docs/auth.md](docs/auth.md#tls)); `stormblock_mgmt_plain_requests_total{caller,route}` says who is left. Tokens cross in the clear from such a caller; for the move only |
| `tls_client_ca` | — | the node CA: a client certificate it issued is a credential at the node token's tier (#203, [docs/auth.md](docs/auth.md#tls)), and admin where a SubjectAccessReview for its CN and O groups allows the destructive verb (#731, with `[management.kubernetes]`); asked for, not required; needs `tls_cert`/`tls_key`. The pair and the CA are re-read when renewed |
| `tls_client_crl` | — | the node CA's CRL, PEM or DER (#772, stormcos#1709), re-read when it changes: a node-CA certificate it revokes is no credential (401) from the caller's next connection, with no restart. A named forge client (`CN=forge-client:<name>`) needs it: unset, or set and not there yet, no named client is a credential; the node CA's other certificates are then not checked (said at start). Needs `tls_client_ca` |
| `tls_admin_ca` | — | forge's CA (#379, stormcentral#416): a client certificate it issued to a CN in `tls_admin_subjects` or a name in `tls_admin_names`, not revoked by `tls_admin_crl`, is the admin token's tier. Any other certificate it issued and has not revoked (every enrolled node has one) may read a sealed volume's content and a release's manifest, nothing else (#383). Re-read on change |
| `tls_admin_crl` | — | forge's CRL, PEM or DER (stormcert#61); unset, a revoked certificate stays admin (said at start); set and not there yet, no certificate from forge's CA proves anything until it is (#483) |
| `tls_admin_subjects` | `[]` | the subject CNs a forge-issued certificate is admin for (#453): a forge client certificate carries no SAN (stormcert#117), so `["stormcentral"]` is how stormcentral is named. One CN, matched whole; never a `system:` name |
| `tls_admin_names` | `[]` | the SAN DNS names a forge-issued (server-style) certificate is admin for; with no subjects either, nobody |
| `data_dir` | — | durable state (see *Files* below); also the default serve directory and token-file location |
| `api_token` | — | bearer token for every request but the probes and the boot claim |
| `admin_token` | — | if set, destructive verbs need this one instead |
| `token_file` | `<data_dir>/api_token`, else `/etc/stormblock/api_token` when `/etc/stormblock` exists | where a minted token is kept (mode 0600) |
| `require_auth` | unset = required | `false` opens the API deliberately (and says so every boot) |
| `node_name` | env, then hostname | this node's name in `/v1` |
| `topology` | `{}` | rungs above the node: `[management.topology] site = …, rack = …` |
| `advertised_addr` | derived | host (or host:port) consumers should dial. An NVMe-oF discovery record carries an address: a name here is resolved where a target is made (IPv4 first), and one that does not resolve leaves the record unset, with a warning (#116). Unset, an NVMe/TCP target listening on a wildcard advertises the address its default route uses (#417: a node's address is known only at boot), said at INFO; the warning is left for a node with no route at all |
| `discovery_disabled` | `false` | no UDP multicast beacon (239.255.42.99:7447) |
| `beacon_secs`, `peer_stale_secs` | `5`, `30` | discovery timing |
| `ublk_transport` | `true` | offer ublk for a local attach; per request, `"transport": "nvme_tcp"` asks for the network instead |
| `nvme_cntlid_range` | `[1, 65519]` | NVMe controller IDs every target of this node hands out; nodes that may serve one volume to a multipath host need ranges that do not overlap (#83, `docs/migration.md`) |
| `interface` | — | the control channel's interface (#85): the discovery beacon is sent and heard there, and its address is the control address when `advertised_addr` is unset. `listen_addr` is not narrowed by it |

**`[storage]`** (#85, [docs/storage-network.md](docs/storage-network.md)) — the
data path's own network: a VLAN sub-interface or a second port, its own
subnet and MTU. Unset: one network, as before.

| key | default | |
|---|---|---|
| `interfaces` | `[]` | more storage NICs, after `interface` (#90): the targets listen on and advertise every one's address (one discovery record each), and the engine's own initiator makes a path through each. [docs/storage-network.md](docs/storage-network.md#several-nics-multipath-90) |
| `interface` | — | `eth1.100`; `$STORMBLOCK_STORAGE_INTERFACE` first. The NVMe/TCP and iSCSI targets (shared, forge, `/serve/v1`) listening on a wildcard bind its address instead; attach replies, boot claims, discovery log pages and `/serve/v1` advertise it. The beacon, the forge trust URL and the API stay on the control side |
| `address` | its first IPv4, else first global IPv6 | which of the interface's addresses |
| `advertised_addr` | the address | what initiators dial, when it is not the address (host only) |
| `mtu` | — | the network's MTU; the interface's is compared at start (WARN) and in health (`mtu_mismatch`) |
| `path_skip` | `[]` | interfaces an NVMe/TCP connection never leaves by (#450). With no `interface(s)`, every NIC that is up and reaches a remote slab's target (the flow-over's source) carries a path; `$STORMBLOCK_PATH_SKIP`, `rd.stormblock.path-skip=` too. [docs/storage-network.md](docs/storage-network.md#every-nic-that-is-up-with-nothing-configured-450) |
| `wait_secs` | `30` | how long to wait at start for the address. None by then: the data targets bind loopback only (never the LAN) until a restart, an ERROR says so, health says `no_address`/`missing` |

**`[[drives]]`** `path` — a device, partition, file or `nvme-tcp://`/`iscsi://` URI;
or `kind = "emulated"`, `size = "1P"`, `backing = "<dir>"` (optional), `name`
(optional) for an emulated drive (#208, below). An `nvme-tcp://` drive whose
target requires DH-HMAC-CHAP of its host takes `dhchap_secret = "DHHC-1:…"`,
or better `dhchap_secret_file = "<path>"` (one line, read at startup), so the
secret stays out of this file (#213). Either one on a drive that is not
`nvme-tcp://` is refused at startup; so is giving both.

**A drive's DH-HMAC-CHAP secret** (#213) goes beside its path and never in
it, because a path is logged, listed and persisted. Over HTTP it is
`POST /api/v1/drives {"path": "nvme-tcp://…?hostnqn=<host>", "dhchap_secret":
"DHHC-1:…"}`.
- The secret is handed to the initiator and kept with the open drive, which
  reconnects with it.
- It is never echoed in a response, a listing, an error or a log line, and
  never written to disk. The engine keeps no record of API-opened drives, so
  a caller (a RAID head) registers them again after a restart, secret
  included.
- `GET /api/v1/drives` reports `"dhchap": true` for such a drive.
- **Its TLS PSK** (#822) goes the same way: `tls_psk`, `tls_psk_file`,
  `"tls": true`.
- A wrong secret, or none, is a 400 from the target's refusal. A secret for a
  path that is not `nvme-tcp://` is a 400 too.

**`[iscsi]`** (`iscsi`) — `listen_addr`, `target_name`, `chap_user` and
`chap_secret` (both or neither; a flag wins, see above), and
`max_connections` (`4`, MC/S per session).

**`[nvmeof]`** — `listen_addr` and `nqn` (a flag wins, see above),
`export_drives` (`true`: publish each drive as a raw namespace; set `false`
where the drives are the engine's pool). Who may connect
([docs/nvme-access.md](docs/nvme-access.md), #210): `allow_any_host`
(`false`: the shared subsystem admits no host), `allowed_hosts` (`[]`),
`require_dhchap` (`false`) and `require_tls` (`false`): a host without the key
is refused, firmware's boot excepted (#822); `boothost_host_nqn`
(`nqn.2026-09.lo.storm:host-{name}`). `[management] crypto_profile`
(`default`; `china-sm`: TLS with `TLS_SM4_GCM_SM3` alone, between engines, no
firmware boot, not a certified product, #874; `fips` refuses NVMe/TCP).

**`[[luns]]`** (`iscsi`) — `id`, `path`, `size` (creates or extends a file),
`readonly` (`false`): LUNs on the shared target at startup.

**`[serve]`** — the serving layer (`/serve/v1`)

| key | default | |
|---|---|---|
| `enabled` | `true` | mount `/serve/v1` |
| `data_dir` | `<management.data_dir>/serve` | wiring and export tables; with neither set, serving is skipped |
| `advertise_addr` | the management advertised address | what consumers attach to |
| `iscsi_enabled` | `false` | serve the legacy shared iSCSI target |
| `portal_base`, `portal_span` | `3261`, `128` | `portal_base`: the one NVMe/TCP listener every `/serve/v1` NVMe export is a subsystem of (#188, no cap but the node's); the span: per-export iSCSI portal ports after it |
| `iqn`, `iqn_prefix` | `iqn.2026-08.lo.storm:shared`, `iqn.2026-08.lo.storm` | |
| `nqn`, `nqn_prefix` | `nqn.2026-08.lo.storm:shared`, `nqn.2026-08.lo.storm` | per-volume subsystems are `<nqn_prefix>:vol-<uuid>` |
| `drain_grace_secs` | `120` | a withdrawn export drains this long before its LUN is pulled |
| `reconcile_secs` | `2` | reconciler tick |
| `allow_any_host` | `false` | an NVMe export must name its `host_nqn`: one that names none is refused (400) and rows from before host binding admit nobody; `true` admits any host to them (warned at start) (#212, `docs/nvme-access.md`) |
| `orphan_export_grace_secs` | `300` | an export naming a missing volume is withdrawn after this; 0 = never |
| `reap_secs`, `reap_apply`, `reap_min_age_secs`, `reap_max_per_pass` | `600`, `true`, `900`, `64` | template debris reaper |

**`[rebuild]`** — `automatic` (`true`), `parallel` (`4`), `extents_in_flight`
(`4`), `max_bytes_per_sec` (`0` = unlimited). Live-adjustable at
`PUT /api/v1/rebuilds/settings`.

**`[scrub]`** (#160) — `enabled` (`true`), `period_days` (`7`), `duty_percent`
(`10`): every redundant volume read in full once a period, at that share of
the drives' time, paused while a flow-over runs (`docs/redundancy.md`).

**`[checksums]`** (#869) — `create` (`false`): make a crc32c of every 4 KiB
block, in free slots of each local format 2 slab that has none. A slab that
has them is always checked on every read, and a bad block is written again
from another copy or the parity. Leave it off while a node can roll back to a
release from before #869 (`docs/durability.md`, "Checksums per block").

**`[gc]`** — `enabled` (`true`), `interval_secs` (`600`), `confirm_passes`
(`true`), `max_reclaim_per_pass` (`4096`), `dry_run` (`false`): the collector
for slab slots no volume maps.

**`[erase]`** — `default` (`once`; `none`, `dod3`, `dod7`): what a freed slot
is overwritten with before it is reused (#286, `docs/erase.md`). A delete may
ask for more with `DELETE /api/v1/volumes/{id}?erase=`. Slabs reached over a
fabric are never erased.

**`[metadata]`** — `format` (`2`; or `1`): the format new slabs, and the data
directory's record, are written in (#158, `docs/metadata-v2.md`). Format 2: a
slab header with 64-bit slot counts, and volume records kept as a
copy-on-write tree plus a log, so a persist writes what changed (one 4 KiB
record for one extent, where format 1 rewrites every volume's record). An
engine before #158 refuses a format 2 slab. A serving engine migrates its v1
metadata slabs in place at their first persist (format 1 set: none) (`stormblock slab upgrade`, `POST /api/v1/slabs/{id}/upgrade`
by hand); an older engine cannot open a migrated slab. `cache_mb` (unset: every map
stays in memory): extent maps of idle volumes (nothing attached or serving
them) beyond this many MiB leave memory and are read from their v2 store at
the volume's next use; only where every metadata store is format 2.

**Extent size** (#156): each volume's is fixed at creation — 1 MiB, or 8 MiB
(bulk) for a volume of 64 GiB or more where the node has an 8 MiB pool, or
what `POST /api/v1/volumes {"extent_size": "8Mi"}` (`/v1`: `extent_size_bytes`)
asks; clones keep their source's. A pool is role × tier × slot size, and an
extent only ever lives in slots of its size. Sizes other than the node's
default need metadata format 2. With format 2, an install lays the data half
as a 1 MiB data slab (a quarter, at least 64 GiB) and an 8 MiB bulk slab
(`stormblock-bulk`, last, growable) when it is 256 GiB or more. The bulk slab
is the node's own: an install's flow-over never takes it for a source (#753).

**`[pressure]`** — `enabled` (`false`), `high_water_pct` (`80.0`),
`check_interval_secs` (`60`), `min_slab_bytes` (1 GiB), `max_slabs` (`64`), and
`[[pressure.sources]]` of `kind = "device"` (`path`; adopted if it holds a
slab, **formatted** if not) or `kind = "directory"` (`path`, `slab_bytes`).

**`[cluster]`** (`cluster`) — `enabled` (`false`), `data_dir`
(`/var/lib/stormblock/raft`), `seed_nodes`, `heartbeat_interval_ms` (`1000`),
`heartbeat_timeout_ms` (`5000`), `tls_enabled` (`false`, needs management TLS),
`tls_ca_cert`. `replication_mode` and `replication_factor` are gone (#165):
volumes are copied across nodes by stormstorage's heads (#179). A file that
still sets them loads, with a warning.

**`[registration]`** (#170) — `enabled` (`false`), `url`, `heartbeat_secs`
(`30`), `advertise_addr`: announce this node's volumes to stormstorage at
`<url>/api/v1/storage/register` (and `/deregister` on shutdown).
`[stormfs]` with `metadata_url` is its old spelling (the route was named for
StormFS, whose metadata server does not serve it): still read when there is
no `[registration]`, with a warning to rename it, and ignored when there is.
`api_token` (or `token_file`, its first line) is sent as `Authorization:
Bearer` on register and deregister, so stormstorage can require it
(stormstorage#6, #214). Absent: sent with none, as before. A `token_file`
that cannot be read leaves registration off, with an error, rather than
registering without it.

**`[[arrays]]` and `[[volumes]]`** (#165) — `name`, `level`, `drives` (paths
as in `[[drives]]`), `stripe_kb` (`64`); `name`, `size`, `array`,
`redundancy`. At the daemon's start, declarative and never destructive:
- an array whose name is a set already assembled from its drives is that set
  (the unnamed set an older `--raid` made is `cli-array`), never made again;
- otherwise it is made only from drives that opened, are no set's member or
  spare and carry no slab; a drive that does not qualify is named and the
  array is not made (making it formats its members);
- a volume is made when none of its name exists, on its array, at its size
  and redundancy; one that exists is left as it is (never resized). One that
  names no configured array is not made.
`--raid` and `--volume` replace them, as before (an array `cli-array` over
every drive).

**`[reactor]`** — `cores` (`0` = one per core; `--reactor-cores` wins),
`pin_cores` (`true` on Linux) (#165).

**`[boot]`** is gone (#165): nothing in this engine serves iPXE templates. A
file that still sets it loads, with a warning.

## Ports

| port | what | when |
|---|---|---|
| TCP 9090 | management API, `/metrics`, cluster and Raft RPCs | always (daemon, and `adopt-ublk --api`) |
| TCP 9089 | the boot verbs alone, plain (#524) | `[management] boot_listen`, unset by default |
| TCP 4420 | NVMe-oF/TCP: the shared subsystem, every host's own subsystem, and discovery (each host is shown only its own, [docs/nvme-access.md](docs/nvme-access.md)) | daemon, with something to export at startup; `adopt-ublk` in forge mode, on by default (#287) |
| TCP 3260 | iSCSI shared target | daemon, unless `--no-iscsi` |
| TCP 3261 | `/serve/v1`'s NVMe/TCP listener: every per-volume subsystem (`[serve] portal_base`, #188) | when `/serve/v1` serves an NVMe export |
| TCP 3262–3388 | per-export iSCSI portals (`[serve] portal_span`) | when `/serve/v1` serves an iSCSI export |
| UDP 7447, group 239.255.42.99 | node discovery beacon | daemon, unless `discovery_disabled`; on `[management] interface` when set |
| UDP 7448, group 239.255.42.99 | the appliance finder (#104): answers a node's query with this engine's API URL (the advertised host, else the address the reply leaves from) | daemon and `adopt-ublk`, only while forge mode is on; `stormblock discover` asks |

With a storage network (`[storage] interface`, #85) the data ports (4420,
3260, 3261, the per-export portals) listen on its address and 9090 and the
beacon stay where they were: [docs/storage-network.md](docs/storage-network.md).

## Health, readiness and metrics

- `GET /api/v1/health` — public, never waits on a lock, no I/O:
  `{"status":"ok","service":"stormblock","version":…,"commit":…,"auth":"required"|"none"}`
  (`commit`: the 12-hex commit the binary was built from, or `unknown`, #466),
  `derived_reseeds {count,last}` counts automatic repairs this boot; the
  initramfs and adopted engine share the count through `/run/stormblock`.
  `status` is `degraded` with `"durability"` (the reason) while volume
  records cannot be written; nothing new is made until they can (#428);
  plus `"raid"` (the worst RAID set's state) on a node that has sets, and
  `"flow_over_remaining"` (#260) on an engine running a flow-over: the extents
  of this node's volumes still on a remote slab (the appliance's), 0 once the
  flow-over has finished, left out when there is none. Beside it,
  `"flow_over"` (#401): `moved`, `zeroed` (extents that read all zeros and
  were unmapped, not copied), `bytes`, `started_at` and, once it has
  ended, `finished_at` (unix seconds), `seconds` (the span it ran: it stops
  when the flow-over ends, #676; the console's `Flow-over complete` line says
  the same span, rate, `started_at` and `finished_at`), `mb_per_s` and
  `extents_per_s` (over that span) and `eta_seconds` (for what is left, at the rate so far; 0 once ended),
  and `source_path` when the source is reached over NVMe/TCP (#407): `mtu`
  (the connection's path MTU, `IP_MTU`; 0 unknown), `jumbo` (≥ 9000) and
  `max_transfer` (the bytes one command carries: the target's MDTS, 8 MiB
  on an engine with #407, 128 KiB on an older one such as forge 13.7). The
  flow-over also says it once per source on the console. `persists` (one
  for a batch of moves, #410) and `pace` (#410): `window`/`max_window`,
  `state` (`full` or `backing_off`; `done` or `stopped` once the flow-over
  has ended, #676), `reason` (what it last went by),
  `io_p90_ms`/`flush_p90_ms` (the node's own reads/writes and flushes while
  it moves, last 5 s), `still_io_p90_ms`/`still_flush_p90_ms` (the same
  without it), `pauses` and `paused_seconds`. `hot_moved` (#411): extents
  moved ahead of the rest because the node read them from the appliance (the
  boot's reads included, handed over in `/run/stormblock/hot-extents.json`).
  And `validation` (#412): the
  check every flow-over ends with, each moved extent a sealed volume names
  read back from the local drive and compared by sha256 with the
  appliance's: `state` (`running`, `passed`, `corrupt`), `total`,
  `validated`, `skipped` (written since by a writable volume), `mismatched`,
  `repaired`, `unrepaired`, `bytes`, `seconds`, `mb_per_s`. The node lets go
  of the appliance (local boot, the install report) only once it passed; a
  `corrupt` one is also in `flow_over_stalled` (FlowOverCorrupt).
  Kept by the flow-over
  as it goes, so it is never missing for being busy; an abandoned flow-over
  leaves it above 0 (the node still runs from the appliance), and
  `"flow_over_stalled"` says why: the local slab full (after a power cycle
  nothing new can then be written on that half), or extents that would not
  move (#172). A keep-data install is refused before anything is written
  when the data half has no room for the release's data volumes it does not
  already hold, plus 5 % and 64 slots (#172).
  On a node with a storage network (#85), `"data_path"`: its `interface`,
  `state` (`up`, `down`, `no_address`, `missing`), the `address` the data
  targets serve on, `mtu`, `expected_mtu` and `mtu_mismatch`; and
  `"control"` likewise for `[management] interface`. `status` stays `ok`
  with the data path down: the node answers, its volumes cannot be reached.
  Beacons carry `data_addr` and `data_path`; a peer whose data path is not
  up stays listed and is not placed on.
  And `"slabs"` (#322): where the node runs from.
  - `diskless` is true when no volume has a leg on a local slab.
  - `system` and `data` are each `local`, `remote`, `mixed` (some of each,
    as during a flow-over) or `none`.
  - `items` lists each slab: `role`, `source`, and for a local slab its
    `device`, for a remote one only its `transport` (`nvme-tcp`/`iscsi`).
    The remote URI carries what attaching the clone takes, so it is never
    shown. `volumes` counts the volumes with a leg on that slab. A local
    slab also says its `logical_block` (4096 on a 4Kn drive, 512 on a
    512n/512e one) and its drive's T10 protection information profile,
    `integrity` (`T10-DIF-TYPE1-CRC` on a drive formatted with PI type 1,
    else `none`; #389).
  - It is counted only on a node with a remote slab, at most every 10 s, and
    never waited for: it is left out until a first answer could be read, so
    absent means unknown.
  - `local_disk` (#344): what this boot did with the machine's own disk, as
    the initramfs and `boot-local` recorded it. `state` is `taken`,
    `refused`, `failed`, `ambiguous` (the system drive is not known, #351)
    or `none`, with `drive`, `reason`, the drive's `shelf` (`id`, `position`
    internal/front/rear/external, `bay`, `identity`, #347) and its own
    `identity` (`wwn=..;serial=..;model=..;size=..`, proved by `boot-local`
    before writing, #351). A diskless node whose drive carries slabs says which
    drive and why. `controllers` and `drives` are the boot's storage
    inventory (#345) (`docs/boot-hooks.md`).
  - `storage_layout` (#573): on a node laid by `storage:`, the drives (by
    serial, WWID, controller and bay, the card's slot when no enclosure names
    one), the format each got (kept from the install across reboots) and its
    live block size, `pi_type` and DIX profile, the system legs (present,
    missing) and the node-data set's state; `state` `ok` or `degraded`. Also
    `GET /api/v1/storage/layout` (token; 404 on a node with no layout).
    Shape: [docs/storage-layout.md](docs/storage-layout.md#the-layout-reported-step-8).
    With `drive_events`, `candidates` and `drives_watched` (#593): the drives
    added and removed while the engine runs, and the blank or not-ready drives
    outside the layout offered as `replacement`, `spare` or `system_leg`
    ([hot plug](docs/storage-layout.md#drives-that-arrive-later-hot-plug-593)).
    One joins by `POST /api/v1/storage/candidates/{name}/join {as, confirm:
    serial}` (admin, #599): formatted as the install asked, laid at its
    regions, its data region a host spare of the node-data set (the engine's
    `RaidSpares` `stormblock-<node>`), its system slab a leg; followed at
    `GET /api/v1/storage/joins`. `[storage] hotplug = "replace"` joins a
    replacement by itself; `join_left_out` lets a drive the install left out
    join ([joining](docs/storage-layout.md#joining-a-candidate-599)).
  - The card's rows (#611): `GET /api/v1/storage/hba` (token) gives every
    drive an mpt card lists (SAS address, enclosure, slot, phy, link, type,
    `state` `ready` / `not ready` / `no target`, its Linux devices), read
    again every 30 s and on every drive event, with the recent `changes`
    (also logged at WARN). `GET /api/v1/storage/hba/{sas}/details` is the
    drive's own answers through sg or the card (INQUIRY, VPD, READ CAPACITY
    16, temperature, SMART trip, self-tests, error counters, grown defects,
    caching; a SATA drive's ATA IDENTIFY and SMART table, #612), cached
    with `read_at` (`?fresh=1` reads again). `GET
    /api/v1/storage/nvme/{name}/details` is an NVMe drive's Identify,
    health, error and self-test logs (#612). `GET
    /api/v1/storage/enclosures/slots` lists the enclosure slots and their
    drives, and `POST …/enclosures/{id}/slots/{component}/locate` lights a
    slot's locate LED (#612). `GET …/enclosures/elements` reads each shelf's
    PSUs, fans, temperatures and voltages from its SES pages (#612). `POST
    …/hba/{sas}/action` (admin) runs `spin_up`, `spin_down`, `self_test`,
    `self_test_extended` or `format` (`block_size`, `pi`, `confirm` = the SAS
    address); a format runs as a format job (below). `POST …/hba/{sas}/write-test` (admin, `confirm`, #627) runs the
    write-test matrix (WRPROTECT 0/1 at LBA 0 and the last LBA, read back
    with RDPROTECT 0/1, the card's link after each step, the mode and log
    pages before and after; two blocks overwritten, a drive in use refused);
    `GET` answers the last run. The details carry the mode
    pages (`mode_pages`). [docs/storage-layout.md](docs/storage-layout.md#the-cards-rows-611).
  - The runtime format (#621): `POST …/hba/{sas}/format` (admin, `confirm` =
    the SAS address) and `POST /api/v1/storage/enclosures/{id}/format`
    (admin, `confirm` = the enclosure id: every present drive of a shelf)
    format on the running node as jobs. Each job: `format` (`4096+pi1` by
    default, `4096`, `512`), `fallback` (default `["4096"]`), `test`
    (default on), `canary` (one drive first; the default for a shelf with a
    NetApp-firmware drive). A drive already at the format is skipped. Each
    drive is followed to its end, then rescanned until Linux has it, then
    write-tested; when its firmware refuses writes, it is formatted again at
    the next fallback. Hotplug then offers it. Progress (percent, ETA,
    elapsed, its lines) is in the row's `format_job`, in `GET
    /api/v1/storage/formats` and in health's `formats`. A drive in use is
    refused, or left out of a shelf, with every reason said
    (`mgmt::drive_busy`, #701): a slab the engine has open on it (by path or
    the drive under it), a member of one of the engine's RAID arrays, a drive
    this node's storage layout lays (a system leg and the node-data set's
    member), a partition with a stormraid superblock, or the kernel's holders
    or a mount. The same check guards the write test, a card action's format
    and the firmware download. Each row has `vendor`, `product`,
    `revision`, `block_size`, `pi_type` (read each minute) and `offered`
    (`format` for a NOT READY or wrong-format drive). `POST
    …/hba/{sas}/firmware?confirm=<sas>` (admin; the body is the vendor's
    image) and `stormblock hba firmware` download drive microcode with WRITE
    BUFFER, the revision read before and after, refused on a drive in use.
    [docs/storage-layout.md](docs/storage-layout.md#the-runtime-format-621).
  - The install's page and record (#616): `GET /` (or `/install`) is a page
    and `GET /api/v1/install/progress` its record: every drive (found by
    Linux or only by the card), its format state, percent and ETA, the
    layout's steps, the stages, the console's last lines. Open and read only,
    on :9090 from the initramfs's network-up (`stormblock install-status`)
    and from the engine after switch_root.
    [docs/install-progress.md](docs/install-progress.md).
  - The boot and install screen (#618): `stormblock screen` draws the same
    record full-screen on the machine's display (DRM, simpledrm over the
    firmware's framebuffer): drive rows with bars, the steps, the ETA, the
    health strip, a red failure or a blue finished panel. F2 shows the log
    on tty8, F1 the screen again (the screen is on tty7). `/init` runs it on
    every boot; it follows switch_root into the node's root and draws
    stormpump's steps (`/run/stormpump/boot-progress.events`) until stormpump
    ends it at Ready (#638). `rd.stormblock.screen=off` runs none. Its look
    is `crates/screen-spec`, a `no_std` crate stormbootx's panel builds from
    too (#637). [docs/screen.md](docs/screen.md).
  - The SAS link (#642): every drive on a card, both sides (the drive's
    log page 0x18, the HBA phy facing it), sampled every minute, with the
    rate per minute and a level (`ok`, `degraded`, `failing`; a change logged
    at WARN). It is in each row of `GET /api/v1/storage/hba` and on
    `/metrics` as `storm_drive_link_*` (counters by side and phy, the rate,
    the level). The write test and the lay read it before and after.
    `linkRate` on a `storage.drives` entry, or `stormblock hba linkrate`,
    holds a marginal drive's link at a rate. The drive's own programmed
    maximum (mode page 0x19/1) is read with it (`drive_programmed_max`,
    `drive_hardware_max`). `linkRate` raises it with MODE SELECT when the
    drive's firmware programs less than its hardware can, and then the link
    negotiated and a minute of its counters are said (#646).
    [docs/storage-layout.md](docs/storage-layout.md#the-sas-link-both-sides-every-minute-642).
  - The read test (#652): `stormblock hba read-test`, `POST
    /api/v1/storage/hba/read-test`, and /init on an install with `storage:`.
    Every drive at once, read only: sequential 1 and 4 MiB reads through the
    block device (the kernel's DIF path) and through sg (the drive's own PI
    check), random 4 KiB reads, the caching, control, power-condition and
    exception pages and the background scan. Each drive's `level` is set
    against the best of its class (`ok`, `slow` below 80 %, `very_slow` below
    50 %), and lines starting `read-test` go on the console. A drive on no
    SAS card (SATA on the board, #661) is tested through its own block
    device. `stormblock hba write-cliff` writes a sustained sequential range
    (destructive, `--confirm`, refused on a drive in use) and says where a
    DRAM-less SSD's rate falls off (#661).
    [docs/storage-layout.md](docs/storage-layout.md#the-read-test-each-drive-against-its-class-652).
  - Drive error and PI-check counters (#648), sampled with the link every
    minute: the drive's error log pages (read, write, verify, non-medium),
    its grown defects (and a SATA drive's SMART pending and offline
    uncorrectable), and the kernel's sense lines for it: PI guard /
    application / reference tag checks the drive raised, apart from the
    card's EEDP errors. Rates, a level (`ok`, `degraded`, `failing`), each
    row's `errors`, health's `drive_errors`, `/metrics`
    `storm_drive_errors_total{kind}` and `storm_drive_defects{kind}`.
    [docs/storage-layout.md](docs/storage-layout.md#drive-error-and-pi-check-counters-every-minute-648).
  - The power button (#635): from early in `/init` until switch_root,
    `stormblock power-button` acts on the ACPI "Power Button" (a BMC's soft
    off): the storage engine and the screen stopped, a sync, a clean power
    off, said on the console. The rescue shell after a FATAL is covered too:
    a failed install is no longer ended by a hard cut.
  - `metadata` (#587): whether the volume record is kept, as
    `GET /api/v1/slabs/durability` (token) says it: `ok`, `stale` (slabs whose
    own region is full while the data directory's `metadata.v2` holds the
    record; not counted against `ok`) and `short` (slabs whose region cannot
    hold it). Read without waiting on the volume manager; while it is busy,
    the last complete report. A background refresh runs at most once every
    five seconds; the protected durability GET answers `503` until the first
    report is ready. The durability fault itself is read live, outside the
    manager lock (#824).
  And `"ublk_stuck"` (#337): every request a ublk device was handed and has
  not answered for 30 s or more, oldest first, with `device`
  (`volume:<id>`), `ublk` (`/dev/ublkbN`), `queue`, `tag`, `op` (`flush`,
  `write`, …) and `secs`. A `flush` there is a consumer's fsync that has not
  returned. Left out when there is none. A slow request alone leaves
  `status` `ok`, and the watchdog logs the list as a WARN every 30 s while it
  lasts. A request unanswered for 120 s or more is hung (#764): health adds
  `"ublk_hung"` (`requests`, `oldest_seconds`, `devices`) and `status` is
  `degraded`. The watchdog's line is then an ERROR with the kernel's
  blocked threads. `/metrics` has `storm_ublk_requests_unanswered`,
  `storm_ublk_requests_hung` and `storm_ublk_oldest_unanswered_seconds`.
  And `"drives_unanswered"` (#762): the other direction, the engine's own
  drives (a slab's device, the node-data set's ublk device included) with a
  request unanswered for 30 s or more, oldest first: `device`, `unanswered`,
  `oldest_secs`. Past 120 s `status` is `degraded`, and the watchdog logs
  `drive: HUNG: …`, naming the process that serves a ublk drive. `/metrics`
  has `storm_drive_requests_unanswered` and
  `storm_drive_oldest_unanswered_seconds`.
  And `"ublk_lost"` (#299): every ublk device this engine served that
  another process stopped or deleted (any process with CAP_SYS_ADMIN and
  `/dev/ublk-control` can; a privileged test pod did it to pvetest1's root),
  with `ublk`, `device`, `mount`, `how` (`stopped`/`deleted`), `since` and
  `boot`. The engine notices when the kernel aborts the device's queues while
  it is not stopping the device itself, logs an ERROR naming the volume and
  the mount, lets go of the device (so the other process's DEL_DEV
  completes) and sends no STOP/DEL of its own for that id, which may be
  another device's by then. A device it attached is replaced by the next
  attach of its volume; a boot device cannot be given back to a mounted
  filesystem, so `status` is `failed` (and the console says FATAL);
  otherwise `degraded`.
  And `"fds"` (#510): `{open, limit}`, this process's open file descriptors
  and its soft limit; past 80 % the log says so (WARN, once a minute). A
  serving engine (daemon, `boot-local`, `adopt-ublk`) starts with its limit
  raised: soft and hard to 65536 (within `fs.nr_open`) as root, else the soft
  one to the hard one (#522: an initramfs's PID 1 hands down 1024/4096). A
  ublk export holds ~8 fds plus 2 a queue (15 measured at four queues, 16 counted); `boot-local`
  and `adopt-ublk` count the whole set first and refuse it, FATAL, with the
  numbers, when it does not fit with 256 to spare, and an API attach that
  would not fit is refused, said, never half-made (`ci-fd-boot-verify.sh`).
  `boot-local`'s exports are each served on one thread, as `adopt-ublk`'s.
  And `"ublk_features"` (#505): `offered` (the kernel's ublk features),
  `used` (what the devices served were made with), `rings_tuned` and
  `rings_plain` (io_uring rings with and without SINGLE_ISSUER +
  DEFER_TASKRUN), and on zero-copy devices `in_place`, `copied` and
  `in_place_retried` (requests that went straight to the drive, took the copy
  path, and went in place but had to go round again by the copy path).
  And `"drives_unreachable"` (#391): every local drive whose I/O is failing
  with transport errors (a controller reset, a link down), with `path`,
  `since` (unix s), `last_error`, `retries` and `gave_up`. While `gave_up`
  is false the engine is riding it through: the I/O is retried with backoff
  and the ublk requests wait, for up to `STORMBLOCK_TRANSPORT_WINDOW_SECS`
  (60; 0 turns it off). `gave_up: true` means it did not come back in the
  window and its I/O now fails (ERROR in the log). Gone once an I/O goes
  through (`docs/durability.md` rule 14).
  A booting node asks this of every candidate address before it has a token.
- `GET /debug/stalls` and `/debug/locks` — public, read-only, no volume data
  (#269, #365): what the engine is doing when its API stops answering.
  `locks`: every engine-wide lock (the volume manager, the slab registry,
  the extent map, the `/v1` state and the ublk exports, #571) that is held or
  waited on, with **its holder by name** (an
  API request as `GET /api/v1/volumes (req 42)`, or a named task: `the
  flow-over`, `the eraser`, `rebuild of volume …`, `the serve reconciler`),
  how long, and its waiters; and every metadata persist in progress
  (generation, phase, age, slabs, whether its caller holds the volume
  manager, #358). `stalls`: requests in flight and the last watchdog lines.
  The watchdog (an OS thread that works when the async runtime is stuck)
  writes **one line per stalled request** (over 10 s, again every 30 s):
  the request, how long, and each lock it waits on with that lock's holder,
  age and waiters (`stall: GET /api/v1/volumes (req 42) for 23s: waits on the
  volume manager: held 41.2s by POST /api/v1/volumes/…/clone (req 39); 6
  waiting, …`). It never dumps threads or tasks on a timer (#365: on the Dell
  those dumps were the flood the log path dropped 21,191 lines of, the
  holders among them). Every holder and waiter also says **where it took the
  lock**, `file:line` (#752): a holder in no named activity is `task N` and
  was nothing more (pvetest3: `held 5384.1s by task 528007 (write)`). A write
  hold past 60 s is said once at ERROR, `lock: STUCK: …`, with that line,
  the kernel stacks of the engine's threads in uninterruptible sleep (at most
  8), and each drive with an I/O unanswered for 30 s or more (`drive I/O
  unanswered 30s or more: /dev/sdb 3 unanswered, oldest 61s`), which a
  request waiting on io_uring is, though no thread is in D (#752). `ublk:
  HUNG` carries the same drive list. It is not released: its holder is mid-change of a slot table and the
  extent map. **Lock order (#571):** the `/v1` state and the ublk
  exports are taken before the volume manager, never under it; a task that
  does otherwise is said (`lock: the volume manager is held by … across taking
  the ublk exports`), and the Kubernetes-shaped volume projections read the
  published catalog. Every lock hold or wait over 1 s is logged when it
  ends, with its holder (`lock: the volume manager was held 3.2s by …`,
  WARN over 10 s). Without the node token (#283) requests are named by
  route family (`/api/v1/volumes/…`), never an id, a name or a tag.
- `GET /debug/tasks`, `/debug/threads` — **the admin's only** (#365), on
  demand: every OS thread with its state and kernel stack; and, **only with
  `STORMBLOCK_TASK_DUMP=1`** (#368), every async task of the API's runtime
  with the `.await` it is parked on (a tokio task dump: the build sets
  `--cfg tokio_unstable` in `.cargo/config.toml`; one dump at a time,
  answering for 5 s). Tracing tasks while they serve I/O corrupted the
  scheduler on the Dell (11.98: a worker panicked in tokio's `state.rs:120`
  four seconds after the watchdog's dump), so it is off unless asked for.
- **A panic ends a serving engine** (#368): the daemon, `adopt-ublk` and
  `boot-local` abort on any panic, after saying it on stderr (every console)
  and in the record, with a backtrace whatever `RUST_BACKTRACE` says:
  `FATAL: <mode>: panic on thread '<name>': …; aborting so the supervisor
  restarts the engine`. stormpump restarts it, and `adopt-ublk` takes the
  ublk devices back. Never alive and silent. The line also goes to
  `/dev/kmsg` (#685). On a stormcos node the restart reads the engine's
  binary from `/pallets/stormblock`, a ublk device the dead engine served,
  so it comes back only while those pages are still in memory; 12.96's
  pvetest2 and pvetest3 did not come back (#685). So `adopt-ublk` sets its
  `oom_score_adj` to -1000 and says so (`oom: the engine's oom_score_adj is
  -1000 …`, or a WARN naming why not): under memory pressure the kernel
  takes any other process first. Each ublk device's
  current-thread runtime is named but never dumped (#334). `stalls` also
  names every zoned or drive-managed SMR disk the engine opened (#282).
- **A serving engine's code is never read from a volume it serves** (#805).
  `mlockall` keeps the pages it holds, but the kernel can still read a page
  of the file again. pvetest1 (14.16) had two engine workers in `D` in
  `filemap_fault` on `/pallets/stormblock`'s ublk volume. One of them held
  the extent map, the slab registry and the volume manager in an export's
  delete, and the read needed the extent map: 1669 ublk reads stayed
  unanswered for 39+ minutes. So the daemon, `adopt-ublk` and `boot-local`
  copy their binary into a sealed memfd at start, before any thread exists,
  and re-execute from it with the same pid and arguments (`engine: its code
  runs from memory, N MiB copied from <path> into a sealed memfd`). It costs
  the binary's size in RAM. A binary already on tmpfs or ramfs (the
  initramfs) is not copied. `STORMBLOCK_EXEC_FROM_FILE=1` keeps the file. A
  copy or exec that fails is a WARN, and the engine runs from the file. Any
  file mapping left on a ublk device is a WARN too. Health says
  `engine_code`: `memory`, `memory-fs` or `file` (with `engine_code_file`:
  the path and why).
- **A delete reads no slot entries under the extent map and registry**
  (#805). It reads them before taking the locks (#438, #475). If a table
  write moved the epoch in between, it lets both locks go, reads them again,
  and tries again, up to `PREREAD_TRIES` (3). Only after that does it read
  what is left under the locks, with a WARN.
- Golden slot repair reads table entries before changing in-memory ownership,
  then syncs the corrected entries after releasing the extent map and slab
  registry, retrying a changed table epoch. Its preflight count also reads slot
  tables outside the registry guard. Migration reads source owners and
  shares before its write guards, retries a changed table epoch before changing
  the map, and discards rejected destinations while their reservations keep
  them unavailable. It finishes their slot state and any erase entry without
  device I/O under the extent map or slab registry guard (#825).
- Every API request ends with one line (#365): `api: <method> <path>
  [?<keys>] <status> <ms>ms lock-wait <ms>ms caller <admin|node|client-cert|bearer|
  anonymous|open> peer <addr> agent <User-Agent> req <id>`, INFO (WARN at 5xx or from 1 s, so
  a slow answer's steps reach the console and syslog; health probes,
  `/metrics` and `/debug` at DEBUG). A request whose caller
  went away first is said too (`abandoned by its caller after Ns`).
  The path is followed by the query's keys, never their values (` ?kind,namespace`).
  `agent` is the client's own name (`-` when it sends none). It is followed
  by ` cond` when the request was conditional (`If-None-Match`, `?since=`),
  so a poller that could take a 304 and does not is named (#776).
  A clone, a delete and the volume and slab listings also say where the time went
  (#521): `steps check=0ms preread=0ms snapshot=0ms stamp=26ms readback=8ms persist=169ms`.
  Each step is the time since the one before. A request that owes a metadata
  persist ends with `handler=` (the rest of its handler) and then
  `owed_persist=` (the persist alone); an fsck says `snapshot=`, `check=` and
  `release=`.
- `GET /serve/v1/health` and `GET /serve/v1/ready` — public. `health` also says
  `allow_any_host` (#212): `false` (the default since v24.0.0) means an export
  that names no `host_nqn` admits no host. `ready` is 200 only
  when an attach would work now (slab open, metadata restored, targets
  listening, exports wired), else 503 with the blockers.
- `GET /api/v1/version` — public, two constants: `{"service":"stormblock",
  "version":…,"commit":…}` (#466). `version` moves only at a tag; `commit`
  changes with every build, so a caller compares it to see an engine
  upgraded. `build.rs` stamps it: `$STORMBLOCK_COMMIT` when set, else
  `git rev-parse --short=12 HEAD`, else `unknown`. Also on `/serve/v1/health`
  and `/serve/v1/status`.
- `GET /metrics` — Prometheus text, **needs the token**, on the daemon and on a
  node's engine (`adopt-ublk`, `boot-local`, `boot-iscsi`; it answered 500 there
  before #413). `GET /api/v1/discovery` (and its `cluster` verbs) answers 404 on
  an engine that runs no discovery, as a node's does (#413). Slab and drive gauges
  are refreshed at scrape time: `stormblock_build_info{commit,version} 1` (#466),
  `stormblock_slab_{capacity,allocated,free}_bytes{slab,tier}`
  and their `_total`s, `stormblock_drive_{capacity_bytes,healthy,media_errors,temperature_celsius,available_spare_pct,power_on_hours}{drive,serial}`;
  plus `stormblock_api_requests_total{endpoint,method}`, `stormblock_volumes_total`,
  `stormblock_{drives,arrays,slabs,exports,luns}_total`, `stormblock_capacity_bytes`,
  `stormblock_raid_{state,failed_members,rebuild_percent}{array,name}`,
  `stormblock_erase_pending_slots`, `stormblock_erased_slots_total{level}`,
  `stormblock_erased_bytes_total` (#286),
  the NVMe/TCP target's `stormblock_nvmeof_connections_opened_total{queue}`,
  `stormblock_nvmeof_connections_closed_total{reason}`,
  `stormblock_nvmeof_keepalives_total`, `stormblock_nvmeof_io_errors_total{op}`
  and the histogram `stormblock_nvmeof_io_seconds{op}` (#276),
  `stormblock_fstemplate_claims_total`,
  `stormblock_pool_*`, `stormblock_iscsi_sessions_*`, `stormblock_cluster_*`,
  `stormblock_replication_*`, and the serving layer's `stormblockmk_*` gauges.

## The API

Everything is on the management port, behind one bearer-token check
(`docs/auth.md`). The token is required by default: the engine takes
`api_token`, `$STORMBLOCK_API_TOKEN` or the token file, and mints one into the
token file if there is none. Open without a token: `/api/v1/health`,
`/api/v1/version` (#466), the
`/serve/v1` (and legacy `/mk/v1`) `health` and `ready` probes, and
`POST /api/v1/synonyms/boothost/<tag>/claim`, and beside it the boot intent's
`GET …/<tag>/intent` and `POST …/<tag>/installed` (#148), and the pending
command's `GET …/<tag>/command` and `POST …/<tag>/command/done` (#494). With an
`admin_token`, destructive requests need it. Since #274 there is always one
(minted into `/run/stormblock-admin/admin_token` when none is configured). A
destructive request takes the admin token or a Kubernetes bearer that a
SubjectAccessReview allows for `storage.storm.io`. Destructive means slabs,
arrays, spares, forge, sealed goldens and templates, seal, file/tar writes,
GC, `trim?apply`, `fsck?repair`, boot intents and commands, and other DELETEs. The node
token keeps the ordinary verbs: reads, create, clone, attach and detach, and
deleting an unsealed volume. Each destructive call is in `<data_dir>/audit.log`.
`admin_gate = "audit"` lets the node token through and logs it. See
`docs/auth.md`.

| surface | for |
|---|---|
| `/api/v1/scrub`, `/api/v1/volumes/{id}/scrub` | the scrub (#160, `docs/redundancy.md`): `GET /api/v1/scrub` (settings, the pass running and its progress, the queue, every volume in short), `DELETE` stops the pass running; `GET …/{id}/scrub` (its last pass: counts and findings), `POST …/{id}/scrub` (scrub it next; `409` for a single copy), `POST …/{id}/scrub/repair-parity` (the same, rewriting parity that does not match; destructive), `POST …/{id}/scrub/repair {extent, from}` (a chosen leg written over the extent's others; destructive). `mirror:3`+ is repaired by majority; `mirror:2` and parity are reported. Sealed volumes are inspected but no existing leg is rewritten; unseal before repair |
| `/api/v1/drives`, `/arrays`, `/shelves`, `/spares`, `/slabs`, `/rebuilds` | drives (open — what it holds is read: one carrying our slab format is adopted with its volumes, a blank or foreign one is offered (`offer`, `confirm`) and never formatted on its own, #154 —, `format` (`POST …/{id}/format {confirm: <serial, else path>, role?}`: a person formats an offered drive, one at a time, destructive; without `confirm`, 412 naming the risk), label, drain, health, smart, slabs, adopt; a node's system disk, the one its own slabs were opened from at boot, is listed with `"system": true` and read-only: close, drain, adopt, labels, health, emulate and a second open answer `409`, #133), RAID sets (create, `assemble`, `release` to another engine with nothing written to its members (#296), `grow` a RAID-1 into legs made larger (#318), members `{slot}/fail` and `/replace`, `scrub`, `rebuild` rate), shelf layout, hot spares, slabs and the pool (`durability`: `ok`, `fault` and each metadata slab's room; a slab whose own region filled while `metadata.v2` holds the record is `"stale": true` and not counted against `ok`, and is written again once a fifth of the volumes are gone, #583, #587; `{id}/slots`, `{id}/upgrade` to metadata format 2, #158; `rebalance`: `POST {dry_run (default true), pool, max_moves, max_bytes_per_sec}` plans moving extents from fuller slabs onto emptier ones of the same role and slot size, keeping each volume's legs apart at its rung, and with `dry_run: false` runs it in the background with only each extent's fence held and yielding to live I/O; `GET` its progress, `DELETE` stops it, #154), GC, rebuild queue |
| `/api/v1/volumes` | volumes (every `{id}` is the volume's UUID, its name, or a synonym: a name nothing answers to is `404`, one two volumes share is `409` naming both, #112): create (`id` to take a given one, #83; `placement`: a single-copy volume's layout, `affine` (the default: one drive while it has room) or `spread` (each extent on the most-free slab), #153, shown as `layout`), rename (`PATCH …/{id} {name?, namespace?, force?}`, destructive; a sealed volume only with `force` and never to another namespace, a name its namespace already has `409`, #219, #408), clone, digest (`GET …/{id}/digest`: a fresh uncached sha256 of a sealed volume's every byte; `?bytes=N`: the fresh plain sha256 of its first N bytes, #816; unsealed `409`, #271; and `seal`, the digest it was sealed with and this copy's verdict, #384), provenance (`PUT …/{id}/provenance {provenance}`: a sealed volume's builder's record, a map of short strings such as `repo`, `commit`, `build_id`, `build_vm`, `template`, `template_sha256`, `crates_csv_sha256`; once, by the identity that sealed it (a volume sealed before #816: the admin); the same map again `200`, another `409`, another identity `403`; or `provenance` in the seal's body. `sealed_by` and `provenance` are on the volume and the listing, beside `seal`; an unseal or a delete forgets them; kept in `<data_dir>/provenance.json`, #816), legs (`GET …/{id}/legs[?start=&limit=]`: each mapped extent's legs with their drive and the slot's byte offset on it, and a parity stripe's P/Q, for a reader that takes one good leg rather than reconstruct, #176), `ana` (the NVMe ANA state here, #83), seal and unseal (`DELETE …/seal` writes the unsealed record before allowing writes and returns an error if persistence fails), access, owner, redundancy, health, resync, `legs/clear`, tier, move (`POST …/{id}/move {to?: {slab|drive|array}, except?: {…}}`: onto a named slab, drive or array, or off one, online; `GET` its progress, `DELETE` cancels, `?release=true` clears the target; the target stays and new extents keep to it; `target` on create too; `docs/multi-drive.md`, #426), restripe, resize, attach (`transport`: `ublk`, `nvme_tcp`, or `vhost_user_blk` for a VMM on this node, `docs/vhost-user-blk.md`, #82), fsck, files, import (`file`, `url`, a blob store `blob`, or a sealed volume `volume` with `byte_len`, read in place and held against a delete until it ends, #733, #737), cidata (a vfat config drive: `{files, label?, keep_case?}`; paths keep their directories, `keep_case` writes the label and the names as given — cloud-init `CIDATA` by default, combustion `{"label": "combustion", "keep_case": true, "files": [{"path": "/combustion/script", …}]}`, #326), import, compose (`/compose`, `/compose/pallet`, `/compose/disk`, `/compose/slab`), `snapshots`, pull (`POST /api/v1/volumes/pull {from, volume}`: a sealed volume copied from a peer engine over NVMe/TCP, thin, a clone as a clone of its parent's copy, verified by the peer's seal sha256; `GET …/pull[/{job}]`; see "Pulling a volume from a peer", #656); placement is a field of `GET …/{id}` (and `?placement=true` on the list), not a route. The list carries a `generation` (and an `ETag`); `?since=N` or `If-None-Match` answers `304` when nothing it reports has changed. `?limit=N` gives at most N items and `count` is still every volume the filters match (`?limit=0`: how many; stormpump's probe sends `?limit=1`; only the items given are described, #776). It moves on every metadata persist and on what changes without one (#218): attaches and detaches on every transport (mounts too), slab presence, quarantine and failure, drains, the rebuild queue, RAID member states and owners. Not on `allocated_bytes`, a usage counter that moves with every write |
| `/api/v1/namespaces` | namespaces (#408, stormcentral#642): a volume belongs to one, `stormcos` (the default) or a family's (`nana`, …), shown as `namespace` on every volume (and the label `storm.io/namespace` on the kube projection). Create, clone (default: its source's), import and `POST /api/v1/goldens` take `namespace`; a name is unique within a namespace other than `stormcos` (`409 name_taken`); `?namespace=` narrows the list and says which volume a name on a `{id}` route means; a sealed volume's namespace never changes. `GET /api/v1/namespaces` (each namespace's `usage`: volumes, goldens, bytes = sealed volumes' allocated + the others' own; and its `quota`), `GET /{ns}`, `PUT/DELETE /{ns}/quota {max_volumes?, max_bytes?}` (destructive, `quotas.json`): past it a create, clone or import is undone and answered `403 quota_exceeded` with the numbers. A Kubernetes bearer is reviewed in the volume's namespace (docs/auth.md) |
| `/api/v1/release` | a release erase (#291, stormcluster#14): `POST {erase?, force?, dry_run?}` (destructive) answers what a release keeps (the release's sealed goldens, `system-data`), lays again from its golden (the release's unsealed volumes) and erases (everything else, unmarked included), and records a ticket in `stormblock-state` that `boot-local` runs at the next boot from the node's own disk, before anything is mounted; 409 with no state volume, a flow-over moving, or a remote host attached (#292, unless `force`); `GET` the ticket and the last report, `DELETE` cancels. docs/erase.md. One volume, `stormcert-data`, is laid again empty by the install-config's `erase: {volume, id, appliance?}` word, run by `boot-local` at the same point, once per id, refused on an appliance without the owner's word (#788, docs/erase.md) |
| `/api/v1/erase-word` | the erase word delivered to a running node with no shell (#791): `PUT {volume: "stormcert-data", id, appliance?}` (destructive) writes only the word to `stormblock-state` before answering 202 with its id and state; a retry of the current pending id returns the original durable word even if the local staging file is gone. A changed, cancelled or superseded id answers 409 `id_conflict` without changing the durable word (#820). A Kubernetes bearer review taking over 8 s answers 503 before any word is recorded. A word the boot would refuse answers 400; `appliance`, `already_run`, `not_a_node` answer 409. `GET` gives the waiting word, each id's outcome and the last boot's result; an unreadable durable record answers 500 rather than reporting no pending word; `DELETE` cancels the durable pending word. docs/erase.md |
| `/api/v1/erase-word/last` | open GET of only `{at,outcome}` from the durable state volume, readable after recovery even if the apiserver cannot review a bearer (#821); PUT and DELETE remain protected. [docs/erase.md](docs/erase.md) |
| `/api/v1/erasures` | secure delete (#286): the node's level, slots waiting, volumes being erased, and the audit record of every finished erase (`erasures.json`). `DELETE /api/v1/volumes/{id}?erase=once\|dod3\|dod7` asks for more than the default |
| `/api/v1/forge` | this node as its site's forge (#272): `PUT` the `[nvmeof]` settings (`listen_addr`, `nqn`, `allowed_hosts`, `allow_any_host`, `require_dhchap`, `require_tls`, `boothost_host_nqn`; admin token) starts the shared NVMe/TCP target live and keeps them in `forge.json`, served again at every start; `DELETE` (admin) stops accepting and keeps the node off (`forge.json` = `{"enabled": false}`), so its default does not turn it back on at the next start (#287); `POST /api/v1/forge/default` (admin) forgets `forge.json` and serves the engine's default now (a node: on, `from: default`, so a later engine with another default applies its own; the daemon: off), a repeat changing nothing, so a caller turning a node back on needs no copy of the default (#290); `GET` says `state` (`on`/`off`) and `from` (`default`, `persisted` or `config`), plus `source` (`default`, `api` or `config`). On a node (`adopt-ublk`) forge mode is on by default; on the daemon it is off unless kept. A day-2 switch: nothing chooses it at install (stormcos's install-config carries no forge role); stormcluster's day-2 operation calls it (stormcluster#16, #284). A target the command line or `--config` set up answers `409` |
| the maintenance image (#497, stormbootx's `maint`) | a boot claim with `"image": "maint"` (by the machine's own name, alias or `default` + MAC) answers that host's own clone of `boothost/maint`'s sealed target, `maint-<host>`. Its earlier `maint-<host>` clones are released as boot clones are, so two machines in maintenance never share one. The reply's `intent` is `maint`, and the host's record notes the claim. Its own boot clone, host golden, assignment and intent are left as they are. No `boothost/maint`: 404; any other `image`: 400. `maint`, like `default`, is no host: not listed, not claimable by name, not a host name or alias |
| a media golden (#739, stormbootx#260) | a boot claim with `"image": "<namespace>/<name>"` (a synonym, such as the registry's `media/<name>:<ref>`) or a volume id, both of a sealed volume. It may also carry `"extra": [<golden>, …]` (at most 8) and `"target": {"name"?, "size"}`. The host's own subsystem gets, in order: `medium`, a read-only clone of the golden (`media-<host>`); `extra`, a writable clone of each (`media-<host>-extraN`); and `target`, the volume an installer writes onto (`<host>-target` by default). The target is made empty on the first claim. Every later claim attaches that same target and none releases it, so it is still there to seal (`POST /api/v1/volumes/{id}/seal`) and adopt when the bake ends. A sealed target of that name: 409. The answer's `namespaces` lists `{role, volume, attach}` in that order. `volume` and `attach` are the medium's, and `intent` is `media`. The host's earlier media clones are released as boot clones are; `extra` or `target` without a media image: 400 |
| boot commands (#494, stormbootx#167) | one pending command a host, beside its intent, for a machine whose BMC answers nothing: `PUT /api/v1/synonyms/boothost/<name>/command {command, args, id?, issued?, by?, host?, sig?}` (admin). The verb is one of `reboot`, `poweroff`, `boot-next`, `install`, `local`, `retry`, `hold`, `inventory`, `format`, `maint`. The id grows per host: minted when not given, refused at or below one the host has had. `sig` is kept as given and checked by stormbootx. `GET …/command` (open, any name or alias) answers it, or a 404 with `next_id` and the last result. `POST …/command/done {id, result}` (open) clears it and keeps the result (text, 16 KiB), and a repeat answers again. The host record (`GET /api/v1/boothost/<name>`) shows `command`. `stormboot-serve` has the same routes, with no token |
| boot overrides (#354) | not a route of its own: a machine's boot override is stormipmi's (stormipmi#70), and forge reads it at every boot claim and `GET …/boothost/<tag>/intent` when `[management] boot_override_url` (`$STORMBLOCK_BOOT_OVERRIDE_URL`) names stormipmi. Acted on when `actor` is `forge`:<br>• `hold`: the claim is refused (423) and nothing is reported.<br>• `install` with `release`: `boothost/<tag>` is pointed at that published release and the intent set to `install`; reported `ok` when the disk is laid (#220), or `failed` when the forge has no such release.<br>• `local`: intent and claim say `local`, and the initramfs boots the disk.<br>• `recovery`: the claim says `recovery`, and the initramfs boots the claimed image and touches no local drive.<br>`local` and `recovery` are reported when the initramfs's own claim (agent `stormblock-initramfs`) is served. Results go to stormipmi's `…/override/result` with `boot_override_token_file`. The host record shows the applied override (`boot_override`). `boot-claim` writes `/run/stormblock/override` |
| `/api/v1/forge/trust` | forge's trust for the nodes that boot from it (#381, stormcos#486). `PUT {ca, url?, bootstrap_token, apiserver_ca?, crl_url?}` (admin; forge's stormcert) keeps forge's CA (PEM), its apiserver URL (default `https://<advertised>:6443`), a bootstrap token that may only create `storm.io/forge-node` CSRs, and the CA forge's apiserver's serving certificate chains to when that is not the forge CA (#540), in `forge-trust.json` (0600). Every boot claim then answers `forge_trust`, and `boot-claim` writes `/run/stormblock/forge/` (`ca.crt` 0644, `url` 0644, `bootstrap.token` 0600, `apiserver-ca.crt` 0644 when there is one and removed when there is none, `crl-url` 0644 likewise (#780: forge's CRL URL when its stormcert names one, `[forge] crl-url`; the node's agent reads it over the URL it would derive from `url`), `from` = `claim <forge>`, written last). `apiserver-ca.crt` only verifies that apiserver; it is kept apart because `ca.crt` also seeds a client trust root on every node. A node with forge mode on writes its own (`url` `https://127.0.0.1:6443`, `from` = `self`) when its trust is set and at every start, never over what a claim wrote. Reviewed as `settrust` on `forge` for a Kubernetes bearer (#555; `DELETE` stays `destroy`). `GET` never shows the token; `DELETE` (admin) forgets it. No forge and no claim: the directory is absent |
| `/api/v1/boothost` | boot hosts by DNS name: list (`?unnamed=1`: booted the default, not named yet, #200), find by name or alias, `PUT {aliases}`, `POST …/rename` (#199); `PUT/DELETE …/tpm` (admin) and `GET …/attestation` (#216); `DELETE /{name}`: the host record and its `boothost/` and `hostgolden/` synonyms (#416; its creator or the admin, #422) |
| `/api/v1/fstemplates`, `/moves`, `/synonyms`, `/releases` | templates and blanks (the list carries an `ETag` and answers `If-None-Match` with `304` while nothing changed, #776; `{id}/clone`, `{id}/claim`), offline moves, names and boot claims, published releases (`index.html`, `manifest`, `notes`, `changes`) |
| `/api/v1/pallets`, `/images` | pallets on drives (reads also on the disks the slabs came from, e.g. a netbooted node's claimed clone, #314), image build/convert/inspect (build and convert destructive, #393: the output is a file inside the images directory, `[images] dir`, by default `<data_dir>/images`, or a ublk device this engine created by an attach, raw only and not mounted; anything else `400`) |
| `/api/v1/nvme-hosts` | the keys hosts prove themselves with over NVMe/TCP (#822): `POST {host_nqn}` (admin) enrols a host and answers its DH-HMAC-CHAP secret and TLS PSK once, `DELETE /{host_nqn}` (admin) takes them away, `GET` says who holds which, the node's rules and the hosts that connected without; [docs/nvme-access.md](docs/nvme-access.md#enrolment) |
| `/api/v1/exports`, `/luns`, `/sessions`, `/discovery`, `/cluster` | engine exports, iSCSI LUNs and sessions, discovery (`/discovery/cluster`, `…/join`, `…/leave`), cluster (`nodes`, `nodes/{id}`, `status`, `heartbeat`) |
| `/raft/{vote,append,snapshot}` | openraft RPCs between cluster peers (feature `cluster`) |
| `/api/v1/stormfs` | the StormFS data path (`docs/stormfs-api.md`) |
| `/api/v1/blobs`, `/api/v1/blobstore` | the content-addressed blob store (#732, `docs/blobstore.md`), the registry's OCI blobs (stormblock-registry#241): `PUT …/blobs/sha256:<hex>` (hashed as it lands: `201`, `200` held already, `400` a mismatch, `507` the pool full, nothing kept on either), `GET` with `Range` (`206`), `HEAD` the stat, `DELETE` (`deleted`; a read in flight finishes; the node's token), `GET …/blobs?after=&limit=` paged; upload sessions `POST …/blobs/uploads`, `PATCH …/uploads/{id}` at the session's length (`416` otherwise), `PUT …/uploads/{id}?digest=` to verify and seal, `DELETE` to abort, kept across a restart; `GET /api/v1/blobstore` (`used_bytes`, `pool_free_bytes`, counts), `POST\|GET …/blobstore/scrub`. One thin volume, `stormblock-blobs`, in the data slabs: whole slots for a blob's body, its tail packed with others in 4 KiB blocks. **A source by digest** (#733): a pallet member `"source": "blob", "digest"`, an import's `"blob"`, an image-spec member's `blob`, read in place and held against a delete until the operation ends; not held: `404` naming it. A sealed volume is a source the same way (#737): an import's `volume` + `byte_len`, an image-spec member's `volume` + `byte_len`, the ESP's `from_volume` + `byte_len` (`docs/blobstore.md`) |
| `/v1` | the CSI / orchestrator contract (`contract/`): volumes (`GET /v1/volumes/{key}` takes a `/v1` id or a volume's name, #699), snapshots, `group-snapshots`, attach/detach, `nodes/capacity`, `placement` (create takes `placement.array_id`, `slab_id` or `drive`, exactly one, on this node: a slab or drive that cannot hold it is `409`, one this node lacks `507`, #426), `prestage`, `fence`, `promote`, `dual-attach`; the backup primitives (stormstorage#46, stormvm#31): `GET /v1/snapshots/{id}/changes[?base=]` (#399) and `POST /v1/snapshots/{id}/ship` → `/v1/ship-jobs/{id}` (#400), below |
| `/serve/v1` (and `/mk/v1`) | the serving layer: `health`, `ready`, `status`, `volumes` (list, create, delete), exports, tar, raw, trim |
| `/apis`, `/apis/storage.storm.io`, `/apis/storage.storm.io/v1` | API discovery, then Kubernetes-shaped `volumes`, `slabs`, `drives`, `nodes`, with `?watch=1` and `labelSelector` (`k=v`, `k!=v`, `k`, `!k`). A Volume's `status` carries `owner`, `consumer`, `inUse`, `attachments[]` (`transport`, `device`, `mountedAt`, `target`, `port`, `lun`, `nsid`, `state`, `remote`) and `kind` as the REST listing does (#649), and `attach`, the same list with `deviceHint` on a ublk entry (#658; it was one object or null, from the engine's own exports only), and its labels `storm.io/kind` and `storm.io/owner-kind`: `kubectl get volumes -l storm.io/owner-kind=Pod`, `-l '!storm.io/owner-kind,storm.io/kind=volume'` for orphan clones, or `?unowned=true` |
| `PATCH /apis/storage.storm.io/v1/volumes/{id}` | `spec`: `redundancy`, `sealed`, `access`, `retention`, `resync`, and `sizeBytes` (#655), which grows the volume: thin, never smaller (`422`), never a sealed, exported or mirrored one (`409`). Its ublk device is told the new size, a boot device the engine adopted as well as an attached one; a device that cannot be told refuses the grow (`409`, reason `DeviceCannotFollow`) and the volume stays as it was (#883; `PATCH /api/v1/volumes/{id}/resize` and a `/v1` expand do the same). An ext4 mounted on it, in any mount namespace (reached through `/proc/<pid>/root`, #690), is grown online (`EXT4_IOC_RESIZE_FS`); anything else (an XFS) is left to the service that mounts it. `grow` (#690) sets or clears the volume's grow policy (below). `status.capacityBytes` follows, and the PATCH's answer carries `status.lastResize` (`from`, `to`, `device`, `filesystem`) |
| `/apis/storage.storm.io/v1/replications` | `Replication` (#656): sync this engine's store from a peer engine, once or following it; create, replace, patch, delete are the admin's. See "Replication" below |
| the cluster's apiserver | The engine writes its `Volume`, `Replication` and `NodeInstall` objects there as CRDs (#655, #623, `deploy/crds.yaml`), takes back a spec changed there, and makes the `Golden` objects asked of it (#743). See "On the cluster's apiserver" below |
| `/ui`, `/` | the old web UI, only with `--features ui`: behind the token like the API, and its forms (create, delete) behind the admin gate (#166) |



`GET /api/v1/volumes/{id}/legs` reads a published map and slab-description
generation. `start` and `limit` page mapped extents; the response retains
failed or missing leg state, parity, and drive byte offsets while a map move
is being published. The GET does not wait for the global extent-map lock. The
publisher copies one requested volume per extent-map guard, independently of
other detailed reads. An idle detailed-read group expires after 60 seconds;
the next request starts a fresh publication.

## Backups: a snapshot's changes, shipped (#399, #400)

The two engine primitives behind stormstorage#46's backup tier and
stormvm#31's VM backups. The engine does the data path; the caller decides
when and keeps the points.

**`GET /v1/snapshots/{id}/changes[?base=…][&page=N&limit=M]`** (#399).
`{id}` and `base` are a `/v1` snapshot, a `/v1` volume, or an engine volume
by id or name (#130), so this works on a head a promote moved the array
to. It answers `{extent_size_bytes, size_bytes, changed_bytes, zero_bytes,
ranges_total, page, next_page, ranges: [{offset, length, zero}]}`:
- without `base`, the extents `{id}` maps;
- with `base`, the extents whose location differs;
- `zero: true` where `base` maps an extent `{id}` does not.

The extent maps only, never the data. Contiguous extents of a kind are one
range. The GET reads a published map generation: a compared pair is copied
under one extent-map guard, separate from other requested volumes. A write
becomes visible when the background publisher finishes its next pass. The GET
does not take the volume manager or extent-map lock.

**`POST /v1/snapshots/{id}/ship`** `{target_uri, base?, max_bytes_per_sec}`
(#400) answers 202 with a job. It needs the admin token, since the
snapshot's bytes leave the engine, as with a live mirror.
- The target is opened as a remote drive (`nvme-tcp://host:port/<nqn>?nsid=N`,
  `&hostnqn=` or this node's host NQN), and only the ranges the changes
  report are written, at the same offsets.
- A `zero` range is WRITE ZEROES with deallocate, so a thin target stays
  thin. An older target that refuses the command gets zeros written, said
  once in the log.
- Then a flush, and the target is closed.
- The cost is O(changed bytes), throttled by `max_bytes_per_sec` (0
  unlimited).

The job: `{id, state: copying|done|failed, bytes_total, bytes_done,
zero_bytes, ranges, message, next_offset, …}`.
- `GET /v1/ship-jobs/{id}` reads it.
- `DELETE` cancels it: `failed`, `cancelled: …`, and the target is not
  consistent.
- Jobs are kept in `<data_dir>/ship-jobs.json`, their progress saved every
  64 MiB after a flush of the target. After a restart a copying job resumes
  from there, or reads `failed` when its snapshot is gone. A job that
  existed is never a 404.

The engine's own NVMe/TCP target does WRITE ZEROES now (ONCS bit 3). With
DEAC the range is deallocated first, then zeroed.

### Revoked client certificates: the live list (#773)

A node-CA client certificate whose SHA-256 (of its DER) is a key of the
ConfigMap `storm-block/stormblock-revoked-clients` is no credential: a
request with nothing else answers `401`. The engine reads the list through
`[management.kubernetes]` every 30 s, so stormcentral's `forge credential
revoke` (which writes the entry, stormcentral#1996) takes effect within a
minute, on open connections too. `[management.kubernetes] revoked_clients =
"<namespace>/<name>"` moves it. A missing ConfigMap is an empty list. While
the list cannot be read (no good read in 90 s), a stormcentral credential
(`O=stormcentral:credential`, CN `sc-cred-…`) and a named forge client are
refused; the node's own certificates are checked against the last list read.
Health: `revoked_clients: {listed, known, error}`. `docs/auth.md` has the
details. `deploy/crds.yaml` includes a Role scoped to `get` on this one
ConfigMap and binds the engine ServiceAccount in `storm-block` and
`kube-system`; stormcos must deploy that RBAC for named clients to work.

### Named forge client certificates (#772)

A tool on forge (the owner's drive tool, ktest, later the installer) holds a
client certificate stormcentral issued from the node CA (stormcentral#1996):
`CN=forge-client:<name>`, one O per scope, `stormcentral:forge-client:read`,
`…:map`, `…:seal` (stormcos#1709). It is **never** the node token's tier:
each request is put to the one scope it needs, and a SubjectAccessReview asks
the node's apiserver whether that CN and those O groups may `<scope>`
`storage.storm.io` `forge-clients`; stormcos binds each O to just its verb.

| scope | reaches |
|---|---|
| `read` | `GET /api/v1/volumes`, `/api/v1/volumes/{id}` and its `health`, `lineage`, `legs`, `attach`, `digest` (#816); `GET /api/v1/exports`, `/api/v1/exports/{id}` |
| `map` | `POST /api/v1/volumes`, `POST …/{id}/clone`, `POST`/`DELETE …/{id}/attach`, `POST /api/v1/exports`, `DELETE /api/v1/exports/{id}` |
| `seal` | `POST /api/v1/volumes/{id}/seal`, `PUT /api/v1/volumes/{id}/provenance` (#816) |

Anything else is `403` (`… is in none of them`), with no review; a scope the
review refuses is `403` with the apiserver's reason; no
`[management.kubernetes]`, `403`. A certificate the node CA's CRL
(`tls_client_crl`) revokes is `401` from its next connection, the CRL re-read
with no restart; so is one on the live list (#773, below); an expired one is refused at the handshake. The volumes it
makes are recorded as `forge-client:<name>:sha256:<16 hex>`'s, its seals and
refusals are in the audit log.

`GET /api/v1/forge-clients` (node token, or a node-CA certificate of the node
token's tier such as stormcentral's) lists each named certificate seen, by
serial: `name`, `serial`, `fingerprint`, `scopes`, `not_after`, `expired`,
`first_seen_at`, `last_used_at`, `last_allowed_at`, `last_refused_at`,
`last_request` (`POST /api/v1/volumes/{id}/seal`), `last_decision`, `uses`,
`refused`, `revoked_seen_at`. `GET /api/v1/forge-clients/{name}` (`drive-tool`
or `forge-client:drive-tool`) one name's serials; never seen, `404`. Kept in
`<data_dir>/forge-clients.json` (0600); no certificate material.
[docs/auth.md](docs/auth.md#named-forge-client-certificates-772).

### A store's per-node backup credentials (#693)

A node's VM backups go to a store: another node's engine, forge1's by
default (stormcos#1027, the owner's B). The store's admin token never leaves
the store. The store's engine mints a bearer for **one node's backups
alone** instead, and keeps only its sha256 (`<data_dir>/backup-credentials.json`,
0600).

- `POST /api/v1/backup-credentials {"node": "server8"}` (admin token):
  `201 {node, principal: "backup:server8", token, replaced}`. The token
  (`sbbk-…`) is answered this once. Minting again for the node replaces it,
  and the old one stops working. A name that is not a DNS name is `400`; an
  engine with no data directory refuses (`409`).
- `GET /api/v1/backup-credentials` (node token): who holds one, with
  `created_at`, `created_by`, `last_used_at`, `uses` and `objects` (the
  volumes and points it made that are still here). Never a token.
- `DELETE /api/v1/backup-credentials/{node}` (admin token): revoked at once.
  The node's backups stay, and a credential minted for the node again
  reaches them.

The bearer is the principal `backup:<node>`. It reaches the calls a backup
and a restore make on a store (stormvm's `backup::Transfer`) and nothing
else; anything else is `403` naming this list:

| verb | for |
|---|---|
| `GET /v1/volumes/{id or name}` | a backup's target volume |
| `POST /v1/volumes` | a blank target: no `source`, not `secret`, `owner.kind` `VirtualMachineBackup` |
| `DELETE /v1/volumes/{id}`, `DELETE /api/v1/volumes/{id}` | a target too small for a grown disk |
| `POST /v1/volumes/{id}/attach` (`transport: nvme_tcp`), `…/detach` | the target served for the node's ship |
| `GET`, `POST /v1/group-snapshots` | its points (the list has only its own), and a point of its own volumes |
| `GET`, `DELETE /v1/group-snapshots/{id}` | read or prune a point |
| `POST /v1/snapshots/{id}/ship`, `GET`, `DELETE /v1/ship-jobs/{id}` | a restore: a point's member shipped to the node |

**Whose, by creator.** stormvm's names carry no node
(`<ns>.<vm>.<disk>.backup`, `<ns>.<vm>.backup.<name>`), so the scope is not a
name prefix. What a backup bearer makes is recorded as `backup:<node>`'s
(the creator record, #422), and every call that names an object reaches only
one recorded so: another node's volume, point, snapshot or ship job, or a
volume the store made for itself, is `403`. A volume or point name another
holds is `409`, never handed back.

**Seen.** Every call is in the audit log as `backup:<node>`, allowed or
refused, and logged with its node. `/metrics` counts them:
`storm_backup_credential_requests_total{node, result="allowed|refused"}`.

stormcentral puts the minted bearer into a test machine's install-config
`backupStores`, and the kubelet presents it to the store (stormcos
INSTALL-CONFIG.md). storminstall does not write one yet, so a site it
installs gets no store credential (storminstall#53).

## stormdist: goldens out on an ISO, and back in (#442)

[stormdist](https://github.com/glennswest/stormdist) (format 2) carries a
release, or a forge backup, as a signed ISO of content-addressed chunks of
each golden's allocated ranges. This engine's side, under
`/api/v1/stormdist` (every verb but `GET` needs the admin token):

**`GET /goldens/{volume}`**, a sealed golden by name or id, is a stormdist
recipe `Input` without its `image`:
`{name, component, commit, size, device_sha256, ranges: [{offset, length}],
allocated_bytes, extent_size_bytes, provenance_from, volume_id, content}`.
- `ranges` are its extent map (sorted, contiguous extents merged); nothing is
  read for them.
- `device_sha256` is a fresh uncached SHA-256 of every byte of its size; a
  cached hash cannot authorize export or reuse when a physical leg changed.
  A golden with a recorded digest refuses export if its current bytes differ.
- `component`/`commit` come from its `goldens.json` provenance
  (`provenance_from: record`), else from its name,
  `golden-<component>-<commit>` (`name`); with neither it is 409.
- Its bytes are `content` (`GET /api/v1/volumes/{id}/content` with `Range`).
  Sealed, they cannot change between range reads. A download stops if the
  volume is unsealed and resealed while it streams.
- An unsealed or secret volume is 409.

**The forge inventory**, `<data_dir>/stormdist.json`, is what a backup ISO
carries as its `FORGE.toml`: retention roots and signed release catalogues.
- `GET /forge` returns `{forge: {roots, releases: [{release,
  signature_hex}]}, missing_roots}`.
- `PUT /forge/roots {roots}` replaces the roots.
- `POST /forge/releases {release, signature_hex, key?}` keeps a
  `RELEASE.toml`'s exact bytes and signature. The release is parsed and
  validated; with `key`, the signature is checked against it.

**`POST /restores {iso, base?, key, mode?, flavour?, current?}`** answers 202
with a job; `GET /restores[/{id}]` reads it (`running|done|failed`, `report:
{written, kept, bytes_written, steps}`, `error`). The job is stormdist's own
`restore` (mode `restore`, every golden and the forge inventory), `install`
(a full ISO's `flavour`) or `upgrade` (diffs from `current`, the installed
release's identity), run against this engine.
- `iso` is a file or a block device on this node (`/dev/sr0`, a USB stick): mkfs-iso v0.1.1 sizes a block device (mkfs.iso.rs#35).
- `base` lists a diff ISO's bases, oldest first.
- `key` is the pinned Ed25519 public key (hex). A key from the media is never
  used.
- The media is verified first: signatures, manifests, the base's identity,
  and every chunk and device hash. A wrong key, a corrupt chunk or a diff on
  the wrong base fails here, before anything is written.
- Each golden is written into an unsealed staging volume
  (`stormdist-staging-<txn>-<golden>`). At commit each is flushed and sealed,
  and the engine's own copy is digested. It must equal the manifest's
  `device_sha256`, or nothing is published.
- Then every golden takes its name in one metadata persist
  (`VolumeManager::publish_sealed`), all or none. Then the goldens'
  `goldens.json` records are written, then the inventory: the ISO's
  catalogue, and a backup's roots and catalogues.
- Any failure deletes the staging volumes. One left by a restore cut short
  (a power cut) is deleted when the next begins.
- A golden already here, sealed, with the same size and digest, is kept and
  not written: a repeated restore writes nothing. One here with other content
  refuses the restore.
- One restore runs at a time.

Tested end to end in `tests/it/integration_stormdist.rs`: stormdist's own
`make` and `diff` build the ISOs from this engine's export. The restore runs
on a running engine.

**An install from the release ISO** (owner's option 1 on #442: the ISO
carries each flavour's composed, tested disk, flowed over exactly as a forge
clone is):
- **`stormdist://<iso>?flavour=<f>&key=<file>`** (`drive::isodev`) is a drive
  like any other. It reads the flavour's disk off the ISO: the flavour's
  member named `stormcos-sno` (cilium) or `stormcos-sno-<flavour>`, by golden
  name or component (stormcentral#1556; a stormdist name has no dots, so the
  disk goes on the ISO under its component's name). `member=<name or
  component>` names another.
- The catalogue's signature is checked with the key file (64 hex digits)
  before anything is read. Every chunk is checked by its sha256 on every
  read, and a changed chunk fails its read. Holes read as zeros, and 16
  verified chunks are kept.
- Writes are kept in this process's memory, in 4 KiB pages, and never reach
  the ISO: the node runs from the disk while the flow-over copies it.
- **`/init`**: `rd.stormblock.iso=<device>` (or `auto`, the first CD with
  media) asks no appliance. Its claim is that `stormdist://` source, the
  flavour the install-config's `networking.networkType` (cilium when none),
  the key `/etc/stormblock/release-key.pub`, built in from
  `STORMBLOCK_RELEASE_KEY` (64 hex digits) by
  `scripts/build-stormblock-initramfs.sh`. With no key, an ISO is refused.
- From there it is the forge path unchanged: `slab holds` (the same release
  boots the disk), the install over the node's disk, boot-local's flow-over.
  The ISO stays attached until the flow-over ends, because the device stays
  open until then.
- `tests/it/integration_isodev.rs`: a laid system drive with a volume, made
  into an ISO by stormdist's `make`, reads back byte for byte, and its slab and
  volume adopt from it. A write reads back with the ISO untouched. A wrong
  key, a flavour with no disk and a corrupt chunk are refused.
  `tests/initramfs-iso.sh` covers `/init`'s claim.
- **From a CD or USB stick:** a block device is read like a file since
  mkfs-iso v0.1.1 (mkfs.iso.rs#35), taken here by a `[patch]` until
  stormdist's own pin carries it (stormdist#25).
  `ci-isodev-blockdev-verify.sh` attaches a release ISO to a QEMU guest as a
  CD (`/dev/sr0`) and as a raw disk (`/dev/vda`) and finds the flavour's slab
  and its volume through `stormdist:///dev/…` on each.

## Pulling a volume from a peer

`POST /api/v1/volumes/pull` (#656) copies one volume from a peer engine,
by id or name, over **NVMe/TCP**. It is the transport a registry sync
stands on: the registry's Replication (stormblock-registry#186) asks for
one image's golden at a time. The master, 2026-11-18: "the forge sync is
registry to registry … stormblock's part shrinks to the transport primitive".

```json
{"from": "http://forge.g16.lo:9090", "volume": "golden-stormpanel-25da1f262ed5",
 "name": null, "namespace": null, "parent": null, "owner": null, "bandwidth_mibps": 0}
```

`from` and `volume` are required. `name`, `namespace` and `owner` default
to the peer's. `parent` names a volume here: the copy of the peer volume's
parent, when its name differs. The answer is `202` with a job; `GET
/api/v1/volumes/pull` lists the jobs, and `GET …/pull/{job}` reads one.

How a pull runs:
1. The peer's `GET /api/v1/volumes/{id}/legs` names the extents the volume
   maps.
2. The peer serves the volume read-only to this node's host NQN. This is
   #328's attach: its per-host subsystem, with the DH-HMAC-CHAP secret it
   hands out.
3. The engine's own initiator reads only the extents that need to move. It
   keeps up to 4 ranges of up to 8 MiB in flight ahead of the ones being
   written, and writes up to 4 of them here at once (#776: forge1's copies
   spent 70% of their time writing one range at a time onto four HDDs).
4. The peer's namespace is let go of when the copy ends, however it ends.

The volume is made under the volume manager's lock, and its record is
written with no lock held (#776). The seal checks the golden's slots with no
lock held too. Before #776, forge1's lock was held 1-2 s for each copied
volume, once 53 s, and every API request waited behind it.

What the copy is:
- **Thin.** Only mapped extents are read, and holes stay holes.
- **A clone stays a clone.** When the volume's parent is here already
  (`parent`, or the peer parent's name and namespace, sealed here), the copy
  is a copy-on-write clone of it. Only the extents the volume holds of its
  own are read, and an extent its parent maps and it does not is zeroed. A
  clone never arrives flattened.
- **Kept:** names, namespace, LBA size, filesystem record, owner,
  blank-ness and the seal.

The job says what moved: `virtual_bytes`, `peer_allocated_bytes`,
`bytes_total`/`bytes_done` (read over NVMe/TCP), `extents_copied`,
`extents_shared` (with the parent's copy), `extents_zeroed`, and
`allocated_bytes` here once done. The engine logs the same line.

**Where the time went** (#776). `times` on the job gives seconds by step:
- `legs`: the peer's extent list;
- `create`: the volume made here and recorded;
- `attach`: connected over NVMe/TCP, an export on the peer;
- `read`: waiting on the peer's next range;
- `write`: waiting on the writes here;
- `flush`: the zeroes, the flush and the namespace;
- `readback`: the copy read back for its sha256;
- `seal`;
- `release`: the peer's export let go.

A Replication logs a line for each volume with these steps and its MB/s. A
timer of the pass's own logs, each minute, where the pass stands: volumes an
hour, MB/s, the hours left, which steps the copies' time went to, and the
volume being copied now with the step it is in and for how long. The line
comes even while one copy takes long, so a pass that stops moving says where.
Before, it came only as a volume ended: forge1's pass of 2026-12-16 went
silent after its second volume. The object's status carries the same:
`current`, `step` and `stepSince`. At its end the pass logs its sums. A
generation runs once at a time: a `put` with an unchanged spec no longer
starts a second pass beside the first. The record of what arrived
(`replications.json`) is written by a thread of its own, never in the pass's
path; a write past 30 s is said.
Each range a copy reads from the peer has a 60 s deadline: past it the item
fails, naming its bytes, extents and the target, and the pass goes on.
`readback` reads the copy here at full speed, 4 extents in flight. It is not
the digester's background read, which waits for the API to be still before
each extent (up to 30 s) and takes a quarter of a rotating disk. On forge1
that wait was 74–98% of a pass: 1,477 s for a 49 MB golden while the
registry imported beside it (#776). A fresh volume's write over whole
slots takes up to 8 of them together and writes them at once, mapping them
once all have landed; one slot at a time under the volume's lock, a copy
wrote at queue depth 1 (~7 MB/s on forge1's HDDs).
A pass runs up to 4 copies at once, in the order chosen; a clone waits for
its parent's copy (#810). Each copy's fixed steps took 0.5–1.5 s, one after
another. Its minute line names the copy longest in its step and how many
more are in flight. A copy with no parent here, of whole 64 KiB chunks,
takes its sha256 from the bytes as it writes them and skips `readback`. The
digest is checked against the peer's at once; it is `unchecked` until the
background digester has read the copy from the drives and marked it
`intact` or `mismatch`. A clone copied onto its parent here is still read
back before its seal.
A composed volume (a pallet, a system slab or install media, laid out by
`compose` from goldens) is made here from what is already here, not copied
(#812). Its peer extents' slots (`/legs`) are matched against the slots of
the volumes this node has copied from that peer: each match is shared from
the copy here (`share_some`, a reference more on the slot), and only the
extents nothing here holds are read. A pass reads the extents of the
volumes it copied before once, at its first volume with shared extents,
and adds each copy as it lands; `POST /api/v1/volumes/pull` uses the peer's
goldens, media and blanks that are here by name. No record names a
composition's members, and on the peer a member and its composition both
list those slots as shared. So either may be the donor: whichever arrived
first is copied and the other shares from it. A copy that still reads
extents a shared-only volume holds on the peer says how many. The seal's
sha256 is read back and checked against the peer's.
A volume of the peer's name already here, pulled by name or copied by an
earlier pass, is held and counted done when it is sealed, of the peer's
size (or rounded up to a whole extent) and of the peer's sha256 when the
peer gives one. It is read as it is when the pass reaches it, not as at the
pass's start. One a pull is copying now is left for the next pass. Anything
else of that name is an error that says why, and is never overwritten
(#813).
`/metrics` has `storm_replication_step_seconds{replication, step}`.
It also posts Events on its object (#660), in `default` as for any
cluster-scoped object: `Started` when a pass starts, `ItemFailed` for each
volume that fails, and `Synced` or `ItemsFailed` when the pass ends (`Failed`
when the pass cannot run at all). The engine needs `create` on `events`
(`deploy/crds.yaml`'s ClusterRole).

A closed peer is reached with `from.credentialSecret` and `from.caSecret`
(#660). Each names a Secret, as `name` in kube-system or `namespace/name`.
The credential Secret holds `token` (sent as a bearer), or `tls.crt` and
`tls.key` (a client certificate). The CA Secret's `ca.crt` is trusted instead
of the node CA. The engine reads them from the apiserver on each pass
(`deploy/crds.yaml`'s Role grants `get` on Secrets in kube-system only). A
Secret it cannot read fails the pass and says why.

**Verified by sha** (owner, 2026-11-18: "each has a sha, we can verify by
sha"). A volume's answer carries `seal`, its seal digest (#384): the
`sha256` of its content in the `sb-seal-1` scheme, which hashes the
content wherever its extents are, so a copy and its source compare. The
copy is read back here and hashed before it is sealed:
- `peer_sha256` (the peer's `seal.sha256`), `sha256` (the copy's),
  `verified` (equal) and `verified_against: "source"` are on the job, and
  the log line ends with them ("verified against the source").
- A different sha deletes the copy. The job reads `failed`, naming both.
- A peer that gives no digest (an engine before `seal` in the volume's
  answer, such as forge's 24.2.2, or one whose digester has not reached the
  volume yet; #815) is still checked: the bytes are hashed as they are read
  from it, the copy is read back and hashed, and it is sealed with that sha
  only when the two are equal (`verified_against: "stream"`, "verified
  against the stream"). A copy that writes its whole volume compares
  `sb-seal-1` digests; a clone or a composition compares the ranges it
  read. A difference deletes the copy, names both digests, and the copy is
  made again, 3 tries in all. No copy is sealed "not verified".
- The copy keeps the digest it was read back with, `intact`, with
  `checked_at`, so the digester does not read it again.

What a pull refuses:
- **A volume that takes writes on the peer: `409`.** It moves by the live
  mirror (`POST /api/v1/volumes/{id}/mirror`, #295), which follows its
  writes.
- **A different volume of the same name and namespace here: `409`**, never
  overwritten.
- A volume here that is its copy answers `200` with that volume. It is its
  copy when a pull made it from that peer volume; or, with no pull having
  made it from another, when it is sealed with the same size and filesystem
  UUID. Never when its digest and the peer's are both known and differ.
  A Replication takes such a volume as "not the same" too, and lists it in
  `status.errors`.
- A peer that has no such volume: `404`. A `from` that is not
  `http(s)://host:port`: `422`.

Jobs are kept in `<data_dir>/pull-jobs.json`. When a restart cuts a copy
short, its half-made volume is deleted and the job reads `failed`.

## Replication

A `Replication` (#656, `storage.storm.io/v1`) makes this engine's store a
copy of a peer engine's. Owner: "We should have a sync/replicate!"; forge1
takes what forge holds. Kept in `<data_dir>/replications.json`, run again
at the engine's start (what already arrived is not copied again).

```yaml
apiVersion: storage.storm.io/v1
kind: Replication
metadata: {name: forge}
spec:
  from: {engine: http://forge.g16.lo:9090}
  what: [goldens, media, blanks]     # empty: these three
  select: {namespaces: [], names: ["golden-*"]}   # empty: everything
  mode: once                         # or mirror: again every `every` s
  every: 600
  bandwidthMiBps: 0                  # 0: unlimited
```

`status`: `phase` (`Pending`, `Listing`, `Syncing`, `Synced`, `Failed`,
`Waiting` between a mirror's passes), `items {total, done, failed}`, `bytes
{total, done}`, `rateMiBps`, `etaSecs`, `lastSynced`, `current`, `errors[]
{reference, reason}`, `notes`, the `Synced` condition, `observedGeneration`.
`/metrics`: `storm_replication_bytes_total`, `storm_replication_items_total
{result}`, `storm_replication_lag_seconds`.

**How a volume moves.** The same copy as a pull (above), over NVMe/TCP.
Nothing new is needed on the peer. Its listing gives each volume's name,
namespace, size, parent, seal, role, filesystem and owner. `GET
…/{id}/legs` gives the extents it maps, and the peer serves the sealed
volume read-only to this node's host NQN for the read.
- A volume with no parent here gets every extent it maps.
- A clone whose parent is already here is made as a copy-on-write clone of
  that copy. Only the extents it holds of its own are copied (an extent
  whose location is not its parent's at the same index), and zeros are
  written where its parent maps an extent it does not. So forge's 32 GiB of
  goldens move, not the 6 TB their sizes add to.
- Parents go first. Names, namespaces, LBA size, filesystem record, owner,
  blank-ness and the seal are kept.
- A sealed volume already here under the same name and namespace, of the
  same size, is taken as the same. One that differs is an error and is never
  overwritten.
- Deleting the Replication, or the peer deleting a volume, deletes nothing
  here: the copy is the point.

**Writable volumes** (`what: [volumes]`, #660). They are copied only with
`spec.writable: snapshot`:
- A snapshot is taken on the peer (`POST /api/v1/volumes/snapshots`, named
  `repl-snap-<id>-<time>`). That is a write there.
- The snapshot is copied as of that instant (crash-consistent) under the
  volume's own name and namespace. It is never sealed here.
- The snapshot is deleted on the peer however the copy ends. One left there
  is named in the error and the log.
- Each volume is copied once: a later pass leaves the copy, which takes its
  own writes.
- Without the word such a volume is listed in `errors` and not copied. A
  volume that must follow its writes moves by the live mirror (#295).

The live mirror copies current source extents without the read cache. A short
source read or target write fails the mirror instead of marking it synced with
an incomplete copy.
Golden import, image build, pallet composition and StormFS chunk migration
also reject partial device transfers before reporting a complete copy.
Pallet partition reads bypass content caches and reject short reads before
checking a pallet's header or member digests.

**Images** (`what: [images]`, #660). The registry's references are the
node's registry's to bring, so the engine only asks it to and follows:
- `from.registry` is the peer registry's URL (reached anonymously), or the
  name of a peer the node's registry already knows (`forge`, with the
  credential in its policy). `select.repos` are its repository patterns.
- The engine calls the node registry's `POST /v1/sync` (stormblock-registry#178)
  at `127.0.0.1:5100` (`$STORMBLOCK_REGISTRY_URL` overrides it), with
  `mode: mirror` when the Replication is a mirror. The registry's own mirror
  rule then keeps it in step.
- It reads `GET /v1/replications/{sync}` until the sync ends. `status.images`
  has the sync id, its status, `references`, `done`, `failed`, `pending`,
  bytes, the hold and the first errors.
- The images are one item of the pass. A sync that ends `failed` or
  `cancelled` is a failed item named `images`, with the registry's errors.
- A later pass of the same generation (a mirror, a restart) follows the
  same sync, and does not start another. A new generation starts a new one.

## On the cluster's apiserver

The engine serves its `storage.storm.io/v1` objects on its own port; `kubectl`
and `sc` ask the cluster's apiserver. So, as stormdrive does with `Drive`, the
engine writes its `Volume` and `Replication` objects there as CRDs (#655;
owner: "management = CRDs + controllers"). The CRDs and the engine's
ClusterRole are `deploy/crds.yaml`; stormcos carries a copy. The engine uses
the apiserver and bearer it reviews callers with (`[management.kubernetes]`,
or the cluster's record on a worker, #557). With none configured, nothing is
published and the start says so.

Every 15 s (`mgmt::kube_publish`), each list read page by page to its end
(#886; one that breaks off is an error and changes nothing):
- **NodeInstall** (#623). One object per node, named after it, whose
  `status` is the node's install record (`/api/v1/install/progress`, #616):
  `state`, `stage`, `steps`, each drive's state, format percent, ETA and last
  format line, `drivesTotal`, `drivesFormatting`, `etaSeconds`, the set and
  the system legs. `kubectl get nodeinstalls` (`ni`) lists them. A node with
  no install record has none. `status.install` is this boot's install words
  and the plan they make (#623, `mgmt::install_plan`). `/init` keeps the
  install-config's `mode`, `system_drive` and `storage:` in
  `/run/stormblock/install-intent.yaml`, without the wipe word and nothing
  else (`stormblock image install-intent`). The engine then runs the plan
  `/init` lays drives by over the drives sysfs lists now: this node's own
  carry nothing, and any other carries what is on it (our slabs, else the
  signatures in its first and last MiB; one being formatted is not read).
  The status shows `plan` (the drives taken, their system legs, the format,
  the set, what it says) or `planError`. Nothing is laid by it. Its spec
  names the node and nothing else yet: the install is not driven through
  it. Its errors (the CRD not on the
  cluster yet) are said once and never stop the other objects.
- **Golden** (#743). A golden made from a volume, and files read out of
  it, asked through the apiserver, so a component (stormfn, stormfn#62)
  never calls a node's own port with its cluster bearer. The caller creates
  one labelled `storm.io/node` with the node holding the volume:
  `spec {volume, name, namespace?, provenance?, force?, files: [paths]}`.
  That node's engine makes it as `POST /api/v1/goldens` does (#143: a
  volume in use is a 409 unless `force`, the same content again is the
  golden already there; a secret volume is refused), on a task of its own.
  It then reads `spec.files` out of **the golden**, never the source. The
  limits are 16 paths, 64 KiB a file and 256 KiB in all; a path is absolute
  with no `.` or `..` part, and a big file is never read. The answer is
  written to `status`:
  - `phase` (`Making`, `Ready`, `Failed`) and `observedSpec`;
  - `golden {name, volumeId, sha256, sizeBytes, namespace, existing}`;
  - `files`: an entry a path, in order: `{path, size, sha256,
    contentsBase64}` or `{path, error}`;
  - `error {code, message}`.

  A spec is acted on once. It is acted on again when it changes, or when a
  restart cut a `Making` short. A bad spec is `Failed` with a 422 before
  anything is made. Deleting the object deletes no golden. One with no node
  label is made nowhere, and is said once. Who may ask is the apiserver's
  RBAC: `create` and `get` on `goldens`. `kubectl get goldens` (`gold`)
  lists them. `mgmt::kube_goldens`.
- **Slab** (#734). One object a slab, named by its uuid, labelled `storm.io/node`, `storm.io/tier`, `storm.io/slab-role` and `storm.io/drive`, with spec and status as this port's `/apis/storage.storm.io/v1/slabs` renders them (`status.health`: ok, full or quarantined). Read-only: nothing is taken back from the spec, and an object deleted there is written again. A slab gone here has its object deleted. No CRD on the cluster: said once, nothing published. `kubectl get slabs` lists Node, Tier, Role, Size, Free and Health.
- **RaidBench** (#728, stormraid's CRD, `v1alpha1`).
  - Which benches: a bench of this node's set (its `spec.node`, else the RaidSet's) with `set`, `mode: write` and `destroyData: true`, not yet run (`Pending` or no status), and no `scratchDevice`.
  - What it gets: a 2 GiB scratch volume, `raidbench-<bench>`, with every extent on the slab the set backs (the RaidSet's `status.device`). It's exposed over ublk, and its path is merge-patched into `spec.scratchDevice`, which stormraid then writes.
  - When it goes: when the bench is `Succeeded`, `Failed` or `Refused`, or gone. Scratch volumes are found by name, so a restart leaves none behind.
  - No stormraid CRDs on the cluster: nothing is done.
  - RBAC is stormcos's: `get/list/watch` on raidbenches and raidsets, `patch` on raidbenches. `mgmt::kube_raidbench`.
- **Volume.** One object a volume, named by its uuid and labelled
  `storm.io/node` with this node, as the engine's own port renders it. A
  missing one is created; labels, spec and `status` are merge-patched where
  they differ, so a quiet volume writes nothing. A volume gone here has its
  object deleted. Deleting the object deletes no volume: it is written again.
  Another node's object of the same name is left alone, and said once.
- **A spec changed on the apiserver**: `sc patch volume <id> -p
  '{"spec":{"sizeBytes":1099511627776}}'`. The annotation
  `storm.io/engine-spec` holds the writable fields (`sizeBytes`, `sealed`,
  `access`, `retention`, `redundancy`, `grow`) as the engine last wrote them. A field
  that differs from it was asked there and goes through the same code as the
  engine's own PATCH. So a grow is thin, its ublk device is told, and an ext4
  the engine sees mounted is grown online; `status.lastResize` says what
  happened. `resync: true` runs a resync. A refusal (smaller, sealed,
  exported, mirrored) is put in `status.specError` (`asked`, `code`,
  `message`, `at`), and the spec is put back to what the volume is.
- **How full, and grown as it fills** (#690, `mgmt::fill`). Every 30 s each
  volume served here as a ublk device and mounted on the node (in any mount
  namespace, reached through `/proc/<pid>/root`) is `statfs`ed. Its object
  carries `status.filesystem` (`mountedAt`, `sizeBytes`, `usedBytes`,
  `availBytes`, `usedPercent` as `df` counts it, `readAt`),
  `status.usedBytes`, and two conditions: `VolumeFilling` from 80 % used and
  `VolumeFull` from 95 %, each `True`/`False` with a reason, a message (used
  of size, where) and `lastTransitionTime`. A crossing is logged. Metrics:
  `storm_volume_fs_size_bytes`, `storm_volume_fs_used_bytes`,
  `storm_volume_fs_used_ratio`, `storm_volume_grows_total`, by `volume` and
  `name`. A volume not mounted where the engine sees it (an iSCSI or NVMe/TCP
  export, a raw device) has none of these.
  **`spec.grow: {max, step}`** (bytes, or `64G`/`64Gi`, base 1024; `step`
  whole GiB, 1 GiB when not said; `null` clears it) has the engine grow the
  volume, once its filesystem is 80 % used, by a step up to `max`, at most
  once in 5 minutes, through the same grow as `spec.sizeBytes`. The step is
  cut to the room in the volume's pool: its free bytes less 1 GiB or 5 % of
  what the pool promises, in whole GiB. The step is counted from the
  filesystem's length, not the volume's (#883): where the volume is already
  larger, the filesystem takes a step into it and the volume is left as it
  is, so a filesystem that does not follow stops its volume after one step.
  Each grow is in `status.grown` (the last 10: `from`, `to`, `device`,
  `filesystem`, `filesystemBytes`, `at`). One that was not made says why in
  `status.growBlocked`: `AtMax`, `NoRoom`, `Refused`, `DeviceCannotFollow`
  (the volume is not grown), `FilesystemDidNotFollow`, `ReadOnly`, or
  `NotTheEngines` for a `/v1` attach's device, which its claim grows. A
  writable volume more than 1 GiB and a tenth larger than its filesystem says
  so, with or without a policy, in `status.filesystem.behind` (`volumeBytes`,
  `filesystemBytes`, `message`) and once in the log. A policy closes the gap a
  step at a time; naming the volume's present size in `spec.sizeBytes` does
  not. The
  policy is kept with the volume (a format-2 header block, `G`; a volume with
  none writes the header it did) and a clone inherits it, so a policy on a
  release's blank reaches every node's copy. A sealed volume takes one for
  its clones and is never grown. No policy, no grow: the conditions alone.
- **Replication.** This node's are written the same way, labelled with the
  node. One made on the apiserver with this node's `storm.io/node` label runs
  here; a spec changed there is a new generation here. One the engine had
  seen there and that is deleted there is deleted here, and one deleted here
  has its object deleted. The names seen are kept in
  `<data_dir>/kube-published.json`, so a delete made while the engine was
  down is taken too. A spec that cannot run is refused on its status
  (`phase: Failed`, `specError`). One with no `storm.io/node` label runs
  nowhere, and each engine says so once.

## Files

On a node, `/run/stormblock/stormblock.log`: the engine's whole log for the
boot, the initramfs engine's and the node's (#243). The console gets its
warnings only.

In the data directory (`[management] data_dir`; `adopt-ublk --data-dir`):
`volumes.dat` (+ `.bak`; or `metadata.v2`, a sparse 16 GiB file, in format 2,
#158), `luns.json` (written behind attaches and detaches by one writer, flushed at a stop, #134), `nsid_high.json` (the NSIDs each subsystem has handed out, #96), `exports.json`, `v1_state.json` (+
journal), `fstemplates.json`, `synonyms.json`, `releases.json`, `moves.json`,
`pallet_mirrors.json`, `stormfs.json`, `cluster_identity.json`, `api_token`
(0600), `nvme_hosts.json` (0600: per-host NVMe subsystems and their
DH-HMAC-CHAP secrets, #210), `nvme_credentials.json` (0600: every host's
NVMe/TCP keys, #822), `forge.json` (this node's forge settings,
`PUT /api/v1/forge`, #272, or `{"enabled": false}` after a `DELETE`, #287) and `serve/wiring.json`. Each slab with a metadata region also carries
its own volumes' records: two alternating whole copies in format 1, a
superblock pair, a log and a copy-on-write tree in format 2. On stormcos, `adopt-ublk` restores these from, and
captures them back into, the `stormblock-state` volume.

Elsewhere: `/etc/stormblock/stormblock.toml`, `/etc/stormblock/boot.toml`
(`boot-local`), `/run/stormblock/handover.json` (the initramfs engine's record
for `adopt-ublk`: the boot devices, and the devices the serving engine attached
since, #866), `/run/stormblock/handover.lock` (the adopter holding a hand-over,
#866), `/var/lib/stormblock/raft` (`[cluster] data_dir`).

In the initramfs: `/etc/stormblock/boot.d/` (boot hooks,
`docs/boot-hooks.md`), `/etc/stormblock/build-date` (the image's build time,
the clock's floor, #251), `/run/stormblock/appliance` (the URL of the appliance
`/init` settled on, one line, `http://` only and absent with none; it survives
`switch_root` for stormpump's kexec reboot, #506),
`/run/stormblock/install.json` (written by
`boot-claim` when the appliance says `install`, #148) and
`/run/stormblock/no-intent` (the appliance stated no intent, #236), and the
EFI variables `StormBootTag` and `StormBootHostNqn` (vendor GUID
`ab361f54-0166-44a4-a088-1ac22e98ab76`) that stormbootx leaves for it (#249),
and `StormBootInstallConfig` (`v1:<length>:<chunks>:<sha256>`) with its chunks
`StormBootInstallConfig0..N-1`: the boot media's `install-config.yaml`
(stormbootx#79). `/init` uses it only when its length and sha256 match, deletes
every one of those variables as soon as it has read them (they are
world-readable and carry `pullSecret` and `apiToken`), never prints it, and
writes it to `/state/config/install-config.yaml` (0600) on a first boot only:
when `/state` is mounted and holds none (#275; stormpump applies it,
stormpump#78).

**From forge, per host (#459, stormcos#604).** A machine that boots a
shared stormbootx ISO has no install-config of its own on its media, so
forge keeps one per host:
`PUT /api/v1/synonyms/boothost/<name>/install-config` (the YAML as the
body), `GET` and `DELETE`: every verb the admin's, the read too, since it
carries secrets (stormcentral's per-install stormupdate token,
stormcentral#710). It is kept 0600 in `<data_dir>/install-configs/<host>.yaml`,
never in `synonyms.json`, never listed or logged, follows the host's rename and
goes with its delete. Only that host's claim carries it (`install_config`,
`install_config_sha256`); `boot-claim` stages it 0600 in
`/run/stormblock/install-config.forge.yaml` and never prints it. `/init` takes
the media's first; with none, forge's: on an install (the install ticket, or a
disk the probe installs over) it **replaces** what `/state` has, so every
install rotates the secrets in it; on any other boot it is written only when
`/state` has none. The staged copies are removed before switch_root. Which one
the boot took (`media`, `forge`, `none`) is in `/run/stormblock/install-config.source`,
in the node's `system-data` boot and install records (`install_config`), and in
the `installed` report, so forge's host record says it
(`install.install_config`); never the bytes.

**The diagnostic boot (#629).** A top-level `mode: diagnostic` in the
install-config boots the claimed image (NVMe/TCP from forge) as a full node
and touches no local drive, for drive diagnostics, shelf bring-up and test
goldens: no layout, no node-data set served, no flow-over, no reboot to
local. The ticket is set aside (`install.json.diagnostic`); `storage:`,
`system_drive` and the wipe word are not acted on (`/init` runs as
`rd.stormblock.assimilate=off` does, said as `mode: diagnostic`). The claim
is made even when the local disk would boot, a boot hook decided or the
kernel line says `assimilate=off`. The media's install-config is read before
any drive is looked at. Forge's is read at the claim; a node-data set served
by then is let go. A `mode` this initramfs does not know is taken as
diagnostic, the side that writes nothing; `mode: install` (or none) is an
ordinary boot. The node is told in `/run/stormblock/mode`: health says
`"mode": "diagnostic"`, the boot screen reads `STORMCOS  DIAGNOSTIC`, and
the engine refuses a flow-over. The runtime drive actions (details, pages,
write test, format, link rate) stay available. A boot whose install-config
has no `mode` clears it. With no appliance to claim from, the boot says so
and runs from its slab as it is.

## How it ships

The **`stormblock`** golden is built here (#755, stormcentral#1836: stage
mode retired): `deploy/build-image.sh stormblock OUT`, which stormcentral's
component build runs as a `tree` component (`deploy/build-golden.sh
stormblock OUT`, which execs it) at the pushed commit on a fresh build VM. A
push here builds this golden; once stormcentral's registry row says
`tree` (stormcentral#1836), a stormcos commit builds nothing of stormblock's. Until 2026-11-26 the same recipe was stormcos's
`deploy/build-goldens.sh`, staged with `stormcentral component stage`; it
moved with its content unchanged. It builds `cargo build --profile dist
--locked --target x86_64-unknown-linux-musl -p stormblock` (fat LTO, one
codegen unit, #209) and writes the tree the platform seals read-only:

- **`stormblock`** — `/usr/bin/stormblock` (static, its `--version` checked
  against Cargo.toml, the copy read back) and `/etc/stormblock/stormblock.toml`
  (`:9090` with TLS `optional`, the plain boot port `:9089`, forge's admin CA
  and CRL, the `[kernel]` client pair; every key read by the engine, a unit
  test), with the empty mount points the `00-stormblock` unit binds over
  (`etc/stormcert`, `srv/registry`, `data`, `run/stormblock`, `dev`, `proc`,
  `sys`, `tmp`). x86_64 only. Placed in `system1`. `ci-golden.sh` runs the
  recipe and checks the tree and its engine's TLS (`deploy/test/engine-tls.sh`),
  the checks stormcos's stage made of it;
- **`stormblock-data`** and **`stormblock-state`** — blanks in `data1`, the
  engine's `/data` and its persisted state.

The blanks are the platform's. The initramfs (`/usr/sbin/stormblock`) is
still built by stormcos beside the modules golden, from
`scripts/build-stormblock-initramfs.sh`, and every service golden is written
by `stormblock golden`.
On StormCOS Lite it is a package: `deploy/build-rpm.sh STORMBLOCK OUTDIR`,
with `systemd/stormblock.service` and `deploy/lite/stormblock.toml`; nothing
builds or publishes it yet but that command.
For running it outside stormcos: `systemd/stormblock-target.service` (the
daemon as a storage target) and `systemd/95-stormblock-iouring.conf`.
`systemd/stormblock-ublk.service` runs `boot-iscsi --ublk` as an early-boot
unit; since #162 a run opens the slab it made before and keeps its volumes.
There is no container image of the engine: it ships as goldens
(`deploy/build-image.sh`), and the stale `Dockerfile`s were removed (#196).
`Containerfile.iscsi-test` is an old external-iSCSI test image.
`deploy/terragrunt/` makes test VMs on Proxmox and `deploy/m0/` is the M0
baseline setup; `scripts/build-stormblock-initramfs.sh` builds the initramfs
and `scripts/build-stormbase-iso.sh` an ISO. The test container is
glennswest/stormblock-test ("The test container" above).

**An aarch64 initramfs (#514, the Radxa Orion O6N).** The script builds for the
architecture of the binary it is given, read from its ELF header; the host's
never decides. On the x86_64 build VM:

```bash
ulimit -n "$(ulimit -Hn)"   # zig's linker holds every object open; 1024 fails
cargo zigbuild --release --locked --target aarch64-unknown-linux-musl --bin stormblock
MODROOT=<the aarch64 modules golden> scripts/build-stormblock-initramfs.sh \
    "$CARGO_TARGET_DIR/aarch64-unknown-linux-musl/release/stormblock" \
    7.2.15-200.fc44.aarch64 initramfs.img
```

- **Userland:** busybox, kmod and udev come from Fedora's aarch64 packages for
  the kernel's release (`.fcNN`), fetched with `dnf --forcearch`, signatures
  checked against that release's key. Each package and its sha256 is recorded
  in the image's `/etc/stormblock/userland-packages.tsv`. `INITRAMFS_SYSROOT`
  names an unpacked set instead. Libraries follow each ELF's `NEEDED`, not
  `ldd`. It needs `dnf`, `rpm2cpio`, `cpio`, `readelf` and `qemu-aarch64`.
- **The O6N's boot path:** firmware comes from the modules golden. All of
  `rtl_nic/` goes in, because r8169 asks for it at probe, before the golden can
  be mounted. Also added on aarch64: `drivers/mailbox`, `phy`,
  `firmware/arm_scmi`, `usb/host` and `usb/cdns3`, for the modalias walk.
- **Refused, by name:** a kernel whose name says another architecture, a module
  or program of another architecture, and an image missing `r8169`, `nvme`,
  `nvme-tcp`, `ublk_drv` or `rtl_nic/rtl8125*`/`rtl8126*`.
- **No early microcode cpio** on aarch64. `/init` reads no device tree.
- **x86_64's image is unchanged.**

`ci-initramfs-aarch64-verify.sh` boots it in `qemu-system-aarch64` under UEFI
with `acpi=force`, from an NVMe drive and over the NVMe/TCP claim. QEMU has no
RTL8125 and no CIX P1, so r8169 taking its firmware at probe and the SoC's own
drivers wait for the board (stormbootx#172).

## Using it

The examples below leave the token out for brevity. Every request except the
health probes and the boot claim needs it:

```bash
TOKEN=$(cat /var/lib/stormblock/api_token)      # <data_dir>/api_token
curl -H "Authorization: Bearer $TOKEN" http://node:9090/api/v1/volumes
```

### Exporting a volume

A thin/COW volume can be served directly, with no restart. The export
reports the LUN (iSCSI) or namespace ID (NVMe-oF) the initiator must
address:

```bash
# Export a volume — returns {"status":"active","lun_id":0,...}
curl -X POST http://node:9090/api/v1/exports \
  -H 'Content-Type: application/json' \
  -d '{"volume_id":"<uuid>","protocol":"iscsi"}'

# Or attach a LUN directly, letting the next free number be assigned
curl -X POST http://node:9090/api/v1/luns \
  -H 'Content-Type: application/json' \
  -d '{"backing":{"type":"volume","volume_id":"<uuid>"}}'
```

Thin allocation and reclaim are visible on `/metrics` via
`stormblock_slab_allocated_bytes` and `stormblock_slab_free_bytes`.

**Over NVMe/TCP, name the host** (#210). A volume is served to the host an
export or attach names, from a subsystem of that host's own that no other host
can connect to or discover; the shared subsystem admits no host unless
`[nvmeof] allow_any_host` says so; a sealed golden is only ever served
write-protected, to a named host. `"dhchap": true` gives the host a
DH-HMAC-CHAP secret it must prove, and `"tls": true` a TLS 1.3 PSK without
which it is refused (#822). Boot claims are bound to the machine
without any option. See [docs/nvme-access.md](docs/nvme-access.md).

```bash
curl -X POST http://node:9090/api/v1/exports \
  -H 'Content-Type: application/json' \
  -d '{"volume_id":"<uuid>","protocol":"nvmeof","host_nqn":"nqn.2014-08.org.nvmexpress:uuid:…","dhchap":true}'
# → {"nqn":"nqn.…:host:1f2e…","traddr":"10.0.0.5","port":4420,
#    "portals":["10.0.0.5:4420"],"nsid":1,"dhchap_secret":"DHHC-1:01:…:",…}
```

The subsystem is served before the answer goes, at `traddr:port` (#818): the
target's advertised address (the storage network's when there is one), not
the address the API was reached at. `portals` lists every storage NIC's
address. `GET /api/v1/exports` and `…/{id}` carry the same. A Connect to a
subsystem the target does not have, or to one being withdrawn, is refused with
*Connect Invalid Parameters* (SCT 1, SC 0x82), naming SUBNQN in DW0
(IATTR/IPO). Linux logs it as "Connect Invalid Data Parameter, subsysnqn"; it
is never 0x180 ("Connect incompatible format"). A host it does not admit gets
*Connect Invalid Host* (0x84, HOSTNQN).

**Large PDUs, one write each (#808: BIG TCP).** Every data PDU goes to the
socket as one vectored write: header, header digest, data and data digest.
That covers a C2HData of up to the 8 MiB transfer, an initiator's capsule
with in-capsule data, and an iSCSI Data-In or Data-Out. So the stack gets one
piece it may send as one GSO super-packet past 64 KB once the NIC allows it
(network-operator#61). Before, a PDU larger than the writer's buffer (8 KiB on the
target, 256 KiB on the initiator) went as a lone header segment
under `TCP_NODELAY`, then the data. The iSCSI initiator reads 256 KiB per
command (its MaxBurstLength and MaxRecvDataSegmentLength; it was 64 KiB);
its writes stay at the 64 KiB of immediate data. Socket buffers are left to
the kernel's autotuning. Replication, pulls and the flow-over all run over
these PDUs. The engine's blob reads stream 1 MiB pieces, and hyper's HTTP/1
writes each with its chunk header in one vectored write. Not measured yet:
throughput and CPU per GB on the 25G blades, before and after the NIC's
gso/gro max is raised (#808, after network-operator#61).

### A volume on another node, as a device here (#328)

stormvm and the kubelet attach and clone through their own node's engine, by
id, and open the `device_hint` that comes back. With `[fabric] peers` set, a
volume this engine does not hold is looked for on each peer (`GET
/api/v1/volumes/{id}`), presenting the node's certificate, which a peer's
`[management] tls_client_ca` (the node CA) admits at the node-token tier
(#203):

- `POST /api/v1/volumes/{id}/clone` of a peer's volume is made on that peer,
  beside its source, and its answer relayed with `"peer"`;
- `POST /api/v1/volumes/{id}/attach` asks the peer to serve the volume over
  NVMe/TCP to this node's host NQN (its own subsystem there, #210, with the
  DH-HMAC-CHAP secret the peer hands out), connects with the engine's own
  initiator and serves that namespace as a ublk device: the answer is
  `{"transport":"ublk","device_hint":"/dev/ublkbN"}`, as for a local volume,
  with the same mounted check and holds. No `nvme_tcp` module needed;
- `GET …/attach` names the `peer`, `uri` and `host_nqn`; `DELETE …/attach`
  takes the device down and releases the peer's namespace (this node's
  holder, `peer:<node>`, only).

Kept in `<data_dir>/peer_attaches.json`; a ublk device does not outlive its
engine, so the next start releases what an earlier run left at its peers.

```toml
[fabric]
peers = ["https://nodeA.g16.lo:9090"]
# Defaults: [management] tls_cert / tls_key / tls_client_ca, and the host NQN
# from /etc/nvme/hostnqn, else nqn.2026-09.lo.storm:host-<node name>.
client_cert = "/data/stormcert/node.crt.pem"
client_key  = "/data/stormcert/node.key.pem"
ca          = "/data/stormcert/node-ca.pem"
host_nqn    = "nqn.2026-09.lo.storm:host-nodeb"
```

**Peers from the cluster (#520, stormcos#600).** `peers_from = "kubernetes"`
adds every Node of the cluster but this one (by name, or its first label) as
a peer, at `https://<its first InternalIP>:<peers_port>` (9090), listed with
the `[management.kubernetes]` client, whose `token_file` must be allowed
`list nodes`. The listing is kept for 30 s; a lookup that misses lists the
Nodes again (at most once a second), so a node that joined after the engine
started is found with no restart. They are added to any static `peers`. An
apiserver that does not answer (or none configured) is warned of and treated
as an unreachable peer: the lookup goes on with what it has, and an unknown
volume is a 404, never a 500. Any other `peers_from` value refuses the config
(the file is read without `deny_unknown_fields`, so a typo would otherwise
turn the fabric off silently).

On a cluster worker (#557, v23.23.0) there is no local apiserver: while
`engine-cluster.json` (`{api_url, ca, token}`, 0600, written by rename by
stormcluster) sits beside the engine's token, bearers are reviewed at the
cluster with the token it issued (`[management.kubernetes] cluster_record`,
`$STORMBLOCK_KUBE_CLUSTER_RECORD`). Re-read at each review; absent means the
node's own apiserver; unusable means no review (503). A `ca_file` not
written yet is a 503 too, read again at the next review, so a first boot's
race with stormcert needs no restart (#430). See `docs/auth.md`.

```toml
[fabric]
peers_from = "kubernetes"
# peers_port = 9090

[management.kubernetes]
api_url    = "https://127.0.0.1:6443"
ca_file    = "/run/secrets/kubernetes.io/serviceaccount/ca.crt"
token_file = "/run/secrets/kubernetes.io/serviceaccount/token"
```

### Block size: 4096, or 512 when a volume asks

Every volume is presented at 4096-byte logical blocks unless it says 512
(`lba` on `POST /api/v1/volumes`, and on `POST /api/v1/volumes/compose/disk`,
which presents the disk at the LBA its GPT was written in). Clones inherit it;
every volume response reports it. A release disk is one volume at 4096 (owner,
#233): stormcentral composes it at `"lba": 4096` with a FAT16 ESP formatted
`-S 4096` (stormcos#188), and OVMF and server1's firmware boot it through
stormbootx (old firmware is bridged by stormbootx#37). The failure that once
looked like "firmware cannot read a 4K ESP" was a FAT32-labelled ESP. The
512 option stays, supported and tested (#228, #248), for media that needs it
([docs/composed-disks.md](docs/composed-disks.md)). A 512 volume is 512e
underneath. The size is persisted in the volume record (metadata V9; a
payload with no 512 volume is still written as V8, so older engines read it).

### Read-write, read-only, and sealed

Two different statements, both enforced, reported separately:

- **`access`** (`rw`/`ro`) is a *setting*, and it moves both ways over a
  volume's life — seeded read-write and published read-only, handed to a
  rescue guest read-only, opened again when it is that volume's turn to be
  written.
- **`sealed`** says what a volume *is*: the master copy clones descend from.
  A sealed volume is read-only whatever its access says, and unsealing does
  not silently make a read-only volume writable.

`writable` on every volume response is the answer to "would a write land":
not sealed **and** not read-only.

```bash
# Take it out of service for writes, and put it back
curl -X PUT http://node:9090/api/v1/volumes/<uuid>/access \
  -H 'Content-Type: application/json' -d '{"access":"ro"}'
curl -X PUT http://node:9090/api/v1/volumes/<uuid>/access \
  -H 'Content-Type: application/json' -d '{"access":"rw"}'

# The setting, and whether writes actually land
curl http://node:9090/api/v1/volumes/<uuid>/access
```

A refused write says which gate closed it rather than reading as a hardware
fault: NVMe answers *namespace is write protected*, iSCSI answers DATA
PROTECT. The same care applies to space — a thin volume with nowhere to put a
write answers *Capacity Exceeded* (ENOSPC at the initiator) rather than a
media error (#92).

### Secret volumes (#74)

A volume can be **secret**: stormcos's `stormcert-data`, which holds the node
CA's private key, is the first. The engine enforces it, with nothing asked of
the caller:

- **Made secret** on create (`POST /api/v1/volumes {"secret": true}`,
  `POST /v1/volumes {"secret": true}`, on this node only), by an image's
  golden (`[[slab.golden]] secret = true`, or `secret` on a `compose/slab`
  golden: its clones are secret, the blank golden is not), or later by the
  admin, `PUT /api/v1/volumes/{id}/secret {"secret": true}`. One way: `false`
  is refused, since a volume that stopped being secret could then be cloned.
  Every volume response says `"secret": true`; `GET …/{id}/secret` asks.
- **Never copied:** clone, snapshot, group snapshot, a template's claim, a
  golden made from it, `compose` (volume, pallet, slab, disk), a cross-role
  copy, a move (`/api/v1/moves`) and StormFS copy are refused (409) by the
  volume manager, whatever the door.
- **Never exported or read out:** an NVMe/TCP attach (`/api/v1` and `/v1`),
  `/api/v1/exports`, an iSCSI LUN, `/serve/v1` exports, vhost-user-blk,
  `GET …/content` and `GET …/files` are refused (409).
- **One consumer, on this node:** it is attached as a local ublk device only,
  and a second attach while one is held (or while the boot holds it) is 409.
- **Erased on delete**, at least once, whatever the node's `[erase]` default.
- **Rotated by a synonym:** seal the new material and re-point a synonym at
  it. The engine keeps exactly one previous copy (for a rollback); an older
  secret target in the synonym's history is deleted, erased, and dropped from
  it (`rotated_out` in the answer), unless another synonym still uses it.
- **Still moved internally:** a drain, a rebuild onto a spare, a rebalance, a
  retier, a restripe and an install's flow-over move its extents inside the
  engine. None of them makes a second copy or takes the bytes off the node.
- **Kept with the volume** in its format-2 header, last (`X`); an engine
  before #74 reads the volume as an ordinary one.

Not here, each its own issue: an attach bound to the consuming workload's
identity (a reviewed ServiceAccount, not the node token), and per-volume
encryption.

### Synonyms — a stable name, re-pointed at a new version

A consumer refers to storage by a name it chose once (`fedora-43`,
`images/nginx`, `node-root`); what that name should mean changes when a new
golden is imported or a version is rolled back. A **synonym** is that binding,
kept apart from the volume — a volume is extents, a synonym is a pointer, so
dropping a name never touches data and deleting the data is refused while a
name still points at it.

```bash
# Name a volume (by id or by its own name), in a namespace
curl -X POST http://node:9090/api/v1/synonyms \
  -H 'Content-Type: application/json' \
  -d '{"namespace":"images","name":"fedora","volume":"fedora-43-x86_64","label":"43"}'

# Publish a new version of the same name — the version bumps
curl -X PUT http://node:9090/api/v1/synonyms/images/fedora \
  -H 'Content-Type: application/json' \
  -d '{"volume":"fedora-44-x86_64","label":"44"}'

# Undo it — a rollback goes *forward* in version, because a client that saw
# the bad publish has to see a change when it is undone
curl -X POST http://node:9090/api/v1/synonyms/images/fedora/rollback
```

**How a client knows whether it changed.** The name is stable, so the version
carries the change. A client remembers the `version` it resolved and asks in
one call:

```bash
# 200 with {"changed": false, …} — still what you hold
curl 'http://node:9090/api/v1/synonyms/images/fedora?since=7'

# The HTTP-native spelling: 304 Not Modified, or 200 with the new target
curl -H 'If-None-Match: "7"' http://node:9090/api/v1/synonyms/images/fedora
```

Resolution also returns what the target *is* right now (size, `sealed`,
`access`, `role`), so resolving a name and asking about the volume is one
round trip. A target may be a volume on this node or storage another node
serves (`"uri": "nvme-tcp://host:4420/<nqn>?nsid=1"`) — resolution says which,
so a caller learns it is being sent off-node rather than discovering it when
the I/O is slow. A synonym is usable wherever a volume is named by id or name;
the volume manager is asked first, so a synonym can never shadow a real
volume.

A synonym does not pin: it resolves to whatever it points at *now*. A consumer
that must not be moved under its feet records the `(version, target)` it
resolved and compares at its next start.

**Writes go to a clone, never to the golden.** A golden is the master copy and
is sealed, so what a consumer wants from a name is not the volume it resolves
to but a copy-on-write clone of it — its own filesystem identity, its own
divergence, costing nothing until written. `claim` is that in one call, and it
binds a name to the clone in the caller's own namespace, which is how one
golden ends up behind many consumers each holding a name of their own:

```bash
curl -X POST http://node:9090/api/v1/synonyms/images/fedora/claim \
  -H 'Content-Type: application/json' \
  -d '{"namespace":"tenant-a","name":"root"}'
```

Claiming again re-points that tenant's own name at its new clone. A claim of
an unsealed target is refused (`unsealed_ok=true` to override): a golden is
sealed, so an unsealed target is something still being written, and a clone of
it is a snapshot of a moving thing — the caller's consistency question, and
one they should have to ask out loud.

The same rule is enforced where it is cheapest to say so: a **read-write
attach of a sealed volume is refused**, before a guest boots onto storage that
will not take its writes, and the refusal names the way forward (clone it, or
attach `mode=ro`).

**A claim answers with somewhere to attach.** A volume id is not something
firmware can act on: a machine doing an NVMe/TCP boot would learn that a volume
exists and still have to ask where it is — a second request, from a client whose
whole state machine is "get an address, attach it, boot", with a window in
between where the claim is held and nothing is being served. So the claim
carries the tuple:

```json
{
  "host": {"name": "stormblock1", "claimed_as": "C2NR0Q2", "aliases": ["C2NR0Q2"]},
  "claimed_from": {"synonym": "boothost/stormblock1", "version": 1},
  "volume": {"id": "42e3fbba-…", "name": "boothost-stormblock1"},
  "attach": {
    "protocol": "nvme-tcp",
    "address": "192.168.31.202", "port": 4420,
    "nqn": "nqn.2026-09.lo.g16:stormcos", "nsid": 3,
    "uri": "nvme-tcp://192.168.31.202:4420/nqn.2026-09.lo.g16:stormcos?nsid=3"
  }
}
```

An export that already exists is reused rather than a second one minted: **the
nsid is part of the address**, and issuing a fresh one for a volume that already
has an address changes it under whoever is holding the old one. The address
reported is the advertised one — a wildcard listen address tells a caller
nothing, and loopback is worse than nothing.

### Naming a machine's image by its host name

Which image a machine boots is a fleet decision, and it belongs next to the
images rather than in the network. A synonym in a `boothost` namespace, keyed on
the machine's **DNS name**, is that decision written down. Its SMBIOS serial and
its MACs are **aliases** of the same host (#199): a claim by any of them is a
claim of that host, so an agent that still claims by serial boots the same
image.

```bash
# This machine runs 10.22.
curl -X POST http://forge:9090/api/v1/synonyms \
  -d '{"namespace":"boothost","name":"stormblock1","volume":"stormcos-sno-10.22","label":"10.22"}'
# …and also answers to its serial and its MACs.
curl -X PUT http://forge:9090/api/v1/boothost/stormblock1 \
  -d '{"aliases":["C2NR0Q2","aa:bb:cc:dd:ee:ff"]}'

# At boot: one request, by name or any alias, and the answer is bootable.
curl -X POST http://forge:9090/api/v1/synonyms/boothost/C2NR0Q2/claim
#   → "host": {"name": "stormblock1", "claimed_as": "C2NR0Q2", …}
#   → a copy-on-write clone of the host's sealed golden, costing nothing until written
#   → and the nvme-tcp:// URI that reaches it

# Move that machine to a new image, or put it back.
curl -X PUT  http://forge:9090/api/v1/synonyms/boothost/stormblock1 -d '{"volume":"stormcos-sno-10.23"}'
curl -X POST http://forge:9090/api/v1/synonyms/boothost/stormblock1/rollback

# A machine known by its serial gets its DNS name: assignment, golden, history
# and clones come with it, and the serial stays an alias.
curl -X POST http://forge:9090/api/v1/boothost/C2NR0Q2/rename -d '{"to":"stormblock1"}'
```

**Universal boot (#200): one ISO, no tag.** A machine nobody has named claims
`boothost/default` with its first NIC's MAC, and gets a copy-on-write clone of
the default release of its own — never a byte copy, never another machine's:

```bash
curl -X POST 'http://forge:9090/api/v1/synonyms/boothost/default/claim?mac=0c:c4:7a:00:00:01'
#   → "host": {"name": "mac-0cc47a000001", "provisional": true, "new": true,
#              "mac": "0c:c4:7a:00:00:01", "aliases": ["0c:c4:7a:00:00:01"]}
#   → boothost/mac-0cc47a000001 pinned to the default, hostgolden/mac-… its own
curl 'http://forge:9090/api/v1/boothost?unnamed=1'        # machines waiting for a name
curl -X POST http://forge:9090/api/v1/boothost/mac-0cc47a000001/rename -d '{"to":"server1"}'
```

The same MAC again is the same machine and the same golden; once named, the MAC
(and `mac-<hex>`) are aliases, so a claim of `boothost/server1` or of
`boothost/default` with that MAC boots the same golden. A default claim's
SMBIOS `serial` is used only when an operator made it an **alias** of a host
(#202): that host is claimed, keeping its image, and the MAC becomes an alias
of it too. A host merely *named* by a serial is never claimed by it: seven
MicroCloud blades share one chassis serial, and it names server1's old host.
A MAC a host already has wins. A default claim with no MAC, or with
something that is not a unicast MAC, is a 400 and makes nothing.

**A name from DNS (#204, stormbootx#23).** A machine whose media states no tag
claims the first label of its DHCP or PTR name, with its MAC and serial:
`POST …/boothost/server3/claim {"mac": …, "serial": …}`. If no host answers to
`server3`, the machine may still be one under another name:
- its MAC's host, else the host its serial is an alias of. A serial only
  counts as an alias an operator set, never as an assignment named by a serial;
- a provisional `mac-<hex>` host found that way is **renamed** to `server3`,
  its old name kept as an alias. Its golden and history move with it;
- a host with a real name keeps its name, and `server3` becomes one more alias
  of it. Two DNS names for one machine is the operator's to settle;
- found by neither, `server3` is a new host pinned to the default, with its
  MAC (never the serial) as its alias.

The reply's `host.resolved` says which: `"known"`, `{"renamed_from", "by"}`,
`{"alias_added", "by"}` or `"new"`.

`GET /api/v1/boothost` lists every host with its aliases, former names,
assignment and golden; `GET /api/v1/boothost/{name|alias}` finds one. Two hosts
never share an alias — setting one that another host already answers to, or
renaming onto it, is a 409 naming both — and nothing becomes an alias by
itself: MicroCloud nodes share a chassis serial, so which machine a serial means
is said explicitly. In the `boothost` and `hostgolden` namespaces, resolve,
re-point, rollback and claim accept an alias; `DELETE` takes the exact name.
Hosts are kept in `synonyms.json` (`hosts`) beside the synonyms they name.

**What a machine last booted (#177).** Every boot claim leaves a record on
the host, `last_claim`, which a manager reads on `GET /api/v1/boothost/{name}`
(and its list) and on the assignment, `GET /api/v1/synonyms/boothost/<tag>`
(and the synonym list). It holds:
- `claimed_at`, `claimed_as` (the name, alias or `default` it claimed as);
- what it got: `clone` and `clone_name`, `host_golden`, `release` (the
  volume `boothost/<tag>` pointed at) and `assignment_version`;
- `host_nqns` it was bound to;
- the boot agent's `agent` and `inventory` as it sent them with the claim
  (stormbootx#90: `name`, `version`, `commit`, `media`, `update_serial`,
  `update`; stormbootx#20: MACs, NIC drivers, storage controllers and disks).

Each of `agent` and `inventory` is kept only when it is a JSON object of at
most 16 KiB, since the claim is the one open write. The record also keeps the
`mac` the claim named, when it named one (#456). It is persisted and survives
a restart.

**Each boot agent's last claim (#456).** A boot claims twice: stormbootx, then
the initramfs a few seconds later. `last_claim` is always the second, so the
host also keeps `claims_by_agent`, the last claim of each agent by its `name`
(`stormbootx`, `stormblock-initramfs`; `unnamed` when none was sent), on the
same endpoints. stormbootx's record carries its version and its self-update
trial result (`agent.update`, stormcentral#286). At most 8 agents are kept;
when full, the one heard from longest ago makes room.

**Attestation and the TPM mark (#216).** Each host carries `tpm: required |
none` (unset = none), set by an admin or the platform (`PUT
/api/v1/boothost/{name}/tpm`, destructive: the node token cannot downgrade
it), and the record of its last boot claim (clone, claimed at, host NQNs,
host golden, golden). `GET /api/v1/boothost/{name}/attestation` (by name only)
returns both, with the clone → host golden → golden chain checked when it is
read; stormcert reads it with a Kubernetes bearer allowed `get` on `boothost`.

**Who made it (#422).** Volumes, synonyms and host records carry their
creator (the reviewed caller, `kubernetes:<user>`, or `node`) and the
`labels` given at create (`storm.io/test-run`), on `GET`. A Kubernetes bearer
may delete, detach or remove what it created itself with `delete`; anything
else needs `destroy` (storage-admin). See docs/auth.md.
See [docs/auth.md](docs/auth.md#boot-chain-attestation-and-the-tpm-mark-216-stormcert23).

**Boot intent (#148).** Each host carries an intent its boot agent reads before
it claims: `auto` (never set; claim and boot), `local` (boot the local disk, no
claim), `install` (claim, and the initramfs installs over the local disk:
its system half laid again, its data half kept, #311), or `fresh` (#754,
stormbootx#262: the boot agent wipes the drives the install takes first, then
it is `install`; the claim says `install` with `fresh: true`). `install` and
`fresh` are one-shot: once the flow-over has moved everything and
`local-boot` has laid the ESP and boot pallets and judged the disk bootable, the
adopting engine reports it and the intent becomes `local`. That report comes
from the installer's session, before the machine has booted from the disk; the
owner wants it to come from the first local boot (#220).

```bash
curl http://forge:9090/api/v1/synonyms/boothost/ac1f6b8aa79c/intent   # open; name or alias
curl -X PUT http://forge:9090/api/v1/synonyms/boothost/server1/intent \
     -H "Authorization: Bearer $ADMIN" -d '{"intent":"install"}'
```

See `docs/auth.md` "Boot intent" for the whole path.

**Why not DHCP.** DHCP can carry a pointer — a `root_path`, a boot file — and
it is the wrong home for one. A lease is not a source of truth; the mapping
would live in the network layer while the thing it names lives here, which is
two places to change and a way for them to disagree. It does not survive a
change of boot method, because firmware with an NVMe/TCP boot extension takes
its target from its own configuration rather than from a DHCP option. And a
DHCP option is one static string, so it cannot answer the same name with
different locations — which is what load balancing across appliances needs.
DHCP's job stays the one it is good at: handing the machine an IP.

A service tag is the right key because it is the machine, not a NIC: it
survives a network card being swapped, which a MAC does not.

The initramfs claims as the machine **the firmware claimed as** (#249):
stormbootx hands its name and host NQN down in two volatile EFI variables
(`StormBootTag`, `StormBootHostNqn`), and only when nothing was handed down
does `/init` fall back to the SMBIOS serial or UUID — a guess, which boots but
never installs over a disk carrying a slab (`rd.stormblock.trust-smbios=1`
lifts that). See `docs/boot-hooks.md` "Whose image".

### Where a volume is placed: `system` or `data`

A volume lives in one half of the node's mutable storage — `system` (goldens,
which an install replaces wholesale) or `data` (identity and state, which no
install path formats). Name it on `POST /api/v1/volumes` or on
`/api/v1/volumes/import` with `"role": "system"|"data"`; leave it out and the
node decides, which matters on a box whose drives carry *only* data slabs — a
registry node, whose content is meant to outlive a rebuild. There the default
was a system slab that does not exist, and every write failed at its first
allocation while reads went on working (#92, #93).

### Tiers, and the `fast` tier nothing reaches unasked (#672)

Each slab has a tier: `hot`, `warm`, `cool`, `cold` or `fast`. A volume
prefers one, `hot` unless it names another (`tier` on `POST
/api/v1/volumes` and `/v1` create), and falls back through the others
hottest first: a tier is a preference, never a refusal (#151).

`fast` is opt-in. It is the small SSD beside a blade's system HDD (the
owner on #672: "put the system on the rotating, and have the option of
putting stuff on the ssd"), and the build VMs' private drive is its first
user. It is in no fallback chain. It is not the any-slab fallback. A
redundancy promise or a default role does not count it. An affine volume
that did not ask for it is never kept on it. So a volume that does not name
`fast` never lands there, even with every other slab full. One that names it
does, and spills to the shared tiers when it is full.

A clone takes its source's tier unless it names its own: `tier` on `POST
/api/v1/fstemplates/{id}/clone`, `POST /api/v1/volumes/{id}/clone` and a
`/v1` create with a `source`. What it shares stays where it is, and its
own writes go to the tier it names. So a `fast` claim cloned from the
`pvc-ext4j` blank on the HDD writes to the SSD. A `fast` slab is made with
`POST /api/v1/slabs {device_path, role: "data", tier: "fast"}` (stormdrive's
DrivePolicy enrolls it) or `stormblock slab format --tier fast`. On disk it
is tier byte 4: an engine before v24.30.0 reads a `fast` slab as `cold` and
a `fast` volume as `hot`.

### Preformatted filesystem templates — mkfs once, clone forever

> **A template is a volume that has been sealed (#76, v12.0.0).** Lineage
> (`parent`), `sealed` and the filesystem record (`fs`) live on every
> volume. Sealing is a state — `POST /api/v1/volumes/{id}/seal` — not a
> second object; cloning is `POST /api/v1/volumes/{id}/clone` and always
> stamps a fresh filesystem UUID; `GET /api/v1/volumes/{id}/lineage` walks
> the ancestry; and `from_template` accepts any sealed volume by id or name.
> The `/api/v1/fstemplates` surface below is the same model with a name and
> a clone count kept beside it.
>
> **A template's format always finishes (#141, v18.3.0).** A create runs to
> the end even if its caller stops waiting, and a format an engine was
> stopped in the middle of is finished at the next start. `formatting: true`
> on a template means the engine is laying it down.
>
> **Nothing is minted ahead of a claim (#137, v18.0.0).** A mint is a
> sub-millisecond snapshot, one superblock write with its flush, and one
> metadata persist. A clone of a sealed blank is verified by reading its stamp
> back, not by an fsck of its own, because the blank was checked when it was
> sealed. So `claim` mints on demand and no volume on a node is one nobody
> asked for; `examples/claim_timing.rs` and `ci-claim-timing.sh` measure it.

### Volumes and images (#138)

Goldens stay volumes underneath; what a volume *is* and whether anything is
using it is on every entry of `GET /api/v1/volumes`, so a console can show a
Volumes view of what running containers and VMs use and an Images view of the
rest without naming conventions:

- **`kind`**: `volume` (anything unsealed), `golden`, `blank` (a template's
  sealed volume, or a blank an image shipped), `media` (a whole-disk image or
  ISO), `snapshot` (a `/v1` snapshot, i.e. a VolumeSnapshot) or `template` (a
  template's scratch volume).
- **`in_use`** and **`attachments`**: every way the engine is serving it right
  now. That covers ublk devices with the mount point, boot devices the engine
  adopted, NVMe namespaces on the shared subsystem, per-volume subsystems, the
  serving layer's wiring, exports and iSCSI LUNs. The delete guards use the
  same answer. Below them, a ublk device (created or adopted) **holds** its
  volume in the volume manager, which refuses to delete a held volume on
  every path, the internal ones included (`409 … in use by ublk device
  /dev/ublkbN: detach it first`, #267). The hold is taken when the device
  starts, not once it is ready, and a delete reads the holds again right
  before it removes the volume, so a delete racing an attach either is
  refused or the attach answers `404` with its device taken down (#493).
  A device that does not come up (the kernel's id waited for up to 5 s,
  one slower than 500 ms logged with its time) keeps the hold until its
  server has exited, and the attach answers `409` with why, not that ublk
  is not on the node (#554).
  A detach keeps the hold until the device's server has exited and
  answers only then, so a delete right after it never runs under a device
  still serving reads; a detach of a device held open exclusively (a mount
  being made, not yet in the mount table) is `409` like a mounted one
  (#502).
  The serving layer's GC of an
  ephemeral export whose volume is still a device on the node keeps the
  withdrawn row and deletes the volume once it is detached.
- **`attachments[].remote`** (#292): the remote hosts connected right now to
  the target serving that attachment, from the live connections rather than
  from who may connect: `host` (host NQN or initiator IQN), `addr` (without
  the port), `protocol` (`nvme-tcp`, `iscsi`), `target` (subsystem NQN or
  target IQN), `connections` (an NVMe/TCP host's admin and I/O queues
  counted together) and `since` (epoch seconds, the oldest). A host connected
  to a subsystem reaches every namespace in it, and an iSCSI session every
  LUN of its target, so this is per target. The engine does not record which
  namespace a host has read. Absent when nobody is connected, and for a ublk
  device. `GET /api/v1/exports/{id}/connections` gives the same for one
  export. `GET /api/v1/connections` gives every remote host connected to any
  target of this engine: what a release or storage-off guard waits to see
  empty (stormcluster#15/#21). Discovery-only connections are not counted.
- **`consumer`**: the volume's owner (`PUT …/owner`: a PVC, a VMI, …), else the
  mount a ublk device carries.
- **Where it is mounted** (#658) is read from every mount namespace on the
  node (`/proc/*/mountinfo`, each namespace once, PID 1's first, at most
  every two seconds): a service's `/state` or a pod's `/var/log/pods`, not
  only what PID 1 sees. A detach refuses a device mounted in any of them. A
  ublk device a `/v1` attach made is keyed by the `/v1` id; it is counted
  for its engine volume, as are the boot devices an adopting engine took
  over. Bounded (#685): at most 50,000 lines of one namespace's table and
  256 mount points a device are kept, and a namespace with more is named
  once in a WARN (`mounts: the mount namespace … has more than 50000
  mounts`), the sign of a mount propagated back into its own tree. While
  one request reads the tables, the others are given the last ones.
- Filters: `?kind=volume|golden|blank|media|snapshot|template` (comma-separated),
  `?kind=image` for everything but `volume`, `?in_use=true|false`,
  `?unowned=true`. With no filter the listing is what it always was.
- **Owners on every clone door** (#649): `owner` (`{kind, namespace, name,
  uid}`: the Pod, container, VM or claim) is taken by `POST
  /api/v1/volumes/{id}/clone`, `POST /api/v1/volumes` (with or without
  `from_template`), `POST /api/v1/fstemplates/{id}/clone` and `…/claim`, and
  a `/v1` create, and recorded before the volume is answered. `[owners]
  require_on_clone = true` refuses a clone that names none on all of them
  (`422`, `a clone names its owner`). It is off until every writer sets one
  (stormd#75, rustkube-node#372, stormblock-registry#174, stormvm#129,
  stormblock-csi#69).
- **A release's clones are born claimed** (#670): `owner` on a golden entry
  (`[[slab.golden]]` in an image spec, a `compose/slab` golden) is set on
  every clone the entry takes, never the golden, and kept in the slab's
  record. A stage or install carries it to the node's copy; a volume the
  node keeps by name with no owner takes the release's, a claimed one keeps
  its claim. The release's writer says the service (stormcos's image spec):
  the image itself has no service to derive one from.
- **The orphans** (#649, #115): `GET /api/v1/volumes/unowned` lists every
  writable clone no owner claimed, largest first: its name, namespace,
  parent (id and name), virtual and allocated bytes, whether it is in use
  and who (a mount), and when and by which caller it was made where
  `creators.json` recorded it (`created_at`, `age_secs`, `created_by`; a
  template clone, or one made before #422, has none). Totals beside it.
  Nothing is deleted, by this or by the engine.

```
GET /api/v1/volumes?kind=volume&in_use=true   # the Volumes view
GET /api/v1/volumes?kind=image                # the Images view
```

The engine publishes the volume API's in-memory table in the background.
`GET /api/v1/volumes` (including `?placement=true`), `/volumes/unowned`, and volume show read its
last complete generation without waiting for the volume manager or extent map.
Before the first table is published, the list returns 503 immediately; it
does not queue behind the initial metadata scan.
The listing's `generation` and ETag identify that published table; a caller
that needs a later view can repeat the request with `?since=<generation>`.
Successful writes queue a new table generation after their durable metadata
write and answer without waiting for the full table scan. A list immediately
after a write may still show the previous generation.
Volume health, access, secret status, lineage and digest metadata use the
same table. Placement and health aggregation copy one volume's map under the
extent map lock, then count legs after releasing it. The publisher similarly
computes exclusive, shared and physical bytes from one copy per volume. Health
checks the set of slab IDs under a short registry read, then scores the copied
map without that lock. Flush and parity resync select slabs or stripes from a
copied map before doing their work. File, content and pallet
signature reads resolve a handle from the published catalog before reading
the volume's bytes.
Synonym target summaries and template-orphan listings also use published
volume rows. Release availability resolves the same published catalog handle
as a release download, so a release created just before the table refresh is
available immediately. Stormdist root presence uses catalog handles for the
same reason. Array creation formats its slab before taking the volume manager
and publishes its array-to-slab catalog mapping before returning the create
response.

Rebuilds read current device bytes when they copy a leg shared by a writable
clone and a sealed parent. Dirty-stripe and resync parity repair give the
clone private parity legs; they leave the sealed parent's shared legs alone.

Formatting a filesystem is the expensive part of provisioning a volume: a
256 MiB ext4 laid down over the network takes ~20 s, while cloning a sealed
template is effectively instant and starts at near-zero allocation. So format
once, seal, and clone:

```bash
# Format + seal in one call — the engine writes the filesystem locally.
# The default is what `mke2fs -t ext4` produces.
curl -X POST http://node:9090/api/v1/fstemplates \
  -H 'Content-Type: application/json' \
  -d '{"name":"ext4-256m","size":"256M","label":"storm"}'

# A variant for a consumer that predates some of it, told apart by name.
# `features` is an `mke2fs -O` list; `journal` and `fs` (ext2/ext3/ext4) are
# the other two knobs.
curl -X POST http://node:9090/api/v1/fstemplates \
  -H 'Content-Type: application/json' \
  -d '{"name":"ext4-plain-256m","size":"256M","journal":false,
       "features":"^64bit,^metadata_csum"}'

# Clone one per consumer — a snapshot plus a fresh filesystem UUID
curl -X POST http://node:9090/api/v1/volumes \
  -H 'Content-Type: application/json' \
  -d '{"name":"pvc-1","from_template":"ext4-256m"}'

# An XFS blank (the built-in PVC driver's blanks are ext4, pvc-ext4j-<MiB>m;
# XFS is for whoever asks for it)
curl -X POST http://node:9090/api/v1/fstemplates \
  -H 'Content-Type: application/json' \
  -d '{"name":"pvc-xfs-1t","size":"1T","fs":"xfs"}'

# Check any volume's filesystem; ?repair=true corrects what it can (ext only:
# an XFS volume is walked and reported, never repaired)
curl -X POST http://node:9090/api/v1/volumes/<uuid>/fsck
```

**Every feature is a per-template choice**, expressed in `mke2fs` terms rather
than re-invented as flags: a filesystem kind (`ext2`/`ext3`/`ext4`), a journal
switch, and an `-O` list. For the journal:
RouterOS cannot replay a journal, so one that ever goes dirty there leaves the
filesystem read-only permanently, while a Linux host or VM wants the crash
consistency.

**XFS as well as ext4** (#147): `"fs": "xfs"` formats with
[`mkfs-xfs`](https://github.com/glennswest/mkfs.xfs.rs), the same filesystem
`mkfs.xfs` 6.15 writes (v5, CRCs, finobt, rmapbt, reflink, bigtime), from 300 MB
up. The log it zeroes is a discard on a thin volume, so a 2 GiB XFS blank
costs 6 MiB. Sealing checks what can be checked without `xfs_repair`: the
superblock's CRC and flags, then the whole tree walked by
[`fio-xfs`](https://github.com/glennswest/fio.xfs.rs) with every v5 checksum
checked; the crate has no checker of its own. An XFS template refuses
`features` (an `mke2fs` list), `journal: false` (XFS always has a log), and
`seed` (`fio-xfs` reads XFS and has no writer: #671). A claim or clone of an XFS blank
gets a new UUID the way `xfs_admin -U` gives one: `sb_uuid` changes, the old
UUID stays in `sb_meta_uuid` (the one the metadata blocks carry), and the
`META_UUID` feature is set, one sector per allocation group. The log's record
headers name the UUID too, and the kernel refuses a log whose UUID is not the
superblock's (#225), so the whole log is rewritten under the new UUID first
(`mkfs_xfs::admin::set_uuid`, as `xfs_admin` does it): a claim costs a log of
writes (64 MiB for a filesystem under 128 GiB, up to 2 GiB), where an ext4
claim costs one sector. That matters more than for ext4, because the kernel
refuses to mount two XFS filesystems with one UUID at all. `ci-xfs-verify.sh`
checks blanks and claims with `xfs_repair -n`, `blkid` and `xfs_db`;
`ci-xfs-mount-verify.sh` attaches a blank and two claims over NVMe/TCP to a
real kernel in QEMU, which mounts all three at once, writes, remounts and
reads back.

**Every clone is stamped with its own filesystem UUID.** Without that, two
clones of one template collide on mount-by-UUID and in the blkid cache the
moment both are attached to one host. It happens here because every consumer
clones *through* the engine — a UUID stamped in a layer above would miss the
clones that layer never touches. The default profile carries
`metadata_csum_seed`, so checksums are seeded from the superblock rather than
the UUID and the stamp stays a single write; a filesystem with `metadata_csum`
and no seed has one pinned from its current UUID first, as `tune2fs -U` does.

**Every clone is checked before it is handed out**, and a clone that does not
pass is discarded rather than handed over (`"verify": false` to skip). The same
check is available for any volume at `POST /api/v1/volumes/{id}/fsck` —
RouterOS has no fsck and cannot cleanly unmount a network disk, so a volume it
leaves dirty has nowhere else to be repaired.

A check without `repair` reads **what the volume's next mount would find**
(#496): a snapshot taken at one moment (writes in flight land first), its
journal replayed, its orphans released and its superblock's free counts
summed from the group descriptors on the snapshot, as a mount does, then the
read-only check (`e2fsck -fn` after a mount and unmount); the snapshot is
deleted after. The reply says `"view": "snapshot"` and what was `replayed`.
The temporary snapshot's final metadata persist runs after the manager mutex
is released, so a slow device flush does not hold up other volume operations.
Read live (`?live=true`), a mounted filesystem's blocks come from different
moments and its journal holds the newer copies, so a check reports bitmaps,
counts and checksums no mount would see. A sealed volume is read as it is
(`"view": "sealed"`); a secret one, which cannot be snapshotted, live with
`why_live`.

Sealing runs a real fsck and refuses a filesystem a consumer could not mount
read-write — `VALID_FS` clear, `ERROR_FS` set, journal replay pending, orphan
cleanup pending, or anything the check turns up. A template that seals dirty
fails much later, inside a container, as `Read-only file system`. Pass `?force=true` to override, and
`{"format": false}` at create time to have an initiator lay the filesystem down
over an export instead, then `POST /api/v1/fstemplates/{id}/seal`.
The check reads the volume through a read-ahead view (#677): the extents it
maps are read first, in order, in 1 MiB I/Os, and the fsck's block-sized
reads are answered from memory (up to 512 MiB; past that, a chunk at a time).
It holds no lock. The log and the console (stdout) say what it read: bytes, I/Os and their size,
MB/s, reads answered from memory. A check over 10 s on a volume under 1 GiB
is a WARN naming that and the engine's locks at the time.

**A template is one volume, and deleting it takes that volume with it.** The
scratch volume a template is formatted on is dropped the moment it is sealed —
the sealed snapshot holds its own refcounted extents and does not depend on the
volume it was taken from — and `DELETE /api/v1/fstemplates/{id}` purges what is
left unless asked not to (`?purge=false`). A create that fails anywhere, at
format, at seed or at seal, leaves nothing behind, so retrying a name does not
cost two more volumes each time. For a node that already accumulated debris,
`GET /api/v1/fstemplates/orphans` lists volumes named like a template's that no
template claims, nothing on this node is serving, and no pull job owns;
`DELETE` on the same path reclaims them. The automatic template reaper applies
the same pull protection, so a mirrored image golden named `fstemplate-img-*`
stays on the target (#814). Clones are named by their consumer, so they are
never in that set.

**A template is its sealed volume; there is no `broken`** (#663, after
#281). A template is `formatting` or `ready`. One whose sealed volume is gone
(server8: an install re-laid the half the release's blank was in, under a new
id) is made whole:
1. the blank of its name the slabs carry now (`pvc-ext4j-64m.golden`) is
   that template from now on;
2. else a plain blank (no seeded files, no parent) is minted again in the
   data half, under the same id;
3. else the record is dropped, and the template is minted again by whoever
   uses it.

This runs at startup (each line on the console: `fstemplate pvc-ext4j-64m:
its sealed volume … is missing; minted again in the data half as …`),
inline when a clone or claim finds the volume gone (the claim then succeeds),
and in the background when the listing finds one gone. The listing leaves
such a template out until it is whole, looking for volumes in a set kept
beside the volume manager and never under its lock: that lock is held through
every create, clone and delete's durable persist, and asking it once per
template kept the listing from answering for 30 s on a busy node (#358).
A volume that is there and unsealed is sealed again. Adopting the slabs'
blanks never makes a second record of one name. A clone of a template that
was dropped answers 404; one that could not be made whole answers 409
`fstemplate <name> is gone: <why>. It is not sealed and cannot be cloned;
mint it again`. Health carries `fstemplates: {ready, minting, ladder}`, the
ladder as `pvc-ladder: 5 of 5 ready` or `pvc-ladder: 4 of 5, being minted:
pvc-ext4j-64m`.

Formats do not queue. No lock is held across a format, a check or a stamp, and
the formatter takes `&self` so one format fans out across block groups.
Measured on a Fedora 6.17.1 host: one 256 MiB template formats and seals in
**50 ms**, four concurrently in **79 ms** total; a clone costs 54–86 ms
including its verification fsck.

Verified against real consumers rather than only against itself: clones
exported over iSCSI and attached with open-iscsi are read by `blkid`, pass
`e2fsck -fn`, mount read-write four at a time, take writes, unmount and check
clean again (`ci-fstemplate-verify.sh`); and a clone attached to RouterOS over
NVMe-TCP takes writes, with the disk table's free-block and free-inode counts
moving to match.

### Clone-per-consumer, reset on restart

Untar a golden image **once**, then clone it per consumer — a clone copies
no data, it shares the source's extents and diverges copy-on-write. When a
consumer restarts, reset it instead of deleting and re-cloning: the volume
keeps its id and only the extents it actually wrote are touched, so the cost
tracks divergence rather than image size.

```bash
# Clone the golden image for a new container instance
curl -X POST http://node:9090/v1/volumes \
  -H 'Content-Type: application/json' \
  -d '{"name":"container-1","size_bytes":536870912,
       "source":{"kind":"volume","id":"<golden-uuid>"}}'

# On restart: squash divergence, back to the golden image
# → {"freed_extents":3,"restored_extents":3,"shared_extents":47}
curl -X POST http://node:9090/v1/volumes/<clone-id>/reset
```

Reset is refused while the volume is attached, since its contents cannot
change under a live host.

### A volume in use mirrored to another node (#295)

`POST /api/v1/volumes/{id}/mirror {"target": "nvme-tcp://…"}` (admin) sends
every write of a volume in use (a VM's disk over ublk) to a fresh volume on
another engine, attached for this node over NVMe/TCP, and copies the extents
already mapped in the background; `GET /api/v1/volumes/{id}` says `mirror
{state: copying | synced | failed, …}`; `DELETE …/mirror` lets in-flight
writes and the copy's extent in flight land (no copy write follows, #715), flushes the target and lets go: the switch-over and the
abort. An error on the target never reaches the guest. docs/migration.md §3.

### A disk served from two nodes: ANA and the epoch (#83)

A volume served from two nodes on one subsystem NQN, at one NSID and under
one id (`POST /api/v1/volumes {"id": …}` on the second node) is one multipath
namespace to a Linux host. Each node says how to use its path with
`PUT /api/v1/volumes/{id}/ana {"state": "optimized" | "non_optimized" |
"inaccessible" | "persistent_loss" | "change"}`. Connected hosts get an ANA
change notice and move their I/O, with no unmount. I/O on a path that does
not serve fails with the path status, and the host retries elsewhere. The
state is kept in `ana.json` across a restart. Give the nodes disjoint
`[management] nvme_cntlid_range`s.

`/v1` attaches carry the volume's `epoch`; a stale one, or none once the
volume has been fenced, is refused with 412. `POST /v1/volumes/{id}/fence`
takes every attachment below the new epoch away before it answers: the
namespace leaves the host's subsystem, and a write already waiting for its
data is refused. Details, and what was checked with the Linux kernel:
`docs/migration.md`.

### Multiple connections per iSCSI session (MC/S)

An iSCSI session can carry several TCP connections, so an iSCSI-only consumer
is not limited to one stream. The target offers up to `max_connections`
(default 4) and negotiation takes the **lower** of that and what the initiator
asks for — an initiator that wants one connection still gets one, so raising
the cap cannot change what an existing consumer sees.

```toml
[iscsi]
max_connections = 4
```

A login carrying a non-zero TSIH adds a connection to that session rather than
starting a new one, and the ISID has to match as well: the two identify the
session together, and a TSIH on its own is guessable. One connection closing
now removes **that connection**, not the session — the session ends when its
last connection does.

The part that had to be right first: **CmdSN belongs to the session, StatSN to
the connection** (RFC 7143 §4.2.2.1). One shared command window is handed to
every connection that joins, so an initiator with two paths is told one
consistent thing about its own flow control. Tracking it per connection — which
is what single-connection code could get away with — would have each connection
advertising a different window for the same session.

`GET /api/v1/sessions` reports the per-session connection count. NVMe-oF reaches
parallelism through queue count instead, so this matters for consumers that are
iSCSI-only.

### Moving a volume — re-home, or shrink

Growing is a resize (above). Shrinking is not, and cannot be: the extents past
the new end are freed immediately and **xfs cannot shrink into that**, so
`resize` refuses it. The only safe form of "make this smaller" is to build a
new, smaller filesystem and copy the contents across — which is what a move is,
and why the copy is at the filesystem level rather than the block level. A
block-level clone would faithfully reproduce the size being escaped.

```bash
# Copy and verify. Nothing is destroyed — all three volumes exist afterwards.
curl -X POST http://node:9090/api/v1/moves \
  -H 'Content-Type: application/json' \
  -d '{"volume_id":"<uuid>","target_name":"var-small","target_size":"24G"}'

# → {"move":{"state":"ready_to_commit","verified":true,
#             "target_volume_id":"…","rollback_snapshot_id":"…"}}

# Repoint whatever used the source at the target, then:
curl -X POST http://node:9090/api/v1/moves/<move-id>/commit   # source goes
curl -X POST http://node:9090/api/v1/moves/<move-id>/abort    # target goes instead
```

**Two calls, because the ones people skip when they script this are the ones
that matter.** The first snapshots the source (copy-on-write, so it costs
metadata and doubles as the way back), creates the target, formats it to match,
streams the contents across and *fsck's the result* — and stops. The source is
untouched. Only `commit` deletes it, and only after the caller has moved its
consumer over, which is the one thing the engine cannot know.

The copy is streamed straight from one filesystem into the other with no scratch
file and no whole-archive buffer, so a 64 GiB volume holding 2 GiB moves 2 GiB.
It goes through tar rather than a hand-rolled tree walk, which is what preserves
modes, ownership, timestamps, symlinks, hard links, device nodes and extended
attributes — SELinux labels among them, without which a rootfs stops booting.
Both ends count what crossed independently and a mismatch in any category fails
the move.

A move is **offline by contract**: an exported or attached volume is refused,
because anything written during the copy would not be in the target. It is
*restartable* rather than resumable — an interrupted move is discarded and
re-run, which costs time and never data.

### Emulated drives for scale tests (#208)

`emulated://<name>?size=256T|1P[&backing=<dir>][&lbs=512][&volatile=1]` is a drive that
reports the size it is given and stores only what is written:

- **Where the data lives:** in memory, in 64 KiB pages, or under `backing`,
  in 1 GiB sparse chunk files that outlive the process.
- **Directory backing costs what is written** (#300): each chunk file is
  opened once and kept open (256 at most, then the least recently used is
  closed). Which chunks exist is known, and the bytes held are counted per
  chunk with one `fstat` after each change, never by rescanning the
  directory. Through the API (`ci-emulated-format-verify.sh`), an ext4
  template on two 256T drives took 8.3 s at 1T and 66.9 s at 16T, against
  5.1 s and 40.5 s in memory. A **1 PiB** ext4 template is made in core
  since mkfs-ext4 v4.1.1 (fio-ext4 v1.8.1): format and seal (a full check)
  on two directory-backed 1P drives in 1016 s, 1.6 GiB peak, 4.7 GiB
  stored; the format alone straight onto one drive 258 s, its check 382 s,
  1.1 GiB peak (`ci-emulated-pib-verify.sh`). What the template path adds
  over a straight format is #403.
- **What it does not store:** a range never written, written with zeros, or
  discarded holds nothing and reads as zeros. So formatting a 1 PiB slab
  (64 GiB of slot table) takes 0.1 s and stores nothing.
- **Where it is accepted:** wherever a device path is, including `[[drives]]`
  (or `kind = "emulated"`), `POST /api/v1/drives`, `POST /api/v1/slabs` and
  `slab format`.
- **A volatile cache** (`volatile=1`, in memory only, #172): writes and zeroes
  are held until a flush, and `drive::emulated::crash(name, seed, keep)` cuts
  the power. Every flushed write stays, and each cached write is kept with
  probability `keep`. This is the power-cut test at the size of an install
  disk.
- **Identity:** one name is one drive for the life of the process. It reports
  `device_type` `Emulated`, and `GET /api/v1/drives` adds `emulated
  {name, stored_bytes, backing, failed}`.
- **Failing it:** `POST /api/v1/drives/{id}/emulate {"failed": true}` makes
  every I/O answer EIO until `{"failed": false}`. That is the rebuild test;
  a real drive answers 409.

`examples/emulated_scale` formats and reopens N of them. On dev, at 1 MiB
slots:

- **Memory:** about 130 MiB resident per PiB with the slabs open. That is the
  free map, 1 bit a slot (#155), so 160 drives of 1 PiB need about 20 GiB.
- **Reopening a slab:** 3.3 s per 1 PiB drive, which is reading its slot
  table.

At engine restart, configured drives and their slab scans run with at most 64
in flight. A slab's open reads its 4 KiB header and every committed slot-table
entry to rebuild the free map; format 2 initially commits 1,048,576 entries
(64 MiB of table) even on a 256 TiB empty drive, while a format-1 slab reads
its entire table. Open builds the free map as entries arrive; for a slab with
up to 65,536 occupied entries, adoption reuses those entries instead of
reading the table twice. Full slabs retain no large open-time entry list.
Each successful slab open logs its elapsed
milliseconds. The management port is already listening during discovery:
`GET /api/v1/health` reports `status: starting` and the paths in
`slabs_opening`; storage routes answer 503 until all slabs and volume records
are adopted, then the same listener serves the full API.

`tests/it/integration_emulated.rs` runs a mirror on three 256 TiB drives
through a drive failure and a rebuild.

### Growing the pool on disk pressure

Thin volumes overcommit, so a node can run out of **physical** space while every
volume still reports free virtual space — invisible until writes start failing,
and confusing when they do. The pool watches its own utilisation and adds a slab
when it crosses a high-water mark:

```toml
[pressure]
enabled = true
high_water_pct = 80          # add capacity at or above this
check_interval_secs = 60
min_slab_bytes = 1073741824  # smallest slab worth adding
max_slabs = 64               # backstop against a bad source list

# Where capacity may come from, claimed in order. Nothing is ever discovered.
[[pressure.sources]]
kind = "directory"           # creates a new backing file — never overwrites
path = "/var/lib/stormblock/grow"
slab_bytes = 8589934592

[[pressure.sources]]
kind = "device"              # claimed whole; adopted if it already holds a slab
path = "/dev/sdb2"
```

**Grow on pressure, never preallocate** — preallocating to the virtual size
gives back everything thin provisioning saved. The pool grows one slab at a
time, when it is actually needed. A slab is added rather than enlarged because a
slab's data region starts past a slot table sized at format time; growing one in
place would move every byte of data.

Sources are configured and never discovered: formatting the wrong device is
unrecoverable, and "it had no filesystem on it" is not consent. A `directory`
source only ever creates new files, which is also how to grow into the unused
tail of the node's own disk — mount the spare space and point it there. A
`device` source that already carries a readable slab is **adopted with its
data**, not reformatted, so a source claimed before a reboot comes back intact.

```bash
# How full is this node, and what is the watcher doing about it?
curl -s http://node:9090/api/v1/slabs/pool
```

The same answer carries **`capacity`** (#152): what each pool (`system`,
`data`, a dedicated array) can promise — its capacity × each drive's
**overcommit**, which stormdrive sets with `PUT
/api/v1/drives/{path}/overcommit {enabled, ratio, drive}` and the engine
keeps — and what it has promised: written + every unsealed volume's room to
grow. Each slab in `GET /api/v1/slabs` carries its `committed_bytes`. A data
claim past what its pool can promise is logged (`[capacity] admission =
"report"`, the default) or refused with 507 (`"enforce"`); the system half is
never refused. See docs/multi-drive.md §5.

Pressure with every source claimed is logged at error and reported as
`sources_exhausted` — the pool is under pressure and the engine is out of ways
to answer it, which is not a state to discover late. `stormblock_pool_used_pct`,
`stormblock_pool_free_bytes` and `stormblock_pool_slabs_added_total` carry the
same story to Prometheus.

### Growing a volume online

A volume grows in place, and the block device grows with it. `POST
/v1/volumes/{id}/expand` moves the volume's virtual size and then tells the
kernel, via `UBLK_U_CMD_UPDATE_SIZE`, so `/dev/ublkbN` reports the new capacity
and `xfs_growfs` has somewhere to grow into. **No quiesce**: resizing has no
consistency point to capture, and stalling a live `/var` to make it bigger
turns a day-2 operation into an outage. The capability is negotiated at device
creation and degrades to "the volume grew, the device did not" — said loudly —
on a kernel older than 6.12.

Shrinking is not the same operation and is not offered as one. A smaller size
comes back `409`: the extents past the new end would be freed immediately, and
xfs cannot shrink at all, so a shrink of a mounted volume destroys live data
with nothing to undo it. `VolumeManager::shrink_volume` exists for a caller
that means it. Moving a volume onto a smaller one, with its data, is a copy —
a different operation.

### A golden from a stopped VM's disk (#143)

`POST /api/v1/goldens {volume, name, provenance?, force?, ticket_secs?}` makes
a stopped VM's root volume (`<namespace>.<vm>-root`, after the guest powered
itself off) a named golden:
1. **In use:** it is refused while anything serves the volume, unless `force`.
2. **Snapshot:** a copy-on-write snapshot is taken (the VM's own volume is
   left alone) and sealed.
3. **Digest:** sha256 over every byte of the snapshot.
4. **Name:** `golden-<name>-<sha12>`, never over another volume. The same
   content made again answers `200` with the golden already there; a new one
   answers `201`.
5. **Record:** kept in `<data_dir>/goldens.json`: digest, size, the source
   volume, the golden it was cloned from (`parent`), the caller's
   `provenance`, and who made it.

The verb is destructive: the admin token, or a Kubernetes bearer allowed
`create` on `storage.storm.io` `goldens`. An off-node builder holds no
engine token. `GET /api/v1/goldens` and `GET /api/v1/goldens/{name}` read
the records.

**The reply** carries what forge needs:
- a **ticket** URL, `GET /api/v1/goldens/{name}/content?ticket=…`: the
  golden's bytes, Range-capable, open to the ticket alone (see docs/auth.md);
- an **`import`** body to send as is to forge's
  `POST /api/v1/volumes/import`. **Forge pulls**: the import resumes on
  drops (#125); with `sha256` it refuses content that is not that digest
  (`phase: verify`); and with `sha256`, `parent` or `provenance` it records
  the golden in its own `goldens.json` (`how: imported`). No node holds a
  forge credential.

A new ticket for an existing golden: `POST /api/v1/goldens/{name}/ticket
{ticket_secs?}`. The registry catalog entry is stormblock-registry#43's.

### An optional kernel image from forge on day 2 (#383)

A node takes its kernel set's optional module images (`gpu`, `misc`, ~268 MB
each) only when asked (stormcos#276: the node manifest's `[kernel] optional`).
`POST /api/v1/kernel/optional {images: ["gpu"], release?, kernel?, forge?}`:
1. **Which golden.** The release's manifest on forge (`GET
   /api/v1/releases/{release}/manifest`) lists the kernel set's optional
   goldens as entries with `optional: true`, `image` and `kernel`. The node
   takes the one for its image and the kernel it runs (`uname -r`; a
   manifest kernel without the architecture matches too). The release is
   the node's current generation (#122) unless named.
2. **From forge, with the node's enrolled certificate.** `[kernel]`:
   `forge_url` (else the host of the forge the node booted from, port
   9090), `client_cert`/`client_key` (default
   `/data/stormcert/forge-node.{crt,key}.pem`, stormcert enrolment) and
   `forge_ca` (default `/run/stormblock/forge/ca.crt`, #381). Forge lets
   that certificate read only sealed content and manifests (docs/auth.md).
3. **Pulled as an import** of `GET /api/v1/volumes/{golden}/content`
   (sealed volumes only, by Range): streamed with resume, zeros not written,
   its sha256 checked against the manifest's, sealed, and deleted on any
   failure. Then cloned under the image's name (`gpu`), the volume stormcos
   mounts.

It answers at once: `present` (both there: nothing happens), `pulling` (202;
`GET /api/v1/kernel/optional/{image}` for `cloning`, `ready` or `failed`, and
the import's progress), 422 when the manifest has no such image for that
kernel, 502 when forge is not reachable, 409 with no forge or no enrolled
certificate. Nothing is made unless it is whole. `GET /api/v1/kernel/optional`
lists them and what the node holds (`<data_dir>/kernel-optional.json`). On an
A/B switch, stormupdate asks the same with the next release and its kernel.

### Releases: available, or archived

A release names a volume; it never copies one, so the download streams out of
the image that was built. That also means a release can outlive its volume, and
until #106 nothing said which had: eight versions stood in the index with
manifests, digests and download links for bytes that had been reclaimed.

Two answers, in both directions:

- **A volume a published release names cannot be deleted.** It comes back
  `409`, naming the release, the same way a volume with a live export does —
  `DELETE /api/v1/releases/{version}` first, which withdraws the promise
  deliberately.
- **A release whose volume is gone reports `state: "archived"`**, and
  `GET /api/v1/releases/{version}/image.img` answers **410 Gone** rather than
  a 404 that reads as "no such version". Its manifest and notes still answer:
  the record of what a version contained is worth keeping after the bytes are
  not. The browser index drops the download link rather than offering one that
  cannot be taken.

The state is derived on every read from whether the volume resolves, never
stored — a stored flag would be a second copy of a fact the volume manager
already holds, wrong exactly when it mattered.

### One partition of a disk as the engine's drive (#894)

StormCOS Lite is installed beside EFI, `/boot` and root on one disk. The
engine takes one partition of it. The installer makes the partition (on
1 MiB) and calls the engine's own tool; no other code writes our format:

```
stormblock slab format PARTTYPE=7d3e5a91-6c24-4b8f-a05d-2e9147bc6f38 --role data
```

```toml
[[drives]]
path = "PARTTYPE=7d3e5a91-6c24-4b8f-a05d-2e9147bc6f38"
```

- **That type** is StormBlock's data slab, which Lite's installer and `image
  build` both give the partition. What it is named does not matter.
- **Names.** `PARTLABEL=`, `PARTUUID=` and `PARTTYPE=` are taken wherever a
  device path is. They are read from the disks' own tables (`drive::member`),
  so no udev is needed; a `/dev/disk/by-partlabel/…` or `by-partuuid/…` link
  that is not there is read the same way. Two partitions of one name are an
  error that lists both. The engine waits up to 10 s for one at its start.
- **Written:** the partition alone. Not the table, its copies, or any other
  partition.
- **A format is refused** on a device that is mounted or that an engine has
  open, whatever is said; and without `--force` (`"force": true`) on a whole
  disk with partitions and on a partition that holds a filesystem or a slab.
  So an installer that runs twice does not erase the volumes of the first.
  A partition that does not start on 4096 bytes is refused.
- **Blocks.** Volumes are 4096 as everywhere, over sectors of 512 or 4096.
- **Made longer:** the slab takes the room at the engine's start, by `POST
  /api/v1/slabs/{id}/grow` while it serves (after `partx -u`), or by `slab
  grow` with no engine running. It grows to four times its size when
  formatted, at most the disk's. **Made shorter than its slab:** it is not
  opened and not written, and is served again once it is long enough.
- **From its disk:** serial, model, WWN, rotational, SMART, the sector size.
  **Not applicable:** the partition table, boot files, discard of the whole
  disk, a low-level format, firmware. `slab info` and the drives API
  (`partition`) say so.
- It is never exported raw over iSCSI or NVMe/TCP, as a drive without a slab is.

`ci-partition-verify.sh` checks it in a guest with no udev, and that the other
partitions are unchanged byte for byte.

### A golden into a slab, offline (#87)

What the boot path does — a sealed golden in a slab, a copy-on-write clone
of it as a device — for a build tool with a slab image and no engine
(tinyanvil, instead of overlayfs on a loop-mounted golden):

```sh
truncate -s 8G work.slab && stormblock slab format work.slab --role data
stormblock clone  --slab work.slab --golden fedora.img --name work1
stormblock attach --slab work.slab --volume work1 --mount /mnt     # Ctrl+C releases
stormblock golden --slab work.slab --from-volume work1 --out new.img --seal
```

- `clone` imports the image (raw, qcow2, vmdk) once, as the sealed volume
  `golden-<stem>-<sha16>`: the first 16 hex digits of the sha256 of its
  content (the virtual disk, whatever the file's format). The next `clone`
  of an image with that content finds it and writes nothing. Only non-zero
  chunks are written; an image whose filesystem does not read is refused,
  and nothing is kept.
- The clone is `fs::clone_volume`'s: a fresh filesystem UUID, checked. It is
  refused when a volume of that name exists. `--golden` may instead name a
  sealed volume already in the slab (a `--seal`ed result, cloned again).
- A slab just formatted (records region, nothing allocated) is opened as
  empty. Any other slab with no records is refused, as by `attach`.
- `golden --from-volume` writes the volume's whole capacity, sparse, after
  checking an ext4 volume. `--seal` seals it in the slab as well.
- Checked by `ci-clone-verify.sh` (the built binary as root in a QEMU guest):
  golden, format, clone, dedup, mount and write, release, out, the result
  cloned into a second slab, the golden's other clone untouched with its
  own UUID.

On a running engine the same is `POST /api/v1/volumes/import` and
`POST /api/v1/volumes/{id}/clone`. An import's https `url` is verified against
the built-in roots and the node CA, `[management] tls_client_ca` (#750): the
node's own registry (`https://127.0.0.1:5100/v2/…/blobs`) signs with it. A CA
file that is missing or holds no certificate is left out, never a failure.

### Reading a slab without attaching it

`stormblock slab list` and `slab info` answer from a slab's header without a
daemon, a reactor or ublk. `slab volumes` does the same for what is *in* it:

```
$ stormblock slab volumes /dev/sda2
/dev/sda2: volume boot-cp-01 (2.1 GB, 540 slots, sealed) 88d5da3f-…
/dev/sda2: volume image-store-stormcos-0.1.0 (8.4 GB, 2100 slots) 3f2b…
```

The records are on the device, in the region the header's `meta_offset` and
`meta_size` name, and until #108 the only way to read them was to attach the
slab — which needs the kernel module and root, and makes the volume live. That
is the wrong thing to do while you are still deciding whether this is a disk to
touch at all: an initramfs asking "does this slab actually hold the volume the
loader entry names" must be able to ask without committing.

Read-only in the strict sense: the device is opened `O_RDONLY`, and a path that
does not exist is *not created* — the ordinary door creates what it cannot
find, which turned `slab volumes /dev/sdz` into a zero-byte `/dev/sdz`
reported as "not a slab".

Three answers, deliberately distinct, because a boot decision turns on which:

| output | means |
|---|---|
| `: volume <name> (…)` | positive evidence, greppable, in `slab list`'s shape |
| `slab <id> holds no volumes` | the slab can say, and says it is empty — formatted and never filled |
| `slab <id> keeps no volume metadata` | the slab cannot say; its records live wherever `rd.stormblock.meta=` points |

**Records that do not read (#775).** An engine opens a v2 slab's newest
superblock and refuses a tree with a fault (`metadata page 4 is named twice
or past the region`). `slab salvage` reads both superblocks past such faults
(a page named twice is read once, a page that does not decode is skipped,
the log replayed as far as it reads) and says, for each, its generation,
whether an engine would read it, and the volumes it still names. Read-only:
the device is opened `O_RDONLY`. With `--volume <name|id> --out <new file>`
it copies that volume's bytes off from the newest superblock whose tree an
engine reads, else the newest that gives a document (`--superblock A|B` to
choose: the newest is not always the fullest, so compare each one's extent
count), extent by extent from the first of
its legs on the device, unmapped ranges zero; never over a file that is
there, never a volume with parity stripes.

The refusal itself carries its evidence (#809): who names the page (each
internal page that lists it, with its level, or the superblock for the
root), where it is (`byte B of the device (4 KiB block N)`), the region's
bound (its page count and first page), the superblock read (slot and
generation), and the older superblock's verdict (`its tree reads`, or why
not). An engine still opens only the newest: the older tree lacks what was
written since and its pages may have been reused. The install's refusal and
boot-local's say it whole, so `local_disk.reason` in the open
`GET /api/v1/health` shows it with no token. Its shape (the numbers are illustrative, not forge1's):

```
metadata page 4 is named twice or past the region: page 4 at byte 69468160 of the device (4 KiB block 16960) is named by page 1023 (level 2), page 1023 (level 2); superblock B generation 813, root page 1023, the region's pages from byte 69451776 of the device (4 KiB block 16956) (4092 pages); superblock A generation 812 (older): its tree reads
```

```
$ stormblock slab salvage /dev/ublkb65535
/dev/ublkb65535: slab 7d729055-… (data), superblock A generation 812 (the newest): an engine refuses its tree: metadata page 4 is named twice or past the region
  page 4 is named twice: read once
  41 volume(s):
    stormcert-data (64 MiB, 64 extent(s)) 5b0c…
$ stormblock slab salvage /dev/ublkb65535 --volume stormcert-data --out /root/stormcert-data.img
```

`slab holds <local> <image>` asks the release question the same way (#236):
does the local drive already hold every golden (sealed volume, by id) of the
image — a path, a file or an `nvme-tcp://` URI — and has the install
finished, i.e. do its records place no extent on a slab that is not on the
drive (#239), and does every golden read as what was sealed (#384, below)?
Exit 0 held, 1 not held (a golden missing, or one whose copy read as a
digest mismatch or is recorded with another digest than the image's), 2 cannot say, 3
the same release with its flow-over cut short (boot the drive: the engine
finishes the move, #258). `/init` uses it to tell an install from a reboot — on a disk it can boot,
and on one it cannot but which carries this node's data slab. An install
keeps the data half (#311, superseding #261's install = wipe): another release
(1) lays the disk's system half again and adopts its data half, every volume
keeping its id and name unless the release's `/etc/stormblock/data-volumes`
says replace or migrate (the node's then set aside as `<name>@<old>`); the
same release (0, 3) is recovery and keeps the disk; cannot say (2) leaves
every local drive alone. An install that cannot keep everything stops with
the disk untouched (`docs/boot-hooks.md`).

**Rollback copies are kept to one generation (#565).** A volume an install
sets aside (`<name>@<previous>`, `.2`, `.3`… when taken) is a *rollback
copy*: its format-2 header carries a mark after the namespace (`R`: what it
was, from which release, its generation, when), which every older reader
stops before. The volume API says `kind: rollback` and `rollback {of, from,
generation, set_aside_at}`, so the console's Volumes view (`kind=volume`)
no longer lists them. Copies set aside before #565 are recognised by their
name (`<x>@<label>[.N]` beside a live `<x>` in the same namespace, the label
one an install wrote: `previous` or a release number) and marked at start,
as **inferred** (`set_aside_at` 0, `inferred: true` in `GET
/api/v1/rollback`): a name is anyone's to choose, so `data@east` beside
`data` is never a copy (a mark an older start wrote on one is cleared), and
an inferred copy is deleted only when asked (#720). Once a boot pallet is
marked successful (boot-ok: the release that set them aside booted and was
confirmed), the node keeps the newest `[rollback] keep` (default 1: enough to
roll back once) of each name's install-marked copies and deletes the rest;
`[rollback] prune = "off"` leaves it to `POST /api/v1/rollback/prune {keep?,
dry_run?, include_inferred?}` (admin; `include_inferred: true` puts the
copies known by name only in the plan too, else each is in `skipped`). Never pruned: a copy
anything serves, a migration's source, the volumes of a #122 stage
(`release-generations.json`), and nothing at all while a stage waits to be
activated (409). `GET /api/v1/rollback` lists the copies.

**A golden is checked against the digest it was sealed with (#384, #245).**
When a volume is sealed on the node that made it (forge, for a release's
goldens), the engine takes its digest in the background, with no lock held:
the sha256 of its content as 64 KiB chunks — each non-zero chunk inside a
mapped extent, in offset order, as its byte offset and its bytes, after the
prefix `sb-seal-1` — so a 16 TiB blank costs what it holds, and the digest
does not depend on the extent size or on where the extents are. It is kept in
the volume's format-2 header after the tier, which every format-2 reader
skips (no new key kind: an engine rolled back opens the disk as before). A
volume a release laid (origin `release`) is never digested from its own copy:
`compose/slab` gives the image's golden its source's digest and a stage its
release's, both *unchecked*. After a flow-over has passed its validation, or
a stage, and at a start with no flow-over to wait for, the node reads every
golden whose digest is unchecked once in the background, giving way to its
own I/O, and records the verdict: `intact` or `mismatch` (an ERROR naming
it). `slab holds` reads only the verdicts. A seal writes its record immediately;
if any metadata copy fails, the live volume stays write-protected so a copy
that accepted the seal cannot name later writes. An unseal forgets the digest.
`GET /api/v1/volumes/{id}/digest` answers `seal` (`sha256`, `scheme`,
`verdict`, `checked_at`) beside #271's whole-capacity `sha256`, and health
`digests` counts `intact`, `mismatch` (with their ids), `unchecked` and the
seals still waiting, and `reading` says what the check or the digester is
reading (or last read): `what`, `running`, `started_at`, `finished_at`,
`volumes`, `bytes`, `reading_ms`, `yielded_ms`, `mb_per_s`. Volumes sealed
before this, and images from engines before it, have no digest: today's
answer.
Sealed volume sources used by image composition bypass read caches and reject
incomplete device reads, as the digest and content paths do. Pallet composition
uses a recorded plain SHA-256 for a matching golden byte range and verifies
shared physical extent legs without a member-data read; an unrecorded range
is read once. Large fallback reads run as pollable compose jobs (#858).

**Mappings dropped at a restore (#476, #500).** A record that names a slab
not attached loses that extent (it reads as zeros); the restore says so once
a slab, naming the volumes, at WARN. Health `lost_mappings` (`extents`,
`volumes`: id, name, extents) lists the volumes still here that lost one,
and is left out when every volume came back whole. An install adopts the
data half with the old release's volumes it deletes right after (#369):
their records can name an earlier release's appliance slab, never attached
again, and what they drop is theirs: said at INFO ("nothing this node keeps
lost a mapping"), not counted.

**Background reads give way to the API (#475).** The check waits, after it
is asked for, until the node's volume I/O has been still for 10 s (at most
`STORMBLOCK_GOLDEN_CHECK_GRACE_SECS`, 120). Before each read it waits while
an API call that changes something (any method but GET/HEAD) is being
served, and for `STORMBLOCK_BG_CLEAR_MS` after the last one ended (1000 on a
rotating disk, 100 otherwise; never more than 30 s at a time). On a rotating
disk it takes `STORMBLOCK_BG_DUTY_PERCENT` of the disk's time (25). Each run
logs its start, and its end with volumes, MB, seconds and MB/s. A clone and
a delete read the volume's slot-table pages before taking the volume
manager, and the serve reconciler's delete of an ephemeral volume persists
after letting it go, so neither holds the API's other calls behind a slow
disk.

**Old system volumes are disposable; the node's are not (#349, owner).**
Every volume records where it came from: `origin` is `release`, `node` or
`unmarked`, and is shown on every volume.
- `release` is what a release laid. `image build` marks it, and `boot-local`
  marks everything in the release image it claimed, whatever the engine that
  composed it recorded. Staged copies (#122) are `release` too.
- `node` is everything the engine creates, clones, imports or templates.
- `unmarked` is a volume recorded before origins were.

At an install, the system half's volumes the new release does not name
(other than `name@version` generations) are sorted:
- an old release's (`release`) are dropped with the system half;
- the node's and unmarked ones, sealed or not (a registry golden, held
  media, a VM disk made with no `role`) are **carried**. Every extent still
  on the old system slab moves into the data slab before the system half is
  laid again, keeping the volume's id, its sharing and its record, and the
  data half adopts them like any data volume.

The console says `carried into the data half` or `dropped with the system
half` for each, and the install report lists `carried`. A data half without
room, or a carried volume with parity in the system half, stops the install
before anything moves.

**System-half records that do not read are no refusal (#756).** When the data
half's records read and the system half's do not (server7: `metadata page 5
is named twice or past the region`), the install lays the system half again,
as every install does, and says `system half re-laid: records unreadable
(…)`. Nothing is carried or dropped from records that cannot be read; what
the data half's own records name in the system half is still carried. A data
half whose records do not read still stops the install. An install boot whose
drive is refused or failed (`/run/stormblock/local-disk.json`) and has no
flow-over reports `failed` to the appliance at once, with the drive by
serial and the reason; the intent stays `install`. The origin is carried in format v2's volume header,
after the fields older engines read, so they skip it. Format v1 records none.

Every slab this engine formats reserves a region for that record — `slab
format`, `POST /api/v1/slabs` and the pool-growth path alike, sized from the
device. It used to be `data` slabs alone, on the reasoning that outliving
whatever formatted it is the point of that role; `image build` has always
given both roles one, so a disk formatted by hand and a disk the builder laid
down were not the same kind of thing, and the hand-formatted one could only be
read by attaching it. `--metadata-bytes 0` (or `metadata_bytes: 0`) formats a
slab that deliberately keeps no record of itself.

### Staging the next release on a running node (#122)

An update is made from the running system (owner, 2026-10-06), driven by
stormupdate:

1. `POST /api/v1/releases/{v}/stage {source, current?}` reads N+1's published
   image over HTTP `Range` (`drive::httpdev`) and copies it into the node's
   slabs as `<name>@<v>`:
   - goldens go under the release's own ids, sealed only when whole;
   - clones become copy-on-write clones of their staged or shared parent;
   - volumes the node already has by id are shared, not copied;
   - each staged copy keeps the owner N+1's carries, and a kept volume with
     no owner takes N+1's (#670).

   It also copies N+1's boot pallet in below the active one.
2. The release's root volume says what happens to each data volume, in
   `/etc/stormblock/data-volumes` (`keep | replace | migrate <hook>`). An
   unlisted volume is replaced in the system half and kept in the data half.
   stormupdate runs any migration hook.
3. `POST /api/v1/releases/{v}/activate`: N's volumes become `<name>@<N>`, the
   staged ones take the plain names, and N+1's pallet goes on top.
4. stormupdate re-points `boothost/<tag>` to N+1 and reboots. `slab holds`
   finds N+1's goldens by id, so the boot keeps the disk. A rollback
   (`POST /api/v1/releases/rollback`) keeps it the same way, because N's
   goldens are still there.

`DELETE /api/v1/releases/{v}/stage` discards a stage. A running one is
stopped before its next volume or extent (202, the job `cancelled`), what it
laid is deleted, and then `GET {v}/stage` is a 404 (#695).

`GET /api/v1/releases/generations` lists `current`, `staged` and `previous`.
One previous generation is kept. All the verbs but the GETs are destructive.
Details: [docs/staging.md](docs/staging.md).

### An installed disk boots on its own

A flow-over lays more than the two slabs now. It also leaves a boot area at the
front of the drive. Once the goldens have moved, the engine copies the image's
ESP (stormuefi) and its boot pallets into that area, so a cold boot no longer
needs the network. The table and the ESP are written in the drive's own sector
size, which firmware requires. Release N sits at priority 14 with N-1 kept below
it, so an attached image (priority 15) still wins. See
[docs/images.md §2b](docs/images.md); `ci-local-boot-verify.sh` boots the
result under OVMF.

**The flow-over moves volumes that are in use.** The system half goes on
moving after the node is up, while its clones (`cni-bin`, the `-logs`
volumes) are mounted and written — and so, since #285, does the data half:
an install no longer seeds it before exporting the root (166 s of the Dell's
352 s install boot on 11.79). The engine that adopts the boot moves the
appliance's system slabs into the local system slab, then its data slabs into
the local data slab, then lays local boot; `flow_over_remaining` counts both
halves. From the handover on, both halves' sources are quarantined (a write
to an extent still on the appliance lands on the local disk) and each local
slab records every volume with a leg on its sources, so a boot cut short in
either half resumes (#171). `STORMBLOCK_SEED_DATA_SYNC` restores the seed
before export. The initramfs that defers it needs an engine that moves it
(this one or later): an older successor leaves the data half on the
appliance. Each slot is moved under a fence: the move
waits for the I/O on that slot, and an I/O that looked the slot up meanwhile
finds the copy. Each copy is read back before any map names it. The slabs
being emptied take no new allocations (#239; `docs/durability.md` rule 10),
and from the moment a boot knows a flow-over is coming (`boot-local` once the
disk is laid or the move resumed, `adopt-ublk` before it serves) nothing is
written in place on them either: a write to an extent still on the appliance
is a copy-on-write onto the local disk (rule 11).

**It writes the way a slow disk wants** (#401). A window's sources are read
from the appliance in parallel, their copies written to the local disk in
slot order with neighbours merged into one write (up to 32 MiB, 64 on a
rotating disk, `STORMBLOCK_FLOW_RUN_MB`), and published in one sweep of the
maps. A run is at most half the window, so the later sources are read while
the earlier ones are written (#490). The copies are not read back as they are
written: the validation that follows (#412, durability rule 17) checks every
moved extent against the appliance before any source is let go (#490,
decided A; `STORMBLOCK_FLOW_READBACK=1` reads each back again, as a drain or
a rebalance always does). Every 100 moves the flow-over says where the time
went: the copy split into `read` (the appliance), `write` and `read back`. Before, each extent was its own 1 MiB write and read-back,
8 at once in whatever order they finished, and each one swept every map. An
extent that reads as all zeros is not copied at all: it is unmapped from every
map that names it (a golden and its clones), since an unmapped extent reads
as zeros; one with another leg, or in a volume with parity, is copied as any
other. A fresh lay discards the whole drive first, and a re-lay its system
partition, so a drive-managed SMR disk knows its zones are empty. A disk takes
a discard only when the kernel advertises one (`queue/discard_max_bytes`): an
SSD, or an SMR HDD that takes TRIM; a conventional HDD gets none.

**The node stays usable while it moves** (#269). A move holds only its slot's
fence while it copies; the extent map and the registry are taken just to
allocate and to publish, so the API (claims, clones, listings) and other
volumes' I/O are not queued behind the copies. Between moves the flow-over
gives the disk back to foreground I/O: when any volume was read or written
since the last move, it waits as long as that move took (at most 2 s). An
idle node moves at full speed. And it lets the node boot first (#278): the
first move waits until volume I/O has been still for 10 s, or 90 s at most
(`STORMBLOCK_FLOW_BOOT_GRACE_SECS`, 0 = no wait). Before this, a reboot
during the flow-over on an SMR disk took stormpump and the apiserver twice
as long. An install boot waits 20 s at most
(`STORMBLOCK_FLOW_INSTALL_GRACE_SECS`, #448): a booting node is never still
for 10 s, so its flow-over always waited the whole bound, and on pve 90 of
the 127 s from the claim to `laid` were that wait; the flow-over's pacing on
the foreground's measured latency (#410) protects the boot since. `GET /api/v1/health` reports what is left, the wait included
(`flow_over_remaining`, #260).

**A flow-over cut short is finished, not lost.** If the power goes while
goldens are still moving off the appliance, the local records name extents on
the old clone's slab. The next boot's `boot-local` claims a fresh clone of the
same image, which carries the same slabs with the image's bytes, maps the
unmoved extents onto it, and hands the rest of the move to the successor.
Nothing the last boot wrote is on that clone, which is why nothing is written
in place on the appliance during a flow-over. From the moment the flow-over
starts, the local system slab's record names every volume still on the
appliance's slab as well as those already moved (#258), so a disk cut short
at any point names everything the node boots, and the initramfs boots it
rather than finding volumes "missing" and installing over it. It
finishes from the clone the initramfs's probe has just claimed and compared
(`STORMBLOCK_RESUME_SOURCE`), else it claims one from `STORMBLOCK_BOOTHOST` as
this machine: `STORMBLOCK_BOOT_TAG` (exported by `/init`), else the firmware's
`StormBootTag`, else SMBIOS (#259: claiming by the SMBIOS serial the blades
share got another machine's image). When the records still place extents only
on slabs it does not have, from either source or with no source at all, it
**refuses to boot** and names them, rather than dropping the mappings and
bringing up a root of holes (PID 1 SIGSEGV on server3). See `docs/durability.md` for what survives a
power cut and why.

### Booting nodes from a laptop: `stormboot-serve` (#474)

The owner's laptop (macOS, Windows or Linux) can be the forge for an
install, offline. `stormboot-serve` (crate `crates/nvmeof-target`,
`stormblock-nvmeof`) serves one local image file, a golden's raw disk or an
ISO, to named nodes over NVMe/TCP. It also answers the boothost calls
stormbootx and the initramfs's `boot-claim` make: health, intent, claim and
installed. There is no forge, no kernel module, and no administrator rights
beyond opening two ports.

```
stormboot-serve --image release.img --host server8 [--host server7=<mac>] [--any-host]
                [--intent install|local|auto] [--nvme-port 4420] [--http-port 9090]
                [--advertise <address>] [--scratch <dir>] [--block-size 4096|512]
```

- **The image is never written.** Each claim gets its own copy-on-write
  overlay: a scratch file holding only the blocks that node wrote, under an
  opaque name of its own, never the host's (#713). Write
  Zeroes and Deallocate take no room, and a stop removes the overlays. The
  boot path does write to the disk it is handed: stormuefi's boot count, a
  diskless node's data, and an install's discards of what it moved.
- **One subsystem per host,** `<nqn>:host:<name>`. It admits only
  `nqn.2026-09.lo.storm:host-<name>`, the NQN stormbootx and the initramfs
  present. Discovery shows a host only its own subsystem, and a claim's reply
  is the one forge gives (`attach` first, `host_nqns`, `intent`, `volume`).
- **The engine speaks the same wire code.** PDUs, fabric, discovery,
  DH-HMAC-CHAP and the Identify data live in the crate, and
  `src/target/nvmeof` re-exports them. `ci-nvmeof-identify-same.sh` checks
  that every Identify answer the engine gives is the same bytes as before the
  move. The engine's command loop stays its own (ANA, the reactor, storage
  NICs): #488.

Checked by `tests/it/integration_bootserve.rs` (the engine's initiator) and
the `boot-claim` client in `cli::boot_claim_wait_tests`.
`ci-bootserve-verify.sh` uses the Linux kernel's nvme-tcp in QEMU as the
node: it is refused under another host's NQN, reads every byte of the image,
writes, flushes and deallocates, and the file stays unchanged.
`ci-bootserve-cross.sh` builds for x86_64 and aarch64 macOS (cargo
zigbuild) and x86_64 Windows (windows-gnu). The crate's own README has the
rest.

### Booting: who decides where

The initramfs decides where a node boots from, and `docs/boot-hooks.md`
describes how to take that decision over: any executable in
`/etc/stormblock/boot.d` is asked first, and `/init` honours `boot-local` or
`ask-appliance`. With no hook installed the built-in probe decides exactly as
before — and that probe now uses `slab volumes`, so it works on the partition
a loader entry names rather than only on a whole disk with a GPT.

### The initramfs command line

What `/init` (`scripts/build-stormblock-initramfs.sh`) reads from the kernel
command line. A netbooted stormcos node needs none of it: the appliance comes
from DHCP and the name from the firmware.

| parameter | default | |
|---|---|---|
| `rd.stormblock.boothost=<url>` | DHCP option 17, then `http://boothost.<domain>:<port>`, `http://boothost:<port>` | the appliance to claim from |
| `rd.stormblock.discover=on` | off | also ask the network for an appliance (#104): a query on 239.255.42.99:7448 that every engine serving boot claims (forge mode) answers with its API's URL; what answers is tried **last**, after every configured source, and asked `/api/v1/health` like the rest. Off by default: an answer is unauthenticated, and anyone on the segment can give one (the master's decision B) |
| `rd.stormblock.bootport=<port>` | `9090` | port for the derived appliance addresses |
| `rd.stormblock.tag=<name>` | the firmware's `StormBootTag`, else this, else SMBIOS serial/UUID | the name claimed as (`boothost/<name>`); a firmware name that differs wins, with a warning (#249) |
| `rd.stormblock.hostnqn=<nqn>` | the firmware's `StormBootHostNqn` | the NQN presented on every NVMe/TCP connect |
| `rd.stormblock.trust-smbios=1` | off | let a name guessed from SMBIOS install over a disk (#249) |
| `rd.stormblock.assimilate=` | `any` | which local drive the flow-over takes: `any` (a blank drive, or this node's own layout), `blank`, `off`, `force`; which drive an install takes (#478, the owner's rules, replacing #351's stop): `system_drive:` in the install-config (serial, wwn, model, shelf + bay; exactly one match, else a STOP naming every drive), else the one `rd.stormblock.slab=` names, else the drive holding this node, else **the machine's first drive** by controller and port order (own shelves first, a rotating drive before a solid-state one, #672, never USB or removable). Old installs, slabs and partitions on it are taken over, its data half kept; a RAID member is left. The choice is recorded as stormdrive's designation; the drive chosen is proved by WWN/serial/size before it is written (`docs/boot-hooks.md`). **A boot from the appliance that takes no local drive stops** (#427, the flow-over is mandatory): a FATAL naming every drive left and why. `off` runs it diskless, said |
| `rd.stormblock.diskless=1` | unset | run from the appliance on purpose: a boot that takes no local drive goes on, said, where it would stop (#427) |
| `rd.stormblock.allow-external=1` | off | count a drive on an external shelf as the machine's own (#273, #347, #351) |
| `rd.stormblock.wipe=<dev>` | — | clear that disk's partition table and slab headers once, before the survey |
| `rd.stormblock.slab=<dev\|file\|nvme-tcp://…>` | — | boot from a local (or named) slab instead of claiming |
| `rd.stormblock.system=<drive>` | stormdrive's designation, else the drive holding the system half | at an install, the drive for the system half when it is not the data drive (#402): laid as a boot area and one system slab sized to it; the data half stays on (or is laid on) the drive the survey takes. For a fresh pair nothing has designated yet |
| `rd.stormblock.meta=<dir>` | — | where the volume records are, for a slab that keeps none |
| `stormblock.volume=<uuid\|name>` | `boot.toml`, else the slab's boot volume | the root volume |
| `rd.stormblock.overlay=tmpfs[:SIZE]\|<blockdev>` | `tmpfs`, 512m | writable overlay over a read-only (erofs) root |
| `ro` / `rw` | read-write | the root mounted read-only (ext4 `-o ro`) or read-write; the last one given wins, as the kernel reads them (#380, stormcos#470: a stormcos root stays equal to its golden) |
| `rd.stormblock.image-store=<vol>` | — | export a second volume (`/dev/ublkb1`) as the image store |
| `rd.stormblock.writable=<vol>:<path>,…` | — | writable volumes, written to fstab |
| `rd.stormblock.mount=<vol>:<path>,…` | the root volume's `/etc/stormblock/mounts` | volumes `/init` exports and mounts itself, for a PID 1 that is not systemd. **Without it on the line, `/init` reads the list from the root volume** of the slab it boots: `/etc/stormblock/mounts`, one `<vol>:<path>` per line, `#` comments, read with `slab cat` before anything is exported (#262). A list on the line does not fit: x86 caps the line at 2048 bytes and the EFI stub truncates it and boots anyway (11.68 mounted nothing). The line still works, and wins, for older images. **An entry starting with `?`** (`?cilium:/p/cilium`) is optional (#288): mounted when the slab has the volume, left out when it does not (the console says `optional, not in this release`), never counted missing by the local-disk probe, so one list serves every flavor of a release. Whether the slab has it is read with `slab volumes`; a slab that cannot list its volumes leaves its optional entries out and says so. Plain entries stay required. A disk whose flow-over was cut short is read together with the clone the boot resumes from (#427). A list that cannot be read is said with why, never as "none"; and a root that names volumes in `/etc/stormblock/mounts` while the boot mounted none stops with a FATAL instead of switching root into a PID 1 with nothing to run (#427, 12.21 on the Dell) |
| `rd.stormblock.bond=` | `off` | `active-backup` or `802.3ad` to bond the fastest uplinks |
| `rd.stormblock.port-mtu=<N>\|off` | `9000` | the MTU a physical port is raised to while it is still down, before it goes up (#545); `off` leaves ports at their own. Not with a bond |
| `rd.stormblock.ntp=off` | on | skip the NTP step (the build-date floor still applies, #251) |
| `rd.stormblock.ntp=always` | — | step from NTP even when stormbootx says it synced the clock (#253) |
| `rd.stormblock.portal=`, `iqn=`, `port=`, `layout=` | port `3260` | the old iSCSI boot (`boot-iscsi`: formats a blank target, reopens its own slab, #162) |
| `ip=<addr>::<gw>:<mask>::<device>:none` | DHCP | a static address, on `<device>` when it is given and present (else the selected uplink); the mask a prefix or dotted. Wins over the node's declaration. `ip=dhcp` or none means DHCP unless the node declares a static boot-NIC address (#229, below) |
| `rd.stormblock.declared-net=off` | on | ignore the node's declared `[network]` for the boot NIC (#229) |
| `rd.stormblock.path-nics=off` | on | no address on the other cabled ports for the flow-over's NVMe/TCP paths (#450) |
| `rd.stormblock.path-skip=<port>[,…]` | none | ports that get no path address, and that no NVMe/TCP connection leaves by (#450) |
| `console=` | — | every one that exists gets the boot messages (#237) |

Bounded waits, overridable in the environment (for tests): `STORM_NETDEV_WAIT`
(15 s, late netdevs, #250), `STORM_LINK_WAIT` (10 s, carrier on the uplinks),
`STORM_NTP_WAIT` (3 s per NTP attempt, #251), and `STORM_BOOTHOST_WAIT`. That
last one is 90 s: how long a boothost the network names is asked again before
the boot goes on without an appliance (#294). `STORM_MOUNT_WAIT` (15 s) is
how long the mount list's devices are waited for, once for the whole list.
The list is mounted in parallel (#302), at most `STORM_MOUNT_PARALLEL` (16) at
a time, in waves by mount-point depth so a nested mount point never comes
before its parent. Each volume is tried as ext4 first, then with a probing
mount. The kernel passes an unknown `KEY=value` on its command line to
`/init` as an environment variable.

What the node needs to reach Ready is then read into the page cache, by one
reader, before any unit starts (#484): `/p/stormblock`, `/p/rustkube-node`,
`/p/fastetcd`, the three control-plane volumes and the root's `/sbin`, or the
paths in the root's `/etc/stormblock/boot-readahead`. It stops at
`STORM_READAHEAD_SECS` (5), `STORM_READAHEAD_MIB` (512) or a quarter of the
memory available; `rd.stormblock.readahead=off` turns it off. A ublk device this
engine creates has 1 MiB of read-ahead (`STORMBLOCK_UBLK_READ_AHEAD_KB`, 0 leaves
the kernel's 128).

**The engine's read cache** (#673) keeps what is read of a sealed volume, or
of an extent a clone shares with another volume, by where it is on the slab (a
slot's 64 KiB chunk), so every clone of a golden reads one RAM copy, whether
through ublk, NVMe/TCP or the boot's read-ahead. A volume's own unshared
extents are not kept. A slot's chunks are forgotten when the slab gives it out
again and around its volume's in-place write; a read in flight across either
keeps nothing. `[read_cache] percent` (default 25 % of the node's memory, none
under 8 GiB) or `max_bytes` sizes it. While less than 10 % of the node's
memory is available, its budget is halved every 5 s, and it grows back once
over 25 % is. Health's `read_cache` (budget, bytes, slots, hits, misses,
`hit_ratio`, `bytes_served`, `evicted_bytes`, `shrunk_for_memory`) and
`/metrics` (`stormblock_read_cache_bytes`, `_budget_bytes`, `_hit_ratio`,
`_hits_total`, `_misses_total`, `_served_bytes_total`) say how it does.
stormraid's members are another process and not served by it.

**A volume the kernel refuses** (#532) is repaired and mounted again:
`stormblock ext4-repair <device>`, as `e2fsck -fy` (the journal, the passes, and
the orphan file blocks a mount reads, which mkfs-ext4's own check does not:
mkfs.ext4.rs#32); `rd.stormblock.mount-repair=off` leaves it refused. Only a
refused mount is repaired: a volume that mounts is never written to here. What
it did is a `FINDING` on the console. A volume still not mounted, or a device
that never appeared, is a `FATAL` naming each after the mount wave; the boot
goes on, so the node can still be reached and asked, and open health says
`status: failed` with `boot_mounts` (`failed` and `repaired`: `device`, `mount`,
`why`), from `/run/stormblock/boot-mounts`. An install does not check the
volumes it keeps beforehand: a full check of every kept volume on every install
would cost more than the mount that finds the same thing.

**With no appliance** (#294) the boot says so and why. A local disk missing
a volume the release mounts stops the boot with a FATAL naming the volume and
the release on the disk (its root volume's os-release). A disk that can boot
does, with `RELEASE CHECK SKIPPED` on the console. The engine's output is
kept in `/run/stormblock/engine.log`, and its last 25 lines follow a
`FATAL: root device … not found`. On the console, a run of
same-shaped lines is shown three times and then counted (#476: 4822
per-extent warnings on a three-lines-a-second SOL held /init for half an
hour); the restore itself says a slab that is not attached once, with its
extents and volumes, not once an extent. `tests/initramfs-no-appliance.sh` pins the
blocks; `ci-no-appliance-verify.sh` boots the shipped initramfs in QEMU with
no network.

### The initramfs console: every `console=`

The kernel prints to every `console=` on its command line; `/dev/console`,
which `/init` and the engine write to, is only the last. So when two or more
consoles are there (`console=tty0 console=ttyS0,115200n8`), `/init` sends its
output and the engine's through a fifo to a `tee` onto each of them: the screen
sees the install, the flow-over and a FATAL as well as serial (#237). A console
that is not there or will not open is skipped. Serial is untouched either
way. With one console (or none named: the kernel's `/dev/console`) the tee
still runs, because `/init`'s lines are also kept in `/run/stormblock/init.log`
for the network (#477); `STORM_INIT_LOG=` (empty) keeps no file and leaves one
console as it was. A serial port with no UART
behind it (sysfs `type` 0: it opens, and every write is EIO) is skipped. The
emergency shell runs on `/dev/console` as before and on each other console
too; which console `/dev/console` is comes from
`/sys/class/tty/console/active`, not from the order of `console=` (two serial
ports share the 8250 driver's one console, and the first wins).
`tests/initramfs-console.sh` pins the block; `ci-console-verify.sh` boots
dev's kernel in QEMU with it as PID 1 and two serial ports as the consoles.

### The initramfs's log over the network (#477)

A BMC's serial-over-LAN that dies mid-install (server8, #476) used to take the
installer's output with it: stormpump and stormd put their lines on the
stormcast group, but nothing in the initramfs did. Now `/init` starts
`stormblock logcast` right after the console fan-out. It follows
`/run/stormblock/init.log` (APP-NAME `stormblock-init`) and every line of the
engine's `/run/stormblock/engine.log` (APP-NAME `stormblock`). That is the
whole log, not the console's collapsed view. The engine follower writes
through `/init`'s one fan-out, so the two never split each other's lines on a
console, and its copy lands in `init.log` too. logcast drops those copies
(`--console-copy stormblock`) and the follower's `... and N more` notes, so
no engine line is sent twice. Each line is sent as a
stormcast frame (RFC 5424, `local0`, severity read from the line):
- **to the group** `239.255.42.1:5514` always (TTL 4), and **to a collector**
  when one is named, because multicast does not leave the subnet (the X9
  blades are on g16, stormcentral on g8). The collector is
  `stormpump.syslog=<host[:port]>` on the kernel command line (the key
  stormpump reads), else a top-level `syslog:` in the install-config the boot
  media or forge handed down (as stormbootx reads it), else the collector
  **kept from the install** (#804), else stormbootx's own (`StormBootSyslog`,
  `/run/stormblock/logcast.firmware`). The port is 514 when bare. `off` sends
  nothing at all. A collector given by name is looked up once the network
  has a DNS server.
- **kept for local boots** (#804): a local boot claims nothing and has no
  install-config, so before #804 nothing it said left the subnet after the
  install (C2NR0Q2). The collector an install-config names (the address
  alone, or `off`, never the install-config) is written to system-data,
  `config/logcast.target`, once /init has mounted it, and replaced by the
  next install-config that names one. A boot whose command line and
  install-configs name none takes it once system-data is mounted, sends the
  boot to it from its first line, and says `the boot's log to <addr> (the
  collector kept from the install, <path>)`; the console says `system-data:
  the syslog collector kept from an install: <addr>`. A kept or stormbootx
  collector gives way to an install-config read later (forge's comes with
  the claim). Whatever is settled from these is left in
  `/run/stormblock/logcast.target`, where stormpump and the node engine read
  it.
- **from the kernel's source address**: the socket is bound to `0.0.0.0:0`
  and sends unconnected, so each datagram leaves from the address the route
  to the collector uses (C2NR0Q2 has two in one subnet).
- **from the first line**: lines wait in memory (at most 100,000 lines,
  16 MiB, the oldest dropped with a count) until a destination has a route
  and the node has its name, or for 15 s after a route with no name. Then the
  backlog goes first, in order, each line with the time it was read (`-`
  while the clock reads before 2020). Each destination keeps its own place,
  so a collector named late (forge's install-config comes with the claim)
  still gets the boot from its first line.
- **HOSTNAME** is the kernel's hostname when the line is sent (DHCP's,
  DNS's or `storm-<mac>`, #238).
- **It stops before `switch_root`** (`logcast_stop`, at most
  `STORM_LOGCAST_STOP`, 5 s): it reads to the end, sends what is left
  (waiting up to 3 s for a route) and exits. From there stormpump carries the
  node's log. It never writes to a console; what it did is in
  `/run/stormblock/logcast.status`, and sent too (APP-NAME
  `stormblock-logcast`).
- **The node engine's record goes on after it** (#685). `adopt-ublk`
  follows its own record (`/run/stormblock/stormblock.log`) from its end
  at start, so the initramfs's lines are not sent twice, and sends every
  line to the same destinations as /init's logcast, within 250 ms of its
  being written. /init deletes the install-configs before `switch_root`
  (their secrets), so /init's logcast keeps the collector it settled from
  one, the address alone (or `off`), in `/run/stormblock/logcast.target`,
  and the engine's follower reads it there (12.97 sent nothing after
  `switch_root` without it). stormpump's own lines go to the group only
  (stormpump#227). Its status is `/run/stormblock/logcast-engine.status`.
  A panic's FATAL line also goes to `/dev/kmsg` (dmesg and the consoles),
  and the abort waits 600 ms so the follower can send it.

`tests/initramfs-logcast.sh` pins the blocks with a stand-in logcast. The
unit tests `logcast::tests` cover the follower on loopback. `ci-logcast-verify.sh`
boots the build VM's kernel in QEMU with the shipped blocks and this commit's
`stormblock` as PID 1: a collector on the host receives every line from
before the network and after it, in order and once each, the guest's pcap
holds the same lines sent to the group, and `stormpump.syslog=off` sends
nothing. Then, over a file-backed system-data disk (#804), an install boot
whose collector is only in forge's install-config keeps it, and the next
boot, local, with no install-config and no command line, sends the whole
boot to it and leaves `/run/stormblock/logcast.target` naming it.

### A system pair, and moving the system (#350)

Two drives, each a whole node disk (boot area, system slab, data slab), so
either boots the node alone, with or without the other (BIOS boot order
lists both). Asked for in the install-config (`system_drive:` as a list of
two mappings), or found as the two drives already holding this node's pair:
their data slabs name each other in their headers (`partner`, #402's field).
`boot-local --pair-disk <drive>` (`--pair-disk-id`) takes the second drive.
After the flow-over every volume is `mirror:2` spread at `drive`: the goldens
laid on both and compared byte for byte, the data mirrored (#146's per-volume
mirror, never a drive-level RAID). A volume made on a pair is `mirror:2`
from its first write; a restore reads a mirror from whichever drive is here;
health `slabs.pair` is `paired` or `degraded` (one drive missing, said on
the console too), and the next start with both drives mirrors again.

`POST /api/v1/system/move {to, from?, force?}` (admin; `GET` for its state)
moves the system off a drive onto another, live: `to` laid, both halves moved
onto it as a flow-over moves them, the boot area copied, the old drive let
go with a pointer in its slab headers (`moved_to`, bytes 168..184 of the v2
header, under its checksum). `stormblock slab moved <drive>` follows it; a
boot from the old drive boots the moved system and says `SET THE BIOS BOOT
ORDER TO <drive>`, carried in health's `slabs.boot_order`. One drive of a
pair moves the same way (`from` names it), its partner kept and re-paired.

### The system half on a drive of its own (#402)

A node may keep its data on one drive and its system half on another: the X9
blades' 2 TB SMR HDD keeps the data, a SATA SSD (server8's is 512 GB) takes the
goldens the node runs from. Owner's decision (A): **a drive stormdrive
designates `system` outranks the drive the system half is on now.**

**Which drive.** At an install `/init` picks the system drive, in order:
`rd.stormblock.system=<drive>` (a fresh pair nothing has designated yet), else
the drive stormdrive designates (`stormblock slab designated --slab <data
drive>`: `<system-data>/stormdrive/system-drives.json` in the node's
`system-data` volume, matched by WWN, else model and serial, never by path),
else the drive already holding this node's system half alone. None of them:
one drive takes both halves, as before. It hands the engine `boot-local
--local-disk <data drive> --system-disk <system drive>`.

**What the install does** (`take_split`, everything that can refuse first):
- **the move** (the HDD holds both halves): the data half stays exactly where
  it is, same partition, same slab, every volume adopted under its id; the
  node's own volumes in the old system half are carried into the data half
  (#349); then the HDD's system slab, ESP and boot pallets are taken out of
  its table (stormuefi scans every drive and would otherwise still boot the old
  release from it), and the SSD is laid: a boot area and one system slab, the
  whole drive less the GPT and 1 % (at least 64 MiB);
- **an update of a split node**: the SSD's system slab is formatted again, its
  boot area kept; the HDD's data half kept;
- **a fresh pair**: both laid.

**Room for an update.** A stage (#122) copies N+1's goldens beside N under
their own ids, and a new build makes new ids, so an update needs a **full
second system half**, not just the changed extents: only what N and N+1 share
by id is stored once. An install refuses a system slab smaller than twice the
release's system half (its distinct mapped slots) plus 5 %, and says how much
it needs, before either drive is touched. A release of ~11 GB fits a 256 GB
SSD many times over.

**Booting from two drives.** The system slab records its data slab's id in its
header (`partner`, format 2, bytes 152..168, under the v2 checksum; an older
engine ignores it). `stormblock slab partner <drive>` finds the other drive
among the machine's disks by that id, from either side. `/init`'s probe pairs
the drive `rd.stormblock.slab=` names with its partner, boots through the one
holding the system half (either may enumerate as sda), asks `slab volumes`
and `slab holds … --with <partner>` of both, and hands both to `boot-local`.
An install of such a node is over the data drive; the survey's scan never lays
over one half of a pair. Half a node (the other drive gone) does not boot from
its disk: with an appliance it asks it, without one it stops and says why.

**Booting from a `storage:` layout (#573).** A node laid by the
install-config's `storage:` keeps its data half on a stormraid set over every
drive's `stormblock-raid` partition. On every boot `/init` serves that set at
`/dev/ublkb65535` (`stormraid serve --id 65535` over the partitions that carry a
stormraid superblock) before the probe runs, and `slab partner … --also
/dev/ublkb65535` finds the data half on it from the system half on a leg. A
member missing opens the set degraded and the console says
`NODE-DATA SET DEGRADED`; a set that does not open is said, and the boot goes
on as if there were none. A layout with no set (one drive, or `data_raid:
none`) keeps the data slab on the plain region, which is named to `slab
partner` the same way (#598). `storage:` itself is applied on an install
only: a reboot boots what was laid (#598). On an install it formats a drive
that holds something only with the wipe word: `storage.wipe: all` in that
install's install-config (#614, written by stormcentral's `testhost install
--force`) or `rd.stormblock.assimilate=force`; the install ticket is not it
(#609). A drive that cannot be laid is explained on the console (its sense,
PI, a write at LBA 0 without PI, the kernel's lines) and stops the install,
or with `storage.on_drive_failure: continue` is left out while the plan still
holds (#625, `docs/storage-layout.md`). With `storage.runtime: true`, a fresh
install over blank drives from an appliance's or the media's image is done by
the running node (#623): `/init` boots the image with every drive left alone,
and the engine formats, lays, makes the set and flows over, each step in the
install record (`docs/storage-layout.md`).
Every system leg (the first `system_mirror` drives) carries a full copy of
the system volumes: `/init` names the other legs to `boot-local` as
`--system-leg DEV`, the handover record keeps them, and after the flow-over
and at each start every system volume is mirrored `mirror:N` across them; a
leg missing says `WARNING: SYSTEM LEGS DEGRADED` (`docs/storage-layout.md`).
Once the legs are counted, a System volume made or cloned is `mirror:N` from
its first write, and the mend runs again every `STORMBLOCK_LEGS_MEND_SECS`
(1800) while the engine runs, publishing shared legs 256 at a time with the
extent map let go between (#866: forge1 found 12,930 one-leg extents after 29 h
and held its map 342 s publishing them at a hand-over).
On an install (boot-local booting the claimed image, with a drive to lay), the
legs' records are the old system half's and are **not read** (#700). Once the
system half is laid, each leg's system slab is laid again, its table and boot
area kept, and mirrored from the new release (`System leg …: laid again with
the system half`). With no system half laid, the legs are left as they are.
The install's plan does read them, apart from the claim (#880): a slab
records only the volumes with an extent on it, so what the node made on one
leg alone is in that leg's records and no others. Such a volume, and one with
only some of its extents there, is carried into the data half with the rest
(#349) before anything is laid again. One with extents on no drive the install
can read stops it, nothing written. A volume of the node's that is not carried
(the release brings its own of that name, or it is a copy set aside) is named,
and the console says how many. A leg whose records do not read is a `FINDING`.
Before #880 the leg was laid again unread and nothing was said.
Before #700 the old records came back beside the claim. They put the old
release's volumes back live with legs on the system slab the install had just
laid again (forge1 12.97: 16 volumes, EBADMSG logs, rustkube-node ENOEXEC).
When the records name a slab that is nowhere, the warning names each volume
with extents there, with counts.
On every other boot a leg is taken only if it is linked to the drives the boot
runs from (#768): one of its slabs is named by their records, or its records
name one of their slabs. A leg this node mirrors onto is linked both ways.
A leg that an install replacing the layout did not take (the drive "not
taken") names only the old layout's slabs. It is said
(`WARNING: system leg …: another layout's, not this node's`) and left alone,
and the system half runs without it. Before #768, pvetest3's next boot read
three such legs beside sda's records: 28815 extents of 543 volumes got an
old copy back, and ext4 found checksums invalid on pod-logs and others.

`ci-split-verify.sh` boots the shipped initramfs in QEMU from the two drives
the split install test leaves: either drive named, and the data drive alone.

### The initramfs network: every port a driver took

`/init` loads drivers by walking every device's modalias until a pass loads
nothing new. Some NICs come in two modules and the walk finds only the first.
The ConnectX-3 (15b3:1003) matches `mlx4_core`, and its Ethernet ports are
`mlx4_en`, matched only by the auxiliary device `auxiliary:mlx4_core.eth`.
`mlx4_core` creates that device at the end of a probe that takes seconds,
after the walk has stopped (#250). So, after discovery:

- **The network half is loaded by name.** A table of core → half
  (`mlx4_core:mlx4_en`) is checked against `/sys/module`. On the 6.17 modules,
  mlx5_core, qede, bnxt_en, ice and i40e each carry their own netdev or match
  a PCI ID, so mlx4 is the only pair today.
- **Late ports are waited for.** Before the uplink is chosen, `/init` waits up
  to 15 s for every network-class PCI function with a driver bound to have a
  netdev, walking the auxiliary bus's modaliases each second. It names any
  function that never gets one (a ConnectX-3 port set to InfiniBand is one).
  The netdev is looked for under the function (`net/eth0`) and one level down
  (`virtio0/net/eth0`, virtio-pci's), so a pve VM's virtio NIC is found at
  once (#414: every pve boot waited the full 15 s and warned).

- **A controller with no driver is given a second chance, then named**
  (#89). On every boot, whether or not the network is configured, each PCI
  storage (01xx) or network (02xx) function with no driver bound has the
  module its modalias names loaded and is re-probed (`drivers_probe`). One
  that binds is said to have. One that does not is a WARNING with the
  reason: no module in the image matches, a module matches and did not load,
  or a loaded module did not take it (a failed probe, followed by the
  kernel's last lines about the device). A `udevadm settle` that ends on its
  30 s timeout is a WARNING too.

Then the uplink selection sees every port, picks carrier first and fastest
next, and prints them all. Ports at equal speed always order the same way:
the later name first.

`tests/initramfs-netdev.sh` and `tests/initramfs-nic-selection.sh` pin both.
The running system loading `mlx4_en` itself is stormcos#211.

### The boot NIC's address: what the node declares (#229)

Every release's command line says `ip=dhcp`, because one line boots every
node (stormcos#182). stormpump never addresses a bridge port after
switch_root (stormpump#33), and the boot NIC is one. So the initramfs is
where a node's declared static address has to win.

**Where it reads the declaration.** Before the network, `/init` looks for
the local `stormcos-state` volume:
- on the drive `rd.stormblock.slab=` names, when it names one (and only that
  drive, #273);
- otherwise on the first internal, non-removable `sd`/`nvme`/`vd` disk that
  holds it. A drive in a shelf is never read (`rd.stormblock.allow-external=1`
  overrides), and nothing is read when the named slab is a fabric URI.

It copies `/config/stormcos.toml` and `/config/install-node.toml` (#78) with
`slab cat`, read-only, and removes the copies once the network is up. The
DHCP name hint above reads the same copies, so a netbooting node is now read
too.

**Which declaration.** The file is chosen the way stormpump's `plan_for`
chooses it: `stormcos.toml` when it declares any interface, else
`install-node.toml`, whole and never merged. Its `[network]` single form
(`interface`/`name`, `mode`, `address`/`addresses`, `gateway`, `dns`,
`domain`, `mtu`) describes the port the node boots on. Each value must be on
one line, which is how stormpump writes `install-node.toml`.
- **`static` on an exact name that is present and has carrier:** that port
  goes on `stormbr0`, with the addresses (each needs a prefix), the gateway as
  the default route, the MTU, and the DNS and domain in `/etc/resolv.conf`.
  No DHCP is sent. The console says `static: <addr> on <port>, …, from
  [network] in <file>`.
- **`dhcp` on an exact name with carrier:** that port is tried first.
- **Not applied, with a line saying why, and the boot carries on with DHCP as
  before:** a port this machine does not have, one with no carrier, a pattern
  (`eth*`), an address with no prefix, or `mode = "up"`. A node that cannot
  reach its appliance cannot boot, so DHCP stays the fallback.

A static `ip=` on the command line wins over the declaration, and its
`<device>` field names the port. `rd.stormblock.declared-net=off` ignores the
declaration altogether.

`tests/initramfs-boot-nic.sh` pins both blocks. `ci-boot-nic-verify.sh` boots
them in QEMU. With `ip=dhcp` on the line and a static `[network]`:
- the address, MTU and default route are on `stormbr0`;
- the guest reaches the host through the declared gateway;
- the guest sends no DHCP packet.

### The initramfs node name: the network's, and why when it is not (#238)

The node takes its name in this order:

1. **From the lease:** DHCP option 12, the reservation's hostname. An FQDN
   there gives the domain too.
2. **From DNS:** the PTR of the address it was leased, but only if that name
   resolves back to the address (forward-confirmed). The answer is read as
   busybox's `nslookup` prints it (no trailing dot) or as bind's does (with
   one); before #559 only bind's form was read, so no node was named here.
3. **Made up:** `storm-<last 6 hex of the uplink MAC>`.

Each step that gives no name says why on the console:

- `the lease names no host (no option 12)`;
- `no DNS server in the lease: cannot ask DNS what <ip> is called`;
- `DNS has no name for <ip> (no PTR record from <dns>)`;
- `DNS calls <ip> '<name>', which resolves to '…' - ignoring`.

The short name is the kernel hostname, and `/run/hostname`, which the root
reads through its `/etc/hostname` link; the resolver goes to
`/run/resolv.conf` the same way. Both are written to `/run` directly, never
through the root; a read-write root whose `/etc` files are not links (an
older golden) gets them there too (#380). The
lease's domain (option 15, else the first of 119, else the name's own) becomes
the kernel's `domainname`, and the console prints the FQDN.

**The link MTU** (#425). `udhcpc` asks for DHCP option 26 (`-O mtu`), and
the DHCP script sets it on the bond's slaves, the bridge's ports and
`stormbr0`, in that order (a bridge takes no MTU above its ports'), before
anything connects over it: the NVMe/TCP root's path MTU is decided there. A
declared `[network] mtu` in the node's state wins over the lease's; a value
outside 576–65535 is ignored and said. The console says `mtu 9000 on stormbr0
(from DHCP)`, and `/run/stormblock-mtu` holds it.

**Ports up early, jumbo while down** (#545). Every physical port is brought up
at `Configuring network...`, before the node state read and the storage
inventory, so the switch's wait after a link comes up (≈3.5 s on the X9s)
runs beside them instead of inside DHCP. A port still down is first raised to
`rd.stormblock.port-mtu` (9000): a down port takes an MTU without a reset,
while an up mlx4 port resets its link for one, and a 9000 lease applied after
DHCP did that on server8, right before its DNS name lookup (three answers
lost, the node named `storm-<mac>`). The port's own MTU is kept in
`/run/stormblock-port-mtu/<port>`; `stormbr0` is pinned to it until a lease or
`[network] mtu` gives one, so nothing larger leaves before then. The DHCP
script never lowers a port or bond slave for a lease's MTU (a port above its
bridge sends nothing larger than the bridge does; a declared `[network] mtu`
is set on the port as it is); an address put on
the port itself (no bridge, or a path NIC whose lease names no MTU) puts the
port's own MTU back. The console says `ports up: …` and `mtu 9000 on … while
down`. A DNS server that answers none of the three name lookups is said as
`DNS did not answer for <ip>`, apart from `no PTR record`.

**What the node asks DHCP under.** The node asks for its lease as a name, with
`udhcpc -x hostname:<name>`, so the server's lease table says who holds each
lease. The name comes from what the machine already knows before the lease:

- its declared `[node] hostname` in `/config/stormcos.toml`, else in
  `install-node.toml`, on the local disk's `stormcos-state` volume (found
  before the network as described under the boot NIC, #229);
- otherwise the name its firmware booted as (`StormBootTag`, #249).

An SMBIOS guess or a `mac-` placeholder is never sent.

`tests/initramfs-node-name.sh` pins both blocks. `ci-node-name-verify.sh` boots
them in QEMU and finds option 12 in the DHCP request the guest sends.

### The initramfs clock: stepped once, before anything checks a certificate

The X9 blades have no RTC battery, so after a power cut the kernel starts in
2000 (#251, stormcos#213). After the network and before the engine starts,
`/init` steps the clock once:

- `busybox ntpd -n -q` under `timeout` (3 s, `STORM_NTP_WAIT`), first to the
  lease's option-42 servers (`/run/ntp-servers`), then to fixed addresses
  (`162.159.200.1`, `216.239.35.0`). Addresses only, so no DNS lookup can
  stall it; at worst two waits on a network with no time server.
- On a step: `hwclock -w -u`, and `clock stepped by +N s from <server>` on the
  console.
- Without one (no answer, no network, link-local only, or
  `rd.stormblock.ntp=off`): a clock earlier than the image's build date
  (`/etc/stormblock/build-date`, from `SOURCE_DATE_EPOCH` or the build's
  clock) is set to it, with a loud warning. The RTC is not written with that
  guess. The boot never waits for the time.
- stormbootx (v0.12.0+) says in the volatile EFI variable `StormBootClock`
  whether it set the RTC from NTP (#253): `synced:<server>` is logged as
  `clock: firmware synced from <server>` and the NTP step is skipped (saving
  up to `STORM_NTP_WAIT` s per try), unless the clock still reads before the
  build date or `rd.stormblock.ntp=always`; `unsynced` is logged as
  `clock: firmware did not sync` and the step runs as before; absent (not
  booted by stormbootx) changes nothing. How the clock was set is kept in
  `/run/stormblock/clock`: `firmware <server>`, `ntp <server>`,
  `build-date` or `unset`.

The node's `timesync` (stormcos) keeps the clock after this.
`tests/initramfs-clock.sh` pins the block against stubs.
`ci-clock-verify.sh` runs it as PID 1 in QEMU with the guest RTC at 2000:
real ntpd steps it, and the RTC reads the new time afterwards. With nothing
reachable it is floored at the build date within 6 s.

### Stopping a node

Every step of shutdown is bounded, and that is a correctness property rather
than politeness. The engine flushes volume metadata (10 s, then it carries on —
each slab keeps its own copy of the record, which is what adoption reads) and
stops its ublk devices (10 s), the two together rather than in series.

The ublk half is the one that bites. An export's queue threads sit in
`io_uring_enter` waiting for the kernel; a process that exits without STOP_DEV
and DEL_DEV leaves them there, and **a thread stuck in the kernel cannot be
reaped** — systemd then finds a process it cannot kill and every subsequent
restart ends in `failed` mode. So a unit's `TimeoutStopSec` must stay above the
engine's own budget (~13 s), or SIGKILL lands in the middle of a teardown and
makes exactly that. Both units in `systemd/` have 30 (#187), and a test reads
every unit there and fails one at or below the budget.

## Not built, or not wired

What earlier docs described and the code does not do, each with its issue:

- **NVMe/TCP proof and TLS required of every host by default** (#822): built,
  enforced for each host that has a key, and off as a node's rule until every
  caller uses its keys. Under `crypto_profile` `fips` (#873) there is no
  NVMe/TCP at all.
- **The engine as one machine's service** (StormCOS Lite): a restart of it
  takes its ublk devices with it (#878). Container images and roots are not the
  engine's: sbregistry makes them goldens, and a runtime clones and attaches
  them (#891).
- **BIG TCP's numbers** (#808): the PDUs go out in one piece each, but no throughput or CPU-per-GB run on the 25G blades exists yet. It waits for the NICs' gso/gro max (network-operator#61).
- **The ISO install's firmware boot** (#442): `stormdist://` and
  `rd.stormblock.iso` read the ISO from a file, a CD or a USB stick, and the
  release ISO carries each flavour's disk (stormcentral#1556). A machine
  booting the release ISO from its firmware waits on stormcentral#1476. The
  eject after the flow-over is not built: the ISO is left attached. The restore and upgrade from an ISO on
  a running engine are built (`/api/v1/stormdist`). A restored golden is presented at the
  default LBA (4096). stormdist's manifest does not carry a golden's LBA
  (#228).
- **RAID sets** (`docs/raid-sets.md` "Not here"): no reshape or growth of a
  parity set (#387); bay LEDs are
  stormdrive's (stormdrive#44).
- **The StormFS shared-ring IPC server** (`drive/uring_server.rs`): built and
  tested, started by nothing; the counterpart of StormFS's client (#169).
  vhost-user-blk (#82) did not need it.
- **Checksums per block** (#869): built, but not made on any slab by default
  (`[checksums] create`) until every release a node could roll back to keeps
  them. What they cost on a real drive is not measured yet.
- **Erasure coding** (#159, v23.4.0): built (`ec:K+M`) but off by default
  (`[redundancy] erasure_coding`) until every release a node could roll back
  to refuses an unknown scheme; until then `ec:K+M` answers 409. Also not
  built: the growth of a parity RAID set (#387). Grow of a RAID-1
  array (#318), live mirror (#295), array release (#296), multicast discovery
  (#104), a taken ublk device (#299), namespaces and quotas (#408) and
  release erase (#291) are on main since v23.1.0–v23.11.0.
- **Open, filed since v23.13:** the default metadata region fails the first
  persist after a restart past ~50 % allocated (#546); a restore's peak
  memory (#547); x86_64 images built on a build VM carry no firmware or
  microcode (#553); the probe's repeated slab opens (#556); ublk SHMEM_ZC
  (#541); the shelf run (#390) waits on the shelf being cabled. ext4 writes
  past ~192 TiB (#512) are fixed by v24.0.1's mkfs-ext4 v4.1.3 pin.
- **"No C dependencies"** was never true: TLS brings in `ring` (the only
  backend since #209; `aws-lc-sys` is gone).
- **NVMe/TCP access** (#210, `docs/nvme-access.md`): a `/serve/v1` export
  admits only the `host_nqn` it names; one naming none is refused unless a
  node sets `[serve] allow_any_host = true` (#212). Since #217 it serves only
  its own exports.
- **The slot fence (#239)** covers thin, mirrored, copy-on-write and parity
  I/O (a parity stripe is fenced whole, #240) and the StormFS chunk and
  versioned paths.
- **Encryption at rest** is not built (#462). Secret volumes (#74) are the
  engine-enforced half: never copied, snapshotted or exported over a network,
  one consumer at a time, erased on delete. `/v1` refuses `encrypted:
  true` with 422 `unsupported` and reports every volume `encrypted: false`
  (#232: it used to be stored and reported while nothing was encrypted).
- **`/v1` replication (`prestage`, `promote`, `dual-attach`)** is
  control-plane state only. `prestage` records `Resyncing{0%}`, and nothing
  copies to the peer, so a slave never reaches `in_sync`
  (stormblock-csi#29). By the owner's decision (#179, b), cross-node mirroring
  is stormstorage's RAID heads': the head builds the mirror over NVMe/TCP legs
  from the engines' dedicated arrays, and keeps the slave in sync (#5, #7 →
  stormstorage#33). The engine's part is built: an attach carries the epoch,
  and a `fence` takes the fenced attachments' data path away before it
  answers (#83, #6; `docs/migration.md`).
- **Per-volume 512-byte LBA** (#228) is built and verified, and kept as a
  supported capability (#248), but no release uses it: a release is one disk
  at 4096 (owner, #233).

## Docs

| | |
|---|---|
| `docs/auth.md` | who may call a node's API; the boot claim; host goldens |
| `docs/nvme-access.md` | who may connect over NVMe/TCP: per-host subsystems, allowed hosts, DH-HMAC-CHAP, TLS, enrolment, crypto profiles, goldens write-protected (#210, #822) |
| `docs/storage-network.md` | the data path on its own network (a storage VLAN) and the control channel on the LAN: what binds and is advertised where, health and beacons when the data path is down (#85) |
| `docs/migration.md` | moving a disk between nodes: NVMe ANA (states, notices, multipath across nodes) and the `/v1` epoch enforced at the target (#83, #6) |
| `docs/data-classes.md` | the data classes system / partner / customer as designed (pallet kinds `system`, `vendor`, `user`), what an install, a demote/reset and a factory wipe do to each, where `system-data` fits, and how the code differs today: two halves, no class split (#356) |
| `docs/erase.md` | secure delete: freed slots overwritten before reuse, levels, the audit record, what it does not do on flash, crypto-erase (design) (#286) |
| `docs/durability.md` | what survives a power cut: slot entries after their data, frees made durable before reuse, recovery from stale records, the handover order, a flow-over cut short |
| `docs/redundancy.md` | per-volume redundancy, failure domains, health, resync, automatic rebuild, drain, whole-disk goldens and import |
| `docs/multi-drive.md` | pools, placement, a drive's life, dedicated arrays, what a claim should ask for (part design) |
| `docs/raid-sets.md` | a shelf as RAID sets with hot spares: on-disk superblock and bitmap, failure → spare → rebuild, assembly, scrub, the API (#252) |
| `docs/pallets.md` | the pallet format and lifecycle (§2.6–§2.8 are design) |
| `docs/images.md` | building disk images and ISOs, local boot |
| `docs/composed-disks.md` | per-node disks composed from shared goldens |
| `docs/boot-hooks.md` | how the initramfs decides local disk vs appliance |
| `docs/stormfs-api.md` | the StormFS data-path routes |
| `docs/layering.md` | engine / serving / profile, and why maps reference slabs by UUID |
| `docs/metadata-scale.md` | allocation metadata at 40 PB a node (measurements and design) |
| `docs/presentation.md` | an 11-slide deck: purpose, where it sits, what works, interfaces, shipping, status (Marp) |
| `docs/m0-baseline.md`, `docs/protocol-overhead.md` | dated measurements |
| `contract/` | `/v1` wire fixtures shared with stormblock-csi |
| `docs/history/` | superseded design: the v0.1 spec, the LinuxBoot proposal, the placement note, the August deck |
| `CHANGELOG.md`, `CLAUDE.md` | what changed, and the work plan |

## Source layout

150k lines of Rust in `src/`, 22k in `tests/it/` and 3.8k in `tests-runtime/`,
about 1,250 tests; the test container is glennswest/stormblock-test (#371).

```
src/mgmt/       21.2k  management API (axum): every /api/v1 surface, /v1, kube resources,
                       auth, config, metrics, discovery, ublk exports, per-host NVMe
                       subsystems (nvme_hosts), web UI (feature ui)
src/volume/     19.0k  thin volumes, GEM, redundancy (mirror/parity legs), snapshots and
                       clones, metadata (V9: per-volume LBA), the slot fence, synonyms,
                       chunks/versions (StormFS), GC, pressure, relocation, composition
src/drive/      11.0k  BlockDevice; O_DIRECT block devices (io_uring or blocking pool),
                       nvme-tcp:// and iscsi:// initiators, files; slabs and the registry;
                       ublk; handover; SMART; identity; CrashDevice (power-cut tests)
src/image/       7.7k  image build (GPT, FAT, ISO, qcow2/VHD/VMDK), import decoders,
                       node layout, local boot
src/target/      7.7k  NVMe-oF/TCP (several subsystems per listener, allowed hosts,
                       DH-HMAC-CHAP) and iSCSI targets, per-core reactor
src/fs/          5.6k  templates, ext4 and XFS seams, disk identity, files, image survey
src/serve/       4.0k  the serving layer (/serve/v1): wiring, reconciler, readiness, reaper
src/pallet/      3.9k  pallet format writer, GPT, store, manager, selection
src/placement/   3.0k  failure domains, placement, drain moves, rebalance
src/raid/        4.7k  drive-level RAID 1/5/6/10 sets: superblock, bitmap, assembly, rebuild, spares, parity
src/cluster/     2.6k  openraft membership, heartbeat, replication (feature cluster, opt-in)
src/*.rs        10.3k  cli.rs (CLI, daemon, subcommands; main.rs wraps it), rebuild, drain,
                       state, boot,
                       boot_iscsi, migrate, stormfs registration, http client
crates/pallet-format   the no_std pallet reader stormuefi links
tests/it/              the in-process integration tests, one binary (nextest)
tests-runtime/         tests against the built binary, devices or privileges (#222)
benches/               stormblock-benches: criterion benchmarks, `cargo bench -p stormblock-benches` (#211)
```

## Storm components it talks to

| component | how |
|---|---|
| [stormcos](https://github.com/glennswest/stormcos) | ships the engine (`adopt-ublk` under stormpump), its goldens, and the initramfs that runs `boot-claim`/`boot-local` |
| [rustkube](https://github.com/glennswest/rustkube), rustkube-node | the built-in PVC driver: clones blanks and attaches them over ublk through `/api/v1` |
| [stormblock-csi](https://github.com/glennswest/stormblock-csi) | the CSI driver for third-party use, over `/v1` |
| [stormblock-registry](https://github.com/glennswest/stormblock-registry) (sbregistry) | names and surveys blanks and goldens, posts image specs to `/api/v1/images/build`. The PVC blanks (`pvc-ext4j-<MiB>m`) are cut by stormcos's `deploy/build-goldens.sh`, and the kubelet mints a missing one |
| [stormbootx](https://github.com/glennswest/stormbootx), [stormuefi](https://github.com/glennswest/stormuefi) | UEFI: claim `boothost/<tag>` and attach it over NVMe/TCP; boot a pallet (the reader is `crates/pallet-format`) |
| [stormdrive](https://github.com/glennswest/stormdrive) | registers and labels drives (`shelf`, `bay`, `hba`), reports their health |
| [stormstorage](https://github.com/glennswest/stormstorage) | distributed volumes: RAID 1 over NVMe/TCP legs through `/v1` and `/api/v1/arrays` |
| [stormcentral](https://github.com/glennswest/stormcentral) | stages the component and its goldens |
| [zeroboot](https://github.com/glennswest/zeroboot) | a boot hook the initramfs asks first |
| [StormFS](https://github.com/glennswest/stormfs) | the data path (`docs/stormfs-api.md`) and the ring-IPC client |

## License

MIT: [LICENSE](LICENSE), for the engine and every crate in the workspace
(`crates/nvmeof-target`, `crates/pallet-format` and `crates/screen-spec`,
which other components link, each carry a copy). The boot screen's typeface,
Antonio Bold, is the SIL Open Font License 1.1
([crates/screen-spec/fonts/OFL.txt](crates/screen-spec/fonts/OFL.txt)).
