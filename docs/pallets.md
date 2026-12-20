# Pallets

**Status: implemented, 2026-08-19.** *This document is the specification.* The
format began life as `stormuefi/docs/PALLET-SPEC.md`; ownership moved here with
the producer, and that path now points back at this file.

The **decode** side is a crate of its own —
[`crates/pallet-format`](../crates/pallet-format) — `no_std`, no allocation on
the read path, no async, no I/O and **no write path at all**. stormblock links
it for the engine; stormuefi links the same crate compiled for
`x86_64-unknown-uefi`. One reader, two targets, so a format change lands in
both at once and cannot drift (§10).

Engine issues: [#51](https://github.com/glennswest/stormblock/issues/51)
(primitives), [#52](https://github.com/glennswest/stormblock/issues/52)
(lifecycle), [#53](https://github.com/glennswest/stormblock/issues/53) (the
split).

> A **pallet** is a GPT partition containing a named, versioned, self-contained
> set of sealed member images and the manifest that describes them.

---

## 1. Why pallets exist

**A pallet is the unit of replacement, and the unit that gets signed.**

Because a pallet names its members by digest, one signature covers the
*combination*. A signed kernel paired with a different signed initramfs is a
different manifest and will not verify. Signing each image separately cannot
give that, and the pairing is exactly what a boot has to get right.

**Replacement granularity is the other half.** The failure mode worth naming is
the OpenShift one: everything is a container, so a z-stream bump rewrites every
container whether or not anything in it changed. A pallet moves a *set* — the
kernel and its modules, an application and the containers it needs, a body of
data — and leaves every other set untouched. What did not change is not
rewritten, and therefore cannot break.

**Kernels are the sharp case.** A kernel should be hard to change, not easy: it
is sealed, read-only, digest-verified, and an upgrade is a new pallet rather
than an edit. A tampered or broken upgrade is refused before it boots, and the
previous pallet is still on the disk *by construction* — nothing overwrote it,
because publishing never writes over anything in use.

**Data gets the same treatment.** `kind = data` is a first-class pallet: a
sealed, versioned, verifiable set of content that ships and rolls back the same
way code does.

---

## 2. Anatomy

### 2.1 Why a partition

1. **Firmware can see it.** A real, non-overlapping GPT partition gets a handle
   and a filesystem binding from firmware with no driver. Overlapping entries do
   *not* get a handle — benched in `stormcos/docs/BOOT.md` — so the allocator
   here refuses to alias rather than trusting arithmetic.
2. **It is relocatable.** Everything inside a pallet is addressed relative to
   the partition start, so a pallet is byte-for-byte copyable to another disk,
   image or ISO. Assembling a bootable image is *concatenating pallets and
   writing a GPT*.
3. **GPT already carries the state.** Priority, tries and the successful bit
   live in attribute bits, so boot selection is readable before any filesystem
   exists — and **activation is an attribute write**, never a data write.

### 2.2 GPT entry

| Field | Value |
|---|---|
| `PartitionTypeGUID` | `A324B90E-CED9-4019-B338-7A5B98E1B7D2` — a stormcos pallet |
| `UniquePartitionGUID` | the pallet's identity, and the handle every API call takes. **A copy gets a new one; a move keeps it** (#57). It is still **not unique across drives**: a whole-disk `dd`, a RAID leg or an image written to two disks carries byte-identical entries, so "find the pallet with this id" must expect several and treat each as a separate copy (stormuefi tracks which ones it has tried) |
| `PartitionName` | the pallet name, e.g. `stormcos-boot`; must match the superblock |
| `Attributes` | bit 0 required-partition; bits 48–63 below |

| Bits | Field | Meaning |
|---|---|---|
| 48–51 | `priority` | 0 = never boot; higher wins |
| 52–55 | `tries_left` | decremented per attempt; 0 with `successful=0` means skip |
| 56 | `successful` | confirmed good |
| 57 | `sealed` | never relocate, reuse or GC these extents |
| 58 | `read_only` | never attach any member writably |

Priority is four bits, so activation **renumbers** rather than climbs: the
target takes 15 and its competitors are pushed down below it in their existing
order. A `priority` or `tries` past 15 is **refused**, by `image build`'s spec,
`POST /api/v1/pallets`, `pallet publish` and `compose/disk`, and never
masked: masked, 20 was laid as 4, below a sibling at 10, and only the boot
showed it (#102).

### 2.3 Partition contents

All offsets are relative to the first byte of the partition.

```
+0            superblock (4096 B)
+4096         member table  (member_count × 128 B)
              extent table  (extent_count × 32 B)
              ... padding to member_data_offset (4 KiB aligned) ...
+data         member content
```

**Superblock (4096 B)** — as v1 specifies, plus two fields stormblock writes in
the reserved area:

| Off | Size | Field |
|---|---|---|
| 0 | 8 | magic `STORMPAL` |
| 8 | 4 | `version` = 1 — a newer one is **refused with a diagnostic**, never guessed at |
| 12 | 4 | `superblock_len` = 4096 |
| 16 | 4 | `block_size` — the media's sector size (see §2.4) |
| 20 | 4 | `member_size` = 128 |
| 24 | 4 | `member_count` |
| 28 | 4 | `extent_size` = 32 |
| 32 | 4 | `extent_count` |
| 36 | 8 | `pallet_version` — monotonic; ties broken by GPT `priority` |
| 44 | 8 | `member_data_offset` |
| 52 | 40 | `name` — UTF-8, matches the GPT `PartitionName` |
| 92 | 32 | `manifest_digest` — SHA-256 over the member + extent tables |
| 124 | 4 | `members_crc` (CRC-32/IEEE) |
| 128 | 4 | `extents_crc` |
| 132 | 4 | `superblock_crc` — computed with this field zeroed |
| 136 | 8 | `flags` — mirrors GPT bits 57–58 |
| **144** | **4** | **`kind`** — stormblock extension, see §2.5 |
| **148** | **32** | **`version_label`** — stormblock extension, UTF-8 |
| **180** | **4** | **`sig_alg`** — 0 unsigned, 1 Ed25519 (#378) |
| **184** | **16** | **`sig_key_id`** — the first 16 bytes of SHA-256 of the signer's 32-byte Ed25519 public key |
| **200** | **64** | **`signature`** — Ed25519 over the signing message (§2.9) |
| 264 | 3832 | reserved, zero |

Both extension fields are defined so that **zero means "unspecified"**: a pallet
written before they existed reads back as `PalletKind::Unspecified` with an
empty label, and a reader that ignores them is still correct. They are covered
by `superblock_crc` (which spans 136..4096) and *not* by `manifest_digest`,
which covers only the two tables — so they are not signed content, and neither
are the mirrored flags.

**Member (128 B)**: `name` (40), `role` (16), `kind` u32, `flags` u32 (bit 0
sealed, 1 read-only, 2 digest-present), `byte_len` u64, `extent_first` u32,
`extent_count` u32, `digest` (32), reserved (16).

**Extent (32 B)**: `logical_block` u64, `partition_block` u64 (**partition
relative**), `block_count` u64, `flags` u32, reserved.

The writer emits one extent per member and skips the extent entirely for a
zero-length one. The reader handles many, so a sparse layout is a change in one
function and nowhere else.

### 2.4 Block sizes — the one that bites

Three sizes are in play and they are not the same number:

| | What it is | What stormblock uses |
|---|---|---|
| GPT LBA size | the unit the partition table counts in | 512 for a file-backed device, the device's own for a real drive |
| pallet `block_size` | the unit the extent table counts in | **the same as the GPT LBA size** |
| content alignment | where member content starts | 4 KiB, always |

A file device reports a 4096-byte block size because that is the I/O size it
*prefers*, not because it has 4 KiB sectors — and a file is how disk images and
ISOs are assembled, where every tool and every firmware assumes 512-byte LBAs.
Writing the table in 4096 produced one this code read back happily and `fdisk`
could not find at all. A real 4Kn drive reports 4096 because it *is* 4Kn, and
there 4096 is the right answer; so the rule is "the smallest unit the media
actually addresses", and on read the size is **discovered** by looking for a
header where each candidate would put it.

Making the pallet's `block_size` follow the GPT LBA size means an extent's
`partition_block` is a plain sector offset from the partition start, with no
unit conversion for a pre-kernel reader to get wrong. Content is nonetheless
placed on 4 KiB boundaries, so 512-byte LBAs cost nothing in alignment.

### 2.5 Kinds

`kind` is the discriminator a consumer selects on before it looks at anything
inside. A node carries several pallets at once and they are not
interchangeable: stormuefi wants the boot pallet, stormpump wants the ones
holding application containers, and "what kernel is this node on" wants neither.

| Value | `kind` | What it holds |
|---|---|---|
| 0 | `unspecified` | did not say — written before the field existed |
| 1 | `boot` | kernel + initramfs + cmdline: what firmware selects between |
| 2 | `system` | the platform itself: root image and what makes a node a node |
| 3 | `kernel` | a kernel and its modules, versioned apart from the boot pallet that pairs it |
| 4 | `kube` | control-plane and node components |
| 5 | `app` | an application: the containers one workload needs |
| 6 | `runtime` | dependencies shared between applications |
| 7 | `data` | data or configuration shipped as a sealed set (stormcos's `data1`: the blanks the data volumes are cloned from). Writable data is not a pallet: it lives in the data slab |
| 8 | `vendor` | the **partner** class: vendor-supplied software, alternated A/B like `system`. Designed, nothing writes it |
| 9 | `user` | the **customer** class: everything else, pulled images and customer data. One pallet — it is not replaced, so it has nothing to alternate with. Designed, nothing writes it |

`system`, `vendor` and `user` are the three data classes (system, partner,
customer). What each holds, owns and keeps on an install, a demote or a
factory wipe, and how the code differs today, is `docs/data-classes.md` (#356).

**Priority only orders pallets that compete with each other.** A `kube` pallet
does not outrank a `boot` pallet by carrying a bigger number — it is not in the
same race. Renumbering on activation is per kind, and a consumer must filter by
kind before comparing priority. `unspecified` is treated as a candidate for any
kind, so a pallet written before the field existed is never stranded.

### 2.6 Containers: one structure, sealed or not

**Status: superseded, not to be built (#59, decided 2026-10-13; #356).** Writable data is not a pallet: a node's writable volumes are CoW clones on the data slab, and a pallet stays sealed content. §2.6–§2.8 are kept as the design that was considered; what was decided is §2.10. (#62, which this section once cited, was closed by goldens landing in the slab, 1890291 — a different shape.) Everything above
this describes a pallet as sealed content and nothing else. That is what ships
an image which *contains* a node; what makes one that **is** a node is that a
pallet also carries the writable half.

A pallet is a group of **containers**. A golden and a CoW are the same
structure — `sealed` is a flag, not a different kind of thing:

```
container
  uuid
  name
  parent      none | a sealed member of this pallet | another container's uuid
  size
  flags       sealed, read-only
  attributes  priority, tries, successful
  map         the units this container has written  (§2.7)
```

- **A golden over a sealed member** is a container whose parent is that member
  and whose map is empty. The member's name, length and digest are already in
  the manifest and already covered by the trust chain, so nothing is copied and
  nothing is described twice.
- **Goldens nest.** A golden whose parent is another container holds only what
  it wrote before being sealed, so a runtime that several images share is
  stored once. Sealing is a flag flip, never a copy.
- **A CoW is a container that is not sealed.** It is the only writable thing in
  a pallet, it holds only the blocks written over its parent, and it can be
  thrown away and remade — the cheapest possible reset, because the golden was
  never touched.
- **Reads walk the parent chain** until a container has the block, falling out
  at the sealed member's bytes in the pallet. So nesting needs no mechanism of
  its own, and unit size governs copy-up rather than golden read throughput:
  the member is contiguous and is read directly.

**There is no second index.** The container is the record: its identity, its
parent and its map live together, so allocating a unit writes that container
and touches nothing else. An engine-wide `volumes.dat` rewritten whole on every
change is O(total) per write — with thousands of CoWs in a pallet, every
allocation would rewrite every other container's map — and it duplicates what
the allocation state already knows. Reference counts go the same way: with
read-through, an unwritten block is not a shared unit but a read that falls
through, so **every unit has exactly one owner**.

Boot attributes live in the container for the same reason. A tries counter
decrements on every boot attempt and cannot sit in the sealed region, where the
manifest digest and superblock CRC would break; a container descriptor is
already mutable, so `priority`, `tries` and `successful` belong there and need
no separate structure.

**The pallet's slab is a hard allocation boundary, not a preference.** The
units a container writes come from its own pallet and nowhere else. The `user`
pallet holds pulled images and customer data; `system` is replaced wholesale on
upgrade. If a CoW in one could spill into the other when its own pallet filled,
replacing the system would take customer data with it, and the spill would be
silent.

```
partition = one pallet
  +0        superblock
            member + extent tables
  +data     member content            <- the goldens, sealed, read-only
  +slab     allocation bitmap
            container descriptors
            units                     <- what the CoWs write into, plus room
                                         to expand
```

### 2.7 The map: two levels, and the drive lives at the top

**Status: superseded, not to be built (#59, §2.10).** Nothing in `src/` builds an L1/L2
map or a container descriptor. Read-through goldens were delivered a different
way, by volumes that share slab extents (`docs/composed-disks.md`); this
section and §2.8 are kept as the design for writable containers inside a
pallet.

A container can be 100 TiB. A flat map at 1 MiB units would be 104,857,600
entries — 800 MB per container whether or not anything was written — so the map
is two-level, and the level boundary is also where a pallet spans drives.

| | |
|---|---|
| unit | 1 MiB, fixed at format time, per pallet |
| region | 8 GiB — what one L1 entry covers |
| L1 entry | `{ segment/drive id, location of L2 block, flags }` |
| L2 entry | 4 bytes: a unit index **relative to that drive** |
| L2 block | 32 KB — 8,192 entries |

Putting the drive in the L1 entry is what makes the L2 entry four bytes instead
of eight, because every index below it is drive-relative. A 32-bit unit index
at 1 MiB addresses 4 PiB per drive.

L1 sits inline in the descriptor while it is small and spills to its own unit
when it is not, so an ordinary container costs one descriptor and one L2 block:

| container | L1 | written a little | fully written |
|---|---|---|---|
| 4 GB | 1 entry, inline | 32 KB | 32 KB |
| 100 GiB | 13 entries, inline | 32 KB | 416 KB |
| 100 TiB | 12,800 entries, ~205 KB, spilled | 32 KB | 400 MB — 0.0004 of the data |

**A region is the granularity of drive placement.** Every unit under one L1
entry comes from one drive, so a region has to fit in one drive's free space —
8 GiB, which is nothing against the drives this is for, and small enough to
place without hunting for a contiguous run on a drive that is already half
full. A drive that fills mid-container does not stop it: the next region lands
elsewhere, at the next 8 GiB boundary.

Two things fall out of the drive living at L1, and both are why it is there:

- **Losing a drive is answerable cheaply.** Scan L1 — 12,800 entries for a
  100 TiB container — and you know which regions died, without walking a
  hundred million L2 entries.
- **Moving a region between drives is one L1 entry and one L2 block**, once the
  units are copied. Growing a pallet onto a new drive, rebalancing, and
  evacuating a failing one are then the same operation.

Multi-drive pallets are a later phase; the map is defined this way now so that
adding them changes no format.

### 2.8 A/B, per kind

**Status: superseded, not to be built (#59, §2.10).** In particular the command line is *not* a writable file: it stays a sealed, signed member.

The unit of replacement differs by what is being replaced, because a pallet is
the thing you copy whole:

| kind | A/B at | why |
|---|---|---|
| `kernel` | **container** | several kernels live in one kernel pallet; a new one is a new container, and switching is not worth copying a pallet |
| `system` | **pallet** | two pallets, `system1`/`system2`; the platform is replaced wholesale |
| `vendor` | **pallet** | same shape as system |
| `user` | one pallet | everything else — pulled images and customer data. It is never replaced wholesale, so there is nothing to alternate with, and an upgrade must leave it untouched |

A kernel container is an ext4 volume holding `vmlinuz`, `initramfs` and
`cmdline` as files — the bootloader already reads ext4, and stormblock writes
files into a volume with no mount, no loop device and no attach
(`src/fs/files.rs`). Changing a kernel command line is therefore one small file
write into that container's CoW: it touches one unit and leaves the kernel and
initramfs untouched in the golden.

Selection is two steps, and the second is the grub-like one: pick the pallet by
its GPT attributes, then pick the container by its descriptor — highest
priority with tries left. The chosen container is what gets published, and what
the kernel and command line are read out of.

**A copy is unproven** (#57). `copy_pallet` lands the copy at priority 0 and,
once it verifies, gives it the source's priority, sealed and read-only bits,
**`successful` clear and 3 tries**: a pallet that booted from one drive has
not booted from this one, and a copy claiming to be known-good would leave
the first real failure with no fallback. It earns `successful` on its first
good boot. A relocation (`move`, `convert`, whole-drive `adopt`) is the same
pallet in a new place and keeps its attributes as they were.

### 2.9 Trust chain

```
GPT entry            type + name + attributes   (integrity: GPT CRCs)
  └── superblock     manifest_digest            (integrity: superblock CRC)
       └── member table + extent table          (covered by manifest_digest)
            └── each member: name, role, digest (covered by manifest_digest)
                 └── content                    (verified against member digest)
```

Members are verified against the **manifest's** digest and never against any
other index. Checking against an unsigned map would pass for whoever rewrote
that map to point at other content. A member failing fails the whole pallet:
partial acceptance would defeat combination signing.

**Signatures** (#378, decided on stormuefi#18): one Ed25519 signature,
carried in the superblock (offsets 180–263 above) with the key's id, so the
pre-kernel reader finds it without a filesystem and a reader with several
trusted keys (rotation, one per release line) picks the right one.

- **What it covers**, the 60-byte signing message:
  `"STORMPAL-SIG-V1\0"` (16 bytes) ‖ `manifest_digest` (32) ‖
  `pallet_version` (u64 LE) ‖ `kind` (u32 LE). Through the manifest digest
  that is the whole member set. The version and kind are in it, so a signed
  pallet cannot be relabelled as another version (an old one dressed as an
  upgrade). The name, label, flags and GPT attributes are not: they choose
  among pallets, they do not vouch for content.
- **Readers:** `stormblock-pallet-format` gives
  `Superblock::signature()` → `Unsigned`, `Ed25519 { key_id, signature }`,
  or `Malformed(…)` (an unknown algorithm, bytes with no algorithm, an
  all-zero signature), and `Superblock::signing_message()`, with no
  allocation. `key_id_of(public_key)` comes with the `verify` feature. The
  crate does not check the signature itself: stormuefi does, with its
  compiled-in keys (stormuefi#59). A pallet from before signatures reads as
  `Unsigned`, and a reader that ignores these bytes is still right: they are
  covered by `superblock_crc`, not by `manifest_digest`, and no reader ever
  checked the reserved area.
- **Signing a built pallet, without rebuilding it,** in two steps, so the key
  stays with the signer (stormcentral, after its gates, stormcentral#634):
  1. read the message;
  2. sign it, and attach the signature with the public key. The engine checks
     it before writing anything, then rewrites only the superblock.

  | where the pallet is | read | attach |
  |---|---|---|
  | on a drive or image | `stormblock pallet signing-message <id>`, `GET /api/v1/pallets/{id}/signature` | `pallet attach-signature <id> --public-key --signature`, `POST /api/v1/pallets/{id}/signature`; `pallet sign <id> --key <seed file>` does both with a key in a file |
  | a composed pallet volume (forge's `compose/pallet`) | `GET /api/v1/volumes/{id}/pallet-signature` | `POST /api/v1/volumes/{id}/pallet-signature {public_key, signature, name?}` |

  A composed pallet is a sealed golden that composed disks share, so it is
  not changed: the signed pallet is a new sealed volume (default
  `<name>.signed`), a copy-on-write clone whose only own slot is the header.
  The disk compose API writes and seals its two GPT goldens, then reads the
  composed GPT and pallet manifests back before returning. These device
  operations run without holding the volume manager, so unrelated volume
  requests can continue while a GPT device is slow. Source slot entries are
  read before composition takes the global extent-map and slab-registry write
  guards; a changed table is reread before sharing its slots. Source volumes
  are held against deletion until the disk composition completes. If GPT
  readback fails, deletion writes freed slot entries and persists the removal
  after the volume manager is released.
- Pallet listings carry `signature`: `unsigned`, `ed25519:<key id>` or
  `malformed: …`.

---

### 2.10 Writable content: what was decided (#59)

The master for the owner, 2026-10-13, as recommended on #59:

- **No writable kernel command line in the format (1B).** The cmdline is a
  sealed member of the boot pallet, covered by its Ed25519 signature (§2.9),
  and changing it means a new pallet. No unsigned region is appended to it:
  the most security-sensitive text in the boot takes no unsigned input, and
  no allowlist has to be kept safe for ever. What differs per node reaches
  it by the channels that already exist:
  - the boothost record on forge that stormbootx boots from (which release,
    the boot intent);
  - `install-config.yaml` (#275) and the node's own `[network]` in
    stormcos-state (#229);
  - the node's `system-data` volume (#355);
  - the mount list in the root volume, `/etc/stormblock/mounts` (#262).

  For one-off debugging, edit the command line at the stormuefi prompt.
- **Data pallets as PVCs: no (#356).** A PVC is a CoW clone of a sealed blank
  of its size class, on the data slab (`pvc-ext4j-<MiB>m`); writable data
  lives in the data half, which installs keep (#311). §2.5's `data`, `vendor`
  and `user` kinds name partitions, not writable containers.
- **A kdump target: not until stormcos runs kdump (2C, then 2A).** Nothing on
  stormcos loads a capture kernel or sets `crashkernel=`, so a dump target
  would be space nothing writes. When stormcos turns kdump on, the target is
  a thin `kdump` volume in the data half, made at boot-local the way
  `system-data` is, sized from RAM (RAM + 10 %), on the other drive when
  there is one, and only when the release asks for it. It is never a
  writable pallet kind.

## 3. Multi-pallet: several on one drive

A drive holds as many pallets as fit, and it normally holds more than one — an
upgrade is a *new* partition beside the running one, so any drive that has ever
been upgraded carries at least two.

- **Allocation comes out of measured free runs.** `Gpt::free_runs` walks the
  existing partitions in disk order and returns the gaps; `Gpt::allocate` takes
  the first gap big enough, 1 MiB aligned. A freed run is reused.
- **Aliasing is refused, not documented.** `Gpt::insert` rejects any range that
  touches an existing partition. Firmware does not publish a handle for an
  overlapping entry and the failure is the firmware's, so it is not portable
  even where it appears to work.
- **Both GPT copies are written on every mutation**, so a header lost to a bad
  block is recoverable from the other end of the disk. `Gpt::read` prefers the
  primary and falls back to the backup, reporting which it used.
- **Sizing.** A pallet is laid into a partition that may be larger than it
  needs; `size_bytes` sets that, and sparse costs nothing to a consumer that
  only does block reads. `used_bytes` is what is actually occupied, and it is
  what a copy transfers.

A single drive with a boot ladder and an app pallet:

```
LBA 34         GPT entries end
2048           pallet stormcos-boot v3   pri=15 tries=3           (the upgrade)
12288          pallet stormcos-boot v2   pri=14 successful=1      (the fallback)
22528          pallet kube v7            pri=1                    (not in that race)
...            slab / everything mutable
```

## 4. Multi-drive: several drives, one node

Nothing is configured. Drives are opened and closed at runtime through
`POST /api/v1/drives` and `DELETE /api/v1/drives/{id}` (v9.10.0) — a disk that
turns up after the process did must not cost a restart, because restarting
takes down every volume the node is serving. A drive carrying a slab is refused
for closing, by asking the slab registry whether any slab's device *is* that
device, unless `?force=true` is passed.

`PalletStore` is handed drives and finds what is on them
by reading each GPT and each superblock. That is the only arrangement that
survives the cases that matter — a disk moved between nodes, a pallet copied
onto a spare, an image assembled elsewhere and written whole. A configured list
would have to be right about all of them.

- A **file is a drive**: same GPT, same partitions, same code. That is what makes
  an image built on a workstation and a disk in a node the same object.
- **Identity is the partition GUID**, which is stable across a byte-for-byte
  copy — so a pallet keeps its name when it moves to another drive.
- A drive with no usable GPT is **skipped, not fatal**: a node's other drives
  are not its business.
- **Selection spans drives.** The ladder is per kind across every drive, not per
  disk.
- **A pallet can be on several drives at once** (#56): `copies` on publish
  (`POST /api/v1/pallets`; the CLI's `pallet publish` has no such flag)
  puts the same name and version on N drives, each leg a complete candidate.
  The ladder sees N candidates and firmware's own boot order is the
  failover; `status` groups them, `resync` refills a lost one. A copy is at
  priority 0 until it has verified, and a new leg is unproven (§2.8).

## 5. Two libraries, on purpose

### 5.1 Read-only — `pallet::select`

The surface a boot-time consumer holds: stormuefi in firmware, an initramfs, a
recovery shell. The policy is **pure functions over plain data** — no I/O, no
device, no async, nothing borrowed from the writer — so the same rule can be
lifted into a `no_std` consumer rather than reimplemented and left to drift.

```rust
pub struct Candidate { id, kind, version, attributes, readable }

order(&[Candidate], kind)            -> Vec<Candidate>   // priority desc, then version desc
select(&[Candidate], kind)           -> Option<Candidate>
fallback_after(&[Candidate], id, kind) -> Option<Candidate>
chain(&[Candidate], kind)            -> Vec<Candidate>   // the whole fallback order
```

The rule, verbatim from the spec:

```text
candidates = pallets with priority > 0, ordered by (priority desc, version desc)
for p in candidates:
    if p.successful == 0 and p.tries_left == 0: skip
    if not verify(p): continue          # fall back
    use p
```

`PalletBrowser` feeds those from real drives and **cannot write** — there is no
mutating method on it, by construction rather than by discipline:

| Call | Answers |
|---|---|
| `list()` / `list_drive(i)` | every pallet, everywhere / on one drive |
| `select(kind)` | the one a consumer would use right now |
| `fallback_after(id, kind)` | what to use instead if that one is bad |
| `chain(kind)` | the whole order it would be walked in |
| `open(loc)` / `view(loc)` | the manifest / a byte window, no content read |
| `verify(id)` | manifest, then every member against the manifest's digest |
| `select_verified(kind)` | walk the chain, return the first that passes and why each earlier one was rejected |

A read-only consumer *decides*; it does not record. Firmware falls back by
simply trying the next one. The running system makes a decision stick with
`PalletManager::activate`.

### 5.2 Full — `pallet::PalletManager`

| Call | Does |
|---|---|
| `init_gpt(drive, force)` | write a fresh GPT so a drive can carry pallets |
| `list()` / `get(id)` / `status(kind)` | what is here; what is active, available, failed and why |
| `publish(PublishSpec)` | lay new sealed content beside what is running, verify it where it landed, optionally activate |
| `recompose(id, RecomposeSpec)` | republish as a new version with members added or dropped |
| `verify(id)` | full check in spec order, per-member verdicts |
| `activate(id)` | attribute write: target to top priority, competitors renumbered below |
| `mark_successful(id)` | confirmed good; stops spending tries |
| `rollback(kind)` | take the active one out of the running, select the next down |
| `set_read_only(id, v, force)` / `set_sealed(id, v)` | GPT attribute **and** superblock mirror |
| `copy_pallet(id, drive)` / `move_pallet(id, drive)` | between drives, verified at the destination |
| `copy_member` / `move_member` / `member_spec` | move a container, a kernel, anything, between pallets |
| `adopt_whole_drive(from, to)` | migrate a pre-subdivision whole-drive pallet |
| `convert_drive(from, to, ConvertOptions)` | a whole drive onto another: copy, verify, remove, optionally reinitialise the source (§7) |
| `delete(id, force)` / `prune(name, keep)` | remove entries, keeping N-1 |

Two invariants shape all of it:

- **Nothing in use is ever rewritten.** Publishing allocates a new partition.
  Recomposing publishes a new *version*. Fallback works by construction.
- **Activation is an attribute write.** No content moves, and there is no window
  where the node has nothing to boot.

## 6. Recipes

**Publish an upgrade and select it**

```bash
stormblock pallet --drive /dev/nvme0n1 publish \
  --name stormcos-boot --kind boot --label 6.12.0-200.fc41 \
  --member kernel:kernel:kernel:/build/vmlinuz \
  --member initramfs:initramfs:initramfs:/build/initramfs.img \
  --member cmdline:cmdline:bootconfig:/build/cmdline \
  --activate
```

The publish verifies before it returns, so a bad build fails here rather than at
the next boot.

**Confirm it after it boots, or roll back**

```bash
stormblock pallet --drive /dev/nvme0n1 successful <id>
stormblock pallet --drive /dev/nvme0n1 rollback --kind boot
```

Rollback restores nothing. It selects the previous pallet, whose content was
never overwritten.

**See what would boot, and what would happen next**

```bash
stormblock pallet --drive /dev/nvme0n1 status --kind boot
stormblock pallet --drive /dev/nvme0n1 chain  --kind boot
stormblock pallet --drive /dev/nvme0n1 verify all
```

**Move a whole pallet to another drive**

```bash
stormblock pallet --drive /dev/nvme0n1 --drive /dev/nvme1n1 move <id> --to /dev/nvme1n1
```

Copy, verify at the destination, adopt the source's identity, drop the source —
in that order, so no interruption leaves two disks claiming to be the same
pallet.

**A boot pallet is refused** (#57) unless `--force` (`"force": true` on
`POST /api/v1/pallets/{id}/move`). The ESP it is paired with is not a pallet
and stays behind, so the move can leave a machine that does not come back.
Copy it instead, onto a drive with an ESP of its own: each drive then boots
on its own, and firmware's boot order is the failover. `convert` (§7) empties
a whole drive and moves boot pallets too.

**Move one member between pallets**

```bash
stormblock pallet --drive /dev/nvme0n1 move-member <src-id> etcd --into <dst-id>
```

Both sides come back as *new versions*: the member cannot be added to a sealed
pallet in place, which is the point of sealing. The originals stay until pruned.

**Retention**

```bash
stormblock pallet --drive /dev/nvme0n1 prune stormcos-boot --keep 3
```

`keep` is floored at 2 whatever is asked — the active pallet and the one
fallback depends on. Refcounting is pallet-aware in exactly this sense: an older
pallet still pins its members.

## 7. Converting a drive

One call for the operation a drive replacement actually is: **everything on the
source becomes partitioned pallets on the destination.**

```bash
stormblock pallet --drive old.img --drive /dev/nvme1n1 \
  convert --from old.img --to /dev/nvme1n1 --reinit-source
```

It covers both shapes a source can be in, without the caller having to know
which it is looking at:

- a **whole-drive pallet** from before drives were subdivided, which cannot be
  partitioned in place because the table wants the bytes its superblock is in;
- an **already-partitioned drive** carrying several pallets — evacuation, the
  same thing you do to a disk you are about to pull.

What it guarantees:

- **Copy, verify, then remove.** Nothing leaves the source until its copy has
  been read back at the destination and checked against the manifest's digests.
- **Identities survive.** A partitioned source's pallets keep their partition
  GUIDs, so every reference to them still resolves. (A whole-drive pallet has no
  real GUID to keep — its identity is derived from the device path — so it
  arrives with a fresh one.)
- **A pallet that will not parse is skipped and reported**, never copied:
  copying it would only spread the damage.
- **`--reinit-source` is refused while anything failed**, because that is
  exactly the case where the source is still the only copy of it. Without it,
  a converted whole-drive source still holds its pallet — there is no GPT entry
  to remove — and the report says so rather than leaving you to notice.
- The destination gets a GPT written if it has none; an existing table is never
  overwritten.

`--keep-source` copies instead of moving, for seeding a second drive rather than
emptying the first.

## 8. Migrating from whole-drive pallets

The earlier arrangement put one pallet on a whole device: superblock at byte
zero, no partition table. Such a device is still **discovered**
(`PalletLocation::is_whole_drive()`), with its sealed and read-only bits read
from the superblock mirror, because a pallet nobody can find is the same as a
pallet that is gone.

It can be read, verified and its flags changed. It **cannot** take part in the
priority ladder — there is no GPT entry to carry priority, tries or the
successful bit — and it is left out when activation renumbers.

Subdividing its own drive in place is refused: the table wants the very bytes
the superblock is in. The migration is a copy.

```bash
stormblock pallet --drive old.img --drive /dev/nvme0n1 adopt --from old.img --to /dev/nvme0n1
stormblock pallet --drive old.img init-gpt old.img --force   # now it can carry many
```

`adopt` is the single-pallet primitive; `convert` (§7) is the same move with the
reinitialisation, the reporting and the refusals around it, and is what you
usually want.

## 9. REST

Base `/api/v1/pallets`. The store is rebuilt from the node's open drives on
every request rather than cached, so nothing here can disagree with the disk.

The reads — list, `status`, `chain`, `/{id}`, `/{id}/verify` — also see the
disks the engine's slabs were opened from (#314). On a node's engine
(`adopt-ublk`) that is the local disk, or on a network-booted node the
claimed clone's `nvme-tcp://` namespace, so the node can list and verify the
boot pallet it booted (`stormuefi.pallet=` on its command line); such a
pallet's `drive` is that path or URI. Every other verb sees the drives only, but for marking (#552: `successful` also
reaches a boot disk on this machine, not a network boot's clone): a pallet on a
boot disk is never activated, moved or deleted here
(404), since a boot clone is shared with the appliance's lineage.

| Method | Path | |
|---|---|---|
| GET | `/` `?kind=` | list every pallet on every drive |
| GET | `/status` `?kind=` | active, available, failed with reasons |
| GET | `/chain` `?kind=` | the order a consumer would try |
| GET | `/{id}` | one pallet and its members |
| POST | `/` | publish (members from a volume, a file, or inline base64) |
| POST | `/{id}/verify` | full check, per-member verdicts |
| POST | `/{id}/activate` · `/{id}/successful` · `/rollback` `?kind=` | selection |
| GET · PUT | `/mirrors` | the mirror policy: pallet name → copies |
| POST | `/resync` | put every mirrored pallet on the drives it should be on |
| POST | `/{id}/read-only` · `/{id}/sealed` | `{"value":bool,"force":bool}` |
| POST | `/{id}/copy` · `/{id}/move` | `{"drive":"<path or index>"}` |
| POST | `/{id}/recompose` | add/remove members as a new version |
| POST | `/{id}/members/{name}/copy` · `/move` | `{"into":"<pallet id>"}` |
| DELETE | `/{id}` `?force=` | remove the GPT entry |
| POST | `/convert` | `{"from","to","keep_source","reinit_source"}` — a whole drive onto another |
| POST | `/prune` · `/gpt` · `/adopt` | retention, init a table, migrate a whole-drive pallet |

A member sourced as `{"source":"volume","volume_id":"…"}` is read straight out
of the GEM — the golden a pallet ships is a sealed clone, published by being
read out of the engine with nothing staged in between.

## 10. One reader, two targets

`crates/pallet-format` exists because one on-disk format with two consumers is
exactly the shape that produces two hand-maintained readers which must stay
bit-compatible forever — and whose drift fails as *the node does not boot*.

**The shared crate is a browser, not a format library.** It decodes: superblock,
member and extent tables; `crc32` and the three CRCs; the extent remap; kinds
and attributes; manifest and member digest verification. Navigate, verify,
resolve. Nothing that mutates.

**Everything else stays in stormblock**: publish, write, allocate, activate,
renumber, migrate, copy, move, convert, retention. None of it is duplicated, and
none of it leaks into a crate firmware links.

Three consequences worth stating:

- **The frozen surface is the minimum.** Only "how to read a pallet" must never
  drift. Emission has exactly one implementation, so there is nothing to keep in
  sync on the write side.
- **A read-only crate cannot grow a write path by accident**, which matters more
  than the convenience of sharing emission helpers, because the code that runs
  before the kernel — before Secure Boot hands off, before a shell exists —
  should be small enough to read in one sitting.
- **Offsets have one definition.** `pallet_format::layout` names every field's
  position, and stormblock's writer lays bytes down at those offsets rather than
  re-declaring them.

```toml
# In a firmware consumer:
stormblock-pallet-format = { git = "https://github.com/glennswest/stormblock", default-features = false, features = ["verify"] }
```

```rust
let pallet = Pallet::parse(&partition_head)?;   // superblock + both tables
pallet.verify_manifest()?;                      // the signed quantity
let kernel = pallet.find_role("kernel")?;
pallet.verify_member(&kernel, &reader, &mut scratch)?;   // content, through the extent map
let m = pallet.map(&kernel, offset)?;           // where to read next
```

`BlockReader` is the only thing the caller supplies, and it reads
partition-relative blocks in the pallet's own `block_size` — which stormblock
writes equal to the media's sector size, so on a real device the two coincide
and there is no unit to convert (§2.4).

The crate is tested against **hand-built bytes**, not against our own writer: a
decoder tested only by its own encoder proves nothing about either. Its CRC is
checked against the value every other implementation produces, and
`tests/integration_pallet.rs` reads engine-written pallets back through this
path — synchronous, scratch buffer, `BlockReader` — including refusing a
tampered one.

## 11. What is guaranteed, and what is not yet

A pallet need not be *written* to be on a disk: [docs/composed-disks.md](composed-disks.md)
composes one as a sealed volume whose members are shared slab extents, and a
disk as a chain of such volumes under a GPT that is itself a golden.

Guaranteed, and asserted by tests:

- The layout is pinned **by offset**, not by round-tripping through our own
  reader — a reader that runs in firmware cannot be updated in lockstep.
- The manifest digest covers the combination: different content, or the same
  members in a different order, is a different manifest.
- A torn publish leaves a partition that fails its own CRC and is reported
  unreadable, never a manifest describing content that is not there.
- A tampered upgrade is refused and the previous pallet is selected.
- Activation writes no content, on any pallet.
- A move preserves identity and verifies at the destination before the source
  goes, and a whole-drive conversion never wipes a source that is still the only
  copy of something.
- The GPT is standard: validated against `fdisk` and byte-by-byte, not only
  against this code.

Not done here:

- **Signing.** The format reserves the signed quantity; key handling is undecided.
- **Per-leg physical offsets** (#51 item 3): moot for a *pallet* mirror,
  where each leg is a complete partition (see `docs/redundancy.md`, "Pallet-
  level mirror"). For a *volume* (mirrored or parity) they are reported by
  `GET /api/v1/volumes/{id}/legs` (#176): each extent's legs with the drive
  and the slot's byte offset on it, a parity stripe's P and Q apart. Nothing
  records them on the drives: a reader needs the engine's answer.
- Multi-extent (sparse) members: the reader handles them, the writer emits one
  extent per member.
