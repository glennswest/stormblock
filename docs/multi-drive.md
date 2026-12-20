# Multi-drive: pools, placement and failure domains

**Status:** design (#142, 2026-09-25). Written against what the engine does
today — proved by `tests/integration_multidrive.rs` — and split into work.
Companion to [redundancy.md](redundancy.md), which specifies per-volume
redundancy (the earlier placement note is [history](history/data-placement.md)).

The owner's frame:

> "we need to figure out multi-drive soon."
>
> Redundancy is **per volume** — members of a volume on different drives —
> **never a RAID across drives**. The multi-drive design places volume members
> by failure domain (drive < shelf of 160 < rack) and rebuilds per volume
> (#146).

**Reversed for shelves (owner, 2026-10-02, #252):** a shelf is divided into
drive-level RAID sets with hot spares, and volumes are allocated onto the
sets — [raid-sets.md](raid-sets.md).

And the scale it has to hold: 160-drive shelves of 256 TB, stacked per rack
(stormcos#93), on a fleet of mixed hardware where most nodes today have one
or two drives.

---

## 1. The model

```
node
 ├─ drive  (identity: serial / WWN — #136; where: shelf, bay, hba — stormdrive)
 │   └─ slab   one per role the drive serves (data; + system on the system drive)
 ├─ drive
 │   └─ slab
 └─ …
pool  = every slab of one role and tier on the node   (implicit, not a thing you make)
volume = extents; each extent has N legs (mirror) or a stripe (parity);
         every leg of an extent on a distinct domain at the volume's rung
```

* **A drive is the unit of hardware.** It is known by the identity stormdrive
  uses: serial, then WWN (#136), never its device name or an offset.
  Every slab on it takes that identity as its `drive=` rung, so **one disk is
  one failure domain** however it is partitioned.
* **A slab is the unit of storage.** A drive carries one slab per role (the
  system drive: a system slab and a data slab; every other drive: a data
  slab). A slab is a flat array of slots (1 MiB by default).
* **A pool is implicit:** every slab of one *role* (system / data) and *tier*
  (hot, warm, cool, cold) on the node. There is no "create pool" step and no
  named pool. Adding a drive's slab grows its pool, and draining one shrinks
  it. What an operator asks of a pool is capacity, pressure and tier. That is
  `GET /api/v1/slabs/pool` (a total and a per-tier breakdown) and `/metrics`.
* **No RAID across drives — except a shelf's RAID sets (#252).** For the
  single-node pool of a few drives this stands: a volume is protected by
  where its own members are. At shelf scale the owner reversed it
  (2026-10-02): per-volume parity costs every clone's first write into a
  stripe a full-stripe read and new P/Q, so a shelf (a DS2246, a row of 16) is
  divided into drive-level **RAID sets with hot spares**, each its own
  failure domain (`shelf=…/set=…`), and volumes are allocated onto the sets'
  slabs like onto drives. See [raid-sets.md](raid-sets.md). The drive-level
  `RaidArray` also still serves whole-device legs (a remote RAID-1 over
  NVMe/TCP).

### An array as one consumer's storage (#150)

The one place a drive-level array *is* how a volume is protected: a
distributed volume (stormstorage) builds a RAID1 on a head across NVMe-TCP
legs, and its consumers attach a thin volume carved on that array.

```
POST /api/v1/arrays   {"level":"Raid1","drive_uuids":[a,b]}            → dedicated by default
POST /api/v1/volumes  {"name":"dist-vol","size":"1T","array_id":<array>}  → pinned to the array
POST /v1/volumes      {"name":…,"size_bytes":…,"replica_tier":{"slaves":0},"placement":{"array_id":<array>}}
POST /v1/volumes/{id}/attach {"node":<master>,"mode":"read_write","transport":"nvme_tcp"}  → nvme_tcp {nqn, addresses, nsid}
GET  /api/v1/arrays/{id}   → "slab": {id, dedicated, role, total/free, self_describing}, "volumes": [{id, name, pinned}]
DELETE /api/v1/arrays/{id} → 409 while any volume is on it; otherwise removes the array and its slab
```

- **Dedicated** (the default; `"dedicated": false` joins the general pool
  as before): the array's slab is in the data role, it takes allocations only
  for volumes pinned to it, and nothing else on the head lands there. That is
  every general placement, a drain's destination, rebalance, retier and chunk
  allocation. The flag is bit 0 of the slab header's `flags` byte, so it
  survives a restart and a new head adopting the slab. An older engine reads
  the byte as zero and treats the slab as ordinary.
- **Pinned**: every extent of the volume on the array's slab, and nowhere
  else. A full array refuses the write rather than spilling onto the pool.
  A clone of a pinned volume is pinned too, so its copy-on-writes stay with
  the slots it shares. The array is the redundancy, so `redundancy` must be
  `none`. The pin is persisted as the volume record's `array_id`.
- **Self-describing**: a dedicated slab has its own metadata region and
  carries the records of the volumes pinned to it, with the array it is. A
  head that reassembles the same members and adopts the slab gets the volumes
  back still pinned, and the slab still dedicated.
- **Attach for a remote initiator** names its transport. A leg, or a
  consumer volume, is attached with `node` set to the master (a read-write
  attach is gated on it), and on a single-node engine the master is the
  engine itself. From there the engine's own choice is a local ublk device,
  which a RAID head on another machine cannot open. `"transport": "nvme_tcp"`
  skips that offer and returns the NVMe-oF coordinates. When there are none,
  because no NVMe-oF target is running or the volume is not backed here, the
  answer is a 409 that says which, and nothing is recorded (#149).
- **Delete** refuses while a volume is pinned to the array or has a leg on
  its slab, and only then. Before #150 it refused while any volume existed on
  the node, and when it did go through it left the slab registered.

## 2. Placement

### What happens today (proved)

| volume | how each new extent is placed |
|---|---|
| `redundancy: none` (`placement: affine`, the default, #153) | the slab its extents are already on, while it has room; the first extent, and a spill once that slab is full, to the **most-free** slab of its role, preferring its tier. **16 extents on one drive** of four. |
| `redundancy: none`, `placement: spread` | each extent on the **most-free** slab of its role: a scratch volume that wants the pool's bandwidth and knows it is lost with any of its drives |
| `mirror:N[@rung]` | each leg on the most-free slab whose domain differs, at the volume's rung, from the extent's other legs; refused (`InsufficientDomains`) at create when the node cannot promise N distinct domains |
| `raid5:D+1`, `raid6:D+2` | data legs and P/Q legs likewise, every member of a stripe on its own domain |

A volume's placement is visible per slab and per drive (`placement` on
`GET /api/v1/volumes/{id}`, #136, and `?placement=true` on the list); the
console's stormblock plugin reads it for its Volumes view (stormconsole#29,
closed).
Volume listing and placement GETs use the latest complete in-memory table.
Successful API mutations wait for their requested table publication before
answering; concurrent mutations arriving during a refresh cause another
publication pass. The request's metadata persist precedes publication.
Readers do not take the volume-manager or extent-map lock. Sealing flushes
data and writes the sealed record after releasing the volume manager.

### Failure domains

A slab's domain is a chain, widest first:

```
site / building / room / row / rack / node / hba / shelf / bay / drive
```

* `drive=` comes from the drive's own identity (#136). Two slabs on one drive
  share it.
* `shelf`, `bay` and `hba` come from **stormdrive**, which registers each drive
  as `POST /api/v1/drives {path, labels}` and relabels it as it learns more
  (`PUT …/labels`). Every slab on the drive follows.
* `rack`, `row`, `room` and `site` come from the node's `[management].topology`.
* A volume's policy names the rung its members are kept apart at:
  `mirror:2@shelf`, `raid6:8+2@rack`. The default is `drive`.

**The rule is a hard boundary.** Two legs of one extent never share a domain
at the volume's rung — on create, on every write that allocates, on resync,
and (fixed with this design) **when a drain moves a leg**. The drain kept legs
apart only at `drive`, so a `mirror:2@shelf` leg drained off a failed drive
could land beside its sibling in the other shelf. The multi-drive test found
it: the volume read *healthy* with both copies of an extent in shelf B.
`drain` now moves with the volume's own rung and never moves a leg into a slab
of the other role (#88).

### How claims spread — decided (#153)

The two kinds of volume want opposite things:

* **A redundant volume spreads.** Its extents are on many drives, so when one
  drive fails, the volumes with a member there are many, each missing a
  little, and **each rebuilds onto different drives in parallel**. That is the
  whole point at 160 drives a shelf (#146).
* **A non-redundant volume keeps drive affinity** (owner decision 1, option C,
  2026-10-13). Spreading it over every drive in the pool made it lost when
  **any** of them failed: on a 4-drive node, four times the loss rate of
  keeping it on one drive, for bandwidth nobody asked for. A `none` volume's
  extents go to the slab its extents are on while that slab has room, and
  spill to the next most-free one only when it is full (and stay there). At a
  restart the affinity is the slab most of the volume is on. A volume that
  wants bandwidth over safety asks for it on create: `"placement": "spread"`.
  The layout is kept with the volume (a format-2 header carries `spread`) and
  inherited by its clones, and volume responses say `layout`.
* **Moves keep it whole.** The rebalance (#154) leaves an affine volume where
  it is (it is moved whole or not at all, and is counted in the plan's
  `left`). A drain moves its extents onto one destination while that has
  room, not by most-free one at a time.

## 3. Policy: what a claim asks for

A claim's placement is the volume's policy, and it should come from the
StorageClass. On stormcos a claim of class `stormblock` is served by the
**built-in PVC driver**: the kubelet (rustkube-node) rounds it up to a size
class, CoW-clones the sealed blank of that class (`pvc-ext4j-<MiB>m`) through
`/api/v1/fstemplates/{id}/clone`, and attaches it over ublk — no mkfs, no copy,
no CSI. CSI (stormblock-csi, `/v1`) exists only for third-party drivers.
**The engine's side is built (#151):**

* `POST /v1/volumes` takes `redundancy`, `spread` and `tier`. So do
  `POST /api/v1/volumes` (plus `tier`) and `POST /api/v1/fstemplates`
  (`redundancy`, `spread`). The spelling is the same everywhere: `spread` is
  the `@rung` of `redundancy`, and naming two different rungs is a 400.
* A policy the node cannot place on distinct domains is refused the same way
  on both: 409 (`/v1` code `conflict`), nothing created.
* `tier` is a preference with every other tier as fallback, never a refusal.
  It is kept with the volume (in the format-2 header, after the origin; older
  readers skip it), across a restart, and by every clone.
* A clone (a blank's claim, a `/v1` create with a `source`) takes its
  source's policy and tier. A `/v1` create that names another for a clone is
  refused (409), not quietly given the source's.
* A size-class blank minted with a policy hands it to every claim cloned from
  it.

**The drivers' side** is not built yet:
* rustkube-node (#71) still mints blanks with no redundancy, so every
  built-in PVC is `none` until it does.
* stormblock-csi (#21) still sends no policy on `/v1` create.
* `encrypted: true` is refused (422 `unsupported`, #232): nothing encrypts.

**Proposed parameters** (the built-in driver's, with the same names offered
to stormblock-csi):

| parameter | values | default |
|---|---|---|
| `redundancy` | `none`, `mirror`, `mirror:3`, `raid5:D+1`, `raid6:D+2` | proposed `none` (see below) |
| `spread` | `drive`, `shelf`, `rack`, … (any rung) | `drive` |
| `tier` | `hot`, `warm`, `cool`, `cold` | `hot` |

For the built-in driver, a size-class blank is per `(size, fs, redundancy,
spread)`, named for all four (`pvc-ext4j-1048576m-mirror2-shelf`), and a claim
clones the blank for its class and policy, so it inherits the policy with no
second step.

*(Owner decision 2: the default for a claim that names no policy: `none` as
today, or `mirror` on a node that can hold two drives' worth.)*

## 4. A drive's life

| event | today | wanted |
|---|---|---|
| **added** | `POST /api/v1/drives` opens and labels it, and reads what it holds (#154). **Ours** (it carries our slab format): adopted at once with its volumes, never reformatted. **Blank** (first and last MiB zeros) or **foreign** (a partition table, a filesystem, a RAID member, named): reported as an offer (`offer`, and `confirm`, the word a format needs), and **never formatted on its own**. A person formats it: `POST /api/v1/drives/{id}/format {confirm: <its serial, else its path>, role?}` (destructive; one drive at a time; a data slab by default); without `confirm` the answer is 412 and names the drive, what formatting erases, and that a power cut while it formats leaves the drive unusable. Boot adopts the slabs it finds. | Owner's decision 3 (2026-10-13): **no automatic format, ever** — "we may be doing a test, and a power off could destroy a drive". The rebalance onto a new drive is the operator's too (below). |
| **drained** | `POST /api/v1/drives/{id}/drain`: quarantine, then move every leg off, one extent at a time, with I/O flowing. Ends `empty`, `stuck` or `cancelled`. Now respects each volume's rung and role. | Rate-limited against live I/O. A drive is **removed** only when it is `empty` (`DELETE /api/v1/drives/{id}`). |
| **failing / failed** | `POST /api/v1/drives/{id}/health` (from stormdrive): quarantine, and every redundant volume with a leg there stops trusting it (degraded). **Rebuilt automatically (#146):** the volumes with a member on the drive, most endangered first (`margin`), several at once and several extents of each at once, onto drives of their own choosing, under one node-wide byte budget; `/api/v1/rebuilds` shows and steers it. `failed` then drains what has no redundancy. | Scrub (#160); erasure coding wider than P+Q (#159). |
| **gone** (pulled, not answering) | reported `missing`: as failed | as failed |

The test drives all of the "today" column: four drives in two shelves; a
failed drive is quarantined, the mirror reads degraded, the drain empties the
drive, a resync makes the mirror healthy with one leg per shelf, both volumes
read back unchanged, and a fifth drive in a third shelf grows the pool and
makes `mirror:3@shelf` placeable.

### Rebalance

`POST /api/v1/slabs/rebalance` (a dry run unless `"dry_run": false`) plans a
pool's moves. It copies each volume's extent map under a separate read guard,
captures the slabs' planning fields and published volume policies, and walks
those copies without the manager or global read guards. The plan is read-only:
per pool (role and slot size), from
slabs above the mean fill to slabs below their share, never onto a dedicated
or quarantined slab, keeping each volume's legs apart at its rung (and two legs
of one extent never planned onto one slab). Parity volumes' extents stay. The
moves then run in the background, each holding only its slot's fence, yielding
to live I/O, with `max_bytes_per_sec`; `GET` reports and `DELETE` stops. The
drain's copies hold only the fence too (they held the map and the registry for
each, #269's shape), and it yields to live I/O. Whether a pass runs by itself
after a drive is added: no, decided with decision 3 (#154): an operator runs it
once the drive is formatted (`POST /api/v1/slabs/rebalance`, a dry run first).

### Moving one volume onto a named drive, slab or array (#426)

For stormvm#29 ("move disk D of VM V onto drive X", onto the NetApp shelf,
off a drive SMART flags), with the VM running and its ublk device kept:

```text
POST   /api/v1/volumes/{id}/move  {"to": {"drive": "<path|id|serial|wwn>"}}
                                  {"to": {"slab": "<id>"}} | {"to": {"array": "<id>"}}
                                  {"except": {"drive": "/dev/sdc"}}       # "off sdc"
                                  {"to": {…}, "except": {…}}
GET    /api/v1/volumes/{id}/move  {"move": {state, to_move, moved, failed, remaining,
                                           reason, errors, started_at, finished_at}, "target"}
DELETE /api/v1/volumes/{id}/move  cancel (what moved stays); ?release=true also clears the target
```

The request sets the volume's **placement target** first, then moves every leg
(data and parity) outside it, one at a time as a drain moves one: the
destination chosen inside the target, of the leg's role and slot size, off the
domains of the extent's other legs at the volume's rung; the copy made with
only the slot's fence held; every map naming the slot rewritten (an extent the
volume shares with its golden moves for every holder); the source freed after
the map that stopped naming it is durable; live I/O first between moves.
`state` ends `done` (nothing outside), `failed` (`reason`, and `errors` per
leg; a leg on a slab the volume has stopped trusting is not copied: resync
it), or `cancelled`. `GET /api/v1/volumes/{id}` carries `target` and `move`.
One move a volume: a request while one is under way is 409, refused before
it resolves or sets anything, so of requests sent at once exactly one is the
move (#719).

The target **stays** after the move, so the guest's later writes and
copy-on-writes keep to it and the move does not undo itself (an affine
volume, #153, keeps to one slab of it). It is a hard boundary, as a pin is
(#150): a volume whose target is full is refused space (ENOSPC), never spilled
back where it was moved from. The rebalance leaves a targeted volume where it
is, and `POST …/tier` is refused (409) while a target stands. The same target
is accepted at creation, `POST /api/v1/volumes {…, "target": {"to": …}}`, and
on `/v1` as stormstorage#106 sends it, `POST /v1/volumes {…, "replica_tier":
{"slaves": 0}, "placement": {"slab_id": <slab>}}` or `"placement": {"drive":
<serial|wwn|path|id>}` (a leg made on a named slab or drive of this node): 404
for no such slab or drive, 409 when it cannot hold the volume or has less room
free than its size, 400 combined with `array_id`, a `source`, `tier` or a
`master_node` that is not this node, and 400 for any other `placement` key (an
engine never ignores a placement it does not know). A target the volume cannot
have is no volume. Refused with 409: a volume pinned to an array (it *is*
that storage), a slab dedicated to its array's pinned volumes (#150: create
the volume there with `array_id`), a target with no slab of the volume's role
and extent size, and a redundant volume moved onto fewer domains at its rung
than it keeps copies (a `mirror:2` cannot go onto one drive; it can go off
one). Kept in `<data_dir>/placement_targets.json`, restored at start; the
volume records do not carry it, so an older engine reads the same slabs and
places the volume as it always did. Not moved by it: a drain or a flow-over
chooses its own destinations.

## 5. Capacity and overcommit

**Status: built (#152, owner: the master's A with C's switch).**

Thin volumes promise more than the pool holds. That is their purpose; what
bounds it is the pool's **promisable** capacity.

* **Per drive:** overcommit off, or a ratio from 1 to 16, set by stormdrive
  (stormdrive#13): `PUT /api/v1/drives/{path, URL-encoded}/overcommit
  {"enabled", "ratio", "drive": {"uuid", "wwn", "serial", "path"}}`. The
  engine keeps it (`<data_dir>/overcommit.json`) and matches it to slabs by
  WWN, else serial, else path, so it applies to any drive with slabs (the
  node's own disk too). `GET` on the same path reads it back.
* **Per pool:** a pool is a role (`system`, `data`); a dedicated array slab
  (#150) is its own pool (`array:<slab>`). *Promisable* = Σ over its slabs of
  capacity × the drive's ratio (× 1 when off). *Written* = its allocated
  slots. *Committed* = written + what each **unsealed** volume placed there
  can still take: the extents it does not hold alone (unwritten, or shared
  with a golden it may copy-on-write), times its redundancy overhead. Sealed
  volumes (goldens, blanks, snapshots) take nothing more, and a shared extent
  is written once, at its owner.
* **Per slab:** `committed_bytes` on `GET /api/v1/slabs` = what is written on
  it + its pool's unwritten promise in proportion to what it can promise
  (what stormdrive reads per drive).
* **Admission, when a claim binds** (`POST /api/v1/volumes`, with or without
  `from_template`, a volume clone, a template clone or claim, a `/v1`
  create): counted with the claim. **The system half never refuses**: it is
  laid by the install and thin by design; it is counted and reported. **The
  data half** (and a dedicated array) follows `[capacity] admission`
  (`$STORMBLOCK_ADMISSION`): `report`, the default, admits the claim and logs
  that `enforce` would refuse it; `enforce` takes the claim back and answers
  507 `insufficient_capacity` (`/v1`: `out_of_space`), naming the pool's
  numbers. Turning `enforce` on by default is the owner's call, once real
  nodes publish their numbers.
* Reported on `GET /api/v1/slabs/pool` (`capacity`: admission, and each
  pool's promisable, written, committed, free, headroom, enforced) and on
  `/metrics` (`stormblock_capacity_{promisable,committed,written,free}_bytes{pool}`,
  `stormblock_slab_committed_bytes{slab}`). rustkube-node publishes the
  headroom to the scheduler (rustkube-node#62).

## 6. What the console shows

**Status:** the console reads the engine's placement (`GET /api/v1/volumes?placement=true`, stormconsole#29, closed). What follows is what it should show; overcommit and headroom are served since #152 (§5).

* **Drives:** identity (serial, WWN, model), where it is (shelf, bay, hba),
  health, its slabs and how full each is, overcommit setting, and a drain in
  progress with its progress.
* **Pools:** per role and tier, total, written, committed, free, headroom
  under overcommit, and pressure.
* **Volumes:** where each lives (#136 `placement`): drives, shelves, legs per
  drive, health, and whether a rebuild is owed.

## 7. What is proved, what was fixed, what is next

**Proved** (`tests/integration_multidrive.rs`, over the HTTP API, four file
drives in two shelves): slabs name shelf and drive; a `none` volume spreads
across all four; `mirror:2@shelf` puts one leg of each extent in each shelf;
`mirror:3@shelf` is refused with two shelves; a failed drive is quarantined and
drained while a mirror reads degraded; a resync restores one leg per shelf,
healthy; data reads back unchanged; a fifth drive grows the pool and makes
three shelves available.

**Fixed with this design:** a drain now moves a leg with the volume's own
spread rung (it used `drive`, which broke `@shelf`), and a move never crosses
the system/data boundary.

**Needs a machine with several real drives** to prove on hardware; everything
above ran on files.

**Work** (issues filed from this document):

| | where |
|---|---|
| per-volume background rebuild: automatic on failure, parallel, prioritised, throttled — **done** ([redundancy.md](redundancy.md#rebuilding-after-a-failure-146)) | stormblock #146 |
| redundancy / spread / tier as StorageClass parameters, end to end — **engine done** (#151) | rustkube-node #71, stormblock-csi #21 |
| overcommit per drive → pool admission and headroom | stormblock #152, stormdrive #13, rustkube-node #62 |
| drive affinity for non-redundant volumes *(decision 1)* | stormblock #153 |
| a new drive: offered, formatted only by a person (`…/format` with `confirm`), adopted when it is ours; `POST /slabs/rebalance`; drain against live I/O — **done** *(decision 3: no automatic format)* | stormblock #154 |
| Drives and Pools pages | stormconsole #29 (#32, 160 drives, is closed) |
| drive-level RAID failure states — only for whole-device legs now | stormblock #69 |
| shelf RAID sets with hot spares, rebuild, scrub, reassembly — **done** ([raid-sets.md](raid-sets.md)) | stormblock #252, #168 |
| replicas on other servers (a different axis: across nodes) | rustkube-node #68 |

**Decisions for the owner:** (1) drive affinity for non-redundant volumes;
(2) the default policy for a claim that names none; (3) whether a new drive
joins the pool automatically.
