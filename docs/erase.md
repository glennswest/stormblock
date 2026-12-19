# Secure delete (#286)

When a volume is deleted, every slot it was the last user of is
**overwritten before it goes back to the free pool**. One pass of zeros is the
default. A delete may ask for more passes, but never fewer than the node's
default.

Before #286 a freed slot kept its bytes until a later tenant wrote over them.
No consumer could *read* them back: a slot's first write zero-fills the whole
slot (#171), and discard was best effort. But the bytes stayed on the media,
where anyone holding the drive could read them.

## What happens to a freed slot

1. **It is marked `Erasing`.** When a slot's last reference goes (a volume or
   clone deleted, a copy-on-write's old slot, a discard, a GC'd orphan, a
   drain's source) and its slab has an erase level, the slot is marked
   `Erasing` (state 3 in the slot table) instead of free.
   - Its entry is written at once. It keeps the volume the slot was allocated
     for, and stores the erase level in its share-count field.
   - It is not put in the free bitmap. Nothing can allocate it, share it,
     free it again, or map it.
   - GC, restore and `rebuild_from_slabs` all count it as nobody's.
2. **The eraser overwrites it.** The eraser is a background task, started by
   the daemon and by `adopt-ublk`. It takes the slot in a batch of up to 16 and,
   with no lock held:
   - writes each pass completely, with a device flush after each one;
   - for the DoD levels, reads the last pass back without a content cache and compares it; short writes or reads fail the erase, leaving the slot queued for retry;
   - discards the range afterwards, except on a spinning disk.
3. **It is freed the ordinary way.** Its free entry is written, and the slot
   becomes reusable once that entry is durable (#171). A batch's free entries
   are written together, one write per table page, with no slab or registry
   lock held (#521): nothing but the eraser changes a slot it took. Written
   one slot at a time under the registry's write lock, they held every
   listing, allocation and volume I/O for 1-2 s per batch on pvetest3.

**After a crash or a stop.** Opening a slab puts every `Erasing` entry back in
the queue, so an interrupted erase is finished, not skipped. An erased slot
whose free never became durable is erased again, which does no harm.

**Foreground I/O comes first.** When any volume was read or written since the
last slot, the eraser waits for as long as that slot took, up to 0.5 s. This is
the same rule the flow-over follows (#269).

**Space.** An `Erasing` slot counts as allocated until it is erased:
`free_slots` does not include it, and `/api/v1/slabs` reports `erasing_slots`.
A full slab only refills as fast as its erases finish.

**Discards cost writes.** A consumer's discard (`fstrim`, ublk `DISCARD`) that
frees whole slots now writes over them. That is a 1 MiB write per freed slot
at `once`, and seven at `dod7`.

## Levels

| level | passes | read back |
|---|---|---|
| `none` | none; freed and discarded as before #286 | — |
| `once` (default) | zeros | no |
| `dod3` | 0x00, 0xFF, random (DoD 5220.22-M E) | the last pass |
| `dod7` | 0x00, 0xFF, random, random, 0x00, 0xFF, random (DoD 5220.22-M ECE) | the last pass |

Where a level is set:

- **For the node:** `[erase] default` in the config file, `once` when unset.
  It applies to every local slab. A slab reached over a fabric is not erased
  (`nvme-tcp://`, `iscsi://`), because it is another engine's volume, such as
  the appliance's per-boot clone during a flow-over. Its own engine erases what
  it frees.
- **For one delete, the owner's rule (#313):** `?scrub=used` on
  `DELETE /api/v1/volumes/{id}` or `DELETE /serve/v1/volumes/{id}`. It means
  "overwrite only what is used, once": every slot whose last reference goes
  with this delete is overwritten at least `once`, discarded afterwards on
  flash, then freed. That holds even on a node whose default is `none`. The
  delete answers **200** with what it queued:
  `{"deleted": "<id>", "scrub": {"volume": "<id>", "level": "once", "slots": 3, "bytes": 3145728}}`.
  The volume's record in `GET /api/v1/erasures` (below) says when the slots
  are overwritten. Node reset (#312) and the registry's forge cleanup
  (stormblock-registry#70) delete this way. Without `scrub` a delete answers
  204 as before, and the node's default still applies. `/serve/v1` always
  answers JSON, and its body has `scrub` too.
- **For one delete, more passes:** `DELETE /api/v1/volumes/{id}?erase=dod3`. The higher of
  this and the node's default applies to every slot the delete frees.
  - Slots the volume still shares with another volume are not freed, so they
    are not erased. A clone's own copy-on-write slots are freed; its golden's
    slots are not.
  - Library callers use `VolumeManager::delete_volume_erasing`.
- **Not yet:** a level stored on the volume itself, or one per class. Today the
  level comes from the node and from the delete call.

## The audit record

Each volume whose freed slots were all erased gets one record. It is logged at
info, served by `GET /api/v1/erasures`, and kept in `<data_dir>/erasures.json`
(the last 1000 records). A record looks like this:

```json
{"volume":"…","level":"dod3","passes":3,"slots":3,"bytes":3145728,
 "verified":true,"discarded":true,"started":1759700000,"finished":1759700001,
 "duration_ms":412,"retries":0}
```

- `volume` is the volume the slots were **allocated for**. For a shared slot
  freed when its last sharer went, that is the volume that wrote it first.
- `retries` counts slots whose erase failed and went back in the queue. A slot
  that keeps failing stays `Erasing`: it is never handed out.

`GET /api/v1/erasures` also returns the node's `default` level,
`pending_slots`, and the volumes being erased right now (`running`: slots done
and slots left).

**Metrics:**

- `stormblock_erase_pending_slots`
- `stormblock_erased_slots_total{level}`
- `stormblock_erased_bytes_total`

## What an overwrite does not do on flash

On an SSD or NVMe drive, an overwrite goes to fresh cells, chosen by the flash
translation layer. The old cells keep their charge until the drive
garbage-collects them, and over-provisioned and retired blocks are never
addressable at all. Overwrite plus discard makes the data unreachable through
the drive's interface and makes recovery much harder. **It is not a complete
erase.**

Only two things are complete on flash:

- **The drive's own sanitize** (NVMe Sanitize / Format with Secure Erase, SAS
  SANITIZE). It works on a whole drive, so it is for retiring one.
  stormdrive's sanitize is that path.
- **A crypto-erase** (below).

On a spinning disk, one overwrite of an addressable sector is enough for any
practical recovery. Reallocated sectors are the exception, and only a sanitize
reaches those.

## A release erase: everything a node holds for its cluster (#291)

stormcluster#14's release (a node leaves its cluster and comes back as a new
SNO) is one call, `POST /api/v1/release {erase?, force?, dry_run?}`
(destructive). A running node cannot erase its own service data: `fastetcd-data`,
`stormcert-data` and the kubelet's are ublk devices mounted at boot, and the
engine never deletes what it serves (#267). So the call records a **ticket**
and the node reboots (decided on #291, 1B):

1. **Asked.** The answer is the plan (what is kept, laid again and erased)
   and the ticket, written into the data directory and captured to
   `stormblock-state` before the answer. Refused (409) on an engine with no
   state volume (`not_a_node`), while a flow-over is still moving
   (`flow_over_running`), and while a remote host has a volume it would erase
   attached (#292, `attached`, unless `force`). `dry_run` answers the plan
   only. `GET /api/v1/release` shows the ticket and the last report;
   `DELETE` cancels it. Health says `release: pending` meanwhile.
2. **Run.** At the next boot from the node's own disk, `boot-local` reads the
   ticket from `stormblock-state` and runs it after the slabs are open and
   before the root is resolved, so nothing is exported or mounted:
   - **kept:** every sealed golden of origin `release` (#349): the release's
     system images and PVC blanks; and `system-data`, the machine record;
   - **laid again:** every unsealed volume of origin `release` cloned from a
     kept golden (`fastetcd-data`, `stormcert-data`, `stormcos-state`,
     `stormblock-state`, …): deleted, then a fresh clone of its golden with a
     new filesystem identity, as an install lays it, with no image copy;
   - **erased:** everything else: claims, VM disks, the node's goldens
     (customer images), unmarked volumes;
   - **the node's declaration** is carried into the fresh `stormcos-state`:
     `/config/stormcos.toml` with only its `[node]` and `[network]` tables
     (the role, `[cluster]`, is not carried), `install-node.toml`,
     `install-config.yaml` and `ssh/authorized_keys`. It is saved in the
     ticket before anything is deleted, with the plan of what is laid again
     from which golden (#716);
   - **a step that fails stops the boot** (#716): a delete, a volume laid
     again, the declaration's write or a persist that does not go as planned
     is an error before `stormblock-state` is touched. The ticket stays
     pending, the boot stops with the steps named, and the next boot runs
     the ticket again.
3. **Overwritten.** Every slot a deleted volume frees is `Erasing` at least
   at the ticket's level (`once` by default, never less), and the
   successor's eraser overwrites it when it opens the slab; progress is
   `/api/v1/erasures`, and the release is done when nothing is pending.
   Slots a kept golden still shares are not freed, so not erased.
4. **Reported.** `release-report.json` in the fresh `stormblock-state`: what
   was kept, laid again and erased, slots and bytes queued, the files
   carried, and the report's own write if that failed (the one step after
   the release is done that may).

A cut part-way runs the ticket again at the next boot: `stormblock-state` is
laid again last, under a temporary name, and the old one, with the ticket,
is there until the end. What the cut left deleted and not yet laid again is
laid from the plan in the ticket (#716); what was laid already is laid
again, still fresh. A cut between its delete and the rename is finished
by the next boot. A volume of origin `release` that has no golden to lay it
from is erased and named in the report.

## The erase word: `stormcert-data` laid again empty (#788)

The owner, 2026-12-03: "Can stormbootx empty your stormcert-data? that would
be the way" / "Just to erase stormcert data". This takes one volume, through
the install-config, with one code path for both triggers:

```yaml
erase:
  volume: stormcert-data   # the only volume it takes
  id: c2nr0q2-1711-3       # run once: a later boot with the same id does nothing
  appliance: allowed       # the owner's word, needed on an appliance
```

**The triggers.**
- **Live:** the word is written into the running node's install-config
  (`/state/config/install-config.yaml`, in `stormcos-state`), then the node
  reboots.
- **A stormbootx maintenance boot**, or a forge claim: the word is in that
  boot's install-config (`/run/stormblock/install-config.yaml`, the media's,
  or `install-config.forge.yaml`, forge's).

- **Through the engine's API, with no shell (#791):** `PUT
  /api/v1/erase-word {volume: "stormcert-data", id, appliance?}` (the admin
  token, or a certificate a review allows), then reboot. A node rebooted onto
  its own disk stages no forge claim, and the node's own install-config sits
  on a filesystem the node has mounted, so this is the route onto a running
  node. The engine writes only this word to `stormblock-state` before the
  202. A retry of the same pending id waits for any in-flight save and
  returns the original durable word even if the local staging file is gone.
  The same id with different fields answers 409 `id_conflict` and leaves the
  original word intact. A replacement remembers earlier ids, so retrying an
  older id cannot replace the newer word. A cancelled id cannot be made
  pending again; use a new id for a new request.
  `GET`, retries and `DELETE` read the state-volume word; `DELETE` serializes
  with PUT. Periodic working-directory capture skips this word, so an older
  local copy cannot restore a pending word after durable cancellation.
  A Kubernetes bearer review that takes
  over 8 seconds answers 503 without recording the word.
  - 400: the boot would refuse the word (another volume, no id, an id not of
    `A-Za-z0-9._-`, `appliance` other than `allowed`).
  - 409 `appliance`: the node has boothost records and the word has no
    `appliance: allowed`.
  - 409 `already_run`: the id was recorded `done`.
  - 409 `id_conflict`: this id has different fields, was cancelled, or was
    superseded by a newer word.
  - 409 `not_a_node`: there is no state volume.
  - `DELETE` cancels the waiting word.

`boot-local` reads the staged copies first, then the API's word, then the
node's own install-config, which it reads straight off `stormcos-state`
before anything is mounted. Never `--force`, never a kernel argument.

**What happened, from outside (#791).** Every boot from the node's own disk
says what it did with the word, even when there was none. The console and
the log say `ERASE: no erase word this boot (read: …)`, or the refusal and
why, or `ERASE: done`. It is also recorded in `stormblock-state`, where
`GET /api/v1/erase-word` reads it:
- `last`: the last boot's outcome (`none`, `refused`, `already`, `done`,
  `absent`, `failed`), the id and source, why, and every place it looked;
- `record`: each id's outcome, `refused` and why included;
- `word`: the word waiting from the API, `pending` until a boot takes it
  (`ran`).

A failed read of the durable word answers 500, not `pending: false`; a
timed-out PUT's caller must be able to distinguish a missing word from a
state-volume read failure. A retry of the same id is safe after a read failure.

After recovery the apiserver may stay down. `GET /api/v1/erase-word/last`
is open and reads the durable state-volume record directly, answering only
`{"at":1234,"outcome":"done"}` (or 404 when no result exists, 500 when the
state volume cannot be read). It exposes
neither the word nor its id, source or reason. The full GET, PUT and DELETE
still require credentials; PUT and DELETE retain their destructive review.

**When:** on a boot from the node's own disk, right after a release ticket,
before anything is resolved, exported or mounted.

**What:** as a release lays a volume again. `stormcert-data` is deleted, and
its freed slots are queued for overwrite (`Erasing`, at least `once`). A
fresh clone of the sealed golden it came from is laid under the same name,
with a new filesystem identity and the same origin. On stormcos that golden
is the blank (`blank_golden stormcert-data 64M`), so the volume comes back
empty. The console says `ERASE: done: stormcert-data laid again empty from
<golden> (word <id>), N slot(s) (…) to overwrite`, and the engine's log
carries the same to syslog.

**Once.** Each id's outcome is kept in `stormblock-state`
(`erase-words.json`: `done`, `absent` when there was no such volume, or
`refused` and why).
`running` is written with the golden before the delete, so a boot cut
part-way lays the volume on the next one, and never leaves it missing. A
step that fails after that stops the boot; the next boot finishes it.

**Refused** (said on the console and recorded `refused` with why, nothing
erased; a corrected word under the same id still runs):
- any volume but `stormcert-data`;
- a word with no `id`;
- an **appliance** without `appliance: allowed`. An appliance is a node whose
  state holds boothost records, that is one serving other machines' boot
  claims, as forge and forge1 do. Erasing `stormcert-data` there loses its
  CA;
- a `stormcert-data` that is a clone of no sealed golden here.

After the erase the node has no CA: `stormcert-init` refuses to mint, naming
its mint guard, and the apiserver does not start (stormcos#1711 step 3). It
comes back with a fresh install.

## Crypto-erase (designed, not built)

Crypto-erase covers a single volume on flash.

- Every volume gets a data key, generated when the volume is created. Its slots
  are encrypted with it: AES-XTS, with the key and tweak taken from the slot's
  physical address and generation.
- The key is wrapped by the node's key and kept in the volume record.
- Deleting the volume destroys its key, after which its slots are noise
  wherever their cells are. The overwrite then only tidies up.

Before it can be built:

- **Clones and snapshots.** These share slots across volumes, so a key cannot
  belong to one volume. It must belong to the lineage: a golden and every clone
  of it share its key, and a clone's own copy-on-write slots use the clone's
  key. A slot then records which key it was written with: a key id in the slot
  entry's reserved bytes, 40..60.
- **Destroying a key** is possible only when no live volume still holds a slot
  written with it. It needs the share counts the slot table already keeps,
  grouped by key.
- **The node's key** must live somewhere that does not travel with the drives:
  a TPM, or the forge's key service. A copy on the same drive defeats the
  purpose.
- **The cost.** It costs CPU on every I/O (AES-NI: about 1–2 GB/s per core). It
  also blocks deduplicated golden sharing across lineages, and that sharing
  does not exist today.

This is follow-up work.

## Where it is not on

- **The initramfs engine** (`boot-local`, `boot-claim`). It does not start the
  eraser and frees as before. Its frees during the few seconds of a boot are not
  erased.
- **An engine older than #286** reads an `Erasing` entry as free. Rolling an
  engine back gives those slots back without overwriting them, which is no worse
  than before.
