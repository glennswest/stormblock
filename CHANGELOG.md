# Changelog

## [Unreleased]

<!-- New unreleased changes go here -->

### 2026-12-31 (#894)
- **feat:** #894 one GPT partition as the engine's drive, for StormCOS Lite's disk. `PARTLABEL=`, `PARTUUID=` and `PARTTYPE=` name a partition wherever a device path is taken (`[[drives]]`, `slab format`, the API), read from the disks' own tables with no udev. `stormblock slab format PARTTYPE=7d3e5a91-6c24-4b8f-a05d-2e9147bc6f38 --role data` (StormBlock's data type, which Lite's config names too) makes it a slab with room to grow; the partition table and the other partitions are never written. The drives API and `slab info` say which partition it is, what comes from its disk and what does not apply.
- **feat:** #894 a slab on a partition takes what the partition gained: at the engine's start, by `POST /api/v1/slabs/{id}/grow` while it serves, or by `slab grow` with no engine running. A device smaller than its slab is refused and not written.
- **change:** #894 `slab format` and `POST /api/v1/slabs` refuse a device that is mounted or that an engine has open. They want `--force` / `"force": true` for a whole disk with partitions, whose table a format overwrote unasked, and for a partition that holds a filesystem or a slab.
- **fix:** #894 a path under `/dev` that is not there is an error; the engine made a file of it. A partition's SMART state is its disk's; it always read healthy. A partition with a slab is not exported raw over iSCSI or NVMe/TCP.
- **docs:** #894 `image build` with no `block_size` lays the table in its output's block, 4096 for a file; the documentation said 512. It now says so for a bootable image, as it did at 512 (stormkernel#456).

### 2026-12-31 (#886)
- **fix:** #886 the engine reads every page of a list from the apiserver. It read the first alone (500 objects), so on a node with more volumes each pass tried to create the rest again (forge1: 17 failed creates a second), a spec change asked on one of them was never applied, and the object of a deleted volume stayed. A list that breaks off is an error, and nothing is created, changed or deleted by it.
- **fix:** #886 past the first page a Replication was taken for deleted on the apiserver and stopped here, and a running RaidBench for gone and its scratch volume deleted; a Golden was never made, and a cluster Node was no peer.

### 2026-12-31 (#866)
- **test:** #866 `ci-legs-mend-scale.sh`: the legs mend at forge1's size (12,930 shared legs, about a million mapped extents) with a waiter on each engine-wide lock. The longest wait was 163 ms, where forge1's old engine held the extent map 342 s.

### 2026-12-30 (#874)
- **feat:** #874 NVMe/TCP under `[management] crypto_profile = "china-sm"`: TLS 1.3 with `TLS_SM4_GCM_SM3` and curveSM2 (RFC 8998) for every connection, where it was refused. Between engines only: the TLS key is this engine's own format (`StormSM3TLSkey-1:`), NVMe/TCP having none for SM3. It is the host's only proof (DH-HMAC-CHAP is SHA-2 alone, so refused), and firmware boot is refused. The national algorithms, not a certified product.
- **test:** #874 `ci-nvme-sm-verify.sh`: the handshake against Tongsuo's `openssl`, as client and as server.

### 2026-12-29 (#883)
- **fix:** #883 a volume the node booted with is grown to its filesystem, by `spec.grow` and by `spec.sizeBytes`. The engine knew an adopted boot device by its path only, so the volume grew, every 5 minutes under a policy, and its ublk device and ext4 stayed as they were.
- **fix:** #883 a volume whose device cannot be told the new size is not grown: `409`, reason `DeviceCannotFollow`, also in `status.growBlocked`. The REST resize tells the device too, which it never did, and a `/v1` expand no longer answers 200 over a device that stayed.
- **fix:** #883 `spec.grow` steps from the filesystem's length. A volume already larger has its ext4 grown a step at a time up to `max`, never to all of the volume at once; a filesystem that does not follow stops the volume (`FilesystemDidNotFollow`).
- **feat:** #883 `status.filesystem.behind`: a volume far larger than its filesystem says so, policy or not.
- **fix:** #883 an engine that takes a ublk device over reads the device's size from the kernel. It took the volume's, so a device an earlier grow had missed could not be told that size.
- **test:** #883 `ci-boot-grow-verify.sh`: volumes booted, adopted, mounted and filled past 80 % in a QEMU guest, judged by `df`.

### 2026-12-29 (#880)
- **fix:** #880 an install carries what the node made on a system leg other than the system drive. A slab records only the volumes with an extent on it, and an install read the system drive's records alone, so a volume that lay on another leg was laid over with nothing said; one with only some extents there was carried without them. The legs' records are read for the plan (not beside the claim, #700) and those volumes are carried into the data half. An extent on no drive the install can read refuses the install before anything is written.
- **fix:** #880 an install names every volume the node made that it does not carry, and how many; a leg whose records do not read, or that another layout left with a node's volumes on it, is said.
- **fix:** #880 a carried volume is read from a copy its record does not say is old, when there is one; the system drive's was always taken.
- **test:** #880 four system legs: volumes with all, one or a copy of their extents on another leg are carried by an install and read back; without those legs the install is refused.

### 2026-12-30 (#891)
- **BREAKING:** #891 the engine's container storage (#877, never in a release) is gone: `/api/v1/container-storage`, `[containers]`, the registry client. Container images on StormCOS Lite are goldens sbregistry makes, as on a stormcos node, and roots and volumes are ordinary clones of them. Templates, clones, seal and attach are unchanged.
- **feat:** the engine as a service of one machine (StormCOS Lite): `systemd/stormblock.service`, `deploy/lite/stormblock.toml`, `deploy/build-rpm.sh`. Its drive is a `[[drives]]` entry, made a slab once with `stormblock slab format`.

### 2026-12-30 (#869)
- **test:** #869 `ci-checksum-cost-media.sh`: boot media that runs `checksum_cost` on one named machine's drive, for a machine nobody has a shell on. It erases that drive.
- **fix:** #869 a random write whose checksums are not in memory writes about one page of checksums, not all that the cache holds. Every overflow wrote every dirty page, one at a time, with all writers waiting: 92 % fewer 4 KiB random writes at depth 32 in a build VM's guest. Only with `[checksums] create`, and past about 64 GiB written at random.
- **fix:** #869 a request dropped while checksums were being written for it (a client gone) no longer leaves a page of them called written when it may not be; good data could have read as bad later.

### 2026-12-25 (#869)
- **test:** #869 `examples/checksum_cost.rs` compares like with like: with and without checksums take turns on the same drive, and writing the checksums back counts. `ci-checksum-cost.sh` runs it on the drive under a build VM with no page cache in between.

### 2026-12-24 (#866)
- **test:** #866 passed on fresh VMs: `sh check.sh` at `7f52bf5b` (release compile, all-target Clippy, initramfs checks, 1,961 Rust tests, runtime tests); at `11ca3faa`, the same engine code, `ci-adopt-retry-verify.sh` (22 stages) and `ci-ublk-qd-verify.sh` (50) in a QEMU guest, Linux 7.3.6. No node test yet.
- **fix:** #866 a hand-over takes the devices as they are when the incumbent has exited, not as they were before the slab devices were connected. A device attached in between was adopted by nobody; one detached and deleted in between failed the whole restore, with every device of the node held.
- **fix:** #866 an attached device whose volume is gone is left out and said, instead of failing the hand-over.
- **fix:** #866 an engine letting its devices go keeps their volumes held, so a delete while it stops is refused (409) instead of taking the volume from under a mounted device.
- **fix:** #866 a detach asks the kernel whether the device is mounted, not a mount table kept for 2 s (since #658): right after its `umount` it was refused (409) for a mount already gone. An image build onto an attached device asks the same way; it could take a device mounted a moment before for a free one.
- **fix:** #866 an attached device another process stopped or deleted is `degraded` in health again, one volume's loss. Since `d2372a00` it was taken for a boot device: health `failed`, and "the node has failed and must be reinstalled or rebooted".
- **fix:** #866 a daemon's attached devices use zero copy and batch I/O again (#505): they are recoverable only on a node, whose engine hands them over. On a node they still go without both unless `STORMBLOCK_UBLK_ZERO_COPY=always` / `STORMBLOCK_UBLK_BATCH=always`.
- **test:** #866 `ci-adopt-retry-verify.sh` hands over attached devices in a QEMU guest: a mounted ext4 written throughout, a second adopter before and after the stand-down.
- **test:** #866 17 guest scripts read a stage's result with `tr … | grep -q` under `pipefail`, which reports a passed stage as failed once the log outgrows the pipe; they no longer do. Two runtime tests and eight guest scripts took a `starting` health answer for an engine that serves, and failed on its 503.

### 2026-12-24 (#869)
- **test:** #869 passed on a fresh VM at `daf090c1`: `sh check.sh` (release compile, all-target Clippy, initramfs checks, 1,961 Rust tests, runtime tests). Among them: a flipped bit in either leg of `mirror:2`, in a data strip and in the parity at `raid5:2+1`, read right and repaired; 40 random runs with power cuts; an older engine freeing the checksums' slots. Not measured on hardware.
- **feat:** #869 a crc32c of every 4 KiB block of a slab, kept in free slots of the slab (0.1 %, no reformat) and checked on every read. A bad block is known on any layout, `mirror:2` and `raid5` included: the read returns the right data from another leg or the stripe, and the bad block is written again. On a single copy the read fails instead of returning wrong bytes. Off by default: `[checksums] create = true` makes them, to be set only once no node can roll back to an engine from before this.
- **feat:** #869 the scrub repairs a bad copy at `mirror:2` and a bad data or parity strip, and reports each (`kind: block`, `blocks_bad`, `blocks_healed`, `blocks_lost`). Copies that agree give data from before the checksums theirs.
- **change:** #869 a block the drive cannot read (`EIO`, a PI check) on a redundant volume is written again from another copy instead of failing the whole slab, with or without checksums. The slab is still failed when the write does not take, or after 32 such blocks for one volume.
- **feat:** #869 `/api/v1/health` `checksums`, and `/metrics` for mismatches, healed and lost blocks. `examples/checksum_cost.rs` measures the cost on a drive.

### 2026-12-24 (#822)
- **test:** #822 passed on a fresh VM at `4aed6a2b`: `sh check.sh` (release compile, all-target Clippy, initramfs checks, 1,943 Rust tests with the handshake against the `openssl` command line, runtime tests) and `ci-nvme-hosts-verify.sh`, 24 checks with Linux 7.3.6 as the initiator: discovery with a secret, `nvme discover --tls` and `nvme connect --tls` through tlshd, and a round trip.
- **feat:** #822 NVMe/TCP TLS 1.3 by pre-shared key, as target and as initiator, on the same port as the clear. `tls: true` on an attach, export, claim or `/serve/v1` export gives its host a key (`tls_psk`, `NVMeTLSkey-1:…`); from then on it is refused in the clear. The handshake is written on `ring` (rustls takes no external PSK): `psk_dhe_ke` with X25519, P-256 or P-384, AES-GCM, no certificates or resumption. Linux connects with `nvme connect --tls`.
- **feat:** #822 a host's keys are asked for everywhere: every subsystem on both listeners, and discovery, which told anyone a host's exports for its name. Only a machine's firmware, on its own boot subsystem, goes by its NQN. `/serve/v1` exports take `dhchap` and `tls` too. Keys are kept in `nvme_credentials.json` (0600); one that does not parse closes every door but firmware's.
- **feat:** #822 `/api/v1/nvme-hosts`: a host enrolled (admin) gets its keys once and keeps them; the list names every host that connected without proof or in the clear.
- **feat:** #822 `[nvmeof] require_dhchap` now also refuses a host with no key, and `require_tls` one in the clear. Both off by default until every caller uses its keys.
- **feat:** #822 `[management] crypto_profile`: `default`, `fips`, `china-sm`. The last two have no conforming NVMe/TCP transport here, so attaches and connections are refused.
- **change:** #822 peer attaches, pulls, replication and `image build`'s golden reader ask for both keys. `image build` names itself `nqn.2024.io.stormblock:build-<uuid>` where the machine has no host NQN, instead of one name for every machine. A mirror, a ship and `POST /api/v1/drives` take `tls_psk` (and the first two `dhchap_secret`).

### 2026-12-22 (#866)
- **test:** #866 passed fresh-VM `sh check.sh` at `d2372a00`: release compile, all-target Clippy, initramfs checks, 1,917 Rust tests and runtime tests. No node test yet: no test machine runs a known release.
- **fix:** #866 devices an engine attaches after boot are handed over. Their ublk devices are made recoverable (`UBLK_F_USER_RECOVERY`; as on the boot devices, no batch I/O or zero copy unless `=always`), a detach still stops and deletes them (`UblkServer::stop_for_good`), and the daemon's stop still does. A node's engine keeps them in `handover.json` (`devices[].attached`, the export key, with the volume's id) as they come and go, under one in-process lock with the record's other writers (join, runtime install, version stamp). On SIGTERM it releases them for recovery and makes no new device. `adopt-ublk` adopts every recorded device by its own id (not 0..n), skips an attached one that is gone, and serves the attached ones as exports a detach takes down. forge1's container roots, control-plane pods and stormbootx devices (`/dev/ublkb90`–`102`) were refused and went to EIO.
- **fix:** #866 one hand-over at a time: `adopt-ublk` holds an flock on `/run/stormblock/handover.lock` from before the stand-down until it serves; a second adopter refuses, naming the holder's pid, and stands nothing down (forge1: a hand-started adopter and the boot unit's restart split 90 devices 43/47).
- **fix:** #866 the legs mend no longer holds the extent map for minutes: `publish_deferred` publishes 256 deferred legs per guard, letting the map go between slices, and `GlobalExtentMap::add_legs_beside` adds a slice's legs in one sweep of every map instead of one sweep a leg (forge1: 342 s with 112 waiters, ublk flushes unanswered for 120 s).
- **fix:** #866 a `storage:` layout's System volumes are mirrored across the legs from their first write. Once the mend counts the legs, a System volume made or cloned (not pinned) is `mirror:N`, and the mend runs again every `STORMBLOCK_LEGS_MEND_SECS` (1800, `0` at start only), writing nothing when nothing changed. forge1 had 12,930 one-leg extents after 29 h, which a drive loss would have lost.

### 2026-12-22
- **fix:** #867 a golden's slot snapshot (pallet compose's preflight, #825) no longer fails on contention: after three off-lock reads overtaken by table writes it reads each page with that slab table's writes held off (no registry guard held), so 14.27's `golden slot table changed during three off-lock reads` on forge1 cannot recur. A golden repair overtaken by a table write is retried rather than counted as a failed try.
- **test:** #867 passed fresh-VM `sh check.sh` at `74a4ae06`: release compile, all-target Clippy, initramfs checks, 1,911 Rust tests and runtime tests; `golden_slot_snapshot_survives_table_contention` saw three off-lock reads overtaken by a writer moving the epoch every millisecond, then the held read succeed.

### 2026-12-21
- **test:** #858/#862 passed fresh-VM `sc-build 67b4dc5985` at `3c0a449d`: release compile, all-target Clippy, initramfs checks, 1,910 Rust tests and available runtime tests. The first runtime run saw one transient `/serve/v1` 503; the same-commit rerun passed. Image stage `801d800dc96e` and short node run `b68467dd98` are queued.

### 2026-12-20
- **chore:** #862/#863 make the default sc-build entry point run StormBlock's complete `check.sh` gate, including the release build and full tests, instead of the repository-wide default rustfmt check that fails on unrelated formatting drift.
- **fix:** #862 rejects thin-volume reads, writes, zero writes and discards beyond advertised capacity, including overflowed ranges and direct in-place I/O, before they allocate or release extents. The final partial block remains usable; #858 composition can no longer inherit an out-of-span source map from an oversized write. The compose and metadata-growth fixtures now declare the capacities their workloads write.
- **fix:** #858 reuses a sealed golden's exact recorded raw SHA-256 when composing a pallet, verifies map-shared members by their extent legs instead of a second data read, and reads back only inline members. The response reports elapsed milliseconds; large sources without a matching digest return a pollable compose job. Regressions count zero shared-member reads and exercise the job response.
- **test:** #849's formerly failing flow-over power-cut regression passed in fresh-VM `sh check.sh` job `2ad7fe9f50` at `5aead7c6`; all 1,907 Rust tests and available runtime tests passed. #820's durable erase-word and slow bearer-review regressions passed in the same gate. #751 remains routed to stormupdate#91 for its handover image gate.
- **test:** #793's existing published-list source passed fresh-VM `sh check.sh` at `0b230219` (job `2987380ac5`): release compile, all-target Clippy, initramfs checks, 1,907 Rust tests and available runtime tests. Short node run `4a4c78b8b3` is queued; pvetest2/forge1 workload latency and lockwatch acceptance remain unmeasured.
- **test:** #856's scoped RBAC source passed fresh-VM `sh check.sh` at `b648b2bb` (job `c1599e840c`): release compile, all-target Clippy, initramfs checks, 1,907 Rust tests and available runtime tests. Short node run `72350a355b` is queued; forge1 live proof awaits stormcos#1723 and stormcos#1825.
- **fix:** #856 adds the scoped revocation-list ConfigMap reader Role for the engine's `storm-block` and `kube-system` ServiceAccounts. Forge1's live 403 identifies missing RBAC; the stormcert serving certificate's missing `.203` SAN remains a stormcos node-service deployment fix.
- **test:** #852 passed fresh-VM `sh check.sh` again at `5aead7c6` (job `2ad7fe9f50`): release compile, all-target Clippy, initramfs checks, 1,907 Rust tests and runtime tests. The sealed image names source `b648b2bb`, which contains the fix; short node run `00e26d3b10` and an image boot remain unverified.
- **fix:** #852 builds legacy metadata-slab durability reports from a detached snapshot, so cold extent-map paging, per-slab scans and record encoding do not hold the volume manager; a mixed-format slow-pager regression guards manager progress.
- **test:** #793 read-projection follow-up `5ddd5a53` passed fresh-VM `sh check.sh` job `11cd06f021`: release compilation, all-target Clippy, initramfs checks, 1,906/1,906 Rust tests, and runtime tests. The image stage still selects an older source (stormcentral#2352), and pvetest2/forge1 workload acceptance remains unverified.
- **fix:** #793 moves Kubernetes volume list and detail projections to the published catalog, releases the manager before a sealed volume source reads its name, and keeps format-v2 durability scans outside the manager; sealed digest GETs verify against the published handle after reading. Kubernetes PATCH replies and the apiserver reconciler wait for their own published generation. A lock-held regression covers the Kubernetes list and detail routes.
- **test:** #793 manager-lock follow-up `f85ca4e3` passed fresh-VM `sh check.sh` job `89138bcfe6`: release compilation, all-target Clippy, initramfs checks, 1,906/1,906 Rust tests and runtime tests. The pvetest2/forge1 field workload remains unverified.
- **fix:** #793 runs API tier moves and release demotion outside the volume-manager lock, and releases that lock before compose response allocation and resync health scans.
- **test:** #793's published-read and lock regressions passed fresh-VM `sh check.sh` at `309552fe` (job `f2bd0029b6`): release compile, all-target Clippy, initramfs checks, 1,906 Rust tests and runtime tests. The pvetest2/forge1 10 ms p99, no `STALLED` and lockwatch field acceptance remains unverified.
- **test:** Batch #824, #825, #826, #827 and #821 passed fresh-VM `sh check.sh` at `309552fe` (job `f2bd0029b6`): release compile, all-target Clippy, initramfs checks, 1,906 Rust tests and runtime tests. The pvetest1 short run `a8260010bd` is queued for node verification.
- **test:** Fresh-VM gate `83eb808eab` at `abd083a3` passed release compilation, all-target Clippy, initramfs checks, all 1,906 Rust tests, and the runtime suite including engine startup and ISO readback.
- **fix:** #839 sizes bootable ISO output to the backing device's block size so GPT and pallet validation can read the last block completely; the runtime regression checks the alignment. Runtime engine tests wait for startup health to leave `starting` before testing slab adoption or create responses.
- **fix:** #793 and #839 make volatile emulated-device integrity reads observe acknowledged pending writes, matching device read-after-write semantics and restoring flow-over copy verification after power-cut recovery. Secret status and content authorization resolve the current catalog after a successful secret-policy write, closing an asynchronous-publication window that could expose secret bytes. The partition integrity test now checks the pending-write result.
- **test:** #839 aligns full-suite regressions with asynchronous volume publication and the current immutable-image contract: placement, rollback, secret and snapshot-change checks wait for their published generation; release download fixtures seal their image; digest verification expects a fresh read. Short-transfer injection follows the checkpoint's allocated page, and the power-cut test accepts a flow-over that gives up under concurrent writes.
- **fix:** #793 and #839 format new array slabs before taking the volume manager and publish their array mapping before the create response; CLI startup persists the registered slab after dropping the manager. Release availability and Stormdist root presence use current catalog handles so an asynchronous list refresh cannot misreport a completed write.
- **test:** Fresh-VM check `638450887f` at `e38f55fd` passed release compilation, all-target lint and initramfs checks; 1,896 of 1,906 Rust tests passed. Array, RAID shelf and Stormdist regressions now pass; 10 full-suite failures remain tracked by #839. Short run `e30fa6f556` and image stage `1f32bab88dde` were requested.
- **fix:** #793 queues the volume read-table refresh after successful management and serve writes instead of waiting for a full 10,000-volume scan before responding. Boothost claims retain publication ordering before their completion marker.
- **fix:** #793 replication waits for a peer's newly created snapshot legs to appear in its asynchronous read table before copying; the slow-claim regression waits for the sealed GPT row's published generation.
- **test:** #793 check `de79f859b2` passed release compilation, all-target lint, initramfs checks, the publication queue, slow-claim and snapshot-replication regressions; 13 other full-suite failures remain tracked by #839. Image stage `909422901dbb` and short test `c12e66681f` were requested for `f54aa7f1`.
- **fix:** #793 and #843 route raw volume composition through the detached manager path, prepare legacy disk, pallet and replication shares before global extent-map and slab-registry write guards, and retry changed slot-table epochs off-lock. A slow slot-table regression covers raw composition. The batch also fixes Rust 2021 compilation and all-target lint findings (#846, #847).
- **test:** Batch check `a9d0ebff47` passed release compilation, all-target lint, initramfs shells and the raw/disk composition guard regressions. Its full Rust suite reported 1,892 passes and 13 failures tracked by #839; short run `d2741be012` was queued on pvetest1.
- **fix:** #841 and #842 finish failed composed-disk cleanup outside the volume manager, reject v2 metadata writes to an orphaned directory store during unseal, and exercise unseal against a slab with an embedded metadata region. The batch check found and fixed disk-compose compilation and lint errors (#844, #845).

### 2026-12-19
- **fix:** #793 and #843 prepare composed volumes' source slot entries before taking global extent-map and slab-registry write guards, retry stale table epochs off-lock, and apply share counts in memory; detached metadata persistence writes them after releasing the guards. Source holds prevent a concurrent delete while composition runs.
- **fix:** #793, #841 and #842 move API disk composition's GPT golden writes, seal flushes and GPT/pallet readback, and API unseal's durable record write, outside the volume-manager mutex. Unseal keeps the write gate closed until persistence finishes and restores the seal and digest on failure. Slow-device and failed-persist regressions cover the manager boundary.
- **chore:** The #793 source audit recorded compose-disk and unseal manager-lock I/O as follow-up issues #841 and #842 for the next source batch.
- **test:** Fresh VM check `0258414c10` verified compilation, lint, shell checks and the clone/reset, erase, thin transfer, StormFS guard and compose/claim regressions for this batch; its full Rust suite still has 15 separate failures in the build record.
- **fix:** #793 makes a boothost claim persist and publish its clone before exposing `last_claim`, and keeps ambiguity errors from the published volume table explicit about every matching id.
- **fix:** #793 seals composed pallet and slab volumes without holding the volume manager across device flushes. Background imports and boothost claims publish the volume read table after their detached metadata persist; Kubernetes and v1 snapshot seals use the detached path as well. Tests that create volumes through the manager wait for the asynchronous read table before querying it.
- **fix:** #793 publishes the volume table after the request tracker finishes its detached metadata persist, closing read-after-write 404s. API, import, golden, replication, stormdist and offline seals now flush data and persist the sealed record without holding the volume-manager mutex; a contended manager causes the seal to release its write gate and retry the flush. Integration digest and access checks use the API seal path they verify.
- **fix:** #793 makes successful API writes wait for their requested published volume generation, so a following GET sees the completed mutation while GETs continue reading the in-memory table without global locks. Coalesced writes that arrive during a refresh request another pass. #831 separates short-read and short-write fault injection so a failed leg in the first case cannot mask the second.
- **fix:** #834 restores compilation of the erase-word, short-transfer, golden-slot, versioned-commit and volume API paths, clears all-target lint and read-ahead test compile errors, and makes the system-data shell test check record changes without depending on earlier timestamp collisions. Fresh VM build `614a5b149a` confirmed release compilation, all-target clippy and initramfs shell tests; nextest failures remain under test-failure triage.
- **fix:** #832 moves StormFS chunk allocation, free and versioned-commit slot-table I/O outside global write guards; slab capacity expansion checks complete zeroing and header writes before publishing capacity. A gated slow-device regression checks unrelated extent-map and registry readers through each operation.
- **fix:** #828 rejects short metadata v2 superblock, log and tree writes before publishing a durable seal record; recovery refuses unreadable superblocks, log records and tree pages instead of treating a short transfer as an unformatted store or a torn tail.
- **fix:** #828 fences StormFS allocate, trim, deallocate and versioned commits against sealing, rejecting direct extent-map changes to sealed or read-only volumes; commit protects its staged source too. Chunk zeroing rejects short device writes before publishing a mapping.
- **fix:** #793 and #829 move the `/v1` plain-clone slot-table preread ahead of the volume-manager lock and make filesystem-template clones fail on preread errors instead of silently repeating device I/O while holding the manager.
- **fix:** #829 removes legacy direct clone/reset helpers from production and requires prepared slot entries for reset, so no production clone/reset path can fall back to slot-table I/O under global write guards. #828 and #793 still await independent media and live latency verification.
- **fix:** #830 and #831 reject short erase writes and uncached verification reads, and short thin-volume padded read/write or mapped-range zeroing transfers; fault-injection regressions cover both paths.
- **fix:** #828, one-off golden minting now requires a complete write, and pallet partition reads bypass content caches and reject short reads. Pallet partition writes reject short device writes, including read-modify-write edges; regression checks fresh bytes and partial transfers.
- **fix:** #828, golden import and image creation now reject short destination writes before sealing, pallet composition rejects short header/member writes, and StormFS chunk copies reject short uncached source reads or destination writes. Software zeroing checks each device write too.
- **fix:** #828, live mirror's background copy reads uncached source extents and rejects short source reads or destination writes before reporting synchronized. Foreground mirrored writes also treat a short target write as a failed mirror; regressions cover stale cached bytes and partial I/O.
- **fix:** #828, rebuilds from writable clones use current device bytes even when shared legs belong to a sealed parent. Dirty-stripe and resync parity repairs copy shared parity into private legs instead of overwriting a sealed sharer's physical leg; failed dirty repairs keep the stripe log for retry.
- **fix:** #828, integrity reads now pass through read-ahead, replication and RAID replacement wrappers to uncached backing reads. RAID 1/10/5/6 passes the uncached choice to member and reconstruction reads and rejects short member reads; regressions compare cached and current backing bytes.
- **fix:** #820, durable erase words now remember superseded ids. A timed-out retry cannot replace a newer pending word or revive a cancelled word; an integration regression checks both refusals and the unchanged durable record.
- **fix:** #828, placement migration, flow-over zero-unmap and validation rollback now fence shared extent-map rewrites against concurrent seals. Legacy migration already holding map guards fails promptly when sealing owns the fence; a regression checks it leaves the source mapping intact.
- **fix:** #828, resync now removes surplus legs while holding the extent lock and slot fence used to select them, closing a writer/reuse race before the global map rewrite.
- **fix:** #828, shared-leg resync publication and surplus-leg removal now wait for seals of other volumes whose maps they can rewrite. Dropped slots remain owed until all updated volume records are durable; a cross-volume seal and policy-drop regression checks the fence and deferred release.
- **fix:** #828, uncached integrity reads now propagate through partition and transport retry wrappers and bypass volatile emulated, HTTP range and ISO chunk caches; parity fallback preserves the caller's cache choice. Regressions exercise wrapped physical reads and a remote range changing beneath a cached read.
- **fix:** #820, boot erase-word recovery now refuses unreadable pending, outcome and appliance records instead of treating them as absent; a refusal cannot overwrite an unreadable outcome record. Regression tests cover malformed and unreadable records.
- **fix:** #828, mirror rebuild, deferred shared-leg publication and surplus-leg removal now hold the volume seal gate while changing placement, so sealing persists a coherent map after all preceding replacement writes; a regression keeps rebuild queued until the gate opens.
- **fix:** #828, sealed mirror and parity rebuilds and integrity scrubs read current lower-device bytes when creating replacement legs, parity or verdicts, avoiding stale read-cache content; regressions make ordinary and uncached device reads differ before resync and scrub.
- **fix:** #820, periodic state capture no longer replays a stale local erase word over the durable cancelled or replaced record; a regression keeps the cancellation while ordinary state files still capture.
- **fix:** #828, sealed release, golden and volume downloads hold the seal gate for each physical read, so deletion cannot reclaim a slot during a streamed chunk; a concurrent deletion regression verifies the stream refuses a removed volume.
- **fix:** #828, release staging now copies uncached extents and rejects short source reads or destination writes before sealing; golden volume reads and offline golden export also bypass device caches, and offline export refuses short reads. A regression checks stage failure on short I/O.
- **fix:** #828, slab migration now reads source and readback bytes without the device cache and refuses short destination writes before publishing the map, including bulk flow-over runs with readback disabled.
- **fix:** #828, cross-role copy and restripe now take full uncached source reads and reject short reads or writes; a sealed source changing generation during a copy aborts publication. Regressions corrupt a physical slot beneath a primed sealed read cache and verify copy and restripe use its current bytes.
- **fix:** #828, scrub now reports sealed mirror and parity disagreements without rewriting their legs; explicit repair requests refuse sealed volumes, dirty-stripe verification refuses to rewrite them, and resync verification leaves existing sealed parity unchanged. Tier relocation reads current uncached bytes under the seal gate before replacing a sealed volume's mapped leg. Regression tests check that spoiled sealed legs stay untouched.
- **fix:** #828, volume digest GET and stormdist golden export/reuse now hash current uncached device bytes instead of trusting an in-memory digest. They reject a seal or volume replacement during the read; export also refuses a golden whose current size or hash differs from its recorded golden. A regression changes a physical leg after caching a hash and checks that export sees the changed bytes.
- **fix:** #793, fsck snapshot cleanup now persists its deletion after releasing the volume-manager mutex, so metadata device flushes do not hold clone requests behind the fsck handler.
- **fix:** #828, a seal record now bypasses deferred persistence and a failed metadata write leaves the live volume sealed, preventing a partially written sealed record from naming later writes. A regression blocks the record write and verifies write refusal and durable retry.
- **fix:** #828, sealed volume sources for image and pallet composition now bypass read caches and reject short reads; release and golden content streams stop if the volume's seal changes while downloading.
- **fix:** #793, the volume list returns 503 immediately while its first published table is initializing instead of waiting up to 30 seconds for the publisher.
- **fix:** #793, rebalance planning now reads volume policy from the published catalog, copies slab planning fields and individual volume maps under short read guards, then scans extents and chooses destinations without the manager, extent-map or registry locks. Live placement is rechecked by each move.
- **fix:** #828, unseal keeps the volume's write gates closed until its unsealed record is durably written; the record drops the old seal digest, and a failed write restores the in-memory seal and digest. Integrity reads now pass the uncached request through the slab's underlying device, including parity reconstruction, so a lower cache cannot supply stale digest bytes. Regressions cover failed unseal persistence and a stale lower-level read cache.
- **fix:** #829 and #793, single and group clones now retry stale slot-table prereads outside global guards and raise share counts from memory. Clone reset prepares both source and private slots before mutating the map, updates counts in memory, and writes or discards freed slots after releasing the extent-map and slab-registry guards. Regressions cover stale prereads and group clone/reset data.
- **fix:** #828, bind background seal digests and copy verdicts to the volume handle, seal generation and expected prior digest, so an unseal/reseal or replacement during a read cannot publish a stale result. Plain and whole-volume digest GETs reject a seal changed during the read. #793 and #821 retain their existing source; runtime acceptance remains pending.
- **fix:** #828, sealed volumes refuse growth and clone reset as well as writes, discard and shrink; resize and reset serialize with sealing. `/v1` expansion now returns the backing resize failure instead of publishing a size that never took effect. #793 remains open for field latency proof.
- **fix:** #828, fresh plain and seal-scheme digests and sealed content downloads bypass the slot read cache and fail on short reads, so verification and streamed bytes reflect the current physical legs. A regression changes a leg under a cached sealed slot and checks both digest schemes against its new bytes. #793 still awaits field latency proof.
- **fix:** #828, sealing drains writes, mirrored copies and discards already in flight and flushes their data before the sealed record is persisted; writes queued behind the seal recheck it after the per-volume gate. A short device read now fails a digest request instead of hashing the zero-filled unread tail. #793's published read-table source remains open for field latency proof.
- **fix:** #307, reopen configured drives and slabs with bounded parallel I/O, stream occupied entries into each free map, reuse small open scans during adoption, and run restore view scans concurrently. The management listener answers startup health with the drives still being scanned before the full API is activated; per-slab open times are logged.
- **fix:** #793, rebuild and parity resync set newly allocated legs' share counts in pending memory, including counts changed by concurrent clones, then publish the slot table after releasing global guards. Rebuild no longer performs per-share table writes under the slab registry.
- **fix:** #820 and #821, distinguish an absent erase word or boot outcome from a failed state-volume read. Full status, retry and the open last-outcome GET report an unreadable durable record as an error instead of falsely reporting no pending word or no outcome.
- **fix:** #793, #826 and #827, retire idle detail-map comparison groups after 60 seconds so arbitrary snapshot `base` pairs do not retain map copies indefinitely; active pair and legs views continue refreshing.
- **fix:** #793, #826 and #827, bound detailed-read publication to one requested volume or snapshot comparison pair per extent-map guard; unrelated detailed requests no longer extend one global hold. A snapshot diff still compares both maps from one consistent copy.
- **fix:** #827, the legs GET reads the handle's failed-slab set directly; recomputing volume health still entered the global extent map after the detail-map publication. The lock-held regression now consumes and checks the response body.
- **fix:** #826 and #827, publish requested per-volume extent maps and slab descriptions from the background volume reader. Snapshot changes and paged volume legs use the last complete detail generation without acquiring the volume manager or global extent-map lock. A regression holds both global locks during both GETs and checks subsequent writes and leg moves.
- **fix:** #793, synonym target summaries, release availability and template-orphan listings read published volume rows instead of waiting for the volume manager; the export presence guard uses the current presence set. Release-erase planning copies metadata and handles before awaiting volume names. Manager-held GET regressions cover the ancillary paths. Separate detailed snapshot-diff and volume-leg lock findings are tracked as #826 and #827.
- **fix:** #820, reject a pending erase-word retry that reuses an id with different fields, preserving the original durable word and reporting `id_conflict`.

### 2026-12-18
- **fix:** #814, the automatic template reaper and explicit orphan reclaim keep volumes named by pull jobs, including mirrored sealed `fstemplate-img-*` goldens; the reaper checks again before deleting. A pull integration regression exercises the explicit list and reclaim endpoints.
- **fix:** #821, expose the last durable erase-word outcome and time through an open read-only GET so recovery status remains readable when the apiserver is down; word contents and write verbs stay protected.
- **fix:** #241, boot-local verifies explicitly marked disposable clones against their sealed golden before export and reseeds a mismatch. It checks the golden first, persists and rechecks a repair, logs every reseed, and carries a health count across the initramfs handoff. The initramfs accepts `rd.stormblock.derived=`; stormcos#1766 supplies the marker for cni-bin.
- **fix:** #824, publish a complete per-node slab durability report in the background. Durability and health GETs read the report without taking the volume manager; the current durability fault is read independently. A new node reports temporary unavailability for the protected durability GET until its first report is ready.
- **fix:** #825, restore repairs stage golden slot corrections and sync them after releasing global locks. Migration publication uses preread slot entries with epoch retries, carries destination shares in memory, and frees rejected destinations after releasing the extent map. Slow table-write and manager-held read regressions cover the lock boundaries.
- **fix:** #825, rejected migration destinations retain their reservation through off-lock discard, then change slot state under a short registry guard; any erase entry is persisted afterward. Window allocation prereads source owners outside the registry write guard, and changed table epochs retry the full publish before map mutation. Golden repair retries a changed table epoch. A slow discard regression checks registry readers remain responsive.
- **fix:** #825, golden preflight and repair now batch slot-table reads outside global guards, validate their epochs in memory and retry changes. Single-leg migration also prereads its source owner outside the slab registry guard. A cold-table regression holds a golden slot read on the device while an unrelated registry reader answers.

### 2026-12-18
- **fix:** #793, remove remaining volume-manager inventory scans from the UI, serving API, background counters, clone cleanup and writer decisions. Serving volume inventory and ancillary volume reads use the published table or a short handle snapshot; tests hold each global lock while volume list, placement and show answer, and run clone, attach and slab-sync updates to a 10,000-row published table during p99 reads.
- **fix:** #793, scratch cleanup reads slot entries before taking the extent map and registry, then finishes slab table writes and discards after releasing both; volume deletion rereads a changed table off-lock instead of falling back to I/O under the locks.
- **fix:** #793, Kubernetes bearer review of volume lists and show resolves namespaces from the published table, so authorization cannot reintroduce a volume-manager wait ahead of an otherwise lock-free GET.
- **fix:** #793, release and golden content downloads, synonym target lists and the stormdist forge inventory resolve volume handles and names from the catalog or published table, without a volume-manager read in their GET path.
- **fix:** #793, array GETs use published placement and catalog handles; StormFS extent-map GET copies only its volume's map under the global guard, then formats the report after releasing it.
- **fix:** #793, namespace usage GETs aggregate from the published rows and answer while the volume manager is held by a writer.
- **fix:** #820, persist only the erase-word record instead of copying the entire working state, bound Kubernetes bearer review to 8 seconds, and make retries return the original durable word after any in-flight save finishes. GET reports the state volume's durable word rather than a locally staged file; DELETE serializes with PUT and persists after client disconnect.
- **fix:** #820, retries, replacement reporting and DELETE now read the state-volume word under the shared write gate. A missing local staging file cannot turn an accepted retry into a fresh word or make cancellation miss a durable pending word; the integration test removes that file before retry and DELETE.
- **chore:** #751 follows stormupdate#91 per the owner's swap routing; stormblock's boot-unit golden remains outside the stormd swap.

### 2026-12-18
- **fix:** #793, publish an in-memory volume API table asynchronously, with a bounded publish request after successful API writes. Volume list (including placement and unowned clones) and show use the published rows instead of waiting for the volume manager or extent map; health, access, secret status, lineage and digest metadata read the same table. File, content and pallet-signature routes resolve handles from the catalog. Placement, health, space-use, flush and parity resync aggregation release the extent map before walking a volume's legs; publication startup cannot miss a wakeup. Lockwatch reports holds from 50 ms.

### 2026-12-18
- **feat:** #819, `golden --tar` accepts `--uuid UUID` and `--time UNIX_SECONDS` to fix the ext4 identity, directory hash seed, format time and tar import mutation time before writing metadata. Omitted options keep the random UUID and current-time defaults. Two independent writable, journaled builds with fixed inputs are checked for equal SHA-256 and clean ext4 metadata.

### 2026-12-17
- **fix:** #818, NVMe/TCP exports on forge1 (stormcentral#2238, #2239): "unknown subsystem", reported as Connect Incompatible Format.
  - **A new `/serve/v1` export of a volume is served while its old export drains.** Exports of a volume share its subsystem (`…:vol-<id>`). When sbregistry withdrew a golden's export and made another, the old export's drain shut the subsystem to new Connects, and its release removed namespace 1, the subsystem and the volume's advertised portal. The new export, answered `ACTIVE`, was "unknown subsystem" 50 ms later (forge1 syslog 14:45:48–49, every metagolden adoption).
  - Now a new export takes the subsystem over: Connects again, its hosts admitted (every live export's, together). The old export lets go without touching it, and the subsystem goes with its last holder (`serve::reconcile`, `ctx::Subsystem.{access, draining}`, `HostAccess::union`, `Subsystem::resume_accepting`).
  - **`POST /api/v1/exports` names the address to dial**: `traddr` (the target's advertised address) and `portals` (every storage NIC's `address:port`) beside `nqn` and `port`; `GET /api/v1/exports` and `…/{id}` carry them too.
  - The subsystem was already live before the answer. The stormcentral#2239 export was answered by the old forge (its `nqn.2026-09.lo.g16:stormcos` prefix; forge1-p2's is `nqn.2026-08.lo.storm:forge1-p2`, and forge1-p2 logged no `POST /api/v1/exports` until 15:06), and the host dialled forge1. `traddr` says which machine.
  - **A refused Connect says what is wrong.** An unknown or withdrawn subsystem is Connect Invalid Parameters (SCT 1, SC 0x82, DNR), with DW0 IATTR/IPO naming SUBNQN; an unadmitted host is Connect Invalid Host (0x84), naming HOSTNQN. Until now it was 0x80, which Linux prints as "Connect incompatible format". This covers the engine target and `stormblock-nvmeof`'s server (`fabric::SC_CONNECT_INVALID_PARAMETERS`, `fabric::invalid_connect_data`).
  - Tests: `integration_serve_host_bound::a_new_export_of_a_volume_is_served_while_its_old_export_drains`, `integration_nvme_hosts::an_export_is_served_at_the_address_its_answer_names_the_moment_it_answers`.

### 2026-12-16
- **feat:** #816, provenance on a sealed volume (stormcentral#2232; owner: every image built on forge1 proves its own origin without stormcentral's database).
  - The seal keeps who sealed it (`sealed_by`: a named forge client by its name, a Kubernetes user, `admin-token` or an admin certificate; a seal is the admin's, #274; `mgmt::auth::Tier` names the tier an ordinary call, such as the provenance `PUT`, came in on).
  - `PUT /api/v1/volumes/{id}/provenance {provenance}`, or `provenance` in the seal's body: the builder's map (`repo`, `commit`, `build_id`, `build_vm`, `template`, `template_sha256`, `stormcentral_version`, `crates_csv_sha256`, …), recorded once by the sealer. The same map again is 200, another 409, another identity 403; a volume sealed before this, the admin only. In a forge client's `seal` scope.
  - `GET /api/v1/volumes/{id}` and the listing carry `sealed_by` and `provenance` beside `seal`. An unseal or a delete forgets them. Kept in `<data_dir>/provenance.json` (`mgmt::provenance`).
  - `GET /api/v1/volumes/{id}/digest?bytes=N`: the plain sha256 of a sealed volume's first N bytes, to compare with what the builder wrote without reading it back over NVMe/TCP; `digest` is in a forge client's `read` scope.
  - Tests: `integration_destructive::a_sealed_volume_carries_its_sealers_provenance_set_once`, `provenance::tests::provenance_is_recorded_once_by_its_sealer`, `provenance::tests::an_identity_outlives_its_certificate`, `forge_clients::tests::each_call_is_in_one_scope_and_the_rest_in_none`.
- **fix:** #815, a pull from a source that gives no digest is checked (owner: "Concerned on the lack of checksum"). forge1 pulls from forge's 24.2.2, which gives no seal sha, and every copy ended "not verified"; #810 had skipped the readback on a whole write too.
  - The bytes are hashed as read from the source (the whole-volume `sb-seal-1` stream, and `digest::Ranges` over the ranges read), the copy is read back and hashed, and it is sealed with that sha only when the two are equal. A clone or a composition compares the ranges it read.
  - A difference deletes the copy and names both digests; the copy is made again from the same attach, `VERIFY_TRIES` (3) in all.
  - A source that gives a digest is compared as before. The job's `verified_against` and the log lines say `verified against the source` or `verified against the stream`, never "not verified".
  - Tests: `integration_pull::a_pull_from_a_source_with_no_digest_is_checked_against_the_stream` (a matching copy seals with the stream's digest; a corrupted write is caught and copied again; corrupted every time, it fails naming both), `digest::tests::ranges_as_read_compare_with_the_same_read_back`, `replication::times_tests::a_copy_says_what_it_was_verified_against`.
- **fix:** #813, a volume pulled here by name before the mirror reached it was counted a failure all the pass long (forge1: 12 `fstemplate-img-*-root-raw`, "a different volume of this name is here").
  - The pass's index of local volumes is read at its start, while the release-first pull was still copying them, unsealed. A name match is now read again as it is now: sealed, of the peer's size (or rounded up to a whole extent) and of the peer's sha256 when it gives one, it is held and counted done.
  - One a pull is copying now is left for the next pass, never a failure. A real mismatch says why: not sealed here, or both sizes; a different sha256 names both, as before.
  - Tests: `integration_replication::a_volume_pulled_by_name_is_held_by_the_mirror`, `replication::times_tests::a_size_rounded_up_to_an_extent_is_the_same`.
- **feat:** #812, a composed volume pulled as a composition, not a byte copy. forge1 re-copied 31 GB of pallets, system slabs and install media whose extents were its goldens'.
  - The copy's extents are matched by their slot on the peer to the extents of volumes already copied here (`replication::Donors`, `donors_from`); matches are shared (`GlobalExtentMap::share_extents`, `compose::share_some`) and only the rest is read.
  - A pass reads its earlier copies' extents once, at its first volume with shared extents, and adds each copy as it lands. `POST /api/v1/volumes/pull` takes the peer's goldens, media and blanks here by name.
  - Either order works: a member after its composition shares from the composition's copy.
  - The seal's sha256 is read back and checked against the peer's. A copy that still reads extents of a shared-only volume says how many and why.
  - Test: `integration_pull::a_composed_volume_is_made_here_from_its_members` (two goldens composed with one extent of its own: 1 extent read, 4 shared, the bytes and sha the peer's).
- **perf:** #810, the copy rate on forge1 (09749602: 2.4 MB/s, 195 volumes/h; readback 55%, write 40% of the pass).
  - **Up to 4 copies at once** (`COPIES`); a clone waits for its parent's copy. The pass's item is `pass_item`, and the bandwidth limit (`Pace`) is shared by every copy. The minute line names the copy longest in its step, `(+N more in flight)`.
  - **No readback for a copy that writes its whole volume.** With no parent here and a size of whole chunks, the copy's sha256 comes from the bytes as written (`digest::Stream`). It is checked against the peer's sha at once, and left `unchecked` for the background digester to read from the drives. A clone onto its parent here is still read back.
  - With 62cf8f8f's fresh-slot runs and dffac7ae's readback at full speed, none of which forge1's 09749602 has.
  - Tests: `volume::digest::tests::a_stream_digest_is_the_read_back_one`, `replication::times_tests::the_minute_line_names_the_step_now` (several in flight).
- **perf/fix:** #776, measured on forge1's first pass after its reinstall (14.17, 4,730 volumes, 142.2 GB from forge, 16:07Z). The two copies that ended went 8.1 and 6.0 MB/s: write 5.8 s and 4.3 s, read 0.5 s and 0.4 s, readback 1.5 s and 3.5 s. Over the same 15 min, forge1's NVMe/TCP writes averaged 241.7 ms. Then the pass said nothing more.
  - A copy writes up to 4 of its 8 MiB ranges at once (`WRITE_AHEAD`), not one at a time. `write` counts the time spent waiting on them; every write in flight ends before a failed copy is deleted.
  - The pass's minute line comes from a timer of its own, not only as a volume ends. It names the volume now, its step and how long it has been in it. The Replication's status carries `step` and `stepSince`, and each copy step is announced through the new `Hooks::step`.
  - A generation runs once at a time. `put` with an unchanged spec started a second pass of the same generation beside the first.
  - **The readback at full speed** (`digest::compute(…, Pace::Now)`: no API wait, no duty share, 4 extents in flight). forge1's pass logged where its time went: readback 74–98%. `blob-010199dd5ffd0e1f` took 1,477 s of readback for 49 MB. The readback was the digester's background read, which waits up to 30 s (`bgio::MAX_WAIT`) before each 1 MiB extent for the API to be still. A registry importing beside it kept the API busy: 49 × 30 s. The read from the peer took 0.4 s. Test: `volume::digest::tests::a_readback_hashes_the_same_and_never_waits_on_a_busy_api`.
  - **A fresh volume's whole slots written at once** (`ThinVolumeHandle::write_fresh_run`, up to 8 slots a run). A write over slots the volume has not mapped took them one at a time under the volume's lock, so an 8 MiB range went to the drives as eight 1 MiB writes at queue depth 1. A copy's 4 writes in flight queued on that same lock. On forge1's HDDs that was ~7 MB/s, `write` ~21% of the pass. Now the slots are taken together and written concurrently, and mapped once all have landed; a failure gives every slot back. A run with a mapped slot goes extent by extent as before. Test: `volume::thin::tests::fresh_runs_land_each_slot_in_its_place`.
  - **A deadline on each range a copy reads from the peer (60 s).** Past it the item fails, naming its bytes, extents and target (`the read did not answer`), and the pass goes on. Test: `integration_pull::a_shared_only_volume_is_read_whole_from_a_current_target` (a 24.47 target serves every extent of a volume whose extents are all shared; sha verified). The earlier reading that forge's 24.2.2 target hung on such reads was wrong: those copies' read took 0.4 s, and their readback took the time.
  - The replication record is written by a thread of its own. The pass hands over the newest record and goes on; a write past 30 s is said. It was written in the pass's path after every volume, onto a file on a volume this engine serves. Where forge1's pass went silent, after a volume's line, is that write: a raw import into an engine volume waited on I/O for minutes at the same time.
  - Tests: `replication::times_tests::{the_minute_line_names_the_step_now, a_generation_is_not_run_twice_at_once}`, and `integration_pull` with the writes in flight.
- **fix:** #809 (forge1 14.13 → 14.17): a metadata tree an engine refuses is said with its evidence. The words before the colon are unchanged (`metadata page N is named twice or past the region`). After them come:
  - every internal page that names the page (with its level), or the superblock for the root;
  - where the page is (`byte B of the device (4 KiB block N)`);
  - the region's bound (its pages and the first one's place);
  - the superblock read (slot A/B and generation);
  - the older superblock's verdict (`its tree reads`, or why not). An engine still opens only the newest.

  The install's refusal and boot-local's carry it whole, so `local_disk.reason` in the open `GET /api/v1/health` shows it with no token. The cause on forge1 is not a format change: the same slab refused on 12-03 (#775) with the same page. These are the records torn at the 01:19Z stop (stormcos#1715), and forge1 has not run on its data half since. Test: `volume::metav2::tests::a_refused_tree_says_who_named_the_page_and_where_it_is`.
- **perf:** #808 (BIG TCP): every NVMe/TCP and iSCSI data PDU goes to the socket as one vectored write (header, digests, data), never a lone header segment first under TCP_NODELAY. This covers the target's C2HData (up to 8 MiB), the initiator's capsule with in-capsule data, and iSCSI Data-In and Data-Out (`stormblock_nvmeof::pdu::write_parts`). iSCSI digests are computed only when they are negotiated. The iSCSI initiator reads 256 KiB per command (MaxRecvDataSegmentLength 262144; it was 64 KiB). Tests: `pdu::tests::{a_large_c2h_data_pdu_is_one_write_to_the_socket, write_parts_survives_short_writes}`. The measurement waits for network-operator#61.
- **perf:** #776: `GET /api/v1/volumes?limit=N` gives at most N items, and `count` is still every volume the filters match. Only the items given are described. stormpump's health probe already sent `?limit=1` and got the whole list: 4392 volumes on forge1, every probe. `?limit=0` answers how many. Test: `integration_placement::a_limited_listing_counts_every_volume_and_gives_n`.
  - The pollers named (API lines' `agent`, pvetest1 14.17, 30 min, 9,681 lists): 6,228 `?in_use=true` from the node's own address, 18 every 5 s, each on a new connection with no User-Agent. That is stormd's `GET /api/v1/volumes` (stormd#75), which asks the engine on every call, polled per service. Also stormpanel/0.1.5, the whole list every 5 s only to count it; stormpump's probe, 120. The fixes are the callers': stormd#119, stormpanel#19.

### 2026-12-06
- **fix:** #805 (pvetest1 14.16): a serving engine's code is never read from a volume it serves. pvetest1's engine had two workers in D state in `filemap_fault` on a page of its own binary. That binary is `/pallets/stormblock`, a ublk volume the engine serves (`mlockall` does not stop the kernel from reading a file page again). One worker was running an export delete that held the extent map, the slab registry and the volume manager, and the ublk read needed the extent map. 1669 reads stayed unanswered for 39+ minutes, and the API and apiserver were down.
  - The daemon, `adopt-ublk` and `boot-local` now copy their binary into a sealed memfd before any thread starts, and re-execute from it with the same pid and arguments. A binary already on tmpfs or ramfs is not copied. `STORMBLOCK_EXEC_FROM_FILE=1` opts out.
  - Health has `engine_code` (`memory`, `memory-fs`, `file`) and `engine_code_file`. A file mapping left on a ublk device is a WARN.
  - Test: `tests-runtime/tests/engine_code_in_memory.rs`.
- **fix:** #805: a delete whose slot entries were read before a table write reads them again with the extent map and registry let go (up to `PREREAD_TRIES`, 3), never under them. Before, it read them off the drive with both locks held for writing. Test: `integration_locks::a_delete_whose_preread_went_stale_reads_again_without_the_extent_map`.

### 2026-12-05
- **fix:** #804 (stormcos#1729): a local boot forwards its syslog to the collector the install named. Before, a local boot claims nothing and has no install-config, so logcast and stormpump sent to the multicast group only, which does not leave the subnet. C2NR0Q2 sent only stormbootx's lines after its first local reboot. Now:
  - logcast keeps the collector an install-config names (the address alone, or `off`) in system-data, `config/logcast.target`, once /init has mounted it. The next install-config that names one replaces it.
  - A boot whose command line and install-configs name none takes the kept collector. It sends the boot to it from its first line, and says `the collector kept from the install, <path>`; the console says `system-data: the syslog collector kept from an install`.
  - The last fallback is stormbootx's collector, the EFI variable `StormBootSyslog`, which /init leaves in `/run/stormblock/logcast.firmware`. stormbootx must set it.
  - An install-config read later (forge's comes with the claim) replaces a kept or stormbootx collector.
  - Whatever is settled is left in `/run/stormblock/logcast.target` for stormpump and the node engine.
  - New `logcast` flags: `--kept` and `--firmware-syslog`.
  - Tests: `logcast::tests::{a_local_boot_sends_to_the_collector_the_install_named, a_kept_collector_gives_way_to_an_install_configs, off_is_kept_as_off_and_the_command_line_wins}`, `tests/initramfs-{logcast,boot-hook,system-data}.sh`, and `ci-logcast-verify.sh` (an install boot, then a local boot, over a file-backed system-data disk).

### 2026-12-04
- **feat:** #660 (item 4): a Replication reaches a closed peer with `credentialSecret` (`token`, or `tls.crt` + `tls.key`) and `caSecret` (`ca.crt`), read from the apiserver on each pass. A Role grants `get` on Secrets in kube-system only. Test: `mgmt::replication::tests::a_closed_peers_credential_from_its_secrets`.
- **feat:** #612 (rows): `GET /api/v1/storage/nvme` (every NVMe controller and its namespaces) and `GET /api/v1/storage/ata` (every libata port, its link speed and drive), from sysfs. Tests: `drive::rows::tests::*`.
- **feat:** #612 (raw SCSI): `POST /api/v1/storage/hba/{sas}/scsi {cdb, alloc}` (admin) sends one raw SCSI command from an allowlist of commands that only read, and answers status, sense and data. Test: `drive::scsi::tests::a_raw_command_only_reads`.
- **feat:** #612 (SANITIZE): `sanitize_block` and `sanitize_crypto` on `POST /api/v1/storage/hba/{sas}/action` start the drive's own SANITIZE (IMMED). Like a format, they need the SAS address as `confirm` and are refused on a drive in use. Test: `drive::scsi::tests::actions_parse`.
- **feat:** #612 (enclosure): `GET /api/v1/storage/enclosures/slots` lists every slot the `ses` driver lists: status, LEDs, the drive in it. `POST /api/v1/storage/enclosures/{id}/slots/{component}/locate {on}` lights or puts out a slot's locate LED. Tests: `drive::ses::tests::*`.
- **feat:** #612 (format state): a drive's details carry `format`: FORMAT UNIT's support and CDB usage mask (REPORT SUPPORTED OPERATION CODES), and the format status log 0x08. Test: `drive::scsi::tests::format_unit_support_and_the_format_status_log`.
- **feat:** #612 (NVMe): `GET /api/v1/storage/nvme/{name}/details` reads an NVMe drive's admin queue, read only. It gives Identify Controller and Namespace (the LBA formats and PI type), the SMART / health log with its warnings decoded, the error log and the self-test log. Tests: `drive::nvme_admin::tests::*`.
- **feat:** #660 (item 3): a Replication posts Events on its object: `Started`, `ItemFailed` for each failed volume, then `Synced` or `ItemsFailed` at the end (`Failed` when the pass cannot run). The ClusterRole grants `create` on events. Test: `mgmt::kube_publish::tests::a_replications_event_names_it_and_is_kept_short`.
- **feat:** #612 (SATA): a SATA drive's details (`GET /api/v1/storage/hba/{sas}/details`, INQUIRY vendor `ATA`) carry `ata`: ATA IDENTIFY DEVICE's model, serial, firmware, 48-bit sectors, rotation rate and SMART support, plus the whole SMART attribute table (id, name, value, worst, raw), through ATA PASS-THROUGH (16). Test: `drive::scsi::tests::a_sata_drives_identify_and_smart_table`.
- **feat:** #588: an array's status has `margin` (members it can still lose) and `redundancy_restored`. Its `rebuild` and `scrub` have `rate_bytes_per_sec`, `eta_seconds` while running, `started_at` and `finished_at`, and the rebuild has `write_errors`. Tests: `raid::rebuild::tests::a_run_says_its_eta_times_and_errors`, `raid::tests::a_missing_member_is_re_added_while_the_set_runs`.
- **feat:** #588: the resync after a cut is a run of its own, `status.resync`, with progress. Each array's last rebuild, scrub and resync are kept in `<data_dir>/recovery-runs.json`. After a restart they show as they ended, and a run still going at the restart reads `cut short by an engine restart`. Tests: `mgmt::recovery_runs::tests::the_last_runs_are_kept_and_a_running_one_reads_cut_short`, `raid::tests::a_dirty_chunk_is_resynced_at_assembly`.
- **feat:** #660 item 1: a Replication copies a peer's writable volumes with `spec.writable: snapshot`. A snapshot is taken on the peer, copied as of that instant over NVMe/TCP, and deleted on the peer however the copy ends. Without the word such a volume is still an error. Tests: `mgmt::replication::tests::a_writable_volume_is_copied_through_a_snapshot_on_the_peer`, `integration_replication::a_writable_volume_replicated_through_a_snapshot_on_the_peer`.
- **feat:** #660 item 2: a Replication with `what: [images]` asks the node's registry to sync from `from.registry` (`POST /v1/sync`, stormblock-registry#178) and follows that sync to its end. Its totals are in `status.images`, and a failed sync is the pass's failed `images` item. Tests: `mgmt::replication::tests::images_are_the_node_registrys_sync_of_the_peer_registry`, `integration_replication::images_are_synced_through_the_node_registry`.
- **feat:** #612: `GET /api/v1/storage/enclosures/elements` reads each shelf's power supplies, fans, temperatures, voltages and currents, with their status and flags, from SES pages 1 and 2 through the enclosure's sg node. Tests: `drive::ses::tests::a_shelfs_power_fans_temperature_and_voltage_from_ses_pages`, `drive::ses::tests::each_enclosures_elements_through_its_sg_node`.
- **fix:** #665: a golden found broken is set aside, renamed `<name>-broken-<unix>`, so its name is free for a good copy. The registry lays an image's golden again on its next demand, a Replication copies it again on its next pass (a mapped copy found broken counts as not here), and the next install lays a release's again. The broken one stays as evidence, still refused to clones, and health's reason names where it was set aside. Test: `integration_fstemplates::a_golden_whose_content_is_not_its_record_is_not_served`.
- **fix:** #665: when a clone's stamp fails and its sealed source's first blocks lack the magic of the filesystem its record names (ext4's 0xEF53 at 1080, XFS's `XFSB`), the golden is marked and said once. Every later clone of it is a 409 naming it and why, and health lists it under `broken_goldens`. An I/O error is not taken as the content. Fetching it again from the registry or a peer is still to do. Test: `integration_fstemplates::a_golden_whose_content_is_not_its_record_is_not_served`.
- **perf:** #579: a read-cache miss on a shared or sealed extent reads ahead to the end of its slot (at most 1 MiB, stopping at a chunk already held) in one read. A guest's grub reading its kernel and initrd through a clone then pays one seek a slot, not one per 64 KiB, on a spinning disk (5.35 s on the Dell against 1.10 s on pve, stormvm#111). Test: `integration_read_cache::a_golden_is_one_copy_for_its_clones_and_never_stale`.
- **diag:** #582: a slab sync of 2 s or more logs where its time went: queued behind the slab's previous sync, the device flush before the slot entries, writing them, and the flush after them, plus how many callers it covered. A volume's flush (an ext4 unmount's) is one of these per slab it maps, so the next slow unmount on an SMR X9 names its wait.
- **docs:** #724: the README names stormcentral alone as writing a node's `backupStores` bearer (storminstall#53 asks storminstall to); `docs/screen.md` and `docs/install-progress.md` point at #632 for the health strip, and the stormbootx panel (stormbootx#220, closed) is gone from "Not yet".
- **feat:** #632: the install record's `health` is stormipmi's in-band strip on this node (`GET 127.0.0.1:9097/api/v1/node/health`, asked at most every 10 s, given 1.5 s to answer), with `readAt`, `source` and `error`; `null` when nothing answers. The install page shows the strip (inlet, exhaust, CPU, DIMM against their upper criticals, the fans' range, watts, alerts in red). The boot screen (#618) reads the same strip every 10 s (its old cells read keys stormipmi never wrote) and shows inlet, exhaust, CPU, fans and power, a reading at or past its upper critical in red, the first alert, or why there is no reading. Tests: `install_progress::tests::the_health_is_stormipmis_strip_or_nothing`, `install_progress::tests::nothing_answering_is_no_health`, `install_progress::tests::the_screen_reads_the_strip_over_a_socket`, `screen::draw::tests::the_health_strip_is_drawn_from_stormipmis_answer`.
- **feat:** #651: a volume's owner takes an optional `container` (a Pod's container root, rustkube-node#372). It is recorded, returned in the listing, in `consumer` and on the Volume object, and absent for every other kind. The bincode record writes the owner exactly as before (`metadata::owner_bin`); the container rides in the format-2 header's extension after the grow policy (`C`, a length, the name), so an older engine reads the same pod and nothing changes for current writers. A format-1 record does not carry it. Test: `volume::metav2::tests::a_pod_roots_container_rides_after_the_grow_and_bincode_is_unchanged`.
- **feat:** #644: `/metrics` has `storm_drive_link_max_rate_mbps` (each side's hardware maximum: the HBA phy's `maximum_linkrate_hw`, the drive's from mode page 0x19/1) and `storm_drive_link_policy_rate_mbps`, present only while the HBA phy's maximum is held below its hardware's by a link-rate policy. A gauge set to NaN is now left out of `/metrics` (a withdrawn series). Tests: `mgmt::link::tests::a_pin_is_a_maximum_below_the_hardware`, `mgmt::metrics::tests::renders_exposition_format`.
- **feat:** #657: `POST /api/v1/arrays/{id}/members/{slot}/readd {"drive_uuid"}` re-adds a drive that went missing while its set runs. Only the chunks the write-intent bitmap marks are copied onto it, in the background, while the set serves; the member view shows `readd` and `resync_bytes`. A slot a spare took, one that failed on I/O, or a superblock of another set or older than the loss gets a 409 with why. **fix:** a set assembled with a member still out took its on-disk bitmap into memory, so the first page write no longer clears what that member missed. Test: `raid::tests::a_missing_member_is_re_added_while_the_set_runs`.
- **feat:** #596: NVMe/TCP multipath takes one path per node address on the target's subnet, not one per NIC, so two addresses on one port (flowsdn's failover) are two paths. A host address (`/32`, `/128`) is not a path of its own. `[storage] path_bind = "address"` (or `$STORMBLOCK_PATH_BIND`) binds a path by its address alone, for routing that pins source addresses (flowsdn#408); `device` (NIC and address, #450) stays the default. Tests: `netif::tests::every_nic_that_reaches_a_target_is_a_path_unless_skipped`, `netif::tests::a_path_is_bound_by_its_device_unless_address_is_asked`.
- **fix:** #610: a volume deleted while the system legs' pass runs is dropped from it at debug, never a `WARNING: … 0 extent(s) not mirrored (volume … has been deleted)`. Test: `pair::tests::a_volume_deleted_during_the_pass_is_no_problem`.
- **fix:** #608: the system legs' check compares only the goldens it mirrors. A sealed volume of the data half (a pvc blank, sparse ext4) or of a parity scheme was never given a second leg there, so every extent it maps was reported `one leg only` (pvetest3 12.86: 20 lines after an install whose legs were whole). Test: `pair::tests::a_sealed_data_volume_is_not_a_system_leg_problem`.
- **feat:** #673: a content read cache below the clones. One RAM copy of a golden serves every clone's reads.
  - Kept by slab, slot and 64 KiB chunk, for reads of a sealed volume or of an extent shared with another volume. A slot is forgotten when the slab gives it out again and around its volume's in-place write; a generation per slot keeps a read in flight from caching stale bytes.
  - `[read_cache] percent` (default 25 % of memory, none under 8 GiB) or `max_bytes`. A clock evicts. Under 10 % of memory available the budget halves every 5 s, and grows back over 25 %.
  - Health's `read_cache`; `/metrics` `stormblock_read_cache_{bytes,budget_bytes,hit_ratio,hits_total,misses_total,served_bytes_total}`.
  - Tests: `volume::read_cache::tests`, `integration_read_cache::a_golden_is_one_copy_for_its_clones_and_never_stale`.
- **feat:** #599: a drive offered for the node's `storage:` layout joins it, as a replacement, a spare or a system leg.
  - `POST /api/v1/storage/candidates/{name}/join {as, confirm: serial}` (admin) runs a job in /init's order: check, format to the install's `asked`, find by serial, lay at its `regions`, the data region a host spare in the engine's `RaidSpares` object `stormblock-<node>`, the system slab a leg (handover record, legs mend, local boot). `GET /api/v1/storage/joins` follows it.
  - `[storage] hotplug = "offer"` (default) or `"replace"` (a replacement joins by itself). A drive the install's plan left out is `left_out: true` and refused unless `join_left_out = true`.
  - `deploy/crds.yaml`: `raidspares` in the engine's ClusterRole.
  - Tests: `mgmt::join::tests` (checks, plan, RaidSpares change, order and stop, one at a time, policy), `hotplug::tests::a_drive_the_install_left_out_is_marked_so`, `serve::api::tests::a_join_is_the_admins`.
- **fix:** #674: an fstemplate record of an install's rollback copy (`<class>.golden@previous[.N]`, `@<release>`) whose sealed volume is gone is dropped, not minted again.
  - The volume going was #565's prune after a good boot. Minting it again gave the node a record and a fresh volume at every boot (server8 12.94: five `…golden@previous.3` on a warm reset).
  - Test: `fs::template::tests::a_rollback_copy_is_told_from_a_class`.
- **fix:** #667: /init's read test runs the CLI at `RUST_LOG=warn`. Its `StormBlock starting` and `Config file not found` INFO lines no longer reach the console as `WARNING: storage:`. The `no SAS address` error was already gone: since #661, a drive with no SAS address is read through its own block device.
- **fix:** #666: a reload of the TLS files (client CA, CRL, forge trust) no longer ends every open management connection.
  - A TLS connection whose client certificate proves the same under the new files is kept. One whose standing changed (newly trusted, revoked, no longer verified), one that gave no certificate, and every plain one still end after its request in flight (#483).
  - Both cases are said at debug.
  - stormcert's PUT of forge trust rewrites `client-ca.crt`, and its next request on the pooled connection met a reset with no close_notify.
  - The #483 tests cover the ending; the kept connection is proven on a node by stormcert#148's PUT going through with no retry.
- **fix:** #668: a `/v1` create by name no longer hands back a record whose engine volume is gone (deleted through `/api/v1`). The record is dropped and said, and the volume is made again. Records already left on nodes heal on their next create. Test: `integration_v1_api::v1_create_by_name_never_answers_a_record_with_no_volume_under_it`.
- **fix:** #679: the serve reconciler's gc no longer warns when an ephemeral volume is already gone (sealed into a template, or deleted by its owner). It logs at debug and drops the export record as before. forge1 12.95 warned 6× an install.
- **deps:** #669: mkfs-xfs is pinned at 00f96f34 (v0.4.0 and its fixes #14–#22: refusals worded, `-N` writes nothing, malformed superblocks refused rather than panicking, every superblock checked before the first write, FileDevice I/O on the blocking pool). #703: mkfs-ext4 stays at e009cf40, the revision fio-ext4 takes. A root `[patch]` to c01d8ab3 does not reach stormblock-test, which builds this crate as a dependency, so its test image failed with two copies (E0277). It moves when fio.ext4.rs pins c01d8ab3 (fio.ext4.rs issue).
- **fix:** #793: a copy-on-write, relocate, trim or parity release no longer writes or discards a freed slot while holding the slab registry's write lock.
  - pvetest3's log named the holder: `the slab registry (write) was held 2.6s … at src/volume/thin.rs:2103`, the copy-on-write's `dec_ref`. Dozens of I/O tasks, fsck, `GET /api/v1/slabs`, health and the serve reconciler waited behind it.
  - The share now drops in memory under the lock (`dec_ref_batch_deferred`, #761's path for deletes), and the table write and DISCARD run after it is released (`ThinVolumeHandle::release_held` / `finish_frees`). Every single-slot release in `volume/thin.rs` goes this way.
  - A lock wait of 1 s or more now names who it was behind: `lock: GET … waited 2.6s for the slab registry (read) at …; behind task 134029 at src/volume/thin.rs:2128 (write)`.
- **fix:** #730: a single retry-corrected error (`*_corrected_delayed`) no longer makes a drive `degraded`. That is the drive recovering its data.
  - It is said with the level kept: `ok: read_corrected_delayed 1.0/min (corrected by retry, in 1 of 3 samples an hour)`.
  - Retry-corrected errors in 3 samples within an hour do make the drive `degraded`.
  - forge1's bay 1 went `degraded` on one such error two minutes after a fresh install (12.97). Test: `mgmt::drive_errors::tests::levels_by_what_moves`.
- **feat:** #734: the node's slabs are published as `Slab` objects on the cluster's apiserver, read-only.
  - Named by uuid and labelled `storm.io/node`; spec and status as the engine's own port renders them, plus `status.health`.
  - `slabs.storage.storm.io` is added to `deploy/crds.yaml`: cluster-scoped, `slab`, `categories: [storage]`, columns Node/Tier/Role/Size/Free/Health. Its verbs are in the engine's ClusterRole, along with #728's `raidbenches` (get/list/watch/patch) and `raidsets` (get/list/watch).
  - stormcos re-copies the file.
- **feat:** #728 (stormraid#81): scratch volumes for stormraid's write benches.
  - A `RaidBench` of this node's set (`mode: write`, `destroyData: true`, not run, no `scratchDevice`) gets `raidbench-<bench>`: 2 GiB, pinned to the set's slab, exposed over ublk. Its path is patched into `spec.scratchDevice`.
  - The volume is deleted once the bench ends (`Succeeded`, `Failed`, `Refused`) or is gone. Volumes are found by name, so a restart orphans none.
  - `mgmt::kube_raidbench`, run in the apiserver pass. Tests: `mgmt::kube_raidbench::tests`.
- **feat:** #739 (stormbootx#260, vmcloud-image-operator#68): a boot claim can name a media golden as its image, by synonym key or volume id.
  - The host's own subsystem gets, in order:
    - a read-only clone of the medium;
    - a writable clone of each `extra` golden, such as an answer drive;
    - a `target` the host keeps. It's made empty on the first claim and attached again by every later one, never released, so the bake's result can be sealed and adopted.
  - The answer carries `namespaces: [{role: medium|extra|target, volume, attach}]`. `volume` and `attach` stay the medium's.
  - Test: `integration_synonyms::a_media_claim_gives_a_medium_extras_and_a_kept_target`.
- **fix:** #767 (pvetest3 14.12, power-cut round 4): a node-data set that doesn't come up says why.
  - The line now says whether stormraid exited (and with what status) or was still running, and after how many seconds. It gives stormraid's log, or says it wrote none, and the members' superblocks (`stormraid status`).
  - pvetest3's WARNING ended at its colon. Its boot then took a network clone; on main, #775's wait serves the set again and stops by name instead.
  - The wait is guarded under /init's `set -e`.
  - Test: `tests/initramfs-storage-serve.sh` (a stormraid that exits saying nothing).
- **deps:** the git pins moved to their fix commits (#707, #706, #703, #702):
  - stormdist 4af57481: the GRUB core prefix for a BIOS ISO, stormdist#18; 0.6.0 → 0.7.0;
  - stormcast 4244a3f1: a test-only fix, stormcast#17;
  - mkfs.ext4.rs c01d8ab3: a stale MMP lease can't overwrite its replacement, #40;
  - fio.ext4.rs bbae2185: holes are filled before a sparse file is rewritten, and block 0 is never written, #20.
- **fix:** #787 (pvetest3 14.12, split from #768): /init no longer serves a node-data set that this boot's system half doesn't pair with.
  - The system half names its data half by slab id (`slab partner`). Once the boot drive's partner is found, a served set that isn't it (on pvetest3, sda's plain region was the partner) is the old layout's. vda/vdb/vdc held it, left there by a reinstall that took sda alone, and it was served degraded with 126 unrecoverable rows.
  - Such a set is let go before anything reads it, and the console names its drives and why. The running node offers those drives, and an install that takes them lays them again.
  - Test: `tests/initramfs-stale-set.sh`.
- **fix:** #688: the boot's restore reads each metadata slab's record with the slab registry released.
  - `load_slab_records` held the registry's read lock through every v2 region's scan: 14 s on 12.96 forge1, and 1–3.4 s on every pvetest boot since (`lock: the slab registry (read) was held … by main at src/volume/mod.rs:4101`).
  - Now the region's device and place are taken under the lock and read after it (`metav2::read_region`). A v1 slab's record is still read through the slab.
  - Covered by the restore tests in the suite.
- **fix:** #749 (14.05 pvetest1/pvetest3, every SNO reboot): when a bearer can't be reviewed because this node's own apiserver refuses connections within 10 minutes of the engine's start, the 503 now says the apiserver is not answering yet and asks for a retry. Before this, it gave the worker hint (no `engine-cluster.json`), which fit a node that is its own cluster not at all. After those 10 minutes, or for another fault, the #557 words stand. Every 503 for a review that couldn't be had carries `Retry-After: 10`. Tests: `mgmt::kubeauth::own_apiserver_tests`, `integration_destructive::a_worker_with_no_local_apiserver_reviews_at_the_cluster`.
- **fix:** #683: in `deploy/crds.yaml`, the volumes CRD's printer column for `.spec.name` is now `Volume`. The apiserver already puts the object's name (the uuid) first, so `kubectl get volumes` printed two NAME columns, and a client that keys columns by name lost one. stormcos copies the file again (stormcos#1050).
- **fix:** #698: no VolumeFilling or VolumeFull on a filesystem mounted read-only (`ST_RDONLY`) or on a sealed volume. Their fill is a golden's, fixed when it was built, so nothing can act on a condition there. The read-only `modules` volume warned at 85 % on every boot of every node (12.97, pvetest1/pvetest2). Its usage is still read, counted and exported. Test: `mgmt::fill::tests::a_read_only_filesystem_is_never_filling`.
- **ci:** #725: check.sh runs nextest over the whole workspace (`--workspace`), apart from the runtime tests (stage 4) and the benches. Before this, it ran the root package only, so the crates' own unit tests (`stormblock-nvmeof`, the #713 overlay fix and #682's Identify among them, `pallet-format`, `screen-spec`) were in clippy but never run.
- **feat:** #682 (stormblock-registry#201): a volume exported over NVMe/TCP tells initiators its backing parity set's full stripe.
  - Identify Namespace sets NSFEAT bit 4 and NPWG = NPWA = NOWS = the stripe in blocks (zero-based). Before this, NSFEAT was `0x04` alone, so the registry fell back to 8 MiB requests that end in a partial stripe on a 3+1 set.
  - `BlockDevice::write_grid` carries it:
    - an engine RAID-5/6 set's `stripe_bytes`;
    - a kernel device's `queue/optimal_io_size` (stormraid's set), when it's whole blocks and a partition starts on it;
    - a volume's grid is the least common multiple of its slabs' grids, when their slots start on it and a slot holds a whole number of it.
  - A plain drive, a mirror, a volume with parity of its own, or a grid over 65536 blocks says none. `optimal_io_size` is unchanged (iSCSI's LBPPBE).
  - Tests: `identify::tests::a_namespace_on_a_parity_set_says_its_full_stripe`, `volume::thin::write_grid_tests`.
- **fix:** #746: the read test's sg leg on QEMU's sda.
  - On 14.03 pvetest3, SG_IO itself refused 1 MiB and 4 MiB reads with EINVAL and no sense data, and the leg reported them as `failed`.
  - The leg now splits a read to the queue's transfer limit: the smaller of `max_sectors_kb` and `max_hw_sectors_kb`. If that's not known, it halves the command on an EINVAL, down to 64 KiB.
  - The line says `in N KiB commands (the path's transfer limit)`. A path that refuses even 64 KiB says the length and that SG_IO refuses it.
  - Test: `drive::read_test::tests::an_sg_read_longer_than_the_path_takes_is_split_and_said`.
- **fix:** #769: a GPT read gives its real fault.
  - A file is tried as 512-byte LBAs first. A 4K table that failed to read answered the 512 attempt's "no usable GPT", which hid what was wrong with it. Now, if a size found a header's signature, that size's error is the answer (a CRC, a geometry, a short read).
  - `image inspect` on a file with no table says where it looked: LBA 1 and the last LBA, in 512 and 4096. It gives the file's size, whether that's a whole number of 4K LBAs, and whether the file is a qcow2, VMDK, OVA or VHD rather than a raw disk.
  - Test: `pallet::gpt::tests::a_4k_table_on_a_file_reads_back_and_a_damaged_one_says_why`: a 4K table `image build` writes on a file reads back with its partitions.
- **feat:** #780 (stormcert#150): forge trust carries `crl_url`.
  - `PUT /api/v1/forge/trust` takes it (an `http(s)://` URL with a host), keeps it, and returns it from `GET`.
  - Every boot claim hands it on, and `boot-claim` writes `/run/stormblock/forge/crl-url` before `from` (a stale one goes when the trust has none). A forge node writes its own.
  - Before this, the PUT dropped the field silently, so a forge with its own signer or port left every node fetching a CRL URL that 404s.
  - Test: `mgmt::forge_trust::tests::the_crl_url_is_written_before_from_and_goes_when_the_trust_has_none`.
- **feat:** #762: a drive of the engine's own that stops answering is said and degrades health.
  - Health's `drives_unanswered` names each drive with a request unanswered for 30 s or more (`device`, `unanswered`, `oldest_secs`). `status` is `degraded` once one passes 120 s.
  - The watchdog logs `drive: HUNG: … answer nothing for 120s or more: /dev/ublkb65535 N unanswered, the oldest Ns (served by process P)`.
  - `/metrics` gets `storm_drive_requests_unanswered` and `storm_drive_oldest_unanswered_seconds`.
  - The case: forge1 14.11's install (forge1-1795794890). The node-data set (stormraid's ublk device) stopped answering in the handover, and every call waited 30 s for 13 minutes. Health stayed `ok`, and the engine said it only in lock dumps. The lock part is #761's fix (76f3c51e); the set's hang is stormraid#122.
  - Test: `mgmt::api::ublk_hung_tests::a_drive_that_stops_answering_degrades_health`.
- **fix:** #624: the install-config reader takes quoted scalars as YAML does.
  - In single quotes, `''` is one apostrophe. Before, it ended the value: forge1 12.87's `storage.wipe.why` note read as "unexpected ''s formats completed…", and the install refused every drive and went FATAL diskless.
  - In double quotes, the backslash escapes are read, and `\"` no longer ends the value, so a `#` inside is no comment.
  - Quoted keys are read the same way.
  - A value that cannot be read names its key (`why: an unclosed quote`).
  - Test: `image::storage::tests::a_quoted_value_reads_as_yaml_reads_it`, with forge1's exact value.
- **feat:** #791 (stormcos#1711): the erase word reaches a running node with no shell, and what boot-local did with it can be read from outside.
  - `PUT /api/v1/erase-word {volume, id, appliance?}` (destructive) keeps the word in the engine's state, captured to `stormblock-state` before the 202. `boot-local` reads it after the staged install-configs and before the node's own. A node rebooted onto its own disk stages no forge claim, which is why C2NR0Q2's word never ran. `DELETE` cancels.
  - The API checks a word by the boot's rules (400), and refuses an appliance without `appliance: allowed`, an id already run, or an engine with no state volume (409).
  - Every boot from the node's own disk says what it did, even with no word: `ERASE: no erase word this boot (read: …)`, and `erase-word-last.json` (outcome, id, source, why, where it looked). Refusals are recorded by id with why. `GET /api/v1/erase-word` reads all of it.
  - Tests: `cli::release_erase_tests::an_erase_word_kept_through_the_api_runs_once_across_reboots`, `integration_destructive::an_erase_word_is_kept_for_the_next_boot_by_the_api`.

### 2026-12-03
- **feat:** #788 (stormcos#1711): the install-config's `erase:` word lays `stormcert-data` again empty, once.
  - Both triggers, one path: the word in the running node's install-config (`/state/config/install-config.yaml`, read off `stormcos-state`) and then a reboot, or in a stormbootx maintenance boot's or forge claim's install-config.
  - `boot-local` runs it on a boot from the node's own disk, right after a release ticket and before anything is resolved, exported or mounted. As a release does, it deletes the volume (its slots queued for overwrite) and lays a fresh clone of its blank golden under the same name.
  - Once per `id`, recorded in `stormblock-state` (`erase-words.json`); written `running` before the delete, so a cut is finished by the next boot.
  - Refused, with nothing erased: any other volume, no id, or an appliance (a node with boothost records) without `appliance: allowed`.
  - Test: `cli::release_erase_tests::the_erase_word_lays_stormcert_data_again_empty_once`; `erase_word::tests`.
- **feat:** #773 (stormcentral#1996): a node-CA client certificate on the live revocation list is no credential (401).
  - The list is the ConfigMap `storm-block/stormblock-revoked-clients`, keyed by the certificate's SHA-256 (of its DER). It is read through `[management.kubernetes]` every 30 s and checked on each request, so a revocation takes effect within a minute, on open connections too. A missing ConfigMap is an empty list.
  - While the list cannot be read (no good read in 90 s), a stormcentral credential (`O=stormcentral:credential`, CN `sc-cred-…`) and a named forge client (#772) are refused. The node's own certificates are checked against the last list read and otherwise taken: on stormcos the apiserver runs on this engine's volumes.
  - Health: `revoked_clients: {listed, known, error}`.
  - Tests: `mgmt::revoked_clients::tests`, `integration_mgmt_tls::a_credential_on_the_live_revocation_list_is_refused`.
- **fix:** #752 (and #764's spread): a drive's io_uring thread could stop seeing new requests for ever.
  - A new request wakes the thread through an eventfd read on the ring. Its re-arm was a push whose failure was ignored, and nothing kept the requests in flight under the completion queue's size. Unarmed, the thread slept in `io_uring_enter` once its requests in flight had finished: state S, no thread in D. Every later I/O to the drive waited for ever, and whatever held a lock across a slot table read or write held it with them. pvetest3's slab registry was held 90 min (2026-11-26), and again for #764's copy-on-write at thin.rs:2068 (2026-11-30), with no thread in D both times.
  - Now the wake is re-armed before any request takes a slot (and a failed push is said), requests in flight stay under the completion queue's size, and the wait ends after 1 s at most.
  - The ublk queue rings try a failed re-arm again each wait, and take the answers waiting in their list when a wait times out, so a lost wake there delays a commit by 100 ms instead of for ever.
  - `lock: STUCK` and `ublk: HUNG` name each drive with an I/O unanswered for 30 s or more, counted on the callers' side so a sleeping ring is seen.
  - Tests: `drive::direct::tests::many_more_requests_than_the_ring_holds_are_all_served` (300 requests on a ring of 4), `…::a_request_with_its_wake_lost_is_served_within_the_backstop`, `…::an_unanswered_request_is_named_by_its_drive`.
- **docs:** #771: `docs/protocol-overhead.md` no longer states "iSCSI costs about 2.6× more … 91 ms versus 35 ms" as a claim: the 2026-08-11 measurement ran on two 2-vCPU VMs with no run recorded. Its tables stay, marked as that one unrecorded VM measurement, kept as history.
- **docs:** #770: `docs/history/linuxboot-iscsi-spec.md` no longer says the ROM could be flashed "via BMC if the board supports IPMI firmware update": nothing was built or run for it (the "No stubs" rule). The "BMC flash | If supported" row of its update table is gone for the same reason.
- **perf:** #776 (forge → forge1, a copy 13 days and counting).
  - Each replicated or pulled volume's time is said by step (`legs`, `create`, `attach`, `read`, `write`, `flush`, `readback`, `seal`, `release`): a line per volume with MB/s, a progress line a minute (volumes/h, MB/s, the ETA, where the time goes), the pass's sums, `storm_replication_step_seconds{step}`, and `times` on a pull job.
  - A copy no longer persists under the volume manager's lock while making its volume, and checks a golden's slots with no lock held. forge1's lock was held 1-2 s each volume, once 53 s, and every API request waited behind it.
  - The copy reads up to 4 ranges ahead of the one it writes, instead of a read then a write in turn.
  - The replication record is written off the runtime's workers.
  - The API line names the client (`agent <User-Agent>`, ` cond` for a conditional request) and the query's keys, never their values (` ?name`, ` ?limit`): forge1 answered `GET /api/v1/volumes` 16,300 times an hour from its own addresses, and nothing named who asked.
  - `GET /api/v1/fstemplates` has an ETag and answers `If-None-Match` with 304.
  - Tests: `mgmt::replication::times_tests`, `integration_pull::a_golden_of_many_ranges_arrives_in_order_with_reads_ahead`, the pull's `times`, the fstemplates ETag.
- **fix:** #768 (pvetest3 14.12: after an orderly shutdown, pod-logs and other volumes had invalid ext4 checksums, and etcd could not start).
  - The cause was not the shutdown. At 00:48 a reinstall laid the node on /dev/sda alone, and vda, vdb and vdc were "not taken", so they kept the old layout's system legs and node-data members.
  - The next local boot served the stale set without sda3 (degraded, 126 unrecoverable rows) and named its disks as system legs. boot-local read their records beside sda's ("Volume metadata from slab(s) /dev/sda, /dev/sda, /dev/vda, /dev/vdb, /dev/vdc"). 28815 extents of 543 volumes got an old copy, and reads served from it returned old blocks.
  - Every boot but an install now takes a system leg only if it is linked to the drives the boot runs from: their records name one of its slabs, or its records name one of theirs. Another layout's leg is said (`WARNING: system leg …: another layout's, not this node's`) and left out. An install's legs are still #700's.
  - Tests: `cli::leg_link_tests` (the rule, and `system_legs_checked` on files).
- **fix:** #764 (pvetest3 14.12: one PVC queue's writes unanswered for 24+ min, then fastetcd-data's for 10 h, said only as a WARN every 30 s).
  - A ublk request unanswered for 120 s or more is now an ERROR with the kernel's blocked threads. Health says `ublk_hung` (requests, oldest, devices) and `status: degraded`. `/metrics` has `storm_ublk_requests_unanswered`, `storm_ublk_requests_hung` and `storm_ublk_oldest_unanswered_seconds`.
  - Kubernetes bearer reviews read the cluster record and the CA off the runtime's workers (`kubeauth::off_worker`). On the node those files are on volumes this engine serves, and two workers sat in D in `vfs_statx` holding the tasks the volume's I/O waited on.
  - Tests: `mgmt::api::ublk_hung_tests`, `mgmt::kubeauth::off_worker_tests`.
  - No bound that fails a request with EIO yet (owner, 2026-12-12): answering a request whose task still runs is unsafe until the write path can be cancelled (#807). The onsets' likely cause, the drive thread's lost wake, is #752's fix.
- **fix:** #763 (pvetest1 14.11, pvetest2 14.12: the local root would not mount, then the fallback died with "ublk id(s) already in use" and the node went dark). The engine that served the failed root released its devices for recovery on SIGTERM rather than deleting them. /init's wait then took the old `/dev/ublkb0` for the claimed image's root, and the next engine refused every id. Now:
  - `root_fallback` runs `stormblock ublk-clear-orphans` once the stopped engine left its root device behind. The new subcommand removes every ublk device whose server process is gone; a device a live process serves is left.
  - boot-local removes orphaned devices on the ids it wants before #605's refusal. An id a live process serves is still refused.
  - A root that will not mount now gets a report: its size and logical block size, the bytes at erofs's and ext4's magic, and the kernel's last lines. Why pvetest1's root read as no filesystem after the power cut is not settled from what is left, so the next occurrence names it.
- **fix:** #761 (forge1 14.11 install: the apiserver never listened). The boot-time DELETE of a container root held the extent map and the slab registry for 7+ minutes while its slot-table write waited on `/dev/ublkb65535`, the node-data set, whose server (stormraid, mid-handover) was stuck. Every volume's I/O, fastetcd-data's flushes among them, waited on those two locks. A delete now changes the counts in memory under the locks (`Slab::dec_ref_batch_deferred`) and writes the freed entries and discards with neither held (`FreeFinisher`). A slot it let go is reused only once its entry is written, as before. An install's drop of old volumes with mirrors on the system legs it lays again (#700) no longer warns "slab not in registry — extents not released": those slabs are marked relaid. Test: `volume::redundancy_tests::a_delete_waits_on_its_table_write_with_the_extent_map_and_registry_free`.
- **fix:** #760 (pvetest3 installs of 14.09 and 14.13 failed `checks` and were tombstoned: snapshot-controller in CrashLoopBackOff, every new root refused with `409 … 279 extent(s) map slots its slab records as another volume's`). The system legs job (#573) takes its list of volumes when it starts. It resynced snapshot-controller's root, a clone of the golden, and allocated the new legs of the extents the root shares with the golden as the root's (`resync_mirror` → `allocate_apart`, the resynced volume's id). It then published them into every map that shares the extent, the golden's included. Once the root wrote there or was deleted, the golden mapped slots recorded as another volume's, and then slots let go (#487) that later allocations took. #370 fixed the same rule for moves. Now:
  - A shared extent's new legs, and a shared parity group's, are allocated as the owner of the slot they copy (`ThinVolumeHandle::allocate_apart_as`, `leg_owner`).
  - On publication each new slot's share count is set to the maps that name it, which counts a clone taken between the copy and the publication (`GlobalExtentMap::count_naming`).

  - Ask 2: a golden's slots recorded as another volume's are set right online when the check (seal, clone) finds them, no longer only at the next start. With every map in memory and the maps and table locked, a slot two or more maps name gets that count, and one only the golden names is given back to the golden, as #370's restore reclaim does. A slot already let go is still refused: its bytes may be overwritten (#487). `volume::tests::a_golden_slot_recorded_as_its_clones_is_set_right_online_and_kept`.

  Tests: `pair::tests::legs_added_through_a_clone_are_the_goldens` and `pair::tests::roots_cloned_while_the_legs_are_laid_leave_the_golden_whole` (#370's check and the golden's bytes after the resync, a root's write, its delete and the next clone; roots cloned, written and deleted while the job runs).
- **fix:** #775 (stormcos#1711, stormcert#190; P0, forge1 2026-12-03: a cold power-on mounted its kept `stormcert-data` empty and stormcert minted a new node CA). The root cause was neither late drives nor a fresh data half laid. The node-data set came up optimal, then boot-local stopped on `read slab metadata from /dev/ublkb65535: metadata page 4 is named twice or past the region`. /init's root fallback (#244) then installed the claimed image over the set, the install refused the data half (#756), and the node ran diskless, where the kept volumes are the claimed image's blanks. The records were torn at the 01:19Z stop: the node-data set answered ENOSPC and EIO to the engine's writes 1.8 s after its SIGTERM (its server is stopped beside the engine, not after it: stormcos#1715). Now:
  - boot-local reports a data slab whose records do not read as `DATA HALF UNREADABLE` (`cli::DATA_HALF_UNREADABLE`). `root_fallback` stops on it (`NOT FALLING BACK`, `FATAL: data half unreadable`) and leaves the half untouched.
  - The fallback's install keeps the data half or stops (`STORMBLOCK_KEEP_DATA_HALF=1`).
  - A local boot whose system half names a data half that is on no drive here waits for it, bounded at `rd.stormblock.data-wait=` (180 s by default) and reported every 10 s, and serves a `storage:` set again as its members come. Then it boots with it, or stops as `FATAL: missing data half`; only an install ticket, a diagnostic boot or a recovery override go on.
  - `stormblock slab salvage <device> [--superblock A|B] [--volume <name|id> --out <new file>]` is read-only; a copy defaults to the newest superblock whose tree an engine reads (the newest is not always the fullest). It reports each superblock of a v2 region, whether an engine reads its tree, and the volumes it still names past its faults, and copies a volume off (`metav2::salvage_slab`).

  Tests: `cli::tests::a_data_half_whose_records_do_not_read_is_named_and_salvaged`, `tests/initramfs-root-fallback.sh` (no fallback over the half, the fallback's own refusal), `tests/initramfs-boot-hook.sh` (missing: a stop by name; late: waited for; an install ticket goes on). `docs/boot-hooks.md`, README.
- **feat:** #772 (stormcentral#1996, stormcos#1709): named forge client certificates. A node-CA client certificate issued to `CN=forge-client:<name>` (or carrying an O `stormcentral:forge-client:*`) is never the node token's tier: every request it makes is put to the one scope it needs (`read`: volume and export reads; `map`: create, clone, attach/detach, export/unexport; `seal`: `POST …/seal`) and reviewed with the node's apiserver as `<scope> storage.storm.io/forge-clients` for its CN and O groups; anything in no scope is 403 with no review, a scope RBAC refuses 403, no apiserver 403, `admin_gate = audit` loosening nothing. `[management] tls_client_crl` names the node CA's CRL, re-read on change with no restart: a node-CA certificate it revokes is a 401 from its next connection; a named client fails closed (status unknown, no CRL configured, or not there yet). stormcentral's `CN=stormcentral` is unchanged. Each named certificate's use is kept by serial in `<data_dir>/forge-clients.json` and answered by `GET /api/v1/forge-clients[/{name}]` (last used, last allowed and refused, what it last asked, scopes, expiry, a revoked presentation; no certificate material). `mgmt::forge_clients`, `tls::named_client`, `tls::serial_hex`, `tls::not_after`. Tests: `integration_mgmt_tls::a_named_forge_client_reaches_its_scopes_only_until_revoked` (real TLS: list, create, attach, seal, an unrelated ordinary verb, a destructive one, another surface, a read-only client's map, expiry at the handshake, a CRL revoking one while another and the kubelet stay, the record read back), `forge_clients::tests`, `tls::tests::asn1_times_are_unix_seconds`. `docs/auth.md`, README.

### 2026-11-26
- **fix:** #750, #748 (vmcloud-image-operator#97, 14.05 pvetest1/pvetest3: `GET https://127.0.0.1:5100/v2/media/fedora/blobs/sha256:… gave up after 8 attempt(s) / 68.9s: client error (Connect)`): an import from an https URL is verified against the node CA as well as the built-in roots. The node's own registry serves blobs over TLS with a certificate the node CA issued (stormblock-registry#55), and the import client trusted webpki roots alone unless kernelopt handed it forge's CA. `Imports::start` reads `[management] tls_client_ca` (`image::import::node_ca_pem`: left out when missing or holding no certificate, never a failure) and `client_for` adds it to every fetch, the staged download and the raw stream alike. Test: `integration_kernelopt::an_import_trusts_the_node_ca_for_the_nodes_own_registry` (a TLS server whose certificate a test node CA issued, the bytes read back). README. And #748: a connection that fails says its causes (`http::with_causes`): `client error (Connect): invalid peer certificate: UnknownIssuer`, or `… Connection refused`, where the retry line stopped at `client error (Connect)`. Tests: `http::tests::a_failed_connection_says_why`, `http::tests::causes_are_said_once_each`.
- **feat:** #754 (stormbootx#262, for stormcentral#1823's `testhost install --fresh`): the boot intent `fresh` (`BootIntent::Fresh`), accepted by `PUT …/boothost/<name>/intent`, stored, and served as itself by `GET …/intent` and the host record, for stormbootx v0.46.0 to wipe the drives the install takes. It is `install` everywhere else (`BootIntent::is_install`): the claim is noted as the install's, the claim reply says `intent: install` with `fresh: true` (an initramfs before this writes no install ticket for `fresh`; `boot-claim` now writes one for either), a failure is recorded, a new request clears the last one's progress, and the `laid` report sets it back to `local`, so a reboot never wipes twice. `stormboot-serve` (`crates/nvmeof-target`) takes and serves it the same. A host secret still sets `local` only. Tests: `volume::synonym::tests::fresh_is_an_install_that_goes_back_to_local_once_laid`, `integration_synonyms::a_boot_intent_is_read_open_set_by_the_admin_and_install_is_one_shot` (the fresh round), `boothost::tests::fresh_is_an_intent_of_its_own`. `docs/auth.md`, README.
- **fix:** #752 (pvetest3 14.06/14.07: `the slab registry: held 5384.1s by task 528007 (write)`, 1370 ublk writes and the apiserver behind it for 90+ min, the holder named by nothing but its tokio id): every tracked lock's holder and waiter carries where it was taken (`#[track_caller]` through `TrackedMutex::lock`/`lock_owned`/`try_lock` and `TrackedRwLock::read`/`write`/`try_*`, now plain functions returning a future), and every lock line says it: `held 5384.1s by task 528007 (write) at src/drive/slab.rs:…`, the waiters likewise, the hold and wait logs too. The API watchdog says a write hold past 60 s (`lockwatch::WRITE_STUCK`) once at ERROR, `lock: STUCK: …`, with the kernel stacks of the engine's threads in uninterruptible sleep (at most 8; `mgmt::debug::blocked_threads`), or that none is, meaning an await that is never woken. A stuck holder is not released or failed: it is mid-change of a slot table and the extent map. The 90 min hold itself awaits the evidence this gives. Tests: `lockwatch::tests::a_holder_is_placed_by_the_line_that_took_it`, `lockwatch::tests::a_write_hold_past_the_bound_is_stuck`. README `/debug/locks`.
- **fix:** #756 (server7 14.09-flowsdn: `not installing over /dev/sda … the system half's records do not read (metadata page 5 is named twice or past the region)`, then 30 min at `disk laid`): an install over a node's disk whose data half reads and whose system-half records do not lays the system half again, keeping the data half, and says `system half re-laid: records unreadable (…)` (`install::Plan::system_unreadable`); nothing is carried or dropped from records that cannot be read, and what the data half names in the system half is still carried. An install boot whose drive was refused or failed and that has no flow-over now reports `failed` to the appliance from adopt-ublk at once, with the reason. The verdict (`local-disk.json`) carries the drive's identity, and the warnings and the report name the drive by serial (`LocalDisk::drive_named`). Not a reader regression: the tree walk, page decode and region layout are unchanged since #158 (06fbf9d5, 2026-10-05), so 12.94 and 14.x read those pages alike; #580 changed only how entries read after the walk. Tests: `cli::tests::an_install_relays_a_system_half_whose_records_do_not_read` (a tree that names a page twice, `metav2::name_a_page_twice`), `mgmt::slab_report::install_failure_tests`. README.
- **build:** #755 (stormcentral#1836: "we change in 1 repo and have to rebuild 21 is not acceptable"): the `stormblock` golden is built by this repo, `deploy/build-image.sh stormblock OUT`, run by stormcentral's component build as a `tree` component through `deploy/build-golden.sh`, at the pushed commit on a fresh build VM; a stormcos commit no longer re-stages it. The recipe is stormcos's stage ("stormblock — the storage everything clones from") moved with its content unchanged: `--profile dist --locked` for x86_64 musl, `usr/bin/stormblock`, the same `etc/stormblock/stormblock.toml`, the same empty mount points. Added: a static check, `--version` against Cargo.toml, the copy read back. Test: `mgmt::config::golden_config_tests::the_golden_config_is_one_the_engine_reads` (the shipped config, read out of the script, loads and every key is one the engine reads). And the stage's checks of the golden moved with it: `ci-golden.sh` (`sc-build 'bash ci-golden.sh'`) runs the recipe, checks the mount points, that the binary is the dist build byte for byte and nothing else is in the tree, then `deploy/test/engine-tls.sh` (from stormcos) on the tree's own binary and config: plain with no pair, HTTPS and plain once it appears with no restart, the boot port's verbs only, forge's CN stormcentral admin only with CA and CRL until revoked. README "How it ships".
- **fix:** #753 (server8 14.07-flowsdn, two installs failed: `the flow-over of the data half onto /dev/sda stopped: extents that would not move`): an install over a kept data half no longer takes the disk's own bulk slab (`stormblock-bulk`, 8 MiB slots, #156) for one of the appliance's. It was quarantined as a data-half source and its extents, fitting no 1 MiB slot of `stormblock-data`, were `no suitable destination slab` until the flow-over gave up. The handover record names it (`FlowOver.bulk_slab`, never a source); a record without it (older, or a resumed flow-over) has every slab on the data destination's drive left out (`cli::data_flow_sources`), for the quarantine, the flow-over and the seed alike. A size mismatch is `PlacementError::SlotSize`, naming both slabs and their slot sizes, and a flow-over that gives up says what would not move: each source (slab, drive, slot size), its first extent and the reason, in the console line, the install's `failed` report and health's stall. Tests: `cli::tests::a_flow_over_never_takes_the_disks_own_bulk_slab_for_a_source`, `cli::tests::a_flow_over_that_gives_up_names_what_would_not_move`, `drive::handover::tests::a_flow_over_round_trips`.

### 2026-11-25
- **fix:** #430 (every first boot: `kubernetes auth: cannot read CA /etc/stormcert/ca.crt … Kubernetes bearers will be refused`, then 12.66's forge stormcert refused `PUT /api/v1/forge/trust` with a 401 every 30 s until a reboot): a `[management.kubernetes] ca_file` that cannot be read yet no longer turns Kubernetes auth off for the engine's life. The own apiserver's client is built when its CA can be read: tried at the start as before, and, failing that, again at each review; a review meanwhile is a 503 naming the file (`the apiserver's CA … is not there yet`, or `not usable yet` for one half-written), said once at WARN, and an INFO when it comes up. The 401 `this node reviews no Kubernetes bearer` now only means no apiserver is named, and says so. Test: `integration_destructive::a_ca_written_after_the_start_brings_kubernetes_auth_up_without_a_restart`. `docs/auth.md`, README.
- **feat:** #743 (stormfn#62, finding fc0dab903b52: stormfn sent its cluster bearer in plain HTTP to the build node's :9090): golden create and dependency-file read on the apiserver path. A `Golden` object (`storage.storm.io/v1`, cluster-scoped, `deploy/crds.yaml`) labelled `storm.io/node` is made by that node's engine from `spec.volume` as `POST /api/v1/goldens` makes one (#143), on a task of its own. `spec.files` is then read out of the golden (16 paths, 64 KiB a file, 256 KiB in all, absolute with no `.`/`..`, a big file never read), and the answer goes in `status {phase, observedSpec, golden {name, volumeId, sha256, sizeBytes, existing}, files [{path, size, sha256, contentsBase64} | {path, error}], error}`. A spec is acted on once, and again when it changes or a restart cut a `Making` short. A bad spec is `Failed` with a 422. The engine's ClusterRole gains `goldens`, `goldens/status`; a caller needs `create` and `get` on `goldens`. `mgmt::kube_goldens`, `fs::files::read_file_bounded`. Tests: `integration_kube_publish::a_golden_asked_on_the_apiserver_is_made_and_its_files_read`, `kube_goldens::tests`. README "On the cluster's apiserver".
- **fix:** #745 (check.sh at 33c507a7 failed `read_only_is_enforced_and_a_vmm_can_reconnect_but_not_double_up` twice, `Connection reset by peer`): a vhost-user-blk VMM that reconnects the moment it hung up is served. The backend refused every new connection before it had read the old one's EOF, so a reconnect at once was reset as a second VMM. A connection that arrives now is refused only while the current VMM is still there (a non-blocking peek at its socket); one that arrives after it hung up is served next. Test: `drive::vhost_user_blk::tests::a_vmm_that_reconnects_at_once_is_served` (20 reconnects at once).
- **feat:** #661: /init measures the write cliff on an install that lays `storage:`: past the go-ahead to lay (the wipe word, a fresh install that keeps nothing, or drives this boot formatted or found blank) and before the lay, each solid-state drive taken is written 4 GiB from half-way in by `hba write-cliff`, a line a step on the console (`storage: write-cliff sda: a cliff at … GiB`), so a blade's DRAM-less SSD (server8's P210) is measured on the install that lays over it, never in use. A rotating drive is left out; a refusal is a WARNING, never fatal; `rd.stormblock.writecliff=off|<GiB>`. A run with no cliff now says `no cliff in <GiB>`: the cache is bigger than what was written. Test: `tests/initramfs-storage.sh` (SSDs only, `=16`, `=off`, a refusal, a STOP writes nothing). `docs/storage-layout.md`.
- **fix:** #661: /init's boot read-ahead (#484) skips a file bigger than what is left of its budget and goes on; one such file ended the walk, and every console stormcentral keeps (forge1, pvetest1-3, server8) said `0 file(s), 0 MiB … stopped at its memory bound`: it had read nothing on any node. The skipped files are counted and the largest named; directories are walked with `find -xdev`; the memory bound is read in KiB, never a byte count through awk's `%d`. Scaled to the node: with 64 GiB or more, MemTotal/32 and 15 s, and every other volume under `/p` after the defaults. The line says MiB/s and the bounds. Test: `tests/initramfs-boot-readahead.sh` (a big file first, a 128 GiB and a 16 GiB node). `docs/boot-hooks.md`.
- **feat:** #661: `hba read-test --dev-name` takes a drive on no SAS card (SATA on the board's AHCI: a blade's SSD and SMR disk), through SG_IO on its own block device; it failed the whole run before (`has no SAS address in sysfs`). `hba write-cliff --dev --confirm` writes a sustained sequential range in synced steps and says where a DRAM-less SSD's rate falls below half (destructive; refused on a drive in use, now including any process holding it open: `drive_busy::process_reasons`). `read_test::write_cliff`, `mgmt::hba::run_read_tests_with`. Tests: `read_test::tests::a_sustained_write_finds_the_cliff`, `no_cliff_when_the_rate_holds`, `drive_busy::tests::a_process_holding_the_drive_open_is_a_reason`. `docs/storage-layout.md`.
- **feat:** #662 (server8, forge1: two leases, the engine's pair named one, callers on the other refused at the name check; forge1's 12.94/12.95 upgrades failed on it): health's `tls.names` is the served certificate's SANs (`{dns, ip}`) and `tls.uncovered` the node's own addresses it does not name (global unicast on the node's own interfaces, as stormcert's `serving --node-names` counts them); a change is logged at WARN, a pair naming them all at INFO. Looked at with the files, every few seconds on a connection, so a new lease shows without a restart and a re-issued pair clears it. The SANs themselves are stormcert's (`--node-names`, stormcert#173) and the unit's flag stormcos's (stormcos#1553). `tls::subject_alt_names`, `tls::uncovered`, `tls::callers_address`. Test: `integration_mgmt_tls::health_names_the_addresses_the_served_certificate_misses`. `docs/auth.md` § TLS.
- **fix:** #554 (forge1 12.64: five root attaches failed together, then the kernel read deleted volumes): a ublk device that does not come up keeps its volume held until its server has exited (the hold went at once, the kubelet deleted the clones, and devices that came up after all served the kernel's partition scan from deleted volumes); a delete meanwhile is refused as for a detach still stopping (#502). The kernel's id is waited for up to 5 s (was 1 s; attaches that succeeded there took 1.7-2.0 s), and one slower than 500 ms is logged with its time. The attach's `409` says why no device was made (`the kernel assigned no device in 5.0 s`, the device node, a mount on it, the fd limit); "ublk is not available on this node" only where it is not. `ublk_export::attach` answers `Result<String, String>`, `attach_local` `LocalAttachError::{Deleted, NoDevice}`.
- **feat:** #580 step 1: metadata v2 readers understand an extent run (key kind 4, `metav2::ExtentRun`): `count` consecutive extents from the key's index, slot `+ i` on every leg, one share count and generation; a store where a run overlaps an extent key or another run, or a run that is empty, past 1 Mi extents or past the end of an index or slot, is refused. Nothing writes runs yet: an engine before this skips kind 4 and would read their extents as zeros, so the writer (step 2) comes once no node can roll back past this reader. For clone-heavy slabs (forge's hot slab held ~15 extent entries a slot). `docs/metadata-v2.md`.
- **deps:** #568, #469: `cargo update -p h2 -p tokio -p rustls -p rustls-webpki -p webpki-roots`, a commit of its own (4696a07f): h2 0.4.19 → 0.4.21 (RUSTSEC-2026-0258, empty DATA frames queued without bound: a DoS on the API), tokio 1.53.1 → 1.54.1 (RUSTSEC-2026-0386, `AsyncFd::new`), rustls 0.23.45 → 0.23.46 (RUSTSEC-2026-0346, -0347, -0348, -0349), rustls-webpki 0.103.15 → 0.103.17 (RUSTSEC-2026-0382: chains through distrusted emSign intermediates), webpki-roots 1.0.9 → 1.0.12 (RUSTSEC-2026-0381). Nothing else in the lock moves. tokio 1.54 deprecates `AsyncFd::new` for that advisory: the vhost-user-blk queue now registers its kick eventfd with `AsyncFd::register` on a clone of the queue's `Arc<OwnedFd>`, so the descriptor stays open while the reactor holds it (it took the bare fd number before).
- **docs:** #740 (stormcentral#1679): the work plan's and this changelog's #735 entries describe the kubeadm example token instead of quoting it, so gitleaks' `generic-api-key` no longer matches `docs/work-plan.md`; never a credential, nothing allowlisted.

### 2026-11-24
- **fix:** #727: no rebuild, replacement or scrub starts while an array release holds the set: `hold_for_release` sets a `releasing` flag under a lifecycle mutex that `replace` (a failed slot rebuilding, a hot spare taken), `replace_proactively` and `start_scrub` check too, so the release's first check holds to its end. A spare a failure would take stays in the pool; `POST …/members/{slot}/replace` and `POST …/scrub` answer 409 meanwhile (`RaidError::Releasing`). A proactive replacement now blocks a release too. Were a rebuild running at the end anyway, the release answers 409 and keeps the set and its drives, stopped, where it removed them and answered success. Test: `raid::tests::nothing_that_writes_members_starts_while_a_release_holds_the_set`.
- **fix:** #521: the eraser frees a batch's overwritten slots with no registry lock: their free entries written together (one write a table page, under the table's own page lock), each slot `freeing` only once its entry is on the device. It wrote them one slot at a time under the registry's write lock: pvetest3 (12.74) logged `the slab registry (write) was held 1.0-2.0s by the eraser` seven times in ten minutes, and `GET /volumes` (`generation=`) and `GET /slabs` (`account=`) waited 1.0-1.9 s behind it. `slab::EraseFinisher`. Test: `erase::tests::freeing_erased_slots_keeps_no_reader_waiting` (16 slots, 50 ms a write).
- **fix:** #521: an `api:` line that owes a persist says `handler=` before `owed_persist=`, so `owed_persist` is the persist alone; an fsck had its whole run said as `owed_persist` (225 s on server7, 1-36 s on the pvetests). An fsck's line says `snapshot=`, `check=` and `release=`.
- **feat:** #737 (stormblock-registry#244, #248): a sealed volume as a source, read in place, as a pallet publish's `source: volume` has: an import's `"volume": "<id or name>", "byte_len": <n>` and an image-spec member's `volume` + `byte_len`, the ESP's `from_volume` + `byte_len`. Not there `404`, not sealed or secret `409`, `byte_len` past the end `400`, all before anything is made; the volume is never written, held (a serve hold, #267) against a delete until the operation ends, and an unseal meanwhile fails the read. `volume::source::VolumeSource`, `image::decode::Input::Volume`. Tests: `integration_volume_source`. `docs/blobstore.md`.
- **feat:** #733 (stormblock-registry#241): the blob store as a source, by digest, read in place (no staging copy): a pallet member `"source": "blob", "digest": "sha256:<hex>"` (publish and recompose), an import's `"blob": "sha256:<hex>"` (raw/ISO, qcow2, sparse VMDK, OVA), an image-spec member's `blob = "sha256:<hex>"` (`POST /api/v1/images/build`). A digest not held is a `404` naming it before anything is made; the blob is held until the operation ends, so a concurrent `DELETE` frees nothing under it. `blobs::source::BlobSource`; the image decoders read an `image::decode::Input` (a file or a blob). `docs/blobstore.md`.

### 2026-11-23
- **test:** #735 (stormcentral#1679): the forge-trust test's bootstrap token is one plain placeholder const (`BOOTSTRAP`), so gitleaks' `generic-api-key` no longer matches the kubeadm example token it held five times; never a credential, nothing allowlisted.

## [v24.47.0] — 2026-11-23

### Added
- #731 (stormcentral#1676): a node-CA client certificate's destructive call is reviewed with the node's apiserver as the apiserver reads that certificate (user = its CN, groups = its O values and `system:authenticated`), so RBAC makes it admin: stormcentral's `CN=stormcentral, O=stormcentral:forge` from the node's cluster CA, once stormcos binds `storage-admin` to that group. Denied: 403 with the apiserver's reason; the apiserver unreachable: 503; no `[management.kubernetes]`: the node token's tier, as before. The audit log names it `client-cert-kubernetes:<user>:sha256:<16 hex>`.

### 2026-11-23
- **feat:** #731: `tls::kube_identity` (CN and every O from the verified leaf; `subject_cn` now reads through the same walk), `ClientCert.kube`, `KubeAuth::review_identity` (the SubjectAccessReview alone, cached a minute per user and groups as a bearer's is), and `require_token` reviewing a node-CA certificate's destructive call. Test: `integration_mgmt_tls::a_node_ca_certificate_is_admin_when_rbac_allows_its_subject` over real TLS with a stand-in apiserver. The engine's serving pair's SANs are stormcos's (`stormcert-serving-stormblock`), raised there (stormcos#1553).

## [v24.46.0] — 2026-11-23

### Added
- #732: a content-addressed blob store in the engine, for the registry's OCI blobs (stormblock-registry#241): `PUT|GET|HEAD|DELETE /api/v1/blobs/sha256:<hex>` (hashed as it lands, a mismatch or a full pool (`507`) keeps nothing, a held digest writes nothing; `Range` reads; a delete waits for reads in flight), `GET /api/v1/blobs` paged, upload sessions (`/api/v1/blobs/uploads`: append at the length, verify and seal, abort; journaled, so they survive a restart), `GET /api/v1/blobstore` (used, the pool's free), a scrub. One thin volume, `stormblock-blobs`: whole slots for a blob's body, its tail in 4 KiB blocks of a shared pack, an epoch'd crc'd journal with checkpoints, and every slot nothing names discarded at open. A blob's delete takes the node's token. `docs/blobstore.md`.

## [v24.45.13] — 2026-11-21

### Fixed
- #442: a release ISO on a CD or a USB stick is read by `stormdist://` and `rd.stormblock.iso`: mkfs-iso v0.1.1 under stormdist sizes a block device (mkfs.iso.rs#35), taken here by a `[patch]` until stormdist's pin carries it (stormdist#25).

### 2026-11-21
- **fix:** #442: mkfs-iso v0.1.1 by a `[patch."https://github.com/glennswest/mkfs.iso.rs"]` (rev 0ac298a, spelt `www.github.com` since cargo refuses a patch on the patched URL itself). v0.1.0 sized a block device by `metadata().len()`, 0, so `stormdist:///dev/sr0` failed with `[image] 0 bytes: too small for a volume descriptor set`. The patch goes when stormdist's own pin carries v0.1.1 (stormdist#25).
- **test:** #442: `ci-isodev-blockdev-verify.sh`: a release ISO made by stormdist's `make` (the ignored it test `integration_isodev::writes_the_guests_release_iso`) attached to a QEMU guest as a CD (`/dev/sr0`) and a raw disk (`/dev/vda`); `slab volumes stormdist:///dev/…` finds the flavour's slab and `pod-logs` on each. Before the patch both fail to open (the control).

## [v24.45.12] — 2026-11-21

### Fixed
- #721 (finding 93dc7ea1ce1c): a drive's link sample that cannot be read (log page 0x18 failing, its host phy gone) is `stale` and keeps the last valid counters and level; a failing link is never cleared by an unread sample.

### 2026-11-21
- **fix:** #721 (finding 93dc7ea1ce1c, major): a drive's link sample a side of which cannot be read (its log page 0x18 fails, or the HBA phy that faced it is no longer listed) is `stale`: the last valid counters, rates, level, since and streak are kept, the error is in `errors`, `checked_at` says when it was tried, and the next valid sample is measured against the last valid one. It is said once at WARN (`link not measured, failing kept: …`) and at INFO when read again; `stale` is in each row's `link` and health's `drive_links`, and `/metrics` has `storm_drive_link_stale`. A link never read is `settling` until two valid samples. Before, the unread side went in as no phys, nothing moving: a failing link turned `ok`, was logged as recovered, and lost its baseline.

## [v24.45.11] — 2026-11-21

### Fixed
- #723 (stormcos#942): a keep-data install carries the node's volumes out of the system half in slot order as long runs and says how far it is every 10 s. A moved slot's share count is published with its entry, never as a table write for each share (the flow-over's too).
- #720 (finding 6f750e62ad35): only rollback copies an install marked are pruned unasked. Name-recognised ones are `inferred` and pruned only with `include_inferred`.

### 2026-11-21
- **fix:** #723 (stormcos#942, an X9's drive-managed SMR disk): a keep-data install carries the node's volumes out of the system half the way the flow-over moves a window. Each slot is read once, in disk order, written in the data half's slot order as 64 MiB runs (32 MiB on an SSD), read back, and the maps are swept once a window. An all-zero slot is unmapped, and a domain collision is refused before anything moves. The carry is said on the console: a start line, one every 10 s (slots, MiB, MB/s), and a summary with its time split into opening, copying and recording. Before, it moved one extent at a time and said nothing until it ended (a minute for an X9's `ctr-ct-*` clones).
- **fix:** #723: a moved slot's share count (`Slab::carry_shares`) goes onto the table with its entry at the destination's next sync, after its data (#171). This applies to `move_slot`, `migrate_leg_unlocked` and the flow-over's window. Before, each share beyond the first was its own synchronous table write in the middle of the runs: for a golden's clones, several scattered writes for every moved slot, which is what slows a drive-managed SMR disk. `inc_ref_batch` reads table pages only for the slots memory does not already hold.
- **fix:** #720 (finding 6f750e62ad35, major): a volume is pruned as a rollback copy unasked only when the install that set it aside marked it. A copy recognised by its name (set aside before #565) is *inferred*: listed (`inferred: true`), marked for the volume API, and deleted only by `POST /api/v1/rollback/prune {"include_inferred": true}`. The name rule takes only the labels installs wrote (`previous` or a release number, `.N` after), so a person's `data@east`/`data@west` beside `data` is never a copy, and a mark an earlier start wrote on one is cleared. Before, every `<base>@<label>` beside `<base>` was marked at start and the older ones deleted at the next boot-ok.

## [v24.45.10] — 2026-11-21

### Fixed
- #719 (finding 021e897d6367): requests to move one volume at once start one move; every other is 409 before it sets a target.

### 2026-11-21
- **fix:** #719 (finding 021e897d6367, major): requests to move one volume at once start one move. `POST /api/v1/volumes/{id}/move` takes the volume's move slot under the jobs lock before it resolves or keeps the target; every other request is 409 until that worker ends (its task frees the slot, a panic included). A request refused after it reserved (a target that does not resolve, a failed persist) gives the slot back and the previous move's status stays. Before, two requests could both pass the running check, each keep a different target and spawn a worker, the second replacing the first in the job list, so its cancel and progress were lost while both moved legs.

## [v24.45.9] — 2026-11-21

### Fixed
- #718 (finding 0f237e79c424): a RAID set's release is refused (409) while a grow runs, and a grow asked during a release waits and is then refused; no grow writes a member after the set is handed to another engine.

### 2026-11-21
- **fix:** #718 (finding 0f237e79c424, major): a RAID set's release and grow never run at once. `POST /api/v1/arrays/{id}/release` takes the set's grow lock (`RaidArray::hold_for_release`) before it lets go of the volumes and holds it to the release: 409 while a grow runs, and a grow asked meanwhile waits, then is refused as released. A release used to check only rebuilds and scrubs, so it could answer and hand the members to another engine while a grow went on zeroing and flushing them through the handles it took.

## [v24.45.8] — 2026-11-21

### Fixed
- #716 (finding e535779343ee): a release erase saves what it lays again, and from which golden, in the ticket before its first delete; a run cut after its deletes lays them back from it.
- #716 (finding bf72463adfbf): a release step that fails keeps the ticket pending and stops the boot before the state volume is replaced; the next boot runs it again.

### 2026-11-21
- **fix:** #716 (finding e535779343ee, major): a release erase saves the plan of what it lays again (each volume's name and its golden, the state volume's too) in the ticket, with the declaration, before its first delete. A run cut after its deletes lays the recorded plan back, a volume already gone included, and writes the declaration into the fresh `stormcos-state`; before, a cut there left `stormcos-state` and `fastetcd-data` deleted, the next run planned from what was left, and consumed the ticket without them.
- **fix:** #716 (finding bf72463adfbf, major): a release step that fails (a delete, a volume laid again, the declaration's write, a persist, now checked) is an error before `stormblock-state` is touched: the ticket stays pending, the boot stops naming the steps, and the next boot runs it again. Before, the failures were listed in the report and the old state volume, with the ticket, was replaced all the same. The swap itself: a fresh state volume whose old one cannot be deleted is deleted again and the run is an error.

## [v24.45.7] — 2026-11-21

### Fixed
- #715 (finding 6aebc6f1b8c8): `DELETE /api/v1/volumes/{id}/mirror` answers only once the background copy's step in flight is done, and the copy writes nothing to the target after it.

### 2026-11-21
- **fix:** #715 (finding 6aebc6f1b8c8, major): `DELETE /api/v1/volumes/{id}/mirror` waits for the live mirror's background copy. Every copy step (an extent's read and write to the target, the final flush) holds a gate and checks the mirror is live under it; the stop sets `stopping`, then drains the gate, then flushes. A stop that arrived while the copy slept, waited for an extent lock or read the source used to answer `stopped`/`flushed` with the copy still to write that extent to the target, which may already have been reused.

## [v24.45.6] — 2026-11-21

### Changed
- #481/#578: the licence is MIT: `license = "MIT"` in all six manifests (they said `"TBD"`), a root `LICENSE`, and a copy in each crate other components link.

### 2026-11-21
- **chore:** #481/#578: the licence is MIT (the owner's answer on #481: every project is MIT). `license = "MIT"` in all six manifests (the root, `tests-runtime`, `benches`, `crates/nvmeof-target`, `crates/pallet-format`, `crates/screen-spec`), which said `"TBD"`, not an SPDX id; a root `LICENSE`, with a copy in each crate other components link (stormuefi, stormbootx, storminstall). The Antonio font stays OFL 1.1.

## [v24.45.5] — 2026-11-21

### Fixed
- #714 (finding c001083c059d): a Get Log Page longer than the target's MDTS is refused (Invalid Field, DNR) before anything is allocated, in `stormboot-serve` and the engine's NVMe/TCP target; an unregistered discovery connection could ask for 8 GiB in one command.

### 2026-11-20
- **fix:** #714 (finding c001083c059d, major): a Get Log Page's length (NUMDL/NUMDU) is decoded in u64 and refused with Invalid Field (DNR) past the target's MDTS, before anything is allocated, in `stormboot-serve` and in the engine's NVMe/TCP target (the discovery log, ANA, unknown pages and the changed-namespace list). The discovery controller takes a host no subsystem admits, and NUMDU 0x7fff with NUMDL 0xffff had it allocate and zero 8 GiB for one 72-byte command; every NUMD bit set overflowed the u32 count.

## [v24.45.4] — 2026-11-20

### Fixed
- #713 (finding 95472f7cca9a): `stormboot-serve` gives every claim's overlay an opaque random scratch file created with `create_new`, never named after the host; hosts whose names differ only in punctuation or case no longer share, truncate or remove each other's overlay.

### 2026-11-20
- **fix:** #713 (finding 95472f7cca9a, major): `stormboot-serve`'s per-claim overlay is a scratch file with an opaque random name (`<16 hex>.overlay`), created with `create_new` and retried if taken, never the host's spelling. Hosts `node_a` and `node+a` (accepted with `--any-host`) both became `node_a-1.overlay`: the second claim truncated the first host's file, each then read the other's writes, and either release removed both. Case-only differences collided the same way on a case-insensitive filesystem.

## [v24.45.3] — 2026-11-20

### Fixed
- #712 (finding c113e8f8eb01): the iSCSI target checks a command's LBA range in blocks with checked arithmetic before any I/O; a WRITE(16) whose byte offset wrapped u64 overwrote block 0 and is LBA OUT OF RANGE now, as is any READ, WRITE SAME or UNMAP descriptor past the end.

### 2026-11-20
- **fix:** #712 (finding c113e8f8eb01, major): the iSCSI target checks a command's LBA and block count against the device's capacity in blocks, with checked arithmetic, before anything is multiplied, allocated or sent to the device: READ, WRITE, WRITE SAME (with or without UNMAP) and every UNMAP descriptor (one out of range refuses the whole list). A WRITE(16) at LBA 2^52 on a 4096-byte device wrapped to byte 0 and overwrote the first block; it is LBA OUT OF RANGE now. A READ or WRITE of more than the advertised 65536 blocks is INVALID FIELD IN CDB, never a buffer that size.

## [v24.45.2] — 2026-11-20

### Fixed
- #711 (finding 4dbf706d9a2b): a bearer allowed volumes in some namespaces only is narrowed to them on `GET /api/v1/volumes` alone; the Kubernetes surface and every other volumes request it is denied stay denied.
- #711 (finding 78ed70cc2493): a sealed golden or a template is the admin's to delete by its name or a synonym, as by its id.

### 2026-11-20
- **fix:** #711 (finding 4dbf706d9a2b, major): a bearer that may list volumes in some namespaces only is narrowed to them on `GET /api/v1/volumes` alone, the one listing that filters by namespace. A denied review of the Kubernetes surface (`/apis/storage.storm.io/v1/volumes`, its list and items) or of any other volumes request now stays denied; it had been allowed after one namespace's review, and the Kubernetes list answered every namespace's volumes.
- **fix:** #711 (finding 78ed70cc2493, major): deleting a volume by its name or a synonym is classified on the volume the delete handler resolves (`volume_key_in`, within `?namespace=`), so a sealed golden or a template is the admin's by name and by synonym, `force` or not, as it was by id.

## [v24.45.1] — 2026-11-20

### Fixed
- #710 (finding 3b2c8a529282): a volume named by its UUID or a synonym is reviewed in its own namespace, and a `?namespace=` that is not the volume's is a 404; a namespace's bearer can no longer reach another namespace's volume by its UUID.

### 2026-11-20
- **fix:** #710 (finding 3b2c8a529282, major): a volume named by its UUID (or a synonym) is reviewed in its own namespace, never in the one `?namespace=` names, and a `?namespace=` that is not the volume's is a 404 (`no volume … in namespace …`), so nana's bearer could not read, clone or change a stormcos volume by its UUID with `?namespace=nana`. A name is still found within `?namespace=`.

## [v24.45.0] — 2026-11-20

### Added
- #623 step 3: `storage.runtime: true` in the install-config. A fresh install over blank drives, from an appliance's or the media's image, is done by the running node. `/init` boots the image with every drive left alone. The engine formats (#621's jobs), lays, makes the node-data set and flows over, each step in the install record. Off by default. A keep-data reinstall and the wipe word stay with `/init`.

### Fixed
- #709 (finding d893aaefa0ff): a `PATCH` of a Volume on the engine's kube surface is destructive (the admin token, or a `destroy` review), as the REST seal/unseal and `PATCH /api/v1/volumes/{id}` are. Finding 2e2144771e67 (the kube slab list's lock order, fixed by #571) has its test.

### 2026-11-20
- **fix:** #722: the runtime install's run directory shadowed `node_install::run` (7deb7485 did not compile); renamed.
- **feat:** #623 step 3, the trigger: `storage.runtime: true` in the install-config. On a fresh install from an appliance's or the media's image over drives that hold nothing (no node data served, no wipe word), `/init` lays nothing, leaves `/run/stormblock/runtime-install` and boots the image with every drive left alone. The node's engine then runs `node_install::run` once a boot, from the words `/init` kept and the drives it sees, refusing any drive that holds something, planning again by serial after the format. Off by default; otherwise `/init` goes on as before and says why.
- **refactor:** #623: `cli::storage_lay` returns what it laid (`LayOutcome`); `image storage-lay` prints it exactly as before.
- **feat:** #623 step 3: `node_install::Live`, each step on the running engine. It formats with #621's jobs, lays with `storage_lay`, and makes the set with `stormraid create --role node-data` and `serve --id 65535`, as `/init` does. `cli::runtime_take` then lays the system half and the data half in the live engine, registers the legs, writes the handover record and starts the flow-over. Nothing starts it yet.
- **feat:** #623 step 3 (not started by anything yet): `mgmt::node_install::run`, a fresh install's order as the running node runs it. It formats, lays, makes the set and takes the system half, its legs and the flow-over, each step in the install record, with a drive that will not lay stopping it or left out per `storage.on_drive_failure`.

### 2026-11-20
- **fix:** #709 (finding d893aaefa0ff, major): a `PATCH` of a Volume on the engine's kube surface (`/apis/storage.storm.io/v1/volumes/{name}`) is destructive: the admin token, or a `destroy` review. It seals, unseals (a golden opened again) or changes access, as the REST `…/seal` and `PATCH /api/v1/volumes/{id}` do, and those were the admin's while this was the node token's. A spec changed on the cluster's apiserver reaches the engine through `kube_publish`, behind the apiserver's own RBAC, as before.
- **test:** #709 (finding 2e2144771e67, major, fixed by #571's 9f1c2056 after the review's commit): the kube slab list, run while the manager is held as a delete holds it, holds no registry lock, and answers once let go.

## [v24.44.2] — 2026-11-20

### Fixed
- #708 (finding 07322d3af07a): a parity volume's write, and an unmap that changes a stripe's parity, is refused with an I/O error, before the stripe is touched, when its dirty-stripe mark cannot be made durable. The log holds a stripe only once the file naming it is synced, and the file is written under one lock.

### 2026-11-20
- **fix:** #708 (finding 07322d3af07a, major): a parity volume's write (and an unmap that changes its stripe's parity) is refused with an I/O error, before the stripe is touched, when the stripe's dirty mark cannot be made durable. It used to warn and write anyway, so a power cut could leave a half-written stripe that no mark named and that recovery would trust. The dirty-stripe log now holds a stripe only once the file naming it is synced, so a failed mark leaves nothing that a retry could take for a durable one. Its file is written under one lock, where two marks at once had written the same temporary file. A clear that cannot remove the file keeps the marks.

## [v24.44.1] — 2026-11-20

### Fixed
- #699: `GET /v1/volumes/{key}` takes a volume's name as well as its `/v1` id, so stormvm's backup finds its target and copies only what changed; it had found nothing by name and copied the whole disk on every backup.

### 2026-11-20
- **fix:** #699: `GET /v1/volumes/{key}` takes a volume's name as well as its `/v1` id (an id wins). stormvm's backup finds its target by name (`<ns>.<vm>.<disk>.backup`); the 404 every lookup got made it create the target again, take it as new and copy the whole disk, so every backup after the first was a full copy, not #400's incremental one. stormvm needs no change.

## [v24.44.0] — 2026-11-20

### Added
- #442: an install from the release ISO. `stormdist://<iso>?flavour=<f>&key=<file>` drives read the flavour's composed disk (`stormcos-sno`, `stormcos-sno-<flavour>`) off the ISO, with every chunk checked and writes kept in memory. `/init`'s `rd.stormblock.iso=<device>|auto` claims it with no appliance, using the key built in from `STORMBLOCK_RELEASE_KEY`. From a CD or USB stick it waits on mkfs.iso.rs#35.

### 2026-11-20
- **feat:** #442: an install from the release ISO (owner's option 1: the ISO carries each flavour's composed disk). `stormdist://<iso>?flavour=<f>&key=<file>` is a drive (`drive::isodev`). It reads the flavour's disk (`stormcos-sno` or `stormcos-sno-<flavour>`, stormcentral#1556) off the ISO with the release key, checks every chunk by its hash, and keeps writes in memory. `/init`'s `rd.stormblock.iso=<device>|auto` claims it with no appliance: flavour from `networking.networkType`, key built in from `STORMBLOCK_RELEASE_KEY`. Then the forge path runs unchanged: `slab holds`, the install, the flow-over, with the ISO attached until it ends. Reading from a CD or USB stick waits on mkfs.iso.rs#35 (a block device's size reads as 0).
- **docs:** #442: the README no longer says a restore reads an ISO from a device; it reads a file until mkfs.iso.rs#35.

## [v24.43.1] — 2026-11-20

### Fixed
- #701 (finding 661ff070abe6, critical): a runtime format, a card action's format, a write test and a firmware download refuse a drive in use, naming why. That covers a slab the engine has open on it, a member of one of the engine's RAID arrays (whose slab is `raid:<id>`, which the old path check never matched), a drive this node's layout lays, a stormraid member, and a drive the kernel holds or one that is mounted.

### 2026-11-20
- **fix:** #701 (finding 661ff070abe6, critical): a runtime format (#621), a card action's format (#611), a write test (#627) and a firmware download no longer take a drive that something on the node depends on. The check compared only the engine's slab paths with `/dev/sdX`, and a slab on one of the engine's RAID arrays is `raid:<id>`, so a live array member could be formatted under the running engine. Now `mgmt::drive_busy` refuses, and names, a drive that holds a slab the engine has open (by path or by the drive under it), is a member of one of the engine's arrays, is laid by this node's storage layout (a system leg and the node-data set's member), carries a stormraid superblock on a partition, or is held by the kernel or mounted.

## [v24.43.0] — 2026-11-20

### Added
- #623 step 2: the NodeInstall's `status.install`: this boot's install words (`mode`, `system_drive`, `storage:` without the wipe word, kept by `/init` with the new `stormblock image install-intent`) and the plan they make over the drives the running node sees (`plan`, or `planError`). Nothing is laid by it.

### 2026-11-20
- **feat:** #623 step 2: the NodeInstall's `status.install` is this boot's install words and the plan they make over the drives the running node sees now. `/init` keeps the install-config's `mode`, `system_drive` and `storage:` (never the wipe word, nothing else) in `/run/stormblock/install-intent.yaml` with the new `stormblock image install-intent` before it deletes the file. The engine describes the drives as `/init` does (`image::storage::seen_in`, sysfs) and runs the same `plan`: `plan` (drives taken, system legs, format, set, what it says) or `planError`. Nothing is laid by it.

## [v24.42.0] — 2026-11-20

### Fixed
- #700: an install no longer brings the old system half back through its system legs. On an install boot, the legs' records (the old release's system volumes, with legs on the system slab the install lays again) are not read. Once the system half is laid, each leg's system slab is laid again and mirrored from the new release. When the records name a slab that is nowhere, the warning names each volume with extents there. On forge1 12.97, 16 volumes went live on sda's old slab `29edf745`: logs EBADMSG, rustkube-node ENOEXEC, six services down.

### Added
- #623 step 1: `NodeInstall` (`storage.storm.io/v1`), one per node, whose status is the node's install record (`/api/v1/install/progress`), written by the node's engine (`deploy/crds.yaml`, ClusterRole).

### 2026-11-20
- **fix:** #700: a kept-data install no longer brings the old system half back through its system legs. On an install boot, boot-local opened the legs (`--system-leg`) beside the claim and restored their records. Those were the old release's system volumes, with legs on the system slab the install lays again (sda's `29edf745` on forge1 12.97). They also hid from the install's carry and drop, because their names were taken as the release's. They went live with a leg on a slab that was gone: 16 volumes, logs EBADMSG/ENOSPC, rustkube-node ENOEXEC, six services down. Now the legs' records are not read on an install. Once the system half is laid, each leg's system slab is laid again (table and boot area kept) and mirrored from the new release. A leg that will not lay is said and left out. When the records name a slab that is nowhere, the warning names each volume with extents there and how many.
- **feat:** #623 step 1: a `NodeInstall` object per node on the cluster's apiserver (`storage.storm.io/v1`, `deploy/crds.yaml` with its ClusterRole rules). The node's engine writes the node's install record there (`/api/v1/install/progress`, #616): state, stage, steps, each drive's state and format progress, the set and the system legs. It is written only when the node has a record, and only when the record changes. A missing CRD is said once and never stops the Volume and Replication objects.

## [v24.41.0] — 2026-11-20

### Added
- #695: `DELETE /api/v1/releases/{v}/stage` stops a running stage (it was a 409 until the stage ended, so a cancelled update waited out the whole copy, stormupdate#36). It answers 202 with the job `cancelled`; the stage stops before its next volume or between two extents, deletes what it laid, and the job is then gone (`GET` a 404). A new stage is a 409 while a cancelled one is being discarded.

### 2026-11-20
- **feat:** #695: `DELETE /api/v1/releases/{v}/stage` stops a running stage (it was a 409 until the stage ended, so a cancelled update waited out the whole copy, stormupdate#36). It answers 202 with the job `cancelled`; the stage stops before its next volume or between two extents, deletes what it laid, and the job is then gone (`GET` a 404). A new stage is a 409 while a cancelled one is being discarded.

## [v24.40.1] — 2026-11-20

### Fixed
- #685: the node engine's record reaches the collector after `switch_root`: /init deletes the install-configs before it (their secrets), so the engine's follower found no collector and sent to the group only (12.97's pvetest2: no line after 05:24:01Z). /init's logcast now keeps the collector it settled, the address alone (or `off`), in `/run/stormblock/logcast.target`, and the follower reads it.

### 2026-11-20
- **fix:** #685: the node engine's record reaches the collector after `switch_root`: /init deletes the install-configs before it (their secrets), so the engine's follower found no collector and sent to the group only (12.97's pvetest2: no line after 05:24:01Z). /init's logcast now keeps the collector it settled, the address alone (or `off`), in `/run/stormblock/logcast.target`, and the follower reads it.

## [v24.40.0] — 2026-11-20

### Added
- #693: per-node backup credentials on a store (stormcos#1027, the owner's B): `POST /api/v1/backup-credentials {node}` (admin; the bearer once, only its sha256 kept), `GET` (holders, last used, uses), `DELETE …/{node}` (admin). The bearer (`backup:<node>`) reaches only the calls a backup and a restore make (the `/v1` volume, attach, group-snapshot, ship and ship-job verbs), and only on what it made itself (creator records, #422); a point list has only its own; everything else is 403. Every use audited and logged with its node; `storm_backup_credential_requests_total{node,result}`.

### 2026-11-20
- **feat:** #693: per-node backup credentials on a store (stormcos#1027, the owner's B): `POST /api/v1/backup-credentials {node}` (admin; the bearer once, only its sha256 kept), `GET` (holders, last used, uses), `DELETE …/{node}` (admin). The bearer (`backup:<node>`) reaches only the calls a backup and a restore make (the `/v1` volume, attach, group-snapshot, ship and ship-job verbs), and only on what it made itself (creator records, #422); a point list has only its own; everything else is 403. Every use audited and logged with its node; `storm_backup_credential_requests_total{node,result}`.

## [v24.39.0] — 2026-11-20

### Added
- #670: `owner = {kind, namespace, name, uid?}` on a golden entry (`[[slab.golden]]` of `image build`, a `compose/slab` golden), set on every clone the entry takes (never the golden) and kept in the slab's record, so a release's service clones are born claimed; stage and install give a kept node volume with no owner the release's (a claim is never replaced). A partial owner or an unknown key in it is refused.

### Fixed
- #694: a volume's `owner` is read back by a restore (an engine restart, an install's claim): it was written in every record since #115 but read only by an adopt, so every restart left every volume unclaimed (#649's owners included). An adopt reads `retention` as a restore does (an adopted ephemeral volume was taken as keep). Found by #670's tests.

### 2026-11-19
- **fix:** #694: a volume's `owner` is read back by a restore (an engine restart, an install's claim): it was written in every record since #115 but read only by an adopt, so every restart left every volume unclaimed (#649's owners included). An adopt reads `retention` as a restore does (an adopted ephemeral volume was taken as keep). Found by #670's tests.
- **feat:** #670: `owner = {kind, namespace, name, uid?}` on a golden entry (`[[slab.golden]]` of `image build`, a `compose/slab` golden), set on every clone the entry takes (never the golden) and kept in the slab's record, so a release's service clones are born claimed; stage and install give a kept node volume with no owner the release's (a claim is never replaced). A partial owner or an unknown key in it is refused.

## [v24.38.0] — 2026-11-19

### Added
- #656: a pull verified by sha: `seal` (the seal digest) in a volume's answer; the pull job's `sha256`, `peer_sha256`, `verified`; a copy whose sha differs is deleted and the job fails naming both.

### 2026-11-19
- **feat:** #656: a pull is verified by sha: a volume's answer (`GET /api/v1/volumes[/{id}]`) carries `seal`, its seal digest (`sb-seal-1` sha256, verdict, `checked_at`); `POST /api/v1/volumes/pull` reads the copy back before the seal and compares: `sha256`, `peer_sha256`, `verified` on the job; a different sha deletes the copy and fails the job naming both. The copy keeps the digest, `intact`. A volume here whose digest differs from the peer's is not "the same here", for a pull or a Replication.

## [v24.37.0] — 2026-11-19

### Added
- #692: `compose/slab` carries a golden's grow policy into the slab (the entry's `grow`, or the source's own); its clones and every node's copy inherit it.

### Changed
- #692: a `compose/slab` golden entry with an unknown field is refused (`400`), never silently dropped. stormcentral's compose sends only known fields.

### 2026-11-19
- **feat:** #692: `POST /api/v1/volumes/compose/slab` carries a golden's grow policy into the slab: a golden entry's `grow: {max, step}` (the rules of a Volume's `spec.grow`), or else the source volume's own policy, is set on the slab's `<name>.golden` before its clones, so they and every node's copy inherit it, and an install that keeps the node's own volume gives it the policy (#690). The report's volumes say their `grow`.
- **BREAKING:** #692: a `compose/slab` golden entry with a field it does not know is refused (`400`) instead of silently dropped.

## [v24.36.0] — 2026-11-19

### Added
- #691: `grow = { max, step }` on an image spec's golden, set on the golden at build so every clone inherits it; shown in the build report and the slab listing.

### 2026-11-19
- **feat:** #691: `grow = { max, step }` on an image spec's `[[slab.golden]]` / `[[data_slab.golden]]` (the spelling of `spec.grow`, #690). `image build` sets it on the golden before taking its clones, so every clone inherits it; the build report and the slab listing show each volume's `grow`. A policy that cannot apply refuses the spec at load, naming the golden. Before, `GoldenSpec` refused the key, and so the whole spec (stormcos#1049).

## [v24.35.0] — 2026-11-19

### Added
- #690: `VolumeFilling` (80 %) and `VolumeFull` (95 %) conditions, `status.filesystem` and `status.usedBytes` on every mounted volume's object, from `statfs` every 30 s; `storm_volume_fs_*` metrics.
- #690: `spec.grow: {max, step}`: the engine grows a volume past 80 % used by a step up to `max`, within its pool's room; kept with the volume, inherited by a clone and by a kept volume at install.

### Fixed
- #690: a `spec.sizeBytes` grow reaches the ext4 mounted on the volume through its own mount namespace.

### 2026-11-19
- **feat:** #690: every volume served here as a ublk device and mounted on the node is `statfs`ed every 30 s (any mount namespace, through `/proc/<pid>/root`). Its Volume object carries `status.filesystem`, `status.usedBytes`, and the conditions `VolumeFilling` (80 %) and `VolumeFull` (95 %) with reason, message and `lastTransitionTime`. Metrics: `storm_volume_fs_{size,used}_bytes`, `storm_volume_fs_used_ratio`, `storm_volume_grows_total`.
- **feat:** #690: `spec.grow: {max, step}` on a Volume. Once the volume's filesystem is 80 % used, the engine grows it by a step up to `max`, at most every 5 minutes, within its pool's room less a margin; `status.grown` and `status.growBlocked` say what happened. The policy is kept with the volume (header block `G`; a volume without one writes the header it did) and inherited by a clone. `deploy/crds.yaml` carries the schema and a `Used%` column.
- **fix:** #690: a grow through `spec.sizeBytes` (#655) reaches the ext4 mounted on the volume through its own mount namespace and tells it by its statfs magic. Before, the mount point was opened from the engine's namespace, where a service's mount is not, or is another path.

## [v24.34.3] — 2026-11-19

### Fixed
- #689: an install over a node laid by `storage:` keeps its data half: the node-data set stays what the install is over and its layout is `KEEP`, and a served set is never formatted, let go or laid without the wipe word.

### 2026-11-19
- **fix:** #689: an install over a node laid by `storage:` keeps its data half. The node-data set (`/dev/ublkb65535`) is what the install is over, and the `storage:` layout dropped it ("storage: does not take it") since it is no sd drive; the install was then taken for a fresh one, and the format and lay guards do not look at what the drives hold on a fresh install. forge1 lost its whole data half that way on every release install from 2026-11-17 to 12.96 (a new set each time; 12.96 took the registry's 68.6 GB). Now the install stays over the set and `KEEP`s the layout (boot-local handed the set as the data half and the first leg as the system drive, no force), and a served set is never formatted, let go or laid without the wipe word, whatever the install's intent: a fresh install over it stops, naming the drives.
- **test:** #689: the 12.96 sequence in `tests/initramfs-storage.sh` (layout, format, lay); a grown data volume kept by id and size through an install (`an_install_over_a_node_keeps_every_byte_of_its_data_half`).

## [v24.34.2] — 2026-11-19

### Fixed
- #685: the node engine (`adopt-ublk`) sets its `oom_score_adj` to -1000: its death left a node wedged, since nothing else can serve its root and logs.
- #685: the every-namespace mount table (#658) is read within bounds: 50,000 lines a namespace, 256 mount points a device, a set rather than a scan, and no caller waits on another's read.

### Added
- #685: the node engine's record is sent off the node after switch_root; a panic's FATAL line also goes to `/dev/kmsg`.

### 2026-11-19
- **fix:** #685: `adopt-ublk` sets its `oom_score_adj` to -1000. On a node the engine serves its own root and every log volume, so if the OOM killer took it (it locks every page, `mlockall(MCL_FUTURE)`, which made it the likeliest pick) the node was wedged for good. That is how 12.96's pvetest2 and pvetest3 were left: `:9090` and `:6443` refused, and everything else accepting connections without answering.
- **feat:** #685: the node engine sends its own record off the node, following it from its end at adopt (logcast, as /init's did up to switch_root); a panic's FATAL line also goes to `/dev/kmsg`, and the abort waits 600 ms so the follower can send it. Before this, nothing the node engine said after switch_root left the node.
- **perf:** #685: #658's every-namespace mount table is bounded. It reads at most 50,000 lines of one namespace, keeps 256 mount points a device, and dedups with a set (it was a linear scan). A namespace past the line cap is named once in a WARN. While one caller reads, the others are given the last table.

## [v24.34.1] — 2026-11-19

### Fixed
- #676: the `Flow-over complete` console line says the ended span as health holds it (seconds, MB/s, started_at, finished_at).
- #677: the fstemplate seal's check line is printed on the console as well as logged.

### 2026-11-19
- **fix:** #677: the fstemplate seal's check line (bytes, I/Os of 1024 KiB, MB/s, reads from memory) is printed on the console as well as logged at INFO: a node's console carries stdout and WARN, so a fast seal's numbers were seen nowhere a person or stormcentral reads.
- **fix:** #676: the console's `Flow-over complete` line says the finished span as health holds it (`in 31.2s at 52.1 MB/s (health's flow_over: started_at …, finished_at …)`): a test install's health is read after its reboot, where no flow-over is, so the console is where the ended span can be seen.

## [v24.34.0] — 2026-11-19

### Added
- #656: `POST /api/v1/volumes/pull {from, volume}`: a sealed volume copied from a peer engine over NVMe/TCP by id or name, thin (only mapped extents read), a clone arriving as a copy-on-write clone of its parent's copy, the peer's namespace released however it ends; jobs at `GET /api/v1/volumes/pull[/{job}]`. The `Replication` object copies through the same NVMe/TCP transport.

### 2026-11-19
- **feat:** #656 (the master's re-scope: the sync is registry to registry, and the engine's part is the transport): `POST /api/v1/volumes/pull {from, volume}` copies a sealed volume from a peer engine over NVMe/TCP, by id or name (`mgmt::pull`, jobs at `GET /api/v1/volumes/pull[/{job}]`, kept in `<data_dir>/pull-jobs.json`). The peer serves it read-only to this node's host NQN (#328's attach, `peers::connect_to`); only the extents its `/legs` maps are read; a clone whose parent is here (`parent`, or the peer parent's name) arrives as a copy-on-write clone of it with only its own extents; the namespace is released however the copy ends. The job says virtual, peer-allocated and allocated-here bytes, and extents copied, shared and zeroed. A writable volume is `409` (the live mirror's, #295); a different volume of the name here is `409`, never overwritten; a restart deletes a half-made copy. The `Replication` object now reads through the same NVMe/TCP transport instead of `GET …/content`, and asks the peer with the fabric's client (certificate and CA).

## [v24.33.0] — 2026-11-19

### Added
- #655: the engine publishes its `Volume` and `Replication` objects as CRDs on the cluster's apiserver (`mgmt::kube_publish`, every 15 s, label `storm.io/node`), and applies a spec changed there through its own PATCH code: `sc patch volume <id> -p '{"spec":{"sizeBytes":N}}'` grows a volume, a refusal is said in `status.specError` and put back. A Replication made there with this node's label runs here; deleted there, it stops here. `deploy/crds.yaml`: the CRDs and the engine's ClusterRole (stormcos#1050 carries them).

### 2026-11-19
- **feat:** #655 (owner's answer A): the engine publishes its `Volume` and `Replication` objects as CRDs on the cluster's apiserver, so `kubectl`/`sc get volumes` list every node's and `sc patch volume <id> -p '{"spec":{"sizeBytes":N}}'` reaches the engine. Every 15 s (`mgmt::kube_publish`) this node's objects (label `storm.io/node`) are created, merge-patched where they differ, and deleted when gone. A spec changed there is told apart by the annotation `storm.io/engine-spec` (what the engine last wrote) and goes through the engine's own PATCH code (`apply_volume_spec`). A refusal is said in `status.specError` and the spec put back; a grow in `status.lastResize`. A Replication made there with this node's label runs here, and one deleted there stops here (`<data_dir>/kube-published.json`). `deploy/crds.yaml` holds the two CRDs and the engine's ClusterRole, for stormcos to carry. `http::Client` sends PATCH (merge patch); `KubeAuth::call`.
- **docs:** #680: `docs/history/data-placement.md` no longer says "not implemented": it is a 2026-08-28 design note written before the code, and its History header already names what was built (`docs/redundancy.md`, `docs/multi-drive.md`).

## [v24.32.1] — 2026-11-19

### Fixed
- #681 ("stubs are lies"): the `migrate` and `ublk` subcommands are gone. Each only logged where the work is done and exited 0. Copying boot volumes from an iSCSI slab to a local disk is `migrate-boot`; a boot volume flows over with `boot-local --local-disk`; a running engine moves volumes with `/api/v1/moves` or `/api/v1/volumes/{id}/tier` and exports one over ublk with `POST /api/v1/volumes/{id}/attach` (offline: `attach --slab`). `stormblock migrate` and `stormblock ublk` are now unknown commands.

## [v24.32.0] — 2026-11-19

### Changed
- #545: the initramfs brings every physical port up when the network starts, raised to MTU 9000 while still down (`rd.stormblock.port-mtu=N|off`), so the switch's wait runs beside the state read and a jumbo lease resets no link; the bridge holds the port's own MTU until a lease or `[network]` gives one; a lease's MTU never lowers a port; DNS that answers none of the three lookups is said as such.

**What v24.32.0 changes for a running fleet:** an X9 blade on mlx4 whose DNS lookups were lost to that link reset (server8 on 12.94: `nothing named this node: storm-84ae30`) now gets its forward-confirmed PTR name on its next boot: server8 becomes `server8b` (g16's PTR and A for 192.168.16.115; there is no `server8` record). As with v23.25.1 (#560), the kubelet's Node name and tier-0's subject CN follow the hostname unless `stormcos.toml` declares one, so the node registers as a new Node beside `storm-84ae30`, and the console says `node name: server8b (was storm-84ae30 on the last boot)`.

### 2026-11-19
- **perf:** #545: every physical port is brought up when the network starts, before the node state read and storage inventory, so the switch's wait after a link comes up no longer sits in DHCP (server8, 12.94: five discovers, ≈3.5 s). A port still down is raised to MTU 9000 first (`rd.stormblock.port-mtu=N|off`), because a down port takes it without a reset. The bridge is pinned to the port's own MTU until a lease or `[network]` gives one, and a lease's MTU never lowers a port (a declared `[network] mtu` still sets it). So a 9000 lease no longer resets an mlx4 link right before the DNS name lookup: on server8 that lost all three answers (3 s), and the node was named `storm-84ae30`, not `server8`. An address on the port itself (no bridge, or a path NIC whose lease names no MTU) puts the port's own MTU back. A DNS server that answers none of the three lookups is now said as `DNS did not answer`, not `no PTR record`. server8's reboot on 12.94 (v23.22.2's path NICs and DNS retries) was root ready at 39.4 s, against a 40 s target.
- **docs:** #555: forge's trust shown live: on pvetest1 from 12.78.10 to 12.95, stormcert's `PUT /api/v1/forge/trust` is accepted (`gave the storage engine forge's CA and bootstrap token`), with no 403. The first boot's 401 before it is #430.

## [v24.31.1] — 2026-11-19

### Fixed
- #557: a 503 from this node's own apiserver names a missing cluster record (`engine-cluster.json`), which stormcluster writes when the node joins as a worker.

### 2026-11-18
- **fix:** #557: a 503 from this node's own apiserver says when there was no cluster record (`engine-cluster.json`, its path), which stormcluster writes when the node joins as a worker. 12.69's worker release said only `cannot review the bearer with https://127.0.0.1:6443`: its cluster could not issue the worker's tokens (no stormcos#838 grant), so no record was written.

## [v24.31.0] — 2026-11-18

### Added
- #442: `/api/v1/stormdist`: a sealed golden exported as a stormdist recipe input (allocated ranges, device sha256, commit); the forge inventory (retention roots, signed catalogues); restore, install and upgrade from a stormdist ISO, staged, digest-checked and published at once, idempotent.

### 2026-11-18
- **feat:** #442: stormdist's side in the engine, at `/api/v1/stormdist`. `GET /goldens/{volume}` exports a sealed golden as a stormdist recipe input: name, component, commit, size, device sha256 and sorted allocated ranges from the extent map. Its bytes are the sealed volume's Range `content`.
- **feat:** #442: the forge inventory, `stormdist.json`: retention roots and exact signed release catalogues. `GET /forge` exports it for a backup's `FORGE.toml`; `PUT /forge/roots` and `POST /forge/releases` record them.
- **feat:** #442: `POST /restores` runs stormdist's `restore`, `install` or `upgrade` from an ISO on the node, against this engine (`stormdist::media::Engine`). Goldens are staged unsealed, sealed and checked against `device_sha256`, then published under their names by one persist, then the catalogues are kept. Any failure deletes the staging volumes. A golden already here with the same digest is kept, so a repeated restore writes nothing.
- **build:** #442: new dependencies `stormdist` (git, by rev 8e645d1, #480) and `ed25519-dalek` 2.

## [v24.30.1] — 2026-11-18

### Fixed
- #676: health's `flow_over.seconds` and rates stop when the flow-over ends; `started_at`/`finished_at`, `pace.state` `done`/`stopped`.

### Changed
- #677: the fstemplate seal's check reads through a read-ahead view, mapped extents in order in 1 MiB I/Os; its numbers logged, a slow one a WARN.

### 2026-11-19
- **perf:** #677: the fstemplate seal's check reads the template through a read-ahead view (`src/fs/readahead.rs`): its mapped extents read in order in 1 MiB I/Os, the fsck's 4 KiB reads answered from memory (forge1: 146 MiB took 43–48 s at 3.2 MB/s in 4 KiB reads). The check's bytes, I/Os, I/O size and MB/s are logged; a check over 10 s on a volume under 1 GiB is a WARN naming them and the locks held.

### 2026-11-18
- **fix:** #676: health's `flow_over.seconds` stops when the flow-over ends, so `mb_per_s` and `extents_per_s` are of the span it ran (forge1 12.94 said 8545 s / 0.42 MB/s of a 69 s flow-over); `started_at`/`finished_at` added, `pace.state` reads `done` (or `stopped`), `eta_seconds` 0. A later flow-over in the process counts from zero.

## [v24.30.0] — 2026-11-18

### Added
- #672: the `fast` tier, which only a volume, claim or clone that names it reaches (the blade's SSD); a clone may name its own tier (#377).

### Changed
- #672: `/init` rule 4 takes the machine's own rotating drive before a solid-state one: a blade's both halves on its HDD, the SSD left for `fast`.

### 2026-11-18 (#672, the owner's shape)
- **feat:** #672: the `fast` tier, which nothing reaches unasked. It is the blade's SSD beside its system HDD; the build VMs' drive is first to use it. It is in no default policy or fallback chain, and not the any-slab fallback. It is not counted for a default role or a redundancy promise. An affine volume keeps to a fast slab only if it asked for one. `tier: fast` works on slab create, volume create and `/v1` create. A clone may name its own tier (fstemplates clone, volumes clone, `/v1` with a source); its writes go there and what it shares stays put. Tier byte 4: an older engine reads a fast slab as cold and a fast volume as hot.
- **feat:** #672: `/init` rule 4 takes a rotating drive before a solid-state one among the machine's own drives. server8 lays both halves on its 2 TB HDD, as server1–7 do, and its SSD is said as `left for the fast tier`. This replaces v24.29.0's SSD system with the HDD `cool`.

## [v24.29.1] — 2026-11-18

### Fixed
- #647: the node-data set's PI line on every boot that serves the set, from the facts, not only on the boot that lays it.

### 2026-11-18 (#647, again)
- **fix:** #647: the node-data set's PI line is said on every boot that serves the set, not only on the one that lays it. A keep-data install (forge1's next) says it too, decided from the facts: a DIF-only host or a member without PI can't hold a type1 set. On a DIX host it says the facts without claiming the set's mode.

## [v24.29.0] — 2026-11-18

### Added
- #672: every drive a boot's layout doesn't take is said on the console with what it is and why, and the survey carries `rotational`, `zoned`, `logical_block`, `physical_block`. (#659's reworded XFS seed refusal ships here too.)

### 2026-11-18 (#672)
- **feat:** #672 (server8: a 2 TB SATA HDD `out` with no reason). Every boot says each whole drive its layout doesn't take, with what it is (SATA HDD, zoned, 512e/4Kn) and why (USB, removable, no media, or a data drive beyond the node's layout, which stormdrive's DrivePolicy enrolls). The survey (health's `local_disk.drives`) carries `rotational`, `zoned`, `logical_block`, `physical_block`. The Drive object's reason, SMR detection and the `cool` enrollment are stormdrive#156; the blades' policy and a `cool` StorageClass are stormcos#1039.

### 2026-11-18 (#659)
- **docs:** #659 (owner: "stubs are lies"): no stub wording left outside tests. An XFS template's refusal of `seed` now says what is true (fio-xfs reads XFS and has no writer), and the gap is #671. The history spec says the VFIO stub was removed (#167).

## [v24.28.1] — 2026-11-18

### Fixed
- #647: the node-data set's PI said on the console, never silent: `PI type1`, or `PI off` with why (a member without PI, by name; drives type1 with the card's DIF and no host DIX).

### 2026-11-18 (#647)
- **fix:** #647 (forge1: the node-data set laid `PI off` over four drives at 4096 + PI type 1, with no word why). The lay already asks stormraid for `--pi auto`. Now it also says the set's PI on the console from what the members and the HBA say: `PI type1`; `PI off: drives type1, card-inserted (DIF, no host DIX on mpt3sas); set checksums by stormraid`; or `PI off: <drive> (<wwid>) has no PI`. mpt3sas is DIF-only by design, so a type1 set needs a DIX-capable HBA (stormcos#1016).

## [v24.28.0] — 2026-11-18

### Changed
- #658: the Volume object's `status.attach` is a list of every attachment (it was one object or null). Readers of `status.attach.transport` read `status.attach[0].transport`.

### Fixed
- #658: a `/v1` attach's ublk device counts for its engine volume, and mounts are read from every mount namespace on the node.

### 2026-11-18 (#658, #649)
- **fix:** #658 (forge1: 93 ublk devices, 10 counted in use). A `/v1` attach's ublk device, keyed by the `/v1` id, now counts for its engine volume; it was dropped. Mount points are read from every mount namespace on the node, so a service's or pod's mount is the attachment's `mountedAt` and a detach refuses it. The Volume object's `status.attach` is the attachment list (adopted boot devices included, `deviceHint` on ublk), where it was one object or null from the engine's own exports only.

## [v24.27.1] — 2026-11-18

### Fixed
- #663: a template is its sealed volume, with no `broken` state. One whose volume is gone takes the slabs' blank of its name, is minted again in the data half under the same id, or is dropped: at startup, inline on a clone or claim, and from the listing. Adopt never makes a second record of a name. Health shows the `pvc-ladder`.

### 2026-11-18 (#663)
- **fix:** #663 (server8 12.92: `pvc-ext4j-64m` kept `broken` across an install, every claim of the class failing). A template is its sealed volume, with no `broken` state. One whose volume is gone takes the slabs' blank of its name (the release's, re-laid under a new id), or is minted again in the data half under the same id when it is a plain blank, or is dropped. This runs at startup, inline on a clone or claim, and in the background from the listing, which leaves it out until then. Adopting the slabs' blanks never makes a second record of a name. Health carries `fstemplates` with the `pvc-ladder` line. The registry warm-up's side is stormblock-registry#182; a golden whose content is not its record is #665.

## [v24.27.0] — 2026-11-18

### Added
- #399: `GET /v1/snapshots/{id}/changes[?base=]`, a snapshot's changed ranges from the extent maps only.
- #400: `POST /v1/snapshots/{id}/ship` and `/v1/ship-jobs/{id}`: only the changed ranges sent to an `nvme-tcp://` target as a background job (throttled, cancellable, resumed after a restart); WRITE ZEROES with deallocate on the engine's target and initiator.

### 2026-11-18 (#399, #400)
- **feat:** #399: `GET /v1/snapshots/{id}/changes[?base=]`, the ranges a snapshot differs from its base by (all it maps without one; `zero` where only the base maps), from the extent maps only, paged, by the #130 rule.
- **feat:** #400 (stormstorage#46, stormvm#31): `POST /v1/snapshots/{id}/ship` sends only those ranges to an `nvme-tcp://` target as a background job, throttled by `max_bytes_per_sec`, with `zero` ranges as WRITE ZEROES + deallocate. `GET`/`DELETE /v1/ship-jobs/{id}` read and cancel it, and after a restart a job resumes from its saved offset or reads failed. The engine's NVMe/TCP target and initiator do WRITE ZEROES (ONCS bit 3).

## [v24.26.0] — 2026-11-18

### Added
- #652: the read test, read only, every drive at once: sequential 1 and 4 MiB reads through the block device and through sg, random 4 KiB reads, the caching/control/power/exception pages and the background scan. Each drive's level is set against the best of its class. It runs from `stormblock hba read-test`, from `POST|GET /api/v1/storage/hba/read-test`, and from /init on an install with `storage:`.
- #656: the `Replication` object (`storage.storm.io/v1`). It syncs goldens, media and blanks from a peer engine, once or as a mirror, thin and lineage-keeping, with progress in `status` and on `/metrics`.
- #655: `spec.sizeBytes` on the Volume object grows a volume (thin; its ublk device told, an ext4 seen mounted grown online), and `status.capacityBytes` follows.

### 2026-11-18 (#655)
- **feat:** #655 (forge1's `registry-data` is 4 GiB and must hold forge's images): `spec.sizeBytes` on the Volume object grows a volume. The resize is thin. The volume's ublk device is told the new size, and an ext4 the engine sees mounted on it is grown online (`fs::grow`, `EXT4_IOC_RESIZE_FS`); otherwise the service that mounts it grows it, and the answer says so. A smaller size is refused (422), as is a sealed, exported or mirrored volume (409). `status.capacityBytes` follows, and the PATCH answers `status.lastResize`.

### 2026-11-18 (#656)
- **feat:** #656 (owner: "get the sync built, we need the data on forge1"): the `Replication` object (`storage.storm.io/v1`, admin to change). It syncs this engine's goldens, media and blanks from a peer engine, once or as a mirror every N seconds, with progress in `status` (phase, items, bytes, rate, ETA, errors, the `Synced` condition) and on `/metrics`. The copy is thin and keeps lineage using only what the peer already serves (its listing, `/legs`, ranged `/content`): a clone arrives as a copy-on-write clone of its parent's copy plus only the extents it holds. Writable volumes, the registry side, events and peer credentials are stage 2. `http::Client` takes a bounded `Range`.

### 2026-11-18 (#652)
- **feat:** #652 (forge1: three HGSTs at 12 Gbit read 64–103 MB/s, the HITACHI at 6 Gbit 238): the read test, read only, every drive at once. Sequential 1 and 4 MiB reads from 10 % into the drive go through the block device (O_DIRECT, the kernel's DIF path) and through sg (READ(16) RDPROTECT 0, the drive's own PI check), so the DIF path's cost shows. It also does random 4 KiB QD1 reads and reads mode pages 0x08/0x0A/0x1A/0x1C and log page 0x15's background scan. Each drive's level is set against the best of its class (`ok`, `slow` < 80 %, `very_slow` < 50 %). It runs from `stormblock hba read-test`, from `POST|GET /api/v1/storage/hba/read-test` (lines at WARN, rows' `read_test`), and from /init on an install with `storage:` (256 MiB a pass, before anything is formatted; `rd.stormblock.readtest=off`), whose results the engine takes into the rows.

## [v24.25.0] — 2026-11-18

### Added
- #649: the `storage.storm.io/v1` Volume object carries `status.owner`, `consumer`, `inUse`, `attachments[]` and `kind`, with the labels `storm.io/kind` and `storm.io/owner-kind`; the object listing takes `?unowned=true` and `!key` / `key!=value` selectors. `owner` is accepted on every clone door, and `[owners] require_on_clone` (off) refuses an ownerless clone with `422`. `GET /api/v1/volumes/unowned` lists ownerless clones as findings.

### 2026-11-18 (#649)
- **feat:** #649 (owner: "Every pod and container must have traceablity"; forge1: 113 clones, every one `unclaimed`): the `storage.storm.io/v1` Volume object's `status` carries `owner`, `consumer`, `inUse`, `attachments[]` and `kind`, as the REST listing has since #115/#138. It has labels `storm.io/kind` and `storm.io/owner-kind`, and the object listing takes `?unowned=true` and `!key` / `key!=value` selectors. `owner` is accepted on every clone door (the template clone and claim and a `/v1` create took none), and `[owners] require_on_clone` (off by default, until the writers set owners) refuses an ownerless clone `422`. `GET /api/v1/volumes/unowned` lists ownerless clones as findings with size, parent and, where recorded, age and creator, and deletes none.

## [v24.24.0] — 2026-11-18

### Added
- #648: each drive's error and PI-check counters, sampled every minute beside its link: the error log pages (read, write, verify, non-medium), the last informational exception, grown defects, a SATA drive's SMART 5/197/198, and the kernel's sense lines for the drive (PI guard / app tag / ref tag checks the drive raised, the card's EEDP errors apart, medium, recovered and hardware errors). Rates, a level, rows' `errors`, health's `drive_errors`, `/metrics` `storm_drive_errors_total{kind}`, `storm_drive_defects{kind}`, `storm_drive_errors_level`.

### 2026-11-18 (#648)
- **feat:** #648 (owner: "keep track of pi rewrites? Ie bit rot"): each drive's error and PI-check counters, sampled every minute beside its link. Read: log pages 0x02/0x03/0x05 (corrected fast and delayed, rewrites/rereads, corrected, uncorrected) and 0x06 (only pages the drive lists), 0x2F's last exception, the grown defect count, a SATA drive's SMART 5/197/198, and the kernel's sense lines for the drive (PI guard / app tag / ref tag checks the drive raised, the card's EEDP errors told apart by ILLEGAL REQUEST, medium, recovered and hardware errors). Rates per minute, defects per day, a level (`ok|degraded|failing`, WARN on a change). Each card row's `errors`, health's `drive_errors`, `/metrics` `storm_drive_errors_total{kind}`, `storm_drive_defects{kind}`, `storm_drive_errors_level`.

## [v24.23.0] — 2026-11-18

### Added
- #646: the drive's own link rate (mode page 0x19/1). It is read every minute with the link (`drive_programmed_max`, `drive_hardware_max`) and said by the write test and the lay when the drive programs less than its hardware. `linkRate` and `hba linkrate` raise it with MODE SELECT (saved when savable) before the HBA phy is set and reset. The rate negotiated and a minute of both sides' counters are then said.

### 2026-11-18 (#646)
- **feat:** #646 (forge1 bay 3: a HITACHI with EMC firmware whose hardware does 12 Gbit, programmed to 6): the drive's own link rate. Mode page 0x19 subpage 1 is read every minute with the link. Each row's `link` and health's `drive_links` carry `drive_programmed_max` / `drive_hardware_max` (Mbit/s). A drive that programs less than its hardware is logged once, and the write test and the lay say `the drive programs 6 Gbit (hardware 12)`. `linkRate` and `hba linkrate --max N|hw` now raise the drive's programmed maximum first when it is lower: MODE SELECT, SP = 1 when savable, read back, a refusal with its sense. Then the HBA phy is set and reset, the rate negotiated is said (`bay 3 (0x…): negotiated 12 Gbit after the reset; drive programmed 12 (hardware 12); …`), and both sides' counters are watched for `--watch` seconds (60). The engine's kept policy does both sides at every start.

## [v24.22.0] — 2026-11-17

### Added
- #621: the runtime format: a drive (`…/hba/{sas}/format`) or a shelf (`…/enclosures/{id}/format`) formatted on the running node as jobs, followed, rescanned, write-tested, falling back when the firmware refuses writes, a NetApp shelf's canary first; progress in the rows, `/api/v1/storage/formats` and health. The rows carry the firmware revision and the format. Drive firmware download (`…/firmware`, `hba firmware`).

### 2026-11-17 (#621)
- **feat:** #621 (owner, 2026-11-15: "the new 'format' needs to be implemented in running system too. As we will need it for netapp shelves as well"): the runtime format. `POST /api/v1/storage/hba/{sas}/format` (one drive) and `POST /api/v1/storage/enclosures/{id}/format` (a shelf) run format jobs on the running node. Each drive is skipped when already at the format, otherwise formatted (FORMAT UNIT IMMED through sg or the card), followed (percent, ETA, elapsed in the row's `format_job`, `GET /api/v1/storage/formats`, health's `formats`), rescanned until Linux has it (hotplug offers it), and write-tested. It falls back to 4096 without PI (or as asked) when its firmware refuses writes. A NetApp-firmware shelf has a canary drive first. Drives with an open slab are refused. `action: format` runs the same job.
- **feat:** #621: the card's rows carry `vendor`, `product`, `revision`, `block_size`, `pi_type` (read each minute) and `offered` (`format` for a NOT READY or wrong-format drive).
- **feat:** #621: drive firmware: `POST /api/v1/storage/hba/{sas}/firmware` and `stormblock hba firmware`, WRITE BUFFER download microcode (0x0e + activate, or 0x07) in chunks, the revision read before and after, refused on a drive in use.

## [v24.21.0] — 2026-11-17

### Added
- #629: the diagnostic boot. `mode: diagnostic` in the install-config boots the claimed image over NVMe/TCP as a full node and touches no local drive (no layout, no node-data set, no flow-over, no reboot to local); the install ticket is set aside; health's `mode`, the screen's `STORMCOS  DIAGNOSTIC`, the engine refuses a flow-over.

### 2026-11-17 (#629)
- **feat:** #629 (owner, 2026-11-16: "boot just on nvme over tcp but not do flow over ... A install config could select that"): the diagnostic boot. A top-level `mode: diagnostic` in the install-config boots the claimed image as a full node and touches no local drive: no layout, no node-data set served, no flow-over, no reboot to local. `/init` reads it from the media's install-config before the drives are looked at, else from forge's at the claim, where an already-served node-data set is let go. The claim is made whatever the local disk holds, and wins over an override `local` and the install ticket. The ticket is set aside (`install.json.diagnostic`); `storage:`, `system_drive` and the wipe word are not acted on. An unknown `mode` is taken as diagnostic. The node gets `/run/stormblock/mode`: health's `mode`, the screen's `STORMCOS  DIAGNOSTIC`, and the engine refuses a flow-over (`crate::boot_mode`).

## [v24.20.0] — 2026-11-17

### Added
- #642: every drive on a card has its SAS link sampled every minute on both sides: the drive's log page 0x18 and the HBA phy facing it. Each sample carries rates per minute and a level (`ok`, `degraded`, `failing`; a change logged at WARN). It is in `/api/v1/storage/hba` rows, health's `drive_links` and `/metrics` (`storm_drive_link_*`). The write test and the lay say what moved on the link. The link-rate policy: `storage.drives[].linkRate` and `stormblock hba linkrate`.

### 2026-11-17 (#642)
- **feat:** #642 (owner, on forge1 bay 3: "We need to monitor the sas metrics on the sas buss", "alarms when something is not normal, instead of when writes fail"): every drive on a card has its SAS link sampled every minute on both sides. The drive's side is log page 0x18 through sg or the card; the host's is the HBA phy facing it, `/sys/class/sas_phy`. Each sample carries the rate per minute (saturated or reset counters give none) and a level: `settling`, `ok`, `degraded` (anything moving), `failing` (loss of sync or phy resets moving two samples running). A change of level is logged at WARN. It is in `GET /api/v1/storage/hba` (each row's `link`) and on `/metrics`: `storm_drive_link_{invalid_dwords,disparity_errors,loss_of_sync,phy_resets}_total` and `storm_drive_link_rate_mbps` by node, drive, bay, shelf, side and phy, plus `storm_drive_link_level`.
- **feat:** #642: the write test (`hba write-test`, #627) reads the link before and after on both sides and says what moved (`link (the drive's side): phy 0 at 12000 Mbit/s: loss of sync +300 during the test`); a drive the lay could not lay (#625) has the same for the lay in its block.
- **feat:** #642: health (`GET /api/v1/health`, open) carries `drive_links`: each drive's SAS address, link level, since when, the drive side's loss-of-sync rate and its rate in Mbit/s, so the alarm reads without a token.
- **feat:** #642: the link-rate policy. `linkRate` on a `storage.drives` entry (1.5, 3, 6, 12, 22.5) and `stormblock hba linkrate (--dev|--sas) --max 6|hw` hold the HBA phy facing a drive at a rate (`maximum_linkrate` + `link_reset`). `/init` sets it before the format and the lay; the engine keeps it in its data directory and applies it at every start.

### 2026-11-17 (#636)
- **feat:** #636 (owner, on forge1's NetApp X378 against the Sun HGSTs: "lets get the mode pages. and any way to parse vpd pages"): a drive's details (`stormblock hba details`, `GET /api/v1/storage/hba/{sas}/details`) carry `vpd`, every VPD page the drive lists in 0x00, each read whole as `hex`. The standard pages are said (0x86's GRD_CHK/APP_CHK/REF_CHK and ACTIVATE_MICROCODE among them); vendor pages (0xC0 and up: Sun 0xC0/0xC1, NetApp 0xD1–0xD3) are raw with their printable strings and never interpreted. The mode pages carry their changeable values beside the current ones, and the control page names QERR too.
- **feat:** #636: `stormblock hba pages [--compare] [--json] <sas>…` shows those pages for several drives side by side: one line for a page the same on every drive, each drive's bytes for one that differs, the differing bytes bracketed. The Drive object's `status.pages` and a `details` DriveOperation are stormdrive's (filed), the console's drive page stormconsole's (filed).

### 2026-11-17 (#637)
- **feat:** #637 (stormbootx#220: the boot panel and the screen from "one shared spec, both build from, so they never drift"): `crates/screen-spec` (`stormblock-screen-spec`), a `no_std`, `core`-only crate with no allocator. It holds the palette (colours and what each state is drawn in), the typeface (Antonio Bold by bytes, its pin, sha256, licence and sizes), the 1920 × 1080 grid and its scale rule, the frame the screen draws first (`frame::draw`), and the shapes and text over a plain `&mut [u32]` with a stride and a pixel format (`Xrgb8888`: DRM and the GOP's BGRx; `Xbgr8888`: the GOP's RGBx). It builds for `x86_64-unknown-uefi`. `stormblock screen` draws through it: `src/screen` keeps no palette, font, grid or shape of its own, and the font moved to `crates/screen-spec/fonts`.
- **change:** #637: no flash when the screen takes the display. Its first frame is drawn into the dumb buffer before `SETCRTC`, and fbcon's cursor blink is turned off.
- **build:** #637: `ab_glyph` comes in through the spec with `default-features = false, features = ["libm"]` (adds `core_maths`); stormblock has no direct `ab_glyph` dependency.

### 2026-11-17 (#638)
- **feat:** #638 (stormpump#237: "an enterprise boot screen", "all the steps"): the boot screen follows switch_root on every boot. `/init` sends it SIGUSR1 before the mounts move. It holds `/sysroot`, says so (`screen.follow`), keeps its last frame up through the moves and the switch, then `fchdir` + `chroot` into the node's root (`screen: following the node's root after switch_root`). There it draws stormpump's steps from `/run/stormpump/boot-progress.events` after the initramfs's own (two rows), a services line (ready, started, failed with words), and the end: NODE READY with stormpump's console address, or NODE NOT READY in red with its words. stormpump ends it with SIGTERM at Ready; without stormpump's file it gives the display back 120 s after the switch, never later than 900 s. A screen that does not answer the hand-over is stopped as before.
- **change:** #638: the screen is on tty7 and its log (F2) on tty8, clear of the node's gettys on tty1–tty4.
- **fix:** #616: the `switch_root` stage is written before `/run` moves into the node's root; it was written after and lost.
- **test:** #638: `ci-screen-handover-verify.sh` (QEMU: the hand-over as `/init` does it, then stormpump-style events in the new root; the READY panel read back from the display); `tests/initramfs-screen-start.sh` covers `screen_switch_root`.

### 2026-11-17 (#618, #635)
- **fix:** #618 (pvetest3 12.91: the screen started, and its `screen: drawing on …` line never reached the console, so the shipped proof failed): `/init` echoed the first line of `screen.log`, which is the binary's start-up line (`StormBlock starting, config: …`). It now waits up to 3 s for the screen's own `screen:` line and echoes that. The same for the power button's `power button:` line (#635). `tests/initramfs-screen-start.sh` covers both.

### 2026-11-17 (#616, #625)
- **fix:** #616 (seen on forge1 12.91's install page): the install's record took every `*.log` under `storage-format/` for a drive's, so the lay's own `lay.log` and `raid-create.log` were drive rows on the page and the screen (#618). Only a drive's log counts now: a kernel disk name or a card-only drive's SAS address.
- **docs:** #625: closed by hand with its evidence (forge1 12.90's NOT LAID block, pvetest3 12.91's loglevel line); the shipped proof kept being checked on installs older than the fix (stormcentral#1443).

### 2026-11-17 (#616)
- **docs:** #616: the kept install record seen on pvetest3 12.91 after its reboot (state booted, every step done); shipped. Work plan.

### 2026-11-17 (#625)
- **docs:** #625: seen on forge1 12.90 (the NOT LAID block and its `so:` line, the install going on with three legs) and on pvetest3 12.91 (the loglevel line on a passed install); shipped again. Work plan.

### 2026-11-16 (#635)
- **fix:** #635 (forge1 cut hard seven times on 2026-11-16: every failed install sat at the rescue shell, the BMC's soft off was ignored, and stormcentral cut the power 120 s later): `stormblock power-button` watches the kernel's "Power Button" input device (the ACPI button: a BMC's soft off, a person's press). On a press it says so on the console, names a format a power-off would cut short, stops the storage engine and the screen (SIGTERM, up to 20 s), syncs and powers off. `/init` starts it early, through every phase and the rescue shell, says its first line on the console, and stops it at switch_root, where the node's init takes the button.
- **test:** #635: `ci-powerbutton-verify.sh` boots the build host's kernel in QEMU, presses the ACPI button with `system_powerdown`, and requires the press said, the engine stopped and the guest powered off. `ci-kernel-initramfs.sh` lists `acpi/button`, `input/evdev` and `simpledrm` (#618) too.

### 2026-11-16 (#620)
- **fix:** #620 (forge1 12.87: three drives formatted through the card for 850 min, then `FATAL: formatted through the card and still no SCSI device` 9 s later, the formats thrown away to a shell): after a card format the install waits for Linux for as long as the card lists the drive. Every 10 s each drive is asked through the card (`stormblock hba ready --sas … --kick`: TEST UNIT READY, START UNIT when it asks for one, READ CAPACITY 16) and Linux is asked to find it (its host scanned, its phy's link reset). A line a minute goes on the console and a `formatting` beat to the install record. After 10 min a drive still without a Linux device is said with the card's rows, the kernel's lines and the way out (power-cycle: the formats are kept, #614), and the install goes on waiting. It never drops a finished format to a shell.
- **feat:** #620: `stormblock hba ready --sas … [--kick]`: one round of bringing a formatted drive back, one line. Exit 0: Linux has it; 2: ready on the card, no Linux device; 3: not ready; 1: not listed. `mpt::link_reset_for`.

### 2026-11-16 (#595)
- **docs:** #595: verified on forge1's consoles (three NOT READY drives formatted through the card; all four at 4096 + PI type1) and health (24.13.2: pi_type 1); shipped with a proof read from forge1. Work plan.

### 2026-11-16 (#618)
- **feat:** #618 (owner: "a install screen/graphical ... showing progress. Not a log. Log can be another function key away. Make it look professional"; "an enterprise boot screen (As in trek)"): `stormblock screen` draws the install's record (#616, the same as the web page) full-screen on the machine's display through DRM (simpledrm over the firmware's framebuffer, a hand-rolled KMS modeset with a dumb buffer). The look is our own design in that spirit: elbow frames, pill bars, condensed capitals (Antonio Bold, OFL, bundled and pinned), large readouts. It shows a header (node, address, model and service tag, release, the big percent and ETA), one row per drive (slot, model, size, seen by, state pill, bar, percent, elapsed, ETA), the steps ticking, the health strip, and a red failure or blue finished panel. F2 shows `/init`'s log on tty2 and F1 brings the screen back; keys are read raw, so none reaches a shell. `/init` starts it on every boot and says its first line on the console. On an install boot it goes on past switch_root; on any other it gives the display back there. Headless: nothing drawn. `rd.stormblock.screen=off`. docs/screen.md.
- **build:** #618: `ab_glyph` 0.2.32 (with `ab_glyph_rasterizer`, `owned_ttf_parser`, `ttf-parser`; Apache-2.0) for the glyphs.
- **test:** #618: `ci-screen-verify.sh` boots the build host's kernel in QEMU with a linear framebuffer, runs the screen over a sample install, and reads the display back with `screendump`: the frame drawn, F2 the log, F1 the screen again.

### 2026-11-16 (#625, waiting on an install)
- **docs:** #625: the second reopen re-checked an install that predates the fix (stormcentral#1443); the item waits for an install carrying ba5b8bda. Work plan.

### 2026-11-16 (#616, the record after a reboot)
- **fix:** #616 (pvetest2 12.90: `GET /api/v1/install/progress` said `flow-over running` an hour after its install passed): every boot's `/init` writes `starting` and `flow-over running` into `/run`, a tmpfs, so an ordinary boot after an install started a fresh record that never ends, and the install's own `laid` and `booted` were lost with the reboot. The node's engine now settles the record after restoring its state. On an install boot (the install ticket is there) `/init`'s events are kept in `<data-dir>/install-progress.kept`, which the state volume captures. On any other boot the kept record is put back over that boot's own lines. Every event the engine appends is kept too. A running node's record is the last install's: `laid`, then `booted`.

### 2026-11-16 (#625, the loglevel on every install)
- **fix:** #625 (ask 3: the kernel's messages on the console "during the install"): the console loglevel is raised to 7 on every install boot, one that `storage:` lays or one an install ticket asks for (a single drive, laid later by boot-local), and put back just before switch_root rather than after the `storage:` lay. The line is `install: console loglevel 7 (was N): the kernel's messages, SCSI sense included, on the console until switch_root (#625)`. An ordinary boot is untouched.

### 2026-11-16 (#625, a drive that left the link)
- **fix:** #625 (forge1's second attempt: the X378 left the SAS link on its first write and the kernel removed `/dev/sda` mid-lay): the lay's failure block reads each drive's SAS address before the lay. When the kernel has removed the drive, the first line says so: `so: the drive left the SAS link on the write: the kernel removed /dev/sda (SAS 0x…)`. It gives the card's own row for the drive (slot, link, state, present, Linux device, or not listed), asks the drive through the card by address when it has no Linux device, and matches the kernel's lines by the SAS address too (mpt3sas's `removing handle(…), sas_addr(…)` never names the disk). Before, it said only "SG_IO cannot be sent to it".
- **docs:** #625: the shipped proof failed on pvetest2, which has no `storage:` section; pvetest3's 12.89 install console has the line (`storage: console loglevel 7: the kernel's messages, SCSI sense included, on the console (#625)`).

### 2026-11-16 (#573, the proof)
- **docs:** #573: the shipped proof failed on pvetest2, which has no `storage:` layout; the change is seen on pvetest3 (24.13.1); shipped again with the proof on pvetest3. Work plan.

### 2026-11-16 (#627)
- **feat:** #627 (owner: NetApp shelves' format policy, answered on forge1 bay 3, a NETAPP X378 NA02 at 4096 + PI type 1 that drops its link on its first write): the write-test matrix. `POST /api/v1/storage/hba/{sas}/write-test` (admin, `confirm` = the SAS address; `GET` the last run) and `stormblock hba write-test --sas … --confirm …` write one block at LBA 0 and one at the last LBA with WRPROTECT 0, then WRPROTECT 1 (host PI: T10-DIF guard, reference tag = LBA). Each is read back with RDPROTECT 0 and 1, then TEST UNIT READY and the card's link state. Mode pages 0x03/0x08/0x0A/0x19/0x1A/0x1C and log pages 0x0E/0x15 are read before and after. The run stops when the drive no longer answers. Every line is logged at WARN. A drive with an open slab is refused.
- **feat:** #627: `hba details` (and `GET …/hba/{sas}/details`) carry `mode_pages`: each page raw and what its bits say (caching WCE/RCD, control DPICZ/D_SENSE/QAM/SWP/ATO/TAS, power-condition timers, informational exceptions), so two drives compare page by page.

### 2026-11-16 (#630, after v24.13.2)
- **docs:** #630: work plan - the initramfs for 7.3.3-300.fc45 built (blob-09670e541656a442), closed.

### 2026-11-16 (#630)
- **fix:** #630 (kernel 7.3.3-200.fc44 -> 7.3.3-300.fc45): the initramfs checks its boot path by name on x86_64 too, not only on aarch64 (#514): `nvme`, `nvme-tcp` (the claim) and `ublk_drv` (the root) must be in the image or built into the kernel, or the build fails naming them; aarch64 adds `r8169`. A kernel move that drops or renames one fails the image, not the node's boot. The build says `boot path: … in the image or built in`.
- **feat:** #630: `ci-kernel-initramfs.sh <NVR>` builds this repo's initramfs for a Fedora kernel the build host does not run, from Fedora's own packages (dnf, else Koji), each checked against that release's key, with `depmod` run on the unpacked tree; it lists the boot path's modules (ublk_drv, nvme-tcp, nvme, sd_mod, mpt3sas, virtio) as module, built in or ABSENT. `sc-build 'bash ci-kernel-initramfs.sh 7.3.3-300.fc45'`.

### 2026-11-16 (#628, after v24.13.1)
- **docs:** #628/#613: work plan - v24.13.1 staged; the negative control (connections made in the caller's runtime) failed the new test with forge1's own error.

### 2026-11-16 (#628, #613)
- **fix:** #628, #613 (forge1 12.86 and 12.87: at boot-local's stop, reads on the appliance's clone failed with "A Tokio 1.x context was found, but it is being shutdown", a slab was marked failed for a volume, the volume records were not written; 12.86's stormcert then died by SIGBUS on EIO): NVMe/TCP and iSCSI connections are made on one initiator runtime of their own that is never dropped (`drive::io_runtime`). Before, a connection was made lazily in the runtime of whichever ublk export's request found none, shared by all 81 exports, and died with that export's runtime when the exports stopped one by one: every other export's in-flight reads and the records' flush after it failed through it.
- **fix:** #628: an I/O that fails because this process's runtime is stopping is no leg failure (`DriveError::is_runtime_shutdown`): no slab marked failed for a volume, no media failure, no NVMe/TCP path marked down.
- **fix:** #628: a stop whose volume records were not written is a FATAL, said in words on the console: `FATAL: boot-local stop: DURABILITY: the volume records were NOT written on the way down (…)`, and boot-local exits non-zero; adopt-ublk's stop says the same line.

### 2026-11-16 (#573)
- **feat:** #573 step 8 (stormcentral#1318: "every drive, by serial and bay; the format used"): the storage layout report (`GET /api/v1/storage/layout`, health's `storage_layout`) gives each drive its `serial`, `wwid`, `controller`, `bay` (the enclosure slot, else the mpt card's slot, `bay_from`) and `pi_type` (sd's `protection_type`; `integrity` is the kernel's DIX profile, `none` on forge1's HBA330 for PI type 1 drives). After a reboot it still says what the install did: the install's report is kept in system-data (`config/storage-layout.install.json`), put back on every boot, and the engine fills each drive's `format`/`protection`/`method` from it by WWID (`format_from: install`), with `asked` and `regions`. `/init`'s report carries each drive's WWID.

### 2026-11-16 (after v24.12.1)
- **docs:** #625: work plan - v24.12.1 staged and shipped with its console proof; stormcentral#1439 filed for test machines' `on_drive_failure: continue`.

### 2026-11-16 (#625, after v24.12.0)
- **fix:** #625: the console loglevel line is said on every install `storage:` lays, with the level found: `storage: console loglevel 7 (was 4): the kernel's messages, SCSI sense included, on the console until the drives are laid`, or `console loglevel 7: …` when it was already there, or `not raised` when /proc refused. v24.12.0 said it only when it raised the level.

### 2026-11-16 (#625)
- **fix:** #625 (forge1 12.87: sdb, a NetApp X378 at 4096 + PI type 1, took no write at LBA 0 for 63 s and the whole install dropped to a shell, three laid drives with it, no sense on the console): `image storage-lay` lays every drive it can and explains each one it cannot, in one block on the console. The block holds TEST UNIT READY, REQUEST SENSE, the WP bit, READ CAPACITY 16's PI, and a READ(16) and WRITE(16) at LBA 0 with no PI sent, all through SG_IO on the drive's node. It also holds the drive's error counters, grown defects and SMART, the last `/dev/kmsg` lines about it, and a `so:` line reading the sense (a corrupt format, a format running, write protect, a PI tag check, a medium error, or the path when the plain write goes through). It prints `STORAGE_LAID`, `STORAGE_LAY_FAILED` and `STORAGE_LAY_WHY`, and fails only when no drive was laid.
- **feat:** #625: `storage.on_drive_failure: stop|continue` in the install-config (`STORAGE_ON_DRIVE_FAILURE`). `stop` is the default: the install ends with the drive's `so:` line, naming the drives laid and the setting. `continue` goes on without the drive while the plan holds: its leg is dropped (one must be left), a spare takes its place, and the set stays at its parity. A failed drive is `failed` in the install record (#616).
- **feat:** #625: the console loglevel is 7 while `storage:` formats and lays drives, so the kernel's SCSI sense lines reach the serial console; it is put back after the lay.

### 2026-11-16 (after v24.11.0)
- **docs:** #616/#620: work plan - v24.11.0 staged; #616 shipped with its `get:` proof, #620 waits on forge1's console.

### 2026-11-16
- **fix:** #620: the card path's minute line is the sg path's own wording, named by SAS address: `0x…: formatting (full) 1.2%, about 12h 40m left, 9m so far` (no `through the card` in it; the start and end lines still say so). One shape for both paths, for stormcentral's detector (stormcentral#1432) and the install record (#616).
- **feat:** #616 (owner: "a web page with status, instead of primitive logging", "on host"): the install's page and progress record, served by the host itself. `/init` runs `stormblock install-status` on :9090 from the command line's parse until switch_root; the node's engine serves the same after (`GET /`, `/install`, `GET /api/v1/install/progress`, open, GET only). The record is built on each read from what `/init` writes: the inventory and the card's rows, each drive's format lines (percent, ETA, time so far, sg and card paths alike), the layout, the console's last lines, and the steps and stages `/init` and the engine append to `install-progress.events` (inventory, format, lay, set, system legs, flow-over, laid, booted; a rescue shell is `failed` with its FATAL/STOP line). The page shows one tile per drive with its bar, the steps, the card's raw rows, the stages and the console, in stormconsole's palette. `rd.stormblock.status=off|<addr:port>`. docs/install-progress.md.
- **docs:** #609: closed, seen on pvetest3 12.87: an appliance-asked install with `storage:` and no wipe word STOPs before any write, with no format (forge1 12.86 formatted); the over-eager STOP is #615.
- **docs:** #611: closed, verified on forge1 12.87's console (the card lists 4 drives with slots, INQUIRY and TUR through the card; three formatting through it); v24.10.2 staged.

### 2026-11-15
- **fix:** #611 (forge1 12.87): the inventory's controller line gives the card's count beside the kernel's when they differ, `mpt3sas, 4 drive(s) on the card, 1 with a Linux device`, not `1 drive(s)` over the card's four rows. The card's rows themselves were on forge1's console under the controller (SAS address, enclosure/slot, type, state, sd/sg or no target, INQUIRY and TEST UNIT READY through the card).
- **docs:** #595: work plan - v24.10.1 staged (the card path's progress); the pvetest3 proof failure explained (its storage: asks 512, no PI); stormcentral#1432 filed for the console detector.
- **fix:** #595/#611 (forge1 12.87, owner: "No way to monitor progress"): a format through the card reports as the sg path does. `stormblock hba act --wait` prints one line a minute in the sg path's wording, `0x…: formatting (full) 1.2% through the card, about 12h 40m left, 9m so far`, and ends with `formatted (full) through the card in …`. /init echoes each line as it comes, not one every 600 s, with the SAS address once. The minute beat runs over the card's drives too: the `FORMAT: N min so far` line, local-disk.json in `formatting`, and `install-report --stage formatting`, the install record stormcentral holds the stage by. The card's rows go on the console before the format. A progress read the card does not answer is said and asked again; 5 min of nothing but errors fails it, quoted. A failed card format names its sense in the FATAL.
- **docs:** #614: work plan - v24.10.0 staged, shipped with its console proof; the value forms posted on stormcentral#1428.
- **feat:** #614 (owner: "skip the format on drives already at 4096 + PI"): a drive the kernel already reads at the asked block size and PI (READ CAPACITY 16: `logical_block_size` and `protection_type`) gets no FORMAT UNIT. The console says `sda: already 4096 + PI type1 (READ CAPACITY 16), not formatted again`. It is still laid afresh with the rest (under the wipe word, or on a fresh install), read back with its `FORMATTED:` line and recorded as `already` in the layout report. Every drive at any other format (512, no PI, another type, NOT READY) is formatted as #595 says. This saves forge1's 10 TB sda a second 14 h format. A run where every drive is at the format needs no stormdrive.
- **feat:** #614: a wipe word for one install. `storage.wipe` in the install-config (`all` or `true`, or `{by: …, why: …}`) is `STORAGE_FORCE` for that install's `storage:` block, as `rd.stormblock.assimilate=force` is. Every drive taken is formatted and laid whatever it holds. The plan takes drives that carry something under `drives: all`, and runs again with the drives that have no readable format even while this node's set is served. The console says where the word came from and names each drive's loss (`storage: wipe asked by the install-config (…): /dev/sda(stormblock slabs) formatted …`). Without it, a keep-data reinstall still STOPs (#609); `assimilate=off`, recovery and a boot that is no install (#598) are unchanged. The STOP texts now name the word. After #609, the release's command line was the only go-ahead left, so nothing could ask forge1's four-drive install to format its own sda.
- **docs:** #573: work plan - the layout verified on pvetest3 12.86 (4 legs, set optimal 3+1, `state: ok`); forge1 waits behind #595 (its inventory saw one drive of four).
- **docs:** #611: work plan - v24.9.0 staged, shipped with its console proof; the rest of the owner's list filed as #612.
- **feat:** #611: a drive's own low-level answers and actions, through its sg node or the mpt card's pass-through (`src/drive/scsi.rs`). The answers are INQUIRY, VPD 0x00/0x80/0x83/0xB0/0xB1/0xB2, READ CAPACITY 16, REQUEST SENSE progress, LOG SENSE 0x0D/0x2F/0x10/0x0E/0x02/0x03/0x06, READ DEFECT DATA 12 and MODE SENSE 0x08. The actions are spin up/down, self-test, and FORMAT UNIT to 4096/512 + PI (MODE SELECT with the drive's own descriptor, FMTDATA + IMMED + FMTPINFO). On the command line: `stormblock hba json|details|act`.
- **feat:** #611: the engine keeps the card's rows for the node's life (`src/mgmt/hba.rs`). They are read again every 30 s and on every drive event, matched to Linux again, and each change is logged. API: `GET /api/v1/storage/hba`, `GET /api/v1/storage/hba/{sas}/details` (cached, `?fresh=1`), and `POST /api/v1/storage/hba/{sas}/action` (admin; a format needs `confirm`, is followed to its end, and then the kernel looks again).
- **feat:** #611: at install, the card's rows go into `local-disk.json` as `card_rows`. A drive the card lists with no SCSI device is formatted through the card (with `drives: all`), the kernel is asked to look again, and the plan runs again in the same boot. After a format, a disk that kept 0 bytes is deleted and its host scanned.
- **docs:** #595, #611: work plan - v24.8.0 staged, #595 shipped with its console proof, #611's remaining parts listed.
- **fix:** #611 (owner: after a FORMAT UNIT, Linux must find the drive without a reboot): each formatted drive is read again by the kernel in the same boot. A disk it has is rescanned, a SCSI device sd made no disk of is bound to sd, and with no SCSI device every SCSI host is scanned. This happens at once and every 10 s while it is found again by WWID, now for up to 60 s (was 30).
- **feat:** #611, #595 (owner: "use a direct api the the sas card"): the storage inventory reads the mpt card's own pages first. `stormblock hba view|pending|count` (`src/drive/mpt.rs`) sends MPI2 config requests through `/dev/mpt3ctl` (`MPT3COMMAND`; `mpt2ctl` for SAS2): SAS IO Unit Page 0 (phys, links, attached handles), SAS Device Page 0 by handle (SAS address, enclosure and slot, type, access status), Enclosure Page 0. Each drive is matched to Linux by SAS address as `ready`, `not ready` or `no target`, and a no-target drive is asked INQUIRY and TEST UNIT READY through the card's SCSI pass-through. `/init` prints the card's lines under its controller, waits and rescans for the card's no-target drives, and WARNs when the card lists more drives than the inventory has.
- **fix:** #595 (owner: "It will not appear, at the linux level, because the drives are not ready!"): the storage inventory asks each SAS/RAID host to scan again (the user scan) at once and every `STORM_STORAGE_RESCAN` (10 s) while a drive is pending, gives a linked host phy with no device one link reset, and waits `STORM_STORAGE_PENDING_WAIT` 90 s (was 60) for a not-ready disk to spin up. The writes run in the background.
- **docs:** #595: work plan - v24.7.4 staged.
- **fix:** #595 (reopened): the storage inventory shows each SAS HBA's own view. forge1's 12.86 install inventoried one drive of four, and the console could not say whether the HBA saw the other three. Under each SAS/RAID controller `/init` now lists every SAS phy with its negotiated link, the port it is in and what the SAS layer added there (end device and SAS address, SCSI device, sd disk or sg node; or an expander), the phys with no link by state, and the driver's own kernel lines about its devices (added, refused, blocked, removed). A host phy with a link and no device is waited for like a drive still coming up (`STORM_STORAGE_PENDING_WAIT`) and named in the WARNING if it never comes. The settle wait is said whether or not anything moved.
- **docs:** #609: work plan - v24.7.3 staged, shipped with its console proof.
- **fix:** #609: an install the appliance asks for is no wipe word for `storage:`. The install ticket sets `ASSIMILATE=force` ("take this drive", #148), and the storage layout block took it for `rd.stormblock.assimilate=force` before the install was turned into a keep-data reinstall (#311): on forge1 12.86 `/init` said "its data half is kept, every volume on it adopted", then ran a full FORMAT UNIT over the 10 TB drive holding it. `STORAGE_FORCE` now comes only from the command line (`ASSIMILATE_ASKED`), so a keep-data reinstall over a drive carrying this node's slabs in another layout stops before anything is written, naming the drive, as docs/storage-layout.md says.

### 2026-11-14
- **docs:** #607: work plan - v24.7.2 staged, shipped with its console proof.
- **fix:** #607: `adopt-ublk` takes a data slab on the node-data set. Its preflight refused any slab on a ublk device (`slab /dev/ublkb65535 is on ublk device ublkb65535 … would hang the handover`), so on a node laid by `storage:` with a set (pvetest3, 12.85) the node's stormblock exited 1 at every restart and the install never reported. The set is stormraid's, served through the engine's stand-down. A ublk device is now refused only when it is one this handover stands down, has no live server, or is served by the incumbent or this process; one another live process serves is read, and the console names its server. A stack over several ublk devices is judged by every one.
- **fix:** #605: the node-data set is served at `/dev/ublkb65535`, not `/dev/ublkb64`. boot-local numbers the release's volumes 0, 1, 2, … in the order `/init` mounts them, so 12.84's 81 volumes reached 64 and stormcluster's export collided with the set: the data half was unusable, writes failed with ENOSPC, and the install never reported (pvetest3). Both places in `/init` that set the default changed: the lay and the plain-boot serve. boot-local now refuses to start when an id it would create is already live, naming the device (`ublk id(s) already in use by another device: /dev/ublkbN (volume)`).
- **docs:** #603: C2NR0Q2's local disk has never booted a pallet. Every boot that worked, the 12.74 install's "local boot" included, came from the network clone. Both boots with only the local disk (2026-10-03, stormuefi 0.6.0; 2026-11-14, 0.12.5) fail the kernel member's firmware read the same way. The cause is stormuefi's single ~19 MB `ReadBlocks` on the PERC disk (stormuefi#76), not the hard-offs and not stormblock's pallet writer. The install stage that should have caught it is stormcentral#1407. Work plan.
- **feat:** #593: drives that arrive after the inventory. The kernel's uevents are read directly (`src/drive/uevent.rs`, no udev); `stormblock hotplug watch` gives one line per whole drive added or removed with its serial, WWID, controller and bay. `/init` runs it from the storage inventory to switch_root, says each on the console, and just before the lay plans again over the drives that arrived: a drive the new plan takes is formatted and laid with the rest, one it cannot take is said with why and left to the running node; the install's report carries `arrived` and `not_laid`. The running engine watches the same events, logs every add and remove at WARN, and on a node laid by `storage:` offers a blank or not-ready drive outside the layout as a `replacement` (the set misses a member), `spare` or `system_leg`, in `GET /api/v1/storage/layout` and health's `storage_layout` (`candidates`, `drive_events`, `drives_watched`). Nothing is formatted or joined by itself.
- **feat:** #587: the open `GET /api/v1/health` carries `metadata`: `{"ok", "stale", "short"}`, whether the volume record is kept, by the same rule as the token-guarded `/api/v1/slabs/durability` (one function for both; a stale slab is named and not counted against `ok`). Read without waiting on the volume manager, else the last reading. stormcentral's ship proof read `/slabs/durability` with no token and got 401.
- **docs:** #212 closed: pvetest1 and pvetest2 on 24.5.0 (114e44c) answer `"allow_any_host":false` on `/serve/v1/health`, with no #212 WARN in their install consoles; shipped with that proof. Work plan.
- **fix:** #598: a node laid by `storage:` reboots. On pvetest3 (one drive, no set) the power-cut reboot did not find the data half on the plain `stormblock-raid` region ("carries no stormraid superblock - left out", then "missing 21 mounted volumes"), booted from the appliance, and applied `storage: drives: all` again, refusing its own drive (diskless FATAL, shell). Now `storage serve` names a plain region that carries a data slab to `slab partner` (`--also`, as it does the set) and to the boot's layout report, and `storage:` is applied only on an install (the appliance's install ticket, the probe's install-over, or the boot media's own install-config); any other boot says so and boots as laid. On an install a drive of the served set or with this node's plain data region carries nothing to refuse.
- **fix:** #597: `storage: drives: all` takes every drive the inventory lists: `/init` gave the engine's plan only `sd*` and `nvme*` disks, so pvetest3's three virtio disks (vda, vdb, vdc) were left out without a word and the install laid sda alone, with no mirror and no set. Every whole disk now reaches the plan (`storage_disks`; not loop, ram, ublk, nbd, dm, md, optical), a virtio disk's serial is read from `/sys/block/vdX/serial`, and the plan names each drive it leaves out under `all` with why (USB, removable, 0 bytes, external, carries something). The plan's stderr (the engine's log lines) is no longer eval'd with its output (`/init: eval: … not found`), and a format line names its drive once (`sda: formatted …`, not `sda: sda: …`).

### 2026-11-13
- **fix:** #595: an install with `storage:` formats **every** drive it takes to the asked block size **with PI** (forge1: 4096 + PI type 1), the boot drive included, never skipped as "already there". `auto` is the fast format, else a full FORMAT UNIT to the same format; the type1 → none fallback is gone: a refusal fails the install with the drive's sense (recorded in its `.fmt` and the install result). After each format the kernel must read the drive at that block size with that P_TYPE (`FORMATTED: … PROT_EN=1 P_TYPE 1`), else FATAL. Drives with no readable format (NOT READY / medium format corrupted, no block device or 0 bytes; forge1's three SAS drives) are listed by the inventory with their WWID (`"ready": false`), taken by the plan (`ready=0`, `STORAGE_UNREADY`), formatted through `/dev/sgN` before the install decides, found again by WWID and planned again with their sizes; `sg` is loaded in the initramfs. A node whose set is served leaves them alone with a WARNING.
- **fix:** #592: the initramfs storage inventory waits for every drive of a SAS HBA, not the first: a SAS/RAID controller's drive count must hold still for `STORM_STORAGE_SETTLE` (5 s) within `STORM_STORAGE_WAIT` (30 s), and a drive the SAS layer already found (an end device with no SCSI target, or a SCSI disk with no block device: still spinning up) is waited for up to `STORM_STORAGE_PENDING_WAIT` (60 s). The console says `storage: 1 -> 4 drives on <pci> after Ns`, and a found drive that never became a disk is a WARNING. forge1 (R6415, HBA330, 4 SAS drives) saw 1 of 4 and its install laid one drive. No wait on a machine with no SAS/RAID controller.
- **feat:** #573: a keep-data reinstall keeps the layout it finds: when the served node-data set is exactly the drives `storage:` takes, each at the asked block size, nothing is formatted or laid (`KEEP:`) and the report says `from: reinstall`; a drive outside the set, a member not taken or another block size stops naming what differs, unless the wipe word is given.
- **feat:** #573: the layout reported (STORAGE-LAYOUT step 8). `/init` writes `/run/stormblock/storage-layout.json` on the install (each drive's format, what was asked, the regions) and on every boot that serves the node-data set: drives, system legs, the set's state (`optimal`, `degraded` with the missing slot, `not-served`), parity, members. It is kept in the boot record (`storage_layout`). The engine serves it at `GET /api/v1/storage/layout` and in health as `storage_layout`, with each drive's live block size and PI, the legs present and missing, and `state` `ok`/`degraded`.
- **fix:** #591: the flow-over round-trip test names its `leg_disks`.
- **feat:** #573: every system leg boots the node: after the first leg's local boot, each other leg gets its ESP and boot pallets from it (`lay_leg_boots`), on the install and again at each start (a replaced leg gets them back); the handover's flow-over names the leg drives (`leg_disks`). A leg that does not take them is a WARNING; the others go on.
- **feat:** #573: the system half mirrored on every system leg. `boot-local --system-leg DEV` (repeatable) opens another leg's system slabs beside the system half's (refused, said and left alone, unless every slab on the drive is a system slab), keeps them out of the flow-over's quarantine and records them in the handover record (`system_legs`). After the flow-over, and at each start of a node whose record names legs, every system-role volume is set `mirror:N` at `drive` and resynced (`pair::legs_up_unlocked`); a leg missing says `WARNING: SYSTEM LEGS DEGRADED`. `/init` passes the other legs: on the install the rest of `STORAGE_SYSTEM`, on later boots each served set member's drive carrying a system slab.
- **feat:** #573: a node laid by `storage:` boots from its own drives. On every boot, before the probe looks for the node's halves, `/init` finds the partitions named `stormblock-raid` that carry a stormraid superblock and serves them as the node-data set at `/dev/ublkb64` (`stormraid serve --id 64`); a member missing still opens the set and the console says `NODE-DATA SET DEGRADED` with the slot; a set that does not open is said and the boot goes on without it. `stormblock slab partner` takes `--also DEV` (looked at besides the machine's disks), and `/init` names the served set with it, so the system half on a leg finds its data half on the set. A format or a lay over the same drives lets go of the set first. The set is served by `stormraid serve` at a fixed id, so stormraid#76 is not needed for it.
- **feat:** #573: a format's progress is watched live (owner: "i need to be able watch progress, and error logs"). Each drive's stormdrive lines reach the console as they come (a shell loop, not a buffering sed). Once a minute while drives format, `/init` prints each drive's last line and the minutes so far, writes `local-disk.json` in state `formatting`, and reports the install's stage to the appliance with the new `stormblock install-report --stage formatting --detail …` (one try, 10 s, never fatal). A failed drive's FATAL line quotes its last lines, its sense among them.
- **feat:** #573: `POST /api/v1/synonyms/boothost/<name>/installed` takes `"stage": "formatting"`: while an install is under way, the host's `install` record reads `{"state": "formatting", "detail", "since", "at"}` until it is laid or failed, so stormcentral can show the format as the install's stage instead of a hang.
- **feat:** #573: `stormblock image storage-lay [--system-bytes N] [--leg DEV]… DEV…` lays every drive alike: a fresh GPT on each (destroying what it held), a boot area, a `stormblock` system partition on each `--leg`, and a `stormblock-raid` data region, every region one size on every drive (the smallest drive's). The data region's first and last MiB are zeroed for stormraid. Prints `STORAGE_MEMBERS`, `STORAGE_REGION`, `STORAGE_SYSTEM_REGION`, `STORAGE_BOOT_AREA` as shell.
- **feat:** #573: `/init` lays the drives `storage:` takes and, with more than one, makes their data regions one stormraid set (`stormraid create --role node-data --parity P --force`, the last `spares` hot spares), served at `/dev/ublkb64` (`STORAGE_UBLK_ID`), clear of the engine's own devices; the node's data half is laid on the set and its system half on the first leg. One drive or `data_raid: none`: the plain region. Same rule as the format: only over drives this boot formatted, with the wipe word, on a fresh install, or over drives that carry nothing; else it stops and writes nothing. No stormraid in the image is fatal (stormcentral#1335). Not yet: the system mirrored onto the other legs, the ESP on every drive.
- **fix:** #573: a drive in bay 0 is in a bay: system legs are taken from bay 0 up (it sorted as having none).
- **feat:** #573: `stormblock image storage-plan --config <install-config> --drive 'dev=…;serial=…;…'` reads the install-config's `storage:` section against the drives seen and prints the plan as shell (`STORAGE_DRIVES`, `STORAGE_SYSTEM`, block size, protection, method, the set's parity and spares, the smallest drive) or `STORAGE_STOP` naming the drives it refuses: another node's install or a foreign table, unless listed by name; external drives only when listed; `system_drive:` with `storage:` refused. Only `storage:` is read from the file (`src/image/storage.rs`).
- **feat:** #573: `/init` lays out an install-config's `storage:` (option A: only with the section; without it nothing changes). The engine plans, `/init` says the plan and names the first system drive; a STOP takes no drive. Every drive taken is then formatted by `stormdrive format` **at once** (owner: "why not get them done in parallel"), each drive's progress on the console under its name; a drive already at the format is left; PI type 1 refused by the drive or HBA is formatted with none. A format runs on a fresh install, over drives holding nothing, or with the wipe word (`rd.stormblock.assimilate=force`); a keep-data reinstall or an ordinary boot over a drive that holds something stops, names the drives and writes nothing. A failed format, or no stormdrive in the image (stormcentral#1335), is fatal. Until the per-drive layout lands the system and data stay on the first drive (`tests/initramfs-storage.sh`).
- **feat:** #573: the initramfs carries the storage layout's tools when given them: `STORMBLOCK_INITRAMFS_TOOLS="stormraid=/path stormdrive=/path"` installs each at `/usr/sbin/<name>`, refused unless it is a static ELF for the image's machine (`tests/initramfs-tools.sh`). Without them the image builds as before.
- **docs:** refreshed from the code since 2026-11-06 (v23.23.1 … v24.3.1): README names v24.3.1 and says `/v1` create's `placement.array_id|slab_id|drive` (#426); the rest (allow_any_host default, rollback `keep`, stale slab regions, lock order, clippy gate, node name in boot records) already matched the code. No open promise found that the code does not keep.

### 2026-11-10
- **docs:** #512: writes into an ext4 past ~192 TiB no longer corrupt it, with v24.0.1's pins (mkfs-ext4 v4.1.3, which writes meta_bg descriptors where the layout puts them, mkfs.ext4.rs#33; fio-ext4 v1.8.3). Checked with `examples/ext4_large`: the small meta_bg reproduction (16 GiB) and a bare 256 TiB drive, 256 files each, clean (were corrupt: 1302 problems at 256 TiB); a 256 TiB template, its clone and 256 files through the engine, clean. No code change.
- **docs:** README's open findings no longer list #512 (fixed by v24.0.1's pins).

### 2026-11-07
- **docs:** #558: a claim on a cluster worker waits ~318 s for the worker's pod network (its Cilium agent not answering CNI ADD), not for storage: bound 0 s, attach and mount 0.0 s (stormcentral's cluster test b8a2d7f96a). Filed on stormcluster#103; work plan.

## [v24.19.0] — 2026-11-17

### Added
- #636: a drive's details carry every VPD page it lists (standard ones said, 0x86's PI bits among them; vendor pages raw with their strings) and the mode pages' changeable values; `stormblock hba pages [--compare] <sas>…` shows several drives' pages side by side, differing bytes bracketed.

## [v24.18.0] — 2026-11-17

### Added
- #637: `crates/screen-spec` (`stormblock-screen-spec`), the screen's look as one `no_std` crate (palette with meanings, the pinned typeface and sizes, the grid, the frame, the shapes and text over any `&mut [u32]` with a stride and a pixel format). stormbootx's boot panel builds from it; stormblock's screen draws through it.

### Changed
- #637: the screen draws its first frame into the buffer before taking the display (no flash), and turns fbcon's cursor blink off.

## [v24.17.0] — 2026-11-17

### Added
- #638: the boot screen follows switch_root on every boot (SIGUSR1, `/sysroot` held, chroot into the node's root, no redraw in between) and draws stormpump's steps from `/run/stormpump/boot-progress.events`: the services line, NODE READY with the console address, NODE NOT READY with stormpump's words. stormpump ends it at Ready.

### Changed
- #638: the screen on tty7, its log on tty8 (the node's gettys hold tty1–tty4).

### Fixed
- #616: the `switch_root` stage is written while `/run` is still the initramfs's.

## [v24.16.2] — 2026-11-17

### Fixed
- #618, #635: `/init` puts the screen's (`screen: drawing on …`) and the power button's (`power button: watching …`) own lines on the console, not the binary's start-up line.

## [v24.16.1] — 2026-11-17

### Fixed
- #616: the install's record (and the screen, #618) no longer shows the lay's `lay.log` and `raid-create.log` as drives; only a drive's own log is a drive.

## [v24.16.0] — 2026-11-16

### Added
- #635: the power button in the initramfs (`stormblock power-button`): a press, or a BMC's soft off, stops the storage engine and the screen, syncs and powers off, said on the console, from early in `/init` (the rescue shell included) until switch_root. Failed installs no longer end in a hard cut.

## [v24.15.1] — 2026-11-16

### Fixed
- #620: after a format through the card, the install waits for Linux as long as the card lists the drive. Each round asks the drive through the card (`hba ready`: TEST UNIT READY, START UNIT, READ CAPACITY 16) and asks Linux to find it (host scan, phy link reset). A line a minute and the record's beat go out while it waits; after 10 min a finding is said with the way out. A finished format is never dropped to a shell.

## [v24.15.0] — 2026-11-16

### Added
- #618: the boot and install screen on the machine's display (`stormblock screen`, DRM): the install's record drawn as frames, drive rows with bars, steps, ETA, health strip, failure and finished panels; F2 the log, F1 back; started by `/init` on every boot, `rd.stormblock.screen=off`. docs/screen.md.

### Fixed
- #616: the install's record is kept across reboots: an ordinary boot shows the last install's (`laid`, `booted`), not its own `flow-over running`.

## [v24.14.1] — 2026-11-16

### Fixed
- #625: a drive that left the SAS link on its write is said so (`so: the drive left the SAS link on the write: the kernel removed /dev/sda (SAS 0x…)`). The block also gives the card's row for it and asks the drive through the card by SAS address, and the kernel's lines are matched by that address. The kernel's messages are on the console on every install, not only a `storage:` one, until switch_root.

## [v24.14.0] — 2026-11-16

### Added
- #627: the write-test matrix on a card's drive (`POST/GET /api/v1/storage/hba/{sas}/write-test`, `stormblock hba write-test`): WRPROTECT 0 and 1 at LBA 0 and the last LBA, each read back with RDPROTECT 0 and 1, the card's link after each step, mode and log pages before and after. A drive's details carry its mode pages, raw and said.

## [v24.13.2] — 2026-11-16

### Fixed
- #630: the initramfs checks its boot path by name on x86_64 too (`nvme`, `nvme-tcp`, `ublk_drv` in the image or built in), so a kernel move that drops one fails the build. `ci-kernel-initramfs.sh <NVR>` builds the image for a Fedora kernel from its signed packages; 7.3.3-300.fc45 has the whole boot path.

## [v24.13.1] — 2026-11-16

### Fixed
- #628, #613: NVMe/TCP and iSCSI connections are made on one initiator runtime that is never dropped, so a ublk export's runtime stopping no longer kills the connections every other export and the records' flush use. A runtime stopping under an I/O is no leg failure and no path down. A stop whose volume records were not written says `FATAL: … stop: DURABILITY: …`, and boot-local exits non-zero.

## [v24.13.0] — 2026-11-16

### Added
- #573 step 8: the layout report names each drive by `serial`, `wwid`, `controller` and `bay` (the card's slot when no enclosure names one), gives its `pi_type`, and after a reboot still says what the install did to it (kept in system-data, matched by WWID).

## [v24.12.1] — 2026-11-16

### Fixed
- #625: the console loglevel line is said on every install that `storage:` lays, with the level found.

## [v24.12.0] — 2026-11-16

### Added
- #625: `storage.on_drive_failure: stop|continue` in the install-config. `stop` (the default) ends the install with the drive's reason; `continue` lays the install without the drive while the plan holds (one leg left, a spare in its place, the set at its parity).

### Fixed
- #625: a drive that cannot be laid no longer throws away the drives that were. Each one is explained on the console: its sense, the WP bit, PI, a write at LBA 0 with no PI through SG_IO, its error counters, the kernel's lines, and a `so:` line. The console loglevel is 7 while drives are formatted and laid.

## [v24.11.0] — 2026-11-16

### Added
- #616: the install's page and progress record, served by the host: `GET /` (or `/install`) and `GET /api/v1/install/progress` on :9090, by `stormblock install-status` in the initramfs until switch_root and by the engine after; open, GET only. Every drive (Linux's or the card's only), its format state, percent and ETA, the layout's steps, the stages, the console's last lines. docs/install-progress.md.

### Fixed
- #620: the card path's minute line is the sg path's wording, named by SAS address.

## [v24.10.2] — 2026-11-16

### Fixed
- #611: the storage inventory's controller line gives the card's drive count beside the kernel's when they differ (`mpt3sas, 4 drive(s) on the card, 1 with a Linux device`).

## [v24.10.1] — 2026-11-15

### Fixed
- #595/#611: a format through the SAS card reports as the sg path does: a line a minute with %, ETA and time so far, echoed as it comes; the `FORMAT: N min so far` beat, local-disk.json and the install record in `formatting`; the card's rows printed before the format; unread progress said and asked again.

## [v24.10.0] — 2026-11-15

### Added
- #614: `storage.wipe` in the install-config (`all`, `true`, or `{by, why}`) is the wipe word for that install: every drive `storage:` takes is formatted and laid whatever it holds, said on the console with who asked and what is lost. Without it a keep-data reinstall still stops (#609).

### Changed
- #614 (owner): a drive the kernel already reads at the asked block size + PI (READ CAPACITY 16) is not formatted again; it is still laid afresh and read back.

## [v24.9.0] — 2026-11-15

### Added
- #611: a drive's own low-level answers and actions, through its sg node or the mpt card's pass-through (`stormblock hba json|details|act`). The answers are INQUIRY, VPD pages, READ CAPACITY 16, format progress, temperature, SMART trip, self-tests, error counters, grown defects and caching. The actions are spin up/down, self-test, and FORMAT UNIT to a block size + PI.
- #611: the engine keeps the card's rows for the node's life: read again every 30 s and on every drive event, re-matched, each change logged. `GET /api/v1/storage/hba`, `…/hba/{sas}/details` and `POST …/hba/{sas}/action` (admin).
- #611: at install, `card_rows` in `local-disk.json`. A drive the card lists with no SCSI device is formatted through the card (`drives: all`), then found again and planned in the same boot.

### Fixed
- #611: after a format, a disk that kept 0 bytes is deleted and its host scanned.

## [v24.8.0] — 2026-11-15

### Added
- #611, #595: the storage inventory reads the mpt card's own MPI2 pages through `/dev/mpt3ctl` (`stormblock hba view|pending|count`): SAS IO Unit 0, SAS Device 0 by handle, Enclosure 0. Each drive is matched to Linux by SAS address (`ready` / `not ready` / `no target`), and a no-target drive is asked INQUIRY and TEST UNIT READY through the card. The card's no-target drives are waited for and rescanned, and its drive count is the expected count.

### Fixed
- #595: each SAS/RAID host is asked to scan again (at once, then every 10 s while a drive is pending), a linked phy with no device gets one link reset, and the pending wait is 90 s.
- #611: after a format the kernel reads each drive again in the same boot (rescan, sd bind or host scan) while the drive is found again by WWID, for up to 60 s.

## [v24.7.4] — 2026-11-15

### Fixed
- #595 (reopened): the storage inventory shows each SAS HBA's own view, so a drive the HBA never added reads apart from one that answers NOT READY: every SAS phy with its link, the port and what was added there (end device, SAS address, SCSI device, sd disk or sg node; or an expander), the phys with no link, and the driver's own kernel lines about its devices. A host phy with a link and no device is waited for and named in the WARNING. The settle wait is said.

## [v24.7.3] — 2026-11-15

### Fixed
- #609: an install the appliance asks for is not the wipe word for `storage:`. The install ticket's `ASSIMILATE=force` passed for `rd.stormblock.assimilate=force`, so a keep-data reinstall formatted the drive it had just said it kept (forge1 12.86: a full FORMAT UNIT of the 10 TB sda). Only the command line's word formats a node's data now; a keep-data reinstall over this node's slabs in another layout stops before writing anything.

## [v24.7.2] — 2026-11-14

### Fixed
- #607: `adopt-ublk` takes the data slab on the node-data set (`/dev/ublkb65535`, stormraid's). The preflight refused any slab on ublk; it now refuses one only on a device this handover stands down, with no live server, or served by the incumbent or itself (pvetest3 12.85: the node's stormblock exited 1 at every restart, no install report).

## [v24.7.1] — 2026-11-14

### Fixed
- #605: the node-data set of a `storage:` layout is served at `/dev/ublkb65535`, not `/dev/ublkb64`, which a release of more than 64 volumes reached (12.84's stormcluster: the data half unusable, ENOSPC, no install report on pvetest3). boot-local refuses to start when an id it would create is already live, naming the device.

## [v24.7.0] — 2026-11-14

### Added
- #593: drives that arrive after the storage inventory. The kernel's uevents are read directly (no udev): `stormblock hotplug watch` gives a line per whole drive added or removed, with serial, WWID, controller and bay. `/init` runs it from the inventory to switch_root, says each on the console, and plans again over arrivals just before the lay: a drive the new plan takes is formatted and laid with the rest, one it cannot take is said with why; the install's report has `arrived` and `not_laid`. The running engine logs every add and remove at WARN and, on a node laid by `storage:`, offers a blank or not-ready drive outside the layout as `replacement`, `spare` or `system_leg` (`candidates`, `drive_events`, `drives_watched` in `/api/v1/storage/layout` and health). Joining one is #599.

## [v24.6.0] — 2026-11-14

### Added
- #587: the open `GET /api/v1/health` carries `metadata`: `{"ok", "stale", "short"}`, whether the volume record is kept, by the same rule as the token-guarded `/api/v1/slabs/durability` (a stale slab is named and not counted against `ok`). Read without waiting on the volume manager, else the last reading.

## [v24.5.2] — 2026-11-14

### Fixed
- #598: a node laid by `storage:` reboots. A layout with no set keeps its data slab on the plain region, which the boot now names to `slab partner` (it was left out, and the node fell back to the appliance); and `storage:` is applied only on an install (the install ticket, the probe's install-over, or the boot media's own install-config), so a reboot boots as laid instead of selecting drives again and refusing its own (diskless FATAL). On an install, this node's own drives carry nothing to refuse.

## [v24.5.1] — 2026-11-14

### Fixed
- #597: `storage: drives: all` takes every drive the inventory lists: the virtio disks (vda, vdb, vdc on pvetest3) reached the plan neither as taken nor as refused, so the install laid one drive with no mirror and no set. Every whole disk now reaches the engine's plan, a virtio disk's serial is read, and a drive left out under `all` is named with why (USB, removable, 0 bytes). The plan's log lines are no longer eval'd with it, and a format line names its drive once.

## [v24.5.0] — 2026-11-13

### Fixed
- #595: an install with `storage:` formats every drive it takes to the asked block size with PI (forge1: 4096 + PI type 1), the boot drive too, never skipped as already there; fast, else a full FORMAT UNIT to the same format; no type1 → none fallback: a refusal fails the install with the drive's sense. Each drive is checked afterwards (`FORMATTED: … PROT_EN=1 P_TYPE 1`). Drives with no readable format (NOT READY, no block device or 0 bytes) are listed with their WWID, formatted through `/dev/sgN` first, found again by WWID and planned again; `sg` is loaded.

### Added
- #595: `image storage-plan --drive '…;ready=0'` takes a drive with no readable format; `STORAGE_UNREADY` names those taken. The inventory's drives carry `wwid` and `ready`.

## [v24.4.1] — 2026-11-13

### Fixed
- #592: the initramfs storage inventory waits for every drive of a SAS HBA, not the first one: a SAS/RAID controller's drive count must hold for `STORM_STORAGE_SETTLE` (5 s) within `STORM_STORAGE_WAIT` (30 s), and a drive the SAS layer already found waits up to `STORM_STORAGE_PENDING_WAIT` (60 s). `storage: 1 -> 4 drives on <pci> after Ns` is said; a found drive that never became a disk is a WARNING. forge1 saw 1 of 4.

## [v24.4.0] — 2026-11-13

### Added
- #573: drives laid by an install-config's `storage:` section (stormcos STORAGE-LAYOUT.md; without the section nothing changes). Every taken drive is formatted to the asked block size (stormdrive `--method auto`, progress and every sense on the console, the boot record's stage `formatting`), laid alike by `image storage-lay` (an ESP, a system leg, a data region the smallest drive's size), and its data regions are made one stormraid set at the asked parity, served at `/dev/ublkb64` on every boot. The system half is mirrored on every leg and every leg boots the node on its own. The layout is reported at `GET /api/v1/storage/layout` and in health's `storage_layout`. A keep-data reinstall keeps the layout it finds. A changed layout stops and writes nothing unless the wipe word (`rd.stormblock.assimilate=force`) is given.

### Fixed
- #573: a drive in bay 0 is in a bay. #591: the flow-over round-trip test names its `leg_disks`.

## [v24.3.1] — 2026-11-12

### Fixed
- #584, #398: `cargo clippy --all-targets --workspace -- -D warnings` is clean (clippy 1.95): about 180 lints fixed, among them docs reattached to the functions they describe, items moved above test modules and a std mutex guard no longer held across an await in the boot-disk step. `too_many_arguments`, `type_complexity` and `result_large_err` are allowed in `[lints.clippy]`, each with its reason; `rust-version = "1.82"`.

### Changed
- #584: `check.sh` runs that clippy as stage 1b, so a lint or a rustc warning fails the routine check.

## [v24.3.0] — 2026-11-12

### Added
- #585: `nvmeof_dev::set_io_timeout` sets the NVMe/TCP command timeout for the process over `STORMBLOCK_NVME_TCP_IO_TIMEOUT_SECS`, which is read once by whichever command asks first.

### Fixed
- #587: a stale slab region that is still too full to be brought up to date in place when its retry is due is formatted empty and the record written into it whole, packed. The in-place retry at four fifths failed (`integration_metadata_v2::a_stale_slab_region_is_written_again_once_deletes_make_room`, #589) and each failure lowered the bar; the data directory holds the record, so the stale copy may be laid down afresh.
- #585: the flow-over and NIC test locks reset the process's flow-over progress (`FLOW`), storage path sources and path skips too: under `cargo test` a flow-over test counted every earlier flow-over's moves and persists, and the NIC planner test saw a config test's `lo`.
- #587: a stale slab region (#583: full, with `metadata.v2` in the data directory taking the record) is written whole again once the node holds a fifth fewer volumes than when it filled, dropping the volumes it should no longer hold a few per checkpoint first, so the copy on write has free pages; a success makes it current again. Forge's slab stayed stale after GC freed 912 volumes, since nothing rewrote it short of a restart.
- #587: `/api/v1/slabs/durability` no longer reads a stale slab as short of room: each slab carries `stale`, a stale one does not count against `ok`, and a `stale` note names them and says the data directory holds the record. Forge read `ok:false` with every write durable.
- #585: an attach of a volume this node does not hold no longer keeps the volume manager locked while it asks the peers: the manager's guard lived on through the `match` that took the peer path, and the peer attach takes the `/v1` state under it, against the #571 lock order (a deadlock with any `/v1` handler). Found by `integration_peers` under `cargo test`, where the lock tests' `STORMBLOCK_LOCK_ASSERT=1` reached it.

### Changed
- #587: a stale slab no longer makes every persist a whole write (it was counted as a sink with no store), so a node with one no longer reads every extent map into memory at every persist.
- #585: `cargo test` (one process, tests as threads) passes like nextest does. Tests sharing process-wide state run one at a time: the flow-over tests hold `testlock::flow`, which clears the `STORMBLOCK_FLOW_*` knobs, the latency recorder and the hot-slot counts (in the lib's tests the recorder counts only what a test records), the NIC tests hold `testlock::net`, and the metadata-v2 tests hold a lock on the default slab format and put format 2 back when done. The lockwatch tests use a lock type of their own, the fence test counts only its own slab, and the loopback test says it is skipped when `lo` has no address (the build VM's case).
- #585: the TLS tests that make plain requests before a pair (counted, #525) hold the counting lock too, and the no-pair test reads its first count in plain; the ANA notice test looks for its own volume among other tests' notices.
- #585: the in-process integration tests (`tests/it` under plain `cargo test`) pass too: the boot-override test sets its stormipmi in its own config, not `STORMBLOCK_BOOT_OVERRIDE_URL` (every other claim test read its hold); the NVMe/TCP tests that change the timeout, queues or NICs hold `common::nvme_tcp_env` and put them back; the plain-request count is measured from where it stood, under a lock; the seal digest is waited for up to 30 s.

### Documentation
- the work plan and session history move from CLAUDE.md to docs/work-plan.md, unchanged. At their old size CLAUDE.md filled the session's context window, so the session compacted over and over.

## [v24.2.2] — 2026-11-11

### Fixed
- #583 (P0, forge since 2026-11-11 05:08Z): a v2 slab whose own metadata region is full no longer stops a node that keeps `metadata.v2` in its data directory. Restore reads the directory's copy first and that file grows, so when it took a write and only a slab region failed with `metadata region full`, the records are durable: the slab is marked stale (left out of persists until a restart, shown short in `/api/v1/slabs/durability`) and creates and deletes go on. Forge's hot slab at 96 % refused every create and delete for a day while its data-directory copy was written all along. Test `a_full_slab_region_does_not_stop_a_node_with_a_data_directory`.

## [v24.2.1] — 2026-11-10

### Fixed
- #546 (P0, forge's hot slab since 2026-11-11 05:08Z): a format 2 store is no longer written whole as a second tree beside the first. The first persist after a start, and every persist after a failed write, built a new tree with `replace_all` while the old one was still named, so it needed room for both: a slab whose tree had passed half its region could not be written whole again, and since any failed write is followed by a whole write, one failure (or one restart) stopped every persist after it, deletes included. Now `MetaV2::reconcile` reads the tree leaf by leaf, compares it with what the store should hold and writes only what differs as one checkpoint: a restart that changed nothing writes nothing, and a delete frees its pages, so a full slab recovers by deleting volumes. Test `metav2::tests::a_store_past_half_its_region_is_brought_up_to_date_by_what_differs` (the old whole write fails there with `metadata region full`).
- #546: a new format 2 slab's metadata region is sized at 64 B of tree a slot (was 48: a full drive's extent entries take ~51 B a slot once leaves are not all full, so a fill stopped at ~94 %). Slabs already laid keep their region (#429, #518).

## [v24.2.0] — 2026-11-10

### Added
- #212: the open `GET /serve/v1/health` says `allow_any_host` (the node's `[serve]` policy for an NVMe export that names no `host_nqn`), so a check with no token can see that a node admits only named hosts. The closed state's start line is INFO, which reaches neither console nor journal (#243), so it could not prove the fix. Reopened by stormcentral's check of release 12.78-flowsdn, whose node runs 24.1.1 and logs no #212 WARN. Tests in `integration_serve_host_bound`.

## [v24.1.1] — 2026-11-10

### Fixed
- #571 (pvetest1, 23.25.0, 4 of 5 boots): `GET /apis/storage.storm.io/v1/volumes` no longer deadlocks the volume manager. The projection held the manager while it asked, per volume, for the `/v1` state and the ublk exports; `/v1` handlers (and its 1 s expiry) take `v1` then the manager, and `volumes_in_use` (run at start by the formats resume, #141) held `ublk_exports` then asked for the manager. Two lock-order inversions: the list held the manager for an hour from start, every `/api/v1/volumes` waited behind it, the kubelet's static pods never got their volumes, no apiserver. Now the kube Volume objects take what they need from the manager under a brief hold (sync getters only) and are built with nothing held, the `/v1` state and ublk exports read once and apart; `volumes_in_use` takes the ids before `ublk_exports`; the Slab list takes the manager before the registry. The `/v1` state and the ublk exports are tracked locks now, so a stall names them (it said "waits on no tracked lock"), and taking either while holding the manager is said (a panic in the lock tests). Test `integration_fstemplates::the_kube_volume_list_holds_the_manager_while_waiting_for_nothing`.

## [v24.1.0] — 2026-11-10

### Fixed
- #574 (stormcos#904): one short NVMe/TCP read in an install's flow-over (`short read: wanted 1048576, got 4096`) no longer leaves the disk "unbootable" and the install unreported.
  - **The initiator** checks every answer against its command: the CID of each C2HData and CapsuleResp, the data offset of each piece, a read's length. An answer that is not the command's, or a short one, is a connection out of step (ConnectionAborted, a transport fault): the connection is dropped and the command retried on a new one, by another path when there is one. It was `ErrorKind::Other`, so never retried. A command whose caller gave up before its answer (the future dropped) now closes its connection: its answer used to wait there for the next command, which took it for its own. A slot-table read covers 4096 bytes, so a 1 MiB extent read after an abandoned one is the issue's line exactly. Test `integration_nvmeof::a_read_abandoned_before_its_answer_never_answers_the_next_command`.
  - **The flow-over:** a failed extent stays on its source and the next pass moves it (it did before), now said, after a backoff of 0.5 s doubling to 10 s. What did not move is what is still on a source at the end, not the count of failures on the way: one failure retried successfully had marked the disk unbootable and skipped the validation. Test `cli::…::an_extent_whose_read_failed_once_moves_on_the_next_pass`.
  - **The install report:** `POST …/boothost/<name>/installed {stage: "failed", reason}`; the host's `install` reads `failed` with the reason, the intent stays `install`. The node sends it when the flow-over stops, extents are left at its end, the validation fails, or the laid disk does not boot on its own; health's `flow_over_stalled` says the same. An appliance before this answers 400 and the node says so.

## [v24.0.1] — 2026-11-07

### Fixed
- #293: a clone of a golden whose files keep their xattrs in a block of their own (Fedora's `security.selinux`, `security.capability`) no longer fails the clone verify with `i-blocks-wrong` (one block over on each such inode, e2fsck clean). The checker counts an inode's xattr block now: mkfs-ext4 v4.1.3 (rev e009cf40, which carries mkfs.ext4.rs#25's v4.1.2 fix and #512's meta_bg fix) and fio-ext4 v1.8.3 (rev 624cbf7a, pinning it), both pins moved together, Cargo.lock by hand (same dependency sets). A block shared by several inodes (`h_refcount`) counts in each one's `i_blocks` and is in use once. #86's SELinux + ACL tar test runs again (no longer ignored); new test `fs::template::tests::a_golden_with_xattr_blocks_shared_and_not_clones_clean`. stormcentral's workaround (`verify: false`, then its own `e2fsck -fy`) can go.

## [v24.0.0] — 2026-11-07

### Breaking
- #212 (owner's decision A): `[serve] allow_any_host` defaults to `false`. A `/serve/v1` NVMe export must name the host that attaches it (`host_nqn`); one naming none is refused with 400 (`/serve/v1/exports`, and a `/serve/v1/volumes` create with `export: true`, before any volume is made), and a row from before host binding is wired admitting no host. Every caller sends a host since stormblock-registry#102/#119 and rustkube-node#236, all in published release 12.74 (registry 590b521, rustkube-node 78bf751); vmcloud-image-operator#48 was closed as not applicable (vmimages makes no media clone). A node that still needs the old behaviour sets `allow_any_host = true` (warned at every start).

## [v23.27.0] — 2026-11-07

### Added
- #565: rollback copies no longer pile up. A volume an install sets aside (`<name>@<previous>[.N]`) is marked a rollback copy (format-2 header tag `R` after the namespace: of, from, generation, when; older readers stop before it), said as `kind: rollback` + `rollback {…}` on the volume API (out of the Volumes view). Copies from before are recognised by name and marked at start. After a boot-ok (a boot pallet marked successful) the newest `[rollback] keep` (default 1) of each name are kept and the rest deleted; `[rollback] prune = "off"` leaves it to `POST /api/v1/rollback/prune {keep?, dry_run?}` (admin); `GET /api/v1/rollback` lists them. Never a copy in use, a migration's source or a #122 stage's volume, and nothing while a stage waits (409). forge1: 135 copies → 27.

## [v23.26.0] — 2026-11-07

### Added
- #560 (#559's other half): every boot record in system-data (`history/boots/`) carries the node's name (`hostname`), and a boot whose name differs from the last record's says so on the console: `node name: X (was Y on the last boot): it registers as a new node`. **What v23.25.1 changes for a running fleet:** a node whose site has a forward-confirmed PTR and no option 12 takes the PTR's short name on its first boot of an initramfs from v23.25.1 or later, where it was `storm-<mac>`. The kubelet's Node name and tier-0's subject CN follow the kernel hostname (unless `stormcos.toml` declares one), so a kept-data reinstall registers a new Node beside the old `storm-<mac>` one (what stormcos#191 asks for). That first rename is not said on the console: earlier records carry no name.

## [v23.25.1] — 2026-11-07

### Fixed
- #559 (P0): the initramfs takes a node's name from reverse DNS again. busybox's `nslookup`, the one the image carries, prints a PTR answer as `name = node1.g16.lo`, with no root dot. The parse took only bind's `name = node1.g16.lo.`, so no node had been named from DNS in any release since #238; each named itself `storm-<mac>`. The boot domain read from the resolver's own PTR had the same fault. Both now take either form. `tests/initramfs-node-name.sh`'s stub prints busybox's form (and bind's in one case), and a new case runs the block against busybox's real `nslookup` and a DNS server (`tests/dns-stub.py`) in a network namespace of its own; `check.sh` requires it.

## [v23.25.0] — 2026-11-07

### Added
- #426 (stormstorage#106): `/v1` create takes `placement: {slab_id}` or `placement: {drive: <serial|wwn|path|id>}`: the volume's placement target from its first extent, as `array_id` pins one (#150). 404 for no such slab or drive, 409 when it cannot hold the volume or has less room free than its size, 400 with `array_id`, a `source`, `tier` or another node's `master_node`. Any other `placement` key is refused (400), never ignored.

## [v23.24.0] — 2026-11-07

### Added
- #426 (stormvm#29): `POST /api/v1/volumes/{id}/move {to?: {slab|drive|array}, except?: {…}}` moves a volume onto a named slab, drive or array, or off one, while it is used: same id, same ublk device. `GET …/move` reads its progress (`to_move`, `moved`, `failed`, `remaining`, a terminal `done`/`failed` with the reason, or `cancelled`); `DELETE …/move` cancels, `?release=true` also clears the target. The volume's placement target stays, so new extents and copy-on-writes keep to it (a hard boundary, as a pin); kept in `<data_dir>/placement_targets.json`. `target` on `POST /api/v1/volumes` too (stormstorage#106). The rebalance leaves a targeted volume alone; `POST …/tier` is refused while a target stands. Inert until asked.

## [v23.23.1] — 2026-11-07

### Fixed
- #521: letting go of a flow-over's source slots no longer stops the node. Read on pvetest1 12.66, right after `Flow-over: validated`: the slab registry held 18.7 s for ~3,300 table writes and discards to forge, 47 callers waiting, `GET /api/v1/volumes` 18.5 s (12-14 s on pvetest1 and forge1 too). `free_held` now goes by batches of 64: entries read and slots discarded with no lock, the registry held for one batch's table write. A slot is discarded while still owned, so nothing can have taken it.
- #521: an `api:` line is a WARN from 1 s (it was 10 s): under that it was INFO, which reaches neither a node's console nor syslog, so a slow clone's `steps` could not be read on a node.

### Documentation
- refreshed from the code since 2026-10-30 (v23.13.0 to v23.23.0): README says `settrust` (#555) and the cluster record (#557); "Not built, or not wired" lists the open findings (#546, #547, #553, #556, #512, #541); CLAUDE.md's refresh date. Every other key, port and env var the commits added was already documented.
- #390: `ci-shelf-raid6-verify.sh` re-run at 19bde5e0, ALL PASS. The run on the DS224C waits on the shelf being cabled to the Dell again.

## [v23.23.0] — 2026-11-07

### Added
- #557 (the master's A, stormblock's half): while `engine-cluster.json` beside the engine's token names the cluster, the engine reviews bearers there, with the token the cluster issued it; looked at on every review; gone, back to its own apiserver; not usable, nothing is reviewed (503). Inert until stormcluster writes it.

## [v23.22.3] — 2026-11-07

### Fixed
- #555: `PUT /api/v1/forge/trust` is reviewed as `settrust` on `forge`, not `destroy`, so forge's stormcert can give the engine its trust without being able to turn forge off. Not `update`: every `storage-user` holds that. `DELETE` stays `destroy`. stormcos's `stormcos:forge-trust` role needs the verb.
- #538: a handover's stand-down takes under a second again. Since #522 (v23.13.1) a node's exports run on one thread each, and stopping one joined its queue workers with a blocking call, so a request in flight could not finish and the worker waited out its 5 s: on every boot, before any unit's I/O could resume.

## [v23.22.2] — 2026-11-06

### Changed
- #545: the initramfs takes its path NICs' leases beside the boot (joined before an engine connects to the appliance and before switch_root); asks DNS for a second at a time, three fresh queries, where a lost answer waited 5 s; sends a DHCP discover a second, the same total wait. A stamp `node named` says what the X9's "clock" stage was: firmware-synced clocks cost nothing. Modules still load one at a time: their probe order names `sda` and `ethN`. Not yet measured on a real machine.

## [v23.22.1] — 2026-11-06

### Changed
- #521: clones and deletes at once share one metadata log record and flush: eight clones 12 flushes to 5 (a single clone stays at 3: its data, its table entry, its record, each durable before the next). `GET /api/v1/slabs` and `/metrics` capacity no longer wait for the volume manager. `adopt-ublk` makes the first persist after a start itself, instead of the first clone paying for writing the stores whole. `api:` lines carry each step's time (`steps check=… preread=… snapshot=… stamp=… readback=… persist=…`). `ci-api-latency-verify.sh`. Not yet measured on a real disk.

## [v23.22.0] — 2026-11-06

### Changed
- #484: a boot's page-in. `/init` reads the engine, the kubelet, fastetcd, the control plane and the root's `/sbin` into the page cache, one reader, before any unit starts (`/etc/stormblock/boot-readahead` replaces the list; 5 s and 512 MiB or a quarter of available memory at most; `rd.stormblock.readahead=off`). A ublk device is created with 1 MiB of read-ahead (`STORMBLOCK_UBLK_READ_AHEAD_KB`, 0 = the kernel's 128). Model (one throttled disk, 8 units reading, one fsyncing): an exec under load 8.6 s at 160-168 ms a fault; 4.6-5.8 s with the read-ahead size; 2-3 ms and no major fault read ahead, the 44 MiB binary read in 0.5-0.7 s (3 s at 128 KiB of read-ahead). Not yet measured on a real disk. A read through ublk costs what the disk costs (p90 148.6 vs 149.9 ms), so reads got no path of their own. `examples/pagein_probe`, `ci-boot-pagein-verify.sh`.

## [v23.21.1] — 2026-11-06

### Changed
- #544: the post-flow-over validation reads the local disk in disk order, neighbouring extents in one read of up to 32 MiB, instead of 16 single-extent reads at once, which seek on a spinning disk (33-96 s of an install). The check itself is unchanged: every extent a sealed volume names compared by sha256 with the appliance's, a mismatch rewritten from it. A merged read that fails sends its extents to be checked alone, so a bad sector costs only its own extent. Hashing moved off the runtime. On the rate model (1.5 GB), MB/s before and after: 180 MB/s with an 8 ms seek 81-88 to 128-146; 120 MB/s with 12 ms 75 to 98-102; flash 598-623 to 642-671. Not yet measured on a real disk.

## [v23.21.0] — 2026-11-06

### Added
- #506: `/init` leaves the appliance it settled on in `/run/stormblock/appliance` (the URL alone, one line, surviving `switch_root`), however it was found: the command line, the firmware's engine, DHCP, the boothost names or multicast. stormpump's kexec reboot asks it for the boot intent (stormpump#186), so a node whose appliance came from option 17 or the DHCP server can skip the firmware too. Only an `http://` URL is left, which is what stormpump reads, so an `nvme-tcp://` boothost leaves none; with no appliance, no file.

## [v23.20.0] — 2026-11-06

### Added
- #514: `scripts/build-stormblock-initramfs.sh` builds for the architecture of the stormblock binary it is given, read from the ELF; an aarch64 engine makes an aarch64 image on the x86_64 build VM, for the Orion O6N. busybox, kmod and udev come from Fedora's signed aarch64 packages for the kernel's release (listed with their sha256 in `/etc/stormblock/userland-packages.tsv`, or `INITRAMFS_SYSROOT`), `rtl_nic/` firmware from the modules golden, and the CIX mailbox, PHY, SCMI and USB trees go in for the modalias walk. A kernel, module or program of another architecture, or an image missing r8169, nvme, nvme-tcp, ublk_drv or the RTL8125/8126 firmware, stops the build. x86_64's image is unchanged. `tests/initramfs-arch.sh`; `ci-initramfs-aarch64-verify.sh` boots it under UEFI with ACPI in QEMU, from an NVMe drive and over the NVMe/TCP claim. Not on the board yet (stormbootx#172), and `component initramfs --arch aarch64` is stormcentral#1153.

## [v23.19.2] — 2026-11-06

### Fixed
- #552: an install left the release's kernel pallet with no tries, so a warm reset booted the older pallet (forge1 12.58.5: no modules for that kernel, Cilium crash loop, stormcos#828). A pallet the image carries gets a full count of tries, copied now or already on the disk; a raised pallet too (activate, rollback). What the install does not name keeps the loader's count (#205), and a proven pallet is left alone. `Local boot: … boots on its own` is said only when something on the ladder can boot; each ladder line gives its tries.
- #552: a node could not mark the pallet it booted from its own disk: `POST /api/v1/pallets/{id}/successful` saw drives only, and a local disk is a boot disk (#314), so it answered 404, every boot spent a try, and no node's pallet was ever marked. It reaches a local boot disk now, not a network boot's clone.

## [v23.19.1] — 2026-11-06

### Fixed
- #513: a cold extent map kept 16 B an extent. `ColdMap.slabs` collected a slab id per leg and was deduplicated in place, so eviction gave back 13 of a map's 29 B. A full 256 TiB at 8 MiB with every map out: 636 MiB → 123 MiB, and 30 MiB after a restart.

### Documentation
- #513: `docs/metadata-scale.md` §5: resident metadata for a drive really filled, measured with the new `examples/full_drive` (a full 256 TiB at 8 MiB: 1.03 GiB with every map in memory, 30 MiB with every map out, 17.3 GiB at a restart's peak). Filed what it found: #546 (the first persist after a restart fails past about half allocated; a fill stops at ~94 %), #547 (restore holds the whole store).


## [v23.19.0] — 2026-11-06

### Added
- #505 step 2: **zero copy on ublk, decided per request.** A device this engine attaches (not a recoverable boot device, unless `STORMBLOCK_UBLK_ZERO_COPY=always`; `=0` off) asks for `UBLK_F_AUTO_BUF_REG` + `UBLK_F_USER_COPY` when the kernel offers them and the device is a thin volume. Read in 7.2's driver: the two combine (`ublk_user_copy` gates on USER_COPY alone; only the selftest calls it too many modes), and `SUPPORT_ZERO_COPY` is not needed, since nothing registers by hand. The kernel registers each request's pages at the tag's index in the queue ring's buffer table. On the queue's thread, without waiting, `ThinVolumeHandle::plan_in_place_on` looks for one unreplicated leg, one extent, whole blocks, an `O_DIRECT` drive not being ridden through; for a write also a slot this volume alone owns, already on the drive, off a slab being emptied, no live mirror, no FUA. A plan holds the mirror gate, the snapshot gate and the slot's fence until the `READ_FIXED`/`WRITE_FIXED` completes on that ring, and lets go before the request is answered, which is when a write counts for the next flush (#338). Everything else, a lock someone else holds, a failed registration (`NEED_REG_BUF`), and any error or short count from the drive goes the ordinary way with its data by `pread`/`pwrite` of `/dev/ublkcN`: never a memfd. Durability rule 21; health `ublk_features`: `in_place`, `copied`, `in_place_retried`. Measured in QEMU (kernel 7.2.11; modes interleaved so a build VM's drift lands on none of them, `NUMBERS=1 sh ci-ublk-qd-verify.sh`; each mode's first two passes, the third slowed with the VM): 8 × 256 KiB readers, engine CPU 370–450 ms against 2010–2150 copied and 2140–2890 as before #505, wall 359 ms against 1140–1159; writers, CPU 450–550 ms against 1360–1420, wall 460–539 ms against 809–840; 4 KiB reads, CPU 1060–2310 ms against 2010–3330, wall within the noise. On a clear build VM only: pve and the Dell are stormcentral's perf stage. Tests: `integration_in_place` (what is refused, gate and fence, a flush after a write in place, writes read back while moves run under them), four sets of 300 power cuts with writes through a plan, `ublk`/`ublk_batch` units; negative controls with the fence and the completed count taken out fail them. `ci-ublk-qd-verify.sh` runs every check with zero copy on, adds rewrites in place, a request across extents, a clone's copy-on-write and a kill -9 with a restart, and now 5 engine modes. Found: its final tally could fail any check (`grep -q` under `pipefail`).


## [v23.18.0] — 2026-11-06

### Added
- #540 (stormcert#136): forge trust carries the apiserver's CA apart from the forge CA. `PUT /api/v1/forge/trust` takes `apiserver_ca` (PEM, optional, refused when malformed), kept in `forge-trust.json`, shown by `GET` (absent when there is none) and answered in a claim's `forge_trust`. `boot-claim` and a first node's own write `/run/stormblock/forge/apiserver-ca.crt` (0644) before `from`; a trust with none removes a stale one. `ca.crt` is unchanged: it also seeds `forge-ca.crt`, a client trust root on every node, and forge's node CA there would let every pair it signed authenticate to other nodes.


## [v23.17.0] — 2026-11-04

### Fixed
- #532: a volume of the mount list the kernel refuses is no longer left refused, with its mount point on the read-only image. `/init` repairs what a mount refused (`stormblock ext4-repair`, as `e2fsck -fy`, off with `rd.stormblock.mount-repair=off`) and mounts it again; a volume that mounts is never touched. The repair includes the orphan file's blocks (`orphan file block N: bad magic`, server8's 10 `-data` volumes), which mkfs-ext4's check does not read (mkfs.ext4.rs#32). What still fails, or never appeared, is a `FATAL` naming each after the mount wave, and health says `failed` with `boot_mounts` (`failed`, `repaired`).

## [v23.16.0] — 2026-11-03

### Added
- #524: `[management] boot_listen` (9089 by convention, unset = none): a plain listener for health and the boot verbs alone (claim, intent, command, installed), everything else 404, for firmware that cannot do TLS (stormcos#374). A claim's reply names `management_url`, which `boot-claim` keeps in the host secret's file, since that secret works on the management API and not here. `/init` asks stormbootx's `StormBootEngine` EFI variable first, and each discovered host on 9089 then 9090; the finder answers the boot port. What a claim answers crosses this port in the clear, as on a plain :9090 today (docs/auth.md).

## [v23.15.0] — 2026-11-03

### Added
- #525: `[management] tls_mode = "required"` (default, as before) `| "optional"`: with a pair, `optional` serves TLS and plain on one port, by a connection's first byte, while callers move one golden at a time (stormcos#374). Every plain request on a listener with TLS configured is counted, `stormblock_mgmt_plain_requests_total{caller,route}` (route family only, 1024 pairs, then `other`), with an `audit.log` line per new caller + route; health `tls.mode`. While optional, the URLs the engine hands out (finder, golden tickets) stay `http`: they must work for a caller not moved. A token crosses in the clear from such a caller, as it does today; the mode is for the move only.

## [v23.14.0] — 2026-11-03

### Fixed
- #483: a configured TLS file that is not there is "not yet", not a refusal to start; each is taken up when it appears, and a missing CRL fails closed. The detail is below.

### 2026-11-07
- **docs:** #557: the cluster record's path checked against stormcluster#99 and stormcos's mount (work plan only)

### 2026-11-03
- **fix:** #483: a configured TLS file that is not there is "not yet", not a refusal to start (stormcos#497, #374: on a node the stormcert pair, node CA, forge CA and CRL appear after the engine). `tls_cert`/`tls_key` missing: plain HTTP until both are there, then HTTPS with no restart, open plain connections ended, never back to plain once a pair is held. `tls_client_ca` / `tls_admin_ca` missing: no such credential until it appears. `tls_admin_crl` set and missing: fails closed, no certificate from forge's CA is admin or a forge node. A file there that does not parse is still an error at start. Files are looked at with no connection arriving, and no lock is held across reading them. Health `tls {serving, missing}`; goldens' ticket URLs and the finder say the scheme served, not the one configured; `[fabric]` takes a certificate not there yet as none.
- **chore:** #523: kernel set 7.2.14-200.fc44 → 7.2.15-200.fc44. No code change: `stormcentral component initramfs --commit e415f1f4` built the initramfs for 7.2.15-200.fc44.x86_64: registry/initramfs:blob-ff4d570e3f0efef8 (vmlinuz blob-cf54563ed16a752e).

## [v23.13.1] — 2026-11-03

### Fixed
- #522: a boot's ublk exports fit the fd limit (root raises it to 65536, soft and hard), or the set is refused loudly with the numbers; an API attach that would not fit says so.

### 2026-11-03
- **fix:** #522 (P0): server8 (X9, 12.58) ran out of file descriptors in the first second of an install: the initramfs engine's 85 boot exports (~15 fds each at four queues) against the 1024 PID 1 hands down; 26 volumes never appeared, nothing on the console. A serving engine running as root now raises its fd limit, soft and hard, to 65536 (within `fs.nr_open`; the soft-to-hard raise of #510 could only reach the kernel's 4096 in an initramfs). `boot-local` and `adopt-ublk` count every export's fds first (`ublk::fds_for`: 8 + 2 a queue; 15 measured at four queues) and refuse the set, FATAL with the numbers, when it does not fit with 256 kept free; an API attach that would not fit is refused (409 naming the fds), never half-made. `boot-local`'s exports run on a current-thread runtime each (as `adopt-ublk`'s), not a worker per CPU each. `ci-fd-boot-verify.sh` (QEMU).

## [v23.13.0] — 2026-11-03

### Added
- #520: `[fabric] peers_from = "kubernetes"`: the cluster's Nodes (but this one) are fabric peers, re-listed on a miss (stormcos#600).

### 2026-11-03
- **feat:** #520 (stormcos#600, owner's option A): `[fabric] peers_from = "kubernetes"`: the cluster's Nodes but this one are fabric peers, `https://<InternalIP>:<peers_port, 9090>`, listed with the `[management.kubernetes]` client (`KubeAuth::list_nodes`; it needs `list nodes`), kept 30 s and listed again on a miss (≥ 1 s apart), so a node that joined after start is found. Added to static `peers`. An apiserver that does not answer is an unreachable peer (warned, 404, never 500). An unknown `peers_from` refuses the config (`validate` and `StormBlockConfig::load`). Test `integration_peers::a_peer_is_found_among_the_clusters_nodes_even_one_that_joined_after_start` (stand-in apiserver, A joins after B started); README.

### 2026-11-02
- **chore:** #517: kernel set 7.2.13-200.fc44 → 7.2.14-200.fc44. No code change: `stormcentral component initramfs --commit c0112c10` built the initramfs for 7.2.14-200.fc44.x86_64 (its dependency closure over the kernel's modules.dep passed): registry/initramfs:blob-c7ac26d946aa3875 (vmlinuz blob-b82308161ea1790b).

### 2026-10-30
- **docs:** refreshed from the code since 2026-10-23: README "Not built" (EC, grow, live mirror, release, discovery, taken ublk device are built and on main), CLAUDE.md current state (v23.12.0) and pacing note.

## [v23.12.0] — 2026-10-29

### Added
- #350: a system pair (two drives asked for with `system_drive:` as a list of two, each a whole node disk, every volume `mirror:2` across them, either boots alone; health `slabs.pair`) and moving the system (`POST /api/v1/system/move {to}`: the old drive points to the new one, and a boot from it follows and says "set the BIOS boot order"; health `slabs.boot_order`).

### 2026-10-29
- **feat:** #350 (owner 2026-10-08, decided 1B + 2A): a **system pair** and
  **moving the system**. A pair is two drives, each laid as a whole node disk
  (boot area, system slab, data slab), their data slabs naming each other in
  the header `partner` field: asked for with `system_drive:` as a list of two
  mappings (else found as the two drives already holding the node's pair),
  handed to `boot-local --pair-disk` (`--pair-disk-id`). After the flow-over's
  validation every volume becomes `mirror:2` spread at `drive` and is
  resynced onto the second drive, the goldens' two legs compared byte for
  byte, and the second drive gets its own boot area. A volume made on a pair
  is `mirror:2` from its first write. A restore reads a mirror whose primary
  leg's drive is missing from the leg that is here, and keeps a mirror whose
  slot-table slot is a later-generation leg the record names (a resync's
  leg was taken for a newer slot table, dropping the other leg). An install
  over a pair mirrors anything on one drive first, lays both system halves
  again and keeps both data halves; the install plan takes an extent with any
  leg in the data half as kept, not "outside". Health `slabs.pair`
  (`paired`|`degraded`); `/init` boots either drive alone and says a degraded
  pair. `POST /api/v1/system/move {to, from?, force?}` (admin; `GET` its
  state) moves the system onto another drive live and leaves a pointer in the
  old drive's slab headers (`moved_to`, v2 header bytes 168..184, ignored by
  older engines); `stormblock slab moved <drive>`; a boot from the old drive
  follows it, boots the moved system and says `SET THE BIOS BOOT ORDER TO
  <drive>` (health `slabs.boot_order`). Tests:
  `install_tests::a_system_pair_installs_onto_two_drives_and_either_boots_alone`,
  `install_tests::the_system_moves_to_another_drive_and_the_old_one_points_to_it`,
  `slab_report::tests::a_pair_with_its_other_drive_missing_is_degraded_and_says_so`,
  the header round trip, boot-hook pair cases, `tests/initramfs-system-moved.sh`.

## [v23.11.0] — 2026-10-29

### Added
- #295: a live mirror of an in-use volume to a peer engine's NVMe/TCP namespace (`POST`/`DELETE /api/v1/volumes/{id}/mirror`, `mirror` on the volume), for a VM disk's migration and a node's evacuation.

### 2026-10-29
- **feat:** #295 (stormstorage#44, stormcluster#53): a live mirror of an in-use volume to a peer engine's NVMe/TCP namespace. `POST /api/v1/volumes/{id}/mirror {target}` (admin) connects as this node's host NQN, refuses a smaller target, a second mirror or a secret volume, and from then on sends every write to the target under a per-extent lock held across both copies (acknowledged once both have it), makes the target read zeros where a discard unmapped a whole extent, and flushes it with the volume; a background copy walks the extents mapped at the start under the same lock, skips all-zero ones (the target stays thin) and yields to foreground I/O. `GET /api/v1/volumes/{id}` says `mirror {target, state: copying|synced|failed, bytes_total, bytes_remaining, message}`; an error on the target fails the mirror, never the guest. `DELETE …/mirror` waits for in-flight writes, flushes the target and drops it (switch-over and abort). `<data_dir>/mirrors.json` makes a mirror a restart left behind report `failed`. A resize is refused while mirrored. Tests: `integration_mirror` (2: byte-equal at synced and after the stop with a writer and discards throughout; a failing target never reaches the writer; a restart's record), `ci-mirror-verify.sh` (QEMU: a mounted ext2 on ublk written throughout, T equal byte for byte and mounted with every file), the destructive list. Node-level evacuation is this verb per volume, driven by stormcluster.

## [v23.10.0] — 2026-10-29

### Added
- #450: the initramfs leases every other cabled port (address and subnet route only), so the flow-over has an NVMe/TCP path by each NIC; `rd.stormblock.path-nics=off`, `rd.stormblock.path-skip=`.

### 2026-10-29
- **feat:** #450 (the master's A for the owner; held on `wip/450-path-nics` until the pacing lifted, owner 2026-10-28): the initramfs leases every other cabled port, so the flow-over has an NVMe/TCP path by each NIC. Each physical port with carrier, not the uplink and not a bond or bridge port, gets its own DHCP lease (`path.script`).
  - **What it gets:** an address and its subnet route at metric 1024, below the uplink's; no default route, no resolv.conf, no hostname. `arp_ignore=1` and `arp_announce=2` are set.
  - **After switch_root:** the address is kept, and the lease is handed to stormpump in `/run/stormblock/path-nics/<port>.json` to renew.
  - **Opt-outs:** `rd.stormblock.path-skip=` per port, `rd.stormblock.path-nics=off` for all.
  - **Tests:** `tests/initramfs-path-nics.sh` (sh and busybox sh), `ci-path-nics-verify.sh` (QEMU, real busybox DHCP on both ends). docs/storage-network.md.

## [v23.9.0] — 2026-10-29

### Added
- #318: `POST /api/v1/arrays/{id}/grow` grows a RAID-1 into legs made larger (members asked their size again, NVMe/TCP legs identified again) and its dedicated slab with it; new dedicated slabs have room to grow.

### 2026-10-29
- **feat:** #318 (stormstorage#73, volume expand): `POST /api/v1/arrays/{id}/grow` (destructive) grows a RAID-1 whose legs were each made larger. Every member is asked its size again: `BlockDevice::refresh_capacity` (a file its length, a block device `BLKGETSIZE64`, an NVMe/TCP namespace Identify Namespace again, since the initiator read it once at connect). The new room (up to the smallest leg) is zeroed on every leg, the bitmap gets its bits (same chunk; a size needing a larger chunk is refused), the superblocks are written with the new size and the events bumped, then the capacity is served and the array's slab grown. New dedicated array slabs are formatted with fourfold room in their slot table; an older one grows as far as its table reaches and says so (`slab_short`). 409 naming each member and its size when none has room, while a member is out, a rebuild, scrub or replace runs, or for a parity set. A grow cut off after the superblocks assembles at the new size; calling again grows the slab. Tests: `integration_array_pin::an_array_grows_into_its_grown_legs_and_its_slab_follows` (refused, one leg grown still refused, both grown with a writer busy: 127 MiB a member, slab grown, old data intact, a 90 MiB volume in the new room, the legs byte-equal past the superblocks; grown again and cut before the slab, released, assembled by a second engine at 191 MiB, the call grows the slab, then 409, every volume read back), `integration_nvmeof::a_namespace_grown_on_its_engine_is_seen_once_identified_again`, the destructive list.

## [v23.8.0] — 2026-10-29

### Added
- #290: `POST /api/v1/forge/default` puts a node's forge back to its default (forge.json forgotten, `from: default`; the daemon's default is off), so stormcluster needs no copy of `default_settings`.

### 2026-10-29
- **feat:** #290 (stormcluster#16): `POST /api/v1/forge/default` (admin) puts a node's forge back to its default with no copy of it: `forge.json` is forgotten and the engine's default is served now — on a node (`adopt-ublk`) the target with `default_settings` (`from: default`, nothing written, so a later engine with another default applies its own); on the daemon, off. A forge already serving the default (a PUT copy of it) is only relabelled, not restarted; other settings are replaced (the old target stops accepting, its connections finish); a default that cannot be served leaves the node as it was and the file in place. A target the command line or `--config` set up: 409. A repeat changes nothing. Tests: `integration_forge::a_node_goes_back_to_its_default_forge_without_a_copy_of_it` (off → default → on and listening, nothing written, kept across a restart; a PUT copy forgotten; other settings replaced; the daemon off; configured 409), the admin gate in `serve::api` and `integration_destructive`.

## [v23.7.0] — 2026-10-29

### Added
- #296: `POST /api/v1/arrays/{id}/release[?force]` hands an array to another engine with nothing written to its members (no persist, no superblock/bitmap/flush write; the drives closed), for stormstorage's live RAID-head handover.

### 2026-10-29
- **feat:** #296 (stormstorage#33: a RAID head handed to another engine while it is still alive): `POST /api/v1/arrays/{id}/release[?force]` (destructive) lets go of an array **with no write to its members**. Its volumes and its slab are dropped from memory with no persist, slot-table sync or erase; the set is stopped with no superblock, bitmap or flush write and refuses any I/O after (a latch on the array); its member drives are closed. Another engine then assembles it (`POST /api/v1/arrays/assemble`) as if this one had died. 409 while a volume on it is served (exports, LUNs, NVMe namespaces, ublk, vhost) unless `force`, which withdraws them (a published release or a StormFS pin still refuses); 409 while it rebuilds or scrubs, or for a volume with legs off it; 404 when not held here. Test: `integration_array_pin::an_array_is_released_to_another_engine_with_nothing_written` (refused while a namespace serves it, released with force, the members' sha256 unchanged by the release and by this engine's next persist, 404 after, then a second engine assembles it under its own id, clean, and reads every extent back).

## [v23.6.0] — 2026-10-29

### Added
- #299: a ublk device another process stops or deletes is detected, logged and reported (health `ublk_lost`; `failed` for a boot device, else `degraded`); its server lets go of it (the other DEL_DEV no longer hangs) without a STOP/DEL of its own; a new attach replaces it.

### 2026-10-29
- **feat:** #299 (stormraid's test deleted pvetest1's /dev/ublkb0 on 11.82; the node's ext4 then gave EIO and nothing said why): a ublk device this engine serves that another process stops or deletes is detected (its queue commands aborted while the engine is not stopping it itself), logged at ERROR naming the device, volume and mount, and reported in health `ublk_lost` (status `failed` for a boot device, which cannot be given back to a mounted filesystem, with a console FATAL; `degraded` otherwise). Its server lets go of the device at once (the other process's DEL_DEV waits for that; before, it hung) and sends no STOP_DEV/DEL_DEV of its own for that id, which the kernel may already have given another device; the next attach of its volume makes a new device. Tests: `ublk::tests::a_device_taken_away_is_listed_once_until_it_is_served_again`; `ci-ublk-qd-verify.sh` `taken` (QEMU, kernel 7.2.11: `examples/ublk_take` plays the privileged pod, STOP+DEL of an attached device; health degraded with it in `ublk_lost`, the ERROR logged, a new attach got the same id back and reads, the old server did not tear it down, the entry cleared). Test pods' access to /dev/ublk-control is stormcentral#932.

## [v23.5.0] — 2026-10-29

### Added
- #104: multicast appliance discovery. An engine serving boot claims answers a query on 239.255.42.99:7448 with its API's URL; `stormblock discover`; `/init` asks only with `rd.stormblock.discover=on` and tries what answered last.

### 2026-10-29
- **feat:** #104 (master's decision B): a node can find its appliance on a network nobody prepared. An engine serving boot claims (forge mode on, daemon or `adopt-ublk`) answers a query on 239.255.42.99:7448 with one line of JSON, its API's URL (the advertised host, else the address its reply leaves from); `stormblock discover` asks on every IPv4 interface and prints each URL once. `/init` asks only with `rd.stormblock.discover=on` (off by default: an answer is unauthenticated) and tries what answered **last**, after every configured source, asked `/api/v1/health` like the rest. Tests: `mgmt::finder::tests` (2), `tests/initramfs-no-appliance.sh` (+5: not asked without the switch, found with it, a configured boothost first, nothing answering said), `ci-finder-verify.sh` (QEMU, kernel 7.2.11, a virtio NIC: forge off silent, on answered `http://10.0.2.15:9098`, its health answers).

## [v23.4.0] — 2026-10-29

### Added
- #159: erasure coding `ec:K+M` (Cauchy Reed-Solomon, M 3–4, K+M ≤ 24, 8+3 by default), **off by default** (`[redundancy] erasure_coding`): until a node turns it on, `ec:K+M` answers 409 and nothing a node writes changes.
- #390: `examples/shelf_raid6_test` and `ci-shelf-raid6-verify.sh`, the shelf test's harness.

### Fixed
- #390: a repairing RAID-6 scrub puts a single bad strip (data included) right from the two parities, instead of rewriting parity over a flipped data block.

### 2026-10-29
- **feat:** #159 step 2 (decision A; merged at the owner's word, 2026-10-28): **erasure coding** `ec:K+M`. Reed–Solomon over a Cauchy matrix, so any M of the K+M members and legs, mixed, are recovered. M is 3 or 4, K+M at most 24, 8+3 when no width is given (`ec`), 16+4 at scale.
  - **Write and rebuild:** read-modify-write by delta, as for RAID-5/6; rebuild, resync, verify and scrub recompute every leg.
  - **RAID-5/6 unchanged:** one or two legs keep P and P+Q, their coefficients and their code (decision 2a). Their GF(2^8) multiply uses the RAID engine's SIMD (same bytes).
  - **Off by default:** `[redundancy] erasure_coding = true`; until then `ec:K+M` answers 409 on create and restripe. Every EC volume's format-2 header carries its scheme (`S`, code 1), which step-1 engines refuse.
  - **Tests:** every erasure pattern for 8+3, 16+4, 2+3 and 20+4; deltas equal a recompute; an `ec:4+3` volume losing two members and a leg, read back and rebuilt; the gate and a restart. docs/redundancy.md, README.

### 2026-10-29
- **fix:** #390: a RAID-6 scrub with `repair` recomputed P and Q from the data, so a block flipped on a *data* member (written through the drive's own path: T10 PI regenerates its tags, so only parity can tell) was baked into the parity. A scrub now finds the one bad strip of a stripe from the two parity differences (raid6check's rule: P alone, Q alone, or data strip `z` where `Q' = g^z·P'` at every byte), rewrites it (data included) and counts it repaired; two bad strips are reported and left; a resync of dirty chunks after a cut still recomputes parity from the data. Tests: `parity::…a_single_bad_strip_of_a_raid6_stripe_is_located`, `raid::tests::a_scrub_puts_a_flipped_data_strip_right_from_the_two_parities` (an 11-wide set).
- **test:** #390: the shelf test as a harness, `examples/shelf_raid6_test` (`run`, `writeloop`, `verify`), the owner's plan against an engine's API: 4K + PI drives only, two RAID-6 sets of 11 and 2 spares (`POST /api/v1/shelves`), filled half and read back, one drive lost per set (rebuilt, timed), two lost in one set (readable), a third refused, new spares, a flipped block found and put right, a full scrub timed, both sets busy, one while the other rebuilds; power cuts mid-write and mid-rebuild by its caller. `ci-shelf-raid6-verify.sh` runs it in QEMU on 28 scsi_debug drives at 4096 + PI type 1. It runs as it is on the Dell's DS224C once its drives are inducted.
- **chore:** the unused `flow_boot_grace()` (since #448) removed: it was a build warning.

## [v23.3.0] — 2026-10-29

### Added
- #389: health's `slabs.items` say each local slab's `logical_block` and its drive's T10 PI `integrity` profile; the engine checked on PI type 1 drives at 4096 and 512 (`ci-pi-verify.sh`).

### Changed
- #448: an install boot's flow-over waits at most 20 s for the node's boot (`STORMBLOCK_FLOW_INSTALL_GRACE_SECS`), not 90; a resumed flow-over keeps 90.

### 2026-10-29
- **perf:** #448: an install boot's flow-over waits at most 20 s for the node's boot (`STORMBLOCK_FLOW_INSTALL_GRACE_SECS`), not 90 s. A booting node is never still for #278's 10 s quiet window (sbregistry and the probes poll the API), so the wait always ran to its bound: on pve 90 of the 127 s from the claim to `laid` (12.27, and every pve install since: `Flow-over: starting after 90.2s (the boot grace of 90s ran out)`). The grace was for a reboot during a flow-over on the Dell's SMR disk; since #410 the flow-over paces itself on the foreground's measured latency. A resumed flow-over keeps 90 s (`STORMBLOCK_FLOW_BOOT_GRACE_SECS`). The first boot's own time to Ready was never the engine's (stormcentral#891 measured after `laid`).

### 2026-10-29
- **feat:** #389 (owner: "can we support 4096 with pi?"; steps 1 and 2): the engine on T10 PI type 1 drives. It needed no change on the I/O path: the block layer's `T10-DIF-TYPE1-CRC` profile generates and checks the tags on every I/O, and the engine follows the drive's logical block, its volumes 4096 (a 4Kn drive takes them whole, no read-modify-write). Health's `slabs.items` now say each local slab's `logical_block` and its drive's `integrity` profile. `ci-pi-verify.sh` (QEMU, kernel 7.2.11, scsi_debug `dif=1 dix=1` at 4096 and at 512): the profile and block, a data slab formatted on the drive, 32 MiB through a ublk device read back equal, an ext4 claim mounted, written, mounted again and read back, health, no protection error in the kernel log: ALL PASS. `docs/durability.md` says how PI fits with the engine's own checks (no per-block checksums: PI is the only per-block check, below the kernel). Step 3 (PI from the engine's buffers, io_uring integrity) is #511.

## [v23.2.0] — 2026-10-29

### Added
- #505 step 1: io_uring rings with SINGLE_ISSUER + DEFER_TASKRUN (a plain ring when refused); ublk batch I/O on the devices this engine attaches when the kernel offers it; PER_IO_DAEMON's split queues (`STORMBLOCK_UBLK_QUEUE_THREADS`); offered/used features in the log and health `ublk_features`.
- Health `fds` (`{open, limit}`, #510).

### Fixed
- #510: an engine ran out of file descriptors after ~805 ublk attach/detach cycles: every export's runtime stayed listed for `/debug/tasks`, with its fds, for the life of the process. Unlisted with its export now; a serving engine raises its soft fd limit to the hard one.

### 2026-10-29
- **fix:** #510 (pvetest1, 12.58): the engine ran out of file descriptors after ~805 ublk attach/detach cycles in 5 h; then every export, the NVMe listener, state writes and HTTP accepts failed with EMFILE. Found: every export (and every adopted boot device) registered its runtime's `Handle` for `/debug/tasks`, and nothing removed it: the list was pruned only by a dump, and dumps are on demand since #365. A `Handle` keeps its runtime's I/O driver open: 4 fds per export, for the life of the process. Now `register_runtime` returns a guard that unlists the runtime when dropped, before the runtime goes; a runtime that fails to start says its server exited. Health `fds` (`{open, limit}`), a WARN past 80 %; a serving engine raises its soft fd limit to the hard one at start. Tests: `fdlimit::tests::a_registered_runtime_dropped_gives_its_fds_back` (50 runtimes; with the registration kept, as before: 200 fds left); `ci-ublk-qd-verify.sh` `fd-cycles` (QEMU, kernel 7.2.11: the engine's fds 40 before 40 ublk attach/detach cycles, 40 after) and `fd-health`.

### 2026-10-28
- **docs:** #421: the 12.18 first-boot slowdown is gone. Re-measured from the pve consoles of 2026-10-28/29 (engine v23.0.4): `root ready` 7.3 / 7.0 s (12.16: 26.0 / 26.4 s), system-half flow-over 17.5 / 4.8 s at 160–389 MB/s after the boot grace (12.16: 77 / 70 s). No code change.

### 2026-10-28
- **feat:** #505 step 1 (master's decision: all of it, in order). io_uring rings with `SINGLE_ISSUER` + `DEFER_TASKRUN` (`drive::ringsetup`: each ublk queue's ring and each O_DIRECT drive's, the latter now built on its own thread, since the kernel takes the creating task as the only issuer), a plain ring when the kernel refuses them, `STORMBLOCK_URING_PLAIN=1` for measuring. ublk **batch I/O** (`UBLK_F_BATCH_IO`, Linux 7.0; `drive::ublk_batch`): PREP_IO_CMDS once with every tag's buffer, a multishot FETCH_IO_CMDS into a one-entry provided buffer ring (incremental), one COMMIT_IO_CMDS for every request finished since the last, partial commits sent again; asked for on the devices this engine attaches when the kernel offers it, not on recoverable boot devices (a successor of another build, #189, would have to serve them in batch mode) unless `STORMBLOCK_UBLK_BATCH=always`; `=0` off. Health `ublk_features`: offered, used, rings tuned/plain; the log says both per device. PER_IO_DAEMON (#505): with no batch I/O, `STORMBLOCK_UBLK_QUEUE_THREADS` (1–8, default 1) splits a queue's tags between that many threads, each with its own ring. Found in 7.2's driver: BATCH_IO and PER_IO_DAEMON are exclusive (ADD_DEV drops PER_IO_DAEMON), and the kernel grants PER_IO_DAEMON, BUF_REG_OFF_DAEMON and SAFE_STOP_DEV on every device without being asked. Measured in QEMU (kernel 7.2.11, `ci-ublk-qd-verify.sh`, a fast disk, 16 readers × 4000 sequential 4 KiB O_DIRECT reads): the first single runs looked like a gain (829 vs 1099 ms), but five rounds a mode on one build VM put tuned + batch at ~1690 ms (3060 ms engine CPU), the engine as before at ~1700 ms (3120 ms) and four threads a queue at ~1510 ms (2630 ms), each mode's rounds spread 879–1770 ms: **no difference a build VM can measure**. The numbers that count are stormcentral's perf stage on pve and the Dell. Every check of the script passes in all three modes. Tests: `ringsetup`, `ublk_batch` (the commands against the uapi, the SQE fields), `ublk::feature_masks_read_by_name`.

### 2026-10-28
- **chore:** #509: kernel set 7.2.11-200.fc44 → 7.2.13-200.fc44. No code change: `stormcentral component initramfs --commit a3c1805b` built the initramfs for 7.2.13-200.fc44.x86_64 (its dependency closure over the kernel's modules.dep passed): registry/initramfs:blob-435b5da9a08d6cf9.

## [v23.1.0] — 2026-10-28

### Added
- #291 (stormcluster#14/#21): a release erase. `POST /api/v1/release` (admin) records a ticket; at the next boot from the node's own disk everything the node holds for its cluster is erased (overwritten once), the release's goldens, `system-data` and the node's declaration kept, the release's unsealed volumes laid again fresh. `GET` the ticket and report, `DELETE` cancels; health `release`.

### 2026-10-28
- **feat:** #291 (stormcluster#14/#21; decided 1B, master for the owner): a release erase, everything a node holds for its cluster overwritten once, at the next boot. `POST /api/v1/release {erase?, force?, dry_run?}` (destructive) answers the plan and records a ticket, captured to `stormblock-state` before the answer (409: no state volume, a flow-over moving, a remote host attached unless `force`); `GET` the ticket and the last report, `DELETE` cancels; health `release: pending`. At the next boot from the node's own disk, `boot-local` runs it before the root is resolved: keeps the release's sealed goldens and `system-data`; lays the release's unsealed volumes again as fresh clones of their goldens (new identities, no image copy); erases everything else, unmarked included, every freed slot `Erasing` at least `once` and overwritten by the successor's eraser (`/api/v1/erasures`). The node's declaration (`stormcos.toml`'s `[node]` and `[network]`, not `[cluster]`; install-node.toml, install-config.yaml, the ssh keys) is saved in the ticket first and written into the fresh `stormcos-state`; `release-report.json` in the fresh `stormblock-state`. A cut repeats the run (the state volume is laid again last, through a temporary name). `src/release_erase.rs`, `mgmt/api/release_erase.rs`; tests `cli::release_erase_tests::…`, `integration_destructive::a_release_erase_is_planned_…`, the declaration unit; docs/erase.md, README, auth.md. Merged to main at the owner's word (2026-10-28: "Hardware ones and multi-node ones should be working").
- **chore:** #508: kernel set 7.2.10-200.fc44 → 7.2.11-200.fc44. No code change: `stormcentral component initramfs --commit f8b965b5` built the initramfs for 7.2.11-200.fc44.x86_64 (its dependency closure over the kernel's modules.dep passed): registry/initramfs:blob-aafea1b1d512d74b.

## [v23.0.4] — 2026-10-28

### Changed
- #480: every git dependency pinned by commit (`rev`), not tag: mkfs-ext4 and fio-ext4 (v1.8.2) join mkfs-xfs and fio-xfs. Same code as v23.0.3.

### 2026-10-28
- **build:** mkfs-ext4 and fio-ext4 pinned by `rev`, not tag (#480): mkfs-ext4
  `14d5af82…` (v4.1.1's commit) and fio-ext4 v1.8.2 `7a13228c…`, which pins
  its own mkfs-ext4 by the same rev (fio.ext4.rs#17), so one copy resolves.
  Same code as before (fio-ext4 1.8.1 → 1.8.2 changes only its pin).
  Every git dependency is now pinned by commit.

## [v23.0.3] — 2026-10-28

### Fixed
- #502: a detached ublk device holds its volume until its server has exited, and a detach answers only then, so a delete never runs under a device still serving reads; a detach of a device held open exclusively (a mount being made) is 409. server1 12.54's cilium root read a deleted volume (EIO) that way.

### 2026-10-28
- **fix:** #502 (server1, 12.54): after the reboot a cilium init container's root mount failed with EIO, `ublk read …: volume 2f9eb851 has been deleted`, and cilium-agent never started (stormcos#626). Found: the kubelet's VolumeRegister gave up after 30 s while stormpump's mount of the freshly cloned root was still being made on the SMR disk, and its `destroy` detached and deleted the root. The detach checked only the mount table, where a mount appears once it is made, and let go of the volume's hold as soon as it told the device's server to stop; the delete then went through while the device still served the mount's reads. Changed: a detached ublk device holds its volume (`ublk device … being stopped`) until its server's thread has exited (the thread itself releases it before it says the device is gone, so a delete right after a detach is never refused by that device), so a delete in between answers 409 on every path; `DELETE /api/v1/volumes/{id}/attach` (and a `/v1` delete, and a peer detach) answers once the device is gone (bounded at 10 s); a detach of a device held open exclusively (a mount being made) is 409 like a mounted one. Durability rule 20. Tests: `ublk_export::tests::a_detached_device_holds_its_volume_until_its_server_exits`; `ci-ublk-qd-verify.sh` `mount-detach` (QEMU: the slab suspended so a mount hangs; detach and delete 409 during it, the mount completes, no read of a deleted volume; after the unmount a detach then a delete at once: 200, 204, the device gone).
- **chore:** #501: kernel set 7.2.9-201.fc44 → 7.2.10-200.fc44. No code change: `scripts/build-stormblock-initramfs.sh` takes the release kernel's modules (golden-modules-d9aa1db5ceca) and its closure check passes; `stormcentral component initramfs` at d23aab5 built registry/initramfs:blob-4c5c1fdffec8beda for 7.2.10-200.fc44.x86_64.

### 2026-10-22
- **fix:** #500 (server1, 12.52): an install boot printed `slab 71ddf1c0 not attached: 80 extent(s) of 18 volume(s) … mapping dropped: cilium (16), … cilium.golden (16), coredns …, fastetcd …` and the reboot then failed on cilium-agent (stormcos#626). Found (console and stormcentral's syslog, logcast #477): the 18 volumes are exactly the old release's strays (#369) the install deletes right after and lays again from the claim; 71ddf1c0 is an earlier release image's appliance slab, never attached again. 12.49 (v22.3.0, passed) printed the same (slab 88cde524, 83 extents of 20 volumes) in a SOL gap. The reboot's restore dropped nothing, and the flow-over validated 2786/2786 extents: nothing the node kept lost a mapping, and cilium's failure is not the engine's (rustkube#185). Changed: `adopt_slabs_going` takes the volumes the caller deletes; the install names its strays, so their drops are said at INFO as theirs and the console's WARN is kept for a volume that stays. Health `lost_mappings` (new): extents a restore or adoption dropped from volumes still here, by volume; left out when none. Tests: `volume::tests::what_a_volume_on_its_way_out_drops_is_not_a_loss`; `install_tests::a_release_volume_with_extents_outside_the_data_half_does_not_stop_an_install` now gives the stray an extent on a slab not attached at the install, and asserts no `not attached` WARN and no lost mapping (with the strays not named, it fails with server1's line).
- **docs:** #499: the +30 s pve install time since 12.51 is not the engine's. Measured by phase from pvetest2's consoles: the 12.50 → 12.51 stormblock diff is #393 only (nothing on the install path); from ~15:00 UTC the VM disk's writes slowed 10× mid flow-over and the #410 pacing then paused 6–30 s, the validation's reads too. Master's decision A: no engine change; the host's storage is stormcentral#1078.
- **fix:** #392 (stormcentral-compliance-operations#8): the NVMe/TCP targets (the engine's and `stormboot-serve`, one reader in `stormblock_nvmeof::pdu`) hold a host to the transport specification.
  - Lengths are checked before any body is read: a capsule shorter than its header and digest used to underflow `plen - hlen - 4`. Each type's header length, data offset and padding, and DATAL against what H2CData carries, are checked too.
  - Digests: the digest flags must be the negotiated ones. H2CData's header digest is checked; it was skipped as padding. Data digests on capsules and H2CData are checked; they were read and dropped. A data digest mismatch fails the command with Transient Transport Error (0x22) and the connection goes on; a header digest mismatch is fatal.
  - Each H2CData is matched to its R2T: command, transfer tag, in-order offset, at most MAXH2CDATA, within the R2T, and LAST_PDU exactly on the final one. H2CData with no R2T outstanding is fatal; it was dropped before.
  - A fatal error is answered with a C2HTermReq (status, field offset, the PDU's header) before the close. An H2CTermReq closes quietly. An ICReq with PFV ≠ 0 or HPDA ≠ 0 is Unsupported Parameter. A controller's PDU from a host is refused.
  - Also fixed: C2HData's `pdo` did not count the header digest.
  - Tests:
    - `pdu::tests` (every refusal, digests, padding, the R2T rules, the C2HTermReq's bytes);
    - `integration_nvmeof` (an R2T answered in two PDUs lands; six ways of not answering it, H2CData with no R2T, a controller's PDU and a short capsule each end with a C2HTermReq naming the field; an H2CTermReq closes);
    - `ci-nvme-hosts-verify.sh` (the Linux kernel: 1 MiB R2T writes, and a connection with header and data digests: ALL PASS, 18 checks);
    - `ci-bootserve-verify.sh` and `ci-ana-verify.sh` ALL PASS.
- **BREAKING:** #393 (stormcentral-compliance-operations#8): `POST /api/v1/images/build` and `/api/v1/images/convert` wrote, as the engine's own user, to any absolute path a node-token caller named. Both are destructive now (the admin token, or a Kubernetes bearer allowed `destroy`, like `/api/v1/pallets/gpt`), and `out` is either a file inside the images directory (`[images] dir`, new; by default `<data_dir>/images`, made on first use: no `..`, the parent resolved through every link and still inside, no link, device or directory already at the name or at the `.raw.img` beside it) or a ublk device this engine created by an attach (raw only, not mounted; an adopted boot device such as the root is not one). Anything else is `400` before a byte is written. `/inspect` only reads and stays ordinary. Callers: stormcos's `publish-to-forge.sh` writes onto an attached ublk device (still allowed, needs the admin token through sbregistry); sbregistry's `out` must be inside the images directory or such a device. Tests: `mgmt::api::images::tests` (inside, outside, relative, `..`, a link out of it, a link at the name and beside it, a directory at the name, the configured directory and none; an attached device raw only, an adopted one and an unknown one refused), `serve::api::…::building_or_converting_an_image_is_destructive_and_inspecting_one_is_not`, `integration_destructive::an_image_is_built_by_the_admin_into_the_images_directory_only` (node token 401; outside, `..` and the root's device 400 with nothing written; inside built; a conversion out of it 400).
- **feat:** #497 (stormbootx#167's `maint` command): a boot claim with `"image": "maint"` answers this host's own clone of `boothost/maint`'s sealed target (baremetalservices' ESP + UKI maintenance disk), named `maint-<host>`, bound to the host's NQNs like any boot clone. The next maint claim releases the last one, through the same guards as boot clones, so two machines in maintenance never share one. The reply's intent is `maint`. The host's own boot clone, host golden, assignment and intent are not touched. No `boothost/maint`: 404; any other image: 400. `maint` joins `default` as a boothost name that is no host: never listed or resolved, refused as a host name or alias, and refused as a claim by name. Test: `integration_synonyms::a_maint_claim_gives_each_host_its_own_clone_of_the_maintenance_image`.
- **build:** #480: `mkfs-xfs` and `fio-xfs` are pinned by `rev` (b635843c…, a72b29fc…: v0.3.0's commits, what `Cargo.lock` held), not by tag, which can be moved. Nothing built changes. `mkfs-ext4` and `fio-ext4` move together once fio-ext4 pins its own `mkfs-ext4` by rev (glennswest/fio.ext4.rs#17): to Cargo a tag and a rev of one commit are two sources, so moving one side alone builds two copies.
- **chore:** #492: main's head is the next release, and 12.39 staged c2fdcce, a `WIP(#474)` pause point committed on main. `.githooks/pre-push` refuses a push that would leave main's head on a commit whose subject starts `WIP` (enable it per checkout with `git config core.hooksPath .githooks`; `STORMBLOCK_ALLOW_WIP_MAIN=1` overrides). A finished head with WIP commits inside it, and a WIP head on a `wip/` branch, push as before. `check.sh` gains stage 0: a `WIP…` head is not done and fails (`CHECK_ALLOW_WIP=1` checks it anyway), and the hook's own test, `tests/githooks-wip.sh` (6 checks), runs there. CLAUDE.md states the rule.
- **feat:** #494 (stormbootx#167): a host's pending command, beside its intent, for a machine whose BMC answers nothing. `PUT /api/v1/synonyms/boothost/<name>/command {command, args, id?, issued?, by?, host?, sig?}` (admin): the verb is one of stormbootx's (`reboot`, `poweroff`, `boot-next`, `install`, `local`, `retry`, `hold`, `inventory`, `format`, `maint`). The id grows per host: minted when not given, refused (409) at or below one the host has had. `issued` defaults to now, a `host` given must be the host's own name, and `sig` is kept as given (stormbootx checks it, Ed25519). `GET …/command` (open, by name or alias such as the MAC's 12 hex digits) answers the pending one, or a 404 with `next_id` and the last result. `POST …/command/done {id, result}` (open) clears the pending one with that id and keeps the result as text (16 KiB); the id already done answers again (stormbootx's "taken before"), and any other id is a 409. Kept on the host (`synonyms.json`; `GET /api/v1/boothost/<name>` shows `command`). The same routes in `stormboot-serve`, with no token. The rules are the crate's `stormblock_nvmeof::command`, shared by both. Tests: the crate's command units, `integration_synonyms::a_machines_command_is_put_by_the_admin_read_open_and_reported_done`, `integration_bootserve::a_hosts_command_is_put_read_and_reported_done`, `serve::api::…::a_command_is_read_and_reported_open_and_put_by_the_admin`. The maintenance image a `maint` command boots is #497.
- **fix:** #491: under a write load, the engine's API calls waited seconds for the volume manager. The serve reconciler's counters (every pass) and its reap listed volumes with the manager held. A listing asked each volume for its name under the volume's own lock, which an allocating write holds across its I/O, and took the extent map's read lock once per volume behind its writers. So every clone, delete, fsck and attach queued behind the busiest volume's writes. Names are now read from a copy kept on the volume handle (`set_name` keeps it with the record on a rename), and a listing reads the extent map once. Measured with `ci-stress-probe-verify.sh` (new: the engine in QEMU on one throttled disk, 60 MB/s and 200 IOPS; a claim's start clean and while another mounted claim is rewritten with `dd bs=4M count=128 conv=fsync` in a loop): the start went from 35× (35 s against 1 s; clone 12–29 s, delete 7–14 s, lock-wait 4–15 s) to 4× (4.1 s; clone 0.7 s, delete 0.25 s, lock-wait 0). What is left is the probe's own I/O at the disk: the mount takes 1.7 s. A per-drive bound on large writes in flight (1–8 MiB) did not change that, and was not kept; nor did the engine's flushes, p99 99 ms. Test: `volume::redundancy_tests::a_listing_waits_on_no_volumes_lock` (a listing answers while a volume's lock is held, and a rename shows; with the fix reverted it timed out at 2 s).
- **SAFETY-RELEVANT:** #490 (decided A, master for the owner, 2026-10-22): a flow-over whose sources are held for #412's validation no longer reads each copy back as it writes it (#239's read-back). The validation is the check, and stays mandatory on every flow-over: it compares every moved extent with the appliance by sha256, repairs a mismatch from it or points the maps back at it, and holds the appliance's copy until it passes (durability rule 17). What changes: until the validation runs, the node can read a copy that a drive acknowledged without writing. The validation still finds and repairs it before any source is let go. A move with no hold (a drain, a rebalance) still reads every copy back; `STORMBLOCK_FLOW_READBACK=1` brings the flow-over's back. Measured with the rate model on a disk-bound destination (one actuator, 60 MB/s, 10 ms seek; `ci-flow-rate-model.sh`, two runs each): read-back 28–30 s → 0, the copy 75–79 s → 47–57 s for 1.5 GB; the validation's own 47 MB/s unchanged. Tests: `a_held_flow_over_skips_the_read_back_and_the_validation_catches_a_lying_drive` (a drive that acknowledges a write it did not make: no copy read back, the move succeeds, the validation finds the extent, repairs it, the golden reads as written, then the sources go); `a_flow_over_without_a_validation_reads_every_copy_back`.
- **feat:** #490: the flow-over's progress line splits `copy` into where its time went: `read` (the sources, from the appliance over NVMe/TCP), `write` (the copies) and `read back` (each run read back before any map names it, #239). server1's 23 MB/s onto its ST2000DM008 (drive-managed SMR) gave only `copy`; the next install says which of the three it is. A window now reads its later sources while it writes the earlier ones (a run is at most half the window; `STORMBLOCK_FLOW_OVERLAP=0` restores the old order, for measuring). A rotating destination is written in 64 MiB runs in a 128 MiB window (`STORMBLOCK_FLOW_RUN_MB` still wins). Measured with the rate model on a disk-bound destination (one actuator at 60 MB/s and a 10 ms seek, `ci-flow-rate-model.sh`, two runs each): for 1.5 GB, the source reads took about 1 s, the writes about 28 s and the read-backs about 28 s, in every arrangement. So on such a disk the copy runs at most half the disk's rate, whatever the order, and the overlap and longer runs change little. Dropping the per-run read-back, since #412's validation reads every moved extent anyway, is the owner's decision (#490). The model also takes `FLOW_MODEL_DEST_MBPS` and `FLOW_MODEL_DEST_SEEK_MS`.
- **fix:** #496: `POST /api/v1/volumes/{id}/fsck` read a mounted volume block by block over time, with its journal not replayed. 12.43-flowsdn on pvetest2 reported `flowsdn-state: dir-block-csum directory 14 block 0` that way, beside the "live mount" findings it always shows. A directory block's checksum is seeded from its inode's generation, and the two were read from different moments. Without its journal a mounted filesystem's home locations also mix transactions. A check without `repair` now reads what the next mount would find: a point-in-time snapshot (the volume's writes in flight land first), its journal replayed, its orphans released and the superblock's free counts summed from the group descriptors on the snapshot (all three as a mount does), then the read-only check. The snapshot is deleted after. `view` says which (`snapshot`, `sealed`, `live`); `?live=true` reads the volume itself, as before. Tests: `integration_fstemplates::volumes_can_be_checked_and_repaired_in_place` (snapshot, the volume's bytes untouched, nothing left, live, sealed); `ci-ublk-qd-verify.sh` `fsck-snapshot` (a real kernel's ext4 mounted under directory churn: checked 10 times each way, every snapshot check clean, clean after the unmount, no snapshot left).

### 2026-10-21
- **BREAKING:** #478: **the default system drive changed** (owner, 2026-10-21). With nothing named, an install takes the machine's **first drive**: the first non-removable, non-USB drive in controller and port order (PCI hex, ata2 before ata10, own shelves before external, then the bay), said with why. #351 stopped there instead. Old stormcos installs, slabs and partitions on the chosen drive are taken over, its data half kept (#311). A RAID member (stormraid, md/ZFS) is left. Two drives with older installs (server8) take the first.
- **feat:** #478: `system_drive:` in the install-config (the media's, else forge's per-host one) chooses the drive per machine: `serial`, `wwn`, `model`, `shelf` + `bay`, every key given matching. It outranks the drive the node is on now and is the only drive taken (no #402 split). A data half elsewhere is said and left for stormdrive's move-system. No match, several, a device name or an unknown key STOPS (verdict `ambiguous`) and names every drive by shelf, bay, model, serial and size. After an install, the system-data block records the choice as stormdrive's designation when stormdrive has none. Tests: `tests/initramfs-boot-hook.sh` (+30), `tests/initramfs-system-data.sh` (+4), `ci-first-drive-verify.sh` (QEMU, real sysfs: NVMe, virtio-scsi, AHCI ports, USB). The drive taken and why (`system_drive (…) in <file>`, `this machine's first drive (no system_drive set)`, `rd.stormblock.slab= names it`, `it carries this node`) is the `taken` verdict's reason, served by health's `slabs.local_disk`, so the app shows it back.
- **fix:** #493: a container root deleted while its ublk device was coming up (pvetest1 12.42: the kubelet's startup sweep deleted ctr-ct-00000005/06/08 the moment it was attaching them) left the attach serving a device over a volume that was gone, and the mounts got EINVAL, ENXIO or EUCLEAN. The attach held the volume only once the device was ready. Now the hold is taken when the device starts, the delete re-reads the holds right before it removes the volume, and an attach whose volume went first takes its device down and answers 404 (`/api/v1/volumes/{id}/attach`, `/v1`). Found by the QEMU race: the attach also answered before its device was live. A device of the same number just deleted can leave its `/dev/ublkbN` node behind for a moment; the attach took that node for the new device, and opening it gave ENXIO, one of pvetest1's errors. The attach now waits for START_DEV to have returned (`UblkServer::is_live`) as well as for the node. Tests: `ublk_export::tests::a_volume_is_held_while_its_device_comes_up`, `volume::tests::a_delete_is_refused_by_a_hold_taken_while_it_waited`, `ci-ublk-qd-verify.sh` `attach-delete-race` (a real kernel, 30 attaches raced by deletes: each ends with the delete refused and the clone mountable, or the attach 404 and nothing left); durability rule 19.
- **fix:** #487: deleting a volume while a write to it was still copying a shared extent let go of the shared slot twice. The delete took the clone's reference, then the copy-on-write released the old slot again once it had remapped. The golden's slot was freed (secure delete overwrites a freed slot) while the golden still mapped it, and #370's check refused every later clone. server1 12.40 lost the cilium golden that way when the kubelet deleted a root stormpump was still mounting, and the cilium agent never started (stormcos#626). A delete now holds the volume's write gate (every write and discard holds it shared), so the writes already in flight land first, and refuses the volume after, so a write queued behind it fails. #370's check now tells a slot recorded as another volume's (a restart gives it back) from a slot that was let go (its bytes may be overwritten: the golden must be laid again). Tests: `integration_golden_counts` (a delete beside a copy-on-write in flight: without the fix it fails with server1's exact error; clones deleted at once, many at once, syncs beside them), `volume::tests::a_golden_slot_let_go_under_it_is_refused_and_named_so`; durability rule 18.
- **docs:** #485: the 12.39–12.42 pve slowdowns measured by phase. No stormblock commit since 27f46fe adds time:
  - initramfs root ready: 6.8–10.3 s on the install boot on every release (12.42 pvetest2 6.8 s, the same as 12.38);
  - flow-over: same rate, 12.42 13 s as 12.38;
  - claim API (`ci-cold-claim-timing.sh` on the five releases' commits): lookup 4–6 ms, clone 21–38 ms, main the fastest.

  pvetest1 12.42's 73 s install boot slowed every I/O, while pvetest2 ran the same code minutes later in 6.8 s. Nothing reverted.
- **feat:** #474: `stormboot-serve` and the `stormblock-nvmeof` crate (`crates/nvmeof-target`). A laptop (macOS, Windows, Linux) boots nodes from one local image file over NVMe/TCP, offline: one subsystem per named host (`<nqn>:host:<name>`, admitting only `nqn.2026-09.lo.storm:host-<name>`), a copy-on-write overlay per claim (the image is never written; Write Zeroes and Deallocate take no room; removed at stop), and the boothost health/intent/claim/installed calls stormbootx and the initramfs make, answered as forge answers them. The engine's NVMe/TCP wire code (PDUs, fabric, discovery, DH-HMAC-CHAP, Identify) lives in the crate and is re-exported, so the two cannot drift; its Identify answers are byte for byte those before the move (`ci-nvmeof-identify-same.sh`). Tests: the crate's own, `integration_bootserve`, `cli::boot_claim_wait_tests::a_node_claims_and_opens_its_image_from_stormboot_serve`, `ci-bootserve-verify.sh` (the Linux kernel as the node), `ci-bootserve-cross.sh` (darwin x86_64/aarch64, windows-gnu).
- **test:** `target::nvmeof::tests::concurrent_adds_never_share_a_namespace` uses a subsystem of its own: NSID high-water marks are process-wide (#96), and under plain `cargo test` another test's adds started it above 1.
- **feat:** #477: the initramfs's log over the network. `stormblock logcast` (new subcommand) starts right after /init's console fan-out. It follows /init's own lines (now also kept in `/run/stormblock/init.log`: the fan-out's tee runs for one console too) and every line of the engine's `engine.log`. The console's collapsed copy of the engine's lines in `init.log` is dropped (`--console-copy`), so the network gets them once and whole. Lines wait in memory (at most 100,000 lines, 16 MiB) until a destination has a route and the node has a name. Then they go out in order with the time they were read, as stormcast frames (crate `stormcast`, pinned at 3cec734), to the group 239.255.42.1:5514 and to the collector named by `stormpump.syslog=` on the cmdline, else by `syslog:` in the media's or forge's install-config (port 514 when bare; `off` sends nothing). Each destination keeps its own place in the backlog, so a collector named late gets the boot from its first line. logcast stops before switch_root after sending what is left. Tests: `logcast::tests` (4), `tests/initramfs-logcast.sh`, `tests/initramfs-console.sh` (+7), `ci-logcast-verify.sh` (QEMU: a collector on the host and the group in the guest's pcap).
- **fix:** #475: server1 (X9, ST2000DM008 drive-managed SMR) after its 12.37 reboot: every container-root clone took 10–20 s (2.4–4.4 s on first boot), deletes 11–21 s, and the cilium agent waited 12.5 min for its init containers' roots. Three things: (1) a clone and a delete read the volume's slot-table pages with the volume manager held, so a read queued behind the disk held every other API call; they now read before the manager is taken (`VolumeManager::preread_unlocked`, `create_snapshot_deferred_preread`, `delete_volume_preread`; the read is checked again under the locks by its epoch, #438). (2) The serve reconciler's delete of an ephemeral volume persisted (every slab flushed) with the manager held (10.5 s there): deferred and made after it is let go. (3) #384's golden check and the digester read every golden off the disk beside it: they now wait for the node's I/O to settle before starting (10 s still, at most `STORMBLOCK_GOLDEN_CHECK_GRACE_SECS`, 120), wait before each read while an API call that changes something is served and for `STORMBLOCK_BG_CLEAR_MS` after (1000 rotating, 100 flash), and take at most `STORMBLOCK_BG_DUTY_PERCENT` (25) of a rotating disk's time (`volume::bgio`). Each run logs its start and its end (volumes, MB, seconds, MB/s), each golden its MB and time, and health `digests.reading` says what is being read and how fast.
- **fix:** #476: server8's 12.37 install never reached `switch_root`. sda (the named drive, taken as the cmdline says; sdb left alone) carried the 2026-10-13 install, its flow-over cut short, whose records name forge's clone slabs of that release (e77ec45a system, 5353f460 data). Reading the old release's `/etc/os-release` off sda restored those records and warned once per extent: 4822 lines in 0.1 s, followed onto two serial consoles and VGA over a SOL that drained three a second, with /init's own lines queued behind them until the power-off half an hour later. The restore (and `adopt_slabs`) now says `slab … not attached: N extent(s) of M volume(s) recorded on it, mapping dropped: …` once a slab (each extent at debug), and says the first 20 stale-record drops, then a count. The initramfs's engine follower shows a run of lines that differ only in numbers, ids and quoted names three times, then `... and N more line(s) like that`; the log keeps every line. Tests `volume::tests::mappings_dropped_are_said_once_a_slab`, `tests/initramfs-engine-follow.sh`.
- **test:** #472: `ci-cold-claim-timing.sh` times the engine calls a kubelet's PVC claim makes (lookup: GET volumes, slabs, volumes; blank: GET the template, POST its clone), cold (the first claim after an engine start) and warm, on any set of commits (`build <rev>…` builds each in a worktree). On a build VM, 153 volumes, medians: lookup 4.5 / 4.0 / 3.8 ms and blank 172.8 / 61.4 / 30.7 ms on 7911dd9 (12.14) / 5062192 (12.37) / main. The Dell's slower cold claim on 12.37 is not the engine's calls: it ran while #384's golden check read the release's 24 goldens off the Dell's HDD after the flow-over, which stormcentral's settle does not wait for (stormcentral#1052). No engine change.
- **docs:** #471 answered (stormcentral#545): only slabs, an ESP and `kind = boot` pallets reach a node's disk, and nothing reads the release disk's system/kube/data pallets. stormcentral may compose the slim layout. No code change.

### 2026-10-20
- **chore:** #466: v21.2.0 tagged (d94520a); check.sh on main ALL PASS; golden golden-stormblock-53e5e1bb9d06 (its binary carries d94520a036b2); stormcentral#998 told.
- **feat:** #466: the engine says which build it is. `build.rs` stamps the commit (`$STORMBLOCK_COMMIT`, else `git rev-parse --short=12 HEAD`, else `unknown`; `stormblock::version::COMMIT`). `commit` on `/api/v1/health`, `/serve/v1/health` and `/serve/v1/status`; `GET /api/v1/version` `{service, version, commit}`, open like health; `stormblock_build_info{commit,version} 1` on `/metrics`. The crate version moves only at a tag, so the commit is what tells stormcentral's performance gate (stormcentral#998) that forge's engine changed. Test `integration_auth::the_engine_says_which_build_it_is`.

### 2026-10-17
- **chore:** #353: v21.0.0 tagged (f23b508; golden-stormblock-595bf69e5baa, stormcos#601); from here a tag goes with each staged golden. stormuefi#39 and stormblock-test#4 told.

## [v23.0.2] — 2026-10-22

### Fixed
- #500: an install's old-release volumes (#369), deleted right after they are adopted, no longer report the mappings their records name on an earlier release's appliance slab at WARN: they are theirs, said at INFO. A WARN is kept for a volume that stays. Health `lost_mappings` lists volumes still here that lost a mapping at a restore or adoption.

## [v23.0.1] — 2026-10-22

### Fixed
- #392: the NVMe/TCP targets read PDUs as the transport specification has them. Lengths are checked before bodies, header and data digests are checked against the negotiation, and each H2CData is matched to its R2T. A fatal error is answered with a C2HTermReq; a data digest mismatch fails the command with Transient Transport Error. C2HData's `pdo` now counts the header digest.

## [v23.0.0] — 2026-10-22

### Breaking
- #393: `POST /api/v1/images/build` and `/api/v1/images/convert` are destructive (the admin token, or a Kubernetes bearer allowed `destroy`), and write only into the images directory (`[images] dir`, by default `<data_dir>/images`) or onto a ublk device this engine created by an attach (raw only, not mounted). Anything else is `400`. stormblock-registry#142 (send the admin token).

### Added
- #393: `[images] dir`.

## [v22.3.0] — 2026-10-22

### Added
- #497: a boot claim with `"image": "maint"` answers this host's own clone of `boothost/maint`'s sealed target (`maint-<host>`), for stormbootx's `maint` command. The previous one is released, the reply's intent is `maint`, and the host's own boot is untouched. `maint`, like `default`, is never a host.

## [v22.2.0] — 2026-10-22

### Added
- #494 (stormbootx#167): a host's pending command, beside its intent, on forge and in `stormboot-serve`. `PUT /api/v1/synonyms/boothost/<name>/command` is the admin's; `GET …/command` and `POST …/command/done` are open. The id grows per host, `sig` is kept as given for stormbootx to check, and the last result is kept on the host.

## [v22.1.1] — 2026-10-22

### Fixed
- #491: the engine's API waited for the volume manager while a volume was being written hard. A listing made with the manager held (the serve reconciler's counters, every pass) took each volume's own lock for its name, and an allocating write holds that lock across its I/O. Names are now read without it, and the extent map is read once per listing. A claim's start under a 2 GiB rewrite loop went from 35× to 4× in `ci-stress-probe-verify.sh`.

## [v22.1.0] — 2026-10-22

### Changed
- **Safety-relevant:** #490 (decided A): a flow-over whose sources are held for #412's validation writes its copies without reading each back. The validation stays mandatory and is now the check: every moved extent is compared with the appliance by sha256, repaired or reverted, and the appliance's copy is held until it passes (durability rule 17). Until then the node can read a copy a lying drive acknowledged; the validation repairs it before any source is let go. A move with no hold still reads every copy back; `STORMBLOCK_FLOW_READBACK=1` restores the flow-over's. In the rate model on a disk-bound destination, the copy took 47–57 s instead of 75–79 s for 1.5 GB.

## [v22.0.0] — 2026-10-22

### Breaking
- #478: **the default system drive changed** (owner, 2026-10-21). With nothing named, an install takes the machine's first drive: the first non-removable, non-USB drive in controller and port order, on the machine's own shelves first. Before, an ambiguous machine stopped (#351). Old installs, slabs and partitions on that drive are taken over, and its data half is kept. A stormraid member is left alone. A release whose command line still says `rd.stormblock.slab=/dev/sda` keeps that name, which outranks the default.

### Added
- #478: `system_drive:` in the install-config (the media's, else forge's per-host one) chooses the system drive per machine by `serial`, `wwn`, `model`, or `shelf` + `bay`. It outranks every other choice, and it is the only drive taken. A spec that matches no drive or several, a device name, or an unknown key stops the install, naming every drive. The choice is recorded as stormdrive's designation in system-data when stormdrive has none. The `taken` verdict in health's `slabs.local_disk` says why the drive was taken.

## [v21.6.0] — 2026-10-22

### Added
- #490: the flow-over's progress line says where the copy's time went: `read` (the appliance), `write` and `read back`. A window reads its later sources while it writes the earlier ones. A rotating destination is written in 64 MiB runs in a 128 MiB window. On a disk-bound destination the rate model puts the write and the read-back at about equal time, so the copy runs at most half the disk's rate; whether to drop the per-run read-back is asked on #490.

## [v21.5.0] — 2026-10-22

### Changed
- #496: `POST /api/v1/volumes/{id}/fsck` without `repair` checks what the volume's next mount would find. It takes a point-in-time snapshot and, on the snapshot, replays the journal, releases the orphans and sums the superblock's free counts from the group descriptors, then runs the read-only check and deletes the snapshot. The reply says which view it read: `view` is `snapshot`, `sealed` or `live`, and `?live=true` reads the volume itself. A mounted volume read live showed checksums, bitmaps and counts that no mount sees.

## [v21.4.2] — 2026-10-21

### Fixed
- #493: a container root deleted while its ublk device came up no longer leaves a device over a deleted volume. The attach now holds the volume from the moment the device starts, and a delete re-reads the holds right before it removes the volume. An attach whose volume was deleted first takes its device down and answers 404. An attach also answers only once START_DEV has returned: a node left behind by a deleted device of the same number made the open ENXIO.

## [v21.4.1] — 2026-10-21

### Fixed
- #487: a delete waits for its volume's writes in flight and refuses the volume after. A copy-on-write that remapped after a delete had taken the clone's references let go of a golden's shared slot a second time; server1's cilium golden was refused by #370 from then on and the cilium agent never started. #370's check now tells a slot let go (the golden must be laid again) from one recorded as another volume's (a restart gives it back).

## [v21.4.0] — 2026-10-21

### Added
- #474: `stormboot-serve` and the `stormblock-nvmeof` crate. A laptop (macOS, Windows, Linux) boots nodes from one local image file over NVMe/TCP, offline. Each named host gets its own subsystem and a copy-on-write overlay per claim (the image is never written). It answers the boothost health/intent/claim/installed calls the way forge does. The engine's NVMe/TCP wire code lives in the crate; its Identify answers are byte for byte those before the move. The engine's own behaviour is unchanged.

## [v21.3.0] — 2026-10-21

### Added
- #477: the initramfs's log over the network. `stormblock logcast` follows /init's lines (`/run/stormblock/init.log`) and the engine's whole log from the first line, keeps them until the network is up and the node is named, and sends every line as a stormcast frame to the group 239.255.42.1:5514 and to the collector `stormpump.syslog=` (or install-config's `syslog:`) names. `off` sends nothing. It stops before switch_root after sending what is left. A dead serial-over-LAN no longer loses the installer's output.

## [v21.2.2] — 2026-10-21

### Fixed
- #475: a clone and a delete read their slot-table pages before taking the volume manager, and the serve reconciler's delete of an ephemeral volume persists after letting it go: on server1's SMR disk after a reboot, clones took 10–20 s and held the API behind them. #384's golden check and the digester wait for the node to settle, give way to the API's changes and keep to 25 % of a rotating disk's time; each run logs its start and end with MB and MB/s, and health `digests.reading` says what is being read.

Also carries #474's work in progress (the `stormblock-nvmeof` crate the engine's NVMe/TCP wire code now lives in, re-exported; its Identify answers checked byte for byte against the commit before the move by `ci-nvmeof-identify-same.sh`; nothing in the engine uses its portable boot target).

## [v21.2.1] — 2026-10-21

### Fixed
- #476: a restore says a slab that is not attached once (`slab … not attached: N extent(s) of M volume(s) recorded on it, mapping dropped: …`), not once an extent; stale-record drops past 20 are counted. The initramfs's engine follower collapses a run of same-shaped lines to three and a count. server8's 12.37 install sat half an hour behind 4822 per-extent warnings on its console, short of `switch_root`.

## [v21.2.0] — 2026-10-20

### Added
- #466: the engine says which build it is. `GET /api/v1/version` `{service, version, commit}` (open, like health); `commit` on `/api/v1/health`, `/serve/v1/health` and `/serve/v1/status`; `stormblock_build_info{commit,version} 1` on `/metrics`. `build.rs` stamps the commit (`$STORMBLOCK_COMMIT`, else `git rev-parse --short=12 HEAD`, else `unknown`). Compare `commit`, not `version`: the version moves only at a tag.

## [v21.1.0] — 2026-10-17

### Changed
- A machine with several drives and nothing that says which is the system drive (no install-over, no name, no designation) now stops instead of taking the first: name one (`rd.stormblock.slab=`) or designate it in stormdrive (#351, the owner's rule 3). `boot-local` takes `--local-disk-id` / `--system-disk-id`.

### Fixed
- #351 (P0, the owner's install rules 3–5): the system drive is known, never guessed. The initramfs survey no longer takes "the first takeable drive": it takes the drive holding this node (install-over, the one data-slab drive, the drive the boot runs from), else the one `rd.stormblock.slab=` names, else the one drive on the machine's own shelves or the single drive it has (an external shelf's too: #347's "external only when named" withdrawn); anything else STOPS, naming every drive by shelf, bay, model and serial (verdict `ambiguous`, then #427's diskless refusal). Several drives with data slabs stop too unless exactly one also holds the system half. Every drive in `/sys/block` is looked at (`sd*`, not `sd?`). The chosen drives' identity (`--local-disk-id`, `--system-disk-id`: WWN, serial, model, size) goes to `boot-local`, which proves the device (`identity::prove`: WWN, else model and serial together, and size) before writing a byte and writes nothing to one that is not that drive; `local-disk.json` keeps the `identity`. Tests: the boot-hook survey (ambiguity, a 100-drive external shelf, identities), `identity` proof units, an install beside a 100-drive shelf changes only the system drive's bytes. A blank drive beside the drive a boot runs from is no longer taken.

## [v21.0.0] — 2026-10-17

Major, for what callers see (#353, decided A):
- **BREAKING (security, #274):** destructive verbs need the admin token or a Kubernetes bearer a SubjectAccessReview allows; the node token keeps only the ordinary verbs. Every destructive call is audited.
- **BREAKING (roles, #382):** destructive verbs are reviewed as `destroy`, which only a role granted all of `storage.storm.io` holds.
- **BREAKING (build, #161):** `nvmeof` is no longer a cargo feature; NVMe-oF/TCP is always built.
- **BREAKING (RAID sets, #160):** a RAID set's scrub reports by default and repairs only with `repair: true`.
- **BREAKING (format, #158):** metadata format 2 is the default; an engine before #158 refuses slabs written in it.
- **BREAKING (installs, #311):** an install keeps the node's data half and lays only the system half again (supersedes #261's install = wipe).
- **BREAKING (fencing, #83/#6):** an attach after a fence must carry its `epoch`.

Every golden since v20.0.0 reported 20.0.0. From this release on, a tag goes with each staged golden. Unreleased work on `wip/` branches is not in it (#291, #450's initramfs half, #159 step 2).

### 2026-10-17
- **chore:** #225 closed: golden-stormblock-8aea27e4f973 (stormcos#601); stormcos#91 told.
- **fix:** #225: a claim of an XFS blank did not mount. The kernel refused both restamped claims ("log has mismatched uuid - can't recover", `xlog_header_check_mount`): the stamp changed `sb_uuid` and left the log's record headers naming the blank's UUID. `xfs_repair -n` does not look there, so `ci-xfs-verify.sh` passed. `fs::xfs::stamp_uuid` is now `mkfs_xfs::admin::set_uuid` (mkfs-xfs v0.2.0 → v0.3.0, the same dependencies, Cargo.lock by hand): the clean log is checked, rewritten whole under the new UUID at the next cycle, then every superblock, as `xfs_admin -U` does. A claim now writes a log's worth (64 MiB under 128 GiB). Found by `ci-xfs-mount-verify.sh` (a real kernel in QEMU over NVMe/TCP); unit test `fs::xfs::tests::format_read_stamp_and_walk` reads the log's header back.
- **chore:** #408 closed: golden-stormblock-d1797c73ee91 (stormcos#601); stormcentral#642 told.
- **feat:** #408 (stormcentral#642): volumes belong to a namespace. Forge holds more than stormcos (nana builds goldens there), so a volume is in `stormcos` (the default, every volume made before) or a family's namespace, a Kubernetes namespace on forge's apiserver. Kept on the volume (a format-2 header block, `N`, after the digest, the scheme, the layout and a secret (#74), so an engine of #74 still reads a secret as one; the default writes nothing, so a stormcos volume's header is what it was, and an older engine reads the rest and stops there). `namespace` on every volume, on create, clone (default: its source's), import and `POST /api/v1/goldens` (goldens keyed by namespace and name); a name is unique within a namespace other than `stormcos` (`409 name_taken`); `?namespace=` narrows the list and resolves a name on every `{id}` route; `PATCH /api/v1/volumes/{id} {namespace}` moves an unsealed volume. Quotas: `/api/v1/namespaces` (usage: volumes, goldens, bytes = sealed allocated + others' own) and `PUT/DELETE /{ns}/quota` (destructive, `quotas.json`); past a quota a create, clone or import is undone, `403 quota_exceeded`. RBAC: a Kubernetes bearer's SubjectAccessReview carries the volume's namespace, so a RoleBinding in `nana` grants `nana`'s volumes only; a bearer that may not list cluster-wide is shown the namespaces it may list. Node and admin tokens stay node-wide; boot claims unchanged. Rename and staging's renames check a name within the volume's namespace.
- **docs:** refreshed from the code since 2026-10-09: the README's "Not built, or not wired" no longer lists what is built (registry-scale serving #188, NSID reuse #96, one subsystem scheme #98, the parity/StormFS slot fence #240, metadata at scale #155–#158, affinity and overcommit #152–#154) and says what is on `wip/` branches; encryption points at #462 and names secret volumes (#74); source-layout counts; CLAUDE.md's current state and build section (fresh build VMs, no dev).

### 2026-10-17
- **feat:** who is attached right now (#292, stormcluster#15/#21, stormblock-registry#63). Every NVMe/TCP connection bound to a subsystem, and every iSCSI connection in a normal session, is recorded while it lasts (`target::remote`). Each volume attachment carries `remote[]` (`host`, `addr`, `protocol`, `target`, `connections`, `since`). New routes: `GET /api/v1/exports/{id}/connections` and `GET /api/v1/connections` (every remote host on any target of this engine). Read-only; nothing on disk changes.

### 2026-10-17
- **fix:** #438: a claim no longer holds the extent map, the slab registry and the volume manager for seconds. On forge (2026-10-17 17:39Z) one claim held the extent map (write) for 9.3 s and both pve installs fell through: their claims outlived stormbootx's read (stormbootx#158). Cause: a release golden there has more slot-table pages than the slab's 16 MiB page cache, and the cache evicts oldest-first. The prefetch before the locks warmed pages the cache evicted again, so the clone's and the delete's ref-count batches read them from the device with the GEM and registry write locks held. The delete also wrote every touched page back synchronously.
  - **The fix:** a clone and a delete read the volume's entries first into memory of their own (`VolumeManager::preread_volume`, `SlotTable::read_many`, a `Preread` with the table's write epoch, moved before and after every table write). The batches use it under the locks while the epoch is unchanged, and otherwise read as before.
  - **Decrements:** a decrement that leaves a share is written by the next sync, as `dec_ref` does (#171). Freed slots are written at once as before.
  - **Measured** (`integration_locks::a_clone_of_a_golden_larger_than_the_page_cache_keeps_no_reader_waiting`: a 1 MiB cache, 24,000 extents, 1 ms reads):
    - the delete: 2.79 s → 0.33 s, the longest wait of a reader of the extent map 1.84 s → 46 µs;
    - the clone: 2.71 s → 0.36 s;
    - device reads: 2250 → 238.
  - **The rest:** two first-boot claims at once on the test's slow-flush disk still take 3.3–3.8 s against 2.3 s alone, their persists taking turns on one slab's flush (500 ms there; forge's p99 is 7 ms). docs/metadata-scale.md.
- **docs:** #298 closed. "No HTTP status line" was a claim answered later than stormbootx's read lasted. It happened again today on forge (pvetest1/2, 17:39Z): forge's watchdog shows both claims past 10 s, one holding the extent map for 9.3 s. The engine half is #438 (now with that capture), stormbootx's read is stormbootx#158. The stale 64 MiB namespace no longer happens since #443/#445 (one clone per host, a released claim frees its namespace).
- **docs:** #99 closed: its engine side is built (the GUID in the address, `vol-<uuid>` and the NGUID; one listener for every subsystem, #188/#98; NSIDs never reused, #96; lineage and placement per volume). The fleet resolver by GUID and snapshots travelling upward moved to stormstorage, which every node already registers its volumes with (#170).
- **docs:** #44 closed (master's decision A): the GEM's scaling ceiling was solved locally (#155, #157, #158), and the cluster-metadata half would move `src/cluster/` (opt-in, built and run by nothing) onto StormKV. #42 (SWIM gossip for that membership) closed with it.
- **feat:** #74 (decision A): **secret volumes**, what stormcos's `stormcert-data` (the node CA's private key) becomes. Until now anything holding the node token could clone it and attach the copy.
  - **Made secret:** on create (`/api/v1` and `/v1` `secret: true`), by an image's golden (`[[slab.golden]] secret = true`, `compose/slab`'s `secret`: its clones are secret), or by the admin with `PUT /api/v1/volumes/{id}/secret` (one way). It is kept in the volume's format-2 header, last (`X`); an older engine reads it as an ordinary volume.
  - **Never copied:** clone, snapshot, group snapshot, template claims, goldens, every composition, cross-role copy, moves and StormFS copy are refused (409) in the volume manager.
  - **Never exported or read out:** NVMe/TCP (`/api/v1` and `/v1`), exports, iSCSI LUNs, `/serve/v1`, vhost-user-blk, `…/content` and `…/files` are refused.
  - **One consumer:** a local ublk device only, one consumer at a time.
  - **Erased on delete:** at least once, whatever `[erase] default` says.
  - **Rotation:** seal and re-point a synonym; one previous copy is kept and older secret targets are deleted, erased (`rotated_out`).
  - **What still works:** drains, rebuilds, rebalance, retier, restripe and the flow-over move it internally.
  - **Tests:** `integration_secret::a_secret_volume_is_never_copied_or_exposed_and_is_erased_when_deleted`, `metav2::tests::a_secret_rides_last_and_an_older_reader_reads_the_rest`, `ci-secret-verify.sh` (QEMU, a real ublk device). README, auth.md, metadata-v2.md.
- **feat:** #459 (stormcos#604, for stormcentral#710): forge keeps a per-host install-config and hands it to that host at its claim. Test machines boot one shared stormbootx ISO, so the media's install-config (#275) never reached them, and stormcentral mints a stormupdate token per machine at each install.
  - **The routes:** `PUT/GET/DELETE /api/v1/synonyms/boothost/<name>/install-config`, every verb admin-only, the read included. The YAML is kept 0600 in `<data_dir>/install-configs/<host>.yaml`, never in `synonyms.json`, listings or logs. It follows the host's rename and goes with its delete.
  - **The claim:** a claim of that host carries `install_config` and `install_config_sha256`. `boot-claim` stages it 0600 in `/run/stormblock/install-config.forge.yaml`. Its error lines no longer print a reply carrying it.
  - **`/init`:** the media's first. Forge's, on an install (the install ticket, or a disk the probe installs over), replaces `/state/config/install-config.yaml`, so every install rotates its secrets; on any other boot it is written only when `/state` has none. The staged copies are removed before switch_root.
  - **The record:** the source (`media`, `forge`, `none`) is written to `/run/stormblock/install-config.source`, to the `system-data` boot and install records, and to the `installed` report (`install.install_config` on forge's host record). Never the bytes.
  - **Tests:** `integration_synonyms::forge_hands_a_host_its_own_install_config_at_its_claim`, `mgmt::install_config::tests`, `tests/initramfs-install-config.sh` (+20) and `tests/initramfs-system-data.sh`. README, auth.md, boot-hooks.md.
- **docs:** #59 (decided 2026-10-13: 1B, 2C): docs/pallets.md §2.10 says what was decided. There is no writable kernel command line in the format: the cmdline stays a sealed, signed member, and per-node settings arrive by boothost, install-config, `[network]`, `system-data` and the mount list. Data pallets are not PVCs (#356). A kdump target waits until stormcos runs kdump, and is then a data-half volume, never a pallet. §2.6–§2.8 (writable containers in pallets) are marked superseded.
- **docs:** #15 and #182 closed (master's decision A): the CSI driver's live-backend run is stormblock-csi#38 and #54. The checks from #15 that still apply were added to stormblock-csi#38.
- **chore:** #167: what the VFIO stub's removal left: `DriveError::VfioNotAvailable` (nothing constructed it) is gone, and the drive layer's and the CLI's module comments no longer describe a userspace NVMe driver.
- **feat:** #450 (owner: "can we use both nics in flowover if there up?"): an NVMe/TCP connection, the flow-over's source above all, has a path by every NIC that is up and reaches the target, with nothing configured. Before this a path was one per *target* address, and forge has one. With no `[storage] interface(s)`, the initiator takes every interface whose link is not down and that has an address on the target's subnet, plus the route's own NIC. With two or more, each (address, NIC) is a path bound to that NIC's device and address. They share by load (`queue-depth`) unless the URI names a policy, and a NIC that drops is skipped, as for #90's paths. One NIC: unchanged. The device keeps the id its URI gives it. Opt-out per interface: `[storage] path_skip`, `$STORMBLOCK_PATH_SKIP`, `rd.stormblock.path-skip=`; `$STORMBLOCK_AUTO_PATHS=off`. Per path: `interface`/`source` in the path stats, health `flow_over.paths`, `/metrics` `stormblock_nvme_tcp_path_bytes` and `_down`, and a flow-over line naming the paths. A failed path's log line names its NIC. Tests: `netif::tests::every_nic_that_reaches_a_target_is_a_path_unless_skipped`, `nvmeof_dev::plan_tests`, `integration_nvmeof::every_nic_that_reaches_the_target_carries_a_path`, `ci-flow-nics-verify.sh` (QEMU). docs/storage-network.md, README.
- **docs:** #257: #239's fix verified on metal. Cut short: 11.88 on pvetest1/2, 0 ext4 errors after the resume. Fresh: 12.30 and 12.31-flowsdn, every service clone fsck'd after the flow-over with no checksum problem. Today's installs no longer cut mid flow-over (stormcentral#923).
- **feat:** #328 (stormvm#46, decided as recommended: peer list, node certificate, the engine's own initiator through ublk): a volume on another node is attached through this node's engine as a local device. `[fabric] peers`, `client_cert`, `client_key`, `ca`, `host_nqn` (defaults: `[management] tls_cert`/`tls_key`/`tls_client_ca`; `/etc/nvme/hostnqn`, else `nqn.2026-09.lo.storm:host-<node>`). A clone or attach of a volume this engine does not hold is asked of each peer with the node's certificate. A clone is made on the peer and relayed with `peer`. An attach has the peer serve the volume over NVMe/TCP to this node's host NQN (with its DH-HMAC-CHAP secret when it gives one), connects with the engine's initiator and serves it as ublk: `device_hint`, as for a local volume. `GET …/attach` names the peer; `DELETE …/attach` takes the device down and releases the peer's namespace (holder `peer:<node>`). Recorded in `peer_attaches.json`, released at the peers by the next start. `src/mgmt/peers.rs`. Tests: `integration_peers::a_peers_volume_is_cloned_and_attached_through_this_nodes_engine` (two engines, mTLS, real NVMe/TCP), `mgmt::peers::tests`; `ci-peer-attach-verify.sh` (QEMU, a real ublk device). README.

### 2026-10-14
- **feat:** #456 (stormcentral#286): a host keeps each boot agent's last claim, `claims_by_agent` keyed by the agent's `name`. A boot claims twice, stormbootx and then the initramfs about 7 s later, and `last_claim` kept only the second, so stormbootx's version and its self-update trial result (`agent.update`) never reached a manager. A claim also keeps the `mac` it named, since a canary in stormbootx's update manifest is named by MAC. Both are served on `GET /api/v1/boothost/{name}`, its list, and the `boothost/<tag>` synonym. `last_claim` is unchanged, and stormcert's attestation still reads it. Bounded, since the claim is unauthenticated: names of at most 64 characters, at most 8 agents, the oldest dropped when full. Test `integration_synonyms::each_boot_agents_last_claim_is_kept_beside_the_last_one`. README.
- **feat:** #453 (stormcos#497): `[management] tls_admin_subjects`: a forge-issued client certificate is admin by its subject CN. stormcert#117 signs stormcentral's forge client certificate with no subjectAltName of any kind (`CN=stormcentral`, `O=stormcentral:checks`), so `tls_admin_names` (#379, SAN DNS names) could never match it and nobody was admin. The same rules apply as for names: forge's CA alone, not revoked by its CRL, exactly one CN matched whole, and never a `system:` CN (a node's `system:node:*`), even when listed. Every other forge-issued certificate stays a forge node (#383). The CN is read by a small DER walk of the leaf's subject (`tls::subject_cn`), only after webpki has verified the chain; no new dependency. Test `integration_mgmt_tls::a_forge_client_certificate_is_admin_by_its_subject_cn`. README, docs/auth.md.
- **fix:** #451 (P0, server2: 12.27 over a 12.14 install hard-powered-off two minutes into its flow-over). The data half recorded the release's data goldens half-moved, the rest on 12.14's appliance clone (slab 135f7828), which no later boot attaches. 12.27 carries the same goldens under the same ids (forge composes unchanged blanks in by id). The install kept the claim's whole copy in memory, but the data slab kept its old record, and the successor's restore takes the first record of an id it meets. The result was 218 extents dropped (`slab … not attached, mapping dropped`) from `pvc-ext4j-256m.golden`, `cadvisor-data.golden`, `vmimages-data.golden` and `stormconsole-data.golden`, so PVCs cloned from them read zeros. Dropping the record wasn't enough on its own: a moved slot's generation is one higher (#277), so the data slab's slot table, still owning the stale golden's slots, won the restore with no record naming them. Now, before the data half is adopted, the install handles a release golden the claim holds by id in two steps (`install::release_stale`): it drops the data half's records of it (`metav2::drop_volumes`, both formats), and lets go of its slots there. A slot only that golden used is freed; one a node volume shares (a PVC cloned from it) is handed to that volume. The release's golden is then the only record and flows in whole. The report lists them (`relaid`), and each missing slab is named once with what it held (`Install: FINDING: …`). Test `install_tests::a_data_half_cut_short_mid_flow_over_gets_its_goldens_from_the_release`. Without the fix it fails after the handover: the golden reads the node's partial bytes. With it, a PVC cloned from the stale golden also keeps every byte. docs/staging.md.
- **test:** #445, the owner's model, one clone per host: points 1–3 (a clone admits only its host, a new host gets its own clone, a second host never reaches another's) came with #443. The fourth, a released claim frees its clone, is now tested too. `cli::forge_mode_tests::each_new_host_gets_its_own_clone_and_connects_to_it_by_the_claims_uri` goes on to pvetest2's next boot. It checks four things: pvetest2 gets a fresh clone and still has exactly one; the old clone is deleted and its namespace no longer connects; the new clone starts from the release, not the last boot's writes; blade7's clone is untouched. docs/nvme-access.md says the model in one place.
- **test:** #441: forge's NVMe/TCP target left a one-block read unanswered for 30 s while two imports wrote large volumes (cilium's verify, 2026-10-14 15:02Z, on the engine of forge's 00:15Z upgrade, older than 4d79108). Not reproduced in the engine: `integration_locks::a_reader_is_answered_while_two_large_writers_fill_their_volumes` runs one target on one reactor core over a disk with 30 ms writes and 500 ms flushes. Two initiators write 96 MiB each with a flush every 16 MiB while a third reads 4 KiB blocks of a sealed golden. The worst read was 54 ms on main and 101 ms on c2f10cd (golden-stormblock-195314cf5831, the newest golden before that upgrade). The message is stormblock-registry's own initiator, which never reconnects or retries block I/O: stormblock-registry#131.
- **fix:** #443 (P0), the owner's model (#445): one clone, one host; no change to who forge admits. 12.25's nodes reached their own clone as the generic `nqn.2024.io.stormblock:initiator`, and forge refused them, because a clone's subsystem (`…:host:<name>`) admits only that boot host's NQNs. The claim's attach URI carried no host NQN, so only a process that had `STORMBLOCK_HOST_NQN` in its environment presented the right one, and the engine after switch_root did not. A boot claim's URI now carries `hostnqn=`: ours when the subsystem admits it, else the first NQN the reply's `host_nqns` names, else the boot host default for the tag. It travels with the slab path to boot-local, the handover record and adopt-ublk. The resume path's own append is folded into it. Tests: `cli::forge_mode_tests::a_claim_uri_carries_the_host_nqn_the_clone_admits`, and `each_new_host_gets_its_own_clone_and_connects_to_it_by_the_claims_uri`, which covers four cases: two hosts forge never saw each get their own clone through `boothost/default` and connect by the URI alone with nothing in the environment; a write to one is not in the other; the generic name is refused; another host is refused on this one's clone.
- **docs:** #412 closed: the post-flow-over validation (decision A) is in golden-stormblock-12891c0025b2. Its item 1, per-extent sha256 recorded at seal, is #444, gated on no node being able to roll back past golden-stormblock-47e88a267077.
- **feat:** #402 (owner's A, 2026-10-13): **the system half on a drive of its own, the data staying on the HDD** (the X9 blades' SSD; server8's is 512 GB).
  - **Install** (`boot-local --system-disk`): the move (the HDD's data half kept in place, same partition and slab, every volume adopted; the node's volumes in the old system half carried into the data half; the HDD's system slab, ESP and boot pallets retired, since stormuefi scans every drive), an update of a split node (the SSD's system slab formatted again, its boot area kept), or a fresh pair (both laid). The SSD gets a boot area and one system slab, the drive less the GPT and 1 % (at least 64 MiB).
  - **Room for an update:** a stage copies N+1's goldens beside N under their own ids, so an update needs a full second system half. An install refuses a system slab under twice the release's system half (its distinct mapped slots) plus 5 %, or under 64 MiB, with the numbers, before either drive is touched. A first version retired the HDD's old system half before finding the SSD too small: fixed.
  - **The pairing on disk:** the system slab records its data slab's id in its header (`partner`, format 2, bytes 152..168, under the v2 checksum; an older engine ignores it). `stormblock slab partner <drive>` finds the other drive among the machine's disks by that id, from either side. `stormblock slab designated --slab <data drive>` reads stormdrive's designation (`system-drives.json` in `system-data`, by WWN, else model and serial). `slab holds … --with <drive>` asks the release of both drives (`release_held_on`): the SSD alone holds only half of it.
  - **`/init`:** the probe pairs the named drive with its partner and boots through the one with the system half (either may be sda); `slab volumes`, the mount list, `slab holds` and `boot-local` get both. An install of a split node is over the data drive. A new block, `system drive`, picks the drive for the system half at an install: `rd.stormblock.system=` (new), else the designation, else the partner; never a drive with a data half. The survey's scan never takes one half of a pair, and the root fallback installs over the data drive.
  - **Tests:** `cli::install_tests::the_system_half_moves_to_a_drive_of_its_own_and_the_data_stays_where_it_was` and `a_system_drive_without_room_for_an_update_is_refused_and_nothing_written` (no longer ignored), `image::partner::tests`, the header round trip, `tests/initramfs-boot-hook.sh` (+15: two drives in either role, the move, designation refused or absent, `rd.stormblock.system=`, the release asked of both), `ci-split-verify.sh` (the shipped initramfs in QEMU from the test's two drives).
- **fix:** #333: the NVMe-oF accept loop could miss its stop. `stop_accepting` wakes only waiters already registered (`notify_waiters`), so a stop that landed before the loop first polled (a target turned on and straight off, as `integration_forge`'s restart does) or between two accepts was lost, and the listener stayed bound: the next engine's bind on that port failed with `Address already in use`. The loop now registers its waiter before it reads the flag, each time round. This was the port race behind the occasional red `integration_forge::a_node_is_a_forge_by_default…`.
- **chore:** #398 (part): the warnings the build VMs' check printed are gone: `flow_slabs` (tests only since #412's `flow_slabs_held`) is `cfg(test)`, and the test targets' unused imports, variables, `mut`s and parentheses are fixed (lib tests, `tests/it`, `tests-runtime`).
- **test:** #424's `two_first_boot_claims_at_once_answer_in_seconds_on_a_slow_disk` no longer asserts a total time (under twice a lone claim): in a full-suite run on a busy build VM it took 6.4 s against 2.9 s alone. It asserts what #424 changed: neither claim waits for another machine's (`wait` < 300 ms).
- **refactor:** #167 (decision B, 2026-10-13): the userspace (VFIO) NVMe driver stub is removed. `src/drive/nvme.rs` (298 lines) built nothing outside itself, and nothing measured says the kernel path costs throughput (#36: CPU per I/O flat across queue depths); VFIO would also hide a drive from stormdrive, udev and the boot survey, and needs root. With it go `dma.rs`'s hugepage allocator and IOVA lookup; `DmaBuf`, the page-aligned buffer the O_DIRECT path uses, stays. NVMe drives are opened by the kernel, O_DIRECT and io_uring, as before. The README and the deck no longer list a VFIO driver. No behaviour change.
- **refactor:** #170 (decision A, 2026-10-13): the registration is named for what serves it. `[stormfs] metadata_url` is now **`[registration] url`**: this node's volumes are announced to stormstorage's `/api/v1/storage/register`, which StormFS's metadata server never served. The module is `src/registration.rs`, and the log lines say "stormstorage registration".
  - **Old configs keep working:** `[stormfs]` is still read when the file has no `[registration]`, with a warning to rename it, and is ignored (with a warning) when it has one. `metadata_url` is still read as `url`.
  - **No behaviour change.** Test `mgmt::config::registration_tests::the_old_stormfs_spelling_is_read_as_registration`; the registration's own tests (a stand-in stormstorage, the bearer) unchanged.
- **feat:** #160, the owner's decision ((c) with (a)): the scrub. Every redundant volume is read in full once a week, in the background.
  - **What it reads:** every leg of every extent of a mirror, every stripe's data and parity, each under its lock and its slots' fence, so a write in flight never reads as a mismatch.
  - **What repairs a mismatch** (there are no checksums):
    - `mirror:3` and up: the copy a strict majority of the legs agree on is written over the others.
    - `mirror:2`, or no majority: reported, never guessed. `POST /api/v1/volumes/{id}/scrub/repair {extent, from}` writes an operator's chosen leg over the others.
    - Parity: reported, and rewritten from the data only with `POST …/scrub/repair-parity`.
    - Both repair routes are destructive (#274).
  - **Unreadable legs:** marked failed for the volume, as a read marks them.
  - **When:** `[scrub] period_days` (7), one volume at a time, oldest pass first, at `duty_percent` (10) of the drives' time. Paused while an install's flow-over runs, and a volume the rebuild queue holds is left for later.
  - **Findings:** kept per volume in `scrub.json`, at `GET /api/v1/volumes/{id}/scrub` and `GET /api/v1/scrub` (`DELETE` stops the pass running). Metrics `stormblock_scrub_*`.
  - **BREAKING (RAID sets):** a RAID set's scrub no longer repairs by default (`repair` was true). It reports, as a volume's scrub does, and repairs only with `repair: true`.
  - **Tests:** `volume::thin::scrub::tests` (majority repair at `mirror:3`; `mirror:2` reported with nothing written, then repaired from a chosen leg; three versions reported; parity reported, then rewritten when asked; cancel), `scrub::tests` (the schedule's due volumes and `scrub.json`; paused during a flow-over), `integration_multidrive::a_scrub_repairs_a_three_way_mirror_and_reports_it` (over HTTP), `serve::api::tests::a_scrubs_repairs_are_destructive_and_the_scrub_is_not`.
- **feat:** #154, decision 3 (owner, 2026-10-13: "on auto format, no, since we may be doing a test, and a power off could destroy a drive"). A drive added to a running node is never formatted on its own.
  - **At open:** `POST /api/v1/drives` reads what the drive holds. A drive carrying our slab format is adopted at once with its volumes (that destroys nothing). A blank drive (first and last MiB zeros) or a foreign one (GPT or MBR, ext, XFS, LVM, ISO, a stormraid member, or unknown data, named) is reported as an **offer**: drive responses carry `offer` and `confirm`.
  - **Format by a person:** `POST /api/v1/drives/{id}/format {confirm, role?, tier?, slot_size?}` formats an offered drive, a data slab by default. It is destructive (#274) and runs one drive at a time. It needs `confirm` = the drive's serial (its path when it has none); without it the answer is **412**, naming the drive, what formatting erases, and that a power cut while it formats leaves the drive unusable. A drive that is ours is 409 (adopted, not formatted).
  - **Rebalance:** onto a new drive it stays the operator's (`POST /api/v1/slabs/rebalance`, a dry run first). It and the drain's move off the global locks shipped earlier (golden-stormblock-d9d2dc698e70).
  - **Tests:** `integration_multidrive::a_drive_that_appears_is_offered_and_only_a_person_formats_it` (blank offered and nothing formatted; 412 without and with the wrong `confirm`; formatted as data with it, then ours and 409; an ext filesystem offered with it named; a drive carrying our format adopted with its volume's bytes), `drive_offer` units, `serve::api::tests::formatting_a_drive_is_destructive`.
- **feat:** #159, step 1 of the owner's 3(b): a volume of a scheme this engine does not read is **refused, never misread**. Erasure coding (`ec:K+M`, decided 1(a): M 3–4, K+M ≤ 24, 8+3 by default; 2(a): RAID-6's P+Q stays) comes in step 2, once every release a node could roll back to carries this one. An older engine would read an `ec:8+3` volume as `Parity { data: 8, parity: 3 }`, compute P and Q only, and leave its third parity leg stale.
  - **Format:** a volume's format-2 header extension can carry a scheme, after the digest: `S`, the code (1 = Reed-Solomon), K, M (`docs/metadata-v2.md`).
  - **An engine that does not read the code refuses that volume** (none reads any yet):
    - Kept and listed, its map and slots kept, and written back as it was on every persist.
    - Every read, write, flush, discard and write-zeroes fails with the reason; resync, rebuild and the dirty-stripe verify at restore are refused; a clone, snapshot, composition or restripe of it is refused.
    - It can still be deleted. Every other volume is served as before.
  - **Tests:** `volume::scheme_tests` (a parity volume written with an `ec:2+1` scheme, then opened as a restart would: refused for I/O, resync, verify, clone, restripe, compose; another volume served; after another persist the scheme, the map and every slot are still there; a refused volume deleted), `metav2::tests::a_scheme_rides_after_the_digest` (with and without a digest before it, and #384's reader still finds its digest).
- **feat:** #153, decision 1 (option C, 2026-10-13): a single-copy volume keeps to one drive.
  - **The default:** a `redundancy: none` volume is **affine**. Its extents go to the slab its extents are on while that slab has room; the first extent, and a spill once it is full, to the most-free slab of its role. It is lost with one drive, not with any of the pool's (16 extents now land on one drive of four).
  - **Spread on request:** `"placement": "spread"` on create gives the old behaviour, for a scratch volume that wants bandwidth. Redundant volumes spread whatever it says (their rebuild is parallel because they do, #146).
  - **Kept:** the layout is kept with the volume (a format-2 header carries `L` for spread, after the digest; affine writes nothing) and inherited by clones; volume responses say `layout`. At a restart an affine volume's affinity is the slab most of it is on.
  - **Moves keep it whole:** the rebalance (#154) leaves an affine volume (moved whole or not at all, counted in `left`), and a drain moves its extents onto one destination while that has room.
  - **Tests:** `integration_multidrive` (the default lands on one drive, `spread` over the emptier three, a bad `placement` 400, affine still on one drive after the failure, rebuild and drain), `integration_rebalance::an_affine_volume_is_left_on_its_drive` (nothing moved, new extents on its own slab), `drain::tests::an_affine_volume_is_drained_onto_one_drive`, `metav2::tests::a_spread_layout_rides_after_the_digest`.
- **docs:** #193 closed as covered (option C, decided 2026-10-13): the boot clone stays read-write. The sealed golden is never written; a node with a disk writes nothing in place on its clone (#239); the boot ladder and diskless nodes write a clone the next claim discards. docs/auth.md no longer lists a read-only overlay as still to come.
- **feat:** #384 (#245 step 2, the owner's decision A): a sealed volume's digest, checked in the background; `slab holds` reads the verdicts.
  - **The digest:** taken when a volume is sealed on the node that made it (forge, for a release's goldens), in the background with no lock held. It is the sha256 of the volume's content as 64 KiB chunks: each non-zero chunk inside a mapped extent, in offset order, as its byte offset and its bytes, after the prefix `sb-seal-1`. So it costs what the volume holds and does not depend on extent size or placement: a composed image's golden and a flowed-over copy (zeros unmapped, #401) hash as their source does. An unseal forgets it.
  - **Carried, never re-taken:** a volume a release laid is never digested from its own copy. `compose/slab` gives the image's golden its source's digest, and a stage its release's, both unchecked.
  - **The verdict:** after a flow-over passes its validation (#412), after a stage, and at a start with no flow-over to wait for, the node reads every golden whose digest is unchecked once, in the background, giving way to its own I/O. It records `intact` or `mismatch`, the latter as an ERROR naming the golden.
  - **`slab holds`:** reads only the verdicts. A golden whose copy is a mismatch, or that the drive records with another digest than the image's, is **not held** (exit 1, `Corrupt`): the system half is laid again and the data half kept (#311). No digest gives today's answer.
  - **Visible:** `GET /api/v1/volumes/{id}/digest` adds `seal` (`sha256`, `scheme`, `verdict`, `checked_at`) beside #271's whole-capacity `sha256`. Health adds `digests` (`intact`, `mismatch` with ids, `unchecked`, `to_digest`).
  - **On disk:** in the volume's format-2 header after the tier (#349's extension), which every format-2 reader since 44fc8e3 skips, so no new key kind is written and an engine rolled back still opens the disk. This is why the issue's wait (every rollback target carrying step 1) is not needed. Format-1 slabs keep no digest.
  - **Tests:** `volume::digest::tests` (the scheme, independently computed; an all-zero extent mapped or not; on the slab's records; unseal; a release's volume not digested; a copy intact, then a byte changed under it a mismatch), `metav2::tests::a_digest_rides_after_the_tier_and_older_readers_skip_it`, `image::local::tests::a_golden_that_does_not_read_as_sealed_is_not_held`, the compose test (the image's golden carries its source's digest, unchecked), `integration_destructive::a_sealed_volumes_seal_digest_is_taken_in_the_background_and_reported`.
- **fix:** #424: pvetest1's first boot on 12.21 printed `boot-claim: request timed out after 10s - retrying`. Forge then ran 13.7.0. From the two consoles: pvetest2's claim took ~9 s, and pvetest1's, sent 3 s later, waited behind it, because every boot claim on a node took one lock. The initramfs gave each attempt 10 s and then sent a second claim behind the first. On today's engine a first-boot claim makes two clones (the host golden and the boot clone), each with a stamp and a flush: 2.3 s on a 500 ms-flush disk, so two at once came to 4.6 s. **Fixed:**
  - **Claims for different machines run at once:** host resolution keeps its short lock, and the rest of the claim (host golden, boot clone, release) is serialised per host. Two first boots on that disk: 3.3 and 3.8 s, neither waiting for the other; what is left between them is the disk's flushes taking turns.
  - **A claim runs on its own task:** a machine that stops waiting no longer cuts it off between its clone and its record.
  - **The initramfs waits the claim's whole budget:** one request, not one per 10 s, and every 10 s a line saying it is still waiting (`boot-claim: still waiting for … (10 s) - it is making this machine's clone`).
  - **Timing:** one line per claim on the appliance (`boot claim in N ms: wait, host golden, boot clone, released, attach`, WARN from 5 s), and `timing` (`total_ms`, `steps_ms`) in the claim's reply.
  - **Tests:** `integration_locks::two_first_boot_claims_at_once_answer_in_seconds_on_a_slow_disk` (no wait on another machine's claim; a claim whose client gave up at 300 ms still finishes, and the host's record names its clone) and `cli::boot_claim_wait_tests::a_claim_that_takes_longer_than_ten_seconds_is_waited_for_not_sent_again`.
- **feat:** #422 (and #416), the owner's option 1 on stormbootx-test#2: a storage-user may remove what it created, and nothing else.
  - **Who made what:** recorded in `<data_dir>/creators.json`, with the request's `labels` (`storm.io/test-run`), for every volume create, clone and import, every synonym and every host record (through its `boothost/` synonym). A boot claim's host golden, its `hostgolden/` synonym and its boot clone are recorded as the host's creator's. `GET` of a volume, a synonym or a host says `creator` and `labels`.
  - **The review:** a Kubernetes bearer's volume delete or detach, synonym delete or host delete is reviewed as `delete` when the bearer is the recorded creator, and as `destroy` otherwise, which covers anyone else's object and every object with no record. It is audited with `reason: its own: created by …`. The node and admin tokens are unchanged.
  - **New:** `DELETE /api/v1/boothost/{name}` removes the host record and its synonyms.
  - **Test:** `integration_destructive::a_storage_user_deletes_what_it_created_and_nothing_else`, against a stand-in apiserver. A storage-user (with `delete`, as stormcos#557 grants) imports an image, adds `boothost/<mac>`, the machine claims, and it detaches and deletes the clone, the synonyms, the host golden, the image and the host record. Another storage-user gets 403 on each of those, and the first gets 403 on the node's unrecorded volumes.
- **fix:** #415: three background paths still persisted while holding the volume manager, across the slabs' device flushes (#364's rule), and lockwatch said so on the console:
  - **an import's task:** its create, seal and record. Seen on 12.21 as `held by task …` when sbregistry imported its fedora media.
  - **the flow-over's retire of the appliance's slabs:** at its end. Seen on 12.16 as `held by the flow-over`.
  - **the kernel-optional clone** (#383).
  
  The import and the clone now run with their persists owed (`lockwatch::spawn_owing`) and made once they have let go of the manager. An import is reported `done` only after that persist. `retire_drained_slab` does its bookkeeping only, and the flow-over persists after (`persist_detached`). Test `integration_locks::an_import_never_flushes_with_the_volume_manager_held`, with the volume records on the slabs as a node keeps them and `STORMBLOCK_LOCK_ASSERT=1`: it fails without the fix, with 12.21's own line (`the volume manager is held by task 40 across a device flush`), and passes with it.
- **fix:** #414: every pve VM boot waited the full 15 s in the initramfs, with a WARNING, for a network interface it already had. The netdev wait (#250) looked for `<pci function>/net`, but virtio-pci puts the interface one level down (`virtio0/net/eth0`). It now looks there too. `tests/initramfs-netdev.sh` adds a virtio layout, found at once, and one still waited for while its interface is missing (under sh and busybox sh). `ci-boot-nic-verify.sh` runs the shipped block in a QEMU guest with a real virtio-net NIC: waited 0 s, nothing missing, no warning.
- **perf:** #411: a flow-over moves what the node reads first. Every read of a slot still on a flow-over's source is counted per slot (`flowhot`, one atomic load when there is no flow-over). Each pass moves the counted slots first, hottest first, and reads during the pass move theirs up (at most a re-order a second). The initramfs engine, which serves the boot, leaves its counts in `/run/stormblock/hot-extents.json` at stand-down, and its successor's flow-over starts from them: the boot path, the root filesystem and the running images leave forge first. Health `flow_over.hot_moved`. The NVMe/TCP tuning #411 asked for was checked and documented (docs/nvme-access.md): digests are off, TCP_NODELAY is on both sides, 8 queues a path (#410), the MTU from DHCP (#425), and socket buffers are left to the kernel's autotuning. Test `install_tests::the_extents_the_node_reads_from_the_appliance_move_first`.
- **feat:** #383 (stormcos#276): a node pulls its kernel's optional image (`gpu`, `misc`) from forge on day 2, as decided on #383 (1B, 2). `POST /api/v1/kernel/optional {images, release?, kernel?, forge?}` reads the release's manifest from forge, takes the entry marked `optional` for the image and the kernel the node runs, and pulls `GET /api/v1/volumes/{golden}/content` as an import: resumed, sha256 checked, sealed, deleted on any failure. It then clones it as the image's name and records it (`kernel-optional.json`). Asked again with both there, nothing happens. The node presents its enrolled certificate (`[kernel]`: `client_cert`, `client_key`, `forge_ca`, `forge_url`; defaults fit a stormcos node). On forge, a certificate its CA issued that is not an admin's is a **forge node** (#379's classifier): it may read only a sealed volume's content and a release's manifest; a revoked one, nothing. New: `GET /api/v1/volumes/{id}/content` (sealed only, Range), manifest entries' `optional`, `image`, `kernel`, and a client identity on the engine's HTTP client. Test `integration_kernelopt::a_node_pulls_its_kernels_gpu_image_from_forge_with_its_enrolled_certificate` (a stand-in forge over mTLS: pulled, cloned, read back, a no-op the second time, no image for the kernel 422, forge unreachable 502 with nothing made, what the certificate may and may not read).
- **build:** #300: mkfs-ext4 `v4.1.1` and fio-ext4 `v1.8.1`, the pair (fio.ext4.rs#13). v4.1.1's check covers 1 PiB in core (mkfs.ext4.rs#11; v4.1.0 asked for 32 GiB). Measured on a 16 GB build VM: a 1 PiB ext4 template on two directory-backed emulated 1P drives, format and seal with a full check, in 1016 s, peak memory 1579 MiB, 4.7 GiB stored; the same format straight onto one drive 258 s and its check 382 s (clean), peak 1056 MiB. `ci-emulated-pib-verify.sh` runs either test with its peak memory.

### 2026-10-13
- **feat:** #412 (P1, owner: "a post-flow-over validation via sha", on every flow-over): the node proves what landed on its disk before it lets go of the appliance. The flow-over holds every source slot it moved from (persisted away from, never freed: a freed slot is discarded, which over NVMe/TCP unmaps the clone's extent on forge). Then every destination slot a sealed volume names is read back from the local drive (O_DIRECT there) and from its source, and their sha256s compared, paced like the flow-over (#410), 16 at once. A slot only writable volumes name has been written since and is skipped. A mismatch is written again from the source, flushed and read back (3 tries). One still wrong is **FlowOverCorrupt**: its maps point back at the appliance (read from there, correctly), persisted, said on the console and in health, and the node does not go local. Only a pass frees the sources, lays local boot, retires them and reports the install, so a cut before it leaves the install intent in place and the next boot moves and checks again. Health `flow_over.validation` {state, total, validated, skipped, mismatched, repaired, unrepaired, bytes, seconds, mb_per_s}. The reference is the clone's own bytes (decision A on #412): per-extent hashes recorded at seal come with #384. Tests: `install_tests::the_validation_catches_a_flipped_byte_and_repairs_it_from_the_appliance`, `a_drive_that_does_not_keep_what_it_is_given_is_corrupt_and_read_from_the_appliance`, `a_cut_during_the_validation_lets_go_of_nothing`; the rate model validates and times it. docs/durability.md rule 17.
- **fix:** #417 (stormcos#550): every node boot warned `listening on 0.0.0.0:4420 with no advertised address`, and its discovery log page said 0.0.0.0:4420, which no initiator can dial. A node's config is the same file in every image and its address is known only at boot. Now an NVMe/TCP target listening on a wildcard with no `advertised_addr` advertises the address its default route uses (`netif::route_source`, the same family as the listener, nothing sent), said once at INFO; the WARN is left for a node with no route. A configured `advertised_addr` still wins (forge), and a storage network's address still comes first (#85). Test `target::nvmeof::tests::a_wildcard_target_advertises_the_default_routes_address`.
- **fix:** #413: a node's engine answered 500 to `GET /api/v1/discovery` and `GET /metrics` on every poll (stormstorage's, every 15 s), a WARN line each on the console: 1,302 lines per machine in under 3 hours on pvetest1. `adopt-ublk` (and `boot-local`, `boot-iscsi`) never installed the metrics recorder; now every engine that serves the API does, and the tools still record nothing. Discovery that does not run is a 404 (logged at INFO, which the node console leaves out, #243), not a 500. Tests: `cli::tests::every_engine_that_serves_keeps_metrics`, `integration_auth::no_discovery_is_a_404_and_metrics_answer`.
- **perf:** #410 (P1): the flow-over runs flat out unless it makes the node slower. Measured on server8's DRAM-less SSD: ~1 MB/s. By reading (no logs from the node reachable): two brakes that fire whatever the flow-over does to the node. Any volume I/O since the last window gave the disk back for a quarter of a window (#269); a freshly installed node is never without I/O. And the destination's own flush time over 1 s halved the window and paused for a flush (#282); a cheap SSD flushing what the flow-over wrote is that slow by itself, so the window fell to one extent with a persist and a pause each. **Now:** every volume read, write and flush is timed (`fglat`: per-second atomic histograms), kept apart for while the flow-over moves and while it does not (its pauses, the boot grace). The flow-over backs off (window halved, a pause of 0.25–5 s) only when the node's p90 while it moves is past a floor (reads/writes 25 ms, flushes 100 ms) and past 3× its p90 without it, and runs flat out otherwise; a disk slow either way is moved onto at full speed. One persist per 256 moves or 10 s, not one per window (`STORMBLOCK_FLOW_BATCH`, `STORMBLOCK_FLOW_PERSIST_SECS`; the window is `STORMBLOCK_FLOW_WINDOW`, 64). 16 sources read at once (was 8) over 8 NVMe/TCP connections a path (was 4). Health `flow_over.pace` (window, state, reason, the p90s with and without, pauses) and `flow_over.persists`. `STORMBLOCK_FLOW_FLUSH_BOUND_MS` is gone; `STORMBLOCK_FLOW_PACE=0` turns pacing off. Tests: `fglat` units, `the_flow_over_backs_off_only_when_it_slows_the_node`, `a_flow_over_runs_flat_out_onto_a_slow_flushing_disk_and_persists_in_batches`, `a_flow_over_backs_off_when_the_node_is_slower_for_it`; the rate model takes `FLOW_MODEL_DEST_FLUSH_MS`. docs/durability.md rule 10, README.
- **fix:** #428 (P0, forge): volumes made while their records could not be written were lost at the next restart. Forge's hot slab (format 1, 800 GB) grew a record past its 100 MiB copy on 2026-10-10; every persist failed from then, the engine kept serving and making volumes in memory, and the upgrade's restart on 2026-10-14 lost 483 of them; the migration to format 2 refused too, because it wrote the record into both v1 copies first. **Fixed:** while records cannot be written, creates, clones, snapshots and compositions are refused with the reason (each retries the write first, so it clears itself); health `status: degraded` with `durability`; the extent GC pauses and `POST /api/v1/slabs/gc` answers 409; a WARN at 80 % of a slab's reserve; deletes still persist, so removing volumes brings the record under its copy and the fault clears. A migration to format 2 takes the whole region when the record no longer fits a v1 copy, but format 2 measured larger than format 1 for the same volumes, so it does not rescue such a slab (forge's: the cleanup of old releases does). Test `integration_metadata_v2::a_record_too_large_for_either_format_refuses_creates_until_deletes_make_room`. docs/durability.md rule 16.
- **fix:** a boot with no network (a local disk, no `ip=`, no appliance) panicked the kernel: `/init` aborted on `rm -f "${STATE_TOML:?}"`, set only in the network branch by #229's node-state read. Broken since #229 (2026-10-08); real nodes carry `ip=dhcp` and never took the branch. Found by `ci-no-appliance-verify.sh` while checking #427.
- **fix:** #427 (P0, stormcos#561): 12.21 hung on the Dell before PID 1. **Cause:** the Dell booted from its own sda, whose flow-over had been cut short (`slab holds` = 3), so the boot finished it from a fresh clone (`STORMBLOCK_RESUME_SOURCE`). `/init` read the mount list with `slab cat` from sda alone; part of the `stormpump` volume was still only on the clone, the read failed, and `/init` printed "Mount list: none" and went on: root mounted, nothing else, PID 1 with nothing to run. The survey then skipped sda as "the disk this boot runs from" and printed "no local drive to take; writes stay on the appliance", which read as a diskless node. **Fixed:** `slab cat` opens a cut-short disk with its resume source when `STORMBLOCK_RESUME_SOURCE` names it (as boot-local does; it never claims); a list that is not read is said with the reason; a root that names volumes in `/etc/stormblock/mounts` while the boot mounted none is a FATAL before switch_root. The survey says "booting from /dev/sda, this node's own disk" (verdict `taken`), and records why every drive was left (removable, no media, the boot's own disk, the shelf rules, slabs it does not take, foreign signatures). **Diskless is an error, not a mode** (owner on #344): a boot from the appliance that takes no local drive stops with a FATAL naming every drive and why (verdict `failed`); `rd.stormblock.assimilate=off` or the new `rd.stormblock.diskless=1` runs it on purpose, said. Tests: `tests/initramfs-diskless.sh`, `tests/initramfs-mounts.sh` (errors said, the guard), `tests/initramfs-boot-hook.sh` (booting from sda).
- **fix:** #425 (P0): the initramfs runs its network at the DHCP MTU. g16's DHCP offers 9000 (option 26), but the Dell booted with `stormbr0` at 1500 and its NVMe/TCP root at path MTU 1500: the udhcpc script never applied `$mtu`, and udhcpc never asked for it. Now `udhcpc -O mtu` everywhere, and the script's `dhcp_mtu` sets the bond's slaves, the bridge's ports and `stormbr0` (in that order) on bound and renew, before the root connects; a declared `[network] mtu` (now recorded in dhcp mode too) wins; out-of-range values are ignored; the console says `mtu N on stormbr0 (from DHCP)`. `tests/initramfs-mtu.sh` (the block on a fake /sys and a stub `ip`), `ci-dhcp-mtu-verify.sh` (a QEMU guest: busybox `udhcpd` offering 9000 over a veth into `stormbr0`, the real `udhcpc` and the generated script; the kernel's MTUs read back).
- **feat:** #409 (fastetcd#142): ublk flow. **FUA end to end:** a ublk device declares `UBLK_ATTR_FUA` and serves a FUA write (a journal's commit block, an `O_DSYNC` write) with the new `BlockDevice::write_fua`, where it was a write and a whole-volume FLUSH. A thin volume writes each leg as FUA at the drive when its slot is already on the device (`RWF_DSYNC` on the O_DIRECT drive where the drive has FUA, `queue/fua` = 1; a write and the group-committed flush where it has none, since `RWF_DSYNC` there is a kernel flush per request and measured slower), so a writer's commit waits for itself, not for the other volumes' data in the drive's cache; a FUA write that takes a slot or touches parity is a write and this volume's flush. The NVMe/TCP and iSCSI targets' FUA use it too (it was a write and a device flush, #366). `STORMBLOCK_FUA_BY_FLUSH=1` restores write + flush. **Queues:** fixed first: every queue past the first mapped queue 0's descriptors (offset q × a page, not q × the kernel's 24-page command buffer), which no device ever hit with one queue. A new ublk device gets one hardware queue per CPU up to 4 when the volume's slabs are on SSDs, one when they are on a spinning disk (`BlockDevice::rotational`; `STORMBLOCK_UBLK_QUEUES`, 1–16, overrides), the 128-request depth shared out (at least 32 a queue); an adopted device keeps its count. Measured in a QEMU guest with RAM-backed disks: 4 queues took ext4 commits from 8.9–10.8k to 11.9–12.4k a second; on an 8 ms disk they cost 15 % (170 → 140–146: a group commit's flushes arrive spread over four rings), while FUA alone cost nothing there (163–172). Also fixed: a partition read `/sys/block/<partition>/queue/rotational`, which does not exist, so every slab on a partition of an SSD was taken for an HDD; its disk's is read now. Checked against today's code first: requests have been served at once since #264, slabs are O_DIRECT since #140 (a flush writes back no other volume's pages), and a FLUSH with nothing allocated is one device flush per slab, group-committed. Tests: `thin::…::a_fua_write_into_a_slot_on_the_device_flushes_nothing`, `crashdev::…::a_fua_write_survives_on_its_own`, `integration_power_cut::fua_writes_survive_a_power_cut_with_no_flush` and `…_that_tears_writes` (300 cuts each, a third of the writes FUA, each FUA block must read its value after the cut with no flush), `ublk::…::fua_bits_match_the_kernel_header`; `ci-ublk-flow-verify.sh` and `examples/flow_bench.rs` (a QEMU guest: 1 queue + FUA by flush vs the defaults, random I/O and per-writer commit loops, fsync and O_DSYNC, on a fast and an 8 ms disk). docs/durability.md rule 15.
- **fix:** #418 (P0): the API no longer stops behind a compose. forge stopped answering for about a minute under build load (`GET /volumes` 64 s, a `compose/pallet` lost its connection, release 12.17 failed); forge runs 13.7.0, and today's engine still held the volume manager's lock through the whole of a compose. `compose/pallet` read every member twice (the digest, then the check) and `compose/slab` laid a slab, probed and stamped its clones and flushed, all with the manager held, so every create, clone, seal, export and listing waited. Both now plan, create and seal under the lock and do their I/O with none (`VolumeManager::compose_pallet_unlocked`, `compose_slab_unlocked`). A golden's slot check (#370), which reads a slot-table entry per extent on every seal and every clone of a golden, runs outside the lock too (`check_golden_slots_unlocked`, `seal_volume_checked`). `GET /api/v1/volumes` and `GET /api/v1/volumes/{id}` never wait in line for the manager: while a writer holds it they answer from the last published catalog (a volume made since the last persist shows on the next listing). Test `integration_locks::health_and_listings_answer_while_composes_exports_clones_and_seals_run` (a disk with slow reads, writes and flushes; two pallet composes, a slab compose, clones, creates written and sealed, exports; health and listings under 1 s throughout). docs/composed-disks.md §6.
- **feat:** #407: NVMe/TCP sends extents. Every target advertises MDTS 11 (8 MiB) and MAXH2CDATA 8 MiB, so a 1 MiB or 8 MiB extent is one command where a 1 MiB one was 8 (MDTS 5, 128 KiB). A read or write past MDTS is refused (Invalid Field, DNR), and a PDU longer than 32 MiB plus headers drops the connection before anything is allocated (the length was trusted before). The engine's initiator sizes its commands by the target's MDTS (an older target such as forge 13.7 still gets 128 KiB), within its own limit and a 16-bit NLB, and logs the transfer and the path MTU at attach. `BlockDevice::fabric_path` (MTU, jumbo, transfer); health `flow_over.source_path` and one console line per remote source. `STORMBLOCK_NVME_MAX_TRANSFER` (bytes, 4096 to 32 MiB) sets both sides, for measuring. docs/nvme-access.md.
- **feat:** #326 (stormvm#63): `POST /api/v1/volumes/{id}/cidata` writes other config drives too. A file path keeps its directories (`/combustion/script` lands at `combustion/script`, laid as a tree; until now every path was cut to its last component), and `"keep_case": true` writes the label exactly as given (`combustion`) in the boot sector and the root directory's label entry, for readers that look up `/dev/disk/by-label/<name>`, and gives every name with a lower-case letter a long-name entry, so `script` reads as `script`, not `SCRIPT` (combustion copies `combustion/` onto a case-sensitive filesystem before running it). A flat seed without `keep_case` is written as before (`CIDATA`, upper case). Refused with 400: a label that is not 1–11 printable ASCII characters (it was silently cut to 11), a path with `.`/`..` or naming no file. `image::fat::LabelCase`, `format_from_tree_labelled`.

### 2026-10-11
- **feat:** #90: NVMe/TCP over several NICs. `[storage] interfaces = [...]` (or a comma-separated `$STORMBLOCK_STORAGE_INTERFACE`) names every storage NIC.
  - **Targets** (shared, forge, `/serve/v1`) told a wildcard listen on every storage address. Each listener is bound to its NIC (`SO_BINDTODEVICE`), so replies leave by the NIC a connection came in on.
  - **Advertising:** the discovery log has one record per address per subsystem, and attach replies list every address in `addresses`. Boot claims add `addresses` and `uri_multipath` (`boot-claim` uses it); `address` and `uri` stay the first path.
  - **The engine's initiator** takes `nvme-tcp://a:p,b:p/<nqn>?nsid=N&iopolicy=round-robin|queue-depth`: a path per address, `STORMBLOCK_NVME_TCP_QUEUES` connections each. Each connection is bound to the local storage NIC on the path's subnet (device + source address), paths are picked round-robin or by queue depth, and a failed path is skipped for 5 s while the retry goes by another (`NvmeofDevice::path_stats`).
  - **Health** lists `data_paths` when there are several.
  - **Checked:** `ci-nvme-multipath-verify.sh`, two QEMU guests on two links on one subnet: B's import split 27.6 / 29.7 MB over its two NICs, A received on both, and with one link down the next import ran over the other.
- **feat:** #87: goldens in and out of a slab with no engine. `stormblock clone --slab … --golden <image|sealed volume> --name <clone> [--size]` imports a raw/qcow2/vmdk golden into the slab once, as the sealed `golden-<stem>-<sha16>` (sha256 of its content; a second `clone` of the same content imports nothing), and makes a copy-on-write clone with its own filesystem UUID, checked, recorded in the slab. `stormblock golden --slab … --from-volume <v> --out <file> [--seal]` writes a volume out as a golden image (sparse; ext4 checked first; `--seal` seals it in the slab too); `golden --size` is now needed only with `--tar`. A freshly formatted slab (no records, nothing allocated) is opened as empty, with an array of its own. `attach` writes the volume records back to the slab when it releases a writable volume. `image::offline`; `ci-clone-verify.sh` (the round trip with the built binary, ublk and a kernel mount in QEMU).
- **feat:** #85: the data path on its own network. `[storage] interface` (`$STORMBLOCK_STORAGE_INTERFACE`; `address`, `advertised_addr`, `mtu`, `wait_secs`) names the storage VLAN — a VLAN sub-interface or a second port with its own subnet and MTU. The NVMe/TCP and iSCSI targets (shared, forge, `/serve/v1`'s listener and portals) bind its address where they were told a wildcard (`netif::data_bind`); attach replies (`/v1`, `/api/v1`), boot claims, discovery log pages and `/serve/v1` advertise it (`StormBlockConfig::data_host`), while the beacon's `mgmt_addr` and forge's trust URL keep the control address. `[management] interface` puts the discovery beacon on the control network (`IP_MULTICAST_IF`, the group joined there) and is the control address when `advertised_addr` is unset. Health reports `data_path` (`up`, `down`, `no_address`, `missing`; address, MTU against `[storage] mtu`, `mtu_mismatch`) and `control`, with `status` still `ok`: the node answers, its volumes do not. Beacons carry `data_addr` and `data_path`; a peer whose data path is down stays listed and leaves placement. A storage interface with no address after `wait_secs` (30) leaves the data targets on loopback, never the LAN, with an ERROR. `src/netif.rs`, docs/storage-network.md, `ci-storage-net-verify.sh` (a QEMU guest with a VLAN at MTU 9000). Breaking for library callers only: `mgmt::forge::target_from` takes the whole config.
- **feat:** #82: a vhost-user-blk backend. `POST /api/v1/volumes/{id}/attach {transport: "vhost-user-blk", mode?}` serves the volume on a Unix socket (`<data_dir>/vhost/<id>.sock`) to a VMM on this node: the guest's virtqueues handed to the engine with no kernel block device on the host. virtio-blk IN/OUT/FLUSH/GET_ID/DISCARD/WRITE_ZEROES, the volume's block size, up to 8 queues, read-only enforced at the device; one VMM at a time, reconnect; held against delete; removed on detach and daemon stop. Only when asked for, and only for this node; `/v1` refuses it. No dirty log (QEMU blocks live migration with it), no inflight tracking. `drive::vhost_user_blk`, `mgmt::vhost_export`, docs/vhost-user-blk.md, `ci-vhost-user-blk-verify.sh` (a QEMU guest, rw then ro).
- **feat:** #64: `POST /api/v1/stormfs/copy {from, to}`: one StormFS chunk's bytes onto another (cross-volume, cross-tier) inside the engine, for tier migration (allocate → copy → commit → deallocate) without the bytes leaving the node. Equal, non-zero lengths and no overlap (400); both ranges must be StormFS chunks (409: it never allocates and never touches space StormFS was not given); a sealed target 409; repeatable; the source only read; the target flushed before the answer. `chunk::copy`, `ChunkMap::covers`; docs/stormfs-api.md.
- **fix:** #102: a pallet `priority` or `tries` past 15 is refused instead of masked into the 4-bit GPT attribute (20 was laid as 4, below a sibling at 10, and verified fine). Refused when an image spec is read and again by `ImageBuilder::build`, so nothing is laid down, with the pallet's name and the range in the message. Also refused by `PalletManager::publish` (`POST /api/v1/pallets` answers 400, `pallet publish`) and by `compose/disk` partitions (`PalletError::AttributeRange`, `pallet::manager::check_attributes`).
- **feat:** `stormblock golden` names what a failed check found (#86): each problem (first 20) with its pass, code, message and the path of every inode it names, at WARN (printed on stderr); the error counts them per code. `fs::ext4::explain` (one tree walk, only when a problem names an inode). Found with it: tinyanvil's SELinux + ACL tar fails on mkfs-ext4's checker not counting an inode's xattr block (e2fsck 1.47.3: clean; mkfs.ext4.rs#25), and fio-ext4 stores POSIX ACLs in the userspace format (fio.ext4.rs#14). Test `a_tar_with_selinux_labels_and_acls_unpacks_and_checks_clean` ignored until #25.
- **BREAKING (build):** #161: `nvmeof` is no longer a feature. NVMe-oF/TCP is always built: every node, forge, `/serve/v1`, the boot claim and remote slabs use it, and nothing ships without it since RouterOS stopped (owner, 2026-09-28). A build without it did not compile, and by now failed in far more places than the four the issue found (the boot claim, forge trust, the initiator in the CLI). The 90 gates and the six branches that existed only for a build without it are gone. `--features nvmeof` is now refused by cargo; nothing in glennswest's repositories passed it except this README. `--no-default-features` is the small build (NVMe-oF only), and `--no-default-features --features iscsi` builds too.
- **chore:** #169: dead code and empty features removed.
  - `target/nvmeof/zerocopy.rs` (an io_uring zero-copy C2H send nothing called; the targets send through tokio) is gone, as are `drive::IoOp` and `drive::IoCompletion` (unused).
  - The `arm64` and `mikrotik` features gated no code, so `--features mikrotik` stripped nothing; they are gone. A small build is `--no-default-features --features nvmeof`.
  - **Found and fixed:** `--no-default-features --features nvmeof` (the small build) did not compile. #364 inserted `pub mod catalog;` between `#[cfg(feature = "stormfs-data")]` and the `pub mod chunk;` it gated, so the volume catalog every build needs was gated and the StormFS chunk lifecycle was not. Both are back where they belong, and two iSCSI-only items that warned there are gated. The small build, `nvmeof,iscsi`, the default and `cluster` each build with no warning.
  - **Kept, said so:** the shared-ring IPC server (`drive/uring_server.rs`), started by nothing, is #82's (vhost-user-blk) starting point and the counterpart of StormFS's client. Its module doc and the README say it is not started.
- **test:** #135: a test never leaves a ublk device behind. `tests-runtime`'s `ublk_resize` takes its device down on every way out (a drop guard: the server told to stop, then STOP_DEV + DEL_DEV if the device is still there), and starts by removing devices whose server is gone, naming each (`drive::ublk::remove`, `drive::ublk::orphans`). Tests ask for no user recovery (non-recoverable is the default). `ci-ublk-cleanup-verify.sh` proves it as root in a QEMU guest: a clean run, a panic with the device up, an abort (which leaves an orphan), and the next run's sweep.
- **fix:** #121: `migrate_to_slab` (`stormblock migrate-boot`) frees the source slab's slots. A moved extent's source is owed until the record naming its copy is durable (b270bfd), and nothing paid it, so an evacuated slab kept every slot. That record is the destination's slot table (migrate-boot has no volume manager), so the destination is synced first, then the owed slots are freed and the source synced. A destination that does not sync frees nothing. Test: `boot_iscsi::migrate_boot_volumes_between_slabs`: every source slot free after the migration, and reopened from the files, the source is empty and the destination records the three copies.
- **chore:** #196: `Dockerfile` and `Dockerfile.aarch64` removed. They built nothing that ships: rust 1.75 (the tree needs 1.95), no `--locked`, an aarch64 feature set that was neither the RouterOS profile nor measured, and nothing builds them. stormblock ships as goldens through stormcos's `build-goldens.sh`, and RouterOS is not shipping (owner, 2026-09-28). Nothing in glennswest's repositories refers to them.
- **feat:** #154: `POST /api/v1/slabs/rebalance`, so a drive that was added is used, not only filled by new writes.
  - **Planned read-only:** pools are role + slot size; dedicated and quarantined slabs are left out. Extents move from slabs above the pool's mean fill to slabs below their share, keeping each volume's legs apart at its own rung (and never planning two legs of one extent onto one slab). Parity volumes' extents stay.
  - **Dry run unless `"dry_run": false`.** The moves then run in the background, each with only its slot's fence held (`migrate_leg_unlocked`), yielding to live I/O, capped by `max_bytes_per_sec`, persisted and released every 64. `GET` reports progress; `DELETE` stops it.
  - **The drain** now copies a data leg the same way (it held the map and the registry across each copy, #269's shape) and yields to live I/O between moves.
  - **Not decided:** whether a drive added while running gets a slab and a rebalance by itself (decision 3, asked on #154).
  - **Tests:** `integration_rebalance` (an added slab takes half a single-copy volume, evenly, every byte kept, the next plan empty; a mirror on two slabs rebalanced onto a third never has two legs on one slab).
- **fix:** #124: `image build` makes every clone a `[[slab.golden]]` lists in `clones = [...]`, not only the first. Each is a CoW clone of the golden, stamped with its own filesystem identity, checked for a distinct name and counted in the slab's space, and reported with `clone_of`. The list was parsed and never read. Test: `image::build::out_kind_tests::every_clone_a_golden_lists_is_made_with_its_own_identity`.
- **fix:** found by #124's test: a slab or partition sized `rest` never fitted its image. It was sized to the largest free run counted from the end of the GPT, which is not 1 MiB aligned, and the allocator then starts the partition at the next boundary. `Gpt::largest_allocatable_bytes` measures from that boundary. The image builder's `rest` and the pallet manager's "does it fit" checks use it, so the latter no longer say yes to a copy the allocator then refuses.
- **fix:** #116: an NVMe-oF discovery record never says the bind address. The shared target, forge's target and the serve listener (where every per-volume subsystem lives since #188) built their advertised address as `format!("{host}:{port}").parse()`. A host *name*, or a bare IPv6 address, failed that parse, and the record fell back to the bind address: `0.0.0.0` on a wildcard listener. `target::nvmeof::advertise_at` takes an IP literal as it is and resolves a name (IPv4 first). A target left advertising a wildcard warns at start. Tests: `target::nvmeof::tests::an_advertised_host_is_an_address_or_nothing`; `integration_nvmeof::the_discovery_record_names_a_dialable_address_for_a_host_name` (wildcard bind, `localhost` advertised: the record says 127.0.0.1 and the advertised port).
- **fix:** #166: with `--features ui`, `/ui` (and `/`) were served without the API token, their create and delete forms included. They were nested after the credential layer, and `Router::layer` wraps only the routes that exist when it is called. They are now nested inside `api::router` before the check. A UI page needs the node token, and a UI change (any POST or DELETE under `/ui`) is destructive: it needs the admin token or a storage-admin review (#274). Tests: `serve::api::tests::a_ui_change_is_destructive_and_its_pages_are_reads`; `integration_destructive::the_web_ui_is_behind_the_token_and_its_forms_behind_the_admin_gate` (with `--features ui`).
- **fix:** #166: `--features ui` builds again without `cluster` (the cluster placeholder page's node rows were `()`, which askama's template check refused). And an import #165 left unused (`RaidArray` in `src/cli.rs`, a warning in the default build) is gone.

### 2026-10-10
- **docs:** #345: `docs/boot-hooks.md` documents the boot's storage inventory: what it prints, the WARNING for a controller with no driver, and the bounded wait for drives (`STORM_STORAGE_WAIT`, 30 s). `ci-storage-inventory-verify.sh` (the inventory on a real kernel in QEMU) now carries the shelves block the inventory calls since #347.
- **feat:** #176 (#51 item 3): `GET /api/v1/volumes/{id}/legs[?start=&limit=]` says where every leg of a volume's extents is on its drive, for a reader that must not reconstruct RAID and takes one good leg instead.
  - **What it reports:** each mapped extent's legs (primary, then mirrors) with the drive (path, serial, WWN, model: the disk, not the partition), the slot's absolute byte offset on it, and `ok`, `failed` or `missing`. A parity volume's stripes carry their P and Q legs apart. Pages of up to 65536 extents, with `next`.
  - **How the offset is found:** `BlockDevice::drive_offset` (a partition adds its start).
  - **Test:** `integration_placement::each_legs_place_on_its_drive_holds_the_extents_bytes` (slabs on partitions 1 MiB into three drive files; every mirror and data leg read off the file at its offset; P is the XOR of its stripe; pages; by name).
- **feat:** #165: config sections that were parsed and never acted on.
  - **`[[arrays]]` and `[[volumes]]` now act at the daemon's start**, and `--raid`/`--volume` are the command line's way of declaring them, as `merge_cli` already merged them. Never destructive:
    - an array whose name is a set already assembled is that set, never made again;
    - otherwise it is made only from drives that opened, are no set's member and carry no slab, or not at all, with the drive and the reason named;
    - a volume is made when none of its name exists, never resized.
  - **`[reactor]`'s `cores` and `pin_cores` are used**; `--reactor-cores` wins over `cores`.
  - **`[boot]` and `[cluster] replication_mode`/`replication_factor` are removed.** Nothing serves iPXE templates, and cross-node copies are stormstorage's (#179). A file that still sets them loads, with a warning naming each.
  - **Fixed along the way:** `merge_cli` dropped `--volume name:size:policy`'s policy. It reaches `[[volumes]] redundancy` now, and a config volume's redundancy is checked at validate.
  - **Tests:** `cli::config_arrays_tests` (made once, found again after a restart with the data kept; not made over a drive holding a slab; retired keys warned).
- **fix:** #230: `ci-compose-disk-verify.sh` runs unprivileged on a build VM (`sc-build 'cargo build --locked && bash ci-compose-disk-verify.sh'`). It took its binary from `/build/cargo/…`, which no longer exists, worked under `/build/work`, and needed root for a ublk attach, a mount, and shim and grub out of `/boot/efi`.
  - **Now:** the composed disk is served over NVMe/TCP. The host's kernel in QEMU checks 4096-byte sectors, the two partitions, the ESP and the kernel's digest inside the pallet. `stormblock pallet verify` reads the namespace through the engine's own initiator. OVMF boots the disk as a 4Kn NVMe drive, with stormuefi (built from its repo) starting the pallet's kernel, command line and initramfs.
  - **Also:** both it and `ci-boot512-verify.sh` now name the admin token in the engine's config. Creating a slab has been a destructive verb since #274, and `ci-boot512-verify.sh` stopped at it. Both also skip native multipath's hidden path node (`nvme0c0n1`) when looking up the device, as `ci-media-verify.sh` does.
- **fix:** #381: forge's trust handed to a node (`ca.crt`, `url`, `from`) is written 0644 whatever the process's umask. Under umask 077 they came out 0600, unreadable to the services that read them. Found by `check.sh` on a build VM whose umask had become 077.
- **perf:** #401: the install's flow-over writes the way a slow (SMR) disk wants it.
  - **Coalesced:** a window's sources are read from the appliance in parallel. Their copies are written to the local disk in slot order, neighbours merged into one write of up to 32 MiB (`STORMBLOCK_FLOW_RUN_MB`), read back once per write and published with one sweep of the maps. Before, each extent was its own 1 MiB write and read-back, 8 at once in whatever order they finished, and each swept every map. A fence is never waited for while others are held: a slot in use moves on its own afterwards. `STORMBLOCK_FLOW_COALESCE=0` restores the old path, for measuring.
  - **Zeros not copied:** an extent that reads as all zeros is unmapped from every map naming it (a golden and its clones) and reads as zeros. One with another leg, or in a volume with parity, is copied as before.
  - **Discard first:** a fresh lay discards the whole drive, a re-lay its system partition. A block device now takes a discard whenever the kernel advertises one (`queue/discard_max_bytes`), so a drive-managed SMR HDD that takes TRIM gets it, and with it the engine's ordinary discards. A conventional HDD still gets none (before, no HDD did).
  - **Measured:** health `flow_over` (`moved`, `zeroed`, `bytes`, `seconds`, `mb_per_s`, `extents_per_s`, `eta_seconds`) beside `flow_over_remaining`, and the progress line. The rate model on a build VM (6000 extents, 300 goldens, a file on a virtual disk through the page cache, so no SMR) was idle 25.5–50.0 s before and 30.3–54.0 s after, and 39.2 s before and 27.5–41.0 s after with a foreground writer. The copy phase is ~25 % longer on that disk (sources read before the run is written); what a shingled disk saves is not visible there. Test: `install_tests`' flow-over tests and `a_flow_over_writes_large_runs_in_disk_order_and_does_not_copy_zeros` (one or two ascending writes for 32 extents, zeros unmapped in a golden and its clone).
  - **Fixed along the way:** an emulated drive's zero (discard, write-zeroes) of a large range visited every page, and on a volatile drive built one per 64 KiB: a whole-drive discard took 7.6 GB. It now visits what the drive holds.
- **perf:** #300: an emulated drive's directory backing now costs what is written, not the range it touches.
  - **How:** each chunk file is opened once and its handle kept (`OPEN_CHUNKS`, 256; the least recently used is closed past that). Which chunks exist is known, so there are no `exists()` probes. Held bytes are counted per chunk from one `fstat` after each change, never by rescanning the directory. Zeros written where nothing is stored create nothing.
  - **Fixed along the way:** the old count added every non-zero write again, so overwrites inflated `stored_bytes`.
  - **Measured** through the daemon's API (`ci-emulated-format-verify.sh`, two 256T emulated slabs, `POST /api/v1/fstemplates`): 1T in 8.3 s on directory backing against 5.1 s in memory (stormcos#92 had seen more than 180 s); 16T in 66.9 s against 40.5 s. `/api/v1/health` answered within 1.5 ms throughout, and nothing stalled.
- **build:** #300: mkfs-ext4 `v4.1.0` and fio-ext4 `v1.8.0`, moved together (was v3.0.0 / v1.7.0). v4's format streams (mkfs.ext4.rs#10), and `fsck` repair replays a dirty journal first. `FsckOptions` literals name `preen`.
  - **1 PiB, not yet:** a 1 PiB format completes in core (300 s straight onto an emulated drive), but v4.1.0's check asks for 32 GiB (a one-bit-per-block map), so a 1 PiB template cannot seal. The fix is mkfs.ext4.rs#11, which ships in v4.1.1 (tag pending: mkfs.ext4.rs#20); the pins move again with a fio-ext4 that pins it (fio.ext4.rs#13).
  - **Measured** through the template path on two directory-backed drives: 16T 70 s, 64T 264 s, 256T 781 s. The format through a thin volume costs ~10× the formatter's own time: #403.
  - **Tests (ignored, minutes):** `integration_emulated::an_ext4_template_of_a_petabyte_is_formatted_in_core` and `…an_ext4_format_straight_onto_an_emulated_drive`, sized by `STORMBLOCK_PIB_TEST_SIZE`.
- **perf:** #300: a thin volume's `discard` and `write_zeroes` visit only the extents mapped in the range. They looked up every extent of it, so a 64T format's zeroing of unmapped inode tables was millions of lookups (64T template: 348 s → 264 s).
- **perf:** #255: RAID-6's Q and GF(2^8) multiply now have AVX2 and NEON paths, as P already did.
  - **How:** P and Q are computed in one pass over the strips, held in registers (Horner's g·q ^ d; g·x is a shift plus a masked 0x1D). Multiplying by a constant (Q's read-modify-write, recovery) uses split-nibble table lookups (`pshufb` / `vqtbl1q`). Recovery and `q_update` use the level detected for the process.
  - **Measured** on a 9+2 stripe of 64 KiB strips (build VM, `cargo bench -p stormblock-benches --bench parity -- raid6_9`): P+Q 7.45 → 66.5 GiB/s; Q's read-modify-write 4.3 → 66.8 GiB/s.
  - **Tested:** `parity::tests::every_simd_level_matches_the_portable_code` covers 1–12 strips, lengths around the vector widths, and every constant. NEON is checked by `ci-parity-aarch64.sh`, which builds the module alone for aarch64 and runs it under qemu-user.
- **chore:** the musl release build's 14 warnings fixed (they had been hidden by filtered check output): extra parentheses, unused imports, an unused `mut` without `ui`, an unused argument, an assignment never read, `take_local_disk`/`flow_system_half` limited to tests, the unused `ensure_nvme_namespace` wrapper removed, the build's held export renamed `_export`.
- **feat:** #391 (P0): a local drive rides through a controller reset. Every block device opened by path (a slab's drive) is wrapped in `drive::ridethrough`: a transport error (EIO, ENXIO, ENODEV, ENOLINK, ETIMEDOUT, EAGAIN, EBUSY, EREMOTEIO, ESHUTDOWN, ECONNRESET, not ready) is retried with backoff (100 ms to 2 s) for a window, 60 s by default (`STORMBLOCK_TRANSPORT_WINDOW_SECS`, 0 = off). Medium errors and bad requests are not retried. Meanwhile ublk requests wait, so filesystems above see a slow I/O, not EIO. Past the window the drive is given up loudly: an ERROR line, and `gave_up` in the new `drives_unreachable` list in `/api/v1/health`. Each I/O then tries once until one goes through, which clears it. Metric `stormblock_transport_retries_total{drive}`.
  - **Tests:** unit tests (ridden through, medium error not retried, given up past the window and cleared once back). `ci-hba-reset-verify.sh` runs a QEMU guest whose slab is on a virtio-scsi disk: the disk goes offline for 8 s under a write+fsync load over ublk (no EIO, every acknowledged block reads back, health names the drive while it is away), then offline for 30 s past a 20 s window (`gave_up`, logged, a write works once it is back).
  - **Docs:** durability.md rule 14 and README health.
- **build:** #211: the three criterion benches (`parity`, `extent`, `pdu_parsing`) moved to their own workspace member, `benches/` (`stormblock-benches`, `publish = false`). criterion, and plotters behind it, is no longer a dev-dependency of `stormblock`, so test builds don't compile it. `cargo bench -p stormblock-benches` runs them. The root sets `autobenches = false`, or `--all-targets` takes `benches/*.rs` as its own and asks it for criterion.
- **test:** #266: `integration_raid_sets::the_api_answers_and_a_pinned_volume_deletes_while_a_rebuild_runs`. On a RAID-1 head (a dedicated array with a pinned volume), while a rebuild onto a slow new member runs, `/v1/nodes/capacity` and `/api/v1/arrays` answer within 2 s, and the pinned volume's and the array's DELETE each finish within 10 s. The stall seen on b64c3ee is not reproduced since #358, #364 and #252.
- **feat:** #271: `GET /api/v1/volumes/{id}/digest` gives the sha256 of a sealed volume's every byte (its size), on the node token. A verifier (sectionsystems, the compliance checker) compares goldens without exporting them.
  - **Caching:** read once per seal and kept on the volume; any change of the sealed flag forgets it, and `?refresh=true` reads it again.
  - **An unsealed volume:** 409.
- **feat:** #256: RAID sets.
  - **A `failing` drive is replaced by a spare while it still serves:** writes are teed to both drives, a copy runs under the stripe locks, then the spare takes the slot. The set keeps full redundancy throughout, and a read error mid-copy turns it into a rebuild. `…/members/{slot}/replace` on an active slot does the same.
  - **A `missing` drive (or one gone at assembly) keeps the set's bitmap,** recorded in the slot table's padding. When it comes back it is re-added with only the chunks written meanwhile, not a full rebuild.
  - **Reshape and grow** are #387.
- **test:** #297: `a_flow_over_copy_holds_no_lock_the_node_needs` now checks that the other volume's write and flush finish while the move is still held, with a 60 s hang guard instead of a 2 s budget. That budget failed once on a loaded build box.
- **test:** #385: `install_tests::an_install_back_to_the_older_release_keeps_every_claim`. Two claims (clones of a node-made blank, in the system half, #317) are made across installs of N, then N+1, then N again; both keep every byte. The claim pvetest1 reported lost was deleted by stormcentral's own survival check after its first read-back (stormcentral#689), not by the install.
- **feat:** #219: `PATCH /api/v1/volumes/{id} {name, force?}` renames a volume. A PVC claimed from a pre-#137 standby clone no longer has to keep its `standby-…` name.
  - **Who:** it is destructive, so the admin token or a reviewed bearer.
  - **Refused:** a name another volume has, and a sealed volume unless `force` (goldens are found by name).
  - **What follows the volume:** attachments, synonyms and templates, which go by id.
- **feat:** #214: `[stormfs] api_token` (or `token_file`) is sent as `Authorization: Bearer` on the StormFS register and deregister, so stormstorage can require a token on them (stormstorage#6).
  - **No token configured:** the same as before, no header.
  - **An unreadable token file:** registration stays off, with an error.
  - **The token itself:** never shown or serialized.
- **fix:** #197: messages and doc comments named `STORMBLOCKMK_*` environment variables that nothing reads. They now name the real keys:
  - `[serve] iscsi_enabled`: the iSCSI refusals in the API, the wiring status and the reconciler;
  - `[serve] portal_span`: an exhausted portal range;
  - `[serve] reap_secs` and `reap_apply`: the template reaper;
  - `[management] require_auth = false`: an open node.
- **fix:** #197: `stormblock_allocated_bytes` was described but never set. It is now the sum of the volumes' `allocated_bytes` (what they hold alone), read from the published catalog on each scrape.
- **feat:** #382 (owner's (A) on stormcos#241): a Kubernetes bearer is accepted for ordinary verbs too, after a TokenReview and SubjectAccessReview on `storage.storm.io`.
  - **Ordinary verbs:** `get`, `list`, `watch`, `create`, `delete` and `update`, mapped from the method and path (also `/apis/storage.storm.io/v1/`).
  - **BREAKING (for roles):** destructive verbs are now reviewed as **`destroy`**, which only a role granted all of `storage.storm.io` holds. Making a golden and its ticket stay `create` on `goldens` (#143).
  - **Unchanged:** the node token, the admin token, and a node with no `[management.kubernetes]`.
- **chore:** #371: the test container moved to glennswest/stormblock-test (stormcentral#601). Its `short` suite passed on C2NR0Q2 from there, in run 35325a71aa (stormblock-test#3).
  - **Removed here:** `test/` and its workspace member; `Cargo.lock` loses `stormblock-test` in its own commit.
  - **`check.sh` stage 1:** now the musl release build of `stormblock`, plus that repo's own check when `STORMBLOCK_TEST_DIR` names a checkout. It is private, so a build VM does not clone it.
  - **Docs:** README and CLAUDE.md point there, with what it relies on from here.
- **feat:** #378 (stormuefi#18 decided): pallet signatures in the format.
  - **Where it sits:** one Ed25519 signature with a 16-byte key id (SHA-256 of the public key), in the superblock's reserved area (180–263). It is covered by the superblock CRC and invisible to older readers.
  - **What it covers:** `"STORMPAL-SIG-V1\0"` ‖ manifest digest ‖ pallet version ‖ kind.
  - **The reader crate:** `stormblock-pallet-format` gives `Superblock::signature()` (unsigned / Ed25519 / malformed), `signing_message()`, and `key_id_of` (with `verify`), with no allocation.
  - **Signing a built pallet without rebuilding it,** checked against the public key before anything is written:
    - on a drive or image: `pallet signing-message`, `attach-signature`, `sign --key`, and `GET/POST /api/v1/pallets/{id}/signature`;
    - a composed pallet volume: `GET/POST /api/v1/volumes/{id}/pallet-signature`, which makes a sealed copy-on-write clone (one new slot) and leaves the shared source alone.
  - **Listings:** pallet listings show the signature.
- **fix:** #336: an fstemplate seal records the template `Ready` only once its volume is sealed. Before, it persisted `Ready` first, so a failure or a cancelled request in between left a ready template whose volume was not sealed, which every clone refused (#281).
  - **Its own task:** `POST /api/v1/fstemplates/{id}/seal` runs on a task, so a caller that gives up (the registry's 30 s) no longer cancels it halfway.
  - **A cut between the two:** a start after one finishes the record instead of reformatting.
  - **One timing line per seal:** the check, the wait for the volume manager, and the seal; a WARN above 5 s.
- **fix:** #65: a drive's `DeviceId.uuid` is derived from who it is, not minted at every open, so the drives API's id for a drive survives a close, a reopen and a restart.
  - **How it is derived:** a block device uses its WWN, else model + serial (+ NVMe nsid), else its path; a partition opened on its own adds `:part<n>`.
  - **Other kinds:** a file uses its canonical path; a `PartitionDevice` uses its parent and offset; an `iscsi://` drive uses its URI, as `nvme-tcp://` already did.
- **fix:** #57: the hazards on the pallet copy/move/install path.
  - **A copy is unproven:** a pallet copy (mirror leg, local-boot install, image `from_image`, `pallet copy`) lands with `successful` clear and 3 tries, and earns the bit on its first good boot. A relocation (`move`, `convert`, whole-drive `adopt`) keeps its attributes.
  - **Moving a boot pallet is refused unless forced:** `pallet move --force`, or `"force": true` on the API. Its ESP stays behind.
  - **The image spec:** it gains `successful = true` for the proven fallback, and refuses `tries = 0` without it, which used to build a pallet that never appears in the ladder.
  - **`docs/pallets.md`:** a copy gets a new UniquePartitionGUID and a move keeps it; GUIDs can still repeat across drives (dd, RAID legs), so a lookup by id must expect several.
- **fix:** #66: `DELETE /api/v1/drives/{id}` refuses (409, unless `force`) a drive that carries a slab `POST /api/v1/slabs` formatted. The guard compared devices by pointer, and the slab API opens a device of its own, so it never fired. It now matches by device, path or disk, as the drive's slab listing does.
- **feat:** #143 (owner: 1A, 2A): a stopped VM's disk becomes a named golden.
  - **The verb:** `POST /api/v1/goldens {volume, name, provenance}` snapshots the volume (refused while in use unless `force`), seals the snapshot, digests every byte (sha256), and names it `golden-<name>-<sha12>`. It never overwrites; the same content again answers the existing golden.
  - **The record:** source, parent, provenance and caller, in `goldens.json`.
  - **Who may call it:** it is destructive, so the admin token or a Kubernetes bearer allowed `create` on `goldens`.
  - **The reply:** an expiring ticket URL (`GET /api/v1/goldens/{name}/content?ticket=…`, Range, open to the ticket alone) and the body for forge's `POST /api/v1/volumes/import`.
  - **The import:** it gains `sha256` (a mismatch fails `verify`), `parent` and `provenance` (recorded as an imported golden).
  - **Also added:** `GET /api/v1/goldens[/{name}]` and `POST /api/v1/goldens/{name}/ticket`.
- **feat:** #152 (owner: the master's recommendation, A with C's switch): pool admission under per-drive overcommit.
  - **Overcommit per drive:** `PUT /api/v1/drives/{path}/overcommit {enabled, ratio 1-16, drive{uuid,wwn,serial,path}}` (stormdrive#13). It is kept in `<data_dir>/overcommit.json` and matched to slabs by WWN, else serial, else path. `GET` reads it back.
  - **Pools and their numbers:** a pool is a role, or a dedicated array slab.
    - `promisable` = capacity × ratio;
    - `committed` = written + what unsealed volumes can still take (extents not held alone × legs).
  - **Where it is reported:**
    - `committed_bytes` and `pool` on every `GET /api/v1/slabs` item;
    - `capacity` on `GET /api/v1/slabs/pool`;
    - `stormblock_capacity_*_bytes{pool}` and `stormblock_slab_committed_bytes` on `/metrics`.
  - **Admission:** checked when a claim binds (volume create and clone, template clone and claim, `/v1` create).
    - **System half:** never refuses.
    - **Data half:** `[capacity] admission = "report"` (the default: admitted and logged) or `"enforce"` (taken back, 507).
### 2026-10-09
- **feat:** #202 (owner's decision B): a `boothost/default` claim's `serial` finds the host it is an operator-set **alias** of, keeping that machine's image, and the MAC becomes an alias of it too.
  - **Not by name:** a host merely *named* by a serial is never claimed this way. That is what keeps the MicroCloud blades, which share a chassis serial naming server1's old host, apart.
  - **Order:** a MAC a host already has still wins. Otherwise the MAC path runs as before (#200).
- **feat:** #245, step 1 (owner's decision A): a format-2 metadata reader skips key kinds it does not know, instead of refusing the disk. This includes one left with no volume beside it by an older engine's delete. Nothing is written differently yet. Step 2 (a sealed volume's `digest` key, checked in the background, read by `slab holds` as "intact") writes such a key, and is safe only once every release a node could roll back to carries this reader.
- **feat:** #379 (owner's decision on stormcentral#416, replacing the handed-over token): the engine accepts a client certificate forge's CA issued as admin.
  - **New settings:** `[management] tls_admin_ca`, `tls_admin_crl`, `tls_admin_names`.
  - **What counts:** the certificate is verified against forge's CA alone, with forge's CRL, and must be valid for a listed identity (SAN DNS name). Any other certificate forge issued, which every enrolled node holds, is no credential here, and neither is a revoked one.
  - **Unchanged:** a node-CA certificate is still checked against the node CA alone, at the node token's tier.
  - **Audit:** `client-cert-admin:<name>:<fingerprint>`.
  - **Dependency:** `rustls-webpki` named directly (already in the tree, through rustls).
- **feat:** #380 (stormcos#470): `/init` keeps a read-only root read-only.
  - **`ro` / `rw`:** on the kernel command line, the last one given wins, as the kernel reads them. `ro` mounts the root read-only (ext4 `-o ro`: no mount count, no times); neither leaves the default.
  - **Hostname and resolver:** always written to `/run/hostname` and `/run/resolv.conf` (the initramfs's `/run`, which becomes the root's), directly rather than through a link. Into `/sysroot/etc` only on a read-write root whose files are not links (older goldens).
  - **Read-only root:** a container mount point the root does not have is named in the warning, and the legacy fstab registrations warn instead of failing.
  - **Test:** `tests/initramfs-root-ro.sh`.
- **feat:** #354: forge acts on a machine's boot override from stormipmi (stormipmi#70).
  - **Reading it:** with `[management] boot_override_url` (or `$STORMBLOCK_BOOT_OVERRIDE_URL`) set, every boot claim and intent read fetches `<url>/api/v1/machines/<tag>/override` and acts when `actor == "forge"`.
  - **`hold`:** the claim is refused (423) while it stands, and nothing is reported.
  - **`install`** with a release: `boothost/<tag>` is pointed at that published release and the intent set to `install`. The result is reported `ok` when the disk is laid (#220), or `failed` when this forge has no such release.
  - **`local`:** the intent and the claim say `local`, and the initramfs boots the disk, no install.
  - **`recovery`:** the claim says `recovery`, and the initramfs boots the claimed image and touches no local drive.
  - **Reporting `local` and `recovery`:** the initramfs's own claim (agent `stormblock-initramfs`) reports them done.
  - **Results:** sent with `boot_override_token_file`. The applied override is shown on the host record (`boot_override`).
  - **Initramfs:** `boot-claim` writes `/run/stormblock/override`.
- **fix:** #172 (pvetest2, 12.06-flowsdn over 12.03-flowsdn): a keep-data install over a data half with no room for what the release brings in was laid anyway.
  - **What happened:** the flow-over stopped on "destination slab is full" with 13589 extents still remote. After the install's power cycle, the remote half is quarantined again (#239), so every new allocation got ENOSPC. ublk returned EIO, and fastetcd's ext4 went read-only for good.
  - **Install:** the plan now counts the release's data-half slots the node does not already hold, and refuses the install, before anything is written, when the data half lacks them plus 5 % and 64 slots of headroom. The refusal names the numbers; the data stays untouched and the node runs from the appliance.
  - **Flow-over:** one that gives up says why on the console and in health (`flow_over_stalled`): the local slab full, or extents that would not move.
- **feat:** #381 (stormcos#486): a node that boots from a forge is handed forge's trust for its enrolment.
  - **Set on forge:** forge's stormcert sets its CA, apiserver URL and a narrow bootstrap token with `PUT /api/v1/forge/trust` (admin; kept 0600 in the data directory).
  - **Handed out:** every boot claim's answer carries `forge_trust`, and `boot-claim` writes `/run/stormblock/forge/{ca.crt,url,bootstrap.token}` (0644, 0644, 0600) plus `from`.
  - **The first node:** forge mode on, no claim this boot, it writes its own, with `https://127.0.0.1:6443`, never over what a claim wrote.
  - **No trust:** without a forge, or on a local boot with no claim, the directory is absent.
  - **Also:** `GET /api/v1/forge/trust` (never the token) and `DELETE`.
- **feat:** #247 (owner's decision A): a per-host secret replaces the copy of the appliance's node token that stormupdate held.
  - **Minting:** every boot claim answers `host_secret`, new each claim; the appliance keeps its SHA-256 on the host record.
  - **Scope:** for that host only, it authorises re-pointing `boothost/<tag>` to a sealed volume, rolling it back, and setting its intent `local`. Anything else is 401, or 403 for an unsealed volume, a URI or intent `install`. Each use is audited as `host-secret:<host>`.
  - **On the node:** `boot-claim` writes `/run/stormblock/host-secret.json` (0600). `adopt-ublk` keeps it in the data directory, and so in the state volume, and restores it on a boot from the local disk.
- **perf:** #303 (owner's decision A, rule 8 kept): `adopt-ublk` attaches each slab device before it asks the incumbent to stand down. That means opening the block device, or connecting the NVMe/TCP namespace, with nothing read from a slab.
  - **Shorter wait:** the window in which units' first I/O waits no longer pays for the connects.
  - **Safer failure:** a device that will not attach fails while the incumbent still serves.
  - **After the exit:** the slabs (table, headers, slot tables, records) are read only once the incumbent has exited, as before. A retried restore attaches afresh.
  - **Console:** `[adopt +T s] N slab device(s) attached before the stand-down`.
- **feat:** #220 (owner's decision A): an install is proven by the first boot off the local disk.
  - **Laid:** the installer's successor reports `installed` with `stage: laid` (no stage means the same, for older engines). The intent goes to `local`, and the host record gets `install: {state: laid, clone, laid_at}`.
  - **Left on the disk:** the successor then writes `<data_dir>/install-report.json`, which the state volume carries onto the disk.
  - **Booted:** the next boot that runs from local slabs alone posts `stage: booted`. The record becomes `booted`, and the file is rewritten `reported` (or `refused`); an appliance that cannot be reached leaves it `laid` for the next boot.
  - **Never booted:** a disk that never boots stays `laid` for stormcentral to surface; nothing retries on its own.
  - **Shown on:** `GET …/intent` and `GET /api/v1/boothost/{name}`.
- **fix:** #89: the initramfs no longer leaves storage and network controllers without a driver silently.
  - **Second chance:** after udev and the protocol halves, every PCI storage (01xx) or network (02xx) function with no driver gets the module its modalias names loaded and a re-probe (`drivers_probe`); one that binds then is said to have.
  - **Still unbound:** a WARNING with the reason, which is one of: no module in the image matches; a module matches and did not load; or a loaded module did not take it (a failed probe, with the kernel's last lines about the device). This runs on every boot. The NIC wait (#250) and the storage inventory (#345) run only when the network is configured.
  - **Settle timeout:** `udevadm settle` ending on its 30 s timeout is now a WARNING.
  - **Test:** `tests/initramfs-unbound.sh`.
- **fix:** #98 step 3: one NVMe scheme per caller.
  - **Serve listener:** a claim's per-volume subsystem (`<prefix>:vol-<uuid>`, NSID 1) is a subsystem of the serve listener, as every `/serve/v1` export has been since #188. It had a listener and a port of its own each, from the same range the serve listener binds at.
  - **No fallback:** a claim no longer falls back to a namespace number in the shared subsystem. On a node that serves no per-volume subsystems, an unnamed claim gets no address and says so.
  - **Already settled:** the reconciler rewrote only `/serve/v1`'s own exports (#217), and NSIDs are never reused (#96).
- **fix:** #366 (Codex review), durability:
  - **FUA:** NVMe/TCP writes with FUA (CDW12 bit 30) and iSCSI WRITE(10/16) with FUA are flushed before they complete.
  - **VWC:** NVMe Identify Controller now reports a volatile write cache. It reported none, so Linux hosts never sent a Flush or FUA, and an fsync over NVMe/TCP made nothing durable on the engine.
  - **iSCSI initiator flush:** it is a SYNCHRONIZE CACHE, not a NOP-Out.
  - **Restripe:** it releases the old placement only after a checked write of the new records. A failed write keeps the old slots and is reported.
  - **Resync and rebuild:** they free the slots they replaced only after a checked persist.
  - **Create and seal:** both fail, and are undone, when their records are not written.
  - **boot-iscsi:** it opens the slab it made before and keeps its volumes. It formats only a blank target, or any target with `--format`, and records its volumes (#162).
- **fix:** #367 (Codex review), correctness:
  - **Extent size:** copy and restripe step by the volume's extent size, not the manager's slot.
  - **Cold maps:** both load the map first, and a load failure is an error rather than a panic or an empty copy. `prefetch_volume` returns its load error, and a delete checks it before forgetting anything.
  - **Snapshot vs in-place write:** a snapshot waits for writes and discards already looking at an extent (a per-volume gate), so it never changes after it is taken. Group snapshots hold every member's gate.
  - **O_DIRECT:** a second short write in a row no longer panics.
- **fix:** #369 reopened: 12.02 on the Dell is still diskless. The install still refused cilium, cilium-operator, hubble-relay and coredns (and their `.golden` copies) as data outside the data half.
  - **Cause:** their records in the data slab were written before volumes carried an origin (#349), so they read as unmarked, and only `origin = release` counted as the release's own.
  - **Fix:** an unmarked volume that the release being installed names, by its name or by its name without `.golden`, is the release's too. Its data-half record is dropped and it comes back with the release.
  - **Carried, not refused:** any other volume whose extents outside the data half all lie in this disk's own system half is carried into the data half before the system half is laid (#349's carry) and kept.
  - **Still refused:** a volume with extents anywhere else.
- **perf:** #134: an iSCSI LUN attach or detach no longer rewrites `luns.json` itself.
  - **Writer:** it marks the table changed, and one writer task writes it (compact, on the blocking pool). Changes made while a write is in progress become one more write. The daemon flushes it at a stop.
  - **Before:** every attach wrote the whole table and replaced it by rename, so 1000 attaches wrote O(N²) bytes and took 30–47 s on a loaded box.
  - **Test:** `mgmt_luns_at_scale` now compares the last 100 attaches with the first 100, not a 30 s wall clock, and checks the table on disk holds all 1000.
- **fix:** #96: NVMe-oF NSIDs are never reused in a subsystem.
  - **Allocation:** each subsystem hands out NSIDs above a high-water mark that only rises, persisted in `<data_dir>/nsid_high.json`. It used to give the lowest free NSID, so a released volume's NSID went to the next attach and a stale `?nsid=N` address reached another volume with no error.
  - **NN:** Identify Controller's NN covers the mark plus 1024.
- **perf:** #173: a first write to a fresh slot zeroes the rest of it with the device's own zeroing, not a megabyte of zeros written. That is `BLKZEROOUT` on a block device, a punched hole in a file, and the partition forwards it. A first write had written 1 MiB for every extent it touched since #171, and formatting a large blank touches metadata in every block group. On a loaded box that write volume showed as a format about six times slower (190 s for 100 GiB). Measured on an idle build VM with a file-backed slab, the format went from 2.2 s to 1.8 s; the write volume per first write is now the data alone. `STORMBLOCK_ZERO_BY_WRITING=1` keeps the old way, for measuring. The qcow2 import test now waits for the job to end rather than 5 s of wall clock.
- **fix:** #113: the HTTP client follows redirects, so `POST /api/v1/volumes/import {url}` imports Fedora, Debian, Rocky and CentOS cloud images from their canonical URLs. These used to fail with "HTTP 302".
  - **Following:** 301/302/303/307/308, at most 10 hops (more is an error naming the chain), and a relative `Location` resolved. Every request path inherits it: send, HEAD, the streamed and staged downloads.
  - **Guards:** an https→http redirect is refused, and the bearer is not carried to another host. 307/308 keep the method; 303, and 301/302 after a POST, become a GET.
  - **Resumes:** a download resumes from the mirror it landed on, and an error names that URL and where it was redirected from.
  - **Opt-out:** `ClientBuilder::follow_redirects(false)` is for clients that talk to one named peer. The cluster's clients use it.
- **feat:** #151: a claim carries its StorageClass's redundancy, spread and tier.
  - **Fields:** `POST /v1/volumes` takes `redundancy`, `spread` and `tier`. `POST /api/v1/volumes` takes `spread` and `tier`, and `POST /api/v1/fstemplates` takes `spread`. The spelling is the same as `/api/v1`, where `spread` is the `@rung`.
  - **Refusal:** a policy the node cannot place is a 409 on `/v1`, as on `/api/v1`.
  - **Tier:** a preference with fallback. It is kept in the format-2 volume header (after the origin; older readers skip it), restored, and inherited by clones. Like origin, it is not kept in a format-1 `volumes.dat`.
  - **Clones:** a `/v1` clone that names another policy than its source's is refused. A size-class blank minted per policy hands it to its claims.
  - **Default:** a claim that names no policy is still `none`.
- **fix:** #112: every `/api/v1/volumes/{id}` route takes the volume's name as well as its UUID (and a synonym, as clone already did). Before, `GET`, delete, attach, seal, resize and 14 others answered `400 invalid UUID` for an existing volume's name. A name nothing answers to is a `404`. A name two volumes share is a `409` naming both: the routes that already took names (clone, access, cidata, ana) picked one of them arbitrarily.
- **fix:** #133: an installed node's system disk is a drive.
  - **Listed:** `/api/v1/drives` (and the kube `Drive` resources) list the disks the node's own slabs were opened from at boot, marked `"system": true`. `/drives/{id}/slabs` names the slabs on them, partitions included. Before, the list was empty while those slabs served root.
  - **Read-only:** close, drain, adopt, labels, a health report, an emulated fault and a second `POST /api/v1/drives` of its path answer 409 naming it. A failing report would have quarantined the node's only slabs and drained its root.
- **fix:** #163: `--data-dir` is the node's data directory, and wins over `[management] data_dir`. It used to reach only the volume manager: a daemon started with it and no `[management] data_dir` had no `/serve/v1`, kept synonyms and templates in memory, and put no token file in it. `tests-runtime/data_dir_flag.rs` checks the built daemon.
- **fix:** #125: an import from a URL survives a flaky mirror, and a failed import says which part failed.
  - **Retries:** a resuming download (`get_to_channel`, `get_to_file`, #359) starts its retries over after any attempt that made progress (`retry::with_backoff_progress`). A 3 GiB image at 0.7 MB/s no longer runs out of drops or of the 30-minute deadline while it is still arriving.
  - **Phase:** a failed import's status carries `phase`: `fetch` (the source), `write` (the engine) or `verify` (what the bytes are).
  - **Errors:** a download's own file errors are a local error (`http::Error::Local`), not a "bad url", so they count as `write`.
- **fix:** #110: an imported ISO or disk image could not be read by Linux, because every import was presented at 4096-byte blocks.
  - **LBA:** an import is now presented at the block its image was authored for: a GPT at the LBA its header is at, an MBR disk or an ISO 9660 image at 512, anything else 4096. `"lba"` on `POST /api/v1/volumes/import` overrides it, and the status reports it. Clones inherit it.
  - **Size:** the volume's size is rounded up to whole blocks, so an image's tail is no longer cut off.
  - **Checked:** `ci-media-verify.sh` runs the Linux kernel in QEMU over NVMe/TCP. A real ISO and GPT disk image are imported, cloned, mounted and read back, and the ISO forced to 4096 is refused.
- **fix (security):** #164: a config file with `[iscsi] chap_user/chap_secret` ran an iSCSI target with no authentication.
  - **Precedence:** `--iscsi-addr`, `--iscsi-target-name`, `--nvmeof-addr` and `--nvmeof-nqn` have no defaults of their own now, so a flag left unset keeps the file's value (flag > file > default). The targets, the advertised host and the serve binds are built from the merged config.
  - **CHAP enforced:** a target with CHAP configured admitted an initiator offering `AuthMethod=None`, so CHAP from the flags protected nothing either. It now admits only a CHAP login.
  - **At start:** half a CHAP pair stops the daemon, and a target with no CHAP logs a WARN.
  - **Tests:** the test initiator logs in with CHAP; `tests-runtime/iscsi_chap_from_file.rs` drives the built daemon.
- **perf:** #363 (owner): nothing on a create, enrol or install path costs time in proportion to the drive.
  - **Format:** a format-2 slab's slot table is committed in steps of 64 MiB. Formatting writes one step whatever the drive's size: a 15 PB drive used to take ~1 TB of zeros at enrol.
  - **Steps:** each step is zeroed and flushed before the header names it, so nothing a reused drive held reads as a slot. Steps run ahead of need from the sync path with no lock held.
  - **Open:** a slab reads only the committed part of its table, and its free map covers only that part.
  - **Older engines:** the header keeps `total_slots`/`table_capacity` as the committed part, with the room and span in new v2 bytes (136..152). An older engine reads a smaller slab and cannot grow into entries that were never zeroed.
  - **API:** `POST /api/v1/slabs` formats on a task of its own, so a caller that stops waiting no longer cuts a format short.
  - **Related:** filed #374, RAID-5/6 parity that is never initialised.
- **fix:** #364 (P0, owner), the rest:
  - **Slab sync:** a slab's sync reads the entries it publishes under the registry, then writes the table with no lock held. The write is checked under the table's page lock against memory, so a slot freed or changed in between is read again.
  - **Clones:** a clone's reference counts change in memory and are written by the next sync, not under the extent map's and the registry's write locks.
  - **Template builds:** a build a request starts persists after it has let go of the volume manager (`lockwatch::spawn_owing`).
  - **Health:** health answers the RAID state from its last reading when the array table is busy.
  - **Tests:** a lock holder cancelled mid-I/O, or one that fails, leaves the lock free and unclaimed.

### 2026-10-08
- **feat:** #359 (owner): every call that leaves the process retries through one helper, `retry::with_backoff`. It is bounded by attempts and a deadline, backs off with jitter, never retries a real answer, logs the attempts ("succeeded on attempt 3", "gave up after 5"), and classifies a failure as infrastructure or a real error.
  - **Policies:** `QUICK`, `NETWORK`, `BLOCK_IO`, `TRANSFER`.
  - **Block devices:** NVMe/TCP and iSCSI I/O retry on a new connection. iSCSI gets deadlines everywhere and logs in again after a failure.
  - **HTTP:** `send()` retries GET/HEAD; `send_retried` is for callers that know a request is safe to repeat. The HEAD, the streamed import and the download are bounded (an idle bound) and resume with a `Range`; a download that gives up removes its partial file. The staging reader's Range GETs are bounded and use the helper.
  - **Callers:** the Kubernetes reviews, StormFS registration, cluster join and migration chunks, and the build's cleanup DELETE retry.
  - **Transport is not media:** a timeout or a dropped connection never marks the only copy of a volume failed.
  - **Allocation:** errors that are not space are no longer reported as NoSpace.
  - **Inventory:** every call site, before and now, in `docs/retries.md`.
- **fix:** #370 (P0, data): on the Dell's own disk goldens lost extents at every restart ("the record's slot … now belongs to volume …; mapping dropped": fastetcd-backup.golden ×159, registry-data.golden ×33 in one boot), so a new clone of them read zeros there.
  - **Cause:** a move recorded the destination slot as owned by the volume whose map asked for the move. Through a clone's map, a shared slot became the clone's. Once the clone wrote that extent (copy-on-write, count down to one), every restore took the golden's mapping for a reused slot and dropped it.
  - **Moves keep the owner:** both move paths record the moved slot as the source slot's owner.
  - **Repair at restore:** a sealed volume's slot recorded as one of its own descendants' at the same extent is kept and given back (a sealed golden never frees a slot), so a node in this state heals at its next start.
  - **Fails loudly meanwhile:** sealing, or cloning from, a golden with a slot its slab does not count for it is refused, naming the extents. It never hands out zeros.
  - **Tests:** a shared slot moved through a clone, then written by the clone, stays the golden's across a restart; the Dell's state made directly is refused, then healed by a restart.
- **fix:** #369 (P0, Dell 11.99 over 11.98): an install refused the node's disk because the data half's records held the old release's cilium, cilium-operator, hubble-relay and coredns (+ goldens) with extents in the system half, counted as data it would lose. A volume marked the release's (`origin = release`) is system class: the plan no longer refuses it, and `adopt` drops its data-half record after the data half is adopted (`Report.release_dropped`); it comes back with the release. Volumes the node made (or unmarked ones) in the same state are still refused, named. Not #362 (compose/slab is forge's; the Dell's disk was laid by 11.98's install).
- **fix:** #364 (P0, owner): the volume manager's lock is held for bookkeeping, not across I/O, and the listing never waits on a writer.
  - **Persists after the lock:** inside an API request the shared manager's persists are owed, not made under its lock. The request's middleware makes them (`persist_detached_checked`: records taken under the lock, flushes and writes without it) once the handler has released everything, before it answers; a failure is the request's 500. Elsewhere `lock().persist()` became `persist_detached` (rebuild, drain, staging, StormFS), with the same ordering.
  - **Long operations off the lock:** a cross-role clone copies with no manager lock (`copy_volume_unlocked`), and so do the API's resync and restripe (`*_unlocked`), one long operation per volume (`begin_op`, 409 for a second), any number on different volumes.
  - **Readers:** `GET /api/v1/volumes` and `GET /api/v1/volumes/{id}` read a published `Catalog`, a snapshot the manager publishes each time it takes its records, through `VolumeView`. They take the manager only when the catalog does not name exactly the volumes that exist.
  - **The rule, checked:** a device flush with the manager held is a WARN, or a panic with `STORMBLOCK_LOCK_ASSERT=1`.
  - **Test:** a slab device with 500 ms flushes and 30 ms writes; two cross-role copies, ten creates and ten clones at once; every listing meanwhile answers under 400 ms, and nothing flushes with the manager held.
- **fix:** #368 (P0, Dell 11.98): a tokio worker panicked in the scheduler (`state.rs:120 next.is_notified()`) 4 s after the watchdog's timed task dump, and the engine stayed up, answering nothing and logging nothing (the next dump waited on the dead worker). Now:
  - a panic in the daemon, `adopt-ublk` or `boot-local` aborts the process, after a `FATAL:` line with a captured backtrace on stderr and in the record, so stormpump restarts it;
  - task dumps are off unless `STORMBLOCK_TASK_DUMP=1` (tracing tasks while they serve I/O is the #334 mechanism, on the multi-thread runtime);
  - the watchdog no longer dumps on a timer (#365).
  Runtime test: a panic in a spawned task ends the daemon with SIGABRT and says why.
- **feat:** #365 (P0, owner): the engine's logging says who holds its locks, and its watchdog no longer floods the log.
  - **Named lock holders:** the volume manager, slab registry and extent map are `lockwatch::TrackedMutex` / `TrackedRwLock`. Their guards record the holder: an API request (`GET /api/v1/volumes (req 42)`, each request runs under that name) or a named task (the flow-over, the eraser, a rebuild, a drain, the serve reconciler and reaper). They also record since when, and the waiters. A hold or wait over 1 s is logged when it ends (WARN over 10 s). Records are removed by guards, so an error, panic or cancelled request leaves nothing behind (tested).
  - **Watchdog:** one line per stalled request, naming each lock it waits on with that lock's holder, age and waiters. No thread or task dump on a timer.
  - **Dumps:** `/debug/tasks` and `/debug/threads` are admin-only, on demand. `/debug/locks` reports the holders and waiters (route families in the open view).
  - **Per-request line:** method, path, status, total time, lock wait, caller (admin, node, client-cert, bearer, anonymous or open) and peer address. Probes are at DEBUG; a request abandoned by its caller is said.
  - The log limiter that dropped warnings and holder lines is stormcast's: filed there.
- **fix:** #362 (P0, stormcos#459): `compose/slab` places a golden by the extents its source maps, not by its declared size. A blank is its metadata, so a ladder of templates up to 16 TiB fits a small data slab. Before, every slot of the declared size was taken, so a ladder declaring about 21 TiB was refused in a 16 GiB slab. The golden keeps its declared size, its holes read as zeros, and its clones allocate on write. A source with parity keeps the full contiguous layout. `compose_slab` also pages a cold source map in before reading it. The image build, install, flow-over and staging already lay goldens by their mapped extents.
- **fix:** #358 (P0, live on the Dell): the volume manager was held for 3.5 h by `POST /api/v1/fstemplates`. Two causes, both fixed. (1) The NVMe/TCP initiator bounded nothing: no connect timeout, no I/O timeout, no TCP keepalive, so a command on a connection that died without a FIN or RST waited forever. Every command and connect is now bounded (`STORMBLOCK_NVME_TCP_IO_TIMEOUT_SECS`, default 30 s), and keepalive probes after 10 s idle. A timed-out command fails, its connection is dropped, and the next command reconnects. (2) After a complete flow-over the appliance's slabs stayed registered, so every persist on the node, made under the volume manager's lock by every create, clone and delete, went on flushing and writing a remote slab it no longer needed. Once everything has moved and the local boot is laid, the remote sources are retired (`VolumeManager::retire_drained_slab`; never a local slab, never one that still has a leg).
- **fix:** #358 (P0): `GET /api/v1/fstemplates` (and one template) no longer waits on the volume manager. The listing looked for each template's sealed volume under the manager's mutex, once per template. Every create, clone, delete and seal holds that mutex through its durable persist (slab flushes included, seconds each on the Dell's SMR disk), so under sbregistry's test-image builds the listing queued behind each of them in turn and didn't answer within 30 s. It now reads `VolumePresence`, a set of existing volume ids kept beside the manager's map. **feat:** `/debug/locks` and the API watchdog's stall captures list every metadata persist in progress (generation, phase, age, slabs, and whether its caller holds the volume manager), so a stall behind the manager says what it waits on.
- **fix:** #120: the image build report's `allocated_bytes` is what its doc says, the bytes a volume maps, not what it costs the slab (a golden and its first clone share every slot, so both read 0 since 5e4e5d3). **test:** #222: the engine e2e runtime tests send the node token (#107) and name the attaching host (#210); they predated both. The flow-over resume runtime test expects #259's refusal (named stranded volumes), not the dropped mappings of before. `ci-runtime-tests.sh` runs every test binary (`--no-fail-fast`).
- **fix:** #222: `boot-local --meta <dir>` (the fallback when no slab carries metadata) read only v1's `volumes.dat`, so it refused every data directory written since format 2 became the default (#158), which keeps `metadata.v2`. `VolumeManager::load_data_dir` reads either. Found by the runtime tests' first run (`check.sh`); nodes keep their metadata on their slabs and never take this path.
- **docs:** #356: `docs/data-classes.md` reviews the data classes **system / partner / customer** (pallet kinds `system`, `vendor`, `user`) from stormcos#17/#20, f94effa (pallets.md §2.5–2.8) and the owner's rules (#311, #312, #349, stormcos#456). It covers each class's partition, app data, owner and signer, and what an install, a demote/reset and a factory wipe do to it. `system-data` is the system class's kept data. Built today: two halves (slab role, volume `origin`) and no class split; `vendor`/`user` are written by nothing. The doc ends with the questions the build needs answered. pallets.md §2.5 names the classes; boot-hooks.md and README point to the doc.
- **fix:** #360: the test image's suites failed at `engine-up` since #274 (`POST /slabs` is destructive, and the harness held only the node token). The harness now runs its in-pod engine with `admin_token_file` in the work dir and uses that token. `check.sh` runs the `short` suite in the image too.
- **fix:** #357: 87d2d99 did not compile (E0597 in `ensure_system_data`: the registry guard was borrowed by the block's tail expression; fixed in e978796), and the test image could not build. **build:** `check.sh` is the one routine check now (`sc-build 'sh check.sh'`): the test image (`test/build.sh`), every initramfs test under sh and busybox sh, the nextest suite, the runtime tests. A commit isn't called done until it passes.
- **feat:** #355 (P0, stormcos#456): `system-data`, the node's kept record of itself.
  - **The volume:** `boot-local` makes it (ext4, 4 GiB thin) in a local data half when it isn't there yet, and exports it after every other ublk device. Every install keeps it; a diskless boot makes none.
  - **Mounted by `/init`** at `/run/stormblock/system-data` (which survives `switch_root`). It writes `config/mounts.release` (the release's mount list), `history/boots/<time>.json` (release, tag, cmdline, the disk verdict and storage inventory, the handover) and `history/installs/<time>.json` for a boot that installed, keeping the newest 500 boot records.
  - **Mounts** come from `/etc/stormblock/mounts` (#262); stormcos#259 takes the command-line list away.
- **feat:** #177: a boot claim leaves a record a manager can read.
  - **What it holds:** `last_claim` gives when the machine claimed and as what, what it got (clone, host golden, the release it was pointed at, the assignment's version), the host NQNs, and the boot agent's `agent` and `inventory` as sent with the claim (stormbootx#90, #20; each kept when a JSON object of at most 16 KiB).
  - **Where:** on `GET /api/v1/boothost/{name}` and its list (it showed three fields), and now also on `GET /api/v1/synonyms/boothost/<tag>` and the synonym list. Persisted.
- **feat:** #188: `/serve/v1` is no longer capped at 128 NVMe exports per node.
  - **One listener:** each export is now a subsystem (its own NQN, the volume as namespace 1, its host access) on one listener at `[serve] portal_base`. It used to be a target on its own port from a 128-port span.
  - **The drain, per subsystem:** the target gives every subsystem an accept gate and a live-connection count. A withdrawn export refuses new Connects and goes when its own connections end, which is the guarantee the per-port drain gave. iSCSI exports keep a port each.
  - **Upgrading:** an export restored from before is served on the shared port, and its attach parameters say so.
  - **Test:** 300 exports on a span of 8, each reachable with its own volume; one drained under an attached host while its neighbours serve on.
- **fix:** #187: `systemd/stormblock-ublk.service` `TimeoutStopSec` 10 → 30, above the engine's ~13 s stop budget, so SIGKILL never lands mid-teardown (#105). A test (`cli::tests::every_unit_outlasts_the_engines_stop`) reads every unit in `systemd/` and fails one at or below the budget.
- **fix:** #349 (P0, stormblock-registry#104): an install dropped sealed volumes the node had made in the system half (registry goldens, held media) without a word.
  - **Origin on every volume:** `release`, `node` or `unmarked`. `image build`, the claimed release image at `boot-local` and staged copies are `release`; everything the engine creates is `node`. It is carried in format v2's volume header after the fields older engines read (they skip it), and shown on every volume as `origin`.
  - **The install:** of the system-half volumes the new release doesn't name, an old release's are dropped, and the node's and unmarked ones (sealed or not) are carried. Their extents move into the data slab, keeping id, sharing and record, before the system half is laid again. It is reported as `carried` on the console and in the report.
  - **When it stops instead:** no room in the data half, or parity in the system half, stops the install before anything moves.
  - **Also:** `role` on `POST /api/v1/volumes/import` (working since #93) is now named in the route's doc and covered by a test.
- **fix:** #347 (P0, owner's correction to #344): every SES enclosure is a shelf, and the system disk is chosen by the shelf's position.
  - **The model:** shelves are internal, front, rear or external, each with its own id (the enclosure's logical id), position and bays. Shelf membership is never a reason to refuse a drive.
  - **The rule:** the system half goes on the machine's own shelves (internal, front, rear) unnamed. An external shelf's drives are taken only when `rd.stormblock.slab=` names them.
  - **Telling them apart:** behind an expander means external, unless the SES identity is a known server backplane (Dell `DP BP…`); when in doubt, external.
  - **Reported:** `local_disk.shelf` names the shelf and bay, and the storage inventory gives every drive's shelf.
  - **Replaces** #344's first fix ("a shelf is only behind an expander").
- **fix:** #346 (P0): a blank disk was refused (`the data slab will not open: bad slab magic`) and the node ran diskless.
  - **Cause:** `take_local_disk_for` and the identity guard went by partition types. A disk that kept a node table with nothing in it (zeroed but for its table, or a lay cut short before its data slab) counted as "this node's", and its data slab "would not open".
  - **Now:** the data partition's slab magic decides. With no magic there is nothing to keep, and both halves are laid fresh without `force`. A slab with its magic present that does not open is still refused and named, and so is a data partition that cannot be read.
- **fix:** #344 (P0): the Dell ran diskless from forge with its slabs on `sda`, and said nothing.
  - **Cause:** #273's survey took any drive in an SES enclosure for a disk shelf. The R230's own bays on its mpt3sas HBA are an SES enclosure, so with no `rd.stormblock.slab=` and no boot intent, `sda` was skipped and refused.
  - **The rule now:** a shelf is a drive behind a SAS expander.
  - **Never silent:** the boot's verdict on the machine's own disk (taken, refused with why, failed, none) is written to `/run/stormblock/local-disk.json` by the survey and by `boot-local`. It is said on the console, by `adopt-ublk` too, and reported in health as `slabs.local_disk`.
- **fix:** #195: `/v1` promote and dual-attach expiry tear down what they drop.
  - **Promote:** every attachment record it drops takes its data path with it: the ublk device is removed and the namespace released.
  - **Expiry:** an expired window aborts the way `close {outcome: abort}` does.
  - **On time:** windows expire on every `/v1` call, reads and detach included, and on a one-second timer, not only inside a create/attach/fence/promote.
- **feat:** #212: `/serve/v1` exports bound to one host.
  - **`host_nqn`:** accepted on `POST /serve/v1/exports` and on a `/serve/v1/volumes` create with `export`. The export's own subsystem then admits that host alone, and discovery on its portal shows it to that host only. The host is kept on the wiring row and returned with the export.
  - **`[serve] allow_any_host`:** default `true`, today's behaviour: an export naming no host admits any host, said at start. `false` refuses such an export and closes rows from before host binding.
- **fix:** #218: the volume listing's `generation` moves on what changes without a metadata persist.
  - **What moves it:** attach and detach on every transport (mounts included), slab presence, quarantine and failure, drains, the rebuild queue, RAID member states and owners. A mirror that trusted the `304` from `?since=N` / `If-None-Match` missed these before.
  - **How:** a fingerprint of those inputs is taken on each listing request. The generation is the volume manager's plus the number of times the fingerprint changed, so it only ever grows.
  - **Not covered:** `allocated_bytes` (it moves with every write).
  - **Also fixed:** a volume attached to a host's own NVMe subsystem (#210) now shows as `in_use`, with its attachment. The listing missed per-host subsystems.
- **feat:** #189: the handover record carries the incumbent's engine version.
  - **Recorded:** `boot-local` writes `engine_version` into `handover.json`. Each `adopt-ublk` writes its own once it serves, so the next handover compares with the real incumbent.
  - **Compared:** `adopt-ublk` checks it before anything is stood down. The same version is said on the console. Another version, or none (an engine older than this), is a `WARNING:` naming both.
  - **Refused when asked:** `--version-mismatch refuse` (`STORMBLOCK_ADOPT_VERSION_MISMATCH`) refuses instead, and the incumbent serves on. 11.45 shipped a v19.1.4 engine over a v16.1.0 initramfs.
  - **Not the commit:** the record compares versions only, which is #341's to extend.
- **feat:** #213: an `nvme-tcp://` drive takes a DH-HMAC-CHAP secret beside its path, never in it.
  - **How it is given:** `POST /api/v1/drives {path, dhchap_secret}` over HTTP; `[[drives]] dhchap_secret` or `dhchap_secret_file` in config.
  - **Where it lives:** the secret goes to the initiator and stays with the open drive, which reconnects with it. It is never echoed (responses, listings, errors), its `Debug` is redacted, it is never serialized, and it is never written to disk.
  - **Reporting:** `GET /api/v1/drives` shows `dhchap: true`.
  - **Refusals:** a secret for anything but `nvme-tcp://` is a 400 over HTTP and an error at startup; so is giving both `dhchap_secret` and `dhchap_secret_file`.
  - **Tests:** `integration_nvme_hosts::a_drive_whose_host_has_a_secret_is_opened_with_it` covers the drive opened with its secret, data through it, no secret / a wrong / a malformed one refused, and nothing echoed. `a_drive_secret_is_read_and_never_shown` covers the config side.
- **feat:** #229: the initramfs applies the node's declared static boot-NIC address instead of `ip=dhcp`.
  - **Where it reads it:** before the network, `/init` finds the local `stormcos-state` volume: on the drive `rd.stormblock.slab=` names, else on the first internal, non-removable disk (never a shelf drive, #273). It copies `/config/stormcos.toml` and `/config/install-node.toml` with `slab cat`.
  - **What it applies:** `[network]` is read as stormpump's `plan_for` reads it. A `static` declaration on an exact, present port with carrier puts its addresses, gateway, MTU, DNS and domain on `stormbr0`, and no DHCP is sent. A `dhcp` declaration on a named port makes that port the first one tried. Anything else (a missing port, no carrier, a pattern, no prefix) is reported and the boot falls back to DHCP.
  - **Command line:** a static `ip=` still wins, and its `<device>` field is now honoured. A dotted mask becomes a prefix. `ip=off`/`none` no longer reads as an address. `rd.stormblock.declared-net=off` ignores the declaration.
  - **Name hint (#238):** the DHCP name hint reads the same copies, so a netbooting node's declared name is now found too, and so is `install-node.toml`'s.
  - **Tests:** `tests/initramfs-boot-nic.sh` covers both blocks. `ci-boot-nic-verify.sh` boots them in QEMU.
- **docs:** #254 (stormcos#65's pass): stale pointers corrected.
  - **Block size:** release disks are composed at 4096 with a `-S 4096` FAT16 ESP (owner, #233), not at 512. The old firmware failures were a FAT32-labelled ESP. The per-volume 512 LBA stays as a supported option (#248). Updated in the README and `docs/composed-disks.md`.
  - **Golden:** it is no longer "held since v17". Releases since 11.55 ship it, and only forge runs an old engine (CLAUDE.md, `docs/presentation.md`).
  - **Composed disks:** releases are composed by stormcentral; stormcos's `compose-release.py` only makes a base. Release disks boot over NVMe/TCP, so the "not done" line about that is gone.
  - **Other pointers:** `sbregistry image` is what calls the engine (`docs/layering.md`). Marking a boot successful is stormcos's `boot-ok.sh` (`docs/images.md`). The test container's missing token is stormcentral#133, not stormcos#89 (README, `test/`).
- **fix:** #240: the slot fence covers parity stripes and StormFS chunk frees.
  - **Parity:** a parity volume's write (read-modify-write), discard, stripe verify and resync now hold every member and parity leg of the stripe shared, after the stripe lock, for the whole operation (`fenced_stripe`; the map is re-read until it names the same slots). A drain's parity-leg move (`migrate_parity_leg_at`, which only tries the fence) finds them busy instead of copying a parity leg and letting it go while a write folds its delta into it. Parity reads fence the stripe too, and let it go before taking the stripe lock to reconstruct.
  - **StormFS:** `chunk::free` looks its extents up and unmaps them under one map write lock. Before, a move that published between the read-locked lookup and the unmap had its new slot leaked and the slot it replaced freed a second time. `versioned::commit` already did everything under the write locks, and neither does device I/O on a mapped slot, so neither needs the fence.
  - **Tests:** `a_parity_leg_is_not_moved_under_a_stripe_write` (a write stopped inside the device while the parity leg is moved: Busy, then moved afterwards, with parity right and member 0 rebuilt from it). `FENCE_OFF_240=1` shows the loss.
- **feat:** #253: the initramfs reads stormbootx's `StormBootClock` EFI variable.
  - **`synced:<server>`:** logged as `clock: firmware synced from <server>`, and the NTP step is skipped (up to `STORM_NTP_WAIT` s saved per try). It runs anyway if the clock still reads before the image's build date, or with `rd.stormblock.ntp=always`.
  - **`unsynced`:** logged as `clock: firmware did not sync`, and the step runs as before.
  - **Absent:** behaves as before.
  - **`/run/stormblock/clock`:** one line saying how the clock was set (`firmware <server>`, `ntp <server>`, `build-date`, `unset`), for the node.
  - **Tests:** 7 cases added to `tests/initramfs-clock.sh` (synced, unsynced, absent, stale synced clock, always, a malformed value, the floor recorded).
- **fix:** #231: a ublk attach no longer blocks an async worker, or the export table, while its device comes up.
  - **Before:** `UblkExportManager::ensure` polled with `std::thread::sleep`, up to 1 s for the kernel's id and then up to 5 s for the block device, on a runtime worker and holding `ublk_exports`. Every other attach, and every request that reads the export table (volume listings, health, usage), waited behind it.
  - **Now:** `ublk_export::attach` begins under the lock: it answers an existing export, waits for an attach of the same volume already under way, or starts a server and records it pending. It then waits asynchronously (`wait_ready`, same bounds and the same checks: an id assigned, the node present, nothing mounted on it) on a task of its own with no lock held, and finishes under the lock: the export is recorded, or its server is taken down. A caller that gives up leaves nothing half made.
  - **Tests:** `waiting_for_a_device_never_blocks_the_runtime`, `a_device_that_does_not_come_up_is_refused_in_time`, `the_export_table_is_free_while_a_device_comes_up`. `ci-ublk-qd-verify.sh` adds four volumes attached at once on a real kernel.
- **feat:** #282: the flow-over paces itself to what its destination disk sustains, and shingled disks are named.
  - **Pacing:** after each window it reads the destination disk's flush times over the last 30 s (`drive::flushgate::recent`, p90; a slab on a partition flushes its disk). Above `STORMBLOCK_FLOW_FLUSH_BOUND_MS` (1000; 0 = off) it halves the window and pauses for one flush time (at most 10 s); under it the window doubles back. Said once at WARN when it starts and at INFO when the disk keeps up again. `paced` is added to the flow-over's time breakdown. A disk that keeps up runs at #331's full speed.
  - **Shingled disks:** a block device whose disk reports `queue/zoned` host-managed or host-aware, or whose model is on Seagate's, WD's or Toshiba's published drive-managed SMR lists (server3's ST2000DM008 among them), is logged at WARN when opened and listed on `/debug/stalls`.
  - **Test fix:** the power-cut flow-over test now cuts by progress (extents left), not by window count, which could land past the last window (flaky at 95%).
  - **Tests:** `the_flow_over_slows_to_a_disk_whose_flushes_take_seconds` (the rule), `a_flow_over_paces_itself_to_its_destinations_flush_time` (300 ms flushes against a 100 ms bound: the window shrinks to one and pauses after each, everything moved), `identity::tests::a_shingled_disk_is_named_from_sysfs_or_its_model`.
- **fix:** #283: `/debug` stays open, but an open caller sees counts and timings, not other callers' work.
  - **Without the node or admin token** (or a node-CA client certificate), `/debug/stalls` shows each request in flight as its method, age and route family (`/api/v1/volumes/…`), never a volume id, name or boothost tag. A remote slab's flushes are named by transport, not by the URI attaching it takes. The watchdog's reports come as their open summary, and `/debug/threads` has no kernel stacks.
  - **With a token,** the full view is unchanged. The auth layer marks such a request (`mgmt::auth::FullView`); on a node that enforces no token, every caller has the full view.
  - **`/debug/tasks`:** takes one task dump at a time and answers from it for 5 s (`TASKS_FRESH`), so a loop of requests cannot pause the runtime over and over.
  - **Tests:** `debug::view_tests` (route families, remote devices) and `integration_auth::debug_is_open_but_an_open_caller_sees_no_paths_and_cannot_force_dumps` (a held request's id absent from the open view and present in the token view; 12 concurrent `/debug/tasks` calls make one dump).
- **feat:** #337: health names a ublk request that was never answered.
  - **Why:** on server3 (11.91), fastetcd's fdatasync did not return for 70 minutes while health said ok, and the engine could not say whether a FLUSH on its device was outstanding. The likely cause is #334, fixed in golden-stormblock-65b6578787be: under the same suite on the Dell, the stall watchdog's task dump panicked a ublk device's runtime and lost a wake. That device's requests then never completed.
  - **Now:** each ublk queue records when each tag's request was taken, and its op. `/api/v1/health` lists every request unanswered for 30 s or more (`ublk_stuck`: device, `/dev/ublkbN`, queue, tag, op, seconds), and the watchdog logs it every 30 s.
  - **Tests:** `ublk::tests::an_unanswered_request_is_listed_until_it_is_answered`, `integration_auth::health_names_a_ublk_request_that_was_never_answered`.

### 2026-10-07
- **perf:** #331: an attached NVMe/TCP namespace has several I/O connections (`STORMBLOCK_NVME_TCP_QUEUES`, 4), not one.
  - **Problem:** a flow-over's parallel 1 MiB copies (eight 128 KiB round trips each) and the node's own reads of extents still on the appliance queued on a single connection.
  - **Now:** each operation takes a free connection. The first connection is made at open, the rest when first needed. A partial-block read-modify-write holds a device lock exclusively, so no write on another connection lands inside it.
  - **Tests:** `integration_nvmeof::parallel_io_over_several_connections_stays_exact` (256 concurrent 64-byte entries in 4 blocks; 16 parallel 1 MiB copies).
- **perf/fix:** #331: the slot fence is one lock per slot in use, not 4096 hashed shards.
  - **Problem:** with the shards, two unrelated slots waited for each other. With the flow-over's 8 moves at once, the model's in-process appliance served a move's NVMe/TCP read from a slot in the shard the move held, so the move waited on itself and the flow-over hung (seen once, after 256 moves).
  - **Now:** a lock is made when a slot is first held and dropped with its last guard, in 64 tables.
  - **Tests:** `fence::tests::two_slots_never_wait_for_each_other_and_nothing_is_kept`. The two flow-over cut tests cut between windows of 4.
- **perf:** #331: the flow-over moves extents in windows.
  - **Before:** one extent at a time, a full persist (every slab flushed, local and remote) after each, and a sleep as long as the whole previous move whenever any volume I/O had run.
  - **Now:** windows of up to 64 extents (`STORMBLOCK_FLOW_BATCH`), with a slot shared by a golden and its clones moved once. Up to 8 move at once (`STORMBLOCK_FLOW_PARALLEL`), each holding only its slot's fence for the copy. Then one persist, then the release of their source slots. A source slot is still freed only after the map naming its copy is durable (durability rule 10).
  - **Yield:** a quarter of a window's time, at most 2 s, when foreground I/O ran.
  - **Timing:** the flow-over now says every 100 moves and at the end where its time went (`flow-over: N moved in Ts (X/h): yield, fence, copy, persist, release`).
  - **Model:** `flow_over_rate_model` (ignored) runs a netbooted install over NVMe/TCP.
  - **Note:** the hours on pvetest were the pve host's shared QLC NVMe (owner); server3 on its own disk flowed over in 36 s.
- **fix:** #279: `FileDevice::write` returned before its bytes were in the file. It is `seek` plus `write_all` on a `tokio::fs::File`, which hands the write to the blocking pool and returns. That `File` orders its own later operations after the write, but a second `FileDevice` on the same path could read the file before the write landed.
  - **Symptom:** the flaky `pressure::tests::an_existing_slab_on_a_source_is_adopted_with_its_data`, where the watcher reopens a slab another `FileDevice` had just formatted, and the full suite's load keeps the blocking pool busy.
  - **Fix:** `write` now flushes the tokio `File` (not an fsync), so a returned write is in the file.
  - **Tests:** `filedev::tests::a_write_is_in_the_file_when_it_returns` (the blocking pool kept busy, the file read directly after each write). The pressure test now prints what `check()` decided.
- **test:** #191: the power-cut simulation tears writes and cuts inside operations.
  - **Tearing:** `CrashDevice::crash_with(seed, keep, Tear)` tears the writes it keeps. `Tear::Prefix` keeps the first n units of a write (a drive writing in order) and `Tear::Scatter` any subset (out of order). It tears at the drive's atomic unit: 4096 bytes, or 512 with `with_atomic_unit(512)`, where one 4 KiB slot-table page or record block can land in part.
  - **Cut inside an operation:** `CrashDevice::cut_at(n)` takes the power as the nth write arrives, so a persist or a slot-table sync is caught part-way.
  - **Tests:** the 300-cut power-cut test runs under none, prefix, scatter and 512-byte sectors, in both formats. In format v2 most cuts land inside an operation. Each run says how many cuts and torn writes it made, and fails if it tore nothing or cut too few operations. Format v2: 0 lost in every variant.
  - **Found:** format v1 loses a clone's unwritten extent to a cut inside a persist (9 of 300, tearing or not), filed as **#340**. Its runs cut between operations until then, and `v1_survives_a_power_cut_inside_a_persist` (`#[ignore]`) reproduces it.
- **fix:** #198: an imported image that was not cleanly unmounted no longer passes verification. `fio-xfs` never read the XFS log, and the import ignored ext4's RECOVER flag, so an image taken from a running or crashed system walked clean and was sealed, though Linux replays it on first mount and the guest sees something other than what was surveyed.
  - **fio-xfs v0.3.0** (fio.xfs.rs#6) reads the log.
  - **Survey:** each filesystem in the import's survey has a `log` field: `clean`; for XFS `dirty`, `external` or `unreadable`; for ext4 `needs_recovery`. Anything else fails verification unless `"verify": false`.
    - An external XFS log is not verifiable (fio.xfs.rs#17).
    - A dirty XFS log's error notes that a clean one is on rare occasions read as dirty (fio.xfs.rs#16).
  - **Seal:** sealing an XFS volume is also refused while its log is not clean.
  - **Tests:** `fs::survey::tests`:
    - an engine-made XFS reads clean and seals;
    - with its log made dirty by hand (records after the unmount record, as fio-xfs's own fixture), it reads `dirty`, fails the import's verdict (passes with `verify: false`) and is refused a seal;
    - an ext4 with RECOVER reads `needs_recovery` and fails the verdict.
- **perf:** #338 (stormpump#107, rustkube-node#95): a flush with nothing to make durable returns at once. A fresh 64Mi claim spent 553–878 ms in its ext4 mount on a warm node, because every ublk FLUSH ran a device-wide sync of each slab the volume touches, queued behind any other volume's sync.
  - **How:** each volume counts the writes, discards and write-zeroes that have finished on it (when each returns, failed or dropped included), and a successful flush records the count it started from. A flush with nothing finished since touches no device. Durability rule 13.
  - **What it changes:** a write still in flight is not owed by a running flush, and makes the next flush a full one. A handle's first flush is always full.
  - **Caveat:** an rw ext4 mount writes its superblock, so the flush after that write still pays; the clean ones do not.
  - **Tests:** `thin::tests`:
    - a clean flush reaches no device (after reads too), and a write, write-zeroes or discard makes the next one sync;
    - a clean volume's flush returns in under 100 ms while another volume on the slab holds a 600 ms device flush;
    - a write that lands during a flush makes the next flush full.
- **fix:** #334 (P0, Dell 11.91 under rustkube-node's `medium` suite): the API stall watchdog's task dump panicked a ublk device's runtime. `ublk-adopt-36` panicked with `RefCell already borrowed` (tokio `current_thread/mod.rs:723`), its I/O hung, and :9090 stopped answering.
  - **Cause:** requests stalled over 10 s, so the watchdog (#269) ran `task_dump`, which spawned `dump()` on every registered runtime, including each adopted or exported ublk device's current-thread runtime. On a current-thread runtime, `dump()` holds the core while it polls each task in trace mode. Our I/O futures are not tokio's, so tracing runs them, and a task that finishes and releases a tokio lock wakes another task on the same runtime, so `schedule()` borrows the core again and panics. The API's multi-thread runtime traces with the core taken out and is not affected.
  - **Fix:** `task_dump` never dumps a current-thread runtime. It names it and says why; its threads are still in `/debug/threads`.
  - **What it broke:** tokio catches the panic in the task, so the runtime thread lives on. But the I/O task that was traced is cut short in the middle of its lock release, and the wake for the waiting task is lost. The I/O never completes, and anything waiting on that lock waits forever. That was the Dell's hung API.
  - **Test:** `debug::tests::a_task_dump_leaves_a_current_thread_runtime_running` reproduces it. An I/O task holds a tokio Mutex that an older task waits on, its I/O completes underneath, and the dump comes first. Without the fix it fails every time with `RefCell already borrowed` at `current_thread/mod.rs:723:40` (the Dell's line), and neither the I/O nor its waiter ever proceeds. With the fix both go on.
- **feat:** #322 (stormcentral#353): the open `/api/v1/health` says where the node runs from. C2NR0Q2 had passed the "local boot" and "fresh slab" stages while running entirely from a forge clone (#268).
  - **`slabs`:** `diskless`; `system` and `data`, each `local`, `remote`, `mixed` or `none` (by where the volumes' legs are); and each slab with its role, source, local `device` or remote `transport`, and the volumes with legs on it.
  - **Never the remote URI:** health is unauthenticated, and the URI (forge's address, the clone's subsystem NQN, the host NQN, with no secret for a boot host, #210) is what attaching the machine's boot clone takes.
  - **Cost:** never waits (try_read, cached 10 s). On a node with no remote slab (forge, a disk-booted node), nothing is counted.
  - **Tests:** `slab_report` units (diskless, mid-flow-over mixed, all local); the #314 netboot test's node over NVMe/TCP reports `diskless`/`remote` and its health names no URI, NQN or address; a local node's health reports `local` (`integration_auth`).
- **feat:** #313: `?scrub=used` on `DELETE /api/v1/volumes/{id}` and `/serve/v1/volumes/{id}`, the owner's rule for removing data ("overwrite only what's used, once"), with a report. Since #286 a delete already overwrites once every slot whose last reference goes with it (copy-on-write aware), discards it on flash, then frees it. What was missing was the word and the answer.
  - **The word:** `scrub=used` means at least `once`, even on a node whose `[erase] default` is `none`.
  - **The answer:** the delete returns **200** `{deleted, scrub: {volume, level, slots, bytes}}`, counting the slots this delete queued (counted when they are retired, under the registry lock). `/serve/v1` adds `scrub` to its body always. Completion is the volume's record in `GET /api/v1/erasures`. Without `scrub` the delete answers 204 as before.
  - `/serve/v1`'s delete now also wakes the eraser.
  - **Test:** `integration_erase::scrub_used_overwrites_what_the_last_holder_frees_and_reports_it` (a clone scrubs its own copy-on-write slot only, the golden's delete then scrubs the shared ones, the bytes are gone from the device, raised from a `none` default, 400 for an unknown scrub, 204 without it).
- **docs:** removed references to the CoreOS trademark (owner); the Ignition interface name `opt/com.coreos/config` stays where Ignition requires it
- **fix:** #308 (stormcos#92): a flush that reaches a mirror's failed drive degrades that leg instead of failing the volume. On the 160-drive shelf, a `mirror:2` volume's flush right after one of its drives was failed returned EIO (`flushing the filesystem: device I/O failed`), and health still said `healthy`. `flush` returned the first slab's sync error for every volume. The write path already marks a failing leg's slab failed and goes on, but a flush that is the first I/O to reach a dead drive did not: on 160 drives the writes before it usually land elsewhere (2 of 4 shelf runs), and on 8 drives they hit it first (4 of 4 passed).
  - **Fix:** on a redundant volume, a media error from a slab's sync now puts that slab in the volume's failed set (the volume is `degraded`) and the flush completes on the other legs. It fails only when something is no longer readable. An unreplicated volume's flush error is still the volume's.
  - **Test:** `thin::redundancy_tests::a_flush_to_a_failed_leg_degrades_the_mirror_not_the_volume` (emulated drives, as stormcos#92 runs them).
- **feat:** #303 (stormcos#300): the engine handover says where its time goes. A unit's first I/O waits for `Adopted N device(s)`: 5.4 s for stormcert-init on the Dell and 5.7 s on pve, and on a reboot from the Dell's HDD the incumbent let go about 21 s after `adopting 64 volume(s)`.
  - **Timing lines:** `[adopt +T s] … (Δ s)` for every step (stand-down asked, devices quiesced, incumbent exited, each slab path attached and its slabs opened with their slot count, records read, restored, devices live again). The incumbent's stop prints `[boot-local stop +T s]` (devices released, metadata persisted).
  - **Handover state:** `/run/stormblock/handover-state.json` is `adopting` from just before the stand-down and `serving` (with `took_ms`) once the devices are live, so a supervisor can hold units instead of letting them block in D state (stormpump).
  - **Not done:** reading the slabs before the incumbent lets go (the issue's ask 2) is the order the owner ruled out on #171 (rule 8), so it is put to the owner on #303.
  - **Test:** `ci-adopt-retry-verify.sh` `timing` step (QEMU, real ublk).
- **perf:** #302 (stormcos#300): the initramfs mounts the container volumes in parallel. They were mounted one at a time at ~130–200 ms each, which cost 8.6–10.5 s of every boot for 63 volumes on the Dell.
  - **Order:** in waves by mount-point depth, so a mount point inside another is never mounted before its parent. At most `STORM_MOUNT_PARALLEL` (16) run at once.
  - **Devices:** waited for once for the whole list (`STORM_MOUNT_WAIT`, 15 s), not up to 15 s per entry.
  - **Type:** `-t ext4` first (a bare `mount` probed erofs and others first), then a probing mount if that fails, so XFS volumes still mount.
  - **Output:** the same `mounted:` and `WARNING:` lines, plus one line with the count and the time.
  - **Tests:** `tests/initramfs-container-mounts.sh`, with stubbed mount and devices. Covered: all mounted, in parallel, bounded, nested order, XFS fallback, a bad volume warned, missing devices waited for once, a late device mounted.
- **fix:** #144: `adopt-ublk` (every node's engine) stops in order on SIGTERM. It waited for SIGINT only, so the SIGTERM a supervisor sends (stormpump on shutdown), and the one the next `adopt-ublk` sends to stand it down, killed it by the default action. It skipped the final state capture, losing up to 10 s of engine state on every stop, and never tore its ublk threads down.
  - **On SIGINT or SIGTERM:** the devices are released for recovery at once (never stopped: they outlive the process and the next adopter takes them). The final state capture and a metadata persist run side by side, each bounded to 10 s, so a stop stays within ~10 s.
  - **Same fix elsewhere:** `boot-iscsi` and the volume attach command waited for SIGINT only too; they now use the same `StopSignal`.
  - **Tests:** `ci-adopt-retry-verify.sh` gains two steps on a real kernel's ublk:
    - an adopter stood down by the next one exits 0 after "adopt: SIGTERM", and the next one serves the same bytes;
    - a file written to the engine's state dir just before SIGTERM is in the next adopter's restored state dir, which only the final capture can have done.
- **fix:** #232: `/v1` no longer reports a plaintext volume as encrypted. `POST /v1/volumes {"encrypted": true}` was stored and returned `encrypted: true`, and nothing in the engine encrypts. A StorageClass asking for encryption at rest was told it had it.
  - **Refused:** `encrypted: true` now answers **422** `{code: "unsupported"}` with a message naming #74, and nothing is created. The check comes before the name-idempotency check, so an existing plaintext volume of that name is never handed back. stormblock-csi's client maps 422 to InvalidArgument, so `CreateVolume` fails with that message.
  - **Reported false:** every volume reports `encrypted: false`. One an earlier engine recorded as encrypted reads back false, with a warning naming it, and the next persist writes that back.
  - **Tests:** `integration_v1_api::v1_encrypted_true_is_refused_and_creates_nothing` and `v1_a_volume_recorded_encrypted_reads_back_false`.
- **feat:** #203: a node-CA client certificate is a credential on the management API. `tls_cert`/`tls_key` already served :9090 over HTTPS; what was missing is the owner's other half (stormcos#81): clients authenticating with a certificate instead of sending a token.
  - **`[management] tls_client_ca`:** the HTTPS listener asks for a client certificate and verifies it against the node CA. It is asked for, not required, so token callers and probes still connect. A certificate from the node CA counts at the node token's tier: ordinary verbs and attestation reads. A destructive verb still needs the admin token or a reviewed Kubernetes bearer (#274). Such calls are audited as `client-cert:sha256:<16 hex>`. A certificate from another CA is refused in the handshake.
  - **Renewal:** the pair and the CA are re-read when their files change (checked at most every 5 s, as connections arrive). A set that does not load is logged and the previous one kept (`mgmt::tls::Reloader`).
  - **Config check:** `tls_client_ca` without `tls_cert` is refused at validation.
  - **Tests:** `integration_mgmt_tls` (3), through the engine's listener with certificates made by the openssl CLI (a node CA, the serving pair, a client pair, another CA's client pair). Covered: HTTPS only; health with no credential; the token without a certificate; a node-CA certificate reads and creates but gets 401 on a destructive verb; another CA's certificate gets no connection; a renewed pair served without a restart; a broken renewal leaves the old pair.
- **fix:** #190: `adopt-ublk` no longer leaves a node hung when its restore fails after the incumbent has exited. Since #171 the restore runs after the stand-down, and a failure there left every ublk device, root included, with no server, and nothing retried or reported it.
  - **Checked before the stand-down:** every local path the restore reads (`--meta`, a slab file or device) must be on memory or a disk that is not ublk (`drive::backing`, from `/proc/self/mountinfo` and sysfs). An overlay is treated as ublk. Such a read in the gap does not fail; it waits for the server doing the reading. A refusal leaves the incumbent serving. An `nvme-tcp://` host name is resolved there too, because the resolver reads `/etc`.
  - **No relative meta dir:** with no `--meta`, a fabric URI no longer gets a "meta beside the slab" directory. That path was relative and was created in the cwd, the root.
  - **Retried:** a restore that fails after the stand-down is tried again with backoff (`handover::take_over_retrying`: 1 s doubling to 15 s, for `STORMBLOCK_ADOPT_RESTORE_SECS`, default 120). Each failure is printed on the console.
  - **Then loud:** giving up, or adopting no device at all, writes `/run/stormblock/adopt-failed.json` (error, devices held, what to do next), prints a FATAL on the console and exits **75**. The devices stay held, so reads wait rather than fail, and the next `adopt-ublk` takes them and removes the record. The old message "the root is still served by whoever had it" was false since #171 and is gone.
  - **Tests:** `handover::retry_tests` (3) and `backing::tests` (2). `ci-adopt-retry-verify.sh` runs a real kernel's ublk in QEMU with a volume served by `boot-local`:
    - two failed restores (test hook `STORMBLOCK_ADOPT_TEST_FAIL_RESTORES`), then the device is taken, and a read started in the gap gets the right bytes;
    - every restore failing gives exit 75, the record, and the device held with a read waiting;
    - a second `adopt-ublk` takes the device, and the waiting read completes with the right bytes;
    - a slab on `/dev/ublkb0` is refused before the stand-down while the server keeps serving.
- **fix:** #314 (sectionsystems#7): a network-booted node could not verify its boot pallet. `/api/v1/pallets` was built from the engine's drives, and `adopt-ublk` (every node's engine) registers none, so the claimed clone's GPT, which carries the boot pallet, was in no store.
  - **Boot disks:** the disk each slab path was opened from (the claimed clone's `nvme-tcp://` namespace, or the local disk) is kept as `AppState.boot_disks`.
  - **Reads only:** list, `status`, `chain`, `GET /{id}` and `POST /{id}/verify` see the drives and the boot disks. Every write verb sees the drives only, so a pallet on a shared clone is never activated, marked, moved or deleted (404).
  - **Test:** `forge_mode_tests::a_netbooted_node_lists_and_verifies_the_boot_pallet_it_booted`: an appliance serves a release disk (slabs plus a boot pallet) over NVMe/TCP, the node claims it and opens its slabs as `adopt-ublk` does, and its API returns the pallet with member digests and `verify` gives `ok: true`. `activate`, `successful` and `DELETE` answer 404.
- **fix:** #174 (found by stormblock-registry's long test): concurrent export persists raced on one `exports.tmp`. `POST /serve/v1/exports` and `/volumes` answered 500 (`rename exports.tmp -> exports.json: No such file or directory`), could leave the table with another writer's bytes, and leaked volumes.
  - **Unique temporary files:** `serve::wiring::write_atomic` writes a file of its own (`<file>.<pid>.<seq>.tmp`), removed on failure. The engine's own `exports.json` now goes through it too.
  - **One persist at a time:** both export persists run one at a time, with the table read under the lock, so an older snapshot never lands on a newer one.
  - **No half-made exports:** a failed export is undone (its wiring row and export entry removed), so a retry does not make a second one.
  - **No leaked volumes:** `POST /serve/v1/volumes {export: true}` deletes the volume it made when the export fails.
  - **Tests:** `integration_serve_mounted::concurrent_exports_all_persist` (16 at once: all 201, all 16 on disk, no `.tmp` left) and `a_volume_whose_export_fails_is_not_left_behind`.
- **fix:** #205 (found by stormuefi's installed-node test): `local-boot`'s ladder dropped the proven boot pallet and re-armed a failed one.
  - **Ranking:** the pallets a disk already carries are now ranked by boot state first: proven (`successful`), then candidate (tries left), then exhausted (no tries, never proven). After that by `(priority, version)`. A failed pallet that keeps priority 14 no longer outranks the proven one at 13.
  - **Eviction:** `evictable` drops exhausted pallets first and never the last proven one.
  - **Tries:** they are reset only on a pallet copied by this run, so the loader's count, the one record that a release failed, is kept.
  - **Staged releases:** the "pallet the disk boots now", which a staged release goes below (#122), is the top pallet stormuefi does not skip.
  - **Tests:** `local_boot::tests::the_proven_pallet_stays_and_the_failed_one_goes` (the issue's A/B/C scenario: C on top, A proven below it, B gone) and `an_exhausted_pallet_is_not_rearmed`.
- **docs:** #234 closed, superseded: there is no `upgrade` boot intent. The owner ruled on 2026-10-02 that a release change is not decided at boot; the update path is staging on the running node (#122, stormupdate#3). Since #311, an `install` keeps the data half. The descriptions of `install` as "takes the disk with force" are corrected in `docs/auth.md`, `docs/boot-hooks.md`, the README and `BootIntent::Install`.
- **feat:** #204 (stormbootx#23): a boothost claim of a name no host has, carrying the machine's `mac` (and `serial`), reaches the host the machine already is instead of making a new one.
  - **Finding the host:** by its MAC, else by the serial when an operator made it one of that host's aliases. An assignment named by a serial never counts, since blades share chassis serials.
  - **A provisional `mac-<hex>` host** is renamed to the claimed name, its old name kept as an alias, golden and history moved.
  - **A named host** keeps its name, and the claimed name becomes an alias.
  - **Neither:** a new host pinned to the default, with its MAC (never the serial) as its alias.
  - **Reply:** `host.resolved` says which (`SynonymStore::resolve_named_claim`, `NamedClaim`).
  - **Tests:** `synonym::tests::a_named_claim_reaches_the_machine_it_already_is`, `integration_synonyms::a_named_claim_with_a_known_mac_reaches_that_host`.
- **feat:** #243: on a node the console gets the engine's warnings, not its INFO.
  - **Where:** `boot-local`, `adopt-ublk` and `boot-iscsi`. Their stderr is every console (`/init` follows it; stormpump echoes it), and at INFO a shutdown printed 2–3 lines per volume across ~55 volumes.
  - **The record:** the whole log goes to `/run/stormblock/stormblock.log` (`STORMBLOCK_LOG_FILE`) at `RUST_LOG`, else `stormblock.log=` on the kernel line, else `info`. `/run` moves into the real root, so it is one file for the boot.
  - **The console:** WARN and above, raised with `stormblock.console_log=` on the kernel line or `STORMBLOCK_CONSOLE_LOG`. The stage lines are `println!` and always shown. Other commands log as before.
  - **Refused requests:** `unauthorized …` is warned once a minute, the rest counted and said with the next one (`serve::api::RefusalLimiter`). That was stormstorage polling without a token, every 15 s on every console.
  - **`/init`:** its engine report after a FATAL names the record.
  - **Tests:** `logging::tests` (5), `refusals_are_said_once_a_minute_then_counted`, `tests/initramfs-no-appliance.sh` +2. Checked on dev with the built binary: `boot-local` against a missing slab printed only its error on stderr, with INFO in the record. `STORMBLOCK_CONSOLE_LOG=info` put INFO back on stderr. `slab list` wrote no record and logged to stderr as before.
- **docs:** #265: status. #122's stage/activate/rollback tests were re-run on dev at b30cecf: 4/4. The check on real hardware waits for stormupdate#3 and a stormcos release that carries the #122 engine.
- **feat:** #244: a local root that does not come up falls back to the claimed image instead of stopping at a shell. The root may never appear, or may fail to mount (server1 11.56: `erofs: cannot find valid erofs superblock`).
  - **When:** once per boot; when the root came from a local disk (no hook decided it); when an appliance is known; and when the name is not a guess (#249).
  - **What it does:** `/init` stops the engine and boots the claimed image (claiming one if needed). It installs that image over the disk, its system half laid again (`STORMBLOCK_RELAY_SYSTEM_HALF=1` bypasses the "already up to date" shortcut) and its data half kept (#311). The console says `ROOT FAILED` / `FALLING BACK`, or why it did not fall back.
  - **Code:** the post-probe launch is now `launch_local`, the root wait `wait_root`, and the new block is `root fallback`.
  - **Tests:** `tests/initramfs-root-fallback.sh`; `cli::install_tests::a_held_disk_whose_root_fails_is_laid_again_keeping_its_data`; `cli::relay_tests`.
- **fix (data):** #244/#311: an install of the release a disk already holds lost the node's data in every data volume the release ships. That covers an install ticket over the same release, and now #244's fallback.
  - **Cause:** the claim's copy carries the node volume's id, and `adopt_slabs` kept the record it already knew, the claim's. The node's bytes were unmapped, to be freed by GC.
  - **Fix:** `install::adopt` drops the claim's copy of a same-id unsealed volume before adopting, so the node's record and bytes are what stay, whatever the policy. Same-id goldens are one volume.
  - **Test:** the held-disk test failed on `state`'s bytes before the fix.
- **docs:** #284: forge mode is a day-2 switch. `PUT/DELETE /api/v1/forge` is called by stormcluster's day-2 operation (stormcluster#16); nothing chooses it at install, and stormcos#82's install-config carries no forge role. CLAUDE.md's #272 entry said otherwise and is corrected, and the README's `/api/v1/forge` row now says who calls it. `docs/auth.md` and `docs/boot-hooks.md` never made the claim.
- **perf:** #278: a successor's flow-over lets the node boot first. The first move waits until the node's volume I/O has been still for 10 s, or 90 s at most (`STORMBLOCK_FLOW_BOOT_GRACE_SECS`, 0 = no wait). `flow_over_remaining` is reported during the wait.
  - **Why:** on the Dell (SMR disk), a reboot during the flow-over ran stormpump in 15.1 s instead of 7.9 and the apiserver in 30.2 s instead of 15.3 (11.88). The per-move yield (#269) gives back one move's time, not a boot.
  - **The first-boot regression this issue was opened for is gone since 11.82** (the reopened-#269 work). pvetest1 reaches the apiserver in 63–109 s against 223 s on 11.73 and 334 s on 11.78; the Dell is at 165–179 s against 325 s on 11.79.
- **docs:** #257: #239's fix checked against stormcentral's 11.88 install runs. On pvetest1 and pvetest2 (a fresh install, a power cut mid flow-over, a resume from a fresh clone) the serial logs have no ext4 errors. Not checked: the e2fsck of the service clones after the flow-over, which needs stormcentral#503. The work plan records it.

### 2026-10-06
- **feat:** #83: moving a VM disk between nodes, on the engine's side (`docs/migration.md`).
  - **NVMe ANA:** Identify reports ANA (CMIC, OAES bit 11, ANATT, ANACAP, five groups by state, NN = MNAN = 1024; NMIC shared and ANAGRPID per namespace). Log page 0x0C is served, and a change sends an ANA change notice to every connected host of every subsystem that serves the volume. I/O on an `inaccessible`, `persistent_loss` or `change` path fails with the path status (SCT 3), which a multipath host fails over on.
  - **API:** `GET/PUT /api/v1/volumes/{id}/ana {state}` sets and reads the state. It is kept in `<data_dir>/ana.json`, written before it is applied.
  - **Controller IDs:** `[management] nvme_cntlid_range` gives a node's targets disjoint controller IDs, so a host can reach one subsystem through two nodes. `POST /api/v1/volumes` takes an `id`, so a volume served from two nodes carries one NGUID.
  - **Tests:** `integration_ana_epoch`; `ci-ana-verify.sh` has a QEMU guest kernel follow a move between two engines with native multipath.
- **feat (BREAKING for callers that leave it out after a fence):** #83 item 2 / #6, the contract set on stormstorage#33.
  - **Attach:** `/v1` attach takes `epoch`. An epoch other than the volume's, or no epoch once the volume has been fenced, gets `412 stale_epoch`. Attachments are recorded on the volume with their epoch (`attachments` on `GET /v1/volumes/{id}`).
  - **Fence:** `fence` takes away every attachment below the new epoch before it answers (`revoked`): the namespace leaves the host's subsystem (or the shared one), or the ublk device goes. An attach that raced a fence undoes itself and answers 412. A dual-attach `commit` keeps the target's attachment, and `abort` revokes it.
  - **Namespace removal** now returns only once nothing in flight can still land: a command waiting for its R2T data is refused, and one at the device is waited for.
- **fix:** #281 (rustkube-node#140): a `ready` fstemplate whose sealed volume is gone is no longer `ready`. Such a store had outlived its volume: a delete cut short, a reclaim, a store restored onto a slab seeded again.
  - **At startup** (`template::verify_ready`, after the formats a previous run left): a template whose volume is there but unsealed is sealed again. One whose volume is missing, or was never recorded, or will not seal, is marked `broken` (`FsTemplate.broken`, persisted).
  - **The listing** reports `state: broken` and the reason, and it looks for the volume each time.
  - **A clone or claim** of a broken template answers 409 `fstemplate <name> is broken: <why>. It is not sealed and cannot be cloned; delete it and mint it again`, instead of a 404 for a volume the caller never named or a 500. A template whose volume is back is cleared.
  - **Test:** `integration_fstemplates::a_ready_template_whose_volume_is_gone_lists_broken_and_refuses_clones_clearly`
- **fix:** #277: a fsync'd write to an extent the flow-over (or a drain or rebalance) had just moved could be lost if the power went before the next persist. The new slot was allocated at the source's generation while the map took one more (`rewrite_legs`), so restore saw two slots at one generation and kept the record's, the source. A moved primary is now allocated at `generation + 1` (`PlacementEngine::moved_generation`), and restore takes it. Mirror and parity legs keep their generation; their window is #316. Test: `integration_power_cut::a_write_to_an_extent_just_moved_survives_a_cut_before_the_persist` (both formats), which fails with `MOVE_SAME_GEN_277=1`
- **BREAKING (fix, P0):** #311 (owner, 2026-10-06: "How can you wipe a production node data?"): an install keeps the node's data half. It lays only the system half of the system drive again, superseding #261's install = wipe.
  - **Engine** (`image::install`, `take_local_disk`'s update path, force or not): `boot-local` takes the local disk before it resolves what it mounts. It adopts the data and bulk slabs' records, so every volume keeps its id and name.
  - **The release's policy** (`/etc/stormblock/data-volumes`, #122) settles each name it shares with the node. `keep`, the default, keeps the node's volume and deletes the claim's fresh clone. `replace` and `migrate` set the node's volume aside as `<name>@<old release>`, with migrations listed for stormupdate in the handover record and then in `release-generations.json` (`Migration.node`). A golden the release ships takes the name, and the node's is set aside.
  - **What the release adds** (stormcos#236's `kubelet-data`) moves onto the disk in the background.
  - **Refused before anything is written**, with the disk untouched and the node running from the appliance: unreadable records, a data volume with an extent in the system half, or an unsealed system-half volume the release does not bring back (#317).
  - **`/init`** never passes `--local-disk-force` for a drive that carries a data slab: not on an install the probe ruled, not on `slab holds` 1, not on the appliance's install intent, and not on `assimilate=force`. The console says `INSTALL: … laying its system half again …; its data half is kept`.
  - **Tests:** `cli::install_tests::an_install_over_a_node_keeps_every_byte_of_its_data_half` and `…an_install_that_would_lose_a_volume_stops_and_writes_nothing`; 11 `tests/initramfs-boot-hook.sh` cases now expect the data half kept
- **feat:** #288 (stormcos#208): optional mount entries. A `?<vol>:<path>` line in `/etc/stormblock/mounts` (or in `rd.stormblock.mount=`) is mounted when the slab has the volume and left out when it does not, with `optional, not in this release: <vol>` on the console. The decision is made before the ublk numbers are handed out, so devices and mount points stay in step. The local-disk probe never counts an optional entry as missing. The slab's volumes come from `slab volumes`, read once and only when the list has a `?`; a slab that cannot list them leaves its optional entries out and says so. Plain entries stay required. Tests: `tests/initramfs-mounts.sh` (+10), `tests/initramfs-no-appliance.sh` (+2)
- **chore:** test-fixture credentials marked `not a secret` (inline, or `.github/secret_scanning.yml` for files that cannot hold a comment) — owner
- **test:** #158 stage E at scale: `integration_metadata_v2::a_v2_node_on_petabyte_drives_keeps_its_volumes_across_restarts` (ignored, ~2.5 min). It runs a node on emulated 1 PiB and 256 TiB drives with metadata v2, one slab migrated from v1 at the first persist. It covers an 8 PiB thin volume with extent indexes past 2^32, a mirror across drives, a hundred goldens and a clone, evicted maps loaded back, and two restarts from the disks alone with every byte checked. Measured on dev: a 1 PiB v2 slab formats in 1.3 s, and a restart takes 39 s, almost all of it reading slot tables (#307). Docs: metadata-v2.md "As built (stage E)"
- **feat:** #122: stage the next release on a running node, activate it, roll it back. These are `POST/GET/DELETE /api/v1/releases/{v}/stage` (a job), `POST /api/v1/releases/{v}/activate`, `POST /api/v1/releases/rollback` and `GET /api/v1/releases/generations` (`<data_dir>/release-generations.json`); all but the GETs are destructive.
  - **Stage** reads the published image over HTTP `Range` (`drive::httpdev`, moved from `examples/slab_audit`). It copies the image into the node's slabs as `<name>@<v>`: goldens under the release's ids, sealed when whole; clones as copy-on-write clones of their parent; volumes already here shared.
  - **The release's policy** comes from `/etc/stormblock/data-volumes` in its root (`keep | replace | migrate <hook>`; owner's 1(b)); migrations are listed for stormupdate.
  - **The boot pallet** goes below the active one (`lay_local_boot_ranked`, `BootRank::BelowActive`).
  - **Activate** renames N aside (`<name>@<N>`), N+1 onto the plain names, and raises the pallet (`raise_local_boot`). Rollback does the reverse. One previous generation is kept.
  - **New building blocks:** `CreateOptions.id`, `VolumeManager::rename_volume`. Docs: `docs/staging.md`
- **fix:** #122/#265: `slab holds` counts a golden only when the local copy is sealed, so a stage cut short never reads as holding the release
- **fix (security):** #217 (P0): the `/serve/v1` reconciler served every export in the engine's table on a per-volume portal that admits any host. That included `/api/v1/exports {host_nqn}` exports bound to one host (#210) and shared-subsystem exports, and it rewrote their recorded NSID to 1. It now wires only the exports `/serve/v1` made. They are marked `ExportEntry.serve`; an older entry counts as serve's only if it has serve's `<nqn_prefix>:vol-<volume>` name and no host binding. A row an earlier engine made for another export drains, which closes its portal. At start, the engine's `restore_exports` also stops putting serve's NSID-1 exports on its shared subsystem (#98). Tests: `integration_serve_own_exports` (2), both failing with the old rule
- **test:** #172: `a_power_cut_anywhere_in_the_flow_over_keeps_every_acknowledged_write`. It installs onto an emulated disk with a volatile cache, writes a system volume, a data volume and a stamped service clone with logged fsyncs while both halves flow, and cuts at four points with a random half of the cache lost. It then resumes from a fresh claim and checks every acknowledged write and golden byte after the resume, after the flow-over finishes, and from the disk alone. It fails as #172/#239 did with `RELOCATE_OFF_239=1`
- **feat:** #172: `emulated://…&volatile=1`: an emulated drive held in memory keeps writes in a cache until a flush; `drive::emulated::crash` cuts the power (flushed writes kept, cached ones kept at random)
- **fix:** #172: `boot-local`'s slab opener, the resume source and the local-boot sources accept any `scheme://` drive (`emulated://`, `iscsi://`); only `nvme-tcp://` goes through the engine's initiator directly, and a fabric path no longer warns that it is a regular file
- **fix:** #301 (P0): no release booted with an initramfs built after #155. A slab's table is `total_slots × 64` bytes, rarely whole 4 KiB blocks. #155's table scan read exactly that, and the `nvme-tcp://` initiator refused any I/O that was not whole blocks. So every slab on an NVMe/TCP namespace failed to open: every release slab forge composes, in v1 or v2. The initiator now reads the covering blocks for a partial read, and read-modify-writes them for a partial write under one hold of its connection, as the O_DIRECT device does. Test: `integration_nvmeof::a_slab_on_an_nvme_tcp_namespace_opens_in_either_format`, which fails with the old rule
- **fix:** #301: a disk whose partitions hold no slab that opens now says why for each partition (`slabs_in_partitions_why`), instead of only the whole disk's "bad slab magic"
- **feat:** #216 (stormcert#23): boot-chain attestation and a per-machine TPM mark on the host record. `tpm: required | none` (unset = none) is set by `PUT`/`DELETE /api/v1/boothost/{name}/tpm`, which are destructive (admin token or a SubjectAccessReview), so a node cannot downgrade itself. Every boothost claim records what the engine served (`last_claim`: clone, claimed_at, claimed_as, host NQNs, host golden, golden, assignment version). `GET /api/v1/boothost/{name}/attestation` (by name, never an alias) returns both, the clone → host golden → golden chain checked when it is read (`chain: intact|broken|none`, `problems`), and the golden's release digest when it was published here. Readable with the node or admin token, or a Kubernetes bearer whose SubjectAccessReview allows `get` on `boothost/{name}` (stormcert's ServiceAccount)
- **fix:** #216: the Kubernetes review cache was keyed by bearer, resource and verb only, so a review allowed for one name answered for every name; it is keyed by name too

### 2026-10-05
- **BREAKING:** #158 stage E: metadata format 2 is the default. New slabs are written in format 2 (an engine before #158 refuses them), a serving engine migrates its v1 metadata slabs in place at their first persist, and a data directory moves from `volumes.dat` to `metadata.v2` (the old record set aside as `volumes.dat.pre-v2`, so an older engine finds none rather than a stale one). `[metadata] format = 1` / `$STORMBLOCK_METADATA_FORMAT=1` keeps format 1. Rollback to an engine before #158 needs a reinstall (a node) or a snapshot (the forge)
- **fix:** #158: `metadata.v2` in a data directory starts at 8 MiB and doubles when full: stormcos copies the data directory into its state volume a whole file at a time every ten seconds
- **feat:** #156 (with #158): extent size per volume, pools by size. Every slab picker, move and chunk allocation keeps an extent in slots of its size. A new volume takes what was asked (`POST /api/v1/volumes {extent_size}`, `/v1 {extent_size_bytes}`), else 8 MiB from 64 GiB where the role has an 8 MiB pool, else the default; clones keep their source's, compositions their members'. Other sizes need metadata format 2 (the v2 header carries it; a v1 record refuses). Restore checks each volume's size against the slabs it is on. With format 2 the install lays a 1 MiB data slab and an 8 MiB bulk slab (`stormblock-bulk`, last) when the data half is 256 GiB or more. Volumes report `extent_size`
- **feat:** #158 migration to metadata format 2, in place: the slab's record into both v1 copies, the v2 store into the region's first half, the header last (a cut leaves a v1 slab with its record). Automatic at a serving engine's first persist once format 2 is the default; by hand with `stormblock slab upgrade <slab>` or `POST /api/v1/slabs/{id}/upgrade` (destructive, admin)
- **feat:** #158 stage C: extent maps as a cache of the v2 store. A map is resident or cold (a summary kept); every accessor on a cold map panics rather than read it as empty. Handles and the manager's per-volume paths load a map at first use (`gem::ensure_resident`, `StorePager`); idle, clean, unattached maps leave memory under `[metadata] cache_mb` (least recently used, under the manager's lock). GC reads cold maps from their stores into per-slab bitmaps without loading them; a flow-over, drain, resync and the data seed pin maps in memory while they walk. v2 volume headers carry the volume's extent size (#156). `$STORMBLOCK_METADATA_CACHE_MB` evicts after every persist (tests). Measured: 12.4 B an extent freed per cold map; 0.4 ms to load 2 000 extents (`examples/map_cache`)
- **feat:** #158 stage B (with #157): metadata format v2 behind a gate (`[metadata] format = 2`, `$STORMBLOCK_METADATA_FORMAT`; default stays 1). Slab header v2 (64-bit table capacity; refused by older engines). The metadata region is a superblock pair, a change log and a copy-on-write B-tree (`volume/metav2.rs`), and a persist appends what changed: the GEM records changed extents, parity groups and whole volumes (`gem::Changes`), applied per store in the order the records were taken (`volume/persist_v2.rs`). The data directory keeps `metadata.v2` in format 2. `metav2::read_slab` reads either format. Slabs report `format`. Measured: one changed extent of 100 000 is 4 KiB and 2.7 ms per persist, against 2.7 MB and 9.4 ms in v1 (`examples/persist_cost`)
- **test:** #158: the store against a model three levels deep (no page leaked or named twice across reopens), torn log tails and superblocks; v2 through the volume manager (restarts, incremental persists, concurrent persists in order, v1 and v2 slabs together, the data directory); the power-cut test's 300 cuts in both formats
- **feat:** #158 stage A: slot and extent indexes are u64 in memory (legs, the GEM, slabs, slot table, chunks). No on-disk change: v1 metadata writes the same bytes for every index below 2^32, and formatting a slab past 4 Gi slots is refused (use larger slots) until format v2. A GEM extent is 29 B resident (was 25 B)
- **BREAKING (security):** Destructive verbs need the admin token or a Kubernetes bearer a SubjectAccessReview allows; the node token keeps the ordinary verbs, and every destructive call is audited (#274, owner's B, stormcos#250).
  - **The split** is `serve::api::classify`. Destructive:
    - slabs (format, delete, GC), arrays and their members, spares, forge on/off;
    - the pallet table writers, and an emulated drive's fault;
    - deleting a sealed volume or a template; seal; file and tar writes; `trim?apply`; `fsck?repair`; boot intents; other DELETEs.

    Ordinary: create, clone, attach, detach-like DELETEs, and deleting an unsealed volume.
  - **The admin token** always exists. It is configured, or read from or minted into `admin_token_file`, which defaults to `/run/stormblock-admin/admin_token` (0600, never under `/run/stormblock`, which every service mounts).
  - **A Kubernetes bearer** is checked with TokenReview, then a SubjectAccessReview against `[management.kubernetes]` (`storage.storm.io`, resource from the path, verb delete/create/update), cached for a minute. A user who is not allowed gets 403.
  - **`admin_gate = "audit"`** (or `$STORMBLOCK_ADMIN_GATE`) lets the node token through destructive verbs and logs each one, for the rollout.
  - **Audit log:** `<data_dir>/audit.log`, one JSON line per destructive call (who, what, target, decision, status).
  - **Callers that break until they move** to the admin token or a storage-admin service account: stormcluster (forge on/off), stormstorage (arrays), stormdrive (slab format, drive close). Issues filed
- **test:** `integration_destructive` covers the node token's verbs and every destructive one refused to it and accepted from the admin token; audit mode; a fake apiserver's TokenReview and SubjectAccessReview (alice allowed, bob 403, a bad bearer 401, cached); and the minted admin token (0600, its own 0700 directory, kept). `integration_auth` moved to a slab delete
- **docs:** #5–#7 (RAID1 prestage, fencing, dual-attach) are re-scoped onto stormstorage's RAID heads by owner decision (#179, b). #5 and #7 go to stormstorage#33; #6 keeps the engine's epoch fencing on leg attaches. The README's "Not built" now says `/v1` replication is control-plane only, and why
- **feat:** Emulated drives for scale tests (#208, stormcos#92).
  - `emulated://<name>?size=256T|1P[&backing=<dir>][&lbs=512]`, or `[[drives]] kind = "emulated"` with `size`, `backing` and `name`, is a drive (`drive/emulated.rs`) that reports any capacity and stores only what is written: in memory in 64 KiB pages, or in 1 GiB sparse chunk files. Zeros and discards store nothing.
  - It is accepted wherever a device path is. One name is one drive for the process. It reports `DriveType::Emulated`, and `GET /api/v1/drives` adds `emulated {name, stored_bytes, backing, failed}`.
  - `POST /api/v1/drives/{id}/emulate {"failed": true|false}` fails it (EIO on every I/O) or recovers it. A real drive answers 409.
  - Formatting a slab writes its zeroed table through the device's `write_zeroes`, so a 1 PiB slab formats in 0.1 s on an emulated drive.
- **test:** `drive::emulated` tests (1 PiB stores only what is written, one name one drive, fail and recover, directory backing across a reopen). `integration_emulated` covers:
  - a mirror on three 256 TiB drives: one fails, the volume degrades, a resync rebuilds every extent off it, every byte is intact, and the drives hold under 256 MiB;
  - a 1 PiB drive over the API: enrol, format a slab, fail, recover, and 409 for a real drive;
  - `[[drives]]` emulated config.

  `examples/emulated_scale` measured about 130 MiB resident per PiB (the free map) and 3.3 s to reopen a 1 PiB slab
- **feat:** The initramfs says why it could not name the node from the network, sets the domain, and sends its name in its DHCP requests (#238, stormcos#191). C2NR0Q2 registered as `storm-06f96d` with a reservation and a confirmed PTR naming it `stormblock1`. microdns sends no option 12 (microdns#14), and with no DNS server in the lease the PTR step was skipped without a word. Now:
  - each step that gives no name is said: no option 12, no DNS server in the lease, no PTR, or a PTR that does not resolve back;
  - the domain (option 15/119, else the name's own) is set as `/proc/sys/kernel/domainname`, and the FQDN printed;
  - `udhcpc` is given `-x hostname:<name>`: the declared `[node] hostname` from `stormcos-state:/config/stormcos.toml` on the local disk, else the firmware's boot name (#249), never an SMBIOS guess
- **test:** `tests/initramfs-node-name.sh` (24 checks, sh and busybox sh). `ci-node-name-verify.sh` boots the shipped blocks in QEMU with QEMU's packet dump: the guest's DHCP request carries option 12 = `stormblock1`, the lease applies, and with no option 12 back and no PTR the console says so and the node takes `storm-06f96d`
- **docs:** #157 (incremental metadata persistence) is built as part of #158's single format change, by owner decision (B, 2026-10-05). The change log lives in each metadata slab's region and is checkpointed into the paged extent index. Recorded in `docs/metadata-scale.md` §3.4 and the work plan
- **fix:** An install over an older release no longer boots the old disk when the appliance misses its first health check (#294, server8 on 11.82). Forge missed the one 3 s health check right after the mlx4 link came up, so no boothost was known, and the local-slab probe and the release check (both guarded on one) were skipped without a word. `boot-local` then died on `volume 'kubelet-data' not found`, scrolled off above `FATAL: root device /dev/ublkb0 not found`. `/init` now:
  - asks a boothost the network names (`/run/stormblock-boothost`) again for up to `STORM_BOOTHOST_WAIT` (90 s);
  - keeps why there is no appliance and says it;
  - runs the probe without one: a disk it would have sent to the appliance stops the boot with a FATAL naming what is missing and the release on the disk (`disk_release`: its root volume's os-release), and a disk that can boot boots with `RELEASE CHECK SKIPPED` on the console;
  - writes the engine's output to `/run/stormblock/engine.log`, followed onto the console, and repeats its last 25 lines after the root FATAL. The engine writing a file can also no longer meet a broken pipe
- **test:** `tests/initramfs-no-appliance.sh` covers a named boothost asked again until it answers, one that never does, and none named (no wait); the probe with no appliance on a disk missing `kubelet-data`, a disk that boots, and a device that is not a slab, plus the same with an appliance; the disk's release; and the engine report. It passes under sh and busybox sh, as does every other initramfs test. `ci-no-appliance-verify.sh` builds the shipped initramfs and boots it in QEMU with a laid node disk and no network, in three cases, all passing on dev:
  - the disk lacks `kubelet-data`: the boot stops naming it and "stormcos 11.79-test", and no engine is started;
  - the engine fails after the probe: the skipped release check is said, and the engine's error is repeated after the FATAL;
  - a disk that boots: the root device appears
- **fix:** The test container (`stormblock-test`) works again. Its attaches name the host NQN its initiator connects as: since #210 the shared subsystem admits no host, and every attach-based check in `short` and `medium` failed with 400. Its "nothing left" checks also wait for the eraser, because a deleted volume's slots stay allocated until they are overwritten (#286)
- **perf:** Resident compaction (#155, `docs/metadata-scale.md`). The engine no longer keeps a record of every slot in memory:
  - **The slab** keeps its free map and the entries that differ from the device. The slot table is read through a bounded cache of 4 KiB pages (`STORMBLOCK_SLOT_CACHE_MB`, default 16 per slab).
  - **The GEM** stores an extent in 24 bytes (slab ordinal, slot, share count, generation), in chunks of 64 virtual extents.
  - **There is no reverse index.** What is on a slab is found by walking the maps; who owns a slot is the slot table's to say.
  - **Measured on dev with `examples/metadata_footprint`:** a free slot went from 40.6 B to 0.6 B, an allocated slot's slab side from +65.8 B to +4.1 B, an extent from 220.5 B to 25–29 B, and per PB written from 313.7 GB to 28.7 GB. Allocation is flat at ~24 µs.
  - **Reading the table:** opening a slab, restore and the collector read it in one pass. The collector reads it with no lock held and checks each orphan again before freeing it. Copy-on-write, release, delete, clone, the eraser and both publishes read their pages before taking the registry (#269).
  - **No on-disk format change.**
- **fix:** A flow-over pass no longer counts what changed under it against the move (#155). The flow-over now takes one list of what is on the source per pass, since finding it walks the maps. Each stale item had counted against the 64-retry limit meant for one extent that keeps changing, and the live-clone test failed 6 of 8 runs. Now a pass skips them, the next pass lists what is still there, and only 64 passes in a row that move nothing count as a failure
- **test:** `volume::extable` (24-byte entry; a random mix of operations agrees with a B-tree). `metadata_footprint` measures scattered maps and clones and counts heap bytes. The live-clone flow-over test says what it left on the source
- **feat:** Forge mode on by default on a node (#287, for stormcos#273). With nothing kept, `adopt-ublk` serves the shared NVMe/TCP target and boot claims on `0.0.0.0:4420`. Its NQN is `nqn.2026-08.lo.storm:<node name>`, and it uses #210's closed policy: the shared subsystem admits no host, and claims and attaches get a subsystem per named host. The default is not written down. `forge.json` is the persisted state: the settings of a `PUT` (on), or `{"enabled": false}` after a `DELETE` (off, kept across restarts, so the default does not turn it back on). A file from #272 reads as on; one that does not parse reads as off, loudly. `GET /api/v1/forge` adds `state` (`on`/`off`) and `from` (`default`/`persisted`/`config`), and `source` can now be `default`. The daemon (an appliance) keeps #272's rule: off unless kept. stormcos changes nothing: same argv, no baked config
- **test:** `integration_forge::a_node_is_a_forge_by_default_until_told_off_and_stays_off` covers the daemon's default (off); a node's default (on, not written, a boot claim attached and read over it, an anonymous host refused); `DELETE` kept across a restart; a `PUT` served at the next start
- **feat:** Secure delete (#286). A slot whose last reference goes (a delete, a copy-on-write, a discard, a GC'd orphan, a drain) is marked `Erasing` in the slot table and is not free: never allocated, shared or mapped. The background eraser overwrites it, then frees it the ordinary durable way. Levels are `once` (zeros, the default), `dod3` (0x00, 0xFF, random, last pass read back) and `dod7`. A flush follows every pass, and a discard follows the passes except on a spinning disk. Foreground I/O comes first. `[erase] default` sets the node's level; `DELETE /api/v1/volumes/{id}?erase=` asks for more, never less. Slabs reached over a fabric are not erased. A stop or power cut resumes the erase, because `Slab::open` queues every `Erasing` entry. Each erased volume gets an audit record (log, `GET /api/v1/erasures`, `<data_dir>/erasures.json`). New metrics: `stormblock_erase_pending_slots`, `stormblock_erased_{slots,bytes}_total`. `/api/v1/slabs` reports `erasing_slots` and `erase`. An engine older than this reads an `Erasing` entry as free. `docs/erase.md` covers what an overwrite does not do on flash (only a sanitize or a crypto-erase is complete), and the crypto-erase design (not built)
- **test:** Slab tests: a freed slot is never handed out until it is overwritten, and is still owed after a reopen; dod3 is read back; the entry round trip. `volume::erase` tests: a deleted volume's data leaves the device, GC leaves erasing slots alone, and the audit record is kept across a restart; a delete asking for `dod7`. `integration_erase`: over HTTP, `?erase=dod3`, the started eraser, `GET /api/v1/erasures`, a bad level is 400
- **perf:** An install no longer waits for the data half (#285): `boot-local` seeded it onto the local disk before exporting the root, 166 s of the Dell's 352 s install boot (11.79). The fresh-lay path now hands it to the engine that adopts the boot (`FlowOver.data_flow`), which moves the appliance's system slabs into the local system slab, then its data slabs into the local data slab, while the volumes on them are mounted and written, then lays local boot. Both halves' sources are quarantined from the handover on (a write to an extent still on the appliance lands on the local disk), each local slab records every volume with a leg on its sources (`record_flow_over` per destination), a resumed flow-over carries the data half, and `flow_over_remaining` counts both halves (never 0 between them). `STORMBLOCK_SEED_DATA_SYNC` restores the seed before export. **Pairing:** an initramfs from this commit or later needs an engine from this commit or later as its successor; an older one leaves the data half on the appliance
- **test:** `the_data_half_moves_while_written_and_a_cut_resumes_it` (writes while the data half moves, a cut half-way, the next boot resumes from the image with every write); `a_fresh_install_seeds_every_data_volume_byte_for_byte` now goes through the successor's two halves and checks `flow_over_remaining` between them

### 2026-10-04
- **feat:** The initramfs takes the boot media's `install-config.yaml` from stormbootx (#275, stormbootx#79, stormcos#82). It reads `StormBootInstallConfig` (`v1:<length>:<chunks>:<sha256>`) and the chunks `StormBootInstallConfig0..N-1` right after the boot identity, uses them only when length and sha256 match, deletes every one of those variables once read (they are world-readable and carry `pullSecret` and `apiToken`) whatever came of it, and never prints the content. After the volumes are mounted it writes `/state/config/install-config.yaml` (0600) only when `/state` is mounted and holds none, so booting old media again never overwrites a node's applied config; the staged copy is removed before switch_root
- **test:** `tests/initramfs-install-config.sh`: verified, a bad digest, a wrong length, a missing chunk, a header that is not v1 or does not read (all deleted), no header; written on a first boot (0600), kept when one exists, not written when `/state` is not mounted, never printed
- **fix:** One job's detach no longer takes a shared namespace from another (#276). Two builds on one build box attach the same input golden: one volume is one namespace of the host's subsystem (#210), and the first job to detach removed it under the second (its filesystem then "can't read superblock"). A namespace attached to a host now has holders: an attach names one (`holder` on `POST …/attach`; an export holds as `export:<id>`), `DELETE …/attach?host_nqn=&holder=` releases that one, and the namespace goes with its last holder (`namespace_removed` in the reply). No holder named is the anonymous holder, as before; records from before holders are released as before; whole-volume detaches release every holder. (On forge's 13.7 the same golden got two NSIDs — the kernel's `duplicate IDs in subsystem` — which the current engine already refuses.)
- **feat:** Every NVMe/TCP connection the target closes is logged — reason (`host_closed`, `reset`, `protocol_error`, `io_error`, `handshake`, `connect`, …), host, controller, queue, how long it lived, commands served, its last command and how long before — at info, warn unless the host closed it (#276). It was a debug line, so a host's "Link has been severed" had nothing on this side to compare with. The target enforces no keep-alive timeout and exports have no lease: nothing on this side expires a connection mid-job
- **feat:** NVMe/TCP target metrics (#276, for stormcentral#374): `stormblock_nvmeof_connections_opened_total{queue}`, `stormblock_nvmeof_connections_closed_total{reason}`, `stormblock_nvmeof_keepalives_total`, `stormblock_nvmeof_io_errors_total{op}`, `stormblock_nvmeof_io_seconds{op}` (histogram)
- **test:** `integration_nvme_hosts`: `one_job_detaching_leaves_the_namespace_to_the_other`, `an_export_holds_its_namespace_until_it_is_deleted`, `connections_are_counted_open_and_closed`
- **fix:** The node API and every volume's I/O stalled during a flow-over on a slow disk (#269 reopened, server3 on 11.79: one 7200 rpm ST2000DM008; the Dell on the same build was fine). Found with a task dump of a model of the node: `persist` and every volume `flush` held the slab registry's read lock across device flushes; the first allocation (a template clone's copy-on-write) then queued for the write lock, and tokio's RwLock queued every later reader of every volume behind it, so each flush of seconds stopped the node for seconds, chained by the flow-over's persist after every extent; `persist` also held the volume manager across its flushes. Now no lock is held across a device flush: `slab::sync_registered` takes the registry only to publish entries between its two flushes, a slab's own `volumes.dat` is written outside it (`MetadataWriter`), and a persist takes its records in memory, syncs every slab at once, then writes them under a generation check. The flow-over and a mint persist detached (the manager held only to take the records). In the model with 1.5 s flushes `GET /api/v1/volumes` went from 17 s to 31 ms and a clone from 41 s to ~20 s (now only the disk: six durable round trips on one actuator); with 25 ms flushes clone p99 is 0.80 s
- **perf:** One cache flush per device for every caller that asked before it began (`drive::flushgate::FlushGate`, in `SasDevice`; a node's slabs are partitions of one disk); a slab's metadata copy is not rewritten when unchanged; a mint's UUID stamp leaves its flush to the persist that follows; the flow-over yields to foreground I/O for as long as its whole last move took (copy and persist, up to 2 s), and an API persist counts as foreground
- **feat:** `GET /debug/stalls`, `/debug/tasks`, `/debug/threads`, `/debug/locks` (open, read-only, #269) and an API stall watchdog on an OS thread of its own: a request waiting over 10 s is logged with the lock states, every async task of every runtime with the `.await` it is parked on (tokio task dump; the build sets `--cfg tokio_unstable`), every thread's kernel stack, and the device flush times
- **test:** `cli::flow_over_api_tests::server3_api_during_flow_over` (ignored: the model; `FLOW_API_FLUSH_MS`, `FLOW_API_SECS`), `drive::flushgate::concurrent_callers_share_flushes`
- **build:** `.cargo/config.toml` (`--cfg tokio_unstable`), tokio's `taskdump` feature, `Cargo.lock` gains `backtrace` and its dependencies

### 2026-10-03
- **fix:** An install never takes a shelf drive (#273, for the NetApp shelf on the Dell, stormraid#1). `rd.stormblock.assimilate=any` took any drive that was not a stormblock slab (a stormraid member, a drive with a foreign partition table), and `force` and the install's data-slab scan took whatever the bus listed. Now: (1) the drive `rd.stormblock.slab=` names, when it is on the machine, is the only one the survey or an install may take; (2) a drive behind a SAS expander or in an SES enclosure is never taken (`rd.stormblock.allow-external=1` for a server whose own bays sit behind one); (3) a drive that is not a stormblock slab is taken only when its first and last MiB are zeros (a stormraid superblock is named on the console), and `force` clears only the named drive when it carries a signature. Every drive left alone is said on the console
- **test:** `tests/initramfs-boot-hook.sh`: 15 cases with several drives (the named drive beside a blank shelf and a stormraid member, a drive behind a SAS expander, a partition table, data in the last MiB, an install over the node's layout with a data slab in the shelf, no intent with a data slab only in the shelf, `force` with no drive named, `allow-external`)
- **fix:** The mount list leaves the kernel command line (#262; 11.68 mounted nothing, stormcos#236). `rd.stormblock.mount=` was one ~1.8 KB word on a line x86 caps at 2048 bytes; past the cap the EFI stub truncates and boots anyway. With no `rd.stormblock.mount=` on the line, `/init` now reads `/etc/stormblock/mounts` (one `<vol>:<path>` per line, `#` comments) out of the root volume of the slab it boots, before `boot-local` exports anything: in the local-disk probe (the disk's own release) and again once the slab is settled (a claimed clone or the local disk). The console says where the list came from. The command line still works and wins, for older images
- **feat:** `stormblock slab cat --slab <s>… --volume <v> --out <file> <path>`: a file out of a volume's filesystem with nothing attached (userspace ext4). Exit 0 read, 1 no such file, 2 the slabs or the volume cannot be read
- **test:** `cli::slab_cat_tests` (a file out of a volume on a slab file; a missing file is 1, a missing volume 2); `tests/initramfs-mounts.sh` (the list from the root volume, from a named root, the command line winning, neither, no slab, an empty file)
- **feat:** Forge mode turned on per node and kept by the engine (#272, for stormcos#187: one image, the forge role chosen at install). `PUT /api/v1/forge` (admin token) takes the `[nvmeof]` settings (`listen_addr`, `nqn`, and the #210 host policy), starts the shared NVMe/TCP target live and keeps them in `<data_dir>/forge.json`, which goes wherever the data directory goes (`stormblock-state` on stormcos). Every later start of `adopt-ublk` (or a daemon with no export device of its own) serves it again, with no `--config` and no argv change. `DELETE` stops accepting new connections (open ones finish) and forgets the settings; `GET` reports what runs and whether the API or the configuration set it up. A target the command line or `--config` set up answers 409. The `[nvmeof]` settings in force are one value (`AppState::nvmeof_settings`) that the host policy, the boot claim's and `/v1`'s attach, and usage read. The target is bound before it is published, so a taken port is an answer, not a log line
- **test:** `integration_forge`: a node becomes a forge (a boot claim's attach is connected and read), keeps it, serves it again at the next start with its host policy, and stops being one; a configured target is not the API's to change. `serve::api::tests::forge_mode_is_set_by_the_admin`
- **feat:** Forge mode on a stormcos node (#206, for stormcos#90's bastion): `adopt-ublk` serves the shared NVMe/TCP target when its `--config` has an `[nvmeof]` section (`listen_addr`, `nqn`, and the #210 host policy: `allowed_hosts`, `allow_any_host`, `require_dhchap`, `boothost_host_nqn`), so a boothost claim answers with something to attach and exports work, from the engine that owns the node's slab. Without the section nothing changes (stormcos's baked config has none: no :4420). The slab's drive is never published raw (`export_drives` is ignored there). The daemon's start-up of the target (store, host policy, restore hosts, exports and NSIDs, run) is one function both use
- **test:** `cli::forge_mode_tests`: no `[nvmeof]`, no target; with one, a boot claim's attach is connected with the engine's NVMe/TCP initiator as the boot host's NQN and reads the release's bytes
- **fix:** The node's API and volumes stalled during a flow-over (#269, P0; 11.78 on the Dell, 7528 extents from forge onto a spinning sda: template clones and `GET /api/v1/volumes` timed out at 60 s, so every claim and VM failed until the flow-over finished). Each move read the appliance's slot, wrote the local disk and read it back holding the extent map and registry write locks. The flow-over now copies with only the slot's fence held (`PlacementEngine::migrate_leg_unlocked`): the registry is taken to allocate the destination (reserved against the collector), and the map and registry to publish, re-checking that the extent still names the source and carrying the slab's share count
- **perf:** The flow-over yields to foreground I/O (#269): when any volume was read or written since the last move, it waits as long as that move took (at most 250 ms) before the next. An idle node moves at full speed
- **test:** `a_flow_over_copy_holds_no_lock_the_node_needs`: a move parked inside its read of the appliance's slot leaves the map and the registry free, and a write and flush on another volume finish meanwhile
- **docs:** #268 (the Dell never installed to sda): no code change. Its stormbootx (0.4.0 on the iDRAC's virtual CD) handed no name down, so the name was an SMBIOS guess and #249 kept it off a drive carrying a slab. Owner's decision: put stormbootx v0.14.0 (which hands the name down) on the Dell instead of letting a guess install over a slab, which would reopen #249 on chassis that share a serial. With a firmware name, the existing rules install a release the disk does not hold (#261); re-checked under sh and busybox sh
- **fix:** A volume is never deleted while a ublk device serves it (#267, P0; pvetest1 11.73, stormcos_qa's turbomode test: a running container's executable changed under it and it died of SIGSEGV after 19–60 min). The kubelet pulls an image as a registry clone, attaches it over ublk and mounts it, and never binds it. The registry reaps a claimed clone after 900 s by deleting its export. The serving GC then saw no session on the export's portal (the node reads it over ublk), withdrew it, and deleted the ephemeral volume under the mounted filesystem: reads of its extents gave zeros, and its slots were reused by the PVCs being written. Now a ublk device, created or adopted, holds its volume (`volume::holds::ServeHolds`, shared by the volume manager and the ublk export manager), and `VolumeManager::delete_volume` refuses a held volume (`VolumeError::InUse`) on every path, not only the API's `DELETE`. The serving GC keeps a withdrawn ephemeral row whose volume is in use and deletes the volume once the device is detached; `DELETE /api/v1/volumes/{id}` and `/serve/v1/volumes/{id}` answer 409 for a held volume
- **test:** `integration_serve_in_use` (a held volume is not deleted; an ephemeral volume in use outlives its withdrawn export, data intact, and is deleted after release), `ublk_export::a_served_volume_is_held_until_its_device_goes`, `volume::holds`; `ci-ublk-qd-verify.sh` runs the chain against a real kernel (ublk attach, ephemeral export withdrawn, volume kept with its data, DELETE 409, deleted after detach)
- **feat:** `GET /api/v1/health` reports `flow_over_remaining` (#260, for stormcentral#301): the extents of this node's volumes still on a remote slab while the flow-over moves them onto the local disk, 0 once it has finished, left out on an engine running no flow-over. The flow-over keeps the count in an atomic as it looks at each extent, so the open probe neither waits on the extent map nor leaves the field out for being busy (absent would read as settled mid-move). An abandoned flow-over leaves it above 0
- **test:** `the_flow_over_counts_down_what_is_left_on_the_appliance`: from every extent left to 0, one fewer per extent moved
- **perf:** ublk devices serve every request at once (#264). The queue worker `block_on`'d each request before taking the next, so every ublk volume (on stormcos, everything a node runs on) was served at queue depth one whatever it advertised (128), and a FLUSH — a drive-cache flush, tens of milliseconds on a spinning disk — stalled every read and write on the volume behind it. Requests now run as tasks on the runtime and are committed by the queue thread as they finish (an eventfd armed in the queue's ring), each tag's buffer moving with its request. A stand-down waits (bounded, 5 s) for requests still running before the thread exits. `STORMBLOCK_UBLK_SERIAL=1` restores the old behaviour, for measuring only
- **fix:** `Slab::sync` is a group commit (#264): one at a time per slab, each covering every caller that asked before it began, so concurrent FLUSHes cost one round of device flushes. Unserialised, a FLUSH on one volume could find the slab's confirmed slots already taken by another volume's sync that had not yet written their entries, and be acknowledged before them (the #171 rule)
- **test:** `ci-ublk-qd-verify.sh`: the engine as root in a QEMU guest on dev, a ublk volume on a disk behind dm-delay (8 ms per read, write and flush, a 7200 rpm stand-in), served serially and at once: 16 parallel readers, reads while another process writes and fsyncs, and a concurrent-write round trip
- **docs:** #264: a busybox pod start makes no stormblock clone or attach (rustkube-node's `sandbox` step is stormpump `SandboxAcquire` + CNI ADD; the root is the boot-mounted golden), so the issue's per-pod clone/attach/journal syncs are not on that path; what is stormblock's is the ublk serving above

### 2026-10-02
- **fix:** Install = wipe; the same release = recovery (#261 reopened; owner, 2026-10-02: "an update is done from a running system, not a half-ass install"). The boot-time path that kept an old data slab under a new release is gone: it is what broke 11.68 (stormcos#236, the kept data slabs lacked `kubelet-data` and the mount chain stopped). A boot running from its claimed image asks `slab holds` of the local drive with this node's data slab, with or without a boot intent: another release (or a bootable disk the probe ruled an install) wipes the whole disk, system and data slab, with `--local-disk-force` (`INSTALL:` on the console); the same release, or the same release cut short (#258/#259), keeps it (`RECOVERY:`); cannot say leaves every local drive alone and runs from the appliance (`LEFT ALONE:`), so a doubt neither destroys data nor merges releases. A release change on a running node is stormupdate's (stormupdate#1)
- **test:** `tests/initramfs-boot-hook.sh`: another release is wiped with and without an intent; the same release and the same release cut short are kept; cannot say leaves the drive, even under `force`; the probe's install over a disk is forced with an intent too
- **fix:** An upgrade to a new release without boot intents booted the old slab (#261, P0; C2NR0Q2 claimed 11.65 and came up on 11.56). The probe rejected the 11.56 disk because it lacked a volume that 11.65's command line mounts. The claimed image then booted, and #258's no-intent rule kept every disk with a data slab, so the survey updated nothing that mattered and the old system and data came back. Now, before keeping such a disk, `/init` asks `slab holds <disk> <claimed>`. Exit 1 (another release) is an upgrade (`UPGRADE: … holds another release`), and a fresh slab is laid over that disk as before #258. The same release (0), the same release cut short (3, the #258 power cut) and cannot say (2) keep it. A guessed name still installs nothing (#249)
- **test:** `tests/initramfs-boot-hook.sh`: an unbootable disk of another release is forced (with the node's layout and with a lone data slab); the same release and the same release cut short are kept; a guessed name with another release is left alone
- **fix:** Finishing a cut-short flow-over claimed `boothost/<SMBIOS serial>`, not the machine's name (#259, P0; server3 on 11.64: the X9 blades share one serial, whose image is server1's old 11.50 one). That clone did not carry the slab the records needed, so every mapping on it was dropped, and PID 1 died of SIGSEGV. Now `/init` exports the name it resolved (`STORMBLOCK_BOOT_TAG`), and on `slab holds` exit 3 it hands `boot-local` the clone it just claimed and compared (`STORMBLOCK_RESUME_SOURCE`), so there is no second claim. The engine's own fallback reads stormbootx's `StormBootTag` EFI variable before SMBIOS. When the records still place extents with no leg on any slab `boot-local` has, it **refuses to boot** and names the volumes and slabs, instead of dropping the mappings
- **test:** `the_resume_names_the_machine_as_the_firmware_did` (env, then EFI variable, then SMBIOS); the #258 test now first resumes from another machine's image and must be refused; `tests/initramfs-boot-hook.sh` checks what boot-local is handed on exit 3 and that the claimed name is exported
- **fix:** A power cut during an install's flow-over re-installed the node and lost its data half (#258, P0; 11.63 on server3: 0 of 300 objects). There were three causes. (1) A golden the flow-over had not reached had no leg on the local system slab, so the local disk's record left it out, and after the cut the initramfs probe found the disk "missing N mounted volume(s)". The local system slab now records every volume with a leg on a flow source from the moment the sources are quarantined (`VolumeManager::record_flow_over`, persisted at once). (2) `slab holds` answered such a disk "not held", which is an install. It now exits **3**: the same release, unfinished. `/init` boots the disk, and the engine finishes the flow-over from a fresh clone (#171). This reverses #239's "unfinished = install again": since b189b3e nothing the node writes stays on the clone. (3) #236's no-intent stopgap forced over whatever disk a claimed boot met. Without a ticket it now forces only over a disk the probe ruled an install over, or when no local drive carries a data slab. Otherwise it says `NOT an install` and keeps the data half
- **test:** `cli::install_tests::a_power_cut_before_the_flow_over_moves_anything_keeps_the_disk_bootable`: after a cut before anything moved, the disk alone names every volume, `release_held` says `Unfinished`, and the resumed boot reads every volume as the image had it plus the data half's write. With `RECORD_FLOW_OFF_258=1` it fails as server3 did: the disk names only the data half. `tests/initramfs-boot-hook.sh` adds cases for exit 3, for keeping a data slab the probe could not boot, and for still forcing with `INSTALL_OVER`, with no data slab, or with a ticket
- **feat:** RAID sets on a shelf, with hot spares (#252, owner's choice B). `POST /api/v1/shelves` lays a shelf out as several drive-level RAID sets (default 2 × RAID-6) plus spares in the shelf's own pool. Each set is one slab in the general pool, in its own failure domain `shelf=<name>/set=<set>` (a new `set` rung), so volumes are allocated onto the sets and `mirror:2@set` spans two of them. A failed member (I/O error, a drive health report of `failed`/`missing`, or `POST /api/v1/arrays/{id}/members/{slot}/fail`) takes the smallest spare that fits, from its own pool and then the global one, and rebuilds onto it in the background under the stripe locks. Progress and a rate cap are on the array. `POST …/members/{slot}/replace`, `/api/v1/spares`, and `…/scrub` (verify and repair, with progress) round it out. `GET /api/v1/health` reports the worst set's state, and there are `stormblock_raid_*` gauges. `docs/raid-sets.md`; `docs/multi-drive.md` records the reversal
- **feat:** RAID arrays are reassembled from their drives (#168). Superblock v2 on every member: the slot table with each member's uuid, state and rebuild position, an `events` counter (the newest copy wins), the set's name and its spare pool. The daemon assembles every array its configured drives carry before it scans for slabs, adopts the slab on each, and leaves members and spares out of the slab scan and `--raid` (which used to format the array again on every start). A missing member is failed; more missing than the level tolerates is refused and the drives are left alone. A rebuild resumes where it stopped. `POST /api/v1/arrays/assemble` does the same for drives registered later and reports stale (replaced) members
- **feat:** An on-disk write-intent bitmap on every member (#168). A write's chunk bits are on disk before its data, and are cleared lazily after a flush and on a clean close. At assembly the dirty chunks are resynced: parity recomputed from the data, a mirror's other legs copied from the first
- **fix:** RAID-6 never computed or wrote Q: it was RAID-5 with an unused member and survived one failure, not two. Now P+Q, with recovery of any two lost strips (#168)
- **fix:** RAID-10 mirrored every member and reported pairs × the capacity; a write past one member's size failed. Now near-2: pairs mirror, units stripe across the pairs
- **fix:** RAID-5/6 partial-stripe writes took no lock, so two writers to one stripe lost a parity update. Writes are now done stripe by stripe under a stripe lock, read-modify-write when the members are there and reconstruct-write when one is missing
- **fix:** RAID reads went to a member still rebuilding and returned what was on the new drive (#175). A rebuilding member is read only below its rebuild watermark
- **fix:** A RAID-5/6 member whose I/O failed was never failed, and a RAID-1 read error did not try the other leg. Every level now fails the member and continues degraded, records it in the survivors' superblocks before acknowledging, and refuses to fail a member whose loss would lose data
- **fix:** `POST /api/v1/arrays` answers 409 for a drive that is a member or spare here, holds a registered slab, or carries the superblock of an array not held (`force` overwrites the last only) (#215). The same check covers replace, spares and a RAID-1 add. `DELETE /api/v1/drives/{id}` refuses a member or spare. Deleting an array wipes its superblocks
- **fix:** Two RAID arrays of one level shared the failure domain `drive=RAID-6` (the serial was the level); an array's serial is now `raid-<uuid>`
- **fix:** `migrate_to_local` compared member states to `"Active"`/`"Rebuilding"` while their text is lower-case, so it never saw the rebuild finish
- **test:** `src/raid/tests.rs` (in-memory drives with injected faults: every level round-trips; RAID-6 survives every pair lost; degraded writes keep parity; concurrent writers to one stripe; write and read errors fail the member; the last copy is kept; replace and rebuild; writes during a rebuild; #175; assembly whole, with one missing, refused, a stale member, a dirty chunk resynced; the bitmap on disk; spares by pool; a rebuild resumed after assembly; scrub). `parity.rs`: GF tables, Q, every one- and two-strip loss. `tests/it/integration_raid_sets.rs`: a 14-drive shelf over HTTP, a drive reported failed, the spare rebuilt, volumes (one mirrored across sets) intact, a clean restart reassembles both sets and adopts the volumes
- **perf:** A RAID set's large write works its stripes in parallel, and a rebuild its batch's units, each under its own stripe lock (#252)
- **feat(example):** `raid_set_rate` — an 11-member RAID-6 on O_DIRECT files: sequential and 4 KiB random write, read healthy and with two members lost, the rebuild of one member onto a spare, checked by reading with two others lost
- **docs:** #252 work plan — shelf/row RAID answer to the owner (how per-volume parity handles a failure and what it costs at row width); recommendation moved to drive-level RAID sets; waiting on the owner
- **docs:** Refreshed from the code since 2026-09-28 (#228, #236, #237, #239, #249, #250, #251). README: a table of every kernel command-line parameter `/init` reads (with defaults) and its bounded waits; `slab holds` in the subcommands; the initramfs's files (`boot.d`, `build-date`, `install.json`, `no-intent`, the stormbootx EFI variables); "Not built, or not wired" adds #240, #232, #228/#233/#248, #231, #215, #218, #205; source sizes. The cross-component corrections of stormcos#65 (#242): `compose-release.py` is stormcos's, the component registry is stormcentral's database, the PVC blanks are cut by stormcos's build (sbregistry names and surveys them), and the console reads `placement`. CLAUDE.md current state and the deck's status slide follow

### 2026-10-01
- **fix:** The initramfs steps the clock from NTP before anything checks a certificate, and writes the RTC (#251, stormcos#213). The X9 blades have no RTC battery: after a power cut the kernel started in 2000, and stormcert and fastetcd start next to `timesync`. After the network, `/init` runs one `busybox ntpd -n -q` under `timeout` (3 s, `STORM_NTP_WAIT`), first to the lease's option-42 servers, then to `162.159.200.1` and `216.239.35.0` (addresses only, no DNS). On a step it runs `hwclock -w -u` and prints `clock stepped by +N s from <server>`. Otherwise a clock before the image's build date (`/etc/stormblock/build-date`, `SOURCE_DATE_EPOCH` or the build's clock) is set to that date, with a loud warning. It never blocks the boot. `rd.stormblock.ntp=off` skips the NTP step
- **test:** `tests/initramfs-clock.sh` (stubbed ntpd/date/hwclock: lease first, fixed fallback, floor, ahead, no network, link-local, off, no RTC, the bound). `ci-clock-verify.sh` runs the block as PID 1 in QEMU with the RTC at 2000 and real busybox ntpd
- **fix:** `build-stormblock-initramfs.sh` given a relative output path wrote only the microcode archive there; the main archive went into the staging tree and was deleted with it
- **fix:** The initramfs brings up the Mellanox ConnectX-3 port (#250, P0). On the X9 blades only the Intel port existed in Linux, though stormbootx had just DHCP'd over the Mellanox. `mlx4_core` matched the PCI ID, but `mlx4_en` matches only `auxiliary:mlx4_core.eth`, which `mlx4_core` creates at the end of a seconds-long probe, after the modalias walk had stopped. Now a table of core → network half (`mlx4_core:mlx4_en`) is loaded by name after discovery. Before the uplink is chosen, `/init` waits up to 15 s (`STORM_NETDEV_WAIT`) for every bound network-class PCI function to have a netdev, re-walking auxiliary modaliases each second, and names any that never do
- **test:** `tests/initramfs-netdev.sh` (the half loaded by name, already loaded, refused, a late auxiliary device, non-NIC functions not waited for); `tests/initramfs-nic-selection.sh` pins the order of two ports at equal speed
- **fix:** The initramfs claims as the machine the firmware claimed as, not as its SMBIOS serial (#249, P0). On an X9 MicroCloud blade stormbootx claimed `boothost/server8` (DHCP + reverse DNS), then `/init` claimed `boothost/<the chassis serial all eight blades share>` — server1's old synonym, 11.50 — and laid the local disk from it with force. `/init` now reads the name and host NQN stormbootx hands down in two volatile EFI variables (`StormBootTag`, `StormBootHostNqn`, vendor GUID `ab361f54-0166-44a4-a088-1ac22e98ab76`; efivarfs is mounted if nothing has), ahead of `rd.stormblock.tag=` and SMBIOS; a cmdline tag or SMBIOS serial that differs is reported and the firmware's name used. A name guessed from SMBIOS still boots, but installs over no disk: the probe boots the local disk instead of an install, and the survey takes only a blank drive (no #236 force, no ticket force). `rd.stormblock.trust-smbios=1` lifts that. The stormbootx side is stormbootx's issue
- **test:** `tests/initramfs-boot-hook.sh`: boot identity (firmware variable, NQN, cmdline disagreeing, no variable, a value that is not a name) and the guessed-name guards in the probe and the survey
- **fix:** `stormblock slab holds` answers not held (exit 1) for an install that never finished: every golden is recorded, but the records still place extents on a slab that is not on the drive (the appliance clone a flow-over was moving from). The next boot installs again instead of booting a half-installed disk, as server1 did on 11.56 (#239, the owner's ask)
- **fix:** A write made during an install boot survives the boot being cut short (#239, reopened, P0). Until the flow-over reached it, a clone's own extent (the slot its UUID stamp copied: an ext4's superblock, bitmaps and the start of its inode table) sat on the appliance's per-boot clone and was written in place there. Copy-on-writes already landed on the local disk. A boot cut short resumes from a fresh, pristine clone, so the next boot read the local directory blocks against the image's inode table: `iget: checksum invalid` on the first free inodes (#155–#164 on 11.57's cadvisor, stormlb, vmimages, stormvm and stormimds; #1410 on 11.50's hubble-relay). Now the appliance's system slabs are quarantined as soon as the boot knows a flow-over is coming (`boot-local` after laying or resuming, `adopt-ublk` before serving), and a write to an extent on a quarantined slab goes through copy-on-write onto a slab that stays (in place only if there is no room anywhere else). Durability rule 11
- **test:** `cli::install_tests::a_write_during_the_install_boot_survives_a_flow_over_cut_short`: an image with an e2fsprogs service golden, boot 1 writes its clone's own first extent and a shared one, then boot 2 resumes from a fresh claim; both writes must be there (`RELOCATE_OFF_239=1` shows the loss)
- **test:** `cli::install_tests::a_real_release_installs_byte_for_byte` (ignored; `AUDIT_239_IMAGE=` a copy of a published image): the install with the real image, fresh and over a used disk, a successor that reopens claim and disk from their records, 64 writers on every clone's first extent during the flow-over. Passed on dev with 11.50 (128 volumes, 5146 extents)
- **feat(example):** `slab_audit` reads `http://…/image.img` by HTTP Range GETs (nothing on the server changes) and streams the clone/golden diff; `extract SLAB DIR [MAX]`

### 2026-09-30
- **docs:** #239 verified on dev (847/847) and staged as golden-stormblock-296e38521d4c. Size ruled out for cni-bin. Follow-ups: #240 (parity and StormFS paths not fenced), #241 (re-seed a derived volume, owner's question)
- **fix:** A fresh install no longer corrupts the volumes the system half's flow-over moves while they are in use (#239, P0). The flow-over moved a slot, then freed and discarded the source. An I/O that had looked up the old slot and not yet used it lost its write, or read zeros. A copy-on-write copied those zeros into the clone. On 11.56 that was `cni-bin`'s root directory while Cilium's install-cni-binaries filled it (`No space for directory leaf checksum`), so Cilium never started. Now a slot fence (`volume/fence.rs`) covers every read, write, copy-on-write, discard and resync: the I/O holds the slots it found shared, and a move holds its slot exclusive. The flow-over, the data seed and drain wait for the fence before taking the map and registry. Whole-run moves (rebalance, evacuation) only try it and get `Busy`
- **fix:** Every extent move reads its copy back and refuses one that differs from what it read, before any map names it (#239)
- **fix:** The background flow-over quarantines the slabs it empties, so a copy-on-write made while it runs lands on the local disk. Before, it could land on the appliance behind the move and be left there. If the flow-over gives up, the quarantine is lifted (#239)
- **test:** `cli::install_tests` (#239): an I/O held inside the device while the flow-over moves its slot (without the fence: zeros); the flow-over under concurrent writers and readers of a live clone; an install of an image with an e2fsprogs blank in its data slab, every volume's sha256 compared after the seed, a fresh open and from the disk alone. `boot-local`'s flow-over is `take_local_disk`, and the background loop is `flow_system_half`, so tests drive them
- **feat:** The initramfs writes its boot messages to every `console=` on the kernel line, not only `/dev/console` (the last one). With `console=tty0 console=ttyS0,115200n8` the screen now shows the install, the flow-over and a FATAL too; serial is unchanged. `/init` and the engine it starts write through a fifo to a `tee` onto each console that exists and opens; the reader ignores HUP/INT/QUIT/TERM/PIPE and reruns `tee` if it is killed, so the engine never meets a broken pipe. stdout goes back to `/dev/console` before `switch_root`. The emergency shell also starts on every other console; which one `/dev/console` is comes from `/sys/class/tty/console/active`. A serial port with no UART (sysfs `type` 0) is skipped. `tests/initramfs-console.sh`; `ci-console-verify.sh` runs it as PID 1 on dev's kernel in QEMU (#237)
- **fix:** An install boot lays a fresh slab without a boot intent (#236, stopgap until forge serves intents, #235). The initramfs's local-slab probe no longer boots a local disk on sight when a boothost is known: it claims the machine's image and boots the disk only if it already holds that release (`stormblock slab holds`, new: every golden by volume id); a release the disk does not hold is an install. A boot that runs from an image claimed from an appliance stating no intent (`/run/stormblock/no-intent`, written by `boot-claim`) takes its local disk with force — a new data slab, never the old data half — and says on the console that the old slab was discarded. `assimilate=off` still means no; with intents served, the intent decides.

### 2026-09-29
- **docs:** #148 closed: the boot-intent route (`GET`/`PUT …/boothost/<tag>/intent`, `POST …/installed`) shipped in v20.0.0; re-verified on dev. `installed` from the local boot is #220
- **feat:** A volume carries its logical block size, 512 or 4096 (default), and every transport presents it: ublk (512e — physical 4096), NVMe-oF Identify Namespace, iSCSI READ CAPACITY. `compose/disk` presents the disk at its `lba`; `POST /api/v1/volumes` takes `lba`; clones and snapshots inherit it; every volume response reports `lba`. Firmware reads boot media at 512: a 4096-byte ESP was `NOT_FOUND` to server1's AMI Aptio 4 and unbootable to OVMF on pve (#228)
- **feat:** Volume metadata V9 records the block size. A payload whose volumes are all 4096 is still written as V8, so every slab and `volumes.dat` without a 512 volume — every release slab — stays readable by an older engine (#228)
- **test:** `ci-boot512-verify.sh` (unprivileged, dev): a 512 boot disk (512-sector ESP with stormuefi, boot pallet with the host kernel) and its clone; the Linux kernel over NVMe/TCP sees 512 (a plain volume 4096), both partitions, and mounts the ESP; OVMF boots the clone as a virtio disk with no block-size override and stormuefi starts the kernel with the pallet's command line (#228)
- **docs:** composed-disks.md and README: block size per volume, what firmware reads (#228)

## [v20.0.0] — 2026-09-28

Major: `cluster` is opt-in (#209), and the shared NVMe/TCP subsystem admits no host by default (#210). Forge rollout settings and rollback: #148.

### 2026-09-28
- **docs:** Refreshed from the code since 2026-09-27 (#199, #200, #148, #209, #210). README: the default features (`cluster` opt-in), the build and test commands (nextest, `tests/it`, `tests-runtime`, the `dist` profile, the `ci-*.sh` scenarios), RouterOS marked not shipping (owner), `STORMBLOCK_DHCHAP_SECRET`, per-host NVMe subsystems in the diagram, the TLS backend (ring only), the gaps #212/#213/#217, and the source layout and sizes. That the golden build still uses `--release` rather than `dist` is stormcos#169. auth.md and README say when an install is reported (after `local-boot` lays the disk, before any boot from it — #220). CLAUDE.md: current state, features, RouterOS, TLS, architecture (`cli.rs`, `nvme_hosts.rs`, `auth.rs`, test layout). The deck and `contract/README.md` follow (#223)
- **BREAKING (security, #210):** NVMe/TCP serves a volume to the host an attach names. Every door that serves over NVMe/TCP (`/api/v1/volumes/{id}/attach`, `/v1` attach, `POST /api/v1/exports`, a non-boot claim) takes `host_nqn`: the volume goes into `<nqn>:host:<id>`, a subsystem whose only allowed host is that NQN. A host that is not allowed gets Connect Invalid Host; discovery lists only what the asking host may connect to. The shared subsystem admits no host unless `[nvmeof] allow_any_host = true` (or `allowed_hosts`), so an attach without `host_nqn` on such a node is refused (400). Before this, anything that reached `:4420` saw every golden, every release and every boot clone, read-write — pve saw 71 namespaces on forge
- **feat:** DH-HMAC-CHAP in-band authentication (NULL DH group, SHA-256/384/512) on the target and in the engine's own initiator. `"dhchap": true` on an attach (or `[nvmeof] require_dhchap`) gives the host a secret, returned as `dhchap_secret` in `nvme connect --dhchap-secret` form; every queue must then authenticate before anything else runs (#210)
- **fix:** `require_dhchap` does not apply to boot hosts: a claim is unauthenticated and firmware cannot be handed a secret, so a boot subsystem is bound by NQN only (a secret there would stop every machine booting) (#210)
- **feat:** A boot claim's clone is served from `<nqn>:host:<name>` to that machine's NQNs alone — `nqn.2026-09.lo.storm:host-<name>` (what stormbootx presents), its aliases and the tag it claimed as — with no firmware change; `[nvmeof] boothost_host_nqn` is the template. The next boot's clone replaces the released one there (#210)
- **fix:** A sealed golden is never served on the shared subsystem, even on an open node, and is always a write-protected namespace (NSATTR bit 0; writes answer Namespace is Write Protected). `mode: "ro"` attaches are write-protected namespaces too. Restored exports and attach records of goldens are no longer put on the shared subsystem (#210)
- **fix:** "duplicate IDs in subsystem": a subsystem never serves one volume at two NSIDs, and `/v1`/`/api/v1` attach records are put back on the shared subsystem at startup. They were persisted and never restored, so a recorded NSID could later be handed to another volume, and the first volume's consumer read that one (#210)
- **fix:** Dropping an export no longer removes the shared subsystem's NSID when that NSID is some other volume (a `/serve/v1` export is NSID 1 of its own subsystem) (#210)
- **fix:** `image build`'s golden reader exports the golden to itself (`host_nqn`, `dhchap`) and reads `nqn`/`port`, which the export reply now carries; it did not before, so that path could not have worked (#210)
- **feat:** `GET /api/v1/volumes/{id}/attach` lists the host subsystems serving a volume; `DELETE …/attach?host_nqn=` withdraws it from one host; a volume served to a host is busy for delete. Host subsystems, hosts, secrets and NSIDs persist in `<data_dir>/nvme_hosts.json` (0600) and are restored before anything is served (#210)
- **chore:** `.gitignore`'s `target` rule no longer hides `src/target/` (a new file there was silently left out of a commit)
- **docs:** `docs/nvme-access.md`; README config, ports, exports and files; auth.md points at it (#210)
- **test:** `ci-nvme-hosts-verify.sh`: the Linux kernel as initiator without root — dev's own kernel in QEMU with nvme-cli and the nvme-tcp/nvme-auth modules runs `nvme discover`/`nvme connect` (with and without `--dhchap-secret`) against an engine on dev; 13 checks (#210)
- **test:** The 25 in-process integration-test files are one test binary, `tests/it` (each file a module), instead of 25 binaries that each linked the whole engine. Run with cargo-nextest for per-test processes (#209)
- **test:** Runtime tests move to the `tests-runtime/` workspace crate, outside the routine check: `integration_boot_local`, `integration_flowover_resume`, `integration_image`, `integration_slab_volumes`, `integration_engine_e2e`, `iscsi_blockdev`, `external_iscsi` and `ublk_resize`. They drive the built binary through `STORMBLOCK_BIN`, kernel devices or privileges
- **refactor:** `src/main.rs` is a wrapper around `stormblock::cli::run`. The command line moved into the library, so it is compiled and tested once
- **docs:** The routine check is `cargo nextest run` (the crate has no doc tests). The RouterOS check is dropped (nothing ships for RouterOS)
- **build:** Build settings for everyday work (#209). `dev`/`test` keep line tables but not full debug info, and dependencies carry none. `release` is thin LTO across 16 codegen units. Fat LTO with one codegen unit moves to a `dist` profile that only golden builds use. The routine check is `cargo test`
- **build:** One TLS crypto backend, ring. rustls's defaults and hyper-rustls's `aws-lc-rs` feature were compiling aws-lc-sys, a large cmake C build
- **BREAKING:** `cluster` (openraft) is no longer a default feature; build with `--features cluster` for it. The engine is standalone-first and no stormcos node enables Raft. The feature pulled openraft, chrono, rust_decimal, borsh and thiserror 1.x into every build
- **build:** socket2 0.6, the version tokio already uses
<!-- New unreleased changes go here -->

### 2026-09-27 (#148)
- **feat:** boot intent beside `boothost/<name>` (stormbootx#11):
  `GET /api/v1/synonyms/boothost/<name>/intent` (open, like the claim; name or
  alias, a MAC's 12 hex digits included; 404 for a machine nobody knows) and
  `PUT …/intent {"intent": "install"|"local"|"auto"}` (admin token when one is
  configured). Kept on the host record, so a rename carries it; shown in
  `/api/v1/boothost`.
- **feat:** `install` is one-shot. A claim under it answers `intent: install`
  and records its boot clone; `boot-claim` writes `/run/stormblock/install.json`,
  the initramfs survey then takes the local disk with force (unless
  `rd.stormblock.assimilate=off`), `boot-local` carries it in the handover
  record, and the adopting engine, after the flow-over and local boot succeed,
  posts `POST …/boothost/<name>/installed {"volume"}` (open) — which sets the
  intent to `local` only for the clone claimed under the install.

## [v19.4.0] — 2026-09-27

### 2026-09-27 (#200)
- **feat:** universal boot. A claim of `boothost/default` carries the machine's
  first NIC MAC (`?mac=` or body `{"mac": …}`) and gets a copy-on-write clone
  of the default release for that machine alone: the MAC resolves to the host
  it is an alias of, or to the provisional host `mac-<12 hex>` (made on the
  first claim, MAC as its alias), which is pinned to the default and gets its
  own sealed `hostgolden/mac-<hex>`. Same MAC, same golden; naming is the #199
  rename, and the golden is kept. Response `host` gains `provisional`, `mac`,
  `new`.
- **fix:** a claim of `boothost/default` without a MAC (or with one that is
  not a unicast MAC) is a 400. It used to be tag `default`: one boot clone
  for every machine, each claim releasing the clone the previous machine was
  running on.
- **feat:** `GET /api/v1/boothost?unnamed=1` lists the machines that booted
  the default and are still called `mac-<hex>`; every host reports
  `provisional`.

### 2026-09-27 (#199)
- **feat:** boot hosts are known by their DNS name, with their SMBIOS serial
  and MACs as aliases. A claim of `boothost/<alias>` is a claim of the host it
  belongs to, so agents claiming by serial keep booting the same image; the
  response carries `host {name, claimed_as, aliases}`. Resolve, re-point and
  rollback in the `boothost`/`hostgolden` namespaces accept an alias too.
  - `/api/v1/boothost`: `GET` (every host: name, aliases, former names,
    assignment, host golden), `GET /{name|alias}`, `PUT /{name} {aliases}`,
    `POST /{name}/rename {to, keep_alias?}`. Token required, like everything
    but the claim.
  - A rename moves `boothost/<old>` and `hostgolden/<old>` with their versions
    and history, keeps the old name as an alias (unless `keep_alias: false`),
    and remembers it, so boot clones and host goldens made under it are still
    released and collected (#127).
  - Two hosts never share an alias or a name: setting one, renaming onto one,
    or creating `boothost/<x>` where `x` is another host's alias is a 409 naming
    both. Nothing becomes an alias by itself (MicroCloud nodes share a chassis
    serial). Matching is case-insensitive, and a MAC matches in any spelling.
  - Hosts are stored in `synonyms.json` (`hosts`); a file without it still
    loads.

### 2026-09-27 (docs checked against the code)
- **docs:** README, `docs/` and CLAUDE.md checked against the code for
  everything since 2026-09-18 (config, CLI, env, routes, auth, ports,
  metrics, shipping, design docs).
  - README: `pallet` has 22 actions; `golden --whiteouts/--fsck` are on by
    default and take a value; the host NQN on a flow-over resume; the route
    table lists every mounted surface (volumes, `/v1`, `/serve/v1`,
    discovery, cluster, `/raft`, `/apis` discovery, `/ui`), and placement is a
    field, not a route; the probes are open besides the boot claim; the token
    file falls back to `/etc/stormblock` only if that directory exists; the
    metrics list; what ships outside stormcos (`systemd/`, `deploy/`,
    `scripts/`, the stale Dockerfiles).
  - `docs/durability.md`: rules 8 (handover order) and 9 (flow-over resume)
    back in the list, with their tests; the on-metal result (#171).
  - `docs/multi-drive.md`: drive identity is #136 (not #140).
  - `docs/metadata-scale.md`: the pending set and the per-persist slab sync
    since #171.
  - `docs/images.md`: `STORMBLOCK_RESUME_SOURCE`. `docs/composed-disks.md`:
    the four compose routes. `docs/layering.md` and a comment in
    `src/fs/template.rs`: no clone is parked in advance (#137).
    `docs/presentation.md`: the on-metal result; the golden-release
    decision (#194). `docs/auth.md`: token-file fallback.
  - `docs/pallets.md`: the container design is tracked by #59 (closes #178).
  - CLAUDE.md: #171 closed on metal; #172 is the flow-over check; #194.
- **chore:** `tmp/` ignored; a committed `.terragrunt-cache` untracked.
- Filed: #196 (stale Dockerfiles), #197 (`STORMBLOCKMK_*` names in messages
  nothing reads; `stormblock_allocated_bytes` never set).

### 2026-09-27 (docs refresh)
- **docs:** refreshed from the code for everything since the #131 rewrite
  (v19.1.3 → v19.3.0).
  - README:
    - `adopt-ublk` stands the initramfs engine down and waits for it to exit
      before reading the slabs;
    - the new `STORMBLOCK_BOOTHOST`, `STORMBLOCK_BOOT_TAG` and
      `STORMBLOCK_RESUME_SOURCE`;
    - a flow-over cut short resuming from a fresh clone;
    - the per-export portal cap (128, #188);
    - the ublk unit's short stop timeout (#187);
    - known gaps (#96, #98, #175);
    - `docs/durability.md` in the docs table;
    - current sizes (93k/14.5k lines, ~880 tests, the `test/` crate).
  - `docs/images.md` §2b: a flow-over cut short.
  - `docs/presentation.md`: v19.3.0, #171's status, the power-cut and test
    container proofs.
  - CLAUDE.md: the known-red tests (#134, #173), how to run the test
    container, the new modules (`crashdev`, `handover::take_over`,
    `open_slabs_resuming`), current state.

## [v19.3.0] — 2026-09-27

### 2026-09-27 (test container)
- **feat(test):** stormblock's test container under stormcentral's test
  standard (#139): `test/` (crate `stormblock-test`, a workspace member),
  `test/build.sh`, `test/Containerfile` (`FROM scratch`, 30 MB) and
  `test/stormblock-test.yaml`, with `short`, `medium` and `long` suites.
  - It runs the engine of the same commit in the pod, unprivileged, and
    checks data over NVMe/TCP with the engine's own initiator.
  - It found the `adopt_slabs` restart loss fixed in 31bf732 (#171).
  - See README, "The test container".
- **fix(nvmeof):** concurrent attaches could share one namespace. Attaching
  a volume over NVMe/TCP picked the lowest free NSID and added the namespace
  in two steps, with nothing held between them. Two attaches at once got the
  same NSID; the second replaced the first, so both volumes' attach URIs named
  one namespace and each read the other's writes. The long suite found it: 29
  of ~50,000 volume cycles read a sibling's data, and one write failed with
  NVMe status 0x16. `NvmeofTarget::add_namespace_next` now picks and inserts
  under one lock (the export path too), and `ensure_nvme_namespace` holds the
  `/v1` state lock from check to record. NSID *reuse* after a detach is still
  #96.

## [v19.2.2] — 2026-09-27

### 2026-09-27 (flow-over cut short)
- **fix(boot-local):** a power cut in the middle of a flow-over no longer
  bricks the node (#171). The local records still named extents on the old
  appliance clone's slab. The next boot claimed a new clone, so that slab was
  "not attached": every unmoved extent was dropped (9087 on C2NR0Q2), the
  erofs root came up with holes, and the boot stopped at "Failed to mount
  root".
  - A fresh clone of the same sealed image carries the same slabs, by id,
    with the same bytes: a clone restamps the GPT, never the slabs.
  - `boot-local` now claims a clone when the local records name a slab that
    is not here. It attaches the missing slab for its data only; the clone's
    records are the image's and are never read. It then restores onto it.
  - The handover record names the clone and a flow-over into the local
    slabs, so the successor finishes the move.
  - The initramfs exports the appliance it found (`STORMBLOCK_BOOTHOST`), and
    the engine reads the machine's tag from SMBIOS (`STORMBLOCK_BOOT_TAG`
    overrides it).
  - Only `boot-local` does this: `must-gather` never claims, because a claim
    releases the machine's earlier clones.
- **test:** `tests/integration_flowover_resume.rs`: an image, a byte copy
  standing in for the next boot's clone, and a local slab half flowed over.
  `boot-local --check` drops nothing when given the clone
  (`STORMBLOCK_RESUME_SOURCE`), and without one it says the extents are
  missing.

## [v19.2.1] — 2026-09-26

### 2026-09-26 (handover order)
- **fix(adopt-ublk):** the successor reads the slabs only after the incumbent
  is gone (#171). `adopt-ublk` used to restore from the slabs first and stand
  the incumbent down after, so everything the incumbent allocated in between
  was missing from the successor's map. Its slots looked free and could be
  handed out again, and the incumbent's shutdown rewrote slot-table sectors
  from its own older copy. Nothing showed until a restore after a power cut.
  Now: SIGTERM, the devices quiesce, and the incumbent's process is waited
  for (a zombie counts as exited; SIGKILL after 30 s), then restore. ublk
  recovery holds the devices' I/O in the gap. `handover::take_over` pins the
  order, and `ublk::stand_down` now returns the pids it signalled.
  - Cost: a handover now waits for the incumbent to exit, which was measured
    before at up to ~15 s of boot.
  - If the successor then fails to restore, the devices stay held in recovery
    with no server: loud, and retryable.
- **test:** `tests/integration_handover_order.rs`. An incumbent allocates
  inside the window, flushes and exits; the successor maps the allocation and
  does not hand the slot out again. A second test shows the old order missing
  it.

### 2026-09-26 (adopting slabs)
- **fix(volume):** a daemon restart lost data that had been flushed (#171).
  `adopt_slabs`, which takes over the slabs on the drives at startup, mapped
  extents from the slabs' records alone. The records are rewritten only on
  persist, so everything allocated since the last one came back missing. It
  also adopted one drive at a time, which dropped a volume's legs on every
  drive after the first. It now reconciles the records with the slot tables
  the way `restore` does (same helper), and the daemon adopts every drive's
  slabs in one call. Found by the new medium test suite (#139): 4 MiB written
  and flushed, 2 MiB back after a restart. `boot-local` and `adopt-ublk` use
  `restore` and were not affected.

## [v19.2.0] — 2026-09-26

### 2026-09-26 (VM snapshots)
- **feat(v1):** `POST /v1/snapshots` and `POST /v1/group-snapshots` take engine
  volumes made through `/api/v1`, by id or name (#130, stormvm#28). Before,
  only `/v1` volumes were accepted, and every disk stormvm gives a VM got
  a 404. A group is one consistency point across its members, through the
  same fence as before: each member is a copy-on-write snapshot, sealed, and
  no GPT or filesystem identity is restamped. A restore is `POST /v1/volumes`
  with `source: {kind: snapshot}`.
- **fix(v1):** a snapshot is `ready` only where this node holds the data. A
  snapshot of a volume mastered on another node used to say `ready: true`
  with nothing copied. A group is ready only when every member is.

## [v19.1.4] — 2026-09-26

### 2026-09-26 (power cut)
- **fix(durability):** writes a consumer fsync'd could be lost on a hard power
  cut (#171; fastetcd's redb: "All roots are corrupted" after every power-off).
  - A slot's table entry was written before its data was durable. It is now
    published at the next flush, after the data.
  - A freed slot could be reused before its free was durable. It now waits.
  - A first write left the rest of its slot holding the previous tenant's
    bytes. It now fills the slot with zeros.
  - `restore` mapped a stale record's slot even after the slot was freed or
    reused. It now drops those mappings, and it raises share counts to the
    mappings it restored.
  - Persist now flushes the slabs before writing records.
  - Discard now leaves shared extents alone.
  - ublk WRITE_ZEROES was a discard that swallowed errors. It now writes zeros
    and reports EIO.
  - See `docs/durability.md`.
- **test:** `drive::crashdev::CrashDevice`, a device with a volatile write
  cache. `tests/integration_power_cut.rs` runs 300 randomized cuts, plus a
  stale record with several copy-on-write generations. Before the fix, 182 of
  the 300 lost acknowledged data.

## [v19.1.3] — 2026-09-26

### 2026-09-26 (boot claim)
- **fix(synonyms):** a boot claim (`POST /api/v1/synonyms/boothost/<tag>/claim`)
  now releases **every** earlier clone named `boothost-<tag>`, not only the
  first one `find_volume` met (#127). Forge had 60 of them. A claim used to
  release at most one, so with several already there, or with the one it
  found inside the double-claim grace, the rest stayed for good. Each earlier
  clone still passes the same guards: not claimed within the grace (this
  boot's), not named, not sealed, and a clone of something the tag has booted.
  Its export is dropped first. The first claim after this upgrade collects an
  existing pile. The response gains `released` and `kept`.

### 2026-09-26 (presentation)
- **docs:** `docs/presentation.md` is an 11-slide Marp deck of stormblock's
  purpose and functionality (#132). It covers the problem it solves, where it
  sits in stormcos (from stormcentral's relationships graph), how it works,
  what it does today, its interfaces, how it ships and runs, what is proven
  and by which test, what is planned, and the issues that matter. It is drawn
  from the README rewritten in #131. Render it with
  `npx @marp-team/marp-cli@4 docs/presentation.md -o out/presentation.html`.

## [v19.1.2] — 2026-09-26

### 2026-09-26 (docs from the code)
- **docs:** the README is rewritten from the code (#131). It covers:
  - where the engine runs (a stormcos node runs `adopt-ublk` under stormpump;
    the initramfs runs `boot-claim` / `boot-local`; appliances run the daemon);
  - PVCs on stormcos as the built-in driver, with CSI only for third-party
    drivers;
  - every daemon flag, environment variable and config key with its default;
  - ports, probes, metrics, the API surfaces and auth, the files it keeps,
    how it ships as a stormcos component, and a list of what earlier docs
    promised that the code does not do, with issues #159–#170.

  CLAUDE.md's build, platform, architecture and state sections are current,
  and building is `sc-build`, never root.
- **docs:** every file in `docs/` was checked against the code and
  corrected:
  - `pallets.md`: `copy_pallet` keeps boot state; sealed-attach refusal done;
    `/mirrors` and `/resync`.
  - `images.md`: `input`.
  - `composed-disks.md`: `allocated_bytes`; blank names.
  - `auth.md`: `/seal`; `/mk/v1` probes.
  - `boot-hooks.md`: `any` takes system-only drives.
  - `redundancy.md`: port 9090; `items`; V8; `topology_chain`.
  - `multi-drive.md`: the built-in PVC driver; design status.
  - `m0-baseline.md` and its generator, `protocol-overhead.md`, `layering.md`
    (what was built since), `contract/README.md`.
- **docs:** superseded design moved to `docs/history/`, each file with a note
  saying what is different now. That covers the v0.1 spec, the LinuxBoot
  proposal, the placement note and the August deck. The spec's accurate
  StormFS sections became `docs/stormfs-api.md`.
- **docs:** `docs/stormblock-ipxe-boot.md` is removed. It documented a
  `serve-boot` subcommand that never existed and a re-boot path that formats
  the disk (#162), and it contained lab credentials.
- **fix(cli):** `--help` for `must-gather` and `boot-claim` no longer shows
  another subcommand's first line. `ublk` and `boot-local` have their own help.
  The `migrate` stub names routes that exist.
- **docs(code):** `require_auth`'s doc comment says what v17 does (unset means
  required).

## [v19.1.1] — 2026-09-26

### Fixed
- `POST /api/v1/volumes/{id}/attach` with an explicit `nvme-tcp` on a node
  with no NVMe-oF target answers as it did before v19.1.0, instead of the 409
  v19.1.0 introduced there (`integration_synonyms` relies on it). Only `/v1`
  refuses an `nvme_tcp` it cannot give, which is what #149 asked for.

## [v19.1.0] — 2026-09-26

### 2026-09-26 (attach transport)
- **fix(v1):** `POST /v1/volumes/{id}/attach` takes an optional `transport`
  (`nvme_tcp` or `ublk`; `nvme-tcp` and `nvmeof` are accepted too; absent
  means the engine chooses) (#149). Since 2337c8a made ublk the default for a
  local attach, an orchestrator attaching on the master's behalf for a remote
  initiator got `ublk` for every request. That is how stormstorage exports
  each leg of a distributed volume to the RAID head, so assembly failed. With
  `nvme_tcp` the ublk offer is skipped and the NVMe-oF coordinates are
  returned. When there are none (no NVMe-oF target, or the volume is not
  backed here) the answer is a 409 that says which, and the refused
  attachment is not recorded. `ublk` insists, or 409. Additive: callers that
  send no transport are unchanged.
- **refactor(api):** `POST /api/v1/volumes/{id}/attach` parses `transport`
  with the same parser, and now also accepts the spelling `nvme_tcp`. Its
  answers are unchanged.

## [v19.0.0] — 2026-09-26

### Breaking
- `POST /api/v1/arrays` makes a **dedicated** array by default: volumes that
  are not pinned to it no longer allocate on its slab. Send
  `"dedicated": false` for the previous behaviour. `array_id` on a volume
  create now *pins* the volume to the array; before, it was only checked.

### 2026-09-26 (arrays)
- **feat(arrays):** an array created with `POST /api/v1/arrays` is *dedicated*
  by default (#150). Its slab is in the data role, carries its own metadata
  region, and takes allocations only for volumes pinned to it. No general
  placement, drain destination, rebalance, retier or chunk allocation lands
  there. The flag is bit 0 of the slab header's `flags` byte, so it survives
  restarts and adoption. `"dedicated": false` keeps the old general-pool
  behaviour.
- **feat(volumes):** `array_id` on `POST /api/v1/volumes` now pins the volume,
  so every extent is on the array's slab. Before this it was only checked,
  and the extents went anywhere of the volume's role. `placement.array_id` on
  `POST /v1/volumes` does the same and gives the volume a `/v1` identity for
  attach and fence. A pinned volume refuses a full array rather than
  spilling, takes no redundancy policy of its own, and passes its pin to its
  clones. Pins persist as the record's `array_id` and survive restore and
  adoption.
- **feat(arrays):** `GET /api/v1/arrays` and `GET /api/v1/arrays/{id}` name
  the array's slab (dedicated, role, total/free, self-describing) and the
  volumes on it.
- **fix(arrays):** `DELETE /api/v1/arrays/{id}` refused while *any* volume
  existed on the node, and when it did succeed it left the array's slab in
  the registry for the pool to keep using. It now refuses only for volumes
  on that array, and removes the slab with it.

## [v18.6.0] — 2026-09-25

### 2026-09-25 (xfs)
- **feat(fs):** XFS alongside ext4 (#147). `"fs": "xfs"` on a template,
  blank or claim formats with `mkfs-xfs` v0.2.0, the filesystem `mkfs.xfs`
  6.15 writes, from 300 MB. On a thin volume the log it zeroes becomes a
  discard: a 2 GiB XFS blank allocates 6 MiB. A seal checks the superblock
  (CRC, in-progress, needs-repair) and walks the whole tree with `fio-xfs`.
  Every clone and claim is restamped as `xfs_admin -U` does it (new
  `sb_uuid`, old UUID kept in `sb_meta_uuid`, `META_UUID` set, in every AG's
  superblock) and read back. `features`, `journal: false` and `seed` are
  refused for XFS. Volumes record `fs.kind: xfs`, and blanks adopted from a
  slab keep their kind.
- **feat(import):** an import finds the filesystems an image carries (XFS and
  ext2/3/4, the whole volume or each GPT partition), names the OS from
  `/etc/os-release` and walks each tree. `filesystems` appears on the import
  status. A recognised filesystem that does not read fails the import unless
  `"verify": false`.
- **feat(api):** `POST /api/v1/volumes/{id}/fsck` on an XFS volume walks it and
  reports; `repair=true` is refused for XFS.
- **test:** `ci-xfs-verify.sh` runs on dev. An engine-made XFS blank and two
  claims pass `xfs_repair -n`, `blkid` reports each UUID the engine recorded,
  and `xfs_db` shows each claim's metadata UUID is still the blank's. A Rocky
  9 cloud image imports through the served API and its XFS root passes
  `xfs_repair -n`. `examples/xfs_verify.rs`.
- **build:** `mkfs-xfs` and `fio-xfs` v0.2.0 (git tags); `Cargo.lock` gains
  only those two.

## [v18.5.0] — 2026-09-25

### 2026-09-25 (rebuild)
- **feat(rebuild):** a failed drive's volumes are rebuilt without anyone
  asking (#146). A drive health report of `degraded`, `failing`, `failed` or
  `missing` queues every redundant volume with a member on the drive. There is
  one queue for the node, most endangered first (by the new `margin`).
  `parallel` volumes rebuild at once and `extents_in_flight` extents of each at
  once, under one node-wide `max_bytes_per_sec` budget. The map is made durable
  every 4096 legs before the slots it replaced are freed. A volume hit again
  mid-rebuild is rebuilt once more. `failed` and `missing` drain the drive
  after the rebuild instead of alongside it.
  `GET/POST /api/v1/rebuilds`, `GET/DELETE /api/v1/rebuilds/{id}` and
  `PUT /api/v1/rebuilds/settings`; `[rebuild]` in the config.
  `placement.rebuild` reads `queued` or `running`. A manual resync of a volume
  the queue holds, or a drain of a drive whose rebuild is running, is refused
  (409).
- **feat(volume):** `margin` on a volume's health: how many more member
  losses its least protected extent or stripe can take.
- **fix(volume):** a resync published its rebuilt legs only at the end,
  after each extent's lock was released. A write in between reached the
  surviving legs and not the new one, which then served stale data. An
  extent only this volume maps is now published under its lock. Shared
  extents, which are never written in place, are published together at the
  end and redone under the lock if they stopped being shared.
- **fix(volume):** a failed drive ruled out its whole domain at the volume's
  rung, so a `mirror:2@shelf` or `raid5@shelf` volume could not be rebuilt
  after a drive failed: the other drives of that shelf were the only place
  the leg could go. New extents of such a volume could not be placed either.
  A failed slab now keeps out only its own drive, and a dead member holds no
  domain in its stripe. The multi-drive test only passed because a drain
  had moved the legs first.
- **fix(volume):** a resync freed the slots it replaced before the map
  naming their replacements was on disk. It now frees them after the map is
  persisted.
- **perf(volume):** a resync visits only the extents and stripes that need
  work, publishes each rebuilt leg into its own map instead of sweeping
  every map on the node (the sweep ran once per parity stripe), and can copy
  several extents at once.
- **feat(examples):** `rebuild_rate` measures rebuild throughput at several
  `parallel` and `extents_in_flight` settings, on O_DIRECT or the page cache.
- **docs:** `docs/redundancy.md` gains "Rebuilding after a failure"; the
  failure-domain rule for failed drives; `docs/multi-drive.md`'s drive-life
  table. Follow-ups filed: #159 (erasure coding k+m) and #160 (scrub, an
  owner decision).

## [v18.4.0] — 2026-09-25

### 2026-09-25 (metadata at scale)
- **perf(slab):** a slab finds its first free slot through a per-chunk free
  count (`drive/freemap.rs`) instead of scanning the bitmap from slot 0 on
  every allocation. It is still first-fit with the same answer. On 4 M slots,
  allocation now holds at ~27 µs a slot from empty to 90% full; before, it
  climbed from 25 to 168 µs (#145).
- **feat(examples):** `metadata_footprint` measures the resident bytes per
  free slot, per allocated slot and per GEM extent, and the allocation cost as
  a slab fills, then extrapolates to a 256 TB drive and a 41 PB node.
- **docs:** `docs/metadata-scale.md` covers allocation metadata at 40 PB a
  node (#145). Measured today: ~41 B a free slot and ~326 B a full one, which
  is ~80 GB for a full 256 TB drive at 1 MiB and ~313 GB per PB. It proposes
  a budget, per-class extent sizes, compact resident records, a paged and
  incrementally persisted extent index, and 64-bit indexes in one format
  change. The work is split into #155–#158 and stormcos#92.

## [v18.3.1] — 2026-09-25

### 2026-09-25 (multi-drive)
- **docs:** `docs/multi-drive.md`, the multi-drive design (#142). It covers
  implicit pools per role and tier, placement per extent, the failure-domain
  chain with stormdrive's shelf and bay, a drive's life (added, drained,
  failed), overcommit, and what the console shows. Each part says what exists
  and what is missing, and the work is split into #146, #151–#154,
  rustkube-node#71, stormblock-csi#21 and stormconsole#29, with three
  decisions for the owner.
- **fix(drain):** a drained leg keeps the volume's own spread rung. The drain
  kept legs apart only at `drive`, so a `mirror:2@shelf` leg moved off a failed
  drive could land in its sibling's shelf, and the volume still read healthy.
  A moved leg also no longer crosses the system/data boundary (#88): neither
  destination picker checked the slab's role.
- **test:** `tests/integration_multidrive.rs` runs four drives in two shelves
  over the API: spread, `mirror:2@shelf`, a refused `mirror:3@shelf`, a failed
  drive quarantined, drained and rebuilt around, and a drive added.

## [v18.3.0] — 2026-09-25

### 2026-09-25 (blanks)
- **fix(fstemplates):** a size-class blank can no longer be left in
  `awaiting_format` (#141). `POST /api/v1/fstemplates` runs its format and seal
  on a task of its own, so it finishes or rolls back even when the caller stops
  waiting. The 1 TiB class minted for a 600Gi claim was abandoned that way. A
  template records that the engine is formatting it (`formatting`, persisted
  and reported), and at startup the engine finishes any format a previous run
  left: it discards the raw volume to zeros, formats and seals, or rolls the
  template back on failure. Measured on dev, a 1 TiB blank formats and seals
  in 5–7 s on the served engine.
- **fix(volume):** a volume with no extents yet keeps its half across a
  restart. Both the data-directory restore and slab adoption made every such
  volume `System`. On a data-only node that made it unwritable ("no system
  slab"). On a node with both halves it placed an unwritten data volume, such
  as a fresh PVC, in the half an install replaces. Its role now comes from the
  slab whose metadata records it, else from a half the node actually has.
- **test:** `ci-template-resume.sh`, a 1 TiB blank on the served engine: the
  caller gives up, and the engine is killed mid-format and restarted.

## [v18.2.0] — 2026-09-25

### 2026-09-25 (block devices)
- **change(drive):** no file I/O for real storage (#140). The installed
  disk's slabs, the flow-over disk, local boot, the `slab`/`image lay-node`/
  `local-boot` CLIs, the slabs API, `image build` onto a device and its image
  sources all open a block device through `drive::open_path`: `O_DIRECT`, as the
  drive it is, never `FileDevice`. `FileDevice` is for tests and development.
  It warns when opened on a block device, and the node warns on every boot
  when a slab sits in a regular file. Slabs laid through `FileDevice` reopen
  O_DIRECT as they are, with nothing moved.
- **perf(drive):** the raw block device (`SasDevice`) is asynchronous. Its I/O
  runs on an io_uring on its own thread (eventfd-woken, many requests in
  flight, every buffer owned by its operation), or on `pread`/`pwrite` in the
  blocking pool where io_uring is unavailable (RouterOS). It used to hold a
  lock across `submit_and_wait` on the executor thread: queue depth one per
  drive, and a runtime worker blocked for every disk operation. Requests that
  are not whole logical blocks are read-modify-written by the device instead
  of refused.
- **fix(drive):** `DmaBuf::alloc(0)` asked the allocator for a zero-size
  layout, which is undefined behaviour.
- The drive-identity half of #140 (`drive=<serial>`, one disk one domain)
  shipped in v17.1.0 with #136.

## [v18.1.0] — 2026-09-25

### 2026-09-25 (volumes view)
- **feat(volumes):** every volume says what it is and whether something uses it
  (#138, #126). New fields: `kind`
  (`volume`/`golden`/`blank`/`media`/`snapshot`/`template`), `in_use` and
  `attachments` (ublk with its mount point, adopted boot devices, NVMe
  namespaces and per-volume subsystems, serve wiring, exports, iSCSI LUNs),
  and `consumer` (the owner, else the mount). They appear on the listing and
  on the single GET. The listing takes `?kind=` (with `image` and `all`),
  `?in_use=` and `?unowned=true`, the last documented since #115 and never
  implemented. With no filter the listing is unchanged.
- **fix(volumes):** a volume attached on the shared NVMe subsystem, and a boot
  device an adopting engine serves, now count as in use. Neither did before,
  so the delete guards and the template sweep could act on a volume a host was
  using.

## [v18.0.0] — 2026-09-25

### 2026-09-25 (claims)
- **BREAKING (fstemplates):** standby clones are retired (#137). A claim mints
  its clone now. `GET/POST /api/v1/fstemplates/standby` and
  `POST /api/v1/fstemplates/{id}/standby` are gone, a claim's response no
  longer carries `from_standby`, and nothing is minted after a seal or a
  clone. On startup a node deletes the clone each template recorded as
  standing. Only that one is deleted, because a claimed clone kept its
  `standby-…` name.
- **perf(fstemplates):** a mint writes the volume metadata once instead of
  twice (`create_snapshot_deferred`, `set_fs_info_deferred`). A clone of a
  sealed source is verified by reading back the superblock just stamped
  rather than by an fsck, since the sealed blank was checked at seal and
  cannot change. A full check still runs for an unsealed source, and on
  demand through `POST /api/v1/volumes/{id}/fsck`. Measured on dev over HTTP,
  a claim went from 345–768 ms to 173–246 ms median with no standby
  volumes, and in the library a mint is the snapshot (<1.3 ms) plus one flush.
- **test:** `examples/claim_timing.rs` (per step) and `ci-claim-timing.sh`
  (over HTTP: clone, claim, export) measure it.

## [v17.1.0] — 2026-09-25

### 2026-09-25 (placement)
- **feat(volumes):** `placement` on a volume (#136, #114). It lists each slab
  holding a leg, with its role, tier, domain, drive (serial, WWN, model,
  path), node, state (`ok`/`failed`/`quarantined`/`draining` with progress/
  `missing`), legs and bytes. It also groups them per drive, gives the leg
  totals and whether a rebuild is owed, and lists each drive-level RAID
  array's members with their state. It is always on
  `GET /api/v1/volumes/{id}`, and on the listing with `?placement=true`.
  `array_id` is filled when a volume is on one array.
- **feat(volumes):** the listing carries a `generation`, bumped on every
  metadata persist. `?since=N` or `If-None-Match` answers 304 when nothing has
  changed.
- **feat(drives):** drives know who they are. `FileDevice` and the SAS backend
  read serial, model and WWN from sysfs, and a partition resolves to its disk.
  `DeviceId` gains `wwn`, and `/api/v1/drives` and every slab
  (`/api/v1/slabs` → `drive`) report it.
- **fix(placement):** two slabs on one drive are one failure domain. A slab in
  a partition had the domain `drive=file+<offset>`, so two partitions of one
  spindle counted as two drives and a mirror's legs could share it. Domains
  and drive labels now key on the drive (`BlockDevice::drive_id`).

## [v17.0.1] — 2026-09-25

### 2026-09-25 (snapshots)
- **fix(v1):** a `/v1` snapshot, which is what a Kubernetes `VolumeSnapshot`
  becomes through stormblock-csi, is **sealed** at creation, and so is every
  member of a group snapshot (#111). It was an ordinary writable engine volume:
  anything that attached it read-write could change what the snapshot held.
  It is now a golden: immutable, carrying lineage to its source, and what a
  restore clones from. This answers #111. CSI snapshots map onto goldens and
  CoW clones and are not a separate story.

## [v17.0.0] — 2026-09-25

### 2026-09-25
- **BREAKING (auth):** the management API is **closed by default** (#107).
  `management.require_auth` unset now means required. The node mints a token
  into `management.token_file` (default `<data_dir>/api_token`), and with
  nowhere to keep one it closes with an in-memory token rather than falling
  open. `require_auth = false` is the one way to open a node. Every client that
  calls a node's API must present the token. Most outside clients send none
  today; issues are filed on each (see docs/auth.md).
- **feat(synonyms):** the boot claim is the one open write, and each machine
  boots from a sealed golden of its own (#107, owner decision 2026-09-25).
  `POST /api/v1/synonyms/boothost/<tag>/claim` needs no token and takes no
  options. It clones the tag's own `hostgolden/<tag>`, a sealed CoW clone of
  its assignment. A tag seen for the first time is pinned to
  `boothost/default`. Every boot is a fresh clone with the previous one
  released. A re-point makes a new host golden and collects the old one once
  nothing is cloned from it.
- **fix(cluster):** heartbeat, join and Raft RPCs present the cluster's shared
  token. They sent none, so a cluster whose nodes required a token could not
  talk to itself.
- **feat(auth):** the CLI reads a local engine's token
  (`$STORMBLOCK_TOKEN_FILE`, `/etc/stormblock/api_token`,
  `/var/lib/stormblock/api_token`) for `image build --engine
  http://127.0.0.1:…`, and never presents it to another host.
- **chore(ci):** the `ci-*.sh` scripts give their engines a token and present
  it. The benchmarks take `$STORMBLOCK_API_TOKEN`. The new `ci-auth-verify.sh`
  checks the served binary: closed by default, and the boot claim open.

## [v16.2.0] — 2026-09-24


### 2026-09-24
- **feat(image):** an installed disk boots on its own (#123). A flow-over
  leaves a boot area in front of the system slab. Once the goldens have moved,
  the adopting engine copies the attached image's ESP (stormuefi) and its
  `kind = boot` pallets into it. Local boot pallets form the same A/B ladder an
  upgrade uses: newest at priority 14, the previous one at 13, older ones
  removed. The ladder stays one below an attached image's 15, so a netbooted
  release still wins. Handover records carry `local_boot`. New
  `stormblock image lay-node` and `stormblock image local-boot` do the same by
  hand. Verified by `ci-local-boot-verify.sh`: OVMF boots the disk alone,
  stormuefi selects the newest local release and the kernel starts.
- **fix(image):** the node disk's GPT is written in the drive's own logical
  sector size (`BLKSSZGET`), not `FileDevice`'s 4096. On a 512-byte drive a
  4096-byte table is invisible to firmware. An installed disk laid the old way
  has its table re-expressed at the native size on the next install, with every
  partition at the same bytes; the system half gives up its front for the boot
  area.
- **feat(image):** `fat::read_tree` and `fat::format_from_tree`, so an ESP
  served at one sector size can be laid onto a drive of another. `PartitionDevice::with_block_size` presents a
  window at the medium's sector size.
- **fix(image):** the FAT writer could size a FAT one sector short of its
  cluster count (64 MiB at 512-byte sectors: 129024 clusters, room for 129022
  entries), and every subdirectory's `..` named the root rather than its
  parent. Both were found by `fsck.fat`.
- **fix(ci):** `ci-image-verify.sh` finds the GPT at the LBA size the builder
  writes, rather than assuming 512. Since stormcos#31 an image is 4096, and the
  script had stopped at its table check, before it ever reached mtools.
- **build:** `Cargo.lock` is committed (#128). It was in `.gitignore`, so a
  golden built `--locked` from a commit had no lockfile, and the builds that
  worked were using an untracked one on dev. Generated on dev with cargo 1.95.0;
  `cargo update` is now a deliberate commit.
- **fix(ublk):** stopping a device keeps its queues served until STOP_DEV
  returns. The workers were told to exit first, so the kernel's writeback of
  the device during teardown was never answered: STOP_DEV never returned, the
  device stayed with writes in flight, and every `sync` on the node hung
  (reproduced on the R230 step by step: `inflight 0 6`, an engine thread in
  `submit_bio_wait`, after a claim's detach).
- **fix(volumes):** detaching a ublk device that has a filesystem mounted on it
  is refused (409, naming the mount point). The devices are recoverable, so a
  detach under a mount left the kernel queueing that filesystem's I/O for a
  server that never returned; every `sync` on the R230 then hung in
  `submit_bio_wait`, and the node could only be power-cycled.

### 2026-09-23 (PVC templates)
- **feat(fstemplates):** `POST /api/v1/fstemplates` takes `role` (`data` or
  `system`), and the template's volume, and so every clone of it, lives in that
  half of the node's storage. A PVC blank minted on demand landed on the system
  half, which every install replaces, and its claims share the blank's
  unwritten extents.

## [v16.1.0] — 2026-09-23

### Changed

- **BREAKING (node disk layout):** `lay_node_slabs` puts the system slab first,
  at a fixed size (a sixteenth of the drive, 32 to 128 GiB), and the data slab
  **last, taking the rest of the drive**. The data half is the one that fills
  up (PVCs, VM disks, images), and the last partition is the only one that can
  grow into space the drive gains. On the R230 that is 116 GiB for goldens and
  about 1.7 TB for data, where it was 1.8 TB and 64 GB. Existing disks keep the
  old layout until reinstalled; `node_layout` finds both halves by type,
  whatever their order. `LocalLayout.data_bytes` is now `system_bytes`.
- **feat(slab):** a slab can grow in place. Header bytes 120..124 record the
  slot-table room (0 = exactly `total_slots`, so old slabs read unchanged), and
  `SlabFormat::with_growth` reserves it. The data slab reserves 4x, which costs
  0.024% of it. `Slab::grow` extends into the device's current length with a
  header write; nothing moves.
- **feat(boot-local, cli):** `image::local::grow_data_half` extends the last
  partition to the end of the drive, rewrites both table copies, then grows
  the slab (table first, so an interruption leaves a partition longer than its
  slab, which the next call fixes). `boot-local` runs it on a local node disk
  before opening it; `stormblock slab grow <disk>` runs it by hand.

## [v16.0.1] — 2026-09-23

### Fixed

- **fix(initramfs):** the assimilate survey takes a drive whose slabs are all
  system-role. Identity (the CA key and the ServiceAccount signing key) lives
  only in a data slab, and `boot-local`'s own guard already lays fresh slabs
  over such a drive, so only the survey refused. It refused on every boot: the
  R230's 2 TB disk carries one empty system slab across the whole disk, left
  by an older flow-over. The node therefore claimed a fresh appliance clone at
  every boot, and nothing written to a `-data` volume survived a reboot
  (#118). The survey block is now covered by `tests/initramfs-boot-hook.sh`.
- **fix(boot-local):** a data half laid this boot is seeded, and its records
  land on it. The laid slabs become metadata slabs, first, so each volume's
  record is written beside its extents instead of only onto the appliance
  clone that the next boot claims afresh. That gap was why seeding was off
  everywhere: the adopting engine found every data volume missing. Seeding a
  data slab *kept* from an earlier install is still `STORMBLOCK_SEED_DATA`
  only, because adopting its records over the fresh clone's volumes is the
  unbuilt upgrade path. `STORMBLOCK_NO_SEED_DATA` turns it off.
- **fix(adopt-ublk):** the engine that adopts a flow-over boot puts the laid
  drive's slabs first among its metadata slabs too, so a volume created at
  runtime and not yet written is recorded on the local disk, not only on the
  appliance clone.
- **fix(boot-local):** seeding persists every 64 extents, not after each one.
  Per extent it was 3301 whole-map writes to four metadata slabs, two on a
  spinning drive: 382.6 s on the R230. A source slot is still freed only after
  the map that stopped naming it is durable.
- **fix(initramfs):** the wait for the root device ends when the root appears
  or the engine exits. The deadline (now 30 min) only bounds an engine that is
  alive and stuck. The 300 s deadline gave up on a first boot one minute
  before its seeding finished, and PID 1 sat in a shell while every device
  came up behind it.
- **fix(ublk):** devices declare a volatile write cache
  (`UBLK_ATTR_VOLATILE_CACHE`), so the kernel sends FLUSH and FUA becomes
  write-plus-flush. They were declared write-through, so `fsync` in a guest
  filesystem never reached the engine's `sync_all`, while slab writes sat in
  the page cache and the drive's write-back cache. Once a node's data survived
  a power cycle, fastetcd's redb came back "All roots are corrupted".
- **fix(metadata):** `owner`, `Owner.namespace` and `Owner.uid` are always
  written. `skip_serializing_if` on a bincode-encoded field writes less than
  the decoder reads, so any volume without an owner made the whole
  `volumes.dat` undecodable (`UnexpectedEnd { additional: 1 }`). It went
  unnoticed because the test target had stopped compiling (#115's fixtures),
  and because a node that re-clones every boot never reads back what it
  wrote. The fixtures are fixed too.
- **fix(drain):** a drain frees the slots it has moved off. Since a
  migration's source slot became *owed* until the map is durable (b270bfd),
  the drain persisted and never paid, so a drained slab kept every slot and
  never emptied. It now releases after each persist, on cancel, and at the
  end. The placement tests that asserted an immediate free now pay first.

## [v16.0.0] — 2026-09-09

### 2026-09-08 (boot testing)
- **fix(initramfs):** the local-slab probe requires every volume the command
  line mounts, not just the root. A flow-over moves the *system* half and
  deliberately leaves the data half where it is, because migrating a slab that
  is being written corrupts it — so a drive part-way through has `stormpump`
  and every golden on it and none of the writable volumes. Answering on the
  root volume alone declared that bootable: the node attached its own disk,
  restored 75 volumes, dropped 5712 extent mappings pointing into the
  appliance's slabs, and died on `volume 'stormcert-data' not found in slab
  metadata` after listing the seventy-five it did have.
- **fix(slab list, slab volumes):** a disk whose *partitions* are slabs is a
  slab disk. The boot path has walked the GPT for a long time — it is how
  `rd.stormblock.slab=/dev/sda` works on a composed disk — and these two did
  not, so the same drive gave two answers depending on which asked. A node
  that had just migrated 4399 extents onto its own drive read `/dev/sda is not
  a slab` from its own boot probe, went back to the appliance, and left every
  one of them unused. The drive survey read the same answer and offered the
  drive up to be taken again.
- **fix(flow-over):** the engine that adopts the boot finishes the migration,
  and the initramfs engine no longer starts one it cannot finish. Laying the
  slabs is fast and bounded; copying the goldens onto them is minutes. The
  process doing the copying had seconds to live — twenty-six of them on this
  hardware, between laying the slabs and the successor adopting its ublk
  devices, with `switch_root` having already deleted the filesystem its binary
  came from. Every run was killed part-way, leaving a slab that is real,
  incomplete and unable to boot the node: exactly the shape the local-slab
  probe has to reject on the next boot. The boot lays the structure and writes
  down what it laid; the long-lived process does the long-running job.
- **fix(handover):** the record is written *after* the flow-over and names the
  disk it laid. Written before, it listed only the appliance's slabs, so the
  engine that took the devices over never learned there was a local disk at
  all — by 380 milliseconds.
- **feat(boot-local):** `--local-disk-force`, and `rd.stormblock.assimilate=force`
  in front of it. The identity guard cannot tell a dead identity from a live
  one: a drive carrying a data slab from an install that was abandoned —
  interrupted mid-migration, corrupted, replaced — looks exactly like a drive
  carrying the identity of a node that is running, so the guard refuses both,
  on every boot, with no sequence of boots that recovers the drive. `force` is
  that sequence. It is deliberately not a fleet policy in the sense `any` is:
  `any` says local drives are ours, this says *this drive is spent*. It names
  what it destroys before destroying it.
- **fix(initramfs):** the force flag travels with the policy, not with the
  survey branch that chose the drive. `slab list` and `boot-local` do not ask
  the same question — this drive answered "not a slab" to the survey, having
  no whole-device slab magic, and was chosen as nobody's; `boot-local` then
  read its GPT, found a partition typed as a data slab and refused it.
- **fix(initramfs):** the wipe reads back what it wrote. `dd` exiting 0 is not
  the bytes being gone: the first wipe printed `front cleared` and `back
  cleared`, and the next boot still found a GPT on the drive.
- **fix(boot-local):** a flow-over failure no longer takes the boot down with
  it. Every step of taking a local disk can fail for reasons that have nothing
  to do with the root filesystem, and the root is already attached and serving
  from the appliance by then — which is where it lived before flow-over
  existed. `refusing to format /dev/sda for flow-over` propagated out of
  `boot-local`, so `/dev/ublkb0` was never exported and the boot ended at
  `FATAL: root device /dev/ublkb0 not found after 30s`: a failure naming the
  root device, saying nothing about the local disk, on a node whose root was
  reachable throughout. It warns on the console now and boots.
- **fix(initramfs):** `rd.stormblock.wipe` re-reads the partition table.
  Clearing the bytes is not clearing the table — the kernel keeps what it read
  when it saw the disk, so `/dev/sda1` stays and anything that asks the kernel
  gets the answer from before the wipe. The wipe reported "front cleared" and
  the very next step still refused the drive for carrying a data slab in
  partition 1, naming a partition that no longer existed on the disk.
- **feat(boot):** the data half is seeded onto the local disk before anything
  is exported. The flow-over moves the goldens and deliberately not the data
  slab — migrating a slab while a filesystem on it is being written corrupts
  it — which left the data half never populated at all: a drive that had
  flowed over held `stormpump` and every golden and none of `stormcert-data`,
  `stormcos-state`, `registry-data` or the logs, and the node restored 75
  volumes and died on "volume stormcert-data not found". The window where
  copying it is safe is the one moment nothing is mounted and not a byte has
  been written this boot: after `boot-local` has attached the slabs and
  resolved the volumes, before it exports a single ublk device. Synchronous,
  because it is the difference between a node that boots from its own disk and
  one that asks the appliance forever.
- **fix(boot):** the data half is seeded **per volume**, not per slab. "Empty,
  or leave it alone" was too blunt by exactly one case, and it is the case the
  node was in: the local data half is registered from the boot that laid it,
  so ordinary allocation had put twenty volumes on it while the ones the
  command line mounts stayed on the appliance. A slab-wide test called that
  occupied and skipped it, and the probe went on refusing the drive for seven
  missing volumes, boot after boot, with the fix behind a guard that would
  never open. A volume already on the slab is this node's and is untouched; a
  volume that is not here cannot be overwritten by being copied here, and that
  is the whole safety argument at the granularity the danger has.
- **fix(boot):** seeded volumes are counted by uuid — `VolumeId` is an
  identity and deliberately not `Ord`.
- **fix(initramfs):** the root-device wait is not a deadline for copying a
  disk. Thirty seconds was set when the only thing between there and the root
  device was opening a slab; seeding the writable half took 28.3 s for 3041
  extents on this hardware, so the boot gave up 1.7 s before the work it was
  waiting for landed. A copy proportional to what a node stores cannot share a
  deadline with "opening a device took too long", and progress is printed now,
  so a wait that is doing something looks different from one that is not.
- **fix(initramfs):** forward-confirmed reverse DNS asks about **membership**.
  A node with two NICs on one network has one name and two A records — the
  ordinary arrangement — so taking the last address the resolver happened to
  list and demanding it equal this interface's made the check a coin toss:
  same node, same DNS, confirmed or rejected by the order of an answer nobody
  controls.

### 2026-09-08 (later still, cont.)
- **feat(boot): a system half that is already up to date is left alone.** An
  update has to include not updating: a node that netboots regularly would
  otherwise reformat its own system half and re-copy every golden on every
  boot, destroying a working local half to rebuild the same bytes and running
  from the appliance for the minutes that takes. The flow-over reads what the
  local system slab already holds — offline, from the slab's own record,
  nothing attached — and compares it by volume id, which is what a migration
  preserves: it moves a volume's extents rather than making a new volume, so a
  half this image has already flowed onto holds the same ids and a new build
  makes new ones. Only a superset counts as up to date, because a wrong "not
  up to date" merely re-copies while a wrong "up to date" leaves the node on
  the appliance — and neither loses anything.
- **feat(boot): a reinstall replaces the system half and keeps the data
  half.** The drive a node installed onto carries two things — the goldens,
  which a fresh boot exists to replace, and the data slab, which holds the
  node's CA key and its ServiceAccount signing key and cannot be made again.
  Laying a new table destroys the second to refresh the first; refusing the
  drive leaves the node running from the appliance for the rest of its life.
  Those were the only two answers. A drive that is already this node's layout
  — both halves, told apart by their partition types, which is what those
  types are for (#88) — is now *updated*: the system partition formatted
  afresh for the goldens the flow-over is about to copy in, the data partition
  opened and left exactly as it is, and the node boots normally with the
  identity it already had. No wipe, no new table, and no
  `--local-disk-force`, because nothing is destroyed that an install is not
  meant to destroy. The data slab is opened rather than assumed: a data
  partition that will not open as one is the abandoned-install case, and that
  is what `force` is for. `/init` takes such a drive instead of stepping over
  it — "already a stormblock slab, leaving it" is what made a reinstall a dead
  end.
- **BREAKING feat(initramfs): assimilation defaults to `any` — the drive is
  ours.** A node that netboots this image is being installed, and `off` made
  the common case (one drive, netbooted to be installed) do nothing and keep
  every write on the appliance until somebody knew to add a kernel parameter.
  Nobody netboots an installer at a machine whose disk they mean to keep; a
  node that must not touch its drive says `rd.stormblock.assimilate=off`.
  `any` still refuses a drive carrying one of *our* slabs — that is the node's
  identity, not garbage: the data partition holds the CA key and the
  ServiceAccount signing key, and nothing can mint those again. `force` stays
  the deliberate act for a drive whose identity is spent.
- **fix(image): taking a drive destroys what was on it.** `lay_node_slabs`
  wrote a fresh GPT over whatever was there, which leaves everything the old
  table described exactly where it was: an ext4 backup superblock, an LVM
  label, an mdraid superblock at the tail, a stale *backup* GPT whose header
  sits at a different offset because the old table used a different LBA size.
  Each is read by something that scans rather than asks — udev naming a drive
  after a filesystem that is gone, mdadm assembling an array out of a slab, a
  rescue tool offering to restore the table we replaced. The first and last
  few megabytes are zeroed before the table goes down, so the drive stops
  being what it was rather than merely stopping being described that way.
  Garbage cannot be interpreted safely, and the alternative to installing over
  it is a setup API and a remote UI to drive it — a great deal of machinery to
  decide something the boot already decided.
- **fix(initramfs): a hook's offer beats the default scan** and yields only to
  a policy named on the command line: the default is not an instruction, and
  the scan can only ask `slab list` whether a drive is ours while the hook
  read the drive.
- **feat(initramfs): a boot hook can also name the drive to assimilate onto
  (#109).** `ZB_TAKEABLE` becomes `boot-local --local-disk`. The
  `rd.stormblock.assimilate=` policies are fleet statements applied by a scan
  that can only ask `slab list` whether a drive is one of ours — the right
  question for a policy and a weak one for a drive, since a foreign ext4 or
  the four partitions a second-hand server carries from a previous life
  answers "not a slab" and is taken. An operator typing `--local-disk` has
  looked at the drive; that premise is gone the moment something other than a
  person chooses the path. A hook closes it by offering only a drive it read
  back as blank, which is strictly stronger than "carries no data slab", so
  nothing offered can trip `boot-local`'s guard and the guard stays the last
  word. Precedence: `assimilate=off` (an operator saying no) beats a policy's
  own choice, which beats the hook's offer. `/init` refuses an offer that is
  not on this machine or that names the drive this boot is reading from, and
  never passes `--local-disk-force` for one — a drive that had to be forced is
  by definition not the blank one a hook offered.
- **fix(slab): every slab this engine formats can say what is on it.**
  `slab format` and `POST /api/v1/slabs` reserved a metadata region for `data`
  alone. The reasoning went as far as it went — a data slab has to outlive
  whatever formatted it — but `image build` has always given *both* roles a
  region, so a disk formatted by hand and a disk the image builder laid down
  were not the same kind of thing. A system slab formatted by the CLI could
  not say what was on it: `slab volumes` answered "keeps no volume metadata",
  the initramfs boot probe could not verify the volume its loader entry names
  and fell back to the appliance, and the fallback the bounded shutdown flush
  leans on — each slab keeps its own copy, which is what adoption reads — did
  not exist for it. Auto-sized from the device for every role now, in the CLI,
  the API and the pool-growth path; `--metadata-bytes 0` (or
  `metadata_bytes: 0`) formats a slab that deliberately keeps none.
  `slab format` prints how much it reserved, because "keeps no volume
  metadata" months later is otherwise the first anyone hears of it.
  `Slab::format` stays the plain primitive that reserves nothing.

## [v15.1.0] — 2026-09-08

### 2026-09-08 (later still)
- **feat(initramfs): `/init` asks a boot hook before probing the device the
  command line names (#109).** The local-slab probe asks whether *the one
  device the cmdline names* is a slab this node can boot — the right question
  for the image the cmdline belongs to and the wrong one for a machine: the
  cmdline is a pallet member and identical on every machine that boots the
  image, a slab formatted and never filled boots nothing, and nothing in a
  superblock records whose disk it is. `/init` now runs every executable in
  `/etc/stormblock/boot.d` in order, then `/sbin/zeroboot`, and honours the
  first that decides — `boot-local` with a slab (exit 0) or `ask-appliance`
  (exit 2). Generic rather than zeroboot by name: nothing here depends on any
  particular hook, and no hook installed means the probe decides exactly as
  before.
- **fix(initramfs): nothing a hook prints is executed.** The contract is
  `KEY='value'` lines because the consumer is busybox `sh` with no `jq`, and
  the obvious reading of that is `eval "$(hook boot)"` — but this is PID 1,
  where `eval` makes a stray log line a command run as root before there is a
  system to run it on. The values are read out with `sed`. A hook is also
  asked rather than obeyed: exit 0 naming no slab, or one that is not on this
  machine, or an action disagreeing with the exit status, is refused and the
  next hook runs — believing it would trade the appliance fallback for a boot
  that commits and then drops to a shell.
- **feat(cli): `stormblock slab volumes <dev>` — what a slab holds, offline
  (#108).** The volume records are on the device, in the region the header's
  `meta_offset`/`meta_size` name, and the only way to read them was
  `attach`: the kernel module, root, a reactor, and the volume made live —
  a lot of machinery for a read-only question, and machinery you cannot use
  while still deciding whether this slab is one to touch at all. Positive
  evidence in `slab list`'s shape, and three distinct answers, because a boot
  decision turns on which: a volume list, `holds no volumes` (the slab says it
  is empty), and `keeps no volume metadata` (the slab cannot say — its records
  are wherever `rd.stormblock.meta=` points).
- **fix(initramfs): the boot-volume check reads the slab, not a disk (#108).**
  The probe ran `image inspect "$SLAB"`, which reads a *disk*: it wants a GPT,
  finds the slab partitions in it and reports what each holds. A loader entry
  names the partition — `rd.stormblock.slab=/dev/sda2` — and inspect answers
  that with "no usable GPT on this device", which this branch read as "no boot
  volume" and sent the node to the appliance, every boot, however good its
  disk. It now uses `slab volumes`, accepts the volume by uuid as well as by
  name, and trusts a slab that cannot answer only when `rd.stormblock.meta=`
  says where the records are instead.
- **fix(drive): `FileDevice::open_read_only` — an inspection cannot change
  what it inspects.** The ordinary door creates what it cannot find and opens
  it for writing, so `slab volumes /dev/sdz` on an unknown machine made a
  zero-byte `/dev/sdz` and called it "not a slab" — true, and not what
  happened.
- **feat(initramfs): `BOOT_HOOKS="/path/to/hook ..."` installs hooks into the
  image** and refuses a dynamically linked binary: there is no loader in this
  initramfs, so a glibc build fails at boot as "not found" on a file that is
  plainly there.
- **test:** `tests/initramfs-boot-hook.sh` — 24 checks against the shipped
  `/init`, extracted between markers so the test cannot drift from what runs,
  under busybox `ash` as well as the host shell. Includes a hook that prints a
  command among its assignments, to prove it is not run.
  `tests/integration_slab_volumes.rs` drives the real binary against a slab
  file, including that a missing path is not created and the slab comes back
  byte-identical.
- **docs:** [docs/boot-hooks.md](docs/boot-hooks.md), and README on reading a
  slab without attaching it.

## [v15.0.0] — 2026-09-08

### 2026-09-08 (later)
- **fix(shutdown): a stop takes the kernel devices down with it (#105).**
  Nothing told the ublk exports to stop. The daemon handled SIGTERM, flushed
  metadata and returned — while every export's queue threads sat in
  `io_uring_enter` waiting for work the kernel would never send. The process
  exited with the devices still up, leaving threads in the kernel; **a thread
  stuck in the kernel cannot be reaped**, which is how forge came to carry a
  defunct process in its unit's cgroup for four days and why every restart
  after it ended in "failed mode": systemd found something it could not kill.
  `UblkExportManager::shutdown_all` now signals every export and returns a
  `ShutdownWait` the caller settles with a deadline of its own (a flag set by
  each export's thread, not a `JoinHandle` — `join` takes no deadline, and the
  one thing a stop must not do is wait forever). The daemon signals before it
  waits on anything, then flushes and settles together: ~13 s worst case,
  inside the unit's `TimeoutStopSec`, which is the number that decides whether
  SIGKILL lands in the middle of a teardown. Proven on metal: attach →
  `/dev/ublkb0`, SIGTERM, device removed, stop in 0.16 s, no defunct process.
- **fix(shutdown): the subcommand paths join their ublk threads with a
  deadline.** `boot-local`, `boot-iscsi`, `adopt-ublk` already signalled and
  joined, but joined unbounded — one wedged teardown held the whole stop open
  until systemd escalated, which is the same fault on the node's own root
  path. `join_ublk_threads` bounds them and says how many did not finish.
- **feat(releases): a release says whether it can still be downloaded
  (#106).** Eight published versions on forge named volumes that had been
  reclaimed: manifests, digests and download links, with nothing behind them,
  and nothing distinguishing them from a release a consumer could fetch. Every
  release now reports `state` — `available` or `archived` — derived on read
  from whether its volume resolves, never stored. An archived release's
  `image.img` answers **410 Gone**, not a 404 that reads as "no such version",
  and says where its manifest still is; the browser index drops the link
  rather than offering one that cannot be taken. Its manifest and notes stand:
  the record of what a version contained is worth keeping after the bytes are
  not.
- **BREAKING fix(volumes): a volume a published release names cannot be deleted
  (#106).** The release joins exports, LUNs, ublk devices and StormFS pins in
  the one shared "what is still using this volume" answer, so delete *and* the
  move guard *and* the template sweep all refuse it, naming the version and
  saying to unpublish first. `force=true` does not cover it — that flag is for
  a dangling synonym, and orphaning a release is a different decision.

## [v14.0.0] — 2026-09-08

### 2026-09-08
- **BREAKING fix(mgmt): the management API is guarded, and a node that is not
  says so out loud (#107).** From a workstation, with no credential of any
  kind, a node on the fleet network answered `GET /api/v1/volumes`,
  `GET /serve/v1/exports` and — the telling one — `POST /api/v1/fstemplates`
  with a 422: a rejected credential returns 401 *before* the body is parsed, so
  422 means the request was accepted and only the body was wrong. The mechanism
  to stop that was already written — `serve::api::require_token`, with a read
  token, an admin token for destructive verbs and a public-path exemption —
  and **nothing ever wired it to the engine's router**. `management.api_token`
  guarded `/v1` alone, so a node whose config named a token still served every
  other surface openly on `0.0.0.0:9090`: create, clone, seal and delete
  volumes, add and withdraw exports, publish releases, and re-point
  `boothost/<tag>`, which chooses what a machine boots at its next power cycle.
  A configured token made the whole node read as closed. **Breaking:** a node
  with `management.api_token` set now requires it on `/api/v1`, `/serve/v1`,
  the kube surface and `/metrics`, not only on `/v1`.
- **feat(mgmt): a node can mint its own token.** `management.require_auth =
  true` takes one from `api_token`, `$STORMBLOCK_API_TOKEN` or
  `management.token_file`, and mints one into that file (default
  `<data_dir>/api_token`, mode `0600`) when there is none — a token cannot be
  baked into an image, because every node booting that image would carry the
  same one, so it is made on the node at boot and read there by whatever else
  runs on that machine. With nowhere to keep one, startup **fails** rather
  than falling back to open. `management.admin_token` (also
  `$STORMBLOCK_ADMIN_TOKEN`) reserves destructive verbs for a second token.
- **feat(mgmt): an open node cannot be silent.** It logs, on every boot, that
  its API is unauthenticated, what that exposes and how to close it; and
  `GET /api/v1/health` reports `auth: required|none`, so a fleet can be asked
  which of its nodes are open without trying to break into each one. The
  default is still open, deliberately: a machine claims its boot image before
  it has any credential, so closing the fleet from inside the engine would
  stop machines booting. That is a migration — distribute the token, then set
  `require_auth` — not a default. What is not deferred is the silence, because
  nothing fails while this is wrong.
- **fix(mgmt): `/api/v1/health` is public and `/metrics` is not.** Health is
  how an initramfs establishes that the address DHCP gave it is an appliance
  at all, before it has any credential; a 401 there reads as "not an
  appliance" and drops a booting node to a shell. A scrape, by contrast, names
  this node's volumes and says how full it is — `is_public` has said since it
  was written that a scrape is not a probe, and `/metrics` was being served
  beside the guarded router rather than inside it.
- **fix(http): peer and tool clients present a token when the fleet was given
  one.** Cluster replication and migration handoffs, `image build` reading a
  golden off an appliance, and `boot-claim --token` (or
  `$STORMBLOCK_API_TOKEN`). Only a *shared* token is presented outward: a
  minted one identifies a caller to the node that minted it, and means nothing
  to a peer.
- **docs:** [docs/auth.md](docs/auth.md).
- **build: clap's `env` feature is declared rather than borrowed.**
  `#[arg(env = "STORMBLOCK_ENGINE")]` compiled under the default feature set
  because something else in it turned clap's `env` on; the RouterOS profile
  (`--no-default-features`, no openraft) lost the feature with it and had not
  compiled since `c709b7c`. Found building the profile to check this change,
  not by the change.

### 2026-09-07
- **fix(initramfs): the driver classes that cannot carry a boot are dropped.**
  The archive went from 65.7 MB to 97.5 MB with no change to this script. The
  cause was the tree it is built from: an earlier build extracted only
  `kernel-modules-core`, and adding `kernel-modules` put every wireless driver
  in Fedora under `drivers/net` — which is copied whole, on purpose, so a node
  can DHCP on whatever card it has. Their stacks followed through the
  dependency closure: 802.11, Bluetooth for the combo chips, SDIO for the ones
  on an MMC bus. **431 extra modules, 31.6 MB**, read into RAM on every boot of
  every node. Proved by fetching the older initramfs back off the appliance —
  it is still there as a content-addressed blob — and diffing the two
  archives. `wireless wwan can ieee802154 wan hamradio` are now pruned:
  whole *classes*, not model numbers, so `drivers/net` stays a promise about
  every card a boot could arrive on. Pruned before the closure runs, so
  anything genuinely depended on by a driver that stays is copied back. 80.1 MB,
  and the only modules the older archive had that this does not are five
  cellular modems.
- **fix(initramfs): the appliance is discovered, never baked, and nothing is
  trusted on sight.** A diskless node has to reach an appliance, and its
  address is the most network-specific fact there is — so an image carrying
  one is an image per network, the same mistake as a service tag on the
  command line one level up. The node asks the network it is on, in order:
  `rd.stormblock.boothost=`, **DHCP option 17** (root-path, only when it is a
  URL — option 17 is classically an NFS export and a path is not an
  appliance), `boothost` on the lease's own search domain, the lease's
  next-server, and the DHCP server itself. Every candidate is *asked*
  (`/api/v1/health`) rather than assumed, and the first that answers as an
  engine wins; a wrong one costs three seconds. That last pair is what makes
  a network nobody prepared work at all: with no record and no option 17 the
  DHCP server is tried, and on a small network it is very often the
  appliance. The image says nothing about any of them.
- **fix(initramfs): a netbooting node reads its service tag from SMBIOS when
  the command line does not carry one, and composes its host NQN from it.**
  The init insisted on `rd.stormblock.tag=` on the grounds that the firmware
  would hand the name down - but nothing appends to the command line between
  the pallet and the kernel, so every image that booted diskless had the tag
  typed into its spec, one image per machine. `/sys/class/dmi/id/product_serial`
  is SMBIOS type 1 serial, the field stormbootx claims on, so the two names
  agree by construction. `rd.stormblock.tag=` and `rd.stormblock.hostnqn=`
  still win when present.

## [v13.7.0] — 2026-09-07

### 2026-09-07
- **feat(volumes): a slab can be composed — `POST /api/v1/volumes/compose/slab`.**
  The last copy in a release. `compose/pallet` and `compose/disk` already
  built a pallet and a GPT over goldens by their maps, but the slab a node
  clones and runs from was still laid by `image build`, which writes every
  golden into it a second time — the same bytes the pallets carry. A composed
  slab is formatted inside a fresh volume, each golden's slots are taken
  explicitly from the nested slab (a thin volume maps nothing until written,
  and nothing is written), and those slots are mapped onto the source volume's
  slots through the engine's own extent map. The nested slot size is the
  engine's, so a nested slot *is* an engine slot. What is written: the
  superblock, the slot table, `volumes.dat`, and one slot per clone stamped
  with its own filesystem identity (#76). The runs are checked contiguous —
  a gap would share the wrong slot and read as a different golden a slot in.
  The result opens as any slab does: `Slab::open`, attach, restore, and the
  goldens read as the volumes they map onto. `compose/disk` now types a slab
  volume from its recorded kind (`slab`, `data-slab`), so the composed disk
  carries the GPT types a node's discovery looks for.
- **feat(image): a golden can be a volume on an engine.** `GoldenSpec` accepts
  `from = "volume:<name>"`, resolved against `--engine` (or
  `STORMBLOCK_ENGINE`): the volume is exported over NVMe/TCP for the length
  of the build and withdrawn afterwards, so a golden that lives on the
  appliance needs no file on the build box. Named, not addressed: the spec
  says which golden, the invocation says which engine holds it. This removes
  the duplicate artefact; it does not remove the copy, which is what the
  composed slab above does instead.
- **fix(thin):** a thin volume honours the block size it advertises, in both
  directions. It reported 4096 and passed sub-block reads and writes straight
  down, so anything beneath it saw I/O it had every right to refuse. Short
  requests now cover the whole blocks they land in.
  Not a corner case: ext4 puts its superblock at byte 1024 and its group
  descriptors are smaller than a block, so every mkfs issues short requests.
  Cheap where it matters, because an unmapped extent is answered with zeros
  and no device I/O; the read only becomes real once the extent is allocated,
  which is exactly when skipping it would destroy the rest of the block. It
  cannot leak, because a slot is zero-filled across its whole length on first
  write.
- **fix(ext4):** device errors name the operation and its length. "device I/O
  failed at offset 45056" does not say whether a read, a write or a discard
  was refused, and the three have different causes.

## [v13.6.0] — 2026-09-06

- **fix(drive): `SasDevice` honours the `O_DIRECT` contract it opened the fd with (mkfs.ext4.rs#5, the half that was never explained).** Every ext4 template format on a 4 KiB-sector appliance failed at the first inode-table zeroing — 45056 for 64M, 593920 for 1024M, 2756608 for 5120M — with `EINVAL` at an offset and a length that were both whole 4096-byte blocks, and it kept failing byte-for-byte after the crate-side fixes. The offset was never the problem. `SasDevice` opens the drive `O_DIRECT` and submitted the caller's buffer pointer to io_uring as it was; `O_DIRECT` needs the buffer *address* aligned to the logical block too, and a `Vec` from malloc is 16-byte aligned. Reproduced on `losetup -b 4096`: a 4096-byte write from a `Vec` at offset 0 is `EINVAL`, the same bytes from a `DmaBuf` are written. The drive now bounces any buffer that is not block-aligned through a page-aligned `DmaBuf` on read and write, and an offset or length that is not whole blocks comes back as `DriveError::NotAligned` instead of the kernel's bare errno. Two tests run against a real 4 KiB loop device (`STORMBLOCK_4K_LOOP`, `--ignored`): the malloc-buffer round trip, and the whole provisioning path — slab, thin volume, ext4 format, fsck clean.

- **chore(deps): mkfs-ext4 v3.0.0, fio-ext4 v1.7.0.** Both crates clippy-clean under `-D warnings`; mkfs-ext4's major is the `no_std` `BlockReader` error type, which nothing here uses. Both pins move together so cargo resolves one copy of `mkfs-ext4` and one `BlockDevice` trait.

- **chore(deps): mkfs-ext4 v2.2.2, fio-ext4 v1.6.1 — formatting and opening a thin volume that enforces its 4096-byte logical block (mkfs.ext4.rs#5, fio.ext4.rs#4).** Every template format failed partway (`device I/O failed at offset 16384: Invalid argument`) and the state-volume check at boot could not read the superblock (`offset 9226421248 not aligned to block size 4096`). Two faults in the crates, neither here: sub-block I/O at aligned offsets — the 1024-byte superblock, one inode at a time — and a per-format sector below the device's own being honoured, which is how a 256M template chose 1 KiB blocks on a 4 KiB volume. Both crates now issue every device operation as a whole filesystem block at a block boundary, and the device's sector is a floor a caller cannot lower. Both pins move together so cargo resolves one copy of `mkfs-ext4` and one `BlockDevice` trait.

- **feat: a blank travels as a blank, so templates are derived rather than registered (#100).** A netbooted node attached its slab, had every blank it needed — `pvc-1M` through `pvc-1G`, `stormcos-state`, the `*-data` volumes — and no way to know which they were. `TemplateStore` is a separate registry kept under `management.data_dir`, `image build` never wrote one, and a node booting over the network has no data directory, so it loaded empty. The image already knew: `data1` declares its blanks `role = "blank"`. That lived on the pallet member and did not survive onto the volume. `GoldenSpec::template` and `VolumeRecord::template` carry it through, `image build` marks them, and `VolumeManager::templates()` derives the list from what is attached — nothing to register, nothing to keep in sync, and a blank added to an image is a template on the next boot. Old records load with no templates, which is what they had anyway.

- **feat(claim): a claim starts the volume's own subsystem and hands out its address (#98).** Step 1 was inert at first: the claim publishes namespaces through `ensure_nvme_namespace`, which hot-adds into the *shared* target and keeps its own nsid map, so the reconciler never saw a claim clone and never gave it a subsystem. `ensure_volume_subsystem` now serves the volume under `nqn...:vol-<guid>` on its own port — one namespace, nsid always 1 — and the claim returns that. A claim is exactly the moment a volume acquires a consumer, so it is the right moment to start serving it under its own name. Ports are allocated by *binding*: asking the kernel beats keeping a second opinion about what is free. `serve` publishes the prefix, range and reactor to the API at startup, since the settings live in its config. Verified on the wire — the subsystem presents exactly one namespace and it is the boot image.

- **feat(claim): a claim hands out the address that names the volume (#98, step 1).** The attach URI was `nqn...:stormcos?nsid=N` — a shared subsystem where the namespace number is the only discriminator, and numbers are reused, so a stale address resolves to whatever inherited the number rather than failing. A claim now prefers the volume's own subsystem, `nqn...:vol-<uuid>`, whose NQN carries the volume's GUID: nothing to go stale, and a deleted volume stops answering. `nsid` is always 1 there and carries no information, so nothing can disagree about it. The reconciler records where each volume is served (it assigns the port) and clears it on withdrawal, so an address never outlives what it names. Falls back to the shared form while a volume is not yet wired, which keeps a node mid-boot working across the change.

- **fix(synonyms): a claim no longer releases the clone the machine is booting on (#97).** A node claims **twice per boot** — stormbootx to load the kernel, the initramfs to find the root — and the supersede path read the second claim as "this consumer is done with what it had", releasing the first clone while the machine was still attached. On an R230 that was a boot loop: hot-added and attached at 15:09:15, released at 15:09:49 with the controller connected. The other guards all ask about *ownership*; none asks about **use** — and NVMe cannot be asked here, because one subsystem exposes every namespace, so a connected controller sees all of them. Age is the only signal there is: a clone younger than `claim_grace` (default 10 minutes, held on `AppState`) is the stage before this one, not an abandoned predecessor. The cost is at most one extra clone per boot cycle, collected by the next boot — the right way round, since the alternative is pulling a namespace out from under a booting machine.

- **feat(pallet): a pallet can be published as the whole volume** (`PublishSpec::whole_drive`) — superblock at byte zero, no partition table. The layout `whole_drive_pallet` already *read*; it could not be written, because publish always allocated a GPT slot first. That was the one thing blocking a release from being a composition: `compose/disk` maps partition **volumes**, and a pallet written into a GPT'd drive is a drive, not a partition. So every release copied every pallet again instead of mapping the ones that had not changed — 10.25 through 10.31 are seven near-identical 11 GB volumes where a few changed pallets plus seven GPTs would do (stormpump#20).

### 2026-09-06
- **fix(initramfs): console output is ASCII.** Twelve diagnostics carried em-dashes, and a serial console is 7-bit in practice — a UTF-8 em-dash arrives as two bytes of noise in the middle of the line you are trying to read. On a headless node the serial log is the only record there is, so the messages that matter most were the ones being corrupted. Comments keep their typography; only what is printed changed.

### 2026-09-05
- **fix(initramfs): the local-slab probe requires positive evidence.** It fell back to the appliance when `slab list` said *"not a slab"*, which assumed the only alternative to a slab is a disk that answers. On the R230 `/dev/sda` is sometimes the WD disk and sometimes the iDRAC virtual floppy: an empty removable drive answers `ENOMEDIUM`, not "not a slab", so the probe passed and the boot died on `Error: I/O error: No medium found (os error 123)`. It now falls back unless the device positively identifies itself (`: slab <uuid>`). A device path is not a stable identity.
- **feat(releases): a manifest table viewer** at `/api/v1/releases/{version}/manifest.html` — 54 components with kind, name, version, size, digest and provenance, each row marked `changed`/`new` against the previous release and showing what a changed component was before. Filter by text or status. Keyed by `(kind, name)` like `/changes`, since the same name appears as a binary and as the golden built around it.
- **fix(synonyms): a boot no longer leaks a clone.** The release of a superseded clone only ran when the caller asked for a *named* one, and the boot path claims with an empty body — so nothing was ever released and every boot left one behind (thirteen accumulated behind one service tag). The predecessor is now found by the clone's deterministic name regardless, and the guard accepts a clone of anything the name has ever pointed at rather than only what it points at now — re-pointing being exactly when the old clone becomes garbage.

- **feat(initramfs): one image boots both lives.** A node netboots once to install itself and then boots from the disk it installed onto, with the *same* command line — the cmdline is a pallet member and there is only one of it. So the local slab is tried first and `rd.stormblock.boothost=` is the fallback: on the bootstrap boot the disk holds no slab and the node asks the appliance; after the install it does, and the node stops asking. Nothing is rewritten between the two. Existence is not the test — the R230 that found this has a 2 TB disk with four partitions from a previous life, so `/dev/sda` is very much there and is not a slab; `stormblock slab list` decides.

- **feat(initramfs): CPU microcode ships with the image.** The initramfs carries no microcode, so a node ran whatever its BIOS shipped for the life of the machine. The R230 this was found on reported `x86/CPU: Running old microcode` against a BIOS dated 31 Jan 2018, and five mitigations the CPU could not apply — MDS, TAA, SRBDS, MMIO Stale Data and GDS all `Vulnerable ... no microcode`, every one of them shipped after that BIOS. An uncompressed cpio holding `kernel/x86/microcode/{GenuineIntel,AuthenticAMD}.bin` is now prepended to the archive, which is the only way to hand the kernel microcode before it brings up the other CPUs. Updating firmware fixes one machine once; this fixes every node that boots the image, and versions the microcode with it. Skipped with a warning when the build host has none.

- **feat(nvmeof): an initiator can say which machine it is.** The host NQN was `const HOST_NQN = "nqn.2024.io.stormblock:initiator"` — every stormblock initiator in the fleet presenting the same string, so a target could not tell one caller from another. It is now settable: `?hostnqn=` on the attach URI, `STORMBLOCK_HOST_NQN` in the environment, or `set_default_host_nqn()`, falling back to the old constant so nothing existing changes.

  This matters because the host NQN is the one identity NVMe carries on its own. stormbootx composes `nqn.…:host-<tag>` from SMBIOS and presents it on every connect, which is how the appliance knows which machine is asking before anything else exists — and until now Linux then reconnected anonymously, so the appliance saw one machine become a nameless second initiator halfway through its own boot. `rd.stormblock.hostnqn=` carries the name firmware already composed; the format stays in stormbootx and nothing re-derives it.

- **feat(netboot): a diskless node can reach its root.** The image's kernel command line said `rd.stormblock.slab=/dev/sda`, so a machine that had just streamed its kernel over NVMe/TCP went looking for its slab on a local disk — `bad slab magic`, then `root device /dev/ublkb0 not found after 30s`, then an initramfs shell. `rd.stormblock.boothost=<appliance>` with `rd.stormblock.tag=<tag>` claims that machine's image and uses the namespace it names as the slab; `rd.stormblock.slab=` now also takes an `nvme-tcp://` URI directly. `open_one_drive` has parsed fabric URIs since #73, so only *where the slab is* differs and the rest of the boot is the local path unchanged. Two things blocked it: the init waited for the slab to appear as a device file, which a URI never will, and a local-mode boot skipped networking entirely, which a remote slab cannot do.
- **feat:** `stormblock boot-claim --boothost <url> --tag <tag>` prints the attach URI on stdout and diagnostics on stderr, so it substitutes straight into `--slab`. It retries a restarting appliance and stops immediately on a 404 naming the synonym to create. `--tag` is required and deliberately not discovered: stormbootx reads the identity from SMBIOS and claims on it before Linux exists, so this takes that name handed down rather than implementing it a second time (stormbootx#7 widens it past Dell).

- **fix(initramfs): the uplink is chosen by carrier and speed, not by enumeration order.** It took the first non-loopback interface. "First" is a kernel enumeration order, not a statement about which port has a cable in it: on a Dell R230 booting over NVMe/TCP it picked `eth0` of a two-port Mellanox while the cable was in `eth1`, bridged the dead port, and sat in DHCP for four minutes before falling to link-local — with the hostname derived from the dead port's MAC. stormbootx, a stage earlier and with no drivers at all, had already enumerated the same four NICs, filtered to link up and confirmed one *answered* before committing; running after Linux has enumerated the same hardware, this should not know less than the firmware did.

  Every physical port is brought up first (carrier cannot be read from a down interface), the link is given time to negotiate — ending as soon as anything reports carrier, so a fast link does not wait for a slow one — and the candidates are ordered fastest first. DHCP then runs over each in turn: carrier says a cable is in the port, not that the port reaches a DHCP server, so the lease is the real test and failing it moves to the next candidate instead of falling to link-local with three good ports untried. Link-local remains the last resort, and now names every port that was tried.
- **test:** `tests/initramfs-nic-selection.sh` runs the shipped selection against a fake `/sys/class/net`, extracted from the generated init between markers so the test cannot drift from what runs. Covers the R230 layout, speed ordering, single port, no carrier anywhere, loopback and bridges, and an unreadable speed.

## [v13.5.0] — 2026-09-05

### 2026-09-05
- **fix:** The release download reads an aligned window into a `DmaBuf` and returns the slice asked for. A byte range from an HTTP client is arbitrary in offset, length and buffer address, and the volume underneath may be a device opened `O_DIRECT` where all three must be block multiples — so `curl -r 4096-4103` against a published release returned EINVAL.
- **fix:** `DriveError::is_media_failure()` — EINVAL, `NotAligned`, `BufferTooSmall`, `NoSpace` and `ReadOnly` are the request being refused, not the media going away, and `mark_failed` leaves the leg alone for them. The marking is sticky and persisted, so without this a bad range request took a sealed 11 GB release offline across restarts. Same reasoning as #92.
- **feat:** `POST /api/v1/volumes/{id}/legs/clear` — try a volume's failed legs again. Clears the markings and reads the volume to prove it; anything still broken marks itself again and the response says which slabs came back.
- **fix:** A data slab's metadata region is sized from the drive, not from a flat 4 MiB. A volume record carries its whole extent map, so what the region must hold scales with the slots the slab can hand out — an 11 GB volume is ~11k extents on its own. `POST /api/v1/slabs` and `stormblock slab format --role data` both use `auto_metadata_bytes` now; the CLI previously reserved **nothing at all** for a data slab.
- **fix:** A failed metadata persist is no longer a `warn!` the operation ignores. `persist()` reports every copy that failed, logs at `error!` as a durability fault, and records it; `persist_checked()` is the same path. Losing this quietly meant volumes were created, acknowledged, and never written — a node came back with 9 of 38 volumes and a published release that had never been on disk.
- **feat:** `GET /api/v1/slabs/durability` — whether the record is reaching the disk, and per-slab how large it encodes to against what that slab reserved.
- **fix (synonyms): re-claiming releases the clone it supersedes.** A claim
  mints a clone, and re-claiming re-points the consumer's own name at the new
  one — leaving the previous clone alive and named by nothing. It is invisible
  by construction: a clone shares every extent with its golden, so nothing runs
  short and nothing complains. Thirty-five accumulated behind a single service
  tag on forge before anyone looked.

  A consumer re-claiming is saying it is done with what it had, so the volume it
  has just stopped naming is released, along with its export — an export
  outliving its volume is a namespace answering for nothing. Deliberately timid:
  it happens only when nothing else names the volume, it is not sealed, and it
  is a clone of the same golden. Any of those failing leaves it alone and says
  so, because the cost of being wrong here is someone else's data.
- **refactor (exports): `drop_export` is shared.** Tearing an export down is not
  only something a caller asks for — releasing the volume behind it has to do
  the same.
- **fix (fat): the ESP declares the medium's sector size too (stormcos#31,
  second half).** Fixing the GPT made the partitions appear and the ESP be
  typed correctly — and it still would not mount: `FAT-fs: logical sector size
  too small for device`. The FAT builder had `const SECTOR = 512`, so an ESP
  written onto a 4096-byte device declared 512-byte sectors and no FAT driver,
  the kernel's or the firmware's, would touch it. Found, correctly typed, and
  unreadable is not better than not found.

  The sector size now comes from the device, as it does for the GPT. One
  consequence is real and correct: FAT32 needs 65525 clusters and a cluster is
  at least a sector, so at 4096 bytes a volume must be about eight times larger
  to be FAT32 — a 64 MiB ESP is now FAT16, which UEFI accepts. A test fixture
  that assumed 512-byte geometry was resized to match.
- **fix (image): the GPT is written in the block size the medium presents, not
  512 (stormcos#31).** A partition table is found at LBA 1 — one *block* in, in
  the medium's own block size. `image build` defaulted to 512-byte sectors while
  every medium it lands on presents 4096, so the header was written at byte 512
  and every reader looked at byte 4096, found zeros, and concluded the disk had
  no partition table. The image was intact and unbootable: a PowerEdge R230
  attached `stormcos-sno-10.22` over NVMe/TCP and reported that it published no
  ESP; `blkid` saw only `PTTYPE="PMBR"` and made no partition devices.

  The default now follows the output device. `block_size` in a spec is still
  honoured — an image built for media the builder is not writing onto is a real
  case — but a spec that disagrees with the device is warned about, naming the
  byte the header will land on and the byte a reader will look at.

  An existing test asserted `block_size == 512` and had to change: it was
  pinning the default that caused this.

## [v13.4.0] — 2026-09-03

### 2026-09-03
- **docs:** README gains what a claim answers with and how a machine's image is
  chosen — a `boothost/<service-tag>` synonym, claimed in one request that
  returns both the copy-on-write clone and the `nvme-tcp://` URI reaching it —
  and why that mapping does not belong in DHCP.
- **feat (synonyms): a claim returns the tuple that reaches the clone.**
  `POST /api/v1/synonyms/{ns}/{name}/claim` answered with a volume id, a name
  and a size — nothing an initiator can act on. Firmware doing an NVMe/TCP boot
  knows a volume exists somewhere and still has to ask where, which is a second
  request from a client whose entire state machine is "get an address, attach,
  boot", and a window in which the claim is held and nothing is served.

  The response now carries `attach` — protocol, address, port, nqn, nsid and a
  ready-made `nvme-tcp://` URI — matching what sbregistry's `/v1/clones/claim`
  has always returned. An existing export is reused rather than a second one
  minted: the nsid is part of the address, and issuing a new one for a volume
  that already has an address changes it under whoever holds the old one. The
  address is the advertised one, since a wildcard listen address tells a caller
  nothing and loopback is worse.
- **fix (releases): the change list is keyed by kind *and* name.** A name alone
  is not unique — `stormblock` and seven others appear both as the binary that
  was compiled and as the golden built around it, and they change for different
  reasons. Keyed by name, one silently masked the other and the diff compared
  the wrong pair: a real 10.21→10.22 diff reported 5 changed components where
  the true answer was 7, hiding that stormblock's own binary had moved.
- **feat (releases): a component carries its version and its own notes, and a
  release can say what changed.** A manifest entry had a name, a digest and a
  commit; it now also carries `version` — the number a person reads and compares
  — and `notes`, what changed in that component since the last release that
  carried it. The three answer different questions and none substitutes for
  another: the digest says whether the bytes moved, the commit says which source
  produced them, the version is what anyone actually cites.

  `GET /api/v1/releases/{version}/changes[?since=X]` answers the question a
  release note exists for. Comparison is **by content digest**, so a component
  rebuilt from the same source to the same bytes is not a change — a rebuild is
  not news, and a list padded with things that did not move is one nobody reads
  twice. Reports changed (with from/to version, commit and digest), added,
  removed, and a count of the unchanged. Without `since` it compares against the
  release published immediately before; the first release says so rather than
  showing an empty diff.
- **feat (volume): composed disks — a per-node bootable disk is a chain of
  goldens, and costs its map.** `POST /api/v1/volumes/compose` (v13.3) made a
  volume out of goldens but not a *disk*: it had no partition table, and every
  pallet `image build` lays down is bytes, so a fleet of a hundred nodes was a
  hundred copies of the same goldens. Now everything on a disk is a golden:
  - **A pallet is a sealed volume** (`POST /api/v1/volumes/compose/pallet`,
    `VolumeManager::compose_pallet`). `PalletBuilder::content_align` places
    every member on a slab slot boundary, so a member that is already a golden
    is shared in by its extent map rather than copied; only the header and any
    inline `text` member are written. `MemberSpec::reserve` keeps a golden's
    whole span even when the manifest digests fewer bytes, so the next member
    lands after all of its slots. The result is read back and verified with
    `Pallet::read` + `verify_all` before it is sealed as `fs.kind = pallet`; a
    version left out follows the highest sealed version of that pallet name.
  - **The GPT is two goldens.** `Gpt::render` produces the head (MBR, header,
    entries) and tail (entries, backup header) as bytes; `compose_disk` mints
    them once per *layout* — named by a digest of LBA size, disk size and the
    ordered partitions — and every disk of that layout shares them. Disk and
    partition GUIDs are derived from the layout, so `root=PARTUUID=` is the
    same on every node; `fresh_guid: true` stamps a per-disk GUID at the cost
    of the two GPT slots, on the disk's own copy-on-write slots.
  - **A disk is `compose(head, partitions…, tail)`**
    (`POST /api/v1/volumes/compose/disk`). Each partition is a volume laid
    out in order on slot boundaries; the type follows what the volume is, a
    pallet's `priority`/`tries` become its GPT attributes. The disk reads back
    through the map — both GPT headers, every pallet's manifest — before it is
    returned, and reports `written_bytes: 0`.

  **The LBA size defaults to 4096**, because that is what NVMe/TCP and ublk
  present a volume at and firmware parses a GPT in the media's own block size
  (docs/pallets.md §2.4). Cutting a new version is: import the changed
  component as a golden, compose a pallet, compose the disks — nothing else is
  rewritten. `fs::disk::detect` recognises a pallet by its magic.
  `ci-compose-disk-verify.sh` checks a composed disk with `fdisk`, `blkid`, a
  real mount, the kernel bytes digesting to the file, `stormblock pallet
  verify` against the ublk device, and an OVMF boot through shim and grub.
  See docs/composed-disks.md.

### 2026-09-03
- **feat (tiering): demotion that does not drag the current image down with the
  old one.** `PlacementEngine::migrate_leg` relocates a slot and rewrites every
  map that named it — right for draining a failing drive, exactly wrong for
  tiering, because demoting last month's image would pull the slots it shares
  with this month's onto the slow drive and the current image with them.

  `ThinVolumeHandle::relocate_extent` is copy-on-write with the same data, and
  one path covers both cases because the difference falls out of the reference
  count: a **shared** extent is copied to the destination and the original left
  for whoever else names it; an **exclusive** one is copied and the last
  reference dropped, which frees it. That is the demotion rule exactly — the old
  image ends up whole on the slow tier, what the new one still uses stays on the
  fast tier, and what nothing else references gives its space back.

  `VolumeManager::retier_volume` applies it extent by extent, yielding between
  each so the volume keeps serving, and reports moved/copied/failed separately
  because those are different facts about what happened.
- **feat (releases): `demote_previous` on publish.** A new release can move the
  one it replaces down a tier in the same call. The policy lives with whoever
  publishes, since only they know whether a build supersedes the last one or
  sits beside it; absent, nothing is demoted. A replicated volume is refused
  rather than half-relocated — moving one leg of a mirror is a resync decision,
  not a tiering one.
- **feat (releases): a download honours `Range`.** A 32 GB image over one HTTP
  request is a single dropped connection away from starting over. A `bytes=`
  range now returns 206 with `Content-Range`, a `Content-Length` of the slice,
  and only the requested bytes streamed off the volume; every response carries
  `Accept-Ranges: bytes`. Open-ended (`bytes=1000-`) and suffix (`bytes=-512`)
  forms both work, an end past the image is clamped rather than refused, and a
  start past it earns 416 with `bytes */total`.

  Ignoring `Range` was legal and awful: the caller asked for a megabyte and got
  thirty-two gigabytes, which is how a stray `curl -r` filled the build box's
  tmpfs. Anything unparseable, and a multi-range request, falls back to the
  whole image rather than to a guess — answering the first of several ranges
  would be a quiet lie about what was sent.
- **feat (releases): `/api/v1/releases` — what this appliance publishes, and how
  to get it.** An image on a shelf is not a release. A release is a version
  someone can find, a link they can pull it from, a manifest saying what went
  into it, and notes saying what changed; the surface serves all four.

  - `GET /api/v1/releases` — the index, newest first, with sizes and links.
  - `GET /api/v1/releases/index.html` — the same for a browser, because a
    download link nobody can click is not much of a link.
  - `GET /api/v1/releases/{version}` — the record, `/manifest`, `/notes`.
  - `GET /api/v1/releases/{version}/image.img` — the image itself.
  - `POST` publishes, `DELETE` withdraws.

  **Publishing copies nothing.** A release names a volume the engine already
  holds and the download streams straight out of it in 4 MiB chunks, so what a
  caller pulls is the image being served over NVMe/TCP at that moment rather
  than a copy that may have drifted from it. Withdrawing a release removes the
  record and leaves the volume alone: "stop offering this" and "destroy this"
  are different decisions and only one is reversible.

  The index survives a restart (`releases.json`, written temp-and-rename beside
  the volume metadata). A version is validated where it is published, since it
  becomes a URL path segment and a filename.
- **fix (exports): an NVMe-oF export survives a restart, with its namespace id
  intact.** Exports lived only in memory, so an engine that restarted stopped
  answering at addresses consumers had already written down — and firmware
  booting over NVMe/TCP has the subsystem and namespace baked into its
  configuration. The table is now written to `exports.json` beside the volume
  metadata (temp file and rename, so a crash cannot truncate it) and re-wired
  into the target at startup.

  **The namespace id is restored, not reassigned.** Handing a volume the next
  free nsid on restart would be a silent renumbering, and everything that
  attached by the old one would come back pointing at a different volume or at
  nothing. The number is part of the address, so it is part of the record.

  A volume that did not come back leaves its export recorded and `pending`
  rather than dropping it: an address that is temporarily unserved is a
  different thing from one that was withdrawn, and only one of them should be
  forgotten. Verified on forge: an export created, the service restarted, and a
  remote initiator read the image back byte-identical over the same nsid.

## [v13.3.3] — 2026-09-02

### 2026-09-02
- **feat (mgmt): the engine says at startup what consumers will be told to
  dial, and whether that was a guess.** A derived advertised address is a
  guess on a multi-homed node — forge reaches the world through one interface
  and serves its consumers on another — and a silent guess is what makes this
  class of problem expensive. The line names the address and, when it came
  from the default route, names `management.advertised_addr` as the knob that
  settles it. **Set it explicitly on any node whose consumers are not on the
  default route**: a storage fabric usually is not.

## [v13.3.2] — 2026-09-02

### 2026-09-02
- **fix (mgmt): an attach tells a remote initiator *this node's* address, not
  loopback.** Found testing on forge: with the targets on `0.0.0.0` and no
  `advertised_addr` — the ordinary configuration for a node that serves the
  network — an attach answered `{"traddr": "127.0.0.1"}`, which is not merely
  unhelpful to a remote initiator, it names the initiator's own machine. The
  wildcard case now answers the address this node reaches other machines from,
  and loopback only where there is no route at all. No packet is sent to find
  it: connecting a UDP socket picks a route and binds a source address, and
  the address it is pointed at is TEST-NET-1.

## [v13.3.1] — 2026-09-02

### 2026-09-02
- **fix (api): a plain create needs a slab, not an `array_id`.** Driving the
  built binary rather than the in-process router, a node whose drive carried a
  slab adopted at startup refused `POST /api/v1/volumes {"name","size"}` —
  the one request every consumer sends — with *array_id is required*. An array
  binding is legacy: a volume's extents pick their own slabs. The create now
  needs somewhere to pick from and nothing else, and a node with no slabs at
  all says **that**, instead of naming a parameter that would not have helped.
- **test: the engine as a process** (`tests/integration_engine_e2e.rs`,
  opt-in via `STORMBLOCK_BIN`). Every other test builds an `AppState`
  in-process and calls the router, which skips config parsing, drive adoption
  and every CLI default — exactly where the above hid. Tests that agree with
  each other prove nothing.
- **verified on real hardware:** #92's write path, end to end on dev.g8.lo
  (Fedora 6.17.1) — engine over a `role=data` slab, volume created, attached
  nvme-tcp, `nvme connect` from the host kernel, `dd` writes at several
  offsets and block sizes all succeed, and 1 MiB of random data written
  through the initiator compares equal on read-back. The seal guard, the
  synonym surface (`?since`, `If-None-Match` → 304) and `claim` were exercised
  against the same running engine.

## [v13.3.0] — 2026-09-02

### 2026-09-02
- **feat (volume): writes go to a clone, never to the golden — enforced at the
  attach.** A golden is the master copy and is sealed, so a read-write attach
  of one is now refused with the way forward in the message (clone it, or
  attach `mode=ro`), rather than letting a guest boot onto storage that
  answers every write with a refusal. `POST /api/v1/volumes/{id}/attach` takes
  `mode` (`rw` default, `ro`); `ro` is an assertion about intent, not a
  transport lock — the engine's own gate is what refuses the write, and it
  answers "write protected" when it does.
- **feat (volume): `POST /api/v1/synonyms/{ns}/{name}/claim`.** What a
  consumer wants from a name is not the golden it resolves to but a
  copy-on-write clone of it, with its own filesystem identity, costing nothing
  until written. A claim resolves, clones, and binds a name to the clone in
  the caller's own namespace — one golden behind many consumers, each holding
  a name of its own, each writing only to its own clone. A second claim
  re-points that consumer's name at its new clone. Claiming an unsealed target
  is refused unless `unsealed_ok=true`: an unsealed volume may be changing
  under the copy, which is the caller's consistency question to own out loud.

## [v13.2.0] — 2026-09-02

### 2026-09-02
- **feat (volume): synonyms — a stable name that points at a volume, and can
  be re-pointed at a new version.** A consumer refers to storage by a name it
  chose once; what the name should mean changes when a golden is imported or a
  version rolled back, and nothing carried that. `/api/v1/synonyms` is the
  binding, kept apart from the volume on purpose — a volume is extents, a
  synonym is a pointer, so dropping a name never touches data, and deleting a
  volume a name still points at is refused (`force=true` to leave it dangling
  knowingly, since a dangling name fails as *a machine does not boot*).
  Namespaced (`images/nginx`; a bare name is the `default` namespace) and
  persisted as `<data_dir>/synonyms.json`.

  **The version is how a client knows.** Every re-point bumps a monotonic
  `version` and pushes the old target onto a capped history; `?since=N`
  answers `changed: true|false` with the current target in the same round
  trip, and the same question in HTTP spelling — `If-None-Match: "N"` against
  the version-as-ETag — answers 304. A rollback goes *forward* in version: a
  client that saw the bad publish has to see a change when it is undone.

  A target is a volume on this node or a URI another node serves
  (`nvme-tcp://…`), and resolution says which, so a caller learns it is being
  sent off-node rather than finding out when the I/O is slow. Resolution also
  reports what the target is right now (size, `sealed`, `access`, `role`).
  Synonyms resolve wherever a volume is named by id or name, and the volume
  manager is asked first, so a synonym can never shadow a real volume.

## [v13.1.0] — 2026-09-02

### 2026-09-02
- **fix (slabs): a formatted slab is registered as one that keeps its own
  record.** `POST /api/v1/slabs` added the slab to the registry and stopped
  there, so nothing ever wrote the volume record into the region the slab had
  just reserved for it. Only adoption did that — which meant a slab formatted
  through the API held volumes that vanished on the next restart. Verified on
  forge: two 32 GB images imported, the service restarted, and both came back
  adopted from the drives with their content byte-identical.
- **fix (volume): an adopted volume keeps the role of the slab it lives in.**
  Adoption rebuilt handles with the default placement policy, so a volume
  adopted out of a data slab came back as `system` and could not allocate into
  the slab it was sitting in. It now derives the role from where its extents
  actually are — the same rule `restore` uses and for the same reason (#88).
- **fix (#92, #93): a volume is created where the node actually has slabs.**
  `PlacementPolicy::default()` is `SlabRole::System`, and nothing between
  `POST /api/v1/volumes` (or `/volumes/import`) and `create_volume_with` asked
  the node what it has — so on a registry box, whose drives carry only
  `role=data` slabs, every volume was created system-side. The create
  succeeded, because a thin create allocates nothing, and then every write
  failed at the first allocation with `no space: no system slab apart from 0
  domain(s)`: #93 as the import job reports it, #92 as an NVMe initiator sees
  it (reads work — unallocated extents read as zeros — and every write at
  every offset fails, with buffered writes lying until flush). The role is now
  settled once at create: `CreateOptions.role` is optional, so "the caller did
  not say" is distinguishable from "the caller said system", and
  `SlabRegistry::default_role()` answers the first case with the role the node
  can reach. The boundary itself is unchanged and still hard (#88).
  `ImportSpec` and `POST /api/v1/volumes` both take an explicit `role`, and a
  create reports the role it was really placed in.
- **fix (#92): out of space is not a media error.** The failed write came back
  as `sct 0x2 / sc 0x81` — *unrecovered read error*, on a write, for a volume
  with nothing wrong with its media, which sends an operator to the drive.
  `DriveError::NoSpace` carries the real reason out of the engine: NVMe
  answers Capacity Exceeded (generic 0x81, ENOSPC at the initiator), iSCSI
  answers DATA PROTECT / space allocation failed (0x27/0x07), and a genuine
  write failure is a write fault (media 0x80) rather than a read error.
- **feat (volume): `access` — read-write or read-only, at any point in a
  volume's life.** Sealing was the only way to stop a volume taking writes,
  and it is the wrong lever: sealing says what a volume *is*, the master copy
  clones descend from. `Access` (`rw`/`ro`) is a setting on an ordinary clone,
  it moves both ways, and it is persisted (metadata **V6**; a V5 record loads
  `rw`). Sealed still wins — a sealed volume is read-only whatever its access
  says, and unsealing does not silently make a read-only volume writable — so
  the two are reported separately: `access` is the setting, `writable` is
  whether a write would land. `GET`/`PUT /api/v1/volumes/{id}/access`, both
  fields on every volume response, `spec.access` and `status.writable` on the
  kube Volume. A refusal says which gate closed it: NVMe answers "namespace is
  write protected" (command-specific 0x20), iSCSI answers DATA PROTECT — which
  is also what `write_protected()` should always have been rather than ILLEGAL
  REQUEST, since initiators retry a bad command and a protected medium
  differently.
- **fix (volume): an empty manager no longer overwrites a record of real
  storage.** Knowing about no volumes is not the same as there being none. A
  restart that came up before its slabs were attached held nothing, and the
  next persist replaced a two-volume record with an empty one — the extents
  survived in the slot tables, but nothing was left to say which volume they
  belonged to or what it was called. `persist` now refuses to write an empty
  set over a non-empty record and says why.
- **feat (drives): the engine adopts the storage on its configured drives at
  startup.** Slabs were only ever registered by an explicit call, so an
  appliance whose drives *are* its storage pool came back from a restart with
  the pool invisible — and the only other way to register a slab is to format
  it, which is the wrong answer to "where did my volumes go".
- **feat (nvmeof): `export_drives` — do not publish the storage pool raw.**
  Publishing every configured drive as a namespace is right when the drives are
  what the node serves, and wrong when they are the pool it allocates from:
  there it hands every initiator an unmanaged second writer beside the volume
  exports that are the intended door. Defaults to true, so nothing changes for
  the file-per-image layout; forge sets it false.
- **fix (config): a command-line override no longer drops the rest of the
  `[nvmeof]` section.** It rebuilt the struct field by field, silently
  discarding everything the overrides did not mention, which is why a `nqn` set
  in the config file appeared to do nothing whenever the command line touched
  that section at all.
- **feat (slabs): `POST /api/v1/slabs` takes `metadata_bytes`, and a `data`
  slab reserves a region by default.** A slab with no metadata region cannot
  record what volumes are on it, so that statement lives only wherever the
  engine happened to keep it — and storage that arrived as a drive has no such
  place. **Not yet verified end to end:** forge still comes back from a restart
  with its slabs adopted and no volume records, so the write half of this is
  unfinished.
- **feat (volume): `POST /api/v1/volumes/{id}/tier` moves a volume between
  tiers, online.** The newest image belongs on the fastest drive and last
  month's does not. Every extent not already on a slab of the target tier is
  migrated to one, one extent per lock cycle so the volume keeps serving while
  it moves; the id, name, contents and exports are unchanged. The destination
  must match the volume's *role* as well as the tier — a data volume is not
  demoted onto a system slab, because the roles say different things about what
  an install may erase. Shared extents follow correctly: `migrate_leg` rewrites
  every map that named the old slot, so a golden and the disks composed from it
  move together rather than being torn apart.

  Measured on forge: 5328 extents of a 32 GB image moved from an 800 GB SSD to
  a 2 TB spinning drive, zero failures, and the image read back byte-identical.
- **feat (volume): the create API can place a volume by role.**
  `POST /api/v1/volumes` gains `role` (`system` or `data`, default `system`).
  `CreateOptions::in_role` existed in the library and nothing could reach it,
  so an appliance whose slabs are all `data` — content meant to outlive a
  rebuild of the box — could not create a volume at all: every request asked
  for a system slab and found none. The response now reports the role the
  volume actually has rather than the constant `system`.
- **fix (drive): a whole-drive slab is discovered.** `slabs_in_partitions`
  read a GPT and looked inside partitions, so a drive that is *itself* a slab —
  what `POST /api/v1/slabs` on a plain device produces — was found by nothing.
  A store built that way survived exactly as long as the process that made it.
- **fix (volume): an adopted slab keeps its own record.** Adoption now marks a
  slab with a metadata region as one this manager persists into. Storage that
  arrived as a disk has no data directory of its own, and a store whose contents
  live only in the running process is not a store.
- **feat (drives): adopt the storage already on a drive.**
  `POST /api/v1/drives/{id}/adopt` opens every slab in a drive's partitions and
  restores the volumes they describe, without writing anything. An appliance
  handed a whole-disk image could serve it as a namespace and do nothing else
  with it — the goldens inside are volumes in a slab in one of its partitions,
  and nothing had opened them, so an image's contents could only be reached by
  booting a node from it. Measured on forge: `stormcos-sno-10.21.img` yielded
  its data and system slabs and **102 volumes** in about six seconds, and the
  51 goldens among them became composable.

  A slab whose slot size disagrees with the engine's extent size is refused,
  naming both. Adoption is otherwise a door into the engine from a disk someone
  else formatted, and that mismatch is exactly the defect that corrupted the
  serving path.

  Safe to repeat: a slab already attached and a volume already known are counted
  and left alone. Adoption lasts for the run — it is an action against a drive
  the engine has open, not a change to what it is configured to hold.
- **refactor (drive): slab discovery moves into the library** as
  `drive::discover::slabs_in_partitions`, so the management API and the
  `boot-local` path find slabs the same way rather than one of them having a
  private copy.
- **feat (volume): compose a volume out of other volumes — a disk that is a
  *list of* goldens rather than a copy of them.** `POST /api/v1/volumes/compose`
  takes a name and a list of `{volume, at}` components and builds an extent map
  that shares their slab slots. Nothing is read and nothing is written: what it
  costs is the map. Copy-on-write already covers the rest — a consumer that
  writes to a composed disk gets its own slot for what it changed and keeps
  sharing everything else, so one golden is safe to hand to a fleet.

  A snapshot was this with one source and no offset (`clone_volume_map`); the
  missing piece was placing several sources at several offsets, now
  `GlobalExtentMap::gather_into`. Offsets must be slot-aligned, because an
  extent map cannot express anything else and would silently place the
  component at the slot below; components may not overlap, because each would
  believe it owned the shared extent. Both are refused with the offending pair
  named.

  What it is for: a stormcos image lands every golden twice today, once into a
  pallet partition and once into the slab — 8.7 GB of partitions and 2.3 GB of
  slab for about 2.4 GB of distinct content. Composed, a fleet is one set of
  goldens and one small map per node, and cutting a version writes maps instead
  of gigabytes.
- **feat (nvmeof): every configured drive is a namespace, in config order.**
  Only the first was exported, and only when there was exactly one — a second
  drive was reachable by no initiator at all, so the only way to put content on
  an appliance was to build it elsewhere and copy the finished file over.
  Namespace *n* is now the *n*th drive in the configuration, from 1, and each
  is logged with its path and size at startup because that ordering is the only
  contract an initiator has for telling them apart. This is what lets a drive
  be created on the appliance that will serve it, attached from the build box,
  written in place, and detached — with `image build --out <device>` above, the
  bytes never leave the machine that owns them.
- **feat (image): `image build --out` accepts a block device and writes the
  disk in place.** The point is where the device can come from: an appliance
  exports a drive over NVMe/TCP, the build box attaches it, and the image is
  built onto the machine that will serve it — there is no 32 GB file to copy
  afterwards. Previously `--out` unlinked whatever was already at the path,
  which for a device node deletes the *node*; the next open then created an
  ordinary file under `/dev`, and the build succeeded while serving nothing.
  A device is now opened as it is found, its size checked rather than
  extended (`TooSmall` names both), and the file path keeps the sparse-create
  behaviour it had. A device is left as found outside the regions the image
  writes, so a byte-for-byte reproducible image wants one nothing has written
  yet — which is what an appliance's freshly created sparse drive is.

### 2026-09-02
- **fix (serving): a volume extent is a slab slot, and the server was sizing
  it as neither.** `stormblock --config` built its `VolumeManager` with
  `DEFAULT_EXTENT_SIZE` (4 MiB) while slabs are formatted with
  `DEFAULT_SLOT_SIZE` (1 MiB). The volume layer divides an offset by that
  value to choose an extent and hands the remainder to the slab as an offset
  *within one slot* — so with a 4 MiB extent size, extent 0 was written across
  physical slots 0-3, extent 1 across 4-7, and each extent's overflow
  overwrote the next three. Every write was acknowledged. The volume read back
  with whole megabytes of zeros and of other extents' data scattered through
  it, and the damage only appeared once more than one extent had been written,
  which is why a small write looked fine and a 32 GB image did not.
  The serving path was the only one affected: `boot-local` and `image build`
  take their extent size from the slab they opened, so every image this engine
  built was correct while everything it served over NVMe/TCP was not. The
  server now takes its extent size from `drive::slab::DEFAULT_SLOT_SIZE`, and
  the pool-pressure watcher uses the same value rather than a second constant.
- **fix (slab): an offset past the end of a slot is refused, not aliased into
  the next one.** `slot_device_and_offset` bounds-checked the slot index but
  not the offset inside it, so `slot 1 + slot_size` and `slot 2 + 0` resolved
  to the same address — which is what turned the extent-size mismatch above
  into silent cross-extent corruption instead of a failed write. Any caller
  whose extent size disagrees with the slab's slot size now gets an error
  naming both.
- **fix (tests): `integration_image` did not compile.** It asserted on
  `VolumeReport::allocated`; the field is `allocated_bytes`. Introduced with
  feb3fd3, and it took the whole test binary with it — 686 tests now build and
  pass.

### 2026-09-01
- **fix:** **a whole-disk slab path yields every slab in the GPT** (#88
  follow-on), not the first that opens. A node boots with the disk on its
  command line, not a partition — `rd.stormblock.slab=/dev/sda` — and the data
  slab is allocated first so that growing the system slab across a release
  cannot move the partition holding the node's identity. That ordering made
  "first slab found" the data slab: a node attached identity storage, looked
  for `stormblock.volume=stormpump` inside it, and had no root device. The
  failure read as a missing volume rather than as the wrong partition, which
  is the kind of thing that sends you looking in entirely the wrong place.
  One path can now produce several slabs, so the per-slab metadata reporting
  zips against the source path recorded per slab rather than against the paths
  given, which are no longer 1:1 with the slabs opened. Unblocks
  glennswest/stormpump#12.

- **feat:** **a clone can cross the slab-role boundary, as a copy** (#88
  follow-on). A copy-on-write clone shares its source's slots, so a clone is
  only as durable as the slab its source is in — cloning a *system* golden
  gives a system volume however it is named, and an install replaces every
  extent it never wrote. Sharing is what makes clones free and sharing is
  what ties them to a partition; they are the same property, so the crossing
  has no cheap form. `POST /api/v1/volumes/{id}/clone` now takes
  `{"role": "data"}` and performs a real copy — holes not copied, lineage
  recorded, its own filesystem UUID — that shares nothing with its source and
  survives that source's slab being reformatted. Within a role, and by
  default, cloning is the ordinary free copy-on-write.
- **feat:** every volume reports `role` (`system` or `data`) — on
  `/api/v1/volumes`, and on the `Volume` kube resource as `spec.role` plus a
  `storm.io/slab-role` label, so `kubectl get volumes -l
  storm.io/slab-role=data` is a check. A clone is in its source's half
  whatever it is called, so the name is not evidence; this makes "is the
  volume I meant to be durable actually in the data slab?" a question with an
  answer.
- **docs:** `docs/images.md` §2a2 — why the blank a `-data` volume clones from
  has to be in the data slab, with what the extent map looks like when it is
  not. In an image spec the mistake is unspellable (each slab is filled with
  only itself attached); at runtime it was silent, and now it is neither.
- **fix:** an image spec that names a section the builder does not know is
  **refused**, not ignored (#81). `[[slab.clone]]` where `[[slab.golden]]` was
  meant built cleanly, reported success, and produced an image with two
  volumes missing; the symptom arrived one image, one copy and one boot later
  as a root device that never appeared, pointing at the mount list rather than
  at the spec. A spec is hand-edited and has no schema anywhere else. The cost
  of silence is higher now that `[data_slab]` exists: a misspelt section there
  puts the node's identity back in the partition an install replaces.
- **fix:** `evacuate_slab` **skips** an extent it cannot move instead of
  stopping at it, and returns which ones were left behind and why (#67). The
  comment said "skip this extent to avoid infinite loop" and the code broke
  out of the loop — the worst behaviour available for the case the call
  exists to serve, since one unreadable extent abandoned everything still
  readable on a failing drive. Skipping is also what actually avoids the
  loop: a failed extent is still in the GEM on the next pass.
- **fix(test):** the `/v1` attach tests pin the transport to nvme-tcp. The
  local ublk fast path is on by default, so `v1_rw_attach_only_on_master`
  answered `ublk` on any Linux host with `ublk_drv` loaded and `nvme_tcp` on
  one without — it was measuring the build host, not the contract.

## [v13.0.0] — 2026-09-01

### Added
- **A node's mutable storage is two slabs, and an install replaces only one of
  them (#88).** Tier-0 — the node CA private key, the apiserver serving cert
  and the **ServiceAccount token signing key** — sat in the same slab as the
  goldens, so anything that reformatted the slab to replace the goldens
  re-minted the node's identity. A re-minted signing key invalidates every
  ServiceAccount token in the cluster, and the node comes up looking healthy.
  `[data_slab]` in an image spec is a second slab partition with its own GPT
  type GUID (`7D3E5A91-6C24-4B8F-A05D-2E9147BC6F38`) and a role byte in its
  header. It is allocated *before* the system slab, which is the half that
  says `rest` and the half an image replaces, so growing one across a release
  does not move the other.
- `stormblock slab format --role data` and `POST /api/v1/slabs
  {"role":"data"}`. Both refuse to overwrite an existing data slab unless that
  same request says `data` — the role is asked of the device, since a caller
  supplies a path and a path proves nothing.
- `role` on `/api/v1/slabs`, `/api/v1/drives/{id}/slabs`, the `Slab` kube
  resource (`spec.role` and the `storm.io/slab-role` label) and `image
  inspect`.
- `VolumeManager::persist_to_slabs`, `metadata_slabs`, `is_metadata_slab`;
  `CreateOptions::in_role`; `SlabFormat::with_role`; `Slab::role` / `is_data`;
  `SlabRegistry::role_of`, `best_slab_for_tier_in_role`,
  `distinct_domains_with_space_in_role`.

### Fixed
- **`boot-local --local-disk` no longer formats a data slab.** A reinstall is
  "boot a fresh image and flow over onto the disk the previous install was
  on", and that disk held tier-0. The target is now judged by what is on it —
  the GPT type of any partition, then each slab's own header — and refused by
  name. A flow-over also never migrates a data slab's extents onto the system
  disk, which would put identity back in the half the next image replaces.
- An ISO conversion drops the data slab along with the system slab; it was
  carrying an empty partition into every installer image.

### Changed
- **Each slab carries its own `volumes.dat`.** The data slab's record of
  itself has to survive the system slab being replaced, so it cannot live in
  the system slab. A boot given several slabs reads each one's copy and merges
  them; each volume is written back to the slab its extents are on. A slab
  with no copy of its own is the older single-document arrangement, paired
  positionally as before.
- **The slab role is a hard allocation boundary.** A system volume never takes
  a slot in a data slab and a data volume never takes one in a system slab,
  and clones inherit the role from their source — otherwise the split leaks
  one copy-on-write extent at a time, which is the same loss more slowly. A
  volume's role is derived at restore from where its extents already are, so
  there is no metadata version to bump and no way for the record and the
  placement to disagree.

### Breaking
- `PlacementPolicy` gains a `role` field; struct literals need
  `..Default::default()`.
- `SlabRegistry::best_slab_for_tier_apart_from` takes a `SlabRole`.
  `best_slab_for_tier`, `best_slab` and `distinct_domains_with_space` now
  consider system slabs only; the `_in_role` variants are the general form.
- `VolumeManager::persist_to_slab` still works and now sets a one-element
  list; `metadata_slab()` returns the first of several.

### Documentation
- `docs/images.md` §2a1 — why the split is a partition boundary, what is
  enforced rather than documented, and where the blank a `-data` volume clones
  from has to live.

### Also in this release

### 2026-08-31
- **fix(ublk):** an export is not created until its device node exists. The
  id arrives at ADD_DEV but the block device only appears at START_DEV — a
  ~60 ms gap — and the attach API returned the path in between, so a
  hypervisor spawned against it died at "Could not open /dev/ublkbN" while
  the log said the export was created. Bounded wait for the node, and a
  refusal that names the volume if it never appears.

### 2026-08-31
- **feat(initramfs):** the node comes up **on a bridge** (`stormbr0`, with the
  uplink as a port), because a VM's NIC is a tap and a tap has to hang off
  something. Without it the only options are NAT — a private network the LAN
  cannot reach — or macvtap, which deliberately stops the node talking to its
  own guests. **With a fallback**: if any part of it fails the uplink is left
  as it was and the boot carries on with plain DHCP, because a node with no VM
  networking is a node and a node with no networking is a recovery job. The
  node's name still comes from the *uplink's* MAC: a bridge takes a random
  address until it has a port, so naming a machine after it would rename it
  every boot.
- **feat:** `POST /api/v1/volumes/{id}/cidata` — make a volume a **cloud-init
  seed**, as vfat with the label cloud-init actually looks for. The medium is
  the contract: NoCloud wants vfat or ISO 9660 labelled `cidata`/`CIDATA`, and
  an ext4 volume with the same label and the same files is not picked up —
  which presents inside the guest as `Did not find any data source, searched
  classes: ()` with the disk sitting right there. vfat rather than ISO because
  this engine already writes FAT with real long-name entries (`meta-data` does
  not fit 8.3) and a seed is per VM and writable, which an ISO is not.
  `image::fat::format_from_files` writes a set of in-memory files into the root
  of a labelled volume, with nothing staged on the node.
- **feat:** a **raw image imports straight off the wire**, with nothing staged.
  Raw is sequential, so spooling it to `<data_dir>/imports/` only meant needing
  room for the image's whole *virtual* size on a node about to store just the
  parts that are used — a 32 GB image with 9 GB in it failed with ENOSPC while
  the volume it was headed for had room three times over. The body is consumed
  through a bounded channel (backpressure: a slow disk slows the download), and
  only non-zero windows are written, so a sparse image still costs what it
  uses. qcow2 and VMDK still stage — their decoders seek.
- **feat:** clone a volume by **name** as well as by uuid. A golden is named by
  everything that references it, and nobody carries the uuid around.

### 2026-08-30
- **fix:** a ublk export lets the **kernel** assign its device number. It asked
  for `/dev/ublkb0`, then `1`, from a counter that starts at zero in a fresh
  process — on a node already serving 39 devices from boot — and a *requested*
  id makes `UblkServer` send STOP_DEV and DEL_DEV first. So the first API
  attach on a booted node deleted `/dev/ublkb0` out from under the filesystem
  mounted on it: on the machine this was found on, `/var/log/pods` went to
  "lost async page write", the kernel shut the filesystem down, and every later
  write returned EIO — while nothing said a block device had been deleted.
- **fix:** this node's name comes from the **kernel** when nothing else
  supplies one. Nothing exports `HOSTNAME` but a login shell, so a stormblock
  started by an init system called itself `localhost` on a node named
  `storm-2c91b3`, and every local attach failed with what read as a transport
  error. Both copies of the fallback are now one function — two copies is how
  `/v1` and the attach path came to disagree about the node's own name.
- **fix:** `management.ublk_transport` is **on by default**. Every guard that
  makes a local attach safe is checked at the call site — the volume must be
  backed here and the request must name this node — so the flag guarded
  nothing those did not, while its absence produced `409 Conflict: ublk is a
  local device …, or ublk_transport is off` on a node already serving 39 ublk
  devices. Where `ublk_drv` is missing the engine still falls back to nvme-tcp,
  which is what makes the default safe.
  Both found by a VM that would not start on a real node.

## [v12.4.0] — 2026-08-28

### 2026-08-28
- **feat:** Whole-disk goldens. `fs/disk.rs` recognises a GPT or MBR
  partition table and an ISO 9660 image on a volume (`fs.kind = gpt | mbr |
  iso9660`, `uuid` = disk GUID / MBR signature) — `seal` needs no `force`
  for a VM disk — and every clone of a `gpt`/`mbr` golden gets a fresh
  **disk identity** (both GPT headers re-CRC'd; MBR signature) so clones
  attached to one host do not collide on PARTUUID. An ISO has nothing to
  stamp and is left alone. What is *inside* the partitions stays the
  guest's job (cloud-init / sysprep).
- **feat:** Disk-image readers (`image/decode/`): **qcow2** (v2/v3, zero
  clusters, zlib-compressed clusters; backing files, external data files,
  extended L2 and zstd refused by name), **VMDK** (monolithicSparse,
  streamOptimized with compressed grains and the footer directory, and the
  text descriptor with FLAT/SPARSE extents), and the VMDK read straight
  out of an **OVA** (ustar walk, no extraction). Detected by magic, never
  by extension — a cloud image called `.img` is a qcow2. `[[slab.golden]]
  from=` accepts all of them.
- **feat:** `POST /api/v1/volumes/import {name, file|url, format?,
  redundancy?, size?, seal?}` — an async job (`GET …/import/{id}` for
  progress) that streams a URL to `<data_dir>/imports/` (never in memory),
  writes only the clusters the image carries, and seals the result with
  its disk shape recorded. This is how a cloud image, a VM export or an ISO
  becomes a golden. `http::Client::get_to_file` streams the download.
- **feat:** The image build report carries `sealed` and `fs_uuid` per
  volume, and stamps a disk identity on the first clone of a disk golden.

## [v12.3.0] — 2026-08-28

### 2026-08-28
- **feat:** Kubernetes-shaped resources served by the engine (#80):
  `/apis/storage.storm.io/v1/{volumes,slabs,drives,nodes}` in the
  `apiVersion/kind/metadata/spec/status` shape, API discovery at `/apis`,
  `/apis/storage.storm.io` and `/apis/storage.storm.io/v1`
  (APIResourceList), `labelSelector`, `?watch=1` as a newline-delimited
  `{type, object}` stream, Kubernetes `Status` error bodies. Writes:
  `PATCH volumes/{name}` `spec.{redundancy,sealed,retention,resync}`,
  `DELETE volumes/{name}` (refused while exported), `PATCH drives/{name}`
  `spec.{labels,drain}`. `metadata.name` is the uuid; the human name is
  `spec.name` / label `storm.io/name`; get accepts either. Projections of
  the state the REST API serves — no second store. stormdrive serves
  `drives`/`enclosures` in the same group.

## [v12.2.0] — 2026-08-28

### 2026-08-28
- **feat:** Dependency cut (#79). `src/http.rs` — a pooled HTTP(S) client on
  `hyper-util` + `hyper-rustls`, the subset of `reqwest` the engine used
  (`post/get/put/delete`, `json`, `send`, `status`, `json`, `text`, a
  timeout, an extra CA) — replaces `reqwest` in cluster RPCs, heartbeats,
  replication, migration and the StormFS announce (`reqwest` stays a
  dev-dependency for tests). `mgmt/metrics.rs` — an in-house `metrics`
  recorder that renders the Prometheus exposition format on the axum route
  replaces `metrics-exporter-prometheus`. `toml` → `basic-toml`. The
  embedded management UI (`ui`) is **off by default**: the engine serves
  an API, stormview is the UI. Measured with `cargo tree -e normal`:
  default build 335 → 212 crates, `mikrotik,nvmeof` 262 → 186,
  `Cargo.lock` 384 → 354.
- **fix:** The rustls crypto provider is installed explicitly
  (`http::ensure_crypto_provider`), so a build that has both `aws-lc-rs`
  and `ring` in its graph (any test build, via dev-dependencies) does not
  panic building a TLS config.
- **feat:** Per-drive metrics (#68) — `stormblock_drive_{healthy,
  temperature_celsius, media_errors, available_spare_pct, power_on_hours,
  capacity_bytes}{drive,serial}` sampled from every open drive at scrape
  time; `stormblock_drives_total` and `stormblock_capacity_bytes` refreshed
  at scrape rather than set once at startup. Prometheus itself runs
  elsewhere; `/metrics` is what it scrapes.
- **feat:** `stormblock image build` seals every golden it lays down and
  records its filesystem (#77), and stamps each first clone with its own
  UUID; the build report carries `sealed` and `fs_uuid`. A blank arrives
  cloneable; the claim path asserts instead of repairing.
- **feat:** Discovery beacons carry `topology` and `topology_chain` (#72),
  so `/v1/nodes/capacity` reports the chain for peers, not only the local
  node.

## [v12.1.0] — 2026-08-28

### 2026-08-28
- **feat:** Attach is a volume operation (#78) — `POST/GET/DELETE
  /api/v1/volumes/{id}/attach` serves any engine volume and returns the
  same `AttachInfo` `/v1` does: a local `ublk` device when this node is the
  one attaching and `ublk_transport` is on, `nvme_tcp` with the shared
  subsystem's NQN, address and this volume's NSID otherwise. `transport`
  may name one; a `ublk` that cannot be offered is refused (409), not
  downgraded. Idempotent; detach tears the device down and withdraws the
  namespace. A volume no longer has to have come through `/v1` to get a
  block device — the PVC path's last gap.
- **feat:** `/v1` `source: {kind: "volume", id}` falls back to an engine
  volume by id or name when the id is not a `/v1` volume, so a blank the
  image shipped or a golden sealed through `/api/v1` can be cloned from
  either door.

## [v12.0.0] — 2026-08-28

The template/volume split is gone as a *model*: a template is a volume that
has been sealed, and lineage, sealing and filesystem identity are recorded
on every volume. The `/api/v1/fstemplates` surface is unchanged in shape;
what changed underneath is that `seal` no longer makes a second volume.

### 2026-08-28
- **feat:** A template is a volume that has been sealed (#76). Lineage,
  sealing and filesystem identity are volume facts now — metadata **V5**
  records `parent`, `sealed` and `fs` (kind, journal, features, 64bit,
  metadata_csum, csum_seed, label, uuid); `create_snapshot` records the
  parent and inherits `fs`; a sealed volume refuses writes, discards and
  shrinks (`VolumeError::Sealed`). `VolumeManager::seal_volume`,
  `unseal_volume`, `set_fs_info`, `set_fs_uuid`, `parent`, `children`,
  `lineage`, `find_volume`.
- **BREAKING (behaviour):** `fs::template::seal` seals the raw volume **in
  place** instead of snapshotting it into a second volume and deleting the
  first — one template is one volume, so the `-raw` half that leaked (#47)
  no longer exists. `sealed_volume_id` is the volume that was formatted; a
  two-phase template that is still exported keeps its export, which now
  refuses writes.
- **feat:** One clone path — `fs::template::clone_volume(vm, source, spec)`
  snapshots any sealed volume, stamps a fresh filesystem UUID when the
  source carries a filesystem, fscks, and records the clone's own `fs`.
  `clone_template` is that plus template bookkeeping; the volume snapshot
  API and the /v1 `source: volume` path stamp too, so two live filesystems
  never share a UUID whichever door minted them.
- **feat:** `POST /api/v1/volumes/{id}/seal` (reads the ext superblock into
  the record; `DELETE` reopens), `POST …/{id}/clone`, `GET …/{id}/lineage`;
  `parent`, `sealed`, `fs` and a real `fs_uuid` on every volume response;
  `from_template` on `POST /api/v1/volumes` also accepts a sealed volume by
  id or name — the blank-filesystem-built-into-the-image case that was in
  neither namespace. `CloneResult.template_id` is now optional, beside
  `source`.
- **feat:** `fs::template::adopt_into_volumes` — at startup every sealed
  template's volume is marked sealed and given its `fs`, so a store written
  before V5 reads the same as one written after.

## [v11.0.0] — 2026-08-28

Major by the size of the change (the house rule), not by breakage: every
surface here is additive. This is the drive-plane half of volume-level
redundancy — a drive can be reported failing, quarantined, drained and
pulled; data spreads by failure domain after a shelf is added; the parity
write hole is bounded by a dirty-stripe log; and a policy can be re-striped.

### 2026-08-28
- **feat:** Drain over HTTP (#70 item 3) — `POST/GET/DELETE
  /api/v1/drives/{id}/drain`. `src/drain.rs` moves every leg (data and
  parity) off every slab on the device one extent at a time, locking per
  extent and yielding between, so I/O keeps flowing; slabs being drained are
  quarantined; a leg that fails to move is skipped and listed. Terminal
  `empty` = safe to remove; `stuck` keeps the quarantine. Refused for the
  slab holding the volume metadata.
- **feat:** Drive health inbound (#70 item 4) — `POST /api/v1/drives/{id}/health`
  quarantines the drive's slabs and puts them in the failed set of every
  *redundant* volume with a leg there (`VolumeManager::distrust_slab`; an
  unreplicated volume's only copy stays trusted); `failed`/`missing` or
  `drain: true` starts a drain; `healthy` lifts the quarantine.
- **feat:** `SlabRegistry` quarantine — `set_quarantined` keeps a slab out of
  every allocation path (`best_slab_for_tier`, `…_apart_from`, `best_slab`,
  `distinct_domains_with_space`, placement destinations) while leaving what
  is on it readable and writable.
- **feat:** `RebalanceStrategy::ByFailureDomain { rung }` (#71 item 3) —
  separates legs of one extent or stripe that share a domain at the rung,
  then evens allocation out across the domains.
- **feat:** Node topology as a chain (#72) — `[management].topology` sets the
  registry's node labels under every slab's domain; `/v1/nodes/capacity`
  reports `topology_chain` for the local node.
- **feat:** Dirty-stripe log (`volume/stripelog.rs`) — a parity volume with a
  data directory marks a stripe before its read-modify-write (one fsync per
  stripe per flush interval), `flush` clears the log, and restore
  recomputes exactly the stripes a crash left marked
  (`ThinVolumeHandle::verify_stripes`).
- **feat:** Restripe — `VolumeManager::restripe` /
  `POST /api/v1/volumes/{id}/restripe` changes a policy to or from parity by
  copying into a scratch placement and swapping the map
  (`GlobalExtentMap::rename_volume`); refused while exported.

## [v10.0.0] — 2026-08-28

Major by the size of the change, not by breakage: every API and file format
added here is additive and a V3 `volumes.dat` still loads. What changed is
where redundancy lives — it is now a property of a volume, placed across
failure domains, rather than of a drive.

### 2026-08-28
- **feat:** Volume-level redundancy — RAID is a property of a volume, not
  of a drive. `RedundancyPolicy` (`none`, `mirror:N`, `raid5:D+1`,
  `raid6:D+2`, `@rung`) places every leg of an extent — and every member
  and parity leg of a stripe — on a distinct failure domain, as a hard
  boundary: creation is refused (409) when the node cannot satisfy it. A
  node carries a mix on the same drives. Mirror writes go to every leg;
  parity writes are read-modify-write under a per-stripe lock with
  reconstruction from P (one loss) or P+Q (two). Clones inherit the
  policy. A slab a write fails on joins the volume's persisted **failed
  set** and is never read again until `resync` rebuilds what was on it.
  `docs/redundancy.md`.
- **feat:** `FailureDomain` (`placement/domain.rs`) — a `rung=value` chain
  `site/…/rack/node/hba/shelf/bay/drive` (#72's vocabulary, #71's
  input). Slabs carry one (device identity under the drive's labels);
  `SlabRegistry::best_slab_for_tier_apart_from` is the domain-aware
  allocation. Unknown domains constrain nothing; empty chains are treated
  as shared.
- **feat:** GEM legs — `ExtentLocation.mirrors`, `ParityGroup` per stripe
  (with `data_width`), reverse index over every leg, `rewrite_legs` /
  `add_leg_beside` / `drop_leg_everywhere` so a leg rebuilt for a golden
  is rebuilt for every clone sharing it. `rebuild_from_slabs` recovers
  legs (same extent, same generation) and parity slots (`PARITY_TAG`).
- **feat:** Volume metadata **V4** — legs, parity groups, policy and failed
  set persisted; V3 loads as unreplicated. Restore is record-first: the
  slot table wins only where it is provably newer (a higher-generation
  slot for the same extent), and `Slab::allocate_gen` now records the
  copy-on-write generation so that comparison means something.
- **feat:** `GET /api/v1/volumes/{id}/health`, `POST …/resync[?verify]`,
  `PUT …/redundancy`; `redundancy`, `health`, `physical_bytes` on every
  volume response; `redundancy` on `POST /api/v1/volumes` (with it,
  `array_id` is optional), on `POST /api/v1/fstemplates`, on
  `[[volumes]]` and on `--volume name:size:policy`.
- **feat:** stormdrive integration surface (#70 items 1–2): `labels` and
  `uuid` on `POST /api/v1/drives`, `PUT /api/v1/drives/{id}/labels`,
  `GET /api/v1/drives/{id}/slabs`; `SlabRegistry::label_device` widens
  every slab on the device. `domain` on slab responses and on
  `POST /api/v1/slabs`.
- **feat:** Pallet-level mirror (#56) — `copies` on publish places extra
  legs on drives holding none; a copy lands at priority 0 and takes the
  source's attributes once verified; `status` groups legs by name and
  version (`copies_wanted`, `degraded`); `POST /api/v1/pallets/resync`
  refills a lost leg; `PUT /api/v1/pallets/mirrors` records the policy in
  `<data_dir>/pallet_mirrors.json`.
- **fix:** `GlobalExtentMap::insert` / `remove` / `remove_volume` no longer
  drop a reverse entry the volume does not own — a clone re-mapping an
  extent it shared used to take the source's slot out of the index, so
  evacuation could miss it.
- **fix:** After a copy-on-write releases a shared slot, the owner's
  recorded share count is synced from the slot table, so a source whose
  last clone diverged writes in place again instead of copying for nobody.
- **refactor:** `placement::migrate_extent` moves one *leg* (`migrate_leg`,
  `migrate_parity_leg`); the destination is kept off the domains of the
  extent's other legs; shared slots are followed by every map that names
  them and freed outright.
- **feat:** `volume/stripe.rs` — GF(2^8) parity arithmetic in the RAID-6
  field the drive-level engine uses (asserted equal), with reconstruction
  of one member from P or Q and two from P+Q.
- **feat:** Array members carry their `uuid` and real `device_path` in
  `GET/POST /api/v1/arrays` responses (`RaidArray::member_details`) — the
  uuid is what member removal takes, so an orchestrator can now run the
  full leg-move sequence (add member → rebuild → remove member) over HTTP

## [v9.13.1] — 2026-08-27

### 2026-08-27
- **chore(deps):** `mkfs-ext4` v2.0.4 → v2.1.0 and `fio-ext4` v1.4.1 →
  v1.5.0, moved together so cargo still resolves one copy of `mkfs-ext4`
  (two tags are two source ids, and the `BlockDevice` trait from one does
  not satisfy the other). Brings the fixes for the measured 280x–1065x
  write amplification (mkfs.ext4.rs#4, fio.ext4.rs#3): streamed unpack
  writes each data block once, allocation resumes from the last block
  placed, and the new write-back `CachedDevice` is available for
  write-heavy consumers — this engine's own opens are unchanged, since a
  serving path must not hold completed writes in memory.

### 2026-08-26
- **feat:** NVMe-TCP initiator `BlockDevice` (#73) — `drive/nvmeof_dev.rs`
  attaches a remote NVMe-TCP namespace as a local drive via
  `nvme-tcp://host:port/<nqn>?nsid=N`, accepted everywhere a device path
  is: `[[drives]]` config, `POST /api/v1/drives`, and RAID members
  (`add_member`), which makes a cross-node RAID1 leg possible over the
  fleet fabric. Reuses the target's PDU types (same rule as the iSCSI
  initiator); admin connection (QID 0) identifies at open, one I/O
  connection (QID 1) serialized behind a Mutex, dropped-and-reconnected
  on error so a bounced remote degrades to per-op errors RAID can see.
  `DeviceId.uuid` is uuid5 of the attach URI — stable across reopens (the
  #65 lesson, applied). New `DriveType::NvmeTcp`.
- **feat:** `iscsi://host:port/iqn` accepted by `open_one_drive` too — the
  existing initiator was only reachable from boot-iscsi before.
- **test:** `nvme_tcp_uri_attaches_as_block_device` — URI attach against
  the in-process target: identity stability, block-boundary and
  chunk-crossing round-trips, discard, alignment enforcement.

### 2026-08-25
- **feat:** `state::StateStore` — the engine's own durable state, kept in an
  ext4 volume it reads *itself*. `fs::files` already reads and writes ext4
  directly against a `BlockDevice`, with no mount, no loop device and no ublk
  export, so the engine opens the volume in-process the same way a golden is
  built. Its writers go on doing synchronous file I/O into a working directory
  that is tmpfs on a node — fast, unable to block, and unable to reach any
  volume the engine serves — and the volume is restored into that directory at
  start and captured back on a timer and at shutdown. Only what changed is
  written. The volume is fsck'd when opened, because the engine can be killed
  between the data and the metadata and nothing ever mounted it to make that
  tidy. Verified on a node: state survives a reboot.
- **fix:** a block device's capacity is not its inode's size. `FileDevice` took
  it from `metadata.len()`, which is 0 for a block device node, so `Gpt::read`
  skipped every candidate LBA size as "device too small" and reported that a
  real disk had no partition table. Nothing noticed for as long as the kernel
  command line named the slab's partition directly; the first boot that had to
  *find* the slab failed with "bad slab magic".
- **note:** a node wedged four seconds into every boot with the engine's
  `--data-dir` pointing at a volume the engine itself served over ublk. Every
  volume delete ends in a synchronous metadata write under the volume-manager
  lock, so the engine blocked on storage only it could provide, and every
  container's disk I/O queued behind that lock. Worked around in the stormcos
  boot manifest by moving engine state to tmpfs; the durable fix is for engine
  state to live in the slab rather than in a file on a filesystem the engine
  is responsible for. `VolumeManager::persist` also does synchronous file I/O
  inside an async fn while holding that lock, which blocks a runtime worker as
  well as the lock.

### 2026-08-25
- **perf:** boot is **10 s** power-to-serving, from ~150 s. Ours is 4.6 s of
  it; the rest is OVMF's silent platform phase. See
  `stormcos/docs/BOOT-TIMING.md` for the breakdown and the rules it produced.
- **fix:** the initramfs closes its dependency set over the **source** tree's
  `modules.dep`, not its own. `depmod` records dependencies only between
  modules it can see, so a subset missing `failover.ko` produces a
  self-consistent, complete-looking and wrong map — and the node boots with no
  network because `virtio_net`'s dependency never loaded. Cost two boots.
- **feat:** the initramfs carries only what reaches the root — every storage
  and network driver, plus firmware for storage adapters that load it at probe.
  The rest is a golden in the kernel pallet, bound over `/lib/modules` and
  `/lib/firmware` once root is up. 373 MB → 49 MB.
- **fix:** a ublk handover waits for the *devices* to quiesce, not for the old
  process to exit. It was burning a full 15-second grace on a process that had
  released everything and was holding nothing. 17 s → 0.24 s.
- **fix:** an idle ublk worker notices a shutdown. `submit_and_wait(1)` sleeps
  until the kernel has something to say, so a device with no traffic never
  looked at its shutdown flag — six of seven devices released, the seventh hung
  the handover.
- **fix:** the export reconciler asks the NVMe-oF target how many connections it
  has instead of counting sockets in `/proc`, and stops the target accepting
  before it asks — so a count of zero means finished rather than not-started.
  It had been releasing an export 26 ms after two controllers attached and
  deleting the volume mid-write.
- **fix:** per-export portal ports cycle through the range instead of always
  taking the lowest free one, which had two targets briefly sharing a port.
- **fix:** readiness reports what the engine has done. Four blockers were fields
  inherited from stormblockmk with nobody left to set them, so every node
  reported "slab not open" while serving.
- **feat:** `stormblock attach` — open any slab and list, export or mount any
  volume in it, on a disk, a partition or an image file.
- **feat:** `stormblock must-gather` — kernel state, storage inventory, device
  firmware and NVMe wear/temperature, pstore crash records, the handover record
  and the supervisor's logs, in one directory. Read-only throughout.
- **feat:** `drive::handover` — the incumbent records which volume is behind
  each device it created, so `adopt-ublk` needs no arguments and cannot be given
  a list that is short by one.
- **feat:** `adopt-ublk` serves the management API and `/serve/v1`; the process
  that holds the slab is the engine, and nothing else can answer for it.
- **feat:** the initramfs sets a hostname (DHCP's, else `storm-<mac>`), applies
  its DHCP lease, and prints per-stage timing from `/proc/uptime`.

### 2026-08-24
- **fix:** the initramfs ships the **whole kernel module tree**, compressed as
  the kernel package ships it, rather than a chosen set of subtrees. A driver's
  dependencies are not confined to its own subtree: `net_failover` links
  against `kernel/net/core/failover.ko`, which is under no driver directory, so
  with `kernel/net` left out `depmod` recorded no dependency, `modprobe` loaded
  it bare, the kernel refused it on unresolved symbols, and `virtio_net` was
  never reached. The node came up with no network and discovery reported
  success. 73 MB of `.ko.xz` against 137 MB for the decompressed subset it
  replaces — complete and smaller. kmod is now required, since it is what reads
  a compressed module.
- **fix:** the build fails if any path `modules.dep` names is missing from the
  image, and `/init` greps `dmesg` for "Unknown symbol" after discovery. A
  module the kernel *rejected* is a driver that is present and broken; one that
  matched nothing is hardware this machine does not have. `modprobe` reports
  both identically, so ask the kernel.
- **fix:** DHCP applies the lease it is given. `udhcpc` was run with
  `-s /bin/true`; it configures nothing itself, so every boot took an address
  from the server — which then appeared in the server's lease table, looking
  exactly like success — and put none of it on the interface.
- **fix:** a **recoverable ublk device is released on shutdown, never stopped**.
  Asked to stand down, the incumbent ran `STOP_DEV` on all six devices, which
  tears them down under the filesystems mounted on them (`EXT4-fs: shut down
  requested`, `JBD2: I/O error when updating journal superblock`) — after which
  there is nothing to quiesce and nothing to recover, and the successor cannot
  even be restarted because its own root was among them. `UBLK_F_USER_RECOVERY`
  at creation is the statement that the device outlives its server; releasing
  it is what honours that.
- **fix:** both halves of a handover wait on **device state** rather than
  process state — QUIESCED before `START_USER_RECOVERY`, LIVE after
  `END_USER_RECOVERY`. The old server exiting and the device being ready are
  two events milliseconds apart, and the race was reliably lost; the first
  write after adopting landed in the window and failed with EIO.
- **feat:** `drive::handover` — the incumbent records the slabs it opened and
  which volume is behind each device it created, so `adopt-ublk` needs no
  arguments. The list was previously kept by hand in two places that had to
  agree in order, and standing a server down stops **every** device it serves:
  a list short by one left those devices mounted with no server, returning EIO,
  including the engine's own root.
- **feat:** `adopt-ublk` serves the **management API and `/serve/v1`**. The
  process that holds the slab is the engine — one writer per volume means no
  second process can answer for it — and an engine that serves a node's root
  while answering nothing about it is half there.
- **feat:** `stormblock attach` — open any slab and list, export or mount any
  volume in it, on a disk, a partition or an image file, finding the slab
  inside a partition table if that is what it was handed. Listing and attaching
  are one command. Refuses to attach writable while another server is serving,
  because two writers on one volume corrupt it silently.
- **feat:** `stormblock must-gather` — one directory holding what the kernel
  saw, what the storage layer has, which devices exist and who serves them, the
  handover record, the supervisor's per-workload logs, and the contents of the
  log and data volumes. Read-only throughout.

### 2026-08-24
- **feat:** a volume records whether it is meant to be **kept or thrown away**
  (`Retention`, metadata V3). Nothing recorded that before, so a container
  root and a customer's database looked identical to the engine, and anything
  acting on one had to be told which it was by whoever happened to mount it —
  context the mounter often does not have. It belongs to the volume because
  the same volume may be mounted by different things over its life and the
  answer must not change when it is.
- **note:** the default is **keep**, deliberately. Too much kept is a cleanup;
  something thrown away that should not have been is unrecoverable. A record
  written before the question existed loads as kept.
- **note:** `Ephemeral` is a tmpfs in intent and a CoW clone in mechanism — it
  costs nothing until written, resets to its golden rather than being
  recreated, and the golden is still there as the fallback. `reset_volume`
  already does the reset; what was missing was the marking.
- **fix:** metadata V2 records decode through their own shape rather than
  being read as V3 with a defaulted field. **bincode is not self-describing**,
  so `#[serde(default)]` does nothing for it: a V3 decoder reading a V2
  payload runs off the end of the record, or reads the next record's bytes as
  this one's. Every version that ever existed keeps its shape and converts on
  load, as V1 already did.
- **feat:** ublk devices can be handed from one server to another, so the
  engine serving root is no longer unrepeatable. `boot-local` creates its
  devices with `UBLK_F_USER_RECOVERY` (and `_REISSUE`, so I/O in flight when
  the old server goes is handed to the new one rather than failed), and
  `stormblock adopt-ublk` takes them over: `GET_DEV_INFO` for the geometry the
  device was created with, `START_USER_RECOVERY`, fresh `FETCH_REQ` on every
  queue, `END_USER_RECOVERY`. The block device never disappears, so a
  filesystem mounted on it stays mounted across the swap.
- **note:** why this matters more than it sounds. `switch_root` **deletes the
  initramfs**, so the engine it started runs from an unlinked binary —
  `/proc/<pid>/exe` reads `(deleted)` and nothing on the node could exec it
  again. The one process the root filesystem depends on could not be
  restarted, by anything, for the life of the boot. Now it can be handed to a
  process that lives in a golden, which PID 1 can supervise, restart and
  upgrade.
- **note:** the flag is fixed at `ADD_DEV`, so it has to be asked for by
  whoever *creates* the device — minutes before the process that will want to
  adopt it exists. A device made without it can never be handed over, which is
  why `boot-local` now always asks.
- **refactor:** `open_slabs_and_restore` — `boot-local` and `adopt-ublk` need
  the same three things (open the slabs, find the metadata, restore what it
  describes), and the two halves of a handover disagreeing about any of them
  would be the worst kind of bug to have.
- **feat:** a local boot brings the network up when the command line asks for
  it (`ip=dhcp`, or a static `ip=addr::gw:mask::iface:none`). It used to be
  skipped entirely on the local path, on the reasoning that a local root needs
  no network — true of the root, false of the node. Nothing after
  `switch_root` configures an interface: a stormpump node's PID 1 starts
  containers, and a container on host networking inherits whatever the host
  has. The symptom was every service on the node coming up healthy and
  unreachable. Without `ip=` nothing changes, so no boot waits on a DHCP
  server it never asked for.

### 2026-08-24
- **feat:** `rd.stormblock.mount=<vol>:<path>,...` — the initramfs exports
  these volumes *and mounts them* into the real root before `switch_root`.
  `rd.stormblock.writable=` writes fstab entries, which only a systemd node
  ever reads; a stormpump node's PID 1 reads a boot manifest that registers
  **directories**, so a container's volume has to be a mounted directory by the
  time PID 1 starts. There is no later moment and nothing else on the node
  would do it. A volume that will not mount is reported and skipped rather than
  fatal — one container that cannot start beats a node that does not boot.

## [v9.13.0] — 2026-08-24

### 2026-08-24
- **fix:** `image build` refuses a golden whose ext4 blocks are smaller than
  the volume's logical sector, naming the fix (`mkfs.ext4 -b 4096`). Found by
  booting a real image: the host's `mkfs.ext4` picks 1024-byte blocks for a
  64 MB *file* — its size class, and a file reads as 512-byte sectors — and
  the volume it lands in has 4096-byte sectors. Everything downstream
  succeeded (image built, pallets verified, `boot-local` resolved the clone,
  ublk exported it) and the kernel then said `EXT4-fs (ublkb0): bad block size
  1024` and the node dropped to a shell. The engine knows both numbers at
  build time, so it fails there instead (#40).
- **fix:** `GoldenSource::read_at` seeks instead of assuming the caller reads
  in order — a source that is only correct when read sequentially is a trap
  for the next caller, and the block-size probe reads the front before the
  copy walks the whole thing.
- **verified on hardware:** #62's fix boots. Proxmox VM under OVMF, serial
  console: stormuefi 0.5.0 reads both pallets off raw disk, verifies the
  manifest and every member, selects `kernel1` and hands off; the initramfs
  runs `boot-local --slab /dev/sda4 --volume stormpump`, which reports
  **"Volume metadata from slab /dev/sda4"** — no metadata directory anywhere —
  restores both volumes, exports the CoW clone as `/dev/ublkb0`, and the
  kernel mounts it r/w. The remaining stop is stormpump exiting as PID 1
  (stormpump#1), which is outside this engine.

### 2026-08-23
- **fix:** volumes at or below 8 MiB get no journal unless one is asked for
  (`ext4::JOURNAL_FLOOR_BYTES`). 8 MiB is exactly where `mkfs-ext4`'s size
  class starts adding its 4 MB journal, and it is the one size where doing so
  makes a volume hold *less* than a smaller one: 3.3 MB usable against 6.4 MB
  at 7 MB. Above the floor the journal amortises — 32% at 16 MB, 13% at 64 MB
  — and is kept, because a consumer with no clean unmount needs it.
- **test:** `tests/small_volumes.rs` measures the whole range rather than
  reasoning about it: every megabyte to 8, then 16/32/64 MB, then 128 MB to
  2 TB, each formatted and `fsck`-checked on a 4 KiB-sector volume. A 1 MB
  golden works — 956 KB usable, 128 inodes. A 2 TB filesystem costs 42.6 MB on
  the backing store, so a large thin container is cheap to create.
- **fix:** found and fixed upstream while measuring the above
  (mkfs.ext4.rs#3): every ext4 filesystem below the journal size class's floor
  advertised a journal it did not have — `has_journal` set, zero journal
  blocks, no journal inode. `mke2fs` never emits that shape and a kernel
  refuses to mount it, and our own `fsck` passed it, which is why it survived
  a release. Fixed in mkfs-ext4 v2.0.4, which also reports the shape as
  `journal-advertised-but-absent`.
- **chore(deps):** mkfs-ext4 v2.0.0 → v2.0.4, fio-ext4 v1.4.0 → v1.4.1. Both
  pins move together, as always: fio-ext4 pins mkfs-ext4 by tag, and two tags
  are two cargo source ids, so a mismatched pair resolves two copies and the
  `BlockDevice` trait from one does not satisfy the other.
- **feat:** `image build` prints the GPT LBA size, and says so when a bootable
  image is written at 512 bytes. Firmware parses the GPT with the media's own
  block size and does not probe for it the way `Gpt::read` does, so a 512-LBA
  image on a 4Kn drive puts the header where firmware will not look. Set
  `block_size = 4096` in the spec for a 4Kn target.
- **fix:** `raid::journal::persist_and_reload` used a fixed temp filename, and
  `cargo test` runs the lib and every integration binary concurrently.

## [v9.12.0] — 2026-08-20

### 2026-08-20
- **feat:** the stock engine mounts `/serve/v1` (#60). `stormblock serve`
  mounted the management and metrics routers but not `serve::api`, so the
  serving surface existed only where a profile mounted it — stormblockmk, and
  nothing else. A consumer running against a RouterOS node and an x86 one
  could list drives on both and create a volume on only one.
  `docs/layering.md` puts this in layer 2: *"what it takes to serve volumes to
  something. None of this is a choice a deployment makes differently; it is
  the job."* A layer-2 surface only some profiles serve is a convention rather
  than a guarantee, which is what that document exists to end.
- **feat:** a `[serve]` config section — the *stock profile*. Every field is
  an override; leaving one unset takes the serving default or derives it.
  `advertise_addr` derives through the ladder the NVMe-oF discovery log
  already uses (explicit, then `management.advertised_addr`, then the
  NVMe-oF listen host, then the management listen host, then loopback),
  because a consumer told to attach to `0.0.0.0` cannot. `data_dir` defaults
  to `<management.data_dir>/serve`.
- **note:** one case refuses to serve rather than guessing — **no data
  directory anywhere**. The wiring table pins which LUN and which port each
  volume was given, and without somewhere durable to keep it a restart can
  hand a LUN a consumer is already attached to over to a different volume,
  which is the bug that table exists to prevent. Refused with a reason and
  never silently, so a consumer getting 404s can find out why from the log.
- **feat:** the StormFS data path (#49, #50) is behind a `stormfs-data`
  feature, on by default and **out of the `mikrotik` profile**, which builds
  `--no-default-features` and so gets the exclusion for free. A RouterOS node
  with 256 MB serves container volumes over NVMe-TCP and is not a StormFS
  data node: the surface
  would be weight in a binary meant to be small, and one that is mounted
  invites being called. The registration client is not gated — announcing
  volumes to a metadata server is the opposite direction and costs a periodic
  POST.
- **fix:** the `mikrotik` profile compiles again. It had been broken on four
  errors: `serve/ctx.rs` and `serve/reconcile.rs` imported
  `crate::target::nvmeof` unconditionally, and `mgmt/api/v1.rs` had a
  `let _ = volume_id;` in a `not(nvmeof)` branch of a function with no such
  parameter — a refactor leftover that nothing without the feature could
  compile past. Verified against every profile `CLAUDE.md` documents:
  `mikrotik,iscsi`, `arm64,iscsi,nvmeof`, default and all-features.
- **fix:** a **pure-NVMe build compiles**. `--no-default-features --features
  nvmeof` did not build while `iscsi` alone did, and the asymmetry was an
  assumption nobody had exercised rather than a decision: every profile
  shipped so far has iSCSI in it, so nothing ever compiled the crate without
  it. Three structural dependencies — `drive/iscsi_dev.rs` (the iSCSI
  *initiator* reuses the *target's* PDU parser rather than carrying a second
  copy of RFC 7143, and takes `boot_iscsi` and the `boot-iscsi` /
  `migrate-boot` subcommands with it), `serve/ctx.rs` (`Portal` and
  `shared_iscsi` name `IscsiTarget` directly), and `serve/reconcile.rs`
  (`mgmt::api::luns` plus the ensure_lun / start_portal / stop_portal path).
  The two transports are gated symmetrically now, so the matrix holds in both
  directions rather than only the one anyone happened to build.
- **fix:** `ServeContext::is_blocked` covers an NVMe row in a build with no
  NVMe-oF, not only an iSCSI row while iSCSI is off. Both are rows nothing
  will ever pick up, and a row left at `pending` holds readiness down for
  good. Which transport is missing decides what the operator can do about it,
  so the two warnings do not share a sentence.

### 2026-08-21
- **feat:** `priority` on `POST /api/v1/pallets`. The library has had
  `PublishSpec.priority` all along and REST could not reach it, so every
  published pallet was a **candidate** (the default is 1) — which is right for a
  pallet published to be used and wrong for one published to be examined. A lab
  boot pallet on a working node joins that node's ladder and can win it.
  Publishing at **0 never boots**, which is what makes publishing beside a live
  system safe rather than careful.

## [v9.11.0] — 2026-08-20

### 2026-08-20
- **feat:** `/api/v1/stormfs` — the data path StormFS consumes (#49). Four
  routes `docs/stormblock-spec.md` §9.1 has listed since v0.1 and nothing
  implemented; what `src/stormfs.rs` does is the opposite direction,
  announcing this node's volumes to a metadata server. A chunk is a run of
  whole slab slots inside one volume, addressed as the same
  `(volume, offset, len)` the client then reads and writes over iSCSI or
  NVMe-oF — whole slots because a slot is the unit the volume can reclaim,
  which is already what `discard_granularity` reports.
- **feat:** allocation is **eager and tier-scoped**. StormFS owns policy —
  which tier a file belongs on — while StormBlock owns placement, so the
  slots come from that tier and are mapped now rather than left to
  allocate-on-write, which would place them by the *volume's* policy instead
  and could fail later on space the call reported as available. A tier with
  no room is `507`, never a quiet substitution of a slower one. Batched,
  because a 1 GiB write at a 4 MiB chunk size is 256 allocations and one
  round trip each would put the round-trip count back in the data path the
  design exists to keep it out of.
- **feat:** deallocate is **idempotent by construction** — the sweeper can
  crash between freeing an extent and dropping its queue entry, so it will
  re-free, and making that an error wedges the queue permanently on one
  crash. Trim is the same call with one bit changed: both free the slots,
  only deallocate returns the address range, so a chunk StormFS has punched a
  hole in cannot be handed to a second caller.
- **feat:** `POST /api/v1/stormfs/commit` — versioned-map CAS and atomic
  multi-block write, which turn out to be one mechanism (#50). A writer fills
  scratch extents wherever it likes and the commit re-points the target range
  at them; because the swap moves extent *identity* rather than bytes it is
  cheap enough to run under one lock, validated in full before anything is
  applied. That is the atomic multi-block write, and it is why StormFS needs
  no journal of its own. Gating the same swap on a version is the CAS: a
  writer that stalled long enough to lose its lease is harmless rather than
  dangerous, since its data went into extents nobody points at and its swap
  fails the check — no fencing round trip, and no correctness argument that
  depends on clocks. A stale commit is `409` carrying `current_version`.
- **feat:** `/api/v1/stormfs/pins` — pinned-version reads, which are the
  engine's copy-on-write retention exposed rather than new machinery. A pin
  is a snapshot, so a commit that supersedes an extent decrements its
  reference instead of freeing it; the reader reads the snapshot volume
  through the ordinary export path, which keeps StormFS's rule that no
  process sits in the data path. It also makes tier migration invisible — a
  reader pinned to an older version keeps reading the source chunks until it
  releases.
- **note:** what makes a commit untearable is **not a journal**. The durable
  record of an extent map is the volume metadata file, written whole and
  atomically with a checksum, so a crash finds the whole swap or none of it.
  Versions live in `<data_dir>/stormfs.json` and **the write order is
  load-bearing**: versions first, then the map. A crash between them leaves
  the version ahead of the map, so a stale writer is told to re-read and
  finds the old data — it retries. The other order leaves the version behind
  a map that has already moved, and that writer would commit over committed
  data. Versions must be monotonic, not gapless, so burning one is free.
- **fix:** `DELETE /api/v1/volumes/{id}` asks the shared `what_is_serving`
  question instead of only checking the export table, so a volume backing a
  live iSCSI LUN or a ublk device is no longer deletable out from under it —
  the guard the move path and the template sweep have always used. A StormFS
  pin now counts as serving, since deleting a pin's snapshot behind its
  reader's back is exactly what the pin exists to prevent.
- **feat:** `Slab::reassign_slot` — re-point a slot at a different volume and
  virtual extent without touching the bytes. The slot table is what
  `rebuild_from_slabs` reads when there is nothing better, so leaving it
  naming the scratch address would make the recovery path disagree with the
  map.

## [v9.10.0] — 2026-08-20

### 2026-08-20
- **feat:** `POST /api/v1/drives` and `DELETE /api/v1/drives/{id}` — open and
  close a drive without restarting the node. The pallet store is rebuilt from
  `state.drives` on every request, so a drive that is not open does not exist to
  publish onto; until now adding one meant a restart, which takes down every
  volume the node is serving in order to add a disk that has nothing to do with
  them. `path` may be a device or a file; `size_bytes` creates or extends a
  sparse file first.
- **feat:** Closing refuses to strand data, **by identity rather than by
  convention**: the slab registry is asked whether any slab's device *is* this
  device (`Arc::ptr_eq`), so "this drive carries slab X" is a fact rather than a
  profile's belief about which index the slab took. `?force=true` exists for a
  disk that is already gone, and says so in the log.
- **layering:** This is engine-level for the reason `docs/layering.md` gives, and
  because of a concrete consumer: one registry serves a RouterOS node and an x86
  one, and must not learn two APIs to give a pallet a home. stormblockmk had this
  as `/mk/v1/drives` for a single release — wrong side of the line — and now keeps
  only *which* drives it carries, plus its own file-backed-only rule.

## [v9.9.0] — 2026-08-20

### 2026-08-20
- **feat:** `/api/v1/images` — build, convert and inspect over REST. The builder
  was already a library; the CLI is glue over it, and so is this: same
  `ImageBuilder`, same `BuildReport`, same verification inside the image. It is
  engine-level for the reason `docs/layering.md` gives — building an image is
  mechanism, not a deployment choice, so every profile that merges
  `mgmt::api::router` gets it and none of them forks it.
  - `POST /build` takes the spec as JSON (`ImageSpec` is already `Deserialize`),
    as TOML, or as a path to one, plus `out`, `format`, `keep_raw` and
    `include_slab`.
  - `POST /convert`, `POST /inspect` (GPT and the pallets in it, read through the
    ordinary pallet tooling), `GET /formats`.
- **fix (by construction):** the REST path **resolves** relative paths instead of
  `chdir`-ing. The CLI changes directory so a spec's paths resolve against the
  spec file, which is right for a process that then exits; a daemon cannot,
  because the working directory is process-global and a build would move the
  ground under every request in flight. Paths resolve against `base_dir` (or the
  spec file's own directory) and are refused, by name, when there is nothing to
  resolve them against.

## [v9.8.0] — 2026-08-19

### 2026-08-19
- **feat:** `standing_report` / `standing_needed`, and
  `GET /api/v1/fstemplates/standby` — *which templates would make a start
  wait*, answered without minting as a side effect. A supervisor has to be able
  to ask whether a node is warm without the asking making it true, so the check
  and the fix are separate verbs on one path: `POST` enforces, and both are
  idempotent and safe on every supervisor start.
- **feat:** A take is a take. An ordinary clone now tops the template back up
  as well, not only a claim, so the next start is fast whichever door the last
  one came through. A standby mint is flagged as such, so it neither counts
  against the template's `clones` — that number answers "how many went
  somewhere" — nor triggers a top-up of itself.
- **feat:** `stormblock pallet add-member`, `remove-member` and `copy-member`
  expose recompose at the CLI, which until now only the library and REST could
  reach. A sealed pallet is never edited in place, so each publishes a new
  version and says so; the previous one stays until pruned.
- **fix:** `clones` counts clones that were handed out, not clones that were
  minted. **v9.7.0 shipped with one failing test** because of this: the standing
  clone incremented the counter the moment it was minted, and
  `every_clone_gets_its_own_filesystem_uuid` correctly disagreed. Fixed here.

## [v9.7.0] — 2026-08-19

### 2026-08-19
- **feat:** A sealed `fstemplate` keeps **one clone standing by**, and
  `POST /api/v1/fstemplates/{id}/claim` takes it and mints the replacement
  behind the caller (#55). Minting is a snapshot, a fresh filesystem identity
  and a check — seconds, none of which depends on *when* the start happens, so
  all of it now happens before the start. What a claim pays is a lookup. This is
  what makes stormboot's fast path actually fast, and it works before the
  registry is up: the engine holds the invariant itself.
- **feat:** `POST /api/v1/fstemplates/{id}/standby` pre-warms a template
  explicitly, and a template reports its `standing` clone, so whether a start
  will be a lookup or a mint is visible rather than guessed.
- **feat:** A claim with nothing standing mints inline rather than refusing — a
  start that waits beats a start that does not happen — and reports
  `from_standby: false`, so a slow start is explainable instead of mysterious.
- **feat:** Sealing mints the first standing clone, and a startup pass gives
  every `Ready` template one. Both are spawned: a node should serve requests now
  and be fast shortly, not the other way round.
- **fix:** The standing clone is one of a template's volumes, so deleting the
  template takes it along (#47), and the serve-layer reaper's referenced set
  includes it — a clone minted before anyone asks for it is, by definition,
  referenced by nothing, which is exactly the shape that sweep collects.

## [v9.6.0] — 2026-08-19

### 2026-08-19
- **refactor:** The pallet format's **read side is a crate of its own** —
  `crates/pallet-format`, `no_std`, no allocation on the read path, no async, no
  I/O, and no write path at all (#53). `format.rs` claimed byte-compatibility
  with a reader that did not implement this format yet, and the way that claim
  becomes true matters: transcribing v1 into a second reader would reproduce the
  failure mode already argued against — two hand-maintained readers of one
  on-disk layout, in two repos, whose drift fails as *the node does not boot*.
  Now firmware and the engine link the same reader. Verified against
  `x86_64-unknown-uefi`, not asserted.
- **refactor:** stormblock keeps emission — there is no second writer, so there
  is nothing to keep in sync on that side — and lays bytes down at the offsets
  `pallet_format::layout` defines, so every field has exactly one definition.
  `pallet::Pallet` is now a thin async layer whose every decode is the shared
  reader; `crc32`, `crc32_continue` and `superblock_crc` come from it too.
- **test:** 12 crate tests work from **hand-built bytes** rather than from our
  own writer, because a decoder tested only against its own encoder proves
  nothing about either. The CRC is checked against the value every other
  implementation produces, and `firmware_reads_what_the_engine_wrote` reads an
  engine-written pallet back through the firmware path itself — synchronous,
  scratch buffer, `BlockReader` — including refusing a tampered one.
- **docs:** `docs/pallets.md` is the living specification; the links that
  pointed at `stormuefi/docs/PALLET-SPEC.md` now point here, since the format
  moved with the producer.

## [v9.5.0] — 2026-08-19

### 2026-08-19
- **feat:** **Image building** — `stormblock image build --spec image.toml --out
  disk.qcow2`, plus `inspect`, `convert` and `formats`. A disk image is a GPT
  plus a concatenation of pallets, so the builder reimplements none of it: an
  image file is a drive to this engine, so assembly opens the file and drives
  the ordinary `PalletManager`. Every pallet is verified *inside the image*
  after it lands, and a build whose pallet does not verify fails rather than
  warns. See [docs/images.md](docs/images.md).
- **feat:** One TOML spec describes an ESP, pallets (composed from files or
  imported byte-for-byte from another image), arbitrary raw partitions and a
  formatted slab. Order on disk is the order of the sections; sizes may be
  omitted and computed, and a declared size that does not fit is refused rather
  than truncated.
- **feat:** Output formats: raw, qcow2 (v3, sparse), fixed VHD, monolithic
  sparse VMDK, and a hybrid ISO. A 320 MB image with an empty slab converts to
  about 10 MB of qcow2 or VMDK.
- **feat:** The ISO is the same image seen twice — an ISO9660 filesystem with an
  EFI El Torito entry at the front, and a GPT in the 32 KiB system area
  describing the same bytes, so the file boots from optical media and from a
  USB stick. The pallets inside verify through the ordinary pallet tooling. The
  slab is left out by default: it is empty, and carrying it turned a 35 MB image
  into a 320 MB one.
- **feat:** `src/image/fat.rs` writes the ESP itself — FAT16 or FAT32 by size,
  with real VFAT long names. Both widths exist because FAT32's 65,525-cluster
  floor (~33 MiB) sits just above El Torito's 16-bit sector-count ceiling
  (32 MiB): without FAT16 there is no ESP size that satisfies both. Fixed
  timestamps and sorted entries, so the same tree builds the same bytes.
- **feat:** `PartitionDevice` — a partition as a `BlockDevice`, so anything that
  formats a device can be pointed at one inside an image without knowing it is
  inside one.
- **fix:** A name that is already 8.3 is stored plainly. The sanitiser replaced
  the dot before splitting the extension, so `BOOTX64.EFI` became `BOOTX6~1`
  with a long-name entry it never needed. Found by `mtools`, not by us.
- **fix:** The El Torito catalog is EFI-only, and an oversized ESP warns at
  build time. Found by `xorriso`: the boot image's 16-bit sector count had
  silently saturated at 65535, and the unbootable BIOS placeholder entry was
  being reported as a hidden image.
- **test:** `ci-image-verify.sh` — mtools reads the ESP and compares extracted
  files against their sources, an independent Python parser rebuilds the raw
  image from each container format's own metadata, `xorriso` reads the ISO, and
  `stormblock pallet verify` runs against the ISO itself.

## [v9.4.0] — 2026-08-19

### 2026-08-19
- **feat:** `pallet convert --from <drive> --to <drive>` — one call for what a
  drive replacement actually is: everything on the source becomes partitioned
  pallets on the destination. It covers both shapes a source can be in without
  the caller having to know which — a whole-drive pallet that cannot be
  partitioned in place, and an already-partitioned drive being evacuated.
  Copy, verify, then remove: nothing leaves the source until its copy has been
  read back at the destination and checked against the manifest's digests, and
  identities survive so every reference still resolves. A pallet that will not
  parse is skipped and reported rather than copied. `--reinit-source` gives the
  source a fresh table so it can carry pallets, and is **refused while anything
  failed to convert** — exactly the case where the source is still the only
  copy. `POST /api/v1/pallets/convert` and `PalletManager::convert_drive`.

## [v9.3.0] — 2026-08-19

### 2026-08-19
- **feat:** **Pallets** (#51, #52) — a pallet is a GPT partition holding a
  named, versioned, self-contained set of sealed member images plus the
  manifest describing them, and stormblock is now the producer for the format
  `stormuefi` already reads. `src/pallet/`: the v1 writer and reader
  (byte-compatible with `stormuefi-map`), a GPT reader/writer, discovery across
  drives, the selection policy, and the lifecycle manager. See
  [docs/pallets.md](docs/pallets.md).
- **feat:** A drive is **subdivided into many pallets** instead of being one.
  Several pallets per drive and several drives per node are the normal case,
  found by scanning each GPT rather than by configuration — the only
  arrangement that survives a disk moved between nodes or an image assembled
  elsewhere. A file-backed device is a drive like any other here.
- **feat:** A pallet carries a **kind** — `boot`, `system`, `kernel`, `kube`,
  `app`, `runtime`, `data` — and a human-readable **version label** beside the
  monotonic `pallet_version`. Both live in the superblock's reserved area and
  are defined so zero means "unspecified", so a pallet written before they
  existed still reads correctly. Priority orders only pallets of the same kind:
  a kube pallet does not outrank a boot pallet by carrying a bigger number.
- **feat:** A **read-only** selection surface for boot-time consumers —
  `pallet::select` is pure functions over plain data (no I/O, no device, no
  async) and `PalletBrowser` has no method that writes. This is what stormuefi
  mirrors; `select_verified` walks the fallback chain and returns the first
  pallet that passes with the reason each earlier one was rejected.
- **feat:** Lifecycle (#52): publish, verify, activate, mark successful, roll
  back, set read-only/sealed, prune keeping N-1. Nothing in use is ever
  rewritten — an upgrade is a new partition and a recompose is a new version —
  and activation is an attribute write, so there is no window with nothing to
  boot and rollback restores nothing.
- **feat:** **Moves.** A whole pallet moves between drives keeping its identity
  (copy, verify at the destination, adopt the GUID, drop the source — in that
  order, so no interruption leaves two disks claiming to be the same pallet).
  One member — a container, a kernel — moves between pallets as a new version
  of each, read through the source's extent map with nothing staged in between.
- **feat:** `/api/v1/pallets` and a `stormblock pallet` CLI over the same
  library. A member can be sourced from a volume, so the golden a pallet ships
  is published by being read out of the GEM.
- **feat:** Whole-drive pallets from before drives were subdivided are still
  discovered, verified and readable, and `adopt` migrates one onto a
  partitioned drive. Subdividing such a drive in place is refused: the table
  wants the bytes the superblock is in.
- **fix:** The GPT is written in 512-byte LBAs on a file-backed device rather
  than in the 4096-byte size it *prefers* for I/O. An image is how disks and
  ISOs are assembled, and a 4Kn table there is one this code reads back happily
  and `fdisk` cannot find at all. On read the LBA size is discovered rather
  than assumed. Validated against `fdisk` and byte-by-byte, not only against
  our own reader.
- **chore:** Logs go to stderr, so a subcommand's stdout is only its answer.

### 2026-08-19
- **test:** Layered goldens: `layers_stack_to_any_depth` (four levels deep) and
  `a_child_survives_its_parent_being_deleted` prove these are complete
  filesystems sharing refcounted blocks, not overlay layers borrowing them.
- **test:** `a_clone_flattens_the_stack_and_writes_only_to_itself` measures the
  runtime model: a clone of a 9 MiB two-level stack costs one slot, reads every
  level through one flat map, and its writes never reach the goldens beneath.
- **docs:** `docs/layering.md` — layer references are `(slab UUID, slot)`, so
  depth is free to read and squashing is a space decision, never a latency one;
  moving a pallet preserves every reference verbatim, while moving a volume away
  from its slabs is a rebuild.
- **chore:** Drop the dead `Slab::persist_header` (free_slots is derived and
  recounted by `open`; its call site was removed deliberately) and two redundant
  imports in `serve/api.rs`.

### 2026-08-19
- **feat:** a template's `parent_id` is exposed in the API, not only persisted.
  Lineage the engine keeps to itself makes "rebuild everything built on this
  base" a question nothing outside can answer — and the thing that wants to
  ask is not the engine. A template with no parent reports `null` rather than
  omitting the field, so a consumer can tell "no parent" from "not asked".
- **feat:** a template can be built **from** another — `FROM`, in the sense a
  container build means it. `TemplateSpec.parent` (and `parent` on
  `POST /api/v1/fstemplates`) makes the new template's raw volume a
  copy-on-write clone of the parent's sealed snapshot instead of a blank one,
  so it arrives already formatted and already carrying the parent's contents:
  write only what is new, then seal.
  The point is what it costs. Snapshots clone an extent map and raise a
  refcount on shared slab slots, so a runtime that several images have in
  common is **stored once rather than once per image** — measured across this
  fleet's 14 images, `stormd` is currently stored 5 times (46.4 MB) and
  `stormsh` 4 times (11.8 MB), about 46 MB of pure duplication. And because a
  snapshot owns a complete extent map of its own, nothing reads *through* a
  parent: there is no chain to walk however deep the layering goes, and
  deleting a parent stays safe because the blocks are refcounted, not borrowed.
  A child inherits the parent's filesystem shape — kind, journal, features,
  block layout — because it *is* that filesystem; only `size_bytes` may differ,
  and only upwards. It gets a **fresh filesystem UUID stamped at creation**,
  before anything is written: two children of one parent must not both claim
  the parent's identity, and under `metadata_csum` that UUID seeds every
  checksum in the filesystem, so stamping late would mean rewriting all of
  them (`metadata_csum_seed` is what makes doing it here one superblock write).
  New state `awaiting_seed` distinguishes "already a filesystem, waiting for
  content" from `awaiting_format`. Naming a parent implies `format: false`,
  and asking for both is refused rather than silently resolved — formatting
  over a parent would erase the thing the parent is for.

### 2026-08-18
- **chore(deps):** `mkfs-ext4` to v1.4.0 and `fio-ext4` to v1.3.2, moving both
  pins together as they have to be — two tags are two source ids, and the
  `BlockDevice` trait from one copy does not satisfy the other. `mkfs-ext4`
  v1.4.0 makes `fsck` verify the checksum on every extent-tree node that lives
  in a block of its own, which is the check whose absence let v1.3.1's bug
  through: walking a tree reads the entries and never looks at the four bytes
  after them, so a template could check clean here and still be refused by the
  kernel that mounts it. Every check the engine runs over a formatted volume
  now covers that. The `mkfs-ext4` pin was still on v1.3.0 and so did not carry
  the journal extent-leaf fix at all.

## [v9.2.1] — 2026-08-18

### 2026-08-18
- **fix(deps):** `fio-ext4` to v1.3.1, which writes an extent leaf's checksum at `EXT4_EXTENT_TAIL_OFFSET` — after the space `eh_max` entries occupy — rather than at the end of the block. The two coincide at 1 KiB and 4 KiB blocks and differ by four bytes at 2 KiB, 8 KiB and 32 KiB, so on those block sizes every file large enough to need an extent block was unreadable to a real ext4 reader: `e2fsck` 1.47.3 reports "extent block passes checks, but checksum does not match extent", and Linux 6.17 refuses the file with `EXT4-fs error … extent tree corrupted` and EIO. A template written here on 2 KiB blocks would clone, check clean under our own `fsck` and verify its contents, and still be rejected by the kernel that eventually mounts it — which is the shape of failure worth a release on its own. `mkfs-ext4` stays at v1.3.0, the tag `fio-ext4` v1.3.1 depends on.
- **chore(deps):** `mkfs-ext4` and `fio-ext4` both to v1.3.0. Two changes reach the engine. Formatting a template writes less: the reserved GDT blocks of a backup group and the bitmaps of a group flagged `BLOCK_UNINIT` or `INODE_UNINIT` are no longer written, because nothing reads them and `mke2fs` does not write them either — measured on a 1 TiB ext4 as 17,563.7 MiB in 35,463 writes becoming 17,429.8 MiB in 19,547. And `read_block_bitmap`/`read_inode_bitmap` now compute an uninitialised group's bitmap from the geometry, as its flag says to, rather than returning a block that was never written — which matters here precisely because a thin volume is *not* guaranteed to read back as zeros, so the old behaviour could see a bitmap full of whatever the slab held before. Both pins move together: two different tags are two source ids, cargo would resolve two copies of `mkfs-ext4`, and the `BlockDevice` trait from one does not satisfy the other.

## [v9.2.0] — 2026-08-18

### 2026-08-18
- **feat:** iSCSI MC/S — multiple connections per session (#31). Login negotiates `MaxConnections` up to `iscsi.max_connections` (default 4) instead of clamping to 1, and a login carrying a non-zero TSIH **joins** that session rather than starting a new one (RFC 7143 §6.3.1). The ISID must match too: the two identify the session together and a TSIH alone is guessable. New login statuses for the two ways joining can fail — `SessionNotFound` (0x0203) and `TooManyConnections` (0x0206) — rather than silently making a second session.
- **BREAKING (internal):** **CmdSN is now session-wide, StatSN stays per-connection** (RFC 7143 §4.2.2.1). This is the part that had to be right before MC/S could work at all: the command window lived on `ConnectionState`, which single-connection code could get away with, but two connections would then each advertise their own window and an initiator would be told two different things about one session's flow control. `Session` owns one `CmdSnWindow` shared by every connection on it, advanced with `compare_exchange` since two connections can acknowledge concurrently. `ConnectionState::exp_cmd_sn`/`max_cmd_sn` are methods now, not fields.
- **fix:** a closing connection removes **itself** from its session, not the whole session. Previously any connection closing tore the session down, which with MC/S would take its siblings' paths with it; the session now ends when its last connection does.
- **note:** negotiation takes the lower of the target's cap and the initiator's request, so an initiator asking for one connection still gets exactly one — raising the cap cannot change what an existing consumer sees. There is a test asserting precisely that.

## [v9.1.1] — 2026-08-18

### 2026-08-18
- **fix:** a volume that could not be thrown away is no longer reported as thrown away (#48). Three places in the template lifecycle discarded a volume with `let _ = delete_volume(…)` and then told the caller, in as many words, that it had been discarded — so when the delete failed the volume survived and nothing said so. That failure is not hypothetical: `delete_volume` releases slots best-effort and still returns `Err` for the ones it could not release (#37). The discard now retries once and, if the volume is still there, returns `TemplateError::Leaked` **carrying the volume id** — which is the only thing that makes it reclaimable, since a clone is created under the *caller's* name (`pvc-web-1`, not `fstemplate-…`) and is therefore indistinguishable by name from a live consumer volume. `POST /api/v1/fstemplates/{id}/clone` puts `leaked_volume_id` in the error body.
- **fix:** the orphan sweep will not reclaim a volume this node is serving (#48). `orphans` and `reclaim_orphans` now take the in-use set as a **required argument** rather than an optional guard, because the consequence of forgetting it is deleting something that is attached. The management layer computes it from the export table, the iSCSI LUN table and the ublk export map — one shared helper with the volume-move guard (#20), since they are the same question and two implementations of it means one is eventually wrong. A volume that will not delete is logged at `error` and reported as *not* reclaimed.

## [v9.1.0] — 2026-08-18

### 2026-08-18
- **feat:** first-class volume move — re-home or shrink a volume without losing it (#20). `POST /api/v1/moves` snapshots the source (copy-on-write, so it costs metadata and doubles as the rollback point), creates the target at the new size, formats it to match the source's profile, streams the *contents* across and fscks the result — then stops, with the source untouched. `POST /api/v1/moves/{id}/commit` deletes the source, and only the caller can say when, because only the caller knows whether its consumer has been repointed; `/abort` deletes the target instead. This is the operation `resize` cannot be: shrinking frees the extents past the new end and xfs cannot shrink into that, so the only safe form is a new smaller filesystem with the contents copied in.
- **feat:** the copy is streamed from one filesystem straight into the other — no scratch file, no whole-archive buffer — so a 64 GiB volume holding 2 GiB moves 2 GiB and the memory cost is fixed. It goes through tar rather than a hand-rolled tree walk, which preserves modes, ownership, timestamps, symlinks, hard links, device nodes and extended attributes (SELinux labels among them, without which a rootfs stops booting). Both ends count every category independently and any mismatch fails the move.
- **feat:** a move is offline by contract — an exported or attached volume is refused, since anything written during the copy would not be in the target, and the guard is re-applied at commit because the caller has been off repointing things in between. The move ledger is persisted, so a move interrupted between copy and commit is still nameable after a restart rather than leaving two volumes and no record of which is which.
- **feat:** the pool grows itself on disk pressure (#18). Thin volumes overcommit, so physical space runs out while every volume still reports free virtual space — nothing noticed until writes failed. `volume::pressure` adds the pool-level accounting that was missing (per-slab numbers existed; nothing summed them, including a per-tier breakdown so hot-tier pressure is visible when the pool as a whole looks comfortable) and a watcher that adds a slab at or above `high_water_pct` (default 80). Grow on pressure, never preallocate: preallocating to the virtual size gives back everything thin provisioning saved.
- **feat:** growth sources are configured and never discovered — formatting the wrong device is unrecoverable, and "it had no filesystem on it" is not consent. A `directory` source only creates new backing files, which is also how to grow into the unused tail of the node's own disk; a `device` source that already carries a readable slab is **adopted with its data** rather than reformatted, so a source claimed before a reboot comes back intact. A failing source is retired after one attempt rather than retried every interval, and `max_slabs` backstops a misconfigured list.
- **feat:** `GET /api/v1/slabs/pool` reports usage, `used_pct`, whether the pool is under pressure, sources left and what the last check decided — available whether or not growth is enabled, since the accounting is the useful half on its own. New gauges `stormblock_pool_used_pct` / `_total_bytes` / `_free_bytes` and counters `stormblock_pool_slabs_added_total` / `_growth_failures_total`. Pressure with every source claimed logs at **error** every interval: it does not resolve itself and is not a state to discover late.
- **note:** an empty pool reads as 100% used rather than 0%. No capacity is a pressure condition, not a comfortable one — reporting it as empty-and-fine is how a node with no slabs looks healthy right up until its first write.

## [v9.0.0] — 2026-08-18

### Breaking

- **`VolumeManager::resize_volume` grows only.** A smaller size returns `VolumeError::ShrinkRefused` (HTTP 409) rather than freeing every extent past the new end. On a mounted xfs — which cannot shrink at all — the old behaviour destroyed live filesystem data with nothing to undo it (#19). `VolumeManager::shrink_volume` performs it for a caller that names it.
- **`DELETE /api/v1/fstemplates/{id}` purges the template's volume** unless told `?purge=false` (#47). Shipped in v8.3.0, which understated it: a caller that relied on delete-the-entry-keep-the-volume must now say so. Purging a template with clones no longer requires `force` either — a clone holds its own refcounted reference to every extent, so it is unaffected.
- **`/v1` volume create rejects an unknown `qos_class`** with `400` instead of storing it (#35). A driver sending a class outside `bronze | silver | gold | platinum` now fails where it previously appeared to succeed.

### 2026-08-18
- **fix:** `UBLK_U_CMD_GET_FEATURES` is declared `_IOR`, not `_IOWR`. Encoded with the wrong direction bits it never reached its handler and came back as an error — which, for a *feature query*, is indistinguishable from a kernel that has no such feature. `UBLK_F_UPDATE_SIZE` was therefore never negotiated on a 6.17 kernel that offers it. Only the on-metal test could have found this, and did.
- **feat:** a ublk-exported volume follows its own resize (#19). `UblkServer` negotiates `UBLK_F_UPDATE_SIZE` at ADD_DEV — after asking the kernel for its feature mask, since a flag an older kernel does not know fails ADD_DEV outright and losing the resize is better than losing the device — and `update_size()` issues `UBLK_U_CMD_UPDATE_SIZE` with the new size in sectors. **No quiesce**: it is an independent control command with no consistency point to capture, so I/O keeps flowing; stalling a live `/var` to make it bigger would turn a day-2 operation into an outage. `/v1` expand pushes the new size down to the device after growing the backing volume, and says so loudly if the device does not follow — otherwise the volume grows and `xfs_growfs` finds nothing to grow into.
- **BREAKING:** `VolumeManager::resize_volume` grows only. A smaller size comes back as `VolumeError::ShrinkRefused` (HTTP 409) instead of freeing every extent past the new end — which, on a mounted xfs, silently destroyed live filesystem data with nothing to undo it (#19). Shrinking is still possible through `VolumeManager::shrink_volume`, so destroying data is something a caller has to name rather than something it can reach by passing a smaller number to the same function. A caller that wants a smaller volume *with its data* wants a move, which is a copy and a different operation (#20).
- **feat:** `/v1` volume create validates `qos_class` against the taxonomy agreed with stormblock-csi — `bronze | silver | gold | platinum` (#35, mirror of stormblock-csi#10). The wire field stays a string; only the accepted set is pinned, and an unknown class comes back as `400 bad_request` naming the set rather than being stored and never acted on. Validated before the name lookup, so a bad class on an existing name is still a bad request rather than an idempotent hit.
- **test:** the CSI wire-contract fixtures are vendored into `contract/` and asserted against the engine's own serializers (#34, mirror of stormblock-csi#8). `tests/contract_v1_wire.rs` round-trips all twelve — `Volume`, `SyncState`, both `AttachInfo` shapes (the nvme_tcp one with its shared subsystem NQN and `nsid`), both `VolumeSource` shapes, `DualAttachWindow`, `CreateVolumeRequest` with every field set, `Snapshot`, `GroupSnapshot`, `NodeCapacity` — plus both error envelopes, which are checked against what an error actually serializes to rather than parsed. One pin, held on two sides: a wire change now has to land in both repos or fail one of their builds.
- **perf:** the cluster heartbeat probes its peers concurrently (#41). A round used to await each peer in turn, so it cost `N × RTT` — and, worse for a failure detector, one hung peer stalled every peer behind it in the list: the condition the detector exists to notice was the one that made it slowest, and a healthy node's detection latency degraded in proportion to how many unhealthy ones happened to sort before it. Probes now go out together under a 64-at-a-time cap, so a round costs about one RTT and a dead peer costs one deadline wherever it sits.
- **fix:** a heartbeat probe carries its own deadline, derived from the heartbeat interval (floor 500 ms), instead of inheriting the cluster HTTP client's 10 s — ten intervals, which is what let a single wedged peer swallow a round whole. A round that overruns its interval now logs and skips to the next tick rather than queueing rounds behind it, and the round applies its results under one membership write lock instead of one per peer. New `stormblock_cluster_heartbeat_round_seconds` histogram.
- **note:** this leaves the heartbeat `O(N²)` fleet-wide per interval, which is a design property of all-to-all probing rather than of this loop; replacing it with a gossip failure detector is #42.

## [v8.3.0] — 2026-08-18

### 2026-08-18
- **fix:** a filesystem template no longer leaks its volumes (#47). Three separate leaks, all in the same lifecycle. (1) The scratch volume outlived a successful create — 94 `-raw` volumes against 17 templates on one node — so `seal` now drops it once the snapshot is taken; the sealed snapshot holds its own refcounted extents and never depended on the volume it came from. (2) A create that failed at seal left both halves standing, and the caller's retry paid for two more: every failure path in `create` — format, seed and now seal — goes through one rollback that forgets the template and deletes every volume it made. (3) `DELETE /api/v1/fstemplates/{id}` defaulted to keeping the volumes, which is what left 75 sealed volumes no template claimed; purging is the default now, and `?purge=false` is the way to keep them. Purging no longer needs `force` when clones descend from the template — a snapshot keeps its own reference to every extent, so the clone is untouched either way.
- **feat:** `GET /api/v1/fstemplates/orphans` lists volumes named like a template's that no template in the store claims, with what each has allocated, and `DELETE` on the same path reclaims them — the reconciliation a node already in this state needs, since nothing else could tell that debris apart from live volumes by name. Clones are named by their consumer and are never in the set.
- **BEHAVIOUR:** `DELETE /api/v1/fstemplates/{id}` deletes the template's volume now, where before it kept it unless asked to purge. A caller that relied on the old default — deleting the store entry and keeping the volume — must pass `?purge=false`. The old default is what #47 is about, so this is the change, not a side effect of it.
- **test:** a 32 MiB template clones clean on 4 MiB and 8 MiB slab slots — the geometry from #46, where the inode table ends around 2 MiB and the root directory's data block lands in the second half of the first slot. It fails on v8.2.0's `FileDevice` and passes on v8.2.1's, which confirms #46 as the copy-on-write short-copy fixed in `8dc3134` seen from the clone side rather than a size-specific defect of its own.

## [v8.2.1] — 2026-08-17

### 2026-08-17
- **fix:** copy-on-write lost half of every slot it copied. `FileDevice` passed up the byte count from a single `tokio::fs::File` read or write, and a single one of those moves at most 2 MiB — so copying a 4 MiB slab slot for a CoW clone copied the first 2 MiB and left the rest as whatever the new slot already held. A clone read its inherited data correctly until the guest wrote *anywhere* in a slot; from then on the parts of that slot the guest had not written read back as zeros, on disk, past `sync`, with `e2fsck` clean and no kernel complaint. `FileDevice` now transfers the whole buffer per call, which is what `BlockDevice` documents and what every caller assumes, and a short copy in `cow_write` fails the write instead of committing a half-copied slot. Nothing caught this because the engine sizes slots by device and every test used the 1 MiB default, under the cap; the two new tests use 4 MiB and 5 MiB.
- **test:** the filesystem-template CI script now seeds a template with content and reads it back through a real kernel — a deep path, a 200 KB multi-block file, and 400 names in one directory, which is enough to force a hash tree. It sweeps every entry's contents at mount and again after 32 MB is written into the clone, with the page cache dropped in between, and reads the tree with `debugfs -R htree_dump`. The CoW data loss above is what that sweep found on its first run.
- **chore:** both filesystem crate pins moved v1.0.2 → **v1.2.0**, together, so cargo still resolves one copy of `mkfs-ext4` and the two crates agree on the `BlockDevice` seam. Additive on both sides — nothing the engine calls changed shape, and the 378 tests here pass unchanged.
  - [`mkfs-ext4`](https://github.com/glennswest/mkfs.ext4.rs) gains extended attributes (v1.1.0) — the codecs for both places ext4 keeps them, in-inode and in a block of their own — so a filesystem written here can carry SELinux labels and POSIX ACLs; and the `dir_index` on-disk format with `Filesystem::lookup` walking the hash index (v1.2.0), which answers in a two- or three-block walk instead of a read of the whole directory. Its hashes are asserted against `debugfs -R dx_hash` from e2fsprogs rather than against itself.
  - [`fio-ext4`](https://github.com/glennswest/fio.ext4.rs) gains tar streaming with OCI whiteout semantics, hard links, `rename`, `write_at` and triple indirection (v1.1.0), and now *maintains* hash-indexed directories rather than only reading them (v1.2.0) — filling a directory with *n* names was *n*² block reads and is linear now. Two fixes there land on paths [`fs::files`](src/fs/files.rs) already uses: deleting a file whose xattrs lived in their own block leaked that block, and overwriting a file kept the old inode along with its mode, owner and labels.

### 2026-08-13
- **docs:** #39 confirmed fixed on RouterOS hardware against v8.2.0 and stormblockmk v0.7.0. A clone attached over NVMe-TCP takes writes, corroborated by the disk table rather than the return code: free space 234 438 656 → 234 434 560 (one 4 KiB block), free inodes 65 524 → 65 523. The geometry shows the new default profile — 65 536 inodes against the old 16 384, ~32 MB less free space on the same 256 MiB volume for the journal — and the clone carries a fresh UUID with valid checksums, so `metadata_csum_seed` kept the stamp to one superblock write. Six templates, 64m–10240m, built in 0.06–0.81 s each.

## [v8.2.0] — 2026-08-13

### 2026-08-13
- **fix:** `VolumeDevice` reports the volume's logical sector size to the formatter (#40). It implemented `size`/`read_at`/`write_at` but not `logical_sector_size`, so it inherited the 512-byte default and the size classes picked **1 KiB blocks** for a 256 MiB volume. Nothing downstream could correct it — kernel detection needs an fd to ioctl and a thin volume has none, so the device has to say. Measured on dev.g8.lo (kernel 6.17.1) with clones exported over iSCSI: `e2fsck -fn` passed clean on every one and **every mount failed**, `EXT4-fs (sdb): bad block size 1024`. Both crate pins moved v1.0.0 → v1.0.2 together, so cargo still resolves one copy of `mkfs-ext4`.
- **Verified on a real kernel.** `ci-fstemplate-verify.sh` on dev.g8.lo, Fedora kernel 6.17.1, four clones exported over iSCSI to the in-tree target and attached with open-iscsi: `blkid` reads them, `e2fsck -fn` is clean, all four mount read-write **at once**, take writes, unmount, and check clean again — with no ext4 complaint in the kernel log. Distinct filesystem UUIDs on every clone, the label carried through, and the `-O` overrides took.
- **perf:** measured there — one 256 MiB template formats and seals in **50 ms**; four concurrent take **79 ms** in total, not 4×50. A clone is 54–86 ms including its verification fsck. The journal-less, `metadata_csum`-less variant costs **3.9 s**, because without those features the inode tables cannot be left uninitialised and must be written out.
- **test:** the harness had three faults of its own, each of which reported success or hung on filesystems that were fine: a bare `wait` that also waited on the target (which never exits); a JSON field extractor that pasted its key path into a quoted `eval`, so every field read came back empty; and a build step that skipped when a binary already existed, verifying the *previous* commit. It also read the whole kernel log rather than the part this run produced, and its error pattern did not match `bad block size` — the one message the script exists to catch.

### 2026-08-12
- **feat:** the filesystem layer now formats and checks through [`mkfs-ext4`](https://github.com/glennswest/mkfs.ext4.rs) — a from-scratch async reimplementation of `mke2fs` and `e2fsck`, written against the e2fsprogs source and verified against a real kernel — instead of the hand-rolled writer that shipped a day earlier. `src/fs/ext4.rs` is now the seam: `VolumeDevice` adapts a stormblock `BlockDevice` to the one that crate formats through, so a thin volume is formatted in place with no loopback, no `/dev` node and no `mkfs.ext4` subprocess. `write_zeroes` becomes a discard on a blank thin volume, which is what keeps a template's allocation in kilobytes rather than the tens of megabytes its inode tables describe.
- **BREAKING:** template parameters are `mke2fs`'s vocabulary rather than one flag per feature: `fs` is `ext2`/`ext3`/`ext4`, `journal` is a tri-state (absent follows the kind), and `features` is an `-O` list (`"^64bit,^metadata_csum"`). The `64bit` request field is gone — say `"features": "^64bit"` to turn it off; it is reported back on the template alongside `metadata_csum` and `metadata_csum_seed`. The default is now what `mke2fs -t ext4` writes, which is also what RouterOS's own `format-drive` produces (#39): journal, extents, `flex_bg`, `64bit`, `metadata_csum`, `metadata_csum_seed`.
- **feat:** clone-time UUID stamping is cheap by construction. `metadata_csum_seed` puts the checksum seed in the superblock rather than deriving it from the UUID, so a new UUID invalidates nothing and the stamp stays one superblock write; a filesystem carrying `metadata_csum` without the seed has one pinned from its current UUID first, which is what `tune2fs -U` does for the same reason.
- **feat:** verification is a real check, not a reading of the state flags. The seal guard runs fsck over the template and names what it found; every clone is checked before hand-off and discarded rather than handed over if it does not check out (`"verify": false` to skip); and `POST /api/v1/volumes/{id}/fsck` checks any volume, with `?repair=true` correcting what can be corrected — RouterOS has no fsck and cannot cleanly unmount a network disk, so a volume it left dirty has nowhere else to be repaired.
- **perf:** formats and clones no longer queue. No lock is held across a format, a check or a stamp: the lifecycle takes the shared volume-manager and store locks in short windows, and the formatter takes `&self` so one format fans out across block groups. Two tests build four templates and mint eight clones concurrently and fsck every result.
- **Note:** the userspace file-I/O layer ([`fio-ext4`](https://github.com/glennswest/fio.ext4.rs)) is not wired in yet — it cannot currently be taken as a git dependency because its own `mkfs-ext4` dependency is a sibling path, filed as fio.ext4.rs#1. Seeding content into a template before sealing lands once that resolves.

### 2026-08-11
- **feat:** preformatted filesystem templates in core — *mkfs once, clone forever* (#38). `src/fs/ext4.rs` writes a blank ext4 in pure Rust (superblock, GDT, per-group bitmaps and inode tables, root, `lost+found`, optional journal), parses one back, and stamps identity; `src/fs/template.rs` runs the create → format → seal → clone lifecycle over the `VolumeManager`, persisted to `<data_dir>/fstemplates.json`. Formatting a 256 MiB ext4 over the network costs ~20 s; cloning a sealed template is a snapshot plus a 16-byte patch. Measured here: a 512 MiB template materialises under 64 MiB of slab, and a clone of it takes **exactly one slot**.
- **feat:** `/api/v1/fstemplates` — create (formats and seals in one call), list, get by id or name, `/{id}/seal`, `/{id}/clone`, delete (`?purge`, `?force`). `POST /api/v1/volumes` gains `from_template`, sharing one implementation with the clone endpoint so a clone always goes through the fresh-UUID stamp whichever door it came in; `size` and `array_id` become optional there (a clone knows its size and is placed by the slab registry).
- **feat:** the ext4 `64bit` feature is a per-template option (`{"64bit": true}`) — 64-byte group descriptors and block numbers past 2^32, required above 16 TiB and off below it because consumers that predate it are happier without. Formatting past 16 TiB without it is refused rather than silently truncated. It does not pull in `metadata_csum`, so a clone's UUID stamp stays a plain 16-byte patch either way.
- **feat:** journal on/off is a **per-template option**, not a build-time default. RouterOS cannot replay a journal, so one that ever goes dirty there leaves the filesystem read-only permanently, while a Linux host or VM wants the crash consistency — both variants coexist, told apart by name.
- **fix:** the seal guard checks every flag a consumer acts on — `VALID_FS` clear, `ERROR_FS` set, `RECOVER` pending, `ORPHAN_FS` pending — and names each one it found. Checking only `VALID_FS` is what let a template with `ERROR_FS` set and `RECOVER` pending seal cleanly and then surface days later, inside a container, as `Read-only file system` (stormblock-registry#10).
- **fix:** every clone is stamped with a fresh filesystem UUID (stormblockmk#12). Clones of one template were byte-identical, so two on one host collided on mount-by-UUID and in the blkid cache. This can only live in the engine: every consumer clones *through* it, so a UUID stamped in a layer above misses the clones that layer never touches. A stamp failure deletes the clone rather than handing out a duplicate identity.
- **Notes:** the format is deliberately conservative — `EXTENTS|FILETYPE` incompat, `SPARSE_SUPER|LARGE_FILE|EXTRA_ISIZE` ro_compat, no `metadata_csum`, `64bit`, `bigalloc` or `quota`. That is the set verified to mount read-write on RouterOS 7.22.2, and it is also what keeps the UUID stamp a 16-byte patch instead of a full group-checksum recompute. Backup superblocks are written at the start of the group's first block (e2fsprogs layout), `lost+found` exists so `e2fsck -fn` has nothing to report, and formatting a known-blank target skips all-zero blocks — which is why a template costs kilobytes rather than the tens of megabytes its inode tables describe.
- **Known limitation (addressed the following day):** a clone of one of these templates **mounted on RouterOS but rejected every write** (#39). RouterOS's own `format-drive ext4` produces a filesystem carrying `HAS_JOURNAL`, `64BIT`, `FLEX_BG` and `METADATA_CSUM`, none of which this formatter emitted except `64bit` on request. That profile is now the default — see the 2026-08-12 entries — and the write path was confirmed on RouterOS on 2026-08-13; #39 is closed.
- **test:** 25 unit tests (`src/fs/`), 9 HTTP-level tests (`tests/integration_fstemplates.rs`), and `ci-fstemplate-verify.sh` — template → seal → clone ×4 → iSCSI export → real open-iscsi initiator → `blkid` → `e2fsck -fn` → mount rw → write → umount → `e2fsck` again, checking that two clones of one template carry distinct UUIDs and that none mounts read-only.

- **docs:** `docs/protocol-overhead.md` — measured iSCSI vs NVMe-oF/TCP connection cost against both stormblock targets with real kernel initiators. Attach is **35.0 ms (NVMe-oF) vs 91.2 ms (iSCSI cold) / 75.5 ms (warm)**, p50 — a consistent 2.6× gap, but tens of milliseconds on both, *not* the seconds-vs-ms the observation suggested. The handshakes themselves are indistinguishable (NVMe connect 21.0 ms, iSCSI login 20.6 ms, 218 vs 255 packets); the gap is device materialisation — 14.0 ms vs 55.7 ms, where iSCSI pays a SCSI bus scan and `sd` probe (INQUIRY/VPD/READ CAPACITY/MODE SENSE) plus udev, and a separate TCP session for SendTargets discovery. Per-volume hot-add on an already-connected controller is **21.7 ms** with no reconnect or rescan (11 namespaces over 3 TCP connections), so 1000 containers cost ~21.7 s and 3 connections on NVMe-oF against ~75.5 s and ~2000 connections for session-per-volume iSCSI. Documents where second-scale attaches plausibly originate (iSCSI `login_timeout` 15 s / `replacement_timeout` 120 s retry paths, `iscsid` serialisation, udev/multipath settle under load, CSI-layer backoff) — none of which a steady-state benchmark exercises.
- **test:** `attach-bench.sh` (per-phase attach/detach for both protocols) and `hotadd-bench.sh` (per-volume cost on a live NVMe-oF controller).

## [v8.1.0] — 2026-08-11

### Added
- **feat:** background extent garbage collector (`[gc]` in `stormblock.toml`, on by default, 600 s interval). Reclaims slab slots no volume maps — the capacity #37 stranded, which is otherwise unrecoverable without reformatting the slab, since deleting a slab refuses any slab with allocated slots. `POST /api/v1/slabs/gc` runs a pass immediately (`?dry_run=true` to see what it would free, `?max_reclaim=N` to bound it); `GET /api/v1/slabs/gc` reports configuration and the last pass.
- **feat:** `SlabRegistry` reservations (`reserve` / `commit` / `is_reserved`). Allocation and mapping are two steps with the registry lock released between them, so a freshly allocated slot is briefly indistinguishable from a leaked one; reservations mark that window and the collector skips it. `ThinVolumeHandle` reserves on allocate and commits once the extent is in the GEM, including on the copy-on-write failure path, where the reservation is dropped so a slot stranded by a failed write becomes collectable rather than pinned for the process lifetime.

### Notes
- **Liveness is decided by the GEM's forward maps, never the reverse index.** The reverse index records only the *primary* owner of a copy-on-write slot, so `remove_volume` drops the entry for slots a surviving clone still shares — collecting on it would free live data. The union of the forward maps counts shared slots correctly by construction. `keeps_slots_a_clone_still_shares` pins this behaviour: it deletes a clone's source, asserts the reverse lookup is now empty, and asserts the slot survives.
- Two-pass confirmation (`confirm_passes`, default on) requires an orphan to be seen unreferenced by two consecutive passes, with the locks dropped in between, before its data is freed — defence in depth for any allocation path added later without a reservation. `max_reclaim_per_pass` (default 4096) bounds how long one pass holds the registry lock.
- **test:** 6 collector tests — the #37 leak state, clone-shared slots surviving, in-flight allocations skipped, dry run, two-pass deferral, and reclaim capping.

## [v8.0.0] — 2026-08-11

### Breaking
- **BREAKING:** `Slab::dec_ref_batch` returns `DecRefOutcome { freed, retained, rejected }` instead of `usize`, and no longer returns `Err` when a slot in the batch is already free — those slots come back in `rejected` while the rest of the batch is still released. Callers reading the old `usize` should use `.freed`; callers that matched on `Err` for a stale slot will no longer see one. Only code linking stormblock as a library is affected.

### Fixed
- **fix:** `delete_volume` silently leaked **every** extent of the volume being deleted (#37). `dec_ref_batch` validated the whole batch up front and returned `Err` if *any* slot was already free or at `ref_count == 0`, so a single stale extent-map entry rejected the batch and not one extent was released; `delete_snapshot` then discarded that error with `let _ =` and reported success. The slots stayed `Allocated` with `ref_count: 1` naming a volume that no longer existed, and nothing could reclaim them — `DELETE /api/v1/slabs/{id}` refuses any slab with `allocated_slots > 0`, which is exactly the state the leak created, so reformatting was the only recovery. Observed on rose1: 13 orphaned slots stranding 52 MB after every volume had been deleted. Release is now best-effort per slot — a stale entry costs that one extent, not the whole volume — and acquire stays all-or-nothing, since a half-applied `inc_ref` over-counts and is worth refusing while a half-applied release is strictly better than none.
- **fix:** a slot repeated inside one `dec_ref_batch` passed the up-front validation and was decremented twice, the second time against a slot the first pass had already set to `ref_count: 0` — underflowing to `u32::MAX` in release builds (panic in debug). Repeats are now detected and rejected.
- **fix:** the release path was silent everywhere it could lose space. `delete_snapshot` now logs rejected slots and the previously unreported case of a slab missing from the registry entirely; `reset_to_source` logs diverged extents it could not release; and the `let _ = dec_ref(...)` calls in `ThinVolumeHandle` (discard, copy-on-write, shrink) and `placement::migrate_extent` now warn instead of discarding the error. Silent divergence between the GEM and the slot table is what made the leak invisible.
- **test:** `one_stale_entry_does_not_strand_the_whole_batch` (12 extents, one stale — all 12 slots come back, previously zero) and `duplicate_slot_in_batch_does_not_underflow`.

### 2026-08-10
- **docs:** deck gains a Testing arc — the four-rung ladder (312 local tests → Linux CI → live interop against LIO/open-iscsi/kernel nvme → the M0 multi-host fleet), the `docs/m0-baseline.md` fio numbers from 3 storage nodes plus a kernel-initiator host, and what the fleet found that a single node hides: a 0.2–4.6 s sequential p99 tail that prices open issue #30.
- **docs:** `docs/presentation/stormblock.html` — 25-slide deep-dive deck on the engine (architecture, slab/GEM data model, drive backends, RAID, both target protocols, boot-from-StormBlock, cluster/placement), its feature usage (config, CLI, REST, clone-per-consumer), and the OpenShift interface via stormblock-csi (wandering master/slave pairs, the /v1 fencing contract). Keyboard/click navigation, prints to 16:9 PDF. Same house style as the llmpager deck.

## [v7.1.0] — 2026-08-09

### 2026-08-09
- **perf:** `V1State::save()` rewrote the entire control-plane state as pretty JSON on every mutation, making each operation O(total volumes) — measured at ~0.017 ms per existing volume, extrapolating to ~17 ms per clone at 1000 volumes and ~85 ms at 5000, which is the scale the registry model targets (#32). It now diffs against a cached copy of what is on disk and appends only the changed entries, rewriting the full snapshot once every 512 records. Call sites are unchanged.
- **perf:** clone latency is now flat in the number of existing volumes (0.64 / 0.62 / 0.69 ms at ~21 / ~42 / ~63 volumes, previously 0.81 / 1.09 / 1.51), and clone-and-attach p50 fell from 3.14 ms to **1.46 ms** — inside the 1–2 ms budget #4 asks for. Every operation roughly halved: clone 1.65 → 0.80 ms, attach 1.48 → 0.67 ms, delete 1.52 → 0.68 ms.
- **note:** durability is deliberately unchanged — the journal append is flushed and synced before `save()` returns, exactly as the full rewrite was. The alternative debounce approach would have traded away a property the CSI contract depends on. An append failure falls back to a full rewrite rather than dropping the change. Records are whole-entity upserts, which makes replay idempotent and compaction crash-safe: the snapshot is written first and the journal dropped second, so a crash in between re-applies entries the snapshot already holds. A torn final record stops replay and keeps everything before it.
- **test:** `ci-clone-attach-bench.sh` — clone/attach/reset/delete p50 and p99, plus latency against volume count.


## [v7.0.0] — 2026-08-09

### Breaking
- **BREAKING:** the Global Extent Map and Slab Registry moved from `Mutex` to `RwLock`, changing public signatures: `AppState::new`, the `AppState.gem` / `AppState.slab_registry` fields, `VolumeManager::gem()` / `registry()`, and `ThinVolumeHandle::new` now take `Arc<tokio::sync::RwLock<_>>`. Callers holding these types must switch `.lock().await` to `.read().await` or `.write().await`. Binary consumers are unaffected; only code linking stormblock as a library needs updating.

### 2026-08-09
- **perf:** GEM and SlabRegistry were each behind a `Mutex` shared by *every* volume, so an extent lookup on one volume blocked I/O on all of them. Both are now `RwLock`, so the read-dominated hot path (extent lookup, slab resolution — done per 4 KiB chunk) runs concurrently.
- **perf:** `ThinVolumeHandle::write` held the per-volume lock for the whole call, serialising every write to a volume regardless of which extent it touched. The lock is now taken only when the mapping actually changes (allocation or COW), and those paths re-read the extent under it — two writers can both observe "unmapped" before either allocates, and without that re-check the second would allocate a duplicate slot and discard the first writer's data. Steady-state writes to an exclusively-owned extent take no volume lock at all.
- **fix:** `--reactor-cores` did nothing. Both targets accepted a `&ReactorPool` and ignored it (the parameter was named `_reactor`), while `main` built a pool from the flag, never referenced it, and dropped it at shutdown — so every connection ran on the ambient runtime and the log showed a configured pool immediately followed by a throwaway single-core one. Connections now dispatch onto one shared pool, kept alive for the process lifetime. Verified on a 4-core host: `Reactor pool started: 4 cores, pin=true` / `Target connections dispatch across 4 reactor core(s)`, with the throwaway pool gone.
- **test:** concurrent first-writes to a single extent allocate exactly one slot and leave it untorn (this fails without the re-check), and concurrent writes to distinct extents all land correctly.


## [v6.6.0] — 2026-08-09

### 2026-08-09
- **fix:** `FileDevice::discard` was a no-op, so freeing a slot reclaimed it inside the slab while the backing store kept every byte it had ever written — measured live, allocation went 72 → 116 MB and never came down (#28). Regular files are now punched with `fallocate(PUNCH_HOLE|KEEP_SIZE)` (KEEP_SIZE preserves the apparent length so slab offsets stay valid) and block devices get `BLKDISCARD`. A device that cannot discard is treated as success rather than an error — the range is still logically free.
- **fix:** both reclaim routes now reach the device: `Slab::free()` and `dec_ref_batch()` discard the freed slots, coalescing contiguous runs into one call. Fixing only one would have left dropped clones leaking on the other. (#28)
- **fix:** NVMe-oF Set Features acked without filling completion DW0, so the host read a grant of zero — 0-based for "one queue" — producing `creating 1 I/O queues` and one core's worth of completions for the whole namespace. FID 0x07 now grants `min(requested, max_io_queues - 1)` and returns `(ncqa << 16) | nsqa`; Get Features reports the maximum. Verified live: a 4-core host went from `creating 1 I/O queues` to `creating 4 I/O queues`. (#27)
- **feat:** `GET /api/v1/sessions` — active iSCSI sessions with TSIH, ISID, initiator/target name, discovery flag and connection count, plus `stormblock_iscsi_sessions_total` / `_active` gauges. `active` excludes discovery sessions, which never address a LUN, so it is the number to check before withdrawing an export; counting them would make an idle target look busy. Consumers previously had to guess with a drain timer and could pull a LUN out from under a live mount. (#29)
- **fix:** the full-feature connection is now registered on its session, so the reported connection count reflects reality instead of always being zero (#29)


## [v6.5.1] — 2026-08-09

### 2026-08-09
Both fixes below were found by pointing a real `open-iscsi` initiator at the
target for the first time (Fedora 43, kernel 7.1.4). Neither could have been
caught by the existing tests: our own initiator issues one command at a time,
and the external iSCSI suite exercises *our initiator* against LIO rather than
our target.
- **fix:** iSCSI discovery never worked — the target echoed the declarative `SessionType` key back in the login response, and open-iscsi aborts the login on an unexpected key (`couldn't recognize text SessionType=Discovery`). `SessionType` is initiator-to-target only (RFC 7143 §12.21); it is now recorded as `SessionParams::discovery_session` instead of reflected. RouterOS never hit this because it is configured with an explicit IQN and skips discovery.
- **fix:** any iSCSI write larger than the immediate-data limit could kill the session. `receive_data_via_r2t` assumed the next PDU after an R2T belonged to that transfer; an initiator with several commands in flight interleaves them, so another command arriving mid-write was treated as a protocol error and the connection was dropped (`expected Data-Out PDU`, then a reconnect every 2s). Interleaved PDUs are now parked in a queue drained by the full-feature loop — mirroring what the NVMe-oF side already did for H2CData — and NOP-Out is answered inline so a long write cannot delay a keepalive past its timeout.
- **test:** `ci-iscsi-reclaim.sh` — end-to-end proof for #25 over a real initiator: ext4 → fill → delete → `fstrim`, watching the engine's own slab accounting. Verified on Fedora 43: `discard_max_bytes` is non-zero (so VPD 0xB2 advertising works), and allocation went 0 → 360 MB → 56 MB with 304 MB reclaimed.
- **test:** `ci-nvmeof-hotadd.sh` — Linux suite plus live hot-add against a real kernel `nvme_tcp` initiator; verified a hot-added namespace appears on an already-connected controller with no reconnect, and is withdrawn on detach.

## [v6.5.0] — 2026-08-08

### 2026-08-08 (reset primitive)
- **feat:** `POST /v1/volumes/{id}/reset` — discard a clone's divergence and return it to its source's contents without recreating the volume. Delete-and-reclone costs two reference updates for every extent in the golden image; reset touches only the extents the clone actually wrote, so a container restart scales with what that container changed rather than with the image it started from. Returns `freed_extents` / `restored_extents` / `shared_extents`. The volume keeps its id and attachment record. (#4)
- **feat:** `VolumeManager::reset_volume` and `snapshot::reset_to_source`; new references are taken before old ones are released, so an interruption leaks a reference rather than freeing live data. `GlobalExtentMap::inc_extent_ref` bumps the share count of a single extent — the GEM refcount is what makes a write copy instead of landing in place, so re-sharing must bump both sides or the next container write would scribble onto the golden image. (#4)
- **fix:** reset is refused with 409 while the volume is attached (contents cannot change under a live host) and for a volume that was not created from a source. `VolumeRec` now records `source_local`.

## [v6.4.0] — 2026-08-08

### 2026-08-08 (later)
- **feat:** NVMe-oF hot-add — a host connects once and later attaches cost an async event plus a rescan, with no Connect and no new TCP session per container. `add_namespace_dynamic`/`remove_namespace` raise a namespace-change event; the admin queue gets its own loop that selects over the socket and that event stream, holding the host's Asynchronous Event Requests and completing one the moment a namespace changes. Adds the Changed Namespace List log page (LID 0x04, cleared on read, with the `0xFFFFFFFF` rescan-everything sentinel when a connection falls behind) and advertises OAES bit 8, without which a host never arms for the event. (#4, #26)
- **BREAKING:** `AttachInfo::NvmeTcp` previously advertised a per-volume NQN (`nqn.2026-01.io.stormblock:<volume_id>`) that the target rejected at Connect — it only ever answered to its configured subsystem NQN, so the nvme-tcp attach path could not have worked as shipped. It now returns the real subsystem NQN plus a per-volume `nsid`. A per-volume NQN would also force a Connect per container, which hot-add exists to avoid. Consumers must read `nsid` to pick the right namespace. (#26)
- **feat:** `/v1` attach hot-adds the volume as a namespace and reports its NSID; detach withdraws it once no node holds the volume. Attach is idempotent — a replay reuses the namespace instead of leaking one. (#4)
- **fix:** `/v1` `delete_volume` tore down the ublk export but never released the NVMe namespace, so deleting a COW image left a namespace pointing at freed slots — hit constantly by the delete-and-reclone container restart cycle. Released before the backing volume goes away.
- **perf:** COW clone and delete batch their refcount persistence. Each `inc_ref`/`dec_ref` was a read-modify-write of a whole sector, so clone and delete cost two round trips per extent and scaled with image size; delete also rewrote the header once per freed slot. Slot entries are 64 bytes against 512/4096-byte sectors, so entries are now grouped by sector, a fully-covered sector skips its read, and the header is written once. Measured: 256 slots go from 256 writes + 256 reads to 4 writes and 0 reads. Matters most for VM images. (#4)

## [v6.3.0] — 2026-08-08

### 2026-08-08
- **fix:** iSCSI UNMAP/discard never reclaimed thin allocation, so usage only ever grew (#25). Two causes: the target never advertised thin provisioning — VPD page 0xB2 (Logical Block Provisioning) was absent and unlisted in the supported-pages page, so Linux left `discard_max_bytes` at 0 and issued no UNMAP at all — and even a well-behaved UNMAP would have failed, because only `WRITE_10`/`WRITE_16` collected a data-out payload, leaving `handle_unmap` with an empty parameter list. VPD 0xB2 now reports LBPU/LBPWS/LBPWS10/LBPRZ and thin provisioning type; READ CAPACITY(16) gains LBPRZ; data-out collection is driven by `is_data_out_command()` covering UNMAP, WRITE SAME(10/16) and MAINTENANCE OUT.
- **feat:** WRITE SAME(10/16) — with the UNMAP bit and an all-zero pattern it deallocates, otherwise it writes the pattern in bounded chunks (#25)
- **feat:** `BlockDevice::discard_granularity()` (default: block size; thin volumes report their slot size) drives the optimal unmap granularity and UGAVALID alignment in the Block Limits VPD page, so initiators align discards to something that actually frees space (#25)
- **feat:** `/metrics` samples slab capacity/allocated/free per slab and in total at scrape time, making thin growth and reclaim observable (#25)
- **feat:** `LunBacking::Volume { volume_id }` — thin/COW volumes export directly as iSCSI LUNs, resolved through the same handle `attach` uses (#22)
- **feat:** the LUN table is persisted to `<data_dir>/luns.json` (temp file + rename) and re-opened at startup, so API-created exports survive a restart; an unresolvable backing is skipped rather than fatal (#22)
- **feat:** `POST /api/v1/exports` now wires the export into the running target and returns `active` with the assigned `lun_id` (iSCSI) or `nsid` (NVMe-oF) instead of parking in `pending_restart`; DELETE tears it down on the target (#24, #26)
- **feat:** NVMe-oF namespaces can be added and removed at runtime (`add_namespace_dynamic`/`remove_namespace`/`list_namespaces`), replacing an `Arc<HashMap>` that panicked via `Arc::get_mut` once the target was shared (#26, #24)
- **feat:** `management.advertised_addr` config (also `$STORMBLOCK_ADVERTISED_ADDR`) — `/v1` attach info and the NVMe-oF discovery log page report a routable address instead of falling back to `127.0.0.1` (#26)
- **perf:** the iSCSI I/O path no longer allocates a `Vec` of every LUN ID per SCSI command — only REPORT LUNS gathers the list — and `AppState::lun_entries` becomes a `HashMap` keyed by LUN ID, so lookups are O(1) at thousands of LUNs (#24)
- **fix:** REPORT LUNS follows SPC-4 — LUN LIST LENGTH reports the full list size even when truncated to the allocation length, SELECT REPORT 0x00/0x02 return the list and 0x01 returns empty, reserved values and an under-sized allocation length are an illegal request; LUN encoding is peripheral below 256 and flat-space above, verified to 2000 LUNs (#24)
- **fix:** MAINTENANCE OUT (SET TARGET PORT GROUPS) is no longer refused on a readonly LUN — readonly rejection now uses `modifies_media()` rather than the data-out predicate (#25)
- **fix:** `DELETE /api/v1/luns/{id}` now succeeds for a LUN wired in from config at startup
- **feat:** `POST /api/v1/luns` may omit `lun_id` to be assigned the next free number; LUN numbers are handed out in one place shared with the export path, so the two cannot collide (#24)

### 2026-08-07
- **fix:** iSCSI target sequence numbers were at the wrong BHS offsets in every target→initiator PDU (StatSN written to the ExpCmdSN slot, ExpCmdSN to the DataSN slot) and login responses carried no StatSN/ExpCmdSN/MaxCmdSN at all — a spec-compliant initiator (RouterOS) saw `MaxCmdSN=0`, a closed command window, and could never issue a SCSI command, reconnecting every ~10s (#23). Login responses now carry correct sequence numbers seeded from the request CmdSN (immediate-aware), and the full-feature connection continues those counters.
- **fix:** iSCSI login operational stage (CSG=1) now captures `InitiatorName`/`TargetName`/`SessionType` — initiators that skip the security stage (RouterOS) no longer log in with an empty initiator name; CHAP-required targets reject the security-stage bypass (#23)
- **feat:** iSCSI full-feature-phase Text Request handling (`SendTargets` discovery reply with TargetName + TargetAddress) (#23)
- **feat:** per-PDU debug tracing in the iSCSI full-feature phase (opcode, ITT, CmdSN, CDB opcode, LUN, response status) — enable with `RUST_LOG=stormblock=debug`; unknown LUN and unsupported opcodes now log at warn (#23)
- **fix:** REPORT LUNS encoded LUN numbers into the wrong byte (`[lun, 0]` instead of peripheral `[0, lun]`), so reported non-zero LUNs could never be addressed back; LUN field decoding now masks the SAM-5 address-method bits (#23)
- **fix:** aarch64 build broken by hardcoded `*mut i8` cast in `gethostname` calls (`src/stormfs.rs`, `src/cluster/mod.rs`) — `c_char` is unsigned on aarch64/arm; now casts to `*mut libc::c_char` for portability (#21)

### 2026-07-19
- **feat:** ublk transport for the CSI `/v1` attach path — when `[management] ublk_transport = true` and a volume is attached on the node that holds its master, the engine exports the backing device as a local `/dev/ublkbN` and returns `AttachInfo::Ublk { device_hint }` instead of NVMe-oF/TCP coordinates, giving the CSI node a local device with no network round trip. Falls back transparently to nvme-tcp when ublk is unavailable (non-Linux, `ublk_drv` not loaded) — probed once at startup. Exports are torn down on detach/delete; the CSI node never disconnects a ublk device itself. Closes the ublk half of the attach contract (the `Ublk` variant existed in the wire type but was never produced). New `src/mgmt/ublk_export.rs`; policy `should_offer_ublk` and export bookkeeping are unit-tested off-Linux, the kernel export path is verified on dev.g8.lo.

### 2026-04-03
- **feat:** Dynamic iSCSI LUN management REST API (`POST/GET/DELETE /api/v1/luns`)
- **feat:** Readonly LUN support — `readonly` flag on LUN creation prevents SCSI writes (WRITE PROTECTED sense)
- **feat:** iSCSI target starts unconditionally — LUNs can be added at runtime via REST API, even with no initial device
- **feat:** `[[luns]]` TOML config section for declarative LUN provisioning at startup
- **feat:** `REPORT_LUNS` SCSI command now reports actual active LUN IDs (was hardcoded to LUN 0)
- **refactor:** iSCSI LUN map changed from `Arc<HashMap>` to `Arc<RwLock<HashMap>>` for runtime mutability
- **refactor:** `IscsiTarget` stored in `AppState` for REST API access
- **refactor:** `open_one_drive()` made public for runtime device opening

### 2026-03-26
- **feat:** `--ublk` flag on `boot-iscsi` CLI — exports each partition as `/dev/ublkbN` via UblkServer (Linux 6.0+)
- **feat:** `scripts/build-stormblock-initramfs.sh` — LinuxBoot initramfs builder (busybox + stormblock + ublk_drv + /init script)
- **feat:** `install-fedora-iscsi.sh` — 8-phase mkube CI job: provision iSCSI disk, format filesystems, install Fedora via dnf --installroot, configure for LinuxBoot-style boot
- **feat:** `systemd/stormblock-ublk.service` — safety net for post-switch_root (restarts stormblock if initramfs process dies)
- **fix:** ublk `UblkCtrlCmd` struct layout — match kernel UAPI `ublksrv_ctrl_cmd` exactly (32 bytes, len@6, addr@8)
- **fix:** ublk ioctl-encoded command numbers (`UBLK_U_CMD_*`) — required by kernel 6.1+ (was sending raw 0x04, now 0xC0207504)
- **fix:** ublk `queue_id` must be `-1` (0xFFFF) for ADD_DEV — kernel validates this field
- **fix:** ublk mknod fallback for `/dev/ublkcN` in containers (read major:minor from sysfs)
- **fix:** ublk submit FETCH_REQ before START_DEV — kernel requires all queues registered first (use Barrier for sync)
- **fix:** ublk START_DEV requires PID in `data[0]` — kernel validates `ublksrv_pid > 0`
- **fix:** ublk mknod `/dev/ublkbN` block devices in containers (sysfs major:minor fallback)
- **fix:** ublk orphan cleanup — STOP+DEL stale devices before ADD_DEV, request specific dev_id
- **fix:** ublk WRITE_ZEROES (op 5) handler — treat as discard for thin volumes
- **fix:** `install-fedora-iscsi.sh` — use `dnf5 group install` syntax (rawhide has dnf5, not dnf4)
- **fix:** `install-fedora-iscsi.sh` — `--use-host-config` for installroot repo access, explicit package list (no Minimal Install group), `tsflags=noscripts` for container scriptlet failures, vmlinuz copy from lib/modules, busybox install for initramfs build
- **chore:** Full 8-phase Fedora iSCSI install verified: 163 packages installed, vmlinuz (18M) + initramfs (4.4M) staged, all verification checks passed

### 2026-03-25
- **feat:** `IscsiDevice` — production iSCSI initiator implementing `BlockDevice` trait (login, READ/WRITE(10), READ CAPACITY, UNMAP, NOP-Out keepalive)
- **feat:** `DriveType::Iscsi` variant for iSCSI-backed block devices
- **feat:** `boot_iscsi` module — iSCSI boot disk orchestrator with multi-volume partitioned layout
- **feat:** `BootDiskLayout::parse()` — layout string parsing (e.g., `esp:256M,boot:512M,root:6G,swap:1G,home:rest`)
- **feat:** `IscsiBootManager::provision()` — connect to iSCSI, format slab, create ThinVolumes per partition
- **feat:** CLI `boot-iscsi` subcommand — provision partitioned boot disk on remote iSCSI target
- **feat:** CLI `migrate-boot` subcommand — migrate boot volumes from iSCSI slab to local disk via placement engine
- **test:** 11 boot-from-iSCSI integration tests (layout parsing, provisioning, slab migration)
- **test:** 10 iSCSI hardware integration tests (`tests/iscsi_blockdev.rs`) — IscsiDevice connect/read/write/flush, slab format+allocate+reopen, ThinVolume I/O, multi-volume isolation, live migration between disks
- **chore:** `boot-iscsi-test.sh` — CI script for mkube job runner (7 phases: build, test, IscsiDevice, slab+volume, migration, CLI, clippy)
- **fix:** iSCSI NOP-In handling — distinguish solicited (flush response) vs unsolicited (target ping) per RFC 7143
- **fix:** Slab slot table alignment for 512-byte sector devices — read-modify-write for sub-block slot entries
- **refactor:** Phase 4 API cleanup — replace DiskPool/VDrive with Slab REST API
- **BREAKING:** REST endpoint `/api/v1/pools` removed, replaced by `/api/v1/slabs` (list, get, format, delete, list slots)
- **BREAKING:** CLI subcommand `pool` removed, replaced by `slab` (format, list, info)
- **BREAKING:** `DriveType::VDrive` variant removed from public API
- **refactor:** AppState now holds `Arc<Mutex<SlabRegistry>>` + `Arc<Mutex<GlobalExtentMap>>` instead of `RwLock<HashMap<Uuid, DiskPool>>`
- **refactor:** `migrate_to_local()` simplified — no longer creates DiskPool/VDrive, directly uses RAID 1 add/rebuild/remove
- **chore:** Deleted dead code: `pool.rs` (714 lines), `vdrive.rs` (198 lines), `container.rs`, `container_registry.rs`
- **chore:** Removed `PoolConfig`, `VDriveConfig` from config parser
- **feat:** Placement engine Phase 3 — extent-level migration, slab evacuation, and rebalancing
- **feat:** `migrate_extent()` — move a single extent between slabs with data integrity, GEM update, and ref count management
- **feat:** `evacuate_slab()` — move all extents off a slab for device removal/maintenance
- **feat:** `rebalance()` — redistribute extents across slabs via EvenDistribution or TierAffinity strategy
- **feat:** `migrate_to_slab()` — format destination device as slab, register, and evacuate source slab
- **feat:** `slab_extents()` helper on GlobalExtentMap — collect all extents on a given slab via reverse index
- **feat:** `PlacementError` enum and result types for placement operations
- **feat:** `ci-test.sh` — comprehensive CI orchestrator for mkube job runner (5-phase: build, test+clippy, single-disk iSCSI, multi-disk iSCSI, release build)
- **test:** Multi-disk iSCSI tests — 3 disks (test1 10GB, stormblock-test2 5GB, stormblock-test3 5GB) exercised via job runner
- **fix:** iSCSI initiator — pad SCSI WRITE(10) data to block_size boundary (fixes CHECK CONDITION on 512-byte sector disks)
- **chore:** Dedicated 5GB iSCSI test disks (`boot-iscsi-src`, `boot-iscsi-dst`) for CI isolation
- **fix:** iSCSI initiator — track `ExpStatSN` from response PDUs (RFC 7143 §11.6.1); stale ExpStatSN caused target CmdSN window stall after ~128 commands, hanging large migrations
- **fix:** Resolve all compiler warnings and clippy lints for clean `clippy -- -D warnings` on Linux

### 2026-03-24
- **fix:** iSCSI initiator — strict two-phase login (Security→Operational→FullFeature) for LIO Target compatibility
- **fix:** iSCSI initiator — same ITT across all login PDUs per RFC 7143
- **fix:** iSCSI initiator — TSIH propagation from Phase 1 to Phase 2
- **fix:** iSCSI initiator — unique ISID per connection (atomic counter) to prevent session collisions
- **fix:** iSCSI initiator — ExpStatSN+1 after login for full-feature phase
- **fix:** iSCSI initiator — use target's ExpCmdSN from login response for SCSI command sequencing
- **fix:** iSCSI initiator — remove Immediate flag from SCSI write commands (LIO resets on Immediate writes)
- **fix:** iSCSI initiator — NOP-In handling in read loop
- **fix:** iSCSI initiator — use actual block_size from READ CAPACITY instead of hardcoded 4096
- **feat:** Containerfile.iscsi-test — pre-built iSCSI test container for fast iteration
- **feat:** run-iscsi-test.sh — unified runner for pre-built container or cargo build fallback
- **test:** All 3 external iSCSI tests pass against real LIO Target (discovery, write/read/verify, multi-block I/O)

### 2026-03-21
- **feat:** Shared io_uring-style ring buffer IPC — zero-copy shared-memory block I/O between StormFS and StormBlock via Unix socket + memfd + eventfd (`src/drive/uring_channel.rs`, `src/drive/uring_server.rs`)
- **refactor:** Rename Container → Slab throughout codebase — `container.rs` → `slab.rs`, `container_registry.rs` → `slab_registry.rs`, `ContainerId` → `SlabId`, magic `STRMCONT` → `STRMSLAB`
- **fix:** COW bug in Slab.free() — only remove from extent_index if it still points to the slot being freed (prevents index corruption after COW allocation)
- **feat:** Rewrite volume layer to use GEM + SlabRegistry (Phase 2) — ThinVolume is now config-only, all extent tracking via Global Extent Map, I/O routes through Slab slots, allocate-on-write and COW via slab slot allocation, VolumeManager formats Slabs internally from RAID arrays
- **refactor:** ThinVolumeHandle holds Arc<Mutex<GEM>> + Arc<Mutex<SlabRegistry>> instead of embedded extent_map + allocator
- **refactor:** snapshot_diff() now takes (&GlobalExtentMap, VolumeId, VolumeId) — compares slab slot mappings across volumes
- **refactor:** VolumeManager.create_volume() keeps backward-compatible array_id parameter, internally maps to slab preference

### 2026-03-20
- **feat:** Slab extent store — organic data placement with fixed-size 1 MB slots per device (`src/drive/slab.rs`)
- **feat:** Slab registry — tier-indexed slab lookup with best-fit allocation (`src/drive/slab_registry.rs`)
- **feat:** Global Extent Map (GEM) — cross-slab extent tracking with reverse index, COW snapshot cloning, rebuild-from-slabs recovery (`src/volume/gem.rs`)

### 2026-03-19
- **feat:** ublk server — exports BlockDevice as `/dev/ublkbN` via io_uring URING_CMD (replaces NBD)
- **feat:** Direct Linux boot — kernel cmdline and initramfs config generation (replaces iPXE scripts)
- **refactor:** Replace `stormblock nbd` CLI subcommand with `stormblock ublk`
- **refactor:** Migration orchestrator docs updated for ublk (NBD → ublk)
- **BREAKING:** NBD server removed (`src/drive/nbd.rs` deleted, `pub mod nbd` removed)
- **feat:** Placement engine with snapshot-fenced cold copies (`src/placement/`) — extent-level data replication across storage domains
- **feat:** Storage topology types — `StorageTier` (Hot/Warm/Cool/Cold), `Locality` (Local/Remote), `StorageDevice` wrapper
- **feat:** `ColdCopy` — snapshot-fenced replica with per-extent sync bitmap (bitvec), incremental update via `snapshot_diff()`
- **feat:** `PlacementEngine` — cold copy lifecycle management, device registry, async replication with rate limiting

## [v6.0.0] — 2026-03-19

### Added
- **DiskPool**: On-disk pool format with header, VDrive table, first-fit allocator (1 MB alignment), CRC32C checksums, free-space management
- **VDrive**: Offset-translating BlockDevice wrapper over parent device region, with bounds checking
- **NBD server**: Newstyle fixed negotiation protocol, exports any BlockDevice to kernel via `/dev/nbdN` (read/write/disc/flush/trim)
- **RAID 1 dynamic members**: `add_member()` spawns background rebuild, `remove_member()` validates minimum active count — enables live migration
- **DriveType::VDrive**: New variant for virtual drives backed by pool regions
- **Pool REST API**: `GET/POST/DELETE /api/v1/pools` and `/api/v1/pools/{id}/vdrives` for pool and VDrive management
- **RAID member API**: `POST /api/v1/arrays/{id}/members` and `DELETE /api/v1/arrays/{id}/members/{uuid}` for dynamic member management
- **Boot volume manager**: Template creation, per-machine COW snapshot provisioning, iPXE script generation for iSCSI sanboot
- **Migration orchestrator**: Live migrate from iSCSI to local disk via RAID 1 add/rebuild/remove — system never notices
- **CLI subcommands**: `stormblock pool format/list/vdrives/create-vdrive`, `stormblock nbd`, `stormblock migrate`
- **PoolConfig and BootConfig** in configuration parsing
- Pools tracking in AppState for runtime pool management
- 18 new tests (pool header roundtrip, VDrive offset translation, NBD handshake/IO, boot manager, migration)

### Changed
- RAID `members` field refactored from `Vec<MemberInfo>` to `std::sync::RwLock<Vec<MemberInfo>>` for concurrent access
- RAID `capacity` field changed to `AtomicU64` for thread-safe dynamic updates
- All RAID async I/O methods extract `Arc<dyn BlockDevice>` before `.await` (RwLock safety pattern)

## [v5.1.0] — 2026-03-09

### Added
- TLS for cluster RPCs — Raft, heartbeat, and join use HTTPS when `cluster.tls_enabled = true`
- Async replication retry with exponential backoff — retry queue (max 10K entries), up to 8 retries per request, 100ms–30s backoff, Prometheus metrics for retry success/failure/exhausted/dropped
- Fuzz testing for PDU parsers — 6 cargo-fuzz targets covering iSCSI BHS, iSCSI PDU read, iSCSI text params, NVMe-oF common header, NVMe-oF PDU read, NVMe-oF connect data
- StormBase ISO build script (`scripts/build-stormbase-iso.sh`)

### Fixed
- All compiler warnings (unused imports, dead code, unused variables)
- All 55 clippy warnings (Copy vs clone, redundant closures, derive Default, div_ceil, etc.)
- `.gitignore` now covers `target/` everywhere (was only `/target`)

### Changed
- Dockerfile: Alpine 3.21 runtime with storage tools (nvme-cli, smartmontools, fio, iproute2, util-linux, lsblk, e2fsprogs, xfsprogs, jq, ca-certificates)
- Dockerfile: stormblock binary installed to `/usr/bin/stormblock`
- TLS service error type for hyper-util compatibility
- IoUring type annotation for Linux build

## [v5.0.0] — 2026-02-23

### Added
- TLS support for management API via rustls (cert/key config in stormblock.toml)
- Drive health monitoring — SMART data via sysfs with REST endpoint (`GET /api/v1/drives/{id}/smart`)
- iSCSI multi-connection sessions and R2T/Data-Out for large write commands
- NVMe-oF io_uring zero-copy send for C2H data PDUs (Linux, 16KB+ threshold)
- SCSI ALUA (Asymmetric Logical Unit Access) for multipath I/O — REPORT/SET TARGET PORT GROUPS
- VFIO hugepage DMA allocator (MAP_HUGETLB with fallback) and IOVA lookup via /proc/self/pagemap
- NVMe VFIO driver init — open container/group/device, map BAR0, admin queue pair, controller enable
- StormFS registration stub — periodic volume announcement to StormFS metadata cluster

## [v4.0.0] — 2026-02-23

### Added
- Journal recovery and background scrub/verify for RAID engine
- Volume resize (grow/shrink) support with REST API endpoint
- HTMX + Askama web UI for storage management

## [v3.2.0] — 2026-02-19

### Added
- HTMX + Askama web UI for storage management (dashboard, drives, arrays, volumes, exports)

### Changed
- Switch reqwest to rustls-tls for fully static musl builds (no OpenSSL dependency)

### Fixed
- Fix ioctl calls to use `libc::Ioctl` for musl compatibility

## [v3.1.0] — 2026-02-19

### Added
- On-disk metadata persistence for volume state recovery (`--data-dir` flag)
- Binary envelope format with atomic writes and CRC32C checksums
- Restart recovery for extent allocator, thin volumes, and snapshots

## [v3.0.0] — 2026-02-19

### Added
- End-to-end integration tests (FileDevice → RAID 1 → ThinVolume → iSCSI/NVMe-oF target → TCP client)
- Crash recovery tests (journal persist/recovery, superblock validation, extent allocator consistency)
- RAID degraded mode tests (RAID 1 + RAID 5 with failed members)
- Management REST API tests (drives, arrays, volumes, exports, metrics endpoints)
- Volume lifecycle tests (create, snapshot COW, delete, multi-extent writes)
- Criterion micro-benchmarks (parity throughput, extent allocation, PDU parsing)
- fio macro-benchmark scripts (iSCSI + NVMe-oF, 4K random + sequential)
- Container images via Dockerfile for x86_64 and aarch64

### Breaking
- Major version bump for stabilized test/benchmark infrastructure

## [v2.0.0] — 2026-02-19

### Added
- **Phase 3 — Volume manager:** thin provisioning, COW snapshots, extent allocator with free-space bitmap, discard/TRIM handling, snapshot diff for incremental backup
- **Phase 4 — Target protocols:** iSCSI target (RFC 7143, CHAP MD5 auth, full SCSI command set including INQUIRY, READ/WRITE 10/16, READ_CAPACITY, MODE_SENSE, UNMAP, REPORT_LUNS, VPD pages), NVMe-oF/TCP target (fabric connect, discovery subsystem, admin + I/O commands, PDU parsing), per-core reactor pool with CPU pinning
- **Phase 5 — Management plane:** REST API via axum (drives, arrays, volumes, exports endpoints), TOML config parsing with validation, Prometheus metrics endpoint
- **Phase 6 — Cluster scaling:** Raft consensus via openraft 0.9, node discovery and membership, health heartbeat, synchronous and asynchronous replication, volume migration/rebalance, online node addition — all behind `#[cfg(feature = "cluster")]`

### Breaking
- Major version bump for new network protocol subsystems and cluster architecture

## [v1.0.0] — 2026-02-19

### Added
- **Phase 1 — Drive layer:** `BlockDevice` trait (async read/write/flush/discard), page-aligned DMA buffer allocator, SAS backend via io_uring (O_DIRECT, SSD/HDD detection, sysfs metadata), NVMe struct definitions (stub — needs bare metal), FileDevice portable fallback (tokio file I/O for MikroTik/dev/testing), drive enumeration and auto-detection
- **Phase 2 — RAID engine:** RAID 1 (mirror with read balancing), RAID 5 (XOR parity), RAID 6 (dual parity with GF(2^8) multiplication), RAID 10 (striped mirrors), SIMD parity compute (AVX2 x86_64, NEON aarch64, scalar fallback), write-intent bitmap journal with recovery, background rebuild with rate limiting, on-disk superblock format
- CLI entry point with `--device` flag, Ctrl+C graceful shutdown

## [v0.1.0] — 2026-02-17

### Added
- Initial project structure and module layout
- Specification document (`docs/stormblock-spec.md`)
- Source stubs for all planned modules
- Cargo.toml with dependency declarations (openraft 0.9, tokio, axum, io-uring, etc.)

### 2026-08-19
- **chore(deps):** mkfs-ext4 v2.0.0 (with `features = ["std"]`) and fio-ext4
  v1.4.0. `std` became a default feature in mkfs-ext4 so a UEFI driver can link
  its synchronous `no_std` read path — one implementation of the ext4 on-disk
  format for hosts and firmware both, rather than a second reader in firmware
  drifting against this one. `default-features = false` there now leaves the
  `no_std` core, so consumers that want the formatter ask for `std` explicitly.
  Both pins move together so cargo still resolves a single copy of mkfs-ext4.
- **feat:** the initramfs bonds the uplinks that are alike. A node was running
  on one port with a second cabled and idle, and `bond0` existed, was down and
  had no members — because loading the `bonding` module creates one empty bond
  by default and nothing ever put anything in it. Two cables into a machine
  mean somebody intended redundancy.
  `active-backup` by default, and that is a safety decision rather than a
  preference: 802.3ad needs a LAG configured on the switch, and pointing an
  LACP bond at a switch that has none leaves the ports unreliable — on the one
  step of the boot that can strand a node, from an initramfs with no way to
  ask. `rd.stormblock.bond=802.3ad` opts in on a node whose switch is known;
  `rd.stormblock.bond=off` disables it. A bond that cannot get a lease falls
  back to the single ports, and only ports at the top speed are bonded — a
  slow port is a fallback, not a peer.
- **fix:** a failed bond could leave a node with no bridge, and therefore no
  pod network. Two faults, both mine, both introduced with the bonding
  change: warnings inside `net_make_bond` printed to stdout and were captured
  as the device name, so the boot tried to bring up an interface called
  `WARNING: …`; and `net_bring_up` bridged only when `ip link add` *succeeded*,
  which is false when the bridge already exists — so the retry after a failed
  bond silently skipped bridging and put the address straight on the uplink.
  The node got a DHCP lease, had no `stormbr0`, and Cilium died at "unable to
  determine direct routing device" because it is configured with
  `devices: stormbr0` precisely because auto-detection skips bridges.
  The bridge is now created *or reused*, warnings go to stderr, and a bond
  device that is not in `/sys/class/net` is refused whatever it claims to be.
- **fix:** the initramfs never loaded `bridge.ko`, so `ip link add type bridge`
  failed with `RTNETLINK answers: Not supported` and the node came up with its
  address on the raw uplink and no `stormbr0`. Cilium is configured with
  `devices: stormbr0` — auto-detection skips bridges — so it died at "unable
  to determine direct routing device" and the node had no pod network while
  looking perfectly healthy from the outside. The module ships in the
  initramfs; nothing called `modprobe`.
- **feat(initramfs):** a machine with no SMBIOS serial identifies itself by its
  SMBIOS UUID (stormcos#46). A Dell has a service tag and a VM has none —
  Proxmox sets `uuid=` and leaves `serial=` empty — so a machine that was not
  hardware could not be told which image was its own, and dropped to a shell
  saying SMBIOS had no tag, which was true and not useful. The UUID is the
  same kind of fact: one per machine rather than per interface, stable across
  a NIC being replaced, already set by every hypervisor. A MAC was the other
  candidate and is worse on both counts. Serial still wins when it is set, so
  a deliberately-assigned `boothost/flow-1` beats a generated hex string, and
  nothing about the hardware path changes — on a Dell the serial *is* the
  service tag. Placeholder serials (`Not Specified`, `Default string`, `To Be
  Filled By O.E.M.`) are rejected: every VM from one hypervisor would
  otherwise answer the same string and claim each other's images.
