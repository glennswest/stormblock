# Composed disks — a per-node disk is a chain of goldens

**Status: implemented, 2026-09-03** (stormblock v13.4.0). Companion to
[docs/pallets.md](pallets.md), which specifies what a pallet is, and
[docs/images.md](images.md), which builds disk *images* out of pallets.

> A disk image is a GPT plus a concatenation of pallets.

That line from the pallet spec was true and expensive: `image build` lays
every pallet down as **bytes**, per image, so a fleet of a hundred nodes is a
hundred copies of the same goldens — a stormcos image is 8.7 GB of pallets and
2.3 GB of slab for about 2.4 GB of distinct content. `POST /api/v1/volumes/compose`
(v13.3) showed the alternative — a volume that is a *list of* goldens sharing
their slots — but a raw composition has no partition table and nothing in it
knows it is on a disk. It is not something a node can boot.

Raw composition releases the volume manager before it reads source slot
tables or persists the new map. Disk and pallet composition, and replication
of lent extents, likewise read slot entries before taking the global map and
slab-registry write guards. A changed table epoch is reread before share
counts and mappings are changed in memory; the later metadata sync writes the
table without holding those guards.

A **composed disk** is the same idea carried all the way down. Everything on
a disk becomes a golden, and a disk is a chain of them:

```text
slot 0        1..            ..            ..              last
┌──────────┬─────────────┬──────────────┬───────────────┬──────────┐
│ GPT head │ ESP         │ boot pallet  │ system pallet │ GPT tail │
│ (golden) │ (golden)    │ (pallet vol) │ (pallet vol)  │ (golden) │
└──────────┴─────────────┴──────────────┴───────────────┴──────────┘
  shared     shared        shared         shared          shared
```

Nothing is written. What a disk costs is its extent map, and copy-on-write
covers the rest exactly as it does for a clone: a node whose boot ladder
decrements `tries`, or whose filesystem writes a journal, gets its own slot for
what it changed and keeps sharing everything else.

## 1. A pallet is a sealed volume

`POST /api/v1/volumes/compose/pallet` builds a pallet the ordinary way — the
same `PalletBuilder`, the same superblock, member table and extent table — with
one change in *placement*: every member's content starts on a **slab slot
boundary** (`PalletBuilder::content_align`). That is what lets a member that is
already a golden be **shared in by its extent map** rather than copied: an
extent map can only express slot-aligned offsets, and a member on one is a
`gather_into` away.

```json
POST /api/v1/volumes/compose/pallet
{
  "name": "boot-v1",
  "pallet": "boot",
  "kind": "boot",
  "version_label": "6.12.0-200.fc41",
  "members": [
    {"name": "kernel",    "role": "kernel",    "kind": "kernel",     "volume": "kernel.golden", "len": "17807720"},
    {"name": "initramfs", "role": "initramfs", "kind": "initramfs",  "volume": "initrd.golden"},
    {"name": "cmdline",   "role": "cmdline",   "kind": "bootconfig", "text": "root=PARTUUID=… ro"}
  ]
}
```

A member is either a **`volume`** — by id or name, usually a sealed golden,
shared — or **`text`** — written, in its own slot. The response is the volume
plus a `pallet` object saying what each member cost:

```json
{
  "id": "…", "name": "boot-v1", "sealed": true, "fs": {"kind": "pallet", "label": "boot", …},
  "pallet": {
    "pallet": "boot", "version": 1, "kind": "boot", "lba": 4096,
    "manifest_digest": "…",
    "members": [
      {"name": "kernel",    "offset": 1048576,  "len": 17807720, "span": 18874368, "shared": true,  "digest": "…"},
      {"name": "initramfs", "offset": 19922944, "len": 48398118, "span": 50331648, "shared": true,  "digest": "…"},
      {"name": "cmdline",   "offset": 70254592, "len": 18,       "span": 1048576,  "shared": false, "digest": "…"}
    ],
    "shared_bytes": 69206016,
    "written_bytes": 1052672,
    "elapsed_ms": 125
  }
}
```

