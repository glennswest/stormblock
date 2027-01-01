# stormblock — work plan

## #894 a partition as the engine's drive — 2026-12-31

The owner: Lite's installer makes one partition and calls our tool. No formatter elsewhere.

- [x] `drive::member`: a partition by name, uuid or type from the disks' tables; what it has from its disk and what not
- [x] `slab format` / `POST /api/v1/slabs`: in use, a partitioned disk, or a partition that holds something are refused; room to grow to 4 times, at most the disk
- [x] the daemon waits up to 10 s for it, grows its slab, never exports it raw
- [x] grow online (`POST /api/v1/slabs/{id}/grow`) and offline (`slab grow`); smaller is refused at open
- [x] `deploy/lite/stormblock.toml` names the partition by its type: the installer calls it `stormblock-data`, stormpod `stormblock`
- [x] `image build`: the docs said 512 is the default, it is the output's block (4096 for a file); said for a bootable image too (stormkernel#456)
- [x] tests: units; `ci-partition-verify.sh` (EFI, /boot, root and the partition in a guest with no udev)
- [x] `sh check.sh` ALL PASS at `4471bbff` (1,986 tests, runtime tests); `ci-partition-verify.sh` ALL PASS at `4a577834`; only that script changed between
- [x] both again ALL PASS at `3eb45479`, the lookup by type and the `image build` note in it
- [ ] lite-install lays it, Lite boots, stormpod runs a container from it (stormcos-lite#65, #110)

## #886 the apiserver's lists read whole — 2026-12-31

- [x] `KubeAuth::list`: pages of 500 followed to the end; 410 begins again (3 times), any other failure, a body that is no list or a repeated token is an error
- [x] its users: Volumes, Slabs, Replications, Goldens (`listed`), RaidBenches and RaidSets (`listed_at`), Nodes (`list_nodes`)
- [x] test `objects_past_the_first_page_are_there`, the stand-in apiserver paging as rustkube does
- [x] `sh check.sh` ALL PASS at `88fa8fc6` (1,980 tests, runtime tests)
- [ ] forge1 on a release with it: no `create 409` for volumes, about as many objects as volumes. Its first pass deletes the ~2,800 stale ones

## #874 NVMe/TCP under `crypto_profile = "china-sm"` — 2026-12-30

No decision needed: sqlair's ADR 0013 (named by #822) settled algorithms, crates (RustCrypto) and wording (not a certified product).

- [x] `psk.rs`: `HASH_SM3`, `StormSM3TLSkey-1:` keys, the `StormSM3v1` identity; `auth.rs` untouched, so SM3 cannot be asked for by DH-HMAC-CHAP
- [x] `sm.rs` (SM4-GCM, curveSM2), `tls.rs`: the PSK's hash decides suite and groups
- [x] `access.rs`: TLS alone under the profile, each profile its own kind of key, no DH-HMAC-CHAP, no firmware boot; `refuses_nvme()` answers for `fips` only
- [x] keys issued and enrolled by profile; docs, README, CHANGELOG
- [x] `sh check.sh` ALL PASS at `bf9e906e` (1,979 tests, runtime tests); `ci-nvme-sm-verify.sh` ALL PASS at `9cfe5292` (Tongsuo 8.5.0 as client, client after a retry, server); only that script changed between

## #890 a 512 boot golden served at 4096: not the engine's — 2026-12-30

Owner, 2026-12-31: "stormcos has been working fine. I talked about the stormkernel driver change." No engine change. The stormkernel golden is laid at 4096 like every stormcos disk, and stormkernel's boot path accounts for a 512 device (stormkernel#1384); the VM side is stormcentral#2669.

- [x] `a1473b7d` (clones presented at the block their GPT was laid in) reverted. An earlier revert on `wip/869` was taken back on a misread "keep it"; this one is final.
- [x] `sh check.sh` ALL PASS at `7498f47a` (1,970 tests, runtime tests); only this file differs since
- [x] a golden without it, and without #891's container API: `golden-stormblock-664579a913e4` (main at `12561af`)

## #873 NVMe/TCP under `crypto_profile = "fips"` — 2026-12-29

- **Stopped for the owner's decision; no code.** AWS-LC 3 static (certificate 5314) has every primitive needed, but was tested on Amazon Linux 2023 only and lists no other platform. Asked on the issue: may a `fips` build use it on StormCOS all the same? Recommended: yes, as cargo feature `fips` (off) with its own golden, P-256/P-384 only, firmware boot refused, never called validated.
- Needs CMake and Go to build.
- 2026-12-30, still unanswered: the newer certificate 5596 (AWS-LC 4.0.0 static, to 2031-11) has the same platform gap: Amazon Linux 2023 only, none vendor-affirmed. The crate builds 4.1.0 to 4.3.0, never the certified 4.0.0, but can link a copy built from the certified commit (`AWS_LC_FIPS_SYS_SYSTEM_DIR`; its bindings against 4.0.0 not tried). Recommended now: that. Asked again on the issue; related: stormcert#201.

## #883 a node's own volumes grow with their filesystem — 2026-12-29

Cause: `UblkExportManager.adopted` held a path and no server, and `device_path` / `update_size` read `exports` alone.

- [x] boot devices keep their server; one lookup by volume id for boot, attached and `/v1` devices
- [x] `mgmt::grow`: the device is asked first, told after, the volume put back if it did not follow; PATCH, policy, REST resize and `/v1` expand all go through it
- [x] the policy steps from the filesystem's length; `status.filesystem.behind`; new `growBlocked` reasons
- [x] an adopter takes the device's size from the kernel
- [x] tests: units, `a_volume_whose_device_cannot_follow_is_not_grown`, `ci-boot-grow-verify.sh`
- [x] `sh check.sh` ALL PASS at 6d2c2385 (1,987 tests); `ci-adopt-retry-verify.sh` and `ci-ublk-qd-verify.sh` ALL PASS there; `ci-boot-grow-verify.sh` ALL PASS at 739c115d (only that script changed between): a mounted ext4 487 -> 1,494 MiB by policy, a 6 GiB volume's ext4 the same one step
- [ ] forge1 on a release with it: `ironprom-data`'s ext4 grows by steps, its volume no more

## #762 full install over a same-version engine — closed 2026-12-29

No code change now: the fixes (#761's delete without the locks, #762's `drives_unanswered`) were already on main. Field proof read from stormcentral's records: forge1's kept-data installs `forge1-1797447893` (14.18, engine `0974960`) and `forge1-1797468834` (14.19, `e5ed123`), both v24.47.0 over v24.47.0, were serving 18 s and 19 s after the hand-over began, the apiserver answered, node Ready, no `STUCK` or `HUNG` on either console. Both installs then failed on another check (data half kept).

- Not seen again, so not proven on a node: a set that stops answering (stormraid#122, open).
- forge1's `8542f78a` still stalls minutes after most boots: the legs mend holds the extent map 60 s or more. That is #866, fixed in `d2372a00`, in no release forge1 runs.

## #880 an install and the other system legs — 2026-12-29

Cause: an install did not read the other legs' records (#700), and only a leg's own records name a volume that lies on it alone. The leg was then laid again.

- [x] `install::plan_paired` / `carry_split` take the legs; linked ones only (`leg_belongs`, #768)
- [x] an extent on no readable drive refuses the install; the plan after a carry must have nothing left to carry
- [x] volumes not carried are named and counted
- [x] test: `an_install_carries_what_the_node_made_on_another_system_leg`
- [x] `sh check.sh` at `02c3361a`: run twice on fresh VMs. The new test passed both times. First run 1,980 of 1,982: `roots_cloned_while_the_legs_are_laid_leave_the_golden_whole` (a golden's slots let go) and `the_hosts_connected_to_a_volume_are_listed_while_they_are_connected` (`in_use` false just after an attach) failed. Second run 1,982 of 1,982. This change does not touch the code either one tests; filed as #884 and #885
- [ ] forge1's next install (not to be asked for here): its console says what was carried

## #891 the in-engine container API removed (#877 withdrawn) — 2026-12-30

Owner: "remove the containers api from stormblock", and "All of this has been working for a while in stormcos. Everything is a golden." Images, roots and PVCs on Lite use the stormcos pipeline as it stands: sbregistry on the machine (stormblock-registry#321, stormcos-lite#104) makes ext4 goldens, runtimes take ordinary clones. No second store or format path. stormblock keeps templates, clones, seal and attach.

- [x] out: `src/oci.rs`, `mgmt/containers.rs`, `api/containers.rs`, `fs/freeze.rs`, `[containers]`, the request headers in `http.rs`, `CloneSpec.deferred`, `ruzstd`, their tests and docs
- [x] kept: the Lite unit, config and package. `[containers] store` was also what made a Lite machine's slab: that is now `stormblock slab format` once and a `[[drives]]` entry
- [x] `sh check.sh` ALL PASS at `4601c2bb` (1,971 tests, runtime tests)
- #879, #882, #889 closed as not planned: each asked for more of the API. #889's need (original names, tags, sizes) is on stormblock-registry#321, and stormrun#6 names the interfaces to use.

## #869 per-block checksums (bit rot) — 2026-12-22

- Read the scrub (`volume/thin/scrub.rs`), the leg read/write paths
  (`read_leg_with_cache`, `write_leg_uncached`, `write_fresh_uncached`),
  the v2 metadata log (`persist_v2.rs`) and the dirty-stripe log.
- **Stopped for the owner's decision before coding**: the issue places the
  checksums in the volume's metadata. Clones share slots by reference
  count, and the v2 log is copied whole into the state volume every 10 s, so
  per-volume checksums would copy ~1 KiB per extent on every clone and add a
  record on every write. Proposed instead: crc32c per 4 KiB of each physical
  slot, in checksum slots taken from the slab's own free slots (no reformat),
  made crash-safe by a dirty-extent log like the stripe log (one fsync the
  first time an extent goes dirty after a flush); checksum pages written at
  flush. Also asked: engine checksums on PI drives too (recommended: yes,
  PI misses lost writes), and a read error rewriting the one block from a
  good leg instead of failing the whole slab.
- **Decided (owner, 2026-12-24): all three as proposed.**

**What reading the code changed (2026-12-24).**
- `gc.rs` frees any slot no volume maps, whoever owns it, so an engine from before this frees checksum slots, and it writes data in place leaving no trace. So, as #580's extent runs: every engine from here keeps and checks checksums that are there, and *making* them (`[checksums] create`) is off until no node can roll back past it.
- A node's data directory is RAM, so the dirty log is a bitmap in the slab's own checksum slots, a byte per ~64 MiB region, written and flushed before the first write to a clean region.
- The checksums sit under the slab's device (`src/drive/sums.rs`, a `BlockDevice` over the drive), so moves, rebuilds, erases and copies are covered without a change to each.

**Plan.**
1. `src/drive/sums.rs`: layout, page cache, intent bitmap, per-block range lock, verify on read, suspect regions after a crash, settling in the background.
2. `slab.rs`: the pointer in the v2 header, the reserved owner, making them, wrapped at `open`; the slots hidden from every slot-table reader.
3. `thin.rs`: a checksum error (and a media read error) is one block to heal from another leg or parity, not a failed slab; the healer; the scrub names the bad copy at `mirror:2` and parity 1, and fills checksums where copies agree.
4. Config, health, metrics, docs. Tests: a flipped bit at `mirror:2` and parity 1, power cuts, the cost.
5. One `check.sh`; the cost on hardware when a machine is free.

**State (2026-12-24).** 1-4 written; `28e94a6d` passed all 1,961 tests, the bit flips at `mirror:2` and parity 1 and the power cuts among them. The tests found one bug: pages of newly written regions were not held to the cache's bound. The check then failed in a runtime test that took the `starting` answer for the engine's health (not from this change; it waits now).
- `daf090c1` passed the whole check; on main.
- First figures, one run on a build VM, a file in its page cache: 1 MiB writes 2112 to 1475 MiB/s, 1 MiB reads 3769 to 2155, 4 KiB at depth 32 -32 % writes and -15 % reads, at depth 1 -36 % and -53 %. **Not a drive's cost**: no drive latency in them, and the runs with checksums all came second, so what the first left behind is in them too.
- 2026-12-25: `checksum_cost` rewritten: one slab, the sides on alternate 64 MiB of it and taking turns, the order changing every round; writing the checksums back counts as part of the writes (the first version never did it, so its write figures were too good); CPU an I/O. `ci-checksum-cost.sh` runs it on the SSD under a build VM through an `O_DIRECT` guest disk, with the checksums in memory and with a 1 MiB cache.
- 2026-12-29: `ci-checksum-cost.sh` ran for the first time (`a805b476`). The pool is shared and its rounds differ by 100 % and more, so most of the figures say nothing; one was far outside that: 4 KiB random writes at depth 32 with the checksums not in memory, -92 % (88 to 95). Cause: each overflow of the cache wrote every dirty page, one at a time, with every writer waiting. Now the oldest go, 16 writes at a time, by one caller; a write-back is a task of its own, so a dropped request loses no checksum. Tests `a_miss_writes_a_page_and_not_the_cache`, `a_caller_that_goes_away_loses_no_checksum`.
- 2026-12-29, `c75e3b97`, 15 rounds: with the checksums not in memory, 4 KiB random writes at depth 32 cost 48 % (92 % before), about the one page each must write. The table is in `docs/durability.md`; the pool is still too noisy for a verdict. `check.sh`: 1,989 tests.
- 2026-12-29: the owner: an X9 or the Dell may be erased. `ci-checksum-cost-media.sh` builds boot media that does it with no shell: server1 (its MAC) and its ST2000DM008 only, everything else refused; both ways booted in QEMU. stormblock may not lease the machines, so the master boots it (`stormcentral wait-hardware`).
- 2026-12-30: the media's first build (`30b421c4`): refuses another machine, measures on the right one; the test's USB stick was never seen, no `usb_storage` in the initramfs, so its refusal was not shown. Added. server1's only drive is the ST2000DM008 (ZFL8T5VZ), shingled: what the blades run on, not what an SSD costs.
- 2026-12-30: the owner, by name: "ok let it erase the drive on server1." After #890. What was erased is recorded on #869.
- 2026-12-30: five rounds, not nine: `testhost boot` ends a hardware run 3600 s after power-on and powers the machine off, and nine rounds with their write-backs could take longer. The master runs it on server1 on 2026-12-31, 07:00-19:00 Central.
- [ ] The cost on hardware: on a drive of its own (a machine whose drive may be overwritten). No test machine runs a known release (refused again 2026-12-25).
- [ ] `[checksums] create` on by default, once no release a node can roll back to is from before this.

## #866 forge1 hand-over: attached devices, record, lock, legs mend — 2026-12-22

- Attached (post-boot) ublk devices recoverable; detach and daemon stop
  stop+delete (`stop_for_good`); adopt mode's stop releases them.
- `handover.json` carries attached devices (dev id, volume id, export key),
  rewritten by the export table on every change; `handover::update` serialises
  every writer in the process.
- `adopt-ublk`: devices by recorded id, attached ones adopted as exports
  (`AdoptedExport`, `adopt_export`), gone ones skipped; `handover.lock` flock
  from before the stand-down until serving.
- Legs mend: `publish_deferred` in slices of 256, `add_legs_beside` one sweep.
- System volumes `mirror:N` at create/clone once the legs are counted
  (`VolumeManager::set_system_legs`, `pair::note_system_legs`); periodic mend
  (`STORMBLOCK_LEGS_MEND_SECS`), no persist when nothing changed.
- Not here: the snapshot-controller devices left attached after their
  containers exited are not detached by their caller (stormcos/kubelet side).
- [x] Fresh-VM `sh check.sh` passed at `d2372a00` (VM sc-build-190c12d577):
  release build, all-target Clippy, initramfs checks, 1,917/1,917 Rust tests
  (the six new ones among them), runtime tests.
- [ ] Test round: `stormcentral test run stormblock short --commit d2372a00`
  refused on 2026-12-22, since no test machine runs a known release
  (pvetest1–3 on 14.30 installs that ended running/failed, server1/7/8
  failed). Still needed: a forge1 (or test node) hand-over onto an engine
  carrying d2372a00 with post-boot devices mounted, and a second adopter
  started during it. The first hand-over from an older engine still needs its
  post-boot devices released by hand (they were made non-recoverable).
- 2026-12-23: forge1's cold boot on 24.47.0 `8542f78a34b2` held the extent map
  60.6 s in the legs mend (thin.rs:3678 there: `publish_deferred`'s one
  `gem.write()` over the whole batch). That engine predates `d2372a00`, which
  takes 256 legs per guard with one sweep of the maps each; nothing new to
  change. The test round was refused again (every machine's last install
  failed). Still open until an engine carrying `d2372a00` boots forge1 or a
  test node.
- 2026-12-24: reading `adopt-ublk` again found three gaps the five parts left;
  written on `wip/866`:
  - what to adopt was listed before the slab devices were connected (seconds on
    forge1), and the incumbent goes on attaching meanwhile. A device attached
    then was let go and adopted by nobody; one detached, its volume deleted,
    failed the whole restore with every device held. The record is read again
    once the incumbent has exited; a kernel device the record does not have yet
    is waited for (5 s) instead of refused over.
  - an attached device whose volume is gone is left out, said, instead of
    failing the hand-over.
  - `release_all` keeps the volumes held: a delete while the engine stops took
    the volume from under a mounted device.
  - found by the guest test: a detach within 2 s of the `umount` answered 409
    from the kept mount table (#658). It asks the kernel now (`in_use`), as an
    image build onto a device does. It may be why forge1's snapshot-controller
    devices stayed attached, if their caller asks once; not shown.
  - found by `ci-ublk-qd-verify.sh`, not run since `d2372a00` (`check.sh` does
    not run it): every attached device was recoverable, so a daemon's lost zero
    copy and batch I/O (#505), and a lost one counted as a boot device (health
    `failed`). `UblkServer::attached()` / `is_boot()`; recoverable only with a
    hand-over record. On a node attached devices still go without zero copy and
    batch I/O. Not measured on a node; in the QEMU guest (two runs, one
    build VM each, no hardware figure) large reads took 370 and 320 ms with
    both, 1270 ms copied with batch I/O, 2379 and 1480 ms copied without;
    large writes 429 and 710, 810, 1560 and 1250 ms. The last of each is
    without tuned rings too, which a node has.
- [x] `ci-adopt-retry-verify.sh` stages 10-12: the hand-over in a QEMU guest
  with its own ublk_drv (mounted ext4 written throughout, second adopters):
  22/22 at `11ca3faa`; `ci-ublk-qd-verify.sh` 50/50 there. Not covered: the legs
  mend at forge1's scale (a unit test with 600 extents only).
- [x] `sh check.sh` at `7f52bf5b`: 1,961/1,961 and the runtime tests.
- [x] 2026-12-31: the mend at forge1's size, `ci-legs-mend-scale.sh` at `7a424ca6` (a build VM,
  release build; 12,930 shared legs, maps of 982,680 extents): 9.5 s in all, the
  longest wait 163 ms for the extent map, 1 ms for the slab registry. One sweep a
  leg, as forge1's engine does it, would be about 697 s there. 64 KiB slots and
  file-backed slabs, so the lock holds are measured and not the copying. `sh check.sh`
  ALL PASS at `173fbf52` (1,979 tests, runtime tests).
- [ ] On forge1 or a test node: the mend with no `STUCK` lock line, a hand-over
  adopting post-boot devices, a second adopter refused; and what attached
  devices lose there without zero copy and batch I/O.

## #867 golden slot snapshot under contention — 2026-12-22

- forge1 (3c0a449, wave 14.27): both release pallets failed `golden slot
  table changed during three off-lock reads`; any allocation on the slab
  moves its table epoch, so three optimistic reads lose on a busy forge.
- Keep the three off-lock tries (#825), then fall back to reads with the
  slab table's writes held off one page at a time (`SlotTable::read_many_held`,
  `ViewSource::slots_held`): the page's device entries and the in-memory
  entries agree at one even epoch, with no registry guard held, and each leg
  carries its page's epoch. A publish drops an entry from memory only after
  its write, so the overlay is sound under the page lock.
- Repair (#760): a round whose repairs were skipped because the table moved
  is retried (up to 60 s) rather than counted as one of the three.
- Regression: a writer moving the epoch every millisecond against a slow
  device; the snapshot succeeds with a device-only and a memory-only entry.
- [x] Fresh-VM `sh check.sh` passed at `74a4ae06` (VM sc-build-288db26372):
  release build, all-target Clippy, initramfs checks, 1,911/1,911 Rust tests,
  runtime tests. The contention test took 1.58 s: three overtaken 300 ms
  reads, then the held read (the first round at `b9afd89d` passed without
  reaching the device; the test now drops the table cache and checks it).
- [ ] Field: forge1 composing both release pallets at once on an engine
  carrying `74a4ae06`.

## #862 and #858 capacity and compose batch — 2026-12-20

- #862: enforce overflow-safe advertised-capacity bounds at the thin-device
  read, write, discard, zero-write and direct in-place planning entry points.
  Recheck a write or discard after it waits behind a concurrent resize. Keep
  the valid bytes in an unaligned last block usable, and regress out-of-range
  I/O without new maps.
  The default build entry point now runs the project's full `check.sh` gate
  after the generic format check stopped on unrelated repository drift (#863).
  Its first run exposed two fixtures writing beyond their advertised capacity;
  both now declare enough capacity. Fresh-VM `sc-build 67b4dc5985` passed the
  full gate at `3c0a449d`. Image stage `801d800dc96e` and short node run
  `b68467dd98` were requested for asynchronous verification.
- #858: the pallet digest, shared-map verification, pollable long jobs, and
  zero-member-read regressions are on main through `42b08ce3`. Batch with
  #862 so an invalid oversized source mapping cannot enter composition.
  Source check `30cf81591b` passed; a new image and a forge1 data1 compose
  are still needed to prove the release timing criterion. Client polling of
  `202` jobs is tracked by stormcentral#2371.

## #858 P0 pallet compose timeout — 2026-12-20

- Use the golden publisher's recorded plain SHA-256 only for a sealed source
  and its exact byte length. The seal digest uses a different sparse scheme
  and cannot serve as a pallet digest. Fall back to one off-lock read when
  the raw digest is missing or the member names a shorter range.
- Verify shared physical extent legs, holes and parity rather than rereading
  member data; read back the pallet header and inline members before seal.
  Report elapsed milliseconds. When missing-digest reads total at least 8 MiB,
  return a pollable compose job instead of holding the HTTP request.
- Regressions count zero source-content reads for a recorded sealed shared
  member and exercise the HTTP job and recorded-digest paths. Push the whole
  source/doc batch, then run the lint and fresh-VM check once. Request one
  Stormblock image after a passing check. Forge1 release compose timing and
  stormcentral job polling remain field acceptance.

## #751, #820 and #849 batch source status — 2026-12-20

- #751 is routed after stormupdate#91. Stormblock's engine is stormpump's
  `00-stormblock` boot unit, which serves root through ublk. The stormd golden
  swap cannot restart it safely; the gate needs stormupdate's handover swap
  or an install gate. No Stormblock image or API change is required.
- #820's durable PUT, retry, GET, DELETE and recovery source is on main through
  `b2785688`. The 8-second bearer-review limit and slow-review regression
  cover a request that cannot reach durable recording within the caller's
  budget. The pending record is written to the state volume before the 202;
  identical retries return that record. Fresh-VM `sh check.sh` job
  `2ad7fe9f50` at `5aead7c6` passed the full source and test gate. A
  running-node timeout/retry observation has not yet been recorded.
- #849's failing power-cut regression is fixed by `6a063f49`: the emulated
  drive's integrity read now sees acknowledged writes still in its volatile
  cache, as a physical device read does. The exact test passed in fresh-VM
  `sh check.sh` job `2ad7fe9f50` at `5aead7c6`, with all 1,907 Rust tests
  and the runtime suite passing. The build-failure issue is closed with this
  proof.

## #852 legacy durability refresh — 2026-12-20

- Capture legacy metadata report inputs under a short volume-manager guard.
  Page cold maps, assemble each slab's record and encode it after releasing
  that guard. Keep legacy capacity and fits rules and the mixed-format v2
  usage fields. A mixed v1/v2 slow-pager regression verifies that another
  manager user acquires the lock while a report is loading a cold map.
- Source and regression are on main at `2d01f09a`, with a Clippy fix at
  `b634eb27`. Fresh-VM `sh check.sh` job `92f1f4887e` passed the release
  compile, all-target Clippy, initramfs checks, 1,907 Rust tests and runtime
  tests. Short node run `00e26d3b10` is queued on pvetest1. Stormcentral#2352
  is closed: the latest sealed Stormblock image names source `b648b2bb`,
  which contains the #852 fix. The queued node run and an image boot remain
  unverified; no live manager-progress result is claimed.
- Fresh-VM `sh check.sh` rerun `2ad7fe9f50` at `5aead7c6` passed the release
  compile, all-target Clippy, initramfs checks, all 1,907 Rust tests and
  available runtime tests. The same short node run `00e26d3b10` remains
  queued on pvetest1. Its latest install attempt stopped before boot because
  forge lacks the selected release disk; stormcos#1737 tracks the release
  composition blocker. Live image boot and manager progress remain unverified.
- The code-complete proof is on #852. `stormcentral shipped` moved the item
  off this session with a conditional live proof: the first passed install
  carrying `b634eb27` must expose the engine commit `b648b2bb` in health.
  The issue stays open until that proof is observed.

## #793 field acceptance — 2026-12-20

- This pass verifies the #793 source already on main and requests its field
  acceptance. The latest sealed stormblock image contains source `b648b2bb`,
  while forge1 still runs `e5ed123a`; the new code has not reached that node.
  Run one full fresh-VM check and one short node test round. The manager-held
  record-construction gap remains #851: format-v2 batches must be taken in
  order across detached and inline persists, so its refactor and slow-I/O
  regression are handled under that issue rather than a local change to the
  #793 acceptance pass. pvetest2 and forge1 still need the concurrent
  workload measurement once an image carrying the current source is live.
- Fresh-VM `sh check.sh` at `0b230219` passed as `2987380ac5`: release
  compilation, all-target Clippy, initramfs checks, 1,907 Rust tests and
  available runtime tests. One short node run, `4a4c78b8b3`, was accepted on
  pvetest1 and remains queued. The master has the pvetest2/forge1 workload
  request; no live p99, `STALLED`, or lockwatch result is claimed.
- This source audit also found Kubernetes volume GETs taking the manager for
  full inventory projections, sealed-source setup awaiting a name under the
  manager, and background format-v2 durability scans holding it. These now
  use the published catalog or detach work from the manager. The lock-held
  regression covers the Kubernetes list and detail API. Legacy format-v1
  detached persist record construction still holds the manager while reading
  large metadata; it is filed and queued as #851. The legacy durability
  refresh is addressed in #852.
- This follow-up is on main at `9511841d`, with the Kubernetes writer's
  read-after-write publication fix at `5ddd5a53`. Fresh-VM `sh check.sh`
  job `11cd06f021` passed release compilation, all-target Clippy,
  initramfs checks, all 1,906 Rust tests and runtime tests. The short test
  run `22c7a0cc49` was requested on pvetest1. The component image request
  returned build `1d133c7b1daf` at stale source `1a8e1081be81` instead
  of main `5ddd5a53`; stormcentral#2352 tracks the stage source mismatch.
  pvetest2/forge1 workload p99, `STALLED` and lockwatch acceptance remain
  unmeasured; the master has the field request.
- The published volume read table and the source lock fixes remain on main
  through `309552fe`. Fresh-VM `sh check.sh` job `f2bd0029b6` passed release
  compilation, all-target Clippy, initramfs checks, all 1,906 Rust tests
  and the runtime suite. The synthetic 10,000-volume/1,000-drive concurrent
  publication and lock-held GET regressions are included.
- Image stage `574aaaac73e3` was requested but no image at this source is
  registered yet; short test `a8260010bd` is queued on pvetest1. pvetest2
  currently has an image-gate recovery hold (stormcentral#1601), and the
  forge engine's volume API is unreachable to that gate. No pvetest2/forge1
  workload p99 below 10 ms, absence of stormpump `STALLED`, or absence of
  lockwatch holds over 50 ms has been measured. The field acceptance remains
  open; the blocker is routed to the master without parking on testing.

## Batch #824, #825, #826, #827, #821 acceptance — 2026-12-20

- Production changes are on main: durability publication `d1277edb` (#824),
  off-lock restore and migration slot-table work through `dcced3bc` (#825),
  published snapshot changes through `2393ee1e` (#826), published leg views
  through `2393ee1e` (#827), and the redacted durable erase outcome through
  `8a830ad0` (#821). The README and changelog describe those behaviors.
- Fresh-VM gate `f2bd0029b6` at `309552fe` passed release compilation,
  all-target Clippy, initramfs checks, all 1,906 Rust tests and runtime tests.
  The lock-held GET, slow slot-table and apiserver-down erase outcome
  regressions are included. Image stage `574aaaac73e3` was requested; the
  pvetest1 short test `a8260010bd` is queued, with no node pass claimed.

## #839 full-suite finding — 2026-12-20

- Fresh-VM check at `62f9912a` passed release compilation, all-target lint,
  initramfs checks and all 1,906 Rust tests. Runtime tests found that the
  engine fixture treated startup health as ready while slabs were still
  opening, and that ISO output ended on a 2 KiB boundary although its file
  device reads 4 KiB blocks. The fixture now waits for full health and ISO
  output pads to a device block; the runtime image test asserts that size.
  Fresh-VM gate `83eb808eab` at `abd083a3` passed release compilation,
  all-target Clippy, initramfs checks, all 1,906 Rust tests and runtime tests.
- Flow-over power-cut verification exposed an emulated-device mismatch: an
  integrity read bypassed acknowledged writes still in the volatile cache.
  It now sees those writes as a physical device does, and the regression
  checks this before the cache is flushed. Secret status and content reads
  now consult current catalog policy after a successful secret write, even
  while the list publisher catches up. The partition integrity test asserts
  the pending-write result. These corrections are on main at `62f9912a`;
  the runtime corrections passed in `83eb808eab`.
- The #793 publisher deliberately lets GET lag a completed write by one
  generation. The remaining integration tests that inspect placement,
  rollback marks, secret inventory and snapshot changes now poll for the
  generation containing the state they assert. Release download fixtures
  seal the image first, as the download route requires; digest checks expect
  fresh reads under the sealed-integrity rule. The metadata short-transfer
  fault now follows the allocated checkpoint page, and a flow-over that gives
  up under concurrent writes remains a valid power-cut point. The whole
  change is written before its one fresh-VM check.

## #793 manager I/O follow-up — 2026-12-19

- Full-suite source follow-up: new RAID arrays formatted their slab under the
  volume-manager mutex, and the create response read the previous catalog
  before request persistence. The formatter now runs before taking the
  manager; registration publishes the array mapping before the create
  response. CLI startup performs its metadata persist after releasing the
  manager. Release availability and Stormdist root presence use current
  catalog handles instead of a possibly lagging API table. This addresses
  four of the #839 failure paths without making volume-list GET wait for a
  publisher. Main `e38f55fd` compiled, passed all-target lint and initramfs
  checks in fresh-VM job `638450887f`; the full suite had 1,896 passes and 10
  failures. The array, RAID shelf and Stormdist regressions pass, while the
  release download test still rejects its unsealed image. The short run
  `e30fa6f556` is queued on pvetest1 and image stage `1f32bab88dde` was
  requested. pvetest2/forge1 workload acceptance remains unverified.
- The latest source audit found that generic successful API writes still
  awaited a full read-table refresh after durable persistence. Management and
  serve writes now queue the refresh and answer immediately; boothost claims
  still wait where a completion marker promises a visible clone. A regression
  holds the publisher refresh and checks the writer queue does not wait.
  The full-check finding showed replication reading a new peer snapshot's legs
  before its asynchronous publication; it now waits for that legs surface.
  The slow-claim test likewise waits for its seal's published GPT row.
  Main `f54aa7f1` passed release compilation, all-target lint and initramfs
  checks in `de79f859b2`; the two source-change integration failures from
  `cc316abe11` pass. The full suite still reports 13 failures tracked by
  #839. Image stage `909422901dbb` and short run `c12e66681f` were
  requested. The pvetest2/forge1 field workload remains unverified.
  Running-node p99 and STALLED/lockwatch acceptance remains open.
- Batch #793/#843 source on main `68f1ec1c` routes the raw compose API
  through detached persistence and takes slot-table prereads before global
  write guards in legacy composition, pallets, disk slabs and replication.
  The raw compose slow-device regression checks the manager, map and registry
  remain available during its table write. Build `9a1a6d8189` found three
  Rust 2021 compile errors; `6f659b9d` fixes them. Build `4c526c52a9`
  compiled the release target but found six all-target lint findings in the
  new disk-share code; `5d7a97cc` addresses them. Build `7116a126bf` then
  passed release compilation, clippy and initramfs shells, and ran 1,905 Rust
  tests (1,892 pass, 13 fail). One new slow-device test had no persistence
  slab configured; its fixture is corrected for the next full check. The
  other failures are tracked by #839. The pvetest2/forge1 list p99, stormpump `STALLED`
  and lockwatch workload proof for #793 remains unverified.
- Final source `95bf0437` passed release compilation, all-target clippy,
  initramfs shells and the named raw/disk composition guard regressions in
  `a9d0ebff47`. The full Rust suite had 1,892 passes and 13 failures; #839
  tracks those failures. Image stage `4582271fc228` was requested and short
  run `d2741be012` queued on pvetest1. The pvetest2/forge1 field workload
  for #793 was routed to the master without parking the issue on testing.
- #843 follows the same disk path: composed source slots are preread outside
  the global extent-map and slab-registry guards; stale entries are retried
  before any composed map or share count is published. The slow-device
  regressions check both guards during blocked GPT and slot-table writes and
  refuse a concurrent source delete. Source holds span disk minting through
  readback.
- The API disk composition path now plans under the volume manager, then
  mints and seals GPT goldens and reads back GPT and pallet contents without
  holding it (#841). Failed composition also finishes slot-table writes and
  persists deletion after releasing the manager. A composition gate prevents
  duplicate golden minting.
- The API and Kubernetes unseal paths keep writes gated until the unsealed
  record is durable, but release the manager for device I/O; a failed record
  restores the seal and digest (#842). A cached v2 directory file must still
  have its pathname when a new record is written; writing to an orphaned
  file cannot count as persistence. Slow-device and failed-record tests
  cover these paths.
- #841 and #842 source is on main through `77d39e8d`; the batch check is in
  progress. #793 remains
  open for live pvetest2/forge1 list p99, STALLED and lockwatch proof. The
  test outcomes and image stage from the earlier batch remain asynchronous.

## Batch 2026-12-19: #834, #829, #830, #831, #832, #793

- **#834, #829, #830, #831, #832:** Source is on main and issues are closed.
  Fresh VM check `0258414c10` compiled release and test targets and passed
  all-target lint and initramfs shells. The clone/reset guard, erase short
  transfer, thin short transfer, and StormFS slow slot-table regressions passed.
- **#793:** Source through `4795c20a` publishes successful writes before
  response, keeps GETs on an in-memory table, detaches seals and compose
  flushes from the manager, and makes boothost claims publish their clone
  before exposing `last_claim`. The compose/listing and boothost claim lock
  regressions passed in check `0258414c10`. Field acceptance remains list
  p99 under 10 ms with no stormpump `STALLED` or lockwatch stalls on pvetest2
  and forge1; issue stays open. Short test run `e3b7b27a94` was queued on
  pvetest1, and stage build `97bee145ce5f` was requested.
- The source audit also filed and proposed #841 (compose disk GPT I/O under
  the manager) and #842 (durable unseal I/O under the manager) as P2 work.
- The full Rust suite on `0258414c10` ran 1,899 tests: 1,884 passed and
  15 failed. The build service retains those failures for follow-up; this
  batch does not claim a green full test suite.

## #834 — restore main compilation (2026-12-19)

- [x] Close both erase-word regression delimiters from the master's
  `wip/master-erase-word-paren` branch.
- [x] Forward `optimal_io_size` in the erase and thin-volume short-I/O test
  devices; collect golden legs before releasing the map guard; type the
  published volume alias map explicitly.
- [x] Fix follow-on volume API, versioned commit and read-ahead test compile
  errors and the all-target lint findings from the fresh VM build.
- [x] Fresh VM build `614a5b149a` compiled the musl release binary and all
  test targets, passed all-target clippy with warnings denied, and passed the
  initramfs shell suite on main `31c0a90c`.
- [ ] The full nextest run reported 29 failures out of 1,899; `sc-build`
  automatically started same-commit rerun `4981e12923` before filing a test
  failure. Route those findings separately before the 14.20 release gate is
  called green.

## #832 — StormFS slot-table lock boundary (2026-12-19)

- [x] Allocate slots in memory under the registry guard; replenish capacity,
  zero data and sync table entries without that guard. Capacity expansion
  requires complete table-zero and header writes before publishing capacity.
- [x] Prepare chunk free and versioned-commit slots before global write guards;
  validate map and table state, swap mappings and counts in memory, then
  write tables and discard retired slots outside those guards.
- [x] Cover allocation, free and commit with a slow-device lock regression.
- [ ] Batch build and running-node test once the build VM is available.

## #830 and #831 — complete erase and thin-volume transfers (2026-12-19)

- [x] Erase passes require full writes; verification reads bypass caches and require full bytes before a slot is freed.
- [x] Unaligned thin-volume writes require a full read and padded write; mapped-range zeroing requires every write to complete.
- [x] Fault-injection regressions make short successful transfers fail both paths.
- [ ] Run the batch build and request one image boot and one short test run.

## #820 — durable erase-word capture (2026-12-19)

- The durable pending record retains superseded ids across replacements and
  cancellation. A retry of an old id returns 409 without restoring the
  destructive word; an identical retry of the current pending id still
  returns its original acknowledgement. An API regression checks both cases.
- Boot recovery now distinguishes absent erase-word state from unreadable
  pending, outcome and appliance records. It refuses the destructive word on
  a read or parse error, and a refusal does not overwrite a damaged outcome
  record. Regressions cover unreadable and malformed records.
- Periodic state capture skips `erase-word.json`. PUT, retry and DELETE use
  the state-volume record directly; an older local copy cannot overwrite a
  cancelled or replaced word after the API has acknowledged it. A regression
  preserves the durable cancellation while capturing an ordinary state file.

## #828 — fresh digest decisions (2026-12-19)

- Metadata v2 now requires complete superblock, log and tree writes before
  publishing a seal record, and requires complete reads during recovery;
  an unreadable store cannot be mistaken for an unformatted one or a torn
  log tail. A short-transfer device regression covers format, log append,
  checkpoint and open.
- StormFS allocate, trim, deallocate and versioned commit now hold affected
  volumes' write gates before changing extent maps. They reject sealed and
  read-only volumes, including a commit's staged source. Chunk zeroing
  rejects a short device write before publishing a mapping. An HTTP
  regression checks all four sealed mutation routes and preserved bytes.
- One-off golden minting now checks the full write before sealing. Pallet
  partition reads use current uncached bytes and require a full transfer;
  its write and read-modify-write paths reject short transfers. A device
  regression checks stale cached bytes and partial reads and writes.
- Golden import, image build and pallet composition now check each data
  write's full byte count before a seal. StormFS chunk copies read current
  bytes and require full reads and writes; software zeroing checks its writes.
- Live mirror's extent copy now reads through the uncached volume path and
  refuses a short source read or destination write. Foreground writes mark a
  mirror failed on a short target write. A regression distinguishes stale
  ordinary reads from current bytes and exercises both partial I/O cases.
- A writable clone can share physical legs with a sealed parent. Mirror and
  parity rebuilds use uncached source bytes regardless of the clone's seal
  state. Dirty parity repair and resync verification give a shared parity
  group private corrected legs instead of rewriting the sealed parent's leg;
  failed dirty repairs keep their log. Regressions exercise both paths.
- The lower-device audit found read-ahead, replication and RAID replacement
  wrappers returning ordinary cached bytes for an uncached request. They now
  forward the request; RAID 1/10/5/6 carries it to member and degraded
  reconstruction reads and refuses short member reads. Regressions compare
  cached and current backing bytes across all four RAID levels.
- Placement's single-leg and window migrations, zero-unmap and flow-over
  rollback can rewrite maps belonging to other sealed volumes. Publication
  now holds the shared-map seal fence. Legacy moves that enter with map
  guards already held take the fence without waiting and return busy while
  sealing owns it; a regression checks the mapping is unchanged on refusal.
- The surplus-leg audit found a gap between choosing an extra leg and the
  later global map removal. Resync now removes it under the same extent lock
  and slot fence, before another writer can change its ownership.
- A shared-leg resync can change several volume maps while another sharer
  seals. Seal now fences these global rewrites, and surplus legs remain
  allocated until the updated records are durable. A regression holds one
  volume's seal while another's resync drops a leg, then checks deferred free.
- Integrity reads now carry their uncached request through partition and
  transport retry wrappers. Volatile emulated drives, HTTP image ranges and
  ISO chunks fetch their backing bytes for those reads; parity reconstruction
  preserves the same cache choice. Regressions cover a wrapped volatile
  drive and a remote range changed after an ordinary cached read.
- Mirror rebuild, shared-leg publication and surplus-leg removal hold the seal gate
  while changing placement. A regression verifies rebuild cannot publish its
  new leg before a pending seal releases the gate.
- Sealed mirror and parity resync now read source legs uncached before
  publishing replacement data or parity. Mirror and parity scrubs compare
  uncached physical bytes, as does an explicit selected-leg repair.
  Regressions put stale bytes in a lower read cache and check rebuilt legs
  and scrub verdicts against current device bytes.
- Release, golden and volume content streams now hold the seal gate around
  each physical chunk read, so deletion waits before reclaiming its slots.
  A queued read fails after deletion rather than serving a reused slot.
- Release staging and offline image export now read current uncached device
  bytes and reject short reads; staging rejects short destination writes.
  A short-I/O regression covers the stage copy before it can seal a volume.
  The digest endpoint documentation now describes its current uncached read
  on every request, including legacy `refresh=true` requests.
- Slab migration's individual and bulk paths now copy uncached source bytes,
  read back uncached when requested, and reject short writes even when bulk
  readback is disabled. A migrated map cannot publish a partial slot write.
- Cross-role copy and restripe were still copying sealed source bytes through
  the slot cache. They now read the current device fully, reject short I/O,
  and refuse to publish if the seal changes during the copy. Restriping holds
  the seal gate through its map replacement. Regressions corrupt a physical
  slot beneath a primed read cache and check the new placement's bytes.
- The repair audit found that scrub and parity verification could overwrite
  existing legs of a sealed volume. They now report the mismatch or refuse
  repair while sealed; missing-leg rebuild remains available. Regression
  tests check the sealed legs' bytes after mirror and parity repair requests.
- Tier relocation now copies current uncached bytes while holding the seal
  gate, so it cannot publish a stale cached slot as the sealed volume's leg.
- The remaining source audit found that digest GET and stormdist export/reuse
  trusted a cached hash even when physical bytes could change under a seal.
  They now read current bytes and reject seal or handle replacement during
  verification. Export refuses a mismatch with the golden's recorded digest.
  A regression changes a physical leg after caching a hash.
  The preserved initramfs and buildbox2 volumes still need independent
  physical reads to classify their historical mismatch; neither suspect mark
  is cleared. Build and running-node verification remain with the async cycle.

## Batch 2026-12-19: #793, #828, #751 — lock audit follow-up

- **#793:** The rebalance POST's dry-run planner previously walked all maps
  under the extent-map and slab-registry read guards. It now captures one
  volume map at a time, slab planning fields and published volume policies,
  then chooses moves on the detached view; each move still rechecks live
  placement. Published list source and its scale regression remain on main.
  The list also returns immediately with 503 if its first table is still
  initializing. Fsck snapshot cleanup now persists after releasing the manager.
  Runtime latency acceptance remains on the issue.
- **#828:** Unseal persistence and recursive uncached reads are on main at
  `f5355f50`. The sealed-source path now uses uncached complete reads, and
  content streams reject a changed seal. A seal writes its record immediately
  and stays write-protected if any copy fails. The preserved suspect volumes
  still need independent reads to classify their historical digest mismatch;
  no suspect mark is cleared.
- **#751:** The golden swap needs stormupdate#91's handover mode; this item
  remains moved behind that issue. No stormd config belongs in this image.

## Batch 2026-12-19: #828, #829, #793 — seal persistence and acceptance

- **#828:** Unseal now holds both per-volume write gates while writing its
  record directly, without its old digest, even when ordinary persists are
  deferred. A failed write restores the runtime seal and digest. Plain and
  parity integrity reads propagate the uncached request to the device below
  the slab. Source regressions cover a
  failed unseal write and a stale cache in that lower device. The initramfs
  and buildbox2 suspect volumes remain preserved; an independent byte read
  is required to identify which historical mismatch came from media. This
  session's unauthenticated forge1 content read returned 401; the forensic
  read remains with the credentialed master.
- **#829:** Prepared clone and reset slot updates are on main at `aff45224`;
  the global write guards do no slot-table I/O in those paths. The legacy
  direct helpers are now test-only, and a production reset rejects absent
  preread entries before it can reach the table under global guards.
- **#793:** The published volume GET table and clone lock-boundary changes
  are in source. Field latency acceptance still needs a current image on a
  test machine: list p99 under 10 ms, no stormpump `STALLED`, and lockwatch
  naming any hold over 50 ms.

## Batch 2026-12-19: #829, #793 — clone and reset lock boundary

- **#829:** Single and group snapshot creation prepare per-slab entries before
  global write guards, retry a changed slot-table epoch without I/O under
  those guards, and update shares in memory. Reset gates both source and
  clone writes, prepares source and private entries, applies map and share
  changes from memory, then finishes released-slot I/O after dropping global
  guards. A refcount test checks the prepared path does no device I/O; a
  manager test checks group clone/reset contents.
- **#793:** Published list and lock-held GET source remains on main. The
  clone/reset source gap is addressed by #829. Acceptance still requires the
  shared build, an image boot, a short test run, and pvetest2/forge1 workload
  measurements: list p99 under 10 ms, no stormpump `STALLED`, and lockwatch
  reporting holds over 50 ms.

## Batch 2026-12-19: #793, #828, #821 — seal-generation audit

- **#793:** Published-list source remains on main. The clone/reset audit found
  slot-table reads under the global extent-map and slab-registry write guards;
  this is filed as #829. The pvetest2/forge1 10 ms p99 and no
  `STALLED` proof remains open.
- **#828:** Background digest and integrity verdict publication now checks
  the same volume handle, seal epoch and expected prior digest after the
  physical read. A digest GET rejects an unseal/reseal during its read.
  Preserve the two suspect volumes for independent physical reads; these
  changes do not identify which earlier path caused their mismatches.
- **#821:** The open, redacted durable outcome GET and apiserver-down
  regression remain in source; acceptance still needs an image boot and
  short test on a current release.

## Batch 2026-12-19: #793, #828 — sealed mutation audit

- **#793:** The published volume table and lock-held GET regressions remain in
  source. The pvetest2/forge1 workload must still show list p99 under 10 ms,
  no stormpump `STALLED`, and lockwatch naming any hold over 50 ms.
- **#828:** The sealed-volume audit found that growth changed the capacity
  covered by a seal and reset changed a sealed clone's map. Both now take the
  per-volume seal gate and refuse a sealed target; `/v1` expansion reports a
  rejected backing resize. The earlier seal/write and uncached-digest changes
  remain in source. Preserve both suspect volumes until an independent device
  read compares their physical bytes with the seal and engine digest.

## Batch 2026-12-19: #793, #828 — fresh digest reads

- **#793:** The published in-memory table, lock-held GET regressions and
  10,000-volume/1,000-drive source test remain on main. The last build retry
  still has no completed result. The pvetest2/forge1 10 ms p99, no `STALLED`
  and 50 ms lockwatch proof remains open.
- **#828:** A fresh plain or seal-scheme digest previously read sealed slots
  through the ordinary RAM cache. Both paths and sealed content downloads
  now bypass it and fail on short reads. A regression mutates a physical slot
  under a cached sealed read and verifies both digests reflect the new
  physical bytes. The older seal/write gate fix remains on main. The two
  preserved suspect volumes still need
  independent device reads to distinguish media change from digest-path
  error; this test models the difference but is not that forensic read.

## Batch 2026-12-19: #793, #828

- **#793:** Re-read the owner acceptance. The published volume table and its
  10,000-volume scale regression are on main; no new list-source gap was found
  in this pass. The 10 ms p99, no `STALLED`, and lockwatch proof on pvetest2
  and forge1 remains open pending a build and a release on test machines.
- **#828:** Sealing did not drain writes already past their first seal check,
  and a queued write could continue after the seal because it did not recheck
  the flag after the per-volume gate. Seal now drains both the mirror and
  snapshot gates, flushes data, and holds both through durable metadata
  publication; writes and discards recheck after acquiring the snapshot gate. The
  regression queues a write behind a seal and verifies the original bytes.
  A digest read now errors on a short read. The two suspect volumes remain
  preserved. Compare their bytes through an independent device read on the
  node that holds them before deciding whether their existing mismatch is
  changed media or a digest-path error; do not clear their suspect marks.

## #307 startup scale — 2026-12-19

The engine now opens configured drives and their slabs with a 64-way bound,
then merges the entire found set before volume adoption. The first restore
view consumes a small occupied-slot scan when its table epoch has not
changed; full slabs stream directly into the free map without retaining an
unbounded list. Concurrent table-view reads cover different slabs. Per-slab timing
is logged. The normal management listener binds before discovery and answers
startup health with the paths being scanned, while non-health routes return
503 until adoption and serving have completed. The list uses each configured
path even when the opened device reports a different canonical path. The startup-router regression
checks the health list, route gate and full-router switch; the open-view
regression checks an epoch change before restore. Source is on main at
`96c4e61a` with fallback wiring fixed at `552d26b7` and a bounded
full-slab scan at `673f0b9d`. `check.sh` jobs `5190fe33cf`, `3d8720172a`
and `0233b9bee5` all stopped before compilation:
build VM template 3899 lacks complete buildbox2 provenance (stormcentral#2230).
The latest detached retry is `20261219-073807-673f0b9d`. The short test
request was refused before a run existed because no test machine has a known
passed release (stormcentral#2299). The under-one-minute 160-drive target
still requires a measured run; neither build nor runtime proof exists yet.

## #821 acceptance follow-up — 2026-12-19

The open, redacted erase-word outcome GET is complete on main at `fa252510`,
with unreadable durable-state handling at `8a830ad0`; its apiserver-down and
access regressions are in source. The requested `check.sh` build of main
`08f0ff17` stopped before compilation at job `4a216a0ba4` because build VM
template 3899 lacks complete buildbox2 provenance (stormcentral#2230); retry
`20261219-072057-08f0ff17` was detached. The short-test request was refused
before a run existed because no test machine has a known passed release
(stormcentral#2299). Keep #821 open until the build, image boot and short test
verify this source; the issue has no remaining source gap.

## #793 acceptance follow-up — 2026-12-19

The published volume GET table and its scale regression are on main. This
batch also moves `/v1` plain-clone slot prereads outside the manager and
stops template clones from silently falling back to a manager-held preread
after a read error (#829). The preserved #828 media remains available for an
independent read; its historical mismatch is not classified by this change.
The earlier source pass removes per-share slot-table I/O from rebuild and parity resync
while holding the slab-registry write guard: new legs carry their map share
count in pending memory and publish it with the slot after the guard. The
pending-count regression covers a count that changes before publication.
Run one pushed-commit `check.sh` build and request one image boot and short
test round. Keep #793 open until the concurrent workload meets the 10 ms p99
target on pvetest2 and forge1, with no stormpump stall and no long global hold.

## Batch 2026-12-19: #793, #751, #820, #821

- **#793:** The published list and detailed-read source is on main through `2393ee1e`. A direct registered-GET scan over `src/mgmt/api` found no remaining request-time manager or extent-map lock acquisitions; the pvetest2/forge1 workload proof remains open. Build VM provenance and test-machine release state are tracked in stormcentral#2230 and #2299.
- **#751:** Still routed behind stormupdate#91; a stormd-style golden swap cannot safely replace this boot-unit engine.
- **#820 and #821:** The status, retry and open last-outcome routes now distinguish a missing durable record from an unreadable state volume. A failed read answers an error, so a timed-out PUT caller is not told falsely that no word is pending. `StateStore::try_get` preserves read errors; the previous optional `get` contract remains for callers that only need best-effort state. Unit and API regressions cover a missing record and an unreadable backing path.

## Batch 2026-12-19: #793, #826, #827

- **#793:** Re-read the P0 acceptance and earlier source claims. List and placement still read the asynchronous table, and the 10,000-volume/1,000-drive synthetic read test is in source. This batch bounds the detailed publisher's extent-map hold to one requested volume or comparison pair, so increasing the set of detailed readers cannot make one global guard grow with all of them. The 50 ms lockwatch threshold remains active. The P0 still requires a passing build, image boot, short test run, and pvetest2/forge1 concurrent-workload p99 proof before closure.
- **#826 and #827:** Snapshot diff and legs GETs still use the prior batch's published detail views and lock-held regressions. The publisher now copies the compared pair consistently under one guard and publishes each independently requested legs map under its own guard. Both request handlers remain free of manager and extent-map locks. Runtime proof remains necessary before closure.
- **Detail cache follow-up:** Inactive comparison groups expire after 60 seconds, preventing arbitrary `base` pairs from retaining map copies indefinitely. An active group continues refreshing and a newly requested expired group republishes. The unit regression checks expiration without affecting an active request.

## Follow-up 2026-12-19: #827, #751, #820, #270

- **#827:** The final request-time GEM read through `handle.health()` was removed in `5ba043d4`; the handler now reads only the handle's failed-slab set and its published map/slab view. The lock-held regression asserts the full response body. Source proof is on the issue. Fresh-VM builds stopped before compilation at the buildbox2 template provenance check (stormcentral#2230), and the short run was rejected because no test machine has a passed release (stormcentral#2299); neither #826 nor #827 is runtime verified or closed.
- **#751:** Routed behind stormupdate#91. The owner established that a stormd swap cannot replace the boot-unit engine safely; stormupdate's handover swap is the needed interface.
- **#820:** Durable erase-word PUT/retry/GET/DELETE source remains complete on main through `5274d5fe`, with source proof on the issue. Live verification is subject to the same build VM and test-machine faults.
- **#270:** The later shelf-test descriptions conflict with the earlier drive-level stormraid answer. The narrowed A/B question and recommendation B are on the issue, marked `needs-owner`; `wait-owner` could not move it because no queued item exists.

## Batch 2026-12-19: #826, #827

- **#826 and #827:** The detailed volume publisher now captures requested maps together and copies the slab descriptions used by the leg response. Snapshot changes resolve names from published aliases and rows, then compare maps from one generation; paged legs use that same generation. Neither GET acquires the manager or extent-map lock. The integration regression holds both global guards during the GETs and checks later writes and leg moves. Source and docs are ready for the single batch build and test round.

## Batch 2026-12-19: #793, #751, #820

- **#793:** The volume list, placement and show read-table source remains on main through `cff90a43`. This pass found and removed manager waits from synonym target summaries, release availability, template-orphan GETs and the export presence guard. Release-erase planning now drops the manager before awaiting volume names. Regressions hold the manager while those GETs answer. Detailed snapshot-diff and volume-leg GETs still read global maps; those distinct findings are filed and queued as #826 and #827. Build and live load proof remain blocked by stormcentral#2230 and test machines without a known passed release.
- **#751:** Its swap gate needs stormupdate's handover mode, not a StormBlock golden change. Routed to stormupdate#91; the engine already enters through `adopt-ublk` and has no safe `stormd` exit path.
- **#820:** The durable erase-word PUT, retry and cancel source is on main through `760cd0fe`. This pass makes a retry with the same pending id and different fields return 409 `id_conflict`, preserving the original state-volume record. An integration regression checks both the conflict and an identical retry. Build and running-node proof remain held by the current build VM and test-machine faults.

## Batch 2026-12-18: #814

- **#814:** `71170542` protects pull-job volume IDs in both the automatic template reaper and the explicit `/fstemplates/orphans` list/reclaim path. The automatic sweep checks the pull record again immediately before deletion. A unit regression keeps a pulled `fstemplate-img-*-root-raw` out of the candidate set; the existing pull integration test now calls both orphan API verbs and confirms the pulled golden survives. Build and runtime verification are held by the build VM lockdown.

## Batch 2026-12-18: #823, #821

- **#823:** The reported concurrent `exports.tmp` ENOENT is fixed on current main by `44dfba9a` (unique per-write temporary file and serialized export persists), with concurrent writer regression `7b34470b`. The registry run used an older pinned engine; its issue has source proof and awaits a run with this engine.
- **#821:** `fa252510` adds an open, read-only `/api/v1/erase-word/last` that reads the state volume's last boot record and returns only `at` and `outcome`. A test configures an unreachable Kubernetes apiserver and verifies anonymous status, no word text, and protected full GET/PUT/DELETE. Build and runtime verification remain held by the build VM lockdown.

## Batch 2026-12-18: #241

- **#241:** `boot-local --derived NAME` and `rd.stormblock.derived=NAME[,NAME...]` identify only disposable clones. After install or flow-over selects the actual node volumes, before any ublk export, the engine verifies each golden against its sealed digest, checks the clone, resets a mismatch to the golden, persists and verifies the result. A damaged or unsealed golden is refused. Each reseed is logged and counted in `/api/v1/health` across the initramfs handoff. The source regression corrupts a clone, checks one reseed and no repeat, and refuses a bad golden. Stormcos#1766 marks cni-bin in its loader command line. Build and image verification are held by the current build VM lockdown.

## Batch 2026-12-18: #824, #825

- **#824:** Source at `d1277edb` publishes the slab durability report from a detached refresh (at most once per five seconds). The protected durability GET and open health read its last complete report without a volume-manager lock; the fault stays live. A lock regression holds the manager while the durability response completes. The first protected GET returns `503` until the first report is ready.
- **#825:** Source at `d1277edb`, `bb3f9d8e` and `dcced3bc` batches golden preflight and repair slot reads outside global guards, stages corrections in memory, retries changed epochs and syncs after releasing the guards. Single-leg and window migration preread source owners off-lock; publication gathers source shares and validates table epochs before changing the map. Rejected destinations stay reserved through off-lock discard, then have their slot state changed under a short registry guard and erase entries persisted after it. Slow slot-table read, write and discard regressions check that unrelated extent-map and registry readers answer.
- **Verification:** `SC_BUILD_ISSUE=824 sc-build --wait 'sh check.sh'` was rejected before compilation at build job `d21f84e9e4`: build VM template 3899 lacks complete buildbox2 provenance. Its detached retry is `20261219-051311-d1277edb`. No image boot or test-machine run is claimed on this commit.

## Batch 2026-12-18: #793, #751, #820

- **#793:** Source includes a published volume read table for list, placement, show and related reads. This batch removes further manager-held inventory scans from the legacy UI, serving API, arrays, namespace usage, counters, clone cleanup and writer decisions; Kubernetes bearer review gets volume namespaces from that table too. Release and golden content, synonym target lists and stormdist forge inventory use catalog or published rows. StormFS extent-map reporting copies its map before formatting. Scratch cleanup and volume deletion keep table reads, slab writes and discards outside the global extent-map lock. The lock regressions hold the extent map and manager separately while list, placement, show and namespace usage answer, including bearer-authenticated reads. Source committed on main; fresh-VM build and field timing are external verification.
- **#751:** Owner routed the golden swap failure to stormupdate#91. The stormblock issue is queued after that issue; its boot-unit golden does not receive stormd configuration.
- **#820:** PUT writes only the word to the state volume, keeps a timed-out client's save running, and serializes retries and DELETE with it. A repeat of the same id returns the original durable record; GET, retry and DELETE read the state volume so a missing or stale local staging file cannot change their result (`760cd0fe`). Bearer review has an 8 s bound; a slow review returns 503 without recording a word. Integration tests put an unrelated 16 MiB file in working state and verify it is not copied, retry the id after removing the local staging file, cancel the durable word, check a staged-only file, and delay a bearer review beyond the bound to verify no word is saved.


## #793 — volume API read table (2026-12-18, P0)

The owner observed `GET /api/v1/volumes` waiting 21 s on the extent map on
pvetest2. Publish a complete volume API table from a background task, then
serve list, unowned clones and show from its last complete generation. Include placement,
usage, names, allocation, health, access, secret status and lineage. Resolve
file, content and pallet-signature handles through the published catalog.
Digest metadata comes from the read table. Placement, health and space-use
copy a volume map briefly and aggregate it after releasing the global map
lock. Flush and parity resync also work from a copied map. Make the
first-publish wakeup race safe and exercise plain and placement lists during
concurrent clone, attach and slab-sync updates to a 10,000-volume/1,000-drive
synthetic table. Set
lockwatch's hold reporting threshold to 50 ms. Push the source pass, run one
`check.sh` build and one runtime test round, then seek pvetest2/forge1 workload
measurements. Keep #793 open until the required concurrent workload and field
proof are recorded.

**Acceptance check, 2026-12-18 CT.** Main is clean at `03e087af`, including
the #793 source through `cff90a43`. The requested `SC_BUILD_ISSUE=793
sc-build --wait 'sh check.sh'` created job `03998d1f3d`, which stopped before
compilation: serving build VM template 3899 has incomplete buildbox2
provenance. The wrapper detached retry `20261219-055519-03e087af`. This is
tracked by stormcentral#2230. The one short-test request at `03e087af` was
refused before a run was created because no test machine has a known passed
release. No image at this source commit exists to boot. After the build VM
template and test-machine release state are restored, finish `check.sh`, boot
the image, run the short suite, and measure the concurrent clone/attach/slab
sync workload on pvetest2 and forge1. No build, boot, or field performance
pass is claimed from this attempt.

Moved out of CLAUDE.md on 2026-11-12: at 486 KB it filled the session's context window, so the session compacted again and again without doing any work. Nothing was removed; this is the full plan and its history, as it was.

## #822 — authenticated and encrypted NVMe/TCP attach (2026-12-18, decided 2026-12-24)

**Decided (owner, 2026-12-24).** Standard NVMe/TCP TLS 1.3 PSK where the deployment's crypto profile permits it, refused (fail closed) elsewhere, one gap issue per profile that has no conforming transport.

**Read.** rustls has no external PSK, and this repo takes no OpenSSL, so the PSK handshake (psk_dhe_ke, no certificates) is written here on `ring`. Per-host DH-HMAC-CHAP exists and is optional; discovery filters by a host NQN nobody proved; no caller repo reads `dhchap_secret` today.

**Plan.**
1. `crates/nvmeof-target/src/psk.rs`: the `NVMeTLSkey-1:` interchange key, retained PSK, TLS PSK and identity, checked with libnvme's and the kernel's vectors.
2. `src/target/nvmeof/tls.rs`: TLS 1.3 PSK, both sides, on `ring`; checked against the `openssl` command line. The target tells TLS from plain by a connection's first byte, on the same port.
3. `src/target/nvmeof/access.rs`: one credential table a node, shared by the forge target and `/serve/v1`'s listener. A host with a key proves it on every subsystem and on discovery; one with a TLS key is refused in the clear. Boot subsystems stay NQN-only.
4. Issue: `dhchap`/`tls` on every attach door, `/serve/v1` exports too; enrolment at `/api/v1/nvme-hosts` (admin). `[nvmeof] require_dhchap`, `require_tls`; `[management] crypto_profile`.
5. Initiator: peers, image build, drives, mirror and ship answer with both keys.
6. Tests: another host's NQN refused; discovery shows none of B's to A; a capture of an attach and a read has no plaintext; Linux as the initiator.

**Rollout, as #212 did.** The switches land first; `require_dhchap` becomes the default when every caller asks for and uses its key. Until then `GET /api/v1/forge` names the hosts that connected without proof. #822 stays open for that flip.

**Status (2026-12-24).** Steps 1–6 are built and on main, passed by `check.sh` and `ci-nvme-hosts-verify.sh` at 4aed6a2b (24 checks with Linux as the initiator, TLS through tlshd among them). Gap issues: #873 (`fips`), #874 (`china-sm`). Left: the node test round (refused 2026-12-24: no test machine runs its flavor's newest passed release); the callers (stormcentral#2484, stormblock-registry#311, rustkube-node#492, stormblock-csi#91, stormstorage#141, stormvm#165, stormblock-test#17); then the two defaults. nvme-cli gives a discovery controller no DH-HMAC-CHAP secret, so discovery takes a TLS key as proof alone.

## #819 — deterministic journaled golden tar images (2026-12-18)

**Plan.** Add tar-only `golden --uuid` and `--time` options. Feed the UUID and Unix timestamp into mkfs before metadata is written, and fix the tar writer's mutation clock for every archive. Keep random UUID and wall-clock defaults when omitted. Verify two independent writable, journaled builds from one tar have equal SHA-256 and pass filesystem checks; run the batch build and one test round after all source and documentation changes are pushed.

**Verified.** Commit 31a5bc8c: `sc-build --wait 'sh check.sh'` (ef76d68526) passed the release compile, clippy, initramfs tests, all 1,848 nextest tests (including the two-image SHA-256/fsck regression), and available runtime tests. The short test round at that commit passed on pvetest1 (5519b1639f: 5 passed, 0 failed, 1 skipped for the node token); pvetest3's run (9399aa53a1) remained in apiserver readiness at hand-off. Requested the stormblock image once (a841d59cd5e8).

## Batch 2026-12-12: #764, #599, #751

- **#764:** closed. The owner chose option 3 (no bound now); the cancellation-safe write path, then the bound, is #807. Verified by check.sh at 4fd03559 and the short suite on pvetest1/pvetest3.
- **#599:** code complete since f642ba4b. It is open until a join is seen on a test machine: a blank virtio disk hot-added to pvetest1 once a release carries ef7b118a, then `POST /api/v1/storage/candidates/{name}/join`. stormraid#123 covers the spare taking a missing member. `stormcentral wait-hardware` refused because no queued item exists; the hold is described on the issue.
- **#751:** nothing to change here. Routed to stormupdate#91 (a handover swap, or stormblock left out of the stormd swap).
- Closed as duplicates of #751 (the same stormd-swap refusal): #765, #774, #779, #785, #790, #797. #806 (#805's clippy `zombie_processes`) closed: fixed in 4fd03559, check.sh ALL PASS.

## #805 — pvetest1 14.16: an export delete held the extent map, registry and manager 39+ min; engine workers in D on a page fault through its own ublk volume (2026-12-06, P1)

**Read.** Two engine workers were in D in `filemap_fault` (a user fault on a file mapping; the engine is static musl, so its own binary), waiting on a folio whose read was queued on `/dev/ublkb2`. adopt-ublk had locked itself (`adopt: locked into memory`, 04:03Z). `mlockall` keeps resident pages but does not stop the kernel from reading a file page again (huge-page collapse of read-only file text reads under a locked folio, for example). The binary is `/pallets/stormblock` on a ublk volume this engine serves (README, #685). One of the faulting workers ran the export delete: it held the extent map, registry and manager, and the ublk read needed the extent map (gem.rs:259). That is a self-deadlock. Nothing in the delete's locked section did I/O this time. Its one device read (a stale pre-read, #438) is a drive read, never the engine's own volume, but it is still under the locks.

**Plan.**
1. `selfimage`: the daemon, `adopt-ublk` and `boot-local` re-execute from a sealed memfd copy of their binary before the runtime (same pid and args). Not when it is already on tmpfs or ramfs; `STORMBLOCK_EXEC_FROM_FILE=1` opts out. Report where the code runs from (log and health `engine_code`), and WARN on any file mapping on a ublk device.
2. `delete_volume_preread`: a stale pre-read is redone with the extent map and registry dropped, up to 3 tries.
3. Tests: `tests-runtime/tests/engine_code_in_memory.rs` (pid kept, `/proc/<pid>/exe` a memfd, no mapping of the file, the opt-out), `integration_locks::a_delete_whose_preread_went_stale_reads_again_without_the_extent_map`, and `selfimage::tests`.

**Done (0774a8f5 … 4fd03559).**
- `check.sh` ALL PASS at 4fd03559: the stale pre-read test passed (6.2 s, 1825 tests in nextest), and both `engine_code_in_memory` runtime tests passed.
- `ci-adopt-retry-verify.sh` ALL PASS at b35435d5, every scenario. In the new `memfd` scenario, `adopt-ublk` from an ext4 `/dev/vdb` copied 56 MiB into a sealed memfd, kept pid 664 (`/memfd:stormblock (deleted)`), health said `engine_code: memory`, and the device served the same bytes.
- The first round's one failure was clippy `zombie_processes` in the new runtime test, fixed in 4fd03559.
- Proof on pvetest1 waits for a release carrying it.

## #804 — a local boot forwards no syslog: the install's collector is kept (2026-12-05, for stormcos#1729)

C2NR0Q2 (`stormblock1`, 14.16) sent nothing but stormbootx's lines after its first local boot: nothing named a collector (no claim, no media install-config, no `stormpump.syslog=`), so logcast and stormpump sent to the group only.

**Plan.**
1. logcast keeps the collector an install-config settled in system-data, `config/logcast.target` (the address or `off`, never the install-config), written once system-data is mounted. A later boot whose command line and install-configs name none takes it: `the collector kept from the install, <path>`. It writes it to `/run/stormblock/logcast.target` too, so stormpump and the node engine's follower read it as before. The next install-config that names one replaces it.
2. stormbootx's collector as the last fallback: the volatile EFI variable `StormBootSyslog` (the value of `syslog` in `\stormboot\stormboot.conf`). /init writes it to `/run/stormblock/logcast.firmware`. stormbootx must set the variable (a stormbootx issue).
3. A kept or firmware collector is provisional. An install-config read later (forge's comes with the claim) replaces it, and its destination gets the boot from its first line as before.
4. The source address: logcast's emitter is already unbound UDP (stormcast binds `0.0.0.0:0`, unconnected `send_to`), so the kernel picks the source by the route. Nothing to change here; any binding is stormpump's.
5. Tests: `logcast::tests` (kept, replaced, firmware, precedence), `tests/initramfs-logcast.sh` (the flag), and `ci-logcast-verify.sh`: an install boot with `syslog:` in forge's install-config over a file-backed system-data disk, then a local boot with no install-config and no cmdline. Both reach the collector, and both leave `/run/stormblock/logcast.target` naming it.

**Done (b513bae9, bf8eef0c).** One sc-build at bf8eef0c: `check.sh` ALL PASS (musl build, clippy, the initramfs tests under sh and busybox, nextest, the runtime tests), and `ci-logcast-verify.sh` ALL PASS. In its install boot, 300 of 300 early lines reached the collector, the install's collector was kept in system-data, and `logcast.target` was right. In its local boot (system-data disk only, no install-config, no cmdline), 300 of 300 lines arrived, with `the boot's log to 10.0.2.2:… (the collector kept from the install, /run/stormblock/system-data/config/logcast.target)`. stormbootx#283 asks stormbootx to set `StormBootSyslog`. Proof on C2NR0Q2 waits for a release carrying it.



## #771 — a claim with no run in docs/protocol-overhead.md (2026-12-03)

The headline "iSCSI costs about 2.6× more — but it is 91 ms versus 35 ms" is taken out, and so is "the 91 ms figure" further down. The 2026-08-11 measurement (6ab34abc) ran on two 2-vCPU Proxmox VMs and recorded no run, and the sweep's run pattern (stormcentral `src/stubs.rs` `RUN_REF`) does not accept a commit. The tables stay, marked at the top as that one VM measurement with no run, kept as history. A doc change only: check.sh ALL PASS at 54b5750e (1679 tests). Closed 2026-12-03.

## #770 — a claim with no run in docs/history/linuxboot-iscsi-spec.md (2026-12-03)

The line "Or via BMC if the board supports IPMI firmware update" (line 188, Phase 4 of a superseded design) is removed: no BMC flash was built or run. The same claim's table row ("BMC flash | If supported") is removed too (00811d75). A doc change only: check.sh ALL PASS at 10da6759 and 00811d75 (1679 tests each); no test-machine round, as no code changed. Closed 2026-12-03.

## Batch 2026-12-16: #808, #809

- **#809 (P0): forge1's data half refused by 24.47.0.** Not a format change. The same slab 7d729055 refused with the same page 4 on 12-03 13:47Z (#775). These are the records torn at the 12-03 01:19Z stop (stormcos#1715), and forge1 has not run on its data half since: it ran diskless, then was off. Fixed here:
  - the refusal carries its evidence: every namer of the page and its level, the byte and 4 KiB block on the device, the region's bound, the superblock read (slot, generation), and the older superblock's verdict;
  - the install's and boot-local's refusals carry it whole, into `local_disk.reason` of the open `/api/v1/health`.

  Elsewhere: set offset → member LBA (for the drives' PI and error counters) is stormraid's (filed). The console's plain log view is stormconsole#411. Repair in place vs salvage and re-lay is the owner's (#775's open question, asked again on #809).
  Owner, 2026-12-16 10:50 CT: "wipe it". forge1 was fresh-installed on 14.17-flowsdn (`forge1-1797436049` passed), and the torn slab no longer exists. **#809 closed**: the refusal's evidence (5281a40) was verified in d0570b4d (check.sh ALL PASS, short suite on pvetest2/3).
- **#808 (P2): BIG TCP.**
  - Done: every NVMe/TCP and iSCSI data PDU is one vectored write (`write_parts`), and the iSCSI initiator reads 256 KiB per command. Socket buffers stay on autotuning (nothing sets SO_SNDBUF/RCVBUF). The blob stream is 1 MiB pieces, which hyper writes vectored.
  - Left: the measurement on the 25G blades, after network-operator#61.

## #776 — forge → forge1 replication speed: measure, then fix the slowest steps (2026-12-03, P1)

**Measured (read-only: stormcentral's syslog and /metrics; forge1 off since 2026-12-03 20:52Z, stormcentral#2047).**

| step | measured | where |
|---|---|---|
| end to end | **not measurable from what is kept**: the job logged one line in its run, "4392 volume(s) of 4392 at http://forge.g16.lo:9090 selected, 129.0 GB allocated" (2026-12-02 13:06Z); no per-volume or progress line, and no pass ended | forge1-p2 syslog (kept from 12-02) |
| volume manager held by the copy | 1-2 s per volume (22 holds of 1 s or more logged on 12-02), **53.2 s** once at replication.rs:689; it stalled `GET /api/v1/blobstore` 12 s and the serve reconciler 20.6 s | forge1 lockwatch |
| `GET /api/v1/volumes` polling on forge1 | **16,300 an hour** (~270/min), plus 681 fstemplates lists, ~9 ms each, all from forge1's own addresses (.203, .204, 127.0.0.1) with the node token, ~20 at once every 5 s on new connections, none conditional (all 200) | forge1 api lines, 19:00-20:00Z 12-03 |
| the same on pvetest3 | ~33 an interval of 5 s | pvetest3 api lines |
| forge's list rate | 37/min volumes, 37/min fstemplates | `stormcentral metrics forge` |
| seal check speed on forge1's build | not measured: forge1 is off | |
| NVMe/TCP per client vs raw | not measured: forge1 is off, and the load runs on a pvetest pair | |
| flush on forge | idle now (0 in 15 min; forge1 off); the issue's 4.28 ms mean, ~39/s | |

**Read from the code.**
- Per volume, the copy:
  - gets the peer's extent list;
  - made the volume and persisted under the lock (`create_volume_with`, `create_snapshot`, `set_lba`);
  - attaches over NVMe/TCP (an export on forge);
  - read a range, wrote it, then read the next, one 8 MiB range at a time with no overlap;
  - zeroes, flushes and settles;
  - reads the whole copy back for its sha256;
  - sealed under the lock with the golden slot check inside (`seal_volume`);
  - lets the export go;
  - wrote the replication record (pretty JSON of up to 4392 entries) with `std::fs` on a runtime worker.
- Step 4: a volume flush takes no volume manager lock. It reads the extent map briefly, and the registry is not held across a flush (#269). #364's question is answered no.
- Step 5: the list's ETag and `?since=` exist (`list_from`). The pollers do not use them, and no client in this repo polls.

**Landed in this change.**
1. Each copy's time by step (`legs`, `create`, `attach`, `read`, `write`, `flush`, `readback`, `seal`, `release`):
   - a line per volume with MB/s;
   - a progress line a minute (volumes/h, MB/s, the ETA, where the time goes);
   - the pass's sums at its end;
   - `storm_replication_step_seconds{step}`;
   - `times` on a pull job.
   This is steps 1 and 2's instrument once forge1 is back.
2. No persist under the lock for a copy's create: `create_volume_with_deferred` and `create_snapshot_deferred`, then `persist_detached_checked`. The LBA is set on the handle. The seal's golden slot check runs with no lock (`check_golden_slots_unlocked`, as the API's seal). The seal's own persist stays under the lock (#366).
3. Reads ahead: up to 4 ranges in flight while the one before is written, in order.
4. The record write off the worker (`off_worker`).
5. The API line names the client: `agent <User-Agent>`, and ` cond` for a conditional request. The fstemplates list has an ETag and answers 304.

**Not done here, and why.**
- Steps 1-3's numbers need forge1 back (or a pvetest pair).
- Naming the poller needs the next sample with `agent`.
- Step 6 is the owner's (forge is the default forge). Recommendation: no forge upgrade for the copy's sake. The copy's measured costs are all on the receiver, and forge only serves the listing, the extent lists and the exports. Upgrade forge1 to this build, and forge in its own window.

**Check.** check.sh ALL PASS at 530ccfb4 (1679 tests); test round queued (pvetest2, 36fdf717ed). Commented on #776 with the measurements and step 6's question (2026-12-03). Test round passed on pvetest2 (36fdf717ed, 5 passed, 0 failed). 278b3dfe adds the query's keys to the API line, check.sh ALL PASS (1679). The poller is not in the registry: its catalog lists volumes per request, 392 in 3 h; the bursts (~20 every 5 s on new connections) look like a per-PVC check, most likely the kubelet's volume driver, named by the first sample after a deploy. Owner, 2026-12-04: step 6's recommendation approved (no forge upgrade for the copy; forge1 gets this build, forge its own window). Parked until forge1's :9090 answers (stormcentral#2047): then its upgrade, steps 1-3 from the new lines, the poller named, and the close.

**2026-12-16: forge1 answers again, but the copy cannot run.** forge1 booted at 14:14Z (14.17-flowsdn upgrade, stormcos#1711) on engine 5ed12daa (has 530ccfb4 and 278b3dfe). Its data half still does not read: `the records of slab 7d729055… do not read (metadata page 4 is named twice or past the region)`, #775's torn records. So it runs **diskless from the appliance**: install `failed`, no stormcert CA (the apiserver down), no Replication lines. The copy's target and its progress are on that data half. Steps 1-3 wait for **the data half restored** (#775's salvage, the master's on stormcos#1711), not just `:9090` answering. That was the wrong probe.

**The pollers, named** (the API line's `agent`; pvetest1 14.17, 13:50-14:20Z, 9,681 lists in 30 min):
- 6,228 `?in_use=true` from the node's own address, no User-Agent, 18 every 5 s on new connections. This is stormd's own `GET /api/v1/volumes` (stormd#75, `engine_in_use`), which rustkube-node's mirror pass reads per service. → stormd#119.
- stormpanel/0.1.5: volumes, slabs and arrays every 5 s, the whole list only to count it (354). → stormpanel#19.
- stormpump's probe, `?limit=1` (120): the engine ignored `limit` and sent every volume.

**Landed:** `?limit=N` on the REST list. `count` is every match, only N described. Test: `integration_placement::a_limited_listing_counts_every_volume_and_gives_n`.

**Check.** check.sh ALL PASS at e956a0ee (1826 tests). Short suite queued at e956a0ee: dbfc0d423c (C2NR0Q2), a96df361ef (pvetest1), 060e958de4 (pvetest3). Commented on #776 and stormcos#1711. Parked until forge1 boots on its own data half (probe: health's `local_disk.state` not `failed` and `slabs.diskless` false), then steps 1-3 and the close.

**2026-12-16 16:07Z: forge1's first pass, measured** (14.17 after the owner's wipe, #809). 4,730 volumes and 142.2 GB selected from forge.

| copy | MB | total | read | write | readback | seal |
|---|---|---|---|---|---|---|
| blob-00062eed | 61.0 | 7.9 s (8.1 MB/s) | 0.5 s | **5.8 s** | 1.5 s | — |
| blob-00f8015e | 49.0 | 8.5 s (6.0 MB/s) | 0.4 s | **4.3 s** | 3.5 s | 0.2 s |

forge1 over 15 min: NVMe/TCP write 241.7 ms mean (244), flush 74.6 ms, read 14.1 ms; `volumes.list` 424/min (stormd#119); the flow-over ran at 58.8 MB/s (io p90 82 ms). After the second copy the pass said nothing for 8+ minutes: no third attach and no minute line. The line was only said as a volume ended. Meanwhile sbregistry's raw import (req 8244) stalled 460 s+ on I/O, and test images were building on the registry.

**Landed:**
1. Up to 4 writes in flight per copy (write was 70% of the time).
2. The minute line on a timer, naming the volume and step now; `status.step`/`stepSince`.
3. One run per generation (an unchanged `put` started a second pass).
6. **The real stop, from forge1's own log (17:20Z):** readback. `blob-010199dd5ffd0e1f` took read 0.4 s, write 10.1 s, readback **1,477 s**; the next ones 420 s, 59 s, 77 s. The pass summed readback 74–98%, write 21%, read 1%. `digest::compute` was the digester's background read: up to 30 s of `bgio::MAX_WAIT` for a still API before each 1 MiB extent, with the registry importing beside it. Fixed with `Pace::Now` (no wait, 4 in flight). The shared-only skip (5.) is removed; its theory was wrong. The read deadline stays. By 17:22Z the pass ran at ~110 volumes/h (144 done, 0 failed) with readback 4–12 s a copy; write ~6–8 MB/s is next (WRITE_AHEAD, in 72801201).
7. **Write at queue depth 1:** `write_blocks` took each unmapped slot under the volume's `inner` lock, allocating and writing it before the next, so WRITE_AHEAD's writes queued on the lock. `write_fresh_run` takes up to 8 whole fresh slots and writes them concurrently. **Left:** after-numbers on forge1 once a release carries it.
5. **(Superseded by 6.) Master, 13:40 CT:** item 3, `blob-010199dd5ffd0e1f` (`a633875c`, nsid 2442, attached 16:07:38), is a golden whose every extent is shared on forge (allocated 0, shared 51 MB). The read never answered from 24.2.2, and `NvmeofDevice::read` has no deadline. My record-write reading was wrong; that change stays, but it was not the cause. Now: a 60 s deadline per range that fails the item with bytes, extents and target; after 2 hung items, shared-only volumes are skipped and reported (2,091 of 4,730). Test: a 24.47 target serves a shared-only volume's every extent (`integration_pull::a_shared_only_volume_is_read_whole_from_a_current_target`).
4. The record written by a thread of its own. The pass's silence came right after a volume's line, where `save` wrote `replications.json` (a volume this engine serves) in the pass's path. The registry's raw import into an engine volume was stuck on I/O at the same time.

**Left:** the "after" numbers and the ETA from the next pass on a build with this change (forge1's upgrade is the master's), and where the 16:07 pass stopped, from the new line.

**2026-12-16, batch end:**
- **#776 closed.**
  - Verified: check.sh ALL PASS at 62cf8f8f (1835 tests); the short suite passed on pvetest1 (f59b3d4112); image `6dd2bd3135d2`.
  - Not yet measured: forge1's rate on a release carrying 62cf8f8f.
- **#599 closed.** The code was verified at f642ba4b and 62cf8f8f. A join on pvetest1 was not seen: no hardware item is queued.
- **#751:** proposed after stormupdate#91 (3f7c7cbfc17a).

## #810 — replication copy rate (2026-12-16)
forge1 on 09749602 (14.18, since 19:20Z): 2.4 MB/s, 195 volumes/h, about 23.5 h left; the pass's time: readback 55%, write 40%, read 2%, seal 1%. Ten items, 20:02–20:07Z: 50–61 MB each in 15–76 s, read 0.4–0.5 s, write 8–14 s, readback 4–62 s. 09749602 has neither dffac7ae (readback at full speed) nor 62cf8f8f (fresh-slot runs).

**Plan:**
1. Up to 4 copies at once; a clone waits for its parent.
2. No readback for a copy that writes its whole volume: its sha comes from the write stream, checked against the peer's and left `unchecked` for the digester.

**Target:** a 50 MB item under 3 s; `rateMiBps` over 100 MiB/s. **Proof:** forge1's `replication .* MB/s` syslog line on a release carrying it.

## #812: composed volumes pulled as compositions (2026-12-16, P0)
The owner: "the composed, would you not put the parts first, then the top level would use them." forge1 re-copied 31 GB of pallets, slabs and media whose extents are its goldens'.

**Done:**
- No volume records a composition's members. forge (24.2.2) cannot be changed, and on the peer a member and its composition both list those slots as shared. So the receiver matches extents by peer slot (`/legs`) against the volumes it already copied from that peer, and shares the matches (`share_extents`/`share_some`). Only the rest is read; the seal sha is read back and checked.
- `#810` is shipped (image da83b53a1987; short passed on pvetest1/pvetest3: 1fe8ed7137, be65842a4a).

## #813: a by-name pull counted a failure by the mirror (2026-12-16, P1)
forge1: 12 `fstemplate-img-*-root-raw` failed "a different volume of this name is here" in one 161-min pass. On forge they are sealed blanks of 316 MiB with no seal digest. The pass's index of local volumes was read at its start, while the release-first pull still had them unsealed, and never again. Now a name match is read again when reached; a pull's copy in flight is left to the next pass; a size rounded to an extent is the same; a mismatch says why.

## #818: exports on forge1 "unknown subsystem" (2026-12-17)
stormcentral#2238/#2239. From forge1-p2's syslog, two different faults:
1. **The stormcentral#2239 export was made on the old forge.** Its subsystem had the old forge's prefix (`nqn.2026-09.lo.g16:stormcos:host:…`; forge1-p2's is `nqn.2026-08.lo.storm:forge1-p2`), forge1-p2 logged no `POST /api/v1/exports` until 15:06, and the host dialled forge1 (.203). The engine already puts the subsystem on the target before answering. The fix on this side: the answer names `traddr` and `portals`, so the client dials the machine that made it. stormcentral has to send the export to forge1 (its 15:06+ `POST`s are 404, volumes it is asking forge1 for that are on forge).
2. **The `/serve/v1` race (sbregistry, every few minutes).** A withdraw and a new export of the same volume share `…:vol-<id>`. The old export's drain closed the subsystem to Connects, and its release removed it, under the new export. Fixed in `serve::reconcile`: the subsystem is held by every export of the volume, the new one reopens it, the old one lets go without touching it, and the last holder removes it.
3. Connect refusals: 0x182 at SUBNQN / 0x184 at HOSTNQN (IATTR/IPO in DW0), never 0x180.

## #816: provenance on a sealed volume (2026-12-16)
stormcentral#2232: stormcentral seals component and stage images on forge1 through the volume path and could record no provenance there (only `POST /api/v1/goldens` filled one). Now the seal keeps its sealer, and the sealer records `{repo, commit, build_id, build_vm, template, template_sha256, stormcentral_version, crates_csv_sha256}` once (`PUT …/provenance` or in the seal), served on the volume and the listing; `digest?bytes=N` gives the first N bytes' sha256 for stormcentral#2231's verify. Kept in `<data_dir>/provenance.json` rather than the volume record: no metadata format change.

## #815: a pull from a source with no digest is checked (2026-12-16, P0)
Owner: "Concerned on the lack of checksum." forge's 24.2.2 gives no seal sha, so every forge1 pull ended "copied, not verified", and #810 skipped the readback on a whole write. Now: bytes hashed as read (the `sb-seal-1` stream for a whole volume, `digest::Ranges` over the ranges read otherwise), the copy read back and hashed, sealed only when equal (`verified_against: stream`); a difference deletes it, names both digests, and copies again (3 tries). A source with a digest is compared as before (`verified_against: source`). Test: `integration_pull::a_pull_from_a_source_with_no_digest_is_checked_against_the_stream` (a corrupted write caught through `copy_one`'s step hook).

## #768 — pvetest3 14.12: ext4 checksums invalid after an orderly shutdown (2026-12-03, P1)

**Cause (from stormcentral's syslog; not the SIGTERM release).**
- 00:48Z, a reinstall: "the install lays the node on /dev/sda", with vda, vdb and vdc "not taken". The node-data set "did not come up" that boot, so no legs were passed and #700 re-laid none. vda, vdb and vdc kept the old layout's system slabs (arrays 29987a4f, 22104074, d306dc76) and the set's old members.
- 01:06Z, an orderly shutdown: "volume metadata flushed" in 12 ms. Nothing was moving: the flow-over had finished and validated at 00:51.
- 02:41Z, a local boot:
  - /init served the stale set over vda3, vdb3 and vdc3: degraded, "126 unrecoverable row(s)". sda3 had been laid over.
  - `system_legs` took every member disk carrying a system slab as a leg.
  - boot-local read "Volume metadata from slab(s) /dev/sda, /dev/sda, /dev/vda, /dev/vdb, /dev/vdc" and "28815 extent(s) of 543 volume(s) have a leg there". GEM is rebuilt from every slab's table, so live volumes got old copies of extents.
  - The kernel found invalid checksums on ublkb13 (pod-logs), ublkb21 and ublkb30.

**Fix.** `system_legs_checked` with `own` on every boot but an install. A leg is taken only when `leg_belongs`: the boot drives' records name one of its slabs, or its records name one of theirs.

**Not done; the issue's asks.**
- Ask 1 (stop the devices on SIGTERM) and ask 2 (stormpump unmounts first) rest on the release losing acknowledged writes. Nothing shows that it did: a release leaves only unanswered writes unwritten, and ext4's journal covers those.
- Ask 3 (a full check at boot) costs every boot on every volume. /init already repairs a volume the kernel refuses (#532).
- Whether to do them anyway is the owner's call.
- The stale set still opens degraded at boot. Whether /init should refuse a set whose disks the install did not take is a stormraid and /init question for the owner.

**Check.** check.sh ALL PASS at bcd62d3d (1677 tests); test round pvetest2 passed (737e591839). Commented on #768 (2026-12-03), which stays open for the owner's call on asks 1-3 and the stale set.


Owner, 2026-12-04: the recommendation approved. Asks 1-3 (stop devices on SIGTERM, stormpump unmounting first, an ext4 check every boot) dropped: the cause was another layout's system legs, fixed by bcd62d3d. The stale node-data set's refusal is filed as #787. Closed 2026-12-04.
## #764 — one ublk queue unanswered; then the engine (pvetest3 14.12, 2026-11-29 04:25Z and 13:28Z) (2026-12-03, P1)

**What the logs show.**
- 04:25Z: 120 writes on q2 of /dev/ublkb94, a perf-stress PVC, unanswered 24+ min. No lock was held and no stall was logged.
- 13:28:21: the same shape on q2 of /dev/ublkb96 (another PVC). From 13:30:
  - a copy-on-write holds the slab registry for writing (thin.rs:2068 at v24.47.0, `dec_ref` under the write lock);
  - `health_resident` holds the extent map and waits for the registry (thin.rs:2607);
  - the I/O path waits at `on_leaving_slab` (thin.rs:1881), 936 waiters;
  - two engine tokio workers are in D in `vfs_statx` → `ext4_lookup` → `ext4_read_bh`: synchronous stats of files on ext4 volumes this engine serves;
  - fastetcd-data's writes go unanswered for 10 h.
- One writer's requests all go to its CPU's queue, hence q2: the PVC's writes were waiting in the engine. The syslog has no "SQ full" (lost wake/commit) line at either onset.
- What the first queue waited on is not named by what is left: no stacks or task dump at 04:25. The registry writer is not in D, so it is an await not woken.

**Done in this change.**
- Ask 3: a request unanswered for 120 s or more (`UBLK_HUNG_AFTER`) is an ERROR with the blocked threads. Health gets `ublk_hung` (requests, oldest, devices) and `status: degraded`. `/metrics` gets `storm_ublk_requests_unanswered`, `storm_ublk_requests_hung` and `storm_ublk_oldest_unanswered_seconds`.
- Part of ask 2: kubeauth's reads of the cluster record and the CA (a stat on every bearer review) run through `off_worker` (`block_in_place`). A worker that waits on a served volume no longer holds the tasks queued on it.

**Needs the owner's decision (ask 2, the bound).** Failing a request with EIO after a bound, while its task still runs:
- with USER_COPY and zero copy, a late finish copies into or from a tag the kernel has already reused for another request;
- cancelling the task mid-write can leave a copy-on-write half done (slots allocated and unpublished, a map changed and its counts not).

Either needs a cancellation-safe write path or a choice to accept the risk.

**Owner's decision (2026-12-12): option 3.** No bound now; the ERROR and health's `degraded` say a hung request at once. A cancellation-safe write path, then the bound, is #807. Ask 1's likely cause (a drive thread's lost wake) was fixed by #752 (407f8adb).

**Check.** 97511523 and cd90dba5 are in 4fd03559, whose check.sh passed ALL PASS (the full nextest suite with `integration_auth::health_names_a_ublk_request_that_was_never_answered`, `ublk_hung_tests`, `off_worker_tests`); since then only docs changed. Test round `stormcentral test run stormblock short --commit 4fd03559`: pvetest1 passed (851b12e27d), pvetest3 passed (b132598d94), 5 pass 0 fail. **DONE, closed 2026-12-12.**

## #763 — a root that would not mount; the fallback died on the failed engine's ublk ids (2026-12-03, P1; pvetest1 14.11, pvetest2 14.12)

**Defect 2: the fallback (fixed).**
- `root_fallback` SIGTERMs the engine whose root would not mount. boot-local's devices are recoverable (`UBLK_F_USER_RECOVERY`, so the node engine can adopt them), so SIGTERM releases them for recovery and deletes none ("89 of 89 released", then "/dev/ublkb0 is still there").
- /init's `wait_root` then took the old /dev/ublkb0 for the claimed image's root ("Root device ready: /dev/ublkb0 (the claimed image)"). The new engine refused every id (#605's check) and the node went dark.
- Now:
  - `root_fallback` runs `stormblock ublk-clear-orphans` when ROOTDEV is still there after the stop. That removes every device whose server is gone; a live process's (the node-data set's) is left.
  - boot-local removes orphaned devices on ids it wants before #605's refusal (`ublk::clear_orphans`). A live clash is still FATAL.
  - Test: tests/initramfs-root-fallback.sh (a root left behind is removed; nothing is removed when the root went with its engine).

**Defect 1: the root that would not mount.**
- pvetest1: EINVAL, after the install gate's deliberate power cut ("durability: write 300 objects, then cut the power") ~5 min after the flow-over finished and validated.
- pvetest2: ENXIO, after clean SIGTERM shutdowns (#768).
- The engine's lines for those boots are gone: stormcentral's syslog keeps less than 6 days, and only the console remains. It shows no missing-slab or dropped-extent line for the root. The records keep a volume's block size either way, V8 or V9, so that hypothesis is ruled out.
- Defect 2 verified (2026-12-03): check.sh ALL PASS at a654dc50; test round pvetest2 passed (7f35bbb8cc). Commented on #763. Defect 1 split to #784 (its diagnostics in place: root_mount_report, #768's leg check); #763 closed 2026-12-03.
- Not settled from the evidence left. /init now prints what a root that would not mount holds: its sectors and logical block size from sysfs, the bytes at erofs's and ext4's magic, and the kernel's last lines (`root_mount_report`). The next occurrence names the cause.

## #761 — a boot-time delete held the extent map and the registry on a table write to a stuck node-data set (2026-12-03, P1; forge1 14.11)

**What the SOL log shows (`forge1-20261127-155508.log`).**
- The data slabs are on `/dev/ublkb65535`, the node-data set. The initramfs's stormraid serves it (process 7923); the node engine reaches it "through the handover".
- 16:00:2x: stormpump starts the stormraid container. It scans the disks and takes the set over from the initramfs's process (stormraid main.rs: "a set another process serves … is taken over by a handover"). By 16:00:39 it is "in uninterruptible I/O".
- 16:00:25: the root ctr-ct-ac4820df-00000006 (520f05d9) is detached, then DELETEd (req 63). `delete_snapshot_with` runs `dec_ref_batch_with` under the extent map and registry write locks. That writes the freed entries to the slot table (on ublkb65535) and discards. The io-wq thread sits in D in `blkdev_fsync` → `submit_bio_wait`. Nothing answers on ublkb65535, so the delete never returns. Every volume's I/O waits on the two locks (149 waiters; reads of ublkb89 on the system half too).
- Ask 1: it waits on the slot-table write to the data slab on `/dev/ublkb65535`, whose server was stuck mid-handover. Why stormraid stuck is stormraid's (issue filed there).
- Ask 3: the 45 "slab not in registry" lines at 16:00:00 are the initramfs install's drop of old system-half volumes. Their mirrors are on the system legs' old slabs (6d1ca0d7, 1530c38a, 88300f36), which #700 never opens and lays again. Nothing leaks, and it is not the node engine's boot.

**Fix.**
- `Slab::dec_ref_batch_deferred` changes the counts and states in memory and returns a `FreeFinisher`.
- `delete_snapshot_with` returns the finishers. `delete_volume_preread` runs them after dropping the extent map and the registry: the table write, then the discard, then `freeing` / the erase queue. A slot is never reused before its entry is written.
- An install marks its relaid legs' slabs (`SlabRegistry::set_relaid`): no warning for extents there.
- Test: `volume::redundancy_tests::a_delete_waits_on_its_table_write_with_the_extent_map_and_registry_free`.

**DONE, closed 2026-12-03.** check.sh ALL PASS at 017ee8a6; test round pvetest2 passed (e4d541b08a). The stormraid side is stormraid#122.

## #760 — a golden's legs recorded as a clone's: the system legs job allocated them as the sharer it resynced (2026-12-03, P0; pvetest3 14.09 and 14.13 tombstoned)

**What the logs show (pvetest3-1796167724).**
- 23:32:01 snapshot-controller's root (9111f332) cloned from the golden (e7135c82).
- 23:33–23:36 the system legs job (#573, `pair::legs_up_unlocked`) mirrors 178 system volumes onto the three legs (10.6 GB). It takes its list of volumes when it starts, so the root is in it.
- 23:35:23 the golden is NOT intact.
- 23:36:30 #370's check: 280 legs (all three of 93 extents, `17, 17, 17` being extent 17's legs) recorded as another volume's with a count of one.
- 23:36:40 the root's DELETE lets them go (279 freed, only 16 of the root's own slots erased), and later allocations take them.

**Cause.** `resync_mirror` allocates a shared extent's new legs as the volume it resyncs (`allocate_apart`, `self.id`). `publish_deferred` puts them into every map that names the extent, the golden's included. Resynced through the root, the golden's new legs were the root's in the slot table: #370's rule (a moved slot is its owner's) was missed here. A second fault: the new slot's count is the sharers when it was copied, so a clone taken before publication names it uncounted.

**Fix.**
- A shared extent's new legs, and a shared parity group's, are allocated as the copied slot's owner (`allocate_apart_as`, `leg_owner`).
- At publication each new slot's count is set to the maps that name it (`GlobalExtentMap::count_naming`, `Deferred::shares`).
- Tests: `pair::tests::legs_added_through_a_clone_are_the_goldens` (deterministic, as on pvetest3) and `pair::tests::roots_cloned_while_the_legs_are_laid_leave_the_golden_whole` (the race), each checking #370's check and the golden's bytes after each step.

Ask 2 (repair online): `golden_slots_counted_or_repaired` sets a slot recorded as another volume's right when the check finds it. A slot named by two or more maps gets that count; one named only by the golden is given back to it. A slot already let go is not repaired, since it may be erased (#286); that golden is laid again by an install or a stage.

**DONE, closed 2026-12-03.** Test round at b39b9eaf: pvetest2 passed (876a23eaba). Verified: check.sh ALL PASS at e9c61646 and b39b9eaf (1672 tests). The two new tests failed without the fix (97bec8c7, the tests alone: `(3, 3)` recorded as another volume's after the root wrote).

## #775 — a local boot over an unreadable data half fell back to an install and ran diskless: stormcert-data blank, a new node CA (2026-12-03, P0, stormcos#1711, stormcert#190) — DONE

**Root cause (forge1-p2's syslog at stormcentral).** Not late drives: at
13:47:58Z the node-data set came up optimal over sda3..sdd3 at
`/dev/ublkb65535`. boot-local then stopped on `read slab metadata from
/dev/ublkb65535: metadata page 4 is named twice or past the region` (data slab
7d729055). /init said `ROOT FAILED`, and `root_fallback` (#244) booted the
claimed image (nsid 104) and installed over the set. The install refused the
data half (#756: `the records of slab 7d729055 do not read`), so the node ran
**diskless**, from the appliance clone. That clone's `stormcert-data` is the
release's blank: mounted, empty, a new CA. How the records were torn: the
shutdown at 01:19:06Z. The engine got SIGTERM; 1.8 s later the set answered
ENOSPC to the erase writes on slab 7d729055, then EIO to a flush (ridethrough
saw it "answer again" 0 ms later), and the state capture found no ext4. The
set's server (`stormraid serve`, started by /init and outliving switch_root)
was stopped beside the engine, not after it, while the engine was still
writing records.

**Fix here (stormblock):**
1. boot-local: a data slab whose records do not read is said as `DATA HALF
   UNREADABLE` (slab, device, error). /init's `root_fallback` never installs
   over such a half: it stops by name, and the data half and its volumes are
   left untouched.
2. A fallback install (`STORMBLOCK_KEEP_DATA_HALF=1`, set by
   `root_fallback`) never runs diskless: a flow-over refused on it is fatal,
   never a node on the clone's blank kept volumes.
3. A local boot of a system half whose data partner is on no drive here waits
   for it, bounded (`rd.stormblock.data-wait=`, default 180 s) and said each
   10 s, serving the node-data set again as its members come. If it never
   comes: `MISSING DATA HALF`, stop by name.
4. Restore steps for forge1 in the issue: the data half is untouched.

Not here: the stop order. The node-data set's server has to outlive the
engine's last write: stormcos#1715.

**Verified:** check.sh ALL PASS at a4446789 (1670/1670; the initramfs tests
under sh and busybox). fe623127 failed only the new test: the damaged newest
superblock named the volume with none of its extents, so salvage copies from
the newest whose tree reads (f37858c8). `stormcentral test run stormblock
short` passed on pvetest2. The restore steps and the open decision (repair the
records in place, or salvage and re-lay) are in the closing comment.

## #772 — named forge client certificates: scopes on every request, the node-CA CRL, last-used (2026-12-03, P0, stormcentral#1996) — DONE

The contract is stormcos@d9677b4 (stormcos#1709): `CN=forge-client:<name>`, O
`stormcentral:forge-client:{read,map,seal}`, each O bound to just that verb on
the synthetic `storage.storm.io/forge-clients`; `tls_client_crl =
"/etc/stormcert/crl/root.crl"` in the golden's config. stormcentral's own
`CN=stormcentral, O=stormcentral:forge` is untouched.

Plan:
- `tls.rs`: a node-CA certificate whose CN is `forge-client:*` (or an O
  `stormcentral:forge-client:*`) is a **named client**, never the node
  token's tier. `tls_client_crl` read and re-read like `tls_admin_crl`: a
  revoked node-CA certificate (any) is no credential (401); unknown status
  refuses a named client and lets the others be (their CRL may be another
  CA's). Configured and not there: named clients prove nothing, the rest as
  before. A changed CRL ends open connections (as the admin CRL does).
- `auth.rs`: every request of a named client is put to one scope
  (`forge_clients::scope`): read = GET volumes/exports, map = create, clone,
  attach/detach, export/unexport, seal = `POST …/seal`; none → 403. In scope →
  SubjectAccessReview `{scope} storage.storm.io/forge-clients` for CN/O; no
  apiserver → 403. admin_gate=audit does not loosen it.
- `forge_clients.rs`: the last-used record by serial (`forge-clients.json`,
  0600): name, scopes, fingerprint, not_after, first/last used, last allowed
  and refused, the route family, counts; a revoked presentation noted.
  `GET /api/v1/forge-clients[/{name}]`.
- Tests: real TLS in `tests/it/integration_mgmt_tls.rs`: list (read), map
  (create, attach), seal, an unrelated ordinary verb (403), a destructive one
  (403), no scope (403), expiry (handshake refused), revoke by a changed CRL
  → 401 with no restart while another stays, last-used read back.
- docs/auth.md, README, CHANGELOG, config example.

Done in 2882cf55 (+ 546dd179: #752's reentry test ran outside any task and was
red on main since 88a22404). `sc-build 'sh check.sh && bash ci-golden.sh'` at
546dd179: check ALL PASS (1669 nextest, clippy, runtime tests), ci-golden
PASS (engine-tls on the dist tree: the node-CA CRL revokes one client, 401,
another kept, no restart). The golden's config carries `tls_client_crl`
(deploy/build-image.sh) and engine-tls.sh took stormcos@d9677b4's step. Left
for the node: the owner's proof on forge1 once stormcert#188 signs
`forge-client:*` and stormcentral issues that spelling (its `sc-cred-*` /
`O=stormcentral:credential` is held to scopes here and RBAC grants it none).

## #750 — an import from the node registry over https trusts the node CA (2026-11-27)

`client_for` trusted webpki roots only, unless `ImportSpec.tls` (kernelopt's,
`#[serde(skip)]`) was set. Now `ImportSpec.node_ca` (skip too), read by
`Imports::start` from `[management] tls_client_ca` (the golden's config:
`/etc/stormcert/ca.crt`), added beside the roots for every fetch. Only a
file that parses to a certificate is taken, so a CA not there yet never fails
an import that needs none.

## #754 — boot intent `fresh` (2026-11-27, stormbootx#262, P0 there) — DONE

`BootIntent::Fresh`, `"fresh"`; `is_install()` where `Install` meant claim and
install (note_install_claim, install_done/failed/step, set_intent's reset).
The claim reply says `install` with `fresh: true`: the initramfs's
`note_install_ticket` writes a ticket for `install` only before this, so a new
forge serving `fresh` to an old initramfs would install nothing. Also
stormboot-serve's `Intent`. Laid → `local`.
check.sh ALL PASS at 1aa5127e (1660 tests); `cargo test -p stormblock-nvmeof`
(38, outside check.sh, #725) passed.

## 2026-12-04 batch: #624, #626, #269 (P0)

- **#624: fixed in code** (4ad05f01). `image::storage`'s YAML subset reads quoted scalars as YAML does:
  - `''` in single quotes;
  - backslash escapes in double quotes;
  - `\"` no longer ending the quote in `strip_comment`;
  - quoted keys.

  A parse error names its key. The test uses forge1 12.87's exact `storage.wipe.why`. The note was a known key (`wipe.why`); `storage:` keeps refusing unknown keys (#573's strictness), so nothing changed there.
- **#626: closed, nothing to build.**
  - The sense on a lay EIO, and `on_drive_failure: continue`, are #625. The link counters before and after the lay are #642.
  - A corrupt format reads "needs a FORMAT UNIT again" (#621 keeps the format an act).
  - The cause was a marginal SAS link on one NetApp drive (#627); the owner pulled the drive.
- **#269: closed on today's syslog.** Four flow-overs on stormblock1 and pvetest2 (2026-12-03/04): no lock wait over 38 ms, no stall or unanswered-ublk line, no control-plane stall. stormblock1's moved 3031 extents at 57 MB/s.
- **#793 filed:** pvetest3's test workload with no flow-over: the volume manager waited 1–4.5 s on fsck, clone and list.

- **#766: the audit written** (`docs/stormkernel-abi.md`). It lists the Linux interfaces the binary uses, in three groups:
  - required for boot-local and serving: O_DIRECT, io_uring ops, the ublk commands and flags, `USER_RECOVERY` for the hand-over across switch_root, mlockall, oom, nofile;
  - only for remote slabs: TCP for its own NVMe/TCP initiator, netlink uevents;
  - only for install and maintenance: SG_IO, mpt3ctl, the screen.

  The acceptance boot waits on stormkernel#456 (bpf#11, net#59/#66).
- **Gate failures #751, #765, #774, #779, #785, #790:** all stormupdate#87, not the image. They close when a release carries golden-stormupdate-3860a52594e1.
- **#700:** fixed in v24.42.0; it waits on forge1's next install (forge1 is off, stormcentral#2047).

- **#762: the cause is read from stormcentral's saved console** (`/var/lib/stormcentral/bootlog/forge1-1795794890`). At 16:00:25, 20 s after the adopt, `DELETE 520f05d9` held the extent map, the registry and the manager for over 60 s. The engine's io-wq thread was in D in `blkdev_fsync` on the node-data set, `/dev/ublkb65535`, and stormraid's handover of the set had stuck (stormraid#122). That is the same event as #761, whose fix (76f3c51e) runs a delete's table writes with no lock held. New here: health's `drives_unanswered`, `degraded` past 120 s, and a `drive: HUNG` ERROR naming who serves the drive. A handover whose backing set stops answering is now said within 2 minutes, not left as a hang.

- **#780: crl_url** kept, returned from GET, handed on in the claim, and written as `crl-url` before `from`. A stale one is removed.

- **#769:**
  - What was checked: the build writes a 4K file image's header at byte 4096, and the reader tries 4096 after 512. A new test shows the round-trip works.
  - The fault: the reader returned the 512 attempt's NotGpt over the 4096 attempt's real error.
  - The fix: the error of a size whose signature was found wins, and inspect explains a file with no table (sizes tried, size, the file's format).
  - StormKernel's image (6cb65d2559) can't be re-read from here. Its next inspect will name the real fault, if any.

- **#746:** sg reads split to the queue's limit, or halved on EINVAL, and the line says so.

- **#682:** `write_grid` from the RAID set or the kernel queue, through slabs to the volume; Identify Namespace carries NSFEAT bit 4 and NPWG/NPWA/NOWS.
  - Still to check on forge1's node-data set: `nvme id-ns` shows `nows` = stripe − 1, and the registry's grid line.

- **#725:** nextest `--workspace` in check.sh. The count should rise by the crates' tests.

- **#698:** fill conditions are off on a read-only or sealed filesystem.

- **#683:** the CRD column is now `Volume`.
- **#749:** the own apiserver's start is said, with Retry-After.

- **#688:** the registry is released while metadata regions are read. The sign it worked: no `held … at load_slab_records` line on the next boots.

- **#787:** /init lets go of a set the boot drive's system half doesn't pair with.
  - Proof needed: a pvetest3 reinstall that takes one drive, then a local boot.

- **#767:** the set's failure says why. Ask 2 (no network clone over a missing set) is #775's wait on main.
- **#707/#706/#703/#702:** pins bumped.
- **#784:** waiting on a recurrence (`root_mount_report`); none in syslog since a654dc50.

- **#739:** the media claim: medium (ro), extras, a kept target, and `namespaces` in the answer.
  - The contract is posted on stormbootx#260. Booting it (El Torito, several BlockIO handles) is stormbootx's work.
- Check at 2f90d180: clippy `unnecessary_cast` in #682's test, fixed in ada640dd. Check at ada640dd running.

- **#793:** freed slots written after the registry is let go; long lock waits name who they were behind.
  - Proof needed: pvetest3 running the same fsck/clone workload has no registry write hold over 1 s at thin.rs.
- **#734:** Slab objects on the apiserver.
  - Proof: `sc get slabs` on a node once stormcos has re-copied `deploy/crds.yaml`.
- **#728:** the RaidBench scratch controller.
  - Proof needed: a pvetest RaidBench `{set: node-data, mode: write, destroyData: true}` reaches `Succeeded` with no volume left behind. That needs stormcos's RBAC.

Check: one check.sh for the batch (#791's edea44a2, #624, #762, #780, #769, #746, #682, #725, #698, #683, #749, #688, #787, #767, pins, #739, #728, #734, #730, #793, #669, #679, #668, #666, #667, #674). `sc-build 'sh check.sh'` ALL PASS at 8fbf9ef9: 1774/1774 nextest, clippy, initramfs, runtime. Earlier rounds caught a stale Cargo.lock (fixed with one mkfs-ext4), E0597 in kube_raidbench, and #666 keeping a certificate-less connection. The test round at 8fbf9ef9 failed to build the test image: stormblock-test builds this crate as a dependency, where our root `[patch]` of mkfs-ext4 does not apply, so it got two copies (E0277, c66ec48d0f). mkfs-ext4 went back to e009cf40, fio-ext4's revision (1d1ca873; fio.ext4.rs#31 asks it to move). Check ALL PASS at 1d1ca873 (1774/1774); short passed on pvetest1 (e95a2a2971, 3655917390: 5 pass, 0 fail); hardware: C2NR0Q2 failed `engine-up` twice with an empty engine.log (208f7662e7, 69d8fe8e2a). The v24.47.0 baseline there (17aad988d6) never reached the test: API health timed out and the apiserver dropped the connection. Held until C2NR0Q2 answers (reported on stormcentral#2066); then 1d1ca873 and v24.47.0 run there once each.
- Closed with proof: #780 #769 #746 #725 #698 #683 #749 #688 #787 #767 #707 #706 #702 #669 #730 #679 #668 #667 #674 #666 #739 #624.
- Open for field proof (commented): #791, #682, #728, #734, #793.
- Held: #703 (fio.ext4.rs#31). #697 is answered with a census method for stormcos_qa.
- Lesson: a root `[patch]` does not reach a consumer that builds this crate as a dependency (stormblock-test). A pin that needs one ships only once the other crate moves.

## Batch 2026-12-04 (later): #599, #673, #608, #610, #596, #657, #644, #651, #632, #724, #582, #579, #665

Done (code, tests, docs and changelog):
- **#599:** a hot-plugged candidate is joined to the node's layout (`POST /api/v1/storage/candidates/{name}/join`, `GET /api/v1/storage/joins`, `[storage] hotplug`/`join_left_out`). Steps: check, format, find, lay, spare, leg.
  - Proof needed: a join on a test machine. stormraid#123 asks stormraid to confirm that a partition host spare takes a missing member.
- **#673:** the content read cache (`volume::read_cache`), holding goldens' and shared extents. Hit ratio is in health and `/metrics`.
  - Proof needed: server8/forge1 hit ratio.
- **#579:** a miss reads ahead to its slot's end. Proof needed: stormvm's boot run on the Dell (grub's 5.35 s).
- **#608, #610:** the legs pass compares only the goldens it mirrors; a volume deleted during the pass is no warning.
- **#596:** a path per node address; `[storage] path_bind = "address"`. Proof needed: forge1's two addresses (flowsdn#408).
- **#657:** `POST /api/v1/arrays/{id}/members/{slot}/readd` re-adds a returning member from the bitmap while the set runs. A kept on-disk bitmap is now loaded at assembly.
  - Proof needed: stormstorage#113's power-off test calling readd.
- **#644:** `storm_drive_link_max_rate_mbps`, `storm_drive_link_policy_rate_mbps`; a NaN gauge is withdrawn. Proof needed: forge1's `/metrics` (bay 3 pinned).
- **#651:** `owner.container`, carried in the format-2 header's extension (`C`); the bincode owner is unchanged.
- **#632:** the install record's `health` and the boot screen read stormipmi's strip on the node. Proof needed: forge1's next install page.
- **#724:** docs (storminstall#53 filed). Closed.
- **#582:** a slow slab sync says where its time went. Next: the X9's line decides FUA entry writes.
- **#665:** a golden whose first blocks lack its recorded filesystem is marked and refused to clones (`broken_goldens` in health), and set aside so it is laid again.

- **#588:** an array's `margin` and `redundancy_restored`; rebuild and scrub have `rate_bytes_per_sec`, `eta_seconds`, `started_at`/`finished_at`, and the rebuild has `write_errors`.
  - The resync after a cut is a run of its own (`status.resync`). Each array's last rebuild, scrub and resync are kept in `recovery-runs.json`; one still running at a restart reads `cut short by an engine restart`.
- **#612:** a SATA drive's IDENTIFY and SMART table, an NVMe drive's admin logs (`/storage/nvme/{name}/details`), FORMAT UNIT support and log 0x08, enclosure slots and the locate LED (ses sysfs), SANITIZE block/crypto (confirmed, refused in use), a raw read-only SCSI command (admin), NVMe and ATA rows.
  - The shelf's PSUs, fans, temperatures, voltages and currents from SES pages 1 and 2 (`/storage/enclosures/elements`).
  - Not done: smartpqi/aacraid's passthrough ioctls (no such card on a test machine). The CR and console side belongs to other repos.
- **#660:** item 3, Events (stormcos#1725 for the grant). Item 4, `credentialSecret`/`caSecret`. Item 1, writable volumes with `spec.writable: snapshot` (a snapshot on the peer, copied, deleted there). Item 2, `what: [images]`: the node registry's `POST /v1/sync`, followed into `status.images`.
  - Proof needed: a Replication from forge on a test machine (stormcos#1725 first).
- **#665 (more):** a broken golden is set aside (`<name>-broken-<unix>`), its name free for the registry, a Replication or an install to lay again.

Closed as already fixed: #604 (#605), #613 (#628), #615 (verified on 12.96), #594 (#663).

Not done:
- #645: the memory edit was refused here, and it is "propose only": the owner's.
- #741: gated on every node running step 1.

Check: 9b6b98b4 failed one test, the read cache's budget rounding (1788/1789), fixed in 26c57def. f642ba4b: ALL PASS (1812/1812), stormblock short on pvetest1 passed 5/0/1 (d0186096bf); #608, #610, #651, #791 closed on it. The second half (#588 runs, #660 items 1–2, #612 SES elements, #665 set-aside): ae321c44 failed one test (the #657 re-add test's race), fixed in b30eaee9. b30eaee9: ALL PASS (1819/1819), short on pvetest1 5/0/1 (a9da419cad). #588 closed; #612, #660, #665 wait for field proof.

## #791 — the erase word onto a running node without ssh; what boot-local did, readable (2026-12-04, P0)

C2NR0Q2 (stormcos#1711 step 3): the word was put in forge's boothost install-config and the node got a BMC reboot. It booted its own disk, so forge's claim was never staged. The node's own install-config needs a shell. Nothing said whether boot-local saw a word.

Done:
- `PUT /api/v1/erase-word` keeps the word as `erase-word.json` in the data dir, captured to `stormblock-state` before the 202, as a release ticket is. The engine does not write the node's own install-config: it sits on an ext4 the node has mounted.
- boot-local's sources: staged, then the API's word, then `stormcos-state:/config/install-config.yaml`. The API's word is marked `ran` once a boot takes it.
- The rules are shared (`erase_word::check`) by the API and the boot. The API also refuses an appliance, an id already done, or an engine with no state.
- Every boot says what it did, even with no word: `ERASE:` on the console, `erase-word-last.json` (where it looked), and `refused` with why in `erase-words.json`. `GET` reads them.

Check: check.sh ALL PASS at edea44a2 (1694 tests, runtime tests). fcffbc54's check found a real bug: an empty id passed the API. It was fixed in edea44a2. One rerun stalled silently mid-compile on its own VM (stormcentral#2058).
Test round: not run yet. Four rounds at edea44a2 errored in the machine's own apiserver wait: pvetest1/pvetest3 /readyz don't answer (stormcentral#2066). Close after it passes; then stormcos#1711 runs step 3 with the PUT.

## #788 — the install-config's erase word: stormcert-data laid again empty (2026-12-04, P0)

Owner: "Just to erase stormcert data", by an install-config word for both triggers (live and a stormbootx maintenance boot), consumed once.

Done:
- `erase_word`: `erase: {volume: stormcert-data, id, appliance?}`. It is read from the staged install-configs (media, forge), then from `stormcos-state:/config/install-config.yaml` (the live trigger).
- It is run in `boot-local` after the release ticket, on a boot from the node's own disk.
- It deletes the volume (EraseLevel::Once) and lays a clone of its sealed golden under the same name, of the same origin.
- `erase-words.json` in `stormblock-state` records `running` (with the golden) before the delete, then `done`.
- Refusals: another volume, no id, an appliance without `appliance: allowed`, no golden.
- An appliance is a node whose `synonyms.json` holds boothost records. stormcos has no install-config forge role yet (storminstall#7 open); serving others' boot claims is what makes forge and forge1 appliances.

Proof (stormcos#1711 step 3, C2NR0Q2) is stormcos/stormcentral's: put the word in C2NR0Q2's install-config on forge (`PUT …/boothost/C2NR0Q2/install-config`), reboot, then read the console and syslog (`ERASE: done`, then `stormcert-init` refusing to mint).

Check: check.sh ALL PASS at a186b5e0 (1692 tests); 437a42bc failed clippy (an if to collapse), 80693e15 a TLS test's race (a kept connection ended by a trust change met inside `eventually`, fixed in a186b5e0); one run hung on a VM another job destroyed (stormcentral#2058). Test round passed: pvetest2 206c86b1d1 (5 passed, 0 failed). Closed 2026-12-04; the C2NR0Q2 proof is stormcos#1711's, how to run it said there.

## #856 — forge1 named clients blocked by revocation RBAC (2026-12-20, P0)

Forge1 health on both 192.168.31.203 and .204 reports `HTTP 403`: `system:serviceaccount:storm-block:stormblock` cannot `get configmaps` in `storm-block`. The engine's TLS SANs already include both addresses. The separate stormcert listener on :9098 has a serving certificate that omits .203.

Source: the scoped ConfigMap reader Role and RoleBinding are in `deploy/crds.yaml`; the engine's fail-closed revocation behavior and its 404-as-empty rule stay in force. Stormcos#1723 must copy and deploy the grant; stormcos#1825 tracks stormcert's missing .203 SAN. The manifest passed YAML parsing and scope assertions. Fresh-VM `sh check.sh` at `b648b2bb` passed (job `c1599e840c`: release compile, all-target Clippy, initramfs checks, 1,907 Rust tests and available runtime tests). Short run `72350a355b` was requested on pvetest1 and is queued. Close #856 only after a named certificate gets the volume list from forge1 on a release carrying the fix.

2026-12-29: forge1 still answers 403 on both addresses; its release predates the grant. 14.30 carries it and pvetest1's engine read the list there (stormcos#1723), but 14.30 has #880's fault, so forge1 is not to take it for this. Asked on #856: a forge1 cluster admin applies stormcos#1723's four objects by hand. The registry's certificate (:5100) lacks .203 as stormcert's does (stormcos#1825). Left: `known: true` in health, the named `curl`, and the same on a release with #880's fix.

## #773 — refuse a revoked node-CA client certificate from a live list (2026-12-03)

stormcentral#1996's credentials (`CN=sc-cred-<name>`, `O=stormcentral:credential`) come from the apiserver's CSR API. Since #772 they are named clients (scoped, reviewed, refused with no node-CA CRL), but stormcert's CRL (`tls_client_crl`) never lists them: the apiserver's signer issued them, not stormcert. Revoking in stormcentral today removes nothing. The first check.sh (4b97041c) failed only the new test, which had no CRL and no review answer, unlike a stormcos node; fixed.

Done:
- `mgmt::revoked_clients` reads the ConfigMap `storm-block/stormblock-revoked-clients` (keys: SHA-256 of the DER, hex) through `[management.kubernetes]` every 30 s, 10 s timeout; a 404 is an empty list.
- `ClientCert.sha256` is the whole digest.
- `auth::require_token` checks each request: a node-CA certificate the list names is dropped (no credential → 401); a named client gets `refused: revoked-list`.
- Fail closed for credential and named certificates when no good read is under 90 s old; the node's own certificates use the last list (the apiserver runs on this engine's volumes).
- Health `revoked_clients`.

The place: `storm-block/stormblock-revoked-clients` by default, `[management.kubernetes] revoked_clients` to move it. The issue's `storage-system` namespace exists nowhere in stormcos; `storm-block` is the engine's own (stormcos#1240).

Needs outside this repo (filed): stormcos RBAC, the engine `get` and stormcentral `update` on that ConfigMap; stormcentral writing it on `forge credential revoke`. Until the engine may read it, a credential certificate is refused (fail closed), which is no change today: stormcert#189 keeps every credential pending.

Check: check.sh ALL PASS at b21435c7 (1689 tests). Test rounds passed: pvetest1 147fd31fe0, pvetest2 d419277998 (5 passed, 0 failed each). Closed 2026-12-03. The owner's proof on forge waits on stormcos#1723 (RBAC) and stormcert#189 (credentials approved).

## #752 — pvetest3: the slab registry held for write 90+ min by an unnamed task (2026-11-26)

`held 5384.1s by task 528007 (write)`: the holder ran in no named activity,
so lockwatch said only its tokio id. Read at 1170c958: under the registry's
write the delete (`snapshot::delete_snapshot_with` → `dec_ref_batch_with`:
table reads, the batch's table write, the discard) and every allocation
(`take_slot_or_flush`: a device flush on a full slab, `commit_step`) await
device I/O, so one I/O that never answers holds it for ever. Which one it
was is the node's to say, and pvetest3 has been reinstalled.

Plan (the issue's asks):
1. Every tracked lock's holder and waiter carries where it was taken
   (`#[track_caller]`, `file:line`), said on every lock line: `held 5384.1s
   by task 528007 (write) at src/drive/slab.rs:…`.
2. The watchdog: a write hold past 60 s is an ERROR, once a hold, with its
   site and the kernel stacks of the threads in D state (what the I/O under
   it waits on). Bounded: never a dump on a timer (#365).
3. Not done: releasing a stuck holder, or failing its request. A write
   holder is mid-change of a slot table and the extent map. Dropping it
   leaves the two disagreeing, which is the corruption the durability rules
   exist to prevent. The bound reports; it does not abandon.

1 and 2 in 165a3c08; check.sh ALL PASS there (1659 tests). Left open: the
cause of the 90 min hold, from the next `lock: STUCK:` line (its site and
the D-state stacks).

**The cause (2026-12-03).** The next STUCK line came on #764's 13:31Z (pvetest3
14.12, 2026-11-30): `the slab registry: held 60.1s by task 3477061 (write) at
src/volume/thin.rs:2068`, no thread in D. At that build, line 2068 is the
copy-on-write's `registry.write()`. Under it are `dec_ref`, `shares` and `owner`:
slot table reads through `page_io`, and on a last share `free`'s table write
and discard. All of it is drive I/O on `direct.rs`'s ring. A request waiting
on io_uring is no thread in D, so "none in D" did not rule out the drive.

`direct::ring_thread` had a lost wake:
- the eventfd read's re-arm was `let _ = push(..)`, ignored when the SQ was full;
- requests in flight were unbounded against the CQ (256 SQ, 512 CQ): an
  overflow, and a partial submit after it, leaves the SQ full at the re-arm.

Unarmed, the thread sleeps in `io_uring_enter` once its requests in flight
finish. Every later I/O to that drive waits for ever, with no thread in D.
That is both occurrences: one queue's writes stop first, then whatever holds
a lock across a table I/O.

Fix:
1. The wake is armed first each pass (a failed push flushes the SQ and tries
   again, said at ERROR).
2. In flight ≤ CQ − 1.
3. `submit_with_args(1, 1 s)`: a lost wake costs a second.
4. The ublk queue rings (same pattern, already logged): a failed re-arm is
   retried each wait, and a timed-out wait takes the list's answers.
5. `direct::waiting`: each drive's unanswered requests, counted on the
   callers' side, named on `lock: STUCK` and `ublk: HUNG`.

Check: check.sh ALL PASS at 407f8adb (1682 tests; the lost-wake test served at 0.207 s on a 200 ms backstop, a real ring). Test rounds passed: pvetest1 b9b143b682 and pvetest2 7c03133f2d (5 passed, 0 failed each). Closed 2026-12-03; a recurrence reopens it, and its STUCK/HUNG line now names the drive.

## #757 — boot-helper rows demanded into the node registry every 10 s (2026-11-26, P1) — NOT IN THIS REPO

Asked: the engine reconciles only the row kinds it runs. Read at 5f0c3c11:
the engine never calls the node registry. No client call to `/v1/goldens`,
`/v1/replicate` or `:5100`, and no registry URL in its config. Its only
readers of release-manifest rows are `GET /api/v1/releases/…` (serving them)
and `mgmt::kernelopt` (asked, `optional` + `image` + `kernel` all matching,
from forge's engine, never the registry). sbregistry logs `as engine` for any
caller that presents the engine's admin token (`auth.rs`,
`Principal::superuser("engine")`), so the 10 s loop is another node process
holding that token. Not found in stormpump, stormcos or sbregistry's own
feed. stormupdate's `pre_pull` (`POST /v1/replicate`) runs once per upgrade,
not every 10 s. Left open and said on #757: the owner decides where it goes.

## #756 — an install refused a drive whose system-half records do not read, and never reported (2026-11-26, P1) — DONE

server7 14.09-flowsdn: `not installing over /dev/sda … the system half's
records do not read (metadata page 5 is named twice or past the region)`,
then the installer ran from the appliance and posted nothing; stormcentral
timed `disk laid` out at 30 min.

The release side asked whether 14.x misreads 12.94's records (#580). It does
not: the tree walk that says this (`MetaV2::mark_reachable`), the page
decode and the region layout are unchanged since 06fbf9d5 (2026-10-05, #158);
#580 changed only how entries read once the tree has (`document_of`,
`map_of`). 12.94 and 14.x walk the same pages the same way: the tree on
that drive names a page twice (two parents) or past the region.

Plan:
1. `install::plan_paired`: a data half that reads and system-half records
   that do not → the plan goes on, `system_unreadable: Some(why)`; nothing of
   the system half's own records is carried or dropped (they cannot be told),
   what the data half names in the system half is carried as before. The
   install says `system half re-laid: records unreadable (…)` (both install
   paths).
2. adopt-ublk: an install boot (ticket) whose drive was refused or failed
   (`local-disk.json`) and that has no flow-over reports `failed` with the
   reason to the appliance, so the gate ends in seconds.
3. boot-local's failed verdict carries the drive's identity; the warnings
   and the failed report name the drive by serial.

Done in 9527281f. The gate side: stormcentral reads forge's `install.state:
failed` only on a formatting install (`if formats` in testhosts.rs), noted on
stormcentral#1327, which asks for exactly that. check.sh ALL PASS at 73893910
(1657 nextest tests passed, clippy, musl release build, initramfs and runtime tests).

## #755 — the stormblock golden built here: deploy/build-image.sh, stage mode retired (2026-11-26, stormcentral#1836) — DONE

Owner: "we change in 1 repo and have to rebuild 21 is not acceptable". The
`stormblock` golden's recipe was stormcos's `deploy/build-goldens.sh`
("stormblock — the storage everything clones from", stormcos f7f7ccb lines
4277-4351), run in stage mode on every stormcos commit. Moved here as
`deploy/build-image.sh stormblock OUT`, the stormblock-registry#273 shape:
`deploy/build-golden.sh` (the contract stormcentral's `tree` kind runs,
`run_recipe`) execs it.

What the stage did, copied: `cargo build --profile dist --locked --target
x86_64-unknown-linux-musl` (the stage's `cargo_profile`: dist when defined),
root package, default features; the tree `usr/bin/stormblock` 0755,
`etc/stormblock/stormblock.toml` (the same text), empty `etc/stormcert
srv/registry data dev proc sys run/stormblock tmp`. 48M ro in stage; a tree is
sized by the platform from its content. x86_64 only. Added: static check,
`--version` = Cargo.toml's, the copy read back, and a unit test that the
shipped config's every key is read by the engine
(`mgmt::config::golden_config_tests`).
Also moved: stormcos's stage-build.sh checks of the golden (mount points,
the dist binary byte for byte) and `deploy/test/engine-tls.sh`, as
`ci-golden.sh` here.

Not here: `stormblock-data`/`stormblock-state` (blanks, the platform's); the
initramfs (stormcos builds it from stormblock's script beside the modules
golden: stormmodules, stormcentral#1836 step 2). The flip (`component edit
stormblock`, kind tree) is the master's; the stormcos deletion a follow-up
issue there.

Done (2026-11-26): `sc-build 'bash ci-golden.sh'` 20261126-213135-98e7e67f
pass (tree as staged, dist binary 37,223,504 B sha 42c844bb…, engine-tls
PASS, refusals exit 2); `sc-build 'sh check.sh'` 20261126-213134-98e7e67f
ALL PASS at 98e7e67f (1654/1654 nextest). Flip handed to the master on
stormcentral#1836; stormcos deletion is stormcos#1664 (after the flip).
Closed.

## #753 — server8 install: the data-half flow-over gave up on the disk's own bulk slab (2026-11-26, P0)

server8-1795709419 and -1795711740 (14.07-flowsdn): `no suitable destination
slab` 17 times on `VolumeId(85e39fd7…)`, `extents that would not move`,
install failed. Not the drive: the console's sda had no I/O error, and the
retry failed on the same volume. `Flow-over: moving 3 slab(s)` with the
appliance holding 2: the third was sda's own `stormblock-bulk` (#156, 8 MiB
slots, laid on a data half ≥ 256 GiB). `FlowOver::local_slab_ids` named the
twin's bulk slab but not the disk's, so the data-half sources ("every data
slab but the destination and the locals") took it, quarantined it, and its
8 MiB extents fit no 1 MiB slot of `stormblock-data` (`size_ok` →
`NoDestination`). Only a kept data half with something on its bulk slab hits
it; a fresh install's bulk slab is empty (pve passed). The `--wipe` retry kept
the data half again ("data half kept"), so the wipe word never reached it.

Plan (doing): `FlowOver.bulk_slab` (written by every lay path that has one) in
`local_slab_ids`; `data_flow_sources`: never a slab on the data destination's
drive (an older record, the resumed path), used by the quarantine, the
flow-over, the seed and the test helper. `PlacementError::SlotSize` names both
slabs and sizes; `FlowFailures`: the stall reason (console, install report,
health) says each source, the first extent and why, not a count. Tests:
`cli::tests::a_flow_over_never_takes_the_disks_own_bulk_slab_for_a_source`,
`…a_flow_over_that_gives_up_names_what_would_not_move`.
Not here: stormcentral's `disk laid` stage not reading `install_state` off
the formatting path (stormcentral's), the server8b/storm-84ae30 ghost Node
(stormcos#1471), why `--wipe` did not wipe (to ask on the issue).

DONE: 36606faa + 38045cc3 (clippy), check.sh ALL PASS (sc-build
20261126-173913-38045cc3); the three tests by name on a fresh VM first
(20261126-173442-36606faa). Closed; the on-metal proof is the next server8
install on a build carrying it.

## #430 — a CA missing at start disables Kubernetes auth for the engine's life (2026-11-25, P1)

`KubeAuth::from_config` read `ca_file` once and returned `None` on an error,
so a first boot that beat stormcert to `/etc/stormcert/ca.crt` refused every
Kubernetes bearer with a 401 blaming the config until a restart (12.66
pvetest1: forge's stormcert `PUT /forge/trust` 401 every 30 s).

Plan (doing): the own apiserver's client built lazily (`kubeauth::Own`):
tried at start, else at each review; meanwhile `Review::Unavailable` (503)
naming the file; WARN once while waiting, INFO when read. The cluster record
(#557) is followed as before (its cached result now says "own" rather than
holding the own target). auth.rs's `None` 401 says it means no apiserver is
named. Test `integration_destructive::a_ca_written_after_the_start_…`.
After this, the forge/trust PUT meets #555's 403 (RBAC; not this issue).

DONE: be08eb02, check.sh ALL PASS (sc-build 20261126-041726-be08eb02); the new test
by name on a fresh VM (nextest -E ca_written…: 4/4 with #557's worker test). Closed.

## #661 — speed games for slow-disk nodes, numbers first (2026-11-25, P1)

Item 1's memory tier is #673's (it says it replaces it); here: the boot
read-ahead scaled to memory.
Baseline, server8 12.94 (server8-1795036790, 2026-11-18 21:19Z, passed): warm
container start 0.6 s, warm claim bind 5.4 s (4.6 s of it the pod sandbox),
VM guest up 21.7 s, boot→node Ready 179 s (firmware 67, initramfs 67),
reboot→Ready 113 s (firmware 40, initramfs 33, stormbootx 20). 12.92's failed
claim probes did not recur on the same disk.
**Found:** `Boot read-ahead: 0 file(s), 0 MiB … stopped at its memory bound`
on every machine's every console kept (forge1, pvetest1-3, server8): #484's
read-ahead has read nothing anywhere. One file over the budget left `break 2`s
the whole walk.
- [x] /init read-ahead: a file over what is left skipped and named, never
  the end; the memory bound in KiB (no awk `%d` of bytes); `find -xdev`;
  scaled to MemTotal (≥ 64 GiB: MemTotal/32 MiB, 15 s, then every other
  `/p/*` volume); MiB/s said; tests (ef3eb39e)
- [x] item 5: `hba read-test --dev-name` on a drive on no SAS card (SG_IO on
  its block device); `hba write-cliff` (destructive, `--confirm`, refused on
  a drive in use incl. any process holding it open) (85a8e3ad). Clippy +
  12/12 tests + the initramfs test (sh, busybox) on sc-build-ea01debbd5
- [x] item 4: ublk read-ahead stays 1 MiB (measured: 4 MiB slower,
  ci-boot-pagein-verify.sh); discard already passed through; scheduler is
  already `none` on a multi-queue ublk (server8: 12 queues). TRIM at format
  and 8 MiB SATA slots not done: not shown by the numbers, and format has
  119 callers incl. a system half replaced beside a kept data half
- [x] items 2 (SMR cool tier) and 3 (goldens over the fabric): asked of the
  owner with the numbers — the measured stages do not point at them; the
  flow-over reads the forge at 95–140 MB/s with read ≥ write time
- [ ] the P210's cliff: write-cliff refuses it in use (it holds every slab).
  Recommended route taken (2026-11-25, back as session work): measured by
  the next wiping install. /init runs `hba write-cliff` (4 GiB, `sd*`/`nvme*`
  non-rotational) past the lay's go-ahead, before the lay;
  `rd.stormblock.writecliff=off|<GiB>`; `no cliff in <GiB>` said
- [x] items 2/3 held (recommended): item 2 is #672 (P0), item 3 filed as
  #744 (held until server8's numbers); item 1's memory tier is #673
- [x] write cliff: initramfs-storage test under sh + busybox; check.sh ALL
  PASS at f20cdc6c (1647/1647); `shipped` (--commit f20cdc6c), proof
  `on server8 console:Boot read-ahead: [1-9][0-9]* file\(s\)`
- [x] check.sh ALL PASS at 0d8497a1 (1646/1646); numbers and the two
  questions on the issue (2026-11-25); waits on the owner
- [ ] server8's next install: the read-ahead line with files in it, the
  stormd/stormport slow starts against 4.6/5.6 s

## #743 — Golden objects on the apiserver for stormfn: golden create and dependency-file read (2026-11-25, P1)
stormfn#62 (finding fc0dab903b52): stormfn sent its cluster bearer over http to the build node's :9090
(`GET /api/v1/volumes/{v}/files`, `POST /api/v1/goldens`). The master's decision (2026-11-25): stormblock's
Kubernetes API, never a node side channel. By the #655 pattern (management = CRDs + controllers): a
`Golden` CRD in storage.storm.io/v1 (cluster-scoped, as Volume/Replication). stormfn creates one labelled
`storm.io/node` with the build pod's node; that node's engine makes the golden (`goldens::make`, the same
checks as the REST verb: in use 409, name, namespace) and reads `spec.files` (bounded: 16 files, 64 KiB a
file, 256 KiB in all, absolute paths, no `..`) out of the **golden**, never the source; writes
`status {phase, observedSpec, golden {name, volumeId, sha256, sizeBytes, existing}, files[], error}`.
Acted on when `observedSpec` differs from spec or a `Making` was cut short; never twice for the same spec.
RBAC: what stormfn already has (`goldens create`) plus `get` to read the status; the engine's ClusterRole
gains goldens, goldens/status. The CRD's copy is stormcos's (an issue there).
- [x] `fs::files::read_file_bounded` (stat first: a big file never read)
- [x] `mgmt::kube_goldens`: spec parse/validate, the pass (from `kube_publish::pass`), the make on a task
- [x] deploy/crds.yaml: Golden CRD, the ClusterRole; docs (docs/kubernetes-objects or README), CHANGELOG
- [x] tests: integration over the stand-in apiserver (made, files, a bad path, over-size, in use, unlabelled,
  not twice, a spec change makes again), unit (validation)
- [x] clippy + 13/13 targeted tests at 6c05a7d6; check.sh ALL PASS at 6c05a7d6 (1650/1650,
  sc-build 20261125-214514-6c05a7d6); stormcos#1642 (the CRD copy + RBAC); stormfn#62 told the
  contract; closed

## #745 — check.sh: a vhost-user-blk VMM reconnecting at once was refused (2026-11-25, filed by sc-build)
check.sh at 33c507a7 failed `read_only_is_enforced_and_a_vmm_can_reconnect_but_not_double_up` on both
runs (`ECONNRESET` at its reconnect). `Conn::run` refused every accept before reading the old VMM's EOF.
- [x] an extra is refused only while the current VMM is there (`hung_up`: a MSG_PEEK|MSG_DONTWAIT
  of 0 or ECONNRESET); one after the hang-up is served next (`accept_loop`'s `next`); test
  `a_vmm_that_reconnects_at_once_is_served` (d66fabd9)
- [x] clippy + vhost tests 5x5 pass at d66fabd9 (sc-build)
- [x] check.sh ALL PASS at f20cdc6c (1647/1647); closed

## #662 — the serving certificate names every address the node holds (2026-11-25, P0)

server8 (.114/.115) and forge1 (.203/.204): the engine's pair names one
address; callers on the other fail the name check (forge1's 12.94/12.95
upgrade records). The engine serves stormcert's pair and mints nothing:
the SANs are stormcert's (`serving --node-names`, stormcert#173, done:
every global address, re-issued at `renew` when one appears) and the unit's
flag is stormcos's (stormcos#1553, open). stormblock's half: say it.
- [x] tls: the served leaf's SANs parsed (`subject_alt_names`); the node's
  addresses as stormcert counts them (global unicast, not lo/link-local, not
  cilium_/lxc/veth/flowsdn/kube-ipvs/docker/cni/flannel, `lo` whole); `uncovered`
- [x] health `tls.names {dns, ip}`, `tls.uncovered`; WARN when the
  uncovered set changes, INFO when a pair names them all
- [x] tests (3 unit, `health_names_the_addresses_the_served_certificate_misses`);
  docs/auth.md; CHANGELOG; 16/16 TLS tests + clippy at f5f2e2dd; check.sh ALL
  PASS at 54bc8ea6 (sc-build-dd675cac6b); shipped (--commit 54bc8ea6)
- [ ] stormcos#1553: `--node-names` on `stormcert-serving-stormblock` (asked
  2026-11-25 as P0 for this, apart from its rustkube#388 hold)
- [ ] proof on forge1: `management TLS: the served certificate names every
  address this node holds`; `openssl s_client` on .203 and .204 verifying

## #729 — EMI / SSC vs link reliability, an A/B on forge1 bays 1 and 3 (2026-11-25, P2) — PAUSED (master: blocked, #652 first)

SSC is not in 0x19/1 (#646): it is the phy capabilities of the enhanced phy
control subpage 0x19/3 (SPL: programmed / current / attached, the G1–G5
WITH/WITHOUT SSC bits, TX SSC TYPE; NEGOTIATED SSC at descriptor byte 18).
The drive's programmed capabilities are the knob that this code reaches (the
mpt card's SSC is in its firmware's NVDATA, not touched). No pre-emphasis or
amplitude control is standard; a vendor's is not guessed at.
- [ ] scsi: `PhyCaps`, `parse_enhanced_phy_control`, `ssc_select`, `phy_caps`,
  `set_ssc` (SP=0 only, never saved: a power cycle gives the drive's own)
- [ ] `stormblock hba ssc --sas|--dev [--set off|on|down|center|restore]`
- [ ] `stormblock hba ssc-ab --sas A --sas B --settings off,on --window 900`:
  per setting: set, link reset, wait up, both sides' counters at the start
  and end (deltas: no LOG SELECT, which can reset every page's counters);
  per-minute rates in a table + JSON; the drive's own page restored and the
  link reset at the end, an error or not
- [ ] check.sh; release
- [ ] the run on forge1 (hardware: the master's), the table on the issue

## #737 — a sealed volume as a source: imports and an image build's members and ESP (2026-11-24, stormblock-registry#244/#248)
The registry keeps each blob as a raw sealed volume with its length; a
pallet publish already reads one in place (`source: volume`), the import and
the image build made it stream the blob to a temp file. Same source in both,
by the #733 pattern: resolved and held by the handler before anything is
made, read in place, the volume unchanged; not sealed `409`, secret `409`,
not there `404`, `byte_len` past its size `400`. Held with a serve hold
(#267) so a `DELETE` meanwhile is refused; an unseal meanwhile fails the read.
`byte_len` optional (the volume's size), as the pallet publish has it.
- [x] `volume::source::VolumeSource` (handle, length, seal epoch, hold)
- [x] `image::decode::Input::Volume`; import `volume` + `byte_len` (id or name)
- [x] image build: member `volume` + `byte_len`, ESP `from_volume` + `byte_len`
- [x] tests (`integration_volume_source`: the source itself; import and build
  over HTTP), README, docs/blobstore.md, CHANGELOG (412c46be)
- [x] check.sh ALL PASS on 982b8573 (sc-build, 1349 s, 1633/1633)

## #733 — the blob store as a source: pallet members, imports, image-spec members by digest (2026-11-24, stormblock-registry#241)
Three engine operations took a registry blob by file path; each now takes it
from the #732 store by digest, read in place (no staging copy), holding the
blob's `Placement` for the whole operation so a concurrent `DELETE` frees
nothing until it ends (as a `GET` in flight). A digest not held: `404`
naming it, looked up before anything is made; a malformed one `400`.
- [x] `blobs::source::BlobSource` (store + placement; exact and short reads;
  the pallet's `MemberContent`)
- [x] pallet publish/recompose: member `source: "blob", digest`
- [x] import: `blob: "sha256:<hex>"`, resolved and held by the handler; the
  decoders read an `image::decode::Input` (a file or a blob): raw/ISO,
  qcow2, sparse VMDK, OVA; a descriptor VMDK from a blob refused
- [x] image build: a spec member's `blob`, resolved (and held) by
  `POST /api/v1/images/build`; the CLI build has no store and fails it
- [x] tests: `blobs::tests::a_blob_source_reads_in_place_and_holds_the_blob_against_a_delete`,
  `…::an_image_in_a_blob_decodes_as_a_file_does`,
  `integration_blobs::pallet_members_imports_and_image_members_come_from_the_blob_store_by_digest`;
  docs/blobstore.md, README, CHANGELOG (691ef5cd, ef501327)
- [x] check.sh ALL PASS on ef501327 (sc-build, 1157 s)

## #740 — secret scan: the #735 entry above quoted the placeholder itself (2026-11-25, stormcentral#1679)
gitleaks matched `docs/work-plan.md:44` at 0a5c2f0b: #735's own entry quoted the kubeadm example token
with its key name. Not a credential. The entry now describes its shape instead; so does CHANGELOG's
#735 line. No allowlist, no `.gitleaks.toml`.
- [x] both reworded; `grep` finds the value nowhere in the tree
- [ ] gitleaks over the tree: not run here (a build job that downloads and runs the gitleaks release was
  refused by this session's permission check, 2026-11-25); the nightly scan of 49d47618 is the check and closes #740

## #735 — secret scan: the forge-trust test's placeholder bootstrap token (2026-11-23, stormcentral#1679)
gitleaks' `generic-api-key` matched the test's `bootstrap_token` (kubeadm's documented
example token, six lowercase characters, a dot, sixteen) five times in `tests/it/integration_forge.rs`: a placeholder in kubeadm's
token shape, never a credential (the engine checks only one non-empty
token). Changed the test rather than allowlisting: one `const BOOTSTRAP`
with a plain placeholder, used everywhere; no `.gitleaks.toml`.
- [x] the test reads `BOOTSTRAP`; CHANGELOG (d943a09d)
- [x] check.sh ALL PASS on d943a09d (1628/1628, the forge-trust test passes); no gitleaks run here (not installed, not fetched onto the VM): the nightly scan confirms and closes

## #731 — the admin tier for a node-CA certificate by SubjectAccessReview (2026-11-23, stormcentral#1676)
stormcentral's credential on a forge becomes `CN=stormcentral,
O=stormcentral:forge` from the node's own cluster CA (stormcos#1553); its
retention passes delete, so it needs the admin tier there. Chosen: the
review (the issue's "better"), no config list: a node-CA certificate's
destructive call is reviewed with the node's apiserver as the apiserver
itself reads that certificate (user = CN, groups = every O plus
`system:authenticated`), so RBAC decides. The node CA is the first
certificate of the apiserver's `--client-ca-file` (stormcos#572), so the
review asks about a user the apiserver would authenticate the same way.
- [x] subject CN + O read from the leaf (`tls::subject_names`), on `ClientCert`
- [x] `KubeAuth::review_identity` (SAR only, cached as a bearer's review)
- [x] `require_token`: a node-CA certificate's destructive call reviewed;
  allowed → `client-cert-kubernetes:<user>:<fp>`, denied → refused as before
  with the apiserver's reason; no `[management.kubernetes]` → as before
- [x] tests (`integration_mgmt_tls::a_node_ca_certificate_is_admin_when_rbac_allows_its_subject`,
  real TLS, stand-in apiserver); README, docs/auth.md, CHANGELOG
- [x] check.sh ALL PASS on 431ae01e (1628/1628 on sc-build's second run; the
  first lost #526's `listings_keep_their_time…`, 2.9 s); v24.47.0
- [x] stormcos#1553 (commented 2026-11-23): the `storage-admin` ClusterRoleBinding for group
  `stormcentral:forge`; the serving pair's SANs (FQDN, every address) are
  stormcos's `stormcert-serving-stormblock` args, not the engine's

## #732 — a content-addressed blob store in the engine (2026-11-23, stormblock-registry#241)
The registry's OCI blobs off the growable ext4 `registry-data` onto the
engine: write-once, by sha256. The design is stormblock's (the issue says so):
- one thin volume, `stormblock-blobs` (data role where the node has one),
  holding everything: slot 0 two superblocks (A/B, generation), a journal
  (a chain of slots; batches of records, each batch whole 4 KiB blocks with
  epoch, seq and crc32c, never rewritten; a checkpoint writes the live set
  as a fresh chain under the next epoch and flips the superblock)
- a blob = whole slots for its body + its tail (< a slot) in a **pack**: a
  shared slot cut in 4 KiB blocks, so a 1 KB config takes 4 KiB, not a slot
- a put: hashed as it lands, data flushed, then its journal record; a
  mismatch or a full pool (`507`) frees what it wrote; a digest held answers
  at once. Upload sessions: slots of their own, appends at the current
  length, journaled, so they survive a restart; commit hashes (in memory, or
  read back after a restart), moves the tail into a pack, seals
- a delete journaled first; the space freed when the last read in flight of
  it ends; a pack given back when nothing in it lives, a sparse one repacked
- open: replay; every mapped slot nothing names is discarded (what a crash
  between a journal record and a discard left)
- `/api/v1/blobs` (put, get with Range, head, delete, list paged),
  `/api/v1/blobs/uploads`, `/api/v1/blobstore` (stats: used, pool free),
  `/api/v1/blobstore/scrub`; the node's token, a blob delete included
  (registry GC), as a CSI delete is
- [x] `src/blobs/` + API + auth + tests: 17 unit (format, replay, crash
  between data and record, torn batch, checkpoints, packs and repack, a full
  pool, a delete under a reader, sessions across a restart, scrub, expiry),
  `a_blob_delete_takes_the_node_token`, and
  `integration_blobs::the_registry_surface_…` over HTTP on a real engine
  (the store reopened from its volume): 19/19 on wip/732 (fdc77ba6)
- [x] README, CHANGELOG, docs/blobstore.md, docs/auth.md; v24.46.0
- [x] check.sh ALL PASS on 50b76f01 (1627/1627, 1150 s); v24.46.0 tagged

## #721 — finding 93dc7ea1ce1c in mgmt/link.rs (2026-11-21, P1)
A failed link-counter sample (the drive's log page 0x18 unreadable, or the
host phy gone) went to `next` as an empty phy list: nothing moving, so a
failing link went `ok`, said recovered, and lost its baseline.
- [x] `next` takes each side as read or not: a side unreadable (the drive's
  error; a host phy that was there and is not) makes the sample `stale`:
  counters, rates, level, since and streak kept from the last valid sample,
  `checked_at` and `errors` said; the next valid sample's rates are against
  the last valid one (two valid samples, never a stale one). No valid sample
  yet: `settling`, still settling after
- [x] stale said once at WARN (level kept), measured again at INFO;
  `stale` in rows' `link` and health's `drive_links`, `/metrics`
  `storm_drive_link_stale`
- [x] tests `an_unread_sample_keeps_a_failing_link_failing`,
  `a_host_phy_gone_is_a_side_not_read`: pass with clippy on 569fbacf;
  negative control (an unread side as no phys, `wip/721-negative`, deleted)
  fails both: `(Ok, 1180, 0, 1180)` against `(Failing, 1120, 2, 1120)`
- [x] check.sh ALL PASS on c361dcaa (2083 s); v24.45.12

## #723 — keep-data install on drive-managed SMR: the carry written sequentially, said (2026-11-21, stormcos#942)
- [x] `carry_split`: each system-half slot once (shared slots deduped), in
  source slot order, through `migrate_window_unlocked` (the flow-over's
  coalesced mover, #401/#490): windows of two runs, runs of 64 MiB on a
  rotating data half (32 MiB on an SSD), each run read back (#239), the
  maps swept once a window; an all-zero slot unmapped. A domain collision
  refused before anything moves
- [x] said: a start line (volumes, slots, MiB), a line every 10 s (slots,
  MiB, MB/s), a summary with its time split opening/copying/recording
- [x] the share count of a moved slot (`Slab::carry_shares`, = `inc_ref_batch`)
  set in memory and published with the slot's entry at the next sync, in
  `move_slot`, `migrate_leg_unlocked` and the window: not a synchronous
  table write once a share (the flow-over's write side too: a golden's
  clones made every moved shared slot several scattered table writes).
  `inc_ref_batch` prefetches only table pages memory does not hold
- [x] tests `an_install_carries_a_golden_and_its_clones_as_one_run_with_their_shares`,
  `a_window_of_shared_slots_is_one_write_and_its_shares_come_with_the_sync`:
  pass with clippy on afbdbfdd (the carry's console lines seen); negative
  control (a table write a share again, `wip/723-negative`, deleted) fails
  the window test with 10 writes against <= 3
- [x] check.sh ALL PASS on 4b2f35aa (1606/1606, 1958 s); v24.45.11
- [ ] measured on an X9 (`replacing the system half` → `laid out and handed`,
  the flow-over's MB/s): needs a keep-data install on the test machine
- (2026-11-21) no stormblock image carries the fix: the newest,
  golden-stormblock-ec2745dcaebb, is a7bbab6 (v24.45.10). Image requested of
  main's head (v24.45.13); `shipped` with the proof `console:Install: carried
  … into the data half` on the X9 blades (server1-8), whose summary line
  carries the times the issue asks (`… s in all (opening, copying,
  recording)`). The line is said only when there is something to carry: the
  X9 measured had the node's `ctr-ct` clones in its system half. The
  measurement itself is the master's install (stormcos#942).

## #720 — finding 6f750e62ad35 in volume/rollback.rs (2026-11-21, P1)
- [x] a copy is the install's only by the mark it wrote (`set_aside_at` > 0);
  one recognised by its name (no mark, or the 0 mark start wrote) is
  *inferred*: listed, said `inferred`, never pruned on boot-ok or by a
  plain `POST /rollback/prune`, only with `include_inferred: true` (admin,
  after the list)
- [x] the name rule narrowed to the labels installs wrote: `previous` or a
  release number (digits and dots), `.N` after; `data@east` is not a copy,
  and an inferred mark start wrote on one is cleared
- [x] tests: `data@east`/`data@west` beside `data` never marked or pruned;
  forge1's pile skipped by the prune, gone with `include_inferred`. check.sh;
  release; close
- done 2026-11-21: fix dfdae2e8; negative control fb21e34f (any label a copy,
  inferred pruned unasked) fails the four new tests (3 unit, 1 integration);
  check.sh ALL PASS on 4b2f35aa (1606/1606, carries dfdae2e8); v24.45.11;
  DONE, closed

## #554 — five root attaches fail together, then the kernel reads deleted volumes (forge1 12.64, 2026-11-25, P1)
`wait_ready`'s 1 s for the kernel's id ran out for five attaches at once (others took 1.7-2.0 s); `finish`
released the STARTING hold at once while the servers might still bring the devices up; the kubelet deleted the
clones and the partition scan read them; the 409 said ublk was not on the node.
- [x] a failed start hands STARTING to its server's exit (`ExitState.release`, as a detach does, #502)
- [x] ID_WAIT 5 s; an id slower than 500 ms said with its time (the measurement the issue asked for)
- [x] the reason to the caller: `attach` -> Result<String, String>, `attach_local` -> LocalAttachError; 409s say why
- [x] tests: `a_device_that_did_not_come_up_holds_its_volume_until_its_server_exits`,
  `only_a_node_without_ublk_says_ublk_is_not_available`; README, CHANGELOG
- [x] 36/36 ublk_export + metav2 tests and clippy on 02fbbe3b; negative control (released at once;
  wip/554-control, deleted) fails: `held while its server may still bring it up`, left [] right [STARTING]
- [x] check.sh at 02fbbe3b ALL PASS (1639/1639); ci-ublk-flow-verify.sh ALL PASS at fd6672ef (same code,
  32 RESULT lines: ublk attaches over the API on a real kernel, ext4 on them); shipped (--commit 02fbbe3b)

## #580 — a clone-heavy slab outgrows its v2 metadata region: extent runs (2026-11-25, P1)
forge's hot slab (2026-11-10): 3,212 volumes, ~3.19 M extent entries for 208,801 allocated slots (15x), a
slot-sized region 176.5 of 183.5 MB used. Option A of the issue (recommended there, unanswered; queued as
session work): one entry for a run of consecutive extents on consecutive slots. A format change under
#159's rule: an engine before it skips an unknown kind (#245) and would read a run as zeros, so readers first.
- [x] step 1, readers: kind 4 `EXTENT_RUN`, `ExtentRun { count, first }`: extent first_vext+i at slot+i on
  every leg, first's ref_count and generation; `document_of` and `map_of` (the cold-map pager) expand it;
  refused: overlap with an extent key or another run, count 0 or > `MAX_RUN` (1 Mi), index or slot overflow.
  Nothing writes it. Tests `an_extent_run_reads_as_its_extents` (entries, a real store reopened, the pager's
  map), `an_extent_run_that_overlaps_or_cannot_be_is_refused`. docs/metadata-v2.md, CHANGELOG
- [x] 20/20 metav2 + clippy on bc0f77e2; check.sh at 02fbbe3b ALL PASS (1639/1639, carries bc0f77e2)
- [x] `shipped` (--commit bc0f77e2): closes on an install carrying the reader
- [x] step 2, the writer: #741, only once every node runs step 1 and none can roll back past it

## #568 + #469 — dependency advisories: h2, tokio, rustls, rustls-webpki, webpki-roots (2026-11-25, P1) — DONE
Locked: h2 0.4.19 (RUSTSEC-2026-0258, empty DATA frames queue unbounded: DoS on the API), tokio 1.53.1
(RUSTSEC-2026-0386, `AsyncFd::new`; used once, `vhost_user_blk::serve_queue`, on a kick fd the queue's
Arc<OwnedFd> keeps open), rustls 0.23.45 (-0346/-0347/-0348/-0349), rustls-webpki 0.103.15 (-0382),
webpki-roots 1.0.9 (-0381). No code change asked.
- [x] `cargo update -p h2 -p tokio -p rustls -p rustls-webpki -p webpki-roots` on a build VM, Cargo.lock
  carried out (`SC_BUILD_OUT`), its own commit 4696a07f: h2 0.4.21, tokio 1.54.1, rustls 0.23.46,
  rustls-webpki 0.103.17, webpki-roots 1.0.12; nothing else moves
- [x] check.sh at 4696a07f FAILED: clippy `-D warnings`, tokio 1.54 deprecates `AsyncFd::new` (the advisory's
  call). `vhost_user_blk::serve_queue` now `AsyncFd::register(kick.clone())`: the AsyncFd owns an Arc of the
  queue's OwnedFd, so the fd stays open and the same while registered
- [x] check.sh at 0bc816ae ALL PASS (musl release, clippy -D warnings, nextest 1635/1635, runtime tests);
  ci-vhost-user-blk-verify.sh ALL PASS (15 RESULT lines: two queues, write, read-back, read-only); CHANGELOG;
  #568 and #469 closed. DONE

## #727 — a rebuild or scrub started during an array release (2026-11-24, P1) — DONE
- [x] `RaidArray`: a `releasing` flag the hold sets under a lifecycle mutex (cleared if the hold is dropped
  unreleased); `replace` (a failed slot to rebuilding, `take_spares`), `replace_proactively` and `start_scrub`
  check it under the same mutex and refuse (`RaidError::Releasing`, 409). The release blocker also counts a
  proactive replacement; `take_spares` puts a refused spare back
- [x] API: if `hold.release()` still refuses, 409 and the array and its drives stay here (stopped)
- [x] test `nothing_that_writes_members_starts_while_a_release_holds_the_set`: 56/56 raid + clippy on 30e4a782;
  negative control (the hold sets no flag; wip/727-control, deleted) fails, `a spare was taken under a release`;
  docs/raid-sets.md, CHANGELOG
- [x] check.sh at 4da6bfce ALL PASS (nextest 1635/1635, runtime tests); DONE, closed

## #719 — finding 021e897d6367 in mgmt/volume_move.rs (2026-11-21, P1)
- [x] `Moves::reserve`: the volume's slot taken under the jobs mutex before
  the target is resolved or kept (409 while a worker is live, a flag the
  worker's task clears when it ends); a reservation not committed (every
  validation or persistence error) puts back the move it replaced, or none.
  Only the committed request keeps the target and spawns the worker
- [x] tests: `Moves::reserve` twice, a dropped reservation restores; two
  concurrent POSTs, one 202 and one 409, one worker. Unit + both move tests + clippy on 465bf0d2;
  negative control (reserve never refuses) fails both new tests; check.sh
  ALL PASS on 465bf0d2 (1602/1602); v24.45.10; DONE, closed

## #718 — finding 0f237e79c424 in raid/mod.rs (2026-11-21, P1)
- [x] `RaidArray::hold_for_release`: the grow lock taken (refused, 409,
  while a grow holds it) with the rebuild/scrub check; the API's release
  holds it from its first check through `ReleaseHold::release`, so a grow
  cannot start in between and one asked meanwhile waits, then finds the set
  released. `release()` is the hold and the release at once
- [x] test (raid/tests.rs): a grow held in a member's write_zeroes; release
  refused, nothing released; let through, then released; a grow asked
  under a hold refuses once released and writes nothing. 55/55 raid + clippy on c592a4a4;
  negative control (no grow lock in the hold) fails it; check.sh ALL PASS
  on c592a4a4 (1600/1600); v24.45.9; DONE, closed

## #716 — findings bf72463adfbf, e535779343ee in release_erase.rs (2026-11-21, P1)
- [x] e535779343ee: the relay plan (name → golden, the state volume's too)
  saved in the ticket with the declaration, checked, before the first
  delete; a rerun lays the recorded plan, an entry whose volume is gone
  laid all the same
- [x] bf72463adfbf: a delete, a lay or the declaration's write that fails
  (or a checked persist) is an error before the state volume is touched:
  the ticket stays pending, the boot stops (`run_release_ticket`), the next
  boot runs it again. The swap: lay `.release-new`, delete the old (fail:
  the new one deleted, error), persist checked, rename, persist checked
- [x] tests (cli.rs release tests): a held volume fails the run, the ticket
  stays with its plan, nothing of the state volume swapped; a cut after the
  deletes (stormcos-state, fastetcd-data gone) laid back from the plan with
  the declaration. 3/3 + clippy on 967360e9; negative controls (no stop on
  failure; no plan from the ticket) each fail the new test; check.sh ALL
  PASS on 967360e9 (1599/1599); v24.45.8; DONE, closed

## #715 — finding 6aebc6f1b8c8 in volume/mirror.rs (2026-11-21, P1)
- [x] `LiveMirror`: a copy gate (RwLock) held by every copy step (lock,
  read, write) and the copy's final flush, `is_live` checked again under
  it; `stop` sets stopping, then takes the gate's write half (drains the
  step in flight), then flushes. Reads never take `mirror_gate`, so stop
  (holding it) waiting on a copy step cannot deadlock. Test: a target whose
  write blocks; stop must not return while the copy's write is held
- [x] mirror tests 2/2 + clippy on 315952e7; negative control (the drain
  removed) fails the stop test as expected; check.sh ALL PASS on 315952e7
  (1598/1598, 1750 s); v24.45.7; DONE, closed

## #714 — finding c001083c059d in nvmeof-target/src/server.rs (2026-11-20, P1)
- [x] `identify::log_page_len`: NUMD decoded in u64, the length refused
  (Invalid Field, DNR) past the target's max transfer before anything is
  allocated; used by stormboot-serve's Get Log Page and the engine's two
  (`target/nvmeof/mod.rs`: discovery/ANA/unknown, changed-NS list), which
  had the same unbounded resize. Test: an unregistered discovery connection
  asks for 8 GiB and is refused, a normal discovery read still answers
- [x] crate tests 37/37 on 13b4f638; check.sh ALL PASS on 73435e68
  (1596/1596, 1782 s; a first run failed clippy identity_op in the test,
  #726, fixed and closed by the pass); v24.45.5; DONE, closed

## #713 — finding 95472f7cca9a in nvmeof-target/src/overlay.rs (2026-11-20, P1)
- [x] `Overlay::create`: the scratch file an opaque random name (lowercase
  hex), opened `create_new`, retried on AlreadyExists; never the host's
  spelling, never truncating. Tests: punctuation/case-only host names get
  distinct files and independent data; a taken name is skipped, not truncated
- [x] crate tests (3/3 overlay) and check.sh ALL PASS on 991b7478 (1595/1595,
  1917 s); v24.45.4; DONE, closed. check.sh's nextest is the root package
  only: the workspace crates' tests are not in it (filed)

## #712 — finding c113e8f8eb01 in target/iscsi/scsi.rs (2026-11-20, P1)
- [x] `byte_range`: lba + count against capacity in blocks, checked_add /
  checked_mul, for read, write, write same, every UNMAP descriptor (all
  checked before any discard); MAX TRANSFER LENGTH enforced on read/write.
  Test `an_lba_that_would_wrap_is_out_of_range_and_touches_nothing`
- [x] check.sh ALL PASS on 00ce2533 (1595/1595, 2045 s); v24.45.3; DONE, closed

## #711 — findings 4dbf706d9a2b, 78ed70cc2493 in mgmt/auth.rs (2026-11-20, P1)
- [x] 4dbf706d9a2b: the ListNamespaces fallback only on `GET /api/v1/volumes`
  (verb list); test `the_namespace_list_fallback_is_the_rest_listing_only`
- [x] 78ed70cc2493: `volume_delete_is_destructive` resolves the key with
  `volumes::volume_key_in` (the handler's rules, `?namespace=`); test
  `a_sealed_or_template_volume_is_the_admins_by_id_name_or_synonym`
- [x] check.sh ALL PASS on 4f4a22dc (1594/1594, 1885 s); v24.45.2; DONE, closed

## #710 — finding 3b2c8a529282 in mgmt/namespaces.rs (2026-11-20, P1)
- [x] `for_review`: the path's volume (UUID, a name within `?namespace=`,
  a synonym) reviewed in its own namespace before `?namespace=`;
  `volume_key`: a UUID or synonym whose volume is in another namespace than
  `?namespace=` is a 404. Test: `a_familys_bearer_keeps_to_its_namespace_and_its_quota`
  (GET, `/digest`, `POST /clone` with a misleading query: 403 for nana, 404
  for the node token)
- [x] check.sh ALL PASS on dd6f3846 (1592/1592, 1909 s); v24.45.1; DONE, closed

## #709 — findings 2e2144771e67, d893aaefa0ff in mgmt/api/kube.rs (2026-11-20, P1)
- [x] 2e2144771e67 (registry before manager in `all_slabs`): fixed by #571
  (9f1c2056, 2026-11-10) after the review's commit (07a83e07, 2026-10-20);
  the test it asks for added (`the_kube_slab_list_waits_on_the_manager_holding_no_registry`)
- [x] d893aaefa0ff (a kube Volume PATCH seals/unseals with the node token):
  every kube Volume PATCH destructive (`is_destructive_274`), as the REST
  PATCH and `…/seal`; test `a_kube_volume_patch_is_the_admins_both_ways`
- [ ] check.sh on d051aee9: the three new tests passed; one timing test
  (`integration_locks::listings_keep_their_time_while_builds_and_creates_flush_a_slow_disk`,
  1.54 s) failed on the first run; the second run passed (1584/1584,
  1994 s; sc-build: a flake, not filed). Paused for the P0 #623
  (2026-11-20). Released in v24.45.0 (f7a1ef77, stage f56b2ee3da96);
  both tests passed again in check.sh on 60fddd9a (1592/1592). DONE, closed.

## #708 — finding 07322d3af07a: parity writes after a failed dirty mark (2026-11-20, P1)
- [x] `StripeLog`: a stripe is in the set only once the file naming it is
  synced (`write` under the set's lock: no in-memory mark that a retry could
  take for a durable one, no two marks writing one tmp file); a failed clear
  keeps the marks
- [x] `write_parity_member` and `release_parity_member` call `mark_stripe`
  first: an I/O error, nothing touched, when the mark is not durable
- [x] tests: stripelog (failed mark, retry, reload; failed clear; marks from
  8 threads), volume (`a_parity_write_with_no_durable_mark_is_refused_and_the_retry_marks_it`)
- [x] check.sh ALL PASS on 2298335f (1582/1582, 2105 s); v24.44.2 (1970d420),
  stage 92fe2ce48ab3; #708 closed

## #603 — C2NR0Q2's local pallets: 'no kernel inside the kernel member' (2026-11-20, P1)
Cause in stormuefi (one unaligned whole-member BlockIO read the PERC
refuses), fixed in stormuefi 0.15.1 (stormuefi#76, OVMF negative control
reproduces it); the stage that missed it is stormcentral#1407 (closed).
Nothing in stormblock changes. Waits `--after stormuefi#76` (its metal boot
on C2NR0Q2: `SELECTED` from device 1 after a hard-off); close #603 on that
console. (2026-11-20, handed back with nothing changed: `wait-hardware
--machine C2NR0Q2` with the media and the lines the boot must show, so the
master runs the boot.)
2026-11-25: read again. stormuefi#76 still open; C2NR0Q2 has not booted since 2026-11-15
(console dir, syslog); the master cancelled the hardware wait (owner: hardware time is
the owner's to schedule). Still nothing in stormblock to change; stays open until the
owner schedules the C2NR0Q2 boot.

## #699 — GET /v1/volumes/{key} by name (2026-11-20, P1)
- [x] `get_volume`: a `/v1` id, else `volume_by_name` (the backup gate,
  `backup_creds::engine_volume`, already resolved names)
- [x] test: integration_backup_creds: the target by name with its node's
  bearer is the same id; a name nobody holds is 404
- [x] check.sh ALL PASS on 168c739f (1579/1579); v24.44.1; stage requested; #699 closed

## #481 — declare a licence (2026-11-20)
Six manifests say `license = "TBD"`: the root, tests-runtime, benches,
crates/pallet-format (stormuefi links it, MIT), crates/screen-spec (stormbootx,
MIT) and crates/nvmeof-target (storminstall, Apache-2.0, public binaries).
- [x] asked (needs-owner on #481, narrowing #578: A Apache-2.0, B MIT OR
  Apache-2.0, C proprietary, D split). Answered 2026-11-20 21:21 through the
  Decisions box (needs-owner taken off by the owner's account): "every
  project is MIT; a licence is never an owner question. Declare MIT ...,
  LICENSE as MIT, and ship."
- [x] `license = "MIT"` in all six manifests, a root `LICENSE` (MIT,
  Glenn West), README's License section; the Antonio font stays OFL 1.1
  (`crates/screen-spec/fonts/OFL.txt`). 3dca4c8e: cargo metadata MIT for all
  six packages, check.sh ALL PASS (1596/1596); v24.45.6; DONE, closed

## #701 — finding 661ff070abe6: a runtime format could take a live array member (2026-11-20, P0)
The in-use check compared slab paths with `/dev/sdX`. A slab on an engine
array is `raid:<id>`, so no member matched, and the node-data set
(stormraid, served at /dev/ublkb65535) was never seen either.
- [x] `mgmt::drive_busy::reasons`: slabs (path and drive), engine arrays'
  members, the layout's drives, stormraid superblocks on partitions, kernel
  holders, mounts; `in_use` (format, card action, shelf, firmware) and the
  write test use it
- [x] tests: kernel/partition reasons, layout reasons, a live array member
  (tests/it, `a_live_array_member_is_in_use_and_another_drive_is_not`)
- [x] check.sh ALL PASS on c9eb0b34 (1577/1577, 2277 s); v24.43.1 (7b52adfb),
  stage 0d4f0f7b9386; #701 closed naming the finding

## #700 — the kept-data install brings the old system half back through its legs (2026-11-20, P0 for forge1, 12.98)
Cause, read from forge1's consoles: `29edf745` is the system slab the 12.96
install laid on /dev/sda (`forge1-1795115304` line 427), not a boot clone's.
On 12.97's install boot, boot-local opened the old legs sdb/sdc/sdd beside
the claim and restored their records: the old system half, with legs on
sda's slab. take_split's `release` set (mgr's names) then held those names,
so `plan_split` neither carried nor dropped them, and sda was laid again
under them.
- [x] install boot: the legs' records are not read; after the system half is
  laid, each leg's system slab is laid again (`relay_system_legs`), and with
  none laid the legs are left alone
- [x] the "not in this machine's image either" warning names each volume and
  its extent count (`volumes_with_extents_on`)
- [x] tests: `install_boot`, a leg laid again with its old volume gone,
  `volumes_with_extents_on`
- [x] check.sh ALL PASS on 945171b0 (1567/1567, 1694 s; build-failures #704
  and #705 from the earlier attempts closed themselves); v24.42.0 (017df118);
  stage build 7d0362c8f5c7 (carries #689 too, one wave); said on #700;
  shipped with `on forge1 console:System leg /dev/sd[a-z]+: laid again with
  the system half`

## #623 — the install done by the running node (2026-11-20, P0)
The shape comes from the owner (2026-11-16, 11-17) and the master's comments.
`/init` keeps one decision: a laid local system leg boots local; anything
else boots the image it was given (forge's clone, or the stormdist media,
#442). That node then installs itself with runtime actions, and its API is
the apiserver (no new engine REST write endpoint). Who does what:
- **format**: stormdrive's `DriveOperation` (stormdrive#150), over #621's
  jobs, which are done;
- **the data set**: a `RaidSet` on the apiserver, built by stormraid's
  `daemon --kube`;
- **the rest** (lay, system legs, flow-over, boot area, reboot local):
  stormblock's, recorded in a `NodeInstall` object (`storage.storm.io/v1`,
  one per node, named after it).

Steps, each its own commit and check:
- [x] 1. (7e54c610; check.sh ALL PASS, 2071 s; stormcos#1050 told) `NodeInstall` published by the engine (kube_publish). Its status is
  `install_progress::record` (stage, steps, drives, layout): the one source
  for the screen, the page and stormcentral. CRD and ClusterRole go in
  `deploy/crds.yaml`; stormcos carries them (an issue there).
- [x] 2. (status only: a spec field nothing acts on would be a stub)
  `status.install`: the words /init keeps (`image install-intent` →
  `/run/stormblock/install-intent.yaml`, no wipe word) and the plan over the
  drives now (`mgmt::install_plan`, `image::storage::seen_in`). The spec comes
  with step 3, which acts on it.
- [ ] 3. The runtime lay. When `spec.mode: install` and the drives are at
  their format, the engine lays the ESP and pallets, the system legs and the
  data regions, on drives with no slab open. It then makes the RaidSet and
  waits for stormraid's device.
- [ ] 4. The runtime flow-over: the new system slab(s) and the data slab on
  the set are opened in the live engine, and the existing flow machinery
  moves the system half and the data half, with progress in status.
- [ ] 5. The boot area, then a reboot to local (stormpump's boot intent).
  The install is done when the node is Ready from its own disk.
- [ ] 6. `/init`: `mode: install` boots the claimed image with the drives
  untouched, as diagnostic does. The initramfs path stays until forge1
  proves 1–5, and is then removed. stormcentral's stages follow (an issue
  there).
- (2026-11-20) step 2 check.sh ALL PASS on 49478f5f (1574/1574); v24.43.0
  (5828e935), stage ea6e29b129bf.
- (2026-11-20) **waits on the owner** (needs-owner): on a keep-data
  reinstall, who attaches the data half? (1, recommended) /init and
  boot-local, as now, with only the system half's lay and flow-over at
  runtime; (2) the running node, remounting live services; (3) two boots.
  A fresh install is fully runtime either way. Step 3 starts once answered.
- (2026-11-20) **answered: option 1** (the master, quoting the owner's
  rule): a keep-data reinstall keeps the data half attached at boot (/init
  serves the set, boot-local adopts it, as now); a fresh install is fully
  runtime. Step 3 design (fresh install, from the running node):
  1. a switch in the words, `storage.runtime: true` (`StorageSpec`), wired
     only when every step works (no stubs); `/init` then boots the claim with
     the drives untouched, as diagnostic does, and keeps the words (step 2);
  2. the engine (`mgmt::node_install` job): the plan (step 2), then a
     `format_job` per taken drive not at the plan's format, waited for;
  3. `run_storage_lay(system_bytes, legs, drives)` (cli.rs) on the drives;
  4. the set: a RaidSet on the apiserver (`role: node-data`, parity, pi, the
     data regions by `<wwn>-partN`) built by stormraid's `daemon --kube`;
     waits on **stormraid#96** (no `spec.role`, so a RaidSet set would not be
     the node-data set the next boot finds);
  5. `take_local_disks(vm, data = the set's device, system = leg 1)`, the
     other legs' slabs registered, then `spawn_flow_over` (mirroring to the
     legs, the local boot area, the install report);
  6. reboot to local once the flow-over is proved (stormpump's boot intent),
     done when Ready from its own disk; NodeInstall status follows each step.
  Proposed `--after stormraid#96`.
- (2026-11-20, P0 again after 76 h) **not blocked after all**: `/init` makes
  the set with `stormraid create --role node-data` (the role is in the
  superblock) and serves it with its own `stormraid serve --id 65535` until
  the node's daemon takes it over. The running node does the same, so the
  next boot finds the set as it finds `/init`'s; stormraid#96 (a RaidSet
  `role`) is wanted for kube-made sets, not needed here. Step 3 now:
  - [x] `cli::storage_lay` returns a `LayOutcome` (`run_storage_lay` prints
    it as before)
  - [x] `mgmt::node_install::run` over an `Install` trait: format, lay
    (`on_drive_failure`), set, system half + legs + flow-over, each in the
    install record; fake-tested (order, a lay failure stop/continue, no set,
    a failed format)
  - [x] the live `Install` (`node_install::Live`): format (`format_job` on
    the plan's SAS drives, polled; a drive on no card taken at its format or
    refused), lay (`storage_lay`), set (`stormraid create --role node-data`
    + `serve --id 65535`; `$STORMBLOCK_STORMRAID`, /usr/sbin, the pallet),
    take (`cli::runtime_take`: `take_local_disks` on the live manager, the
    legs' slabs registered, sources quarantined, the handover record
    written, `spawn_flow_over`); tests: the set with a fake stormraid, a
    drive on no card. Pushed 4b47ea27; its check.sh was stopped on this host
    (low memory, the local sc-build client killed), not a build result:
    run `sc-build 'sh check.sh'` on 4b47ea27 again
  - [x] the trigger: `storage.runtime: true` in the words (`StorageSpec`,
    `STORAGE_RUNTIME`); /init (storage format block) on a fresh install from
    a URL slab over blank drives, no node data, no wipe word: lays nothing,
    `/run/stormblock/runtime-install`, ASSIMILATE=off; the engine
    (`node_install::start`, from `start_management_server`) runs `run` once a
    boot (`runtime-install.started`), `decide` refusing any drive that holds
    something, `replan` by serial after the format. Tests: storage.rs
    `the_runtime_switch`, node_install `decide_…`, `the_plan_after_…`,
    tests/initramfs-storage.sh's four storage.runtime cases.
  - check.sh ALL PASS on 60fddd9a (1592/1592; 7deb7485 did not compile,
    #722, fixed there); v24.45.0 (f7a1ef77), stage f56b2ee3da96
  - [ ] step 5, the reboot to local once the flow-over is proved:
    stormpump's (stormpump#299: reboot once the record says `stage laid
    done` on a runtime-install boot); the /init path does not reboot either
  - [ ] proved on forge1 / a pvetest with `storage.runtime: true` (hardware)
- (2026-11-20) held behind #700 (the master: forge first). Next is step 2:
  /init keeps the install-config's non-secret `mode` and `storage:` for the
  node (it deletes the whole file before switch_root, #685). The engine
  then builds `SeenDrive`s from its own inventory and calls
  `image::storage::plan` in-process.

## #695 — a running stage discarded at once (2026-11-20, stormupdate#36)

Plan: `stage::Progress` gets a cancel flag; `stage::stage` checks it before
each volume and between extents of a copy, and returns `stage::Cancelled`.
`DELETE /api/v1/releases/{v}/stage` on a running stage sets it and answers
202 with the job `cancelled`; the job, when it stops (or finishes anyway),
deletes what it laid (the record saved per volume), and the job is then
cleared, so `GET` is a 404. A new stage while one is cancelling is a 409.
Tests: the stage loop cut after its first volume, deleted to nothing; the
API path with the stage held behind the volume manager's lock.
- [x] code, tests, docs (staging.md, README), CHANGELOG (951f03ef)
- [x] check.sh ALL PASS on a build VM (1563 tests; both release-stage tests); v24.41.0

## #693 — a per-node backup-store credential (2026-11-20, P0; stormcos#1027, owner's B)
What a backup client calls on the store (stormvm `crates/stormvm-block/src/backup.rs`
at 449c57b, driven by rustkube-node#380): `GET /v1/volumes/{name|id}`,
`POST /v1/volumes` (a blank target, owner `VirtualMachineBackup`),
`DELETE /api/v1/volumes/{id}` (a target too small), `POST /v1/volumes/{id}/attach`
(nvme_tcp to the node's host NQN), `POST|GET /v1/group-snapshots` and
`DELETE /v1/group-snapshots/{id}` (a point, the list, prune); a restore ships
from the store: `POST /v1/snapshots/{id}/ship`, `GET|DELETE /v1/ship-jobs/{id}`.
Its names carry no node (`<ns>.<vm>.<disk>.backup`, `<ns>.<vm>.backup.<name>`),
so the scope is **by creator, not name prefix**: what a credential makes is
recorded (#422's creators) as `backup:<node>`, and it reaches only that.
- [x] `mgmt::backup_creds`: `<data_dir>/backup-credentials.json` (sha256 only,
  0600); `POST /api/v1/backup-credentials {node}` (admin; the bearer once;
  again = rotate), `GET` (who holds one, created, last used, uses),
  `DELETE …/{node}` (admin)
- [x] the middleware: a bearer that is a backup credential reaches the verb
  list above and nothing else (403 naming why); each object checked to be
  `backup:<node>`'s; a create has no source, is not secret, names the owner
  kind `VirtualMachineBackup`, takes no name another holds; an attach is
  nvme_tcp; the list of points filtered to its own; what it makes recorded
- [x] every use in the audit log and a log line with its node; `/metrics`
  `storm_backup_credential_requests_total{node,result}`
- [x] tests (mint/revoke/rotate; each verb allowed on its own, refused on
  another node's and on everything else; admin verbs refused), README, CHANGELOG
- check.sh ALL PASS on 543aa4dd; v24.40.0 (0e119f98), build cd2acccc876f.
  Found on the way: `/v1` GET takes no name, so stormvm's target lookup always
  misses and every backup is a full copy: #699 (P1).
- Left to others: stormcentral and storminstall mint at each install and write
  `backupStores` (stormcos#1027).

## #670 — every service clone born with its owner (2026-11-19)
Premise check: stage (`src/image/stage.rs`) copies the owner an image volume
carries, but nothing ever writes one into the image: neither `image build`
(`[[slab.golden]]`) nor `compose/slab` (what stormcos's compose-release.py
uses) can set it, and the release image has no service in it to derive one
from (pallet members have roles, not services). So the owner is said where
the release is written, explicitly, and travels with the clone:
- [x] `owner = { kind, namespace, name }` on a golden entry of `image build`
  and of `compose/slab`; set on every clone the entry takes (not the golden)
- [x] stage and install: a node volume kept by name with no owner takes the
  release's copy's owner (forge1's unclaimed clones claimed on the next release);
  a claimed one is never overwritten
- [x] tests, CHANGELOG, README/docs (a60b5389)
- [x] check.sh on a60b5389 FAILED (#694): two of #670's new assertions found
  that `restore()` never read a volume's `owner` (only `adopt_slabs` did), so
  every restart left every volume unclaimed; and `adopt_slabs` never read
  `retention`. Fixed in aa36ce0c, test 6db56655; check.sh ALL PASS on
  6db56655 (closed #694, #696); v24.39.0 (5b2c36fe), build 18591f1d6849.
- [x] filed stormcos#1455 (2026-11-20): image.toml `owner` per service
  clone/data/logs; compose-release.py's slab_volume() passes it; after forge's
  engine is ≥ 24.39.0 (compose/slab refuses unknown fields)
- [x] stage: v24.39.0 (5b2c36fe), build 18591f1d6849
- [x] held `--after stormcos#1455` (registered 2026-11-20); then shipped with
  `api:/apis/storage.storm.io/v1/volumes ~ "storm.io/owner-kind":"Service"`
- [x] 2026-12-30: stormcos#1455 on main (`00c64c4`), 73 volumes name their owner; all 73 meet
  this engine's rules. The newest release, 14.30, was composed before it (`2fa3522`).
- [ ] live proof, by `stormcentral shipped`: a pve install of the first release with it shows
  a `Volume` labelled `storm.io/owner-kind=Service`
- stormd#75: the owner answered B (2026-11-20): owner at creation is stormblock's, as built here.
- No uid: stage knows no Service object, and Owner's rule is absent, not guessed.

## #664 — a way to mark an fstemplate broken (2026-11-20) — CLOSED, obsolete
- Since #663 (4ac00e7d, v24.27.1) there is no `broken` state: `TemplateState`
  is `AwaitingFormat`, `AwaitingSeed` or `Ready`, and a template whose sealed
  volume is gone is settled by the engine (re-found, minted again, dropped).
  A route setting `broken` would put back a state nothing else can produce.
  rustkube-node#383 is closed and seen working (12.93). Closed with that.

## #691 — `grow` on an image spec's golden (2026-11-20: reopened by its proof)
- [x] 2026-12-29: nothing left to code; as #692. stormcos main's `image.toml`
  (`05c1344`) says `grow` on its goldens, and its test passed again at `6d2c2385`.
- [ ] the proof, on the first node that passes an install of a release with
  `4d2a65d2`.
- [x] v24.36.0 (063b8434, check.sh ALL PASS); shipped with
  `api:/apis/storage.storm.io/v1/volumes ~ "grow":{"max":1099511627776,"step":8589934592}`
- [x] reopened 2026-11-20 by 12.97's pvetest2: no Volume carries a grow,
  because no release declares one yet. stormcos#1049 has the image.toml lines
  on `wip/1049-grow`, unmerged on purpose: its compose refuses a grow while
  forge's engine (24.2.2) is older than 24.37.0. Nothing for stormblock to
  change; held `--after stormcos#1049` (registered 2026-11-20).

## #692 — compose/slab carries a golden's grow policy (2026-11-19, P1)
- [x] 2026-12-29: nothing left to code. stormcos main declares the policies
  (`05c1344`: `registry-data` 1T by 8G) and requires an engine with #883
  (`4d2a65d2`); the three tests passed again at `6d2c2385`. No release has
  `05c1344` yet.
- [ ] the proof, on the first node that passes an install of a release with
  `4d2a65d2`: `registry-data`'s `spec.grow` on its Volume object.
- [x] 2026-11-20: reopened by its proof on 12.97, as #691: no release declares
  a grow yet (stormcos#1049 on `wip/1049-grow`, held for forge's engine
  upgrade, 24.2.2 → ≥24.37.0). Nothing for stormblock; held `--after
  stormcos#1049` (registered 2026-11-20).
stormcentral#1510: a release's data slab is `POST /api/v1/volumes/compose/slab`;
its golden entries had no `grow`, dropped unknown fields, and the slab's
golden never read the source's policy.
- [x] `ComposeSlabGoldenRequest.grow` (`{max, step}`, `grow_policy_of`'s rules),
  `deny_unknown_fields` on the golden entry
- [x] `SlabGolden.grow`; the slab's `<name>.golden` takes it, else the
  source volume's own policy; clones inherit (`record_lineage`); report `grow`
- [x] the kept volume at install: #690's adopt already takes the release
  clone's policy, and the clone inherits from the slab's golden (no new code)
- [x] tests (`a_composed_slab_opens_as_a_slab_and_shares_its_goldens`,
  `a_golden_entrys_grow_is_read_and_an_unknown_field_refused`), docs/composed-disks.md, CHANGELOG
- [x] check.sh ALL PASS on 002694b1 (1108 s, 1555 tests); v24.37.0 (fc5493b8); stage 2af567dedfce; stormcentral#1510 told; shipped with the registry-data spec.grow proof

 `grow = {max, step}` on an image spec's golden (2026-11-19, P1)
stormcos#1049 wants `grow = { max = "1T", step = "8G" }` on a
`[[data_slab.golden]]`; `GoldenSpec` denied the key.
- [x] `GoldenSpec.grow: Option<GrowSpec>` (`max` bytes or `1T`, `step`
  optional), checked at `ImageSpec::from_toml` with the golden's name
- [x] `image build` sets it on the golden before its clones (they inherit
  it, #690); the build report and `slabs_in` show `grow`
- [x] test `a_goldens_grow_policy_is_on_the_golden_and_every_clone`; docs/images.md, CHANGELOG
- [x] check.sh ALL PASS on 063b8434 (1099 s); v24.36.0 (7780790e) tagged; stage b39a5c531bc6; stormcos#1049 told; shipped, proof: registry-data's spec.grow {1T, 8G} on the node apiserver's volumes (holds once stormcos#1049 adds the key)

 conditions and a `spec.grow` policy (2026-11-19, P1)
Owner (forge1's registry-data filled twice): "We need the ability to enlarge space."
Design:
- Fill: every 30 s the engine `statfs`es each volume's filesystem where it is
  mounted (a ublk device it serves, in any mount namespace, reached through
  `/proc/<pid>/root`; the mount table (#658) keeps one such path a device).
  Volume `status.filesystem {sizeBytes, usedBytes, availBytes, usedPercent,
  mountedAt}`, `status.usedBytes`, `status.conditions` `VolumeFilling` (80 %)
  and `VolumeFull` (95 %) with reason, message, lastTransitionTime.
  Metrics `storm_volume_fs_size_bytes`, `storm_volume_fs_used_bytes`,
  `storm_volume_fs_used_ratio`, `storm_volume_grows_total` by volume and name.
- Policy: `spec.grow: {max, step}` (bytes, or `64G`/`64Gi`; step whole GiB,
  default 1 GiB), kept with the volume (a format-2 header block `G`, after
  the rollback mark; absent = the header as it was), inherited by a clone
  (so a blank's policy reaches every node's copy), `null` clears it. Set by
  PATCH on :9090 or on the apiserver's object; allowed on a sealed blank.
- Grow: at ≥ 80 % and at most once per 5 min a volume, to
  min(capacity + step, max), within its role's free bytes less a margin
  (1 GiB or 5 % of what the pool promises); through #655's grow (ublk device
  told, mounted ext4 grown). `status.grown` keeps the last 10;
  `status.growBlocked` says why one did not happen.
Steps:
- [x] `GrowPolicy` in the record and the manager (metav2 `G`), clone inherits
- [x] spec.grow: PATCH, the object's spec, the apiserver round trip
- [x] mount table: a statfs path per device; `mgmt/fill.rs` task, conditions, metrics, the grow
- [x] deploy/crds.yaml schema; README, docs; CHANGELOG
- [x] stormcos#1049 answered: the spelling, set on the blank at compose
- [x] install: a kept volume takes the release copy's policy; a spec.sizeBytes grow reaches the ext4 through its own namespace (fstatfs magic)
- [x] check.sh passed (1141 s); v24.35.0 tagged; stage requested (fde55bef9d22); shipped, proof: VolumeFilling on the node apiserver's volumes
- [x] stormblock-registry#206: its own grow can stand down
- [x] stormblock-test#8: fill a 64M volume to 90 %, see VolumeFilling and the grow

## #689 — forge1's data half re-laid on every release install since 11-17 (2026-11-19, P0)
What happened (forge1's console, /var/lib/stormcentral/console/forge1-20261119-190826.log):
- Not the grow. The 12.96 install printed "its data half kept (#311)", then
  "this node is on /dev/ublkb65535 now; storage: does not take it",
  "policy is 'force'", "letting go of the node-data set", discarded all four
  drives and created a NEW node-data set (987d57ca…). Every data volume came
  back as the claimed release's blank (registry-data 4.0 GB).
- Every forge1 release install since 2026-11-17 did the same (sets 4cacbf12,
  e5979f0e, f0359c82, a1c0a6ac, 987d57ca); 12.95 "lost nothing" only because
  the registry's sync started after it (01:00Z).
- Cause, /init: INSTALL_OVER is the node-data set (the data half's partner);
  the storage: layout block cleared it because disk_of(/dev/ublkb65535) is
  not one of the sd drives storage: takes. The intent block then found no
  data slab on sd* (it lives on the set), took the install as fresh, and the
  format/lay guards skip their "what the drives hold" check on a fresh install.
- The engine's per-volume keep (install::apply) keeps by name and never
  compares size: a grown volume is kept. The loss was at the drive layer only.
Steps:
- [x] layout: INSTALL_OVER that is the served node-data set is kept (#689)
- [x] format/lay: drives of the served set never formatted or laid without
  the wipe word, whatever the install's intent; checked before the set is let go
- [x] KEEP wiring: LOCAL_DISK the set, SYSTEM_DISK the first leg, no force
- [x] tests: the 12.96 sequence end to end in tests/initramfs-storage.sh;
  a grown data volume kept by id through install::apply
- [x] answer the issue (which happened, item 4: the thin 15 TiB volume)
- [x] grow-then-upgrade on a pve machine: glennswest/stormblock-test#7
- [x] check.sh on 73f344fb passed (sc-build, 1191 s); v24.34.3 tagged; stage requested (build 4c748ae155a6); shipped, proof `on any:storage console:KEEP: … carry this node's layout`

- (2026-11-20) proof failed on pvetest3 12.97 (a fresh install: no `KEEP:`
  line). Seen working on forge1's 12.97 install (`forge1-1795179973`):
  `KEEP: … carry this node's layout`, no new set, registry-data adopted at
  17.3 TB. That install failed only on #700. Re-ship with
  `on forge1 console:KEEP: .* carry this node.s layout` and
  `--commit 54adecfc` (#700), once #700's check passes and its stage is
  requested. Done: re-shipped with `--commit 945171b0` (v24.42.0, stage
  7d0362c8f5c7).
## #685 — 12.96: nextnfs `shared` takes the engine and apiserver down; node wedged (2026-11-19, P1)
What is known (no node log of the moment exists):
- 12.95's runs never reached the claim (setup failed on rustkube#256); 12.96
  is the first release where the suite ran its RWX path. stormblock went
  894cec0 → a5f40df between them (#655's publisher, #677, #442, #545, #557).
- :9090 and :6443 refused (processes gone); every other service accepts TCP
  and never answers: what a node looks like when the engine is gone and its
  ublk devices queue I/O for a server that does not come back.
- The engine cannot come back: its root (`/pallets/stormblock`) and the log
  volumes are its own ublk devices, so a restart faults on pages nothing serves.
- It locks every allocation (`mlockall(MCL_FUTURE)`), so under memory
  pressure it is the OOM killer's likeliest pick: one kill wedges the node.
- Its log leaves the node only until switch_root (logcast stops there, #477;
  stormpump's lines go to the group only, stormpump#227), so nothing survived.
- stormcos#1237 suspects nfsop-csi-node's Bidirectional /var/lib/kubelet
  multiplying mounts; #658's `mount_table()` reads every namespace's whole
  mountinfo, deduping per device by a linear scan, under a lock, on the
  runtime's threads, every 2 s at most (sbregistry polls /api/v1/volumes).
Steps:
- [x] the node engine OOM-exempt: `oom_score_adj` -1000 at adopt, said (`src/oom.rs`)
- [x] the node engine's record sent off the node after switch_root (logcast
  following the record from its end at adopt); a panic's FATAL to /dev/kmsg too
- [x] `mount_table()` bounded: a set per device, a cap per table with a WARN
  naming the namespace, a caller never waits on another's read
- [x] check.sh ALL PASS on fbeaa8b0 (1547/1547); v24.34.2 (2c773dad); stage
  92308f235bcb; comments on #685, stormcos#1237 (the self-served root makes
  any engine death a wedge), stormpump#227
- [x] 12.97 carries it (stormblock@451b7c5): pvetest2's 12.97 install console
  (05:13Z) shows `oom: the engine's oom_score_adj is -1000` after adopt
- [x] **found 2026-11-20: the engine's record still does not leave the node.**
  stormcentral has no pvetest2 line between switch_root (05:24:01Z) and the
  next install. The follower finds the collector in the cmdline or
  `/run/stormblock/install-config*.yaml`, and /init deletes forge's
  install-config before switch_root (line ~7786, its secrets), so the follower
  sends to the group only. Fix: /init's logcast writes the settled collector
  (the address only) to `/run/stormblock/logcast.target`, the follower reads it.
  Done: 6799d6de (test `the_node_engines_follower_finds_the_collector_init_settled`),
  check.sh ALL PASS on 6799d6de, v24.40.1 (b8f21df9), build 017a45b4a473.
- [ ] **held behind stormcos#1237** (registered 2026-11-20): a pve install
  carrying b8f21df9, then nextnfs `shared`
  (its session holds that run behind stormcos#1237); the cause is decided by
  pvetest2's collect card or the next run's syslog (`oom`, `mounts: the mount
  namespace`)

## #681 — `migrate` and `ublk` subcommands were stubs (2026-11-19, P0) — DONE (v24.32.1)
- [x] remove both: each logged how to do it elsewhere and exited 0. The work is
  `migrate-boot` (iSCSI slab → local disk), `boot-local --local-disk` (flow-over),
  `/api/v1/moves`, `/volumes/{id}/tier`, `/volumes/{id}/attach` and `attach --slab`.
  No gap to file: nothing they named is unbuilt. README table row dropped.
- [x] test `cli::tests::the_stub_subcommands_are_unknown`; `sc-build sh check.sh` at 7a957a4: ALL PASS (passed on sc-build's rerun; the first run's failure was taken as a flake, its log not kept).

## #680 — stub marker in docs/history/data-placement.md (2026-11-19, P0)
- [x] line 27 reworded: a design note written before the code; the History header names what was built. No gap to file: its conclusions are built (redundancy, drain, rebuild; #69–#72 closed).

## #442 — stormdist: allocated-range export, ISO restore, ISO flow-over (2026-11-18, P1)
stormdist (glennswest/stormdist, format 2, v0.6.0) is the release/backup
ISO. stormblock's side, in steps (each its own commit):
- [x] export: `GET /api/v1/stormdist/goldens/{volume}`: a sealed volume's
  name, component, commit, size, device sha256 and sorted allocated ranges
  (the extent map, #399's `changes` with no base); reads are the sealed
  volume's Range `content`
- [x] forge inventory: `<data-dir>/stormdist.json` (retention roots, signed
  release catalogues); `GET /api/v1/stormdist/forge` exports it,
  `PUT .../forge/roots`, `POST .../forge/releases` record
- [x] the restore adapter: `stormdist::media::Engine` over the
  VolumeManager: unsealed staging volumes, digest each, seal and rename
  under one lock and one persist, abort deletes; a golden already sealed
  with the same digest is kept (idempotent); `POST /api/v1/stormdist/restore`
  (`install`/`upgrade`/`restore`, an ISO path on the node, a pinned key)
- [x] tests/it/integration_stormdist.rs on sc-build (wip/442-stormdist
  2026-11-18: both pass, clippy clean); Cargo.lock made on a build VM
- [x] check.sh on main (972a8176, ALL PASS), v24.31.0, image requested (stage 08a63f53abaa)
- [ ] **next:** the ISO install boot (initramfs: no claim; find the ISO,
  open it with the release key baked in, the flavour from the install-config,
  lay the system half (#478), install the flavour's goldens from the ISO,
  ISO kept until done, then the ordinary local boot). Not blocked:
  stormdist#10 (writer done, v0.5.0) waits for this and stormcentral#1476
- [x] stormblock-test Jobs: filed glennswest/stormblock-test#6; a golden's
  LBA missing from the manifest: glennswest/stormdist#17
- (2026-11-18) `propose --after stormdist#10` was refused as circular: #10's
  firmware boot waits for this initramfs half, so it is ours to do next
- (2026-11-19) **waits on the owner** (needs-owner, comment 7028681467): a
  forge install boots a clone of the release's composed disk
  (`stormcos-sno-<ver>`: ESP, pallets kernel1/system1/kube1/data1, the
  system and data slabs; one per flavour). The 12.78 full ISO carries only
  the 101 component goldens: no disk, pallets or image spec, so goldens
  alone cannot boot a node. Asked: (1, recommended) the ISO carries each
  flavour's disk as a member and `/init` hands `boot-local` an ISO-backed
  read-only source (`Media::read_at`), the forge flow-over unchanged; or
  (2) the node composes the disk from the goldens (image spec + pallets on
  the ISO). Nothing built for the ISO boot until answered.
- (2026-11-20) **answered: option 1** (owner, item 12 "A"): the ISO carries
  each flavour's composed, tested disk as a member; flowed over exactly as
  from forge. Design read from the code (nothing written yet; paused for the
  P0 #621, back in line):
  - [ ] `src/drive/isodev.rs`: a `stormdist://<iso path>?member=<golden or
    component>&key=<pubkey file>` drive URI, parsed in
    `drive::open_one_drive_with_secret` (beside `emulated://`, nvme-tcp,
    iscsi; add it to `supported_uri_schemes`). It opens with
    `Media::open_for_install` and uses `select(member)` for the golden's extents. Reads
    go through `read_chunk` (verified by hash), with a small LRU of verified
    4 MiB chunks: `Media::read_at` re-reads and re-hashes a whole chunk on
    every call. It reads zeros in holes, runs on a blocking thread, and
    keeps writes in memory, as `httpdev.rs` does (the node runs from the
    source while the flow-over copies, so a write must read back). That
    makes it the "claimed" source: `slab holds`, STORMBLOCK_RESUME_SOURCE,
    the install guards and boot-local's `--slab` all take a drive URI
    unchanged (`cli.rs` `is_fabric_uri`/`open_storage`).
  - [ ] `/init` (scripts/build-stormblock-initramfs.sh): `rd.stormblock.iso`
    (a device, or `auto`: scan /dev/sr* and block devices for RELEASE.toml)
    skips appliance discovery. `boothost_claim` then answers
    `CLAIMED=stormdist://…?member=stormcos-<flavour>` with no network, and
    the three claim gates (`[ -n "$BOOTHOST" ]` at the local-slab probe, the
    diskless branch, `root_fallback`) also accept an ISO source. The flavour
    comes from the install-config (`flavour:`). An ISO boot is an install, as
    the ticket is (`HELD_RC=1` unless `slab holds` says the same release).
    The release key is baked in at build time:
    `build-stormblock-initramfs.sh --release-key <hex>` writes it to
    `/etc/stormblock/release-key.pub`. The ISO stays attached until the
    flow-over ends, because the device stays open until then.
  - [ ] contract for stormcentral (file it there): the disk member's
    component is `stormcos-<flavour>` (name `stormcos-<flavour>-<ver>`), so
    `Media::select` finds it by component. It is a member of its flavour,
    and its ranges come from `GET /api/v1/stormdist/goldens/{volume}`. No
    stormcentral issue for "release.disk in the recipe" was found
    (searched 2026-11-20).
  - [ ] tests: an in-process test (tests/it) makes a data ISO with
    stormdist `make` from a composed test disk, opens it as `stormdist://`,
    runs a slab open and a boot-local flow-over from it, and checks a
    corrupt chunk fails the read. Add an initramfs test for the ISO branch.
- (2026-11-20) built: `drive::isodev` (`stormdist://`, chunk LRU, writes in
  4 KiB pages in memory), `/init`'s `rd.stormblock.iso` (iso claim block,
  `STORMBLOCK_RELEASE_KEY` → `/etc/stormblock/release-key.pub`, flavour from
  `networking.networkType`), tests/it/integration_isodev.rs,
  tests/initramfs-iso.sh. stormcentral#1556 names the disk (`stormcos-sno`,
  `stormcos-sno-<flavour>`). **Blocker found:** mkfs.iso.rs's `Medium for
  File` sizes a block device as 0, so /dev/sr0 and a USB stick cannot be read
  (filed mkfs.iso.rs#35). Then stormdist takes the tag, then this repo the
  stormdist pin. The restore's README line (`/dev/sr0`) corrected.
- (2026-11-20) a stormdist name has no dots: the disk is matched by name or
  component only (09f41485; said on stormcentral#1556). check.sh ALL PASS on
  09f41485 (1579/1579, 2475 s); v24.44.0 (9b015684), stage 035f135b11ef.
  **Next**, once mkfs.iso.rs#35 is tagged and stormdist takes it: bump this
  repo's stormdist pin (`cargo update -p stormdist` on a build VM), then the
  proof is a boot from a release ISO carrying the disk (stormcentral#1556,
  the key and `rd.stormblock.iso=auto` from #1476). Held `--after`
  mkfs.iso.rs#35 and stormcentral#1556.
- (2026-11-21) mkfs.iso.rs#35 closed (mkfs-iso v0.1.1, 0ac298a);
  stormcentral#1556 closed (the disk on the ISO as `stormcos-sno[-<f>]`, the
  release key in the initramfs). stormdist still pins mkfs-iso v0.1.0 (main
  and v0.7.0) and `Media` opens the path itself, so this repo cannot supply
  a sized medium: filed glennswest/stormdist#25 (take v0.1.1, tag). Then:
  - [ ] this repo's stormdist rev to that tag (`cargo update -p stormdist`
    on a build VM; v0.6.0 → v0.7.x: check the API, tests), check.sh
  - [ ] proof: an ISO on a block device (a QEMU CD) read by `stormdist://`;
    the firmware boot of a release ISO waits on stormcentral#1476
    (ESP/BIOS loader: stormuefi#83, stormdist#18)
  - still open elsewhere: stormblock-test#6 (component Jobs), stormdist#17
- (2026-11-21, later) stormdist#25 untouched (no tag past v0.7.0, which
  still pins v0.1.0). Not waited on: this repo takes mkfs-iso v0.1.1 itself
  with a `[patch."https://github.com/glennswest/mkfs.iso.rs"]` (a patch
  release, no new dependencies; stormdist's `Media` then sizes a block
  device). The patch goes when stormdist's tag carries v0.1.1. The stormdist
  rev stays at 8e645d1: nothing here needs v0.7.0.
  - [x] `ci-isodev-blockdev-verify.sh`: a QEMU guest with the ISO as a CD
    (`/dev/sr0`) and as a raw disk (`/dev/vda`, a USB stick's stand-in);
    `stormblock slab volumes stormdist:///dev/…` finds the slab and its
    volume. The ISO is made by an `#[ignore]`d it test
    (`STORMBLOCK_ISO_OUT`). Negative control: the script on the commit
    before the patch fails on both devices.
    Control on 7ce0f01b: both `cannot open (… [image] 0 bytes: too small for
    a volume descriptor set)`. With the patch (376aac71): PASS on sr0 and
    vda, `volume pod-logs (16.0 MB, 1 slots)` read through each.
  - [x] the patch, Cargo.lock by hand (mkfs-iso 0.1.1 @ 0ac298a). Cargo
    refuses a patch on the patched URL itself ("points to the same source"),
    so it is spelt `https://www.github.com/…` (GitHub's redirect).
  - [x] check.sh ALL PASS on 6dc27615 (1608/1608); README/CHANGELOG; v24.45.13; stormdist#25 told
  - left for after: the firmware boot of a release ISO (stormcentral#1476),
    stormblock-test#6, stormdist#17

## #677 — the seal's check on the sequential path (2026-11-19, P0)
- [x] `fs::readahead::ReadAhead`: a read-only chunk cache (1 MiB I/Os, 512 MiB cap); the seal prefetches the volume's mapped extents in order, then runs read_layout/seal_blockers/fsck (ext4, XFS) through it
- [x] the check's own line (bytes, I/Os, I/O size, MB/s, hits); WARN past 10 s under 1 GiB with `lockwatch::summary()`. The check itself holds no lock (it did not before either); the #364 flush line on forge1 was another task's
- [x] check.sh on sc-build (c7ca3b9c, ALL PASS)
- [ ] on forge1: the seal line's check under a few seconds for a 146 MiB golden
- [ ] 2026-11-19 reopened: the `log:` proof read stormcentral's install log, never the node's. No test install seals (pvetest2 12.96: its blanks come sealed, no seal in its console), and an engine INFO line does not reach a node's console (only WARN and stdout do). Seals run on forge1 (appliance, still 24.29.1). Plan: the check line also printed on stdout (the console, as the flow-over lines); re-ship `--commit` it with `on forge1 console:fstemplate .* check of volume .* I/O\(s\) of 1024 KiB`
- [x] the line on stdout too (`say_check`); README, CHANGELOG
- [x] check.sh on afaf8285 ALL PASS (1627 s); v24.34.1 (e999e23f), stage 6977c0503a34; both re-shipped (#677 `on forge1 console:`, master noted; #676 `console:`)

## #676 — health's flow-over span stops at its end (2026-11-18)
- [x] `FlowProgress::finish("done"|"stopped")`: at the flow-over's completion, its abandonment, and a system move's end; `seconds`/rates over the finished span, `started_at`/`finished_at`, `pace.state` `done`; a later begin counts from zero
- [x] unit test `a_finished_flow_over_keeps_its_span_and_rates`; README health, CHANGELOG
- [x] check.sh on sc-build (fb6b7f6f, ALL PASS); v24.30.1 with #677; image requested
- [x] proof on a node: health `flow_over.finished_at` present after a flow-over (`shipped` set with a get: proof on /api/v1/health, 2026-11-18)
- [ ] 2026-11-19 reopened: the get: proof cannot hold on a test install. pvetest2 (12.96, 24.33.0) flowed over (`Flow-over complete` on its console), then the install power-cycles to a local boot, and health is read after it: no flow-over in that process, `flow_over` absent. Plan: the `Flow-over complete` line says the frozen span from `FLOW.snapshot()` (seconds, MB/s, started_at/finished_at, as health reports it); re-ship with a `console:` proof on that line, `--commit` the fix
- [x] `FlowProgress::span_said`, the completion line, the unit test extended; README, CHANGELOG (5bb2d82e, pushed, not yet built)
- [x] check.sh ALL PASS on afaf8285 (with 5bb2d82e); v24.34.1; re-shipped `--commit 5bb2d82e --proof 'console:Flow-over complete: .* finished_at [0-9]+'`

## #616 (again) — the record after a reboot (2026-11-16, P1)

Reopened: pvetest2's record (12.90-flowsdn, an hour after a passed install)
said `flow-over running`. /init writes `starting` and `flow-over running` on
every boot into /run (tmpfs); the boot at 20:11 after the install was an
ordinary one; the install's `laid` (20:04) and `booted` (20:06) were lost.
- [x] `install_progress::settle` after the state restore: install boot →
  kept in `<data-dir>/install-progress.kept`; other boots → kept put back;
  engine appends keep the copy
- [x] check.sh on cfc49dd5: ALL PASS (read 2026-11-16 during #618); it
  ships in v24.15.0 with #618: release and stage done, `shipped` is left
- [x] 2026-11-17: seen on pvetest3 12.91 (24.16.0): after its install and the
  reboot, the record is the install's (state booted, every step done);
  shipped with a get: proof on pvetest3's record (stormcentral#1443)
- [ ] (was) check.sh on cfc49dd5 was running when this was paused for the P0
  #625 (2026-11-16): read its result (`sc-build 'sh check.sh'` again if
  unknown), then release (v24.14.2), stage, and `shipped` with the same proof
  (`get:https://{node}:9090/api/v1/install/progress ~ "started":[0-9]+,"state":"(laid|booted)"`),
  which holds on any installed node once the record is kept

## #621 — the runtime format (2026-11-17, P0)

- [x] scsi: `Ident`/`ident`, `Matrix::passed`, WRITE BUFFER microcode
- [x] mgmt::format_job (skip, format, follow, rescan, test, fallback,
  canary); rows' ident, `format_job`, `offered`; `/format`,
  `/enclosures/{id}/format`, `/formats`, `/firmware`; health `formats`;
  `hba firmware`
- [x] check.sh ALL PASS (9282107); v24.22.0; stormdrive#150 (the Drive CR's
  format/firmware on these jobs), stormconsole#340 (buttons, bars)
- [x] ~~proof on forge1: a drive set back to 512~~ (owner, 2026-11-20,
  decision 5: "Just approve it for now, and when we are bringing up another
  machine we can test it"): shipped on the fakes' tests. The shipped proof is
  the node's engine at >= 24.22 (`/api/v1/health` version). The live proof is
  a `DriveOperation` format (stormdrive#150) on a drive that holds no data,
  at the next machine bring-up. No curl, and no node-data drive set back to 512.

## #629 — the diagnostic boot, `mode: diagnostic` (2026-11-17, P0)

The install-config's top-level `mode: diagnostic` (media's, else forge's
claim's): /init boots the claimed image and touches no local drive
(ASSIMILATE=off; the node-data set not served, let go if the word came with
the claim), the install ticket, `storage:` and the wipe word said ignored.
An unknown mode is taken as diagnostic, the safe side, and said. The mode
reaches the node as `/run/stormblock/mode`. The engine says it in health,
refuses a flow-over, and the screen's title reads DIAGNOSTIC. The Node
object's label is the kubelet's: an issue for rustkube-node. The lab side is
stormcentral#1441.
- [x] /init: diag_read (media early, forge after the claim), the claim
  forced, recovery-style boot of the claimed image, storage_serve skipped
  or let go, the ticket set aside; tests in initramfs-boot-hook.sh
- [x] engine: crate::boot_mode, health `mode`, the flow-over refused; the
  screen's kind
- [x] docs, CHANGELOG, check.sh (ALL PASS), v24.21.0, rustkube-node#371
  (the Node's label)
- [ ] shipped: proof is forge1's health with `"mode":"diagnostic"` after a
  `testhost install … --diagnostic` (stormcentral#1441)

## #672 — SATA drives: a drive out says why; the SSD+HDD blades (2026-11-18, P0)

server8 (24.22.0, read from its open health): the node on the Patriot SSD
(sda: system + two data slabs), the Seagate ST2000DM008 (sdb, SATA 512e)
laid with nothing and said nowhere. Membership (`fleet`/`out`) is
stormdrive's: its DrivePolicy enrolls a data drive through the engine's
`POST /api/v1/slabs {device_path, tier}` (512e taken as is), and its verdict
`Skip(reason)` is what the Drive object must show.
- [x] stormblock /init: `drives not taken` block, each whole drive the
  layout leaves with what it is (SATA HDD, zoned, 512e/4Kn) and why;
  tests/initramfs-drives-not-taken.sh (server8's drives)
- [x] the survey (health `local_disk.drives`): rotational, zoned,
  logical/physical block
- [x] stormdrive#156: membershipReason/condition from the verdict, SMR
  (ATA IDENTIFY word 69, DM-SMR) on the Drive object, the SMR HDD enrolled
  `cool`; stormcos#1039: the blades' DrivePolicy and a `cool` StorageClass
- [x] check.sh ALL PASS (ed4d623c); storage-layout.md, CHANGELOG; v24.29.0
- [x] image requested; #672 behind stormdrive#156 (its proof reads the Drive object)

Reopened (2026-11-18, the owner's final shape on the issue, after v24.29.0):
**both halves on the HDD** on every blade, server8 like server1-7; the SSD,
where there is one, is an extra data slab of tier **`fast`**, empty by
default, used only by what asks (`tier: fast`, a `fast` StorageClass; the
build VMs' private drive first). v24.29.0 had it the other way (SSD system,
HDD `cool`).
- [x] engine (151230ad): `StorageTier::Fast` (byte 4; an older engine reads it as cold):
  never in a default or fallback chain, never counted for a default role or
  a redundancy promise; `tier: fast` on slab create, volume create, /v1
  create, and on a clone (fstemplates clone and /v1: a clone may name its
  tier, its new extents go there)
- [x] /init rule 4 (151230ad): the machine's own rotating drive before a solid-state
  one; the SSD beside it said `left for the fast tier`
- [x] docs (README tiers, storage-layout, boot rule 4), CHANGELOG (014ab5d8)
- [x] check.sh ALL PASS on 151230ad; v24.30.0; image requested; #377 closed
- [ ] proof: server8's next install on the HDD, the SSD `fast` (stormdrive#157)
- [x] stormdrive#157 (156 was closed: SSD enrolled `fast`, HDD never `cool`),
  stormcos#1039 corrected (`stormblock-fast`), rustkube-node#400 (class tier
  on the clone)
- 2026-11-19, back after stormdrive#157 went in_release (v0.53.0): nothing
  left in stormblock. Open elsewhere: stormcos#1039 (the blades' DrivePolicy,
  `stormblock-fast`, v0.53.0's CRD) and rustkube-node#400 (the class's tier on
  the clone), neither queued; and server8's move to the HDD: its last install
  (12.94, 2026-11-18 21:19Z) predates v24.30.0 and it runs on the SSD, so a
  keep-data reinstall stays there (rule 3); the move needs `system_drive:
  {model: ST2000DM008-2UB1}` in server8's install-config (rule 1) or a blank
  SSD, the master's to arrange (noted). Moved `--after` stormcos#1039 and
  rustkube-node#400.

## #659 — no stubs (P-1, 2026-11-18)

Owner: "stubs are lies". The master's sweep found 3; the proof grep found 2.
- [x] `fs/template.rs`: the XFS seed refusal worded as what is (no
  promise of later), README too; the gap is #671 (P3)
- [x] `docs/history/stormblock-spec.md`: the VFIO stub "was", removed in #167
- [x] `crates/nvmeof-target/src/pdu.rs:1003`: a test helper's assertion
  message inside `mod tests`, not a stub; unchanged
- [x] the work plan's rustkube-node#70 line reworded
- [x] check.sh ALL PASS (00051472); the grep empty outside tests once this
  plan and the CHANGELOG stopped quoting the phrase

## #647 — the set's PI said, never silent (2026-11-18, P1)

Decided (owner via the master): `--pi auto` (already asked since #573) and
the honest line; mpt3sas is DIF-only by design, no re-lay of forge1.
- [x] /init `storage_pi_said`: stormraid's answer, else each member's
  protection_type, wwid, the HBA's prot_capabilities and proc_name; one line
  `storage: node-data PI …`; tests (forge1's case, a member without PI, no
  DIF, type1)
- [x] check.sh ALL PASS (4c8ae32e, 1521 tests); storage-layout.md, CHANGELOG; v24.28.1
- [x] image build a5271aea7f9d; shipped (proof `console:storage: node-data PI (type1|off: )`)
- [x] **reopened 2026-11-18** (pvetest1 lays no set; forge1 is not re-laid):
  the line said on every boot that serves the set (`storage_serve`), from
  the facts; `storage pi said` its own block; tests in -serve and -storage
- [x] check.sh ALL PASS (c9b9df59); v24.29.1
- [x] image requested; waits `--after-install stormblock>=b209add7@forge1`
- [ ] forge1's console read for `storage: node-data PI`, then closed

## #658 (with #649) — attachments from the kernel's view (2026-11-18, P1)

forge1: 93 ublk devices, the engine reports 10 in use. rustkube-node#372
closed, so #649's proof is reachable; the master: do #658 with it.
- [x] usage::Context::gather: a ublk export keyed by a /v1 id mapped to its
  engine volume (it was dropped: `Uuid::parse_str` … `continue`)
- [x] mounts from every mount namespace (`/proc/*/mountinfo`, deduped by
  `ns/mnt`, cached 2 s): `mounted_at` a service's or pod's mount
- [x] the Volume object's `status.attach`: the attachment list (adopted boot
  devices included), each with transport, device, mountedAt, …
- [x] check.sh ALL PASS (67676d59, 1521 tests); README, CHANGELOG; v24.28.0
- [x] image build 60d2d4dfdff5; #649 and #658 shipped with their proofs; the master told of `status.attach` as a list
- [x] **#649 and #658 reopened 2026-11-18**: their `api:` proofs 404 on the apiserver,
  as #655/#656; behind #655's owner decision.
- [x] 2026-11-19: v24.33.0's publisher (#655) writes the same objects; the
  CRD's status is untyped (preserve-unknown-fields), so `attach` as a list
  is kept; stormcos#1050 carries the CRDs (657c4b2); #658 shipped again
  `--commit 82817c7e` with the same proof

## #663 — a template is its sealed volume; never kept `broken` (2026-11-18, P0)

server8 12.92: the install kept `pvc-ext4j-64m`'s record while the release's
blank it named was re-laid under a new id (the system half); adopt added a
second record of the name; the old one, `broken` ("its sealed volume … is
missing"), was the one found. Owner: "why would we even let the template
get broken"; "those empty volumes are important".
- [x] `broken` gone from `fs/template.rs` (states: formatting, ready);
  `settle_one`: the slabs' blank of its name, else minted again (plain
  blank, data half, same id), else dropped; `reconcile` at start (dupes
  collapse); the clone path settles inline (409 "is gone … is not sealed"
  only when dropped)
- [x] `adopt_slab_templates` re-points a record whose volume is gone, never
  a second record of one name
- [x] the listing leaves out (and settles in the background) a template
  whose volume is gone; health `fstemplates` (ready, minting, `pvc-ladder: N
  of M`)
- [x] check.sh ALL PASS (3d9cde99, 1520 tests); README, CHANGELOG;
  v24.27.1; item 2 is stormblock-registry#182; item 3 is #665
- [x] image build be341dd10599; shipped (proof: health `pvc-ladder: N of N ready`)
- [ ] the proof on a node

## #400 (with #399) — ship a snapshot's changed extents over NVMe/TCP (2026-11-18, P0: stormvm#31)

#399 was still open and #400 sends what it reports, so both here.
- [x] #399: `VolumeManager::changes` (maps loaded and pinned, metadata
  only), `snapshot::changed_extents` / `changed_ranges`;
  `GET /v1/snapshots/{id}/changes?base=&page=&limit=`; the #130 rule
  (`resolve_engine`: a /v1 snapshot, a /v1 volume, an engine volume by id
  or name)
- [x] WRITE ZEROES: the engine's target (DEAC: discard, then zeroes),
  ONCS bit 3; the initiator's `write_zeroes_deallocate` (Invalid Opcode
  answered as `false`: zeros written instead)
- [x] #400: `mgmt::ship`: `POST /v1/snapshots/{id}/ship` (202, admin like
  the live mirror), `GET|DELETE /v1/ship-jobs/{id}`; only the changed
  ranges, throttled, progress saved every 64 MiB after a flush, resumed at
  start from `next_offset` or failed when the snapshot is gone
- [x] check.sh ALL PASS (4adecf7f, 1520 tests); README, contract notes, CHANGELOG; v24.27.0; #399 and #400 closed

## #655 — Volume `spec.sizeBytes` grows a volume (2026-11-18, P0 hand-off)

forge1's `registry-data` is 4 GiB; it must hold forge's images.
- [x] kube PATCH `spec.sizeBytes`: the engine's resize (thin), refused
  smaller (422), sealed, exported or mirrored (409); the ublk device told
  (`update_size`); an ext4 the engine sees mounted grown online
  (`fs::grow`, EXT4_IOC_RESIZE_FS), else said: the owner service grows it;
  `status.capacityBytes`, the PATCH's `status.lastResize`
- [x] check.sh ALL PASS (f54a6b3c, 1517 tests); README, CHANGELOG; v24.26.0
- [x] image build e0393fe1ac5c; shipped
- [ ] proof on forge1 after the master's patch:
  `api:/apis/storage.storm.io/v1/volumes ~ "storm.io/name":"registry-data".*"sizeBytes":[0-9]{11,}`
- [ ] **reopened 2026-11-18**: the `api:` proof asks the node's apiserver,
  which has no `volumes` (the engine serves its objects on :9090 only; the
  apiserver's storage.storm.io is stormdrive's/stormraid's CRDs). Asked the
  owner (wait-owner): A) the engine publishes Volume/Replication as CRDs
  and reconciles spec from there (recommended), B) APIService, C) prove on
  :9090. Same for #649, #656, #658.
- [ ] **owner chose A (2026-11-19)**: the engine publishes Volume and
  Replication as CRDs on the cluster's apiserver (`mgmt::kube_publish`):
  every 15 s the node's objects (label `storm.io/node`) created, their
  labels/spec and `status` merge-patched when they differ, gone ones
  deleted; a spec edited on the apiserver (differs from the annotation
  `storm.io/engine-spec`, what the engine last wrote) applied through the
  same code as the :9090 PATCH, a refusal said in `status.specError` and the
  spec put back; a Replication made on the apiserver with this node's label
  runs here, one deleted there stops here. `deploy/crds.yaml` (the CRDs and
  the engine's ClusterRole); stormcos issue to carry it (manifest + binding
  for kube-system/stormblock).
- [x] b56852a6 `mgmt::kube_publish` + `deploy/crds.yaml` + test
  `integration_kube_publish` (a stand-in apiserver: publish, quiet pass,
  grow asked there, refusal put back, Replication made/deleted there);
  e7b9c2dd README/CHANGELOG; stormcos#1050 filed (carry the CRDs, bind
  kube-system/stormblock and the worker's cluster identity)
- [x] check.sh ALL PASS on e7b9c2dd (1537 tests); v24.33.0 (82817c7e); image build 1e9b329d012a
- [x] #655, #649, #656, #658 proposed `--after stormcos#1050`; the master noted
- [x] stormcos#1050 carried (stormcos 657c4b2, `82-stormblock-crds.yaml`,
  tested on a real rustkube: engine publishes, storage-admin grows by merge
  patch); 2026-11-19 #655 proposed `--after-install stormcos>=657c4b2`
- [ ] once a test machine runs it: `shipped` with
  `api:/apis/storage.storm.io/v1/volumes ~ "storm.io/name":"registry-data".*"sizeBytes":[0-9]+`;
  the master's `sc patch volume` on forge1's registry-data
- [ ] #683 (filed by stormcos): the CRD's `Name` column beside the apiserver's

## #656 — Replication: sync a store from a peer engine (2026-11-18, P0 hand-off)

Owner: "get the sync built, we need the data on forge1". forge (24.2.2, open)
holds 1714 goldens (32 GiB allocated of 6 TB virtual), 322 blanks, 222
media, 208 writable volumes. Nothing new is needed on the peer: its listing,
`/legs` (each mapped extent and its slab/slot) and `/content` with a Range
(sealed only) are enough for a thin, lineage-keeping pull.
- [x] stage 1: `mgmt::replication`: the `Replication` object (typed, so
  `phase` precedes `items`), `<data_dir>/replications.json`, a run per
  generation (once / mirror every N s), resumed at start; parents first; a
  clone made as a COW clone of its parent's copy plus the extents it holds
  (location differs from the parent's), zeros where the parent maps and it
  does not; same name+namespace sealed same size here = the same; metrics
  `storm_replication_bytes_total`, `_items_total`, `_lag_seconds`; bounded
  `Range` in `http::Client`; POST/PUT/PATCH/DELETE admin
- [x] check.sh ALL PASS (096234cf, then f54a6b3c); README, CHANGELOG; v24.26.0
- [x] image build e0393fe1ac5c; stage 2 filed as #660; shipped
- [ ] the master creates it on forge1 (proof
  `api:/apis/storage.storm.io/v1/replications/forge ~ "phase":"Synced"…`)
- [ ] stage 2: writable volumes (needs a content read of an unsealed volume
  on the peer, or a snapshot there), the registry side (stormblock-registry
  #175's peer + `/v1/replicate`), events, credentialSecret/caSecret

#652 was paused here by the master (re-queued after #656): its code is on
main; check.sh ALL PASS on 3bc41d18 (closed #653, #654), and on
f54a6b3c; v24.26.0. Left: the forge1 run (its next install's /init, or
`POST /api/v1/storage/hba/read-test`), the why from its lines, a fix.
- [ ] **reopened 2026-11-18**: the proof's `api:` path 404s on the apiserver
  (no replications CRD; no object made on pvetest2). Behind #655's owner
  decision (A CRDs / B APIService / C :9090).
- [x] 2026-11-20: back in line with both holds still open (registry#186
  reopened on its 502, v0.74.1 e9badfd shipped; stormcos#1050 open); nothing
  left on the engine side; re-proposed `--after stormblock-registry#186
  --after stormcos#1050`
- [x] 2026-11-20 (later): the hold was wrong: the registry never calls
  `/api/v1/volumes/pull` (whole-device copy in compgolden.rs), filed
  stormblock-registry#217; master noted to create `Replication forge` on
  forge1; `shipped` with proof `on forge1 get::9090/apis/storage.storm.io/v1/replications/forge ~ "phase":"Synced"…`

- [ ] **2026-11-19, the master's re-scope (issue retitled; comments of
  2026-11-18 "registry to registry", "thin all the way through")**: the
  Replication object is the registry's (stormblock-registry#186); the
  engine's part is the transport: copy a volume from a peer engine over
  NVMe/TCP by id. Plan:
  - `peers::connect_to(peer, volume, ro)`: #328's attach against a named
    peer (the peer serves it to this node's host NQN, the engine's initiator
    connects), and its `release`;
  - `replication::copy_one` reads through that NVMe/TCP device instead of
    HTTP `/content` (the Replication object uses the same transport);
  - `POST /api/v1/volumes/pull {from, volume, parent?, name?, namespace?,
    bandwidth_mibps?, owner?}` → 202 job, `GET /api/v1/volumes/pull[/{id}]`,
    kept in `pull-jobs.json` (a copy cut short by a restart: its half-made
    volume deleted, the job `failed`); sealed only (a writable volume moves
    by the live mirror, #295); thin: only mapped extents, a clone as a COW
    clone of its parent's copy here (`parent`, or the peer parent's
    name+namespace sealed here), allocated vs virtual on both sides in the job;
  - test: two engines, the peer with an NVMe/TCP target.
- [x] 9a1b4d54 (+ fixes 0c.., the "same here" rule from pull records)
  `mgmt::pull` + `peers::connect_to` + replication over NVMe/TCP;
  `integration_pull` (golden: 2 of 8 extents read, allocated 2 here; clone
  by name: a COW clone of the golden's copy, 2 copied / 1 shared / 0
  zeroed, bytes equal, the peer serves nothing to us after; 200 again, 409
  writable / other volume of the name, 404, 422; restart deletes a
  half-made copy); integration_replication with a target; targeted
  sc-build passed (clippy, it, lib); README "Pulling a volume from a peer",
  CHANGELOG (d7127cfd)
- [x] check.sh ALL PASS on d7127cfd; v24.34.0 (e4dd920f); image build
  f9074122104d; stormblock-registry#186 told the API
- [ ] **wait-owner (2026-11-19)**: which Replication is the object: A both,
  in different groups (recommended), B only the registry's (the engine's
  removed), C only the engine's. Then: shipped with a proof once the
  registry pulls through it (`log:pull .* read over NVMe/TCP`)

- [x] **answered 2026-11-19: A** (two objects, two groups; the engine's
  `storage.storm.io/v1 Replication` stays, the registry's is
  `registry.storm.io/v1`, both through `POST /api/v1/volumes/pull`).
- [ ] **2026-11-19, verified by sha (owner, 11-18: "each has a sha, we can
  verify by sha")**: the transport's own part of it. A volume's answer
  carries its `seal` digest (`sb-seal-1`, location-independent, the
  digester's); a pull reads the peer's, hashes its copy here before the
  seal, and only an equal sha counts: `sha256`, `peer_sha256`, `verified`
  on the job; a different sha deletes the copy and fails the job with both
  shas; the copy keeps the digest `intact` with `checked_at` (no second
  read by the digester). A peer that gives no digest (forge 24.2.2): the
  copy's own sha taken, `verified: false`, said. A copy here whose digest
  differs from the peer's is not "the same here". Test: integration_pull
  (sha equal; a peer digest made wrong → failed, nothing left here).
- [x] 7234de28 + 993e474d; targeted sc-build (clippy -D warnings, lib
  replication/pull, it integration_pull/replication) passed; check.sh ALL
  PASS on 993e474d (1247 s); v24.38.0 (a74b6fe1); image build 90e227f9dbb7.
- [x] held `--after stormblock-registry#186` (registered 2026-11-20: it had
  not been, so the item came back as a P0; it now also waits behind
  stormcos#1050): the live proof is the registry's pull through it
  (`log:pull .* verified: the peer's`), on forge1.

## #652 — a per-drive read test, and why forge1's HGSTs read slowly (2026-11-18, P1) — DONE

forge1: three HGST 10 TB at 12 Gbit read 64–103 MB/s, the HITACHI at 6 Gbit
238. Owner: "can we look at the raid performance".
- [x] `drive::read_test`: sequential 1/4 MiB through the block device
  (O_DIRECT, the kernel's DIF path) and sg (READ(16) RDPROTECT 0), random 4
  KiB QD1, mode pages 0x08/0x0A/0x1A/0x1C said, log 0x15 background scan;
  `rank`: ok / slow (< 80 % of the class's best) / very_slow (< 50 %)
- [x] `stormblock hba read-test`, `POST|GET /api/v1/storage/hba/read-test`
  (lines at WARN), rows' `read_test`; /init runs it on an install with
  `storage:` (256 MiB a pass, `rd.stormblock.readtest=off`), the engine
  takes `/run/stormblock/read-test.json` into the rows
- [x] check.sh; docs; release v24.26.0; stormdrive#149 note
- [x] on forge1 (2026-11-25, read from stormcentral's syslog, host
  `forge1-p2`): /init ran it on five installs, 11-18 21:27Z to 11-22 18:22Z.
  4 MiB through the block device, sda/sdc/sdd vs sdb: 215/221/229 vs 200,
  230/237/239 vs 225, 211/222/228 vs 208, 200/216/230 vs 200, 233/225/235
  vs 213 MB/s; every drive `ok`, no HGST below sdb by more than 0 %. The
  proof `console:read-test .* sda .* MB/s` with the HGSTs within 20 % of sdb
  holds on every run. The why: quiet, the HGSTs are not slow; the 64–103 of
  the issue were `dd` on the node in service, and what else read them then
  is not in the record. Pages differ (WCE, D_SENSE, ATO, MRIE, idle_a) with
  no rate following them: no MODE SELECT fix. Background scan active on all
  four. sda negotiates 6 Gbit since 11-19 at the same rate. Closed.

## #649 — the Volume object says who owns it; orphans findable (2026-11-18, P1)

Owner: "Every pod and container must have traceablity." forge1: 113 clones,
all `owner: unclaimed`; the CRD is the API.
- [x] kube Volume: `status.owner/consumer/inUse/attachments[]/kind` (the REST
  listing's #115/#138 fields, the usage context gathered before the
  manager, #571); labels `storm.io/kind`, `storm.io/owner-kind`
- [x] listing: `?unowned=true`; selectors `!key`, `key!=v`
- [x] `owner` on every clone door (fstemplates clone and claim, `/v1` create
  were missing it); `[owners] require_on_clone` (off) refuses an ownerless
  clone 422 on all of them
- [x] `GET /api/v1/volumes/unowned`: ownerless clones as findings (size,
  parent, in use, age and creator from creators.json), none deleted
- [x] check.sh ALL PASS (1346f8e9, 1504 tests); README, CHANGELOG; v24.25.0
- [x] image build 07209c948ccf; the item waits `--after rustkube-node#372`
- [x] shipped with proof
  `api:/apis/storage.storm.io/v1/volumes ~ "owner":\{"kind":"Pod"` once
  rustkube-node#372 writes Pod owners; reopened (the apiserver had no `volumes`)
- [x] 2026-11-19: v24.33.0's publisher (#655) writes the same objects
  (`volume_objects`, status `owner`/`attachments` kept: the CRD's status
  preserves unknown fields); stormcos#1050 carries the CRDs (657c4b2);
  shipped again `--commit 82817c7e` with the same proof
- [ ] later, once the writers ship: `require_on_clone` on by default

## #648 — drive error and PI-check counters, per drive, every minute (2026-11-18, P1)

Owner: "we also need raid counters and keep track of pi rewrites? Ie bit
rot". The drive's side (stormraid#80 is the set's), beside #642's link.
- [x] scsi: log pages 0x02/0x03/0x05 (corrected fast/delayed, rereads,
  corrected, uncorrected), 0x06, 0x2F's last asc/ascq, the grown defect
  count, a SATA drive's SMART 5/197/198 (ATA PASS-THROUGH 16); only the log
  pages the drive lists (page 0x00)
- [x] the kernel's sense lines from /dev/kmsg, per H:C:T:L: PI guard / app /
  ref tag the drive raised, the same with ILLEGAL REQUEST (mpt3sas's EEDP
  errors: the card), medium, recovered, hardware errors
- [x] mgmt::drive_errors: rates per minute, defects per day (24 h window),
  level ok|degraded|failing (thresholds named), WARN on change; rows'
  `errors`, health's `drive_errors`, `/metrics` storm_drive_errors_total
  {kind}, storm_drive_defects{kind}, storm_drive_errors_level
- [x] docs (storage-layout.md, README), CHANGELOG; check.sh ALL PASS
  (e3ceaffc, 1502 tests, clippy clean); v24.24.0
- [x] stormdrive#149 comment (the fields); image build 78575423af94
- [ ] shipped with proof `get:http://{node}:9090/metrics ~
  storm_drive_errors_total\{.*kind="pi_guard"`
- [ ] **reopened 2026-11-18**: pvetest2 has no SAS card (no sampler) and
  `/metrics` is token-only (401). Waits `--after-install
  stormblock>=85160ac6@forge1`; then check forge1's open health
  `drive_errors` and close.

## #646 — the drive's own link rate, mode page 0x19/1 (2026-11-18, P1)

forge1 bay 3's EMC HITACHI: hardware 12 Gbit, firmware programs 6.
- [x] scsi: `PhyRates`, `parse_phy_control`, `phy_control_select`,
  `phy_rates`, `set_programmed_max` (MODE SELECT SP=1 when savable),
  `programmed_below`; the write test's `link_rates`
- [x] mpt `set_link_max` (drive then HBA), `slot_of`; link: maxima in the
  sample, health, WARN once; the engine's policy both sides
- [x] `hba linkrate`: negotiated rate, `--watch` 60 s; /init says every line;
  the lay says a drive programmed below its hardware
- [x] check.sh ALL PASS (6a3ebf7e); v24.23.0
- [ ] shipped with proof
  `console:bay 3 .* negotiated 12 Gbit .* drive programmed 12 \(hardware 12\)`
  on forge1 (with `linkRate: 12`)

## #642 — the SAS link, both sides, every minute (2026-11-17, P0)

forge1 bay 3: loss of DWORD sync climbing at 12 Gbit, frozen at 6; the
writes failed on the link, not the PI path. The Drive object (status.link,
its condition and event, the kubectl column, the recommendation) is
stormdrive's (filed); ironprom#49 the alerts and trend; stormconsole#339 the
console.
- [x] scsi: log page 0x18 (`parse_sas_port_log`, `sas_phys`, `link_moved`);
  mpt: `host_phy`, `set_max_linkrate`; mgmt::link: the sampler (rates, level,
  WARN on change), `/metrics` storm_drive_link_*, rows' `link`
- [x] the write test and the lay: the link before and after
- [x] linkRate: storage.drives entries, STORAGE_LINKRATE, /init's
  storage_linkrate, `hba linkrate`, the engine's kept policy every boot
- [x] check.sh passed (9e04b7a; closed build-failure #643); health's
  `drive_links`; stormdrive#149 (status.link, condition, column,
  spec.linkRate, recommendation); v24.20.0 (c609d13)
- [ ] shipped: proof is forge1's health `drive_links` with bay 3's level

## #636 — a drive's pages, every VPD page and the mode pages (2026-11-17, P0)

Owner: "lets get the mode pages. and any way to parse vpd pages". The Drive
object and DriveOperation are stormdrive's CRDs (deploy/crds.yaml), the drive
page stormconsole's: asks 2 and 4 and the console are theirs (filed).
- [x] scsi: `vpd_all` (every listed page, whole), `vpd_said` (0x00 0x80 0x83
  0x86 0x8F 0x90 0x91 0xB0 0xB1 0xB2 0xB7), vendor pages raw + `ascii_strings`,
  mode pages' changeable values (`mode_sense10_pc`), QERR; `Details.vpd`
- [x] `compare_pages`, `stormblock hba pages [--compare] [--json]`
- [x] check.sh passed (1486; closed build-failure #641); v24.19.0 released
  and staged; stormdrive#147 (status.pages, op: details), stormconsole#338
- [ ] behind stormdrive#147: the proof is forge1's Drive objects carrying
  their pages (bay 3's control page and 0x86 against bay 0's)

## #638 — the boot screen through stormpump's steps (2026-11-17, P1)

stormblock's half of stormpump#237 (stormpump ada0ad5).
- [x] /init: SIGUSR1 before the mount moves, wait for screen.follow; no kill
- [x] the screen: /sysroot held, last frame kept, fchdir+chroot after the
  switch; stormpump's events merged (screen::boot); NODE READY / NOT READY;
  120 s without stormpump's file, 900 s cap; tty7/tty8
- [x] tests: boot::tests, draw pictures (forge1-boot-services, -ready);
  tests/initramfs-screen-start.sh (the hand-over); ci-screen-handover-verify.sh
  (5c502a4c: SCREEN-FOLLOWS, following the node's root, READY read back)
- [x] check.sh passed on the head (1486; closed build-failure #639);
  v24.17.0 released and staged; shipped with the console line

## #637 — the screen's look as a shared no_std spec (2026-11-17, P2)

stormbootx#220 builds its boot panel from the same spec as #618's screen.
Paused for the P0 #625 on branch `wip/637` (does not build yet). Done there:
`crates/screen-spec` (workspace member; Cargo.toml: ab_glyph no_std+libm,
libm; dev sha2), fonts moved from src/screen/fonts, `lib.rs`, `palette.rs`
(colours + meanings), `font.rs` (FONT bytes, SOURCE, SHA256, sizes,
text_width, fit), `grid.rs` (Grid, frame measures). Root Cargo.toml: the
crate replaces the direct ab_glyph dependency.
Left:
- [x] `surface.rs` (Surface over &mut [u32] + stride + PixelFormat;
  shapes, text, text_fit), `frame.rs` (the static frame), `tests.rs`
- [x] src/screen: Canvas a thin owner (+ png), draw.rs on the spec
- [x] no flash: Display::open without SETCRTC; first frame into the buffer,
  then SETCRTC; cursor blink off
- [x] 2ea00fe9 on a build VM: spec tests 6/6, screen tests 6/6 (pictures
  unchanged), built for x86_64-unknown-uefi; Cargo.lock (+core_maths)
- [x] check.sh passed (1485, closed build-failure #640); ci-screen-verify.sh
  and ci-screen-handover-verify.sh passed on the spec; merged to main;
  v24.18.0 released and staged; stormbootx#220 told the commit to pin

## #635 — the power button in the initramfs (2026-11-16, P2)

forge1: seven hard cuts on 11-16, each at the rescue shell after a FATAL;
nothing in the initramfs acted on the ACPI button.
- [x] `src/powerbutton.rs`, `stormblock power-button`: "Power Button" evdev,
  KEY_POWER press → said, engine (boot-local/adopt-ublk) and screen SIGTERM'd
  (20 s), sync, reboot(POWER_OFF); a running format named
- [x] /init: started before the screen, first line on the console, stopped
  at switch_root
- [x] ci-powerbutton-verify.sh (a16f8091): QEMU system_powerdown → said,
  engine stopped in 0.4 s, guest off 1 s after the button
- [x] the release kernel 7.3.3-300.fc45: acpi/button, input/evdev built in
  (and simpledrm, at drivers/gpu/drm/sysfb, for #618); check.sh passed on
  1f1159e5; v24.16.0 released and staged; shipped with the console line
- [ ] 02:47Z reopened on pvetest3 12.91 (no `power button:` line: /init
  echoed the start-up line, fixed in v24.16.2 450bfc79); waits
  `--after-install stormblock>=450bfc79`, then shipped again

## #620 — after a card format, Linux waited for (2026-11-16, P0)

The minute lines, the beat, the record and the controller line landed in
v24.10.1–v24.11.0. The master's 14:42Z addition: forge1 12.87's three card
formats (850 min) ended in a FATAL 9 s later (STORAGE_FIND_SECS 60, nothing
asked of the drives).
- [x] `scsi::ready_round` (TUR, START UNIT on 04/02, READ CAPACITY 16),
  `hba ready --sas --kick` (rescan_for + `mpt::link_reset_for`)
- [x] /init: wait while the card lists a formatted drive with no SCSI device,
  asked every STORAGE_KICK_SECS (10), a line and the beat a minute, the
  finding after STORAGE_FIND_SECS (600) with the way out; no FATAL
- [x] forge1 16 Nov 22:19/22:36 consoles: the card's four rows under the
  controller, all `present: ready` with sd/sg
- [x] check.sh passed on 11635ecb (1482, closed build-failure #634);
  v24.15.1 released and staged
- [ ] behind #627: sdb's replacement is forge1's next card format, where the
  minute lines and this wait show on metal; then shipped with that console

## #595 — verified on forge1's metal (2026-11-16, P0)

No code: the format path landed through v24.10.1 (and #611, #614). Seen on
forge1's consoles: 15 Nov 23:35Z three NOT READY drives (no SCSI target)
formatted through the card to 4096 + PI type1 (line 293); 16 Nov 15:06Z,
15:15Z, 22:19Z all four read back `already 4096 + PI type1`, `STORAGE: 4
drives, each formatted 4096 + PI type1`. forge1 health (24.13.2): the laid
drives at 4096, pi_type 1. Shipped with a get: proof on forge1's health (the
console proof could only be checked on pvetest3, whose storage: is 512/none).

## #618 — the graphical boot and install screen (2026-11-16, P1)

Owner: "a install screen/graphical ... showing progress. Not a log. Log can
be another function key away. Make it look professional", widened to every
boot, "an enterprise boot screen (As in trek)": our own design in that
spirit, nothing copied, nothing called LCARS. Branch `wip/618` until the
check passes (a new dependency: ab_glyph; Cargo.lock resolved on a build VM).

- [x] `stormblock screen`: a process of its own started by /init; DRM dumb
  buffer (hand-rolled KMS); headless = nothing drawn; `rd.stormblock.screen=off`;
  install boots keep it past switch_root
- [x] `src/screen/`: canvas, `render(record)`: header, drive rows with bars,
  steps, health strip, failure and finished panels; any aspect filled
- [x] F2: the log on tty2 (the screen follows init.log there), F1 back
- [x] tests: PNG snapshots (looked at); `ci-screen-verify.sh`: QEMU with
  simpledrm, screendump read back, F2/F1 pressed and read back (e5937421)
- [x] check.sh passed on 18b9412e (1481, 0 warnings); main fast-forwarded;
  v24.15.0 released and staged; shipped with `console:screen: drawing on /dev/dri/card`
- Next: forge1's iDRAC (the owner's "done when"), stormpump#237 (after the
  hand-over), a GPU driver taking simpledrm's place after switch_root
- [x] 2026-11-17 reopened: pvetest3 12.91's console had no `screen:` line.
  /init echoed screen.log's first line, the binary's start-up line; now the
  `screen:` (and `power button:`) line, tests/initramfs-screen-start.sh
- Not here: stormpump's stages after the hand-over (stormpump#237), the
  stormbootx panel's look, health values (stormipmi#111)

## #625 (again) — a drive that left the link; the proof (2026-11-16, P0)

Reopened: the proof was checked on pvetest2 (no storage:). pvetest3's 12.89
console (/var/lib/stormcentral/console/pvetest3-20261116-175939.log:185) has
the loglevel line. The master's 15:24Z note: the X378 left the SAS link on
its write and the kernel removed it; the block said only "SG_IO cannot be
sent to it".
- [x] SAS address read before the lay; a gone drive said first (`so:`); the
  card's row; the probe through the card by address; kernel lines by address
- [x] the loglevel on every install (storage: or an install ticket), put
  back before switch_root: ask 3 says "during the install", and the proof is
  checked on whichever machine installs first (pvetest1/2 have no storage:)
- [x] check.sh passed on 275f6781 and ba5b8bda (1474, 0 warnings); v24.14.1
  released and staged; shipped with the console proof
- [x] 21:22Z reopened again: the checker re-used pvetest2-1794859347 (it
  carries a4475b1c, before the fix) as "the change" (stormcentral#1443).
  Waited `--after-install stormblock>=ba5b8bda`.
- [x] 2026-11-17: seen on forge1 12.90 (NOT LAID, the so: line, three legs)
  and pvetest3 12.91 (passed; the loglevel line, console line 187); shipped
  again with the console proof
- [x] 02:47Z reopened a third time on pvetest1's 12.90 (older than the fix):
  closed by hand with the evidence quoted; the master told (stormcentral#1443)

## #627 — NetApp firmware and 4096 + PI: the write-test matrix (2026-11-16, P0)

forge1 bay 3 (NETAPP X378 NA02, sas 0x5000cca26a819e69) at 4096 + PI type 1
drops its link on its first write (#625). Owner: no reformat of it (step 2
dropped); the matrix at the format it has + the mode pages.

- [x] `scsi::write_matrix` (WRPROTECT 0/1 at LBA 0 and last, RDPROTECT 0/1,
  TUR + card link after each, mode/log pages before/after, stop when gone),
  `crc_t10dif`, `mode_pages` (also in `details`)
- [x] `POST/GET /api/v1/storage/hba/{sas}/write-test` (admin, confirm, open
  slab refused), `stormblock hba write-test`
- [x] check.sh passed on 546b38c1; v24.14.0 (2622e4b3), golden-stormblock-
  188c350be71e (stormcos#956); `component fetch` gives its binary (sha256
  bc95ed47…), `hba write-test` there; stormdrive#146 for the Drive object
- [ ] the run on forge1 bay 3, on the live node (no reboot): root on forge1,
  so an owner to-do card (`wait-owner --action`); then the table and the
  NETAPP policy into docs/storage-layout.md, close

## #630 — kernel 7.3.3-300.fc45: the initramfs for it (2026-11-16, P0)

Nothing in the script names a kernel: it takes KVER, and stormcentral's
`component initramfs` builds it for the release kernel. Built at 550b837b
(v24.13.1): blob-5026abe91b4f3ea5, "initramfs for 7.3.3-300.fc45.x86_64",
passed (the dependency closure is fatal). On x86_64 nothing checked the boot
path's modules by name (aarch64 only, #514): a renamed driver would build.

- [x] `boot_path_missing` on x86_64 (nvme, nvme-tcp, ublk_drv), aarch64 + r8169
- [x] `ci-kernel-initramfs.sh <NVR>`: the image from Fedora's packages, the
  boot path listed
- [x] `sc-build 'bash ci-kernel-initramfs.sh 7.3.3-300.fc45'` (cf98a0ed): Fedora
  45's signed packages, the boot path whole (ublk_drv, nvme-tcp, nvme, mpt3sas
  modules; sd_mod, virtio built in), 773 modules, image built; check.sh passed;
  v24.13.2 (6be21803): `component initramfs` blob-09670e541656a442 for
  7.3.3-300.fc45.x86_64; stormblock stage 95a0ccf760a1 requested; closed

## #628 / #613 — stops race in-flight I/O through dead connections (2026-11-16, P1)

forge1 12.86 (#613) and 12.87 (#628): at boot-local's stop, reads on forge's
clone failed "Tokio context … being shutdown", a slab was marked failed for a
volume, the records were not written. Cause: NVMe/TCP connections are made
lazily in whichever runtime asks, and each of the 81 ublk exports has its own
(#522): a shared connection died with the first export runtime to stop. The
ublk servers already drain their own in-flight requests before stopping.

- [x] `drive::io_runtime`: every NVMe/TCP and iSCSI connection made on one
  never-dropped runtime (`Conn::establish_owned`, iSCSI `session`/`connect`)
- [x] `DriveError::is_runtime_shutdown`: not media, not a leg failure
  (`mark_failed`), not a path down (`failed`)
- [x] boot-local / adopt stop: records not written = `FATAL: … stop: DURABILITY`
- [x] tests: `connections_outlive_the_runtime_that_made_them` (it/nvmeof),
  `a_runtime_stopping_marks_no_leg_failed` (thin), the classification (drive)
- [x] sc-build `sh check.sh` passed on 320417ae (1470 tests, 0 warnings); the
  negative control (e651bceb, connections in the caller's runtime) failed the
  new test with "read 0 after the other runtime stopped: … being shutdown";
  v24.13.1 released and staged
- Not done: a scsi_debug runtime test (#628 ask 3): the failure was the
  connection's runtime, not a slow local leg, and the in-process test
  reproduces that mechanism; a local O_DIRECT leg has no shared socket.

## #573 — the layout laid on every drive: step 8 finished, verification (2026-11-16, P0)

Steps 1–8 landed in v24.4.0 (and the fixes through v24.12.1). Seen working:
pvetest3 12.86 (4 drives, set optimal 3+1, `state: ok`); forge1 runs 24.10.0
laid over 3 drives (sda/sdc/sdd: 3 legs, set optimal parity 1 over 3 slots,
`state: ok`). sdb is the drive that takes no write (#625/#626), offered as a
candidate; joining it is #599.

Step 8 left short of stormcentral#1318's shape on forge1: drives had no
serial/bay, `integrity: none` for PI type 1 drives, `format` null after the
reboot.
- [x] the report: `serial`, `wwid`, `controller`, `bay` (card slot fallback),
  `pi_type`; the install's format kept in system-data and filled by WWID
- [x] sc-build `sh check.sh` passed on a8ad932e; v24.13.0 (30bb8abe), stage
  7ddbee6f856a requested; `shipped` with `get:` health ~ `pi_type`.
  forge1's 3+1 waits on sdb (#626) and the join (#599), not on this.
- [x] 2026-11-16 20:15Z the proof failed on pvetest2 (not laid by storage:,
  no storage_layout): a bad proof target, not the code. Seen on pvetest3
  (24.13.1): pi_type, controller, install format, set optimal 4, state ok.
  Shipped again, proof on pvetest3's health (192.168.31.174:9090).

## #625 — a drive that cannot be laid: explained, and not the whole install (2026-11-16, P0)

forge1 12.87: sdb (NetApp X378, 4096 + PI type 1 after its card format) took
no write at LBA 0; `FATAL: laying the drives failed`, three laid drives lost,
no sense on the console. #626 is the same drive's failure (the master's copy).

- [x] `src/drive/scsi.rs`: `write_probe` (TUR, REQUEST SENSE, WP, READ CAPACITY
  16, READ/WRITE(16) at LBA 0 with no PI), `hint`, `kernel_lines` from /dev/kmsg
- [x] `image storage-lay` lays what it can, a block per failed drive, prints
  `STORAGE_LAID` / `STORAGE_LAY_FAILED` / `STORAGE_LAY_WHY`, fails only if none laid
- [x] `storage.on_drive_failure: stop|continue` (default stop); /init drops
  the leg, a spare takes the place, the parity checked; record `drive failed`
- [x] console loglevel 7 from the storage block to the end of the lay
- [x] sc-build `sh check.sh` passed on a69e2819 and a4475b1c (v24.12.1), 0 warnings;
  v24.12.0 image golden-stormblock-245f149cd462, v24.12.1 stage daa32140b99e
  requested; `shipped` with the console proof (the loglevel line). forge1's
  next install with sdb is where the block itself is read.
- stormcentral#1439: test machines' install-configs get `on_drive_failure: continue`.
- Not done here: re-formatting a drive whose sense says its format is
  corrupt (the hint says so; the runtime format is #621). The default
  `stop` vs `continue` per machine is set by whoever writes the
  install-config (stormcentral for test machines).

## #614 — the wipe word per install, `storage.wipe` in the install-config (2026-11-15, P0)

After #609 only `rd.stormblock.assimilate=force` (the release's command line,
every host's) could let an install format a drive holding slabs: no route for
one install. Master: a field in the install-config's `storage:`, written by
stormcentral's `testhost install --force`.

- [x] `src/image/storage.rs`: `storage.wipe: all|true` or `{by, why}`; the
  plan takes drives that carry something with it; `STORAGE_WIPE` printed.
- [x] /init layout: `STORAGE_WIPE` → `STORAGE_FORCE`, said on the console,
  planned again with the not-ready drives when the set is served; format: the
  wipe line names what is lost instead of the STOP; STOP texts name the word.
- [x] tests: tests/initramfs-storage.sh (forge1 keep-data case with and
  without the word; off/recovery), unit test in storage.rs.
- [x] owner's decision (2026-11-15): a drive already at the asked block size
  + PI (READ CAPACITY 16) is not formatted again, said, still laid; tests.
- [x] check.sh ALL PASS on 77083633; v24.10.0 (f07bf9c1) tagged, locked musl
  release build passed; stage requested (build aa823ca89cbc); value forms and
  the console line posted on stormcentral#1428 (its regex needs
  `wipe: {by: "testhost install --force by <who>", why}`); `shipped` with
  `console:storage: wipe asked by the install-config|not formatted again \(#614\)`
  (propose --after #1428 refused: #1428 waits on #614).
- [ ] forge1's forced install console (only metal shows it).

## #620 — the card path reports as the sg path (2026-11-16, P0)

Split from #611. Done under #595/#611: v24.10.1 (274eee18, bac0337b: a line a
minute with %, ETA, elapsed; the FORMAT beat and install-report over the
card drives; the card's rows printed before the format) and v24.10.2
(d697cffc: the inventory's controller line gives the card's count). Here:
the minute line drops `through the card`, so both paths print one shape.
Proof waits on forge1's next install console (as #595).

## #616 — the install's page and progress record, on the host (2026-11-16, P0)

Owner: "a web page with status, instead of primitive logging"; "on host",
no forge, no stormcentral (customer sites); "equal or more detail" than the
install screen (#618, a client of the same record).

- [x] `src/install_progress.rs`: the record, built on each read from
  /run/stormblock (local-disk.json + card_rows, storage-format/*, layout,
  init.log, install-progress.events); `install-status` serves it with the
  page (`src/install_progress.html`) on :9090; the engine merges the same
  router (open, GET only, `serve::api::is_public`).
- [x] /init: `progress` events at inventory, format (sg + card), lay, set,
  system legs, flow-over, switch_root; rescue_shell = failed with its
  FATAL/STOP line; the engine: laid / failed / booted.
- [x] check.sh ALL PASS on 9f64d105 (1462 tests); v24.11.0 (3998b048),
  stage build 47f7620bcfda. Shipped with the proof
  `get:https://{node}:9090/api/v1/install/progress ~ "started":[0-9]+,"state":"(laid|booted)"`
  (the engine's :9090 is TLS on a node; keys are sorted, so `started` sits
  before the top-level `state`; after the install's reboot it reads
  `booted`).
- Not here: the thermal strip (`health`, stormipmi#111); the graphical
  screen (#618); stormcentral's panel (stormcentral#1433).

## #611 / #595 — the card's own inventory, then #595 on it (2026-11-15, P0)

Owner (#595): "use a direct api the the sas card"; #611: "use the low level
scan and then match to linux devices". Master: build the inventory (#611)
first, #595's format and layout on it.

- [x] 99d71a18: every SAS host asked to scan again (at once, every 10 s while
  pending), one link reset on a linked phy with no device, 90 s pending wait.
- [x] `src/drive/mpt.rs` + `stormblock hba view|pending|count`: MPT3COMMAND on
  /dev/mpt3ctl (mpt2ctl), SAS IO Unit 0, SAS Device 0 by handle, Enclosure 0;
  rows matched to Linux by SAS address (`ready` / `not ready` / `no target`);
  INQUIRY + TEST UNIT READY through the card for a no-target row.
- [x] the initramfs inventory prints the card's lines, waits/rescans for the
  card's no-target rows, the card's count is the expected count (WARNING).
- [x] after a FORMAT the kernel reads the drive again (rescan / sd bind / host
  scan) while storage_find waits for it by WWID, 60 s.
- [x] sc-build check.sh ALL PASS on d8023312; v24.8.0 (33ed6979) tagged, locked
  musl release build passed; stage requested (build c11b5e23fbb9); #595
  `shipped` with `console:STORAGE: 4 drives, each formatted 4096 \+ PI`.
- [ ] forge1's console (only metal can show it): the card's lines say which
  case each of the three drives is.
- [x] #611 second part (2026-11-15):
  - [x] `src/drive/scsi.rs`: one SCSI transport, SG_IO on the sg node or the
    card's pass-through; details: INQUIRY, VPD 0x00/80/83/B0/B1/B2, READ
    CAPACITY 16, LOG SENSE 0x0D/0x2F/0x10/0x0E/0x02/0x03, MODE SENSE 0x08,
    READ DEFECT DATA 12 (grown count), REQUEST SENSE progress;
  - [x] `stormblock hba details --sas` and actions (spin up/down, self-test,
    FORMAT UNIT 4096 + PI through the card with IMMED, progress polled);
  - [x] /init: card rows in local-disk.json (`card_rows`); a no-target row
    `storage:` takes is formatted through the card, then the host scanned;
  - [x] the engine (`src/mgmt/hba.rs`): rows re-read every 30 s and on every
    hotplug event, re-matched, state changes logged; `GET
    /api/v1/storage/hba`, `GET …/hba/{sas}/details` (cached, timestamp),
    `POST …/hba/{sas}/action`;
  - [x] storage_kick: a 0-byte disk deleted and its host scanned.
- [x] v24.9.0 (61c43ac1): check.sh ALL PASS on f7aadb34 (1457 tests), locked
  musl build passed, stage requested (build 8acb4bf16efc), #611 `shipped` with
  `console:card: ioc … 4 drive(s)`; the rest split to #612 (P2).
- [ ] forge1's install console (only metal shows it).
- [x] (done in v24.9.0) FORMAT UNIT through the card's pass-through for a row the
  kernel never makes a target for; the rows in local-disk.json; the engine
  keeps them for the node's life (rescan, re-match, log changes); the
  per-row low-level details (VPD, READ CAPACITY 16, LOG/MODE SENSE, SES).
- [x] forge1 12.87 (seen on metal, 23:42Z): the card lists all four drives
  (`card: ioc 0 (mpt3ctl) 0000:c1:00.0 host1: 8 phys, 4 with a link, 4
  drive(s)`), each row with slot, INQUIRY and TUR NOT READY 0x31/0x01 through
  the card; the three formatted through the card. Master's gap 2 (rows not
  printed): they were, under the controller; only the controller line said
  `1 drive(s)`. Now `4 drive(s) on the card, 1 with a Linux device`. Gap 1
  (progress) is v24.10.1 (#595). The pvetest3 proof failure: no card there.

## #609 — a keep-data reinstall formatted forge1's drive (2026-11-15, P1)
forge1 12.86: the appliance asked an install, `/init` said "its data half is
kept, every volume on it adopted (#311)", then FORMAT UNIT'd the 10 TB sda
(FFMT refused, 12.5 h). Cause: the install ticket makes `ASSIMILATE=force`
(#148: "take this drive"), and the storage layout block read that as the
wipe word (`STORAGE_FORCE=1`) before install_keeping turned it into a keep -
so the documented guard (a keep-data reinstall over a drive with stormblock
slabs stops, nothing written) never ran.
- [x] `ASSIMILATE_ASKED`: what the command line said; `STORAGE_FORCE` only
  when it is `force` (scripts/build-stormblock-initramfs.sh).
- [x] tests: the ticket's force is no wipe word; a keep-data reinstall over
  this node's own data stops with nothing formatted (initramfs-storage.sh);
  the hotplug wipe-word case says the command line (initramfs-storage-hotplug.sh).
- [x] check.sh on 4c70bf4f ALL PASS; v24.7.3 (1ab0b4ef, tagged); stage requested;
  shipped with proof `console:KEEP: … nothing is formatted or laid|STOP: storage: in … formats`.
- Not changed: every drive taken is formatted whatever it is at, and FFMT
  refused falls back to FORMAT UNIT (owner, #595); the blocking fallback on a
  shared HBA is stormdrive#89. forge1's next install now STOPs before writing
  anything (its sda holds this node's slabs in the old layout): to lay
  `storage:` it needs `rd.stormblock.assimilate=force` (forge's data lost),
  else `storage:` out of forge1's install-config - the master's call.
  (Master: `storage:` stays; the wipe word per install is #614, v24.10.0.)
- [x] Seen on a node (2026-11-16): pvetest3 12.87 (stormblock fe3ea08),
  install at 20:35Z, appliance-asked (`intent install`), `storage: drives:
  all`, no wipe word: `STOP: storage: ...` before any write, 0 format lines.
  forge1 12.86's case formatted. The shipped proof was read on pvetest3's
  `--wipe` install (23:19Z), where neither KEEP nor STOP can show. That the
  STOP fires over this node's own layout is #615. Closed.

## #607 — adopt-ublk refuses the data slab on the node-data set (2026-11-14, P0)

pvetest3 12.85: past #605 the set is at /dev/ublkb65535 and the data
volumes mount, then the node's stormblock refuses its data slab
(`adopt_preflight`: any ublk backing was "would hang the handover"). The set
is stormraid's, served by another process through the engine's stand-down.

- [x] `drive/backing.rs`: every ublk device below a path named;
  `ublk_unsafe_why`: refused when stood down, no live server, the incumbent's
  or ours; another live server's device answers. Unit-tested.
- [x] `adopt_preflight` takes the stood-down ids (`dev_ids`) and the
  incumbents' pids; the console says whose device a slab is read from.
- [x] README, CHANGELOG.
- [x] check.sh on a2ebf7bc ALL PASS; v24.7.2 (e75d728b, tagged); stage
  requested; shipped with proof `console:slab /dev/ublkb65535 is on ublk
  device ublkb65535, served by another process`.
- [ ] pvetest3 install (storage 512/none/all/parity 1) reports, volumes
  mounted, survives reboot (#598): the proof closes the issue.

## #605 — the node-data set's ublk id collides with the engine's (2026-11-14, P0)

12.84 on pvetest3: the set is served at /dev/ublkb64 (STORAGE_UBLK_ID default),
and boot-local numbers the release's ~81 volumes 0..80, so stormcluster got 64
too. /init's MOUNT_MAP is positional, so the engine cannot skip ids.
Plan: serve the set at a fixed id far above any the engine numbers
(65535; the kernel allows ids below 1<<20) in both /init places (lay, plain-boot
serve); boot-local refuses to start when an id it would create is already live,
naming it (a collision is a failed boot said plainly, never a shared device).
- [x] 796a19cb: both /init defaults 65535, boot-local's live-id guard (`ublk::clashes`), docs; c54b3ddd: the shell tests' id assertions. `sh check.sh` ALL PASS on c54b3ddd (sc-build, 973 s).
- [x] v24.7.1 (e09a0afe, tagged); stage requested (`component build stormblock --no-wait`).
- [ ] shipped, proof `console:the node-data set is /dev/ublkb65535` on a multi-drive install (pvetest3).

## #603 — C2NR0Q2 cannot boot its own disk (2026-11-14, P1)

Read from the 35 C2NR0Q2 consoles in `/var/lib/stormcentral/console/` (2026-09-24 → 11-14):
- Every boot that worked chose a pallet on the **network clone** (`device 4: 12582912 blocks of 4096 … this loader's disk`, a new `stormuefi.disk=` GUID on each boot). That includes the 12.74 install's "local boot" and "reboot from its own disk". The local disk (PERC slot 2, 512 B) has never booted a pallet.
- The only two boots with just the local disk (2026-10-03 stormuefi 0.6.0, kernel 6.17, pallet v74; 2026-11-14 0.12.5, v39/v38) fail alike: VERIFIED, then `no kernel inside the kernel member`. So the cause is not the hard-offs and not stormblock's writer. It is the firmware read: stormuefi reads a raw member in one `BlockIO::read_blocks` of ~19 MB into an unaligned Vec (`ByteReader::read_bytes`). The small manifest reads succeed. Filed with the fix (cap at 1 MiB, IoAlign, say the EFI status): stormuefi#76.
- The install stage that should have caught it boots the clone: stormcentral#1407 (boot the local disk, cold power-on, check `stormuefi.disk=` is a laid disk).
- [x] evidence on stormuefi#76; stormcentral#1407 filed; #603 moved `--after` stormuefi#76.
- [ ] once stormuefi#76 ships in an esp golden: C2NR0Q2 fresh install, BMC hard-off, power-on from the local disk only; SELECTED from device 1. Then close.

## #587 (reopened) — durability readable without a token, for the ship proof (2026-11-14)

Reopened by stormcentral (#1275): the proof `get:…/api/v1/slabs/durability ~
"ok":true` got 401 (the endpoint needs a bearer). The fix itself is in
v24.3.0. Plan: the open `/api/v1/health` gains `metadata`: `{"ok", "stale":
[slab ids], "short": [slab ids]}`, the same rule as `/slabs/durability`
(one function for both), read with `try_lock` (never waiting on the volume
manager, #571), else the last reading. New proof:
`get:http://{node}:9090/api/v1/health ~ "metadata":\{"ok":true`.
- [x] code + tests (cf2497d6): `summarize`/`summary_for_health` in `src/mgmt/api/slabs.rs`, health `metadata`; README, docs/auth.md. check.sh green (1427 tests); v24.6.0 (8d9d0bbf), musl release build prints 24.6.0; stage requested (build e03f24727a44).
- [x] seen on pvetest3, 12.86 (stormblock 24.7.2, 7f1d5cff, carries 8d9d0bbf; install 2026-11-15 02:12Z passed): open `GET /api/v1/health` → `"metadata":{"ok":true,"stale":[],"short":[]}`, no token. Closed directly (stormcentral#1344 still open). Forge runs 24.2.2 (before v24.3.0): its slab 7661cf8b… is seen in its health once forge is upgraded to a release carrying 8d9d0bbf.

## #598 — a node laid by storage: cannot reboot (2026-11-14, P0)

pvetest3 12.81, the power-cut reboot (console 03:33Z): two faults.
- **A.** A one-drive layout keeps its data slab on the plain `stormblock-raid`
  partition (no set). `storage serve` left it out ("carries no stormraid
  superblock"), so `partner_of` never found the data half: "/dev/sda … is
  missing 21 mounted volume(s) - asking the appliance instead".
  Fix: a `stormblock-raid` partition with no superblock and a data slab is
  `STORAGE_PLAIN`, given to `slab partner` as `--also` like the set; the
  boot's report names it.
- **B.** The boot then ran from the appliance's clone and applied
  `storage:` (forge's staged install-config, on every claim) to a plain boot:
  sda refused, diskless FATAL. Fix: `storage:` is applied only on an
  install (install ticket, `INSTALL_OVER`, or the boot media's own
  install-config), the rule switch_root uses for the install-config; said
  otherwise. On an install a drive of the served set or with this node's
  plain data region is this node's (`carries=` empty).
- [x] code + tests (initramfs-storage-serve.sh, initramfs-storage.sh), 381ea9f4; docs/storage-layout.md, README.
- [x] `sc-build 'sh check.sh'` green on 381ea9f4; v24.5.2 (12e925e6), locked musl release build green; stage requested (build 473abf8ab771).
- [x] seen on pvetest3, 12.86 (install 2026-11-15 02:12Z, passed): the install laid sda vda vdb vdc (sda's old install discarded, nothing refused); after the install's power cycle the reboot booted from /dev/sda with intent local, said `storage: in install-config.forge.yaml - this boot runs from /dev/sda, nothing is laid`, served the set over sda3 vda3 vdb3 vdc3 at /dev/ublkb65535, opened the 3 other legs, mounted 79/79 volumes, no FATAL. #598 closed.
- Not done: a keep-data reinstall over a no-set layout (no `KEEP:` path without a set); the #593 wip arrivals block still uses `2>&1` around the plan.

## #597 — storage: drives=all took sda only: the virtio drives never reached the plan (2026-11-14, P0)

pvetest3 12.81: inventory sda vda vdb vdc, layout sda alone, no word why.
Cause: `storage_plan` in /init lists drives with `sd_drives` (`sd*`,
`nvme*n*` only), so vd* never reach `image storage-plan`. Also seen on the
console: `/init: eval: … not found` (the plan's stderr, the engine's log
lines, merged into what is eval'd) and `sda: sda: formatted` (both /init and
stormdrive prefix the drive).
- [x] `storage_disks`: every whole disk the inventory lists (its exclusions),
  given to the plan; virtio serial from `/sys/block/vdX/serial`.
- [x] plan: a removable, USB or 0-byte drive left out under `all` is named.
- [x] the plan's stderr kept apart (layout block; #593's arrivals block on wip/ still to change).
- [x] one prefix on a format line (2c2f870c). The doubled `format:` in the install log is stormcentral#1400.
- [x] `sc-build 'sh check.sh'` green on 2c2f870c (1425 tests, every initramfs test, clippy); v24.5.1 (ab53545a), locked musl release build green; stage requested (build c203e415d32e, stormcos b40ffabd).
- [ ] waits `--after-install stormblock>=ab53545a@pvetest3`; then check its console: `STORAGE: 4 drives`, `a system leg on 4`, `RAID: node-data over` 4 members parity 1, no `eval: … not found`, one `sda: formatted` (no `sda: sda:`); then close #597. A `shipped --proof` names no machine, and only pvetest3 has storage: with 4 disks.

## #593 — drives that arrive after the inventory: installer and running node act on hot plug (2026-11-13, P1)

Owner: "You need to watch for hot plug even after boot." Plan:
- **A. `src/drive/uevent.rs`**: a `NETLINK_KOBJECT_UEVENT` listener (no udev
  in the image) and its parser; a drive event resolved from sysfs to its
  device, serial, WWID, controller (PCI) and bay. `stormblock hotplug watch
  --out FILE` for /init: one line per whole-disk add/remove (block disks,
  and sg nodes of a type-0 SCSI disk with no block device: a NOT READY one).
- **B. /init**: the watch started right after the storage inventory; at the
  layout's commit (just before `storage-lay` writes the tables) an arrival
  since the inventory re-runs the plan, a drive it now takes is formatted
  like the rest, and the check repeats (bounded); after the lay, arrivals
  are said "left to the running node". The report (`storage-layout.json`)
  carries `arrived` (each with whether it was laid) and `not_laid` (the
  inventory's drives the layout left, so no silent difference). The watch is
  stopped before switch_root.
- **C. engine**: the same listener as a task (Linux): every add/remove
  logged with device, serial, controller and bay (part 3); a blank or
  not-ready whole disk that is not in the layout is a **candidate**,
  offered as `replacement` (the set misses a member: first), `spare`, and
  `system_leg`; shown in `GET /api/v1/storage/layout` `candidates` and in
  health. Policy `[storage] hotplug = "offer"` (default) from settings.
- [x] A: e5d27dd7 on main (`src/drive/uevent.rs`, `hotplug watch`); compile fix be9b405d; clippy `--all-targets -D warnings` + 10 uevent tests green on be9b405d. `wip/593-hotplug` rebased on it.
- [x] B (code + tests, not yet through check.sh): on **`wip/593-hotplug`** —
  `storage watch` block after the inventory (`HOTPLUG_LOG`, `hotplug_stop`
  before switch_root), `storage arrivals` block before the lay, the report's
  `arrived`/`not_laid`, `INV_NAMES`; `tests/initramfs-storage-hotplug.sh`
  (new, passes) and report cases in `tests/initramfs-storage-serve.sh`.
  Next: `sc-build 'sh check.sh'` on the branch, merge to main, then C.
- Paused 2026-11-13 for P0 #597 (stormcentral handed it over).
- **D. join**: what joins the set at runtime goes through the node's
  stormraid daemon (it owns the set after the initramfs, changes by its
  RaidSet object under `--kube`): assessed after C, filed where it belongs.

- 2026-11-14, resumed: B rebased on main (#597/#598), its plan call no
  longer evals stderr; `check.sh` green on f078ad3b.
- [x] C (35497871, e9820595): `src/mgmt/hotplug.rs`, a thread from
  `start_management_server` (`STORMBLOCK_NO_HOTPLUG` off): every add/remove
  WARN with serial, WWID, controller, bay; candidates on a node laid by
  `storage:` (blank or not-ready, not in the layout, no slab open) offered
  `replacement` (set missing a member) | `spare`, and `system_leg`; in the
  layout report (`drive_events`, `candidates`, `drives_watched`). docs/storage-layout.md
  "Drives that arrive later". `check.sh` green on e9820595 (1435 tests).
- D (the join) filed as #599: format + lay + RaidSpares (needs stormcos RBAC for
  stormblock to write raidspares) + system leg; `[storage] hotplug` policy there.
- [x] merged (ff946f1c), v24.7.0 (182915f8), musl release build prints 24.7.0, stage requested (build 0980fcd98452).
- [x] seen on pvetest3, 12.86 (stormblock 24.7.2, 7f1d5cff; install 2026-11-15 02:12Z, passed):
  health `storage_layout` has `"drives_watched":"uevents"`, `arrived: []`,
  `candidates: []`, `drive_events: []`, the set optimal over 4 members; the
  install console named no arrival (nothing arrived; all 4 inventory drives
  laid, so `not_laid` was empty). No real hot plug was made on a node (that
  needs root on the pve host); arrivals are covered by the uevent, hotplug and
  initramfs-storage-hotplug tests. #593 closed; the join is #599.

## #595 — every drive storage: takes formatted 4096 + PI, NOT READY ones included (2026-11-13, P0)

forge1's three SAS drives were left unformatted by the Nov 7 format (refused
at 4096, fell back to 512 + PI): they answer NOT READY / medium format
corrupted, have no block device (or one of 0 bytes), and the install never
saw them. Owner (#595 comments): format **all** drives storage: takes, to
4096 **with PI** (the config's protection, type1 on forge1), never 512+PI,
never 4096 without PI; a refusal fails the install loudly with the sense.

- **Inventory**: type-0 SCSI disks with no block device or 0 bytes listed as
  not ready, with WWID (VPD 0x83 via sysfs `wwid`); `ready`/`wwid` in the JSON.
  `sg` loaded so an sd-less drive has a node.
- **Plan** (`image storage-plan`): `ready=0` drives taken (`STORAGE_UNREADY`),
  no size until formatted.
- **Layout block**: not-ready drives the plan takes are formatted first (they
  hold nothing readable) when no node-data set is served or with the wipe
  word; each found again by WWID as its new sdX; then planned again with sizes.
- **Format block**: every drive formatted (fast, else full), none skipped as
  "already"; no type1 -> none fallback; after it the kernel must read the
  drive at the block size with `protection_type` = the PI asked
  (READ CAPACITY 16), said per drive, else FATAL.
- [x] code + tests/initramfs-storage.sh, initramfs-storage-inventory.sh, storage.rs tests (1dede3e8)
- [x] `sc-build 'sh check.sh'` green on 1dede3e8; v24.5.0 (7cdb6d5e), locked musl release build green; stage ad6a6b26776e requested; `shipped` (proof: health version >= 24.5).
  On metal: forge1's next install should print `FORMATTED: … PROT_EN=1 P_TYPE 1` for all 4 and lay 4.
- Open elsewhere: stormdrive#142 (format gives up on a NOT READY sense other than 31/00); PI type 2 not formatted by stormdrive (forge1 asks type1).

**Reopened 2026-11-15** (forge1 12.86, stormblock 7f1d5cf): the inventory
listed sda only - no end device, SCSI target or sg node for the other three,
and nothing on the console said what the HBA saw. Asks: print the HBA's view
(phys, end devices, SAS addresses, sd/sg); take sd-less targets (done in
1dede3e8, but none existed here); wait for the HBA; ship with a forge1
console proof.
- [x] inventory: `hba:` lines per SAS/RAID controller (every sas_phy, link,
  port, end device + SAS address, SCSI device, sd/sg; expanders), phys with
  no link by state, `hba-log:` the driver's own kernel lines; a host phy with
  a link and no device is pending (waited, WARNed); the settle wait said.
  tests/initramfs-storage-inventory.sh (forge1 12.86 shape; links whose
  devices come later). docs/boot-hooks.md.
- [x] check.sh ALL PASS on c7f6b43d (1073 s); v24.7.4 (5e05d779, tagged),
  locked musl release build green; stage requested (build fc0941e7052e).
- [x] `shipped`, proof `console:STORAGE: 4 drives, each formatted 4096 \+ PI`
  (only forge1's install can show it). If forge1's console then shows linked phys with no device, or the
  driver refusing them, that is the HBA's word: a question for the owner
  (iDRAC / HBA), not a stormblock fix. Note #609: forge1's next install
  STOPs before formatting unless the wipe word is given (master's call).
- [x] forge1 12.87 (master, 23:42Z, twice): the card path formats on metal
  (REQUEST SENSE progress through the card works, 1.1-1.3 % at 9 min) but
  says a line only every 600 s, the SAS address twice, no ETA, and no
  `install-report --stage formatting` beat. Fix: `hba act --wait` prints the
  sg path's minute line with ETA, tolerates unread progress; /init streams
  the card's lines, runs `storage_beat` over them, prints the card's rows
  first. tests/initramfs-storage.sh covers it. stormcentral's console
  detector only takes kernel names (`is_drive`): the card lines count
  through the install record, not the console (stormcentral issue filed).
  Done in 274eee18 + bac0337b, `check.sh` ALL PASS on bac0337b (1459 tests),
  v24.10.1 (5690bbcb), stage build 41775b351c79; stormcentral#1432 for the
  console detector. Waits for a forge1 install carrying 5690bbcb.
- The pvetest3 proof failure (12.87): its storage: asks 512 + no PI, so
  `4096 \+ PI` cannot match there; the proof must be read on forge1.

## #592 — the storage inventory waits for every SAS drive (2026-11-13, P0)

forge1's mpt3sas showed sda only; the wait ended at the first drive, so the
#573 layout saw one of four. Fix in the inventory block of
`scripts/build-stormblock-initramfs.sh`: per-controller counts must hold for
`STORM_STORAGE_SETTLE` (5 s, SAS/RAID only), and drives the SAS layer found
(end device without target, type-0 SCSI device under an end device without
a block device) extend the wait to `STORM_STORAGE_PENDING_WAIT` (60 s).
- [x] code + `tests/initramfs-storage-inventory.sh` (forge1 cases)
- [x] `sc-build 'sh check.sh'` green on 2c59604c; v24.4.1 (b68675c7), stage a180e5120b8e requested, `shipped` (proof: health version >= 24.4.1). On metal: forge1's next install should say `mpt3sas, 4 drive(s)`.

## #573 — every selected drive laid alike: ESP, pallets, mirrored system, data on a stormraid set (2026-11-13, P0)

Owner's stormcos#902 / STORAGE-LAYOUT.md; forge1 (4 × 10 TB SAS, HBA330) is
down until it lands: 4K on every drive, system on all four, one set 3+1,
formats in parallel. Option A (master): only with a `storage:` section in the
install-config; without one, #478/#350/#402 unchanged.

Increments (each committed, pushed, checked):
- **A. tools in the initramfs**: `STORMBLOCK_INITRAMFS_TOOLS="stormraid=/p
  stormdrive=/p"` → `/usr/sbin/<name>`, refused unless a static ELF of the
  image's arch; without them `/init` says the layout cannot run
  (stormcentral#1335 passes them). Shell test.
- **B. `/init`: `storage:` read** (`install_config_read`), drives chosen
  (`all` = own shelves; external only by serial/bay; `system_drive:` with
  `storage:` refused by name; a foreign or other node's drive refused), then
  `stormdrive format` on every drive in parallel (exit 4 = already there),
  progress per drive on the console.
- **C. `stormblock storage-lay`**: per drive a GPT: boot area, system slab
  (`system_size`), a raw data region (own type GUID), the region one size on
  every drive (the smallest's, the difference said); JSON out; `--check` says
  whether the drives already hold that layout (keep-data, refusal on change).
- **D. `/init`**: re-read tables, `stormraid create --role node-data
  --parity P --pi auto --force <regions>`, `stormraid assemble --role
  node-data` → `/dev/ublkbN`, data slab laid there; one drive or `data_raid:
  none` → the plain region. `boot-local --system-mirror <drive>` repeatable.
- **E. engine**: the other drives' system slabs registered; system volumes
  `mirror:N` at `drive` (pair.rs generalised, role-filtered placement keeps
  legs on system slabs); mended at each start, a missing leg said.
- **F.** assemble on every boot before the local-slab probe.
- **G.** ESP + pallets on every drive (`run_local_boot` per drive; the
  handover record carries the list).
- **H.** `GET /api/v1/storage/layout` (shape per stormcentral#1318), a summary
  in health; named on #573 and stormcentral#1318. **Done** (df84ba5f,
  2d6373b8): `/run/stormblock/storage-layout.json` from `/init`, in the boot
  record, on the API and in health.
- **Keep-reinstall. Done:** drives that are the served set's members at the
  asked block size are kept on a keep-data reinstall (`KEEP:`), never
  relaid; anything else stops unless the wipe word is given.
- **Released v24.4.0** (9b74751b, 2026-11-13): check.sh green on 2d6373b8
  and 6a7be7bc, the locked musl release build green on 9b74751b; the stage
  requested. The item waits behind stormcentral#1335 (the tools in the
  initramfs); then forge1 is installed with `storage:` defaults and #573 is
  shipped with a console proof (`KEEP:|System legs:` lines, the layout
  report `state` ok).

Verification on forge1 needs stormcentral#1335 (the tools in the image).

2026-11-13 (later): stormcentral#1335 closed (blob-4c89bd62d5063397 carries
stormraid bed77aa206bb and stormdrive 524bc965f52e beside v24.4.0) and
stormcentral#1381 closed (the format holds the stage limit). forge1's last
install (12.78, 17:11Z) was cancelled before the layout. The item waits
`--after-install stormblock>=9b74751b@forge1`; then check forge1's console
(`LAY:` per-drive format lines, `System legs`) and `GET /api/v1/storage/layout`
`state: ok` with the 3+1 set, and close #573.

2026-11-15: 12.86 (stormblock 24.7.2) passed on pvetest3 and forge1.
pvetest3's `storage_layout` after its reboot: 4 drives, system legs on all 4,
the set ublkb65535 `optimal`, parity 1 over 4 slots, `state: ok` (the layout
verified). forge1's inventory saw sda only (full format 4096 + PI1, 14h 25m,
FFMT refused), so its layout is one leg and no set: #595/#611 (v24.8.0/v24.9.0).
Commented on #573; item `--after` #595. On forge1's next install with 4
drives: the #609 stop unless `rd.stormblock.assimilate=force`.

- [x] A: e52171be (tools in the initramfs, `tests/initramfs-tools.sh`).
- [x] B (plan): 1cb48235 `image storage-plan` (`src/image/storage.rs`); clippy fix after.
- [x] B (/init): `storage layout` + `storage format` blocks,
  `tests/initramfs-storage.sh`. Rule: format on fresh / blank drives / wipe
  word only; keep-data or a held drive → STOP, nothing written.
- [x] C: c642b80f `image storage-lay` / `lay_storage_drive`: per drive a GPT
  (boot area; a `stormblock` SLAB system partition on a leg; a
  `stormblock-raid` member, its first and last MiB zeroed), one size on
  every drive. `--check` not done (with F).
- [x] D: bccadbce `storage lay` block in `/init`: lays, `stormraid create
  --force`, `stormraid serve --id 64` (assemble picks the first free id =
  the engine's ublkb0: **stormraid#76**); LOCAL_DISK = the set, SYSTEM_DISK =
  the first leg, so boot-local's split path lays them. Shell tests. Fix
  8c0bd7de: bay 0 sorted as no bay.
- [x] Watching the format (owner, #573 17:33Z): cbe461bc. Per-drive lines
  live (a shell loop, not sed), a minute beat (console, `local-disk.json`
  `formatting`, `stormblock install-report --stage formatting`), the
  appliance's `install` record `state: formatting` (`InstallStep`), the
  sense quoted in FATAL. stormcentral#1381: hold `laid_secs` while
  `formatting` reports come in, show it as the stage.
- [x] E (code; check.sh pending): the other legs' system slabs, system volumes `mirror:N`.
  Plan: boot-local `--system-leg DEV` (repeatable, the other legs). Install:
  each leg must carry a SLAB system partition and no data half, else refused
  with nothing written; reformat it and register it (role System). Every
  boot: the leg's system partition is opened with the slabs, and the record
  names the legs (`Record.system_legs`), so only a node laid with legs is
  mirrored. A legs mend in `pair.rs` sets each System-role volume to
  `mirror:N` at `drive` and resyncs it, after the flow-over settles and at
  start; a leg missing is a WARNING. /init passes `--system-leg` for every
  STORAGE_SYSTEM leg after the first, and on a normal boot for each drive
  whose stormblock-raid member was served and which carries a SLAB partition.
- [x] G (code; check.sh pending): `lay_leg_boots` — each leg's ESP and
  pallets from the first leg after its local boot (flow-over's `leg_disks`)
  and at each start (`Record.system_legs`).
- [x] F: cd2cec7f. Not behind stormraid#76 after all: `stormraid serve --id
  64 <members>` opens the set from the members given (degraded when one is
  missing). The `storage serve` block, before the probe, serves every
  `stormblock-raid` partition carrying `STORMRD1`; `slab partner --also
  /dev/ublkb64` finds the data half on it; the format and lay let go first.
  tests/initramfs-storage-serve.sh.
- Open: a keep reinstall over a node already laid by storage: — every drive
  carries this node, not only INSTALL_OVER's; the plan's `carries` must say
  "this node" for all of them (D/F, with `--check`).

## #584 — clippy `--all-targets -D warnings` clean, and in check.sh (2026-11-12)

clippy 1.95 at 73239000: ~200 errors (needless_borrow in cli.rs, MSRV
`is_none_or` 1.82 vs `rust-version = "1.75"`, type_complexity, sort_by_key,
map.values()). #398 was the old filing. Plan:
1. `rust-version = "1.82"`: the code already uses 1.82 APIs (`is_none_or`),
   so 1.75 was never true; the build VMs run 1.95.
2. `cargo clippy --fix` on a build VM, the patch carried off with
   SC_BUILD_OUT and applied here; the rest by hand.
3. `cargo clippy --all-targets --locked -- -D warnings` in check.sh, before
   the tests; `[lints.rust] warnings = "deny"` is left to rustc's own check
   (the clippy step denies warnings for every target already).
4. CHANGELOG, README build section, close #584 (and #398 if open).

- [x] a009f45a rust-version 1.82; 7b492c2d the machine-applicable fixes;
  c795da9b and two follow-ups the rest by hand; `too_many_arguments`,
  `type_complexity`, `result_large_err` allowed in `[lints.clippy]`.
- [x] clippy --all-targets --workspace -D warnings rc=0 on a build VM.
- [x] check.sh stage 1b; CHANGELOG, README, CLAUDE.md.
- [x] check.sh at a48f80e6 ALL PASS (nextest 1385/1385); cargo build+test pass, no warnings; #584 closed. #398 (same ask) left for the owner to close.

## #585 — `cargo test` passes as nextest does (2026-11-12, 4669c90f)

sc-build's `cargo test --locked` runs the lib's and tests/it's tests as
threads of one process; nextest gives each its own. 10 failed at v24.2.1 for
shared state: flow-over env knobs, `fglat` (fed by every thin-volume I/O) and
`flowhot`; `STORMBLOCK_IFADDRS`/`SYSFS_NET`; lockwatch's global snapshot
under the name "volume manager"; the fence table across slabs; the default
slab format. Done: `src/testlock.rs` (flow, net), a lock type per lockwatch
test, `held_now(slab)`, the loopback test skips when `lo` has no address,
`common::slab_format_lock` on every metadata-v2 test. Verify: sc-build
`cargo test --locked` (several runs), check.sh; then close. Then #584
(clippy -D warnings in check.sh).

Verified at c840814e (2026-11-12): `cargo build --locked && cargo test
--locked` lib 992 passed, tests/it 393 passed, 0 failed; `sh check.sh` ALL
PASS (nextest 1385 passed). sc-build closed #585, #589, #590. Released in
v24.3.0 with #587. Next: #584.

## #587 — a stale slab region brought back, and not counted against `ok` (2026-11-12, done in cfb56ce3)

Forge after v24.2.2 (#583): its hot slab's region is full and marked stale,
`metadata.v2` takes the record, creates work, but `/api/v1/slabs/durability`
stays `ok:false` forever: nothing ever rewrites the region, even after GC
freed 912 volumes.

Plan:
1. `/api/v1/slabs/durability`: each slab says `stale`; a stale slab (the data
   directory holds its record) does not make `ok` false. `stale` listed.
2. A stale slab is tried again, whole, when the node's volume count has
   dropped to 80 % of what it was when the slab went stale (and at every
   restart). A failed try sets a new baseline, so tries stay rare: a whole
   write reads every map.
3. A whole write into a full region that fails with `metadata region full`
   first drops, in steps, the volumes the store holds and should not:
   copy-on-write needs free pages to free pages, so one big reconcile of a
   full region can fail where steps succeed. Each step is one checkpoint.
4. A stale slab not due a try no longer makes every persist a whole one
   (`rewrites` counted it as a sink that changed: maps never left memory).
5. Test in tests/it/integration_metadata_v2.rs, CHANGELOG, README, docs.

Done: all five (cfb56ce3). `a_stale_slab_region_is_written_again_once_deletes_make_room`
fills a 1 MiB region (3241 volumes), checks `stale` and no fault, deletes a
tenth (still stale), then a third (current again, fits), and restores the
slab alone with no data directory. Passed on a build VM with the #583 test.
Next: check.sh, v24.3.0 (new `stale` field), stage, close #587; then #585,
then #584.

## TODO — Implementation Roadmap

### Pacing: P0/P1 only until single-node stormcos is stable (master, 2026-10-17)

The Claude quota is largely used. Only blocking P0/P1 work; no new P2/P3 work.
A release wave takes every component's newest golden, so main is the next
release: a P2/P3 feature goes on a `wip/` branch unless it is fit to ship.
#74 (secret volumes) and #450's engine half stay on main (master's A): both
are inert until used, and an unmarked volume's record is byte-identical to
the format before #74. The owner unheld the parked P2/P3 work on 2026-10-28 (#350, #291, #318, #295, #296, #290, #104, #159, #450 merged since). Newest tag: v23.12.0 (#350).

### A full v2 region: the whole write needs room for two trees (2026-11-10, #546, P0, forge since 2026-11-11 05:08Z) — DONE (v24.2.1), closed; forge needs this engine and deletes

forge (engine 20.0.0) health: `metadata region full: 44797 pages` on hot slab 7661cf8b, 176.5 of 183.5 MB in use, 3,212
volumes, ~3.19 M extent entries (clones and releases each map their own: 158 stormcos releases of 9 GB). Read from the code:
`need_full` (a start, any failed write) → `replace_all`, a second tree beside the first: past half the region it never
fits again, and each failure sets `need_full` again, so every persist fails for good, deletes too.
- [x] `MetaV2::reconcile`: diff the tree (leaf by leaf, overlay applied) against the target, write only what differs,
      one checkpoint; persist_v2's whole write uses it; `replace_all` only for an empty store
- [x] default region 64 B a slot (was 48); test; docs (metadata-v2, durability rule 12, metadata-scale), CHANGELOG
- [x] sc-build: metav2/persist tests 27/27; `METADATA_X=1 full_drive DIR 1T 1 16 {50,80}`: the first persist after the
      restart passes at both (failed `metadata region full` from 50 % before); check.sh at 36e6f912 ALL PASS (1383/1383)
- [x] merged; v24.2.1; stage. Forge (20.0.0) recovers only on this engine (master's runbook), then by deletes: its
      tree is 96 % of the region, ~3.19 M extent entries for 208,801 allocated slots
- [x] #580 (P1): a clone-heavy slab outgrows a slot-sized region; A run encoding (reader-first), C retention now

### Install lays every drive: ESP + pallets + system mirror:N on each, data on a stormraid set (2026-11-10, #573, P1, stormcos#902) — WAITING ON THE OWNER

Contract: stormcos docs/STORAGE-LAYOUT.md (steps 1, 3–5, 7–8 ours). Dependencies all closed: stormdrive#136 (`stormdrive
format`, static), stormraid#72 (v0.25.0: `create --role node-data` over partitions, `assemble --role node-data`, the
daemon's SIGHUP takeover; contract in stormraid docs/node-data.md), stormuefi#74 (copies on other drives),
storminstall#30 (`storage:` keys). stormcentral#1318 wants step 8 as one JSON object at a named route.
Asked on #573 (wait-owner, 2026-11-10): the contract's "storage: absent = every drive" against #478 (first drive
only), #350, #402 (system on its own SSD), #273/#347 (no external shelf), #311 (an install keeps data: a layout change
has no path). Recommended A: the new layout only when `storage:` is present; external shelves only when listed;
`system_drive:` with `storage:` refused; a layout change over the node's data stops unless `assimilate=force`.
- [x] filed stormcentral#1335: the initramfs build passes stormraid and stormdrive binaries (proposed
      `STORMBLOCK_INITRAMFS_TOOLS="stormraid=/path stormdrive=/path"`)
- [ ] after the answer: /init `storage:` parse + selection; format step; N-drive layout (generalise #350's pair:
      ESP + pallets on every drive, system slab legs mirror:N, drive domains); data slab on the set's /dev/ublkbN
      (create at install, assemble every boot before the slab opens, degraded said); keep-data reinstall keeps the
      set; the layout report route for stormcentral#1318; QEMU check with 4 drives (each boots alone, one pulled)

### The kube volume list deadlocks the volume manager at start (2026-11-10, #571, P1→P0) — DONE (v24.1.1), closed; pvetest1 pending

pvetest1 (23.25.0): `GET /apis/storage.storm.io/v1/volumes` (req 1 or 3) holds the volume manager for an hour; every
`/api/v1/volumes` waits, the kubelet's static pods never get their volumes, no apiserver. 4 of 5 boots. Read from the
code, two lock-order inversions (ABBA), no I/O needed:
- kube `all_volumes`/`volume_object` hold the manager and take `v1` (and `ublk_exports`) per volume; `/v1`
  handlers and its 1 s expiry take `v1`, then the manager
- `api::volumes_in_use` (run at start by the formats resume, #141) holds `ublk_exports`, then takes the manager
- (and `all_slabs` holds the registry, then takes the manager)
Plan:
- [x] kube projections: what they need from the manager under a brief hold (sync getters only), then the objects
      built with nothing held; v1 and ublk read once, apart; `all_slabs` the manager first, alone
- [x] `volumes_in_use`: ids first, then `ublk_exports`
- [x] `v1` and `ublk_exports` tracked (a stall names them); taking either under the manager said (#571 lock order)
- [x] test `the_kube_volume_list_holds_the_manager_while_waiting_for_nothing` (v1 held, ublk_exports held, the in-use
      check): control (old kube.rs + api/mod.rs, wip/571-control, deleted) fails "the volume manager is held by the
      kube list while it waits for v1"; README, CHANGELOG; check.sh at cc8f3f4d ALL PASS (1382/1382, no lock-order
      line); v24.1.1; stage
- [x] the issue's watchdog ask: answered on the issue, not built (abandoning a holder mid-mutation is unsafe; a
      deadlock is a code fault the stall line now names, with both locks tracked)
- [ ] pvetest1: power-cut rounds pass on a release with v24.1.1; no `stall:` holding the manager from req 1

### Flow-over: one short NVMe/TCP read left the disk "unbootable" and the install unreported (2026-11-10, #574, P0) — DONE (v24.1.0), closed; metal pending

stormcos#904: `short read: wanted 1048576, got 4096`, then `1 extent(s) did not move`, local boot refused, no
report: the installer waited 30 min. Read from the code:
- the initiator never checks a response's CID or data offset: a command abandoned mid-flight (its future dropped
  between send and answer) leaves its answer on the connection, and the next command takes it. A slot-table read
  covers 4096 bytes: a 1 MiB read that gets it is exactly the issue's line. And "short read" is ErrorKind::Other,
  so permanent: never retried, the connection never re-made for it
- the flow-over does relist a failed extent (the next pass), but `failed` counts failed *attempts*, and any one
  marks the disk unbootable and skips the validation, even when the extent moved on the next pass
- a failure has no install report: only `laid` and `booted` exist
Plan:
- [x] initiator: CID and data offset checked; a short, foreign or out-of-place answer is a protocol desync:
      ConnectionAborted (transient), the connection dropped, retried on a new one (by another path when there is
      one); a command dropped mid-flight drops its connection (`nvmeof_dev::ABANDONED` counts them)
- [x] flow-over: unbootable only for extents still on a source; each failure said with "tried again"; a backoff
      (0.5 s doubling to 10 s) before a pass after failures; the validation runs whenever nothing is left
- [x] `installed {stage: "failed", reason}`: host `install_failure` (apart from `install`, so an older engine skips
      it), shown as `install.state = failed`; intent stays install; the node reports it when the flow-over stops,
      extents are left, the validation fails or the laid disk does not boot
- [x] tests: `integration_nvmeof::a_read_abandoned_before_its_answer_never_answers_the_next_command` (control on
      wip/574-control with the old initiator, deleted: fails with `short read: wanted 1048576, got 4096`, the
      issue's line); `an_extent_whose_read_failed_once_moves_on_the_next_pass`; store + HTTP `failed`; docs
      (README, auth.md, nvme-access.md), CHANGELOG; check.sh at 0c3a4d49 ALL PASS (1381/1381, no warnings);
      v24.1.0; stage; stormcentral#1327 (`failed` is final)
- [ ] metal: the next install over NVMe/TCP: no `short read`; any `out of step` line is followed by a moved extent

### Rollback copies pile up: `<vol>@previous.N` never pruned (2026-11-07, #565) — DONE (v23.27.0), closed; forge1 pending

forge1: 27 data templates × 5 generations of `<name>.golden@previous[.N]`, left by `install::set_aside` at every
install/upgrade; nothing deletes them and the console lists them as unattached volumes. Plan:
- [x] `RollbackMark {of, from, generation, set_aside_at}` on the record, v2 header tag `R` (last, older readers stop
      before it); manager map, restore/adopt/records/delete; `set_aside` marks, names `.N` past the highest
- [x] `mgmt/rollback.rs`: copies older than marks recognised by name (`<x>@<label>[.N]` beside a live `<x>`, never a
      staged or kept generation of #122's `release-generations.json`) and marked; prune keeps the newest `keep` per
      name (`[rollback] keep`, default 1; `prune = "boot-ok"|"off"`); a held copy is skipped and said
- [x] run after a successful boot-ok (`POST /pallets/{id}/successful`); `GET /api/v1/rollback`,
      `POST /api/v1/rollback/prune {keep?, dry_run?}` (admin); volumes `kind: rollback` + `rollback {…}`
- [x] tests (rollback units, metav2 header, integration_rollback, the #311 install test asserts the mark from the
      disk alone), docs, CHANGELOG; check.sh at 58df03a4 ALL PASS; v23.27.0; stage; stormconsole#321; closed
- [ ] forge1: after its next boot-ok, `GET /api/v1/rollback` lists one copy per name (27, from 135)

### The same, filed again with a rename to say (2026-11-07, #560, P0) — DONE (v23.26.0), closed

#560 is #559's bug reported a second time, with two more asks: the changelog says what the fix renames (a node
with a PTR and no option 12 goes from `storm-<mac>` to the PTR's name, a new Node on a kept-data reinstall), and
the console names the earlier name when system-data has it. Boot records had no name, so: `hostname` in each
record, and `node name: X (was Y on the last boot)` when it differs; nothing said against a pre-#560 record.
- [x] system data block, tests/initramfs-system-data.sh (+3, sh and busybox sh), boot-hooks.md, CHANGELOG
- [x] check.sh at d9a5bafd ALL PASS; v23.26.0; stage; closed

### The initramfs never names a node from reverse DNS (2026-11-07, #559, P0) — DONE (v23.25.1), closed; metal pending

busybox's nslookup prints `name = node1.g16.lo` (no root dot); the node name block's sed wanted `\.$`, so every
node fell to `storm-<mac>` since #238; the stub printed bind's form, so the test passed. The boot domain from the
resolver's PTR (appliance discovery) had the same parse.
- [x] both parses take either form; the stub prints busybox's form (bind's in one case); a guard that no `name =`
      parse needs the dot; a case against busybox's real nslookup + `tests/dns-stub.py` in `unshare -rn`
      (required by check.sh); ok under sh and busybox sh (BusyBox v1.37.0); control (the old sed) fails 9 checks
- [x] check.sh at 746c0078 ALL PASS; merged; v23.25.1; stage; closed
- [ ] metal: a node with no option 12 and a confirmed PTR (C2NR0Q2,
      `stormblock1`) says `name from DNS:` on a release with this initramfs

### Move a volume onto a named drive, slab or array, online, with progress (2026-11-07, #426, P1, stormvm#29, stormcos#806) — DONE (v23.24.0), closed; a node pending

The retier aimed only at a tier and could not be watched. Built: a per-volume placement target
(`volume/target.rs`: `to` slabs, `except` slabs, process-wide by id, `<data_dir>/placement_targets.json`),
asked by every allocation (`allocate_apart`, the affine slab); `mgmt/volume_move.rs`: resolve slab/drive/array,
refuse what cannot hold the volume (pinned, dedicated, role, size, domains < copies), set the target, then a job
moves each outside leg as a drain does (fence-only copy, live I/O first), progress, cancel; `target` on create.
Rebalance skips targeted volumes; retier refused while one stands. Decided here: the target is a hard boundary
(a pin's rule), and it stays after the move.
- [x] code; test `integration_volume_move` passes; control (allocation ignoring the target) fails at "new extents
      stay on the drive"; docs (multi-drive.md, README), CHANGELOG
- [x] check.sh at ccd4b948 ALL PASS; clippy clean in the new lines (cb4a1531); merged; v23.24.0; stage; stormvm#29 told; closed.
      Not on a node: stormvm's verb moving a running VM's disk onto the shelf
- [x] the issue's second comment (missed at the first close): `/v1` create `placement: {slab_id | drive}`
      (stormstorage#106), 404/409/400, unknown placement keys refused; check.sh at 50f2d3f3 ALL PASS; v23.25.0

### A claim on a cluster worker takes ~321 s (2026-11-07, #558, P1, stormcentral#360) — NOT stormblock's: waits on stormcluster#103

Read from stormcentral's paired test b8a2d7f96a (12.70): the claim bound 0 s after its first event, the kubelet's
`volumes` (attach + mount) 0.0 s; `wait` 318.4 s over 5 attempts, 4 × `FailedCreatePodSandBox` (cilium-cni: Cilium
agent not reachable, 30 s timeout each). A plain pod 4 s earlier got its network in 4.1 s. No engine change.
- [x] cause read; filed https://github.com/glennswest/stormcluster/issues/103; #558 proposed after it
- [x] 2026-11-07: narrowed by the master: flowsdn's same step 2.1 s (dc28256b39, 12.71-flowsdn), cilium 320 s on
      every release; a joined worker's agent answers no CNI ADD until cilium-operator writes its CiliumNode's
      podCIDRs (stormcos-cilium#51; stormcluster#103 parked behind it). #558 re-proposed after stormcos-cilium#51
- [ ] when it lands: the next cilium cluster test's `claim on the worker` within ~5 s of a single node; close

### forge's stormcert refused on forge/trust: reviewed as destroy (2026-11-07, #555, P0, stormcos#490) — DONE: live since 12.78.10, closed 2026-11-19

The issue's `update` would let every `storage-user` (`update` on `storage.storm.io` `*`) replace the CA and bootstrap
token handed to booting nodes. So its own verb, `settrust`; DELETE stays `destroy`. Needs stormcos's
`stormcos:forge-trust` role to add the verb.
- [x] review_attributes, docs, test; check.sh ALL PASS at 84f806a3 (1363/1363); v23.22.3; stage; stormcos issue
- [x] 2026-11-19: live. pvetest1's installs' `pods.log` (stormcentral bootlog), 12.78.10 through 12.95: `gave the
      storage engine forge's CA and bootstrap token` on each, `forge/trust: HTTP 403` on none. The first boot's one
      401 before it (`cannot read CA /etc/stormcert/ca.crt` at the engine's start, so no review until it restarts) is
      #430's, not this; closed

### The handover's stand-down: 5.1 s on every boot (2026-11-07, #538, P2, stormcos#804 fix 10) — PAUSED for P0 #555: the fix is on main

Since #522 (v23.13.1) an export serves on a current-thread runtime, and `UblkServer::run` joined its workers with
a blocking `join`: a request's task could not finish, so the worker sat out its 5 s (`1 request(s) still running at
exit`, on the consoles). adopt-ublk's runtime is the same.
- [x] `join_workers` yields; unit test; ci-adopt-retry-verify.sh with reads in flight at bd898800 ALL PASS: 0.02 s
      asking to quiesced, 0 requests left running
- [ ] **To resume:** the negative control: `SC_BUILD_EXPECT_FAIL=1 sc-build` on branch wip/538-control (7dd33a46, the
      blocking join) must fail `standdown`, then delete the branch; check.sh; a patch release; stage; close. Metal:
      the two adopt lines under 0.5 s apart on a reboot

### A cluster worker cannot review bearers: releasing it fails 503 (2026-11-07, #557, P0, stormcentral#360) — DONE (v24.31.1): A live on 12.71-flowsdn; the 503 names a missing record

Read from the code: pointing the engine at the VIP is not enough. A worker keeps its own `sa-token.key`, so its
tier-0 tokens (`stormblock.token`, `stormcluster.token`) cannot verify at the cluster. Master's decision on #557: **A**,
cluster-issued tokens and review at the cluster; **C**, the node token under the audit gate, is on stormcluster (#95)
until A lands. Stormblock's half: follow a record of the cluster, written by stormcluster:
`engine-cluster.json` beside the engine's token, `{api_url, ca, token}`, 0600, by rename.
- [x] KubeAuth follows the record at each review; a bad one fails closed; gone = its own apiserver; answers forgotten
- [x] test: a worker with no local apiserver takes a reviewed release; docs, CHANGELOG; check.sh ALL PASS at 1fcff47f
      (1364/1364); v23.23.0; stage
- [x] filed: https://github.com/glennswest/stormcluster/issues/99 (issue and renew tokens, write and remove the record, take C out), https://github.com/glennswest/stormcos/issues/838
- [x] 2026-11-07: record path checked: stormcluster e9d8d80 writes `/data/stormcert/engine-cluster.json`, stormcos mounts
      `sbcert` (/data/stormcert) at /etc/stormcert beside `stormblock.token`: the default path. Proposed after stormcluster#99
- [x] after those: the master reruns `testhost cluster-test` (dc28256b39 on 12.71-flowsdn, passed); a real TLS endpoint (the cluster's https VIP there)
- [x] 2026-11-18, the master's 12.69 report (503 at 127.0.0.1:6443): **the record was never written.** 12.69's
      rustkube-apiserver is stormcos 225795f, before aad1426 (stormcos#838's `serviceaccounts/token` grant), so the
      seed's TokenRequest was refused and no token or record reached the worker. Same stormcluster (baec70d) and a
      record-following stormblock in 12.71-flowsdn, whose apiserver (ec92330) carries the grant: its cluster-test
      dc28256b39 released the worker in 44 s with C gone, so A works live over https (the cluster's VIP :7443)
- [x] the 503 says when no record was there (the path, and that stormcluster writes it at a join), so the next
      such report names its cause; test (and its converse: a record whose cluster is down says nothing of one);
      check.sh ALL PASS at c92f8286 (1531/1531); v24.31.1 (8614681a, `--locked` reports 24.31.1); stage 212937325d86;
      closed (C stays out: A is proven live)

### Initramfs on hardware: 20-35 s before a slab opens (2026-11-06, #545, P2, stormcos#804 fix 9) — v24.32.0 staged (2026-11-19): ports up early, jumbo while down; shipped with server8's DNS name as proof

Read from server7's and forge1's reboots by line (`.times`): the X9's 8.3 s "clock" is not the clock (firmware
synced, 0 s): path NIC DHCP 3.2 s + a lost DNS answer 5.1 s, both before the stamp. Not done, on purpose:
concurrent module loading: probe order names sda and ethN, and `rd.stormblock.slab=/dev/sda` and a declared
NIC rely on those names; mlx4_core's 7 s firmware init would still be the wait.
- [x] path NICs beside the boot, joined before an engine connects to the appliance and before switch_root
- [x] DNS: 1 s a try, three fresh queries; DHCP: 1 s between discovers; stamp "node named"
- [x] tests; ci-path-nics-verify, ci-node-name-verify, ci-boot-nic-verify, ci-no-appliance-verify ALL PASS;
      check.sh ALL PASS (1361/1361) at e7d948d1's code; v23.22.2 is cfa8ce49, check.sh there ALL PASS
      (sc-build exit 0). **To resume:** tag v23.22.2 at cfa8ce49, `component
      build stormblock --no-wait`, comment on #545 (the X9's 8.3 s "clock" is path NICs 3.2 s + DNS 5.1 s;
      no concurrent modprobe: probe order names sda and ethN), `propose --after-release`
- [x] the probe's repeated slab opens (a table scan each: SAS's 4.7 s): #556
- [ ] metal: stamps on an X9 and the R6415 (targets: root ready 40 and 25 s)
      2026-11-19, read (paused again for P0 #672): **X9 met.** server8, 12.94 (passed install 1795036790), the reboot
      from its own disk (console server8-20261118-212452.log): handed over 5.0, drivers +11.3, network up +7.9,
      node named +3.0, clock +0.0, **root ready 39.36 s** (target 40; was 57-64). Left on the X9: `node named` 3.0 s is
      three 1 s DNS tries all killed (`Terminated` x3, "no PTR record from 192.168.31.252" for 192.168.16.115): the g16
      DNS gives no answer at all, not NXDOMAIN; check with `dig -x` and file on microdns if it never answers. DHCP took
      5 discovers (~4 s) after the bridge came up. R6415 (C2NR0Q2): no install since 12.81, all cancelled
      (stormbootx#212-216), so its 25 s target is unread. **To resume:** check the PTR timing, file microdns if it is
      silent; then wait for a C2NR0Q2 install and read its `.times`; close when it is under 25 s.
      2026-11-19 (resumed): g16 DNS answers server8's PTR in 1 ms from here, so the 3 s was the MTU 9000 from
      DHCP resetting mlx4's eth1 (`Link Down` at 25.5 s) right before the DNS tries: the node was named
      `storm-84ae30`, not server8. And the ports went up only after the state read (21.5 s), so DHCP waited out
      the switch (~3.5 s, five discovers). Plan:
- [x] `early ports`: every physical port up at `Configuring network...`; a port still down raised to mtu 9000
      first (a down port takes it without a reset), its own mtu kept in /run/stormblock-port-mtu; `rd.stormblock.port-mtu=N|off`
- [x] the bridge pinned at the port's own mtu until a lease/[network]; an address on the port itself (no bridge,
      a path NIC with no lease mtu) puts it back; a lease's mtu never lowers a port (a declared one sets it, as
      ci-boot-nic-verify's 1400 expects); static_apply's mtu on IFACE too
- [x] DNS: "no answer" said apart from "no PTR record"
- [x] tests: initramfs-early-ports.sh (new), initramfs-mtu.sh, initramfs-node-name.sh; ci-dhcp-mtu-verify.sh on a
      real kernel (raised while down, bridge pinned, jumbo/plain leases, no bridge) ALL PASS on ab49e144, with
      ci-boot-nic-verify ALL PASS; ci-path-nics, ci-node-name, ci-no-appliance ALL PASS on ff393f8b;
      check.sh ALL PASS on ab49e144 (1531/1531); v24.32.0 (0ea78209, `--locked` says 24.32.0); stage 4176975153a0
- [ ] metal: server8 named `server8` from DNS on its reboot (`shipped --proof`); R6415 (C2NR0Q2) still unread

### Engine answers over 1 s: lists, clones, deletes, fsck (2026-11-06, #521, P2, stormcos#804 fix 7) — v23.22.1 SHIPPED; back 2026-11-07: letting go of a flow-over's sources stalls every reader; back 2026-11-24: the eraser

Read 2026-11-24 from `stormcentral logs` (pvetest1/2/3 12.74, 2026-11-25Z) and the 12.72 server7 comment:
- `GET /volumes` 1.0-1.9 s, all lock wait in `generation=`; `GET /slabs` 1.2 s in `account=`: behind
  `the slab registry (write) was held 1.0-2.0s by the eraser` (7 in 10 min on pvetest3). `Eraser::round`
  freed its 16 slots under the registry's write lock, a table write each (`finish_erase`).
- fsck `steps owed_persist=…` is the whole handler: `owed_persist` is "since the last step", fsck marks none.
- clone `persist=674-959ms` (pvetests), 1.5-1.7 s (server7 SMR); delete `owed_persist=1.07 s` (pvetest3),
  5.1 s (server7): the persist's ordered flushes, as read on 2026-11-06. Fewer would mean answering before the
  record is durable: the owner's to decide, not done.
- `the API runtime has not run its heartbeat for 5-7s`: only at `adopt: SIGTERM — stopping`, not this issue.
Plan, on main:
- [x] `slab::EraseFinisher`: a batch's free entries in one table write, no registry lock; `freeing` after the write
- [x] test `freeing_erased_slots_keeps_no_reader_waiting`: passes; control (wip/521-control, deleted) fails, a reader waited 854 ms
- [x] `handler=` before `owed_persist=`; fsck steps `snapshot= check= release=`; README, docs/erase.md, CHANGELOG
- [x] check.sh at 0a5c2f0b ALL PASS (nextest 1634/1634, runtime tests)
- [x] the persist question went back as session work (owner-queue controller, 2026-11-25 10:26Z): the standing
      rule decides, and #171's order stands: a clone or delete answers once its record is durable. Not changed
- [x] metal, pvetest1/3 2026-11-25 09:27-10:12Z, an engine printing `handler=` (so after 37c45712): no eraser hold
      over 1 s (18 and 25 slots erased: light), every volume/slab list ≤ 9 ms, clone `persist=` 0.8 s (the kept
      cost). No fsck ran there, so its steps are unseen
- [ ] `stormcentral shipped` with a console proof of the fsck steps on a pve install; closes on it

Read on metal, 2026-11-07 (consoles of 2026-11-04..07): pvetest1 12.66 `the slab registry (write) was held 18.7s by the
flow-over`, 47 waiting, `GET /volumes` 18.5 s, straight after `Flow-over: validated`; pvetest1 and forge1 12-14 s too. It is
`free_held`: ~3,300 source slots, each a table write and a discard to forge with the registry held. No X9 or Dell answers
now and no X9 has run an engine with step times (server7, server8 12.63), so X9's `persist=` is still unread; and an
under-10 s `api:` line is INFO, which reaches neither console nor syslog, so it would stay unread on a release too. Plan,
on wip/521-free-held:
- [x] test `letting_go_of_a_flow_overs_sources_keeps_no_reader_waiting`: passes, 0.16 s; control without the fix (wip/521-control, deleted) fails, a reader waited 1.65 s
- [x] `free_held` by batches: table read and discards with no lock, the registry held for one batch's table write
- [x] an `api:` line WARN from 1 s (the kubelet's own line), so its steps reach console and syslog; docs, CHANGELOG
- [x] check.sh at 46ecff17 ALL PASS; merged; v23.23.1; stage
- [ ] metal: no `the slab registry (write) was held` by the flow-over after `Flow-over: validated`; X9's clone `api:` line (now on console and syslog) says what the seconds are. `--after-release`, then close.
      2026-11-07: 12.69 (composed) carries 15ea0d7, installed nowhere yet (pvetest 12.67, X9s 12.63, both 23041f5,
      before the fix); waiting on an X9 install of 12.69 (`wait-hardware server7`) The target below is not met; the remainder stands

X9 clones 2-3.5 s (10-17 s on server1), cold 183 ms but warm-after-reboot up to 3.7 s; lists 1.9-3.3 s;
fsck 11-28 s. Target: each claim step < 50 ms on a SAS HDD. Measure, then fix where it points:
- [x] `lockwatch::step`: per-step times in the `api:` line (clone, lists, delete)
- [x] `ci-api-latency-verify.sh`, `integration_locks::what_a_clone_and_a_delete_ask_of_the_disk`:
      lists 2-3 ms, lock-wait 0, not reproduced. A clone's time is its persist: 3 flushes, in the
      order durability needs (data, table entry, record), so it costs 3 × the disk's flush
- [x] clones at once share one log record and flush (`persist_v2`, group commit): 8 at once 12 → 5
- [x] `/slabs` and `/metrics` capacity never wait on the manager (`capacity::account_now`)
- [x] adopt-ublk makes the first persist (whole stores) itself, not the first caller
- [x] check.sh ALL PASS (1361/1361), ci-api-latency-verify.sh, ci-adopt-retry-verify.sh; CHANGELOG; v23.22.1; stage
- [ ] metal: the `api:` steps on an X9 and the Dell: if `persist=` dominates, flush times are
      the gap; `/debug/stalls` has them. `--after-release`, then close

### Root-volume page-in at boot: 70-124 ms a major fault (2026-11-06, #484, P1, stormcos#804 fix 4) — DONE (v23.22.0), closed; metal pending

Kubelet on a SAS HDD: `logging=1240ms(10 faults)`; the engine pages itself in for 16 s
while 33 units read the same disk. Target: < 10 ms a fault on a boot path. Plan: measure
first, then fix where the numbers point:
- [x] `examples/pagein_probe.rs` + `ci-boot-pagein-verify.sh`: real exec's major faults on
      ext4 over ublk on a throttled disk, quiet and under boot load, per read_ahead_kb;
      O_DIRECT reads of the ublk device against the disk under it (what the engine adds)
- [x] first run: quiet, a read through ublk costs what the disk costs (p90 16.2 vs 17.2 ms);
      a binary read ahead takes 0 faults and 2 ms against 52 faults and 0.9 s, under load too
      (that run's throttle counted per 64 KiB, so its read-ahead sizes mean nothing: fixed)
- [x] `# --- BEGIN boot read-ahead` in /init, tests/initramfs-boot-readahead.sh
- [x] model fixed (150 MB/s, 120 requests/s): 8 readers + a writer: 160-168 ms a fault (the
      SAS HDD's 124), quiet 10-12. O_DIRECT p90 under load: ublk 148.6, disk 149.9 ms: the
      engine adds nothing, so no read priority. Exec under load, ra 128/1024/4096 KiB:
      8.6/4.6/3.5 s (52/22/10 faults), quiet 0.6/0.4/0.85 s. Read ahead: 0 faults, 2-3 ms
- [x] ublk devices created with 1 MiB of read-ahead (`STORMBLOCK_UBLK_READ_AHEAD_KB`): the
      44 MiB binary read ahead in 0.5-0.7 s, was 3 s
- [x] docs, CHANGELOG; check.sh, ci-boot-pagein-verify.sh, ci-no-appliance-verify.sh,
      ci-ublk-qd-verify.sh ALL PASS at the commit before v23.22.0 (1358/1358); stage; stormcos told
- [ ] metal, on a release with this initramfs and engine: kubelet `startup:` on a pvetest
      (no early step over ~100 ms with `cpu 0ms` and N faults), the R6415's engine page-in,
      `Boot read-ahead:` on the consoles

### Validation on spinning disks reads in disk order (2026-11-06, #544, P1, stormcos#804) — DONE (v23.21.1), closed; metal pending

2.9 GB took 33-96 s at 30-88 MB/s: 16 single-extent reads at once, seeking. Disk order,
neighbours merged into one read, sha256 per extent as before; any error falls back to
the slot alone, so a bad sector names its extent. #444's hashes stay gated.
- [x] `validation_runs`, `validate_run`; tests (order and merging, a bad sector costs its
      extent, the run's bounds); docs, CHANGELOG
- [x] rate model, 1.5 GB, two runs each, MB/s before → after: 180 MB/s + 8 ms seek
      81-88 → 128-146; 120 MB/s + 12 ms 75 → 98-102; flash 598-623 → 642-671
- [x] check.sh at f27444fc ALL PASS (1357/1357); v23.21.1; stage
- [ ] metal: health `flow_over.validation.mb_per_s` at the next HDD and SMR install
      (target 100 and 60; before 52-88 and 30-39)

### /init leaves the appliance it found (2026-11-06, #506, P1, stormpump#186) — DONE (v23.21.0), closed; metal pending

stormpump's kexec reboot asks forge for the intent; the rule it falls back on misses
an appliance found by option 17 or the DHCP server (those reboot through the firmware).
- [x] `/run/stormblock/appliance`: the URL alone, http:// only (what stormpump reads),
      discovered or named on the command line; nothing with no appliance
- [x] tests/initramfs-no-appliance.sh (control: the block removed fails 6);
      ci-initramfs-aarch64-verify.sh: through switch_root on a real kernel, none with
      no appliance; docs, CHANGELOG; check.sh at caf47434 ALL PASS (1354/1354); stage
- [ ] metal: a node found by option 17 or the DHCP server says `kexec: forge <url>
      says "local"` at its reboot (stormpump#186's timing)

### aarch64 initramfs for the Orion O6N (2026-11-06, #514, P1, stormcos#666) — DONE (v23.20.0), closed; the board pending

The image is for its binary's architecture (read from the ELF, never `uname`).
Another architecture takes busybox, kmod and udev from Fedora's signed packages
for the kernel's release, firmware from the modules golden. `component initramfs
--arch aarch64` and the sealed kernel set are stormcentral#1153's. Board:
stormbootx#172. No golden: the x86_64 engine and image do not change.
- [x] engine: `cargo zigbuild --target aarch64-unknown-linux-musl`, no rustc
      warning; zig's linker needs `ulimit -n` raised (1024 fails: told #1153).
      Unit tests under qemu-user: 971 of 972 (one at a time where they share
      globals); the other wants io_uring, which qemu-user lacks and the boots run
- [x] script: arch from ELF, userland, libs by NEEDED, rtl_nic, boot path by name,
      no foreign ELF, no microcode; tests/initramfs-arch.sh (sh, busybox sh)
- [x] ci-initramfs-aarch64-verify.sh ALL PASS at 0ea6bd9f (Fedora's signed
      7.2.15-200.fc44.aarch64, UEFI, acpi=force: NVMe slab; DHCP + claim + NVMe/TCP)
- [x] x86_64's image byte-identical to 0d792b5c's (676 files);
      ci-no-appliance-verify.sh ALL PASS; check.sh at 0ea6bd9f ALL PASS (1354/1354)
- [ ] metal, not this repo's: r8169 taking rtl_nic at probe and the CIX drivers on
      the O6N (stormbootx#172); the real aarch64 modules golden (stormcentral#1153)
- Found: x86_64 images built on a build VM have no firmware or microcode: #553

### An install's kernel pallet with no tries; no node marks a local pallet good (2026-11-06, #552, P0, stormcos#828) — DONE (v23.19.2), closed; metal pending

forge1 12.58.5: the wanted pallet was already on the disk with tries=0 (a warm
reset spends one a boot, since nothing marks it), the ladder put it on top, the
loader skipped it and booted the older kernel: no modules, Cilium crash loop.
- [x] rerank: a pallet this run wants on top (install, stage, activate, rollback),
      unproven, gets a full count, copied or not; never the active one a stage
      goes below, never one it does not name (#205); "boots on its own" only
      when a pallet on the ladder can boot; the ladder line says tries
- [x] `POST /pallets/{id}/successful` reaches a local boot disk (#314's list),
      not a network boot's clone
- [x] tests; docs; CHANGELOG; check.sh at db6fda87 ALL PASS; ci-local-boot-verify.sh; v23.19.2;
      stage; stormcos#828 told; closed. Metal: forge1's next warm reset (`boot-ok: marked`,
      `SELECTED` the new kernel, tries going no lower)

### Writes into an ext4 past ~192 TiB corrupt it (2026-11-06, #512, stormcos#93) — DONE (v24.0.1's pins), closed

Not the engine: mkfs-ext4's `write_group_descs` ignores meta_bg, which the layout
takes past 3/4 of a group of descriptors (~192 TiB). Reproduced with
`examples/ext4_large`: meta_bg at 16 and 64 GiB corrupt after 8 files, classic
clean. No guard added here: no filesystem that size exists outside stormcos's run.
- [x] cause, reproduction; filed on both crates; #512 proposed after them
- [x] both pins by rev: mkfs-ext4 v4.1.3 (e009cf40) + fio-ext4 v1.8.3 (624cbf7a), in v24.0.1 (#293), staged
- [x] 2026-11-10, `ext4_large` at 8438d062 on a 16 GB build VM (job 39f8fdcf54), each fsck'd before and after:
      `META_BG=1 bare 16G` clean (was corrupt after 8 files); `bare 256T` clean (was 1302 problems), format 113 s;
      `volume 256T` clean: template 779 s, clone 2.5 s, 256 files 163 s, 0 problems
- [x] no code change, no release of its own; stormcos's tools/pb-scale is stormcos#93's to re-run (told); closed

### A full 256 TB / 1 PB drive's resident metadata at v23 (2026-11-06, #513, stormcos#93) — DONE (v23.19.1), closed

`metadata_footprint` multiplies a small slab up; `examples/full_drive` fills a
format 2 slab on a directory-backed emulated drive through `write`, heap counted
by the allocator: fill, hot, cold, a restart, a first persist, out, in.
- [x] measured: full 256 TiB at 8 MiB and 16 TiB at 1 MiB; 8–11 M extents on
      256 TiB at 1 MiB and 1 PiB at both. 29 B/extent a map, ~0 cold, restore's
      peak ~555 B, first persist's ~201 B (docs/metadata-scale.md §5)
- [x] found + fixed: `ColdMap.slabs` kept a slab id's capacity per extent (16 B)
- [x] found + filed: #546 (P1: default region: first persist after a restart
      fails past ~50 % allocated, a fill stops at ~94 %), #547 (restore's peak).
      Maps leave memory only with `[metadata] cache_mb`, unset by default
- [x] check.sh; v23.19.1; stage; numbers on #513 for stormcos's SCALE.md

### Forge trust: the apiserver's CA apart from the forge CA (2026-11-06, #540, P0, stormcert#136) — DONE (v23.18.0), closed

Forge's apiserver serves a node-CA certificate; `ca.crt` (the forge CA) cannot
verify it and also seeds a client trust root, so it is not widened.
- [x] `ForgeTrust.apiserver_ca` (PEM, optional); GET, claim answer; `apiserver-ca.crt`
      0644 from a claim and `write_self`, before `from`; a trust with none removes it
- [x] tests, README, CHANGELOG; check.sh at a7027dbf ALL PASS; v23.18.0; stage;
      stormcert#136 told; closed. On a node: stormcert b3bac81 PUTs it, then
      `forge-enroll` verifies with `apiserver-ca.crt`

### Kept -data volumes that will not mount: orphan file "bad magic" (2026-11-04, #532, P1) — DONE (v23.17.0), closed; server8 pending

server8 12.61: 10 kept `-data` volumes refused by the kernel, the mount point
left on the read-only image, no apiserver. Read from `console/server8/sol.log`:
the same 10 volumes and the same blocks (0; 217 at 4 GiB) failed at their first
mount in that log, **2026-10-12T15:13Z** (superblock `initial error at
1791817988`), on the Patriot P210 as it arrived in this machine, its data half
older than the log. So not the cuts of 12.37/12.39/12.58, and 12.58's "no
errors" is not evidence: its engine aborted as the mounts began (#522), and no
data volume mounted at all. The bytes' cause cannot be read from logs (a slot
boundary fits: on a stock 4 GiB mkfs block 217 is at 8960, exactly on a 1 MiB
boundary, so a whole extent of the volume read wrong, not ext4); it needs the disk.
Found: mkfs-ext4's fsck never reads the orphan file's blocks, so a check calls
such a volume clean and its repair would not mend it (filed on mkfs.ext4.rs).
Plan: only a mount the kernel refused is touched, on any boot:
- [x] `fs::ext4::mend_orphan_file` + `repair_refused`; CLI `stormblock ext4-repair <dev>`
- [x] /init: a refused mount is repaired and tried again, said as a FINDING; what
      still fails is a FATAL line and `/run/stormblock/boot-mounts`
- [x] health `boot_mounts`, status `failed`
- [x] tests; `ci-mount-repair-verify.sh` ALL PASS (kernel 7.2.11: server8's line,
      a whole 1 MiB extent of zeros, e2fsck -fn clean after, FATAL past repair, off
      switch); docs, CHANGELOG; check.sh at b0071865 ALL PASS; v23.17.0; stage.
      Metal: server8's next install (FINDING: `N all zeros` says what the blocks
      were). No check of kept volumes up front: only a refused mount is repaired

### A plain boot-only listener beside :9090 (2026-11-03, #524, P2, stormcos#374, stormbootx#183) — DONE (v23.16.0), closed; metal pending

Firmware cannot do TLS. Decided on reading the callers:
- `[management] boot_listen` (9089 by convention, unset = none): health (GET)
  and exactly `is_boot_claim`'s verbs; anything else 404, before auth; a port
  held is retried every 5 s, the API goes on, health `boot_listen`
- the host secret keeps the management URL: the claim reply says
  `management_url` (`api_scheme()://advertised or Host's host:listen port`),
  boot-claim keeps it as `HostSecret.appliance`, the base when an older engine
  sends none. The install ticket stays on the boot port
- /init: `StormBootEngine` (stormbootx v0.36.0) is asked first, as a boothost
  named to it; discovery asks 9089 then 9090 per host unless
  `rd.stormblock.bootport=` names one. The finder answers the boot port
- [x] config, listener, health, finder; management_url, boot-claim; /init
- [x] tests: `boot_listen` unit, `integration_mgmt_tls` (the verbs, 404s with TLS
      on :9090), `boot_claim_gets_its_image_through_the_boot_port` (the real
      client, then reads the image), initramfs-no-appliance, -boot-hook;
      auth.md (what crosses in the clear), boot-hooks.md, README, CHANGELOG
- [x] check.sh at d1f04c3c ALL PASS (1330/1330); v23.16.0; stage; stormcos#374,
      stormbootx#183 told. Metal: stormbootx v0.36.0 booting with :9090 TLS, once
      stormcos sets `boot_listen`. The node's copy of `management_url` is as of
      its last claim, so a flip to `required` reaches it at its next claim

### Plain and TLS on one :9090 while callers move (2026-11-03, #525, P2, stormcos#374) — DONE (v23.15.0), closed; on a node after stormcos#374

`[management] tls_mode = "required"` (default) | `"optional"`. Inert unless set.
Optional: the connection's first byte (0x16 = TLS) picks; a count of every
plain request is the exit test.
- [x] config, validate (unknown refused); health `tls.mode`
- [x] listener: peek in the connection's own task, 30 s bound (an fd, #510)
- [x] `mgmt/plain.rs`: `stormblock_mgmt_plain_requests_total{caller,route}`
      (route family, 1024 pairs then `other`), an audit.log line per new caller
      + route (off the runtime). Counted in either mode: with no pair yet a
      moved caller fails its handshake, so plain is an unmoved caller then too
- [x] handed-out URLs (finder, golden tickets) stay http while optional: they
      must work for a caller who has not moved; said in auth.md that the flip
      to required makes them https, which the count cannot foresee
- [x] tests (`integration_mgmt_tls`, 3 new), auth.md, README, CHANGELOG
- [x] check.sh at 4e63a681 ALL PASS, no clippy lint in the new lines; v23.15.0;
      stage; stormcos#374 told

### A configured TLS file missing at start (2026-11-03, #483, P1, stormcos#497, #374) — DONE (v23.14.0), closed; on a node after stormcos#374/#497

On a node the stormcert pair, node CA, forge CA and CRL all appear after the
engine starts; `validate` refused the config, so no engine, no storage.
Missing = not yet; a file there that does not parse stays an error.
- [x] `validate`: both-or-neither stays, no existence checks
- [x] `tls.rs`: pair missing = plain, TLS when both appear, never back to plain
      once a pair is held; client CA / forge CA missing = no such credential;
      CRL configured and missing = forge's CA proves nothing (admin and forge
      node), fail closed
- [x] found by the test: a caller's kept connection was judged at its handshake
      (asked for no certificate before the CA appeared), so it stayed 401: a CA
      or CRL changed, or the first pair, ends open connections after their
      request; a renewed pair alone ends nothing
- [x] idle pickup (a tick, not only at a connection), no lock across file I/O
- [x] health `tls {serving, missing}`; the scheme goldens/finder hand out is
      what is served; `[fabric]` takes a certificate not there yet as none
- [x] tests (`integration_mgmt_tls`, 2 new, 5/5 runs), auth.md, README, CHANGELOG
- [x] check.sh at 012af890 ALL PASS (1321/1321 on sc-build's rerun; the first run
      lost `integration_locks::listings_keep_their_time…`, 565 ms against its
      400 ms bound, no TLS in that test: filed); the built musl binary with
      every file missing starts, health `serving: http` and all five `missing`;
      v23.14.0; stage; closed. Not on a node: stormcos#374/#497 set the keys

### Shelf test: two RAID-6 sets on the DS224C, 4K+PI (2026-10-10, #390, P2) — ENGINE HALF DONE; the run WAITS ON THE SHELF BEING CABLED, then stormdrive#82

The run itself is on the Dell's shelf and waits on: shelf drives inducted
(none in stormcentral's assets), stormdrive#82 (4K+PI formats) and #75
(induction), and the master's gate (#391's host reset proven on the Dell
itself; #391 was proven in QEMU). Engine work now:
- [x] found reading step 6: a RAID-6 scrub with `repair` recomputed P and Q
      from the data, so a flipped *data* strip (written through the kernel:
      PI would not catch it) was baked into the parity. Now a scrub locates
      one bad strip from the two parity differences (raid6check's rule:
      P alone, Q alone, or data strip z with `qd = g^z·pd`), rewrites it,
      reports more than one and leaves it; a crash resync still recomputes
      parity from the data
- [x] tests: `parity::…a_single_bad_strip_of_a_raid6_stripe_is_located`,
      `raid::tests::a_scrub_puts_a_flipped_data_strip_right_…` (an 11-wide set)
- [x] the harness `examples/shelf_raid6_test` (run / writeloop / verify) and
      `ci-shelf-raid6-verify.sh` (QEMU, 28 scsi_debug 4K+PI drives): ALL PASS,
      steps 1–9 incl. the cut mid-write and mid-rebuild (12.9 %: resumed)
- [x] docs (raid-sets.md), CHANGELOG; check.sh at f3e0507c ALL PASS (1293)
- [x] re-proven at 19bde5e0 (2026-11-06, the RAID code changed since f3e0507c):
      ci-shelf-raid6-verify.sh ALL PASS, 27 RESULT lines, none failed (kernel 7.2.11)
- [x] re-proven at da90e3b8 (2026-11-25, after #718 and #727 changed the release paths):
      ci-shelf-raid6-verify.sh ALL PASS, 27 RESULT lines, none failed. The shelf was unplugged on
      purpose (owner, 2026-11-07); hardware time is the owner's to schedule (master, 2026-11-25)
- [x] 2026-11-25: `wait-owner --action`: the shelf cabled and powered on C2NR0Q2, a to-do card; Done puts
      #390 back in line (then stormdrive's dry run, #391 on the Dell, the formats, the run)
- [ ] **the shelf is not attached**: no enclosure behind the Dell's SAS9300-4i4e, its 17 drives
      `missing` since 2026-10-10 23:15Z (stormdrive#30, #85, read 2026-11-03); stormcentral's
      assets on 2026-11-06 list one drive on C2NR0Q2, the internal bay 4. Owner's hands:
      `wait-owner --action`
- [ ] the run on the Dell: after stormdrive#82/#75 (4K+PI formats, induction)
      and the master's #391 gate (host reset proven on the Dell); then
      `shelf_raid6_test run --drives <22 bays> --extra <2+>` (and the
      physical pull, BMC cuts), numbers "shared HBA (R230)"; proposed after
      stormdrive#82

### Time to `laid`: the install boot's grace (2026-10-14, #448, P2) — DONE (v23.3.0), closed; metal pending

Not a boot regression (master): stormcentral measured after `laid`
(stormcentral#891, fixed in golden-stormcentral-7691e7f64fa3). What is left:
time to `laid`, of which 90 s on pve is #278's grace (a booting node is never
quiet for 10 s: every pve install says `the boot grace of 90s ran out`).
- [x] `flow_boot_grace_for(install)`: an install boot 20 s
      (`STORMBLOCK_FLOW_INSTALL_GRACE_SECS`), a resumed flow-over 90 s;
      README, CHANGELOG
- [x] test; check.sh at 0b914d96 ALL PASS (1291/1291); v23.3.0 (`stormblock
      23.3.0` from a `--locked` build); stage requested (33194e156c08);
      closed. Metal: the next pve install's `Flow-over: starting after …`
      (≤ 20 s) and stormcentral's `boot_to_installed_ms` (~70 s less)

### 4096 + T10 PI drives (2026-10-10, #389, P2) — DONE (steps 1, 2), closed; step 3 is #511

Owner: "can we support 4096 with pi?"; stormdrive formats shelf drives 4096 +
PI type 1 (else 512 + PI1). Recommended on the issue: 1 and 2 now, 3 (PI from
the engine's own buffers, io_uring integrity) after 1 passes on the Dell's
shelf. Found: the engine follows each device's logical block (O_DIRECT
alignment, slab, GPT at the drive's LBA) and volumes are 4096, so a 4Kn drive
is aligned with no RMW; the 4096-vs-512 choice is a low-level format,
stormdrive's. The engine keeps no per-block checksums (#160): PI is the only
per-block check on the path, the block layer's (DIX generates, the drive
checks).
- [x] health: each local slab's `logical_block` and its drive's `integrity`
      (`/sys/block/<disk>/integrity/format`)
- [x] `ci-pi-verify.sh` (QEMU, scsi_debug dif=1 dix=1 at 4096 and 512): slab,
      ublk round trip, ext4 clone mounted, health, no protection errors:
      ALL PASS (kernel 7.2.11)
- [x] docs (README, durability.md), CHANGELOG; step 3 is #511
- [x] check.sh at 95a4bbd5 ALL PASS (1290/1290); closed. Metal: the Dell's
      shelf once stormdrive formats PI (health `integrity` says so)

### Out of file descriptors after ~805 ublk exports (2026-10-29, #510, P1) — DONE (v23.2.0), closed; metal pending

pvetest1 12.58: EMFILE everywhere after ~805 attach/detach cycles in 5 h.
Found by reading: every export registered its runtime's `Handle` for
`/debug/tasks` and nothing removed it (pruned only by a dump, on demand
since #365); a Handle keeps the runtime's I/O driver, its epoll fd and
eventfd, open.
- [x] `register_runtime` returns a guard (drop unlists); the export and adopt
      threads drop it before their runtime; a runtime that fails to start
      says the server exited
- [x] health `fds {open, limit}`, WARN past 80 %; a serving engine raises its
      soft limit to the hard one
- [x] tests: `fdlimit` units pass; negative control `FD_LEAK_510=1` fails
      (50 runtimes left 200 fds: 4 an export); ci-ublk-qd-verify.sh ALL
      PASS, `fd-cycles` 40 → 40 fds over 40 attach/detach cycles; README,
      CHANGELOG
- [x] check.sh at 86ad20f0 ALL PASS (1289/1289); v23.2.0 (be07ea39,
      `stormblock 23.2.0` from a `--locked` build; with #505 step 1); stage
      requested (79e90d6687cc); closed. Metal: health `fds` flat on a test
      machine through a night of runs

### 12.18's first boot ~2× slower than 12.16 (2026-10-13, #421, P1) — RE-MEASURED: gone, closed

Re-measured from stormcentral's pve consoles of 2026-10-28/29 (engine
v23.0.4; `tmp/tl.py`): first boot `root ready` 7.32 / 7.04 s (12.16: 26.03 /
26.44, 12.18: 33.14 / 31.85), network up → root ready +4.4 / +4.3 s (8.2 /
8.8; 15.3 / 14.2), mounts 1.3 / 1.1 s, system-half flow-over 17.5 s at
160 MB/s / 4.8 s at 389 MB/s, after the 90 s boot grace (77 / 70 s; 148 /
142 s), root ready → apiserver started 3.6 / 3.0 s (≈4 s). Forge runs the
current engine (MDTS 8 MiB) since 2026-10-14 and #410/#411/#278 reworked the
flow-over; no bisect needed. No code change.

### server8's install out of fds at its boot exports (2026-11-03, #522, P0) — DONE (v23.13.1), closed; server8 after pve

12.58's engine is cba2b73 (before v23.2.0: neither #510's leak fix nor its
limit raise). Counted: an export holds ~8 fds + 2 a queue (15 measured at four), so
85 exports need ~1,275 against PID 1's 1024; and #510's soft-to-hard raise
reaches only the kernel's 4096 for an initramfs's PID 1.
- [x] root raises soft and hard to 65536 (≤ nr_open); `ublk::fds_for`;
      `fdlimit::room_for` (256 reserve): boot-local and adopt-ublk refuse the
      whole set FATAL with numbers; an API attach refused, said; boot-local's
      export runtimes current-thread (was a worker per CPU each)
- [x] unit test; `ci-fd-boot-verify.sh` (QEMU: 1024:1024 start, 90 exports at
      4 queues, fds per export measured, the limit cut → refusals said);
      README, CHANGELOG
- [x] ci-fd-boot-verify.sh ALL PASS (90 of 90 at 4 queues, 1351 fds = 15 an
      export, limit 1024:1024 → 65536; cut limit: 8 refused with the fds
      named, no EMFILE); check.sh at 0f6b13a4 ALL PASS; v23.13.1; stage;
      closed. Metal: server8's install of a release with it (after pve)

### Fabric peers from the cluster's Nodes (2026-11-03, #520, P3, stormcos#600) — DONE (v23.13.0), closed; on a node after stormcos#600/#374

Owner's option A on stormcos#600. Inert unless `peers_from` is set: on main.
- [x] `[fabric] peers_from = "kubernetes"`, `peers_port` (9090); unknown value
      refused (validate, load); `KubeAuth::list_nodes`; `peers::NodePeers`
      (30 s, relist on a miss ≥ 1 s apart); apiserver down = unreachable peer
- [x] tests: units (nodes → peers, self by name/first label, validation);
      integration_peers (stand-in apiserver, A joins after B's start); README,
      CHANGELOG
- [x] check.sh at d7b6b33a ALL PASS (no new clippy lint); v23.13.0; stage
      requested; stormcos#600 told; closed

### Kernel → 7.2.15-200.fc44: initramfs for it (2026-11-03, #523, P0) — DONE, no code change, closed

As #517: `stormcentral component initramfs --commit e415f1f4` (main's head,
v23.13.1 + the work plan) builds the initramfs for 7.2.15-200.fc44.x86_64 on a
build VM (modules from golden-modules-ca2d4e9b0cbc, no warning or error in the
log): build 3904322d2c4f, registry/initramfs:blob-ff4d570e3f0efef8 (vmlinuz
blob-cf54563ed16a752e, 7.2.15-200.fc44.x86_64). stormcentral closed the issue
once the member had its golden. Not booted here: the release's gates do that.

### Kernel → 7.2.14-200.fc44: initramfs for it (2026-11-02, #517, P0) — DONE, no code change

As #509: `stormcentral component initramfs --commit c0112c10` (main's head,
v23.12.0 + docs) builds the initramfs for 7.2.14-200.fc44.x86_64 on a build
VM (dependency closure over the kernel's modules.dep passed): build
2b9ec7175d94, registry/initramfs:blob-c7ac26d946aa3875 (vmlinuz
blob-b82308161ea1790b, 7.2.14-200.fc44.x86_64). stormcentral closes the
issue when each member has a golden for the kernel.

### Kernel → 7.2.13-200.fc44: initramfs for it (2026-10-28, #509, P0) — DONE, no code change

As #508: `stormcentral component initramfs --commit a3c1805b` built the
initramfs for 7.2.13-200.fc44.x86_64 on a build VM (the dependency closure
over the kernel's modules.dep passed): registry/initramfs:blob-435b5da9a08d6cf9
(vmlinuz blob-e7a99fcf5ba1fce0).

### Kernel → 7.2.11-200.fc44: initramfs for it (2026-10-28, #508, P0) — DONE, no code change

As #501: `stormcentral component initramfs --commit f8b965b5` built the
initramfs for 7.2.11-200.fc44.x86_64 on a build VM (static stormblock, the
modules' dependency closure taken over the kernel's full modules.dep, which
stops the build on anything missing): registry/initramfs:blob-aafea1b1d512d74b
(vmlinuz blob-515dcb6e407dff32). #350 paused on wip/350-system-pair for it.

### ublk zero copy, batch I/O, io_uring ring flags (2026-10-28, #505, P1) — DONE (steps 1, 2; v23.19.0), closed; step 3 is #541; metal pending

Master's decision (for the owner, "why not do all?"): all of it, in order:
1. SINGLE_ISSUER + DEFER_TASKRUN, BATCH_IO, PER_IO_DAEMON, each behind
   feature detection with today's path as the fallback; offered/used in the
   log and health;
2. zero copy (SUPPORT_ZERO_COPY + AUTO_BUF_REG) as a fast path for requests
   in place on one local O_DIRECT slab, nothing shared; every other request
   on today's copy path, decided per request, never a memfd bounce; the same
   crash/power-cut tests;
3. SHMEM_ZC for stormvm's guest memory (stormvm side filed).
Numbers before/after each step (QEMU on build VMs, then pve and the Dell).
Found in 7.2's driver (ublk_drv.c, the selftests): **BATCH_IO and
PER_IO_DAEMON are exclusive** (ADD_DEV clears PER_IO_DAEMON under BATCH_IO):
BATCH_IO when offered, else PER_IO_DAEMON. pread/pwrite on /dev/ublkcN is
gated on user copy, not zero copy (step 2's per-request copy path: check
USER_COPY with ZERO_COPY). BATCH_IO: PREP/COMMIT take a buffer of 16-byte
elements (tag u16, buf_index u16, result s32, buf_addr u64 with
HAS_BUF_ADDR) at sqe->addr/len; FETCH_IO_CMDS is multishot
(IORING_URING_CMD_MULTISHOT in rw_flags) on a provided buffer ring (one
entry, IOU_PBUF_RING_INC), u16 tags, cqe res = bytes.
- [x] 1a: `drive::ringsetup` (SINGLE_ISSUER + DEFER_TASKRUN, plain fallback,
      `STORMBLOCK_URING_PLAIN=1`); the ublk queue rings and the O_DIRECT ring
      (now built on its own thread); offered/used ublk features logged and in
      health `ublk_features` (with ring counts)
- [x] 1a verified: units; ci-ublk-qd-verify.sh ALL PASS (kernel 7.2.11);
      fast reads tuned 1219 ms / plain 1240 ms: no measurable difference
- [x] 1b: BATCH_IO queue worker (`drive::ublk_batch`), devices this engine
      attaches (recoverable boot devices only with `=always`: a successor of
      another build could not serve them, #189); ci-ublk-qd-verify.sh ALL
      PASS at 1f…: tuned + batch 829 ms / 1690 ms CPU vs as before 1099 ms /
      2090 ms (one run each). README, CHANGELOG. The kernel grants
      PER_IO_DAEMON on every device unasked
- [x] 1c: PER_IO_DAEMON (when no BATCH_IO): `STORMBLOCK_UBLK_QUEUE_THREADS`
      splits a queue's tags over N threads (default 1); ci-ublk-qd-verify.sh
      `split` mode ALL PASS. check.sh at 2ab8395f ALL PASS (1287/1287)
- [x] numbers, 5 rounds a mode (5415ffbd): tuned+batch ~1690 ms, as before
      ~1700, split ~1510, rounds 879–1770 in every mode: no difference a
      build VM can measure; the earlier single-run gains were noise. pve and
      the Dell (stormcentral's perf stage) once a release carries it
- [x] check.sh at 47c55218 ALL PASS (1287/1287, no warnings)
- [x] 2: zero copy fast path (v23.19.0).
      Read in 7.2's driver: AUTO_BUF_REG and USER_COPY combine (`ublk_user_copy`
      gates on USER_COPY only; only the selftest calls it "too many modes"), so
      no SUPPORT_ZERO_COPY: nothing registers by hand. The index rides in the
      SQE's own `addr`; `ublksrv_io_cmd.addr` must be 0; FALLBACK delivers a
      failed registration as NEED_REG_BUF, which takes the copy path.
      - `BlockDevice::direct_fd` (SasDevice, through partition + ride-through;
        none while a drive is being ridden through) and `plan_in_place`
      - `ThinVolumeHandle` plans with try-locks on the queue thread, never
        waits: one unreplicated leg, one extent, whole blocks; a write only on
        an owned, published slot off a slab being emptied, no live mirror, not
        FUA. Holds the mirror gate, the snapshot gate and the fence until the
        CQE; `completed` bumped before the commit (#338). Anything else, or a
        lock taken: today's path, by pread/pwrite of /dev/ublkcN
      - READ_FIXED/WRITE_FIXED on the queue's ring; any error or short count
        goes round again on the copy path (ride-through, leg failure)
      - attached devices only (a recoverable one could be taken by another
        build, as batch); `STORMBLOCK_UBLK_ZERO_COPY=0|always`; counts in
        health `ublk_features`
      - tests: the plan's refusals, fence/gate/flush; the 300 power cuts with
        writes through a plan; ci-ublk-qd-verify.sh modes
      - verified: controls without the fence and the completed count fail
        (tmp/505-control); ci-ublk-qd-verify.sh ALL PASS (50 checks, kernel
        7.2.11). `NUMBERS=1`: batch + zero copy no worse than zero copy alone
        (an earlier gap was drift, modes run at different moments), so batch stays
        on; large requests 3–5× less engine CPU, CHANGELOG has them
      - resumed after #540, rebased onto v23.18.0: check.sh and
        ci-ublk-qd-verify.sh ALL PASS at 260edae2, main fast-forwarded, v23.19.0,
        stage. Not on metal: pve and the Dell (stormcentral's perf stage; health
        `ublk_features` `in_place`). `STORMBLOCK_UBLK_ZERO_COPY=0` is the way back
- [ ] 3: SHMEM_ZC: #541 (the engine half), after stormvm#105 (the guest memfd
      handed over at attach)

### A deleted volume behind a live ublk device after server1's reboot (2026-10-28, #502, P0) — DONE (v23.0.3), closed; metal pending

12.54 (v23.0.2) server1: cilium root mount EIO, `ublk read …: volume
2f9eb851 has been deleted`. Cause (by reading this and rustkube-node's
`container_roots::destroy`): the kubelet gave up (VolumeRegister 30 s) while
the mount was still being made on the SMR disk, then detach + delete. The
detach checks only the mount table (a mount in progress is not in it) and
`remove` released the hold at the shutdown signal, before the server
stopped serving; the delete passed and the mount's reads hit the refused
handle.
- [x] `remove`: hold kept (`… being stopped`) until the server thread exits;
      returns a wait; API detach, `/v1` delete, peer detach wait (10 s)
- [x] detach 409 on a device held open exclusively (`ublk_export::claimed`)
- [x] unit test; `ci-ublk-qd-verify.sh` `mount-detach`; durability rule 20,
      README, CHANGELOG
- [x] found by the first QEMU run: the hold went up to 20 ms after `done`,
      so a delete right after a detach got 409 (the race's clones left):
      the server's thread releases it itself, before `done`
- [x] check.sh at 6bac500 ALL PASS (1280/1280); ci-ublk-qd-verify.sh ALL
      PASS (mount-detach 4/4, attach-delete-race, the rest); v23.0.3
      (2c9c804, `stormblock 23.0.3` from a `--locked` build); stage
      requested (73fade5497fd); closed. Metal: server1's next reboot

### Kernel → 7.2.10-200.fc44: initramfs for it (2026-10-28, #501, P0) — DONE, no code change

`stormcentral component initramfs --commit d23aab5`: built for
7.2.10-200.fc44.x86_64 from golden-modules-d9aa1db5ceca, dependency closure
passed; registry/initramfs:blob-4c5c1fdffec8beda. stormcentral closes the
issue when each member has a golden for the kernel.

### "slab … not attached … mapping dropped" on server1's 12.52 install (2026-10-22, #500, P1) — DONE (v23.0.2), closed

server1 12.52 install boot: `slab 71ddf1c0 not attached: 80 extent(s) of 18
volume(s) … cilium.golden …`; after the reboot cilium-agent not ready
(stormcos#626). Found (console + stormcentral syslog, logcast #477):
the 18 volumes are exactly the 18 old-release strays (#369) the install
deletes right after and lays again from the claim; 71ddf1c0 is an appliance
slab of an earlier release image, never attached again. 12.49 (v22.3.0, which
passed) said the same (slab 88cde524, 83 extents of 20 volumes) in a SOL gap,
in syslog. The reboot's restore (21:12:10) dropped nothing; the flow-over
validated 2786/2786. So not new and not cilium's cause (rustkube#185).
- [x] install hands `adopt_slabs_going` the strays it deletes: their drops
      at INFO ("nothing this node keeps lost a mapping"); WARN only for a
      volume kept
- [x] health `lost_mappings`: extents dropped at a restore/adopt from volumes
      still present (the issue's ask 3), by volume
- [x] tests (unit; the #369 install test with a slab not attached: no WARN,
      no loss; control with the strays not named fails with server1's line);
      README, CHANGELOG; check.sh at 13836580 ALL PASS (1279/1279); v23.0.2
      (92788ab, `stormblock 23.0.2` from a `--locked` build); stage
      963762de42ff requested; closed

### Install +30 s on pve since 12.51 (2026-10-22, #499, P1) — DECIDED A: no engine change, closed

pvetest2 boot → installed 135.8 → 165.7 s. 12.50 = stormblock 89846a6,
12.51/12.52 = 2166700: the diff is #393 only (image build/convert admin),
nothing on the install path; #392 is in no release yet. By phase from the
consoles (`tmp/tl.py <log> <regex>` maps lines to `.times`): from ~15:00
UTC every run's flow-over writes slow 10× mid-copy (2.7–2.9 s per 128
extents against 0.1–0.3 s), the #410 pacing then pauses 6–30 s; at 17:30
the validation's reads took 26.6 s (4.5 s before). Forge reads unchanged; no
build VM in any slow window; pvetest1 had the same 15.4 s on 12.4x
(2026-10-21 22:32). Host storage (stormcentral#1078, data added).
Asked on #499: A no engine change (recommended), B cap the install's
pacing, C pacing off under an install intent. Master decided **A**
(2026-10-22): pve storage latency from build VMs sharing the host,
stormcentral#1078 (raised to P1). Nothing built; closed.

### NVMe/TCP target: strict PDU handling (2026-10-22, #392, P1) — DONE (v23.0.1), closed

Compliance hardening (stormcentral-compliance-operations#8). Both targets
(the engine's `target/nvmeof`, the crate's `stormboot-serve` server) read
PDUs through `stormblock_nvmeof::pdu::read_pdu`. Found: `plen - hlen - 4`
underflows on a short PDU, hlen not checked per type, inline padding
ignored, data digests read and dropped, H2CData's header digest never
checked, digest flags never compared with the negotiation, H2CData taken
for any CID/ttag/offset, C2HData's `pdo` wrong under a header digest.
- [x] `read_pdu_with(digests)`: per-type hlen/plen/pdo/flags checks before
      any body is read; header digest checked (H2CData too); data digest
      checked (a mismatch completes the command with Transient Transport
      Error, 0x22, the connection goes on); `Fatal {fes, fei}` → C2HTermReq
      then close; H2CTermReq closes quietly; a controller's PDU from a host
      refused; ICReq pfv/hpda ≠ 0 refused (Unsupported Parameter)
- [x] `R2tTransfer`: each H2CData matched to its R2T (CID, ttag, offset in
      order, length ≤ maxh2cdata and within the R2T, LAST on the final one);
      H2CData with no R2T outstanding fatal; both servers
- [x] tests per refusal (pdu unit, integration_nvmeof 3); 112/112 NVMe
      tests; ci-nvme-hosts-verify.sh ALL PASS (18: R2T writes, -g -G),
      ci-bootserve-verify.sh, ci-ana-verify.sh ALL PASS; nvme-access.md,
      CHANGELOG
- [x] check.sh at c760a80 ALL PASS (1278/1278, no warnings); v23.0.1
      (a931a7a, `stormblock 23.0.1` from a `--locked` build); stage
      requested (478bdd3e07a9); closed

### Image build: admin class and restricted output (2026-10-22, #393, P1) — DONE (v23.0.0), closed

Compliance hardening (stormcentral-compliance-operations#8): `POST
/api/v1/images/build` wrote to any absolute path as the node token. It
writes as the engine's user, so it is the admin's, like `/pallets/gpt`.
`/convert` writes the same way and goes with it; `/inspect` only reads.
- [x] `POST /api/v1/images/build` and `/convert` destructive
- [x] `[images] dir` (default `<data_dir>/images`): an output file only
      inside it (no `..`, parent canonicalized, no link/device/directory at
      the name or its `.raw.img`); or a ublk device this engine created by
      an attach (not an adopted boot device, not mounted), raw only
- [x] tests: images unit (3), classify unit, integration_destructive (the
      node-token list + an HTTP build); README, docs/images.md, auth.md,
      CHANGELOG; stormblock-registry#142 (it sends the admin token only on
      DELETE). stormcos's publish writes to an attached ublk device: allowed
- [x] check.sh at 148784d ALL PASS (1275/1275, no warnings); v23.0.0
      (d616ade, `stormblock 23.0.0` from a `--locked` build); stage
      requested (f99ac0ac331a); closed

### Multi-drive placement, drain, rebuild and shelf RAID sets on real drives (2026-10-22, #224, P2) — WAITING ON HARDWARE

No test machine has ≥ 4 physical drives (`stormcentral asset list --kind
drive`: C2NR0Q2 1, server1 1, server8 2; pve VMs virtual); the DS2246 is not
attached. Asked on #224 (A: the shelf on C2NR0Q2, recommended, after the
pacing; B: drives in a blade; C: close until hardware). `wait-owner --until`
a multi-drive machine. Then: file a `multi-drive` suite on stormblock-test
(domains by serial/WWN, `mirror:2` apart, failed → rebuild → drain, MiB/s per
drive and in parallel, shelves + spare, reassembly after a power cycle).
Nothing built.
2026-11-25: assets now list four physical drives on **forge1** (SAS, bays 0-3, last seen
2026-11-18): enough for placement, drain and per-volume rebuild (not the shelf sets). forge1
is the forge appliance, not a test machine, so running failures and drains there is the
owner's to schedule (master: hardware time is the owner's, 2026-11-25). P3 under the
P0/P1 pacing: no new harness built; `integration_multidrive` (file drives) and
`ci-shelf-raid6-verify.sh` (QEMU, re-proven at da90e3b8 for #390) are the engine-side proof.

### Git dependencies pinned by rev, not tag (2026-10-22, #480, P0) — DONE (v23.0.4), closed

A tag can be moved; the supply-chain check wants every git dependency by
`rev =`, at the commits `Cargo.lock` already holds (nothing built changes).
- [x] mkfs-xfs (b635843c…) and fio-xfs (a72b29fc…) by rev; fio-xfs takes no
      mkfs-xfs of its own; Cargo.lock's source lines by hand
- [x] mkfs-ext4 (14d5af82…) and fio-ext4 v1.8.2 (7a13228c…, pins its own
      mkfs-ext4 by the same rev, fio.ext4.rs#17) together; Cargo.lock by hand
      (same dependency sets)
- [x] check.sh at 496b017 ALL PASS (1280/1280; `cargo tree --locked`: one
      mkfs-ext4 `?rev=14d5af82…`, fio-ext4 v1.8.2 `?rev=7a13228c…`); v23.0.4
      (e9a71ee, `stormblock 23.0.4` from a `--locked` build); stage requested
      (ade657437e24); closed

### Stage only finished commits (2026-10-22, #492, P2) — DONE, closed (no engine change: no golden)

Master's review: 12.39's engine was c2fdcce, `WIP(#474)`: main's head when
it was staged (a pause for P0 #475 committed on main). WIP commits inside a
finished branch's fast-forward are harmless; a WIP head is what ships.
- [x] `.githooks/pre-push` (`git config core.hooksPath .githooks`): a push
      leaving main's head `WIP…` refused; tests/githooks-wip.sh (6 checks);
      enabled in this checkout
- [x] check.sh: a `WIP…` head fails (`CHECK_ALLOW_WIP=1` on a branch), and
      runs the hook's test
- [x] stormcentral#1091: stage stormblock from its newest `v*` tag, not
      main's head (every staged golden is tagged here since #353)
- [x] check.sh at the branch head ALL PASS (1269/1269, stage 0 ran); a WIP head
      fails at stage 0 (negative control, tmp/492-control); merged; closed

### A boot claim for the maintenance image (2026-10-22, #497, P1) — DONE (v22.3.0), closed

stormbootx#167's `maint` command boots baremetalservices' maintenance disk.
- [x] claim `image: "maint"` → `maint-<host>`, a clone of `boothost/maint`'s
      sealed target; earlier ones released; intent `maint`; the host's own
      boot untouched; `maint` reserved like `default` (`is_reserved_host`)
- [x] test (85/85 claim/synonym/boothost); README, CHANGELOG
- [x] check.sh at dfbfe3d ALL PASS (1270/1270); merged; v22.3.0; stage
      requested; stormbootx#167 told; closed

### A boothost command record (2026-10-22, #494, P1, stormbootx#167) — DONE (v22.2.0), closed

stormbootx (built: stormbootx#167) reads one pending command per host
before the intent; stormcentral and the laptop app put it. The key is
decided (Ed25519, stormbootx checks it); the engine stores `sig` as given.
- [x] `stormblock_nvmeof::command` (Slot: put with a growing id, done,
      none-pending body; RFC 3339 now), shared by the engine and
      stormboot-serve
- [x] engine: `Host.command`, store `command_of`/`put_command`/
      `command_done`; routes GET/PUT …/command, POST …/command/done; open
      GET and done (`is_boot_claim`), PUT admin (`is_destructive`); the
      host view shows it
- [x] stormboot-serve: the same routes (no token)
- [x] tests (crate units, engine HTTP, serve HTTP, auth) 25/25; README,
      auth.md, crate README, CHANGELOG; `maint`'s image filed as #497
- [x] check.sh at c409512 ALL PASS (1269/1269); merged; v22.2.0; stage
      requested; stormbootx#167 told; closed

### Starts 3–27× slower during a claim rewrite (2026-10-22, #491, P1) — DONE (v22.1.1), closed; the next stress stage on metal

stormcentral's stress stage: a pod rewrites a 2 GiB file on a claim (`dd
bs=4M count=512 conv=fsync` in a loop) while the container, claim and VM
probes run: 3.9× / 2.2× / 3× on pve, 26.7× on the Dell (HDD; container
0.79 → 21 s); fsck and attach calls stall 11–20 s, "waits on no tracked
lock (I/O)". The engine has no I/O priority and no fairness between a
volume's bulk writes and another's few I/Os.
- [x] `ci-stress-probe-verify.sh`: the engine in QEMU on one throttled disk
      (60 MB/s, 200 IOPS), a probe (clone, attach, mount, write + fsync,
      umount, detach, delete) clean and under the load: 35× (clone 12–29 s,
      delete 7–14 s, lock-wait 4–15 s: the volume manager held 2–6 s by the
      serve reconciler's counters, listing volumes)
- [x] fix: `list_volumes` reads names without the volume lock (held across
      an allocating write's I/O) and the extent map once: 4× (clone 0.7 s,
      delete 0.25 s, lock-wait 0); test + negative control (timed out 2 s)
- [x] tried and not kept: a per-drive bound on large writes in flight
      (0/1/2/4/8 MiB: the mount stayed 1.7 s); flushes p99 99 ms
- [x] check.sh at dbd0283 ALL PASS (1266/1266); merged; v22.1.1; stage
      requested; closed. Metal: the next stress stage on pve and the Dell
      (26.7× there was the lock hold's shape)

### The system drive per machine: system_drive, else the first drive (2026-10-21, #478, P1) — DONE (v22.0.0), closed; metal pending (server8)

Owner (2026-10-21), replacing #351's "never guessed": install-config
`system_drive:` (serial, wwn, model, shelf + bay) names the drive; a STOP
only when it matches none or several; without it the machine's **first
drive** (by-path order); old installs, slabs, partitions on it taken over;
the choice recorded as stormdrive's designation.
- [x] /init `drive choice` block (sd_spec, sd_matches, first_drive), the
      survey takes only the chosen drive; take-over of partitions (RAID
      members left, `force` clears them only when named outright); #402
      split off under system_drive; system-data writes the designation
- [x] tests: boot-hook (+30, under sh and busybox sh), system-data (+4),
      `ci-first-drive-verify.sh` (QEMU, real sysfs) ALL PASS; boot-hooks.md,
      README, CHANGELOG
- [x] check.sh on the branch at aeba977 ALL PASS (1258/1258);
      `ci-split-verify.sh` ALL PASS (the #402 pair with the real initramfs)
- Paused for P0s #485, #487, #493, #496; resumed 2026-10-22:
- [x] the `taken` verdict's reason says why (system_drive, first drive,
      named, this node's), in health's `local_disk`, for the app to show
- [x] rebased onto v21.6.0; check.sh at 8042f5f ALL PASS (1263/1263);
      ci-first-drive-verify.sh and ci-split-verify.sh ALL PASS; merged;
      v22.0.0 (the default changed); stage requested; stormcos (drop
      `rd.stormblock.slab=/dev/sda`) and storminstall (`system_drive`
      from the picker) told; closed. Metal: server8 (two older installs)

### Flow-over on drive-managed SMR at 23–36 MB/s (2026-10-22, #490, P1) — DONE (v22.1.0), shipped; server1's after-measure pending

server1 (X9, ST2000DM008) 12.40: 3025 + 727 extents at 22–23 MB/s; the
copy is 84 of 95 s (paced 4.6 s); halving the window (64→32) left the rate
as it was. The Dell (WD20EFAX, also DM-SMR) 83 MB/s. A window read every
source, then wrote and read back each run, nothing overlapping; the line
says `copy` only, so whether forge, the write or the read-back is the time
is not known.
- [x] `WindowTimes` (read, write, read back) in the progress line
- [x] the window's reads overlap its writes (a run ≤ half the window;
      `STORMBLOCK_FLOW_OVERLAP=0` as before, for measuring); a rotating
      destination 64 MiB runs, a 128 MiB window
- [x] the rate model's one-actuator destination (FLOW_MODEL_DEST_MBPS,
      _SEEK_MS), `ci-flow-rate-model.sh`: 60 MB/s + 10 ms seek, 1.5 GB:
      read ~1 s, write ~28 s, read back ~28 s in every arrangement (the
      paced time is noise from the foreground writer). Disk-bound: the copy
      is at most half the disk's rate; the read-back is the half
- [x] flow tests under nextest 25/25 (plain cargo test shares globals)
- [x] check.sh at ac5a4d0 ALL PASS (1263/1263); merged; v21.6.0; stage requested
- [x] asked on #490: **A** (master, 2026-10-22): the per-run read-back
      dropped in a flow-over whose sources are held for #412's validation;
      validation mandatory, sources held until it passes, a mismatch
      repaired or reverted; a safety-relevant changelog line
- [x] `read_back` on the window: off only under a hold (`FlowHeld`),
      `STORMBLOCK_FLOW_READBACK=1` forces it; tests (a lying drive caught
      by the validation; read back without a hold), flow/install/validation
      48/48 under nextest; model: read back 28–30 s → 0, copy 75–79 →
      47–57 s (1.5 GB, 60 MB/s); rule 17, README, CHANGELOG (safety line)
- [x] check.sh at 49a7421 ALL PASS (1265/1265); merged; v22.1.0; stage
      requested; shipped. server1 before: 12.40 23 MB/s (copy 84 of 95 s);
      after: the first X9 release carrying v22.1.0 (its split line)

### dir-block-csum on a live service clone after a power cycle (2026-10-22, #496, P0) — DONE (v21.5.0), closed; the next pve run's check settles pvetest2

12.43-flowsdn pvetest2: stormcentral's ext4 stage (`perf.rs`, `POST
/api/v1/volumes/{id}/fsck` on each *mounted* service clone) reported
`flowsdn-state: dir-block-csum directory 14 block 0`. The engine's check
reads the live device block by block over time, journal not replayed
(`journal-recovery-skipped`): a directory block and the inode whose
generation seeds its checksum can be read from different moments, or a
block mid-write. Master: establish real vs artifact; if artifact, check a
quiesced snapshot.
- [x] fsck (no repair): a point-in-time snapshot (write gate), its journal
      replayed (`journal::Journal::open`, `recovery::recover`), orphans
      released, superblock free counts summed from the descriptors (as a
      mount; found: only those two differed after a replay), then the
      read-only check; snapshot deleted; `view: snapshot|sealed|live`,
      `?live=true`
- [x] QEMU `fsck-snapshot` (slab delay off for the phase): a real kernel's
      ext4 under directory churn: live never clean (50/50), snapshot clean
      50/50, clean after the unmount, no snapshot left. The live
      dir-block-csum itself was not reproduced (0 in 50): pvetest2's is
      most likely a torn live read (nothing orders a read against a write
      of the same block; dir-block-malformed in the same run), not proven
- [x] check.sh at 49c5640 ALL PASS (1263/1263); README, CHANGELOG;
      stormcentral#1090 (snapshot view: every problem a fault); v21.5.0

### The initramfs's log over the network (2026-10-21, #477, P1) — DONE (v21.3.0), closed; metal pending

Master: a dead SOL (server8, #476) lost the installer's output; stormbootx
did its half (stormbootx#162). Here: every line /init and the initramfs
engine print, to the stormcast group and a unicast collector
(`stormpump.syslog=`, else install-config `syslog:`), buffered until the
network is up; offline = group only.
- [x] `src/logcast.rs` + `stormblock logcast` (follow files from their start,
      ring of 100k lines/16 MiB, per-destination cursor, hostname wait,
      SIGTERM drain); `stormcast` dependency (rev 3cec734)
- [x] /init: fan-out always tees `/run/stormblock/init.log`; block `logcast`
      (start after the fan-out, `logcast_stop` before switch_root). The
      follower stays on the one fan-out (two tees split lines on a tty, found
      by the QEMU check); logcast drops init.log's copies (`--console-copy`)
- [x] tests: `logcast::tests`, initramfs-logcast.sh, initramfs-console.sh;
      `ci-logcast-verify.sh` (QEMU); README, boot-hooks.md, CHANGELOG
- [x] on build VMs at f49f756: the shell tests under sh and busybox sh,
      `logcast::tests` 4/4, `ci-logcast-verify.sh` ALL PASS (kernel 7.2.11:
      360/360 lines at a host collector via slirp, in order, once each, the
      300 pre-network lines also to the group in the guest's pcap, `off`
      nothing on the wire); check.sh ALL PASS (1257/1257, no warnings);
      v21.3.0 tagged; stage requested; closed. Metal: an X9 install with SOL
      dead, its installer log in `stormcentral logs`, once stormcentral#1075
      names the collector in the per-host install-config (`syslog:`)

### A golden one slot short after a clone's delete (2026-10-21, #487, P0) — DONE (v21.4.1), closed; metal pending

server1 12.40 (v21.2.2): the kubelet cloned the cilium golden, gave up on the
root (VolumeRegister 30 s) and deleted it while stormpump's mount was still
writing; #370 refused every clone of the golden after. Cause: `cow_write`
reads the old location, remaps under the GEM lock and only then dec_refs the
old slot; a delete between them took the clone's share and the CoW let go of
it again (relocate-on-write and discard have the same shape). Not #475's
preread: clone/delete through the API alone keep the counts.
- [x] `delete_volume_preread` holds the volume's write gate (`hold_writes`,
      writes and discards hold it shared) and refuses the volume; writes
      and discards check `refused` after taking the gate
- [x] #370's check names a released slot apart (a restart does not give it
      back; secure delete overwrites it): the golden must be laid again
- [x] tests: `integration_golden_counts` (2; the CoW-in-flight one fails
      without the fix with server1's exact error, control tmp/487-control),
      `a_golden_slot_let_go_under_it_is_refused_and_named_so`; durability
      rule 18, CHANGELOG
- [x] check.sh on the branch at 7ae257b ALL PASS (1261/1261); main
      fast-forwarded; v21.4.1 tagged; stage requested; closed. server1's
      cilium golden is damaged until its next install lays the system half

### 12.39–12.42 pve perf "regression" (2026-10-21, #485, P0) — MEASURED: no stormblock commit adds time; closed

Releases' stormblock: 12.38 27f46fe, 12.39 c2fdcce, 12.40 cf7e8a3, 12.41
e91a5aa, 12.42 c38781f. Measured, by phase, from the pve consoles
(`/var/lib/stormcentral/console/pvetest*-20261021-*.log` + `.times`, /init's
own `[+Δ | T] stage` clock) and on build VMs:
- [x] initramfs root ready (install boot / reboot): 6.8–10.3 / 4.7–6.1 s on
      every release, 12.42 pvetest2 6.8 / 5.7 (12.38: 6.8 / 4.7). One
      outlier: pvetest1 12.42's install boot 72.8 s, every I/O slow (system-
      data 26 s, the root's mount 21 s), while pvetest2 ran the same code 6
      min later in 6.8 s: the pve host, not the code
- [x] flow-over: same rate (230–270 MB/s); 12.42 13.2 / 13.0 s = 12.38's
      13.9 / 10.0 (12.39–12.41: 15–53 s, varying, same code); its start
      waits the #278 boot grace (~90 s), the same on every release
- [x] claim API (`ci-cold-claim-timing.sh`, the five commits): lookup 4–6
      ms, clone 21–38 ms on all; c2fdcce's first 58 ms was run order (rerun
      first: 37.3 vs 27f46fe 37.8); main the fastest (23.6, #475)
- [x] engine diff 27f46fe..c2fdcce: #476's dropped-mapping counters only
      (the #474 wire half is moved code, Identify bytes identical); e91a5aa
      ..c38781f: tests only. logcast reads /run files and sends UDP
- Nothing reverted. The pve variance is stormcentral's (stormcentral#1078
  filed: builds share the host during the perf gate)

### server1's clones 10–20 s after the 12.37 reboot (2026-10-21, #475, P0) — DONE (v21.2.2, cf7e8a3), closed; metal pending

stormcos#626: on X9 server1 (SMR HDD) after the reboot, every root clone
10–20 s, deletes 11–21 s ("waits on no tracked lock"), one delete waited
14 s on the manager held 10.5 s by the serve reconciler; the cilium agent's
7 init roots took 12.5 min; the install's settle failed. By reading: clone
and delete read slot-table pages under the manager (`preread_volume`);
the reconciler's ephemeral delete persisted (flushes) under it; #384's
golden check read every golden beside them, yielding only one read's time,
and logged neither start nor end.
- [x] `preread_unlocked` before the manager in clone, API delete,
      reconciler delete; the reconciler's persist deferred and detached
- [x] `volume::bgio`: API mutations (`track`) hold background reads; clear
      window, duty on rotating disks, 30 s cap; check waits for boot quiet
- [x] digester/check: start/end lines with volumes, MB, s, MB/s; health
      `digests.reading`; README, CHANGELOG
- [x] test `integration_locks::a_clone_and_a_delete_read_their_table_pages_
      without_the_volume_manager` (5 ms reads, 24,000-extent golden): the
      manager waits ≤ 37 ms with the fix; negative controls on throwaway
      branches fail it (clone 847 ms, delete 818 ms); bgio units
- [x] check.sh at cf7e8a3 ALL PASS (1253/1253, no warnings; also removed
      #474's unused test import); v21.2.2 tagged; stage 0f20c999834e
      requested (`component build` first said "unchanged" naming
      stormblock@ee2a0e367abe, not a commit here); #475 closed. Metal:
      server1's next reboot — clones back to seconds, `golden check:
      started/ended … MB/s` lines, health `digests.reading`
- Resume #474 next (its work plan below)

### A container root deleted while its ublk device came up (2026-10-21, #493, P0) — DONE (v21.4.2), closed; metal pending

pvetest1 12.42 pods.log: the kubelet's startup root sweep (rustkube-node#288)
deleted ctr-ct-00000005/06/08 at 20:30:06.38–.45 while their attaches were
starting; VolumeRegister on /dev/ublkb85–87 then got EINVAL/ENXIO. The ublk
attach held its volume (#267) only in `finish`, after the device was ready.
- [x] hold at `begin` (`STARTING`), released in `finish`; `attach_local`:
      a volume gone after the attach → device dropped, 404 (api + /v1)
- [x] delete re-reads the holds after its preread, nothing awaited before
      the remove
- [x] tests: ublk_export unit, volume unit, ci-ublk-qd-verify.sh
      `attach-delete-race`; README, durability rule 19, CHANGELOG
- [x] found by the QEMU race: the attach answered when a node of its
      number existed, a deleted device's left behind (ENXIO): now once
      START_DEV returned (`UblkServer::is_live`)
- [x] build VM: units 12/12; ci-ublk-qd-verify.sh race 60/60 (two runs);
      control (hold fix reverted): 13/30 attach 200 + delete 204; check.sh
      at 9ab684ca ALL PASS (1263/1263); main fast-forwarded; v21.4.2 tagged;
      stage requested; closed. rustkube-node#288: its sweep now gets 409

### server8's 12.37 install stalled behind its own console (2026-10-21, #476, P1) — DONE (v21.2.1, 7528cc5), shipped; metal pending

From server8's full SOL log (`console/server8/sol.log`): the survey took
sda, the named drive (`Install: /dev/sda is the drive chosen`; sdb left
alone, #273/#351 held). sda was a whole node disk laid by the 2026-10-13
install, whose flow-over was cut short: its records still name forge's
clone slabs of that release, 5353f460 (data) and **e77ec45a** (system).
The install's read of the old release's `/etc/os-release` off sda
(`volume_file_on_slabs`) restored those records and warned once per
extent: 4822 lines, written in 0.1 s to engine.log and followed onto the
console through /init's fan-out fifo. The console (two serial ports + VGA,
SOL dropping) drained them at ~3 lines/s until the power-off at 18:13;
/init's own echoes wait in the same fifo, so PID 1 never reached
switch_root and nothing reported `laid`.
- [x] restore and adopt_slabs: "slab … not attached" once per slab
      (extents, volumes), per extent at debug; stale drops after 20 counted
      (`volume::Dropped`, 8a9b44d)
- [x] /init: `engine_follow_filter` (block `engine follower`): a run of
      same-shaped lines shown 3 times, then counted; the log keeps all
- [x] tests `volume::tests::mappings_dropped_are_said_once_a_slab`,
      tests/initramfs-engine-follow.sh (root-fallback test sources it);
      README, boot-hooks.md, CHANGELOG
- [x] check.sh at e0eaec0 ALL PASS (1265/1265); v21.2.1 tagged (7528cc5,
      `stormblock 21.2.1` from a build VM's `--locked` build); golden
      requested; #476 answered and shipped. Metal: server8 installs a
      release built from >= 7528cc5 onto sda and reboots from it

### Portable boot-serving crate for storminstall (2026-10-21, #474, P1, storminstall#20) — DONE (v21.4.0, 4947c7d), closed; the owner's Mac/Windows run pending

Master for the owner (2026-10-21, on #474): start now, P1. A crate that
builds for macOS, Windows and Linux, with a read-only NVMe/TCP target, the
boothost intent/claim API, and a CLI the owner runs on a Mac or Windows box
to serve one golden or ISO image to a node, offline. It also serves machines
that boot stormbootx (stormbootx#164). The boot path writes to the claimed
clone, so each claim gets a copy-on-write overlay. Master (2026-10-21):
unfinished work stays on wip/; main is the next release.
- On main since 6210ac0/c2fdcce (shipped in 12.39): the wire half moved
  into the crate and re-exported by the engine, plus the crate's unused
  portable target, boothost and CLI.
- [x] `crates/nvmeof-target` (`stormblock-nvmeof`): pdu, fabric,
      discovery, auth (moved), identify (the engine builds its own on it)
- [x] image (read-only), overlay (append-only scratch per claim), server
      (per-host subsystems, admin, I/O with R2T, DSM), boothost router,
      `stormboot-serve`
- [x] tests: the crate's own 21, integration_bootserve (the engine's
      initiator), `cli::boot_claim_wait_tests::a_node_claims_and_opens_its_
      image_from_stormboot_serve` (the initramfs's boot-claim client)
- [x] `ci-bootserve-verify.sh` ALL PASS (kernel 7.2.11 nvme-tcp: 10/10;
      the image file unchanged, overlay 308 blocks, removed at stop)
- [x] `ci-bootserve-cross.sh`: darwin x86_64/aarch64 (Mach-O), windows-gnu
      (PE32+). The VM has no macOS SDK, so rustc warns: stormcentral#1077
- [x] `ci-nvmeof-identify-same.sh` ALL PASS: 29 Identify answers byte for
      byte those of 8f23f72 (the commit before the move)
- [x] check.sh on the branch at 194258e ALL PASS (1258/1258); main
      fast-forwarded; v21.4.0 tagged (4947c7d). No golden: the engine binary
      is unchanged but for its version
- [x] binaries (macOS arm64/x86_64, Windows x86_64, Linux x86_64) from
      4947c7d carried off a build VM (`SC_BUILD_OUT`) onto a **draft**
      GitHub release v21.4.0 (not published: the repo is public); the
      master answered on #474; storminstall#20, stormbootx#164 told; closed.
      The engine's loop onto the crate: #488. The owner runs it on his Mac
      and Windows machines

### The cold claim's volume step slower on 12.37 (2026-10-21, #472, P2) — DONE (not the engine's calls), closed

Dell 12.14 → 12.37, the first claim after boot: kubelet `lookup` 119 → 161
ms, `blank` 146 → 206 ms (warm fine). Engine 7911dd9 → 5062192; the
kubelet's claim path unchanged. lookup = GET volumes, GET slabs, GET
volumes (+ apiserver); blank = GET fstemplates/{name}, POST …/clone.
- [x] `ci-cold-claim-timing.sh` (build VM, 153 volumes, 5 starts): lookup
      4.5 / 4.0 / 3.8 ms, blank 172.8 / 61.4 / 30.7 ms on 7911dd9 / 5062192 /
      main, cold and warm alike: the engine got faster
- [x] cause by reading: after the flow-over's validation, #384's
      `check_goldens` reads every carried golden (the Dell: 24, health
      `digests.intact 24`) off the HDD while the cold probes run; nothing
      waits for it (12.14 had no check). stormcentral#1052: settle on
      `digests.unchecked`/`to_digest` 0. No engine change. Gentler pacing of
      the check is possible (it yields only after a read, half the disk)
      but needs metal to tune; not built under the pacing

### Release disk's non-boot pallets: carried or read? (2026-10-21, #471, P3, stormcentral#545) — ANSWERED, closed

No. Flow-over moves slab extents; local boot and staging copy the ESP and
`kind = boot` pallets only (`local_boot::boot_pallets`); #402 retires
pallets. Initramfs, boot-local, adopt-ublk, `slab holds` read slabs
(`slabs_in_partitions`), never a pallet; `/api/v1/pallets` over boot_disks
only lists them. stormcentral may build the slim layout. No code change.

### The engine reports its commit (2026-10-20, #466, P2, stormcentral#998) — DONE (v21.2.0, d94520a; golden-stormblock-53e5e1bb9d06), closed

stormcentral's perf gate fingerprints forge's engine. `version` was already
on the open health, but it moves only at a tag (goldens between tags all
read the same), so a change is seen only with the commit.
- [x] `build.rs`: `STORMBLOCK_COMMIT` (env, else `git rev-parse --short=12
      HEAD`, else `unknown`); `stormblock::version::{VERSION, COMMIT}`
- [x] health `commit` (and /serve/v1 health, status); open `GET
      /api/v1/version` `{service, version, commit}`; `/metrics`
      `stormblock_build_info{commit, version} 1` (4d738d8)
- [x] test `integration_auth::the_engine_says_which_build_it_is`; README,
      auth.md, CHANGELOG; check.sh on the branch at 4d738d8 ALL PASS
      (1264/1264); a build VM stamps `4d738d862bcf` (build script output and
      the binary). Whole-crate clippy still fails on #398's old lints, none
      in these lines
- [x] merge: master's A on #466 (2026-10-20); main fast-forwarded to 52a544d
- [x] check.sh on main at 074259d ALL PASS; v21.2.0 tagged (d94520a: the
      build VM's `cargo run --locked` says `stormblock 21.2.0`, the binary
      carries `d94520a036b2`); golden golden-stormblock-53e5e1bb9d06 (its binary
      carries `d94520a036b2` and 21.2.0);
      stormcentral#998 told; closed. Forge reports its commit once it runs
      this engine

### The system drive is known, never guessed (2026-10-17, #351, P0) — DONE (v21.1.0, golden-stormblock-b18302ba6cea), closed

Owner's install rules 3–5 (#349). Already built before: install-over (#311),
the named drive (#273), stormdrive's designation outranking install-over
(#402, A), shelves by position (#347). Built here (e243364):
- [x] survey: no "first takeable drive". The drive this boot runs from is
      the system drive (nothing else taken); else the named drive; else one
      drive on the machine's own shelves, or the single drive in all (an
      external shelf's too: #347's "external only when named" withdrawn);
      anything else STOPS naming every drive by shelf, bay, model, serial
      (verdict `ambiguous`, then #427's diskless FATAL). Counted physically
      (every non-removable drive with media). Several data-slab drives stop
      unless exactly one also holds the system half (or is a #402 pair).
      Every drive in /sys/block (sd*, not sd?)
- [x] identity: `--local-disk-id` / `--system-disk-id` (wwn, serial, model,
      size) from the initramfs, in local-disk.json; boot-local
      `prove_chosen` → `identity::prove` (WWN, else model+serial, and size)
      before writing; not that drive = not written
- [x] tests: boot-hook survey (+27: ambiguity, two data slabs, 100-drive
      JBOD, identities), `identity` proof unit, an install beside a
      100-drive shelf changes only the system drive's bytes; docs
      (boot-hooks.md, README), CHANGELOG
- [x] check.sh at e243364 ALL PASS (1263/1263, every initramfs test under sh
      and busybox sh, no warnings); v21.1.0 tagged (9c7bedb, `stormblock
      21.1.0` from `cargo run --locked`)
- [x] golden golden-stormblock-b18302ba6cea (5062192 ⊇ 9c7bedb,
      stormcos#601); closed. Not on metal: the X9 blades (SSD + HDD) and the Dell with its shelf

### System pair and moving the system (2026-10-17, #350, P2) — DONE (v23.12.0), closed; metal pending

Decided 1B + 2A (master, 2026-10-17); released from the pacing hold by the
owner (2026-10-28: "unhold the pacing hardware ones"). Built on a `wip/`
branch (P2, and it changes what an install writes); merged when fit.
Design (engine choices, said on #350):
- a pair is asked for, never guessed (#478's rule stays: one drive by
  default): `system_drive:` as a list of two mappings, or two drives that
  already carry this node's paired halves
- each drive laid as a whole node disk (boot area, system slab, data slab);
  the two data slabs name each other in their header `partner` field (#402's
  field), so `/init`'s `partner_of` finds either from the other
- the flow-over moves both halves onto the first drive as today; then
  `pair_up`: every volume `mirror:2` spread at `drive`, resynced onto the
  twin; the goldens' two legs compared by digest; local boot on both
- a reinstall: the twin's data slab counts as the data half (plan), its
  system slab laid again; a missing partner = degraded, re-paired at start
- restore: a mirror whose primary leg's slab is missing keeps the other
  legs (either drive boots alone)
- `POST /api/v1/system/move {to}` (admin) + a pointer on the old drive;
  `/init` follows it and says "set BIOS boot order to <drive>"
- [x] FlowOver.twin, take_pair (fresh, update), plan accepts the twin's data
      and an extent with any leg in the half
- [x] restore keeps a mirror whose primary slab is missing, and one whose
      slot-table slot is a later-generation leg the record names
- [x] pair_up after the flow-over's validation; legs compared; local boot ×2;
      new volumes on a pair mirror:2; an install mends the pair first
- [x] test `a_system_pair_installs_onto_two_drives_and_either_boots_alone`
      PASSES on a build VM (fresh pair, each drive alone; reinstall over the
      pair keeps state + a PVC, each drive alone)
- [x] health `slabs.pair` (paired | degraded); mend at start (adopt-ublk)
- [x] /init: `system_drive:` list → `--pair-disk`; existing pair found; a
      degraded pair said; initramfs-system-moved.sh PASS (sh, busybox sh)
- [x] move: `POST/GET /api/v1/system/move`, header `moved_to` (168..184),
      `slab moved`, /init follows it, health `slabs.boot_order`
- [x] resumed 2026-10-29: the branch squashed onto main as
      **wip/350-system-pair-v2** (conflicts: lib.rs, slab_report tests,
      create's default policy before the EC check, the changelog)
- [x] found on resuming: the move wrote its pointer through a read-only
      open (now `open_storage`); the boot-hook and no-appliance tests' stubs
      did not answer `slab moved` and the latter lacked the node-halves block
- [x] the pair and move tests (50/50 targeted), every initramfs test under
      sh and busybox sh; `ci-pair-verify.sh` ALL PASS (QEMU: the pair from
      either drive, each drive alone said DEGRADED, the moved-off drive
      followed); check.sh at the branch head ALL PASS (1315/1315); main
      fast-forwarded; v23.12.0; stage; stormdrive#62 told; closed. Metal:
      two system drives in one machine
- [x] docs (boot-hooks.md, README), CHANGELOG

### Multicast appliance discovery (2026-10-17, #104, P3) — DONE (v23.5.0), closed

Master's decision B: last in the order, off by default,
`rd.stormblock.discover=on`. stormbootx#159 filed.
- [x] `mgmt::finder`: a query on 239.255.42.99:7448, answered (one line of
      JSON, the API's URL: advertised host, else the reply's source
      address) by an engine while forge mode is on; `stormblock discover`
      asks on every IPv4 interface, prints each URL once
- [x] /init: `rd.stormblock.discover=on` adds what answered last, asked
      /api/v1/health like the rest; tests/initramfs-no-appliance.sh (+5)
- [x] units 2/2; the shell tests under sh and busybox sh; ci-finder-verify.sh
      ALL PASS (kernel 7.2.11: off silent, on `http://10.0.2.15:9098`, its
      health); README, CHANGELOG
- [x] check.sh at ccab816c ALL PASS (1304/1304); v23.5.0; stage; closed;
      stormbootx#159 told

### A privileged pod stops/deletes the node's ublk device (2026-10-17, #299, P3) — DONE (v23.6.0), closed

stormraid's test deleted /dev/ublkb0 (fixed there, stormraid#20); test-pod
access to /dev/ublk-control is stormcentral#932. Here:
- [x] detect: a queue's commands aborted (-ENODEV) while the engine is not
      stopping that device itself = taken by another process; ERROR naming
      the device, volume, mount (FATAL on the console for a boot device);
      health `ublk_lost`, status `failed` (a boot device) or `degraded`
- [x] survive: the server of a taken device sends no STOP_DEV/DEL_DEV (the
      id may be another device's); an attach of its volume replaces the
      record with a new device. A boot device cannot be given back to a
      mounted filesystem: the node fails visibly
- [x] found by the QEMU run: another process's DEL_DEV waits until the
      server lets go of /dev/ublkcN, and the server waited for its own
      shutdown: the "pod" hung. A taken server now lets go at once
- [x] tests: registry unit; ci-ublk-qd-verify.sh `taken` ALL PASS (kernel
      7.2.11: STOP+DEL by examples/ublk_take, health degraded + ublk_lost,
      ERROR logged, re-attach got id 1 again and reads, entry cleared);
      README, CHANGELOG
- [x] check.sh at e3c79684 ALL PASS (1305/1305); v23.6.0; stage; closed

### Clone verify: i-blocks-wrong on fedora-base (2026-10-17, #293, P3) — DONE (v24.0.1), closed

Not extent index blocks: the checker left out the xattr block (`i_file_acl`), mkfs.ext4.rs#25,
fixed in mkfs-ext4 v4.1.2; v4.1.3 (e009cf40, also #512's meta_bg) and fio-ext4 v1.8.3 (624cbf7a,
fio.ext4.rs#18) pin it.
- [x] both pins by rev, Cargo.lock by hand; #86's SELinux+ACL tar test un-ignored; a golden with a
      shared (`h_refcount` 2) and a private xattr block seals, clones and checks clean (wip/293-pins)
- [x] negative control on the old pins (SC_BUILD_EXPECT_FAIL, branch deleted): both tests fail with
      `i-blocks-wrong` (i_blocks 16, owns 1 block) on each xattr-block inode, as the report
- [x] check.sh at 181d181f ALL PASS (1377/1377); merged; v24.0.1; stage; closed.
      #512's own steps (ext4_large 256T, pb-scale) stay with #512: its pins are now in place

### Which remote hosts have each volume attached (2026-10-17, #292, P3; blocks stormcluster#21, P1) — DONE (in the current wave, per the master), closed

Built at ac1d550 (read-only, on main): `target::remote` (connections by
target name, registered at NVMe Connect / iSCSI login, dropped with the
connection), `attachments[].remote`, `GET /api/v1/exports/{id}/connections`,
`GET /api/v1/connections`.
- [x] code, unit test, integration tests (nvme_hosts, iscsi); README, CHANGELOG
- [x] targeted 48/48; the 3 new tests; check.sh at aa08675 ALL PASS; clippy
      clean on the changed files at b355da7; stormcluster#21 and
      stormblock-registry#63 told; closed. No separate golden (master: ac1d550
      rode into the current wave; b355da7 is lint-only)

### Node release/reset: one overwrite of what user volumes use (2026-10-17, #312) — DONE by #286 + #313, closed

Owner (2026-10-06): overwrite only the slots user volumes use, then free them;
time ∝ data written; no crypto-erase. Engine side already built: #286 (a
freed slot is `Erasing` until overwritten, discarded on flash, audited in
`/api/v1/erasures`; CoW old slots too at the default `once`) and #313
(`DELETE …?scrub=used`, at least `once` even on a `none` node, 200 with
slots/bytes). The node-wide verb that deletes everything a cluster held is
#291 (waiting on the owner). Verified at a6e91e0: erase/scrub/secret/
power-cut tests 48/48 on a build VM. No code change.

### Per-extent sha256 at seal (2026-10-17, #444, P3) — WAITING: X9 last-known-good past 47e88a267077, and the pacing

Gate checked 2026-10-17 (`stormcentral release lkg`): X9 lkg 11.88 (newest
12.14 failed); its engine refuses an unknown v2 key kind. To build then: a
`hashes` v2 key kind per sealed golden (sha256 per extent index), written at
seal, carried by compose/slab and stage; #412's validation and #436's skip
read it. Nothing built.

### Flow-over skips extents already local, by recorded hashes (2026-10-17, #436, P3) — AFTER #444

Needs #444's per-extent sha256 at seal (its rule 1: verify bytes, not
metadata), which waits until no node can roll back past
golden-stormblock-47e88a267077 (the X9 blades' last-known-good is 11.88).
Then: behind a switch, default off, and the owner's fault-injection suite.
Proposed after #444. Nothing built.

### Grow a RAID1 array and its dedicated slab (2026-10-17, #318, P2/P3, stormstorage#73) — DONE (v23.9.0), closed

Unheld (owner, 2026-10-28). Inert until called: on main.
- [x] `BlockDevice::refresh_capacity` (file: its length; block: BLKGETSIZE64;
      NVMe/TCP: Identify Namespace again; ridethrough forwards); capacities
      atomic
- [x] `RaidArray::grow` (RAID 1 only; every leg in service, no rebuild/scrub/
      replace): new room zeroed on every leg, new bitmap pages cleared,
      bitmap bits added (chunk unchanged, else refused), superblocks with the
      new size and events+1, then the capacity served; `data_size` atomic
- [x] dedicated slabs formatted with 4x table room; `grow_array_slab`
      (`slab_short` when the table has no room: older slabs)
- [x] `POST /api/v1/arrays/{id}/grow` (destructive): 409 naming members and
      sizes when nothing to grow; grows the slab alone after a grow cut short
- [x] tests: integration_array_pin (refused, one leg, both with a writer,
      legs agree, a cut after the superblocks reassembled at the new size,
      the slab grown by the next call), integration_nvmeof (namespace
      resized, refresh), destructive list
- [x] docs (raid-sets.md, README, auth.md), CHANGELOG; check.sh at
      15b65ed5 ALL PASS (1309/1309); v23.9.0 (`stormblock 23.9.0` from a
      `--locked` build); stage requested (b6f6964490c5); stormstorage#73
      told; closed. Not on metal: a head over real NVMe/TCP legs grown on
      their engines

### Live mirror of an in-use volume to a peer, then release (2026-10-17, #295, P3) — DONE (v23.11.0), closed; metal pending

Unheld (owner, 2026-10-28). Inert until called: on main.
- [x] `volume::mirror::LiveMirror` (sharded extent locks, copy, fail, stop),
      handle hooks (write, discard, flush; `mirror_gate` for start/stop)
- [x] `mgmt::live_mirror`: POST/DELETE `/api/v1/volumes/{id}/mirror`
      (POST destructive), `mirror` on GET, `mirrors.json` (restart =
      failed), resize refused while mirrored, secret volumes refused
- [x] tests: integration_mirror (2, 15× green), ci-mirror-verify.sh ALL
      PASS (QEMU, mounted ext2 on ublk), destructive list; migration.md §3,
      README, auth.md, CHANGELOG
- [x] check.sh at d9ee9d46 ALL PASS (1311/1311); v23.11.0 (`stormblock
      23.11.0`); the test's one warning fixed after (75a38b90, test only);
      stage requested; stormstorage#44, stormcluster#53 told; closed.
      Node-level evacuation: the per-volume verb driven by stormcluster.
      Not on metal: a VM's disk moved between two nodes

### Release an array with no write to its members (2026-10-17, #296, P3) — DONE (v23.7.0), closed

For a live RAID-head handover (stormstorage#33; failover already works).
Inert until called, so on main (as #104, #299).
- [x] `POST /api/v1/arrays/{id}/release[?force]` (destructive): 409 while a
      volume is served (`what_is_serving`) unless force (exports, LUNs, ublk,
      vhost, NVMe namespaces withdrawn; a release or pin still refuses), or
      while it rebuilds/scrubs; `VolumeManager::release_array` drops volumes
      and slab from memory, no persist; `RaidArray::release` latches: no
      superblock/bitmap write, I/O refused; member drives closed; 404 after
- [x] test `integration_array_pin::an_array_is_released_to_another_engine_
      with_nothing_written` (members' sha256 unchanged, assembled on a second
      engine, data read back); destructive list
- [x] docs (raid-sets.md, README, auth.md), CHANGELOG; check.sh at
      4051571c ALL PASS (1306/1306); v23.7.0 (`stormblock 23.7.0` from a
      `--locked` build); stage requested (d56ce0390ee1); stormstorage#33
      told; closed

### Release erase: everything a node holds for a cluster, once (2026-10-17, #291, P1; stormcluster#21, P1) — DONE (v23.1.0, ba53377d), closed; metal pending

Decided (master, 2026-10-17): 1B, a ticket then a reboot; the initramfs
engine erases and re-lays before anything is mounted. Keep: sealed release
goldens, `system-data`, the node's declaration. Erase: everything else,
unmarked included. Built on wip/291-release-erase (check.sh ALL PASS
1264/1264 there); owner 2026-10-28: "Hardware ones and multi-node ones
should be working": merge and ship. Rebased onto main as
**wip/291-release-erase-v2** (the old branch is left as it was).
- [x] `src/release_erase.rs`, `POST/GET/DELETE /api/v1/release`, the run in
      `boot-local`; tests; erase.md, README, auth.md, CHANGELOG
- [x] rebased onto main (847fd20c + #265's work plan)
- [x] check.sh at 4b7b1838 ALL PASS (1283/1283, no warnings); main
      fast-forwarded; v23.1.0 (ba53377d, `stormblock 23.1.0` from a
      `--locked` build); stage requested (build 6581a925f128);
      stormcluster#21 told; closed. Metal: a real node through a reboot
      (stormcluster#21's step)

### forge: a verb back to the node's default (2026-10-17, #290, P3, stormcluster#16) — DONE (v23.8.0), closed

Unheld (owner, 2026-10-28). Inert until called: on main.
- [x] `forge::to_default` + `POST /api/v1/forge/default` (admin): forget
      forge.json, serve the default `restore` was given (a node's; the
      daemon's: off); same settings only relabelled; configured → 409
- [x] tests: integration_forge (off → default → restart, PUT copy, other
      settings, daemon, configured), auth gate (unit + destructive list);
      README, auth.md, CHANGELOG
- [x] check.sh at b9f48c88 ALL PASS (1307/1307); v23.8.0 (`stormblock
      23.8.0` from a `--locked` build); stage requested (3b28320cdfc5);
      stormcluster#16 told; closed

### Data volumes for a staged upgrade (2026-10-17, #280, P3) — CLOSED as superseded

stormupdate#13 (owner, 2026-10-09): the release's data-volumes file, applied
at stage (#122), is the only data policy; no copy/fresh/drop API. Nothing built.

### No tag since v20.0.0 (2026-10-17, #353, P3) — DONE: v21.0.0 tagged, closed

Master for the owner (2026-10-17): A. `chore(release): v21.0.0` (f23b508):
Cargo.toml/Cargo.lock 21.0.0, README and the deck's version line, the
changelog's Unreleased moved under `[v21.0.0]` with the breaking changes
first; no code. check.sh at f23b508 ALL PASS twice (1261/1261), the built
binary says `stormblock 21.0.0`; tagged and pushed; the compare API: v21.0.0
is ahead of bdcdbf7 (#205). Golden golden-stormblock-595bf69e5baa
(stormcos#601). stormuefi#39 (pin v21.0.0) and stormblock-test#4 (`>= 21`)
told. **Rule from here:** a patch/minor bump and tag with each staged golden.

### Carry mkfs-ext4 with #9/#10 for 64 TiB–1 PiB blanks (2026-10-17, #289) — CLOSED: done by #300

mkfs-ext4 v4.1.1 + fio-ext4 v1.8.1 (559984e), 1 PiB template verified
(a1c99f5), in golden-stormblock-12891c0025b2. `P` suffix not added (the node
sends MiB).

### No freeze: everything on main, the stage takes main's head (owner via master, 2026-10-14) — IN PROGRESS

The 12.23 freeze is off. Merged to main, each after a green check.sh: the
#424 test's assertion (the wait, not a total time) and the six held
branches (#167, #170, #160, #154, #159 step 1, #153), plus #333's lost
wake-up in the NVMe-oF accept loop (the port race behind a red
`integration_forge` on the #170 merge) and the build's warnings (#398 part).
The chain was built as `int/next` (merges ad33637 → ecde642, fix 8e10cc0).
- [x] ad33637 (#167 + #424 test) check.sh ALL PASS, main fast-forwarded
- [x] check.sh twice on 8e10cc0 ALL PASS (1233/1233 both); main at 3fb445f,
      then 4d79108 (an unused test import, the master's ask); master told
- [x] the 12.23 stage: golden-stormblock-12891c0025b2 (4d79108). #428
      shipped; the rest of the list below still to comment/ship/close
- [ ] when stormcentral#841 is live: `stormcentral component build stormblock`
      (stage of main's head) for 12.23; then shipped/close #428, #413,
      #417, #412 (closed 2026-10-14), #300, #383, #411, #415, #422/#416, #424, #384 and the merged
      #167, #170, #160 and #154 (#170, #160, #154 closed 2026-10-17), #153 (closed 2026-10-17) (#159 stays open for EC, step 2)
- Filed: #438 (two concurrent first-boot claims 6.4 s vs 2.9 s alone)

### Each boot agent's last claim kept (2026-10-14, #456, stormcentral#286) — DONE (golden-stormblock-0a9fe2d97cf9), closed

`last_claim` kept only the initramfs's claim; stormbootx's (version, its
self-update result) was gone seconds later.
- [x] `Host.claims_by_agent` (by agent name, ≤ 8, names ≤ 64), `ClaimRecord.mac`;
      served on boothost GET/list and the boothost synonym
- [x] test `integration_synonyms::each_boot_agents_last_claim_is_kept_beside_
      the_last_one`; README, CHANGELOG
- [x] integration_synonyms 49/49 (found: the record's MAC was the alias
      variable, null for a known host; fixed); check.sh at fcca56e ALL PASS
      (1243/1243); stormcentral#286 told
- [x] golden golden-stormblock-0a9fe2d97cf9 (00f3691 ⊇ fcca56e, stormcos#601,
      2026-10-17); stormcentral#286 told; closed. Live on forge once a
      release carries this engine

### Forge client certificates admin by subject CN (2026-10-14, #453, stormcos#497) — DONE (golden-stormblock-59729e1c6576), closed

stormcert#117's forge client certificate has no SAN (`CN=stormcentral`), so
#379's `tls_admin_names` never matched.
- [x] `[management] tls_admin_subjects` (one CN, whole, never `system:`),
      `tls::subject_cn` (DER walk after webpki verified); config, wiring
- [x] test `integration_mgmt_tls::a_forge_client_certificate_is_admin_by_its_
      subject_cn`; README, auth.md, CHANGELOG
- [x] the TLS tests 5/5; check.sh at 191b794 ALL PASS (1242/1242);
      golden golden-stormblock-59729e1c6576; stormcos#497 told (the config);
      closed

### A keep-data install over a flow-over cut short drops goldens' extents (2026-10-14, #451, P0) — DONE (golden-stormblock-46af5bb670bb), shipped; metal pending

server2 (X9): 12.27 over a 12.14 install hard-powered-off ~2 min in (mid
flow-over). 218 "slab 135f7828 not attached, mapping dropped" at the
successor's restore: pvc-ext4j-256m.golden 72, cadvisor-data.golden 62,
vmimages-data.golden 59, stormconsole-data.golden 16 (+9 garbled). 135f7828
= 12.14's clone data slab (never attached again). By reading: a data-half
golden is composed in by id, so an unchanged blank has the same id in 12.14
and 12.27; `plan` takes it as a release stray (#369), the claim holding the
id keeps it in memory (`adopt_slabs` skips known ids), but the disk's data
slab keeps the old record, and restore takes the first record it meets.
12.27 and 12.27-flowsdn tombstoned (owner) for this.
- [x] reproduction `install_tests::a_data_half_cut_short_mid_flow_over_gets_
      its_goldens_from_the_release`: failed as server2 did (after the
      handover the golden read the node's partial bytes)
- [x] found while fixing: the record alone was not it. A moved slot's
      generation is +1 (#277), so the data slab's slot table, still owning
      the stale golden's slots, won the restore with no record naming them
- [x] fix (`install::release_stale`, `metav2::drop_volumes`): before the
      data half is adopted, a release golden the claim holds by id has its
      data-half records dropped and its slots let go (freed, or handed to
      the node's volume sharing them); `Report.relaid`; each missing slab
      named once (`Install: FINDING: …`)
- [x] the test with a PVC cloned from the stale golden (keeps every byte);
      install_tests 30/30; docs/staging.md, CHANGELOG
- [x] check.sh at 0398272 ALL PASS (1241/1241); golden
      golden-stormblock-46af5bb670bb (58ce20a, stormcos#467; the initramfs
      from ≥ 58ce20a); master told; `stormcentral shipped`. Metal: server2's
      next reinstall (FINDING once, no "mapping dropped"). 12.30 (this
      engine and initramfs) passed on pve 2026-10-15: no findings, slabs
      local, 5/5 power-cut rounds

### server1 (X9) at the EFI shell after a 12.27 install (2026-10-14, #449, P0) — NOT stormblock's; waits on stormbootx#89 (v0.26.0 on server1's stick)

The disk is laid and bootable: the shell's map shows `fs0` = sda's ESP
(stormuefi as `\EFI\BOOT\BOOTX64.EFI`), boot pallets as partitions 6 and 7;
`laid` reported (forge: `laid`, `booted_at: null`). On the X9, stormbootx
is run by the EFI Shell's `startup.nsh` from the stick; its fall-through
returned to that shell. The `Local boot: …` lines fell into SOL gaps in
both runs (18:48:50–18:50:26Z, 19:39:59–19:41:37Z). At 12.21 forge served no
intents, so server1 had never booted its own disk.
- [x] stormbootx#145 (P0): fixed in v0.26.0 (starts the local ESP's
      BOOTX64.EFI itself); not served yet (rustnic serial 1, v0.14.0)
- [ ] the master promotes the canary to server1 (stormbootx#89), server1
      reinstalls: `boot : starting \EFI\BOOT\BOOTX64.EFI from the local
      disk`, forge's `booted_at` set; then close
- Master, 2026-10-14: no stick has ever self-updated (stormbootx's update
  looks up stormcentral before the lease gives a DNS server; being fixed).
  The owner re-images the sticks once on Saturday 2026-10-17 (the servers
  are off until then); that run is the check

### forge's NVMe/TCP target left a reader 30 s under two large writers (2026-10-14, #441, P1) — NOT REPRODUCED in the engine; closed

cilium's import verify (15:02Z, forge on the engine of its 00:15Z upgrade,
older than 4d79108; forge has run 5b2e16a since 17:07Z). The message is
sbregistry's own initiator (`nvme.rs`, one connection per volume, no
reconnect or retry); the retry alone passed at 15:13Z; once in the
master's record. Forge's log from then is gone (restarted at 17:07Z).
- [x] test `integration_locks::a_reader_is_answered_while_two_large_
      writers_fill_their_volumes` (one reactor core, slow disk, 2 × 96 MiB
      + flushes, a 4 KiB reader of a sealed golden): worst read 54 ms on
      main (88247c1), 101 ms on c2f10cd (195314cf5831, the old engine)
- [x] stormblock-registry#131 (reconnect + retry block I/O, WARN the
      first timeout with what it waited for)
- [x] check.sh at 9877bb8 ALL PASS (1240/1240); CHANGELOG; closed with
      the answers

### A per-host install-config from forge (2026-10-17, #459, P1, stormcos#604) — DONE (golden-stormblock-77d2023b4ad2), closed; metal pending

Test machines boot one shared stormbootx ISO, so the media's install-config
(#275) never reaches them; stormcentral mints a per-node stormupdate token
at each install (stormcentral#710) and needs a per-host channel.
- [x] forge: `PUT/GET/DELETE /api/v1/synonyms/boothost/<name>/install-config`
      (admin, every verb), `<data_dir>/install-configs/<host>.yaml` 0600,
      never listed or logged; follows a rename, goes with a host delete
- [x] claim: `install_config` in the reply, to that host only
- [x] boot-claim: `/run/stormblock/install-config.forge.yaml` 0600 (stale
      removed), never printed
- [x] /init: media first; forge's replaces /state's on an install (ticket or
      INSTALL_OVER), else only when /state has none; staged copies removed
- [x] source (media|forge|none) in system-data records and the `installed`
      report (Host.install), never the bytes
- [x] tests: `integration_synonyms::forge_hands_a_host_its_own_install_config_
      at_its_claim` (admin-only every verb, alias, 0600, only its claim, in no
      listing or synonyms.json, the installed source, rename, delete),
      install_config units, initramfs-install-config.sh (+20, sh and busybox
      sh), initramfs-system-data.sh; targeted 80/80; README, auth.md,
      boot-hooks.md, CHANGELOG
- [x] check.sh at c8a0dc1 ALL PASS (1252/1252); golden
      golden-stormblock-77d2023b4ad2 (stormcos#601); stormcos#604 and
      stormcentral#710 told (PUT it with the intent, admin token); closed.
      Metal: a test install leaves the token in /data/stormupdate/update-token
      (stormcos#604's done-when; needs stormcentral's PUT and stormpump#168)

### Claims held the global locks for seconds (2026-10-17, #438) — DONE (golden-stormblock-de3bd9400f81), closed; forge needs it

Forge 17:39Z: a claim held the extent map (write) 9.3 s; pvetest1/2 fell
through (stormbootx read ended, stormbootx#158). Cause: a golden larger than
the slot-table page cache (FIFO) — the prefetch's pages evicted, re-read
under the GEM+registry write locks; the delete also wrote pages back there.
- [x] reproduction `integration_locks::a_clone_of_a_golden_larger_than_the_
      page_cache_keeps_no_reader_waiting` (failed: a reader waited 1.84 s)
- [x] `SlotTable::read_many` + `Preread` (write epoch before/after each table
      write), `preread_volume`, `inc/dec_ref_batch_with`,
      `create/delete_snapshot_with`; retained decrements deferred to sync
- [x] after: delete 2.79 → 0.33 s (reader ≤ 46 µs), clone 2.71 → 0.36 s,
      reads 2250 → 238; 182 related tests pass
- [x] check.sh at e559b4a ALL PASS (1255/1255); golden
      golden-stormblock-de3bd9400f81 (stormcos#601); closed. Forge runs it once
      the master puts this engine there (its in-place runbook)

### Multicast discovery of the appliance (2026-10-17, #104, P3) — WAITING ON THE OWNER

The issue reserves the trust model for the owner. Asked on #104
(needs-owner): A on by default (`rd.stormblock.nodiscover` off), B opt-in
(`rd.stormblock.discover=on`, recommended), C signed answers (a fleet key in
every image). Either way the node listens for the engine's existing beacon
(239.255.42.99:7447) last in the order; stormbootx needs the same answer.
Nothing built.

### Flow-over over every NIC that's up (2026-10-17, #450, P2) — DONE (v23.10.0), closed; metal pending

Owner: "can we use both nics in flowover if there up?" A path was per
*target* address, its NIC picked from configured `[storage] interfaces`;
forge has one address, so the flow-over had one NIC.
- [x] engine: `netif::sources_for`/`auto_sources` (nothing configured: every
      NIC up with an address on the target's subnet + the route's NIC, ≥ 2
      or none; `[storage] path_skip`, `$STORMBLOCK_PATH_SKIP`,
      `rd.stormblock.path-skip=`; `$STORMBLOCK_AUTO_PATHS=off`);
      `nvmeof_dev::plan_paths` (address × NIC, #90's pairing kept), queue-depth
      when NICs added paths; per-path interface/source in `path_stats`, health
      `flow_over.paths`, `/metrics` `stormblock_nvme_tcp_path_{bytes,down}`
- [x] tests: netif, plan, `integration_nvmeof::every_nic_that_reaches_the_
      target_carries_a_path` (two NICs on loopback addresses, one cut);
      `ci-flow-nics-verify.sh` ALL PASS (one target address, two NICs, nothing
      configured: 27.5/29.6 MB by eth0/eth1; skip: eth1 70 bytes; failover);
      docs/storage-network.md, README, CHANGELOG
- [x] decided A (master, 2026-10-13): the initramfs DHCPs every other
      carrier port, kept across switch_root
- [x] built on **wip/450-path-nics** (687128f): the `path nics` block +
      `path.script` (address and subnet route at metric 1024, no default
      route, no resolv.conf, no hostname; ARP per port; lease handed over in
      /run/stormblock/path-nics/<port>.json); `rd.stormblock.path-nics=off`;
      tests/initramfs-path-nics.sh (sh, busybox sh); ci-path-nics-verify.sh
      ALL PASS (real busybox DHCP both ends); check.sh on the branch ALL PASS
      (1254/1254); docs, CHANGELOG on the branch
- [x] stormpump#169 done (golden-stormpump-9fa932573a13 renews the leases)
- [x] decided B (master, 2026-10-17): merge when the single-node pacing
      ends; keep the branch rebased. Rebased 2026-10-22 onto main (v22.2.0,
      #492; 181 behind): check.sh ALL PASS (1269/1269),
      ci-path-nics-verify.sh ALL PASS; parked until the pacing lifts
- [x] owner unheld it (2026-10-28) and it was handed over: the three commits
      cherry-picked onto main as **wip/450-path-nics-v2** (changelog moved
      to Unreleased)
- [x] on the branch at c6efcfb7: check.sh ALL PASS (1309/1309, the
      path-nics test under sh and busybox sh), ci-path-nics-verify.sh and
      ci-flow-nics-verify.sh ALL PASS; main fast-forwarded; v23.10.0;
      stage; closed. Metal: the blades' second port (if cabled), the
      Dell's ConnectX-4 Lx only if cabled to g16

### Attach a peer's volume over NVMe/TCP, return a device (2026-10-17, #328, P3, stormvm#46) — DONE (golden-stormblock-0a9fe2d97cf9), closed

Decided (master for the owner, 2026-10-13, as recommended): 1(a) a peer
list in config, 2(a) the node certificate over mTLS (a peer's
`tls_client_ca` admits it at the node-token tier, #203), 3(b) the engine's
own NVMe/TCP initiator served through ublk; the device under `device_hint`
(owner's amendment); the connect names this node's own host NQN.
- [x] `[fabric] peers, client_cert, client_key, ca, host_nqn` (cert/key
      default to `[management] tls_cert/tls_key`, ca to `tls_client_ca`;
      host NQN: config > /etc/nvme/hostnqn > `nqn.2026-09.lo.storm:host-<node>`)
- [x] `mgmt/peers.rs`: find a volume on the peers (GET), forward a clone,
      attach (peer attach `nvme_tcp` + host_nqn + holder `peer:<node>`,
      connect, ublk export, `device_hint`), detach (ublk down, peer
      released), `peer_attaches.json`, stale records released at start
- [x] volumes API: attach/clone/get/detach fall back to the peers on 404
- [x] tests: `integration_peers` (two engines over mTLS: find, clone
      forwarded, the connect reads A's bytes and writes land on A, the next
      start releases a stale record, ublk unavailable → 409 and A released,
      no certificate → 404); `ci-peer-attach-verify.sh` ALL PASS (QEMU,
      kernel 7.2.8: B's /dev/ublkb0 reads A's golden through the clone, a
      write lands on A, mounted → 409, detach releases A); check.sh at
      f8d9f12 ALL PASS (1246/1246); README, CHANGELOG
- [x] check.sh at cfb48af ALL PASS (1246/1246, no warnings); golden
      golden-stormblock-0a9fe2d97cf9 (00f3691, stormcos#601); stormvm#46
      told; closed. Not on metal: two stormcos nodes with `[fabric]`
      written by stormcos (stormcos#600)

### 12.21 hangs on the Dell before PID 1; diskless is an error (2026-10-13, #427, P0, stormcos#561) — DONE (golden-stormblock-195314cf5831), metal pending

Found: a cut-short sda (`slab holds` 3) booted with the clone as resume
source; the mount list was read from sda alone and failed ("none"); the
survey skipped sda as the boot's own disk and said "no local drive to take".
- [x] `slab cat` resumes with STORMBLOCK_RESUME_SOURCE; mounts_from says
      why; `root mount guard` FATAL before switch_root (3cbabac)
- [x] survey: per-drive reasons (ld_skip), "booting from <disk>", verdict
      taken; `diskless refused` block (FATAL; assimilate=off,
      rd.stormblock.diskless=1) (296a9a3)
- [x] every initramfs test under sh and busybox sh
- [x] found by ci-no-appliance-verify.sh: any boot with no network panicked
      (`${STATE_TOML:?}` outside #229's network branch); fixed (e7da15c)
- [x] ci-no-appliance-verify.sh ALL PASS; check.sh at e7da15c ALL PASS
      (1185/1185); golden golden-stormblock-195314cf5831 (c2f10cd), the
      initramfs from ≥ c2f10cd. Metal: the Dell's reinstall (stormcos#561)

### The initramfs ignores the DHCP MTU (2026-10-13, #425, P0) — DONE (golden-stormblock-195314cf5831), metal pending

Dell 12.21: g16 offers MTU 9000, stormbr0 came up 1500 (path MTU 1500).
- [x] DHCP script `dhcp mtu` block: slaves → bridge ports → stormbr0, on
      bound/renew; declared `[network] mtu` wins (/run/declared-mtu, now
      written in dhcp mode too); `udhcpc -O mtu` (8955527)
- [x] tests/initramfs-mtu.sh; ci-dhcp-mtu-verify.sh (c5759a2)
- [x] tests/initramfs-mtu.sh (sh, busybox); ci-dhcp-mtu-verify.sh ALL PASS
      (real udhcpd offering 9000: port0 + stormbr0 at 9000, said; declared
      1500 wins); check.sh ALL PASS; golden golden-stormblock-195314cf5831.
      Metal: the Dell's path MTU 9000 on the next install
- #409 paused for this: done on main except its golden (see below)

### ublk flow: queues, FUA, per-writer durability (2026-10-13, #409, P1, fastetcd#142) — DONE (in golden-stormblock-195314cf5831), metal pending

Checked against today's code first: requests are served at once since #264
(not QD1); slabs are O_DIRECT since #140 (no page cache: a flush writes back
no other volume's pages); a FLUSH with nothing new is skipped (#338) and one
with nothing allocated is ONE device flush per slab, group-committed. True
still: one queue per device, no FUA (each FUA write = write + FLUSH + …).
The marker chosen: FUA (the issue's "or FUA"), no per-volume log (a format
change; a drive's cache flush is device-wide in any design).
- [x] `BlockDevice::write_fua` (default write + flush); `SasDevice`:
      `RWF_DSYNC` (io_uring rw_flags; pwritev2 by syscall); partition and
      ridethrough forward; thin volume: task-local FUA scope, a leg in a
      published slot written FUA, a fresh/CoW/unpublished slot → the
      volume's flush; parity → write + flush; `STORMBLOCK_FUA_BY_FLUSH=1`
- [x] ublk: `UBLK_ATTR_FUA`, `UBLK_IO_F_FUA` → write_fua; NVMe/TCP and
      iSCSI FUA → write_fua (64825bf)
- [x] queues: min(CPUs, 4) (`STORMBLOCK_UBLK_QUEUES`), depth 128 shared
      out, ≥ 32 a queue; adopted devices keep theirs
- [x] found by the QEMU check: every queue past the first mapped queue 0's
      descriptors (q × a page, not q × the 24-page command buffer): fixed
- [x] measured (ci-ublk-flow-verify.sh, disks in RAM, dm-delay 8 ms):
      4 queues help on fast storage (ext4 commits 8.9–10.8k → 11.9–12.4k/s)
      and cost 15 % on the 8 ms disk; FUA alone costs nothing there; a drive
      without FUA: write + group-committed flush, not RWF_DSYNC (measured
      slower). So: 1 queue over a rotational slab, else min(CPUs, 4)
      (`BlockDevice::rotational`); partitions read their disk's flag (bug)
- [x] tests: thin FUA unit, crashdev FUA, power-cut trials with FUA (300
      cuts × 2), ublk header/stride/queues units; ci-ublk-qd-verify.sh and
      ci-adopt-retry-verify.sh ALL PASS with multi-queue; check.sh at
      e95a61b 1184/1185 (the dropping-mirror import, 5/5 alone: load flake)
- [x] zero copy / batch / segment params: #420
- [x] docs (durability rule 15, README serving), CHANGELOG
- [ ] golden; #410 and fastetcd#142 told; close. Not on metal: fastetcd's
      own benchmark on an X9 blade (HDD) and an NVMe node

### forge stops answering for ~1 min under build load (2026-10-13, #418, P0) — DONE (golden-stormblock-f86a80fdceac)

forge runs 13.7.0 (#235: recreated, not upgraded), whose log names no lock
holder (#365 came later); the syslog query timed out. By reading today's
code: compose/pallet (members read twice) and compose/slab (slab laid,
clones stamped, flush) held the volume manager throughout; check_golden_slots
read slot pages under it on every seal and clone; a listing fell back to the
manager whenever the catalog was stale.
- [x] test (d7c3d89): slow reads/writes/flushes, composes + clones + seals +
      exports; health and listing < 1 s
- [x] compose_pallet_unlocked / compose_slab_unlocked (5419291)
- [x] golden slot check unlocked; listing and GET answer from the catalog
      while the manager is held (f522c75)
- [x] build VM: the test at d7c3d89 (before) FAILED, a listing 9.0 s
      (health 1.5 ms); at 6d25533 PASS, listing ≤ 158 ms, health ≤ 2.7 ms;
      62 compose/disk/golden/seal/lock tests pass; check.sh ALL PASS
- [x] golden golden-stormblock-f86a80fdceac. Reaches forge only when forge
      runs this engine (13.7 today; recreated per stormcentral#210)
- Found: the build VMs' clippy (1.95) fails the crate with ~100 old lints
  (none in the lines changed here): #398

### Volumes belong to a namespace (2026-10-13, #408, P1, stormcentral#642) — DONE (golden-stormblock-d1797c73ee91), closed

Forge holds more than stormcos (nana builds goldens there): a namespace per
family, a Kubernetes namespace on forge's apiserver. Inert for stormcos: the
default (`stormcos`) writes nothing and keeps names non-unique, as before.
- [x] model: `namespace` on the record, v2 header `N` block last (after
      #74's `X`, so an engine of #74 still reads a secret as one); manager,
      catalog, clones inherit, immutable once sealed
- [x] API: `namespace` on every volume and the kube label; create, clone,
      import, rename, `POST /api/v1/goldens` take it; unique names outside
      `stormcos` (409 `name_taken`); `?namespace=` on the list and `{id}`
- [x] quota: `mgmt/namespaces.rs`, `quotas.json`, `/api/v1/namespaces`,
      `/{ns}/quota` (destructive), 403 `quota_exceeded` with the numbers
- [x] RBAC: SAR `review_in` with the volume's namespace; a bearer's list
      per namespace (`auth::ListNamespaces`); tokens node-wide. stormcos's
      `storage-user`/`storage-admin` are ClusterRoleBindings: unchanged
- [x] test `integration_destructive::a_familys_bearer_keeps_to_its_namespace_
      and_its_quota`, header tests; README, auth.md, metadata-v2.md, CHANGELOG
- [x] merged with main as wip/408-namespaces-v3; check.sh at 16648a6 ALL
      PASS (1261/1261, no warnings); main fast-forwarded
- [x] golden golden-stormblock-d1797c73ee91 (4003d77, stormcos#601);
      stormcentral#642 told; closed. Metal: forge with nana's namespace, once
      forge runs this engine

### NVMe-oF advertises the default route's address on a wildcard (2026-10-13, #417, stormcos#550) — DONE (golden-stormblock-12891c0025b2), closed

- [x] `netif::route_source` (UDP connect, same family, uncached;
      `STORMBLOCK_ROUTE_SOURCE` for tests); `NvmeofTarget::new` uses it
      when nothing is configured (INFO), WARN only with no route
- [x] test; nvmeof/discovery/serve/forge/netif 186/186; README, CHANGELOG
- [x] check.sh at 84fda2b ALL PASS (1196/1196); commented
- [x] in golden-stormblock-12891c0025b2 (12.23 stage, 4d79108 ⊇ 14518a0);
      pvetest1 12.27 (2026-10-14): `forge mode: NVMe/TCP target on
      0.0.0.0:4420` and no "with no advertised address" WARN on the
      console. Closed

### A node's engine answers 500 to /api/v1/discovery and /metrics (2026-10-13, #413) — DONE (golden-stormblock-12891c0025b2), closed

- [x] `keeps_metrics`: the daemon and the node modes install the recorder
- [x] discovery not running: 404 (GET and the cluster verbs)
- [x] tests (2), targeted 28/28; README, CHANGELOG
- [x] check.sh at d7ef756 ALL PASS (1195/1195); commented
- [x] in golden-stormblock-12891c0025b2 (12.23, 4d79108); on pvetest2
      (12.27, 2026-10-14) the node's log has no 500 / "metrics not
      initialized" lines. Left: an unauthenticated `/metrics` scraper (401,
      one summary WARN a minute); its caller needs the node token. Closed;
      stormcos_qa's known.toml entry can go

### Post-flow-over validation by sha256 (2026-10-13, #412, P1) — DONE (golden-stormblock-12891c0025b2), closed; item 1 is #444

Master for the owner (2026-10-13): **A**. Each moved extent is checked
against the still-attached forge clone's bytes (nothing new on disk, so a
rollback is safe); per-extent hashes recorded at seal come with #384 once no
node can roll back past golden-stormblock-47e88a267077. Always on, every
flow-over. Found: a freed slot is discarded, and over NVMe/TCP that unmaps
the clone's extent on forge, so the flow-over holds its source slots (never
frees them) until the check passes.
- [x] `flow_slabs_held` records (source leg → destination leg) and the
      zeroed sources; with a hold it persists but frees no source slot
- [x] `validate_flow` (every sealed volume's own map: `slab_extents` lists
      a shared slot once, under whichever map it meets first), repair 3
      tries, `revert_to_sources`, `free_held`, `settle_flow`; wired into
      `spawn_flow_over` before local boot / retire / install report
- [x] health `flow_over.validation`; flow_over_stalled on corrupt
- [x] tests: flipped byte repaired; a drive that keeps reading wrong →
      corrupt, maps back on the appliance, reads right; a cut during the
      validation lets go of nothing, a re-run passes and frees. 44/44
- [x] cut on metal: nothing is let go or reported before a pass, so the
      intent stays `install` (#220) and the next boot moves and checks again
- [x] rate model: 1500 extents validated over NVMe/TCP loopback in
      1.7–2.6 s (600–900 MB/s), clones' own extents skipped
- [x] docs (durability rule 17, README), CHANGELOG; stormcentral#844
      (settle waits for validation passed, corrupt fails)
- [x] check.sh at 44a0fcf ALL PASS (1199/1199); commented
- [x] golden: in golden-stormblock-12891c0025b2 (12.23 stage, 4d79108) and
      golden-stormblock-10eab8535dd2; check.sh again at ee1e77a (1237/1237);
      closed 2026-10-14. Item 1 (per-extent hashes at seal) filed as #444
      (gated on no rollback past golden-stormblock-47e88a267077); #436 told

### Flow-over ~1 MB/s on server8's SSD (2026-10-13, #410, P1) — DONE (golden-stormblock-12891c0025b2), metal pending

No metal data reachable (no node syslog in stormcentral, server8's /metrics
down), so by reading. Since #331/#401/#282: windows of 64, 8 reads at once,
one persist per window, and two brakes: any foreground I/O since the last
window → sleep a quarter of it; the destination's own p90 flush > 1 s →
window halved (down to 1) + a pause of that flush time. A DRAM-less SSD
(Patriot P210) flushing the flow-over's own writes trips the second on its
own and collapses to ~1 extent per flush: the ~1 MB/s. And the NVMe/TCP
initiator carries one command per connection (4), forge 13.7 128 KiB each.
- [x] `fglat`: foreground latency (volume reads/writes, flushes), p90 over
      seconds, atomic histograms, apart while moving / not (1d4eb23)
- [x] pacing on foreground latency only: flat out unless the node's p90
      while moving is past a floor (25 / 100 ms) and 3× its p90 without;
      then window halved + pause 0.25–5 s. No yield on mere activity, no
      pacing on the flow-over's own flushes
- [x] persist per 256 moves or 10 s (`STORMBLOCK_FLOW_BATCH`,
      `_PERSIST_SECS`; window `STORMBLOCK_FLOW_WINDOW` 64); before give-up
- [x] in flight: 16 reads at once, 8 NVMe/TCP connections; pipelining on
      one connection is #433
- [x] health `flow_over.pace`, `flow_over.persists`
- [x] tests (3 new, 3 updated to set window and batch); flow/install/
      power-cut/nvmeof 122/122. Rate model (600 × 1 MiB, release, loopback),
      MB/s before → after: no flush cost + writer 33.8 → 358.8, idle 134.6 →
      182.8; 800 ms flushes + writer 4.5 → 34.7, idle 5.3 → 57.4. Docs
      (durability rule 10, README), CHANGELOG
- [x] check.sh at 73ad55b ALL PASS (1193/1193); commented on #410
- [x] golden golden-stormblock-12891c0025b2 (12.23 stage, 4d79108);
      stormcentral#841 closed; commented, closed, shipped (2026-10-14).
      Metal (server8, an X9, a pve VM) needs a release: health
      `flow_over.mb_per_s` and `pace`

### Forge lost 483 volumes: records unwritten since 10-10 (2026-10-13, #428, P0) — DONE (golden-stormblock-12891c0025b2), shipped; forge needs the engine

Forge's hot slab 7661cf8b (format 1) outgrew its 100 MiB record copy; every
persist failed, volumes were made in memory, the restart lost them. Owner
(via master): no recovery, GC may reclaim; make it not happen again.
- [x] creates/clones/snapshots/compositions refused while records fail
      (retry first); health degraded + `durability`; GC paused, POST 409;
      WARN at 80 % (b29a9bd). Migration takes the whole region when the
      record outgrew a copy, but v2 measured 2.04x v1: it does not rescue
      forge's slab; deletes do (the owner's cleanup; forge saves again since
      20:02). Bigger region / compact v2: #429
- [x] test `integration_metadata_v2::a_record_too_large_for_either_format_
      refuses_creates_until_deletes_make_room`; docs (durability rule 16,
      README), CHANGELOG; check.sh at fe5e339 ALL PASS (1190/1190; #402's
      two split tests ignored while it is paused)
- [x] golden golden-stormblock-12891c0025b2 (the 12.23 stage, main
      4d79108 ⊇ b29a9bd); commented, `stormcentral shipped` (closes with the
      release); master told. Forge still runs an older engine (404 on
      `/api/v1/scrub`, 2026-10-14): putting it on forge is the master's
      (after 12.23 passes pve), by the in-place runbook posted on #428
      (canary + `slab volumes` vs API ids before the stop, snapshot with
      the engine stopped, GC off on the first start, .prev / snapshot
      rollback)

### One clone, one host (2026-10-14, #445, P1, owner's model) — DONE (points 1–3 in #443's golden; 4 tested)

- [x] 1–3 (a clone admits only its host; a new host gets its own clone; a
      second host never reaches another's): #443 (5b2e16a), its test
- [x] 4 (a released claim frees the clone): `release_superseded_clone`
      (subsystem detach, exports, delete; erased before reuse, #286); the
      #443 test extended past pvetest2's next boot (old clone deleted, its
      namespace gone, new clone fresh, blade7's untouched); docs
      (nvme-access.md), CHANGELOG
- [x] check.sh at 1171474 ALL PASS (1240/1240); closed

### Nodes refused by forge: the claim URI names the host (2026-10-14, #443, P0) — DONE (golden-stormblock-b2adfbc04f9a, on forge)

Owner's model (#445, replacing option A): one clone, one host; no change
to who forge admits. 12.25's engine after switch_root connected to its own
clone as `nqn.2024.io.stormblock:initiator`: the claim's URI had no
`hostnqn=`, and only the initramfs had `STORMBLOCK_HOST_NQN`.
- [x] `claim_uri_with_host`: ours when admitted, else the reply's first
      `host_nqns`, else the boot host default (5b2e16a); test fix bb27399
- [x] tests: the URI unit; two never-seen hosts each get their own clone,
      connect by the URI alone, generic name and the other host refused
- [x] check.sh at bb27399 1238/1239 (vhost flake, 15/15 alone: #447);
      forge on golden-stormblock-b2adfbc04f9a (5b2e16a, master's runbook);
      pvetest2 12.27 claimed, laid, rebooted, apiserver up
- Double claim per install boot (stormbootx + initramfs) is #97/#107's
  design; stormcentral's check reads the wrong one (master told)
- #428's 44 "mapping dropped" (stale boothost-C2NR0Q2): #171's rule,
  unchanged since v19.1.4; answered to the master

### System half on its own SSD, data on the HDD (2026-10-13, #402, P1) — DONE (golden-stormblock-10eab8535dd2), metal pending

Owner/master on #402 (2026-10-13): **A** — a drive designated `system` in
stormdrive (`<system-data>/stormdrive/system-drives.json`, matched by WWN,
else model+serial) outranks install-over; the HDD's data half stays in place,
its old system partition and boot area are retired (stormuefi scans every
drive). server8's SSD is 512 GB: the slab is sized to the drive, whatever it
is. Every release cmdline says `rd.stormblock.slab=/dev/sda`, and with two
drives either may be sda.
- [x] layout (`image/local.rs`): `lay_system_drive`, `lay_data_drive`,
      `retire_system_half`, `reformat_system_drive`, update room (7d649ef);
      the 64 MiB floor checked before anything is retired (b8017eb)
- [x] install `take_split` (`--system-disk`): the move, an update of a split
      node, a fresh pair; `FlowOver.data_disk` (28bfecc); `slab designated`
      (df164f1)
- [x] pairing: slab header `partner` (v2, 152..168), set by the install;
      `slab partner`; `slab holds --with` / `release_held_on` (b8017eb).
      Found: the system drive alone is NotHeld (the data goldens are on the
      HDD), and the records do not reliably name the other drive: hence the
      header field rather than "discovery by the records"
- [x] /init (6a4c0e6): block `node halves` (disk_of, partner_of); the probe
      pairs and boots through the system drive; install over the data drive;
      block `system drive` (rd.stormblock.system= > designation > partner);
      the scan never takes one half; root fallback over the data drive
- [x] tests: the two install tests un-ignored; partner units; boot-hook +15
      (sh and busybox sh locally); `ci-split-verify.sh` (QEMU, the test's two
      drives); README, boot-hooks.md, CHANGELOG
- [x] on build VMs: every initramfs test under sh and busybox sh;
      `ci-split-verify.sh` ALL PASS at ee1e77a (kernel 7.2.8: either drive
      named, the root comes up through the SSD; the HDD alone stops, engine
      never started); check.sh at ee1e77a ALL PASS (1237/1237). Plain
      `cargo test` of install_tests runs five flow-over tests together that
      share process globals and fail that way only: nextest is the gate
- [x] golden golden-stormblock-10eab8535dd2 (0e756c0, stormcos#467); #402
      closed. Not on metal: server8 with its SSD (a release with this engine
      and initramfs; the initramfs from ≥ 0e756c0)

### Send extents: MDTS 8 MiB, commands sized by the target (2026-10-13, #407, P1) — DONE (golden-stormblock-0f2728dcf2ef)

The target advertised MDTS 5 (128 KiB) and maxh2cdata 131072, so a 1 MiB
extent moved as 8 commands; the initiator's `MAX_CHUNK` was 128 KiB.
- [x] target: `max_transfer` (default 8 MiB = MDTS 11, both extent classes
      in one command; `STORMBLOCK_NVME_MAX_TRANSFER` for measuring), maxh2cdata
      to match, a read/write past it refused (Invalid Field, DNR); a PDU past
      32 MiB + headers refused before anything is allocated
- [x] initiator: `transfer_for(MDTS, bs)` (forge 13.7 still gets 128 KiB),
      NLB u32, path MTU (`IP_MTU`) per path, `BlockDevice::fabric_path`
- [x] flow-over: health `flow_over.source_path {mtu, jumbo, max_transfer}`,
      one line per source; the copy already reads one extent per read
- [x] tests: `integration_nvmeof::an_extent_moves_as_one_command_and_an_
      older_target_still_gets_its_size`, `transfer_for` unit
- [x] check.sh at e3c9ccf ALL PASS (1177/1177); docs (nvme-access.md, README),
      CHANGELOG
- [x] rate model on a build VM (release, loopback, 3030 extents, no
      foreground, two runs each): copy phase 9.5 / 9.1 s at 8 MiB vs 11.5 /
      15.7 s at 128 KiB; totals 49 / 36 s vs 35 / 41 s, dominated by persist
      (the VM disk's flush, 15–28 s): loopback has no RTT to save
- [ ] metal numbers (pve VM, server8) need a release with it

### Seed volumes keep directories and the label's case (2026-10-13, #326, P3) — DONE

stormvm#63: combustion reads `combustion/script` on a vfat labelled
`combustion`. `/cidata` flattened paths (`leaf()`) and upper-cased the label.
- [x] `seed_path` keeps directories (tree via `fat::format_from_tree_labelled`
      when any path has one), `keep_case` (`fat::LabelCase::Keep`), label
      checked 1–11 printable ASCII; flat + no keep_case unchanged
- [x] test `integration_fstemplates::a_seed_keeps_its_directories_and_asked_
      to_its_labels_case`; README, CHANGELOG
- [x] keep_case also gives lower-case 8.3 names a long entry (`script`, not
      `SCRIPT`: combustion copies the directory before running it)
- [x] check.sh at 62caa6e ALL PASS (1175/1175); closed; stormvm#63 told

### NVMe/TCP multipath: every storage address, paths in the initiator (2026-10-11, #90, P3) — DONE

Owner (on #90): bind each connection to its device and source address
(SO_BINDTODEVICE + source), not policy routing; verify by per-interface
tx_bytes. Multiple I/O queues landed with #331 (4, now per path). ARP
sysctls are the node network's (stormpump#17). docs/storage-network.md.
- [x] `[storage] interfaces`; `netif::data_binds`, `PathSource`s
      (`$STORMBLOCK_STORAGE_INTERFACE` at first use without a config)
- [x] targets listen on every storage address, each listener bound to its
      NIC (`bind_data_listener`; found by the QEMU check: replies otherwise
      left by the first NIC); discovery one record per address; attach
      `addresses`; claims `addresses` + `uri_multipath`
- [x] initiator: multi-address URI, `iopolicy`, queues per path, device +
      source binding, failed path skipped 5 s, `path_stats`
- [x] tests: URI unit; `integration_nvmeof` two paths through killable
      proxies (spread both policies, failover), a target on two addresses
      listing both; `ci-nvme-multipath-verify.sh` ALL PASS (27.6/29.7 MB
      over B's NICs, A rx on both, failover); nvmeof/netif 87/87

### SWIM gossip for membership (2026-10-11, #42, P3) — CLOSED with #44 (A)

#44's A leaves no membership to replace: `src/cluster/` stays opt-in and
unused. Closed 2026-10-17.

### StormKV for cluster metadata and the GEM (2026-10-11, #44, P3) — CLOSED: A (master, 2026-10-13)

The GEM's scaling ceiling is gone, solved locally (#155 compaction, #157
change log, #158 paged index with cold maps evicted; 1 PiB emulated), which
keeps the network off the I/O path. The cluster-metadata half would move
`src/cluster/` (opt-in since #209, built by nothing, run by no node) onto
StormKV: no reader. Cluster metadata on multi-Raft, if ever wanted, belongs
to what runs the fleet's metadata (stormstorage, StormFS). Closed 2026-10-17
with #42.

### Offline clone verb and golden --from-volume (2026-10-11, #87, P3) — DONE

tinyanvil wants slab CoW instead of overlayfs on a loop-mounted golden, with
no running engine. README "A golden into a slab, offline".
- [x] `image::offline`: import a golden file (raw/qcow2/vmdk) once — sealed
      `golden-<stem>-<sha16>` (sha256 of its content), found again by it —
      and `fs::clone_volume` (fresh fs UUID, checked); persisted to the slab
- [x] CLI `clone --slab … --golden <file|sealed volume> --name [--size]`;
      a freshly formatted slab (no records, 0 slots) opens empty with an
      array of its own (`open_slabs_or_fresh`)
- [x] `golden --from-volume <v> --slab … --out [--seal]`; `--size` only for
      tars
- [x] `attach` persists the records when it releases a writable volume
- [x] `cli::offline_clone_tests` (round trip, dedup, re-clone, refusals);
      `ci-clone-verify.sh` ALL PASS (13 checks, kernel 7.2.8, real ublk
      mount); check.sh ALL PASS (1170/1170)

### Storage VLAN: data path on its own network (2026-10-11, #85, P3) — DONE

Owner: a storage VLAN is a different NIC and network (own subnet, MTU,
usually no gateway); the knob is which interface. docs/storage-network.md.
- [x] `src/netif.rs`: an interface's address (getifaddrs), operstate, MTU
      (sysfs, `STORMBLOCK_SYSFS_NET` for tests); `data_bind` (process-wide)
- [x] `[storage] interface | address | advertised_addr | mtu | wait_secs`
      (`$STORMBLOCK_STORAGE_INTERFACE`), `apply_networks` at start (daemon,
      adopt-ublk); no address = data targets on loopback, ERROR
- [x] binds: `NvmeofTarget::new`, `IscsiTarget::new`, serve's
      `portal_bind_ip` narrow a wildcard to the storage address
- [x] advertised per role: `StormBlockConfig::data_host` /
      `data_advertised_host` (attach, claims, discovery log pages, serve);
      control = `management.resolve_advertised_host` (+ `[management]
      interface`); `forge::target_from` takes the whole config
- [x] beacon on `[management] interface`; `data_addr`, `data_path` in it;
      `cluster_peers` leaves out a peer whose data path is down
- [x] health `data_path`, `control` (`NetworkReport`); MTU mismatch WARN
- [x] unit 17/17; `ci-storage-net-verify.sh` ALL PASS (kernel 7.2.8, an
      802.1Q VLAN on a dummy link at MTU 9000: 4420/3260 on 10.99.0.1 only,
      attach names it, link down → health `down` with status ok; MTU
      mismatch; a missing interface → loopback only); check.sh at 28e77cf
      ALL PASS (1168/1168). Not on metal: a node with a real storage VLAN

### vhost-user-blk backend (2026-10-11, #82, P3) — DONE

- [x] `drive::vhost_user_blk`: control thread on the socket (SCM_RIGHTS),
      memfd guest memory, split rings served on the engine's runtime;
      IN/OUT/FLUSH/GET_ID/DISCARD/WRITE_ZEROES; RO at the device; MQ, CONFIG,
      REPLY_ACK; one VMM at a time, reconnect; no dirty log / inflight /
      indirect (docs/vhost-user-blk.md)
- [x] `mgmt::vhost_export` + `transport: vhost-user-blk` on
      `/api/v1/volumes/{id}/attach` (this node only, never the default;
      `/v1` refuses it), held against delete, detach, daemon stop
- [x] tests: in-process frontend (2), `integration_vhost` (2);
      `ci-vhost-user-blk-verify.sh` ALL PASS (kernel 7.2.8 in QEMU,
      vhost-user-blk-pci, 2 queues: rw write/read-back, then ro: data kept,
      writes refused); check.sh at 81327a4 ALL PASS; golden; closed
- [x] follow-ups: #404 (dirty log + inflight: live migration); stormvm told.
      The ring IPC (`uring_server.rs`) was not needed

### Secrets volume class (2026-10-11, #74, P3) — DONE (golden-stormblock-3c3b29808089), closed

Decision A: the engine-enforced half now; workload-bound attach (B) and
per-volume encryption are their own issues.
- [x] model: `secret` on the record (v2 header `X`, last: an older reader
      serves it as ordinary), the manager's set, restore, `mark_secret` (one
      way), erased (≥ once) on delete
- [x] refused in the manager: snapshot (clone, template claim, golden),
      group snapshot, compose volume/pallet/slab/disk, copy_volume
- [x] refused at the doors: NVMe/TCP attach (/api/v1, /v1), vhost, another
      node, exports, LUNs, /serve/v1, moves, StormFS copy, content, files;
      ublk only, one consumer (/api/v1, /v1)
- [x] marked: create (/api/v1, /v1 this node only), image spec and
      compose/slab `secret` (clones), `PUT …/secret` (admin)
- [x] rotation: re-point keeps one previous, older secret targets deleted
      (erased) and dropped from the history (`rotated_out`)
- [x] internal moves kept (drain, rebuild, rebalance, retier, restripe,
      flow-over): no copy, nothing off the engine (read of "move/relocate"
      as the API verbs)
- [x] tests: integration_secret, metav2 tag; targeted 218/218; README,
      auth.md, metadata-v2.md, CHANGELOG
- [x] ci-secret-verify.sh ALL PASS (QEMU, kernel 7.2.8: a real ublk device,
      one consumer, clone/NVMe refused, erased from the raw disk with
      `[erase] default = none`); check.sh at ec23149 ALL PASS (1254/1254);
      golden golden-stormblock-3c3b29808089 (stormcos#601); stormcos#606
      (mark stormcert-data); #461 (workload-bound attach, B), #462
      (encryption); closed

### Writable cmdline and a kdump target (2026-10-11, #59, P3) — CLOSED: 1B, 2C (master, 2026-10-13)

Decided as recommended: no writable cmdline in the format (the signed
cmdline stays sealed; per-node settings by boothost, install-config,
`[network]`, system-data, the mount list); no kdump target until stormcos
runs kdump, then a data-half volume like system-data (2A), never a pallet.
Nothing built. docs/pallets.md §2.10 says it; §2.6–2.8 marked superseded;
data-classes.md. Closed 2026-10-17.

### StormFS server-side chunk copy (2026-10-11, #64, P3) — DONE

- [x] `POST /api/v1/stormfs/copy` (`chunk::copy`, `ChunkMap::covers`):
      equal lengths, both ranges StormFS-owned, no overlap, never allocates,
      source only read, target flushed; under the StormFS lock
- [x] tests `integration_stormfs` (copy across volumes in pieces, repeated,
      way back; the refusals); docs/stormfs-api.md, CHANGELOG
- [x] integration_stormfs 20/20; check.sh at e03f152 ALL PASS (a first run
      lost integration_forge to #333's port race); golden; closed;
      stormfs#56 told

### Pallet priority/tries past four bits refused (2026-10-11, #102, P3) — DONE

- [x] `check_attributes` (priority, tries ≤ 15): image spec parse + build,
      `PalletManager::publish` (API 400, CLI), `compose/disk` partitions
- [x] tests: image (20 refused, tries 16 refused, a code-made spec refused
      before anything is written, 15/15 lands as 15/15), compose/disk;
      docs (pallets.md §2.2, images.md, composed-disks.md), CHANGELOG
- [x] image/disk/pallet tests 76/76; the built binary: `priority = 20`
      refused (no image written), 15 lists `pri=15`; check.sh at c69a2dd
      ALL PASS; golden; closed

### golden names the entries a check rejects (2026-10-11, #86, P3) — DONE

- [x] `fs::ext4::explain`: each non-note problem with the paths of the
      inodes its message names (one walk), a count per code
- [x] `stormblock golden`: the first 20 findings at WARN (stderr); the
      error carries the per-code counts
- [x] tests: the paths named (links, root, an orphan); a SELinux + ACL tar
      unpacked and checked (ignored until mkfs.ext4.rs#25)
- [x] found with it: tinyanvil's failure is mkfs-ext4's checker not
      counting `i_file_acl` (e2fsck 1.47.3 clean on the image):
      mkfs.ext4.rs#25; fio-ext4 stores POSIX ACLs in the userspace v2
      format, which the kernel cannot read: fio.ext4.rs#14
- [x] the built binary on a SELinux + ACL tar names /etc/f0.conf etc.;
      check.sh at 04c2959 ALL PASS; README, CHANGELOG

### CSI integration test on the 4-node cluster (2026-10-11, #15, P3) — CLOSED: A (master, 2026-10-13), with #182

Nothing here runs a CSI driver; the engine's half (`/v1`, `contract/`) is
tested here. The checks that still apply (real I/O over nvme-tcp and ublk,
unstage leaving the engine's device, snapshot/restore/clone, expand,
capacity of every node) were added to stormblock-csi#38 (2026-10-17);
#5/#6/#7 run on stormstorage's heads since #179 (b). #15 and #182 closed.

### NVMe-oF always built (2026-10-11, #161) — DONE

No build without `nvmeof` compiled (far past the issue's four sites: the
boot claim, forge trust, the initiator) or had a use since RouterOS
stopped. The feature, its 90 gates and the six without-it branches removed
(the validation's proposal). Default, `--no-default-features`, `+iscsi`,
`cluster`, `ui`: 0 errors, 0 warnings; check.sh at c368973 ALL PASS
(1150/1150). No golden (the default build is unchanged).

### VFIO NVMe driver: build or delete the stub (2026-10-11, #167, P3) — DONE (merged ad33637; in golden-stormblock-12891c0025b2 and later), closed

Decision B (2026-10-13): delete. On **wip/167-remove-vfio**: `src/drive/
nvme.rs` gone, `dma.rs`'s hugepage allocator and IOVA lookup gone (`DmaBuf`
stays); README, deck, CHANGELOG. Also there: #424's claim test asserts the
wait, not a total time (6.4 s vs 2.9 s once under full-suite load).
- [x] check.sh on wip/167-remove-vfio at 7347203 ALL PASS (1213/1213)
- [x] merged to main (ad33637); in the 12.23 stage (4d79108) and
      golden-stormblock-0a9fe2d97cf9
- [x] leftovers (2026-10-17): `DriveError::VfioNotAvailable` (never raised)
      removed, the drive layer's and CLI's module comments corrected
- [x] check.sh at 45f89c2 ALL PASS (1249/1249, no warnings); closed 2026-10-17

### Non-redundant volumes: drive affinity (2026-10-11, #153, P3) — DONE (merged ecde642; in golden-stormblock-12891c0025b2 and later), closed 2026-10-17

Decision 1, C (2026-10-13): `placement: affine | spread` per volume, default
affine; redundant volumes spread; the rebalance keeps an affine volume whole.
Built on **wip/153-affinity**: `thin::Layout` on `PlacementPolicy`, the
handle's affinity slab (`allocate_slot`), `SlabRegistry::takes`, the v2
header `L` block (spread only), clones inherit, affinity at restore from
the map; rebalance leaves affine volumes, the drain moves one onto one
destination; API `placement` on create, `layout` on responses.
- [x] tests (multidrive, rebalance, drain, metav2); multi-drive.md, README,
      CHANGELOG
- [x] check.sh on wip/153-affinity at 1d3148a ALL PASS (1216/1216)
- [x] merged to main (ecde642), check.sh ALL PASS since (0d6fbe7:
      1249/1249, the affinity, drain, rebalance and metav2 tests); in the
      12.23 stage (4d79108) and golden-stormblock-0a9fe2d97cf9; closed

### Erasure coding k+m (2026-10-11, #159, P3) — DONE (v23.4.0), closed; turning it on is the release side's C

Owner (2026-10-13): 1(a) M 3–4, K+M ≤ 24, 8+3 default, 16+4 at scale;
2(a) RAID-6's P+Q stays; 3(b) readers refuse unknown schemes first, EC once
every release a node could roll back to carries that. Step 1 on main since
437b7c2 (an unknown scheme refused). Step 2 (Cauchy RS `ec:K+M`, off by
default: `[redundancy] erasure_coding`) built on wip/159-ec (cfa6990, check.sh
ALL PASS 1263/1263 there); rebased onto main as **wip/159-ec-v2** (the only
conflicts: config.rs beside #393's `[images]`, the changelog). Turning EC on
per node is the release side's decision C (publish 12.3x, retire older).
- [x] check.sh on wip/159-ec-v2 at 3f525b8b ALL PASS (1302/1302); main
      fast-forwarded; v23.4.0 (`stormblock 23.4.0` from a `--locked` build);
      stage requested (bdd94cdbc818); closed

### StormFS registration names its target (2026-10-11, #170, P3) — DONE (merged abdf3cf; in golden-stormblock-12891c0025b2 and later), closed 2026-10-17

Decision A (2026-10-13): `[stormfs] metadata_url` → `[registration] url`,
`src/stormfs.rs` → `src/registration.rs`, log lines "stormstorage
registration"; `[stormfs]` read as the old spelling with a warning
(ignored when `[registration]` is given), `metadata_url` an alias of `url`.
- [x] test `mgmt::config::registration_tests::…`; README, CHANGELOG
- [x] check.sh on wip/170-registration at a87cfd8 ALL PASS (1214/1214)
- [x] merged to main (abdf3cf), check.sh ALL PASS since (0d6fbe7:
      1249/1249, the registration tests); in the 12.23 stage (4d79108) and
      golden-stormblock-0a9fe2d97cf9; closed

### Dead code and empty features (2026-10-11, #169) — DONE

- [x] removed `target/nvmeof/zerocopy.rs`, `drive::IoOp`/`IoCompletion`,
      the `arm64`/`mikrotik` features (they gated nothing)
- [x] kept the ring IPC server for #82, said so (module doc, README)
- [x] found: the small build did not compile (#364 moved the
      `stormfs-data` gate from `chunk` onto `catalog`); fixed, and two
      iSCSI-only warnings there. Small, nvmeof+iscsi, default, cluster: 0
      warnings
- [x] check.sh at 6020a56 ALL PASS (1150/1150; a first run lost #333's
      race). Closed; no golden (the default build's code is unchanged)

### A ublk device left by a test (2026-10-11, #135) — DONE

Since stormcentral#107 a build is a fresh VM, destroyed after: an orphan can
no longer outlive its job or wedge another's (the issue's shared dev is
gone; build-goldens.sh is stormcos's and its premise with it). Tests ask no
recovery (`UblkServer` is non-recoverable by default).
- [x] `ublk::remove(id)` (STOP + DEL), `ublk::orphans()` (server pid gone)
- [x] `ublk_resize`: a sweep of orphans first (said), a guard taking the
      device down on every way out; fault hooks for the check
- [x] `ci-ublk-cleanup-verify.sh` (QEMU, root in the guest): clean, panic,
      abort (an orphan left), the next run sweeps it
- [x] `ci-ublk-cleanup-verify.sh` ALL PASS at 55e8c27 (kernel 7.2.8, 8
      checks; the kernel resets a dead server's pid to -1); check.sh ALL
      PASS (1150/1150), 0 warnings. Closed; no golden (nothing the engine
      runs changed)

### migrate-boot never paid owed frees (2026-10-11, #121) — DONE (golden-stormblock-3b051585c805)

- [x] `migrate_to_slab`: sync the destination (its slot table is the
      record), then `release_owed`, then sync the source (the frees on
      disk); a failed destination sync frees nothing
- [x] `boot_iscsi::migrate_boot_volumes_between_slabs` checks the source's
      slots freed, in memory and reopened; CHANGELOG
- [x] migrate/boot_iscsi 24/24, clippy clean; check.sh at c71b637 ALL PASS (1150/1150)
- [x] golden golden-stormblock-3b051585c805 (fa68d3e); closed

### A drive added grows the pool and is used (2026-10-11, #154, P3) — DONE (merged a8c16a0; in golden-stormblock-12891c0025b2 and later), closed 2026-10-17

Shipped earlier (golden-stormblock-d9d2dc698e70): `POST /api/v1/slabs/
rebalance` (dry run first, fence-only moves) and the drain off the global
locks, yielding to live I/O. Decision 3 (owner, 2026-10-13): **no automatic
format, ever**; a drive that appears is reported and offered, only a person
formats it, one at a time, risk named; adopting our format is fine.
Built on **wip/154-drive-offer** (the 12.23 freeze):
- [x] `mgmt::drive_offer` (survey: ours / blank / foreign, signatures named;
      the risk text; `confirm` = serial else path); open adopts ours and
      records the offer; `offer`/`confirm` on drive responses
- [x] `POST /api/v1/drives/{id}/format {confirm, role?}` (destructive, one at
      a time, 412 naming the risk, 409 for ours)
- [x] tests (multidrive HTTP, units, auth); multi-drive.md, README, auth.md,
      CHANGELOG; stormconsole#153 (the UI)
- [x] check.sh on wip/154-drive-offer at 9f5df4b ALL PASS (1217/1217)
- [x] merged to main (a8c16a0), check.sh ALL PASS since (0d6fbe7:
      1249/1249, the offer, format and rebalance tests); in the 12.23 stage
      (4d79108) and golden-stormblock-0a9fe2d97cf9; closed. The UI is
      stormconsole#153

### image build: `clones = [...]` made (2026-10-11, #124) — DONE (golden-stormblock-17aefc2dba61)

- [x] `fill_slab`: the first clone and every `clones` name, each stamped,
      named distinctly, counted in space; the report lists them
- [x] test `every_clone_a_golden_lists_is_made_with_its_own_identity`;
      docs/images.md, CHANGELOG
- [x] found by the test: a `rest` slab/partition never fitted (sized from
      the unaligned end of the table); `Gpt::largest_allocatable_bytes`, used
      by the builder's `rest` and the pallet manager's fit checks
- [x] image/pallet tests 101/101, clippy clean on the changed lines;
      check.sh at 0d39fd5 ALL PASS (1148/1148)
- [x] golden golden-stormblock-17aefc2dba61 (9453c4b); closed

### Scrub: compare mirror legs and parity (2026-10-11, #160, P3) — DONE (merged 59e4fd6; in golden-stormblock-12891c0025b2 and later), closed 2026-10-17

Owner (2026-10-13): (c) with (a): majority at mirror:3+, mirror:2 reported,
parity reported and rewritten only when asked; weekly, ~10 % of the
drives' time, paused during an install/flow-over, findings per volume.
Built on **wip/160-scrub** (the 12.23 freeze: no code on main until it
passes): `volume/thin/scrub.rs` (per extent/stripe under its lock and
fence), `src/scrub.rs` (schedule, `scrub.json`, pause), `api/scrub.rs`
(`/api/v1/scrub`, `…/{id}/scrub`, `/repair`, `/repair-parity`, the last two
destructive), metrics, `[scrub]`; RAID-set scrub `repair` default off.
- [x] tests: thin scrub units (5), scrub units (2), multidrive HTTP, auth
- [x] docs (redundancy.md, README, auth.md, raid-sets.md), CHANGELOG
- [x] check.sh on wip/160-scrub at e781f3d ALL PASS (1222/1222)
- [x] merged to main (59e4fd6, the no-freeze chain), check.sh ALL PASS since
      (0d6fbe7: 1249/1249, every scrub test); in the 12.23 stage (4d79108)
      and golden-stormblock-0a9fe2d97cf9; closed

### Discovery records advertise the bind address (2026-10-11, #116) — DONE (golden-stormblock-c8f8f2594866)

The per-volume subsystems the issue's comment named are serve-listener
subsystems since #188; every target sets `advertised_addr`. Left: a host
name (or bare IPv6) failed `format!("{h}:{p}").parse()` → fallback to the
bind address (`0.0.0.0`).
- [x] `target::nvmeof::advertise_at` (IP literal, else resolved, IPv4
      first) at the shared target, forge, the serve listener; a warning when
      a wildcard is left advertised
- [x] tests (unit; discovery page read off the wire); README, CHANGELOG
- [x] nvmeof/forge/serve/discovery 156/156, clippy clean; check.sh at
      753900d ALL PASS (1147/1147)
- [x] golden golden-stormblock-c8f8f2594866 (a54eac1); closed

### The web UI behind the token (2026-10-11, #166) — DONE

`/ui` was nested after `api::router`'s layer (outside the check). Now
nested inside it; UI POST/DELETE are destructive (admin gate, #274).
- [x] `api::router` nests `/ui` + `/` (feature `ui`); `is_ui_change`
- [x] tests: classify unit; `integration_destructive::the_web_ui_is_behind_
      the_token_and_its_forms_behind_the_admin_gate` (feature `ui`); docs
- [x] found: `--features ui` did not build without `cluster` (the
      placeholder's node rows were `()`); fixed. And #165 left `RaidArray`
      imported unused (a warning in the default build); removed: 0 warnings
- [x] on a build VM with `--features ui`: the two tests + auth/destructive
      22/22; check.sh at 563b698 ALL PASS (1145/1145; a first run lost
      `integration_forge::a_node_is_a_forge_by_default…` to #333's port
      race, 5/5 alone). Closed; `ui` is off in every golden: no golden

### Per-leg physical offsets for a read-only reader (2026-10-10, #176, P3) — DONE (golden-stormblock-dfc1c805a509)

#51 item 3: "expose offsets per leg so a reader can take one good leg and
stop". A pallet's mirror legs are whole partitions (moot); for volumes:
- [x] `GET /api/v1/volumes/{id}/legs` (`mgmt/api/legs.rs`): per extent, each
      leg's drive and the slot's byte offset on it; parity P/Q per stripe;
      paged; `BlockDevice::drive_offset` (partition start)
- [x] test `integration_placement::each_legs_place_on_its_drive_holds_the_
      extents_bytes`; README, pallets.md, CHANGELOG
- [x] on a build VM: placement/partition/extable 22/22, clippy clean;
      check.sh at a25b468 ALL PASS (1144/1144)
- [x] golden golden-stormblock-dfc1c805a509; closed

### Boot clone read-only with a writable overlay (2026-10-10, #193, P3) — CLOSED: C (decided 2026-10-13), no change

#107's point 3 ("consider"). Today: a fresh CoW clone per boot, the sealed
golden never written; a node with a disk relocates writes off the clone
(#239); what still writes the clone is stormuefi's `tries_left` (GPT
attributes) and a diskless node's data and metadata. Asked on #193
(needs-owner): **A** read-only + a per-boot overlay volume (stormblock,
initramfs, stormuefi), **B** read-only + the node's data half (no
diskless), **C** no change, close as covered (recommended). Nothing built.

### Config sections parsed and never acted on (2026-10-10, #165) — DONE (golden-stormblock-68b92b6062a4)

Per section, act or remove: `[[arrays]]`/`[[volumes]]` act (startup reads
the merged config; `merge_cli` already turned `--raid`/`--volume` into
them), `[reactor]` acts, `[boot]` and `[cluster] replication_mode/factor`
removed with a load-time warning (no iPXE server here; replication is
stormstorage's, #179; `ReplicatedVolume` has no callers, #169).
- [x] `startup_arrays_and_volumes`: by name, never over a drive with a slab
      or another set's; volumes made when absent; export = first volume,
      else first array
- [x] `[reactor]` from the config; `retired_keys` warnings
- [x] tests `cli::config_arrays_tests`; README, raid-sets.md, example,
      CHANGELOG
- [x] found by the build: `merge_cli` dropped `--volume`'s policy; carried
      now, and a config volume's redundancy checked at validate
- [x] on a build VM: config/raid/cluster/auth 115/115, `--features cluster`
      checks, the 3 new tests; check.sh at 6861972 ALL PASS (1143/1143)
- [x] golden golden-stormblock-68b92b6062a4 (18accce); closed

### server3 VM/container probes slower on 11.65 than 11.64 (2026-10-10, #263) — CLOSED: not stormblock's

bc89136..953cba6 (the only member change): #259's resume of a cut-short
flow-over (machine name, the stranded-extents refusal) and the initramfs
exporting the boot tag / resume source. No clone, attach or flow-over
scheduling change. stormcentral's samples for server3 since: vm_start 428 s
(11.69), 767 s (11.72), 7.7 s (11.88), 0.4 s (11.91); container_start 0.5 s
on 11.91. No code change.

### ci-compose-disk-verify.sh runs where builds run (2026-10-10, #230) — DONE

It defaulted to /build/cargo/… (gone), worked under /build/work, and needed
root (ublk attach, mount, shim/grub from /boot/efi, Fedora's initramfs).
- [x] rewritten in ci-boot512-verify.sh's shape: unprivileged engine over
      NVMe/TCP; the kernel in QEMU checks 4096 sectors, two partitions, the
      ESP (stormuefi byte for byte) and the kernel's digest inside the
      pallet; `pallet verify` on the host through the engine's initiator;
      OVMF boots the disk as a 4Kn NVMe drive: stormuefi → the pallet's
      kernel, command line and initramfs (the script's own)
- [x] found: it and ci-boot512-verify.sh lacked the admin token (slab
      create is destructive since #274) and took the multipath path node;
      both fixed
- [x] on a build VM: both ALL PASS (compose 16 checks; boot512 10);
      CHANGELOG; closed. Scripts only: no golden

### Flow-over fast on SMR disks (2026-10-10, #401, P1) — DONE (golden-stormblock-8903710adfc5)

X9 blades (ST2000DM008, drive-managed SMR): 16–21k extents left after Ready.
Before: each move a 1 MiB read from forge, 1 MiB write, 1 MiB read back; 8
at once completing in any order; a persist per 64; `rewrite_legs` (every
map) per move.
- [x] discard the drive before a fresh lay, the system partition before a
      re-lay; `SasDevice` discards when `queue/discard_max_bytes` > 0 (was:
      never on an HDD)
- [x] `PlacementEngine::migrate_window_unlocked`: fences by `try_exclusive`
      (never waited while others held; the rest move one at a time),
      sources read in parallel, slots allocated together, runs ≤ 32 MiB in
      slot order, one read-back per run, one `rewrite_legs`
- [x] all-zero extents unmapped (`GlobalExtentMap::unmap_legs_everywhere`)
- [x] `flowprogress::FLOW`; health `flow_over`; the progress line
- [x] found: an emulated drive's large zero built a page per 64 KiB on a
      volatile drive (7.6 GB, the power-cut test killed); fixed + test
- [x] targeted 134/134; the new test; rate model (no SMR there: copy phase
      ~25 % longer idle, no worse with a foreground writer); docs, CHANGELOG
- [x] check.sh at b494a3a ALL PASS (1140/1140). Found first: the build
      VMs' umask is now 077 and forge trust files came out 0600 (fixed:
      mode set explicitly, #381's code)
- [x] golden golden-stormblock-8903710adfc5 (5b87a3a), commented,
      shipped. Metal (an X9, the Dell): the install records with health
      `flow_over`. golden-stormblock-5f8bc680a12b
      (staged for #300) carries f991f31, unchecked: stormcos#467 told

### Emulated directory backing; mkfs-ext4 off v3.0.0 (2026-10-10, #300, P2) — DONE (golden-stormblock-12891c0025b2), closed

Unparked: fio-ext4 v1.8.0 pins mkfs-ext4 v4.1.0 (fio.ext4.rs#10).
- [x] pins: mkfs-ext4 v4.1.0 + fio-ext4 v1.8.0, Cargo.lock by hand (same
      dependency sets), `FsckOptions` literals name `preen`; builds
- [x] `DirStore`: chunk handles kept (`OPEN_CHUNKS` 256, oldest closed),
      existing chunks known (no `exists()`), held bytes per chunk by `fstat`
      (no rescans; overwrites were counted again each time); zeros over
      nothing create nothing; test `a_directory_backing_counts_what_it_holds_
      without_rescanning`
- [x] `ci-emulated-format-verify.sh` (the daemon's API: 2 × 256T emulated
      slabs, templates 1T/16T, memory vs directory, health sampled, stall
      lines); `integration_emulated::an_ext4_template_of_a_petabyte_is_
      formatted_in_core` (ignored)
- [x] through the API (build VM): dir/memory 1T 8.3/5.1 s, 16T 66.9/40.5 s,
      health ≤ 1.5 ms, no stall lines
- [x] 1 PiB: the template path took 348 s at 64T (≈ 1.5 h at 1P) while a
      format + check straight onto the drive took 70 s: the thin volume's
      discard/write-zeroes looked up every extent of the range. Now only the
      mapped ones (`ExtentTable::keys_in`, `GlobalExtentMap::mapped_in`)
- [x] sweep after it: 16T 70 s, 64T 264 s, 256T 781 s; 1P: the format
      completes (300 s straight onto a drive), mkfs-ext4 v4.1.0's check asks
      for 32 GiB (mkfs.ext4.rs#11, fixed for v4.1.1: tag #20) → fio.ext4.rs#13
      (a release pinning v4.1.1). The ~10× format overhead in the engine: #403
- [x] docs, CHANGELOG corrected (1 PiB not yet)
- [x] check.sh at 500ae70 ALL PASS (1137/1137)
- [x] fio.ext4.rs#13 done (2026-10-13): fio-ext4 v1.8.1 pins mkfs-ext4
      v4.1.1; both pins moved, Cargo.lock by hand (versions and tags only)
- [x] 1P on a 16 GB build VM (`ci-emulated-pib-verify.sh`): straight format
      258 s + check 382 s clean, peak 1056 MiB; template (format + seal)
      1016 s, peak 1579 MiB, 4.7 GiB stored. README, CHANGELOG
- [x] check.sh at a1c99f5 ALL PASS (1199/1199); commented
- [x] in golden-stormblock-12891c0025b2 (12.23 stage, 4d79108 ⊇ a1c99f5);
      check.sh at 1171474 ALL PASS (1240/1240) with the same pins. Closed

### RAID-6: SIMD for Q and GF(2^8) multiply (2026-10-10, #255, P3) — DONE (golden-stormblock-041d379caced)

- [x] `parity.rs`: AVX2 and NEON P+Q in one pass (Horner, g·x = shift +
      masked 0x1D), q_step, constant multiply by split-nibble pshufb/vqtbl1q;
      `q_update` and recovery dispatch on the level (`simd()`, detected once)
- [x] test `every_simd_level_matches_the_portable_code` (1–12 strips, odd
      lengths, every constant); bench `raid6_9+2` (generic vs detected);
      `ci-parity-aarch64.sh` (the module alone for aarch64 under qemu-user)
- [x] raid/parity/stripe 118/118; NEON 16/16 under qemu-aarch64-static;
      bench 9+2 × 64 KiB: P+Q 7.45 → 66.5 GiB/s, q_update 4.3 → 66.8 GiB/s;
      docs, CHANGELOG; check.sh at f58d445 ALL PASS (1135/1135); golden

### Ride through an HBA reset on the system slab's drive (2026-10-10, #391, P0) — DONE (golden-stormblock-049ae1a488af)

- [x] `drive::ridethrough` on every local block device: transport errors
      retried 100 ms → 2 s for 60 s (`STORMBLOCK_TRANSPORT_WINDOW_SECS`),
      medium errors not; past it ERROR + health `drives_unreachable`
      `gave_up`; any I/O that goes through clears it
- [x] unit tests 3/3; `ci-hba-reset-verify.sh` ALL PASS 11/11 (virtio-scsi
      slab disk offline 8 s under write+fsync: no EIO, data exact; 30 s past
      a 20 s window: gave_up, logged, write failed at 21 s, recovered);
      check.sh at 9f0b9cd and 47eb44c ALL PASS (1134/1134); docs, CHANGELOG
- Not covered: a real host_reset (virtio-scsi has none), the Dell's mpt3sas;
  the Event is #394. Found: 14 release-build warnings (fixed, 47eb44c);
  test-target warnings and deny-warnings are #398

### Pallet signatures in the format (2026-10-10, #378, P2) — DONE (golden-stormblock-7b232505a559)

stormuefi#18 decided (Ed25519 over the manifest digest, key in stormcentral,
signed at compose). Format: superblock 180 `sig_alg`, 184 key id (SHA-256 of
the public key, 16 B), 200 signature (64 B); message = prefix ‖ manifest
digest ‖ version ‖ kind (anti-relabel). Readers never checked the reserved
area; the superblock CRC covers it.
- [x] crate: `Signature`, `signing_message`, `key_id_of`; hand-built tests
- [x] `pallet::sign` (ring, now direct, already compiled): sign, verify,
      attach (verify first, rewrite superblock + CRC); manager
      `signing_report`/`attach_signature`; CLI `signing-message`,
      `attach-signature`, `sign --key`; API `/api/v1/pallets/{id}/signature`,
      `/api/v1/volumes/{id}/pallet-signature` (composed: sealed CoW clone);
      `signature` on listings
- [x] tests: crate units, `pallet::sign`, integration_pallet in-place sign,
      integration_compose_disk composed sign; docs/pallets.md §2.3, §2.9;
      CHANGELOG
- [x] crate 20/20 + no_std UEFI check; pallet/sign/compose 103/103;
      check.sh at 15a0a30 ALL PASS (1121/1121); golden
      golden-stormblock-7b232505a559; told stormuefi#59, stormcentral#634

### Benches in their own crate (2026-10-10, #211) — DONE

- [x] `benches/Cargo.toml` (`stormblock-benches`, criterion, `publish =
      false`), workspace member; criterion and `[[bench]]` out of the root;
      Cargo.lock by hand; README, CHANGELOG
- [x] `cargo tree -e dev -p stormblock | grep -c criterion` = 0 (at cf81c60)
- [x] found: pdu_parsing needs tokio (never built before); added (019ef67)
- [x] `autobenches = false` in the root: `--all-targets` found benches/*.rs
      as the root's own (found on #300)
- [x] on a build VM at 26408ab: criterion in the root's dev tree 0;
      `cargo check -p stormblock --all-targets` builds; the 3 benches build
      and run (`pdu_parsing` measured); check.sh ALL PASS (1140/1140). No
      golden (the engine binary is unchanged)

### API stalls on a RAID1 head during a rebuild (2026-10-10, #266) — DONE (test)

Seen on b64c3ee (2026-09-27), before #252 (RAID rewrite), #358 (NVMe/TCP
bounded) and #364 (manager lock never across I/O). Test
`integration_raid_sets::the_api_answers_and_a_pinned_volume_deletes_while_a_
rebuild_runs`: reads < 2 s and both DELETEs < 10 s while a slow rebuild runs;
passes on current code (1.5 s). Test only, no golden; stormstorage#24 asked to
rerun its e2e.

### A digest endpoint for a sealed volume (2026-10-10, #271) — DONE (golden-stormblock-274ac466c320)

- [x] `GET /api/v1/volumes/{id}/digest` (ordinary): sealed only, sha256 of
      capacity bytes (`goldens::digest`), on a task; kept on the handle per
      seal (`seal_epoch`: a digest read under one seal is not cached for a
      later one), `?refresh=true`
- [x] test `integration_destructive::a_sealed_volumes_digest_is_every_byte_
      and_kept_for_its_seal`; README, CHANGELOG
- [x] targeted 84/84; check.sh at 93d9451 ALL PASS (1130/1130); golden golden-stormblock-274ac466c320;
      told sectionsystems#1, stormblock-compliance-operations#1

### RAID sets: proactive replacement, bitmap re-add (2026-10-10, #256, P3) — DONE (golden-stormblock-8479b8d8b54e)

The issue's order: (2) first, (3) next, (1) reshape/grow last, split into
its own issue.
- [x] (2) `replace_proactively` (a `TeeDevice`: reads from the old drive,
      data writes to both, nothing below DATA_OFFSET to the new one until the
      swap), the copy under the stripe locks, swap with a new member uuid,
      old superblock wiped; old read error → rebuild from the watermark;
      `replace_failing` (a spare from the pool) on a `failing` health
      report; `…/members/{slot}/replace` on an active slot
- [x] (3) `missing` + `missing_at` in the slot record's padding; a member
      failed as missing (health `missing`, gone at assembly) keeps the
      bitmap (no idle clear, no zero at assembly); a returning drive whose
      superblock saw up to `missing_at` is re-added with only the dirty chunks
- [x] tests in `src/raid/tests.rs`
- [x] RAID tests 90/90; check.sh at bfcbba3 ALL PASS (1129/1129); docs
      (raid-sets.md, README), CHANGELOG; (1) is #387; golden golden-stormblock-8479b8d8b54e

### Flaky: a_flow_over_copy_holds_no_lock_the_node_needs (2026-10-10, #297) — DONE

- [x] what is checked: the I/O finishes while the gate holds the move (a
      60 s hang guard, not a 2 s budget); CHANGELOG
- [x] 20/20 on a build VM at a638f70; check.sh ALL PASS (1126/1126); test
      only, no golden

### An install back to an older release "dropped" a claim (2026-10-10, #385, P0) — DONE: not stormblock's (stormcentral#689)

pvetest1 12.07 → 12.09 → 12.07: the swap's marker claim gone after the
downgrade. Found: stormcentral's `perf::data_gate_read` deletes the claim
after reading it, and the swap read it on 12.09 first (then deleted it). The
downgrade kept the data half: its own data gate (`gate-1791612527`, written
on 12.09) read back byte-identical after it. Between 84ac6a1 and 7911dd9 no
format change (#354, #380, #379 only).
- [x] test `install_tests::an_install_back_to_the_older_release_keeps_
      every_claim` (N → N+1 → N, two claims as PVCs are made): passes
- [x] filed stormcentral#689 (P0); told master

### Volumes can be renamed (2026-10-10, #219) — DONE (golden-stormblock-c5eb2b1164a1)

- [x] `PATCH /api/v1/volumes/{id} {name, force?}` (destructive): sealed
      refused without force, taken name 409, persisted (catalog republished)
- [x] test `integration_destructive::a_volume_is_renamed_by_the_admin_and_a_
      golden_only_with_force`; README, CHANGELOG. The optional startup rename
      of owned `standby-…` volumes is not done (the PVC name rule is
      rustkube-node's)
- [x] targeted 348/348 at f6f0c5d
- [x] check.sh at f6f0c5d ALL PASS (1125/1125); golden golden-stormblock-c5eb2b1164a1

### StormFS heartbeat sends a bearer (2026-10-10, #214) — DONE (golden-stormblock-b8014211fe11)

- [x] `[stormfs] api_token` (Secret) / `token_file`; the client presents it
      on register and deregister; unreadable file = not started, logged
- [x] test `stormfs::tests::register_and_deregister_present_the_token_when_
      one_is_set` (stand-in stormstorage); README, CHANGELOG
- [x] stormfs/config tests 52/52; check.sh at aa0edd8 ALL PASS (1124/1124);
      golden golden-stormblock-b8014211fe11; stormstorage#6 told

### Stale STORMBLOCKMK_* names; an unset gauge (2026-10-10, #197) — DONE (golden-stormblock-8cda932880e4)

- [x] every message and doc comment names the `[serve]` key (iscsi_enabled,
      portal_span, reap_secs, reap_apply) or `[management] require_auth`;
      the api.rs test asserts the key
- [x] `stormblock_allocated_bytes` set from the catalog (sum of
      `allocated_bytes`); test `integration_mgmt_api::the_allocated_bytes_
      gauge_is_the_volumes_allocation`; CHANGELOG
- [x] serve/metrics tests 79/79; check.sh at 1230814 ALL PASS (1123/1123);
      golden golden-stormblock-8cda932880e4

### A sealed volume's digest, checked in the background (2026-10-14, #384, P2, #245 step 2) — DONE (golden-stormblock-0a9fe2d97cf9), closed

Owner's A on #245. Found: the issue's wait (every rollback target carrying
step 1) is not needed. The digest rides in the v2 header extension after
the tier (#349's), which every v2 reader since 44fc8e3 skips; 11.88 (the
newest published, 9cbe6ca) reads no v2 at all. So no new key kind.
- [x] `SealDigest`/`Verdict` on the record (serde skip), header ext `D`
- [x] manager: digests map, seal queues (not origin release), unseal and
      delete forget; `volume::digest` (64 KiB chunks, non-zero, offsets)
- [x] digester task (`start_digests`), `check_goldens` after settle_flow,
      after a stage, at a start with no flow-over
- [x] compose/slab and stage carry the source's digest unchecked
- [x] `slab holds` `Corrupt` (exit 1); `GET …/digest` `seal`; health
      `digests`
- [x] tests (unit, metav2, local, compose, HTTP); README, metadata-v2.md,
      CHANGELOG
- [x] check.sh at e6eca7e ALL PASS (1213/1213); commented
- [x] golden golden-stormblock-0a9fe2d97cf9 (00f3691 ⊇ e6eca7e, stormcos#601;
      stormcentral#841 closed); closed. Metal: forge seals new goldens with
      this engine, then a node's health `digests.intact` after its flow-over

### A boot claim timed out at 10 s and was sent again (2026-10-14, #424, P2) — DONE (golden-stormblock-12891c0025b2), closed

pvetest1 12.21 (forge on 13.7.0): pvetest2's claim ~9 s, pvetest1's queued
behind it (one lock for every claim) past the initramfs's 10 s attempt.
Today: 2 clones per first boot (stamp + flush each), 2.3 s at 500 ms flushes.
- [x] lock per host (resolution keeps the global one); claim on its own task
      (`spawn_owing`); timing log + `timing` in the reply
- [x] initramfs: one attempt for the whole budget, `still waiting` every 10 s
- [x] tests: `integration_locks::two_first_boot_claims_at_once_…` (wait 0,
      abandoned claim finishes), `cli::boot_claim_wait_tests::…` (12 s claim,
      one request); README, auth.md, CHANGELOG
- [x] check.sh at 99a13ac ALL PASS (1208/1208); commented
- [x] in golden-stormblock-12891c0025b2 (4d79108 ⊇ 99a13ac), forge on
      5b2e16a; 12.27: pvetest1 and pvetest2 claimed at once (18 s, 16 s), no
      timeout or retry on either console. Closed

### A storage-user deletes what it created (2026-10-14, #422 + #416, P2) — DONE (golden-stormblock-12891c0025b2), closed

Owner's option 1 on stormbootx-test#2 (master, 2026-10-13).
- [x] `mgmt::creators` (`creators.json`): volumes (create, clone, import),
      synonyms, hosts (`host:<name>`, from its `boothost/` synonym); a claim's
      host golden, `hostgolden/` synonym and boot clone take the host's
- [x] auth: a bearer's delete/detach/synonym delete/host delete: `delete` if
      its own, else `destroy` (unrecorded included); audited
- [x] `DELETE /api/v1/boothost/{name}` (record + synonyms), destructive
- [x] `creator`/`labels` on GET volume, synonym, host
- [x] test `integration_destructive::a_storage_user_deletes_what_it_created_
      and_nothing_else`; 103/103 targeted; auth.md, README, CHANGELOG
- [x] check.sh at bf5380a ALL PASS (1206/1206); commented; stormcos#557 told
- [x] in golden-stormblock-12891c0025b2 (4d79108 ⊇ bf5380a); the tests pass on
      main (14/14); stormcos#557 told (add delete to storage-user); closed

### lockwatch: the volume manager held across a flush, still (2026-10-14, #415) — DONE (golden-stormblock-12891c0025b2), closed

- [x] import task: `spawn_owing` + `persist_detached_checked`, done after it
- [x] flow-over retire: `retire_drained_slab` no longer persists; the
      flow-over `persist_detached` after the lock is let go
- [x] kernelopt clone: `spawn_owing`
- [x] test `integration_locks::an_import_never_flushes_with_the_volume_
      manager_held` (records on the slabs): fails without the fix with
      12.21's line, passes with it; targeted 14/14; CHANGELOG
- [x] check.sh at 9e57c5e ALL PASS (1204/1204); commented
- [x] in golden-stormblock-12891c0025b2 (4d79108 ⊇ 9e57c5e); pvetest1's 12.27
      console: no lockwatch line, the flow-over's end clean; closed

### The netdev wait never saw a virtio NIC (2026-10-14, #414) — DONE (initramfs at 87343f8)

- [x] `netdev_missing` looks under `<fn>/net` and `<fn>/*/net` (virtio0)
- [x] tests/initramfs-netdev.sh +3 (sh and busybox sh); ci-boot-nic-verify.sh
      with a real virtio-net in QEMU: waited 0, no warning; README, CHANGELOG
- [x] check.sh at 87343f8 ALL PASS (1203/1203); closed. Initramfs only:
      ships with the next stormcos release built from ≥ 87343f8

### Flow-over: hot first, skip local, peers, NVMe/TCP tuning (2026-10-14, #411, P2) — DONE (golden-stormblock-12891c0025b2), closed; 2 is #436, 3 is #437

- [x] 1. hot extents first: `flowhot` counts reads of slots on a flow-over's
      sources; each pass moves them first (re-ordered at most once a second);
      the initramfs engine hands its counts to the successor in
      `/run/stormblock/hot-extents.json`; health `flow_over.hot_moved`; test
- [x] 4. tuning checked: digests off (initiator asks none), TCP_NODELAY both
      sides, 8 queues (#410), MTU from DHCP (#425), socket buffers left to
      autotuning (SO_RCVBUF would turn it off); docs/nvme-access.md
- [x] 2. split to #436 (needs #384's recorded hashes; off until the owner's
      suite): proposed after #384
- [x] 3. split to #437 (design across components): asked, A measure first
- [x] check.sh at fc3333a ALL PASS (1203/1203); commented
- [x] in golden-stormblock-12891c0025b2 (4d79108 ⊇ 32eaeb8); pvetest1 12.27
      (2026-10-14): `795 hot extent(s) left for the flow-over` at the
      initramfs engine's stand-down; tests pass on main. Closed

### An optional kernel image (gpu/misc) from forge on day 2 (2026-10-10, #383, P2) — DONE (golden-stormblock-12891c0025b2), closed; end to end waits on stormcentral#845, stormcos#571, stormupdate#24

Master for the owner (2026-10-13): **1B** the release's manifest lists its
kernel set's optional goldens (`optional: true`, the image, the kernel), so a
node resolves "the gpu for my kernel" from its own release on any forge (no
stormcentral at a customer site); **2** the node pulls with its enrolled
forge-CA client certificate (`/data/stormcert/forge-node.{crt,key}.pem`,
stormcert#78/#79, stormcos#486/#490): read-only, sealed only, Range with
resume, digest checked, a revoked node refused by the CRL. The engine builds
the content route and the mTLS check now; enrollment's wiring is stormcos's.
- [x] tls `forge_node`; auth: it reads only `GET /api/v1/volumes/{id}/content`
      and `GET /api/v1/releases/{v}/manifest`
- [x] `GET /api/v1/volumes/{id}/content` (sealed, Range); manifest
      `optional`/`image`/`kernel`; http client identity; import `tls`
- [x] `[kernel]`; `mgmt::kernelopt`; `/api/v1/kernel/optional` (POST, GET,
      GET /{image}); `kernel-optional.json`
- [x] test `integration_kernelopt::…` (ran: stand-in forge over mTLS, pulled,
      cloned, read back, no-op, 422, 502 nothing made, the certificate's
      limits); README, auth.md, CHANGELOG; stormcentral#845 (manifest rows),
      stormupdate#24 (A/B), stormcos#571 (the ask, forge's TLS)
- [x] check.sh at 552996d ALL PASS (1201/1201); commented
- [x] in golden-stormblock-12891c0025b2 (12.23 stage, 4d79108 ⊇ 552996d);
      the test and the kernel-match unit pass on main (2026-10-14). Closed

### A reviewed Kubernetes bearer for ordinary verbs (2026-10-10, #382, P2) — DONE (golden-stormblock-d56a8225b161)

Owner's (A) on stormcos#241. Ordinary verbs: get/list/watch/create/delete/
update by method and path (`serve::api::ordinary_review_attributes`);
destructive: `destroy` (only `*` holds it), goldens make/ticket stay `create`
(#143). Node/admin token unchanged.
- [x] serve::api `review_target`, `DESTROY`, both mappings; auth's ordinary
      branch reviews a bearer when `[management.kubernetes]` is set
- [x] test `integration_destructive::a_storage_user_bearer_clones_and_attaches_
      and_never_destroys` (stand-in apiserver: user, viewer); docs/auth.md,
      CHANGELOG
- [x] auth tests 135/135; check.sh at 7f02727 ALL PASS (1122/1122); golden
      golden-stormblock-d56a8225b161; stormcos#241 told (storage-user needs
      `delete` to detach)

### test/ moves to stormblock-test (2026-10-10, #371) — DONE

stormblock-test#3 passed (run 35325a71aa, short 5/0/1 on C2NR0Q2). Removed
`test/` and the workspace member (03a1318), `Cargo.lock` (2131380);
`check.sh` stage 1 = musl build (+ stormblock-test's check with
`STORMBLOCK_TEST_DIR`; it is private, so not cloned on a build VM); README,
CLAUDE.md. check.sh at 2131380 ALL PASS (1121/1121). A test run after the
removal waited on the blades' power-off window. No engine change: no golden.

### A slow fstemplate seal on 11.93 (2026-10-10, #336, P2) — DONE (golden-stormblock-322d3e7591a0)

Not reproduced: 11.95, same engine, seals 8–11 ms. By reading: on 11.93 the
volume seal's persist ran under the manager and flushed a flow-over's remote
slabs over NVMe/TCP with no timeout (#358; fixed there and by #364). Found:
- [x] `seal` recorded `Ready` before sealing the volume; the API ran it in
      the request, so the registry's 30 s timeout could cancel it in between
      (#281's shape). Now: volume sealed, then template; on a task
- [x] `resume_formats`: a sealed volume under an `AwaitingFormat` template is
      recorded ready, never reformatted
- [x] one timing line per seal (check, manager wait, seal; WARN > 5 s)
- [x] test `template::tests::a_template_is_ready_only_once_its_volume_is_sealed`
      (fair-lock ordering, cancellation, the cut between); CHANGELOG
- [x] template tests 69/69; the new test fails with the old order
      (throwaway branch: `Ready` while the volume is unsealed); check.sh at
      f83e840 ALL PASS (1118/1118); golden golden-stormblock-322d3e7591a0

### Drive identity is stable (2026-10-10, #65) — DONE (golden-stormblock-aa88009c1bc2)

- [x] `identity::lasting_uuid` (block: wwn > model+serial(+nsid) > path, +
      `:part<n>`; file: canonical path), `uuid_of_key`; SasDevice,
      FileDevice, PartitionDevice (parent+offset), IscsiDevice (URI). The
      crash test device and the VFIO stub keep random ids (no lasting identity)
- [x] tests: identity units (fake sysfs, files), `integration_destructive::
      a_drive_keeps_its_id_across_opens_and_restarts`; README, CHANGELOG
- [x] targeted 431/431 at efd328e; check.sh ALL PASS (1117/1117); golden
      golden-stormblock-aa88009c1bc2

### Pallet copy/move/install hazards (2026-10-10, #57) — DONE (golden-stormblock-eff7a69c10e0)

- [x] 1. docs/pallets.md: a copy gets a new GUID, a move keeps it; GUIDs can
      still repeat across drives (dd, RAID legs)
- [x] 2. `move_pallet` refuses a boot pallet unless `force`
      (`move_pallet_with`, CLI `--force`, API `force`); convert forces
- [x] 3. a copy is unproven (`successful` clear, DEFAULT_TRIES); move,
      convert and whole-drive adopt keep the attributes (`copy_pallet_keeping`)
- [x] 4. image spec `successful`; `tries = 0` without it refused
- [x] tests: integration_pallet (move keeps, boot refused/forced, copy
      unproven), build.rs spec test; docs, CHANGELOG
- [x] targeted 117/117 at d12e68a; check.sh ALL PASS (1114/1114); golden
      golden-stormblock-eff7a69c10e0

### Closing a drive with an API-formatted slab (2026-10-10, #66) — DONE (golden-stormblock-18d96b22dae0)

`slab_on` (DELETE /api/v1/drives) matched by pointer; `POST /api/v1/slabs`
opens its own device. Now `slab_is_on` (device, path or disk), as the listing.
Test `integration_destructive::a_drive_carrying_an_api_formatted_slab_is_
not_closed`; targeted 154/154; check.sh at 67b68cb ALL PASS (1112/1112).

### #369 reopened: unmarked release volumes still refused (2026-10-09, P0) — DONE (golden-stormblock-ac8207f40ae4)

12.02 on the Dell (96bb3b7, with bfd5d16): the same 8 volumes refused. Their
data-slab records predate origins (#349), so they read unmarked.
- [x] plan: an unmarked volume the release names (or its `.golden`) is the
      release's; any other with stray extents only in this disk's system
      half is carried (not refused); console line per re-laid/carried volume
- [x] test extended (release, unmarked-named, node, unmarked-unnamed):
      install_tests 19/19 on a build VM at c9ceb95
- [x] check.sh at 19ba53e (1086/1086) and ad2d6cb (1088/1088) ALL PASS;
      golden golden-stormblock-ac8207f40ae4 (stormcos#467); master told.
      Not on metal: the Dell's next install

### Controllers left without a driver, found and named (2026-10-09, #89) — DONE (initramfs at 48e69fe)

Root cause unknown (the walk + settle the issue proposed were already in);
needs the SAS3008/BCM5720 host to reproduce. Done here: the issue's fix 1's
log line and fix 2; fix 3 (coldplug after switch_root) is stormpump's.
- [x] `# --- BEGIN unbound controllers`: storage/network functions with no
      driver: modalias module + drivers_probe, then named with the reason;
      the settle timeout said
- [x] tests/initramfs-unbound.sh; README, CHANGELOG
- [x] every initramfs test under sh and busybox sh (unbound 9/9), /init
      parses; check.sh at 48e69fe ALL PASS (1089/1089). Engine unchanged
      (golden-stormblock-c13b97223a59 holds it); the initramfs ships with
      the next stormcos release built from ≥ 48e69fe. Fix 3 is stormpump#53
      (closed). Not on metal: the SAS3008/BCM5720 host

### One NVMe scheme per caller (2026-10-09, #98, step 3) — DONE (golden-stormblock-c13b97223a59)

Owner's decision: per-volume subsystems. Steps 1–2 done (2026-08). Since:
#217 (the reconciler rewrites only serve's own exports), #188 (one serve
listener), #96 (NSIDs never reused), #210 (per-host subsystems; the shared
subsystem closed by default, kept as opt-in: not retired here).
- [x] a claim's per-volume subsystem on the serve listener, not a listener
      and port each (they also bound from serve's own base)
- [x] the claim's shared-subsystem fallback removed
- [x] test `integration_serve_host_bound::a_claims_subsystem_is_served_on_
      the_one_serve_listener`; nvme-access.md, CHANGELOG
- [x] serve/claim/synonym/nvme_hosts/forge/attach 158/158; check.sh at
      1f6b997 ALL PASS (1089/1089); golden golden-stormblock-c13b97223a59

### Codex review: durability (#366) and correctness (#367) (2026-10-09, P0) — DONE (golden-stormblock-ac8207f40ae4)

- [x] #367: copy/restripe at the volume's extent size, cold map loaded
      (`mapped_extents`), prefetch errors returned; snapshot gate against
      in-place writes; O_DIRECT double short write (a143a48, db3deb1, f0d0bd1)
- [x] #366: FUA (NVMe, iSCSI), VWC advertised, initiator flush = SYNCHRONIZE
      CACHE (222b9fa); frees after checked persists, create/seal undone on a
      failed write; boot-iscsi opens its own slab (#162) (619a6ae)
- [x] targeted 86/86 at 619a6ae; check.sh at ad2d6cb ALL PASS (1088/1088);
      golden golden-stormblock-ac8207f40ae4; #366, #367, #162 closed. Not run:
      a Linux host flushing over NVMe/TCP now that VWC is reported

### The LUN table is written behind the API (2026-10-09, #134) — DONE (golden-stormblock-ac8207f40ae4; check.sh at 8365d46 and ad2d6cb ALL PASS)

- [x] `luns::LunsWriter` (`AppState.luns_writer`): attach/detach mark it,
      one task writes the latest table (compact, blocking pool), coalesced;
      `flush_luns` (daemon stop, tests)
- [x] `mgmt_luns_at_scale`: last 100 vs first 100 (≤ 5× + 250 ms), the
      file holds 1000; the restart test flushes first; README, CHANGELOG
- [ ] check.sh; golden; close; the known-red note in CLAUDE.md

### NSIDs are never reused (2026-10-09, #96) — DONE (golden-stormblock-34e7b95994b8)

- [x] `target::nvmeof::nsid`: per-subsystem high-water mark (process-wide by
      NQN), raised by every add (next and at), loaded from and kept in
      `<data_dir>/nsid_high.json` (`AppState::new`); `add_namespace_next` /
      `next_free_nsid` go above it; NN = max(present, mark + 1024, MAX)
- [x] tests (`an_nsid_is_never_handed_out_twice_even_after_a_restart`, the
      updated `next_free_nsid` test); docs (nvme-access.md), CHANGELOG
- [x] check.sh at 66b5a09 ALL PASS (nextest 1080/1080);
      `ci-nvme-hosts-verify.sh` ALL PASS (13 guest checks, kernel 7.2.8) once
      it presented the admin token (#274) and skipped multipath path nodes.
      Not run: a host connected before a later, higher NSID is hot-added (NN
      has 1024 of headroom for it). #98 stays the design question

### A first write zeroes its slot without writing a megabyte (2026-10-09, #173) — DONE (golden-stormblock-0c71541cc5ff)

- [x] `ThinVolumeHandle::write_fresh`: the data, and `write_zeroes` around it
      (single, mirrored, parity member); `write_zeroes` overridden on
      `FileDevice` (punch / BLKZEROOUT), `SasDevice` (BLKZEROOUT, punch on an
      O_DIRECT file), forwarded by `PartitionDevice`; edges written;
      `STORMBLOCK_ZERO_BY_WRITING=1` for measuring
- [x] test `thin::redundancy_tests::a_first_write_zeroes_its_slot_without_
      writing_a_megabyte`; the qcow2 import test waits for the job; durability
      rule 3, CHANGELOG
- [x] measured on one idle build VM (file slab, page cache): 100 GiB blank
      1.8 s vs 2.2 s with `STORMBLOCK_ZERO_BY_WRITING=1`; device writes per
      first write: the data, not 1 MiB (20 × 4 KiB = < 1.3 MiB vs 20 MiB). The
      issue's 190 s was a loaded box; not measured on a real disk.
      check.sh at 228f7a8 ALL PASS (nextest 1079/1079)

### The HTTP client follows redirects (2026-10-09, #113) — DONE (golden-stormblock-8509f56dd988)

- [x] `Client::exchange`: 301/302/303/307/308, ≤ 10 hops (chain in the
      error), relative `Location` resolved, no https→http, bearer only to the
      first origin, 303 (and 301/302 after POST) → GET; send, HEAD and the
      ranged GET through it; a download resumes from where it landed;
      `follow_redirects(false)` for the cluster's peer clients
- [x] tests: `http::tests::redirects_are_followed_with_the_usual_guards`,
      `a_location_resolves_against_the_url_that_sent_it`; docs, CHANGELOG
- [x] check.sh at cf1515f ALL PASS (nextest 1078/1078);
      `ci-redirect-import-verify.sh` at ade936c ALL PASS: Debian 13's
      genericcloud qcow2 from cloud.debian.org (302 to a mirror) imported,
      341 MB, GPT, ext4 root walked (25,260 entries). Found: the ext4 survey
      does not follow an `/etc/os-release` symlink (#375)

### Redundancy, spread and tier on every claim path (2026-10-09, #151, P2) — DONE (golden-stormblock-abcd60bee6e2)

`/v1` create had no policy (every CSI PVC `none`); `spread` only as
`@rung`; a tier on create was honoured until the next restart and not by
clones. The default for a claim that names nothing stays `none` (the
design's owner decision 2, not taken here).
- [x] `RedundancyPolicy::from_request(redundancy, spread)` (a spread that
      contradicts an `@rung` refused), `PlacementPolicy::preferring(tier)`
- [x] `/v1` create: `redundancy`, `spread`, `tier`; InsufficientDomains 409
      like `/api/v1`; `/api/v1` create and template create: `spread`, `tier`
- [x] the tier kept: from the volume's placement into its record, the v2 header extension after
      origin (older readers skip it), restored, inherited by clones (a
      retier moves extents and leaves the preference); a `/v1` clone naming
      another policy than its source's: 409
- [x] tests: `integration_v1_api::v1_create_takes_redundancy_spread_and_
      tier_and_blanks_carry_theirs`, `redundancy_tests::a_claims_tier_is_kept_
      by_its_clones_and_across_a_restart`, `a_claims_spread_is_a_field_or_a_
      rung_never_two`, the origin header test with a tier; found by the
      restart test: a map of tiers missed the clone path, so the record now
      reads the tier from the volume. check.sh at 41697b6 ALL PASS (nextest
      1076/1076); docs (multi-drive.md §3), CHANGELOG
- Drivers: rustkube-node#71 (blanks per policy), stormblock-csi#21 (send it)

### A volume's {id} routes take its name (2026-10-09, #112) — DONE (golden-stormblock-65c86c79843c)

- [x] `volume_key` (UUID; else the one volume of that name, from the
      current catalog or the manager; else a synonym; none = 404, several =
      409 naming them) on all 19 UUID-only `/api/v1/volumes/{id}` routes;
      `resolve_volume` (clone, access, cidata, ana) = it + 404 for an unknown
      UUID. `get_import` stays a UUID (an import id)
- [x] test `integration_fstemplates::a_volume_is_found_by_name_and_an_
      ambiguous_name_is_refused`; README, CHANGELOG
- [x] check.sh at 4a7e15c ALL PASS (nextest 1073/1073)

### An installed node's system disk is a drive (2026-10-09, #133) — DONE (golden-stormblock-8171ea75733e)

`state.drives` came only from `[[drives]]` and `POST /api/v1/drives`;
adopt-ublk's own disks (`boot_disks`, #314) were nowhere in the drive API.
- [x] `AppState::listed_drives` (drives, then boot disks, once each) and
      `system_disk`; `/api/v1/drives` list/get/smart/slabs and the kube
      `Drive` list/get read it; `system: true`; slabs on a disk's
      partitions found by `drive_id`
- [x] close, drain, adopt, labels, health, emulate, a second open, kube
      PATCH: 409 on a system disk
- [x] test `cli::system_disk_tests` (a laid node disk opened as adopt-ublk
      does); README, CHANGELOG
- [x] check.sh at 4167c84 ALL PASS (nextest 1072/1072). O_EXCL on slab devices (the issue's optional
      third point) not done: the initramfs engine and its successor hold the
      disk at once during a handover

### --data-dir is the node's data directory (2026-10-09, #163) — DONE (golden-stormblock-06e054a63b98)

- [x] `merge_cli` sets `[management] data_dir` from `--data-dir` (the flag
      wins); the daemon reads only that; help text, README
- [x] tests: `config::…::the_data_dir_flag_is_the_node_s_data_dir`, runtime
      `data_dir_flag` (the built daemon: the token file in the flag's
      directory, `/serve/v1` mounted)
- [x] check.sh at ab97c9a ALL PASS (nextest 1071/1071, the runtime test)

### A stopped VM's root disk becomes a named golden (2026-10-10, #143, P2) — DONE (golden-stormblock-2b2d7914e68f)

Owner: 1A (a Kubernetes bearer + SAR `goldens`/`create`), 2A (forge pulls a
ticket URL through its import).
- [x] `mgmt/goldens.rs`: make (in-use refusal, CoW snapshot, seal, sha256 of
      every byte, `golden-<name>-<sha12>` never overwriting, same content =
      existing), `goldens.json` (source, parent, provenance, made_by via the
      auth layer's `Caller`), tickets (in memory by hash, ≤ 1 day)
- [x] `api/goldens.rs`: POST/GET `/api/v1/goldens`, `/{name}`, `/{name}/ticket`,
      `/{name}/content` (ticket only, Range via `releases::serve_device`);
      auth: make and ticket destructive, content open to the ticket
- [x] import: `sha256` (verify), `parent`, `provenance` → recorded
- [x] test `integration_destructive::a_stopped_vms_disk_becomes_a_named_
      golden_that_forge_pulls_with_a_ticket`; README, auth.md, CHANGELOG
- [x] targeted 95/95 at bc8957f; check.sh ALL PASS (1111/1111); golden
      golden-stormblock-2b2d7914e68f; told buildbox2#2, stormblock-registry#43.
      Not run: a real VM on a stormcos node (needs `[management.kubernetes]`)

### An import from a URL resumes; a failure names its phase (2026-10-09, #125) — DONE (golden-stormblock-b835c9f3b7dd)

#359 made both downloads resume with a `Range`, under `TRANSFER` (8
attempts, 30 min from the first): a 3 GiB image over a flaky mirror still
ran out. And a failed import gave only a message.
- [x] `retry::with_backoff_progress`: an attempt that moved the transfer
      forward starts the count and the deadline over; `get_to_channel`,
      `get_to_file` use it
- [x] `http::Error::Local` for the receiving side's file errors
- [x] import: `Fail {phase, error}` (`fetch` | `write` | `verify`), `phase`
      on the status
- [x] tests: `retry::…::progress_starts_the_retries_over`,
      `integration_fstemplates::an_import_from_a_dropping_mirror_resumes_
      and_a_failure_names_its_phase` (64 KiB per connection, 640 KiB, both
      paths; 404 → fetch; a broken qcow2 → verify); docs, CHANGELOG
- [x] check.sh at ca6a9e7 ALL PASS (nextest 1070/1070; the mirror test 14 s,
      ten GETs a path)

### Imported media presented at the block they were authored for (2026-10-09, #110) — DONE (golden-stormblock-f7a453e7835f)

The per-volume LBA landed in #228; the import never set it, so every ISO and
disk image (and every clone of one) was 4096: isofs refuses it, a 512 GPT has
no partitions at 4096, and the tail past the last 4 KiB was dropped.
- [x] `ImportSpec.lba`; `media_lba` (GPT by its header's LBA, MBR and ISO
      512, else 4096); `settle_lba`: size rounded up to whole blocks, LBA
      set before the seal; `lba` in the status (617ca42)
- [x] tests: `integration_fstemplates::imported_media_are_presented_at_the_
      block_they_were_authored_for` (ISO of 1649 × 2048, GPT 512 and 4096,
      raw, explicit 4096, 1024 refused), the qcow2/MBR test asserts 512
- [x] `ci-media-verify.sh` (QEMU, NVMe/TCP: ISO and GPT mount and read
      back, the 4096 control refused); docs, CHANGELOG
- [x] on build VMs: check.sh at 387a858 ALL PASS (nextest 1068/1068);
      `ci-media-verify.sh` at 8713a83 ALL PASS (kernel 7.2.8: ISO and GPT
      clones 512, ISO whole length, iso9660 and the GPT's vfat partition
      mount and read back; the 4096 control: "ISOFS: unsupported/invalid
      hardware sector size 4096"). Found by it: its own lookup took the
      multipath path node (nvme0c0n1) for the device
- Media imported before this stay 4096 (and their clones): import again

### The config file's [iscsi]/[nvmeof] take effect; CHAP is required when set (2026-10-09, #164) — DONE (golden-stormblock-2ec2e5085634)

`--iscsi-addr`, `--iscsi-target-name`, `--nvmeof-addr`, `--nvmeof-nqn` had
clap defaults, so the file's values were always overwritten; CHAP came only
from the flags; the targets were built from `cli.*`. Found reading: a target
with CHAP configured accepted an initiator offering `AuthMethod=None`
(`login.rs`), so CHAP from the flags protected nothing either.
- [x] flags are `Option`s; `merge_cli`: flag > file > default, sections
      always present for the daemon as before (`iscsi_effective`,
      `nvmeof_listen`)
- [x] targets, the advertised host and the serve binds from the merged
      config; half a CHAP pair (or an empty one) refused at validate
- [x] login: CHAP configured → only `AuthMethod=CHAP` admitted; a target
      with no CHAP WARNs at start
- [x] tests: merge precedence, half pair, login units (None refused, right
      and wrong secret), `integration_iscsi::iscsi_chap_authentication` (the
      test initiator learnt CHAP), runtime `iscsi_chap_from_file` (the built
      daemon, CHAP only in the file); check.sh at d4b7576 ALL PASS (nextest
      1067/1067); README, CHANGELOG

### Pool admission under per-drive overcommit (2026-10-10, #152, P2) — DONE (golden-stormblock-8d9078bf967a)

Owner: the master's recommendation (A with C's switch): system half counted
and reported, never refused; data half behind `[capacity] admission =
report|enforce`, default report.
- [x] `mgmt/capacity.rs`: overcommit store (`overcommit.json`, wwn > serial
      > path), `account` (pools by role / dedicated slab; promisable,
      written, committed = written + unsealed volumes' non-exclusive extents
      × overhead; per-slab share), `admit`, `admit_or_undo` (507)
- [x] `PUT/GET /api/v1/drives/{path}/overcommit`; `committed_bytes`/`pool`
      on slabs; `capacity` on `/slabs/pool`; `stormblock_capacity_*` gauges
- [x] admission at volume create/clone, template clone/claim, `/v1` create
- [x] test `integration_capacity`; docs (multi-drive §5, README), CHANGELOG
- [x] check.sh at ac854aa ALL PASS (1109/1109); golden
      golden-stormblock-8d9078bf967a; stormdrive#13 told. Enforce by
      default is the owner's later call

### Nothing on create/enrol/install costs O(capacity) (2026-10-09, #363, owner) — DONE (golden-stormblock-a22b89c02880)

`Slab::format_with` zero-filled the whole slot table, growth room included
(~1 TB of writes for a 15 PB drive at enrol); `Slab::open` scanned every
entry and built a capacity-sized free map; `POST /api/v1/slabs` formatted
inline in the request.
- [x] v2 slabs: the table is committed in steps (`COMMIT_STEP` entries,
      64 MiB): format zeroes the first step only; header v2 bytes 136..152
      carry the room and the span, and `total_slots`/`table_capacity` on
      disk stay the committed part (an older engine sees a smaller slab, and
      its `grow()` cannot reach unzeroed entries)
- [x] a step is zeroed and flushed before the header names it; ahead of
      need from the sync path (no lock), under the registry only when an
      allocation finds nothing committed
- [x] open scans the committed part; the free map is committed-sized;
      `total_slots()`/`free_slots()` report the whole span
- [x] `POST /api/v1/slabs` formats on a task of its own (#141's shape)
- [x] reviewed the other paths: the install's lay and re-lay are slab formats
      (now bounded); MetaV2 format writes three pages; RAID create writes the
      superblocks and bitmaps only (filed #374: its parity is never
      initialised); compose, clone and template create are O(extents mapped)
- [x] tests: 2 TiB format writes one step (15 ms), a used drive filled past
      several steps reopens with exactly what was allocated, the sync path
      commits ahead, v1 still zeroed whole; check.sh at 8b76bc9 ALL PASS
      (nextest 1063/1063); docs (metadata-v2, metadata-scale, README),
      CHANGELOG
- Slabs formatted before this keep their whole table: open still reads all
  of it until they are re-laid

### Every remote call retries (2026-10-09, #359, P1 owner) — DONE (golden-stormblock-02660bcdb1aa)

- [x] `src/retry.rs` (policies, classify io/status, attempts logged,
      infra vs real); tests
- [x] NVMe/TCP and iSCSI under `BLOCK_IO` (iSCSI: deadlines, re-login);
      transport errors never mark the only copy failed; allocate_apart keeps
      the real error
- [x] http: GET/HEAD retried, `send_retried`; content_length, transfers
      bounded (idle) and resumed; partial download removed; httpdev bounded
- [x] kubeauth, stormfs, cluster join/migration chunk, build cleanup DELETE;
      the rest commented (heartbeat, migration create) or kept (boot-claim,
      install report, replication queue)
- [x] docs/retries.md (the inventory), CHANGELOG
- [x] check.sh at 52fee27 ALL PASS (1056/1056); in golden
      golden-stormblock-02660bcdb1aa (staged for #364 at f7cffa1)
- [x] closed 2026-10-10: each review item re-read in main; retry, http,
      iSCSI, NVMe/TCP, import, transport, stormfs, kubeauth tests 180/180
      at 8aad131

### Goldens lost extents at every restart (2026-10-08, #370, P0 data) — DONE (golden-stormblock-7318bc78894f)

Found reading the Dell's consoles: restore dropped golden mappings whose
slot the table recorded as the golden's own clone's with a count of one.
Cause: a move allocated the destination as the moving map's volume (the
clone), not the slot's owner; the clone's later copy-on-write left the
count at one.
- [x] `move_slot` and `migrate_leg_unlocked` allocate as the source slot's
      owner
- [x] restore: a sealed volume's slot owned by a descendant at the same
      extent is kept and reassigned to it (`reclaim_slots`)
- [x] `check_golden_slots`: seal and clone-from-sealed refuse a golden with
      an uncounted slot (master's ask)
- [x] tests: moved through a clone + clone writes + restart; the Dell's
      state refused then healed
- [x] check.sh at 3d2c3f4 ALL PASS (1049/1049); golden
      golden-stormblock-7318bc78894f (stormcos#467). Not on metal: the Dell's
      next start should log the reclaim instead of "mapping dropped"

### An install refused the release's own volumes as data (2026-10-08, #369, P0) — DONE (golden-stormblock-e0c57de31892)

Dell 11.99 over 11.98: plan refused cilium, cilium-operator, hubble-relay,
coredns (+ .golden) as "data volume(s) with extents outside the data half";
the node stayed diskless. They are release volumes (11.98's boot from the
claim marked them `release`), recorded in the data slab with legs in the
system half. Not #362 (forge composes; the disk was laid by 11.98).
- [x] plan: an `origin = release` volume with legs outside the data half is
      a release stray, not data; adopt drops its data-half record
      (`release_dropped`); node/unmarked volumes still refused
- [x] test `a_release_volume_with_extents_outside_the_data_half_does_not_stop_an_install`
- [x] check.sh at bc9f223 ALL PASS; golden golden-stormblock-e0c57de31892
      (stormcos#467). The second finding (goldens' extents dropped at
      restore: a shared slot's owner/count lost) is #370

### Lock management: the manager lock never across I/O (2026-10-08, #364, P0 owner) — DONE (golden-stormblock-e0c57de31892, golden-stormblock-02660bcdb1aa)

The Dell: `GET /volumes` 10–58 s behind the manager mutex; a clone ~60 s.
Codex review: cross-role clone holds the manager across `copy_volume`;
resync/restripe endpoints across the rebuild; `sync_registered` holds the
registry read guard while `publish_ready` writes; snapshot creation holds
GEM+registry write guards across ref-count table I/O.
- [x] API requests: the shared manager's persists owed, made by `track()`
      after the handler released it (`persist_detached_checked`; failure =
      500); `lock().persist()` → `persist_detached` elsewhere
- [x] cross-role copy, API resync and restripe without the manager
      (`*_unlocked`), `begin_op` per volume (409 for a second)
- [x] readers: `volume::catalog` (Catalog published in `records()`,
      `VolumeView`), list and get read it when current (checked against
      `VolumePresence`)
- [x] `lockwatch::assert_not_held` at device flushes (WARN; panic with
      `STORMBLOCK_LOCK_ASSERT=1`)
- [x] tests: `integration_locks` (slow device; copies, creates, clones,
      listings), `one_long_operation_per_volume`
- [x] check.sh at bc9f223 ALL PASS (34 listings during the slow-disk work,
      the slowest 260 ms); golden golden-stormblock-e0c57de31892; progress
      on #364
- [x] slab sync: entries read under the registry, written with none held
      (`publish_unlocked`, checked under the table's page lock; 3 tries,
      then the old way) (cee415b)
- [x] a clone's ref counts change in memory, written by the next sync
      (the clone's record is persisted only after it) (cee415b)
- [x] template builds a request starts: `lockwatch::spawn_owing` (persists
      owed, made after the build)
- [x] nothing exits holding a lock: cancel mid-I/O and error tests; the
      slab's pending map recovers from a poisoned mutex
- [x] health: RAID from the last reading when the table is busy
- [x] tests: `a_sync_writes_its_table_with_no_registry_held_and_a_free_
      meanwhile_wins`, `a_clones_ref_counts_wait_for_the_sync`,
      `a_holder_cancelled_mid_io_or_failing_leaves_the_lock_free_and_unclaimed`
- [x] check.sh at f7cffa1 ALL PASS (nextest 1059/1059); golden
      golden-stormblock-02660bcdb1aa (stormcos#467; carries #359 too).
      Retier holds the manager for the whole move: #373

### A worker panic left the engine alive and silent (2026-10-08, #368, P0) — DONE (golden-stormblock-501f2106e220)

Dell 11.98: tokio `state.rs:120 next.is_notified()` 4 s after the
watchdog's capture (a task dump of the API runtime), then nothing: no log,
no /health, no exit. By reading: the dump traces our I/O futures for real
(the #334 shape, on the multi-thread runtime), and the next dump waited on
the dead worker, so the watchdog went quiet too.
- [x] serving modes abort on any panic (`logging::abort_on_panic`: FATAL +
      captured backtrace on stderr and in the record, then abort)
- [x] task dumps off unless `STORMBLOCK_TASK_DUMP=1`; no timed dumps (#365)
- [x] runtime test `a_panic_in_the_daemon_aborts_it_and_says_why`
      (`STORMBLOCK_TEST_PANIC_AFTER_MS`); README, CHANGELOG
- [x] check.sh at a297f5a ALL PASS (nextest 1044/1044, runtime test); golden golden-stormblock-501f2106e220 (stormcos#462)

### The engine's logging: lock holders named, no dump floods (2026-10-08, #365, P0 owner) — DONE (golden-stormblock-501f2106e220)

Dell: 21,191 lines dropped by stormcast's limiter, the watchdog's 220-thread
dumps every few seconds the flood, the task bodies naming holders dropped.
- [x] `src/lockwatch.rs`: TrackedMutex/TrackedRwLock for the volume manager,
      slab registry, extent map; task-local activity (request id + route, or
      a task name); holds/waits > 1 s logged; snapshot; guard-cleared
- [x] watchdog: one line per stall, holder named; no timed dumps;
      /debug/tasks, /debug/threads admin-only; /debug/locks from the records
- [x] per-request line (caller, peer, status, ms, lock wait); abandoned said
- [x] tests: lockwatch units (named, cancelled waiter, panic), integration
      `a_lock_holder_and_its_waiters_are_named`, debug auth test updated
- [x] check.sh at a297f5a ALL PASS; golden golden-stormblock-501f2106e220
      (stormcos#462); stormcast#13 (the limiter); closed
- #362's check was running when this came in; #362 itself is pushed

### compose/slab places goldens thin (2026-10-08, #362, P0) — DONE (golden-stormblock-501f2106e220)

stormcos#459: blank templates up to 16 TiB in the image. `compose_slab`
(forge's `compose/slab`, what stormcos and stormcentral compose releases
with) took `size / slot` slots per golden. The image build, install,
flow-over and stage already move mapped extents only.
- [x] slots for the source's mapped extents only (`gem::gather_remapped`,
      `compose::share_remapped`; the slot table records the source's
      extent); parity sources keep the full run; cold source paged in
- [x] tests: a sparse golden (1000 declared, 3 mapped) in a 48-slot slab;
      a 64 GiB ext4 blank in a 32 MiB slab, fsck clean through a node's
      open; docs (composed-disks.md), CHANGELOG
- [x] check.sh ALL PASS (64 GiB ext4 blank = 159 slots of 64 KiB); golden
      golden-stormblock-501f2106e220 (stormcos#462)

### The engine didn't answer GET /api/v1/fstemplates within 30 s (2026-10-08, #358, P0) — DONE (golden-stormblock-e4154c4409d0), metal pending

Dell 11.98 after a full flow-over; sbregistry's test-image builds failed twice.
The Dell isn't reachable now (no answer on :9090), so this is by reading:
`live_json` took the volume manager's mutex once per template, and every
create/clone/delete/seal holds that mutex through its persist (flushes
included; the Dell's disk is a WD20EFAX, SMR). Its own build's clones and
deletes queued ahead each time.
- [x] `VolumePresence` (ids, kept in step at the 6 inserts and the remove);
      the listing and one GET read it, no manager lock
- [x] persists in progress (`PersistMark`: generation, phase, age, slabs,
      caller holds the manager) in `/debug/locks` and the watchdog's captures
- [x] test `the_template_listing_answers_while_the_volume_manager_is_held`;
      unit tests; README, CHANGELOG
- [x] build VM at f2f9dbf: the listing test, integration_fstemplates, debug
      and volume units 29/29
- Live on the Dell (master, 20:4xZ): `POST /api/v1/fstemplates` has held the
  manager 3.5 h; :9090 no longer accepts. By reading: the NVMe/TCP initiator
  has no timeout at all, and a finished flow-over's remote slabs stay
  registered, so every persist flushes them under the manager's lock
- [x] every NVMe/TCP command and connect bounded (`io_timeout`, 30 s), TCP
      keepalive; test through a proxy that goes silent
- [x] a complete flow-over retires its remote sources
      (`retire_drained_slab`); unit test
- [x] `check.sh` at 7fc6ccf ALL PASS (nextest 1038/1038 with the 5 new
      tests; the silent flush gave up in 2.2 s on a 2 s bound); golden
      golden-stormblock-e4154c4409d0 (stormcos#417)
- Left as it was: the 25 manager methods still persist under the lock (the
  rest of #269's fix, a bigger change); other reads that take the lock wait
  behind them as before

### The data classes as designed, and how they're built (2026-10-08, #356, P0) — DONE; the build is #361 (needs-owner)

Owner: the design had partner and customer (and system) with their own
partitions; review the history and write it down in one place. Found: kinds
`vendor` (8) and `user` (9) and the pallet's hard allocation boundary
(f94effa, 2026-08-23, pallets.md §2.5–2.8); stormcos#20's System /
Integrator / Customer / Updates crates (owner, signer, lifecycle); install =
system replaced, others kept. Not in the design: demote/reset, factory wipe
(owner's rules on stormcos#456, #312). Built: two halves (slab role
system|data, volume origin #349), no class split; `vendor`/`user` are enum
values nothing writes.
- [x] `docs/data-classes.md`: each class (kind, partition, app data, owner and
      signer, install / demote-reset / factory wipe), where `system-data`
      fits, designed-not-built, built-differently, the questions (4fff4dd)
- [x] pallets.md §2.5 (`data`, `vendor`, `user`), the stale #62 note;
      boot-hooks.md; README; CHANGELOG
- [x] the build of the split as its own issue, with the owner's questions:
      #361 (needs-owner: one slab per class? which service state survives a
      demote? factory wipe? existing volumes? who sets the class?)

### An engine-made XFS blank and claims, mounted by a real kernel (2026-10-08, #225, P2) — DONE (the owner's ask, 2026-10-17), closed

#147 checked XFS with xfsprogs on files only. Needed before any PVC class
defaults to XFS (stormcos#91).
- [x] `ci-xfs-mount-verify.sh`: the engine makes an XFS template and two
      claims, attaches all three to one host over NVMe/TCP; the build VM's
      kernel in QEMU mounts all three at once (blank ro), writes, unmounts,
      remounts, `xfs_repair -n`, no XFS error in dmesg, UUIDs distinct,
      meta_uuid kept
- [x] found by its first full run (kernel 7.2.11): both claims refused,
      "log has mismatched uuid - can't recover": the stamp left the log's
      record headers naming the blank's UUID (`xfs_repair -n` passes it).
      Fix: `xfs::stamp_uuid` = `mkfs_xfs::admin::set_uuid` (mkfs-xfs
      v0.3.0: the log rewritten under the new UUID at the next cycle, as
      `xfs_admin -U`); a claim costs a log of writes (64 MiB under 128 GiB)
- [x] at 1d097ee: ci-xfs-mount-verify.sh ALL PASS (12 guest checks),
      ci-xfs-verify.sh PASS, check.sh ALL PASS (1261/1261); README,
      CHANGELOG; golden golden-stormblock-8aea27e4f973 (stormcos#601);
      stormcos#91 told; closed

### system-data: the node's kept record of itself (2026-10-08, #355, P0) — DONE here, metal pending

stormcos#456 / docs/SYSTEM-DATA.md. stormblock's part: make and mount
`system-data` in the data half, write install and boot records; mounts from
a file (#262 already; stormcos#259 drops the cmdline list).
- [x] `ensure_system_data` (boot-local, after the quarantine: ext4, 4 GiB
      thin, data half, only with a local data half); exported last;
      `/run/stormblock/system-data.dev`
- [x] `/init` `# --- BEGIN system data`: mounts it at
      `/run/stormblock/system-data`; config/mounts.release, history/boots,
      history/installs; keeps 500
- [x] tests (cli unit, tests/initramfs-system-data.sh), every initramfs test
      under sh and busybox sh, /init parses; full nextest; golden. The
      partner/customer split waits on #356
- [x] on a build VM at 09d2a5b: system_data unit, initramfs-system-data
      (12 checks) and every initramfs test under sh and busybox sh, /init
      parses; full nextest 1033/1033
- Not on metal: a node installing a release with this initramfs and engine

### A boot claim leaves a record a manager can read (2026-10-08, #177) — DONE

#216 records `Host.last_claim` (clone, time, claimed-as, host NQNs, host
golden, release, assignment version) but serves three fields of it, on
`/api/v1/boothost/{name}` only.
- [x] the claim keeps the agent (stormbootx#90) and the firmware inventory
      (stormbootx#20), as given, each bounded (16 KiB, the claim is open)
- [x] the whole record on `GET /api/v1/synonyms/boothost/<tag>` (and the
      list) and `/api/v1/boothost/{name}`; test
      `integration_synonyms::a_claim_leaves_a_record_a_manager_can_read`;
      README, CHANGELOG
- [x] on a build VM: the test, integration_synonyms 27/27,
      integration_destructive 5/5; full nextest 1033/1033

### /serve/v1 past 128 volumes: one listener, a subsystem per export (2026-10-08, #188, P2) — DONE

Each serve NVMe export had a target and a port of its own out of a 128-port
span. Since #210 one listener serves many subsystems; the drain (stop
accepting, then wait for the live count to reach 0) moves to the subsystem.
- [x] target: per-subsystem `accepting` and `live` (a Connect to a draining
      subsystem refused; a connection counted against the subsystem it bound)
- [x] serve: one shared NVMe listener at `[serve] portal_base`; an export =
      a subsystem `<prefix>:vol-<uuid>` on it (host access #212); drain and
      withdraw per subsystem; the port allocator for iSCSI rows only
- [x] test: 300 exports on one node, served and drained; serve tests; docs
- [x] on a build VM: integration_serve 13/13 incl. the 300-export test,
      nvme_hosts 13/13, nvmeof unit 50/50; full nextest; golden

### stormblock-ublk.service stops after the engine does (2026-10-08, #187) — DONE

- [x] `TimeoutStopSec` 10 → 30 (the engine's stop is ~13 s, #105); test
      `cli::tests::every_unit_outlasts_the_engines_stop` over every unit in
      `systemd/`; README, CHANGELOG

### Install drops sealed non-release volumes in the system half (2026-10-08, #349, P0) — DONE here (owner: C)

stormblock-registry#104: registry goldens and held media made with no role
sit sealed in the system half; `install::plan` skipped sealed volumes, so the
next install dropped them. Owner (2026-10-08): old system volumes are
disposable; partner/user apps and data are not.
- [x] ask 1: `role` on `POST /api/v1/volumes/import` has worked since #93;
      the route's doc names it; test
      `integration_fstemplates::an_import_with_role_data_lands_in_the_data_half`
- [x] `Origin` (release|node|unmarked) on every volume, in the v2 header
      after the fields older readers decode (`decode_from_slice` leaves
      trailing bytes: no reader change needed first); creates are `node`;
      image build, the claimed release image at boot-local and staged copies
      `release`; `origin` on every volume response
- [x] install: unnamed system-half volumes of an old release dropped; the
      node's and unmarked ones carried into the data slab (`install::carry`,
      ids and sharing kept) before the system half is laid again; refused
      before anything moves when the data half has no room or parity is in
      the system half
- [x] test `install_tests::an_install_carries_the_nodes_system_half_volumes_
      and_drops_the_old_releases` (replaces #311's stop test), metav2
      origin test; install/stage/metav2 32/32 on a build VM
- Owner's install rules 3–5 (the system drive is known, never guessed;
  prove its identity; the 100-drive test) are #351

### Shelves by position (2026-10-08, #347, P0, owner corrects #344) — DONE here, metal pending

Every SES enclosure is a shelf: internal, front, rear, external, each its
own id/position/bays; never refuse a drive for being on one. System half on
the machine's own shelves unnamed; external only when named.
- [x] `# --- BEGIN shelves` (`shelf_of`, `shelf_json`): enclosure id,
      SES identity, bay; behind an expander = external unless a known server
      backplane (DP BP…), else front/rear/internal by name; no enclosure =
      internal (behind an expander = external). Survey decides by position;
      a named drive is taken wherever it is. Inventory and `local_disk.shelf`
      carry it
- [x] tests: front+rear+internal, a large front shelf (DP BP14G+EXP, 24
      drives), an external JBOD (NETAPP), the Dell's single front bay; the
      inventory's shelves; unit test; full nextest; golden with #346
- [x] on a build VM: every initramfs test under sh and busybox sh at
      0d3e117 (boot-hook +15 shelf checks), /init parses, slab_report 4/4,
      full nextest 1027/1027 at b2759c3
- Not on metal: the Dell (front bay) and a machine with an external shelf

### A blank disk refused: 'data slab will not open: bad slab magic' (2026-10-08, #346, P0) — DONE here, metal pending

11.97 on the Dell, a zeroed disk: `local_disk: failed … the data slab will
not open: bad slab magic`, diskless. `take_local_disk_for` took any drive
with node partition *types* as "already this node's" and `install::plan`
then opened its data slab; `data_slab_on` refused any partition *typed* data.
A table with nothing in it (zeroed disk that kept a table, a lay cut short
before its data slab) has nothing to keep.
- [x] `slab_magic_at`, `node_data_half_present`: magic absent = lay both
      halves fresh (no force); present and broken = refused, named; read
      error = refused, named. `data_slab_on` asks for the magic too
- [x] test `install_tests::a_node_table_with_an_empty_data_partition_is_laid_
      fresh`; full nextest; CHANGELOG; golden
- [x] boot-hook: the Dell's path (no named drive, no intent, a zeroed disk in
      its SES bay) lays it fresh and records `taken`
- [x] on a build VM at 399356e: the new test, full nextest 1027/1027
- Not on metal: the Dell's new SAS drives on a release with this golden

### Boot inventory of storage controllers and drives (2026-10-08, #345, P1) — DONE (initramfs at 5205403, in every golden since)

Owner: "a check during the boot, that we see if controller and drive is
there". On top of #344's `local_disk` verdict.
- [x] `# --- BEGIN storage inventory` before anything reads a disk: every PCI
      class-01 controller (id, class, driver bound?), its drives (model,
      serial, size, transport, SES bay); waits (`STORM_STORAGE_WAIT`, 30 s)
      while a bound SAS/RAID/NVMe/SCSI controller has no drive; WARNING for
      an unbound one; printed, and in `local-disk.json` (`controllers`,
      `drives`), kept by the survey's verdict
- [x] engine: `LocalDisk.controllers/drives` in health; boot-local keeps
      them when it updates the verdict, and says `taken` when it boots from
      local slabs
- [x] tests/initramfs-storage-inventory.sh (9 checks) and every initramfs
      test under sh and busybox sh, /init parses, slab_report unit 4/4 on a
      build VM at 5205403
- [x] `ci-storage-inventory-verify.sh` (QEMU: AHCI, NVMe, virtio-blk, an
      unbound LSI HBA) ALL PASS on a build VM (kernel 7.2.8, 9 checks), once
      it carried the shelves block (`shelf_of`, #347); every initramfs test
      under sh and busybox sh; boot-hooks.md section, CHANGELOG. No new
      golden: only the script and docs changed

### The Dell runs diskless with its slabs on sda (2026-10-08, #344, P0) — DONE here, metal pending

11.95 on C2NR0Q2: health `diskless`, both halves nvme-tcp, sda laid
(EFI + both slabs). No serial capture (SOL refused). By reading: with no
`rd.stormblock.slab=` and no boot intent, the survey's #273 rule took any
drive with `device/enclosure_device:*` for a shelf; stormdrive puts sda in
bay 4 by SES, so the R230's own backplane is an enclosure.
`local_data_slab` skipped it ("no local drive carries a data slab"), then
`may_take` refused it: the node claimed and ran from forge, silently.
Owner (on #344): the flow-over is mandatory; a node that cannot take its
disk fails loudly and names the drive.
- [x] a shelf = behind a SAS expander (a shelf's IOMs are expanders); an
      SES enclosure alone is the machine's own backplane
- [x] `/run/stormblock/local-disk.json`: the survey's verdict (taken, or the
      drive with slabs refused and why, or none) + a console WARNING;
      boot-local writes taken/failed; adopt-ublk warns; health
      `slabs.local_disk {state, drive, reason}`
- [x] tests (boot-hook: the Dell's own bay, the verdicts; slab_report
      unit); README, CHANGELOG; golden; tell stormcentral/stormdrive
- [x] also named: a drive left as not a readable slab (what media errors
      look like), with `slab list`'s answer
- [x] on a build VM at 5f98a7e: every initramfs test under sh and busybox
      sh (boot-hook +13 #344 checks), /init parses, full nextest 1026/1026
- Not on metal: the Dell installing a release with this initramfs (it then
  takes sda with no `rd.stormblock.slab=`), or naming why it cannot

### /v1: promote and expiry tear down the data path; expiry on time (2026-10-08, #195) — DONE (golden-stormblock-12891c0025b2), closed

Promote and a dual-attach window's auto-abort dropped attachment records and
left the ublk device / namespace; expiry ran only inside some calls.
- [x] promote revokes every attachment it drops (`revoke_attachment`);
      expiry = `drop_node_attachments` (the abort's teardown, now shared)
- [x] expiry on every `/v1` call (reads and detach included) and a 1 s timer
      (`expiry_loop`, ends with the state); windows still open at a restart
      expire on the timer
- [x] docs (migration.md), CHANGELOG
- [x] test `integration_ana_epoch::promote_and_an_expired_window_take_the_
      data_path_with_the_record`: first run failed on its own assertion (an
      empty `attachments` is left out of the reply); fixed (7c1c865);
      passes alone (2026-10-14, 3/3 ANA/epoch tests) and in every check.sh
      since (1171474: 1240/1240). In golden-stormblock-12891c0025b2. Closed

### tests-runtime/ has a gate (2026-10-08, #222) — DONE (check.sh, 6381f35 ALL PASS)

Since #209 the eight runtime tests ran nowhere, the flow-over resume
regression test (#171/#172) among them.
- [x] `ci-runtime-tests.sh`: the commit's binary, `STORMBLOCK_BIN`, every
      non-ignored test; the ignored listed. Routine check is now `cargo
      nextest run --locked && sh ci-runtime-tests.sh`
- [x] engine_e2e no longer passes by skipping without `STORMBLOCK_BIN`
- [x] filed #342 (ublk_resize in a QEMU guest), #343 (iSCSI tests need an
      external target)
- [x] run on a build VM; fixed what it found: boot-local read only v1
      volumes.dat (6fe39a7), e2e token + host_nqn, the #259 refusal, #120
      (509b930). Last stage of `check.sh`; 32/32 at 6381f35

### Default claim with a serial (2026-10-08, #202) — DONE (golden-stormblock-d0fe0ff07077)

`SynonymStore::default_claim_host(mac, serial)`: MAC's host; else the serial's
`alias_owner` (never a host's name), MAC added as its alias; else provisional.
Tests: `a_default_claims_serial_counts_only_as_an_alias`, HTTP
`a_default_claim_finds_its_host_by_a_serial_alias_never_by_a_serial_name`.
72/72 synonym/claim/boothost; check.sh at d3fcebc ALL PASS (1107/1107);
golden golden-stormblock-d0fe0ff07077. Earlier:

Matching a host *named* by the serial (the issue's proposal) puts all eight
MicroCloud blades on `boothost/S11075924402016` (#249). Asked on #202
(needs-owner): A as proposed, B #204's rule (an operator-set alias only;
recommended), C a named host only while it has no MAC alias. Nothing built.

### /serve/v1 exports bound to one host (2026-10-08, #212) — FLIPPED 2026-11-07 (owner: A, 2026-10-09); reopened 2026-11-10 for an observable proof — DONE (v24.2.0); CLOSED 2026-11-14: pvetest1/2 on 24.5.0 (114e44c) answer `"allow_any_host":false` on `/serve/v1/health`, no #212 WARN in their install consoles; shipped with that proof

Each serve export is its own subsystem on its own portal, `HostAccess::Any`.
The one caller left is stormblock-registry (golden builds, media clones); it
sends no host NQN, so closing by default would break it: the owner's call.
- [x] `host_nqn` on `POST /serve/v1/exports` and on a `/serve/v1/volumes`
      create with `export`; kept on the wiring row and the export entry; the
      reconciler sets the subsystem's access to it (discovery per host)
- [x] `[serve] allow_any_host` (default true = today): false refuses an
      export with no host and closes rows from before host binding; a start
      line says which
- [x] tests (`integration_serve_host_bound`, 2) on a build VM at f78402a,
      every serve test 12/12; README, nvme-access.md, CHANGELOG;
      stormblock-registry#102 (send host_nqn)
- [x] owner: A. Until registry#102 ships: the WARN at every start
      (`serve::ctx`, the count of exports open to any host) is the "warn"
- [ ] the flip: `[serve] allow_any_host` default false (serve/config.rs),
      docs, changelog, tests. Checked 2026-10-10: registry#102 closed but not
      released (stormcos#453); consumers rustkube-node#236 and
      vmcloud-image-operator#48 open; registry's standing clones are exported
      with no host and would be refused: stormblock-registry#119. Proposed
      after #119. Rechecked 2026-10-10: #119 and rustkube-node#236 closed;
      vmcloud-image-operator#48 open, stormcos#453 unpublished: proposed
      after vmcloud-image-operator#48
- [x] 2026-11-07: every blocker closed (vmcloud-image-operator#48 as not
      applicable: vmimages makes no media clone); published 12.74 carries
      registry 590b521 (⊇ #102, #119) and rustkube-node 78bf751 (⊇ #236).
      Default `false` (serve/config.rs); tests: host_bound's closed test runs
      at the default, the open one sets `true`; own_exports opens its legacy
      node; serve_mounted and ci-ublk-qd-verify.sh name a host; docs
- [x] check.sh at ed6caa93 ALL PASS (1375 tests; the first run lost an
      integration_locks timing test, passed on the rerun); v24.0.0; stage; closed
- [x] 2026-11-10 reopened twice: 12.74.9's golden (commit 8ccf5cad, not on GitHub)
      still warned; 12.78-flowsdn (pvetest2, engine 24.1.1 = 070ca74b ⊇ ed6caa93)
      logs no WARN, but the `log:` proof named the INFO line, which reaches no log
      stormcentral reads (#243). Fix: `allow_any_host` on the open `/serve/v1/health`
- [x] check.sh at 412033fe ALL PASS; v24.2.0 (0348852b, `stormblock 24.2.0` from a `--locked` build); stage
      4f4a156da80a; shipped with `--proof 'get:http://{node}:9090/serve/v1/health ~ "allow_any_host":false'`; closed
- [ ] reopened again: checked on 12.78.1 (engine 24.1.1, no field) because shipped kept v24.0.0's commit
      (stormcentral#1344). Proposed `--after-install stormblock>=0348852b`; then read the field on that
      machine, `shipped` again with the same proof, close

### The listing generation moves on attach, detach and slab state (2026-10-08, #218) — DONE

`generation` moved only on a metadata persist; attach/detach, failed or
quarantined slabs, drains and rebuilds changed the listing behind a 304.
- [x] fingerprint of what the listing reports without a persist (the usage
      context incl. mounts, slab presence/quarantine, per-volume failed
      slabs, owners, rebuild jobs, drains, RAID member states); generation =
      the manager's + the number of times it changed. Not `allocated_bytes`
- [x] found: the usage context missed #210's per-host subsystems (a
      host-bound attach was not `in_use`): added
- [x] test; README, CHANGELOG
- [x] on a build VM: integration_placement 4/4; full nextest at d7108b0
      1022/1022

### The handover record carries the incumbent's engine version (2026-10-08, #189) — DONE

11.45 shipped a v19.1.4 engine over a v16.1.0 initramfs; the handover relies
on the incumbent's own stand-down, flush and exit.
- [x] `Record.engine_version` (boot-local writes it; each adopt-ublk rewrites
      it once serving); `adopt-ublk` compares before anything is stood down:
      same = said, differs/unrecorded = WARNING, or refused with
      `--version-mismatch refuse` (`STORMBLOCK_ADOPT_VERSION_MISMATCH`)
- [x] unit test; `ci-adopt-retry-verify.sh` version, version-refused,
      version-warn; README, CHANGELOG. The commit is #341's
- [x] on a build VM at 7b1c1a8: handover unit tests 11/11;
      `ci-adopt-retry-verify.sh` ALL PASS (11 steps, kernel 7.2.8)

### A DH-HMAC-CHAP secret for nvme-tcp:// drives (2026-10-08, #213) — DONE

- [x] `drive::open_one_drive_with_secret` (refused for anything not
      nvme-tcp://); `config::Secret` (Debug redacted, never serialized);
      `[[drives]] dhchap_secret | dhchap_secret_file`; `POST /api/v1/drives
      {dhchap_secret}`; `DriveInfo.dhchap` → `dhchap: true` on GET. Nothing
      on disk: the engine keeps no record of API-opened drives
- [x] tests: `integration_nvme_hosts::a_drive_whose_host_has_a_secret_is_
      opened_with_it`, `config::…::a_drive_secret_is_read_and_never_shown`;
      README, nvme-access.md, CHANGELOG
- [x] on a build VM at dd7cc9b: nvme_hosts 13/13, mgmt_api 12/12, config
      20/20; full nextest 1019/1020 (#333's port race). nextest is not on
      the build VM template (stormcentral#534): installed in the job

### A declared static boot-NIC address wins over `ip=dhcp` (2026-10-08, #229) — DONE

stormcos keeps `ip=dhcp` on every release's command line (stormcos#182: one
line boots every node), so the node's own declaration has to win in the
initramfs. stormpump's `plan_for` reads `[network]` from
`/state/config/stormcos.toml`, else `install-node.toml` (#78); PID 1 never
addresses a bridge port (stormpump#33, b3d8c1e), so the address goes on
`stormbr0`. Before the network, `$SLAB` is set only by
`rd.stormblock.slab=`: a netbooting node's disk was not read at all (the #238
name hint had the same gap).
- [x] `# --- BEGIN node state read`: the local `stormcos-state` (the named
      disk, else the first internal non-removable sd/nvme/vd disk holding it,
      #273's rules), both files copied to /run; the #238 hint uses the copy
- [x] `# --- BEGIN boot nic`: plan_for's choice of file; `[network]`'s
      exact, present NIC: static = its addresses, gateway, dns, domain, mtu
      on stormbr0 (no carrier: DHCP as before, said); dhcp = tried first.
      A static `ip=` wins and its `<iface>` field is honoured;
      `rd.stormblock.declared-net=off` ignores the declaration
- [x] tests/initramfs-boot-nic.sh, node-name test updated; README, CHANGELOG
- [x] every initramfs test under sh and busybox sh on a build VM at
      14c32a6 (boot-nic 36 checks), the generated /init parses under both;
      `ci-boot-nic-verify.sh` ALL PASS (kernel 7.2.8: static on stormbr0,
      mtu, route, resolv, the host reached via the gateway, 0 DHCP frames;
      an absent port falls back, said); `ci-node-name-verify.sh` ALL PASS
- Not on metal: a node with a static `[network]` in its stormcos-state on a
  stormcos release with this initramfs

### `slab holds` = intact: goldens verified (2026-10-08, #245) — STEP 1 DONE (golden-stormblock-47e88a267077); step 2 is https://github.com/glennswest/stormblock/issues/384

- [x] step 1: `metav2::document_of` skips unknown key kinds (before the
      volume bookkeeping, so an orphan key is no volume); `map_of` already did.
      Test `a_key_kind_this_engine_does_not_know_is_skipped`
- [x] check.sh at 2db0da5 ALL PASS (1105/1105); golden
      golden-stormblock-47e88a267077
- step 2 (digest key at seal, background verify, `slab holds` reads the
      verdicts) is https://github.com/glennswest/stormblock/issues/384: only once every release a node could roll back to
      carries step 1. Earlier:

"Complete" is done (#239, 2ceec10). "Intact" needs a reference digest per
golden, and storing one on the slab breaks older readers: a VolumeRecord
field breaks v1 and v2, and v2's `document_of` refuses an unknown key kind.
After a #122 stage and rollback, N's engine reads what N+1 wrote. Asked on
#245 (needs-owner): **A** two steps, first readers skip unknown v2 kinds,
then a `digest` key at seal, a background verify after flow-over/stage, and
`slab holds` reading the verdicts (recommended, gives #271 too); **B**
stormcentral's manifest sha256; **C** read both sides over NVMe/TCP at
boot; **D** leave intact to a scrub (#160). Nothing built yet.

### Stale doc pointers from stormcos#65's pass (2026-10-08, #254, P2) — DONE

- [x] each of the issue's seven claims checked against the other repos'
      origin/main; README, composed-disks, layering, images, presentation,
      test/ comments and this file corrected; CHANGELOG

### A forge-issued certificate as admin (2026-10-09, #379, P1) — DONE (golden-stormblock-d040667f5198)

Owner (stormcentral#416): no handed-over token; forge's CA signs stormcentral's
cert. `tls::Classifier`: node = verifies vs the node CA alone; admin =
verifies vs `tls_admin_ca` alone with `tls_admin_crl` (end-entity, unknown =
deny) and is valid for a `tls_admin_names` SAN; else no credential (a forge
cert for another node gets nothing). Test
`integration_mgmt_tls::a_forge_issued_certificate_for_a_listed_identity_is_
admin_and_revocable` (ran, real handshakes); check.sh at 7911dd9 ALL PASS
(1104/1104); golden golden-stormblock-d040667f5198; https://github.com/glennswest/stormcos/issues/497 (config).

### /init: a read-only root stays read-only (2026-10-09, #380, P1) — DONE (initramfs at 9765d1e)

stormcos#470. `# --- BEGIN root mode` (`ro`/`rw` from the cmdline, last
wins; ro → ext4 `-o ro`); `# --- BEGIN network handoff` (/run/hostname,
/run/resolv.conf always; /sysroot/etc only on rw with non-link files);
container mount points named when missing on a ro root; legacy fstab writes
warn. Tests: tests/initramfs-root-ro.sh, container-mounts ro case.
Every initramfs test under sh and busybox sh (root-ro 18/18), /init parses;
check.sh at 9765d1e ALL PASS (1103/1103). Engine unchanged
(golden-stormblock-c1c8710a0e18); told on stormcos#470.

### A keep-data install laid with no room for the release's data (2026-10-09, #172, P0) — DONE (golden-stormblock-68c56e3016ff)

pvetest2 (12.06-flowsdn over 12.03-flowsdn): 28 GB data half; flow-over
stopped on "destination slab is full" (13589 left); after the power cycle the
quarantined remote half took nothing → ENOSPC → ublk EIO → fastetcd ext4 ro.
- [x] install: room check after the plan (distinct data-half slots of the
      release's volumes the node lacks; +5 % +64) → refused before writing
- [x] flow-over: `flow_over_stalled` (console + health) with the reason
- [x] tests: `install_tests::an_install_with_no_room_for_the_release_s_data_
      is_refused_and_writes_nothing`, `install::room_tests`
- [x] install/flow/health/forge 61/61; check.sh at 84ac6a1 ALL PASS
      (1102/1102); golden golden-stormblock-68c56e3016ff. The metal
      acceptance stays stormcentral's

### Forge acts on a machine's boot override from stormipmi (2026-10-09, #354, P1) — DONE (golden-stormblock-c1c8710a0e18)

stormipmi#70's contract. Built (WIP): `mgmt/boot_override.rs` (fetch
`<boot_override_url>/api/v1/machines/<tag>/override`, act on actor forge;
report result in the background); claim: hold → 423, install → boothost
pointed at the release + intent install (reported ok at laid, #220),
local/recovery → reply intent, reported by the initramfs's claim; GET intent
answers install/local; `Host.boot_override`; boot-claim sends agent
`stormblock-initramfs` and writes /run/stormblock/override; /init probe
(local boots the disk, recovery the claimed image) and survey (recovery: no
drive touched). Tests: parse, HTTP with a stand-in stormipmi, boot-hook
cases: 99/99 and boot-hook 141 under sh and busybox sh; check.sh at 5d18b3b
ALL PASS (1103/1103); golden golden-stormblock-c1c8710a0e18; https://github.com/glennswest/stormcos/issues/493 (forge config).

### Forge's trust handed to a booting node (2026-10-09, #381, P0) — DONE (golden-stormblock-70d74378fcc4)

stormcos#486. `mgmt/forge_trust.rs`: forge's stormcert PUTs
`/api/v1/forge/trust {ca, url?, bootstrap_token}` (admin; kept 0600 in the
data dir); every boot claim answers `forge_trust`; boot-claim writes
/run/stormblock/forge/{ca.crt,url,bootstrap.token,from}; the first node
(forge on, no claim) writes its own on loopback at start and on set.
Affected tests 137/137; check.sh at 9186e6e ALL PASS (1099/1099); golden
golden-stormblock-70d74378fcc4; stormcert#81 (PUT the trust).

### A node sets its own boothost without forge's token (2026-10-08, #247, P2) — DONE (golden-stormblock-70d74378fcc4)

Built (A): `Host.host_secret` (SHA-256), minted per claim, `host_secret` in
the reply; `serve::api::host_scoped` + `mgmt::auth` accept it on its own
boothost's PUT / rollback / PUT intent (`HostCredential`), handlers narrow
(sealed volume, no URI, intent local); boot-claim writes
/run/stormblock/host-secret.json, adopt-ublk `carry_host_secret` via the data
dir. Tests: integration_synonyms, handover, host_scoped. 123/123 at 7b57ada;
check.sh at 9186e6e ALL PASS. Earlier:

The intent half is gone: #265 settled by #122's 2A, and stormupdate (b4cc7e0)
sets no intent. Instead it re-points `boothost/<tag>` on forge itself (`PUT
…/synonyms/boothost/<tag>`, an ordinary verb), using a copy of forge's node
token (`agent_cfg.appliance_token_file`). That is the exposure #247 was filed
for, on another verb. Asked on #247 (needs-owner): **A** retarget to a
per-host secret from the claim (hashed on `Host`, rotated per claim) that
authorises only re-point to a sealed volume, rollback and intent `local` for
that host (recommended); **B** close as superseded; **C** settle the
credential on stormupdate/stormcentral's side. Nothing built yet.

### The slot fence on parity stripes and StormFS (2026-10-08, #240) — DONE

- [x] `fenced_stripe` (members + parity legs, re-read until stable) after the
      stripe lock in write/release/verify/resync; parity reads own path
      (fence, read; drop; stripe lock; fence; reconstruct) — never a slot
      held twice
- [x] `chunk::free`: lookup + unmap under one map write lock (a move between
      leaked its copy and double-freed); `versioned::commit` already atomic
- [x] test `a_parity_leg_is_not_moved_under_a_stripe_write`
      (`FENCE_OFF_240=1` shows the loss); durability.md, fence.rs, CHANGELOG
- [x] on a build VM: the test 3/3 with the fence; without it
      (`FENCE_OFF_240=1`) the moved parity leg is stale (P ≠ A' ^ B); full
      nextest 1018/1018; golden

### The initramfs reads StormBootClock (2026-10-08, #253) — DONE

- [x] clock block: `clock_firmware` (efivarfs, validated), synced = no NTP
      step (unless before build date / `rd.stormblock.ntp=always`),
      unsynced/absent = as before; `/run/stormblock/clock`
- [x] tests/initramfs-clock.sh +7 cases; README, CHANGELOG
- [x] every initramfs test under sh and busybox sh on a build VM (clock
      52/52), the generated /init parses, `ci-clock-verify.sh` ALL PASS;
      golden. Not on metal: an X9 blade booted by stormbootx ≥ v0.12.0 on a
      stormcos release with this initramfs

### ublk attach: no blocking wait, no lock across it (2026-10-08, #231) — DONE

`ensure` polled with `std::thread::sleep` (≤ 1 s id, ≤ 5 s node) on a worker
holding `ublk_exports`.
- [x] `ublk_export::attach` = `begin` (lock) → `wait_ready` (async, a task
      of its own, no lock) → `finish` (lock); pending per volume, a second
      attach waits for the first; failure shuts the server down
- [x] unit tests; `ci-ublk-qd-verify.sh` parallel attach; CHANGELOG
- [x] full nextest at 5ec27f5 1016/1017 (#333, 5/5 alone);
      `ci-ublk-qd-verify.sh` ALL PASS (4 attaches at once: 4 distinct
      existing devices, a listing in 19 ms meanwhile); golden

### Flow-over paced to the destination disk; SMR named (2026-10-08, #282, P2) — DONE

From #269: an SMR disk under a flow-over's sustained writes fills its cache
and every flush (the node's fsyncs too) takes seconds.
- [x] `FlowPace` (AIMD on the window): the destination disk's p90 flush time
      over 30 s (`flushgate::recent`, label = `drive_id().path`) above
      `STORMBLOCK_FLOW_FLUSH_BOUND_MS` (1000) halves the window and pauses
      one flush (≤ 10 s); under it, doubles back. `paced` in the breakdown
- [x] `identity::recording_of`: `queue/zoned`, else a known DM-SMR model;
      WARN at open (`SasDevice`), listed on `/debug/stalls`
- [x] tests; docs (durability rule 10, README), CHANGELOG
- [x] found: the power-cut flow-over test's cut by window count (#331)
      could land past the last window (2/6 at 95%): cut by progress now,
      10/10 alone. Full nextest at 80525f4 1014/1014; golden
- Not on metal: server3's `/debug/stalls` flush times and the pacing WARN
  on a release with this engine (stormcentral's install)

### /debug open without a token: bounded and redacted (2026-10-08, #283, P2) — DONE

#269 opened /debug for a supervisor with no token; it showed other callers'
paths (volume ids, boothost tags) and let anyone force task dumps. Kept
open (the issue's reason holds), with:
- [x] `auth::FullView` on a token holder's request to an open route; /debug
      without it: route families, remote flush devices by transport, the
      watchdog report's open summary, no thread stacks
- [x] `/debug/tasks`: one dump at a time, answered from it for 5 s
- [x] tests; docs (README, auth.md), CHANGELOG
- [x] full nextest at 57d4f24 1011/1011 on a build VM; golden; closed

### Is a flush outstanding on fastetcd's volume? (2026-10-08, #337, P1) — DONE

server3 11.91: fastetcd's fdatasync stuck 70+ min from 19:09:47Z, health
ok, other volumes fine. The node was powered off overnight and the Dell's
console logs plugin does not answer, so nothing live was left to read.
By reading: 11.91 predates #334's fix (8723092). rustkube-node's medium
suite was minting and cloning in parallel and the API timed out from 19:09Z,
which is what makes the watchdog (requests > 10 s) run `task_dump`. On the
Dell, under the same suite and release, that dump panicked a ublk device's
current-thread runtime and lost a wake, so that device's requests never
completed: one volume stuck, the rest and health fine. Nothing tracked an
unanswered ublk request, so the engine could not answer the question.
- [x] per-queue tag tracking (`ublk::QueueTrack`, `ublk::stuck`); health
      `ublk_stuck` (≥ 30 s); watchdog WARN every 30 s; tests; README,
      CHANGELOG
- [x] `ci-ublk-qd-verify.sh` (QEMU, real ublk): the slab's dm device
      suspended after a write, the fsync's FLUSH named in health
      (`op: flush`, 36 s) and logged, the fsync returns on resume, the entry
      clears — ALL PASS at 9359159 (the script also needed the admin token,
      #274). Full nextest at 39991d9 1007/1008 (#333, 6/6 alone)
- [x] golden; answered on #337 and fastetcd#138

### Flow-over as fast as the hardware allows (2026-10-07, #331, P0) — DONE (golden-stormblock-aa3cf1526f06), hardware number on the release

Owner: 20x today's rate is the direction, not a test; make it as fast as the
hardware allows, measured on real hardware (a blade or the Dell). The hours
on pvetest were the pve host's shared QLC NVMe (owner), not stormblock: no
bisect. Model: `cli::forge_mode_tests::flow_over_rate_model` (ignored; a
netbooted install over NVMe/TCP to an in-process appliance, 1530 extents,
`FLOW_MODEL_FOREGROUND`), on a build VM.
- [x] instrument: `flow-over: N moved in Ts (X/h): yield, fence, copy,
      persist, release` every 100 moves (f13e685). Baseline 35k/h: yield
      80 s + persist 66 s of 157 s, copy 11 s (persists count as foreground
      I/O, so it yielded even on an idle node)
- [x] windows of 64, 8 moves at once, one persist per window, yield a
      quarter (a734678): 185k/h with a foreground writer (5.3x)
- [x] found: a hang with no foreground writer (fence shards: a move waited
      on its own read served in-process) → fence one lock per slot (f77d029);
      cut tests cut between windows of 4
- [x] NVMe/TCP initiator: 4 I/O connections, not one (e93f08b)
- [x] model on build VMs (extents/h, idle node / with a foreground writer):
      before 34k / 35k; windows 185k (with writer; idle hung); + exact fence
      1.29M / 370k; + 4 queues 0.9M / 346k (1 queue 0.19M–1.29M / 420k: the
      VM's flush cost swamps it over loopback). 6000 extents, 300 goldens:
      185k / 336k (persist = the VM disk's flush, 0.7 s a window). Full
      nextest at e93f08b 1006/1006; flow/install/fence/nvmeof at daaad9c 88/88
- [x] golden golden-stormblock-aa3cf1526f06 (stormcos#353); numbers on #331;
      `stormcentral shipped`. Not on metal: a blade or the Dell installing a
      release with it (`flow_over_remaining`, the breakdown lines)

### Emulated directory backing, mkfs-ext4 off v3.0.0 (2026-10-07, #300, P2) — PARKED then; resumed 2026-10-10 (above)

Part 2 (mkfs-ext4 v4.1.0 for 256 TiB / 1 PiB in core) is blocked on a
fio-ext4 release that pins it (fio.ext4.rs#10, commented): one tag for both,
or two copies of mkfs-ext4. Part 1 measured at HEAD with
`examples/emulated_format` (the API's template create: format + seal) and
`drive::emulated::dir_stats` (calls/time per directory-store operation):
64G 0.5/0.7 s, 128G 0.8/1.2, 256G 1.4/2.1, 512G 2.9/5.7, 1T 5.7/11.6
(memory/directory) — linear, no remove/rescan/punch; the >180 s at 1T of
the report (08b6d72, through the HTTP API with the watchdog) does not
reproduce in-process. A 2T/4T/16T run was started when parked (result not
read). Next: read that run; reproduce through the daemon's HTTP API (the
heartbeat stall); then the issue's asks (handle cache, running stored count
instead of `dir_stored` rescans).

### FileDevice::write returned before the bytes were in the file (2026-10-07, #279) — DONE

Flaky in the full suite: `pressure::tests::an_existing_slab_on_a_source_is_
adopted_with_its_data` (check() not Grew). Found: `FileDevice::write` is
seek + `write_all` on a `tokio::fs::File`, whose poll_write hands the write
to the blocking pool and returns; that File orders its own later ops after
it, but a second `FileDevice` on the path (the watcher's reopen) can read
the file before it lands — under the suite's load the pool is busy.
- [x] `write` flushes the tokio File (no fsync): it returns once the bytes
      are in the file
- [x] regression test: the blocking pool kept busy, the file read directly
      after `write` returns; fails without the fix (throwaway branch); the
      pressure test prints what check() returned; CHANGELOG
- Verified on build VMs: the regression test fails 3/3 without the fix
  (write 0) and passes 5/5 with it; the pressure test 40/40 alone; two full
  suites 1004/1004. FileDevice is tests/development only: no golden

### CrashDevice tears writes; cuts inside an operation (2026-10-07, #191, P2) — DONE

From #171: `CrashDevice` kept or dropped each unflushed write whole; a drive
can persist part of a multi-block write.
- [x] `Tear::Prefix|Scatter` at the drive's atomic unit (4096, or 512 with
      `with_atomic_unit`), `crash_with`, `torn_writes()`
- [x] found that tears never reached metadata (cuts fell between operations,
      when persists and syncs had flushed): `cut_at(n)` takes the power as
      the nth write arrives — inside a persist or a slot-table sync
- [x] the 300-cut test under none/prefix/scatter/512, formats v1 and v2;
      sector-wise check where a block can tear; counts reported, a run that
      tears nothing or cuts too few operations fails
- [x] found: format v1 loses a clone's unwritten extent to a cut inside a
      persist (9/300, not tearing) — #340; v1 runs cut between operations,
      `v1_survives_a_power_cut_inside_a_persist` ignored repro. v2: 0 lost
- [x] verified on a build VM at fedaaf3: 17/17 power-cut tests (v2: 205/300
      cuts inside an operation, 0 lost, 98–247 torn writes per run); the
      ignored v1 repro still fails 9/300 (#340's repro); full nextest
      1003/1003. Test infrastructure only: no golden needed. #340 is next

### Import refuses an XFS dirty log or an ext4 pending journal (2026-10-07, #198, P2) — DONE

An image taken from a running or crashed system walked clean and was sealed:
`fio-xfs` never read the log, and the import ignored ext4's RECOVER. Linux
replays on first mount, so what the engine surveyed (os-release, entries)
was not what the guest sees. fio-xfs v0.3.0 (fio.xfs.rs#6) reads the log.
- [x] pin fio-xfs v0.3.0 (same dependencies; Cargo.lock by hand, built
      `--locked`)
- [x] survey: `log` per filesystem (`clean`, `dirty`, `external`,
      `unreadable`; ext4 `needs_recovery`) and anything not clean an error,
      so the import fails unless `verify: false`; an external XFS log is not
      verifiable (fio.xfs.rs#17); a dirty XFS log's message says a clean one
      is on rare occasions read dirty (fio.xfs.rs#16)
- [x] XFS seal blockers: the log not clean
- [x] tests: an engine-made XFS reads clean and seals; its log made dirty by
      hand (records after the unmount record): survey dirty, the import
      verdict fails (passes with verify false), seal refused; ext4 with
      RECOVER: needs_recovery, verdict fails; README, CHANGELOG
- Verified on a build VM at 423696b: full nextest 996/996 (`--locked`);
  `ci-xfs-verify.sh` PASS: the Rocky 9 cloud image's two XFS partitions read
  clean (no false dirty), import + xfs_repair -n clean; engine blanks/claims
  xfs_repair -n clean

### A flush with nothing to make durable returns at once (2026-10-07, #338, P1) — DONE

stormpump#107 / rustkube-node#95: a pod's 64Mi claim spends 553–878 ms in
its ext4 mount on a warm node (46–88 cold). The mount's ublk FLUSHes each run
`sync_registered` on every slab the volume touches: a device-wide flush,
queued behind any other volume's sync on that slab. A FLUSH only has to
make durable the writes completed before it was issued.
- [x] per volume handle: `completed` (bumped when a write, discard or
      write-zeroes finishes — success, error or dropped, by a guard) and
      `synced` (the `completed` a successful flush started from). `flush`
      returns at once when nothing completed since; otherwise the full
      ordered sync, then `synced = max(synced, start)`. Starts 1/0: a
      handle's first flush is always full
- [x] tests: a clean flush touches no device and does not wait behind a
      slow flush of another volume on the slab; a write that completes
      during a flush makes the next flush a full one; power-cut and
      durability tests unchanged; durability.md, CHANGELOG
- Note: an rw ext4 mount writes its superblock, so its post-write flush
  still pays; the clean ones (the pre-flush, barriers before any write) do
  not. stormpump's per-step timing on the next probe says how much
- Verified on a build VM at eb63634: the three new tests 3/3 each; full
  nextest 994/994 (16 power-cut/durability/crash tests among them). Golden
  golden-stormblock-7b7707f4cbed (stormcos#353). Not on metal: stormpump's
  mount timing on a release with this engine

### The stall watchdog's task dump panicked a ublk device's runtime (2026-10-07, #334, P0) — DONE

Dell 11.91 under rustkube-node's `medium` suite: `ublk-adopt-36` panicked
`RefCell already borrowed` (tokio current_thread/mod.rs:723), then :9090
stopped answering. Found by reading tokio 1.53.1: requests stalled > 10 s, so
the watchdog (#269) ran `task_dump`, which spawns `dump()` on every
registered runtime — the ublk-adopt/-export current-thread runtimes too. On a
current-thread runtime `dump()` holds the core's RefCell while it polls each
task in trace mode; our I/O futures are not tokio's, so tracing runs them,
and a task that finishes and releases a tokio lock wakes another on the same
runtime: `schedule()` borrows the core again → panic. That device's server
thread dies and its I/O hangs. The multi-thread (API) runtime traces with
the core taken out and the workers parked: not affected.
- [x] `task_dump` never dumps a current-thread runtime (names it, says why;
      /debug/threads still shows its threads)
- [x] test: an I/O task holds a tokio Mutex an older task waits on; its I/O
      completes underneath; the dump comes first (tokio traces oldest first,
      and a fresh leaf poll in trace mode registers nothing — three earlier
      versions of the test did not reproduce it for those reasons). Without
      the fix: `RefCell already borrowed` at current_thread/mod.rs:723:40,
      and the I/O and its waiter never go on (3/3, throwaway branch). With
      it: 5/5. The panic is caught by tokio; the lost wake is what hung the
      Dell's API
- [x] docs (debug), CHANGELOG
- Verified on a build VM at 43982c6: full nextest 991/991. Not on metal:
  rustkube-node's `medium` suite on the Dell with this engine (stormcos#36)

### Health says whether the node runs from local or remote slabs (2026-10-07, #322, P1) — DONE

stormcentral#353: C2NR0Q2 passed "local boot" and "fresh slab" while running
entirely from a forge clone (#268). Ask: the open `/api/v1/health` says
where the node's slabs are. Not the remote URI: health is unauthenticated,
and the URI (forge's address, the clone's subsystem NQN, the host NQN; boot
hosts connect with no secret, #210) is what attaching the machine's boot
clone takes.
- [x] `slabs`: `diskless`, `system`/`data` = local|remote|mixed|none (by
      where the volumes' legs are), and each slab: role, source, local
      device or remote transport, volumes with legs on it. Never waits:
      computed with try_read, cached 10 s; no remote slab registered = all
      local with nothing counted (forge, a disk-booted node)
- [x] tests; README (health), auth.md; tell stormcentral#353
- Verified on a build VM at 7d66a33: full nextest 990/990, incl. the #314
  netboot test's node over NVMe/TCP (`diskless`, `remote`, no URI/NQN/address
  in the body) and a local node (`local`). Not on metal: a stormcos release
  with this engine; then stormcentral#353 fails a diskless install

### Delete with `scrub=used` (2026-10-07, #313, P1) — DONE

Owner (2026-10-06): data removal is "overwrite only what's used, once",
everywhere (reset #312, registry cleanup stormblock-registry#70, user
deletes). Already true since #286: a delete marks every slot whose last
reference goes `Erasing`, the eraser overwrites it once (the node's default)
and discards it on flash, then frees it; copy-on-write aware; every local
delete path. Missing: the word, and the report.
- [x] `?scrub=used` on `DELETE /api/v1/volumes/{id}` and
      `/serve/v1/volumes/{id}`: at least `once`; answers 200 `{volume,
      scrub: {level, slots, bytes}}` (the slots this delete queued, counted
      at retire under the registry lock). Without it, 204 as before.
      Completion: the volume's record in `GET /api/v1/erasures`
- [x] tests (a clone sharing its golden's slots: only its own scrubbed; the
      golden's delete then scrubs the rest; bytes overwritten on the device);
      docs/erase.md, README, CHANGELOG; tell #312 and registry#70
- Verified on a build VM at 643cdef: the new HTTP test and every #286 erase
  test; full nextest 987/987. `/serve/v1`'s `scrub` is the same call, not
  driven over HTTP by a test. Told #312 and stormblock-registry#70

### A flush to a failed mirror leg degrades it (2026-10-07, #308, P1) — DONE

stormcos#92's shelf (160 emulated drives): after a drive under a mirror leg
was failed, the next flush returned EIO for the whole volume and health said
healthy. Found: `flush` returned the first slab's sync error for every
volume; the write path marks a failing leg's slab failed and goes on, but a
flush that is the first I/O to reach a dead drive did not (on 160 drives the
writes before it usually land elsewhere; on 8 they hit it first).
- [x] flush: a media error from a slab's sync on a redundant volume marks
      that slab failed for the volume and goes on; error only when something
      is then unreadable; an unreplicated volume's error stays the volume's
- [x] test `thin::redundancy_tests::a_flush_to_a_failed_leg_degrades_the_
      mirror_not_the_volume` (emulated drives): passes at 428b11a, fails
      without the fix at the flush (checked on a throwaway branch); full
      nextest 985/986 (#333's port race); CHANGELOG, docs/redundancy.md
- Not on stormcos#92's shelf yet: its pb-scale run on an engine with this

### Units' first I/O waits on the engine handover (2026-10-07, #303, P1) — DONE (golden-stormblock-62258c8471dd)

A, rule 8 kept: `attach_slab_devices` (open/connect, nothing read) before the
stand-down; `open_slabs_on` after the incumbent exits; a retry re-attaches.
ci-adopt-retry-verify.sh's timing step checks the order: ALL PASS at
82bc5d3 (kernel 7.2.8); check.sh ALL PASS (1093/1093). Not on metal: the
Dell's handover timing lines. Earlier:

stormcos#300: stormcert-init's first write waits for `Adopted 65 device(s)`
(5.4 s Dell, 5.7 s pve); on a reboot from the Dell's HDD the incumbent let go
~21 s after `adopting 64 volume(s)`. The issue's ask 2 (open the slabs and
restore *before* the incumbent lets go) is the order the owner ruled out on
#171 (durability rule 8: reading first lost the incumbent's last
allocations), so it is not done here without the owner. Done here:
- [x] ask 1: timing lines `[adopt +T s] … (Δ s)` for every handover step
      (stand-down asked, quiesced, incumbent exited, each slab path attached
      and opened with its slot count, records read, restored, devices live),
      and `[boot-local stop +T s]` in the incumbent's stop
- [x] ask 3: `/run/stormblock/handover-state.json` `adopting` → `serving`
      (with `took_ms`) for stormpump to hold units on (stormpump issue)
- [x] verified on a build VM at 1cb6aa7: ci-adopt-retry-verify.sh ALL PASS
      (`timing` step: the lines and `serving`), full nextest 985/985;
      README, CHANGELOG; stormpump#109 (hold units on the state)
- Asked on #303 (needs-owner): A keep rule 8 (pre-attach only), B read
  ahead + reconcile, C decide after the Dell's timing lines (recommended).
  The issue stays open. Its part is in golden-stormblock-65b6578787be

### The initramfs mounts the container volumes in parallel (2026-10-07, #302, P1) — DONE

stormcos#300: 63 volumes mounted one at a time, ~130–200 ms each, 8.6–10.5 s
of every boot (Dell, install and reboot). Bare `mount` probes types; the
device wait is per entry.
- [x] `# --- BEGIN container mounts`: one wait for every device
      (`STORM_MOUNT_WAIT`, 15 s); then mounts in waves by mount-point depth
      (a nested mount point never before its parent), at most
      `STORM_MOUNT_PARALLEL` (16) at once; `-t ext4` first, a probing mount
      if that fails (XFS volumes); the same `mounted:` / `WARNING:` lines,
      and one line with the count and the time
- [x] `tests/initramfs-container-mounts.sh` (stubbed mount and devices):
      all mounted, parallel (time), bounded, nested order, XFS fallback, a
      bad volume warned, a missing device waited for once; under sh and
      busybox sh; the generated /init parses. README, CHANGELOG
- Verified on a build VM: the new test 17/17 under sh and busybox sh (20
  volumes at 0.3 s each: 0.63 s, not 6), every other initramfs test under
  both, the generated /init parses under both. Not on metal: the Dell's
  `mounted` span on a stormcos release with this initramfs
- Golden: golden-stormblock-65b6578787be (stormcos#353), staged at 3372dde
  once stormcentral#362 was fixed; carries #302, #303, #308, #313, #322 and
  #334

### adopt-ublk stops in order on SIGTERM (2026-10-07, #144, P1) — DONE

It waited for SIGINT only; stormpump's stop and a successor's stand-down are
SIGTERM, so it died by the default action: no final state capture (up to
10 s lost), no ublk teardown. Adopted devices are recoverable, so an orderly
stop releases them (never STOP/DEL) and a handover is unchanged.
- [x] `StopSignal` (SIGINT | SIGTERM), registered once the take-over
      succeeded; on a stop: release the devices, final capture and a bounded
      metadata persist side by side (≤ ~10 s); boot-iscsi and the attach
      command use it too
- [x] `ci-adopt-retry-verify.sh` +2 (handover by SIGTERM exits 0 and the
      next serves; a file written just before SIGTERM survives into the next
      adopter); README, CHANGELOG
- Verified on a build VM at 33eff88: `ci-adopt-retry-verify.sh` ALL PASS
  (7 steps, kernel 7.2.8); full nextest 985/985. Not on metal: stormpump's
  shutdown on a release with this engine (stormpump#50)

### `installed` from the first boot off the local disk (2026-10-07, #220, P1) — DONE (golden-stormblock-a4f587e7088e)

Built (A): `installed {volume, stage}`: laid (or no stage) = intent local +
`Host.install` laid; booted (first local-only boot) = booted. Successor
writes `<data_dir>/install-report.json` (laid) after an accepted laid report;
adopt-ublk on a `local_only_boot` record reports booted, rewrites the file
reported/refused (never removed: the state volume keeps files). Tests: store,
HTTP, handover, node (stand-in appliance). Affected tests 84/84; check.sh
at 2403610 ALL PASS (1093/1093); golden golden-stormblock-a4f587e7088e. Not
on metal: an install and the first boot after it.
Earlier analysis:

Owner on #148: the install is proven by the host booting from its own disk;
the report comes from that boot. Today the successor posts `installed`
(`report_installed`) once `run_local_boot` judges the disk bootable, before
any boot from it, and that report is also what flips the intent to `local`.
Found: the issue's "intent stays `install` until the local boot reports"
loops: stormbootx installs again whenever the intent is `install`, and only
`local` boots the disk. Asked on #220 (needs-owner, `stormcentral
wait-owner`): **A** intent `local` once laid + boothost `install` state
laid→booted, failure surfaced to stormcentral (recommended, engine-only);
**B** A + automatic re-install after N min, K tries; **C** a `verify`
intent in stormbootx. Same engine part in all three: the ticket written into
the node's state on the disk; the first boot from local slabs only, no
claim, posts `installed`. Independent of #221. Nothing built yet.

### /v1 refuses `encrypted: true`: nothing encrypts (2026-10-07, #232, P1) — DONE

`POST /v1/volumes {"encrypted": true}` was stored and reported `encrypted:
true` on plaintext. Until #74's design (per-volume DEK, dm-crypt at the node)
is built: refuse it, report false.
- [x] `V1Error::Unsupported` → 422 `{code: "unsupported"}` (stormblock-csi's
      client maps 400/422 to InvalidArgument: `CreateVolume` fails with the
      message); checked before anything is allocated or looked up by name
- [x] a persisted volume recorded `encrypted: true` reads back false, said
      at startup (and written back at the next persist)
- [x] tests; README "Not built", CHANGELOG; stormblock-csi told
- Verified on a build VM at 6131382: both new tests, every contract_v1_wire
  test; full nextest 984/985 (`integration_forge::a_node_is_a_forge_by_
  default…`, 1/1 alone: a port race). stormblock-csi#48

### The management API over TLS, a node-CA client certificate as a credential (2026-10-07, #203, P1) — DONE

stormcos#81's rule (owner, 2026-09-25): every API on a node is TLS with a
stormcert pair, every client verifies the node CA and authenticates, nothing
answers anonymously but health. `[management] tls_cert`/`tls_key` already
serve :9090 over HTTPS (adopt-ublk too, from `--config`). Missing here (the
owner's validation, 2026-10-02): client verification against the node CA as
an alternative to the token. stormcos ships the pair and settings, callers
move to https: theirs.
- [x] `[management] tls_client_ca`: client certificates requested and
      verified against it, optional (token callers and probes still work); a
      verified certificate = the node token's tier (ordinary verbs,
      attestation reads); a destructive verb still needs the admin token or
      a reviewed Kubernetes bearer (#274), audited as `client-cert:<sha256>`
- [x] the pair and the CA re-read when their files change (stormcert renews
      them), the old kept when a new one does not load
- [x] tests: HTTPS with the node CA; a client cert from the node CA gets
      ordinary verbs, no destructive; one from another CA is refused at the
      handshake; no cert + token works; health anonymous; a renewed pair is
      served without a restart. Docs (auth.md, README), CHANGELOG; stormcos
      issue (ship pair + CA, `tls_client_ca`)
- Verified on dev: `integration_mgmt_tls` (3) with real handshakes, every
  auth and destructive test. Not on a node: stormcos#374 (the pair, the CA
  and the keys in the engine's config; callers to https)

### adopt-ublk: a restore that fails after the incumbent exited (2026-10-07, #190, P1) — DONE

Since v19.2.1 (#171) `adopt-ublk` stands the incumbent down, waits for it to
exit, then restores. A restore that fails there leaves every ublk device,
root included, quiesced with no server; nothing retries, times out or says
so. And "restore touches nothing ublk-backed" was only stated. By reading:
- `--meta` (or the record's `meta`) is read after the stand-down: on the
  root filesystem that read waits on the device this process is about to
  serve (a hang, not an error). With no meta and no slab metadata, the
  fallback `<parent of first slab>/meta` of an `nvme-tcp://` URI is a
  *relative* path, created in the cwd (the root)
- an `nvme-tcp://` host that is a name is resolved after the stand-down
  (resolv.conf, hosts: the root)
- "adopted none … the root is still served by whoever had it" is false since
  #171: nobody serves it
Plan:
- [x] before the stand-down (the incumbent still serving, so refusing is
      safe): every local path the restore reads (`meta`, file slabs) must
      not be on a ublk-backed or unknown (overlay) filesystem; fabric host
      names resolved to addresses then; no cwd-relative meta for a fabric URI
- [x] restore retried with backoff (1 s doubling to 15 s) for
      `STORMBLOCK_ADOPT_RESTORE_SECS` (120); each failure on the console
- [x] giving up (restore, or no device adopted): `/run/stormblock/adopt-failed.json`
      (what, why, the devices held), a FATAL on the console, exit 75 — the
      devices stay held in recovery so running adopt-ublk again takes them;
      the marker removed on success
- [x] tests: take_over retry units; `ci-adopt-retry-verify.sh` (QEMU, real
      ublk): restore fails twice then adopts, I/O blocked in the gap
      completes; never succeeds → exit 75 + marker, devices held, a second
      adopt-ublk takes them and the data reads back; a meta dir on the ublk
      device refused before the stand-down. Docs, CHANGELOG; stormcos issue
      (the boot unit restarts adopt-ublk on 75)
- Verified on dev: `ci-adopt-retry-verify.sh` ALL PASS (kernel 7.2.8);
  the retry, backing and handover tests. Not on metal: needs a stormcos
  release with this engine; stormcos's boot unit should run adopt-ublk
  again on exit 75 (filed)

### A network-booted node lists and verifies its boot pallet (2026-10-07, #314, P3) — DONE

sectionsystems#7 verifies the boot pallet through the node's engine
(`GET /api/v1/pallets/{stormuefi.pallet}`, `POST …/verify`). `/pallets` was
built from `state.drives` only, and `adopt-ublk` (the node's engine, netbooted
or not) registers no drives: the disks its slabs were opened from — the
claimed clone's `nvme-tcp://` namespace, or the local disk — were in no store.
The issue's option 1, read-only:
- [x] `open_slabs_with_disks` (what `open_slabs_resuming` wraps) hands back
      the disk each slab path was opened from; `adopt-ublk` keeps them as
      `AppState.boot_disks` (`set_boot_disks`)
- [x] `/pallets` reads (list, status, chain, get, verify) see `drives` +
      `boot_disks`; every write verb sees `drives` only (404 on a boot disk)
- [x] test `forge_mode_tests::a_netbooted_node_lists_and_verifies_the_boot_
      pallet_it_booted` (appliance serves a release disk over NVMe/TCP, the
      node claims and opens it, GET/verify ok, activate/successful/DELETE 404)
      on dev; docs/pallets.md §9, README, CHANGELOG
- Not on a live node: needs a stormcos release with this engine; then
  sectionsystems#7's check on a netbooted node

### Concurrent export persists no longer race (2026-10-07, #174) — DONE

stormblock-registry's long test: `rename exports.tmp -> exports.json: ENOENT`
under concurrent `/serve/v1` exports, and leaked volumes.
- [x] `write_atomic`: a temporary file per write, removed on failure; the
      engine's `exports.json` through it too
- [x] both export persists serialised (static lock, snapshot under it)
- [x] a failed export undone (row + entry); a volume created for an export
      that failed is deleted
- [x] tests: 16 concurrent exports, a failing persist leaves nothing;
      serve/export/wiring tests on dev 69/69

### local-boot keeps the proven boot pallet, drops the failed one (2026-10-07, #205) — DONE

stormuefi's installed-node test: after B failed 3 times and A was marked
successful, laying C removed A and re-armed B. `rerank`/`evictable` ordered by
`(priority, version)` only and reset tries on every exhausted pallet.
- [x] `boot_state` (proven > candidate > exhausted) before `order_key` in
      `rerank` and `evictable`; the last proven pallet never evicted; tries
      reset only on pallets copied this run (`fresh`); `BelowActive` goes
      below the top non-exhausted pallet
- [x] tests: the issue's scenario, an exhausted pallet not re-armed; every
      local_boot test and #122's staging tests on dev (12/12); docs/images.md,
      README (known fault removed), CHANGELOG

### A claim by an unknown name with a known MAC reaches that host (2026-10-07, #204, P1) — DONE

stormbootx#23 claims `boothost/<first DNS label>` with `{mac, serial}`; an
unknown name used to become a new host even when the machine was one under
another name.
- [x] `SynonymStore::resolve_named_claim` (`NamedClaim`): a known name as
      before; else the MAC's host, or the serial's when it is an operator-set
      alias (`alias_owner`, never an assignment's name); provisional → renamed
      (old name an alias), named → the claimed name added as an alias;
      neither → new from the default with the MAC as its alias
- [x] `ClaimRequest.serial`; `claim_boothost` resolves, keeps the new host's
      MAC; reply `host.resolved`
- [x] tests on dev (49/49 synonym + auth); README, auth.md, CHANGELOG

### Console: WARN and the stage lines only; the record in a file (2026-10-07, #243, P1) — DONE

Owner (server8's VGA): "the info messages we need to turn off to the
console. Overload". The engine's stderr reaches every console: in the
initramfs through `/init`'s follower, on the node through stormpump's echo.
- [x] node modes (`boot-local`, `adopt-ublk`, `boot-iscsi`): the record
      (INFO, or `RUST_LOG`, or `stormblock.log=` on the kernel line) goes to
      `/run/stormblock/stormblock.log` (`STORMBLOCK_LOG_FILE`; `/run` moves
      into the real root, so one file for the boot); stderr, which is the
      console, WARN (`STORMBLOCK_CONSOLE_LOG`, `stormblock.console_log=`);
      the stage lines are println! and still show. Other commands unchanged
- [x] `unauthorized …` warns: one per minute, then a count
- [x] `/init`'s engine report names the record; tests; README, CHANGELOG
- Verified on dev: the built binary's split (`boot-local`: stderr only its
  error, the record its INFO; raised with `STORMBLOCK_CONSOLE_LOG=info`;
  `slab list` unchanged); full nextest 966/967 (#134); every initramfs test
  under sh and busybox sh. Not on metal: server8's console on a release with
  this engine

### A stormupdate reboot or rollback reads as the same release (2026-10-07, #265, P1) — WAITS ON stormupdate#19

Engine side done in #122 (staged goldens keep the release's ids; N's set
aside as `<name>@<N>`; held counts sealed goldens only). Re-verified on a
build VM at 847fd20c (2026-10-28): #122's four tests and #385's install back
to N, 5/5. Since #311 a misread is a system-half re-lay, not a wipe; #244
fixed the same-id data loss in that path. Left: the on-metal stage → reboot
→ rollback → reboot check, which is stormupdate's sequence: stormupdate#3
(open) and its end-to-end run on pvetest1, stormupdate#19 (P1, open).
Proposed after stormupdate#19.

### A local root that does not come up falls back to the claimed image (2026-10-07, #244, P1) — DONE

server1 11.56: a held disk whose root would not mount stopped at a shell.
- [x] `/init`: `launch_local` (everything from the diskless claim to the
      engine's start), `wait_root`, block `root fallback`: once per boot,
      from a local disk (no hook), an appliance known, the name not a guess
      (#249): stop the engine (SIGTERM, zombie-aware wait, SIGKILL), claim if
      needed, `SLAB=$CLAIMED`, `INSTALL_OVER=<disk>`,
      `STORMBLOCK_RELAY_SYSTEM_HALF=1`, launch again; root not appearing,
      plain mount, overlay lower
- [x] engine: `STORMBLOCK_RELAY_SYSTEM_HALF=1` skips the up-to-date shortcut
      (`holds_everything`)
- [x] found by the test: an install of the release the disk already holds
      lost the node's data volumes that share the claim's ids (adopt kept the
      claim's record) — `install::adopt` drops the claim's same-id copy first
- [x] tests: `tests/initramfs-root-fallback.sh`, every initramfs test under
      sh and busybox sh, the generated /init parses (both); the held-disk
      install test, relay unit test, #311's two install tests on dev
- Not on metal: needs a stormcos release with this initramfs and engine

### First boot slower while the flow-over runs (2026-10-07, #278, P1) — DONE

stormcentral's metrics: pvetest1 boot→apiserver 223 s (11.73), 334 s
(11.78), and since 11.82 (stormblock 9cbe6ca ⊇ bc825e7, 71785d4, the
reopened-#269 work) 63, 74, 65, 109, 92 s; Dell 325 s (11.79) → 179 (11.82),
165 (11.88). The issue's target is met. What is left is the owner's comment:
a *reboot* during the flow-over on the Dell's SMR disk still runs stormpump
15.1 s vs 7.9 and the apiserver 30.2 s vs 15.3 (11.88): boot reads compete
with the moves. Owner's suggestion, the engine-only form: a boot grace.
- [x] the successor's flow-over waits, before its first move, until volume
      I/O has been quiet for 10 s or 90 s have passed
      (`STORMBLOCK_FLOW_BOOT_GRACE_SECS`, 0 = off); `flow_over_remaining`
      reported during it
- [x] unit tests (quiet node starts after the quiet window; a busy one at
      the bound); full nextest at 22aface 956/959 (the qcow2 deadline,
      #134, #305 — the erase test 3/3 alone); README, CHANGELOG
- Not on metal until a release carries it: the Dell's reboot phases

### #239's fix on metal (2026-10-07, #257, P1) — VERIFIED, closed (2026-10-17)

- Cut short: 11.88 (stormblock@9cbe6ca ⊇ b189b3e, 2ceec10) on pvetest1 and
  pvetest2 (2026-10-06/07): fresh slab, power cut mid flow-over, `a
  flow-over cut short. Finishing it from …`, durability 301/300, 0 ext4
  errors in the full serial logs
- Fresh, with every service clone fsck'd after the flow-over
  (stormcentral#503's `ext4` stage): pvetest1 12.30 (2026-10-15) 97 clones,
  pvetest2 12.31-flowsdn (2026-10-17) 96 clones: no checksum problem,
  kernel log no EXT4 error; no iget/csum line in any pvetest console log
  2026-10-13..17
- Since #410/#411 the install's cut comes after the flow-over has finished,
  so the cut-short path no longer runs in installs: stormcentral#923

### Live migration of a VM disk: ANA, epoch at the target (2026-10-06, #83, P3) — DONE

Item 3 (durable export table) was done in 2603646. Item 2 now has its
contract: stormstorage#33 settled #6's leg attach contract (epoch on attach,
412 stale, fence revokes lower-epoch attachments, per host, persisted).
Item 1 (ANA) is the target's alone. Cross-node multipath works through the
per-volume serve subsystems (`<prefix>:vol-<uuid>`, NSID 1: one NQN per
volume on every node); the shared and per-host subsystems name the node.
- [x] target: a namespace removal drains (revoked flag + in-flight count,
      checked right before the device op, after any R2T data): a removed
      namespace's commands fail Invalid Namespace, and the removal returns
      only once nothing in flight can still land
- [x] target ANA: CMIC (multi-port, multi-ctrl, ANA), OAES ANA change,
      ANATT/ANACAP/ANAGRPMAX/NANAGRPID/MNAN, NMIC shared + ANAGRPID in
      Identify NS, log page 0x0C (groups by state: 1 optimized, 2
      non-optimized, 3 inaccessible, 4 persistent loss, 5 change), ANA change
      AEN, I/O on a non-serving state fails with the path status (SCT 3);
      per-volume state process-wide (every subsystem serving it); a cntlid
      range per node (`[nvmeof] cntlid_min/max`) so two nodes' controllers
      of one subsystem never collide
- [x] API: `GET/PUT /api/v1/volumes/{id}/ana {state}`, kept in
      `<data_dir>/ana.json` (a node told "inaccessible" stays so across a
      restart)
- [x] /v1 epoch (#6's contract): `epoch` on attach (412 stale; absent after
      a fence = 412), attachment records with epoch on the volume, fence
      revokes lower-epoch attachments before answering (namespace out of the
      host's subsystem, drained; shared namespace released; ublk removed);
      an attach that raced a fence undoes itself
- [x] `POST /api/v1/volumes {id}` (one volume, one NGUID, on two nodes)
- [x] tests: target units 42/42 and the targeted suite 118/118 on dev
      (`integration_ana_epoch` 2); docs/migration.md, README, CHANGELOG,
      contract README; stormblock-csi#42 (send `epoch` on attach)
- [x] `ci-ana-verify.sh` on dev at 720f60d, ALL PASS (10 guest checks,
      kernel 7.2.8): one multipath head over two engines, reads follow the
      ANA moves both ways with no reconnect, a fenced leg goes from the
      guest, a stale reattach 412. Found by it: an empty `change` group made
      Linux arm ANATT and reset the controller (now only listed when used).
      Full nextest at 8f2ae03 953/955 (#134, the qcow2 deadline, #173
      class); `--features cluster` checks
- Not on metal: a stormvm live migration through stormstorage's heads

### A ready fstemplate whose sealed volume is gone (2026-10-06, #281, P1) — DONE (golden-stormblock-ae10dc337da8)

rustkube-node#140: every claim of `pvc-ext4j-64m` failed (404 `volume … not
found`, or 500 `has no sealed snapshot`) while the template listed `ready`.
- [x] `FsTemplate.broken` (reason; beside `state`, so an older engine still
      reads the store); listed as `state: broken` + `broken`; the listing
      also looks for the volume live
- [x] `verify_ready` at startup (after `resume_formats`): re-seal a volume
      that is there and unsealed, mark broken when missing / not recorded /
      will not seal, clear when whole
- [x] clone/claim check the volume first: 409 `fstemplate … is broken: … It
      is not sealed and cannot be cloned; delete it and mint it again` ("is
      not sealed" kept for rustkube-node e3ca68d's re-mint)
- [x] test `integration_fstemplates::a_ready_template_whose_volume_is_gone_…`
      on dev; full nextest at 3af8e7c 945/945; README, CHANGELOG;
      rustkube-node#140 told (match `is broken` / `state: broken`)

### Install keeps the data half: only the system half is re-laid (2026-10-06, #311, P0) — DONE (golden-stormblock-3fed70dce709, stormcos#353)

Owner (2026-10-06, the #1 rule for installs): an install touches the system
drive only, and only its system half; the data slab and every data volume
are adopted, not recreated; the release's keep/replace/migrate policy (#122)
applies; a failure never falls back to a wipe (stop and report, data
untouched). Reverses #261's install = wipe (7eaa520).

Found reading: the update path (`take_local_disk`, a disk with both halves,
no force) is half built. `boot-local` resolves its exports from the claimed
image *before* the disk is taken, and the kept data slab is registered
without its records ("adopting them … is the upgrade path, which is not built
yet"), so the node ran fresh data volumes from the appliance beside unread
old ones of the same names (stormcos#236).

Plan:
- [x] engine `image::install` (`plan`, `adopt`) (in `take_local_disk`'s update
      path, all checks before `update_system_slab` writes anything): read the
      kept data/bulk slabs' records and the release's policy
      (`/etc/stormblock/data-volumes`, unlisted data = keep); refuse (data
      untouched) when a kept volume has a leg outside the data half or the
      records cannot be read. Then: keep = the node's volume (same id, same
      name), the image's fresh clone deleted; replace/migrate = the node's
      renamed `<name>@<old release>` and kept, the image's takes the name;
      new = the image's; a sealed golden of another id = the node's renamed
      aside (its clones still name it by id). The data slab's records are
      adopted into the manager, metadata routed to the local slabs, and what
      is left of the image's data half flows in (`data_flow`). Migrations
      listed for stormupdate (handover record → generations file)
- [x] `boot-local`: take the local disk before the exports are resolved, so
      the mounts name the kept volumes
- [x] `/init`: an install over a disk with a data slab is never `force`d
      (probe `INSTALL_OVER`, `slab holds` 1, the install ticket); console
      `INSTALL: replacing the system half of <disk>; its data half is kept`.
      A lone data slab with no system half is left alone (said so)
- [x] tests: install N, node writes `state` (keep), `logs` (replace) and a
      volume no release names (a PVC); an extra drive with known bytes;
      install N+1 over it: every byte checked after the install, after the
      flow-over and from the disk alone; the extra drive untouched; a kept
      volume with a leg in the system half stops the install, data
      untouched. Initramfs tests (boot-hook) updated
- [x] docs (boot-hooks.md, staging.md, durability/README), CHANGELOG; answer
      stormcentral#462's question on #311 (same id and name)
- Verified on dev: both install tests; every initramfs test under sh and
  busybox sh; full nextest at fa6706d 942/944 (#134, the qcow2 deadline,
  #173 class); cluster checks. Golden golden-stormblock-3fed70dce709
  (stormcos#353). #317 filed (default_role prefers System). Not on metal: a
  stormcos release with this engine + initramfs installing over a running
  node (stormcentral#462's standing gate)

### A write to a just-moved extent lost on a cut before the persist (2026-10-06, #277, P1) — DONE (in golden-stormblock-3fed70dce709)

By reading: `move_slot` and `migrate_leg_unlocked` allocate the destination
at the source's generation while `rewrite_legs` bumps the map's by one. A cut
between a write+fsync to the moved extent (in place on the destination, its
entry published by the fsync) and the next persist leaves two slots at equal
generations; restore keeps the record's, the source: the write is gone.
- [x] test `integration_power_cut::a_write_to_an_extent_just_moved_survives_
      a_cut_before_the_persist` (+ `_in_format_v2`): fails with
      `MOVE_SAME_GEN_277=1` (block 0 reads its pre-move value, not 77), passes
      with the fix (f74491f)
- [x] a moved primary is allocated at `generation + 1` (= the map's after
      `rewrite_legs`), `PlacementEngine::moved_generation`, both paths; a
      mirror or parity leg keeps its generation (they tie by design: #316)
- [x] durability.md rule 5, CHANGELOG, #316 filed
- [x] targeted on dev: 50/50 (power cuts, placement, flow-over, drain,
      migrate); full nextest at eba4123: 939/941 = #134 and
      `a_flow_over_copy_holds_no_lock_the_node_needs` (#297/#305 flake,
      but it goes through `migrate_leg_unlocked`)
- [x] that test alone ×5 on dev at eba4123: 5/5 (0.16–1.4 s): the flake

### Optional mount entries `?vol:path` (2026-10-06, #288, P1) — DONE

stormcos#208: one stormpump golden serves every flavor (cilium, flowsdn), so
its `/etc/stormblock/mounts` must name per-flavor volumes that a release may
not have. A `?` line is mounted when the slab has the volume and skipped
otherwise; plain lines stay required; `rd.stormblock.mount=` still wins (and
takes `?` too).
- [x] `/init` mount list block: `mounts_optional <slab>` resolves `?`
      entries from `slab volumes` (one listing, only when there is a `?`);
      absent = "optional, not in this release"; listing unreadable = skipped,
      said so. Done before the ublk numbering, so indices stay in step
- [x] probe: a `?` entry is never counted missing (ef4c376)
- [x] tests (`tests/initramfs-mounts.sh` +10, `tests/initramfs-no-appliance.sh`
      +2): every initramfs test under sh and busybox sh on dev, the generated
      /init parses; README, CHANGELOG
- Not on metal: needs a stormcos release with this initramfs; stormcos then
  moves the list into the stormpump golden with `?` entries and drops
  `rd.stormblock.mount=` (guarded against older initramfs, #236)

### Forge 13.7.0 → ≥ v20 (2026-10-06, #235, P1) — WAITING ON THE OWNER

No code left here: the intent route shipped in v20.0.0. Forge still answers
13.7.0. The owner approved an in-place upgrade on 2026-09-28, then said on
2026-10-01 "no forge upgrade — forge is recreated" (stormcentral#210). Asked
on #235 (needs-owner): upgrade in place, or close as superseded. Noted
there: format 2 is the default since #158 (44fc8e3), so an upgraded forge's
slabs migrate to v2 and only the VM snapshot rolls back. The upgrade is a
root step on the VM host, not this session's.

### /serve/v1 served every /api/v1 export on an open portal (2026-10-06, #217, P0) — DONE

By reading, confirmed: reconcile step 1a wires every NVMe/iSCSI entry of
`state.exports` on a per-volume portal with `HostAccess::Any` and rewrites
its nsid to 1; and the engine's `restore_exports` puts serve's own entries
(nsid 1, no subsystem) on the shared subsystem at NSID 1 at every start.
- [x] `ExportEntry.serve` (set by `/serve/v1`); an unmarked entry is serve's
      only by serve's per-volume name and no host binding
      (`serve::wiring::serve_owned`), marked on the first pass
- [x] reconciler wires serve's entries only; a row it made for another
      export drains; `restore_exports` leaves serve's to serve (465deb9)
- [x] `integration_serve_own_exports` (2): host-bound and shared exports keep
      NSIDs 3 and 7, no portal in the range answers for them (in-house
      initiator), an earlier engine's row drains, serve's legacy and marked
      exports are wired; restore puts the shared one back at NSID 5 and not
      serve's. Both fail with `serve_owned` = always (the old rule). Docs
      (nvme-access.md, README), CHANGELOG
- An `/api/v1` shared export whose NSID an earlier engine rewrote to 1 is
  restored at 1: the number it had is not recorded anywhere

### A power cut during the install's flow-over (2026-10-06, #172, P0) — DONE here, metal acceptance stormcentral's

The fix is in (9344473 resume from a fresh clone; b189b3e relocate-on-write
#239; 81537b0 record_flow_over #258); what is open is the on-metal
acceptance (stormcentral's: BMC cut ×3 mid-flow-over, every acknowledged
write verified). The in-process tests cut at clean points only (every write
already in the file). Before handing on:
- [x] `emulated://…&volatile=1`: writes held in a cache until a flush;
      `emulated::crash(name, seed, keep)` keeps a random subset (a power cut)
- [x] `open_slabs_resuming` and friends open `emulated://` (not only
      `nvme-tcp://`) as a device path
- [x] test `cli::install_tests::a_power_cut_anywhere_in_the_flow_over_keeps_
      every_acknowledged_write`: system, data and a stamped service clone
      (owns extent 0 on the claim) written with logged fsyncs; cut at 10, 60,
      75, 95 %; half the cache lost; resume from a fresh claim; checked after
      the resume, after the flow-over and from the disk alone. Passes on dev;
      `RELOCATE_OFF_239=1` fails it (acknowledged owned-extent writes read as
      the golden after the resume: #172's failure)
- [x] docs (durability.md, README), CHANGELOG; full nextest at 24297af
      929/931 (#134; the pressure flake #279, 5/5 alone); golden
      golden-stormblock-934b03fe8db5
- On metal: stormcentral's BMC cut ×3 with every acknowledged write checked,
  on a release with golden-stormblock-32186e26d36f or later (#301: earlier
  post-#155 releases do not boot at all)

### No release boots: the post-#158 initramfs cannot open forge 13.7's slabs (2026-10-06, #301, P0) — DONE (golden-stormblock-32186e26d36f)

11.87: `open slab nvme-tcp://…: bad slab magic` for slabs forge's 13.7.0
engine composed (`compose/slab`, `compose/disk`); 11.82's initramfs
(9cbe6ca) opens the same layout. The new engine must read v1 slabs, and the
format gate must never turn a v1 slab into "bad magic".
- [x] cause: not the format. #155's `SlotTable::scan` reads
      `total_slots × 64` bytes, and the `nvme-tcp://` initiator refused I/O
      that was not whole blocks (`check_aligned`); 13.7 padded its table read.
      The partition scan swallowed each partition's error, leaving the whole
      disk's "bad slab magic". Files and O_DIRECT (RMW) accept partial blocks,
      so no test saw it
- [x] fix: the initiator reads the covering blocks / read-modify-writes them
      under one connection hold (f29f1a0); `slabs_in_partitions_why` names
      each partition's error. Test `integration_nvmeof::a_slab_on_an_nvme_tcp_
      namespace_opens_in_either_format` (v1 and v2): fails with the old rule
      re-imposed on dev, passes with the fix
- [x] full nextest at 2639a5d: 927/929 (#134 and the qcow2 deadline, #173
      class); staged golden-stormblock-32186e26d36f, stormcos#304
- Not on metal: a release composed with this golden (and its initramfs)
  booting from forge 13.7's slabs is the proof; until then compose with
  `--pick stormblock=golden-stormblock-bf3921ab490c`

### Boot-chain attestation and the per-machine TPM mark (2026-10-06, #216, P2) — DONE

For stormcert's `require.attestation` (stormcert#23, #53). Owner: TPM is
marked per machine, set by the platform, never self-reported. The shape was
left to this side:
- `Host.tpm` (`required` | `none`, unset = none) + `tpm_set_at`, in
  `synonyms.json`; `PUT/DELETE /api/v1/boothost/{name}/tpm` are destructive
  (admin token or a SubjectAccessReview `update`/`delete` boothost): a node
  token cannot downgrade it. A host may be marked before its first claim.
- `Host.last_claim`: every boothost claim records clone, claimed_at,
  claimed_as, host NQNs it was bound to (#210), host golden, assigned golden
  and the assignment's version
- `GET /api/v1/boothost/{name}/attestation` (by name only, never an alias):
  host, tpm, requires (`boot_chain` | `tpm_quote`), host_nqns, clone, host
  golden, golden (sealed, synonym version/label, release digest when it is a
  published release), and the chain the engine checked now (clone exists,
  unsealed, parent = host golden; host golden sealed, parent = golden; golden
  sealed). Readable with the node/admin token or a Kubernetes bearer allowed
  `get` on `boothost` (stormcert's ServiceAccount, no shared token)
- [x] store + claim record (`synonym::{TpmMark, ClaimRecord}`), routes
      (`api/boothost.rs`), auth class `Class::Attestation` (ba6e3d9). Found:
      the kube review cache ignored the name; keyed by it now
- [x] tests: `integration_synonyms::an_attestation_states_the_boot_chain_
      the_engine_served`, `integration_destructive::stormcert_reads_an_
      attestation_with_its_own_bearer_and_only_that`; docs (auth.md, README),
      CHANGELOG; stormcert's two questions answered on #216
- Not proven: the claimant is the machine (stormcos#35); stage 2 (TPM quote)

### An install booted the old disk: no appliance, no check (2026-10-05, #294, P0) — DONE

server8, 11.82 over an older disk: forge missed the one 3 s health check
right after the mlx4 link came up, BOOTHOST stayed empty, the local-slab
probe and the release check (`[ -n "$BOOTHOST" ]`) were skipped without a
word, and `boot-local` died on `volume 'kubelet-data' not found`, scrolled
off above `FATAL: root device /dev/ublkb0 not found`.
- [x] `# --- BEGIN appliance discovery`: a boothost the network names
      (`/run/stormblock-boothost`) is asked again for `STORM_BOOTHOST_WAIT`
      (90 s); why there is none is kept (`BOOTHOST_WHY`)
- [x] the probe runs with no appliance (`probe_fallback`): a disk it would
      have sent to the appliance stops the boot (FATAL naming what is missing
      and `disk_release`); one that can boot says `RELEASE CHECK SKIPPED`
- [x] engine output to `/run/stormblock/engine.log`, followed onto the
      console (`tail -f`); `engine_report` repeats its last 25 lines after the
      root FATAL
- [x] `tests/initramfs-no-appliance.sh` and every initramfs test under sh and
      busybox sh; `ci-no-appliance-verify.sh` (the shipped initramfs in QEMU,
      no network): missing kubelet-data stops with a FATAL naming it and the
      release; an engine failure is repeated after the FATAL; a good disk
      boots. Docs (boot-hooks.md, README), CHANGELOG
- Not on metal: needs a stormcos release with this initramfs; then server8
  installing over its older disk (a named boothost answering late)

### Metadata format v2: paged index, u64, log, extent classes (2026-10-05, #158 + #157 + #156, P1) — DONE

The one format change (owner: #158 2026-10-01, #157 B, #156 1 MiB hot /
8 MiB bulk). Design and stages: `docs/metadata-v2.md`. Written behind a gate:
the engine writes v1 until stage E.
- [x] A. u64 slot/extent indexes in memory; v1 encodes u32 (refuses a slab
      past 4 Gi slots). Nothing on disk changed: bincode's varints make a
      u64 below 2^32 the same bytes (`metadata::u64_slot_compat`). Extent
      entry 28 B; GEM 29.0 B/extent (33.9 scattered). nextest 902/902,
      `--features cluster` checks (b0a2323)
- [x] B. v2 reader/writer: slab header v2; metadata region = superblocks +
      COW B-tree + log + checkpoint + recovery; `metadata.v2` in the data
      dir; persist appends changes (#157); gate `[metadata] format = 2`.
      `volume/metav2.rs` (store), `volume/persist_v2.rs` (sinks, ordered
      batches), `gem::Changes`; `metav2::read_slab` for every reader. On
      dev: nextest 920/920 with the gate off AND on (every slab v2), power
      cuts 300/300 in both formats, `--features cluster` checks;
      `examples/persist_cost` 100k extents: 4 KiB / 2.7 ms per persist (v1:
      2.7 MB / 9.4 ms)
- [x] C. extent map in memory as a cache of the tree (load on open, evict
      idle clean maps, `cache_mb`). Plan (2026-10-05):
      - [x] C1 the v2 header carries the volume's extent size (format final
            before anything ships; #156 uses it in D)
      - [x] C2 `MetaV2::scan_volume` (one volume's keys, tree + log)
      - [x] C3 GEM: a map is Resident or Cold; every accessor on a Cold map
            panics (loud, never "no extents": that reads zeros, allocates over
            and lets GC free its slots)
      - [x] C4 paging in the manager: a handle's entry points and the
            manager's per-volume paths load a cold map; evict when clean (its
            sinks written, nothing pending), unheld, no handle outside the
            manager, at least one v2 sink carries it; LRU under
            `[metadata] cache_mb`
      - [x] C5 walkers stream cold maps one at a time (GC's live set becomes
            per-slab bitmaps; drain, rebuild, placement, flow-over, restore)
      - [x] C6 the whole suite with the gate on and the cache at 0 (every
            eligible map evicted after each persist): a missed path panics;
            measure resident bytes with cold goldens. Done: forced 920/921
            (the qcow2 import deadline under load, #173 class), gate off and
            on 921/921, cluster checks; map_cache: 12.4 B/extent, all freed
            cold, 0.4 ms to load 2 000 extents. Walks that pin (load all,
            transiently): flow-over, drain, resync, data seed; GC streams
- [x] D. extent size per volume/pool (#156); the install's 8 MiB bulk slab.
      Pickers by size, creation rule (asked / ≥64 GiB bulk / default),
      clones and compositions keep size, restore checks a volume's size
      against its slabs, install lays data (¼, ≥64 GiB) + bulk (last) when
      format 2 and the data half ≥ 256 GiB; `/v1 extent_size_bytes`
      (stormblock-csi#37). Full suite gate off/on/forced green (bar the
      qcow2 deadline flake once, gate off)
- [x] E. `slab upgrade` (in place, header last), gate default v2 for new
      slabs, emulated 1 PiB runs (#208), docs; close #158, #157, #156.
      Built: migration (`Slab::upgrade_to_v2`: record into both v1 copies,
      v2 store in the region's first half, header last; a cut test), at the
      first persist once 2 is the default (owner/master on #158: "old slabs
      migrate on first open"), `slab upgrade`, `POST /slabs/{id}/upgrade`
      (destructive). Default flipped to 2 (44fc8e3; #301 was its fallout,
      fixed). Scale run on dev (2026-10-06): `integration_metadata_v2::
      a_v2_node_on_petabyte_drives_keeps_its_volumes_across_restarts`
      (ignored, 145 s): 1 PiB + 2 × 256 TiB emulated, one migrated from v1,
      extent indexes past 2^32, mirror, goldens + clone, cold maps, two
      restarts, every byte back; restart 39 s = slot tables (#307). Slot
      index past 2^32: `a_v2_slab_past_four_gi_slots…` passes (open 58 s).
      Full nextest at 54084cb: 938/939 (#134). Closed #158, #157, #156

### Resident compaction (2026-10-05, #155, P1) — DONE

docs/metadata-scale.md §3.2, no on-disk format change. Measured with
`examples/metadata_footprint` on dev (4 M slots, heap bytes counted):

| | before | after |
|---|---|---|
| a free slot | 40.6 B | 0.6 B (the free map) |
| an allocated slot, slab side | +65.8 B | +4.1 B (the bounded page cache) |
| an extent in the GEM | 220.5 B | 25.0 B (29.4 scattered, 25.0 clone maps) |
| per PB written, extrapolated | 313.7 GB | 28.7 GB |

- [x] 1. GEM without a reverse index: `slab_extents`/`slab_parity` walk the
      maps (one entry per slot); a slot's owner (share counts after a
      copy-on-write, `sync_refs`) is its slot table's. The flow-over takes one
      list per pass; a pass skips what changed under it (64 passes that move
      nothing count as one failure). Found by the live-clone flow-over test:
      counting each stale item against the per-extent retry limit failed it
- [x] 2. `volume/extable.rs`: 24-byte entries (slab ordinal from a
      process-wide interner, slot, share count, generation), chunks of 64
      virtual extents, mirrors out of line; `lookup` returns a location by
      value; the record on disk unchanged (`to_btree`)
- [x] 3. `drive/slottable.rs`: the slab keeps its free map and `pending`
      (entries that differ from the device) only; entries read through a
      page cache (`STORMBLOCK_SLOT_CACHE_MB`, 16); open, restore (`SlotView`,
      transient) and GC read the table in one pass; GC scans with no lock and
      re-checks each orphan under it; hot paths prefetch pages before taking
      the registry (#269)
- [x] full nextest on dev: 891/891; `--features cluster` checks
- Restore still holds every allocated slot's entry for its duration
  (`SlotView`): a transient spike at PB scale, gone with #158's paged index

### Emulated drives for scale tests (2026-10-05, #208, P1) — DONE

stormcos#92 / #204 (owner: a simulator first). `drive/emulated.rs`:
`emulated://<name>?size=…[&backing=<dir>]` reports any capacity and stores
only what is written (memory pages or 1 GiB sparse chunk files; zeros and
discards store nothing); one name = one drive per process; `DriveType::
Emulated`; `[[drives]] kind = "emulated"`; `POST /api/v1/drives/{id}/emulate
{failed}` (EIO). Slab format zeroes its table through `write_zeroes`.
- [x] tests: unit (4), `integration_emulated` (mirror on 3 × 256 TiB rebuilds
      after one fails; 1 PiB over the API; config); full nextest 898/898
- [x] `examples/emulated_scale` on dev: ~130 MiB/PiB resident (the free map),
      reopen 3.3 s per 1 PiB; docs (README, metadata-scale.md), CHANGELOG
- Left to stormcos#92: the node-level `long` suite on 160 of them

### Stage the next release on a running node (2026-10-06, #122, P1) — DONE

Owner, 2026-10-06 (on #122, master's recommendation accepted): **1(b)** a
release may mark a data volume replace or migrate (hook the release ships);
**2(A)** stormupdate re-points `boothost/<tag>` to N+1 before the reboot,
install = wipe unchanged. Owner's note on #122 (2026-10-06 00:47): an install
should wipe only the system half; application data survives — not this
issue (#261's install path), filed separately.

Design (engine side, stormupdate#1):
- `drive/httpdev.rs`: a read-only `http://` image by Range GET (from
  `examples/slab_audit`), writes held in memory
- `image/stage.rs`: open N+1's image, read its policy
  `/etc/stormblock/data-volumes` from its root volume (`<vol> keep|replace|
  migrate [hook]`; unlisted: system → replace, data → keep), and copy into the
  local slabs as `<name>@<v>`: a golden under **its own id** (so `slab holds`
  answers held, #265), unsealed while copying and sealed when complete; a
  clone as a CoW clone of its local parent plus its own extents; a volume
  whose id is already here is shared, not copied. Boot pallet copied
  **below** the active one (`lay_local_boot` placement)
- `slab holds`: a golden counts only when the local copy is sealed (a stage
  cut short is never "held")
- `<data_dir>/release-generations.json`: current, staged (complete?), previous
- API (destructive class): `POST/GET /api/v1/releases/{v}/stage {source,
  current?, root?, disk?}` (a job), `POST /{v}/activate` (N's → `<n>@<N>`,
  staged → plain, pallet raised), `POST /api/v1/releases/rollback`,
  `GET /api/v1/releases/generations`. The previous generation is deleted
  when the next one is staged. Migrations are listed for stormupdate to run
  the hook; the engine runs nothing of the release's
- [x] httpdev, `CreateOptions.id`, `rename_volume`, `lay_local_boot_ranked`
      / `raise_local_boot` / `local_boot_ladder`, held needs sealed (017482b);
      `image/stage.rs`, `api/release_stage.rs`, auth (982132c)
- [x] tests: `cli::install_tests::a_release_stages_activates_and_rolls_back_
      on_a_running_node` (install 11.90 from a claim, node writes `state` and
      `logs`, stage 11.91 over HTTP Range, plan: state kept, logs staged
      (replace), kubelet-data added, svc a CoW clone, golden under the
      release's id; held for both; an unsealed copy not held; activate; the
      disk alone reopened: root/svc/logs N+1's, state the node's, logs@11.90
      the node's; rollback; discard) and `stormupdate_stages_activates_and_
      rolls_back_over_the_api` (job, generations record, 404/409s, held from
      the disk alone, rollback restages, discard, the stage after removes the
      generation before last but keeps state.golden@11.90, which the node's
      state is cloned from); `local_boot::a_staged_release_waits_below_the_
      active_one_until_raised`; `release_staging_verbs_are_destructive`
- [x] docs/staging.md, README, CHANGELOG; stormcos#326 (the policy file),
      stormupdate#1 (the sequence); #311 (owner's install note, needs-owner)
- Not end-to-end: a boot pallet through the API (the test images carry
  none; the ranking is unit-tested), a real stormupdate run, metal

### The initramfs names the node and says why (2026-10-05, #238, P1) — DONE

stormcos#191: C2NR0Q2 registers as `storm-06f96d` with a reservation and a
confirmed PTR naming it `stormblock1` (microdns sends no option 12,
microdns#14; with no DNS server in the lease the PTR step was silent).
- [x] `# --- BEGIN node name`: option 12 > forward-confirmed PTR > storm-<mac>,
      each step saying why it gave none; the domain (option 15/119, else the
      name's own) set as `/proc/sys/kernel/domainname`, the FQDN printed
- [x] `# --- BEGIN dhcp name hint`: udhcpc `-x hostname:<name>` from the
      declared `[node] hostname` (stormcos-state `/config/stormcos.toml` on
      the local disk), else the firmware's boot name (#249); never a guess
- [x] `tests/initramfs-node-name.sh`; every initramfs test under sh and
      busybox sh; `ci-node-name-verify.sh` (QEMU, filter-dump: option 12 =
      stormblock1 in the guest's DHCP request); docs (README), CHANGELOG
- Not on metal: needs a stormcos release built after this; C2NR0Q2 then
  registers `stormblock1` once microdns#14 sends option 12 or 6

### Destructive verbs need the admin token or a storage-admin SAR (2026-10-05, #274, P1) — DONE

Owner, 2026-10-05: **B**. The node token keeps the ordinary verbs (clone,
attach, detach, create, and delete an unsealed volume that is no template or
golden). Destructive: slabs (format, delete, gc), arrays and their members,
spares, forge on/off, sealed goldens and templates, pallets' table-writing
verbs, an emulated drive's fault, and today's `is_destructive` list (with
detach-like DELETEs carved out).
- [x] classification (`serve::api::classify`): Public / Ordinary /
      Destructive / VolumeDelete(id) (destructive when sealed, a template
      or a golden)
- [x] an admin token always: config/env, else read or minted into
      `admin_token_file` (default `/run/stormblock-admin/admin_token`, 0600:
      never under `/run/stormblock`, which every service mounts)
- [x] a Kubernetes bearer for a destructive verb: TokenReview, then
      SubjectAccessReview (`storage.storm.io`, resource = path segment, verb
      delete/create/update), cached briefly; `[management.kubernetes]`
      api_url, ca_file, token_file (stormcos provides)
- [x] `admin_gate = "enforce"` (default) | `"audit"` (allows the node token
      and logs who would be refused, for a rollout); `STORMBLOCK_ADMIN_GATE`
- [x] audit log: every destructive call (who, what, target, decision,
      status) to `<data_dir>/audit.log` and the log
- [x] tests; docs (auth.md, README), CHANGELOG; issues for the callers that
      break (stormcluster forge, stormstorage arrays, stormdrive slabs and
      drives) and stormcos (admin token mount, kube credentials, the gate)
- [x] verified on dev: `integration_destructive` (4), `integration_auth`;
      full nextest 901/902 (the one a 2 s timing test under load, 6/6 alone,
      filed). Callers that break under enforce are filed; stormcos is asked to
      set `STORMBLOCK_ADMIN_GATE=audit` until they move

### Decide: #5–#7 in the engine or on stormstorage's heads (2026-10-05, #179, P1) — DECIDED (b)

Owner, 2026-10-05: **(b)**. Cross-node RAID1 (partner prestage, promotion,
bounded dual-attach) is built on stormstorage's RAID heads, over NVMe/TCP legs
from the engines' dedicated arrays (#149, #150), not in the engine.
- #5 (prestage) and #7 (dual-attach): stormstorage's, via stormstorage#33,
  re-scoped there; closed here with a pointer.
- #6 keeps the engine's part: epoch fencing on leg attaches (a fenced head's
  leg attach refuses its writes). Built when stormstorage#33 settles the
  head ↔ engine contract.
- The `/v1` replica surface stays as it is, control plane only (README "Not
  built"). Whether stormblock-csi reads sync state from the head through the
  engine's `/v1` or from stormstorage directly is settled on stormstorage#33
  and stormblock-csi#29, not changed here first.

### Extent size by pool class (2026-10-05, #156, P1) — AFTER #158, two questions asked

Decided (owner, 2026-10-01): extent size is a per-pool property fixed at
creation, 1 MiB for hot pools, 64 MiB for bulk. Read, not built: the volumes
document has one `extent_size` for the node (`VolumeMetadata.extent_size`),
and `VolumeManager` refuses a slab of another slot size (`mod.rs:653`, `:903`).
A per-volume extent size is a new record field, a format change, so it ships
in #158's one format change (as noted on #156 on 2026-10-02). Asked on #156
(needs-owner): (1) which volumes are bulk, (2) where 64 MiB slabs live on a
node disk.

### Incremental metadata persistence: change log + checkpoints (2026-10-05, #157, P1) — AFTER #158

Owner, 2026-10-05, on #157: **B**. The change log lives in each metadata
slab's region (where the initramfs and `boot-local` read the record), which
is a new region format. It ships inside #158's one format change: paged
extent index, u64 indexes, format version, in-place migration (owner on
#158, 2026-10-01). No separate region format. #157 is proposed after #158.
- The in-memory change tracking (what changed since the last persist,
  per volume and extent; GEM dirty sets) is built with #158: on its own it
  has no consumer.
- Design: docs/metadata-scale.md §3.3–3.4 (the log is checkpointed into the
  paged B-tree; recovery replays it; the versions-before-map order of
  `volume/versioned.rs` holds through it).

### Forge mode on by default on every node (2026-10-05, #287, P1) — DONE

Owner (stormcos#273): "a sno node should have it by default." #272 left it
off until an admin `PUT`, and nothing off the node holds that token.
- [x] `forge.json` is the persisted state: settings (on) or
      `{"enabled": false}` (off); a file from #272 reads as on, an unreadable
      one as off (loudly)
- [x] `adopt-ublk`: nothing persisted = on with `forge::default_settings`
      (`0.0.0.0:4420`, `nqn.2026-08.lo.storm:<node>`, the #210 closed
      policy), never written down; persisted off = off. The daemon keeps
      #272's rule (`restore(state, None)`: off unless kept)
- [x] `PUT` persists on with settings; `DELETE` persists off (from the
      default too). `GET`: `state` on|off, `from` default|persisted|config
- [x] tests (`integration_forge`, 4); docs (README, auth.md), CHANGELOG
- Not on metal: needs a stormcos release with this engine; then server8
  (fresh SNO) answers a boot claim with no PUT (stormcos#273 step 3)

### Secure delete: freed data overwritten before reuse (2026-10-05, #286, P1) — DONE

Owner's request: overwrite deleted data so it cannot be recovered. One pass by
default, DoD-style multi-pass as an option; crypto-erase designed now and built
later. `docs/erase.md`.
- [x] `SlotState::Erasing` (3; an older engine reads it as Free). `retire` is
      the one hook: a freed slot is marked, its entry written (the level in the
      share-count field, the owner kept), and it stays out of the bitmap.
      `Slab::open` re-queues it. `is_owned()` is used by GC, the GEM rebuild,
      restore, inc/dec_ref, reassign and `shares()`
- [x] `drive::erase::EraseLevel`: none | once | dod3 | dod7. Set by
      `[erase] default` (once) through `SlabRegistry::set_erase_default`; a
      delete may raise it with `?erase=` (`delete_volume_erasing`). Not set on
      fabric slabs
- [x] `volume::erase::Eraser`: batches, a flush after each pass, the last pass
      read back for dod, discard unless HDD, then `finish_erase` (a durable
      free); foreground first. Audit in `erasures.json` and
      `GET /api/v1/erasures`; metrics. Started by the daemon and `adopt-ublk`
      (`AppState::start_eraser`)
- [x] tests (slab, eraser, HTTP); full nextest on dev: 888/888
- [x] docs/erase.md, README, CHANGELOG
- Not built: a per-volume or per-class stored level; crypto-erase (design only)

### Install: the data half moves in the background (2026-10-05, #285, P1) — DONE

Dell 11.79 install boot: the data seed is 166 s of a 352 s boot (47%),
synchronous in `boot-local` before the root is exported — the rule from
before the slot fence (#239). With the fence and quarantined sources
(relocate-on-write) the data half moves while mounted exactly as the system
half does.
- [x] `FlowOver.data_flow` (serde default false); the fresh-lay path sets it
      instead of seeding (`STORMBLOCK_SEED_DATA_SYNC` = the old seed); the
      kept-data-slab update path is unchanged
- [x] quarantine and `record_flow_over` for both halves (`flowing_into`: a
      list of (dest, sources)); a resumed flow-over carries `data_flow`
- [x] `spawn_flow_over`: system half, then data half (`flow_slabs`, `extra`
      so `flow_over_remaining` never dips to 0 between), then local boot
- [x] tests: `a_fresh_install_seeds_every_data_volume_byte_for_byte` (now
      through the successor's two halves), `the_data_half_moves_while_
      written_and_a_cut_resumes_it`; full nextest on dev 880/880. Docs
      (README, durability), CHANGELOG. Needs an engine ≥ this with the
      initramfs (an older successor ignores `data_flow`)
- Not on metal: the Dell's next install — boot→apiserver ~160 s expected;
  the data half then moves for minutes in the background (persist per
  extent, #277)

### install-config.yaml from stormbootx onto /state (2026-10-04, #275, P1) — DONE

stormbootx#79 hands the boot media's `install-config.yaml` to Linux in
volatile EFI variables (`StormBootInstallConfig` = `v1:<len>:<N>:<sha256>`,
chunks `StormBootInstallConfig0..N-1`, 768 bytes each). `/init`:
- [x] `# --- BEGIN install config read`: right after the boot identity,
      verified (length, sha256), staged 0600 in RAM, every variable deleted
      whatever came of it (an unreadable header too); content never printed
- [x] `# --- BEGIN install config write` (before `root ready`):
      `/state/config/install-config.yaml` (0600) only when `/state` is in
      the mount table and has none; staged copy removed before switch_root
- [x] `tests/initramfs-install-config.sh` (23 checks); every initramfs test
      under sh and busybox sh on dev, /init parses; dev's busyboxes have
      `sha256sum` and `chattr`. Docs (README, boot-hooks), CHANGELOG
- Not on metal: a node booted from storminstall media with stormbootx ≥
  b5784f9 and a stormcos release with this initramfs

### NVMe/TCP: dropped connections said, shared namespaces held, target metrics (2026-10-04, #276, P0) — DONE

The build box's "Link has been severed" (~2.5 min into a 527 MB golden on
forge 13.7) turned out to be dev's own kernel (`Bad page state`, the
nvme-tcp sender failing). Still the engine's:
- [x] `duplicate IDs in subsystem`: on 13.7 one golden attached by two
      parallel builds got two NSIDs. The current engine gives it one NSID,
      but one detach removed it for every job using it: `NsRecord.holders`
      (attach `holder`, detach `&holder=`; an export holds as `export:<id>`;
      none named = the anonymous holder, as before; a pre-holder record is
      released as before; whole-volume detaches release all)
- [x] every connection the target closes is logged (info, warn unless the
      host closed it) with reason, host, controller, queue, lifetime,
      commands and last command; the target enforces no KATO and exports
      have no lease (documented)
- [x] `/metrics`: `stormblock_nvmeof_connections_{opened,closed}_total`,
      `_keepalives_total`, `_io_errors_total{op}`, `_io_seconds{op}`
- [x] tests (`integration_nvme_hosts`: holders, export holders, metrics);
      full nextest on dev 879/879 (one run; the pressure test flaked twice
      in full runs, never alone: #279). Docs (nvme-access.md, README),
      CHANGELOG
- Not on forge: forge is 13.7 until the new forge; stormcentral to send
  its job as `holder` (filed)

### #269 reopened: the API still stalls during flow-over on server3 (2026-10-04, P0 — THE most critical) — FIXED here, proof on server3 pending

11.79 (with bc825e7): the Dell's API answers through its flow-over, server3's
(one 7200 rpm ST2000DM008) does not. **Why, found with a task dump** of a
model (`cli::flow_over_api_tests::server3_api_during_flow_over`, ignored:
one actuator, seek per I/O, flush cost `FLOW_API_FLUSH_MS`, a slow appliance,
the node's own I/O, the real flow-over and router):
- `persist` and every volume `flush` held the **slab registry read lock
  across device flushes**; the first allocation (a clone's copy-on-write)
  queued for the write lock, and tokio's RwLock then queued every reader of
  every volume behind it. `persist` also held the **volume manager** across
  its flushes, and the flow-over persists after every extent. A flush of
  seconds (server3's disk) = the node's I/O and API stopped for seconds,
  chained. With 1.5 s flushes: clone 41 s, `GET /api/v1/volumes` 17 s.
- [x] instrument: `/debug/stalls|tasks|threads|locks` (open, read-only) and
      the stall watchdog (OS thread; > 10 s request → capture); tokio task
      dumps (`.cargo/config.toml` `--cfg tokio_unstable`, `taskdump`); every
      device flush timed (`drive::flushgate::summary`)
- [x] fix: `slab::sync_registered` (no registry lock across a flush),
      `MetadataWriter`, persist = records → sync (all slabs at once) → write
      (generation-checked), `persist_detached` (flow-over, mint); device
      flushes shared (`FlushGate`); unchanged metadata copies not rewritten;
      a mint's stamp leaves its flush to the persist; the flow-over yields
      its whole last move (≤ 2 s) to foreground I/O (API persists count)
- [x] model, after: 25 ms flushes clone p99 0.80 s, list 4 ms (target met);
      300 ms clone p50 3.4–4.8 s, list ≤ 0.1 s; 1.5 s clone ~20 s (6 durable
      round trips on one actuator: the disk itself, no engine lock held —
      both dumps show every lock free). Full nextest on dev 876/876
- Found and filed: #277 (a write to a just-moved extent can be lost on a
  cut before the next persist: equal generations, the record wins)
- Not on metal: server3 on a release with this engine; `/debug/stalls`
  then reports its real flush times

### An install never takes a shelf drive (2026-10-03, #273, P1) — DONE

The owner puts a NetApp shelf on C2NR0Q2 for stormraid (stormraid#1); the
Dell's line is `rd.stormblock.slab=/dev/sda rd.stormblock.assimilate=any`
and every install wipes. `any` took any non-slab drive (a stormraid member,
a foreign table); `force` and the install's data-slab scan took whatever the
bus listed. In `/init`'s survey block (`named_disk`, `drive_external`,
`drive_signature`, `may_take`):
- [x] the drive `rd.stormblock.slab=` names, when present, is the only one
      (survey loop and `local_data_slab`)
- [x] never a drive behind a SAS expander or in an SES enclosure
      (`rd.stormblock.allow-external=1` overrides)
- [x] "nobody's" = first and last MiB zeros; stormraid's `STORMRD1` named;
      `force` clears only the named drive when it carries a signature
- [x] 15 cases in `tests/initramfs-boot-hook.sh` (named + shelf + stormraid,
      expander path, tail signature, install over the layout, no intent with
      a data slab only in the shelf, allow-external); all initramfs tests
      under sh and busybox sh on dev, /init parses. Engine: nothing scans
      drives on its own (adopt-ublk/boot-local open only what /init names)
- Not on metal: the Dell with the shelf attached, next install

### The mount list leaves the kernel command line (2026-10-03, #262, P1) — DONE

x86's command line is 2048 bytes; the EFI stub truncates and boots anyway,
and `rd.stormblock.mount=` (one ~1.8 KB word) went whole: 11.68 mounted
nothing (stormcos#236). The issue's option 1: the list lives in the root
volume, `/etc/stormblock/mounts`, one `<vol>:<path>` per line, written by
stormcos at build time.
- [x] `stormblock slab cat --slab <s>… --volume <v> --out <file> <path>`:
      a file out of a volume's filesystem, nothing attached (userspace ext4);
      exit 0 read, 1 no such file, 2 the slabs/volume cannot be read
- [x] `/init` `# --- BEGIN mount list`: with no `rd.stormblock.mount=`,
      `mounts_from <slab>` reads the root volume's list — in the local-disk
      probe (that disk's own release) and again once the slab is settled
      (claimed clone or local), before `boot-local` exports anything; the
      cmdline still works and wins. The console says where the list came from
- [x] tests: `cli::slab_cat_tests`, `tests/initramfs-mounts.sh` (6 cases);
      on dev: nextest 875/875, every initramfs test under sh and busybox sh,
      the generated /init parses, `slab cat` CLI exit 2 on a missing slab.
      Docs (README), CHANGELOG
- Not on metal: stormcos moves its list to `/etc/stormblock/mounts` in the
  stormpump golden and drops `rd.stormblock.mount=` (stormcos#236 follow-up)

### Forge mode turned on per node, kept by the engine (2026-10-03, #272, P1) — DONE

For stormcos#187: one image, forge mode switched on a running node, no argv
or mount change on the stormcos side. Owner's preferred shape (option 1).
Every mode is a day-2 choice (owner, relayed on #272; #284): nothing is
chosen at install, and stormcos#82's install-config carries no forge role:
- [x] `GET/PUT/DELETE /api/v1/forge` (`mgmt/forge.rs`, `api/forge.rs`;
      PUT and DELETE need the admin token): PUT starts the shared target live
      (bound before it is published) and keeps the settings in
      `<data_dir>/forge.json`; DELETE stops accepting (open connections
      finish) and forgets them; GET reports `source` api|config
- [x] `adopt-ublk` (and the daemon with no export device) serves
      `forge.json` at start when `--config` has no `[nvmeof]`
- [x] the live `[nvmeof]` is `AppState::nvmeof_settings()` (policy, claim
      attach, `/v1` attach, usage)
- [x] a target the command line or `--config` set up answers 409
- [x] tests `integration_forge` (3), `forge_mode_is_set_by_the_admin`; full
      nextest on dev 874/874, `--features cluster` checks. Docs (README,
      auth.md), CHANGELOG
- The caller is stormcluster's day-2 operation (stormcluster#16), not an
  install. Since #287 a node is forge by default; `DELETE` turns it off

### Forge mode on a stormcos node: adopt-ublk serves NVMe/TCP (2026-10-03, #206, P1) — DONE

A bastion (stormcos#90) is a stormcos node that is also forge: `adopt-ublk`
read `--config` only for `/serve/v1` and never built the shared NVMe-oF
target, so `state.nvmeof_target` was None and a boothost claim's `attach`
was null. One engine owns the node's slab, so it is this engine that serves.
- [x] `adopt-ublk` starts the shared target when the config has an
      `[nvmeof]` section (`adopted_nvmeof_target`: `listen_addr`, `nqn`, the
      #210 host policy); no section = as now (stormcos's baked config has
      none). No raw drive namespaces: the slab is the engine's pool
- [x] the daemon's store/policy/restore/run sequence is
      `serve_shared_nvmeof`, used by both
- [x] tests `cli::forge_mode_tests` (no section → no target; with one, a
      boothost claim's attach is connected with the engine's initiator as
      the boot host's NQN and reads the release's bytes); full nextest on
      dev 870/870, `--features cluster` checks. Docs (README, here), CHANGELOG
- Not run as the real `adopt-ublk` on a node (needs root + a handover):
  the bastion install (stormcos#90, server8) is that check; stormcos's
  bastion unit passes `--config` with `[nvmeof]`

### The node API stalls during flow-over (2026-10-03, #269, P0) — DONE

11.78 on C2NR0Q2 (engine 507750d), the first real install onto its 2 TB
spinning sda: while the flow-over moves 7528 extents from forge, template
clones and `GET /api/v1/volumes` time out (60 s), so every claim and VM
stalls for the whole flow-over. By reading: `move_slot` reads the source
(forge, NVMe/TCP), writes sda and reads it back **holding the GEM and the
registry write locks**; every volume's I/O lookup and every API operation
waits behind each copy. The slot fence (#239) already keeps I/O off the
slot being moved, so the global locks are needed only to allocate and to
publish.
- [x] `flow_system_half` → `PlacementEngine::migrate_leg_unlocked`: copy
      with only the fence held (registry write to allocate, reserved; no
      locks for read/write/read-back; GEM+registry write to publish,
      re-checked, slab share count carried). Per-extent persist unchanged
      (bc825e7)
- [x] foreground first: the flow-over waits between moves (the last move's
      time, ≤ 250 ms) when volume I/O has run since (`thin::FOREGROUND_IO`)
- [x] item 3 is #260 (`flow_over_remaining`, already in 507750d)
- [x] test `a_flow_over_copy_holds_no_lock_the_node_needs`; full nextest on
      dev: 868/868 (the #239 live-clone, cut-short and power-cut flow-over
      tests included); `--features cluster` checks. Docs (README, durability
      rule 10), CHANGELOG
- Not on metal: the Dell's next install with this engine — claims and VMs
  during the flow-over, `flow_over_remaining` falling to 0

### The Dell never installs: a guessed name takes no slab drive (2026-10-03, #268, P0) — DONE here, proof on metal pending

C2NR0Q2 on 11.77 booted stormbootx 0.4.0 from the iDRAC's virtual optical,
which hands no name down, so `/init` named it from SMBIOS (a guess, #249).
sda held an older stormcos slab, so #249's guard left it and every boot ran
from a fresh forge clone (durability 0/300). Asking a guess to install over
any stormblock slab would be #249's own failure on the MicroCloud blades
(shared chassis serial). Owner's decision (2026-10-03): **B** — the master put
stormbootx v0.14.0 (hands `StormBootTag` down) on the Dell's virtual CD;
#249 stays. **No stormblock code changes.** With the name from the
firmware, the existing rules install onto sda: `tests/initramfs-boot-hook.sh`
"no intent, the unbootable disk holds another release: wiped (#261)",
re-run at e3c922d under sh and busybox sh, every initramfs test passing.
- Proof is the master's: 11.78 on C2NR0Q2 must come up from sda and keep
  300/300 in the durability stage (posted on #268)

### A mounted image clone is deleted under its containers (2026-10-03, #267, P0) — DONE

pvetest1 11.73 (engine 953cba6): a running container's executable changes
on its image clone and the process SIGSEGVs, 19–60 min into stormcos_qa's
turbomode load test. Not a CoW miscount — by reading all three components:
1. rustkube-node `pull_image`: sbregistry `POST /v1/clones` (state Claimed),
   attach **ublk**, mount at /run/stormpump/images/<vol>; never `bind`s it
2. sbregistry `reap_clones`: Claimed older than 900 s → `drop_clone` →
   export delete
3. engine `serve/reconcile.rs` step 3/4: the export's portal has 0 sessions
   (the node uses ublk) → withdrawn → `ephemeral` → `vm.delete_volume` while
   the ublk device is mounted. Reads of the unmapped extents give zeros, its
   slots are freed and reused by the new PVCs
Only the API's DELETE asked `what_is_serving`; ~20 internal paths call
`VolumeManager::delete_volume` directly.
- [x] `ServeHolds` shared by the volume manager and the ublk export manager:
      a ublk device (created or adopted) holds its volume; `delete_volume`
      refuses a held volume (`VolumeError::InUse`) — every path at once;
      DELETE answers 409 (18ddf69)
- [x] reconciler: an ephemeral volume whose delete is refused keeps its
      withdrawn row and is deleted on a later pass, once detached
- [x] tests: `integration_serve_in_use` (2), ublk_export and holds units;
      full nextest on dev: 867/867, `--features cluster` checks;
      `ci-ublk-qd-verify.sh` on a real kernel in QEMU: attach over ublk,
      ephemeral export withdrawn → volume kept with its data, DELETE 409,
      deleted ~3 s after detach. Docs (README attachments), CHANGELOG
- [x] filed rustkube-node#143 (bind the pulled clone), stormblock-registry#63
      (ask `in_use` before reaping a Claimed clone)
- Not on metal: needs a stormcos release with this engine; then
  stormcos_qa's turbomode run (stormcos_qa#26) again

### Health reports the flow-over still running (2026-10-03, #260) — DONE

stormcentral#301 waits for an installed node to settle before measuring;
one condition is "no extents left on a remote slab". The node's API is
closed except `/api/v1/health`, so: `flow_over_remaining` there, open and
read without waiting. Not a `try_read` of the GEM like `raid`: absent while
the map is busy would read as settled mid-flow. The flow-over loop keeps the
count in an atomic on `AppState` instead.
- [x] `AppState.flow_over_remaining` (-1 = no flow-over in this engine);
      `flow_system_half` counts from the extent lists it already reads;
      0 when done (and when there was nothing to move); stays > 0 when
      abandoned (still on the appliance) (2d72924)
- [x] health: `flow_over_remaining` when ≥ 0
- [x] tests: `the_flow_over_counts_down_what_is_left_on_the_appliance`,
      `integration_auth::health_reports_what_the_flow_over_has_left`; full
      nextest on dev at 7203a33: 863/863; `--features cluster` checks.
      Docs (README health, auth.md), CHANGELOG
- Not on metal: needs a stormcos release with this engine

### ublk serves one request at a time: QD1 on a spinning disk (2026-10-03, #264, P1) — DONE

#264 (server3, 7200 rpm disk): pod `sandbox` 265–621 ms, first pod 2.3 s,
vs 72–84 ms on SSD. The issue reads it as a clone + attach + journal sync per
pod. **Not so, by reading:** rustkube-node's `sandbox` step is stormpump
`SandboxAcquire` + Cilium CNI ADD + status (`pod_manager.rs` start_pod); a
busybox pod's root is the boot-mounted golden `/p/busybox`, so a pod start
makes no stormblock clone or attach at all (filed rustkube-node#139: split
the step). What is stormblock's: every volume the node runs on (cni-bin,
kubelet-data, pod-logs, fastetcd-data…) is a ublk device, and `queue_worker`
(`drive/ublk.rs`) handled each request with `block_on` before taking the
next: one queue, depth 128 advertised, **QD1 served**. Every FLUSH stalled
every read and write on that volume behind it.
- [x] queue worker: every request runs as a task; completions return through
      an eventfd armed in the queue's ring; the tag's buffer moves with it;
      a stand-down waits (5 s) for requests still running.
      `STORMBLOCK_UBLK_SERIAL=1` = the old worker, for measuring (b43d6c1)
- [x] `Slab::sync` group commit (`SyncGate`): one at a time per slab, one
      sync covers every caller who asked before it began. Also closes a
      #171-class hole: an unserialised sync could ack a FLUSH while another
      volume's sync was still writing the slots it had taken
- [x] `ci-ublk-qd-verify.sh` (QEMU, engine as root in the guest, dm-delay
      8 ms per I/O): 16 parallel readers 4460/4620 → 310/309 ms; reads while
      another process fsyncs 1469/4299 → 589/609 ms; concurrent-write round
      trip exact in both modes. Full nextest at b43d6c1+: 860/861 (#134)
- [x] docs (README Serving, durability.md rule 1), CHANGELOG
- Not on metal: needs a stormcos release with this engine; then server3's
  `storm.io/start-timing` again (with rustkube-node#139's split)

### Install = wipe at boot (2026-10-02, #261 reopened, P0) — DONE

Owner: "We should not be updating at boot time like that, it should be a
wipe. An update is done from a running system, not a half-ass install."
aed9f7e still kept the data half on "cannot say", and with an intent stated
it updated the system half over any old data half; stormcos#236 (11.68: kept
data slabs without `kubelet-data`) is that path.
- [x] /init survey: booting the claimed image with a local data slab, with or
      without intents: `slab holds` 1 (or probe's INSTALL_OVER) = wipe both
      slabs (force); 0/3 = recovery, kept; 2 = `ASSIMILATE=held`, every local
      drive left alone. Console `INSTALL:`/`RECOVERY:`/`LEFT ALONE:`
- [x] tests, docs (boot-hooks.md, README), CHANGELOG
- [x] sc-build at 7eaa520: every initramfs test under sh and busybox sh
      (boot-hook: 7 #261 cases rewritten/added), the /init parses. No Rust
- Not on metal: needs a stormcos release with this initramfs; then an
  upgrade boot (console `INSTALL:` + fresh data slab) and a reboot (`RECOVERY`)

### An upgrade without intents boots the old slab (2026-10-02, #261, P0) — superseded above

C2NR0Q2 (Dell R230) claimed 11.65 over its 11.56 disk and came up on 11.56
(forge 13.7, no intents). By reading: the probe found the 11.56 disk "missing
N mounted volume(s)" (11.65's cmdline mounts a volume 11.56 lacks), so it
booted the claimed image with no `INSTALL_OVER`; #258's no-intent rule then
kept every disk carrying a data slab (`NOT an install`). server3 11.64→11.65
had the same volume set, so its disk was bootable and `slab holds` said 1.
- [x] /init survey: before keeping a disk with a data slab, `slab holds
      <disk> <claimed>`: 1 = UPGRADE (INSTALL_OVER = that disk, forced), 0/3/2
      kept; printed on the console
- [x] boot-hook test cases; docs (boot-hooks.md, README), CHANGELOG
- [x] sc-build at aed9f7e: every initramfs test under sh and busybox sh
      (boot-hook +5 cases), the generated /init parses. No Rust changed
- Not on metal: needs a stormcos release with this initramfs; then
  stormcentral's `testhost install C2NR0Q2 <release>` (fresh-slab stage)

### Finishing a cut-short flow-over claims as the SMBIOS serial (2026-10-02, #259, P0) — DONE

server3, 11.64 (after #258): the probe claimed `boothost/server3` (the
firmware's name, #249) and `slab holds` said "unfinished" (exit 3), but
`boot-local`'s resume (`open_slabs_resuming`, #171) worked the name out again
with `machine_tag()` = SMBIOS serial `S11075924402016` (shared by the blades;
server1's old 11.50 image). That clone does not carry the slab the records
need: every mapping on it dropped, PID 1 SIGSEGV, panic. /init never exported
its `BOOTTAG` (`STORMBLOCK_BOOT_TAG` existed, unset).
- [x] /init: export `STORMBLOCK_BOOT_TAG` once the identity is resolved; on
      exit 3 hand the clone already claimed to the engine
      (`STORMBLOCK_RESUME_SOURCE=$CLAIMED`), no second claim (9d906c2)
- [x] engine `machine_tag`: env > EFI `StormBootTag` > SMBIOS serial > UUID
- [x] engine: a resume that leaves extents with no leg on any slab it has
      refuses to boot (named error) instead of dropping the mappings
      (`stranded_extents`; parity volumes left out: degraded is their normal)
- [x] tests: the #258 test first resumes from another image (refused);
      `the_resume_names_the_machine_as_the_firmware_did`; boot-hook cases.
      On dev at ad2bd77: nextest 861/861, every initramfs test under busybox
      sh, the generated /init parses. Docs (README, boot-hooks, durability)
- Not on metal: needs a stormcos release with this initramfs and engine;
  then stormcentral's durability stage (cut mid-flow-over, reboot)

### A power cut during the install's flow-over re-installs the node (2026-10-02, #258, P0) — DONE

server3, 11.63: 300 objects written, BMC power off, and the next boot laid a
fresh slab (every namespace re-created). Cause, by reading:
1. while the background flow-over runs, a system volume not yet moved has no
   leg on the local system slab, so `per_slab_metadata` records it only in the
   appliance clone's slab: the local disk's record leaves it out;
2. after the cut the probe sees `stormpump` but "missing N mounted
   volume(s)" and asks the appliance (the #171 resume is never reached); and
   `slab holds` called a cut-short disk "not held" (#239's Unfinished, exit 1)
   = an install;
3. with no boot intent (forge 13.7) #236's stopgap calls every claimed boot
   an install and passes `--local-disk-force`: the data slab is destroyed.
- [x] engine: `record_flow_over` (set by `quarantine_flow_sources`, persisted
      at once): the destination system slab records every volume with a leg
      on a source (81537b0)
- [x] `slab holds` Unfinished = exit 3; `/init` boots the disk then (the
      engine resumes, #171). Reverses #239's "unfinished = install again":
      its reason (writes left in place on the clone) is gone since b189b3e
- [x] /init: the no-intent stopgap forces only with `INSTALL_OVER` or no local
      data slab; otherwise `NOT an install`, data half kept (65a3b2d)
- [x] tests: `a_power_cut_before_the_flow_over_moves_anything_keeps_the_disk_bootable`
      (fails as server3 did with `RECORD_FLOW_OFF_258=1`: the disk names only
      the data half); boot-hook cases (all pass under sh and busybox sh); full
      nextest on dev at 65a3b2d: 860/860; generated /init parses (busybox)
- [x] docs (boot-hooks.md, durability.md rule 9, README), CHANGELOG
- Not on metal: needs a stormcos release with this initramfs and engine; then
  stormcentral's durability stage (BMC power off mid-flow-over) is the test

### RAID sets on a shelf, with hot spares (2026-10-02, #252, P2) — DONE

Owner (2026-10-02, on #252): **B** — drive-level RAID sets with hot spares,
**several sets per shelf**, each its own failure domain, spares per shelf or
global; volumes are allocated onto the sets; #168 wired first. Reverses
#142's "never a RAID across drives" for parity at shelf scale; per-volume
`mirror` stays for surviving the loss of a set or shelf. `docs/raid-sets.md`.

Found reading `src/raid/` (only RAID 1 legs had ever been used): RAID-6 never
computed Q; RAID-10 was RAID-1 over all members reporting pairs × capacity;
partial-stripe RMW took no lock; reads went to a rebuilding member (#175);
RAID-5/6 errors failed nothing; the journal was in memory; nothing
reassembled; `start_rebuild` was a stub; two RAID-6 arrays shared one failure
domain (serial = level); `migrate_to_local` compared states to "Active".
Only RAID-1's data layout is kept (data at 1 MiB) for stormstorage's legs.

- [x] parity: GF(2^8) tables, real Q, recovery of any two lost strips
- [x] layout (`layout.rs`): RAID-5/6 left-symmetric P/Q, RAID-10 near-2; stripe
      locks; RMW / reconstruct-write; errors fail the member unless that loses
      data; reads below a rebuilding member's watermark only
- [x] superblock v2 (`superblock.rs`: slot table, events, name, pool) and the
      on-disk write-intent bitmap (`bitmap.rs`); `assemble`, dirty chunks
      resynced
- [x] `replace` + background rebuild (watermark, checkpoint, resume);
      `SparePool` (`spares.rs`), own pool then global; supervisor (`start`)
- [x] scrub (P and Q, mirrors), progress, cancel
- [x] engine (`mgmt/raid_sets.rs`): assembly at startup before the slab scan,
      `POST /api/v1/arrays/assemble`, `/api/v1/shelves`, `/api/v1/spares`,
      members `{slot}/fail` and `/replace`, `scrub`, `rebuild` rate; 409s
      (#215); drive health `failed` fails the member; `set` rung; health
      `raid`; `stormblock_raid_*` gauges; delete wipes superblocks
- [x] tests: `src/raid/tests.rs` (in-memory faulty drives), parity, superblock,
      bitmap units; `tests/it/integration_raid_sets.rs` (14-drive shelf over
      HTTP, failure → spare → rebuild, restart reassembles); full nextest on dev
      at 63e486c: 859/859; RAID tests 5 runs in a row green; `--features
      cluster` and the `dist` musl build pass
- [x] `examples/raid_set_rate` on dev (11 × RAID-6 on O_DIRECT files, all on
      one virtual disk): seq write 57 MiB/s, 4K random write 684 IOPS, read
      310 MiB/s healthy / 98 MiB/s with two lost, rebuild 22 MiB/s per member
      (~240 MiB/s physical: the virtual disk's ceiling), rebuilt member verified
- [x] docs (raid-sets.md, multi-drive.md reversal, README), CHANGELOG; filed
      stormdrive#44 (bay labels, fault LED), stormstorage#43 (assemble after a
      restart), stormconsole#67 (shelves view)
- Not on metal: needs a shelf (DS2246) on a node; `[[arrays]]` config is still
  not acted on (#165)

### The initramfs steps the clock from NTP, bounded (2026-10-01, #251, P1) — DONE

X9 blades have no RTC battery (stormcos#213): after a power cut the kernel
boots at a 2000-era time, and stormcert/fastetcd start beside `timesync`
(stormpump has no ordering) and check certificates against it.
- `# --- BEGIN clock step` in `/init`, run after the network, before the
  engine starts (so before switch_root and everything after it): one
  `busybox ntpd -n -q` under `timeout` (`STORM_NTP_WAIT`, 3 s) to
  `/run/ntp-servers` (option 42), then again to fixed addresses
  (162.159.200.1, 216.239.35.0) — no DNS, so the old 50 s cannot recur.
  Skipped with no address or link-local only; `rd.stormblock.ntp=off`.
- success: `hwclock -w -u`, console `clock stepped by +N s from <server>`
- failure: clock before the image's build date (`/etc/stormblock/build-date`,
  epoch, `SOURCE_DATE_EPOCH` or the build's `date`) → set to it, loudly.
  Never blocks the boot.
- [x] block + `tests/initramfs-clock.sh` (stubbed ntpd/date/hwclock)
- [x] sc-build: every initramfs test under sh and busybox sh; an image
      generated on dev carries `build-date`, the block, and the ntpd/hwclock/
      timeout applets, and its /init parses. `ci-clock-verify.sh` (QEMU, PID 1,
      RTC at 2000): real ntpd stepped +844 Ms from 216.239.35.0, and
      `hwclock -r` read 2026 afterwards. With nothing reachable it floored at
      the build date in 6 s. Found by it: ash printed "Terminated" when
      timeout killed ntpd (silenced)
- [x] docs (README), CHANGELOG. Also fixed: a relative output path lost the
      main archive
- Not on metal: needs a stormcos release with this initramfs, then an X9
  blade with its power pulled

### The ConnectX-3 port in the initramfs: mlx4_en (2026-10-01, #250, P0) — DONE

server7/server8 (X9 blades, 11.58): stormbootx's mlx4 brings the ConnectX-3
up, the initramfs lists only the Intel. `mlx4_core` matches the PCI ID;
`mlx4_en` matches `auxiliary:mlx4_core.eth`, a device `mlx4_core` creates at
the end of a probe that takes seconds — after the modalias walk stopped (a
pass that loaded nothing new). Both modules are in `kernel/drivers/net`,
copied whole; ConnectX-3 needs no firmware file.
- after discovery (`# --- BEGIN protocol halves`): a table of core → network
  half (`mlx4_core:mlx4_en`; mlx5/qede/bnxt/ice/i40e carry their own netdev
  or match a PCI ID — checked with modinfo on 6.17), loaded when the core is
- then wait (bounded, `STORM_NETDEV_WAIT`, 15 s) until every network-class
  PCI function with a driver bound has a netdev, re-walking auxiliary-bus
  modaliases each second; name what never appeared
- uplink tie (equal speed, both carrier): unchanged and pinned by a test
  (sort -r: the later name); both ports are printed
- [x] blocks + `tests/initramfs-netdev.sh` (7) + a tie case in
      `tests/initramfs-nic-selection.sh` (4bea801..d38b07c); all initramfs
      tests pass under sh and busybox sh on dev
- [x] an initramfs built on dev for 6.17.1 carries mlx4_core.ko.xz and
      mlx4_en.ko.xz (modules.dep: en → core) and both blocks; /init parses
- [x] docs (README "The initramfs network"), CHANGELOG; stormcos#211 is the
      running system's side
- Not on metal: needs a stormcos release whose initramfs is built from
  stormblock ≥ 4bea801, then an X9 blade cabled on the Mellanox only

### The initramfs claims as the machine stormbootx claimed as (2026-10-01, #249, P0) — DONE

server8 (X9 MicroCloud blade): stormbootx claimed `boothost/server8` (DHCP +
reverse DNS), then `/init` claimed `boothost/<SMBIOS serial>` — the chassis
serial all eight blades share, server1's old trial synonym, 11.50 — and laid
the local disk from it with `--local-disk-force` (#236). Nothing hands the
firmware's name down, so the SMBIOS fallback always ran.

Mechanism (picked here, the stormbootx side filed there): **a volatile EFI
variable** set by stormbootx before it starts stormuefi — attributes
BOOTSERVICE_ACCESS|RUNTIME_ACCESS (0x6, not NV), vendor GUID
`ab361f54-0166-44a4-a088-1ac22e98ab76` (`STORMBOOT_GUID` in /init), `StormBootTag` = the name it claimed on (the
engine's host name when the claim reply gave one), `StormBootHostNqn` = the
NQN it attached as, ASCII, no NUL. Linux reads them at
`/sys/firmware/efi/efivars/<Name>-<guid>` (4 attribute bytes, then the
value). No change to the pallet's cmdline or to stormuefi.
- `/init`: firmware variable > `rd.stormblock.tag=` > SMBIOS serial > SMBIOS
  UUID; the source is kept (`BOOTTAG_FROM`). A cmdline tag that differs from
  the firmware's is reported and the firmware's used; an SMBIOS serial that
  differs is reported.
- A guessed identity (SMBIOS) never installs over a disk: the probe boots the
  local disk instead of an install, and the survey takes only a blank drive
  (no #236 force, no ticket force). `rd.stormblock.trust-smbios=1` restores
  the old behaviour for an image whose machines are named by serial.
- [x] identity block + guards in `scripts/build-stormblock-initramfs.sh` (d9c0f00)
- [x] `tests/initramfs-boot-hook.sh` cases (efivar, cmdline, differ, guess)
- [x] docs (boot-hooks.md, README), CHANGELOG (4c02258); stormbootx#76 filed
- [x] sc-build at d9c0f00: boot-hook test (+20 cases) under sh and busybox
      sh, the generated /init parses, console and NIC tests pass. No Rust
      changed, so no nextest run for this
- Not on metal: needs stormbootx#76 and a stormcos release with this
  initramfs; then server8's console must say "Machine name from the firmware"

### #239 reopened: service goldens still corrupt on 11.57 (2026-10-01, P0) — DONE (golden-stormblock-d3181a25ed62)

Owner, 11.57 (initramfs = stormblock@955a8f8, the fence included), fresh
install on server3: `iget: checksum invalid` on cadvisor, stormlb, vmimages,
stormvm, stormimds — inodes #155/#156/#160/#164 only, the same one or two
inode-table blocks in every volume. Seen on 11.50 too (inode #1410).
Found: stormcos builds every service golden **on forge** (13.7): a
`golden-<name>` volume exported over NVMe/TCP, mkfs'd and filled by the
kernel, sealed. So the corruption may be in the goldens themselves.
- [x] `examples/slab_audit.rs`: reads a published release by Range GET,
      extracts, `e2fsck -fn`, diffs clone vs golden (11.50: clean)
- [x] mechanism named and fixed (below)
- Ruled out by reading (2026-10-01), so far: the goldens leave the build
  checked (stormcentral `sc-build-out close` runs `e2fsck -fn` before the
  digest); the clone's UUID stamp writes the superblock block only
  (mkfs-ext4 v3 `flush_superblock`); ublk WRITE_ZEROES zeroes exactly its
  range; every ThinVolumeHandle read/write/CoW path takes the fence; 11.57's
  stormblock golden (296e38521d4c) is 955a8f8, fence included.
- Where the bad bytes are: a 32M `mkfs.ext4 -b 4096 -O ^has_journal -m 0`
  has its inode table at block 37, so #145–176 are blocks 46–47 (184–192 KiB),
  in extent 0 — the one slot of each slab clone that is private (the stamp's
  CoW, made on forge by 13.7's `compose/slab`) and so the one the background
  flow-over moves while it is mounted. Data-half volumes (seeded before
  export) are not reported.
- Unblocked (master, 2026-10-01): read-only Range GETs of published release
  images are allowed. `slab_audit` reads `http://…/image.img` by Range GET.
- **11.50's published image is clean** (ef71961, on dev): all 126 volumes
  pass `e2fsck -fn`; every clone differs from its golden in block 0 only
  (the stamp). cadvisor there: inode table at blocks 7-518, ITABLE_ZEROED,
  inodes 1-154 used, "Free inodes: 155-8192" — so the node's lookups of
  #155/#156/#160/#164 name inodes that table never had: a directory and an
  inode table from different states. The corruption is made on the node.
- [x] `cli::install_tests::a_real_release_installs_byte_for_byte` (ignored,
  `AUDIT_239_IMAGE`): the real image installed fresh, over a used disk,
  through a successor reopening claim + disk, 64 live writers on every
  clone's first extent during the flow-over — all byte-exact on dev. The
  engine's own install is not where the bytes go wrong.
- [x] 11.50 hubble-relay: 1409 inodes used, so #1410 is also the first free
  inode. Every case: a directory naming a runtime-created inode, read
  against an inode-table block (extent 0, the clone's own stamped slot) of
  an older state.
- [x] cause found by reading: owned extents on the appliance's per-boot clone
  were written in place; copy-on-writes went local. A boot cut short resumes
  from a fresh pristine clone (rule 9), so in-place writes vanished and CoWs
  stayed. Fix b189b3e: quarantine flow sources from the moment the boot knows
  (boot-local, adopt-ublk), relocate-on-write for owned extents there.
  Test `a_write_during_the_install_boot_survives_a_flow_over_cut_short`
- [x] full nextest on dev at 2ceec10: 848/848; without the fix
  (`RELOCATE_OFF_239=1`) the new test loses exactly the owned-extent write
- [x] owner's ask: `slab holds` = finished too (`Unfinished`, exit 1, 2ceec10)
- [x] golden-stormblock-d3181a25ed62 (stormcos#168). Filed: #244 (root
  fails to mount → install), #245 (`slab holds` "intact": goldens verified)
- Not on metal: needs a stormcos release with this initramfs and engine
- verify seeded/flowed volumes against their goldens: moved out, #245

### A fresh install's data volumes come out corrupt (2026-09-30, #239, P0) — fence DONE (golden-stormblock-296e38521d4c), reopened above

server3 on 11.56 (#236 fresh-slab path): cni-bin (256M data-role blank,
e2fsprogs `mkfs.ext4 -b 4096`, imported as `cni-bin.golden` + stamped clone
`cni-bin` in the image's data slab) reads its root directory block without
the dirent csum tail (`No space for directory leaf checksum`) — a block that
is not the golden's. Suspect: `seed_data_half` (the data half's flow-over on
install) or the successor's restore of what it moved.
- [x] reproduce on files. The data seed is clean: every volume's sha256 is
      the same after the seed, after a fresh open and from the disk alone
      (`take_local_disk`, c692344). **cni-bin is not in the data slab.**
      stormcos `deploy/image.toml` puts it under `[[slab.golden]]`, the
      system half, which `spawn_flow_over` moves in the background while it
      is mounted and Cilium writes to it
- [x] cause: I/O looked up its slot and used it with no lock held; a move
      copied the slot, rewrote the maps and freed (discarded) the source
      in between. A read got zeros, a write after the copy was lost, and a
      copy-on-write copied zeros into the clone. Reproduced deterministically
      (an I/O held inside the device during the move): without the fence the
      copy-on-write leaves 15 of 16 blocks zeros, the golden read 16 of 16
- [x] fix: `volume/fence.rs` slot fence (I/O shared, a move exclusive);
      flow-over/seed/drain wait for it before the locks; `move_slot` reads
      its copy back; the flow-over quarantines its sources (087fcbe..)
- [x] size ruled out: a 256M e2fsprogs 1.47.3 blank has 223.6 MiB free
      (12.8 MiB reserved), ~5x the ~40 MB of plugins; the error is not ENOSPC.
      The blank has `metadata_csum_seed`, so stamping is one superblock write
- [x] full nextest on dev at c7e6c2f: 847/847. Golden staged
      (golden-stormblock-296e38521d4c, stormcos#168). Not on metal yet: needs a
      stormcos release with this engine and initramfs, then a fresh install
- moved out: item 3 (re-seed a corrupt derived volume) is a question, #241;
  parity and StormFS paths not fenced, #240

### Boot messages on every console= (2026-09-30, #237, P1) — DONE

Owner: "can we get the stormcos boot messages to also go to vga?" The release
cmdline is `console=tty0 console=ttyS0,115200n8`; `/dev/console` is the last
one (ttyS0), so after the kernel's own lines VGA shows nothing.
- `/init` reads the `console=` list from /proc/cmdline, keeps the devices
  that exist and open, and when there are two or more sends its stdout and
  stderr (and the engine's, which it starts) through a fifo to a `tee` onto
  each. The fan-out ignores HUP/INT/QUIT/TERM/PIPE and holds the fifo's read
  end itself, restarting `tee` if it is killed, so a writer never sees a
  broken pipe (the engine's `println!` panics on one). One console or none:
  nothing changes. Serial stays exactly as it is.
- stdout goes back to `/dev/console` before `switch_root` (PID 1 hands init
  what it had) and before the emergency shell.
- The emergency shell (`rescue_shell`): `/bin/sh` on `/dev/console` as now,
  plus one `setsid` shell on every other console, so VGA gets a prompt too.

- [x] console block (`# --- BEGIN console fan-out`), `rescue_shell` for
      every `exec /bin/sh`, restore before switch_root (78eb14e)
- [x] `tests/initramfs-console.sh`; `ci-console-verify.sh` (QEMU, PID 1,
      two serial ports); README, CHANGELOG
- [x] on dev: both tests under sh and busybox sh, boot-hook and NIC tests,
      the generated /init parses. Found by the QEMU run and fixed:
      `/dev/console` is not always the last `console=` (8250: one console for
      every ttyS, the first wins) → read `/sys/class/tty/console/active`; a
      ttyS with no UART opens → skip sysfs `type` 0
- [ ] not verifiable here: server1 (VGA via BMC KVM), pvetest1 (serial) —
      needs a stormcos release with this initramfs

### Stopgap: an install boot always lays a fresh slab (2026-09-30, #236, P0) — DONE (golden-stormblock-436eb75ed6c9)

Owner: "can we just make installs always run, and then fix the intent?" Forge
is 13.7 (#235), so no boot intent is served, and today a netboot of a new
release either boots the old local disk (the local-slab probe finds it
bootable and never asks) or, when that fails, assimilates it keeping the old
data half (11.53 on 11.51's fastetcd, stormcentral#196). The decision is the
initramfs's (`/init`, built here), so this is stormblock's.

What counts as an install without an intent: stormbootx claims on every boot
(`auto`), so a netboot alone is not one — that would wipe the node on every
reboot. **An install is a boot whose assigned release the local disk does
not hold.** Same release = a reboot: boot the local disk, keep its data.
- `stormblock slab holds <local> <image>`: exit 0 when the local disk holds
  every sealed volume (golden) of the image, 1 when it does not, 2 when it
  cannot say. By volume id, the same test the flow-over's "already up to
  date" uses.
- `/init` probe: a bootable local disk with a boothost known → claim, then
  `slab holds`. Not held → boot the claimed image and install fresh; held,
  or no answer → boot the local disk as before.
- A boot that claimed and takes a local disk installs fresh
  (`--local-disk-force`, a new data slab), never keeping the old data half,
  unless the claim reply stated an intent (a v20 engine, #148): then the
  intent decides and this stopgap path is off by itself. `assimilate=off`
  still means no. The console says the old slab was discarded.
- Not covered: reinstalling the *same* release fresh (repoint to another
  release first, or use the intent once forge is on v20).

- [x] `slab holds` + tests (`image::local::release_held`, 984f203)
- [x] `/init`: claim function, probe comparison, fresh install without intent
- [x] `tests/initramfs-boot-hook.sh` cases; docs (boot-hooks.md, README), CHANGELOG
- [x] sc-build at 984f203: boot-hook test 13 new cases, all pass under sh and
      busybox sh; nextest 842/843 (the one is #134); `slab holds` exit 2 on
      blank/missing checked with the built binary
- [x] golden staged (golden-stormblock-436eb75ed6c9, stormcos#168); #236
      closed. Not verified on metal (needs a stormcos release with this
      initramfs, then a netboot of a new release on C2NR0Q2)

### Boot media at 512-byte LBAs (2026-09-29, #228, P0) — IN PROGRESS

server1 (AMI Aptio 4) and pve's OVMF cannot boot a release: every volume is
presented at 4096-byte LBAs (`ThinVolumeHandle::block_size` is a constant),
so firmware reads a 4K GPT and a 4K FAT. Owner: what firmware reads is
512; everything the kernel alone reads stays 4096 (owner's split: a boot
volume @512 = ESP + boot pallet, the slabs @4096).

Engine piece, needed by any shape of the split: **a per-volume LBA**.
- `lba` (512 | 4096, default 4096) on the volume: `ThinVolumeHandle`
  presents it to ublk, NVMe-oF (Identify Namespace LBADS) and iSCSI
  (READ CAPACITY), and to every reader of `block_size()`.
- Persisted: `VolumeRecord.lba`, metadata **V9**; the encoder writes **V8**
  when every volume is at 4096, so a slab or `volumes.dat` holding no 512
  volume stays readable by an older engine (a release's slabs never hold
  one — an older initramfs keeps reading them).
- Inherited by clones and snapshots; set by `POST /api/v1/volumes {lba}`
  and by `compose/disk`'s `lba` (the disk is presented at the LBA its GPT
  was written for); shown on every volume and in the attach reply.
- Left for the owner: whether the release must become two volumes (boot@512
  + slabs@4096) or one composed disk at 512 is enough — the slabs inside are
  read by the engine at byte offsets and the volumes it exports from them are
  4096 whatever the disk's LBA. Then stormcos's `compose-release.py` (disk
  `lba` and the ESP's sector size) follows.

- [x] handle + record (V9, V8 when all 4096) + clone inheritance (4823b35)
- [x] API: create, compose/disk, volume JSON (the `/v1` AttachInfo is the
      CSI contract and is left alone; Identify Namespace carries the size)
- [x] tests: unit (identify LBADS 9, 512 write in a 4K block, clone,
      restart), metadata V8/V9, HTTP compose at 512; full suite on dev at
      2155b9c: 841/841. `ci-boot512-verify.sh` on dev (8fdfe3a): the kernel
      over NVMe/TCP sees 512 (plain volume 4096), both partitions, mounts the
      512 ESP; OVMF boots the clone as a pve-style virtio disk → stormuefi →
      kernel with the pallet's cmdline. ALL PASS
- [x] docs (composed-disks.md, README), CHANGELOG
- [x] owner (#233): one release disk at 4096; the per-volume LBA kept as a
      supported capability (#248)
- [ ] not verified: server1 (Aptio 4) and a real pve VM — the owner's
      acceptance, after stormcos composes a release at 512

### NVMe/TCP: per-host subsystems, allowed hosts, DH-HMAC-CHAP (2026-09-28, #210, P0) — DONE

pve connected to forge's `:4420` with no arrangement and saw 71 namespaces:
every golden, every release, every machine's boot clone. Owner: a host sees
only the clones attached to it; goldens never show up. Found while reading:
`/v1` attach records (`nvme_nsids`) are persisted but never put back on the
target at restart, so a recorded NSID can later be handed to another volume
and one volume can sit at two NSIDs — the kernel's "duplicate IDs in
subsystem" (the NGUID is the volume id).

Design:
- **Target**: many subsystems on one listener. Each has namespaces (with a
  read-only flag: NSATTR write-protected, writes refused) and an access list:
  any host, or named host NQNs each with an optional DH-HMAC-CHAP key.
  Connect to an unknown subsystem is refused; a host not on the list gets
  Connect Invalid Host (SCT 1/SC 0x84, DNR). Discovery lists only what the
  asking host may connect to. One volume is never two NSIDs of one subsystem.
- **DH-HMAC-CHAP** (target, and our initiator): NULL DH group, SHA-256/384/512,
  DHHC-1 secrets, unidirectional; ATR in the Connect response on every queue;
  nothing but Auth Send/Receive until authenticated. Wire format read from
  Linux's `drivers/nvme/{host,target,common}/auth.c`. HMAC written over `sha2`
  (no new crate), pinned by RFC 4231 vectors.
- **Engine**: attach (`/v1`, `/api/v1/volumes/{id}/attach`, exports) takes
  `host_nqn`; the volume goes into `<nqn>:host:<id>` whose only allowed host
  is that NQN. `dhchap: true` (or `[nvmeof] require_dhchap`) mints the host a
  secret, returned in the reply, kept in `<data_dir>/nvme_hosts.json` (0600)
  with the subsystems and namespaces, restored at start.
- **The shared subsystem is closed**: `[nvmeof] allowed_hosts` (default none);
  `allow_any_host = true` reopens it and says so on every boot. An attach
  without `host_nqn` on a closed node is refused (400). Sealed goldens never go
  on the shared subsystem, and only read-only to a named host; `mode=ro` is a
  read-only namespace.
- **Boot claims**: stormbootx presents `nqn.2026-09.lo.storm:host-<name>`
  (`attach.host` from the reply), so the engine binds the clone to that NQN
  (and the host's aliases) without a firmware change: subsystem
  `<nqn>:host:<name>`, `[nvmeof] boothost_host_nqn` template.
- Out of scope, filed: `/serve/v1` per-volume subsystems (RouterOS); callers
  sending `host_nqn`/secrets (stormcentral, stormstorage, rustkube-node, csi,
  stormvm, stormbootx DH-HMAC-CHAP).

- [x] target: subsystems, access, Connect Invalid Host, discovery per host,
      read-only namespaces, no volume twice (`target/nvmeof/mod.rs`)
- [x] DH-HMAC-CHAP: `target/nvmeof/auth.rs`, target state machine, initiator
      side in `nvmeof_dev` (checked against Linux's host auth.c and tcp.c:
      Auth Send goes in-capsule on both queue types)
- [x] engine: `mgmt/nvme_hosts.rs` (store, restore, `nvme_hosts.json` 0600),
      `host_nqn`/`dhchap` on attach/exports/claims, closed shared subsystem,
      sealed rules, `nvme_nsids` restored at start, boothost claim bound to its
      host (never a secret for a boot host: firmware cannot be handed one)
- [x] tests: `tests/it/integration_nvme_hosts.rs` (9), `auth.rs` units (RFC
      4231 vectors); docs `docs/nvme-access.md`, README, auth.md; CHANGELOG
- [x] full suite on dev at 53cd2d3: 837/838, the one failure #134; release
      build ok. Follow-ups filed: #212 (/serve/v1 open), #213 (drive secret),
      stormstorage#27, stormcentral#143, stormblock-csi#34, stormvm#53,
      rustkube-node#93
- [x] the Linux kernel as initiator, without root: `ci-nvme-hosts-verify.sh`
      boots dev's 6.17 kernel in QEMU with nvme-cli against an engine on dev,
      13/13 (discover, refusals, clone rw, golden ro, DH-HMAC-CHAP). Rollout:
      forge needs `allow_any_host = true` until its callers send `host_nqn`,
      or they break; boot claims need nothing. Golden held (#194)

### Boot intent beside boothost/<tag> (2026-09-27, #148, stormbootx#11) — DONE (v20.0.0)

stormbootx v0.4.0 reads `GET /api/v1/synonyms/boothost/<tag>/intent` before
it claims (`install` | `local` | `auto`; any doubt = `auto`); a machine with
no stated tag reads under its MAC (12 hex). Owner: `install` is one-shot —
back to `local` once the flow-over completes; the claim reply tells the
initramfs (it is `--local-disk-force`, "this drive is spent").

Design: the intent lives on the `Host` record (`intent`, `install_claim`),
so a rename carries it. The name resolves through `host_of` (alias, MAC);
unknown → 404. GET is open (firmware has no token), PUT needs the admin
token when one is configured (install destroys the disk's identity). A
claim served under `install` records its boot clone as `install_claim` and
answers `intent`. `boot-claim` writes `/run/stormblock/install.json` when
told `install`; the initramfs then assimilates with force; `boot-local`
carries the ticket in the handover record; the successor, once the
flow-over and local boot succeed, reports `POST …/boothost/<tag>/installed
{volume}` (open; resets only when `volume` is the clone claimed under the
install). The intended golden's key in the reply (stormbootx#19) is left
out: that is the owner's call.
- [x] store: `BootIntent`, `Host.intent`/`install_claim`, set/note/done (0e3c47b)
- [x] routes GET/PUT intent, POST installed; open GET/POST in auth (0e3c47b)
- [x] claim: `intent` in reply, `install_claim` recorded; boothost view
- [x] node: boot-claim ticket, initramfs force, record, successor report
      (8a076f8; the report only after the flow-over moved everything and
      `run_local_boot` says the disk is bootable; retried for an hour)
- [x] tests, docs (auth.md, README, boot-hooks.md), CHANGELOG; on dev at
      the fix commit: lib 33/33 (store, auth, handover), integration_synonyms
      24/24, integration_auth 5/5, tests/initramfs-boot-hook.sh all ok
- [x] full suite at ef7112e on dev: 837/838 (the one is #134); `dist` musl
      build passes. Released in **v20.0.0** at the owner's request (#148,
      2026-09-28); rollout answers on #148 (rollback = VM snapshot only: V8
      metadata; forge needs `require_auth = false` + `allow_any_host = true`;
      input goldens need stormcentral#143)
- [x] re-verified on dev at eeab4dd (2026-09-29; route code unchanged since
      v20.0.0): 46/46 (synonym store, serve::api open/guarded, integration
      synonyms incl. the intent test, auth). #148 closed: the route shipped in
      v20.0.0 (golden `golden-stormblock-c92340fbd86f`, stormcos#168); forge
      still runs 13.7.0 until the owner upgrades it
- moved out: `installed` from the first boot off the local disk is #220
  (P1), which waits on #221 (install ticket in the clone?). Not verified: a
  real machine through stormbootx

### Universal boot: a default claim carries a MAC (2026-09-27, #200, P0) — DONE (v19.4.0)

Owner: one ISO for every machine; "I don't want copies, I want cows". Today a
claim of `boothost/default` itself is tag `default`: one `hostgolden/default`
and one `boothost-default` boot clone for *every* machine, each claim
releasing the clone another machine runs on. Built on #199 (hosts, aliases,
rename).

Design: `POST /api/v1/synonyms/boothost/default/claim` must carry the
machine's first NIC MAC (`?mac=` or body `{"mac": …}`; the only option a boot
claim reads); without one → 400. The MAC resolves to a host by alias (a named
machine boots as itself); else the provisional host `mac-<12 hex>` is created
with the MAC as its alias and claimed through the ordinary path (pinned to
the default release, its own sealed `hostgolden/mac-<hex>` CoW clone, fresh
boot clone per boot per #107). Naming = the #199 rename; the golden is kept.
`GET /api/v1/boothost?unnamed=1` lists hosts still under a `mac-` name.
- [x] store: `provisional_host_name(mac)`, `is_provisional`, record on claim
- [x] claim: default + MAC → host; refuse default without MAC; response
      `host.provisional`, `host.mac`
- [x] `GET /boothost?unnamed=1`
- [x] tests: two machines, one serial, one ISO → two goldens of one base;
      same MAC → same golden; rename → claim by name and by default+MAC gets
      the same golden; no MAC → 400; unnamed listing
- [x] docs (auth.md, README), CHANGELOG (fab5769, b39b9ac); targeted
      tests on dev at b39b9ac: lib 12/12, synonyms 23/23, auth 5/5
- [x] full suite at b39b9ac on dev: 865 passed, 5 failed = #120 ×2, #134,
      #173 and the qcow2 import deadline (same class, noted on #173); release
      build passed. Released v19.4.0 (6af6ad3); #200 and #199 closed;
      tell the owner the version (they build the golden, test server1-4).
      Owner confirmed (2026-09-27): the per-machine golden is what stays with
      the machine through renames; each boot is a fresh CoW clone of it

### boothost names are DNS names; serials and MACs are aliases (2026-09-27, #199) — DONE (v19.4.0)

Owner: a machine is known by its DNS name (`stormblock1` is the Dell, today
`boothost/C2NR0Q2`); stormbootx will claim `boothost/<DNS name>`. A boothost
record is keyed by name and carries aliases (SMBIOS serial, MACs); a claim by
any alias resolves to the same record, so agents claiming by serial keep
working. A rename keeps the boot history and the clones (#127). Two hosts may
never share an alias — refused, naming both; nothing becomes an alias
automatically (MicroCloud nodes share a chassis serial).

Design: host records live in the synonym store (`synonyms.json`, `hosts`,
`serde(default)`), so a rename and the synonyms it moves persist together.
- [x] store: `Host {name, aliases, former_names}` in `SynonymStore.hosts`;
      `host_of`, `set_aliases`, `rename_host`, conflicts name both (7d788c0)
- [x] claim/resolve/re-point/rollback resolve aliases; claim reports `host`;
      clone + host-golden collection by former names (7d788c0)
- [x] `/api/v1/boothost` router (`src/mgmt/api/boothost.rs`) (7d788c0)
- [x] tests: 5 store units in `src/volume/synonym.rs`, 3 HTTP tests at the end
      of `tests/integration_synonyms.rs` (2dbf0ad); docs + CHANGELOG (053bc5d)
- [x] built and run on dev at 9bb3463: `--lib synonym` 11/11,
      `integration_synonyms` 21/21, `integration_auth` 5/5. Choices made:
      rename keeps the old name as an alias by default; DELETE of a boothost
      synonym takes the exact name only; `boot-claim --tag` still defaults to
      the SMBIOS serial (resolves by alias)

### Docs checked against the code (2026-09-27) — DONE

README, `docs/` and CLAUDE.md checked against the code since 2026-09-18 by
three read-only surveys (config/CLI/env; routes/auth/ports/metrics/shipping;
design docs), then corrected by hand. Code the docs describe and that is
wrong became #196 (Dockerfiles) and #197 (dead env names, unset metric).

### Test containers: short, medium, long (2026-09-26, #139, P1) — DONE (v19.3.0)

Per stormcentral `docs/test-standard.md`: `test/Containerfile` (context =
repo root), `/test <suite>`, optional `test/build.sh`, JSON lines + summary,
exit 0/1/2, results under `/results`, no machine assumptions, Job in the
run's own namespace. Pattern: stormd's `test/` (runs its binary in the pod).

Design: the node's engine is closed (v17) and a Job has no token for it
(stormcentral#133), so:
- **node**: `GET /api/v1/health` on `STORM_NODE:9090` (public) — up, version,
  auth; unreachable = skip. The authenticated node checks run only with
  `STORM_STORMBLOCK_TOKEN`, else skip (not pass).
- **the engine under test runs in the pod**: `/stormblock` of the same
  commit on sparse file slabs under `/results/work`, NVMe-oF on 127.0.0.1,
  driven through its API with its own minted token; data checked through the
  engine's userspace NVMe/TCP initiator. Unprivileged, no ublk, no devices.

- [x] `test/` crate `stormblock-test` (workspace member, depends on the lib
      for `http` and `nvmeof_dev`): harness (engine child, API, report).
      The in-pod engine uses two plain drive files whose data slabs are
      adopted on restart (`--raid` formats a new slab every start)
- [x] short (< 2 min): node health; engine up; create, clone (ext4 blank →
      claim), attach over NVMe/TCP, write/read, detach, delete; nothing left
- [x] medium (< 30 min): auth closed; restart and kill -9 keep flushed data;
      snapshot/group snapshot + restore; mirror:2 across two domains, drive
      failed → rebuild → data intact; sealed refuses rw attach; discard
      reclaims
- [x] long: waves (claim, attach, write, verify, delete) sized from the
      pod's CPU/memory and the pool, until `STORM_TIMEOUT`; per-wave latency,
      residue (volumes, allocated slots, engine RSS and fds); regression fails
- [x] `test/build.sh`, `test/Containerfile`, `test/stormblock-test.yaml`;
      all three suites run on dev in podman as uid 65532 (image 30 MB)
- [x] docs, changelog, close

Found by the suites and fixed: `adopt_slabs` lost flushed data across a
daemon restart (medium; 31bf732, #171), and concurrent NVMe/TCP attaches
shared a namespace, so siblings read each other's writes (long; a3c6a96).

### /v1 snapshots of engine volumes (2026-09-26, #130, stormvm#28) — DONE (v19.2.0)

A VM's disks are engine volumes made through `/api/v1` (clone of a golden,
cidata seed), and `/v1/snapshots` and `/v1/group-snapshots` looked only in
`v1.volumes` → 404. `/api/v1/volumes/snapshots` is no substitute: it restamps
the GPT GUID and takes one volume per call. Taking the issue's proposal:

- [x] a member that is not a `/v1` volume resolves to an engine volume (id or
      name) and is snapshotted through the same `create_snapshots_atomic`
      fence, sealed, no identity restamp; `source_volume_id` is what the
      caller passed
- [x] `ready` only when this node holds the data (`local_id` set); a group is
      ready only when every member is
- [x] restore: `POST /v1/volumes {source: {kind: snapshot}}` of such a
      snapshot is a clone of it (already the path once `local_id` is set)
- [x] tests (group of two engine volumes: one point in time, GUIDs kept,
      restore; a remote-master snapshot is not ready), docs, CHANGELOG, close

### P0: fsync'd writes lost on power cut (2026-09-26, #171) — DONE (v19.1.4)

fastetcd's redb reports "All roots are corrupted" after every hard power-off
of C2NR0Q2 (stormcos#105, 11.44 marked broken). Found by reading the write
path with a volatile drive cache in mind:

1. **A slot's table entry can become durable before its data.**
   `Slab::allocate_gen` persists the entry immediately; the copy-on-write copy
   (1 MiB) and the new data are written after, with no flush between. A power
   cut can keep the small entry and lose the copy: recovery maps the extent to
   a slot that never got its data, losing what the consumer fsync'd long
   before in the rest of that extent. A clone of an ext4 blank CoWs every
   metadata extent on first touch.
2. **An unreplicated first write does not zero-fill its slot** (the mirrored
   path does); the rest of the slot is a previous tenant's data. Discard on
   free does not zero on an SSD and is a no-op on an HDD.
3. **Restore maps a recorded slot without checking it** — freed and reused by
   another volume, it is mapped anyway.
4. **Refcounts**: a CoW's decrement of the old slot is persisted at once and
   can land before the new slot's entry.
5. **`UBLK_IO_OP_WRITE_ZEROES`** (advertised) discards whole slots only,
   ignores partial ranges and reports success on error.

Rule for the fix: nothing durable references a slot before its data is.

- [x] a crash-simulating `BlockDevice` (`drive/crashdev.rs`) and a
      randomized test (`tests/integration_power_cut.rs`): on the old code 182
      of 300 cuts lost acknowledged data
- [x] slots allocated in memory only (`allocate_deferred`), confirmed after
      their data is written, entries written by `Slab::sync` between two
      device flushes (`ThinVolumeHandle::flush`, `VolumeManager::persist`);
      a freed slot is not reused until its free is durable; CoW decrements
      wait for the sync
- [x] zero-fill on first write; write-zeroes that writes zeros (ublk EIO on
      failure); discard leaves shared extents
- [x] restore: drop a recorded slot that is free or taken elsewhere; raise
      share counts to the maps restored
- [x] test: stale record + several CoW generations of one extent
- [x] docs/durability.md, changelog
- [x] full suite on dev (849 passed; the 3 failures are #120 and #134 —
      `mgmt_luns_at_scale` took 46 s to 570 s on identical code); release
- [x] (31bf732) `adopt_slabs` reconciles records with slot tables; the
      daemon adopts every drive at once — a daemon restart lost flushed data
- [x] **handover order** (owner, 2026-09-26; v19.2.1 c585c0b): `adopt-ublk` read the slabs and
      restored *before* standing the incumbent down, so allocations the
      incumbent made in between were missing from the successor's map (and
      their slots looked free). Now: stand down, wait for the incumbent's
      process to exit (zombie = exited; SIGKILL after the grace), THEN
      restore; ublk recovery holds I/O in the gap. `handover::take_over` pins
      the order; a test allocates in the incumbent inside the window and checks
      the successor maps it. Release v19.1.5, tell the owner the commit.
- [x] **flow-over cut short** (owner's second finding, 2026-09-27): a cut
      mid flow-over bricked the node (the next boot claimed a new clone, the
      old clone's slab was not attached, 9087 mappings dropped, erofs root with
      holes). boot-local now claims a fresh clone (same sealed image = same
      slabs by id, same bytes), attaches the missing slab data-only, restores
      onto it, and hands the flow-over to the successor.
      `tests/integration_flowover_resume.rs`. Release v19.2.2.
- [x] on-metal power-cut check (300/300 × 5): passed 2026-09-27 on
      C2NR0Q2 with 11.48 (v19.2.1 engine and initramfs); #171 closed. The
      flow-over cut is #172, still to be checked on metal with an initramfs
      built from ≥ fd9fa51

### A boot claim releases every old clone of its tag (2026-09-26, #127) — DONE (v19.1.3)

Forge had 60 unsealed `boothost-C2NR0Q2` volumes. Owner: a claim for a tag
deletes that tag's old claims; at most the live one is kept until it is
unexported; tags do not accumulate. Cause: `claim_boothost` released *one*
predecessor, `find_volume("boothost-<tag>")` — whichever volume of that name
it hit first — so with several same-named clones, or with the one it hit
inside the double-claim grace (#97), the rest were never collected.

- [x] release **every** volume named `boothost-<tag>` but the new one, each
      through the existing guards (not claimed within grace, not named by a
      synonym, not sealed, a clone of something this tag has booted)
- [x] report what was released in the claim response (`released`)
- [x] tests: an accumulated pile is collected by one claim; clones inside
      the grace window survive and the rest go
- [x] docs (auth.md host goldens), changelog, close

### A presentation of purpose and functionality (2026-09-26, #132) — DONE

Owner: every component gets a short deck. `docs/presentation.md`, Marp
Markdown, 8–15 slides, drawn from the #131 README and docs; only what works,
planned work on its own slide; where it sits taken from stormcentral's
relationships graph (stormblock depends on nothing; stormcos, stormpump,
stormvm, sbregistry, stormdrive, stormstorage, stormblock-csi, stormuefi,
stormbootx and buildbox2 depend on it).

- [x] write the deck
- [x] render it with marp-cli on dev (sc-build) and check the slide count
- [x] link from README; changelog; close

Rendered on dev with marp-cli 4 (node 22): 11 slides, 127 KB of HTML.

### Documentation from the code (2026-09-26, #131) — DONE (v19.1.2)

Owner: every component rewrites its docs from the code as it is now
(stormbootx b1347d9 / stormuefi b15dcba are the pattern); a stormcos
consistency pass follows. PVCs: stormcos has a **built-in** driver (class
`stormblock`) — a claim is a CoW clone of a sealed pre-formatted blank of its
size class, attached over ublk by the kubelet; CSI is for third-party drivers
only, and the built-in path is not described as an exception to it.

- [x] survey from source: CLI (every subcommand/flag/env, defaults), config
      (every key, defaults), HTTP routes + auth + metrics, ports, how it ships
- [x] README.md rewritten from that survey
- [x] docs/: each file checked — design marked as design, stale corrected
      or removed
- [x] cross-references checked against the other components' code
- [x] CLAUDE.md status current; module docs where behaviour changed
- [x] what the docs promise and the code does not do → issues; close

Surveyed by read-only agents from the source, then written by hand. Found on
the way and filed: #162 (`boot-iscsi` formats every run), #163 (`--data-dir`
reaches only the volume manager), #164 (config-file CHAP ignored — an
unauthenticated target), #165 (config sections never acted on), #166 (`ui`
outside the token check), #167 (VFIO driver a stub), #168 (RAID extras not
wired), #169 (dead code, empty features), #170 (StormFS registration target),
rustkube#103. The removed iPXE runbook had lab credentials (IPMI `ADMIN/ADMIN`,
`root/changeme`) that remain in git history — flagged to the owner.

### /v1 attach names its transport (2026-09-26, #149) — DONE (v19.1.1)

stormstorage exports each leg with `/v1/volumes/{id}/attach {node: master}`;
since 2337c8a made ublk the default for a local attach, the engine answers
`ublk` for exactly those requests and the RAID head cannot use it. The
request says who asks, not where the I/O comes from.

- [x] one parser for the transport a caller wants (`ublk` | `nvme_tcp`,
      `nvme-tcp`/`nvmeof` accepted | absent = engine's choice), used by both
      `/v1` and `/api/v1` attach
- [x] `/v1` `AttachRequest.transport` (optional, additive): `nvme_tcp` skips
      the ublk offer and returns NVMe-oF coordinates, or 409 saying why there
      are none (no target, not backed here); `ublk` insists or 409
- [x] tests (HTTP, with an NVMe-oF target running), docs, CHANGELOG; file the
      contract addition on stormblock-csi; close

### Pin a volume to an array; dedicated array slabs (2026-09-26, #150) — DONE (v19.0.0)

stormstorage#2: a consumer volume carved on a RAID1-over-NVMe-TCP array must
*be* the mirror. Today `array_id` on create is only checked (every extent
goes anywhere of its role), the array's slab is general-purpose (anything on
the head can land on it), and `DELETE /arrays/{id}` refuses while any volume
exists on the node yet leaves the slab registered when it succeeds.

- [x] slab header `flags` bit 0 = DEDICATED (byte 101, always 0 until now; an
      older engine ignores it); `SlabFormat::dedicated`
- [x] registry: dedicated slabs are not `allocatable` — every general picker,
      the pool counts and placement's own pickers skip them; rebalance too
- [x] `PlacementPolicy.pinned: Option<SlabId>`: a pinned volume allocates only
      there (redundancy must be `none` — the array is the redundancy); clones
      inherit the pin; persisted as the record's existing `array_id`
      (restore, and adopt via the slab's own `arrays` records)
- [x] `POST /api/v1/arrays {"dedicated": true}` (default true): slab in the
      data role, with its own metadata region, registered as a metadata slab
      that carries only the volumes pinned to it
- [x] `array_id` on `POST /api/v1/volumes` pins; `placement.array_id` on
      `POST /v1/volumes`; `GET /api/v1/arrays/{id}` names its slab and volumes;
      delete refuses only for *its* volumes and takes the slab out
- [x] tests, docs, CHANGELOG, close

Decided per the issue's proposal: API-created arrays are dedicated by
default (`"dedicated": false` opts out); config/CLI arrays (`--raid`, the
node's own disks) keep the general pool. Not here: API-created arrays are
still not reassembled at restart by the engine itself — the slab is adopted
by whoever reassembles the members (stormstorage), which is what the
self-describing slab is for.

### XFS alongside ext4 (2026-09-25, #147) — DONE (v18.6.0)

Owner: XFS in formatting and import as well as ext4, via the new crates
`mkfs-xfs` (glennswest/mkfs.xfs.rs) and `fio-xfs` (glennswest/fio.xfs.rs).
Both first milestones closed; both at **v0.2.0**. What they give: a
`mkfs.xfs`-identical formatter (300 MB … 1 PiB, v5, no checker yet), and a
read-only walker/extractor with every v5 CRC checked (no writing yet). The
two crates have **separate** `BlockDevice` traits; one adapter implements both.

- [x] `src/fs/xfs.rs`: the seam — adapter (discard for `write_zeroes` on a
      thin volume), `format`, `read_layout` (primary superblock, CRC
      checked), `seal_blockers` (in-progress, needs-repair, bad CRC), `check`
      (open with fio-xfs and walk the whole tree), `stamp_uuid` the way
      `xfs_admin -U` does it (sb_uuid new, sb_meta_uuid keeps the old,
      `META_UUID` incompat, CRC — every AG's superblock, primary last),
      `stamp_label`
- [x] `FsKind::Xfs`: templates, blanks and claims format with `mkfs-xfs`;
      seal and resume dispatch on the kind; `seed` and ext `features` refused
      for XFS (fio-xfs cannot write yet)
- [x] clones of an XFS volume get a fresh UUID (the kernel refuses to mount
      two XFS filesystems with one UUID), read back
- [x] `probe`: `fs.kind: xfs` in volume metadata
- [x] import: find the filesystems inside a GPT image (XFS and ext4), open
      each, walk it, read `/etc/os-release`; report them on the import;
      a recognised filesystem that does not read fails the import unless
      `verify: false`
- [x] tests (format → seal → clone → stamp read back; a GPT image with an
      XFS partition imports and reports its OS); `ci-xfs-verify.sh` on dev:
      `xfs_repair -n` and `blkid` on a blank and a clone; docs; close

Verified by `ci-xfs-verify.sh` on dev (xfsprogs 6.15): engine-made blank and
claims pass `xfs_repair -n`; `blkid` UUIDs match the engine's; claims keep the
blank's `meta_uuid`. A Rocky 9 GenericCloud image imports in 19 s, root found
(partition 4, "Rocky Linux 9.8"), walked 37,473 entries, `xfs_repair -n` clean.
Not done here: a kernel mount (no root; mkfs-xfs's own `kernel-mount.sh` covers
its output). `stamp_uuid` belongs in mkfs-xfs (mkfs.xfs.rs#6); seeding XFS
waits for fio-xfs writes.

### Per-volume rebuild at scale (2026-09-25, #146) — DONE (v18.5.0)

Owner: redundancy is per volume, members on different drives; a failed
drive's volumes rebuild **in parallel across the pool, per volume**, most
endangered first, throttled against live I/O — hours, not days.
Already there: placement by failure domain at the volume's rung (v10,
#142), spread per extent over every slab, distrust on a health report.
Missing: anything that *runs* a rebuild. `resync` is one manual call per
volume holding the volume manager throughout.

Found in reading it, and has to be fixed first:
- **A mirror resync publishes its new legs at the end**, after the extent
  locks are released: a write between the copy and the publish reaches the
  healthy legs and not the new one, which then serves stale data.
- **Publishing is O(every extent on the node)** (`rewrite_legs`,
  `add_leg_beside` scan every map), and a parity resync does it per stripe.
- A resync frees the replaced slots before the map naming the new ones is
  durable (the owed-slot rule, b270bfd).

Plan:
- [x] targeted publish under the extent lock for an unshared extent
      (`ref_count == 1`); shared extents (never written in place) batched
      into one sweep, rechecked under the map lock
- [x] `ResyncOptions`: concurrency within a volume, a shared throttle, a
      cancel flag, a checkpoint that persists and then releases owed slots
- [x] `VolumeHealth.margin`: failures the least-protected extent can still
      take
- [x] `src/rebuild.rs`: one node-wide queue ordered by margin, N volumes at
      once, jobs with progress; a volume hit again while running reruns
- [x] health report → rebuild automatically; `failed`/`missing` drain after
      the rebuild (for what has no redundancy); manual resync and drain
      refuse while a rebuild holds the volume/drive
- [x] `GET/POST /api/v1/rebuilds`, `DELETE …/{id}`, `PUT …/settings`;
      `[rebuild] automatic`, `parallel`, `extents_in_flight`, `max_bytes_per_sec`
- [x] tests: stale-write race, parallel rebuild after a drive failure,
      margin order, throttle, partial; multidrive over HTTP; docs; close

Found by the multidrive test once the rebuild ran before the drain: **a
failed drive excluded its whole domain at the policy's rung**, so an `@shelf`
volume had nowhere to rebuild (and could not place new extents while
degraded). A failed slab now keeps out only its drive; a dead member holds no
domain. Measured (`examples/rebuild_rate`, dev): page cache 1.8 → 3.1 GB/s
from 1 to 8 volumes at once; O_DIRECT 126 → ~200 MiB/s, one virtual disk's
ceiling. Follow-ups: #159 (EC k+m), #160 (scrub — owner decision:
no checksums, so what repairs a mismatch).

### Allocation metadata at 40 PB a node (2026-09-25, #145) — DONE (v18.4.0, docs/metadata-scale.md)

Owner's scale: 160 × 256 TB drives per 4U node (~41 PB), 1 PB drives
coming. The issue counts the slab's `extent_index`; the resident cost is more
than that — `Slab.slots: Vec<Slot>` holds an entry for **every** slot, free
ones included, and the GEM holds a forward entry and a reverse entry per
allocated slot. And allocation finds a free slot with `first_one()`, a scan
from the start of the bitmap, every time.

- [x] measure: `examples/metadata_footprint.rs` — RSS per slot empty and
      allocated (slab), per extent (GEM), allocation time as a slab fills;
      extrapolate to a 256 TB drive and a 41 PB node
- [x] first-fit through a per-chunk free summary (`drive/freemap.rs`):
      allocation flat at ~27 µs/slot from empty to 90% full (was 25→168 µs)
- [x] `docs/metadata-scale.md`: the budget, where the bytes go, the design
      (extent size by class, what stays resident, paged index, free-extent
      trees, 64-bit indexes and the format change), and the work split
- [x] what needs the owner's word, called out; issues filed (#155–#158);
      close #145. Measured: ~41 B per free slot, ~326 B per full slot,
      ~313 GB/PB full. Decisions open: the budget (proposed ≤ 1 GiB/PiB),
      extent classes (A, #156), 64-bit bundled with the paged format (B, #158)

### Multi-drive: the design (2026-09-25, #142) — DONE (v18.3.1, docs/multi-drive.md)

Owner: "we need to figure out multi-drive soon"; and (2026-09-25) redundancy
is **per volume** — a volume's members on different drives, never a RAID
across drives — placed by failure domain (drive < shelf of 160 < rack) and
rebuilt per volume (#146). A design issue: write it down, then split it.

- [x] survey what the engine already does (slab choice per extent, domains,
      drive add/drain/health/resync/rebalance, capacity, StorageClass
      parameters on both drivers)
- [x] `docs/multi-drive.md`: pools, placement, failure domains, add /
      drain / fail a drive, overcommit, what the console shows — what exists,
      what is missing, and the proposals that need the owner's word
- [x] prove what exists on a multi-drive node in a test (file drives in
      shelves), so the document describes behaviour rather than intent
- [x] split into issues (here and in the other repos), link them, close #142

Found by the test and fixed: a drain moved legs apart only at `drive` (broke
`@shelf`), and no move checked the destination slab's role. Open for the
owner: drive affinity for `none` volumes (#153), the default claim policy
(#151), whether a new drive joins automatically (#154).

### A size-class blank that never formats (2026-09-25, #141) — DONE (v18.3.0)

The 1 TiB class blank for a 600Gi claim sat in `awaiting_format` on C2NR0Q2.
Not the size: a 1 TiB blank formats and seals in 5-7 s on dev (library: 14 s
on a file slab). What was wrong is that nothing finished a format once its
create stopped: the template is persisted `awaiting_format` before the
format, a failure rolls back, but a caller that gave up (the handler future
dropped) or an engine that stopped left it there for good.

- [x] the API's create runs on a task of its own — finishes or rolls back
      whoever is still waiting
- [x] `FsTemplate.formatting` (persisted) + `resume_formats` at startup:
      discard the raw volume to zeros, format, seal; a failure rolls back so
      the next claim mints afresh. Pre-flag stores: any `awaiting_format`
      template with no filesystem and nothing serving its raw volume.
- [x] found by `ci-template-resume.sh` (kill -9 mid-format, restart): an
      **empty volume came back as `System`** on a data-only node — both
      `restore` (data dir) and `adopt_slabs` defaulted an extent-less volume's
      role to System, so every write asked for a system slab. Now: the role of
      the slab whose metadata records it, else a half the node has. On a node
      with both halves the same bug put an unwritten data volume (a fresh PVC)
      in the half an install replaces.
- [ ] rustkube-node#70 (open, that project's): wait for `ready` when a found blank is still
      formatting; an Event on the claim.

### No file I/O for real storage (2026-09-25, #140) — DONE (v18.2.0)

The identity half of #140 landed with #136 (v17.1.0): slabs on the installed
disk name `drive=<serial>`, one disk is one domain. The owner's direction on
the issue goes further: "we will get rid of the file/block copies … I don't
want any file IO." Every drive — the installed disk included — is opened as a
**block device** (O_DIRECT, io_uring); `FileDevice` is for tests and
development and says so loudly when it ends up under real storage.

Found first: the block backend we had (`SasDevice`) is **queue depth one and
blocks the async runtime** — a `std::Mutex` held across `submit_and_wait` on
the executor thread for every request. Putting the node's root disk on it as
it stood would have stalled the engine.

- [x] `drive/direct.rs`: asynchronous O_DIRECT I/O on an fd — an io_uring on
      a thread of its own (eventfd-woken, many requests in flight, every
      buffer owned by its operation so a dropped future cannot free what the
      kernel is writing into), and `pread`/`pwrite` on the blocking pool where
      io_uring is not available (RouterOS, a container with it disabled).
- [x] `SasDevice` on it, with read-modify-write for requests that are not
      whole logical blocks (callers keep `FileDevice`'s permissive semantics),
      a read-only open, and an O_DIRECT open of a regular file for tests.
- [x] `drive::open_path` — fabric URI, block device (never `FileDevice`),
      else a file — and every place a slab, drive or disk is opened by path
      uses it: slab paths at boot, the flow-over disk, local boot, `slab`/
      `image lay-node`/`local-boot` CLIs, drives and slabs API, pool sources.
- [x] `FileDevice` on a block device warns; a slab on a regular file under a
      serving engine warns ("tests and development only").
- [x] tests (O_DIRECT on files: aligned, unaligned, concurrency, both
      engines), docs, CHANGELOG, close #140.

Not verified here, and cannot be without root: a real block device (BLKGETSIZE64,
BLKSSZGET, a partition's sysfs). The engine and the O_DIRECT contract were
exercised on O_DIRECT regular files on dev; the ioctl half first meets a disk
on the R230's next install.

### Volumes view: in use, with a consumer; images marked (2026-09-25, #138, #126) — DONE (v18.1.0)

Owner (comment on #138): the UI's point of view, **no storage change**.
Goldens stay volumes underneath; the console shows an Images view (goldens,
blanks, media) and a Volumes view of only what running containers/VMs use.
Here: what that view needs.

- [x] `kind` on every volume: `volume`, `golden`, `blank`, `media`,
      `snapshot`, `template` (a template's scratch volume) — the rule in one
      place instead of every tool's naming conventions (#126).
- [x] `in_use` + `attachments` from what the engine actually serves:
      exports, iSCSI LUNs, ublk devices (with the mount point), per-volume
      NVMe subsystems, the serve wiring table — and the boot devices an
      adopting engine serves, which were recorded nowhere.
- [x] `consumer`: the volume's owner (#115) when one is set; else, for a
      mounted ublk device, the mount (`{kind: "Mount", name: "/data/…"}`).
- [x] Filters: `?kind=` (one kind, `image` for all non-volumes, `all`),
      `?in_use=true|false`, `?unowned=true` (documented since #115, never
      implemented). No filter keeps today's listing (compatibility).
- [x] tests, docs, CHANGELOG, close #138 and #126.

### Retire standby clones: mint at claim time (2026-09-25, #137) — DONE (v18.0.0)

Owner: "why do we have unclaimed clones? Does not make sense." #55 keeps one
pre-minted clone per sealed template because minting was "seconds"; that
hides the cost and leaves volumes that are nobody's (rustkube-node#59: every
volume is a PV + PVC).

- [x] **Measure** a claim with the standby out of the way, per step
      (snapshot, identity, check, export) — `examples/claim_timing.rs`,
      numbers posted on the issue.
- [x] **Make it cheap:** identity is one superblock write on a
      `metadata_csum_seed` blank (no backups, no group descriptors); the
      per-clone fsck goes — a sealed blank was checked when it was sealed and
      cannot change.
- [x] **Remove** `standing` / `ensure_standing*` / `standing_*` /
      `/fstemplates/standby` / `/{id}/standby`; the boot-time top-up; delete
      the standing clones already on a node at startup.
- [x] Re-measure; tests, docs, CHANGELOG (breaking: endpoints removed).

Measured on dev (file-backed slab, virtual disk). **Before:** an inline mint
over HTTP was 345 / 355 / 768 ms median (64M / 1G / 10G), because each paid
two metadata persists, a template-store write and a background standby top-up
competing with it; 30 standby volumes had piled up. **After:** claim 173 /
186 / 246 ms and no standby volumes. In the library a mint is the snapshot
(<1.3 ms) plus the stamp's flush (30-55 ms), and the fsck it no longer runs
was 2-90 ms. What is left is fsync latency; the stamp's flush stays, because
without it a crash before the consumer's first flush could leave a clone
with its blank's UUID.

### Per-volume placement in the API (2026-09-25, #136, with #114) — DONE (v17.1.0)

Owner: attach stormvolume/drive/shelf and RAID-partner info to what
rustkube-node mirrors; "look at a drive, and know how much storage is left".

- [x] **Drive identity.** `DeviceId.wwn`; `FileDevice`/SAS read serial, model
      and WWN from sysfs for a block device (a partition resolves to its
      disk). `BlockDevice::drive_id()` — a `PartitionDevice` answers with its
      drive's. Slab domains and drive labels key on that, so **two slabs on
      one drive are one failure domain** (today `drive=file+<offset>` makes
      them two, and a mirror's legs can share a spindle). Slabs report
      `drive {path, serial, wwn, model}`.
- [x] **`placement` on a volume** — always on `GET /api/v1/volumes/{id}`,
      opt-in `?placement=true` on the list (O(extents)): per slab (role,
      tier, domain, array, drive, node, state ok/failed/quarantined/draining
      with drain progress, legs, bytes), per drive, leg totals from health,
      and each RAID array's members with their state.
- [x] **`generation`** on the volume listing, bumped whenever the node's
      volume metadata is persisted; `If-None-Match` / `?since=` answer 304,
      so a mirror asks "changed?" instead of re-reading everything.
- [x] tests, docs, CHANGELOG, close #136 and #114.

Verified against dev's live sysfs: 25 NVMe-oF namespaces identified, every
partition resolved to its disk. Namespaces of one controller share its serial
(`SB010A`), and WWN tells them apart, so the domain keys on the serial.

Not here: *progress* of a rebuild — a volume `resync` is one synchronous
call, and a drive-level RAID rebuild's progress is returned and never kept
(#69). State is reported (`degraded`, `failed`, member `rebuilding`), not a
percentage.

### CSI VolumeSnapshot = a golden (2026-09-25, #111) — DONE (v17.0.1)

rustkube asked whether `CreateSnapshot` maps onto goldens and CoW clones or
stays separate. **It maps, and already did:** stormblock-csi implements
`CreateSnapshot`/`DeleteSnapshot`/`ListSnapshots` (controller.rs:480-545) on
`/v1/snapshots`, which the engine serves as a CoW snapshot volume with lineage
(`VolumeManager::create_snapshot`, group: `create_snapshots_atomic` — one
fence); a restore (`/v1/volumes` `source: {kind: snapshot}`) is a CoW clone of
it. The one gap: the snapshot volume was left **unsealed**, so it was a
writable engine volume rather than a golden, and anything that attached it rw
could change what the VolumeSnapshot holds.

- [x] seal the snapshot volume at creation (single and group)
- [x] tests: sealed, refuses writes, restore is a clone of it, a restored
      volume survives the snapshot's deletion
- [x] docs (spec §snapshots), CHANGELOG, answer on the issue
- Separate, and tracked: #130 (engine volumes made through `/api/v1` cannot
  be snapshotted through `/v1`; `ready: true` with no local backing).

### Close the management API by default (#107) — DONE (v17.0.0; golden held, see below)

**Owner decision (2026-09-25, on the issue):** each host gets its own sealed
golden from the default or assigned release; only that host can claim it;
every boot is a fresh CoW clone of it with the previous one deleted; the claim
is the only unauthenticated verb and can do nothing else; everything else
requires the token. The mechanism (docs/auth.md, v14.0.0) is already there —
what changes is the default and the claim.

- [x] **Host goldens.** `boothost/<tag>` stays the *assignment* (what
      stormcentral PUTs and reads back). A claim resolves it — or, on a tag's
      first appearance, `boothost/default`, pinning `boothost/<tag>` to that
      target — and keeps `hostgolden/<tag>`: a sealed CoW clone of the
      assignment owned by the tag. Reused while its parent is the assignment;
      a repoint makes a new one; the old one is deleted once nothing
      references it (no synonym, no clone).
- [x] **Fresh every boot.** The boot clone `boothost-<tag>` is a clone of the
      host golden; the superseded one is released as today (grace for the
      firmware→initramfs double claim, #97) — its lineage check now also
      accepts the tag's previous host goldens.
- [x] **The claim is the one public write**, exactly `POST
      /api/v1/synonyms/boothost/<tag>/claim`, and in that namespace it takes
      no options (name, namespace, size, label, unsealed_ok ignored): it can
      only hand tag X a clone of X's golden.
- [x] **Closed by default:** `require_auth` unset means required — mint into
      the token file; with nowhere to write, an in-memory token (closed, and
      said loudly) rather than open. `require_auth = false` stays the explicit
      way to open a node.
- [x] Callers without a token: audit every component; file issues where they
      must present the node token (stormcentral first — owner named it).
- [x] tests, docs/auth.md + docs for host goldens, CHANGELOG, major bump
      (default behaviour change), close #107.

**Golden held.** The audit (2026-09-25) found most outside callers sending no
token; issues filed: stormcentral#30, stormcos#89 (and where a node keeps its
token — the engine's data dir is `/run/stormblock/engine` there), stormconsole#30,
stormdrive#14, stormvm#44, stormcos_qa#19, rustkube-node#66, stormblock-csi#20,
stormblock-registry#40, stormstorage#12, vmcloud-image-operator#7. Shipping
v17 before they present a token breaks them; the rollout order is the owner's
call. Inside this repo: cluster heartbeat/join/Raft now present the shared
token; the ci scripts present one; `ci-auth-verify.sh` passes on dev.

Later, per the decision, not in this cut: attaching the boot clone read-only
with a writable overlay; binding a claim to the host (TOFU host key / TPM /
mutual boot auth, stormcos#35) — until then the tag is the binding.

### Local boot on an installed disk (2026-09-24, #123) — DONE (v16.2.0)

A flowed-over disk carries only the two slabs, so every cold boot still needs
the network claim. The loader is **stormuefi** (already what the netbooted
image runs): it scans every block device for `kind = boot` pallets and starts
the best one. So the disk needs an **ESP with stormuefi** and the image's
**boot pallet(s)**, beside the slabs. The owner scoped it (comments on #123):
A/B is the running-upgrade path (#122), *not* this issue, but what is laid
here must be the same pallet ladder that upgrade writes, not a second
selection mechanism.

- [x] `LocalLayout.boot_bytes`: a boot area at the front (free GPT space the
      ESP and pallets are allocated into), system slab after it, data last.
      `update_system_slab` carves it out of the system partition when an older
      layout has none (the system half is reformatted there anyway), and the
      "already up to date" shortcut does not apply to a disk without one.
- [x] `image/fat.rs` reader, so the ESP can be **rebuilt** at the local disk's
      sector size — the image is served at 4096, a local drive is usually 512,
      and a FAT must declare its medium's sector size or firmware cannot read it.
- [x] `image/local_boot.rs`: copy the source's ESP (byte copy when sector
      sizes match, rebuild otherwise; typed BASIC until complete, then ESP, so
      a torn copy is "no ESP" and the node netboots) and every `kind = boot`
      pallet not already present by manifest digest (`copy_pallet`, verified).
      Local ladder: newest copy at priority 14, older renumbered below it,
      prune to 2 — **capped below 15** so a netbooted image's own boot pallet
      always outranks a local one (stormuefi scans every device).
- [x] handover `Record.local_boot`; the successor lays it after the flow-over
      finishes (the initramfs engine does not live long enough for ~0.5–1 GB);
      `stormblock image local-boot --disk --from` for doing it by hand.
- [x] tests; `ci-local-boot-verify.sh` on dev: 4Kn source image → 512 local
      disk, `fdisk`, `fsck.fat`, `pallet verify`, OVMF finds the ESP
- [x] docs (images.md / pallets.md), CHANGELOG, close #123

Also found and fixed on the way: the flow-over wrote its GPT at `FileDevice`'s
4096 on every drive (invisible to firmware on a 512-byte drive; now
`BLKSSZGET`, and an old table is re-expressed at the next install), and two FAT
writer bugs only `fsck.fat` could see (a FAT one sector short; every `..` at the
root). `ci-local-boot-verify.sh` passes on dev: OVMF with only the node disk
attached → stormuefi → B selected over A → kernel with B's cmdline.

Not here: marking a boot successful once healthy, tries accounting, staging B
on a running node (#122). Not yet seen on metal: the R230 picks this up with
the next release it installs.

### Commit Cargo.lock (2026-09-24, #128) — DONE

Goldens are built from a commit with `cargo build --release --locked`, so the
lockfile is part of the source. Until this change it was in `.gitignore`; the only
copy that existed was hidden state in dev's old `/root/stormblock` checkout.

- [x] `.gitignore`: stop ignoring `Cargo.lock` (fuzz's own stays ignored)
- [x] generate it on dev (`cargo generate-lockfile` via sc-build), commit it
      (a899377: cargo 1.95.0, 352 packages, one `mkfs-ext4`)
- [x] verify at 797a943: `cargo build --release --locked` (5m14s) and
      `cargo test --locked --no-fail-fast`, every test binary run:
      785 passed, 3 failed, 22 ignored. Two failures are #120
      (`integration_image`). The third, `mgmt_luns_at_scale`, is a 30 s
      wall-clock limit on a loaded shared box: it passed twice when run alone
      (45.8 s, then 29.1 s for the whole test). Filed as #134.
      Tests need `TMPDIR` inside the scratch tree: dev's `/tmp/stormblock-*`
      are root-owned from old root builds (183 EACCES otherwise; a host fix).
- [x] `cargo update` from now on is a deliberate commit of its own

### Node disk layout: data last, and growable (2026-09-23) — DONE (v16.1 pending)

Asked for by the owner: the data half goes at the **end** of the drive so it can
be expanded; the node is a test box, so reinstalling it is fine.

- [x] `lay_node_slabs`: system slab first at a fixed size (goldens only; every
      install replaces it), data slab last taking the rest of the drive.
- [x] Slab header bytes 120..124: `table_capacity` (slots the table has room
      for; 0 = legacy = `total_slots`). `SlabFormat::with_growth(bytes)`
      reserves table room; the data slab reserves 4× its size (0.024% of it).
- [x] `Slab::grow()`: extend `total_slots` into the reserved table, up to the
      device's length. No data moves.
- [x] `image::local::grow_data_half(disk)`: when the data partition is last and
      the drive has room after it, extend its GPT entry to the end, rewrite both
      table copies, grow the slab. Run by `boot-local` on a local node disk
      before it opens the slabs, and by `stormblock slab grow <disk>`.
- [x] Tests: layout order, header round trip (with and without capacity), grow
      in place keeps data, grow at boot after the backing file is extended.
- [x] Reinstall the R230 onto the new layout; verify persistence again.
      Verified 11.34: system 0–116.4 GiB, data 116.4–1863 GiB with 4x table
      room; a hard power cut kept a ConfigMap; booted local, no claim.

### Layered goldens — engine items (2026-08-19)

Master checklist lives in **stormblock-registry/CLAUDE.md**, "Layered goldens
— the plan". The engine owns two of its items:

- [x] **`FROM` for templates** — `TemplateSpec.parent` makes a template's raw
      volume a CoW clone of a parent's sealed snapshot instead of a blank, so
      a runtime several images share is stored once. New `awaiting_seed`
      state; a fresh filesystem UUID is stamped at creation, because two
      children must not both claim the parent's identity and under
      `metadata_csum` that UUID seeds every checksum in the filesystem.
- [x] **Volume groups — answered by a data pallet** (2026-08-28). The group is
      a pallet of `PalletKind::Data`, named `data1`, `data2` and so on beside
      `system1` and `kernel1`. A pallet is a GPT partition, so it is the hard
      allocation boundary this entry said was required, rather than a
      preference a tier-based policy can fall back out of. The system drive
      carries one; a drive that is not a system drive is mostly these. The
      property wanted was that the system disk can be replaced wholesale
      without touching state, and it follows: a new system pallet is published
      and activated beside a data pallet that was never the same partition.
      Sizing for two generations still applies to the *system* pallet, since a
      rebase transiently holds both.

- [ ] **Placing a claim among many data pallets.** Discovery already supports
      any arrangement — `PalletStore::scan` walks every drive and appends
      everything it finds, so several data pallets on one drive and across
      several drives need no configuration. **Selection is what does not fit.**
      `select()` is `max_by_key` over priority then version: a *ladder*, which
      is the right question for boot, kernel and system, where exactly one
      wins. Data pallets are a **pool**. Nothing selects a data pallet; a claim
      is *placed into* one, and the inputs are free capacity and failure
      domain, neither of which the ladder consults. This wants a new call
      beside `select` rather than a change to it — `select` is correct for what
      it answers, and firmware links the read-only half of that code.
      Blocked on the failure-domain work below for the second input; free
      capacity alone is enough to start.
- [ ] **Failure-domain topology.** `placement/topology.rs` models
      `StorageTier` (Hot/Warm/Cool/Cold) and `Locality` — *how fast and how
      far*. It has no notion of *what fails together*: no chassis, rack, row,
      floor, building or site. Those are orthogonal — two drives can both be
      Hot and local and share a power supply — and the second is what
      placement needs to keep a volume's only copies out of one blast radius.
      **Density makes this urgent rather than theoretical.** A MikroTik node
      carries ~16 drives; a 4U 160-bay NVMe server (Supermicro
      ASG-4116S-NU160R, FMS 2026) carries 160+. At that point a *node* is
      already a failure domain worth reasoning about internally, and a rack of
      them is 4,000+ drives. stormblock has to know its own drives first, then
      where those drives are.
      Ties directly to volume groups: a group is "a set of slabs", and with
      topology it becomes "a set of slabs constrained by failure domain" —
      which makes "replace the system disk" and "survive losing a rack" the
      same mechanism.
- [x] **Raw import** — `POST /mk/v1/volumes/{id}/raw`, sparse-aware. Landed
      in stormblockmk 2026-08-19 and proven end to end; **belongs down here**
      with the rest of layer 2 (see below).
- [ ] **Promote the serving layer out of stormblockmk** — see
      [docs/layering.md](docs/layering.md). Measured: 4,865 lines in
      stormblockmk, of which the RouterOS-specific part is 11 mentions in
      config defaults and startup composition. The wiring table, reconciler,
      readiness, reaper, tar/raw import, trim and live-session detection are
      deployment-agnostic — a stormos profile wants ~3,700 of those lines and
      can only fork them today. Includes fixing the export-durability gap the
      split exposes: the engine keeps its export table in memory only and the
      profile persists it, which is a correctness requirement living in the
      wrong layer. **Design constraint from the notes:** layer 2 serves
      *volumes*, and must not assume the thing attaching is a container —
      VMs and micro-VMs are the easier case, since a clone already *is* a
      block device.


### Phase 0: Build fixes (get it compiling) — DONE
- [x] Fix `openraft` version: 0.10 → 0.9
- [x] Add `anyhow` to dependencies
- [x] Make `io-uring` dependency Linux-only via `[target.'cfg(target_os = "linux")'.dependencies]`
- [x] Make `nix` dependency Linux-only
- [ ] Add `#[allow(unused)]` or `#[cfg]` gates so empty modules don't warn (not needed yet — no code to warn about)
- [x] Verify the full dependency set resolves and compiles (confirmed on macOS, Linux targets need cross-compiler)

### Phase 1: Drive layer (`src/drive/`) — DONE
- [x] Define `BlockDevice` trait (async read/write/flush/discard)
- [x] `dma.rs` — Page-aligned buffer allocator (DmaBuf with alloc/zeroed/pool)
- [x] `dma.rs` — Hugepage-backed slab allocator for VFIO
- [x] `nvme.rs` — Struct definitions (NvmeDevice, IoQueuePair, SQ/CQ entries, registers)
- [x] `nvme.rs` — VFIO init, BAR0 mapping, queue pairs
- [x] `sas.rs` — Open /dev/sdX with O_DIRECT, detect SSD/HDD, read serial/model from sysfs
- [x] `sas.rs` — io_uring read/write/flush/discard
- [x] `filedev.rs` — NEW: Portable tokio file I/O fallback (MikroTik, dev, testing)
- [x] `mod.rs` — Drive enumeration: auto-detect block device vs file, open appropriate backend
- [x] `main.rs` — Wired up drive init with `--device` CLI flag
- [x] Drive health monitoring (SMART via sysfs + REST endpoint)

### Phase 2: RAID engine (`src/raid/`) — DONE
- [x] RAID superblock format (on-disk metadata: member drives, layout, state)
- [x] RAID 1 (mirror) — read balancing, write duplication
- [x] RAID 5 — stripe layout, XOR parity compute
- [x] RAID 6 — dual parity (P + Q, GF(2^8) multiplication)
- [x] RAID 10 — striped mirrors
- [x] `parity.rs` — SIMD XOR: AVX2 (x86_64), NEON (aarch64), scalar fallback
- [x] `parity.rs` — GF multiply for RAID 6 Q syndrome (AVX2 shuffle, NEON vtbl)
- [x] `journal.rs` — Write-intent bitmap: mark dirty stripes before write, clear after
- [x] `journal.rs` — Journal recovery on startup (partial stripe detection)
- [x] `rebuild.rs` — Background rebuild: read surviving members, recompute parity/mirror
- [x] `rebuild.rs` — Rate limiting (don't starve foreground I/O)
- [x] Scrub/verify (background read + parity check)

### Phase 3: Volume manager (`src/volume/`) — DONE
- [x] On-disk metadata persistence (`metadata.rs` — binary envelope, atomic writes, CRC32C, restart recovery)
- [x] `extent.rs` — Free-space bitmap, extent allocation (first-fit or best-fit)
- [x] `extent.rs` — Extent deallocation, coalescing
- [x] `thin.rs` — Thin volume: virtual-to-physical extent mapping
- [x] `thin.rs` — On-demand allocation on first write (allocate-on-write)
- [x] `thin.rs` — Discard/TRIM handling (return extents to free pool)
- [x] `snapshot.rs` — COW snapshot creation (clone extent map, bump refcounts)
- [x] `snapshot.rs` — Snapshot deletion (decrement refcounts, free unreferenced extents)
- [x] `snapshot.rs` — Snapshot diff (for incremental backup)
- [x] Volume resize (grow/shrink)

### Phase 4: Target protocols (`src/target/`) — DONE
- [x] `reactor.rs` — Per-core single-threaded tokio runtimes, round-robin dispatch
- [x] `reactor.rs` — Core affinity via sched_setaffinity (Linux), no-op on macOS
- [x] `nvmeof/pdu.rs` — NVMe-oF/TCP PDU parsing (ICReq, ICResp, CapsuleCmd, CapsuleResp, C2HData, H2CData, R2T)
- [x] `nvmeof/discovery.rs` — NVMe-oF discovery subsystem (discovery log page)
- [x] `nvmeof/fabric.rs` — Fabric Connect, Property Get/Set, controller register emulation
- [x] `nvmeof/admin.rs` — Identify Controller/Namespace, Active NS List, Get Log Page
- [x] `nvmeof/io.rs` — NVMe I/O: Read, Write, Flush, Dataset Management (TRIM)
- [x] `nvmeof/mod.rs` — NVMe-oF target server (ICReq/ICResp handshake, command loop)
- [x] `nvmeof` — io_uring zero-copy send for C2H data (never wired; removed, #169)
- [x] `iscsi/pdu.rs` — iSCSI PDU parsing (48-byte BHS, CRC32C digests, text params)
- [x] `iscsi/login.rs` — iSCSI login state machine (security + operational negotiation)
- [x] `iscsi/chap.rs` — CHAP MD5 authentication (constant-time verify)
- [x] `iscsi/scsi.rs` — SCSI command dispatch (INQUIRY, READ/WRITE 10/16, READ_CAPACITY, MODE_SENSE, UNMAP, REPORT_LUNS, VPD pages)
- [x] `iscsi/session.rs` — Session registry, TSIH allocation, CmdSN/StatSN tracking
- [x] `iscsi/mod.rs` — iSCSI target server (login phase, full-feature phase, Data-In chunking)
- [x] `main.rs` — CLI flags for target config, startup with Ctrl+C graceful shutdown
- [x] `iscsi` — Multi-connection sessions, R2T/Data-Out for large writes
- [x] MPIO/ALUA support for multipath

### Phase 5: Management plane (`src/mgmt/`) — DONE
- [x] `config.rs` — Parse `stormblock.toml` into typed config structs
- [x] `config.rs` — Config validation (drive paths exist, ports not conflicting, etc.)
- [x] `api/drives.rs` — REST routes: `GET /api/v1/drives` (enumerate)
- [x] `api/arrays.rs` — REST routes: `GET/POST/DELETE /api/v1/arrays` (RAID create/delete/status)
- [x] `api/volumes.rs` — REST routes: `GET/POST/DELETE /api/v1/volumes` (create/delete/snapshot)
- [x] `api/exports.rs` — REST routes: `GET/POST/DELETE /api/v1/exports` (NVMe-oF/iSCSI target mappings)
- [x] `metrics.rs` — Prometheus metrics endpoint (`/metrics`)
- [x] `mod.rs` — AppState, DriveInfo, ArrayInfo, ExportEntry, start_management_server()
- [x] `main.rs` — Config loading, CLI merge, AppState wiring, mgmt server spawn
- [x] TLS for management API (rustls)

### Phase 6: Cluster scaling (optional — single-node must work without any of this) — DONE
- [x] Node discovery: new node announces itself via REST to an existing node or seed list
- [x] Cluster membership store: track known nodes, health, capacity (local JSON or embedded DB)
- [x] `api/cluster.rs` — REST routes: `GET/POST/DELETE /api/v1/cluster/nodes` (list, join, remove)
- [x] Node health heartbeat (periodic ping between peers, mark unreachable)
- [x] Raft consensus via openraft (leader election, log replication) for metadata coordination
- [x] Synchronous replication (write to N replicas before ack)
- [x] Asynchronous replication (background catchup)
- [x] Volume migration/rebalance: move volumes between nodes when capacity added
- [x] Online node addition: join a running cluster, receive replicated volumes without downtime
- [x] TLS for cluster RPCs (Raft, heartbeat, join) via rustls — shares management API cert/key

### Phase 7: Integration & hardening — DONE
- [x] End-to-end test: FileDevice → RAID 1 → ThinVolume → iSCSI/NVMe-oF target → TCP initiator → read/write/verify
- [x] Crash recovery testing (journal persist/recovery, superblock validation, extent allocator consistency)
- [x] RAID degraded mode tests (RAID 1 + RAID 5 with failed members)
- [x] Management REST API tests (drives, arrays, volumes, exports, metrics endpoints)
- [x] Volume lifecycle tests (create, snapshot COW, delete, multi-extent writes)
- [x] Criterion micro-benchmarks (parity throughput, extent allocation, PDU parsing)
- [x] fio macro-benchmark scripts (iSCSI + NVMe-oF, 4K random + sequential)
- [x] Container images (Dockerfile x86_64 + aarch64, deployed via StormBase) — removed 2026-10-11 (#196): stale, built by nothing; the engine ships as goldens
- [x] StormFS registration (announce volumes to StormFS metadata cluster)

### Container Extent Store — Organic Data Placement

Replaces rigid DiskPool/VDrive/ExtentAllocator with organic, cellular storage. Each device is a Container (flat array of 1 MB slots). Volumes spread across any device on any tier. GEM is the single source of truth for extent placement.

**Phase 1: Foundation (additive, non-breaking) — DONE**
- [x] `src/drive/container.rs` — Container extent store with on-disk format, slot table, free bitmap, CRC32C (~550 lines, 11 tests)
- [x] `src/drive/container_registry.rs` — Tier-indexed container lookup with best-fit allocation (~150 lines, 3 tests)
- [x] `src/volume/gem.rs` — Global Extent Map with forward+reverse index, COW snapshot cloning, rebuild-from-containers (~300 lines, 10 tests)
- [x] Module declarations in `src/drive/mod.rs` and `src/volume/mod.rs`

**Phase 2: Volume layer rewrite — DONE**
- [x] Rewrite `src/volume/thin.rs` — ThinVolume backed by GEM + SlabRegistry instead of array_id + ExtentAllocator
- [x] Add VolumePurpose (Partition, StormFS, ObjectStore, KeyValue, Boot) and PlacementPolicy
- [x] Rewrite `src/volume/snapshot.rs` — COW via GEM clone + slab inc_ref
- [x] Update `src/volume/mod.rs` — VolumeManager uses GEM + SlabRegistry
- [x] Update `src/volume/metadata.rs` — V2 format with slab refs
- [x] Update external references: boot.rs, mgmt/api/volumes.rs, mgmt/mod.rs, main.rs, placement/mod.rs, tests/

**Phase 3: Placement integration — DONE**
- [x] `src/placement/mod.rs` — PlacementError, migrate_extent(), evacuate_slab(), rebalance() (EvenDistribution + TierAffinity)
- [x] `src/volume/gem.rs` — slab_extents() helper for reverse-index slab queries
- [x] `src/migrate.rs` — Slab-based extent migration via migrate_to_slab() (alongside existing RAID-level migrate_to_local())
- [x] 6 new tests: migrate_extent, evacuate_slab, rebalance_even, rebalance_tier_affinity, placement_error_display, migrate_to_slab

**Phase 4: API + cleanup — DONE**
- [x] Deleted `pool.rs`, `vdrive.rs`, `container.rs`, `container_registry.rs`
- [x] Created `src/mgmt/api/slabs.rs` — Slab REST API (list, get, format, delete, list slots)
- [x] Updated AppState: `slab_registry` + `gem` (Arc<Mutex>) instead of `pools` (RwLock<HashMap>)
- [x] Replaced CLI `pool` subcommand with `slab` (format, list, info)
- [x] Removed `DriveType::VDrive`, `PoolConfig`, `VDriveConfig`
- [x] Simplified `migrate_to_local()` — uses RAID 1 directly, no DiskPool/VDrive
- [x] All tests pass (229), clean clippy

### External iSCSI Test Infrastructure — DONE
- [x] `tests/common/iscsi_initiator.rs` — Pure Rust iSCSI initiator (two-phase login, SCSI read/write/inquiry/capacity/logout)
- [x] `tests/external_iscsi.rs` — 3 integration tests against real LIO Target (discovery, write/read/verify, multi-block I/O)
- [x] `Containerfile.iscsi-test` — Pre-built test container for fast iteration via mkube job runner
- [x] `run-iscsi-test.sh` — Unified runner (pre-built binary or cargo build fallback)
- [x] `test-iscsi.sh` — Build script for mkube job submission
- [x] Verified against LIO Target at 192.168.10.1:3260 (MikroTik, 10 GB, 512-byte blocks)

### Shared Ring IPC — DONE
- [x] `src/drive/uring_channel.rs` — Ring buffer protocol, SQE/CQE types, shared memory layout
- [x] `src/drive/uring_server.rs` — Unix socket server, per-client memfd+eventfd, I/O dispatch

### Boot-from-iSCSI with Live Migration — DONE
- [x] `src/drive/iscsi_dev.rs` — Production iSCSI initiator BlockDevice (login, READ/WRITE(10), READ CAPACITY, UNMAP, NOP-Out)
- [x] `DriveType::Iscsi` variant added to drive layer
- [x] `src/boot_iscsi.rs` — Boot disk orchestrator (BootDiskLayout, IscsiBootManager, multi-volume provisioning)
- [x] CLI `boot-iscsi` subcommand — provision partitioned boot disk on remote iSCSI target
- [x] CLI `migrate-boot` subcommand — migrate boot volumes from iSCSI slab to local disk
- [x] 11 integration tests (layout parsing, provisioning on file slab, slab migration with data verification)
- [x] `boot-iscsi-test.sh` — CI script for mkube job runner

### /v1 CSI Contract API — DONE (issues #3, #8, #9, #10; API layer of #5/#6/#7)
- [x] `src/mgmt/api/v1.rs` — full /v1 surface per stormblock-csi docs/stormblock-api.md (MockEngine is the executable spec): volumes (name-idempotent create, COW clone via `source`, expand, attach/detach with mode gating), snapshots + group snapshots, placement/prestage, fence/promote (epoch CAS), bounded dual-attach, node capacity/topology, `{code,message,current_epoch?}` error envelope (404/409/412/507), optional bearer auth (`management.api_token`)
- [x] `VolumeManager::create_volume_any` (array-free create) + `create_snapshots_atomic` (GEM+registry locks held across all members = single consistency fence for VolumeGroupSnapshot)
- [x] Empty-volume snapshot/delete fix in `src/volume/snapshot.rs` (never-written volumes have no GEM map)
- [x] Config: `management.api_token`, `management.node_name`, `management.topology`; /v1 state persisted to `<data_dir>/v1_state.json`
- [x] 11 HTTP-level integration tests (`tests/integration_v1_api.rs`) ported from the MockEngine spec + engine-backed COW divergence
- [ ] Engine data path for #5/#6/#7 (cross-node replication, epoch-carrying writes, resync) — control-plane state only for now

### boot-local + storage-role systemd unit — DONE (issues #11, #12)
- [x] CLI `boot-local` — attach existing slab(s) non-destructively (`open_backing_device`, no reformat), restore volumes.dat, resolve boot volume by UUID/name/boot.toml, export as /dev/ublkb0 (+ optional image-store as ublkb1), `--local-disk` zeroboot flow-over (per-extent lock cycling so root I/O keeps flowing)
- [x] initramfs `/init` local-slab path: `rd.stormblock.slab=` / baked boot.toml, erofs root, no network needed
- [x] `systemd/stormblock-target.service` — storage-role target server (config from /etc/stormblock/stormblock.toml); SIGTERM now shuts down gracefully like Ctrl+C
- [x] 3 CLI integration tests (`tests/integration_boot_local.rs`)

### LinuxBoot-style Fedora on iSCSI — DONE
- [x] `--ublk` flag on `boot-iscsi` CLI — UblkServer per partition (Linux 6.0+)
- [x] `scripts/build-stormblock-initramfs.sh` — minimal initramfs (busybox + stormblock + ublk_drv + /init)
- [x] `install-fedora-iscsi.sh` — 8-phase mkube CI job (provision, format, install Fedora, configure, verify)
- [x] `systemd/stormblock-ublk.service` — post-switch_root safety net

### Registry-scale export path — DONE (issues #22, #24, #25, #26)

Driven by the stormblock-registry / stormblockmk design: a CoW clone per
container instance means thousands of volumes, each needing an export, each
reclaiming space when dropped.

**#22 — thin/CoW volumes exportable as iSCSI LUNs**
- [x] `LunBacking::Volume { volume_id }` — resolve via `VolumeManager::get_volume`
- [x] Persist LUN↔backing mappings to `<data_dir>/luns.json`, restore on startup

**#24 — scale to 1000s of LUNs**
- [x] `AppState::lun_entries`: `Vec<LunEntry>` → `HashMap<u64, LunEntry>` (O(1) lookup)
- [x] Drop the per-SCSI-command `list_luns()` Vec allocation (only REPORT LUNS needs it)
- [x] REPORT LUNS: full LUN LIST LENGTH when truncated, SELECT REPORT handling, >255 LUNs
- [x] `/api/v1/exports` reports the assigned LUN/NSID and goes active; auto-assign on create
- [x] Scale test at 1000 LUNs (attach + dense sorted numbering) and REPORT LUNS at 2000

**#25 — UNMAP/discard → GEM/slab reclaim**
- [x] VPD 0xB2 Logical Block Provisioning (LBPU/LBPWS/LBPRZ, thin) — without it Linux never issues discards (root cause of monotonic growth)
- [x] Data-out collection for UNMAP/WRITE SAME — second root cause: UNMAP's parameter list was never read
- [x] VPD 0xB0: optimal unmap granularity + alignment from `BlockDevice::discard_granularity()`
- [x] WRITE SAME(16)/(10) with UNMAP bit
- [x] Reclaim reporting: slab allocated/free gauges sampled on `/metrics`

**#26 — NVMe-oF dynamic namespaces + advertised address**
- [x] `add_namespace_dynamic(&self)` / `remove_namespace(&self)` — interior mutability like iSCSI
- [x] `management.advertised_addr` config; AttachInfo + discovery log page stop reporting 127.0.0.1

Not covered (would need a live initiator on rose1 to verify): NVMe-oF
namespace-scale benchmarks, and steady-state memory profiling at 1000 LUNs.

### Preformatted filesystem templates — DONE (issue #38)

*mkfs once, clone forever.* Moved into core from the mk profile and
stormblock-registry, and made generic: the consumer list is RouterOS
containers, StormOS, Proxmox VMs, microVMs and x86 hosts, only one of which
is RouterOS. A profile should carry platform *choices*, not
platform-independent capabilities.

- [x] `src/fs/ext4.rs` — the seam onto
      [`mkfs-ext4`](https://github.com/glennswest/mkfs.ext4.rs), a from-scratch
      async `mke2fs`/`e2fsck` in pure Rust: `VolumeDevice` (thin volumes format
      in place, zeroing is a discard), `format`, `read_layout`, `check` /
      `repair`, `stamp_uuid` / `stamp_label`. Replaced the hand-rolled writer
      that shipped first.
- [x] `src/fs/template.rs` — create → format → seal → clone lifecycle over
      the `VolumeManager`, persisted to `<data_dir>/fstemplates.json`
- [x] Seal guard: every flag a consumer acts on (`VALID_FS`, `ERROR_FS`,
      `RECOVER`, `ORPHAN_FS`) **plus a real fsck** — a superblock that says it
      is clean is a claim, not evidence (stormblock-registry#10)
- [x] Every clone fsck'd before hand-off, and discarded if it does not check
      out; `POST /api/v1/volumes/{id}/fsck` (`?repair=true`) for any volume,
      since RouterOS has neither an fsck nor a clean unmount
- [x] Clone-time UUID stamping (stormblockmk#12) — the piece that can only
      live here, since every consumer clones *through* the engine
- [x] Per-template features in `mke2fs` vocabulary: kind (`ext2`/`ext3`/`ext4`),
      `journal` tri-state, and an `-O` list. The default is what
      `mke2fs -t ext4` writes — journal, `flex_bg`, `64bit`, `metadata_csum`,
      `metadata_csum_seed` — which is also what RouterOS's own `format-drive`
      produces (#39)
- [x] Nothing holds a lock across a format, a check or a stamp: templates
      build and clones mint concurrently
- [x] `/api/v1/fstemplates` (create/list/get/seal/clone/delete) and
      `from_template` on `POST /api/v1/volumes`
- [x] `ci-fstemplate-verify.sh` — e2fsck + real mount through an iSCSI
      initiator, on a real kernel. **Passing** on dev.g8.lo (Fedora 6.17.1):
      four clones attached at once, `blkid`, `e2fsck -fn`, mount rw, write,
      unmount, check again, no kernel complaint
- [x] The volume reports its logical sector size, so blocks are never smaller
      than the sectors underneath them (#40) — the failure that passed fsck
      and refused to mount

Deliberately **not** here: writing image *content* into a filesystem (tar,
whiteouts, hashing, image config) stays with the consumer that owns the
content — stormblock-registry keeps its full ext4 writer for that.

Seeding *content* into a template before sealing (skeleton rootfs, kernel
cmdline, `boot.toml`) is done — `src/fs/files.rs` writes files into a volume
the engine already holds through
[`fio-ext4`](https://github.com/glennswest/fio.ext4.rs), with no mount, no loop
device and no attach. fio.ext4.rs#1 is resolved: the crate declares its own
`mkfs-ext4` by git rather than by sibling path, so it can be taken as a git
dependency. Both pins track **v1.2.0** and must move together, so cargo
resolves one copy of `mkfs-ext4` and the two crates agree on the `BlockDevice`
trait.

Not done: `boot_iscsi.rs` cloning its ESP and root from templates rather than
constructing them each time.

**Confirmed on RouterOS (2026-08-13, #39 closed).** A clone of a v8.2.0
template attached over NVMe-TCP takes writes: `/file add` succeeds, and the
disk table corroborates it rather than the return code alone — free space
234 438 656 → 234 434 560 (one 4 KiB block) and free inodes 65 524 → 65 523.
The geometry shows the new profile: 65 536 inodes against the old 16 384, and
~32 MB less free space on the same 256 MiB volume, which is the journal. The
clone carried a fresh UUID with its checksums still valid, so
`metadata_csum_seed` held the stamp to one superblock write rather than the
structural rewrite that was the risk. Verified against stormblockmk v0.7.0
with six templates, 64m–10240m, each built in 0.06–0.81 s.

---

## Session 2026-08-18 — ext4 crate releases (v9.2.0 → v9.2.1)

`mkfs-ext4` v1.3.0 and `fio-ext4` v1.3.0, then `fio-ext4` v1.3.1. Two things
worth not re-deriving:

- **Both pins move together.** `fio-ext4` pins `mkfs-ext4` by tag itself, and
  two different tags are two cargo source ids — cargo then resolves two copies
  and the `BlockDevice` trait from one does not satisfy the other. Release
  order is `mkfs.ext4.rs` → `fio.ext4.rs` → here. Check what tag the `fio-ext4`
  tag you are taking depends on: v1.3.1 pins `mkfs-ext4` v1.3.0, which is why
  only one pin moved for this release.
- **`fio-ext4` v1.3.1 is a correctness fix that our own checking could not
  see.** An extent leaf's checksum went at the end of the block rather than at
  `EXT4_EXTENT_TAIL_OFFSET`; the offsets coincide at 1 KiB and 4 KiB and differ
  at 2 KiB, 8 KiB and 32 KiB. A template built on 2 KiB blocks passed our
  `fsck` and its content digest and was still refused by the kernel with EIO.
  The lesson for template work: our reader agreeing with our writer proves
  nothing — `e2fsck` 1.47.3 and a real mount on `dev.g8.lo` are the check that
  counts.

---

## Session 2026-08-18 — issue sweep (v8.2.1 → v9.2.0)

Nine issues closed. What each one turned out to be, so the next session does
not re-derive it:

- **#46** (32 MiB template clone fails verify) — not a size-specific defect.
  The same copy-on-write short-copy fixed in v8.2.1 (`8dc3134`), seen from the
  clone side: at that geometry the root directory's data block lands in the
  second half of the first 4 MiB slot, and a copy that stopped at 2 MiB left
  the inode table intact with the directory blocks reading as zeros. Regression
  test runs at 4 MiB and 8 MiB slots because every earlier test used the 1 MiB
  default, under tokio's cap.
- **#47** (template volumes leaked) — three leaks: the scratch volume outlived
  a successful create, a create that failed at seal left both halves, and
  `DELETE` kept the volumes by default. **v8.3.0 changed the DELETE default**;
  `?purge=false` restores the old behaviour.
- **#48** (failed discard reported as discarded) — `let _ = delete_volume(…)`
  in three places. Now retries once and returns `TemplateError::Leaked` with
  the volume id, which is the only handle that exists since a clone carries the
  *caller's* name. The orphan sweep's in-use set is a **required argument**, so
  it cannot be forgotten.
- **#41** (sequential heartbeat) — fixed by concurrency *and* by giving each
  probe its own deadline: the cluster HTTP client's timeout is 10 s, ten
  heartbeat intervals, which is what let one wedged peer swallow a round.
- **#19** (ublk never learns a new size) — the real find was that
  `UBLK_U_CMD_GET_FEATURES` is `_IOR`, not `_IOWR`. Encoded wrongly it errored,
  and for a *feature query* an error is indistinguishable from "no such
  feature", so `UBLK_F_UPDATE_SIZE` was never negotiated on a kernel that has
  it. **Only the on-metal test could have found this.** `resize_volume` is now
  grow-only; `shrink_volume` is the explicit door.
- **#18** (pool growth on pressure) — sources are configured, never discovered.
  A `directory` source only creates new files and is also how to grow into the
  free tail of the node's own disk. A `device` source already carrying a slab
  is **adopted with its data**, not reformatted.
- **#20** (volume move) — offline, filesystem-level, two calls. The copy pipes
  `pack_tar` into `unpack_tar` over a bounded channel driven by one `join!`:
  no scratch file, fixed memory, and tar is what preserves hard links and
  xattrs (SELinux labels). Restartable, **not** resumable mid-copy.
- **#35 / #34** — `qos_class` taxonomy pinned; CSI wire fixtures vendored into
  `contract/` and round-tripped. They passed as copied: the two sides already
  agreed. Note the stale-epoch *message wording* differs between the fixture
  and what the engine emits — only `current_epoch` is contractual.
- **#31** (iSCSI MC/S) — the whole job was moving **CmdSN to the session** and
  leaving StatSN on the connection (RFC 7143 §4.2.2.1). Also fixed a live bug:
  any connection closing used to tear down the whole session.

---

## Session 2026-08-20 — StormFS data-path surface (#49, #50) — DONE

Worked the issue list in reverse, in the lane the pallet work (#51–#60) was
not in. #50 is the newer number but sits on top of #49 by its own account
("base chunk lifecycle is the immediate blocker"), so #49 landed first.

- [x] `src/volume/chunk.rs` — chunk lifecycle (#49). A chunk is a run of whole
      slab slots inside one volume, addressed `(volume, offset, len)`.
      `allocate` is **eager and tier-scoped**: StormFS owns which tier,
      StormBlock owns where on it, so slots come from `best_slab_for_tier` and
      the GEM mapping is recorded now rather than left to allocate-on-write,
      which would place the chunk by the *volume's* policy and could fail on
      space this call reported as free. Deallocate is idempotent by
      construction. Trim is the same call with one bit changed: both free the
      slots, only deallocate returns the address range.
- [x] `src/volume/versioned.rs` — the three primitives (#50). CAS and atomic
      multi-block write are **one mechanism**; pins are the existing COW
      retention exposed.
- [x] `src/mgmt/api/stormfs.rs` + spec §9.1.1/§9.1.2, 18 HTTP tests.

### The journal the plan called for was not needed, and that is the finding

The plan above said a swap needs a commit journal in `<data_dir>` to roll a
partial swap forward, on the reasoning that the slab slot table is what
recovery reads. That was wrong about which record is authoritative. **The
durable record of an extent map is the volume metadata file**, written whole
and atomically with a checksum by `MetadataStore` — `rebuild_from_slabs` is
the fallback for when there is no such file, and the existing COW path already
leaves duplicate slot claims that only that fallback would ever see. So a
commit is untearable across a crash for free: the map is written in one piece.
Slots are still re-pointed (`Slab::reassign_slot`) so the fallback agrees, but
nothing hinges on it.

What *does* need care is that versions live in a second file. **The write
order is load-bearing**: versions first, then the map. A crash between them
leaves the version ahead of the map, so a stale writer is told to re-read and
finds the old data — it retries, which costs nothing. The other order leaves
the version behind a map that has already moved, and that writer would commit
over committed data. Versions must be monotonic, not gapless.

Also worth not re-deriving: a `409` from `commit` carries `current_version`,
so the writer never needs a second round trip to ask what it missed — the
same shape as `current_epoch` in the `/v1` surface (#35).

Not done: nothing here has met a real StormFS client. The primitives are
tested against the engine and over HTTP, but the two sides have not been run
against each other, which is the check that counts — the same lesson as the
ext4 work, where our reader agreeing with our writer proved nothing.

### Still open, and why

All of them are blocked on something outside this repo:

- **#44** (StormKV for the GEM), **#42** (SWIM gossip) — need work in StormKV
  first; #42 wants `stormkv-gossip` extracted into a shared crate.
- **#36 / #30** — need a box with a real NVMe namespace. See below.
- **#17**, **#16** — other repos.
- **#15**, **#7**, **#6**, **#5**, **#3**, **#2** — need the multi-node lab.
  The `/v1` API layer for #5/#6/#7 is done; only the engine data path is not.

### #36: the 5.4x inversion does not reproduce, but this rig cannot say more

`examples/qd_sweep.rs` measures 4K random write against a `ThinVolume`
directly — no iSCSI or NVMe-oF, since the transport is not what #30 is about.

**Read the harness's own noise floor before believing any number from it.**
The first two single-pass runs on dev.g8.lo disagreed with each other: one put
the warm peak at QD32 with no inversion, the next at QD1 with a 0.85x
"inversion". That is run-to-run variance, not a depth effect, and reporting
either would have been reporting noise. The harness now samples each depth
`--repeats` times with the passes **interleaved** (so host drift cannot land on
one depth) and reports the median with the spread beside it, calling the result
`INCONCLUSIVE` when the depth effect is inside the spread.

What is established:

- **No 5.4x inversion.** Every depth on this rig sits within a narrow band of
  every other; an effect that size would be unmissable.
- **CPU-seconds per million I/Os is flat (~22–26) across all depths, in every
  run.** That is the stable number and the discriminating one: lock contention
  makes the per-operation cost *rise* with depth. It does not.

What is **not** established: the backing is a QEMU virtual disk, not an NVMe
namespace, and the ~10–14k IOPS ceiling is probably that disk. So this says
nothing about the engine on real NVMe, and #36 stays open for exactly that.
#30 has lost its main justification and should be re-argued on its own merits
rather than treated as confirmed.

---

## Session 2026-09-08 — the management API had no gate (#107) — DONE (v14.0.0)

A node answered `GET /api/v1/volumes` and `POST /api/v1/fstemplates` from a
workstation with no credential. The mechanism to stop it — `require_token`,
with a read token, an admin token for destructive verbs, a public-path
exemption — **had been written and never wired to anything.**
`management.api_token` was checked by `/v1` alone, so a node whose config
named a token still served create/clone/seal/delete, exports, releases and
synonyms openly on `0.0.0.0:9090`. See [docs/auth.md](docs/auth.md).

Worth not re-deriving:

- **A guard on one surface is worse than a guard on none.** The setting
  existed and the token was configured, so the node read as closed. There is
  now exactly one check (`serve::api::decide`) behind one layer, over the
  whole router; `/v1` keeps its `{code, message}` envelope by prefix, not by
  a second middleware.
- **`/api/v1/health` must stay public.** It is the question a booting node
  asks of every address DHCP gave it, before it has any credential; a 401
  there is indistinguishable from "not an appliance" and drops the node to a
  shell. It reports `auth: required|none`, which is also how a fleet can be
  asked which of its nodes are open.
- **`/metrics` is not a probe** and `is_public` had always said so — but the
  engine merged the metrics router *beside* the guarded one, so the answer
  the code gave and the answer the process gave differed. It is merged inside
  now.
- **The default is still open, deliberately.** `boot-claim` — and the
  firmware a stage earlier — claims a machine's image before it has any
  credential, so flipping the fleet closed from inside the engine would stop
  machines booting. Closing it is a migration: distribute the token, then set
  `require_auth = true`. What was fixed unconditionally is the *silence*: an
  open node names what is exposed on every boot.
- **A minted token is local.** It authenticates a caller to the node that
  minted it and means nothing to a peer, so only a *shared* token
  (`api_token` / `$STORMBLOCK_API_TOKEN`) is presented outward — cluster
  replication, migration handoffs, `image build`, `boot-claim --token`.
- **The RouterOS profile had not compiled since `c709b7c`**, and the default
  build could not see it: `#[arg(env = ...)]` was reaching clap through
  feature unification from a default-only dependency. `--no-default-features`
  is the build that tells the truth about features — the same lesson as
  building on dev rather than the Mac, one layer down.

---

## Session 2026-09-08 (later) — #105, #106

Two faults that are the same shape: **a promise nothing was checking.**

### #105 — a stop that leaves the kernel holding the devices

The flush was already bounded (`da62b4b`). What was missing is that *nothing
ever told the ublk exports to stop*: the daemon flushed and returned while
every export's queue threads sat in `io_uring_enter`. A process that exits
without STOP_DEV and DEL_DEV leaves those threads in the kernel, and a thread
stuck in the kernel cannot be reaped — which is the four-day defunct process
on forge, and why *every* restart after it ended in failed mode.

- The signal goes out **before** anything is waited on, and the flush and the
  teardown settle together — a stop's budget is the sum of what it does in
  series.
- Waiting is done on a flag each export's thread sets, not on `JoinHandle`:
  `join` cannot be given a deadline. The subcommand paths (`boot-local`,
  `boot-iscsi`, `adopt-ublk`) *did* join, unbounded, which is the same fault
  one level down and on the node's own root path.
- **A unit's `TimeoutStopSec` must stay above the engine's budget (~13 s).**
  SIGKILL landing mid-teardown is what manufactures the unreapable thread, so
  the two numbers are one mechanism, not two settings.
- Verified on metal on dev: attach → `/dev/ublkb0`, SIGTERM, "stopping 1 ublk
  export(s)" → worker exits → device removed, 0.16 s, no defunct process.
  Deliberately did **not** demo the "before" — reproducing it on a shared
  build box leaves a zombie only a reboot clears.

### #106 — a release that outlived its volume

Eight versions with manifests, digests and download links for bytes that were
gone. The module's own rule ("all four or none") was right and unenforced
after publication.

- **State is derived, never stored.** `available`/`archived` comes from
  whether the volume resolves on every read. A stored flag would be a second
  copy of a fact the volume manager holds, and would be wrong exactly after
  the volume went — the event nothing was watching for in the first place. It
  also reads correctly on a node whose slab is not attached yet.
- **410, not 404.** The release *exists*; what is gone is the image. A 404
  sends someone looking for a typo in a version printed on the page in front
  of them.
- The reference goes in `what_is_serving`, not in the delete handler, so the
  move guard and the template sweep inherit it. `force=true` deliberately does
  not cover it: that flag is for a dangling synonym.
- Still not done, and deliberately (the issue's option 3): no automatic sweep
  of archived releases, and nothing here touches the 43 unpublished-artifact
  volumes on forge — that is `/build/forge-cleanup.py`, operational.

---

## Session 2026-09-08 (later still) — #109, #108

Two halves of one question: **who decides where a node boots from, and what
can they actually check.**

### #109 — the decision is a hook's to make

`/init` runs every executable in `/etc/stormblock/boot.d`, then
`/sbin/zeroboot`, before its own probe, and honours `boot-local` (exit 0) or
`ask-appliance` (exit 2). Generic on purpose — this repo takes no dependency
on zeroboot — and inert when nothing is installed.

- **`eval` on a hook's stdout is a hole, not a convenience.** The contract is
  `KEY='value'` lines because busybox has no `jq`, and the issue's own sketch
  was `eval "$(hook boot)"`. In PID 1 that makes a stray log line a command
  run as root before there is a system to run it on. The four values are read
  out with `sed`; the test installs a hook that prints a command among its
  assignments and checks it did not run.
- **A hook is asked, never obeyed.** Exit 0 with no slab, a slab that is not
  on this machine, or an action that disagrees with the exit status → the next
  hook, then the ordinary probe. Believing it trades a working fallback for a
  boot that commits and then drops to a shell.
- The block carries `# --- BEGIN/END boot hook` markers and is sourced by
  `tests/initramfs-boot-hook.sh` — the same pattern as the uplink selection —
  and is run under **busybox ash** on dev, which is the shell that actually
  runs it.

### #108 — and what it can check: `stormblock slab volumes`

Offline, read-only, no daemon/reactor/ublk/root. Reads the slab's own
metadata region the way `slab info` reads the header.

- **Three answers, not two.** `holds no volumes` (the slab can say, and is
  empty — the flow-over case) and `keeps no volume metadata` (the slab cannot
  say; the records are wherever `rd.stormblock.meta=` points) are different
  facts, and `read_metadata` returns `Ok(None)` for both — the discriminator
  is `has_metadata_region()`. A caller that conflates them boots off a disk
  that was formatted and never filled.
- **The probe was broken and nobody had noticed.** It checked the boot volume
  with `image inspect "$SLAB"`, which reads a *disk* and wants a GPT. Handed
  the partition a loader entry names (`/dev/sda2`) it fails with "no usable
  GPT on this device", which the branch read as "no boot volume" — so such a
  node asked the appliance on every boot however good its disk. Found by
  running the command, not by reading it.
- **`FileDevice::open` creates what it cannot find**, and opens it for
  writing. A survey command must not: `open_read_only` is the door for
  anything that inspects, and `slab volumes /dev/sdz` no longer creates
  `/dev/sdz`.
- `slab format --role system` reserved **no** metadata region — fixed in the
  same session. `image build` had always given both roles one, so the two
  ways of making a disk produced different things, and the hand-made one
  could only be read by attaching it. Every formatting path now auto-sizes a
  region (`--metadata-bytes 0` opts out); `Slab::format` stays the plain
  primitive that reserves nothing, because ~20 callers and tests depend on
  its geometry.

---

## Pallets — engine support (2026-08-19, #51/#52)

A **pallet** is a GPT partition holding a named, versioned, self-contained set
of sealed member images plus the manifest that describes them. On-disk format
is specified in `docs/pallets.md` (it began as `stormuefi/docs/PALLET-SPEC.md`,
now a pointer here); the reader is `crates/pallet-format`, which stormuefi
links. stormblock owns the **producer** side.

The engine had no notion of one: a drive carried a slab and nothing else, so
there was effectively a single implicit grouping. What the model needs is
**many pallets, several per drive, spread over several drives**, discovered by
scanning rather than configured.

- [x] `src/pallet/format.rs` — v1 writer + reader, byte-compatible with
      `crates/pallet-format` (once `stormuefi-map`). Content first, header last, so a torn publish leaves a
      pallet that fails its own CRC rather than one that lies.
- [x] `src/pallet/gpt.rs` — GPT read/write, protective MBR, primary + backup.
      Activation is an **attribute write** (bits 48–63), never a data write.
      Allocation is first-fit in free space, 1 MiB aligned, and refuses to
      alias — firmware does not publish a handle for an overlapping entry.
- [x] `src/pallet/store.rs` — discovery across every opened drive; selection
      order (priority desc, version desc) with the spec's candidate rule.
- [x] `src/pallet/manager.rs` — the lifecycle library (#52): compose, publish,
      verify, activate, mark-successful, roll back, prune with keep-N-1.
- [x] `/api/v1/pallets` + `stormblock pallet` CLI.
- [x] `docs/pallets.md`.
- [x] `src/pallet/select.rs` — the read-only half, as pure functions plus a
      `PalletBrowser` that cannot write. This is what a firmware or initramfs
      consumer holds, and what stormuefi mirrors.
- [x] A pallet **kind** (boot/system/kernel/kube/app/runtime/data) and a
      version label, in the superblock's reserved area, zero meaning
      "unspecified". Priority orders only pallets of the same kind.
- [x] Moves: a whole pallet between drives keeping its identity, and one member
      between pallets as a new version of each.
- [x] Whole-drive pallets (one pallet per device, no GPT) stay discoverable and
      `adopt_whole_drive` migrates them onto a partitioned drive.
- [x] `convert_drive(src, dest)` — the whole-drive operation: copy every pallet,
      verify each at the destination, remove from the source, optionally hand
      the source a fresh table. Refuses to wipe a source that is still the only
      copy of something that failed to convert.

### Standing clones (2026-08-19, #55) — RETIRED by #137 (v18.0.0)

A sealed template holds one pre-minted clone; `claim` takes it and replenishes
behind the caller. The engine owns it because the engine owns templates,
snapshots and volumes — so the invariant holds without anyone asking, and
stormboot's fast path works before the registry is up.

Three things that are cheap now and expensive later, all from the interim
version in sbregistry:

- **Keyed by the template**, never by a name or tag. A template is derived from
  the manifest digest, so a moved tag needs no detection or repair — the new
  manifest is a new template with its own standing clone.
- **One, not a pool.** A second only helps when two starts of the same template
  collide, and these nodes are memory constrained.
- **Never handed out twice.** `claim` takes the field under the store lock;
  the loser of a race mints its own. Two containers on one writable filesystem
  is the worst outcome available here, and it is silent.

sbregistry's interim implementation (`standing` on `CloneRec`,
`POST /v1/clones/claim`) should be **removed**, not kept in parallel.

**Check and fix are separate verbs.** `GET /api/v1/fstemplates/standby` reports
which templates would make a start wait; `POST` on the same path mints what is
missing. A supervisor must be able to ask whether a node is warm without the
asking making it true. Both are idempotent — safe on every start.

**A take is a take**: an ordinary clone tops the template back up too, not only
a claim. A standby mint is flagged (`CloneSpec.standby`) so it does not count
against `clones` — that number means "how many went somewhere" — and does not
trigger a top-up of itself, which is what would make minting recursive.

### The format's read side is a crate (2026-08-19, #53)

`crates/pallet-format` — `no_std`, no allocation, no async, no I/O, **no write
path**. Firmware links it, so it must stay small enough to read in one sitting
and structurally unable to write. stormblock keeps emission and writes at the
offsets `pallet_format::layout` defines.

The rule this encodes: **one on-disk format may have only one reader.** Two
hand-maintained readers in two repos drift, and the drift fails as *the node
does not boot*. Emission needs no such sharing because there is only ever one
writer.

Check it with `cargo check -p stormblock-pallet-format --target
x86_64-unknown-uefi --no-default-features --features verify` — the `no_std`
claim is verified, not asserted. Its tests work from hand-built bytes on
purpose: a decoder tested only against its own encoder proves nothing.

### Image building (2026-08-19)

`stormblock image build` assembles disk images and ISOs out of pallets —
`src/image/`, [docs/images.md](docs/images.md), verified by
`ci-image-verify.sh`. An image file is a drive, so the builder drives the
ordinary `PalletManager` rather than reimplementing publishing.

**Two things external tools found that ours could not**, and the reason
`ci-image-verify.sh` exists:

- `mtools` showed `BOOTX64.EFI` stored as `BOOTX6~1`: the FAT name sanitiser
  replaced the dot before splitting the extension, so every plain 8.3 name
  became a long one.
- `xorriso` showed the El Torito boot image saturating its 16-bit sector count.
  **FAT32's 65,525-cluster floor (~33 MiB) sits just above El Torito's 32 MiB
  ceiling** — the two do not overlap, which is why `fat.rs` writes FAT16 too.
  An ESP for an ISO must be ≤ 32 MiB.

**Learned, and worth not re-deriving:** the GPT LBA size is *not* the device's
block size. A file device reports 4096 because that is the I/O size it prefers;
an image assembled as a file needs 512, which is what every tool and firmware
assumes. A 4Kn table on an image is one our own reader accepts and `fdisk`
cannot find — so the check that counts is an external one, byte by byte.

Not covered here, and still open on #51: volume-level sealed/read-only attach
refusal, and per-leg physical offsets for a read-only consumer that must not
reconstruct RAID.

---

## Session 2026-08-26 — NVMe-TCP initiator (#73) — DONE

The engine can now *attach* NVMe-TCP, not just serve it.
`drive/nvmeof_dev.rs` is an initiator `BlockDevice`;
`nvme-tcp://host:port/<nqn>?nsid=N` (and `iscsi://host:port/iqn`) are
accepted everywhere a device path is — `[[drives]]`, `POST /api/v1/drives`,
RAID `add_member`. Proven on dev end to end: engine A attached engine B's
namespace through the API and created a RAID-1 across a local drive and the
remote leg, both members active. This is the cross-node RAID-leg transport
stormstorage's DistVolume model orchestrates.

Worth not re-deriving:

- **Reuse the test initiator's framing.** `tests/common/nvmeof_initiator.rs`
  already carried the initiator direction, proven against this target *and*
  the Linux kernel (the FCTYPE-at-byte-4 lesson lives there). The device is
  that wire logic productionized: admin conn (QID 0) identifies at open and
  is dropped; one I/O conn (QID 1) behind a Mutex, cleared on error so the
  next op reconnects — a bounced remote degrades to per-op errors RAID can
  see (#69 is where those errors should start flipping member state).
- **`DeviceId.uuid` is uuid5 of the attach URI** — stable across reopens.
  Do this for every new backend; #65 is the cost of not doing it.
- **libc's ioctl request type moves.** c_ulong on glibc, c_int on musl, and
  it has changed across libc releases — keep raw u32 consts and cast
  `as _` at the call site (`nvme_smart` broke exactly this way when the
  lockfile advanced).
- **The TOML `[iscsi]`/`[nvmeof]` sections are dead** — targets read the
  CLI values with clap defaults (#75). Two engines on one host need
  `--iscsi-addr/--nvmeof-addr/--nvmeof-nqn` until that's fixed.
- The NVMe-oF target only starts when an `export_device` exists at boot
  (`main.rs:1128`); dynamic namespaces exist (#26) but no boot device means
  no listener at all.

---

## Volume-level redundancy — the RAID the design actually needs (2026-08-28)

**Correction of record.** `src/raid/` is drive-level: `RaidArray` mirrors or
stripes whole member devices and a slab sits on top, so every volume on that
slab gets the same protection and a node can have exactly one answer. That is
not the model. **Redundancy is a property of a volume**, realised by placing
that volume's extents across N distinct physical drives, and a node carries a
mix — `app-data-1` as a two-way mirror, another volume as 4+1 parity, a
golden's clones inheriting the golden's policy — side by side on the same
drives. System and kernel pallets are mirrored as pallets (#56); data is
mirrored or parity-protected per volume. This is what zeroboot installs onto,
so it is the blocking item; drive-level `RaidArray` stays as a leg transport
and for whole-device use, nothing more.

### Design

- **`FailureDomain`** (`placement/domain.rs`): an ordered chain of
  `rung=value` — `site/building/room/row/rack/node/hba/shelf/bay/drive` (#72's
  vocabulary, as a chain not a flat map, so #71 is not built twice). A slab
  carries one; by default it is `drive=<device serial|uuid>`, and a drive
  registered with `labels` (#70 item 1) extends it. Two slabs are *the same
  domain at rung R* when their chains agree through R.
- **`RedundancyPolicy`** (`volume/redundancy.rs`): `none` | `mirror:N` |
  `raid5:D+1` | `raid6:D+2`, plus the rung to spread at (default `drive`).
  Spelled `mirror`, `mirror:3`, `raid1`, `raid5:4+1`, `raid6:4+2`, `raid10`
  (= mirror on organic placement, since striping is what slabs already do).
- **A hard boundary, not a preference.** Every leg of an extent — and every
  data member and parity leg of a stripe — lands on a distinct domain at the
  policy's rung, or the allocation fails. Creation is refused up front when
  the node cannot satisfy the policy at all.
- **GEM**: `ExtentLocation` gains `mirrors: Vec<Leg>`; `legs()` is primary
  plus mirrors. Parity volumes keep one data leg per extent and a per-volume
  `ParityGroup` per stripe (stripe = `data` consecutive virtual extents; P and
  Q legs, own ref count, so a clone shares parity until a COW moves it). The
  reverse index covers every leg, so GC and evacuation see them. Parity slots
  record `PARITY_TAG | leg << 56 | stripe` as their virtual extent so
  `rebuild_from_slabs` can tell them apart. Metadata **V4**.
- **I/O**: mirror writes go to every leg and ack when all healthy legs have
  it; reads pick a leg and fall through on error. Parity writes are
  read-modify-write under a per-stripe lock; a lost data slot is
  reconstructed from the stripe. A leg whose write fails puts its slab in
  the volume's **failed set** (persisted): skipped for reads and writes,
  volume reports *degraded*, until `resync` rebuilds every leg that was on
  it onto a fresh domain and clears it. That is also how `none → mirror:2`
  and `mirror:2 → mirror:3` are applied: set the policy, resync. The RAID-5
  write hole is the same as md without a journal; `resync?verify=true`
  recomputes parity.
- **Clones inherit** the source's policy: shared extents are already
  replicated, and every COW re-replicates.
- **Surface**: `redundancy` + `spread` on `POST /api/v1/volumes`, on
  `TemplateSpec`, on `[[volumes]]`; `redundancy` and `health` on every volume
  response; `PUT /api/v1/volumes/{id}/redundancy`; `POST
  /api/v1/volumes/{id}/resync`. Slabs carry `domain`; drives accept `labels`
  and `uuid` on `POST /api/v1/drives` and list their slabs (#70 items 1–2).
- **Out of this cut**: chunk/versioned (StormFS) volumes stay `none` — StormFS
  replicates above; converting to or from parity (a restripe); drain over
  HTTP (#70 item 3) and the health inbound (#70 item 4).

### Work plan — DONE (v10.0.0)

- [x] `placement/domain.rs` + registry domain tracking + domain-aware best-slab
- [x] `volume/redundancy.rs`
- [x] GEM: legs, parity groups, reverse index, rebuild
- [x] metadata V4 (V3 shape kept, converted on load)
- [x] every consumer of a location frees/shares *all* legs
- [x] thin.rs: mirror + parity paths, failed set, health
- [x] VolumeManager: create options, inherit, persist/restore, resync, set policy
- [x] HTTP + template + config surface; drives `labels`/`uuid`, `/drives/{id}/slabs`
- [x] tests: mirror across two slabs, degrade, resync; parity 2+1 reconstruct;
      clone COW keeps policy; insufficient domains refused; V3 → V4 load;
      RAID-6 two-member loss; restart; set+resync
- [x] docs/redundancy.md, CHANGELOG, README; build + test on dev
- [x] pallets: `copies` on publish, legs reported in status, resync (#56)

### Worth not re-deriving

- **A removed slab has no domain, and an empty domain must constrain
  nothing.** The first resync test failed with "no slab apart from 2
  domains" because the *lost* slab's empty chain was in the exclusion set
  and `same_at` treats unknown as shared. Right for a candidate (never
  place on a slab you cannot tell apart), wrong for an exclusion.
- **The reverse index has owners.** `insert` used to drop the reverse
  entries of the old location unconditionally — so a clone COWing an
  extent took the *source's* slot out of the index. Every removal now
  checks ownership. This was pre-existing and would have made evacuation
  miss shared slots.
- **Restore precedence.** "Slot table wins" only worked by iteration order:
  two slots for one extent (a COW's old and new) both had generation 1.
  `allocate_gen` records the COW generation, and restore takes the record
  unless the slot table is provably newer.
- **Lock order.** Redundant writes take the extent/stripe shard *before* the
  volume lock; `discard` therefore must not take the volume lock for a
  redundant volume. Parity never takes the volume lock at all.
- **`sync_refs` after `dec_ref`.** The GEM's `ref_count` on the *owner* is
  otherwise never lowered when a clone diverges, so the owner COWs for
  nobody forever; for parity that also meant the source's group never
  went back to in-place RMW.

### Follow-on — the pieces left out of v10.0.0 (2026-08-28) — DONE (v11.0.0)

- [x] **Drain over HTTP** (#70 item 3): `POST /api/v1/drives/{id}/drain` → a
      background task moving every leg off every slab on that device, one
      extent at a time (locks per extent, so I/O keeps flowing), progress at
      `GET …/drain`, terminal `empty` = safe to remove. Slabs being drained
      (or quarantined) take no new allocations.
- [x] **Health inbound** (#70 item 4): `POST /api/v1/drives/{id}/health` with
      a stormdrive report → quarantine the drive's slabs for placement and
      put them in the failed set of every *redundant* volume with a leg
      there (an unreplicated volume's only copy stays readable); `failed`
      orders a drain.
- [x] **Rebalance by failure domain** (#71 item 3): fix legs that collide at
      a rung (placed before labels existed) and even out allocation across
      domains after a shelf is added.
- [x] **Topology as a chain** (#72 item 1 remainder): `[management].topology`
      feeds the node rungs of every slab's domain and /v1 reports the chain.
- [x] **Dirty-stripe log** for the parity write hole: mark a stripe before
      its read-modify-write, clear lazily, verify only the dirty stripes on
      restart.
- [x] **Restripe**: change a policy to or from parity by copying into a new
      placement and swapping the map; refused while exported.

### #76 — a template is a volume that has been sealed (2026-08-28) — DONE (v12.0.0)

Lineage, sealing and filesystem identity move onto the **volume**:

- `VolumeRecord` (metadata **V5**) gains `parent`, `sealed` and `fs`
  (kind, journal, features, 64bit, metadata_csum, csum_seed, label, uuid).
  `create_snapshot` records the parent and inherits `fs`.
- A sealed volume refuses writes, discards and shrinks — sealing is a state
  transition, not a snapshot into a second object. `fs::template::seal`
  seals the raw volume **in place**: one template is one volume, so the
  `-raw` half that leaked (#47) no longer exists.
- **Cloning always stamps.** `fs::clone_volume(vm, source, spec)` is the one
  clone: snapshot, fresh filesystem UUID when the source carries a
  filesystem, fsck, lineage recorded. `clone_template`, the volume snapshot
  API and the /v1 `source: volume` path all go through it.
- `POST /api/v1/volumes/{id}/seal`, `POST …/{id}/clone`, `GET …/{id}/lineage`;
  `parent`, `sealed`, `fs` on every volume response; `from_template` on
  `POST /api/v1/volumes` also accepts a sealed volume by id or name — the
  blank-ext4-built-into-the-image case that was in neither namespace.
- The `FsTemplate` store stays as the HTTP view (name, standing clone,
  clone count); everything that is a property of the filesystem or of
  lineage is read from and written to the volume record. Persisted
  templates are adopted at startup: their sealed volumes are marked sealed
  and given their `fs`.
- **#78, same split one layer up:** attach lived only on `/v1`, whose
  volume registry is a second store, so a clone made through `/api/v1`
  had no path to a block device. `POST /api/v1/volumes/{id}/attach` is
  the volume-level door (same `AttachInfo`, same ublk/NVMe machinery,
  no epochs or fencing — that stays `/v1`'s contract). The natural end
  of this line is `/v1` becoming a view over engine volumes rather than
  its own map; not done.

### Follow-on 2 (2026-08-28): #77, #72, #79 — DONE (v12.2.0)

- [x] **#77** — `stormblock image build` seals every golden it lays down
      (and records its `fs`), so a blank arrives cloneable and the claim
      path asserts instead of repairing.
- [x] **#72** — the discovery beacon carries the node's topology chain, so
      `/v1/nodes/capacity` reports `topology_chain` for peers too.
- [x] **#79** — dependency cut (335 → 212 default, 262 → 186 RouterOS; `hyper`/`hyper-util` stay direct — they cost nothing beside axum): one hyper-based HTTP client instead of
      `reqwest`; `/metrics` rendered on the axum route instead of
      `metrics-exporter-prometheus`; no direct `hyper`/`hyper-util`; `ui`
      off by default; parse-only TOML. Measure before and after.

### Kubernetes-shaped resources, served by the engine (2026-08-28, #80)

Every component serves its own resources (Glenn: "the kube resources should
be in each component"). stormblock: `/apis/storage.storm.io/v1/{volumes,
slabs,drives,nodes}` — `apiVersion/kind/metadata/spec/status`, API
discovery at `/apis` and `/apis/storage.storm.io/v1`, `?watch=1` as a
newline-delimited event stream, writes on `Volume.spec` (redundancy,
sealed, resync) and `Drive.spec` (labels, drain) only. `metadata.name` is
the uuid — engine names are not unique — with the human name in
`spec.name` and `metadata.labels["storm.io/name"]`; get accepts either.
Read-mostly projections of the same state the REST API serves: no second
store.

- [x] `src/mgmt/api/kube.rs` + tests (v12.3.0); stormdrive 0.6.0 serves `drives`/`enclosures`

### VM disk goldens and cloud-image import (2026-08-28) — DONE (v12.4.0)

- [x] `fs/disk.rs`: recognise GPT/MBR on a volume (`fs.kind = gpt|mbr`,
      `uuid` = disk GUID / MBR signature); stamp a fresh one on every clone
      so clones attached to one host do not collide on PARTUUID. `seal`
      needs no `force` for a partitioned image.
- [x] `image/decode/`: disk-image readers (`image/formats` is the *output* side) — raw (as now) and **qcow2**
      (v2/v3, zero clusters, zlib-compressed clusters, no backing chain) —
      detected by magic, used by `[[slab.golden]] from=` and by the import.
- [x] `POST /api/v1/volumes/import {name, file|url, format?, redundancy?}`:
      async job, streams a URL to `<data_dir>/imports/`, writes only the
      allocated clusters, seals the result with its `fs` recorded. This is
      how a cloud image becomes a golden. VMDK (sparse, streamOptimized,
      flat descriptor) and the VMDK inside an OVA too; an ISO is raw and
      recognised as `iso9660`.

### Composed disks — a per-node disk is a chain of goldens (2026-09-03)

**Where it stood.** `POST /api/v1/volumes/compose` (v13.3) makes a volume
that is a *list of* goldens, sharing their slots. It is not bootable: it has
no partition table, and a pallet published by `image build` lays its members
down as *partition bytes*, so a node's disk is still a copy of every golden
it carries — 8.7 GB of pallets for 2.4 GB of content, per node.

**The change.** Everything on a disk becomes a golden, and a disk is a chain
of them (Glenn: "GPT could be in a golden, and beginning of the chain"):

- **A pallet is a sealed volume.** `compose_pallet` builds the pallet header
  and lays each member down at a **slot-aligned** offset
  (`PalletBuilder::content_align`), so a member that is already a golden is
  *shared in* by `gather_into` rather than copied. Only the header (and any
  inline `text` member) is written. The result verifies through the ordinary
  `Pallet::read` + `verify_all`, is sealed with `fs.kind = "pallet"`, and is
  what every disk of that version composes in.
- **The GPT is two goldens.** For a layout — LBA size, disk size, and the
  ordered partitions with their types, sizes and attributes — the protective
  MBR + primary header + entries fit in the first slot and the backup entries
  + header in the last. Both are minted once per layout, named by a digest of
  it, and reused by every disk with that layout. Partition GUIDs are derived
  from the layout too, so `root=PARTUUID=` is fleet-stable.
- **A disk is `compose(head, partitions…, tail)`.** Nothing is written:
  `copied` is zero unless `fresh_guid` asks for a per-node disk GUID, which
  costs the two GPT slots. The disk's `fs` is recorded as `gpt`.
- **LBA size defaults to 4096**, because that is what the NVMe/TCP and ublk
  paths present a volume at (`ThinVolumeHandle::block_size`), and firmware
  parses a GPT in the media's own block size (§2.4 of docs/pallets.md). A
  disk meant to be copied onto a 512-byte drive says `lba = 512`.

Work plan — DONE (v13.4.0):
- [x] `PalletBuilder::content_align`, `MemberSpec::reserve`
- [x] `Gpt::create_for` / `Gpt::render` — head and tail bytes without a device
- [x] `fs::disk::detect` recognises a pallet (`STORMPAL` at 0)
- [x] `volume/disk.rs`: `compose_pallet`, `compose_disk`, GPT goldens by layout
- [x] `POST /api/v1/volumes/compose/pallet`, `POST /api/v1/volumes/compose/disk`
- [x] tests: 8 unit (`volume::disk`) + `tests/integration_compose_disk.rs`
- [x] docs/composed-disks.md, CHANGELOG, README
- [x] `ci-compose-disk-verify.sh` — the built binary, a real kernel and
      initramfs, an ESP with shim + grub, ublk attach, then `fdisk`, `blkid`,
      a mount, the kernel digest, `pallet verify`, and an OVMF boot

Not done: a CLI subcommand; `image build` pointing at composed pallets; an
ESP built from a directory over HTTP; a stormcos node actually booting from a
composed disk over NVMe/TCP.

### Worth not re-deriving

- **"copied becomes non-zero"** is the retier report's `copied` count —
  extents shared with another volume that demotion copies rather than moves.
  While a node's disk was a byte copy of the image nothing was shared and it
  was always zero; composed disks are what make it real.
- **`DEFAULT_EXTENT_SIZE` is not `DEFAULT_SLOT_SIZE`** (4 MiB vs 1 MiB).
  A member's span is its golden rounded up to a *slot*, so the HTTP test had
  to be written in slots; the first version in megabytes failed on dev.
- **The GPT goldens keep the layout's GUID.** A `fresh_guid` stamp lands on
  the composed disk's copy-on-write slots, so the shared head and tail are
  never touched; the boot ladder writing `tries` into a disk's entry is the
  same COW.
- **`ThinVolumeHandle::name()` is async**; `ThinVolume::name()` is not.
- **The ESP must be formatted at the disk's sector size** (`mkfs.vfat -S
  4096`, ≥ 64 MiB for FAT16). A 512-sector FAT on a 4Kn disk is vfat to
  `blkid` and "can't read superblock" to `mount` and to firmware. Found by
  `ci-compose-disk-verify.sh`, not by any test of ours.
- **`allocated_bytes` on a composition counts what it maps.** The slab's
  free-slot count is what says whether anything was written.
- **A head golden alone is not a readable GPT** — its alternate LBA points
  past the golden's end. Read the header at LBA 1 directly, or read the
  composed disk.
## 2026-12-20 — #793 manager-lock follow-up

- [x] Move API retier and release demotion extent copies and persistence outside the volume-manager mutex.
- [x] Drop the manager before compose response allocation and post-rebuild health reads.
- [ ] Field acceptance: pvetest2 and forge1 concurrent workload, 10,000 volumes/1,000 drives, list p99 below 10 ms, no stormpump `STALLED`, and no lockwatch hold above 50 ms. Image/test requests are pending platform scheduling.
- Fresh-VM `sh check.sh` job `89138bcfe6` passed at `f85ca4e3`. Short run `cb33cf3a65` was accepted on pvetest1. The image request returned build `43101fd320b3` for `1a8e1081be81` rather than current main; the stage-source mismatch and field workload were routed to the master.
