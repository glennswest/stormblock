# Boot hooks — letting something else decide where a node boots from

The initramfs `/init` this repo generates decides where a node boots from. Its
own answer is deliberately narrow: it asks whether **the one device the kernel
command line names** is a slab holding the volume the command line asks for.

That is the right question for the image the command line belongs to, and the
wrong one for a machine. A hook can answer the wider one (#109).

## The mechanism

Before the local-slab probe, `/init` runs every executable in
`/etc/stormblock/boot.d`, in name order, and then `/sbin/zeroboot` if it is
there. The first hook that returns a decision wins; the rest are not run. With
no hook installed, `/init` behaves exactly as it did before hooks existed —
the probe decides, and the appliance is the fallback.

Each hook is invoked as:

```sh
/etc/stormblock/boot.d/50-something boot
```

## The contract

stdout is `KEY='value'` lines. stderr and `/dev/kmsg` are the hook's own voice
and go straight to the console, which is where its progress belongs.

| exit | meaning | keys |
|---|---|---|
| 0 | `ZB_ACTION=boot-local` — boot from this slab | `ZB_SLAB` (required), `ZB_SLAB_ID`, `ZB_VOLUME`, `ZB_DRIVE`, `ZB_TAKEABLE` |
| 2 | `ZB_ACTION=ask-appliance` — do not boot locally | `ZB_REASON`, `ZB_TAKEABLE` |
| 1 | `ZB_ACTION=error` — the hook could not tell | `ZB_REASON` |

The `ZB_` prefix is the contract as `zeroboot` already emits it; the mechanism
is not zeroboot's, and anything can drop a hook in.

- `ZB_SLAB` may be a device path or a fabric URI (`nvme-tcp://…`). A path that
  is not on this machine is not believed — see below.
- `ZB_VOLUME` names the boot volume, and is used only when the command line
  did not name one: the hook answers *where*, an operator answers *which*.
- `ZB_TAKEABLE` names a drive this node may assimilate onto — see below. It
  travels with either decision, and in practice with `ask-appliance`: a node
  with nothing of its own boots from the appliance and takes a blank drive on
  the way, which is one boot rather than two.
- Anything else the hook prints is ignored.

## The drive to assimilate onto

`boot-local --local-disk <drive>` is the flow-over: it lays a data slab and a
system slab on a local drive and migrates the node's writes onto them in the
background, after root is up. `/init` picks that drive today from
`rd.stormblock.assimilate=`:

| policy | takes |
|---|---|
| `any` (default) | a **blank** drive (first and last MiB all zeros: no partition table, no stormraid/md/LVM/ZFS/filesystem signature, #273); also this node's own layout (updated in place, below) and a drive carrying only system slabs, which holds no identity (#118) |
| `blank` | a drive with no slab and no partition table |
| `off` | nothing |
| `force` | a drive even when it is one of ours, destroying the identity on it; a drive with a foreign signature only when it is the named one (below) |

Whatever the policy, **which drive an install takes** follows the owner's
rules of 2026-10-21 (#478). They replace #351's "known, never guessed", and
**the default changed**: with nothing named, the machine's first drive is
taken, where #351 stopped. In order:

1. **`system_drive:` in this machine's install-config.** That is the boot
   media's (#275), else forge's per-host one (`PUT
   /api/v1/synonyms/boothost/<name>/install-config`, #459). It is a mapping,
   and every key given must match:

   ```yaml
   system_drive:
     serial: TF512A2210000123     # the drive's serial (device/serial, VPD page 0x80)
     wwn: naa.5002538e40a1b2c3    # or its WWN; any case, the naa./eui. prefix or 0x optional
     model: TEAM T253X2512G       # its model: only useful when unique on the machine
     shelf: front                 # a shelf's id or position (internal, front, rear, external)
     bay: 4                       # with shelf: the bay (4 matches "Slot 04")
   ```

   Exactly one drive must match. If none does, or several do, the boot
   **STOPS** (verdict `ambiguous`) and names every drive by shelf, bay, model,
   serial and size. A device name (`system_drive: /dev/sdb`) or an unknown
   key is a STOP too, because names move. The console lines also reach the
   network (#477). The match outranks everything below, including the drive
   this node is on now: that is how the system moves to another drive. It is
   **the only drive taken**: both halves go on it, with no #402 split. A data
   half left on another drive is said (`move it with stormdrive's
   move-system`, stormdrive#62), never taken. Only that key of the
   install-config is read or printed; the file carries secrets.
2. **The drive `rd.stormblock.slab=` names** (release-wide; stormcos drops it
   once machines say `system_drive`), when it is on this machine.
3. **The drive that holds this node.** That is the disk the probe ruled an
   install over, else the one drive with this node's data slab. Of several
   with data slabs, it is the one whose drive (or #402 partner) also holds
   the system half, when only one does. An install goes over an existing
   install, keeping its data half (#311). A boot that runs from a local disk
   takes nothing else.
4. **The machine's first drive.** That is the first non-removable, non-USB
   drive in controller and port order: the by-path order, PCI addresses read
   as hex and every other number as a number, so `ata2` comes before `ata10`
   and `00:02.0` before `00:1f.2`. The machine's own shelves come before
   external ones, a rotating drive before a solid-state one (#672), then
   the lowest bay. It is never "`/dev/sda`", which is only the order the
   kernel met the drives in. The console says which drive and why:

   ```
   SYSTEM DRIVE: /dev/sdb, this machine's first drive (no system_drive in its
   install-config; first by controller and port order: /sys/devices/pci0000:00/0000:00:1f.2/ata2/…) (#478)
   the rotating drive before the solid-state sda, which is left for the fast tier (#672)
   ```

   The rotating drive first is the owner's rule for the blades (#672,
   2026-11-18: "put the system on the rotating, and have the option of
   putting stuff on the ssd"). server8 lays out like server1–7, which have
   only the HDD: both halves on the 2 TB HDD. Its small SSD is the `fast`
   tier, which nothing uses unless it asks (README, "Tiers"). The rule only
   decides a fresh install. A node already on a drive stays there (rule 3),
   and `system_drive:` moves it.

   Several drives holding older installs that cannot be told apart (server8)
   come here too: the first drive is taken and the others are left.

Only the drive chosen is ever considered, and nothing else is taken in its
place. **Old stormcos installs, slabs and partitions on it are taken over**
(owner: "an install must go over an existing system install"). A partition
table, filesystem or old layout is laid over (`force`). A node data half on
it is kept (#311), and `boot-local` still refuses one whose slab is present
but will not open (#346), whatever `force` says. A **RAID member** (a
stormraid superblock, or md/ZFS metadata at the drive's end) is not an old
install and is left, with the reason said. The node then runs from the
appliance and #427's refusal follows. `force` clears it only on a drive
named outright (`system_drive`, `rd.stormblock.slab=`).

**A system pair** (#350, owner 2026-10-08; decided 1B + 2A). Two drives,
each laid as a whole node disk (its own boot area, system slab and data
slab), so either one boots the node alone. A pair is asked for, never
guessed: `system_drive:` as a list of two mappings, each naming exactly one
drive,

   ```yaml
   system_drive:
     - serial: TF512A2210000123
     - serial: TF512A2210000456
   ```

or the two drives that already hold this node's pair (each with a system
and a data slab, their data slabs naming each other in their headers). A
list of any other length, two entries naming one drive, or an entry matching
no drive or several is a STOP like rule 1's. `/init` hands the engine
`boot-local --local-disk <first> --pair-disk <second>` (and `--pair-disk-id`,
proved like `--local-disk-id`). The install lays the first drive as a single
drive is laid (an install over it keeps its data half, #311) and the second
alike; once the flow-over has moved and validated everything, **every volume
of the node is mirrored onto the second drive** (per-volume `mirror:2` at the
`drive` rung, #146, not a drive-level RAID): the goldens' two copies compared
byte for byte, the data's mirrored, the second drive made bootable too. A
volume made later on a pair is `mirror:2` from its first write. An install
over a pair first mirrors anything that has a leg on one drive only, then
lays both system halves again and keeps both data halves.

At a boot, the probe finds the other drive of the pair from either
(`stormblock slab partner`) and boots through the one named:

   ```
   /dev/sda and /dev/sdb are this node's system pair, each a whole node disk: booting through /dev/sda (#350)
   ```

A pair with one drive missing boots from the other alone, said and never
silent (`WARNING: SYSTEM PAIR DEGRADED: …`), and health's `slabs.pair` is
`degraded`; when the drive is back (or a new one is laid in its place) the
next start mirrors everything onto it again.

**Moving the system** (#350, stormdrive's `move-system`): `POST
/api/v1/system/move {to, from?}` (admin) lays `to` as a whole node disk,
moves both halves onto it live (as a flow-over moves them), copies the boot
area, lets go of the old drive and leaves in its slab headers a pointer to
where the system went (`moved_to`, the new drive's data slab id).
`stormblock slab moved <drive>` finds the new drive by that id. A boot from
the old drive (the BIOS boot order not changed yet) follows the pointer and
boots the moved system, never the stale one:

   ```
   URGENT: this node's system was moved off /dev/sda to /dev/sdc (#350).
   URGENT: SET THE BIOS BOOT ORDER TO /dev/sdc. Booting the moved system from it now.
   ```

and health's `slabs.boot_order` carries the message until a boot comes from
the new drive. A pointer to a drive that is not on the machine asks the
appliance instead, said.

**After the install the choice is kept** (#478): the system-data block
writes it as stormdrive's designation
(`<system-data>/stormdrive/system-drives.json`: `wwn`, `serial`, `model`,
`path`, `chosen_by`) when stormdrive has none, never over stormdrive's own.

The drive chosen **is proved before a byte is written** (#351, rule 5). The
survey passes the drive's identity (`--local-disk-id`, `--system-disk-id`:
`wwn=..;serial=..;model=..;size=..`, read from sysfs) to `boot-local`. That
checks the device by WWN, else model and serial together (never a serial
alone), and size, and writes nothing to a device that is not that drive
(`Install: … is the drive chosen (WWN …)` on the console; `local-disk.json`
keeps the `identity`).

Shelves (#347, owner): every SES enclosure is a shelf, with its own id (the
enclosure's logical id), position and bays. A server has several:
   - `internal`: inside the chassis (a mid-plane, an M.2 carrier; a drive in
     no enclosure is internal too);
   - `front`: the outward-facing hot-plug bays;
   - `rear`: the back bays some models have;
   - `external`: a JBOD or disk shelf on its own IOMs (the NetApp).

   How position is told:
   - an enclosure not behind a SAS expander is the machine's own (the Dell
     R230's front bays on its mpt3sas HBA);
   - behind an expander it is external, unless its SES identity is a known
     server backplane (Dell's `DP BP…`: the large front shelf of a Dell with
     many bays). When in doubt, external;
   - an own shelf is `rear` or `internal` when its component or enclosure
     name says so, else `front`;
   - a drive behind an expander in no enclosure is external.

   `rd.stormblock.allow-external=1` counts an external shelf's drive as the
   machine's own. #344's first fix ("a shelf is only behind an expander") was
   the wrong model and is replaced by this.

**What storage the machine has (#345)** is said before anything decides
about a disk (`# --- BEGIN storage inventory`). Every PCI mass-storage
controller (class 01xx: AHCI, SAS HBA or RAID, NVMe, virtio) is listed with
its PCI id, class and driver, and every drive under it with model, serial,
size, transport and SES bay:

```
storage inventory:
  0000:00:1f.2 [8086:2922] class 0x0106: ahci, 1 drive(s)
  0000:00:05.0 [1000:0012] class 0x0100: no driver bound
WARNING: storage controller 0000:00:05.0 [1000:0012] (class 0x0100) has no driver bound - its drives cannot be seen (#345)
    sda: TestSATA serial SATA0001, 1 GB, sata on 0000:00:1f.2, internal shelf -
```

A controller with no driver is a WARNING naming its PCI id. A SAS, RAID,
NVMe or SCSI controller whose driver bound but which shows no drive yet is
waited for, bounded by `STORM_STORAGE_WAIT` (30 s): SAS and expander
discovery runs on after the driver loads. A SAS HBA or RAID card finds its
drives one by one, so the first one is not the end of the wait (#592): each
such controller's drive count must also hold still for
`STORM_STORAGE_SETTLE` (5 s) inside the same bound, and a drive the SAS layer
has already found (an end device with no SCSI target yet, or a SCSI disk with
no block device yet: sd still spinning it up) is waited for up to
`STORM_STORAGE_PENDING_WAIT` (90 s: a not-ready disk can take 30–90 s to
spin up, #595). Drives that kept arriving are said
(`storage: 1 -> 4 drives on 0000:c1:00.0 after 6s`); one found that never
became a disk is a WARNING naming it. A machine with no SAS/RAID controller
(NVMe, virtio, AHCI only) does not wait. The settle wait is said whether or
not anything moved (`storage: SAS/RAID drive counts held 5s …`).

**The HBA's own view (#595).** Under each SAS HBA or RAID card the console
shows what the SAS layer has, so a drive the HBA never added reads apart from
a drive that answers NOT READY:

```
  0000:c1:00.0 [1000:0097] class 0x010700: mpt3sas, 1 drive(s)
    hba: 8 phys, 4 with a link, 1 end device(s), 0 expander(s) (the SAS layer's view)
    hba: phy-0:0: 12.0 Gbit, end_device-0:0 sas 0x5000cca2680ab8d9, 0:0:0:0 sda
    hba: phy-0:1: 12.0 Gbit, linked, no device added (the HBA links to something it did not add)
    hba: phy-0:3: 12.0 Gbit, end_device-0:3 sas 0x5000cca26801b643, 0:0:3:0 sg3 (no block device)
    hba: no link, Unknown: phy-0:4 phy-0:5 phy-0:6 phy-0:7
    hba-log: [    5.30] mpt3sas_cm0: discovery errors(device blocked): sas_address(0x…), handle(0x000b)
```

Every phy (`/sys/class/sas_phy`) with its negotiated link, the port it is in
and what was added there: an end device with its SAS address, its SCSI
device and the sd disk or sg node; or an expander. Then the driver's own
kernel lines about its devices (added, refused, blocked, removed; the last
40). A host phy with a link and no device counts as a drive still coming
(`STORM_STORAGE_PENDING_WAIT`) and is named in the WARNING if none comes.
**The card's own rows (#611, #595).** For an mpt2sas/mpt3sas card the
inventory asks the card first: `stormblock hba view` reads its MPI2 config
pages through `/dev/mpt3ctl` (SAS IO Unit 0, SAS Device 0 by handle,
Enclosure 0), the pages `sas3ircu DISPLAY` reads, and matches each drive to
Linux by SAS address. A drive the kernel made no SCSI target for is a row
all the same, and the card asks it INQUIRY and TEST UNIT READY itself:

```
    card: ioc 0 (mpt3ctl) 0000:c1:00.0 host0: 8 phys, 4 with a link, 4 drive(s), 0 expander(s), 1 enclosure(s) (the card's own pages)
    card: phy 1: 12.0 Gbit, port 1, device 0x000a sas 0x5000cca26801b649 (SSP target)
    card: drive sas 0x5000cca26a819e69 enclosure 0x… slot 2, SSP target, phy 2, present: no target - end_device-0:2, no SCSI target yet; through the card: INQUIRY HGST H7210A520SUN010T A3B0, TEST UNIT READY NOT READY asc/ascq 0x31/0x00
  storage: the card on 0000:c1:00.0 lists 4 drive(s), 4 in the inventory (#611)
```

The card's drives with no SCSI device are pending (waited for and rescanned
as below). Its drive count is the expected count: if the inventory has fewer
drives, a WARNING names the missing ones by SAS address.

**Asking the HBA again (#595).** A drive that was not ready when the
driver's own scan ran may never get a SCSI target unless someone asks. So
every SAS/RAID host is asked to scan again once at the start (`- - -` into
`/sys/class/scsi_host/hostN/scan`), and again every `STORM_STORAGE_RESCAN`
(10 s, 0 is off) while a drive is pending. At the first ask in the wait, a
host phy that links and still has no device gets one `link_reset`: nothing in
Linux sits on it. Each write runs in the background, so a drive slow to
answer INQUIRY holds the scan, never the boot:

```
  storage: asked each SAS/RAID host to scan again: host0(0000:c1:00.0) (a drive not ready at the driver's scan, #595)
  storage: after 10s a link reset on the phys that link and have no device: phy-0:1 phy-0:2 phy-0:3 (#595)
  storage: the hosts were asked to scan 9 times in 90s
```

The inventory goes into `local-disk.json` as `controllers` and `drives`,
kept by the verdict below.

**The appliance `/init` settled on (#506)** is left in
`/run/stormblock/appliance`, which survives `switch_root`: its URL alone on one
line, however it was found. stormpump reads it for a kexec reboot's intent
(stormpump#186). Only an `http://` URL is left, and with no appliance there is
no file.

**What the boot did with the machine's own disk (#344)** is written to
`/run/stormblock/local-disk.json` (which survives `switch_root`) and reported
in the engine's health as `slabs.local_disk`, with the drive's `shelf` (`id`,
`position`, `bay`, `identity`, #347) and the boot's storage inventory
(`controllers`, `drives`, #345). It records:
- `taken` and the drive;
- `ambiguous`: `system_drive` matched no drive or several (#478, above), with why;
- `refused`: a drive carrying stormblock slabs that this boot left alone,
  with why (behind an expander, not the named drive, the release on it
  cannot be told, the policy). The console says `WARNING: this node runs from
  the appliance although <drive> carries stormblock slabs: <why>`;
- `failed`: `boot-local` could not use the drive the survey chose, with its
  error;
- `none`: no local drive carries slabs.

The flow-over onto the node's own disk is mandatory (owner, 2026-10-08): a
node running diskless names the drive and the reason instead of a bare
`remote`.
3. **Somebody else's is not blank.** A drive that is not a stormblock slab
   is taken only when its first and last MiB are zeros; a stormraid
   superblock is named on the console. `force` may still clear the named
   drive whatever it carries (an abandoned partition table, #236), never
   another.

An install the appliance asked for (the host's boot intent is `install`, #148;
`boot-claim` leaves `/run/stormblock/install.json`) makes the policy `force`,
whatever the cmdline named, except `off`, which still means no. See
`docs/auth.md` "Boot intent".

### An install without an intent (#236, a stopgap)

An appliance older than v20 (forge on 13.7, #235) serves no boot intent, and
stormbootx then claims on every boot, so "this kernel came over the network"
is true of a reboot as much as an install. Until intents can be used:

- **The local-slab probe asks about the release.** A local disk that can boot
  the node is no longer booted on sight when a boothost is known: `/init`
  claims the machine's image and asks `stormblock slab holds <disk> <image>`
  whether the disk already holds every golden (sealed volume, by id) of it,
  with the install finished. Held is a reboot: the disk boots, its data kept.
  The same release with its flow-over cut short (records that still place
  extents on a slab not on the disk; exit 3) boots the disk too: the engine
  finishes the move from the clone just claimed and compared
  (`STORMBLOCK_RESUME_SOURCE`), never a second claim, and claims as the name
  resolved here (`STORMBLOCK_BOOT_TAG`), never the SMBIOS serial worked out
  again (#171, #258, #259). Not held is an **install**:
  the claimed image boots and the disk is installed over. An install the
  appliance asked for (the ticket) installs whatever the disk holds. No image,
  or "cannot say" (exit 2), boots the disk as before.
- **An install keeps the data half; the same release = recovery** (#311;
  owner, 2026-10-06: "How can you wipe a production node data? what if it has
  100's or 1000's of drives and many more volumes?", superseding #261's
  install = wipe). Whenever a boot runs from the image it claimed and a local
  drive carries this node's data slab, `/init` asks `slab holds <disk>
  <claimed>`, with or without a boot intent:
  - exit 1, another release (or the probe already ruled the bootable disk an
    install, or the appliance asked for an install): **INSTALL** — the system
    half of that disk is laid again and its data half is kept, never
    `--local-disk-force`d. `boot-local` adopts the data half before it resolves
    what it mounts (`image::install`): every volume on it keeps its id and its
    name, except where the release says otherwise in its
    `/etc/stormblock/data-volumes` (#122): `keep` (the default) keeps the
    node's and drops the claim's fresh clone; `replace` and `migrate` set the
    node's aside as `<name>@<old release>` and take the release's (a
    migration is listed for stormupdate); a golden the release ships takes
    the name and the node's is set aside (its clones still name it by id). A
    data volume the release adds comes with it (stormcos#236's
    `kubelet-data`), moving onto the disk in the background. No other drive
    is read, formatted or wiped.
  - exit 0, the same release, or 3, the same release cut short (a power cut
    during the flow-over, #258/#259): **RECOVERY** — the disk is kept and its
    data half is not touched.
  - exit 2, cannot say: **LEFT ALONE** — every local drive is left alone and
    the boot runs from the appliance.
  **A failure never falls back to a wipe.** Before anything is written the
  engine checks that the data half's records read, that no data volume has an
  extent in the system half, and that the system half holds no unsealed
  volume the release does not bring back (one the node made there, which is
  application data); any of these stops the install, says why, and the node
  runs from the appliance with the disk untouched. A lone data slab is never
  forced either. With no data slab on any drive and no intent stated, a drive
  is laid fresh (forced): there is nothing to keep.
- **With no appliance there is no release check, and it is said (#294).**
  server8 installed 11.82 over an older disk and came up on nothing:
  - Forge missed the one 3-second health check made right after its mlx4
    link came up, so no boothost was known.
  - Both the release check and the probe were guarded by a known boothost,
    so both were skipped without a word.
  - `boot-local` then died on `volume 'kubelet-data' not found`. That error
    scrolled off above `FATAL: root device /dev/ublkb0 not found`.

  What `/init` does now:
  - **A named boothost is waited for.** A boothost the network names
    (`/run/stormblock-boothost`, from the DHCP root path) is asked again for
    up to `STORM_BOOTHOST_WAIT` seconds (90; on the kernel command line it
    reaches `/init` as an environment variable). With no named boothost, the
    candidates are asked once as before. Why there is none is kept and said
    wherever it matters.
  - **The local-slab probe runs with or without an appliance.** A disk it
    would have sent to the appliance — not a slab, no root volume, missing a
    volume the release's mount list names — stops the boot when there is no
    appliance. The message is a FATAL naming what is missing and the release
    on the disk (its root volume's `/etc/os-release`), and the disk is never
    handed to `boot-local`.
  - **A disk that can boot, with no appliance, boots.** The console says
    `RELEASE CHECK SKIPPED` and why: if this boot was meant to install
    another release, it has not.
  - **The engine's output goes to `/run/stormblock/engine.log`**, followed
    onto the console. Its last 25 lines are repeated after
    `FATAL: root device … not found`.
    The follower shows a run of lines that differ only in numbers, ids
    and quoted names three times, then counts the rest (`... and N more
    line(s) like that`): /init's own lines wait behind the follower's on a
    slow console, and a flood once held server8's install short of
    `switch_root` for half an hour (#476). The log keeps every line, and
    `stormblock logcast` sends every line of it, with `/init`'s own, over
    the network: to the stormcast group, and to the collector
    `stormpump.syslog=` or the install-config's `syslog:` names (#477;
    README "The initramfs's log over the network").
- `rd.stormblock.assimilate=off` still means no, to both.
- Not covered: reinstalling the **same** release fresh. Assign another
  release first, or use the `install` intent once the appliance serves them.

Once the appliance states intents, the marker is not written and the intent
decides. `install` re-lays the system half and keeps the data half (#311).
There is no `upgrade` intent (#234, closed). A release change is not decided
at boot: the update path is staging on the running node (#122, stormupdate).

### A local root that does not come up (#244)

A disk that holds the release, by volume id, boots — and its root can still
fail: server1 on 11.56 got `erofs: cannot find valid erofs superblock` and
stopped at a shell, with the release one claim away. Now, **once per boot**,
when `/dev/ublkb0` never appears or the root will not mount, `/init` falls
back. It does so only when all of these hold:
- the root came from a local disk, not from a hook's decision or a claimed
  image;
- an appliance is known;
- the machine's name is not a guess (#249).

The fallback:
- says `ROOT FAILED: …` on every console; for a root that will not mount,
  it also prints what the device holds: its size and logical block size,
  the bytes at erofs's and ext4's magic, and the kernel's last lines
  (#763). Then it says `FALLING BACK: …`;
- stops the engine (SIGTERM, then SIGKILL after 15 s) and waits for the
  root device to go. The engine's devices are recoverable, so SIGTERM
  releases them rather than deleting them. If the root device is still
  there, `stormblock ublk-clear-orphans` removes every device whose server
  is gone (#763: pvetest1's fallback took the old `/dev/ublkb0` for its root
  and died on every id). The new engine also removes such devices on the
  ids it wants; one a live process serves is still refused (#605);
- boots the image claimed for this machine, claiming one if this boot has
  none yet;
- installs it over the disk (`INSTALL_OVER` = the disk, not the partition)
  the way a release the disk does not hold is installed, with
  `STORMBLOCK_RELAY_SYSTEM_HALF=1`. The engine then lays the system half
  again even though the ids say it is up to date, and adopts the data half
  as in any install (#311).

A volume the node and the claimed image share by id (the same release) keeps
the node's bytes; the claim's copy is dropped. A second failure, or a boot
that does not qualify, stops at the shell as before, and says why.

**Never over a data half that does not read (#775).** forge1 on
2026-12-03: its data half's records did not read (`metadata page 4 is named
twice`), the fallback installed, the install refused the half (#756), and the
node ran diskless from the claimed image, every kept volume that image's
blank: `stormcert-data` empty, a new node CA. Now:
- boot-local says a data slab whose records do not read as `DATA HALF
  UNREADABLE: the records of data slab <id> on <device> do not read …`, and
  `root_fallback` stops on those words: `NOT FALLING BACK: this node's data
  half does not read`, then `FATAL: data half unreadable`. Nothing is
  written to the half; `stormblock slab salvage` reads what its records still
  name and copies a volume off (README "Reading a slab without attaching
  it").
- The fallback's install keeps the data half or stops
  (`STORMBLOCK_KEEP_DATA_HALF=1`): a flow-over refused under it is fatal in
  boot-local, never a node run diskless.

### A data half that is late or missing on a local boot (#775)

A local boot never runs without its data half: not on the appliance's image
in its place, not on a fresh one. When the system half's records name a data
half (`slab partner`: `its partner (slab …) is on no drive here`) and the
drive holds no data half of its own, the probe waits for it
(`WAITING FOR THE DATA HALF: …`), up to `rd.stormblock.data-wait=` seconds
(180 by default), a line every 10 s; between looks a `storage:` layout's
node-data set is served again once its members have come (late SAS drives on
a cold power-on). If it comes, the boot goes on with it (`data half: <drive>,
after <n>s`). If not, `MISSING DATA HALF: …` and `FATAL: missing data half:
…`, at the shell, with or without an appliance. Only an install the
appliance asks for (its ticket), a diagnostic boot or a recovery override go
on, and they say so; the first lays a data half, the other two touch no
drive.

### A node on two drives (#402)

The system half may have a drive of its own (an SSD), the data half staying on
another (the HDD). The system slab records its data slab's id in its header,
and `stormblock slab partner <drive>` finds the other drive by that id among
the machine's disks (exit 0 with its path last, 1 none, 2 cannot say).

- **The probe** pairs the drive `rd.stormblock.slab=` names with its partner
  and boots through the one holding the system half; both go to `slab
  volumes`, `slab cat` (the mount list), `slab holds --with` and `boot-local`.
  Not held: an install over the **data** drive (`INSTALL_OVER`), never the
  system drive alone, which carries no data slab and would be laid fresh.
- **The survey** asks the release of both drives, and its scan never takes one
  half of a pair ("system slabs only, no identity" is true of the SSD).
- **The system drive** (block `system drive`), once the survey has the data
  drive (`LOCAL_DISK`): `rd.stormblock.system=`, else stormdrive's
  designation (`slab designated --slab <data drive>`, owner's A: it outranks
  the drive the system half is on now), else the partner. Not on this
  machine, the data drive itself, or carrying a data half: one drive takes
  both halves, said. Passed as `--system-disk`; a data drive with a data slab
  is never forced.
- **The root fallback** (#244) installs over the data drive too.

### Whose image: the name the firmware claimed on (#249)

`/init` claims as the machine **stormbootx claimed as**, not as whatever it
works out for itself. stormbootx names the machine (DHCP and reverse DNS on a
chassis whose blades share one SMBIOS serial, the engine's own host name when
the claim reply gives one) and, before it starts the loader, sets two
**volatile** EFI variables (attributes `BOOTSERVICE_ACCESS | RUNTIME_ACCESS`,
`0x6`, never non-volatile) under vendor GUID
`ab361f54-0166-44a4-a088-1ac22e98ab76`:

| variable | value (ASCII, no NUL) |
|---|---|
| `StormBootTag` | the name it claimed `boothost/<name>` on |
| `StormBootEngine` | `<addr>:<port>` of the engine whose health answered it on this boot, set only then (stormbootx#183, #524). `/init` asks it first in its appliance discovery, after an explicit `rd.stormblock.boothost=`, and waits for it as for a boothost the network names. Discovery asks every other host on 9089 and then 9090 (`rd.stormblock.bootport=` names one port) |
| `StormBootHostNqn` | the host NQN it attached as |
| `StormBootSyslog` | the collector stormbootx sends its own lines to (`syslog` in `\stormboot\stormboot.conf`), `host[:port]` (#804). `/init` leaves it in `/run/stormblock/logcast.firmware`; logcast takes it last, when the command line, the install-configs and the collector kept from the install name none, and an install-config read later replaces it |
| `StormBootInstallConfig` | the boot media's `install-config.yaml`: `v1:<length>:<chunks>:<sha256>`, the bytes in `StormBootInstallConfig0..N-1` (768 each). Used only when length and digest match, every variable deleted once read, written to `/state/config/install-config.yaml` (0600) only when `/state` has none (#275, stormbootx#79). Taken before forge's per-host one (#459), which an install writes over `/state`'s |

Linux reads them from efivarfs (`/sys/firmware/efi/efivars/<Name>-<guid>`,
four attribute bytes then the value; `/init` mounts efivarfs if nothing has).
A value outside `[A-Za-z0-9._:-]` is ignored. Nothing about the pallet's
command line or stormuefi changes.

Order: the firmware's variable, then `rd.stormblock.tag=`, then the SMBIOS
serial, then the SMBIOS UUID. A cmdline tag (or `rd.stormblock.hostnqn=`)
that differs from the firmware's is reported on the console and the
firmware's is used; so is an SMBIOS serial that differs.

**A guessed name never installs over a disk.** A name read from SMBIOS
because nothing handed one down may be another machine's — eight MicroCloud
blades report one chassis serial, and server8 booted 11.58 from stormbootx and
then laid its disk from server1's old synonym, 11.50. Under a guess:

- the local-slab probe boots the local disk instead of installing a release it
  does not hold, ticket or not;
- the survey takes only a **blank** drive (`blank`): no `force` from #236's
  no-intent marker or from an install ticket, and no drive carrying a slab;
- the guessed image still boots when there is nothing local to boot — there is
  nothing better — and the next boot under the right name installs.

`rd.stormblock.trust-smbios=1` lifts this for an image whose machines are
named by serial and booted without a loader that hands a name down.

**The default is to take one, because this image is an installer.** It was
`off`, which made the common case — one drive, netbooted to be installed — do
nothing and keep every write on the appliance until somebody knew to add a
kernel parameter. Nobody netboots an installer at a machine whose disk they
mean to keep; a node that must not touch its drive says `off`.

A drive carrying somebody's ext4, or a previous life's partition table, is not
a reason to stop either. Garbage cannot be interpreted safely, so
`lay_node_slabs` destroys the ends of the drive before it lays its table: a
fresh GPT leaves everything the old one described exactly where it was — an
ext4 backup superblock, an LVM label, an mdraid superblock at the tail, a
stale *backup* GPT whose header sits at a different offset because the old
table used a different LBA size — and each of those is read by something that
scans rather than asks. The alternative to installing over it is a setup API
and a remote UI to drive it, which is a great deal of machinery to decide
something the boot already decided.

A drive carrying one of *our* slabs is a different question, because what is
on it is not garbage. Three cases, and they get three answers:

| the drive | what happens |
|---|---|
| this node's own layout — a data half and a system half | **kept** when it holds the release claimed (recovery: the system half is re-laid only if it cannot boot on its own, the data half is opened and kept); when it holds another release, its **system half is laid again and its data half adopted** (#311: an install never wipes data). |
| the same, already holding what this boot carries, and able to boot on its own | **nothing at all** — except after a root that would not come up (#244, `STORMBLOCK_RELAY_SYSTEM_HALF`), when the system half is laid again. The system half's own record is read offline and compared by volume id; if it already holds everything this boot would copy, it is left exactly as it is and the node boots from it. An update that has nothing to update must not reformat a working half and re-copy the same bytes. |
| a lone data slab | refused. That is an install abandoned part-way, and it is indistinguishable from a live node's identity. `/init` never forces it (#311); `--local-disk-force` by hand is the deliberate act for a drive whose identity is spent. |
| a lone system slab | **taken** under `any` and `force` (no identity lives on it; fresh slabs are laid over it), left alone under `blank`. |

Before a kept disk's system half is laid again, whatever the node made there
(a VM disk, a registry golden and its `ctr-ct-*` clones) is **carried into
the data half** (#349). The carry reads the system half's slots in disk order,
each shared slot once. It writes them in the data half's slot order as runs of
64 MiB (32 MiB on an SSD), reads each run back, and rewrites the maps once a
window. A slot that is all zeros is unmapped rather than copied. A moved slot's
share count goes onto the table with its entry at the next sync, so no table
write happens for each share (#723: on a drive-managed SMR disk the carry of
one extent at a time, with those writes, took a silent minute). The console
shows the carry's start (`Install: carrying N volume(s) …: S slot(s), M MiB`),
a line every 10 s with slots, MiB and MB/s, and a summary
(`Install: carried …; T s in all (opening, copying, recording)`).

The data half holds this node's CA key and its ServiceAccount signing key, and
nothing can mint those again — which is why it is opened rather than assumed:
a data partition that will not open as a data slab stops the flow-over instead
of being guessed at.

Those are *fleet* statements, applied by a scan that can only ask `slab list`
whether a drive is one of ours. That is the right question for a policy and a
weak one for a drive: a foreign ext4, or the four partitions a second-hand
server carries from a previous life, answers "not a slab" and is taken. An
operator typing `--local-disk /dev/sda` has looked at the drive — which is the
premise that makes this safe, and it is gone the moment the path is chosen by
something other than a person.

A hook closes that gap by naming a drive it has actually examined. `zeroboot`
offers one only when it read the whole thing back as zero — no partition
table, no filesystem signature, no slab, nothing over the network, nothing
removable — which is strictly stronger than "carries no data slab", so nothing
a hook offers can trip `boot-local`'s own guard, and that guard stays the last
word.

Precedence, most specific first:

1. `rd.stormblock.assimilate=off` — an operator saying no, and it means no.
2. A policy *named on the kernel command line*, and the drive its scan chose.
3. The hook's offer — which beats the **default** scan, because the default is
   not an instruction and the hook looked harder: the scan can only ask
   `slab list` whether a drive is one of ours, and the hook read the drive.

`/init` refuses an offer that is not on this machine, and one that names the
drive this boot is reading from: offering that would hand the node its own
root to reformat. It never passes `--local-disk-force` for an offered drive —
force destroys whatever a drive carries, and a drive that had to be forced is
by definition not the blank one a hook offered.

### A hook is asked, never obeyed

`/init` refuses a decision it cannot act on, logs why, and moves to the next
hook — and with no hook left, the ordinary probe decides:

- exit 0 with no `ZB_SLAB`, or a local `ZB_SLAB` that is not on this machine
  (a URI, `*://*`, is not checked for existence);
- exit 0 with a `ZB_ACTION` other than `boot-local` or empty;
- any other exit status. Exit 2 means ask-appliance whatever `ZB_ACTION`
  says.

The failure this avoids is trading the appliance fallback — which works — for
a boot that commits and then drops to an initramfs shell.

### Nothing a hook prints is executed

The obvious reading of a `KEY='value'` contract is `eval "$(hook boot)"`.
`/init` does not do that, and neither should anything else that consumes one.
This is PID 1: `eval` there makes a stray log line on stdout a command run as
root before there is a system to run it on. The values are read out with `sed`
instead, so the worst a misbehaving hook can do is be ignored.

`tests/initramfs-boot-hook.sh` installs a hook that prints a command among its
assignments and checks it did not run.


## What is read before the units start (#484)

Once the mount list is mounted, `/init` reads the binaries the node needs for
Ready into the page cache, one file at a time. A boot's major fault otherwise
waits in the disk's queue behind every other unit paging in. The defaults are
the engine, kubelet, fastetcd, control-plane volumes and the root's `/sbin`. A
release replaces them with `/etc/stormblock/boot-readahead` in its root volume: a
path per line from the root, a directory meaning every regular file under it,
`#` a comment, an empty file meaning nothing. A path this node does not carry is
skipped. A directory is walked on its own filesystem (`find -xdev`). The read is
bounded (`STORM_READAHEAD_SECS` 5, `STORM_READAHEAD_MIB` 512, a quarter of the
memory available) and what it read stays cached if it stops early.

A file bigger than what is left of the budget is skipped and the walk goes on
(#661). Until then one such file ended it: every console kept on stormcentral
(forge1, pvetest1-3, server8) said `0 file(s), 0 MiB … stopped at its memory
bound`, so the read-ahead had read nothing on any node. The skipped files are
counted and the largest named.

It is scaled to the node (#661): with 64 GiB of memory or more the bounds are
MemTotal/32 (4 GiB on a 128 GiB blade) and 15 s, and after the defaults every
other volume under `/p` (the mount list's) is read too. The memory figures are
read in KiB, never as a byte count through awk's `%d`.

The console says what it did: `Boot read-ahead: N file(s), M MiB in S s, R MiB/s
(list: …; bound B MiB, T s, memory G GiB; skipped K file(s) over what was left,
the largest X MiB: <path>)`. `rd.stormblock.readahead=off` turns it off.

## A volume of the mount list the kernel refuses (#532)

`/init` runs `stormblock ext4-repair <device>` on a device the kernel just
refused, then mounts it again; a volume that mounts is never written to.
`FINDING:` on the console says what was rewritten, and whether those blocks read
as zeros, since the repair overwrites them. `rd.stormblock.mount-repair=off`
leaves it refused. What is still not mounted, or never appeared, is a `FATAL`
naming each, and `/run/stormblock/boot-mounts` (`<failed|repaired> <device>
<mount point> <why>`), which open health reports as `boot_mounts` with `status:
failed`. The boot goes on: a node at a shell in the initramfs can be asked
nothing, and the machine would only be cut hard (#486).

## Why a hook, and not a better probe

Three things a hook can answer that `slab list <the device the cmdline names>`
cannot, all seen on hardware:

1. **The command line names one device; the slab may be on another.** The
   command line is a pallet member, identical on every machine that boots the
   image, so `rd.stormblock.slab=/dev/sda2` is a guess about enumeration
   order.
2. **A slab is not the same thing as a bootable disk.** One formatted and
   never filled answers `2047 slots, 2047 free` and boots nothing. A hook can
   check the ESP for a loader entry, and the kernel and initramfs it names —
   and `stormblock slab volumes <dev>` (#108) lets it check the boot volume is
   really in the slab, offline, without attaching anything.
3. **Whose disk is it.** Nothing in a slab superblock records an owner, so a
   disk moved between chassis is indistinguishable from one that was always
   there — and the hostname on it is the node CA's subject CN.

And one thing it can contribute rather than answer: **which drive is free**,
in `ZB_TAKEABLE`. The assimilation itself stays where it is — `boot-local`
implements it, and a hook has no business reimplementing that.

## Installing one

Either the hook's own installer writes it into the image, or the build does:

```bash
BOOT_HOOKS="/path/to/zeroboot" ./scripts/build-stormblock-initramfs.sh
```

**A dynamically linked hook is refused at build time.** There is no loader in
this initramfs, so a glibc build fails at boot as `not found` — on a file that
is plainly there, with the executable bit set, which is as misleading as an
error gets. Static musl, or a shell script.

## The node's record of itself: `system-data` (#355)

stormcos's `docs/SYSTEM-DATA.md` (stormcos#456) gives the shape. stormblock's
part is the volume and the install and boot records.

- **The volume.** `boot-local` makes `system-data` (ext4, 4 GiB thin, in the
  data half) when this boot has a local data half and the volume is not there
  yet. It is made after the appliance's slabs are quarantined, so its blocks
  land on the node's own disk. Every install keeps it (the data half is kept,
  #311, #349); only a node reset wipes it. A diskless boot makes none, because
  its data half is the appliance's clone, thrown away at the next boot.
- **The device.** It is exported as one more ublk device, after every other
  one, so no device index moves. Its path is written to
  `/run/stormblock/system-data.dev`, and the successor adopts it with the rest
  (the handover record names it).
- **Mounted by `/init`** at `/run/stormblock/system-data`, after the container
  mounts and before `switch_root`. `/run` survives the switch, so it stays
  mounted there for the services that write their parts (stormpump's boot
  timeline and kernel logs, stormdrive's drive history and assets). The
  kernel replays its journal at this mount, which is why the records are
  written through it, never into the volume offline.
- **What `/init` writes:**
  - `config/mounts.release`: the release's mount list as this boot read it
    (`/etc/stormblock/mounts`, #262), and `config/mounts.release.from`, where
    it came from. The kernel command line carries no mount list
    (stormcos#259).
  - `history/boots/<UTC time>.json`: one per boot, with `release` (the root's
    `VERSION_ID`), `tag`, `hostname` (the node's name as this boot set it,
    #560), `cmdline`, `local_disk` (the disk verdict and the storage
    inventory, #344, #345, #347) and `handover` (the slabs, devices and
    flow-over). The newest 500 are kept. A boot whose name differs from the
    last record's says `node name: X (was Y on the last boot): it registers as
    a new node`; a last record from before #560 has no name, and nothing is
    said against it.
  - `history/installs/<UTC time>.json`: the same record, for a boot that
    installed (its handover carries `installed`, the install report).
- A mount that fails is a `WARNING:`; the boot goes on without a record.
- This volume is the system class's kept data. The partner and customer
  classes are not split out yet: today they share the data slab with it
  (`docs/data-classes.md`, #356).