Three things worth knowing:

- **`len` and span are different numbers.** `len` is what the manifest
  digests — give the file's length for a kernel imported from a 15.3 MB file
  into a 16 MiB golden, and the member digest is `sha256sum` of the file. The
  *span* is the golden's whole size rounded up to a slot, because sharing a
  golden brings every slot it owns, and the next member has to start after all
  of them (`MemberSpec::reserve`). A `len` left out is the golden's size, and
  a kernel or cpio with trailing zeros is still a kernel or a cpio.
- **The version follows.** Leave `version` out and it is one past the highest
  version any sealed pallet volume of that *pallet name* carries — read off
  each one's superblock, so there is no bookkeeping to get wrong. Cutting
  version 2 is the same call with a different kernel.
- **It is verified before it is sealed.** `Pallet::read` checks the header and
  table CRCs and the manifest; every inline member is read back and digested.
  A map-shared member is checked against its sealed source's physical extent
  legs, including holes and parity, without reading member data. Its manifest
  digest is the publisher's recorded plain SHA-256 of exactly `len` bytes when
  a matching golden record exists. This differs from the sparse seal digest.
  A missing or different-length raw digest requires one source read. A pallet
  that fails these checks is deleted and the error returned. The sealed volume's
  `fs.kind` is `pallet`, with the pallet name as its label, which is how a disk
  can be composed out of it by name.
- **Long digest fallback is a job.** When unrecorded source ranges total at
  least 8 MiB, `POST /compose/pallet` returns `202` with `id`, `state` and
  `status_url`. Poll `GET /api/v1/volumes/compose/pallet/jobs/{id}` until
  `state` is `complete` (`result` holds the normal `201` response) or `failed`
  (`error` explains it). A recorded source returns the normal `201` directly.
  Successful reports include `elapsed_ms`, measured through the durable seal.

## 2. The GPT is two goldens

A GPT is a protective MBR, a primary header and an entry array at the front,
and the array and a backup header at the back. For a given **layout** — LBA
size, disk size, and the ordered partitions with their types, sizes, names and
attributes — those bytes are the same for every disk. So they are goldens:

- `gpt-<layout digest>.head.golden` — the first slot of the disk;
- `gpt-<layout digest>.tail.golden` — the last slot, with the backup header on
  the disk's last LBA.

Minted once when a layout is first seen, found by name after that, and never
written again. **Identity is a function of the layout too**: the disk GUID
and every partition GUID are derived from its digest, so every node composed
from one layout has the same `PARTUUID`s — which is what lets one kernel
command line say `root=PARTUUID=…` for the whole fleet.

A disk that must be unique to a host — two of them on one machine, say —
says `"fresh_guid": true`, and is stamped its own disk GUID. That costs the two
GPT slots, because the stamp lands on the disk's copy-on-write slots; the
shared goldens keep the layout's GUID.

## 3. A disk is `compose(head, partitions…, tail)`

```json
POST /api/v1/volumes/compose/disk
{
  "name": "node1.disk",
  "partitions": [
    {"volume": "esp.golden", "name": "EFI", "type": "esp"},
    {"volume": "boot-v1",    "priority": 5},
    {"volume": "system-v3"}
  ]
}
```

