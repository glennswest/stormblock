# The Linux interfaces the engine uses, for StormKernel (#766)

What the pinned static `stormblock` binary asks of the kernel, read from the
code (2026-12-04, v24.47.0 + main). It is the list a StormKernel initramfs has
to provide for `boot-local` and the engine to serve a node's root over ublk
(stormkernel#456), split by when each is needed. "Optional" means the code
asks, and does something else when the kernel says no. Nothing is emulated:
a missing required interface is an error the engine names.

## 1. Required for boot-local and the serving engine

**Block devices.** These are the drives, their partitions, and the node-data
set's ublk device when there is one (`/dev/ublkb65535`, served by stormraid;
#605, #607).
- `open(O_RDWR | O_DIRECT [| O_EXCL])`, `pread`/`pwrite`, `fsync`, `fstat`.
- `ioctl`s: `BLKGETSIZE64`, `BLKSSZGET`. The engine works in 512 and 4096
  logical blocks.
- `fallocate`: `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE`, on file-backed
  slabs only.
- Read from the kernel: `/proc/partitions`, `/sys/block/*`,
  `/sys/class/block`, `/sys/dev/block/M:N`, `/proc/self/mountinfo`, and
  `/proc/cmdline` (the `rd.stormblock.*` words).

**io_uring.** Each drive gets a ring on its own thread (`drive::direct`).
- Opcodes: `READ`, `WRITE`, `READ_FIXED`, `WRITE_FIXED`, `FSYNC`, `NOP`.
- An `eventfd` (`EFD_CLOEXEC | EFD_NONBLOCK`) registered for completions, and
  `io_uring_enter` with a timeout (`submit_with_args`, #752).
- *Fallback:* if `io_uring_setup` fails, the drives are served through the
  blocking pool with `pread`/`pwrite` on the same `O_DIRECT` fds
  (`io_uring unavailable (…); O_DIRECT through the blocking pool`). ublk has
  no fallback; see below.

**ublk.** It needs `ublk_drv`, `/dev/ublk-control` and `/dev/ublkcN`.
- io_uring with `IORING_SETUP_SQE128` for `URING_CMD`. It also uses
  `IORING_SETUP_SINGLE_ISSUER` and `IORING_SETUP_DEFER_TASKRUN`.
- Control commands, ioctl-encoded (`UBLK_F_CMD_IOCTL_ENCODE`):
  - `ADD_DEV`, `SET_PARAMS`, `START_DEV`, `STOP_DEV`, `DEL_DEV`,
    `GET_DEV_INFO`;
  - `GET_FEATURES` (absent on an older kernel: then nothing optional is
    asked);
  - `START_USER_RECOVERY`, `END_USER_RECOVERY`;
  - `UPDATE_SIZE`.
- Per-queue I/O: `FETCH_REQ` and `COMMIT_AND_FETCH_REQ`. With `BATCH_IO`:
  `PREP_IO_CMDS`, `FETCH_IO_CMDS` (multishot, `IORING_CQE_F_MORE`) and
  `COMMIT_IO_CMDS`.
- Request ops served: `READ`, `WRITE`, `FLUSH`, `DISCARD`, `WRITE_ZEROES`,
  with `UBLK_IO_F_FUA`.
- Params: `BASIC` (logical/physical block size, `UBLK_ATTR_VOLATILE_CACHE`,
  `UBLK_ATTR_FUA`) and `DISCARD`.
- The I/O descriptor area is `mmap`ed from `/dev/ublkcN` (`MAP_SHARED |
  MAP_POPULATE`, `PROT_READ`).
- `mknod`: the engine makes `/dev/ublkcN` (char) and `/dev/ublkbN` (block)
  itself when no devtmpfs/udev makes them in time, from `/sys/class/ublk-char`
  and `/sys/block/ublkbN/dev`.
- Device flags, by what the kernel offers:
  - **always:** `URING_CMD_COMP_IN_TASK`, `CMD_IOCTL_ENCODE`;
  - **if offered:** `UPDATE_SIZE` (else no resize), `BATCH_IO`,
    `AUTO_BUF_REG + USER_COPY` (zero copy, #505);
  - **required for a root:** `USER_RECOVERY` with `USER_RECOVERY_REISSUE`.

**Across `switch_root`.** The initramfs engine's devices are handed to the
node's engine (`adopt-ublk`, `drive::handover`).
- `START_USER_RECOVERY`, a new server, then `END_USER_RECOVERY`, and waiting
  for `UBLK_S_DEV_LIVE`.
- A device made without `USER_RECOVERY` cannot be handed over: whatever
  serves it can then never be restarted, and a root on it is lost with its
  server.
- `REISSUE` turns what was in flight at the hand-over into a pause instead
  of an EIO.

**Process.**
- `mlockall(MCL_CURRENT | MCL_FUTURE)`: best effort. A refusal is said and
  the engine goes on, but a root served from a process that can be paged
  out can deadlock on its own page-in.
- `/proc/self/oom_score_adj` = -1000 (#685).
- `setrlimit(RLIMIT_NOFILE)` up to `/proc/sys/fs/nr_open`, because every
  export is fds (#522).
- `sched_setaffinity` for the per-core reactor.
- Signals: `SIGTERM`, `SIGINT` and `SIGHUP` handled, `SIGPIPE` ignored.
  `SIGUSR1` is the screen's (section 3).
- `/dev/kmsg`: read for the kernel's lines about a drive, written for
  console lines.

## 2. Needed only when the node reaches beyond its own disk

- **TCP** (`AF_INET`, `AF_INET6`, `SO_RCVBUF`): the engine's own NVMe/TCP
  initiator, for a boot or a flow-over from an appliance's slabs. This is
  not the kernel's `nvme-tcp`. It also covers HTTP(S) to forge (claims, the
  install-config) and the management API on :9090.
  - A boot from the node's own disk with nothing remote needs only the API
    listener. This is the path a StormKernel root boot takes first.
  - With slabs on an appliance, `boot-local` needs an address and a route
    to it before it starts. On StormKernel, that's flowsdn's job
    (stormkernel#456).
- **Netlink** (`AF_NETLINK`, `NETLINK_KOBJECT_UEVENT`): drive add and remove
  events (#593). Without them, drives that arrive later are found by rescan.
- `getifaddrs` and `gethostname`: which addresses to answer on, and the
  node's name.

## 3. Install and maintenance only (not the root path)

These are needed only by the install's format and lay, and by the
maintenance and diagnostic verbs.
- `SG_IO` on `/dev/sgN`: FORMAT UNIT, the sense, mode and log pages, VPD,
  the write test (#595, #625, #627, #642).
- `MPT3COMMAND` on `/dev/mpt3ctl`: the LSI/Broadcom card's own view
  (#611).
- `NVME_IOCTL_ADMIN_CMD`: NVMe drive details.
- `BLKDISCARD`, `BLKZEROOUT`, `BLKRRPART`: the lay clears the front of a
  drive and re-reads its table.
- `mount` of a volume (`ext4`, `erofs`, `vfat`, `xfs`, `ext2`, tried in that
  order; `MS_RDONLY`): image survey and seeding.
- The screen and the power button: `KDSETMODE`, `KDGKBMODE`, `KDSKBMODE`,
  `VT_ACTIVATE`, `VT_WAITACTIVE`, `/dev/dri`, `/dev/input/event*`, and
  `reboot(LINUX_REBOOT_CMD_POWER_OFF)` (#618, #635).
- `/sys/firmware/efi/efivars` (the firmware's boot name, #249),
  `/sys/class/dmi/id/*` and `/sys/fs/pstore`.

## What #766 still needs from StormKernel

These come from stormkernel#456 and are not stormblock's.
- `ublk_drv` with `USER_RECOVERY` and `USER_RECOVERY_REISSUE`.
- io_uring with `SQE128`, `URING_CMD` and multishot.
- `O_DIRECT` on SAS/SATA/NVMe block devices.
- devtmpfs or node creation.
- For remote slabs: networking (flowsdn over eBPF, stormkernel-bpf#11,
  stormkernel-net#59/#66).

The acceptance boot (the root served by this engine above a stormraid
node-data set, read/write/FLUSH/FUA, reboot, a server restart, a degraded
set) is run on StormKernel KVM once those land. The same binary is checked on
Linux by `check.sh`'s runtime tests and the stormcos installs.