Each partition is a volume: a composed pallet, an ESP imported as a golden,
any sealed volume. Its span is the volume's size rounded up to a slot; they
are laid out in order after the head slot. `type` defaults to what the volume
*is* — `pallet` for a pallet volume, `linux` otherwise; say `esp` for an ESP.
For a pallet partition `priority` and `tries` become the GPT attribute bits
the boot ladder reads (four bits each: past 15 is refused, #102), `sealed`/`read-only`/`required` are set, and the
superblock's own flags already agree.

```json
{
  "id": "…", "name": "node1.disk", "fs": {"kind": "gpt", "uuid": "…", "features": "lba=4096"},
  "disk": {
    "lba": 4096, "size_bytes": 1073741824, "disk_guid": "…", "layout": "5b1c…",
    "head_golden": "…", "tail_golden": "…", "gpt_minted": true,
    "partitions": [
      {"index": 0, "name": "EFI",     "type_guid": "c12a7328-…", "start_bytes": 1048576,  "size_bytes": 16777216, "volume": "…", "partuuid": "…", "attributes": 1},
      {"index": 1, "name": "boot-v1", "type_guid": "a324b90e-…", "start_bytes": 17825792, "size_bytes": 71303168, "volume": "…", "partuuid": "…", "attributes": 1407374883553281}
    ],
    "shared_bytes": 90177536,
    "written_bytes": 0
  }
}
```

`written_bytes` is zero. The second node of the same layout reports
`gpt_minted: false` and the same `partuuid`s. On the volume itself,
`allocated_bytes` counts only the extents this volume holds alone and
`shared_bytes` what it shares (since 5e4e5d3), so a composed disk that wrote
nothing reports `allocated_bytes` near zero. The result
is read back through the map — `Gpt::read` finds both headers, each pallet
partition's manifest checks — before it is returned; the disk is recorded as
`fs.kind = gpt` with its GUID, and is left *unsealed*: it is a node's disk and
the node writes to it.

**The LBA size defaults to 4096, and a disk is presented at its own
(#228).** Firmware parses a GPT, and a FAT's sectors, in the medium's own
block size ([docs/pallets.md §2.4](pallets.md#24-block-sizes--the-one-that-bites)),
so the size a disk's table was written in is the size it must be served at.
`compose/disk` presents the disk at its `lba` — 4096, or 512 — and every
clone of it inherits that, so a boot claim hands a machine the size its GPT
was laid in. A pallet's extent table counts in the same unit, so
`compose/pallet` takes the same `lba`. Other sizes (1024, 2048) are still
accepted for a table and the disk is then presented at 4096, as before.

**A release disk is composed at 4096** (owner, #233: one volume, not a
512 boot volume beside 4096 slabs). stormcentral composes it with `"lba":
4096` and a FAT16 ESP formatted `-S 4096` (stormcos#188); OVMF loads it
(stormbootx `tests/esp-ovmf.sh`), and server1 (AMI Aptio 4) booted 11.56 that
way through stormbootx, which bridges older firmware (stormbootx#37). The
early failures — `NOT_FOUND` on Aptio 4, "no bootable option or device" on
OVMF — came from an ESP labelled FAT32, not from the 4096 sector size.

**512 stays available** (#228, kept by #248) for media that needs it: a disk
composed at `"lba": 512` is presented at 512. A 512 volume is 512e: its storage
is 4096-byte slots underneath, ublk reports a 4096-byte physical block, and a
sub-4K write is a read-modify-write. Over NVMe/TCP the kernel sees 512/512
(the namespace does not claim atomic 4K writes, which is what Linux would
need to report a larger physical block).

**The ESP has to agree.** A FAT filesystem records its own sector size, and
the kernel and firmware compare it with the device's: a 512-sector FAT image
on a disk presented at 4096-byte LBAs is called vfat by `blkid` and refused
by `mount` with "can't read superblock", and firmware's FAT driver makes the
same comparison. Format the ESP for the disk it lands in — `-S 4096` for a
4096 disk (what a release uses), where FAT16 needs at least 64 MiB for its
4085-cluster floor, and `mkfs.vfat -S 512` for a 512 one. `ci-compose-disk-verify.sh` found
this; the first ESP it built mounted only after it was reformatted.

**`ci-boot512-verify.sh` checks the 512 option** (unprivileged, on dev):
it composes a 512 disk of a 512-sector ESP holding stormuefi and a boot pallet
holding the host's kernel, clones it, and then (1) the host's kernel in QEMU
connects over NVMe/TCP with nvme-cli, sees the clone at 512 and a plain
volume at 4096, finds both partitions and mounts the ESP; (2) OVMF boots the
clone's bytes as a virtio disk with no block-size override — the pve shape —
and stormuefi starts the kernel with the pallet's command line.

## 3b. A slab is a composed volume too

The half of a stormcos disk that was still copied. `image build` lays the
`[slab]` and `[data_slab]` by writing every golden into them — the same bytes
the pallets carry, written a second time, and the bulk of every release.

```json
POST /api/v1/volumes/compose/slab
{
  "name": "stormblock-10.38",
  "size": "20G",
  "role": "system",
  "goldens": [
    {"name": "stormpump", "volume": "blob-4aee70b9abacec1e"},
    {"name": "fedora",    "volume": "blob-97dce83fad0cf113"},
    {"name": "pvc-ext4j-1024m", "volume": "blob-f5752972260b0bea", "template": true}
  ]
}
```

A golden entry takes `name`, `volume`, `golden_name`, `clone`, `clones`,
`template`, `secret`, `size`, `grow` and `owner`; any other field is refused
(`400`), so a compose never drops what it was asked (#692). Every clone takes
the golden's grow policy, each node's copy of the slab carries it, and an
install that keeps a node's own volume of that name gives it the release's
policy (#690). `owner` (`{kind, namespace, name, uid?}`, #670) is set on each
clone of the entry, never on the golden: a release's service clones are born
claimed, and a stage or install that keeps a node's unowned volume of that
name gives it the release's owner (a claimed one keeps its own). A partial
owner is `400`. The report's volumes say their `grow` and `owner`.

A slab is formatted inside a fresh volume of `size`: superblock, metadata
region, slot table. Then, for each golden in order, its slots are **taken
explicitly** from that nested slab — a thin volume maps nothing until it is
written, and nothing is going to be written — **one for each extent its source
maps**, and the outer map is laid over them: the nested golden's extent `v`
sits in the k-th slot of its run when `v` is the source's k-th mapped extent,
and the composed volume's extent at `data_offset + slot × slot_size` is the
source's extent `v`, shared by `share_remapped` (`share_into` keeps the old,
full layout for a source with parity, whose stripes cannot be renumbered).
The nested slot size is the engine's, so a nested slot *is* an engine slot and
the two maps line up by construction. The runs are checked contiguous.

**Goldens are thin (#362).** A golden keeps its declared size and costs the
slab the extents its source maps, not that size in slots. A blank is the case
that matters: an ext4 blank is its metadata, so a ladder of templates up to
16 TiB (stormcos#459) fits a slab of a few GiB, where taking every slot of
the declared size refused a 4 GiB blank in 11.83 (stormcos#122). Its holes read
as zeros, and its clones allocate on write like any thin clone. The slab's
check counts the mapped extents: `golden '<name>' needs N slots (the extents it
maps) and the slab has M left`. A report's `slots` is that count. Measured by
`an_ext4_blank_is_placed_by_its_metadata_not_its_size`: a 64 GiB ext4 blank
with its journal (a million slots of the test's 64 KiB) is placed in a 32 MiB
slab, and the clone a node opens passes a full fsck.

The golden is sealed with the filesystem the probe finds through the map,
marked a template when asked (#100), given its grow policy (#692: the
entry's `grow: {max, step}`, bytes or `64G` as a Volume's `spec.grow` takes
it; absent or `null`, the source volume's own policy, if any), and the first clone — `<name>`, what the
kernel command line resolves — is a CoW snapshot inside the slab, stamped its
own identity (#76). That stamp is the one write a clone costs: the slot the
superblock sits in. `volumes.dat` is written last, into the slab's own
metadata region, because a slab that cannot say what is in it boots to "no
volume metadata".

What is written: the slab's record and one slot per stamped clone. What is
shared: every golden. The volume is sealed with kind `slab` or `data-slab`,
and `compose/disk` gives it the matching GPT type without being told.

A node opens it as it opens any slab: `Slab::open`, attach, restore. The test
does exactly that and reads a golden's first and last blocks back as the blob
they were mapped from.

## 4. Cutting a new version

This is what the design is for. A new kernel:

1. `POST /api/v1/volumes/import {"name": "kernel-6.13.golden", "file": …}` —
   the only bytes written are the kernel's.
2. `POST /api/v1/volumes/compose/pallet` with the new kernel and the *same*
   initramfs golden — version 2 follows; one header slot is written; the
   initramfs is shared again.
3. `POST /api/v1/volumes/compose/disk` per node, with the new pallet and the
   same ESP and system pallet — nothing is written. If the pallet's size
   changed the layout, a new pair of GPT goldens is minted once, two slots.

The previous disks are untouched and still boot; the previous pallet is still
there for the ladder to fall back to. Demotion works on the same sharing:
`POST /api/v1/volumes/{id}/tier` on last month's disk copies what this month's
still uses and moves what it does not (see the retier report's `copied`, which
is the count that becomes non-zero once disks share their goldens).
The background tier move holds a claim on that volume while it copies extents;
other volumes' management requests do not wait behind the copy.

## 5. What is checked, and by what

`src/volume/disk.rs` and `tests/integration_compose_disk.rs` prove the engine
agrees with itself: offsets, sharing, allocation counts, the version, the
read-back. As the ext4 and image work taught, that proves nothing about a
consumer, so **`ci-compose-disk-verify.sh` is the check that counts.** On
a build VM it runs the built binary, imports a real kernel, initramfs and an ESP
carrying shim and grub, composes the pallet and the disk, attaches the disk as
a ublk block device, and hands it to tools that are not ours:

- `fdisk` reads a GPT at 4096-byte sectors and finds both partitions;
- `blkid` calls the ESP vfat and the kernel mounts it;
- the kernel bytes read off the block device at the member's offset digest to
  `sha256sum` of the file;
- `stormblock pallet --drive /dev/ublkbN verify all` passes;
- QEMU with OVMF boots it as an NVMe namespace with 4096-byte LBAs: firmware
  finds the ESP, shim loads grub, grub reads the config on the ESP and lists
  `(hd0,gpt1)` and `(hd0,gpt2)` on the serial console.

## 6. While a compose runs, the node answers (#418)

A compose reads: `compose/pallet` reads a member only when its exact raw digest
is not recorded, then checks shared maps rather than rereading member bytes;
`compose/slab` lays a slab inside the volume
(its table's first step zeroed), probes each golden, stamps every clone and
flushes. The volume manager's lock is held only for the bookkeeping: the
plan (members resolved, names checked), the create, and the seal (or the
take-back of a compose that failed). The reads, writes and the flush run
with no manager lock, so creates, clones, seals, exports, listings and
health go on beside a release's compose. Forge stopped answering for a
minute under a compose on 13.7, which held the manager throughout.

## 7. Not done

- **No CLI subcommand.** Composing is REST and library only:
  `POST /api/v1/volumes/compose`, `…/compose/pallet`, `…/compose/disk` and
  `…/compose/slab`.
- **`image build` still lays pallets and slabs as bytes.** It is the file
  path; a release is composed instead, by stormcentral (`src/releases.rs`:
  `compose/pallet`, `compose/slab` and `compose/disk`). stormcos's
  `deploy/compose-release.py` makes only a base (stormcos `docs/goldens.md`). Making `image build` itself compose when its output is a
  volume on an engine would leave one code path.
- **An ESP is imported as a golden**, built elsewhere (`mkfs.vfat` +
  `mcopy`, or `image build`'s FAT writer through the library). Building one
  from a directory over HTTP is not there.
- **GPT goldens are never swept.** Deleting a disk leaves its layout's head
  and tail in place, deliberately: every other disk of that layout shares
  them, as pallets share `kernel.golden`. A layout only becomes unused when a
  pallet's size changes and every disk on the old layout is gone, which is a
  version rollover, and what it strands is two slots. A node always has a
  bootable disk, so this is a bounded cost, not a leak worth a collector.
- **A composed slab is not reproducible by content.** Its superblock carries a
  fresh UUID and timestamps, and every clone a fresh filesystem UUID, so two
  compositions of the same goldens are two slab volumes. They share the
  goldens; what they do not share is the record — a few slots. Pallets and
  the ESP are content-addressed and reused across releases; slabs are per
  release.
