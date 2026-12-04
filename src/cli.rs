//! The `stormblock` command line (moved from `main.rs`, #209).
//!
//! StormBlock — Pure Rust Enterprise Block Storage Engine
//!
//! Single binary serving NVMe-oF/TCP and iSCSI targets from
//! the drives the kernel opens (NVMe, SAS, SATA: O_DIRECT, io_uring).

use std::sync::Arc;

use clap::Parser;

use crate::drive::{self, BlockDevice};
use crate::drive::slab::{Slab, SlabRole, DEFAULT_SLOT_SIZE as SLAB_SLOT_SIZE};
#[cfg(feature = "iscsi")]
use crate::boot_iscsi::{BootDiskLayout, IscsiBootManager};
use crate::placement::topology::StorageTier;
use crate::raid::{RaidArrayId, RaidLevel};
use crate::volume::VolumeManager;
use crate::target::{self, reactor::{ReactorConfig, ReactorPool}};
use crate::mgmt::{self, AppState, DriveInfo};
use crate::mgmt::config::{StormBlockConfig, parse_size};
#[cfg(feature = "cluster")]
use crate::cluster;

#[derive(Parser)]
#[command(name = "stormblock", version, about = "Pure Rust block storage engine")]
struct Cli {
    /// Path to configuration file
    #[arg(short, long, default_value = "/etc/stormblock/stormblock.toml")]
    config: String,

    /// Device paths to open (overrides config file)
    #[arg(short, long)]
    device: Vec<String>,

    /// Create a RAID array from the specified devices
    #[arg(long, value_parser = parse_raid_level)]
    raid: Option<RaidLevel>,

    /// Stripe size in KB for RAID 5/6/10 (default: 64)
    #[arg(long, default_value = "64")]
    stripe_kb: u64,

    /// Create thin volumes (format: name:size, e.g. data:100G)
    #[arg(long = "volume", value_parser = parse_volume_spec)]
    volumes: Vec<VolumeSpec>,

    /// iSCSI listen address; else `[iscsi] listen_addr`, else 0.0.0.0:3260
    /// (#164: a flag left unset no longer overrides the file)
    #[cfg(feature = "iscsi")]
    #[arg(long)]
    iscsi_addr: Option<String>,

    /// iSCSI target name (IQN); else `[iscsi] target_name`, else
    /// iqn.2024.io.stormblock:default
    #[cfg(feature = "iscsi")]
    #[arg(long)]
    iscsi_target_name: Option<String>,

    /// CHAP username for iSCSI authentication
    #[cfg(feature = "iscsi")]
    #[arg(long)]
    chap_user: Option<String>,

    /// CHAP secret for iSCSI authentication
    #[cfg(feature = "iscsi")]
    #[arg(long)]
    chap_secret: Option<String>,

    /// Disable iSCSI target
    #[cfg(feature = "iscsi")]
    #[arg(long)]
    no_iscsi: bool,

    /// NVMe-oF/TCP listen address; else `[nvmeof] listen_addr`, else
    /// 0.0.0.0:4420
    #[arg(long)]
    nvmeof_addr: Option<String>,

    /// NVMe-oF subsystem NQN; else `[nvmeof] nqn`, else
    /// nqn.2024.io.stormblock:default
    #[arg(long)]
    nvmeof_nqn: Option<String>,

    /// Disable NVMe-oF/TCP target
    #[arg(long)]
    no_nvmeof: bool,

    /// Number of reactor cores (0 = auto-detect)
    #[arg(long, default_value = "0")]
    reactor_cores: usize,

    /// The node's data directory: volume metadata, the token file, templates,
    /// synonyms, `/v1` state and `/serve/v1`. Wins over `[management] data_dir`
    /// (#163)
    #[arg(long)]
    data_dir: Option<String>,

    /// Subcommand (slab, ublk, migrate)
    #[command(subcommand)]
    command: Option<SubCommand>,
}

#[derive(clap::Subcommand)]
enum HbaAction {
    /// The card's view on stdout, a `card:` line each: its phys, links,
    /// enclosures, and every drive it lists with its SAS address, slot,
    /// type, state (`ready`, `not ready`, `no target`) and Linux devices; a
    /// drive with no SCSI device asked INQUIRY and TEST UNIT READY through
    /// the card unless `--no-probe`.
    View {
        /// Only the card on this PCI function.
        #[arg(long)]
        pci: Option<String>,
        #[arg(long)]
        no_probe: bool,
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// `PCI:sas-0xADDR` per drive the card lists that Linux has no SCSI
    /// device for (the inventory waits and rescans for these).
    Pending {
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// `PCI N`: how many drives each card lists (the expected count).
    Count {
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// The drive rows as one JSON array (`card_rows` in local-disk.json).
    Json {
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// A drive's own low-level answers (#611): identity, VPD pages, READ
    /// CAPACITY 16, LOG SENSE health pages, grown defects, caching. Through
    /// its sg node, or the card when the kernel has none. JSON on stdout.
    Details {
        /// Its SAS address (`0x5000cca2…`).
        #[arg(long)]
        sas: String,
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// A drive's firmware (#621): the vendor's microcode image downloaded with
    /// WRITE BUFFER (mode 0x0e then activate, or `--mode 0x07`) through sg or
    /// the card, the revision by INQUIRY before and after. `--confirm` is the
    /// drive's SAS address. Never another vendor's image (a vendor-locked
    /// drive, a NetApp X378, takes NetApp's `.LOD` packages only).
    Firmware {
        #[arg(long)]
        sas: String,
        #[arg(long)]
        file: String,
        #[arg(long)]
        confirm: String,
        #[arg(long, default_value = "0x0e")]
        mode: String,
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long = "devdir", default_value = "/dev")]
        devdir: String,
    },
    /// The link-rate policy (#642, #646): hold the HBA phy facing a drive at
    /// a maximum rate (`--max 6`, Gbit/s) and reset its link; `--max hw`
    /// gives it back what the hardware can. The drive's own programmed
    /// maximum (mode page 0x19/1) is raised to the rate first when it
    /// programs less (`hw`: its hardware maximum). Then the link negotiated
    /// is said, and its counters, both sides, watched for `--watch` seconds.
    /// `--dev /dev/sdb` (or an sg node) or `--sas`.
    Linkrate {
        #[arg(long)]
        sas: Option<String>,
        #[arg(long)]
        dev: Option<String>,
        #[arg(long)]
        max: String,
        /// Seconds to watch the link's counters after (0: not watched).
        #[arg(long, default_value_t = 60)]
        watch: u64,
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long = "devdir", default_value = "/dev")]
        devdir: String,
    },
    /// A drive's pages (#636): every VPD page it lists (standard ones said,
    /// vendor ones raw with their strings) and the mode pages 0x03 0x08 0x0A
    /// 0x19 0x1A 0x1C (current and changeable values, the control page's
    /// bits named). Several drives (or `--compare`): side by side, the bytes
    /// that differ from the first drive's in brackets. Read only.
    Pages {
        /// SAS addresses (`0x5000cca2…`)
        #[arg(required = true)]
        sas: Vec<String>,
        #[arg(long)]
        compare: bool,
        /// Each drive's pages as JSON instead
        #[arg(long)]
        json: bool,
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// After a format (#620): one round of bringing the drive back. TEST
    /// UNIT READY, START UNIT when it asks for one, READ CAPACITY 16, through
    /// its sg node or the card; with `--kick`, Linux is asked to find it
    /// (its host scanned, its phy's link reset). One line on stdout. Exit 0:
    /// Linux has a device for it; 2: ready on the card, no Linux device yet;
    /// 3: not ready; 1: the card does not list it.
    Ready {
        #[arg(long)]
        sas: String,
        #[arg(long)]
        kick: bool,
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// The write-test matrix on a drive at the format it has (#627):
    /// WRITE(16) of one block at LBA 0 and at the last LBA with WRPROTECT 0
    /// (the drive makes the PI), then 1 (the host's, T10-DIF guard and the
    /// LBA as reference tag), each read back with RDPROTECT 0 and 1; the
    /// sense, TEST UNIT READY and the card's link after each step; mode pages
    /// 0x03/0x08/0x0A/0x19/0x1A/0x1C and log pages 0x0E/0x15 before and
    /// after. **Overwrites those two blocks**: `--confirm` is its SAS address.
    WriteTest {
        #[arg(long)]
        sas: String,
        #[arg(long)]
        confirm: String,
        /// The whole run as JSON on stdout, after the lines
        #[arg(long)]
        json: bool,
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// The read test (#652), read only: sequential 1 MiB and 4 MiB reads
    /// (`--mib` each, from `--offset-pct` into the drive) through the block
    /// device (O_DIRECT, the kernel's DIF path) and through sg (READ(16)
    /// RDPROTECT 0), random 4 KiB reads for `--secs`, the drive's caching,
    /// control, power-condition and informational-exceptions pages and its
    /// background scan; every drive at once, each ranked against the best of
    /// its class (same rpm and size): ok, slow (< 80 %), very_slow (< 50 %).
    ReadTest {
        /// SAS addresses; none (or `--all`): every present drive the card lists
        sas: Vec<String>,
        #[arg(long)]
        all: bool,
        /// Block devices instead (`/dev/sda`): by their SAS address on a
        /// card, else (#661: SATA on the board) through the device itself
        #[arg(long = "dev-name")]
        dev_name: Vec<String>,
        #[arg(long, default_value_t = 1024)]
        mib: u64,
        #[arg(long, default_value_t = 10)]
        offset_pct: u8,
        #[arg(long, default_value_t = 10)]
        secs: u64,
        /// The results as JSON into this file (/init: /run/stormblock/read-test.json)
        #[arg(long)]
        out: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// A sustained sequential write (#661): `--gib` from `--offset-pct` into
    /// the drive in 4 MiB O_DIRECT writes, timed in `--step-mib` steps each
    /// synced, so a DRAM-less SSD's cliff (its SLC cache full) shows: each
    /// step's MB/s, the peak, the floor and where it first fell below half.
    /// For any block device (SATA on the board too). **Overwrites that
    /// range**: `--confirm` is the device again, and a drive in use (the
    /// layout, a holder, a mount, a stormraid member, any process holding it
    /// open: the engine's slabs) is refused with every reason.
    WriteCliff {
        #[arg(long)]
        dev: String,
        #[arg(long)]
        confirm: String,
        #[arg(long, default_value_t = 4)]
        gib: u64,
        #[arg(long, default_value_t = 50)]
        offset_pct: u8,
        #[arg(long, default_value_t = 256)]
        step_mib: u64,
        #[arg(long)]
        json: bool,
    },
    /// An action on a drive (#611): spin_up, spin_down, self_test,
    /// self_test_extended, or format (`--block-size`, `--pi none|type1`;
    /// every byte on the drive is lost). `--wait` follows a format to its
    /// end, a line a minute, then asks the kernel to look again.
    Act {
        #[arg(long)]
        sas: String,
        #[arg(long)]
        action: String,
        #[arg(long)]
        block_size: Option<u32>,
        #[arg(long)]
        pi: Option<String>,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value = "/sys")]
        sys: String,
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
}

#[derive(clap::Subcommand)]
enum HotplugAction {
    /// Watch: `add|remove DEV serial=… wwid=… controller=… bay=… bytes=…
    /// ready=0|1 at=EPOCH`, a line each, appended to `--out` (and on stdout
    /// without it); `--say` also tells each on stderr, for the console.
    Watch {
        #[arg(long)]
        out: Option<String>,
        #[arg(long)]
        say: bool,
        /// Where sysfs is (tests).
        #[arg(long, default_value = "/sys")]
        sys: String,
    },
}

#[derive(clap::Subcommand)]
enum SubCommand {
    /// Slab extent store management
    Slab {
        #[command(subcommand)]
        action: SlabAction,
    },
    /// Build and inspect disk images and ISOs made of pallets
    Image {
        #[command(subcommand)]
        action: ImageAction,
    },
    /// Pallets — sealed, versioned sets of images, several per drive
    Pallet {
        /// Drives to work with (files or /dev nodes; a file is a drive like
        /// any other). Repeat for several.
        #[arg(long = "drive", global = true)]
        drives: Vec<String>,
        #[command(subcommand)]
        action: PalletAction,
    },
    /// Collect everything needed to debug this node into one directory.
    ///
    /// The bundle someone can send you when the node is not the one in front
    /// of you: what the kernel saw, what the storage layer thinks it has, and
    /// the contents of the log volumes. Read-only throughout — a diagnostic
    /// that can change what it is diagnosing is not one.
    MustGather {
        /// Slab device, partition or image file to read. Repeatable. With
        /// none, the slabs this node is serving are used.
        #[arg(long)]
        slab: Vec<String>,
        /// Metadata directory, if the slab does not carry its own.
        #[arg(long)]
        meta: Option<String>,
        /// Where to write the bundle.
        #[arg(long, default_value = "/tmp/stormblock-must-gather")]
        out: String,
        /// Also copy the contents of these volumes, by name. Repeatable.
        /// Volumes whose name contains "log" or "data" are included anyway.
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Skip volume contents — inventory and node state only.
        #[arg(long)]
        no_contents: bool,
        /// Largest file to copy out of a volume, in MB.
        #[arg(long, default_value = "32")]
        max_file_mb: u64,
    },
    /// Build a golden filesystem image from a tar archive.
    ///
    /// The conversion a node's build has always needed and has been doing with
    /// `mkfs`, a loop mount and `tar -x` as root. Every piece of it already
    /// exists here — the same code the registry uses to lay an image's layers
    /// into a volume — and none of it needs a mount, a loop device or
    /// privileges: the filesystem is written directly through the ext4 writer.
    ///
    ///   podman export "$cid" | stormblock golden --out fedora.img --size 512M
    ///
    /// Or from a volume in a slab, with no engine running (#87): the round
    /// trip back from `stormblock clone`:
    ///
    ///   stormblock golden --slab work.slab --from-volume work1 --out new.img
    Golden {
        /// Where to write the image.
        #[arg(long)]
        out: String,
        /// How big to make it, e.g. `512M`, `2G`. Needed when building from
        /// tars; a volume's image is the volume's size.
        #[arg(long)]
        size: Option<String>,
        /// Write this volume (name or UUID) of `--slab` out as the image,
        /// instead of building one from tars (#87). Sparse; an ext4 volume is
        /// checked first (`--fsck`).
        #[arg(long = "from-volume")]
        from_volume: Option<String>,
        /// The slab (device, partition or image file) `--from-volume` is in.
        /// Repeatable.
        #[arg(long)]
        slab: Vec<String>,
        /// Metadata directory, if the slab does not carry its own.
        #[arg(long)]
        meta: Option<String>,
        /// With `--from-volume`: also seal the volume in the slab, so it is a
        /// golden there too and can be cloned again with `clone --golden`.
        #[arg(long)]
        seal: bool,
        /// Filesystem label. Defaults to the output file's stem.
        #[arg(long)]
        label: Option<String>,
        /// Archive to unpack, or `-` for standard input. Repeatable, applied
        /// in order — which is how a container image's layers go on.
        #[arg(long = "tar")]
        tars: Vec<String>,
        /// Honour OCI whiteouts (`.wh.` entries) while unpacking. On by
        /// default, because layers are the usual source and a flattened export
        /// simply has none.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        whiteouts: bool,
        /// Format it as what it is: a filesystem nothing will ever write to.
        ///
        /// A content golden is sealed at build time and mounted read-only for
        /// the life of the image; a workload that needs to write takes a PVC.
        /// So it needs no journal — a journal exists to make a write
        /// survivable, and there are no writes — and none of the 5% of blocks
        /// ext4 reserves for root to recover a full filesystem. Both are pure
        /// overhead in every clone, on every node, for ever.
        ///
        /// Not the default, and deliberately: a blank template is cloned and
        /// then written, and one of those without a journal is a data loss
        /// waiting for a power cut.
        #[arg(long = "read-only")]
        read_only: bool,
        /// Check the result before writing it out. A golden that does not
        /// check out is one every clone of it inherits.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        fsck: bool,
    },
    /// Import a golden into a slab and CoW-clone it as a volume (#87).
    ///
    /// With no engine running: the golden image (raw, qcow2, vmdk) is
    /// imported once as a sealed volume `golden-<stem>-<sha16>`, found again
    /// by its content's sha256 the next time, and a copy-on-write clone of it
    /// is made with its own filesystem UUID, checked, and recorded in the
    /// slab. Then `attach --slab … --volume <name> --mount <dir>` mounts it,
    /// and `golden --from-volume <name>` writes the result out.
    ///
    ///   stormblock slab format --device work.slab --size 8G
    ///   stormblock clone --slab work.slab --golden fedora.img --name work1
    ///   stormblock attach --slab work.slab --volume work1 --mount /mnt
    Clone {
        /// Slab device, partition or image file. Repeatable.
        #[arg(long, required = true)]
        slab: Vec<String>,
        /// Metadata directory, if the slab does not carry its own.
        #[arg(long)]
        meta: Option<String>,
        /// The golden: an image file to import (once), or the name or UUID of
        /// a sealed volume already in the slab.
        #[arg(long)]
        golden: String,
        /// The clone's name.
        #[arg(long)]
        name: String,
        /// Grow the clone to this size (`2G`); never smaller than the golden.
        #[arg(long)]
        size: Option<String>,
    },
    /// Attach a slab and export (and optionally mount) any volume in it.
    ///
    /// The debugging and rescue door: point it at a disk, an image file or a
    /// partition and look at what is inside without booting the node that
    /// owns it. With no --volume it lists what is there, so finding out and
    /// getting in are the same command.
    Attach {
        /// Slab device, partition or image file. Repeatable.
        #[arg(long, required = true)]
        slab: Vec<String>,
        /// Metadata directory, if the slab does not carry its own.
        #[arg(long)]
        meta: Option<String>,
        /// Volume to export, by name or UUID. Repeatable. With none, the
        /// volumes are listed and nothing is attached.
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Export every volume in the slab.
        #[arg(long)]
        all: bool,
        /// Mount each exported volume under this directory, by name.
        #[arg(long)]
        mount: Option<String>,
        /// Read-only: mount `ro`, and refuse anything that would write.
        ///
        /// The right default for looking at a node's disk while something
        /// else may still own it.
        #[arg(long)]
        ro: bool,
        /// Attach even though the kernel says another server is serving this
        /// volume. Two writers on one volume corrupt it silently, so this is
        /// never the first thing to try.
        #[arg(long)]
        force: bool,
    },
    /// Boot from iSCSI — create partitioned disk with ublk devices
    #[cfg(feature = "iscsi")]
    BootIscsi {
        /// iSCSI target portal (IP address)
        #[arg(long)]
        portal: String,
        /// iSCSI target port (default: 3260)
        #[arg(long, default_value = "3260")]
        port: u16,
        /// iSCSI target IQN
        #[arg(long)]
        iqn: String,
        /// Partition layout (format: name:size,... e.g. esp:256M,boot:512M,root:6G,swap:1G,home:rest)
        #[arg(long)]
        layout: String,
        /// Export each partition as /dev/ublkbN (requires Linux 6.0+ with ublk_drv loaded)
        #[arg(long)]
        ublk: bool,
        /// Format the target even when it holds a slab or other data,
        /// destroying it (#162). Without it, a slab already there is opened
        /// and its volumes kept, and a target that is neither blank nor a
        /// slab with records is refused.
        #[arg(long)]
        format: bool,
    },
    /// Take over the ublk devices an earlier server created, without the
    /// block devices ever disappearing
    ///
    /// The handover the boot needs: the engine the initramfs started cannot be
    /// restarted — `switch_root` deleted the filesystem its binary came from —
    /// so the long-term owner has to be a process that lives in a golden and
    /// can be supervised. This is how it takes the devices on.
    AdoptUblk {
        /// Slab device or file path(s), as `boot-local` was given them.
        ///
        /// Optional: the server being taken over wrote down which slabs it
        /// opened, and that record is the default.
        #[arg(long)]
        slab: Vec<String>,
        /// Volume to serve on each device, in ublk device order: the first is
        /// `/dev/ublkb0`, and so on. Must match what the previous server had.
        ///
        /// Optional, and better left out. The incumbent recorded exactly which
        /// volume is behind each device it created, so this is derived rather
        /// than repeated — a list kept by hand in two places is one that
        /// disagrees with itself the first time the node gains a volume, and
        /// standing a server down abandons every device left off it.
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Metadata directory, if the slab does not carry its own
        #[arg(long)]
        meta: Option<String>,
        /// When the incumbent's engine version (from the handover record) is
        /// not this one's, or it recorded none (#189): `warn` (say so loudly,
        /// take over) or `refuse` (exit before standing it down; it serves
        /// on).
        #[arg(long, env = "STORMBLOCK_ADOPT_VERSION_MISMATCH", default_value = "warn")]
        version_mismatch: crate::drive::handover::VersionPolicy,
        /// Also serve the management API here (e.g. `127.0.0.1:9090`).
        ///
        /// The process that holds the slab is the engine, and it is the only
        /// one that can be: the slab has a single writer, so a second process
        /// cannot open it to answer for it. Without this the node serves its
        /// root and nothing can ask it for a volume, a template or a clone —
        /// which reads, from the other side, as connection refused.
        #[arg(long)]
        api: Option<String>,
        /// Where the API keeps the state that is not the slab's — templates,
        /// the /v1 record, the wiring table. The slab carries its own volume
        /// metadata, but nothing else has anywhere to live, and without this
        /// a template minted now is gone at the next boot.
        #[arg(long)]
        data_dir: Option<String>,
    },
    /// Ask the appliance which image this machine boots, and print somewhere
    /// to attach it from.
    ///
    /// The kernel command line is baked into the image and is therefore the
    /// same on every node that boots it, so it cannot name a per-machine
    /// namespace. The service tag can: it identifies the machine rather than
    /// one of its network cards, and survives a card being swapped. This is
    /// the same `boothost/<tag>` claim the firmware makes one stage earlier —
    /// by the time Linux is up the firmware's block device is gone with the
    /// UEFI that published it, so the node has to ask again in its own right.
    ///
    /// Prints the attach URI on stdout and nothing else, so it can be used
    /// directly as `--slab`:
    ///
    ///   stormblock boot-local --slab "$(stormblock boot-claim --boothost URL)"
    /// The install's page and progress record on this node (#616): `/` and
    /// `/install` (the page), `GET /api/v1/install/progress` (the record,
    /// built from what `/init` writes under `--run`). Read only, no token:
    /// what an operator opens on the host while the installer runs. `/init`
    /// runs it until switch_root; the node's engine serves the same after.
    InstallStatus {
        #[arg(long, default_value = "0.0.0.0:9090")]
        listen: String,
        #[arg(long, default_value = crate::install_progress::RUN)]
        run: std::path::PathBuf,
    },
    /// Remove the ublk devices whose server process is gone (#763): what
    /// `/init`'s root fallback runs once the engine whose root would not
    /// mount has stopped, so neither the next engine nor the wait for its
    /// root finds the old ones. A device a live process serves is left.
    UblkClearOrphans,
    /// The power button while the initramfs runs (#635): a press (a
    /// person's, or a BMC's soft off) stops the storage engine and the
    /// screen, syncs and powers off, instead of nothing until the power is
    /// cut. `/init` runs it until switch_root.
    PowerButton {
        #[arg(long, default_value = crate::install_progress::RUN)]
        run: std::path::PathBuf,
    },
    /// The boot and install screen on the machine's own display (#618): the
    /// install's record (#616, the same as the page on :9090) drawn every
    /// second through DRM, F2 the log on tty2, F1 back. No display: nothing
    /// drawn, and it exits. `/init` runs it; SIGTERM ends it and gives the
    /// display back. `--snapshot FILE` draws the record once into a PNG.
    Screen {
        #[arg(long, default_value = crate::install_progress::RUN)]
        run: std::path::PathBuf,
        /// A DRM card (`/dev/dri/card0`); else the first with a display
        #[arg(long)]
        card: Option<std::path::PathBuf>,
        #[arg(long)]
        snapshot: Option<std::path::PathBuf>,
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
    },
    /// The initramfs's log over the network (#477): follow files from their
    /// start and send every line as a stormcast frame, to the group and to
    /// the syslog collector `stormpump.syslog=` or an install-config's
    /// `syslog:` names, once the network is up. Runs until SIGTERM, then
    /// sends what is left. Writes nothing to stdout or stderr; its own lines
    /// go to `--status` and over the network.
    Logcast {
        /// A file to follow and the APP-NAME its lines carry: `PATH=TAG`.
        #[arg(long = "follow", required = true, value_parser = parse_follow)]
        follow: Vec<(std::path::PathBuf, String)>,
        /// install-config files to read `syslog:` from, in order, while the
        /// command line names no collector.
        #[arg(long = "install-config")]
        install_config: Vec<std::path::PathBuf>,
        /// The stormcast group; `off` sends to a named collector only.
        #[arg(long, default_value = stormcast::DEFAULT_GROUP)]
        group: String,
        /// Where logcast says what it did.
        #[arg(long, default_value = "/run/stormblock/logcast.status")]
        status: std::path::PathBuf,
        /// How long a stop waits for the network to send what is left.
        #[arg(long, default_value_t = 3)]
        drain_secs: u64,
        /// The APP-NAME of a followed file the console also shows, so another
        /// followed file (/init's log) holds a copy of its lines: the copies
        /// are not sent again.
        #[arg(long)]
        console_copy: Option<String>,
    },
    /// Repair an ext4 filesystem a mount refused (#532), as `e2fsck -fy` would:
    /// the journal, the passes, and the orphan file blocks the kernel reads at
    /// mount and mkfs-ext4's check does not. `/init` runs it on a device the
    /// kernel just refused. Refused while the device is in use (mounted).
    /// Exit 0: a mount should take it; 1: still damaged; 2: not ext4, or the
    /// device cannot be opened (nothing written).
    Ext4Repair {
        /// The device (a /dev/ublkbN, or an image file).
        device: String,
    },
    /// Ask the network for an appliance (#104): a query on the multicast
    /// group, answered by every engine that serves boot claims. Prints each
    /// answer's URL, one a line. Exit 0: something answered; 1: nothing.
    /// `/init` runs it only with `rd.stormblock.discover=on`, and tries what
    /// it prints last.
    Discover {
        /// How long to wait for answers, in milliseconds.
        #[arg(long, default_value_t = 2000)]
        wait_ms: u64,
    },
    /// Drives that come and go after the storage inventory (#593): one line
    /// per whole drive added or removed, from the kernel's uevents (no udev),
    /// each with its serial, WWID, controller and bay. `/init` runs it from
    /// the inventory until the layout is written, and lays a drive that
    /// arrived in time. Runs until killed.
    Hotplug {
        #[command(subcommand)]
        action: HotplugAction,
    },
    /// The SAS card's own inventory (#611, #595): mpt2sas/mpt3sas through
    /// `/dev/mpt3ctl` (MPI2 SAS IO Unit 0, SAS Device 0, Enclosure 0), each
    /// drive then matched to Linux by SAS address. A drive the kernel made no
    /// target for is a row all the same. Exit 0 with nothing when there is
    /// no mpt card.
    Hba {
        #[command(subcommand)]
        action: HbaAction,
    },
    /// Tell the appliance which long step the install under way is in, and
    /// how far it got (#573): `/init` says `formatting` once a minute while
    /// the drives format, so the install's record shows it. One try with a
    /// 10 s limit, never fatal: exit 0 said, 1 not (a line on stderr says
    /// why), 3 no install ticket (no install the appliance asked for).
    InstallReport {
        /// The step: `formatting`.
        #[arg(long)]
        stage: String,
        /// Its progress, one line.
        #[arg(long, default_value = "")]
        detail: String,
    },
    BootClaim {
        /// The appliance, e.g. http://192.168.31.202:9090
        #[arg(long, required = true)]
        boothost: String,
        /// The machine's identity, exactly as the synonym names it.
        ///
        /// Not discovered here. stormbootx reads it from SMBIOS and claims on
        /// it before Linux exists (`smbios.rs`, `registry.rs`); this is that
        /// same string handed down. Two implementations of "who is this
        /// machine" would drift, and the one in firmware is the one that has
        /// been proven on hardware.
        #[arg(long, required = true)]
        tag: String,
        /// Synonym namespace holding the per-machine decision.
        #[arg(long, default_value = "boothost")]
        namespace: String,
        /// How long to keep trying. A node boots faster than the appliance
        /// reboots, and a machine that gives up first needs a human.
        #[arg(long, default_value_t = 120)]
        timeout_secs: u64,
        /// Bearer token, for an appliance that requires one (#107). Falls
        /// back to `$STORMBLOCK_API_TOKEN`.
        ///
        /// A claim is a write — it hands this machine a clone and marks it
        /// taken — so on a closed appliance it needs a credential. The kernel
        /// command line is the only place an initramfs has to carry one, and
        /// that means every machine booting that image shares it: it is a
        /// fleet token, worth no more than the boot network it travels on.
        #[arg(long)]
        token: Option<String>,
    },
    /// Boot from a local slab — attach an existing slab + metadata
    /// non-destructively and export the boot volume as /dev/ublkb0
    BootLocal {
        /// Slab device or file path(s) (e.g. root.slab). Paired with the
        /// array records in volumes.dat in order.
        #[arg(long, required = true)]
        slab: Vec<String>,
        /// Metadata directory containing volumes.dat (default: "meta" next
        /// to the first slab)
        #[arg(long)]
        meta: Option<String>,
        /// Boot volume, by UUID or name (overrides --boot-config)
        #[arg(long)]
        volume: Option<String>,
        /// initramfs handoff config ([boot] volume = "...")
        #[arg(long, default_value = "/etc/stormblock/boot.toml")]
        boot_config: String,
        /// Also export this volume (UUID or name) as /dev/ublkb1
        #[arg(long)]
        image_store: Option<String>,
        /// Also export a writable volume (UUID or name), one per flag, at the
        /// next /dev/ublkb index after root (and image-store). Order is
        /// preserved so the caller can map each to its mount point. Used for
        /// stormcos's thin /var and /var/lib/containers volumes.
        #[arg(long = "writable")]
        writable: Vec<String>,
        /// After root is up, migrate the slab to this local disk in the
        /// background (zeroboot flow-over)
        #[arg(long)]
        local_disk: Option<String>,
        /// Tier for the --local-disk destination slab
        #[arg(long, default_value = "hot")]
        local_tier: String,
        /// Take --local-disk even though it already carries a data slab,
        /// destroying the identity on it. Never inferred: a policy cannot
        /// decide this, only somebody who knows the drive is spent.
        #[arg(long)]
        local_disk_force: bool,
        /// The drive for the system half when it is not --local-disk (#402):
        /// the drive stormdrive designates `system`. The system half is laid
        /// there, sized to the drive with room for an update, and the data
        /// half stays on (or is laid on) --local-disk; a system half that
        /// was on --local-disk is retired.
        #[arg(long)]
        system_disk: Option<String>,
        /// Who --local-disk must be (#351): `wwn=..;serial=..;model=..;size=..`
        /// as the initramfs read it when it chose the drive. Proved (WWN, else
        /// model and serial, and size) before anything is written; a device
        /// that is not that drive is not written at all.
        #[arg(long)]
        local_disk_id: Option<String>,
        /// Who --system-disk must be (#351), as --local-disk-id.
        #[arg(long)]
        system_disk_id: Option<String>,
        /// The second drive of a system pair (#350): laid like --local-disk
        /// (boot area, system and data slabs), every volume mirrored across
        /// the two once the flow-over is done, so either drive boots alone.
        #[arg(long, conflicts_with = "system_disk")]
        pair_disk: Option<String>,
        /// Who --pair-disk must be (#351), as --local-disk-id.
        #[arg(long)]
        pair_disk_id: Option<String>,
        /// Another system leg of a `storage:` layout (#573), one per flag: a
        /// drive `image storage-lay` gave a System slab and no data half.
        /// Opened beside the system drive, never a flow-over source, and
        /// every system volume mirrored onto each, so the node keeps its
        /// system half with a drive gone. A drive that is not so is said and
        /// left alone.
        #[arg(long = "system-leg")]
        system_leg: Vec<String>,
        /// Validate the artifact and resolve the boot volume, then exit
        /// without exporting (no ublk needed)
        #[arg(long)]
        check: bool,
    },
    /// Migrate boot volumes from iSCSI slab to local disk
    #[cfg(feature = "iscsi")]
    MigrateBoot {
        /// iSCSI target portal (IP address)
        #[arg(long)]
        source_portal: String,
        /// iSCSI target port (default: 3260)
        #[arg(long, default_value = "3260")]
        source_port: u16,
        /// iSCSI target IQN
        #[arg(long)]
        source_iqn: String,
        /// Local device path to migrate to
        #[arg(long)]
        target_device: String,
        /// Target device tier (default: hot)
        #[arg(long, default_value = "hot")]
        target_tier: String,
    },
}

#[derive(clap::Subcommand)]
enum SlabAction {
    /// Format a device as a Slab
    Format {
        /// Device path to format
        device: String,
        /// Storage tier (hot, warm, cool, cold)
        #[arg(long, default_value = "hot")]
        tier: String,
        /// What the slab is for: `system` (goldens, replaced by an image) or
        /// `data` (identity and state, which no install may reformat)
        #[arg(long, default_value = "system")]
        role: String,
        /// Bytes reserved for the slab's own record of what it holds.
        ///
        /// Sized from the device by default, for every role: a slab that
        /// cannot say what is on it can only be read by attaching it. `0`
        /// formats one that deliberately keeps no record of itself.
        #[arg(long)]
        metadata_bytes: Option<u64>,
    },
    /// Grow a node disk's data half into the space after it.
    ///
    /// The data slab is the last partition; when the drive has grown, this
    /// extends the partition to the end and the slab into it, in place. The
    /// boot does the same on its own disk before opening it.
    Grow {
        /// The whole disk, e.g. /dev/sda
        device: String,
    },
    /// List slabs on specified devices
    List {
        /// Device paths to scan
        devices: Vec<String>,
    },
    /// Show slab details and slot usage
    Info {
        /// Device path of the slab
        device: String,
    },
    /// List the volumes a slab says it holds — offline, read-only (#108).
    ///
    /// The volume records live on the device, in the region the header's
    /// `meta_offset`/`meta_size` name, and this reads them exactly the way
    /// `slab info` reads the header: no daemon, no reactor, no ublk, no root
    /// and nothing attached. It is the check something has to make *before*
    /// it decides whether this slab is one to touch at all — an initramfs
    /// deciding whether to boot from this disk or ask the appliance, and a
    /// disk formatted and never filled passes every other check and boots
    /// nothing.
    ///
    /// Prints positive evidence, in the shape `slab list` uses, so a caller
    /// can require a match rather than infer one from the absence of an
    /// error:
    ///
    ///   /dev/sda2: volume boot-cp-01 (2.1 GB, 540 slots)
    ///
    /// A slab with no metadata region says so rather than reporting no
    /// volumes: "keeps no volume metadata" and "holds no volumes" are
    /// different answers, and only one of them means the disk is empty.
    Volumes {
        /// Device paths, partitions or image files to read
        devices: Vec<String>,
    },
    /// What a slab's records still say, read past their faults (#775).
    ///
    /// Each superblock of a v2 metadata region: its generation, whether its
    /// tree reads as an engine reads it, and the volumes it still names, read
    /// past pages named twice or that do not decode. Read-only: the device is
    /// opened read-only and nothing on it is written. With `--volume` and
    /// `--out`, that volume's bytes are copied to a new file (never one that
    /// is there) from the superblock asked, else the newest whose tree an
    /// engine reads, else the newest that gives a document. A data half whose records an engine refuses (`metadata
    /// page 4 is named twice`) is how its kept volumes are got back.
    Salvage {
        /// The slab: a partition, a disk whose partitions are slabs, a ublk
        /// device (a node-data set), or an image file
        device: String,
        /// `A` or `B`: read this superblock's tree
        #[arg(long)]
        superblock: Option<char>,
        /// The volume to copy off, by name or id
        #[arg(long, requires = "out")]
        volume: Option<String>,
        /// The new file its bytes go to (whole volume, unmapped ranges zero)
        #[arg(long, requires = "volume")]
        out: Option<String>,
    },
    /// Migrate a slab's volume metadata to format 2 in place (#158).
    ///
    /// The slab's own record is written into both v1 copies, the v2 store
    /// into the first half of its region, and the header last: a cut leaves
    /// either a v1 slab with its record or a v2 slab. An engine before #158
    /// cannot open the slab afterwards. A running engine does this itself at
    /// the first persist once format 2 is the default.
    Upgrade {
        /// The slab's device, partition or image file
        device: String,
    },
    /// Does a local drive already hold the release on an image? (#236)
    ///
    /// Compares the image's goldens (its sealed volumes, by id) with every
    /// volume the local drive's slabs record. Read-only on both. This is how
    /// the initramfs tells an install from a reboot when the appliance serves
    /// no boot intent: a netboot of a release the local disk holds is a
    /// reboot; of one it does not, an install.
    ///
    /// Exit 0: held. Exit 1: not held. Exit 2: cannot say (one side keeps no
    /// records, or the image has no sealed volume) — neither answer. Exit 3:
    /// the same release, its flow-over cut short (records still place extents
    /// on a slab not on the drive): boot the drive, which finishes it from a
    /// fresh clone (#171) — never a reason to install over it (#258).
    Holds {
        /// The local drive (a disk whose partitions are slabs, or a slab)
        local: String,
        /// The image: a device path, a file or an nvme-tcp:// URI
        image: String,
        /// The drive holding the node's other half (#402, `slab partner`):
        /// the release is asked of both together
        #[arg(long = "with")]
        with: Vec<String>,
    },
    /// Where this node's system moved off a drive (#350): a drive the system
    /// was moved away from keeps, in its slab headers, the id of the data
    /// slab on the drive it went to. Found among the machine's drives by that
    /// id; prints its path as the last line.
    ///
    /// Exit 0: moved, and the drive it went to is here. Exit 1: not moved.
    /// Exit 2: moved, to a drive that is not on this machine (said).
    Moved {
        /// The drive (or slab) named
        disk: String,
        /// Drives to look among; the machine's disks when none is given
        #[arg(long = "among")]
        among: Vec<String>,
        /// The sysfs root the machine's disks are listed under
        #[arg(long, default_value = "/sys")]
        sys: String,
        /// Where device nodes are
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// The drive holding this node's other half, on this machine (#402).
    ///
    /// A system slab laid on a drive of its own records its data slab's id;
    /// from either drive the other is found among the machine's drives by
    /// that id, never by path or role. Prints the partner's path as the last
    /// line.
    ///
    /// Exit 0: found. Exit 1: the drive is paired with no drive here (one
    /// drive carries the node, or the partner is missing: said). Exit 2: the
    /// drive carries no slab, or more than one drive claims the pairing.
    Partner {
        /// The drive (or slab) named
        disk: String,
        /// Drives to look among; the machine's disks when none is given
        #[arg(long = "among")]
        among: Vec<String>,
        /// Devices to look at besides those (#573: the node-data set a
        /// `storage:` layout serves, `/dev/ublkb65535`, which is no disk)
        #[arg(long = "also")]
        also: Vec<String>,
        /// The sysfs root the machine's disks are listed under
        #[arg(long, default_value = "/sys")]
        sys: String,
        /// Where device nodes are
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// The drive stormdrive designates for the system half, on this machine
    /// (#402): read from the `system-data` volume on the node's data half
    /// (`/stormdrive/system-drives.json`), matched by WWN, else model and
    /// serial. Prints the drive's path as the last line.
    ///
    /// Exit 0: found. Exit 1: none designated, or the designated drive is not
    /// on this machine (said). Exit 2: the slabs or the file cannot be read.
    Designated {
        /// The node's data half: a drive, or a slab. Repeat for several.
        #[arg(long = "slab", required = true)]
        slabs: Vec<String>,
        /// The sysfs root the drives are looked for under
        #[arg(long, default_value = "/sys")]
        sys: String,
        /// Where device nodes are
        #[arg(long, default_value = "/dev")]
        dev: String,
    },
    /// Copy a file out of a volume's filesystem, read-only, with nothing
    /// attached (#262)
    ///
    /// Opens the slabs, finds the volume by name or id, and reads `path` out
    /// of its filesystem in userspace (ext4). This is how the initramfs reads
    /// the root volume's `/etc/stormblock/mounts` before anything is exported:
    /// a mount list on the kernel command line does not fit in its 2048 bytes.
    ///
    /// Exit 0: written to `--out`. Exit 1: the volume has no such file, or it
    /// cannot be read as a file. Exit 2: the slabs or the volume cannot be read.
    Cat {
        /// A slab: a device, a partition, a disk whose partitions are slabs,
        /// a file or an nvme-tcp:// URI. Repeat for several.
        #[arg(long = "slab", required = true)]
        slabs: Vec<String>,
        /// The volume, by name or id
        #[arg(long)]
        volume: String,
        /// Where the file goes (stdout carries the engine's own messages)
        #[arg(long)]
        out: String,
        /// The file's path in the volume's filesystem
        path: String,
    },
}

#[derive(clap::Subcommand)]
enum ImageAction {
    /// Build an image from a TOML spec
    Build {
        /// Path to the image spec
        #[arg(long, default_value = "image.toml")]
        spec: String,
        /// The engine holding any `volume:` goldens the spec names.
        ///
        /// A golden that is a sealed volume is read from the appliance rather
        /// than from a file on the build box, so nothing is converted, copied
        /// or duplicated to build an image out of it. Only needed when the
        /// spec actually names one.
        #[arg(long, env = "STORMBLOCK_ENGINE")]
        engine: Option<String>,
        /// Output path. The format is taken from its extension unless
        /// --format says otherwise
        #[arg(long)]
        out: String,
        /// raw, qcow2, vhd, vmdk, iso
        #[arg(long)]
        format: Option<String>,
        /// Keep the intermediate raw image beside a converted one
        #[arg(long)]
        keep_raw: bool,
    },
    /// Convert an existing raw image to another format
    Convert {
        /// Raw image to read
        #[arg(long = "in")]
        input: String,
        #[arg(long)]
        out: String,
        #[arg(long)]
        format: Option<String>,
        /// ISO only: carry the slab too. It is empty in a fresh image, so it
        /// is left out unless asked for
        #[arg(long)]
        include_slab: bool,
    },
    /// Show an image's partitions and the pallets in it
    Inspect {
        /// Image file (raw or ISO)
        image: String,
    },
    /// List the formats this build can write
    Formats,
    /// Lay a node's layout on a drive: boot area, system slab, data slab last.
    /// What `boot-local --local-disk` does to a drive it takes, by hand.
    /// **Destroys what is on the drive**, and refuses one carrying a data
    /// slab — that partition is a node's identity.
    LayNode {
        /// The drive (or an image file standing in for one)
        #[arg(long)]
        disk: String,
        /// GPT block size. Defaults to the drive's logical sector size, which
        /// is what firmware reads the table in; a file follows the device
        #[arg(long)]
        lba: Option<u32>,
        /// Boot area in front of the system slab, e.g. 4G. Defaults by drive
        /// size (4G on 64G and up, 1G on 16G and up, none below)
        #[arg(long)]
        boot_area: Option<String>,
        /// System slab size, e.g. 32G. Defaults by drive size
        #[arg(long)]
        system: Option<String>,
    },
    /// Make an installed disk boot on its own: copy the ESP (stormuefi) and
    /// the boot pallets of the image a node booted into the disk's boot area
    /// (#123). What the engine does after a flow-over, by hand.
    LocalBoot {
        /// The node's disk — a drive carrying the two slabs a flow-over lays
        #[arg(long)]
        disk: String,
        /// The image to take them from: a disk, an image file, or an
        /// `nvme-tcp://` URI (repeat for several)
        #[arg(long = "from", required = true)]
        from: Vec<String>,
    },
    /// Read the install-config's `storage:` section against the drives the
    /// initramfs saw and print the plan as shell assignments (#573). Prints
    /// `STORAGE_NONE=1` when the config has no `storage:` section, and
    /// `STORAGE_STOP='<why>'` when it is refused. The config is read for
    /// `storage:` and `system_drive:` only, never printed.
    StoragePlan {
        /// The install-config (YAML)
        #[arg(long)]
        config: String,
        /// A drive: `dev=/dev/sda;serial=..;wwn=..;model=..;shelf=..;
        /// position=internal|front|rear|external;bay=..;bytes=N;removable=0|1;
        /// usb=0|1;carries=<what>;running=0|1` (repeat for each)
        #[arg(long = "drive")]
        drive: Vec<String>,
        /// The wipe word: take drives that carry something under `drives: all`
        #[arg(long)]
        force: bool,
    },
    /// Keep the install-config's words the running node plans with (#623):
    /// `mode`, `system_drive` and `storage` without its wipe word, written to
    /// `--out` (0600); nothing else of the file, which holds secrets. /init
    /// runs it before it deletes the install-configs. No such words: `--out`
    /// is removed.
    InstallIntent {
        /// The install-config (YAML)
        #[arg(long)]
        config: String,
        /// Where the words go
        #[arg(long, default_value = "/run/stormblock/install-intent.yaml")]
        out: String,
    },
    /// Lay every drive of a planned `storage:` layout at once (#573): the
    /// same table on each — boot area, system region, data region — sized by
    /// the smallest. **Destroys what is on every drive named.** Prints
    /// `STORAGE_MEMBERS` (the data regions, for stormraid), `STORAGE_REGION`
    /// and `STORAGE_SYSTEM_REGION` as shell assignments.
    StorageLay {
        /// The system region in bytes; 0 sizes it for a release
        #[arg(long, default_value_t = 0)]
        system_bytes: u64,
        /// A drive that carries a system leg (repeat; each also a DRIVE)
        #[arg(long = "leg")]
        leg: Vec<String>,
        /// The drives to lay
        #[arg(required = true)]
        drives: Vec<String>,
    },
}

#[derive(clap::Subcommand)]
enum PalletAction {
    /// Write a fresh GPT so a drive can carry pallets
    InitGpt {
        /// Drive to initialize (path or index into --drive)
        drive: String,
        /// Overwrite an existing table
        #[arg(long)]
        force: bool,
    },
    /// List every pallet on every drive
    List {
        /// Only this kind (boot, system, kernel, kube, app, runtime, data)
        #[arg(long)]
        kind: Option<String>,
    },
    /// Show a pallet and its members
    Info {
        /// Pallet UUID
        id: String,
    },
    /// What is selected, what could take over, what will not be used
    Status {
        #[arg(long)]
        kind: Option<String>,
    },
    /// The order a boot-time consumer would try them in
    Chain {
        #[arg(long)]
        kind: Option<String>,
    },
    /// Check a pallet and every member it claims
    Verify {
        /// Pallet UUID, or `all`
        id: String,
    },
    /// What signing a pallet takes (#378): its signature state and the
    /// message (hex) a signer signs with Ed25519
    SigningMessage {
        /// Pallet UUID
        id: String,
    },
    /// Attach an Ed25519 signature made elsewhere (#378): checked against
    /// the public key first, then only the superblock is rewritten
    AttachSignature {
        /// Pallet UUID
        id: String,
        /// The signer's 32-byte public key, hex
        #[arg(long)]
        public_key: String,
        /// The 64-byte signature over the pallet's signing message, hex
        #[arg(long)]
        signature: String,
    },
    /// Sign a pallet with an Ed25519 key's 32-byte seed in a file (raw, or
    /// 64 hex characters) (#378). A signer that keeps its key elsewhere uses
    /// signing-message and attach-signature instead
    Sign {
        /// Pallet UUID
        id: String,
        #[arg(long)]
        key: std::path::PathBuf,
    },
    /// Publish a new pallet from files on disk
    Publish {
        /// Pallet name (max 40 bytes; must match the partition name)
        #[arg(long)]
        name: String,
        /// Kind: boot, system, kernel, kube, app, runtime, data
        #[arg(long, default_value = "unspecified")]
        kind: String,
        /// Human-readable version, e.g. 6.12.0-200.fc41
        #[arg(long, default_value = "")]
        label: String,
        /// A member, as name:role:kind:path (repeat)
        #[arg(long = "member", required = true)]
        members: Vec<String>,
        /// Drive to land on (path or index); defaults to the first
        #[arg(long = "on")]
        drive: Option<String>,
        /// Partition size, e.g. 512M. Defaults to fitting the content
        #[arg(long)]
        size: Option<String>,
        /// Verify and select it in one step
        #[arg(long)]
        activate: bool,
    },
    /// Make a pallet the one its consumers select
    Activate { id: String },
    /// Record that a pallet booted and is good
    Successful { id: String },
    /// Select the pallet below the active one
    Rollback {
        #[arg(long)]
        kind: Option<String>,
    },
    /// Copy a pallet to another drive, keeping the original
    Copy {
        id: String,
        /// Destination drive (path or index)
        #[arg(long)]
        to: String,
    },
    /// Move a pallet to another drive, identity and all
    Move {
        id: String,
        #[arg(long)]
        to: String,
        /// Move a boot pallet too. Its ESP does not move with it (#57); copy
        /// it instead unless the machine boots from the destination already.
        #[arg(long)]
        force: bool,
    },
    /// Add members to a pallet, publishing it as a new version
    ///
    /// A sealed pallet is never edited in place — that is what sealing is —
    /// so this publishes a new version carrying the existing members plus
    /// the new ones. The old version stays until it is pruned.
    AddMember {
        /// Pallet UUID
        id: String,
        /// A member, as name:role:kind:path (repeat)
        #[arg(long = "member", required = true)]
        members: Vec<String>,
        /// Land the new version on this drive (path or index)
        #[arg(long = "on")]
        drive: Option<String>,
        /// Make the new version the one consumers select
        #[arg(long)]
        activate: bool,
    },
    /// Drop members from a pallet, publishing it as a new version
    RemoveMember {
        /// Pallet UUID
        id: String,
        /// Member name (repeat)
        #[arg(long = "member", required = true)]
        members: Vec<String>,
        #[arg(long = "on")]
        drive: Option<String>,
        #[arg(long)]
        activate: bool,
    },
    /// Copy one member into another pallet, as a new version of the destination
    CopyMember {
        /// Source pallet UUID
        id: String,
        /// Member name
        member: String,
        /// Destination pallet UUID
        #[arg(long)]
        into: String,
    },
    /// Move one member into another pallet, as a new version of each
    MoveMember {
        /// Source pallet UUID
        id: String,
        /// Member name
        member: String,
        /// Destination pallet UUID
        #[arg(long)]
        into: String,
    },
    /// Set the read-only bit
    ReadOnly {
        id: String,
        #[arg(long)]
        value: bool,
        #[arg(long)]
        force: bool,
    },
    /// Set the sealed bit
    Sealed {
        id: String,
        #[arg(long)]
        value: bool,
    },
    /// Remove a pallet's GPT entry
    Delete {
        id: String,
        #[arg(long)]
        force: bool,
    },
    /// Keep the newest N versions of a name (never fewer than 2)
    Prune {
        name: String,
        #[arg(long, default_value = "2")]
        keep: usize,
    },
    /// Convert a drive onto another: everything on the source becomes
    /// partitioned pallets on the destination
    Convert {
        /// Source drive (path or index)
        #[arg(long)]
        from: String,
        /// Destination drive (path or index)
        #[arg(long)]
        to: String,
        /// Copy instead of moving — leave every pallet on the source too
        #[arg(long)]
        keep_source: bool,
        /// Give the source a fresh empty table afterwards, so it can carry
        /// pallets. Destructive, and skipped if anything failed to convert
        #[arg(long)]
        reinit_source: bool,
    },
    /// Migrate a whole-drive pallet onto a partitioned drive
    Adopt {
        /// Drive holding the whole-drive pallet
        #[arg(long)]
        from: String,
        /// Partitioned destination drive
        #[arg(long)]
        to: String,
    },
}

#[derive(Debug, Clone)]
struct VolumeSpec {
    name: String,
    size: u64,
    /// As given (checked to parse), for the config it is merged into
    /// (`[[volumes]] redundancy`).
    redundancy_text: Option<String>,
}

/// The iSCSI settings the target runs with (#164).
#[cfg(feature = "iscsi")]
fn iscsi_section(config: &StormBlockConfig) -> mgmt::config::IscsiExportConfig {
    config.iscsi_effective()
}

/// Where the shared NVMe-oF target listens (#164).
fn nvmeof_listen(config: &StormBlockConfig) -> String {
    config.nvmeof_listen()
}

fn parse_volume_spec(s: &str) -> Result<VolumeSpec, String> {
    let parts: Vec<&str> = s.splitn(3, ':').collect();
    if parts.len() < 2 {
        return Err("format: name:size[:redundancy] (e.g. data:100G, data:100G:mirror:2)".into());
    }
    let name = parts[0].to_string();
    let size = parse_size(parts[1])?;
    if let Some(r) = parts.get(2) {
        crate::volume::RedundancyPolicy::parse(r)?;
    }
    let redundancy_text = parts.get(2).map(|r| r.to_string());
    Ok(VolumeSpec { name, size, redundancy_text })
}

/// `PATH=TAG` for `logcast --follow`.
fn parse_follow(s: &str) -> Result<(std::path::PathBuf, String), String> {
    match s.rsplit_once('=') {
        Some((p, t)) if !p.is_empty() && !t.is_empty() => Ok((p.into(), t.to_string())),
        _ => Err(format!("expected PATH=TAG, got {s:?}")),
    }
}

fn parse_raid_level(s: &str) -> Result<RaidLevel, String> {
    match s {
        "1" | "raid1" | "mirror" => Ok(RaidLevel::Raid1),
        "5" | "raid5" => Ok(RaidLevel::Raid5),
        "6" | "raid6" => Ok(RaidLevel::Raid6),
        "10" | "raid10" => Ok(RaidLevel::Raid10),
        _ => Err(format!("unknown RAID level '{s}' (use 1, 5, 6, or 10)")),
    }
}

/// The `stormblock` command: parse the command line and run it. `main.rs`
/// is a wrapper around this, so the CLI is compiled and unit-tested once, as
/// part of the library (#209), not a second time as a separate binary.
/// The engines that serve the API and so keep metrics (#413): the daemon
/// and a node's (`adopt-ublk`, `boot-local`, `boot-iscsi`). Every other
/// subcommand is a tool that records nothing.
fn keeps_metrics(cmd: &Option<SubCommand>) -> bool {
    match cmd {
        None | Some(SubCommand::BootLocal { .. } | SubCommand::AdoptUblk { .. }) => true,
        #[cfg(feature = "iscsi")]
        Some(SubCommand::BootIscsi { .. }) => true,
        _ => false,
    }
}

pub async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // RUST_LOG controls verbosity (e.g. RUST_LOG=stormblock=debug for
    // per-PDU iSCSI tracing); defaults to info when unset.
    // Logs on stderr, so a subcommand's stdout is only its answer — `pallet
    // list | awk` has to be usable. On a node, stderr is every console: the
    // whole log goes to a file there and the console gets WARN (#243).
    let node = match &cli.command {
        Some(SubCommand::BootLocal { .. } | SubCommand::AdoptUblk { .. }) => true,
        #[cfg(feature = "iscsi")]
        Some(SubCommand::BootIscsi { .. }) => true,
        _ => false,
    };
    crate::logging::init(node);
    // The engine that serves (a node's, or the daemon): a panic ends it, so
    // its supervisor restarts it, never leaving it half-alive (#368). The
    // CLI tools keep the default: a panic there ends the command anyway.
    // A serving engine holds a ring, a device and a runtime per volume it
    // serves: its soft fd limit raised to the hard one (#510).
    #[cfg(target_os = "linux")]
    if matches!(&cli.command, None | Some(SubCommand::AdoptUblk { .. }) | Some(SubCommand::BootLocal { .. })) {
        crate::fdlimit::raise_soft_limit();
    }
    match &cli.command {
        Some(SubCommand::AdoptUblk { .. }) => crate::logging::abort_on_panic("adopt-ublk"),
        Some(SubCommand::BootLocal { .. }) => crate::logging::abort_on_panic("boot-local"),
        None => crate::logging::abort_on_panic("daemon"),
        _ => {}
    }
    // Every engine that serves the API keeps metrics, the node's too
    // (#413: `adopt-ublk` answered 500 to every scrape of /metrics, a WARN
    // line on the console each time). The CLI tools record nothing.
    if keeps_metrics(&cli.command) {
        mgmt::metrics::init_metrics();
        mgmt::metrics::register_metrics();
    }
    // Test hook (#368): a panic in a spawned task after N ms, the way the
    // Dell's worker died, so a test can see the process end.
    if let Some(ms) = std::env::var("STORMBLOCK_TEST_PANIC_AFTER_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            panic!("test panic in a spawned task (STORMBLOCK_TEST_PANIC_AFTER_MS)");
        });
    }
    tracing::info!("StormBlock starting, config: {}", cli.config);

    // Load and merge configuration
    let mut config = StormBlockConfig::load(&cli.config)?;
    let cli_volumes: Vec<(String, u64, Option<String>)> = cli.volumes.iter()
        .map(|v| (v.name.clone(), v.size, v.redundancy_text.clone()))
        .collect();
    config.merge_cli(
        &cli.device,
        cli.raid,
        cli.stripe_kb,
        &cli_volumes,
        #[cfg(feature = "iscsi")]
        cli.iscsi_addr.as_deref(),
        #[cfg(feature = "iscsi")]
        cli.iscsi_target_name.as_deref(),
        #[cfg(feature = "iscsi")]
        cli.chap_user.as_deref(),
        #[cfg(feature = "iscsi")]
        cli.chap_secret.as_deref(),
        cli.nvmeof_addr.as_deref(),
        cli.nvmeof_nqn.as_deref(),
        cli.reactor_cores,
        cli.data_dir.as_deref(),
    );
    config.validate()?;

    // Handle subcommands
    if let Some(cmd) = &cli.command {
        match cmd {
            SubCommand::Slab { action } => {
                return handle_slab_command(action).await;
            }
            SubCommand::Image { action } => {
                return handle_image_command(action).await;
            }
            SubCommand::Pallet { drives, action } => {
                return handle_pallet_command(drives, action).await;
            }
            SubCommand::MustGather { slab, meta, out, volumes, no_contents, max_file_mb } => {
                return handle_must_gather(
                    slab, meta.as_deref(), out, volumes, *no_contents, *max_file_mb,
                ).await;
            }
            SubCommand::Golden { out, size, from_volume, slab, meta, seal, label, tars, whiteouts, fsck, read_only } => {
                if let Some(volume) = from_volume {
                    if !tars.is_empty() {
                        anyhow::bail!("--from-volume writes a volume out; it takes no --tar");
                    }
                    if slab.is_empty() {
                        anyhow::bail!("--from-volume needs the --slab it is in");
                    }
                    return handle_golden_from_volume(slab, meta.as_deref(), volume, out, *fsck, *seal).await;
                }
                let Some(size) = size else {
                    anyhow::bail!("--size is needed to build a golden from tars (or give --from-volume)");
                };
                return handle_golden(out, size, label.as_deref(), tars, *whiteouts, *fsck, *read_only).await;
            }
            SubCommand::Clone { slab, meta, golden, name, size } => {
                return handle_clone(slab, meta.as_deref(), golden, name, size.as_deref()).await;
            }
            SubCommand::Attach { slab, meta, volumes, all, mount, ro, force } => {
                return handle_attach(
                    slab, meta.as_deref(), volumes, *all, mount.as_deref(), *ro, *force,
                ).await;
            }
            SubCommand::AdoptUblk { slab, volumes, meta, version_mismatch, api, data_dir } => {
                return handle_adopt_ublk(
                    slab, volumes, meta.as_deref(), api.as_deref(), data_dir.as_deref(),
                    &cli.config, *version_mismatch,
                ).await;
            }
            SubCommand::InstallStatus { listen, run } => {
                return crate::install_progress::serve(listen, run.clone()).await;
            }
            SubCommand::UblkClearOrphans => {
                #[cfg(target_os = "linux")]
                {
                    let ids: Vec<u32> = crate::drive::ublk::orphans().unwrap_or_default().into_iter().map(|(id, _)| id).collect();
                    let (removed, left) = crate::drive::ublk::clear_orphans(&ids);
                    for id in &removed {
                        println!("  removed /dev/ublkb{id} (its server is gone) (#763)");
                    }
                    if !left.is_empty() {
                        anyhow::bail!(
                            "ublk device(s) with no server not removed: {}",
                            left.iter().map(|d| format!("/dev/ublkb{d}")).collect::<Vec<_>>().join(" ")
                        );
                    }
                }
                return Ok(());
            }
            SubCommand::PowerButton { run } => {
                let r = run.clone();
                return tokio::task::spawn_blocking(move || crate::powerbutton::run(&r)).await?;
            }
            SubCommand::Screen { run, card, snapshot, width, height } => {
                let o = crate::screen::Opts { run: run.clone(), card: card.clone(), snapshot: snapshot.clone(), width: *width, height: *height };
                return tokio::task::spawn_blocking(move || crate::screen::run(&o)).await?;
            }
            SubCommand::Logcast { follow, install_config, group, status, drain_secs, console_copy } => {
                let mut opts = crate::logcast::Options {
                    follow: follow.clone(),
                    group: group.clone(),
                    status: Some(status.clone()),
                    drain: std::time::Duration::from_secs(*drain_secs),
                    console_copy: console_copy.clone(),
                    ..Default::default()
                };
                if !install_config.is_empty() {
                    opts.install_configs = install_config.clone();
                }
                tokio::task::spawn_blocking(move || crate::logcast::main(opts)).await?;
                return Ok(());
            }
            SubCommand::Ext4Repair { device } => {
                std::process::exit(ext4_repair(device).await);
            }
            SubCommand::Hotplug { action: HotplugAction::Watch { out, say, sys } } => {
                return handle_hotplug_watch(out.as_deref(), *say, sys);
            }
            SubCommand::Hba { action } => {
                return handle_hba(action);
            }
            SubCommand::Discover { wait_ms } => {
                let got = crate::mgmt::finder::discover(std::time::Duration::from_millis(*wait_ms), None)?;
                for a in &got {
                    println!("{}", a.url);
                }
                std::process::exit(if got.is_empty() { 1 } else { 0 });
            }
            SubCommand::InstallReport { stage, detail } => {
                std::process::exit(handle_install_report(stage, detail).await);
            }
            SubCommand::BootClaim { boothost, tag, namespace, timeout_secs, token } => {
                return handle_boot_claim(boothost, tag, namespace, *timeout_secs, token.as_deref()).await;
            }
            SubCommand::BootLocal {
                slab, meta, volume, boot_config, image_store, writable, local_disk, local_tier,
                local_disk_force, system_disk, local_disk_id, system_disk_id, pair_disk, pair_disk_id, system_leg,
                check,
            } => {
                return handle_boot_local(
                    slab,
                    meta.as_deref(),
                    volume.as_deref(),
                    boot_config,
                    image_store.as_deref(),
                    writable,
                    local_disk.as_deref(),
                    local_tier,
                    *local_disk_force,
                    system_disk.as_deref(),
                    (local_disk_id.as_deref(), system_disk_id.as_deref()),
                    (pair_disk.as_deref(), pair_disk_id.as_deref()),
                    system_leg,
                    *check,
                ).await;
            }
            #[cfg(feature = "iscsi")]
            SubCommand::BootIscsi { portal, port, iqn, layout, ublk, format } => {
                return handle_boot_iscsi(portal, *port, iqn, layout, *ublk, *format).await;
            }
            #[cfg(feature = "iscsi")]
            SubCommand::MigrateBoot { source_portal, source_port, source_iqn, target_device, target_tier } => {
                return handle_migrate_boot(source_portal, *source_port, source_iqn, target_device, target_tier).await;
            }
        }
    }

    // Build shared state
    // One data directory (#163): merge_cli put `--data-dir` there.
    let data_dir = config.management.data_dir.as_deref();
    // A volume extent IS a slab slot. The volume layer divides an offset by
    // this to pick an extent and uses the remainder as the offset *within the
    // slot* the slab hands back, so a value larger than the slab's slot size
    // does not mean "bigger extents" — it means every write runs past the end
    // of its own slot and over its neighbours. This was `DEFAULT_EXTENT_SIZE`
    // (4 MiB) against slabs formatted with `DEFAULT_SLOT_SIZE` (1 MiB): extent
    // 0 was written across slots 0-3, extent 1 across 4-7, and the data that
    // did land was overwritten by the next extent's overflow. It read back as
    // whole megabytes of zeros scattered through the volume, and only on the
    // serving path — `boot-local` and `image build` take their extent size
    // from the slab they opened, which is why every image this engine built
    // was correct while everything it served was not.
    let extent_size = drive::slab::DEFAULT_SLOT_SIZE;
    let volume_manager = match data_dir {
        Some(dir) => {
            tracing::info!("Volume metadata persistence enabled: {dir}");
            VolumeManager::with_data_dir(extent_size, dir.into())?
        }
        None => VolumeManager::new(extent_size),
    };
    let slab_registry = volume_manager.registry().clone();
    let gem = volume_manager.gem().clone();
    // Which network carries what (#85): before any target binds.
    config.apply_networks().await;
    let mut state = Arc::new(AppState::new(config.clone(), volume_manager, slab_registry, gem));
    state.start_eraser().await;
    state.start_digests();
    mgmt::peers::start(&state);
    mgmt::rollback::start(&state);

    // What consumers will be told to dial, said once, before anything can be
    // attached — a derived address is a guess on a multi-homed node.
    mgmt::config::log_advertised_host(
        &config,
        nvmeof_listen(&config).rsplit_once(':').map(|(h, _)| h).unwrap_or(""),
    );

    // Node/cluster discovery. Attached before the targets start so peers see
    // this node as soon as it is serving.
    if !config.management.discovery_disabled {
        let node_name = state.local_node_name();
        let mgmt_addr = {
            let host = config.management.resolve_advertised_host(
                config.management.listen_addr.rsplit_once(':').map(|(h, _)| h).unwrap_or(""),
            );
            let port = config.management.listen_addr
                .rsplit_once(':').map(|(_, p)| p).unwrap_or("9090");
            format!("{host}:{port}")
        };
        let disc = Arc::new(
            mgmt::discovery::Discovery::new(
                node_name,
                mgmt_addr,
                config.management.data_dir.as_ref().map(std::path::PathBuf::from),
                std::time::Duration::from_secs(config.management.peer_stale_secs.max(1)),
            )
            .with_topology(config.management.topology.clone())
            .with_networks(
                config.management.interface_addr,
                config.storage.interface_name().map(|interface| mgmt::discovery::DataNet {
                    interface,
                    address: config.storage.resolved.or_else(crate::netif::data_address),
                    advertised: config.data_host(
                        nvmeof_listen(&config).rsplit_once(':').map(|(h, _)| h).unwrap_or(""),
                    ),
                }),
            ),
        );
        if let Some(s) = Arc::get_mut(&mut state) {
            s.discovery = Some(disc.clone());
        }
        mgmt::discovery::spawn(
            disc,
            state.clone(),
            std::time::Duration::from_secs(config.management.beacon_secs.max(1)),
        );
    }

    // Background extent collector. Reclaims slab slots no volume maps —
    // capacity that is otherwise unrecoverable without reformatting the slab,
    // since a slab with allocated slots refuses deletion.
    if config.gc.enabled {
        let last = crate::volume::gc::spawn(
            state.gem.clone(),
            state.slab_registry.clone(),
            config.gc.clone(),
            state.durability.clone(),
        );
        if let Some(s) = Arc::get_mut(&mut state) {
            s.last_gc = Some(last);
        }
    }

    // The extent map cache (#158): idle maps leave memory above the budget,
    // under the manager's lock, so no operation is part-way through one.
    if let Some(mb) = config.metadata.cache_mb {
        let vm = state.volume_manager.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let n = vm.lock().await.evict_idle(mb << 20).await;
                if n > 0 {
                    tracing::debug!("extent map cache: {n} idle map(s) out of memory");
                }
            }
        });
        tracing::info!("extent map cache: {mb} MiB (idle maps beyond it are read from their store when used)");
    }

    // Pool pressure watcher. Thin volumes overcommit, so physical space runs
    // out while every volume still reports free virtual space — nothing else
    // notices until writes start failing (#18).
    if config.pressure.enabled {
        if config.pressure.sources.is_empty() {
            tracing::warn!(
                "pool pressure watching is enabled with no growth sources — pressure will be \
                 reported but nothing can be done about it"
            );
        }
        let status = crate::volume::pressure::spawn(
            config.pressure.clone(),
            state.slab_registry.clone(),
            extent_size,
        );
        if let Some(s) = Arc::get_mut(&mut state) {
            s.pool_pressure = Some(status);
        }
    }

    // Collect device paths from config
    // An emulated drive's entry is spelled as its `emulated://` URI (#208).
    let device_paths: Vec<String> = config
        .drives
        .iter()
        .enumerate()
        .map(|(i, d)| d.device_path(i))
        .collect::<Result<_, _>>()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Each drive's DH-HMAC-CHAP secret (#213), by position: never in its path.
    let device_secrets: Vec<Option<crate::target::nvmeof::auth::DhchapKey>> = config
        .drives
        .iter()
        .enumerate()
        .map(|(i, d)| d.dhchap(i))
        .collect::<Result<_, _>>()
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    // Collect the first volume device for target export
    let mut export_device: Option<Arc<dyn BlockDevice>> = None;
    // The drives to publish as NVMe namespaces, in config order, when the
    // drives *are* what is served. Empty when a RAID array or a set of
    // volumes is being exported instead — then there is one thing to export
    // and `export_device` is it.
    let mut raw_drive_namespaces: Vec<Arc<dyn BlockDevice>> = Vec::new();

    // Phase 1: Open drives
    if !device_paths.is_empty() {
        let mut results = Vec::with_capacity(device_paths.len());
        for (path, secret) in device_paths.iter().zip(&device_secrets) {
            let given = secret.is_some();
            results.push((path.clone(), given, drive::open_one_drive_with_secret(path, secret.clone()).await));
        }
        let mut drives: Vec<Arc<dyn BlockDevice>> = Vec::new();
        for (path, dhchap, result) in results {
            match result {
                Ok(dev) => {
                    tracing::info!(
                        "Opened {} ({}) — {} bytes, block_size={}, type={}",
                        path,
                        dev.id(),
                        dev.capacity_bytes(),
                        dev.block_size(),
                        dev.device_type(),
                    );
                    let arc_dev: Arc<dyn BlockDevice> = Arc::from(dev);
                    // Register in state
                    {
                        let mut state_drives = state.drives.write().await;
                        state_drives.push(DriveInfo {
                            device: arc_dev.clone(),
                            path: path.clone(),
                            labels: Default::default(),
                            dhchap,
                        });
                    }
                    drives.push(arc_dev);
                }
                Err(e) => {
                    tracing::error!("Failed to open {}: {}", path, e);
                }
            }
        }
        tracing::info!("{} drive(s) ready", drives.len());

        // RAID sets first (#252). A drive that is a set's member or a hot
        // spare carries a RAID superblock, not a slab: the storage on it is
        // the set's, found on the set once it is put back together. So those
        // drives are taken out of everything below — the slab scan, `--raid`,
        // the raw namespaces — and nothing formats over them.
        let assembled_sets;
        {
            let (report, claimed) = crate::mgmt::raid_sets::assemble_and_adopt(&state, &drives).await;
            if !report.arrays.is_empty() || !report.spares.is_empty() || !report.refused.is_empty() {
                tracing::info!(
                    "RAID: {} set(s) assembled, {} refused, {} spare(s); {} slab(s) and {} volume(s) on them",
                    report.arrays.len(),
                    report.refused.len(),
                    report.spares.len(),
                    report.slabs_adopted,
                    report.volumes_adopted
                );
            }
            assembled_sets = report.arrays.iter().any(|a| !a.already);
            drives.retain(|d| {
                !claimed.iter().any(|c| std::ptr::addr_eq(Arc::as_ptr(c), Arc::as_ptr(d)))
            });
        }

        // Drives that carry a slab: never formatted into an array (#165).
        let mut holding_slabs: Vec<Arc<dyn BlockDevice>> = Vec::new();
        // Take on the storage that is already on them. For an appliance whose
        // drives *are* its storage pool this is the difference between coming
        // back up holding what it held and coming back up empty: slabs were
        // only ever registered by an explicit call, so a restart left the pool
        // invisible until someone made one — and the only other way to
        // register a slab is to format it, which is the wrong answer to
        // "where did my volumes go".
        //
        // Non-destructive: it opens what is there and reads it. A drive with
        // no slab on it contributes nothing.
        {
            let mut adopted_slabs = 0usize;
            let mut adopted_volumes = 0usize;
            // Every drive's slabs in one call: a volume's legs can be on
            // several drives, and adopting one drive at a time restored the
            // volume from the first and dropped its legs on the rest — half of
            // a two-drive volume came back after a restart.
            let mut found = Vec::new();
            for dev in &drives {
                let on = crate::drive::discover::slabs_in_partitions(dev).await;
                if !on.is_empty() {
                    holding_slabs.push(dev.clone());
                }
                found.extend(on);
            }
            if !found.is_empty() {
                let mut vm = state.volume_manager.lock().await;
                match vm.adopt_slabs(found).await {
                    Ok(r) => {
                        adopted_slabs += r.slabs.len();
                        adopted_volumes += r.volumes.len();
                    }
                    Err(e) => tracing::warn!("adopting the drives' slabs: {e}"),
                }
            }
            if adopted_slabs > 0 {
                tracing::info!(
                    "adopted {adopted_slabs} slab(s) and {adopted_volumes} volume(s) \
                     already on the drives"
                );
            }
        }
        metrics::gauge!("stormblock_drives_total").set(drives.len() as f64);
        metrics::gauge!("stormblock_capacity_bytes").set(
            drives.iter().map(|d| d.capacity_bytes() as f64).sum::<f64>()
        );

        // Phase 2: the arrays and volumes the config declares (#165); `--raid`
        // and `--volume` are the command line's way of declaring them
        // (`merge_cli`). Created when they are not there, never re-created.
        if !config.arrays.is_empty() {
            export_device = startup_arrays_and_volumes(&state, &config, &drives, &holding_slabs, assembled_sets).await?;
        } else if !drives.is_empty() {
            // No RAID and no volumes: the drives themselves are what this
            // node serves, each as its own namespace. `drives.len() == 1`
            // here used to mean a second drive was exported as nothing at
            // all — invisible to every initiator, with no way to write it
            // except copying a finished file onto the machine.
            raw_drive_namespaces = drives.clone();
            export_device = Some(drives.into_iter().next().unwrap());
        }
    } else {
        tracing::info!("No devices specified (use -d /path/to/device)");
    }

    // Phase 6: Start cluster engine (if enabled)
    //
    // Peers are called with the cluster's shared token (#107), and the
    // heartbeat and Raft clients are built here — before the management
    // server resolves its own token — so name it now.
    #[cfg(feature = "cluster")]
    if config.cluster.enabled {
        if let Some(t) = config.management.api_token.clone().filter(|t| !t.trim().is_empty()) {
            crate::mgmt::auth::set_fleet_token(Some(t));
        }
        match cluster::ClusterManager::new(config.cluster.clone(), &state).await {
            Ok(mut cluster_mgr) => {
                if let Err(e) = cluster_mgr.start(&state).await {
                    tracing::error!("Cluster start failed: {e}");
                } else {
                    // Store cluster manager in AppState
                    // SAFETY: we have the only Arc reference at this point
                    let state_mut = Arc::get_mut(&mut state)
                        .expect("AppState has multiple references before cluster init");
                    state_mut.cluster = Some(Arc::new(cluster_mgr));
                    tracing::info!("Cluster engine started");
                }
            }
            Err(e) => {
                tracing::error!("Cluster init failed: {e}");
            }
        }
    }

    // Registration with stormstorage (#170): this node's volumes, announced.
    let _registration = if config.registration.enabled {
        tracing::info!(
            "stormstorage registration enabled - {}, every {}s",
            config.registration.url,
            config.registration.heartbeat_secs,
        );
        match crate::registration::Registration::try_new(config.registration.clone()) {
            Ok(reg) => Some(reg.start(state.clone())),
            // A token the config names and that cannot be read: not
            // registered at all, rather than registered without it (#214).
            Err(e) => {
                tracing::error!("stormstorage registration not started: {e}");
                None
            }
        }
    } else {
        None
    };

    // Phase 4: Start target protocols
    // `[reactor]` (#165): the file's cores and pinning; `--reactor-cores`
    // wins over its cores (`merge_cli`).
    let reactor_config = ReactorConfig {
        core_count: config.reactor.cores,
        pin_cores: config.reactor.pin_cores,
    };
    // One pool shared by both targets, kept alive for the process lifetime —
    // the accept loops run in spawned tasks and dispatch onto it.
    let reactor = Arc::new(ReactorPool::new(&reactor_config));
    tracing::info!(
        "Target connections dispatch across {} reactor core(s)",
        reactor.core_count()
    );

    // Start iSCSI target (always, even with no initial device — LUNs can be added via REST)
    #[cfg(feature = "iscsi")]
    if !cli.no_iscsi {
        // From the merged configuration (#164): the flags, else the file,
        // else the defaults. The file's CHAP used to be read and dropped,
        // which ran a target the file said was protected with none.
        let section = iscsi_section(&config);
        let chap = match (&section.chap_user, &section.chap_secret) {
            (Some(user), Some(secret)) => Some(target::iscsi::chap::ChapConfig {
                username: user.clone(),
                secret: secret.clone(),
            }),
            _ => None,
        };
        match &chap {
            Some(c) => tracing::info!("iSCSI target on {}: CHAP required (user '{}')", section.listen_addr, c.username),
            None => tracing::warn!(
                "iSCSI target on {}: no CHAP configured, any initiator that reaches it may log in \
                 ([iscsi] chap_user and chap_secret, or --chap-user and --chap-secret)",
                section.listen_addr
            ),
        }

        let iscsi_config = target::iscsi::IscsiConfig {
            listen_addr: section.listen_addr.parse()
                .expect("invalid iSCSI listen address"),
            target_name: section.target_name.clone(),
            chap,
            max_sessions: 64,
            max_connections: section.max_connections,
        };
        let iscsi = target::iscsi::IscsiTarget::new(iscsi_config);

        // If we have a device, add it as LUN 0 (preserves existing behavior)
        if let Some(ref device) = export_device {
            iscsi.add_lun(0, device.clone()).await;
        }

        let iscsi = Arc::new(iscsi);

        // Load declarative LUNs from config
        for lun_cfg in &config.luns {
            let dev: Arc<dyn BlockDevice> = if let Some(ref size_str) = lun_cfg.size {
                match parse_size(size_str) {
                    Ok(sz) => match drive::filedev::FileDevice::open_with_capacity(&lun_cfg.path, sz).await {
                        Ok(d) => Arc::new(d),
                        Err(e) => {
                            tracing::error!("Failed to open LUN {} ({}): {e}", lun_cfg.id, lun_cfg.path);
                            continue;
                        }
                    },
                    Err(e) => {
                        tracing::error!("Invalid size for LUN {}: {e}", lun_cfg.id);
                        continue;
                    }
                }
            } else {
                match drive::open_one_drive(&lun_cfg.path).await {
                    Ok(d) => Arc::from(d),
                    Err(e) => {
                        tracing::error!("Failed to open LUN {} ({}): {e}", lun_cfg.id, lun_cfg.path);
                        continue;
                    }
                }
            };
            iscsi.add_lun_dynamic(lun_cfg.id, dev.clone(), lun_cfg.readonly).await;
            tracing::info!("LUN {} loaded from config: {} ({}{})",
                lun_cfg.id, lun_cfg.path,
                mgmt::config::human_size(dev.capacity_bytes()),
                if lun_cfg.readonly { ", readonly" } else { "" },
            );
        }

        // Store in AppState for REST API access
        {
            let mut target_guard = state.iscsi_target.write().await;
            *target_guard = Some(iscsi.clone());
        }

        // Re-open LUNs created through the API in a previous run (#22). Config
        // LUNs above are declarative and re-added each boot; these are not.
        mgmt::api::luns::restore_luns(&state).await;

        let reactor_for_iscsi = reactor.clone();
        tokio::spawn({
            let iscsi = iscsi.clone();
            async move {
                    if let Err(e) = iscsi.run(&reactor_for_iscsi).await {
                        tracing::error!("iSCSI target error: {e}");
                    }
                }
            });
        }

        // Start NVMe-oF/TCP target (only if we have a device to export)
        if !cli.no_nvmeof {
            if let Some(ref device) = export_device {
                let listen_addr: std::net::SocketAddr = nvmeof_listen(&config).parse()
                    .expect("invalid NVMe-oF listen address");
                // Report a routable address in the discovery log page — a wildcard
                // listen address is useless to a remote initiator (#26).
                let advertised_addr = config
                    .data_advertised_host()
                    .and_then(|h| target::nvmeof::advertise_at(&h, listen_addr.port()));
                let nvmeof_config = target::nvmeof::NvmeofConfig {
                    listen_addr,
                    nqn: config.nvmeof.as_ref().map(|n| n.nqn.clone()).unwrap_or_else(mgmt::config::default_nvmeof_nqn),
                    advertised_addr,
                    ..Default::default()
                };
                let mut nvmeof = target::nvmeof::NvmeofTarget::new(nvmeof_config);
                // Namespace n is the nth drive in the configuration, from 1. That
                // ordering is the whole contract an initiator has for telling the
                // drives apart, so it is logged rather than left to be inferred.
                if !config.nvmeof.as_ref().map(|n| n.export_drives).unwrap_or(true) {
                    // The drives are this engine's storage pool, not what it
                    // serves. Publishing them raw beside the volume exports would
                    // hand every initiator an unmanaged second writer into slabs
                    // the engine allocates from.
                    tracing::info!(
                        "NVMe-oF: not publishing {} drive(s) as raw namespaces \
                         (nvmeof.export_drives = false); volume exports only",
                        raw_drive_namespaces.len().max(1),
                    );
                } else if raw_drive_namespaces.is_empty() {
                    nvmeof.add_namespace(1, device.clone());
                } else {
                    for (i, drive) in raw_drive_namespaces.iter().enumerate() {
                        let nsid = i as u32 + 1;
                        tracing::info!(
                            "NVMe-oF namespace {nsid}: {} ({} bytes)",
                            device_paths.get(i).map(|d| d.as_str()).unwrap_or("?"),
                            drive.capacity_bytes(),
                        );
                        nvmeof.add_namespace(nsid, drive.clone());
                    }
                }
                // Before the exports, because a template is a fact about a
                // volume and an export is a decision about one.
                mgmt::api::fstemplates::adopt_slab_templates(&state).await;
                match mgmt::forge::serve(&state, &reactor, Arc::new(nvmeof)).await {
                    Ok(()) => mgmt::forge::mark_configured(&state).await,
                    Err(e) => tracing::error!("NVMe-oF target not started on {listen_addr}: {e}"),
                }
            } else {
                // No device of its own to export: the forge this node keeps, if
                // it is one (#272). The daemon is an appliance's: off unless kept.
                mgmt::forge::restore(&state, None).await;
            }
        }
        // Answers a node asking for its appliance, while forge mode is on (#104).
        mgmt::finder::spawn_responder(state.clone());

        // This node is its own forge: its own trust for its own enrolment
        // (#381), when its stormcert has set one.
        mgmt::forge_trust::write_self(&state).await;

        // Phase 5: the serving surface (#60).
        //
        // `docs/layering.md` puts this in layer 2 — what it takes to serve volumes
        // to something — so the stock binary mounts it rather than leaving each
        // profile to remember. A consumer that runs against a RouterOS node and an
        // x86 one can then rely on `/serve/v1` being there instead of probing for
        // it.
        //
        // Built here, after the targets, for two reasons: the reactor pool it runs
        // per-export portals on exists by now, and so does the shared iSCSI target
        // it reports LUN counts from. The management API is started after it, so
        // the router sees the context rather than racing it.
        let nvmeof_bind = nvmeof_listen(&config);
        #[cfg(feature = "iscsi")]
        let iscsi_bind = iscsi_section(&config).listen_addr;
        #[cfg(not(feature = "iscsi"))]
        let iscsi_bind = "0.0.0.0:3260".to_string();

        start_serving(&config, &state, &iscsi_bind, &nvmeof_bind, &reactor).await;

        // The scrub (#160): here, once nothing changes `state` in place (it
        // keeps a weak reference, which `Arc::get_mut` above would refuse).
        state.start_scrub();

        // Phase 6: Start management API. Last, so the router it builds sees
        // everything above it.
        tokio::spawn({
            let state = state.clone();
            async move {
                if let Err(e) = mgmt::start_management_server(state).await {
                    tracing::error!("Management API error: {e}");
                }
            }
        });

        if export_device.is_some() {
            tracing::info!("StormBlock ready, waiting for connections (Ctrl+C to stop)");
        } else {
            tracing::info!("No device to export — LUNs can be added via REST API POST /api/v1/luns");
            tracing::info!("Management API running on {}, press Ctrl+C to stop", config.management.listen_addr);
        }

        // SIGINT (Ctrl+C) and SIGTERM (systemctl stop) both shut down gracefully.
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! {
                r = tokio::signal::ctrl_c() => r?,
                _ = sigterm.recv() => {},
            }
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await?;
        tracing::info!("Shutting down...");

        // The LUN table's last change on disk (#134): written behind the API,
        // so a change just before the stop may still be in flight. Bounded.
        #[cfg(feature = "iscsi")]
        if !mgmt::api::luns::flush_luns(&state, std::time::Duration::from_secs(2)).await {
            tracing::warn!("the LUN table's last change may not be on disk");
        }

        // **Kernel devices first, and signalled before anything is waited on.**
        //
        // A ublk export's queue threads sit in `io_uring_enter` waiting for work.
        // Nothing here used to tell them to stop, so the process exited with the
        // devices still up: the threads stayed in the kernel, and a thread stuck
        // in the kernel cannot be reaped. forge carried a defunct process in its
        // unit's cgroup for four days, and *every* restart after it ended in
        // "failed mode" because systemd found something it could not kill (#105).
        //
        // The lock is bounded too, for the same reason the flush below is: a
        // claim in flight holds this map, and a stop that waits on a lock is a
        // stop that does not happen.
        let ublk = match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            state.ublk_exports.lock(),
        )
        .await
        {
            Ok(mut mgr) => {
                let wait = mgr.shutdown_all();
                if !wait.is_empty() {
                    tracing::info!("stopping {} ublk export(s)", wait.len());
                }
                wait
            }
            Err(_) => {
                tracing::warn!(
                    "ublk exports not signalled: something still holds the export map. \
                     Their devices stay up and their threads with them."
                );
                mgmt::ublk_export::ShutdownWait::none()
            }
        };
        // vhost-user-blk sockets (#82): the VMMs disconnected, the sockets
        // removed. Bounded like the rest: each waits at most 5 s.
        #[cfg(target_os = "linux")]
        if let Ok(mut v) = tokio::time::timeout(std::time::Duration::from_secs(3), state.vhost_exports.lock()).await {
            let gone = v.detach_all();
            drop(v);
            if !gone.is_empty() {
                tracing::info!("stopping {} vhost-user-blk socket(s)", gone.len());
            }
            mgmt::vhost_export::stop(gone).await;
        }

        // Bounded, because a stop that waits on a lock is a stop that does not
        // happen.
        //
        // This took the volume manager's mutex and flushed under it. Any task
        // holding that lock — a compose, a reconciler pass, a claim — holds it
        // against the shutdown too, so `systemctl stop` sat for its full timeout
        // and systemd escalated to SIGKILL. A process killed there leaves its
        // io_uring and ublk teardown unrun, and a thread stuck in the kernel
        // cannot be reaped: forge carried an unreapable process in the unit's
        // cgroup for four days, and *every* restart after it ended in "failed
        // mode" because systemd found something it could not kill.
        //
        // Ten seconds is enough for a flush and short enough to be a stop. What
        // is lost by giving up is nothing that is not recoverable: each slab
        // keeps its own copy of the volume record, which is what a node reads at
        // boot and what adoption rebuilds from.
        //
        // Run alongside the ublk teardown rather than after it: they contend for
        // nothing, and a stop's budget is the sum of what it does in series. The
        // whole of this is ~13 s worst case, comfortably inside the unit's
        // `TimeoutStopSec` — which is the number that decides whether systemd
        // sends SIGKILL into the middle of a device teardown.
        let flush = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let vm = state.volume_manager.lock().await;
            vm.persist().await;
        });
        let ublk_count = ublk.len();
        let (flushed, stuck) = tokio::join!(flush, ublk.settle(std::time::Duration::from_secs(10)));
        match flushed {
            Ok(()) => tracing::info!("volume metadata flushed"),
            Err(_) => tracing::warn!(
                "volume metadata not flushed within 10s — something still holds the manager. \
                 Each slab's own copy stands, which is what adoption reads."
            ),
        }
        if stuck.is_empty() {
            if ublk_count > 0 {
                tracing::info!("{ublk_count} ublk export(s) stopped");
            }
        } else {
            // Named, because this is the log line that says why the next restart
            // ends in failed mode.
            tracing::warn!(
                "ublk teardown unfinished after 10s for {} — exiting anyway; \
                 a thread of this process may be left in the kernel",
                stuck.join(", ")
            );
        }
        #[cfg(feature = "cluster")]
        if let Some(ref _cluster_mgr) = state.cluster {
            tracing::info!("Cluster shutdown initiated");
        }
        drop(reactor);

        Ok(())
    }

    /// Wait for ublk export threads to finish their teardown, up to `budget`.
    ///
    /// `JoinHandle::join` has no deadline, and a teardown that wedges in the
    /// kernel would hold the whole stop open until systemd sends SIGKILL — which
    /// is what leaves a thread stuck and a process that cannot be reaped (#105).
    /// So poll, and leave: the process is exiting, and a thread that is not going
    /// to finish is not going to finish because we waited longer.
    ///
    /// Returns how many were still running when the budget ran out.
    // Every caller is behind `cfg(target_os = "linux")` — ublk is a Linux
    // interface — so a macOS build has none.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn join_ublk_threads<T>(
        threads: Vec<std::thread::JoinHandle<T>>,
        budget: std::time::Duration,
    ) -> usize {
        let deadline = std::time::Instant::now() + budget;
        let mut pending = threads;
        loop {
            let (done, still): (Vec<_>, Vec<_>) = pending.into_iter().partition(|t| t.is_finished());
            for t in done {
                let _ = t.join();
            }
            if still.is_empty() {
                return 0;
            }
            if std::time::Instant::now() >= deadline {
                return still.len();
            }
            pending = still;
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn parse_tier(s: &str) -> Result<StorageTier, String> {
        StorageTier::parse(s).ok_or_else(|| format!("unknown tier '{s}' (use {})", StorageTier::NAMES))
    }

    async fn handle_slab_command(action: &SlabAction) -> anyhow::Result<()> {
        match action {
            SlabAction::Format { device, tier, role, metadata_bytes } => {
                let tier = parse_tier(tier)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let role = SlabRole::parse(role)
                    .ok_or_else(|| anyhow::anyhow!("unknown slab role '{role}': system or data"))?;
                // Formatting is destructive, and a data slab is the one thing on
                // the node nothing can mint again (#88).
                if let Some(what) = data_slab_on(device).await? {
                    if role != SlabRole::Data {
                        anyhow::bail!(
                            "refusing to format {device}: {what}. Pass --role data if you mean to \
                             replace it"
                        );
                    }
                }
                let dev = open_storage(device).await?;
                // Every slab carries its own volume records, whatever its role,
                // and how much room that takes scales with the slots it can hand
                // out — leave it at none and every write to it is acknowledged and
                // lost at the next restart.
                //
                // This reserved a region for `data` alone, and the reasoning was
                // sound as far as it went: a data slab has to outlive whatever
                // formatted it. But `image build` gives *both* roles a region, so
                // a disk formatted here and a disk the image builder laid down
                // were not the same kind of thing. A system slab formatted by this
                // command could not say what was on it: `slab volumes` answered
                // "keeps no volume metadata", the initramfs boot probe could not
                // verify the volume the loader entry names, and the fallback the
                // bounded shutdown flush leans on — each slab keeps its own copy,
                // which is what adoption reads — did not exist for it.
                //
                // `--metadata-bytes 0` is the door out for a slab that
                // deliberately keeps no record of itself.
                let capacity = dev.capacity_bytes();
                let meta = metadata_bytes.unwrap_or_else(|| {
                    crate::drive::slab::auto_metadata_bytes(capacity, SLAB_SLOT_SIZE)
                });
                let opts = crate::drive::slab::SlabFormat::new(SLAB_SLOT_SIZE, tier)
                    .with_role(role)
                    .with_metadata(meta);
                let slab = Slab::format_with(dev, opts).await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!("Slab formatted: {}", slab.slab_id());
                println!("  format: {}", slab.format_version());
                println!("  role: {}", slab.role());
                println!("  tier: {}", slab.tier());
                // Said out loud, because "keeps no volume metadata" from
                // `slab volumes` later is otherwise the first anyone hears of it.
                println!(
                    "  own record: {}",
                    if slab.has_metadata_region() {
                        crate::mgmt::config::human_size(slab.metadata_capacity())
                    } else {
                        "none — this slab cannot say what is on it".to_string()
                    }
                );
                println!("  slot size: {} bytes", slab.slot_size());
                println!("  total slots: {}", slab.total_slots());
                println!("  capacity: {}", crate::mgmt::config::human_size(
                    slab.total_slots() * slab.slot_size()));
            }
            SlabAction::Grow { device } => {
                // `open` creates a missing path; a typo must not become a file.
                if !std::path::Path::new(device).exists() {
                    anyhow::bail!("{device} does not exist");
                }
                let dev: Arc<dyn BlockDevice> =
                    open_storage(device).await?;
                match crate::image::local::grow_data_half(dev).await? {
                    Some((was, now)) => println!(
                        "{device}: data slab grew from {was} to {now} slots (+{})",
                        crate::mgmt::config::human_size((now - was) * SLAB_SLOT_SIZE)
                    ),
                    None => println!("{device}: nothing to grow into"),
                }
            }
            SlabAction::List { devices } => {
                for device in devices {
                    match inspect_storage(device).await {
                        Ok(dev) => {
                            match Slab::open(dev.clone()).await {
                                Ok(slab) => {
                                    println!("{}: slab {} (role={}, tier={}, {} slots, {} free)",
                                        device, slab.slab_id(), slab.role(), slab.tier(),
                                        slab.total_slots(), slab.free_slots());
                                }
                                // A disk whose *partitions* are slabs is a slab
                                // disk, and saying "not a slab" about it is
                                // wrong in the way that matters most.
                                //
                                // The boot path has walked the GPT for a long
                                // time — it is how `rd.stormblock.slab=/dev/sda`
                                // works on a composed disk — and this did not, so
                                // the same drive gave two answers depending on
                                // which asked. The node that flowed over onto its
                                // own disk then read `/dev/sda is not a slab` from
                                // its own probe and went back to the appliance,
                                // with 4399 migrated extents sitting unused on the
                                // drive underneath it.
                                Err(e) => {
                                    let found =
                                        crate::drive::discover::slabs_in_partitions(&dev).await;
                                    if found.is_empty() {
                                        println!("{}: not a slab ({e})", device);
                                    } else {
                                        for f in found {
                                            println!(
                                                "{}: slab {} (role={}, tier={}, {} slots, {} free, \
                                                 in {})",
                                                device, f.slab.slab_id(), f.slab.role(),
                                                f.slab.tier(), f.slab.total_slots(),
                                                f.slab.free_slots(), f.label,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            println!("{}: cannot open ({e})", device);
                        }
                    }
                }
            }
            SlabAction::Info { device } => {
                let dev = inspect_storage(device).await?;
                let slab = Slab::open(dev).await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!("Slab {}", slab.slab_id());
                println!("  format: {}", slab.format_version());
                println!("  role: {}", slab.role());
                println!("  tier: {}", slab.tier());
                println!("  slot size: {} bytes", slab.slot_size());
                println!("  total slots: {}", slab.total_slots());
                println!("  free slots: {}", slab.free_slots());
                println!("  allocated slots: {}", slab.allocated_slots());
                println!("  capacity: {}", crate::mgmt::config::human_size(
                    slab.total_slots() * slab.slot_size()));
                println!("  free: {}", crate::mgmt::config::human_size(
                    slab.free_slots() * slab.slot_size()));
            }
            SlabAction::Cat { slabs, volume, out, path } => {
                match volume_file_on_slabs(slabs, volume, path).await {
                    Ok(bytes) => {
                        if let Err(e) = std::fs::write(out, &bytes) {
                            println!("cannot write {out}: {e}");
                            std::process::exit(2);
                        }
                        println!("{path} of {volume}: {} byte(s) to {out}", bytes.len());
                    }
                    Err((code, why)) => {
                        println!("{why}");
                        std::process::exit(code);
                    }
                }
            }
            SlabAction::Moved { disk, among, sys, dev } => {
                use crate::image::partner;
                let d = match inspect_storage(disk).await {
                    Ok(d) => d,
                    Err(e) => {
                        println!("{disk}: cannot open ({e})");
                        std::process::exit(1);
                    }
                };
                let moved: Vec<crate::drive::slab::SlabId> =
                    partner::slabs_on(&d).await.iter().filter_map(|s| s.moved_to()).collect();
                drop(d);
                let Some(to) = moved.first().copied() else {
                    println!("{disk}: the system did not move off it");
                    std::process::exit(1);
                };
                let candidates: Vec<String> = if among.is_empty() {
                    crate::drive::designation::disks_in(std::path::Path::new(&sys))
                        .into_iter()
                        .map(|n| format!("{dev}/{n}"))
                        .collect()
                } else {
                    among.clone()
                };
                let mut found = Vec::new();
                for c in candidates.iter().filter(|c| c.as_str() != disk.as_str()) {
                    let Ok(cd) = crate::drive::open_path(c, true).await else { continue };
                    if partner::seen_on(&cd).await.iter().any(|s| s.id == to) {
                        found.push(c.clone());
                    }
                }
                match found.as_slice() {
                    [one] => {
                        println!("{disk}: the system moved to {one} (data slab {to})");
                        println!("{one}");
                    }
                    [] => {
                        println!("{disk}: the system moved to data slab {to}, which is on no drive here");
                        std::process::exit(2);
                    }
                    many => {
                        println!("{disk}: the system moved to data slab {to}, claimed by more than one drive: {}", many.join(", "));
                        std::process::exit(2);
                    }
                }
            }
            SlabAction::Partner { disk, among, also, sys, dev } => {
                use crate::image::partner;
                let d = match inspect_storage(disk).await {
                    Ok(d) => d,
                    Err(e) => {
                        println!("{disk}: cannot open ({e})");
                        std::process::exit(2);
                    }
                };
                let own = partner::seen_on(&d).await;
                drop(d);
                if own.is_empty() {
                    println!("{disk}: no slab");
                    std::process::exit(2);
                }
                let mut candidates: Vec<String> = if among.is_empty() {
                    crate::drive::designation::disks_in(std::path::Path::new(&sys))
                        .into_iter()
                        .map(|n| format!("{dev}/{n}"))
                        .collect()
                } else {
                    among.clone()
                };
                candidates.extend(also.iter().filter(|a| !candidates.contains(a)).cloned().collect::<Vec<_>>());
                let found = partner::find_among(&own, &candidates, disk).await;
                let names = own.iter().filter_map(|s| s.partner).map(|p| p.to_string()).collect::<Vec<_>>();
                match found.as_slice() {
                    [] if names.is_empty() => {
                        println!("{disk}: paired with no drive here");
                        std::process::exit(1);
                    }
                    [] => {
                        println!("{disk}: its partner (slab {}) is on no drive here", names.join(", "));
                        std::process::exit(1);
                    }
                    [one] => {
                        println!("{disk}: paired with {one}");
                        println!("{one}");
                    }
                    many => {
                        println!("{disk}: more than one drive claims the pairing: {}", many.join(", "));
                        std::process::exit(2);
                    }
                }
            }
            SlabAction::Designated { slabs, sys, dev } => {
                use crate::drive::designation;
                let bytes = match volume_file_on_slabs(slabs, designation::VOLUME, designation::FILE).await {
                    Ok(b) => b,
                    Err((1, why)) => {
                        println!("no system drive designated ({why})");
                        std::process::exit(1);
                    }
                    Err((code, why)) => {
                        println!("{why}");
                        std::process::exit(code);
                    }
                };
                let designated = match designation::parse(&bytes) {
                    Ok(d) => d,
                    Err(e) => {
                        println!("{e}");
                        std::process::exit(2);
                    }
                };
                if designated.is_empty() {
                    println!("no system drive designated");
                    std::process::exit(1);
                }
                let found = designation::find(&designated, std::path::Path::new(&sys));
                for (d, at) in &found {
                    let who = if d.wwn.is_empty() { format!("{} {}", d.model, d.serial) } else { d.wwn.clone() };
                    match at {
                        Some(n) => println!("designated {who}: {dev}/{n}"),
                        None => println!("designated {who} (last seen as {}): not on this machine", d.path),
                    }
                }
                match found.iter().find_map(|(_, at)| at.clone()) {
                    Some(n) => println!("{dev}/{n}"),
                    None => std::process::exit(1),
                }
            }
            SlabAction::Holds { local, image, with } => {
                use crate::image::local::{release_held_on, ReleaseHeld};
                let open = |p: String| async move {
                    inspect_storage(&p).await.map_err(|e| anyhow::anyhow!("cannot open {p}: {e}"))
                };
                let (l, i) = match (open(local.clone()).await, open(image.clone()).await) {
                    (Ok(l), Ok(i)) => (l, i),
                    (Err(e), _) | (_, Err(e)) => {
                        println!("cannot say: {e}");
                        std::process::exit(2);
                    }
                };
                let mut locals = vec![l];
                for w in with {
                    match open(w.clone()).await {
                        Ok(d) => locals.push(d),
                        Err(e) => {
                            println!("cannot say: {e}");
                            std::process::exit(2);
                        }
                    }
                }
                match release_held_on(&locals, &i).await {
                    ReleaseHeld::Held { goldens } => {
                        println!("{local} holds the release on {image}: all {goldens} golden(s)");
                    }
                    ReleaseHeld::NotHeld { goldens, missing } => {
                        println!(
                            "{local} does not hold the release on {image}: {missing} of {goldens} \
                             golden(s) missing"
                        );
                        std::process::exit(1);
                    }
                    ReleaseHeld::Corrupt { goldens, corrupt } => {
                        // #384: what is here does not read as what was sealed.
                        // Not held: the install lays the system half again
                        // and keeps the data half (#311).
                        println!(
                            "{local} does not hold the release on {image}: all {goldens} golden(s) are \
                             recorded, and {} do not read as what was sealed (digest mismatch): {}",
                            corrupt.len(),
                            corrupt.join(", ")
                        );
                        std::process::exit(1);
                    }
                    ReleaseHeld::Unfinished { goldens, slabs } => {
                        // The same release, cut short: a power cut during the
                        // install's flow-over. Booting the drive finishes it; an
                        // install over it would destroy what the node wrote
                        // since (#258, 0 of 300 objects on 11.63).
                        println!(
                            "{local} holds the release on {image}, unfinished: all {goldens} golden(s) \
                             are recorded, and extents are still placed on {slabs} slab(s) not on this \
                             drive — booting it finishes the flow-over from a fresh clone"
                        );
                        std::process::exit(3);
                    }
                    ReleaseHeld::CannotSay(why) => {
                        println!("cannot say whether {local} holds the release on {image}: {why}");
                        std::process::exit(2);
                    }
                }
            }
            SlabAction::Upgrade { device } => {
                let dev = crate::drive::open_path(device, false).await?;
                let mut slab = Slab::open(dev).await.map_err(|e| anyhow::anyhow!("{device}: {e}"))?;
                if slab.format_version() == crate::drive::slab::SLAB_VERSION_2 {
                    println!("{device}: slab {} is already format 2", slab.slab_id());
                    return Ok(());
                }
                let record = slab
                    .read_metadata()
                    .await
                    .map_err(|e| anyhow::anyhow!("{device}: {e}"))?
                    .ok_or_else(|| anyhow::anyhow!("{device}: slab {} keeps no volume metadata", slab.slab_id()))?;
                let doc = crate::volume::MetadataStore::decode(&record)?;
                let entries = crate::volume::metav2::document_entries(&doc);
                slab.upgrade_to_v2(&record, entries).await.map_err(|e| anyhow::anyhow!("{device}: {e}"))?;
                println!("{device}: slab {} migrated to format 2 ({} volume(s))", slab.slab_id(), doc.volumes.len());
            }
            SlabAction::Salvage { device, superblock, volume, out } => {
                if let Err(e) = slab_salvage(device, *superblock, volume.as_deref(), out.as_deref()).await {
                    println!("{device}: {e}");
                    std::process::exit(2);
                }
            }
            SlabAction::Volumes { devices } => {
                for device in devices {
                    // Read-only, and never created: this is the command something
                    // runs on a machine it knows nothing about, before deciding
                    // whether that machine's disk is one to touch. The ordinary
                    // door creates what it cannot find, so `slab volumes /dev/sdz`
                    // made a zero-byte /dev/sdz and called it "not a slab" — true,
                    // and not what happened.
                    let dev = match inspect_storage(device).await {
                        Ok(d) => d,
                        Err(e) => {
                            println!("{device}: cannot open ({e})");
                            continue;
                        }
                    };
                    // A whole disk whose partitions are slabs answers for all
                    // of them. `rd.stormblock.slab=/dev/sda` names a disk, and
                    // this is the command the boot probe runs to decide whether
                    // that disk can boot the node — so it has to look where the
                    // boot itself looks. It did not, and a node that had just
                    // migrated 4399 extents onto its own drive read `/dev/sda is
                    // not a slab` from its own probe and went back to the
                    // appliance, leaving every one of them unused.
                    let slabs: Vec<Slab> = match Slab::open(dev.clone()).await {
                        Ok(s) => vec![s],
                        Err(e) => {
                            let found =
                                crate::drive::discover::slabs_in_partitions(&dev).await;
                            if found.is_empty() {
                                println!("{device}: not a slab ({e})");
                                continue;
                            }
                            found.into_iter().map(|f| f.slab).collect()
                        }
                    };
                    for slab in slabs {
                    // Said apart from "no volumes", because they are different
                    // facts: one is a slab that cannot answer and the other is a
                    // slab that answered "nothing". A caller that treats them the
                    // same boots off an empty disk.
                    if !slab.has_metadata_region() {
                        println!("{device}: slab {} keeps no volume metadata", slab.slab_id());
                        continue;
                    }
                    let meta = match crate::volume::metav2::read_slab(&slab).await {
                        Ok(Some(m)) => m,
                        Ok(None) => {
                            // The region is there and no copy has ever been
                            // written: this slab is *empty*, which is a different
                            // answer from "cannot say" and the one #108 was filed
                            // about — a slab formatted and never filled boots
                            // nothing, and reads as fine to everything that only
                            // asks whether a slab is there.
                            println!("{device}: slab {} holds no volumes", slab.slab_id());
                            continue;
                        }
                        Err(e) => {
                            println!("{device}: slab {} metadata unreadable ({e})", slab.slab_id());
                            continue;
                        }
                    };
                    let mut volumes = meta.volumes;
                    volumes.sort_by(|a, b| a.name.cmp(&b.name));
                    if volumes.is_empty() {
                        println!("{device}: slab {} holds no volumes", slab.slab_id());
                        continue;
                    }
                    for v in &volumes {
                        // Slots, not extents: an extent *is* a slot, and slots are
                        // what `slab list` counts, so the two numbers on a screen
                        // are in the same unit.
                        let slots = v.extents.len() as u64;
                        let mut notes = String::new();
                        if v.sealed {
                            notes.push_str(", sealed");
                        }
                        if v.template {
                            notes.push_str(", template");
                        }
                        if let Some(parent) = v.parent {
                            notes.push_str(&format!(", clone of {parent}"));
                        }
                        println!(
                            "{device}: volume {} ({}, {} slots{}) {}",
                            v.name,
                            crate::mgmt::config::human_size(v.virtual_size),
                            slots,
                            notes,
                            v.id
                        );
                    }
                    }
                }
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- pallets

    /// Open the drives a pallet command works over. A file is a drive here — same
    /// GPT, same partitions — which is what makes an image assembled on a laptop
    /// and a disk in a node the same thing.
    async fn pallet_store(drives: &[String]) -> anyhow::Result<crate::pallet::PalletStore> {
        let mut store = crate::pallet::PalletStore::default();
        for path in drives {
            let dev = crate::drive::open_one_drive(path)
                .await
                .map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
            store.add_drive(path.clone(), Arc::from(dev));
        }
        Ok(store)
    }

    fn parse_member_spec(s: &str) -> anyhow::Result<(String, String, String, String)> {
        let parts: Vec<&str> = s.split(':').collect();
        match parts.as_slice() {
            [name, role, kind, path] => Ok((
                name.to_string(),
                role.to_string(),
                kind.to_string(),
                path.to_string(),
            )),
            [name, role, path] => Ok((
                name.to_string(),
                role.to_string(),
                role.to_string(),
                path.to_string(),
            )),
            _ => Err(anyhow::anyhow!(
                "member must be name:role:kind:path (or name:role:path), got '{s}'"
            )),
        }
    }

    fn print_pallet(p: &crate::pallet::PalletLocation) {
        let where_ = if p.is_whole_drive() {
            format!("{} (whole drive, no GPT)", p.drive)
        } else {
            format!("{}#{}", p.drive, p.entry_index)
        };
        let state = if p.is_readable() { "" } else { " UNREADABLE" };
        println!(
            "{}  {} v{} [{}] {:<10} pri={} tries={} {}{}{}{}{}",
            p.id,
            p.name,
            p.version,
            p.kind,
            where_,
            p.attributes.priority,
            p.attributes.tries_left,
            if p.attributes.successful { "good " } else { "" },
            if p.attributes.sealed { "sealed " } else { "" },
            if p.attributes.read_only { "ro" } else { "rw" },
            if p.signature.is_empty() { String::new() } else { format!(" {}", p.signature) },
            state,
        );
    }

    /// Pallet errors carry their own explanation; this just changes the type.
    fn pe<T>(r: Result<T, crate::pallet::PalletError>) -> anyhow::Result<T> {
        r.map_err(|err| anyhow::anyhow!("{err}"))
    }

    // ----------------------------------------------------------------- images

    async fn handle_image_command(action: &ImageAction) -> anyhow::Result<()> {
        use std::path::{Path, PathBuf};
        use crate::image::{ImageBuilder, ImageFormat, ImageSpec};

        let ie = |e: crate::image::ImageError| anyhow::anyhow!("{e}");
        let resolve = |out: &str, want: &Option<String>| -> anyhow::Result<ImageFormat> {
            match want {
                Some(f) => ImageFormat::parse(f)
                    .ok_or_else(|| anyhow::anyhow!("unknown image format '{f}'")),
                None => Ok(ImageFormat::from_path(Path::new(out)).unwrap_or(ImageFormat::Raw)),
            }
        };

        match action {
            ImageAction::Formats => {
                for f in ImageFormat::ALL {
                    println!("{:<6} .{}", f.as_str(), f.extension());
                }
            }
            ImageAction::LayNode { disk, lba, boot_area, system } => {
                if let Some(what) = data_slab_on(disk).await? {
                    anyhow::bail!("refusing to lay a node layout on {disk}: {what}");
                }
                let dev: Arc<dyn BlockDevice> =
                    open_storage(disk).await?;
                let mut layout = crate::image::local::LocalLayout::for_drive(dev.capacity_bytes());
                layout.lba = lba.or_else(|| crate::drive::filedev::logical_sector_size(disk));
                if let Some(b) = boot_area {
                    layout.boot_bytes = crate::mgmt::config::parse_size(b).map_err(|e| anyhow::anyhow!(e))?;
                }
                if let Some(sz) = system {
                    layout.system_bytes = crate::mgmt::config::parse_size(sz).map_err(|e| anyhow::anyhow!(e))?;
                }
                let laid = crate::image::local::lay_node_slabs(dev, &layout).await.map_err(ie)?;
                println!(
                    "{disk}: {}-byte table, boot area {}, system slab {} ({}), data slab {} ({}){}",
                    laid.lba,
                    crate::mgmt::config::human_size(layout.boot_bytes),
                    laid.system.slab_id(),
                    crate::mgmt::config::human_size(laid.system_bytes),
                    laid.data.slab_id(),
                    crate::mgmt::config::human_size(laid.data_bytes),
                    match &laid.bulk {
                        Some(b) => format!(", bulk slab {} ({}, 8 MiB extents)", b.slab_id(), crate::mgmt::config::human_size(laid.bulk_bytes)),
                        None => String::new(),
                    },
                );
            }
            ImageAction::LocalBoot { disk, from } => {
                run_local_boot(disk, from).await?;
            }
            ImageAction::StoragePlan { config, drive, force } => {
                let doc = std::fs::read_to_string(config)
                    .map_err(|e| anyhow::anyhow!("cannot read the install-config {config}: {e}"))?;
                let seen = drive
                    .iter()
                    .map(|d| crate::image::storage::SeenDrive::parse(d))
                    .collect::<Result<Vec<_>, _>>();
                let out = seen.and_then(|seen| crate::image::storage::plan_from_config(&doc, &seen, *force));
                match out {
                    Ok(None) => println!("STORAGE_NONE=1"),
                    Ok(Some(sh)) => print!("STORAGE_NONE=0\n{sh}"),
                    Err(e) => println!("STORAGE_NONE=0\nSTORAGE_STOP={}", crate::image::storage::sh_quote(&e)),
                }
            }
            ImageAction::InstallIntent { config, out } => {
                let doc = std::fs::read_to_string(config).map_err(|e| anyhow::anyhow!("cannot read {config}: {e}"))?;
                write_install_intent(&doc, Path::new(out))?;
            }
            ImageAction::StorageLay { system_bytes, leg, drives } => {
                run_storage_lay(*system_bytes, leg, drives).await?;
            }
            ImageAction::Build { spec, out, format, keep_raw, engine } => {
                let format = resolve(out, format)?;
                let spec_dir = Path::new(spec).parent().map(PathBuf::from);
                let image_spec = ImageSpec::load(spec).await.map_err(ie)?;
                // Paths in a spec are relative to the spec, which is what anyone
                // editing one expects.
                if let Some(dir) = spec_dir.filter(|d| !d.as_os_str().is_empty()) {
                    std::env::set_current_dir(&dir)
                        .map_err(|e| anyhow::anyhow!("cannot enter {}: {e}", dir.display()))?;
                }
                let out_path = PathBuf::from(out);
                let raw_path = if format == ImageFormat::Raw {
                    out_path.clone()
                } else {
                    out_path.with_extension("raw.img")
                };

                let report = ImageBuilder::new(image_spec)
                    .engine(engine.clone())
                    .build(&raw_path)
                    .await
                    .map_err(ie)?;
                println!(
                    "{} — {} in {} partitions, GPT in {}-byte LBAs",
                    raw_path.display(),
                    crate::mgmt::config::human_size(report.size_bytes),
                    report.partitions.len(),
                    report.block_size
                );
                // Firmware parses the GPT using the *media's* block size, and does
                // not probe for it the way `Gpt::read` does. A 512-LBA image
                // written to a 4Kn drive puts the header where firmware will not
                // look, and the symptom is a disk that simply does not boot — so
                // say which one was written whenever the image is meant to.
                if report.block_size == 512 && report.partitions.iter().any(|p| p.kind == "esp") {
                    println!(
                        "  note: bootable image at 512-byte LBAs. A 4Kn target needs \
                         `block_size = 4096` in the spec, or firmware will not find the GPT."
                    );
                }
                for p in &report.partitions {
                    println!(
                        "  {:<14} {:>10} at {:<12} {}",
                        p.kind,
                        crate::mgmt::config::human_size(p.size_bytes),
                        crate::mgmt::config::human_size(p.start_bytes),
                        match (&p.pallet_id, p.verified) {
                            (Some(id), Some(true)) => format!("{} v{} verified", id, p.pallet_version.unwrap_or(0)),
                            (Some(id), _) => format!("{id} NOT VERIFIED"),
                            _ => p.name.clone(),
                        }
                    );
                    for v in &p.volumes {
                        println!(
                            "      {:<12} {:>10} {:>10} mapped  {}",
                            v.name,
                            crate::mgmt::config::human_size(v.size_bytes),
                            crate::mgmt::config::human_size(v.allocated_bytes),
                            match v.clone_of {
                                Some(g) => format!("clone of {g}"),
                                None => "golden".to_string(),
                            }
                        );
                    }
                }

                if format != ImageFormat::Raw {
                    crate::image::formats::convert(&raw_path, &out_path, format)
                        .await
                        .map_err(ie)?;
                    let len = tokio::fs::metadata(&out_path).await?.len();
                    println!(
                        "{} — {} ({})",
                        out_path.display(),
                        crate::mgmt::config::human_size(len),
                        format
                    );
                    if !keep_raw {
                        tokio::fs::remove_file(&raw_path).await.ok();
                    }
                }
            }
            ImageAction::Convert { input, out, format, include_slab } => {
                let format = resolve(out, format)?;
                if format == ImageFormat::Iso {
                    crate::image::iso::from_image_with(
                        Path::new(input),
                        Path::new(out),
                        crate::image::iso::IsoOptions { include_slab: *include_slab },
                    )
                    .await
                    .map_err(ie)?;
                } else {
                    crate::image::formats::convert(Path::new(input), Path::new(out), format)
                        .await
                        .map_err(ie)?;
                }
                let len = tokio::fs::metadata(out).await?.len();
                println!("{out} — {} ({format})", crate::mgmt::config::human_size(len));
            }
            ImageAction::Inspect { image } => {
                let path = Path::new(image);
                let gpt = match crate::image::build::table_of(path).await {
                    Ok(g) => g,
                    // No table at either LBA size (#769): say where it looked
                    // and, when the file is not a raw disk, what it is.
                    Err(crate::image::ImageError::Pallet(crate::pallet::PalletError::NotGpt)) => {
                        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                        let kind = crate::image::decode::detect_file(path).await.ok();
                        let what = match kind {
                            Some(k) if k != crate::image::decode::SourceFormat::Raw => format!(
                                "; it is a {k} image, not a raw disk: inspect the raw output, or `image import` it"
                            ),
                            _ => String::new(),
                        };
                        anyhow::bail!(
                            "{image}: no GPT: no header at LBA 1 or at the last LBA in 512- or 4096-byte LBAs \
                             ({} bytes{}){what}",
                            size,
                            if size % 4096 != 0 { ", not a whole number of 4096-byte LBAs" } else { "" }
                        );
                    }
                    Err(e) => return Err(ie(e)),
                };
                println!(
                    "{image}: GPT in {}-byte LBAs{}",
                    gpt.block_size,
                    if gpt.recovered_from_backup { " (read from the backup)" } else { "" }
                );
                for (i, e) in gpt.partitions() {
                    println!(
                        "  {i:>3}  {:<20} {:>10} at {:<12} {}",
                        e.name,
                        crate::mgmt::config::human_size(e.size_bytes(gpt.block_size)),
                        crate::mgmt::config::human_size(e.start_bytes(gpt.block_size)),
                        if e.is_pallet() { "pallet" } else { "" }
                    );
                }
                for p in crate::image::build::pallets_in(path).await.map_err(ie)? {
                    println!(
                        "  pallet {} {} v{} [{}] {} — {} member(s){}",
                        p.id,
                        p.name,
                        p.version,
                        p.kind,
                        p.version_label,
                        p.member_count,
                        if p.is_readable() { "" } else { " UNREADABLE" }
                    );
                }
                for s in crate::image::build::slabs_in(path).await.map_err(ie)? {
                    println!(
                        "  {} slab {} — {} slots of {}, {} free{}",
                        s.role,
                        s.name,
                        s.total_slots,
                        crate::mgmt::config::human_size(s.slot_size),
                        s.free_slots,
                        if s.self_describing { "" } else { " (keeps no volume metadata)" }
                    );
                    for v in &s.volumes {
                        println!(
                            "    volume {:<24} {:>10} {:>10} mapped  {}",
                            v.name,
                            crate::mgmt::config::human_size(v.size_bytes),
                            crate::mgmt::config::human_size(v.allocated_bytes),
                            v.id
                        );
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle_pallet_command(drives: &[String], action: &PalletAction) -> anyhow::Result<()> {
        use crate::pallet::format::{parse_pallet_kind, MemberExt};
        use crate::pallet::manager::{PublishSpec, RecomposeSpec};
        use crate::pallet::{PalletBrowser, PalletManager};

        if drives.is_empty() {
            anyhow::bail!("no drives given: pass --drive <path> at least once");
        }
        let store = pallet_store(drives).await?;
        let mgr = PalletManager::new(store.clone());
        let kind_of = |k: &Option<String>| k.as_deref().map(parse_pallet_kind);
        let id_of = |s: &str| {
            uuid::Uuid::parse_str(s).map_err(|_| anyhow::anyhow!("'{s}' is not a pallet UUID"))
        };

        match action {
            PalletAction::InitGpt { drive, force } => {
                let idx = pe(store.drive_index_of(drive))?;
                pe(mgr.init_gpt(idx, *force).await)?;
                println!("{drive}: GPT written (primary and backup)");
            }
            PalletAction::List { kind } => {
                let kind = kind_of(kind);
                let all = mgr.list().await;
                let shown: Vec<_> =
                    all.iter().filter(|p| kind.is_none() || Some(p.kind) == kind).collect();
                if shown.is_empty() {
                    println!("no pallets on {} drive(s)", drives.len());
                }
                for p in shown {
                    print_pallet(p);
                }
            }
            PalletAction::Info { id } => {
                let loc = pe(mgr.get(id_of(id)?).await)?;
                print_pallet(&loc);
                println!("  label: {}", loc.version_label);
                println!(
                    "  partition: start {} bytes, size {}, used {}",
                    loc.start_bytes,
                    crate::mgmt::config::human_size(loc.size_bytes),
                    crate::mgmt::config::human_size(loc.used_bytes),
                );
                match mgr.store().open(&loc).await {
                    Ok(p) => {
                        for m in p.members() {
                            println!(
                                "  member {:<20} role={:<12} kind={:<10} {:>10}  {}",
                                m.name(),
                                m.role(),
                                m.kind,
                                crate::mgmt::config::human_size(m.byte_len),
                                &m.digest_hex()[..16],
                            );
                        }
                    }
                    Err(err) => println!("  manifest unreadable: {err}"),
                }
            }
            PalletAction::Status { kind } => {
                let s = mgr.status(kind_of(kind)).await;
                match &s.active {
                    Some(a) => {
                        print!("active:    ");
                        print_pallet(a);
                    }
                    None => println!("active:    none"),
                }
                for p in s.available.iter().filter(|p| Some(p.id) != s.active.as_ref().map(|a| a.id)) {
                    print!("available: ");
                    print_pallet(p);
                }
                for f in &s.failed {
                    print!("failed:    ");
                    print_pallet(&f.location);
                    println!("           {}", f.reason);
                }
            }
            PalletAction::Chain { kind } => {
                let browser = PalletBrowser::new(store.clone());
                for (i, p) in browser.chain(kind_of(kind)).await.iter().enumerate() {
                    print!("{}. ", i + 1);
                    print_pallet(p);
                }
            }
            PalletAction::SigningMessage { id } => {
                let r = pe(mgr.signing_report(id_of(id)?).await)?;
                println!("{}", serde_json::to_string_pretty(&r)?);
            }
            PalletAction::AttachSignature { id, public_key, signature } => {
                let pk = crate::pallet::sign::hex32(public_key).map_err(|e| anyhow::anyhow!("public key: {e}"))?;
                let sig = crate::pallet::sign::hex64(signature).map_err(|e| anyhow::anyhow!("signature: {e}"))?;
                let loc = pe(mgr.attach_signature(id_of(id)?, &pk, &sig).await)?;
                print!("signed: ");
                print_pallet(&loc);
            }
            PalletAction::Sign { id, key } => {
                let raw = std::fs::read(key).map_err(|e| anyhow::anyhow!("{}: {e}", key.display()))?;
                let seed: [u8; 32] = match raw.len() {
                    32 => raw.as_slice().try_into().unwrap(),
                    _ => crate::pallet::sign::hex32(&String::from_utf8_lossy(&raw))
                        .map_err(|e| anyhow::anyhow!("{}: an Ed25519 seed, 32 bytes raw or 64 hex: {e}", key.display()))?,
                };
                let id = id_of(id)?;
                let report = pe(mgr.signing_report(id).await)?;
                let message = hex::decode(report["message"].as_str().unwrap_or_default())?;
                let (pk, sig) = crate::pallet::sign::sign(&seed, &message).map_err(|e| anyhow::anyhow!(e))?;
                let loc = pe(mgr.attach_signature(id, &pk, &sig).await)?;
                print!("signed: ");
                print_pallet(&loc);
            }
            PalletAction::Verify { id } => {
                let targets = if id == "all" {
                    mgr.list().await.into_iter().map(|p| p.id).collect::<Vec<_>>()
                } else {
                    vec![id_of(id)?]
                };
                let mut bad = 0;
                for t in targets {
                    let r = pe(mgr.verify(t).await)?;
                    println!(
                        "{} {} v{}: {}",
                        r.id,
                        r.name,
                        r.version,
                        if r.ok { "ok".to_string() } else { format!("FAILED — {}", r.reason.clone().unwrap_or_default()) }
                    );
                    for m in &r.members {
                        println!(
                            "    {:<20} {}",
                            m.name,
                            if m.ok { "ok".into() } else { format!("FAILED — {}", m.reason.clone().unwrap_or_default()) }
                        );
                    }
                    if !r.ok {
                        bad += 1;
                    }
                }
                if bad > 0 {
                    anyhow::bail!("{bad} pallet(s) failed verification");
                }
            }
            PalletAction::Publish { name, kind, label, members, drive, size, activate } => {
                let mut spec = PublishSpec::new(name.clone(), parse_pallet_kind(kind));
                spec.version_label = label.clone();
                spec.activate = *activate;
                if let Some(d) = drive {
                    spec.drive = Some(pe(store.drive_index_of(d))?);
                }
                if let Some(sz) = size {
                    spec.size_bytes = Some(parse_size(sz).map_err(|m| anyhow::anyhow!("{m}"))?);
                }
                for m in members {
                    let (name, role, kind, path) = parse_member_spec(m)?;
                    spec.members.push(pe(crate::pallet::manager::file_member(
                        name,
                        role,
                        crate::pallet::parse_member_kind(&kind),
                        path,
                    )
                    .await)?);
                }
                let loc = pe(mgr.publish(spec).await)?;
                println!("published and verified:");
                print_pallet(&loc);
            }
            PalletAction::Activate { id } => {
                let loc = pe(mgr.activate(id_of(id)?).await)?;
                print!("active: ");
                print_pallet(&loc);
            }
            PalletAction::Successful { id } => {
                let loc = pe(mgr.mark_successful(id_of(id)?).await)?;
                print!("confirmed good: ");
                print_pallet(&loc);
            }
            PalletAction::Rollback { kind } => {
                let loc = pe(mgr.rollback(kind_of(kind)).await)?;
                print!("rolled back to: ");
                print_pallet(&loc);
            }
            PalletAction::Copy { id, to } => {
                let dest = pe(store.drive_index_of(to))?;
                let loc = pe(mgr.copy_pallet(id_of(id)?, dest).await)?;
                print!("copied: ");
                print_pallet(&loc);
            }
            PalletAction::Move { id, to, force } => {
                let dest = pe(store.drive_index_of(to))?;
                let loc = pe(mgr.move_pallet_with(id_of(id)?, dest, *force).await)?;
                print!("moved: ");
                print_pallet(&loc);
            }
            PalletAction::AddMember { id, members, drive, activate } => {
                let mut add = Vec::new();
                for m in members {
                    let (name, role, kind, path) = parse_member_spec(m)?;
                    add.push(pe(crate::pallet::manager::file_member(
                        name,
                        role,
                        crate::pallet::parse_member_kind(&kind),
                        path,
                    )
                    .await)?);
                }
                let on = match drive {
                    Some(d) => Some(pe(store.drive_index_of(d))?),
                    None => None,
                };
                let loc = pe(mgr
                    .recompose(
                        id_of(id)?,
                        RecomposeSpec { add, drive: on, activate: *activate, ..Default::default() },
                    )
                    .await)?;
                print!("new version: ");
                print_pallet(&loc);
                println!("(the previous version is untouched — prune it when you are ready)");
            }
            PalletAction::RemoveMember { id, members, drive, activate } => {
                let on = match drive {
                    Some(d) => Some(pe(store.drive_index_of(d))?),
                    None => None,
                };
                let loc = pe(mgr
                    .recompose(
                        id_of(id)?,
                        RecomposeSpec {
                            remove: members.clone(),
                            drive: on,
                            activate: *activate,
                            ..Default::default()
                        },
                    )
                    .await)?;
                print!("new version: ");
                print_pallet(&loc);
            }
            PalletAction::CopyMember { id, member, into } => {
                let loc = pe(mgr.copy_member(id_of(id)?, member, id_of(into)?, false).await)?;
                print!("destination: ");
                print_pallet(&loc);
                println!("(a new version of the destination; the source is unchanged)");
            }
            PalletAction::MoveMember { id, member, into } => {
                let (dest, src) = pe(mgr.move_member(id_of(id)?, member, id_of(into)?, false).await)?;
                print!("destination: ");
                print_pallet(&dest);
                print!("source:      ");
                print_pallet(&src);
                println!("(both are new versions; the originals are untouched)");
            }
            PalletAction::ReadOnly { id, value, force } => {
                let loc = pe(mgr.set_read_only(id_of(id)?, *value, *force).await)?;
                print_pallet(&loc);
            }
            PalletAction::Sealed { id, value } => {
                let loc = pe(mgr.set_sealed(id_of(id)?, *value).await)?;
                print_pallet(&loc);
            }
            PalletAction::Delete { id, force } => {
                let loc = pe(mgr.delete(id_of(id)?, *force).await)?;
                println!("removed {} ({} v{})", loc.id, loc.name, loc.version);
            }
            PalletAction::Prune { name, keep } => {
                let removed = pe(mgr.prune(name, *keep).await)?;
                for p in &removed {
                    println!("pruned {} ({} v{})", p.id, p.name, p.version);
                }
                println!("{} removed, keeping the newest {}", removed.len(), (*keep).max(2));
            }
            PalletAction::Convert { from, to, keep_source, reinit_source } => {
                let (f, t) = (pe(store.drive_index_of(from))?, pe(store.drive_index_of(to))?);
                let report = pe(mgr
                    .convert_drive(
                        f,
                        t,
                        crate::pallet::ConvertOptions {
                            remove_source: !*keep_source,
                            init_destination: true,
                            reinit_source: *reinit_source,
                        },
                    )
                    .await)?;
                println!("{} -> {}", report.source, report.destination);
                for p in &report.converted {
                    print!("  converted: ");
                    print_pallet(p);
                }
                for (p, why) in &report.skipped {
                    print!("  SKIPPED:   ");
                    print_pallet(p);
                    println!("             {why}");
                }
                println!(
                    "{} converted, {} removed from the source{}",
                    report.converted.len(),
                    report.removed_from_source,
                    if report.source_reinitialized { ", source reinitialized" } else { "" }
                );
                if let Some(note) = &report.note {
                    println!("note: {note}");
                }
                if !report.skipped.is_empty() {
                    anyhow::bail!("{} pallet(s) did not convert", report.skipped.len());
                }
            }
            PalletAction::Adopt { from, to } => {
                let (f, t) = (pe(store.drive_index_of(from))?, pe(store.drive_index_of(to))?);
                let loc = pe(mgr.adopt_whole_drive(f, t).await)?;
                print!("adopted: ");
                print_pallet(&loc);
                println!("the source drive can now be subdivided: pallet init-gpt {from} --force");
            }
        }
        Ok(())
    }

    #[cfg(feature = "iscsi")]
    async fn handle_boot_iscsi(
        portal: &str,
        port: u16,
        iqn: &str,
        layout_str: &str,
        ublk: bool,
        format: bool,
    ) -> anyhow::Result<()> {
        let layout = BootDiskLayout::parse(layout_str)
            .map_err(|e| anyhow::anyhow!("layout parse error: {e}"))?;

        println!("Boot-from-iSCSI: {}:{} target={}", portal, port, iqn);
        println!("Partition layout:");
        for part in &layout.partitions {
            let size_str = if part.size == 0 { "rest".to_string() } else {
                crate::mgmt::config::human_size(part.size)
            };
            println!("  {} ({}) — {} at {}", part.name, part.fs_type, size_str, part.mount_point);
        }

        let mgr = IscsiBootManager::new();
        let result = mgr.provision(portal, port, iqn, layout, format).await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        println!(
            "\nBoot disk {} slab {}",
            if result.opened { "opened, its volumes kept, on" } else { "provisioned on a new" },
            result.slab_id
        );
        println!("Backing: iSCSI {}:{}/{}", portal, port, iqn);
        println!("\nPartitions:");
        for part in &result.partitions {
            println!(
                "  {:6} {:>10}  {}  {} (vol={})",
                part.name,
                crate::mgmt::config::human_size(part.size),
                part.fs_type,
                part.mount_point,
                part.volume_id,
            );
        }

        // Export partitions via ublk if requested (Linux only)
        #[cfg(target_os = "linux")]
        if ublk {
            use crate::drive::ublk::UblkServer;

            println!("\nStarting ublk export for {} partitions...", result.partitions.len());
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let mut ublk_threads = Vec::new();

            for (i, part) in result.partitions.iter().enumerate() {
                let server = UblkServer::new(part.handle.clone() as Arc<dyn BlockDevice>)
                    .with_dev_id(i as u32);
                let rx = shutdown_rx.clone();
                let name = part.name.clone();
                // UblkServer::run() holds raw pointers (not Send), so run on a
                // dedicated OS thread with its own tokio runtime.
                let thread = std::thread::Builder::new()
                    .name(format!("ublk-boot-{i}"))
                    .spawn(move || {
                        let rt = tokio::runtime::Runtime::new()
                            .expect("failed to create ublk tokio runtime");
                        rt.block_on(async move {
                            match server.run(rx).await {
                                Ok(()) => tracing::info!("ublk#{i} ({name}) stopped"),
                                Err(e) => tracing::error!("ublk#{i} ({name}) error: {e}"),
                            }
                        });
                    })
                    .expect("failed to spawn ublk thread");
                ublk_threads.push(thread);
                println!("  /dev/ublkb{i} ← {} ({}, {})", part.name,
                    crate::mgmt::config::human_size(part.size), part.fs_type);
            }

            println!("\nublk devices ready. Press Ctrl+C to stop.");
            StopSignal::new()?.wait().await?;
            println!("Shutting down...");

            // Signal all ublk servers to stop, and wait — bounded (#105).
            let _ = shutdown_tx.send(true);
            let stuck = join_ublk_threads(ublk_threads, std::time::Duration::from_secs(10));
            if stuck > 0 {
                eprintln!("WARNING: {stuck} ublk export(s) did not finish their teardown");
            }
        }

        #[cfg(not(target_os = "linux"))]
        if ublk {
            eprintln!("Error: --ublk requires Linux 6.0+ with ublk_drv module loaded");
            std::process::exit(1);
        }

        if !ublk {
            println!("\nVolumes ready for ublk export.");
            println!("On Linux, each volume can be exported as /dev/ublkbN:");
            for (i, part) in result.partitions.iter().enumerate() {
                println!("  /dev/ublkb{i} ← {} ({}, {})", part.name,
                    crate::mgmt::config::human_size(part.size), part.fs_type);
            }

            // Keep running until Ctrl+C
            println!("\nPress Ctrl+C to stop");
            StopSignal::new()?.wait().await?;
            println!("Shutting down...");
        }

        // The volumes' records, written before the target is let go (#162):
        // the next run opens them.
        for p in &result.partitions {
            let _ = p.handle.flush().await;
        }
        if let Err(e) = result.manager.persist_checked().await {
            eprintln!("WARNING: the boot disk's volume records were not written: {e}");
        }
        // Disconnect iSCSI
        if let Some(dev) = &result.iscsi_device {
            if let Err(e) = dev.disconnect().await {
                tracing::warn!("iSCSI disconnect: {e}");
            }
        }

        Ok(())
    }

    /// boot.toml handoff dropped into the initramfs by `BootManager::initramfs_config`.
    #[derive(serde::Deserialize)]
    struct BootToml {
        boot: BootTomlSection,
    }

    #[derive(serde::Deserialize)]
    struct BootTomlSection {
        volume: String,
        #[serde(default)]
        #[allow(dead_code)]
        server: Option<String>,
    }

    /// Resolve a volume selector (UUID or name) against restored metadata.
    /// The volume the engine keeps its own state in.
    ///
    /// A well-known name rather than a flag: every node that has one wants it used,
    /// and a node that has not got one carries on without. Never exported and never
    /// mounted — the engine reads it in-process with the ext4 library.
    const STATE_VOLUME: &str = "stormblock-state";

    async fn resolve_boot_volume(
        mgr: &VolumeManager,
        selector: &str,
    ) -> anyhow::Result<crate::volume::VolumeId> {
        use crate::volume::VolumeId;
        if let Ok(u) = uuid::Uuid::parse_str(selector) {
            let id = VolumeId(u);
            if mgr.get_volume(&id).is_some() {
                return Ok(id);
            }
        }
        for (id, name, _, _) in mgr.list_volumes().await {
            if name == selector {
                return Ok(id);
            }
        }
        anyhow::bail!(
            "volume '{selector}' not found in slab metadata (have: {})",
            mgr.list_volumes()
                .await
                .iter()
                .map(|(id, name, _, _)| format!("{name}={}", id.0))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    /// Open the slabs, find the volume metadata, and restore what it describes.
    ///
    /// Shared by every path that attaches to an existing node's storage —
    /// `boot-local` at boot and `adopt-ublk` at handover — because they need
    /// exactly the same three things and disagreeing about any of them would mean
    /// the two halves of a handover had different ideas of what the node holds.
    ///
    /// Whether `path` carries a data slab, and what names it.
    ///
    /// Asked of the *device*, never of the path: the answer has to hold when an
    /// operator hands over `/dev/sda` and the data slab is `/dev/sda6`, and when
    /// they hand over `/dev/sda6` itself. Two independent records say so — the
    /// GPT type GUID of the partition, which can be read without opening
    /// anything, and the role byte in the slab's own header, which is what a
    /// whole-drive slab with no partition table has instead (#88).
    ///
    /// `Ok(None)` means nothing on the device claims to be one. A device that
    /// cannot be read at all is not an error here: the caller is about to open it
    /// properly and will fail there with a better message.
    async fn data_slab_on(path: &str) -> anyhow::Result<Option<String>> {
        use crate::drive::partition::PartitionDevice;

        if !std::path::Path::new(path).exists() {
            return Ok(None);
        }
        let dev: Arc<dyn BlockDevice> =
            match inspect_storage(path).await {
                Ok(d) => d,
                Err(_) => return Ok(None),
            };

        // The device itself, when it is a bare slab rather than a partitioned
        // drive.
        if let Ok(slab) = Slab::open(dev.clone()).await {
            if slab.is_data() {
                return Ok(Some(format!("{path} is itself a data slab ({})", slab.slab_id().0)));
            }
            return Ok(None);
        }

        let Ok(gpt) = crate::pallet::gpt::Gpt::read(&dev).await else {
            return Ok(None);
        };
        let lba = gpt.block_size as u64;
        for (i, e) in gpt.entries.iter().enumerate() {
            if e.first_lba == 0 || e.last_lba < e.first_lba {
                continue;
            }
            let label = if e.name.is_empty() {
                format!("partition {}", i + 1)
            } else {
                format!("partition {} ({})", i + 1, e.name)
            };
            if e.type_guid == crate::image::type_guid::SLAB_DATA {
                // Typed as one, and holding one: a partition laid and never
                // filled, or zeroed, holds no identity to protect (#346).
                match crate::image::local::slab_magic_at(&dev, e.first_lba * gpt.block_size as u64).await {
                    Ok(false) => continue,
                    Ok(true) => return Ok(Some(format!("{path} {label} is typed as a stormblock data slab"))),
                    Err(err) => {
                        return Ok(Some(format!(
                            "{path} {label} is typed as a stormblock data slab and cannot be read ({err})"
                        )))
                    }
                }
            }
            // A slab whose GPT entry predates the data type still knows what it
            // is: the header carries the role too, and the two are written
            // together.
            let start = e.first_lba * lba;
            let len = (e.last_lba + 1 - e.first_lba) * lba;
            let Ok(part) = PartitionDevice::new(dev.clone(), start, len) else { continue };
            if let Ok(slab) = Slab::open(Arc::new(part)).await {
                if slab.is_data() {
                    return Ok(Some(format!("{path} {label} holds a data slab")));
                }
            }
        }
        Ok(None)
    }

    /// A slab named as a fabric URI (`nvme-tcp://…`) rather than a local path.
    /// stormblock opens one wherever it opens a device path — attaching instead of
    /// statting — so a remote root is an ordinary slab.
    /// Real storage by path, for writing (#140): a block device is opened
    /// `O_DIRECT` as the drive it is and a fabric URI is attached — never a
    /// `FileDevice`. A regular file stays one, and may be created: that is an
    /// image being made, or a test's scratch disk.
    async fn open_storage(path: &str) -> anyhow::Result<Arc<dyn BlockDevice>> {
        if is_fabric_uri(path) || crate::drive::is_block_device(path) {
            return Ok(crate::drive::open_path(path, false).await?);
        }
        Ok(Arc::new(crate::drive::filedev::FileDevice::open(path).await?))
    }

    /// `stormblock ext4-repair` (#532): what it says goes on the console, a line
    /// each; the exit status is the command's.
    async fn ext4_repair(device: &str) -> i32 {
        use std::os::unix::fs::OpenOptionsExt;
        // Held for the whole run: on a block device O_EXCL fails while a mount
        // (or anything else exclusive) holds it, and a repair under a mounted
        // filesystem would destroy it. An image file does not take O_EXCL so.
        let _hold = if crate::drive::is_block_device(device) {
            match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_EXCL).open(device) {
                Ok(f) => Some(f),
                Err(e) => {
                    println!("{device}: in use or cannot be opened ({e}); not repaired");
                    return 2;
                }
            }
        } else {
            None
        };
        let dev = match open_existing_storage(device).await {
            Ok(d) => d,
            Err(e) => {
                println!("{device}: cannot open ({e}); not repaired");
                return 2;
            }
        };
        if let Err(e) = crate::fs::ext4::read_layout(&dev).await {
            println!("{device}: not an ext4 filesystem ({e}); not repaired");
            return 2;
        }
        let done = match crate::fs::ext4::repair_refused(&dev).await {
            Ok(d) => d,
            Err(e) => {
                println!("{device}: could not be repaired: {e}");
                return 1;
            }
        };
        if !done.orphan.rewritten.is_empty() {
            let (first, n) = (done.orphan.rewritten[0], done.orphan.rewritten.len());
            println!(
                "FINDING: {device}: {n} of the {} orphan file block(s) were not what a mount reads \
                 (the first: block {first}, at {}; {} all zeros); rewritten empty (#532)",
                done.orphan.blocks,
                done.orphan.first_physical.unwrap_or(0),
                done.orphan.zeroed
            );
        }
        for f in done.fixed.iter().take(20) {
            println!("{device}: fixed: {f}");
        }
        if done.fixed.len() > 20 {
            println!("{device}: and {} more fixed", done.fixed.len() - 20);
        }
        if done.left.is_empty() {
            println!("{device}: repaired");
            return 0;
        }
        for l in done.left.iter().take(20) {
            println!("{device}: still wrong: {l}");
        }
        println!("{device}: {} problem(s) left; not repaired", done.left.len());
        1
    }

    /// Existing storage by path, to write to, never created: a block device or
    /// fabric URI as [`open_storage`], a file only when it is there.
    async fn open_existing_storage(path: &str) -> anyhow::Result<Arc<dyn BlockDevice>> {
        if !is_fabric_uri(path) && !std::path::Path::new(path).exists() {
            anyhow::bail!("no such file or device");
        }
        open_storage(path).await
    }

    /// Storage by path, for looking at (#140): read-only, never created.
    async fn inspect_storage(path: &str) -> anyhow::Result<Arc<dyn BlockDevice>> {
        Ok(crate::drive::open_path(path, true).await?)
    }

    fn is_fabric_uri(path: &str) -> bool {
        path.contains("://")
    }

    /// An `nvme-tcp://` namespace, attached with the engine's own initiator here.
    /// Every other `scheme://` path (`iscsi://`, `emulated://`) is opened as a
    /// drive by `drive::open_path`.
    fn is_nvme_tcp_uri(path: &str) -> bool {
        path.starts_with("nvme-tcp://")
    }

    /// Make `disk` boot on its own from the image at `sources` (#123): the ESP
    /// and the boot pallets, into the boot area of the node layout. Read-only on
    /// every source.
    /// Answers whether the disk now boots on its own.
    /// `image storage-lay` (#573): every drive opened, the regions sized by the
/// smallest, and every drive laid at once; then the kernel told of the new
/// tables, so stormraid finds the data regions.
async fn run_storage_lay(system_bytes: u64, legs: &[String], drives: &[String]) -> anyhow::Result<()> {
    use crate::image::storage::sh_quote;
    let o = storage_lay(system_bytes, legs, drives).await?;
    println!("STORAGE_LAID={}", sh_quote(&o.laid.join(" ")));
    println!(
        "STORAGE_LAY_FAILED={}",
        sh_quote(&o.failed.iter().map(|(d, _)| d.as_str()).collect::<Vec<_>>().join(" "))
    );
    println!(
        "STORAGE_LAY_WHY={}",
        sh_quote(&o.failed.iter().map(|(_, w)| w.as_str()).collect::<Vec<_>>().join("; "))
    );
    println!("STORAGE_MEMBERS={}", sh_quote(&o.members.join(" ")));
    println!("STORAGE_REGION={}", o.regions.member_bytes);
    println!("STORAGE_SYSTEM_REGION={}", o.regions.system_bytes);
    println!("STORAGE_BOOT_AREA={}", o.regions.boot_bytes);
    Ok(())
}

/// What [`storage_lay`] laid (#573; #623: the running node lays as /init does).
#[derive(Debug, Clone)]
pub struct LayOutcome {
    /// The drives laid, in the order given.
    pub laid: Vec<String>,
    /// The drives that could not be laid, each with why (#625).
    pub failed: Vec<(String, String)>,
    /// Each laid drive's data-region partition: the set's members.
    pub members: Vec<String>,
    pub regions: crate::image::local::StorageRegions,
}

/// Lay every drive at once (#573): regions sized by the smallest, a system
/// leg on each of `legs`; the kernel told of each new table. An error only
/// when no drive could be laid; a drive that fails is in `failed`.
pub async fn storage_lay(system_bytes: u64, legs: &[String], drives: &[String]) -> anyhow::Result<LayOutcome> {
    use crate::image::local;
    if let Some(l) = legs.iter().find(|l| !drives.contains(l)) {
        anyhow::bail!("{l} is a leg but not one of the drives laid");
    }
    let mut devs = Vec::new();
    for d in drives {
        let dev = crate::drive::open_path(d, false)
            .await
            .map_err(|e| anyhow::anyhow!("cannot open {d}: {e}"))?;
        devs.push(dev);
    }
    // Each drive's SAS address, read now while sysfs has it (#625: forge1's
    // X378 left the SAS link on its first write, and the kernel removed its
    // device; the card and the kernel's lines still know it by address).
    let sas_of: Vec<Option<u64>> = drives.iter().map(|d| drive_sas_address(d)).collect();
    // Each drive's link counters before the lay (#642), so a failure says
    // what moved on the link meanwhile.
    let link_before: Vec<Option<Vec<crate::drive::scsi::PhyLink>>> = {
        let s = sas_of.clone();
        tokio::task::spawn_blocking(move || s.iter().map(|a| a.and_then(link_sample)).collect()).await.unwrap_or_default()
    };
    // A drive whose firmware programs its link below what its hardware can
    // (#646: forge1 bay 3's EMC HITACHI, 6 of 12 Gbit) is said before the lay.
    {
        let s = sas_of.clone();
        let below: Vec<Option<String>> = tokio::task::spawn_blocking(move || {
            s.iter().map(|a| a.and_then(link_rates).and_then(|r| crate::drive::scsi::programmed_below(&r))).collect()
        })
        .await
        .unwrap_or_default();
        for (d, b) in drives.iter().zip(below) {
            if let Some(b) = b {
                eprintln!("Storage: {d}: link: {b}: storage.drives[].linkRate raises it (#646)");
            }
        }
    }
    let smallest = devs.iter().map(|d| d.capacity_bytes()).min().unwrap_or(0);
    let regions = local::storage_regions(smallest, system_bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
    let t = std::time::Instant::now();
    let laid = futures_util::future::join_all(devs.into_iter().zip(drives).map(|(dev, d)| {
        let leg = legs.contains(d);
        async move {
            local::lay_storage_drive(dev, regions, leg, crate::drive::slab::DEFAULT_SLOT_SIZE, StorageTier::Hot)
                .await
                .map_err(|e| anyhow::anyhow!("laying {d}: {e}"))
        }
    }))
    .await;
    let mut members = Vec::new();
    let mut done = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    for (((r, d), sas), lb) in laid.into_iter().zip(drives).zip(sas_of).zip(link_before.into_iter().chain(std::iter::repeat(None))) {
        // A drive that fails is explained and left out (#625): the others
        // stay laid, and /init decides by `storage.on_drive_failure`.
        let r = match r {
            Ok(r) => r,
            Err(e) => {
                let why = explain_lay_failure(d, &e.to_string(), sas, lb).await;
                failed.push((d.clone(), why));
                continue;
            }
        };
        eprintln!(
            "Storage: {d} laid in {} ms — {}, data region partition {} ({} bytes)",
            t.elapsed().as_millis(),
            if r.system.is_some() { "a system leg" } else { "no system leg" },
            r.member_partition,
            r.member_bytes
        );
        if let Err(e) = local::reread_partitions(d) {
            eprintln!("Storage: {d}: the kernel did not re-read its table ({e})");
        }
        members.push(local::partition_path(d, r.member_partition));
        done.push(d.clone());
    }
    if done.is_empty() {
        anyhow::bail!(
            "no drive could be laid: {}",
            failed.iter().map(|(_, w)| w.as_str()).collect::<Vec<_>>().join("; ")
        );
    }
    Ok(LayOutcome { laid: done, failed, members, regions })
}

/// A drive whose lay failed, explained (#625): the drive's own answers
/// (its sense, write protect, PI, a write at LBA 0 with no PI sent, its
/// error counters) and the kernel's lines about it, as one block on stderr
/// (the console, through /init). Answers the error with what it means, in
/// one line, for the FATAL or the warning.
async fn explain_lay_failure(dev: &str, err: &str, sas: Option<u64>, link_before: Option<Vec<crate::drive::scsi::PhyLink>>) -> String {
    eprintln!("Storage: {dev}: NOT LAID: {err}");
    let path = dev.to_string();
    let block = tokio::task::spawn_blocking(move || {
        let mut b = lay_failure_block(&path, sas);
        // What moved on the link during the lay (#642): the first thing to
        // read, before any guess at the PI path.
        if let (Some(a), Some(before)) = (sas, link_before) {
            match link_sample(a) {
                Some(after) => {
                    let moved = crate::drive::scsi::link_moved(&before, &after);
                    let lines: Vec<String> = if moved.is_empty() {
                        vec!["link (the drive's side): nothing moved during the lay".into()]
                    } else {
                        moved.into_iter().map(|l| format!("link (the drive's side): {l} during the lay")).collect()
                    };
                    let at = usize::from(b.first().is_some_and(|(_, h)| *h));
                    for (i, l) in lines.into_iter().enumerate() {
                        b.insert(at + i, (l, false));
                    }
                }
                None => b.insert(0, ("link: the drive no longer answers LOG SENSE 0x18 (it left the link?)".into(), false)),
            }
        }
        b
    }).await.unwrap_or_default();
    // The first hint is the one: a drive that is gone says so before what
    // the card's path then made of it.
    let mut hint = None;
    for (l, h) in block {
        eprintln!("Storage: {dev}:   {l}");
        if h && hint.is_none() {
            hint = Some(l.trim_start_matches("so: ").to_string());
        }
    }
    match hint {
        Some(h) => format!("{err} ({h})"),
        None => err.to_string(),
    }
}

/// A drive's own link counters (log page 0x18), through sg or the card (#642).
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn link_sample(sas: u64) -> Option<Vec<crate::drive::scsi::PhyLink>> {
    crate::drive::mpt::with_drive(std::path::Path::new("/dev"), std::path::Path::new("/sys"), sas, crate::drive::scsi::sas_phys)
        .ok()
        .and_then(|r| r.ok())
        .filter(|v| !v.is_empty())
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
fn link_sample(_sas: u64) -> Option<Vec<crate::drive::scsi::PhyLink>> {
    None
}

/// A drive's own phys' rates (mode page 0x19/1), through sg or the card (#646).
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn link_rates(sas: u64) -> Option<Vec<crate::drive::scsi::PhyRates>> {
    crate::drive::mpt::with_drive(std::path::Path::new("/dev"), std::path::Path::new("/sys"), sas, crate::drive::scsi::phy_rates)
        .ok()
        .and_then(|r| r.ok())
        .filter(|v| !v.is_empty())
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
fn link_rates(_sas: u64) -> Option<Vec<crate::drive::scsi::PhyRates>> {
    None
}

/// A disk's SAS address from sysfs (`/sys/block/sdb/device/sas_address`),
/// when it is on a SAS transport.
fn drive_sas_address(dev: &str) -> Option<u64> {
    let name = dev.rsplit('/').next()?;
    let s = std::fs::read_to_string(format!("/sys/block/{name}/device/sas_address")).ok()?;
    crate::drive::mpt::parse_addr(s.trim())
}

/// Whether the kernel still has the disk (#625: a drive that left the SAS
/// link is removed, `/dev/sda` and `/sys/block/sda` gone).
fn drive_gone(dev: &str, sys_block: &std::path::Path) -> bool {
    let name = dev.rsplit('/').next().unwrap_or(dev);
    !sys_block.join(name).exists()
}

/// The lines of [`explain_lay_failure`]'s block, each with whether it is
/// the hint.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn lay_failure_block(dev: &str, sas: Option<u64>) -> Vec<(String, bool)> {
    use crate::drive::{mpt, scsi};
    use std::path::Path;
    let mut v = Vec::new();
    let gone = drive_gone(dev, Path::new("/sys/block"));
    if gone {
        v.push((format!(
            "so: the drive left the SAS link on the write: the kernel removed {dev}{}",
            sas.map(|a| format!(" (SAS 0x{a:016x})")).unwrap_or_default()
        ), true));
    }
    if let Some(a) = sas {
        let want = format!("0x{a:016x}");
        let (cards, _) = mpt::cards(Path::new("/dev"), Path::new("/sys"), false);
        match cards.iter().flat_map(|c| c.rows_json()).find(|r| r["sas_address"] == want.as_str()) {
            Some(r) => v.push((format!(
                "the card: {want} slot {}, link {}, {}, {}, Linux device {}",
                r["slot"], r["link"].as_str().unwrap_or("none"), r["state"].as_str().unwrap_or("?"),
                if r["present"] == true { "present" } else { "not present" },
                r["block"].as_str().unwrap_or("none")
            ), false)),
            None if !cards.is_empty() => v.push((format!("the card does not list {want} now: the drive is off the link"), false)),
            None => {}
        }
    }
    // Through its sg node, else the card by its address (a drive the
    // kernel removed still answers the card when it is back on the link).
    let asked = match sas {
        Some(a) => mpt::with_drive(Path::new("/dev"), Path::new("/sys"), a, |t| (scsi::write_probe(t, 4096), scsi::details(t))),
        None => scsi::Sg::open(Path::new(dev)).map(|t| (scsi::write_probe(&t, 4096), scsi::details(&t))).map_err(|e| e.to_string()),
    };
    match asked {
        Ok((p, d)) => {
            for l in p.lines() {
                let h = l.starts_with("so: ");
                v.push((l, h));
            }
            let n = |x: Option<u64>| x.map(|x| x.to_string()).unwrap_or_else(|| "-".into());
            v.push((
                format!(
                    "{} {} {} serial {}: write uncorrected {}, read uncorrected {}, non-medium {}, grown defects {}, SMART {}{}",
                    d.vendor.as_deref().unwrap_or("?"),
                    d.product.as_deref().unwrap_or("?"),
                    d.revision.as_deref().unwrap_or("?"),
                    d.serial.as_deref().unwrap_or("?"),
                    n(d.write_uncorrected),
                    n(d.read_uncorrected),
                    n(d.non_medium_errors),
                    n(d.grown_defects.map(u64::from)),
                    d.smart_asc_ascq.as_deref().unwrap_or("-"),
                    if d.smart_trip == Some(true) { " (TRIPPED)" } else { "" }
                ),
                false,
            ));
        }
        Err(e) => v.push((format!("nothing can be sent to it ({e}): no sense read"), false)),
    }
    let name = dev.rsplit('/').next().unwrap_or(dev);
    // By name, and by SAS address: the kernel's link lines (`removing
    // handle(0x000b), sas_addr(0x5000cca26a819e69)`) never name the disk.
    let extra: Vec<String> = sas.map(|a| vec![format!("{a:016x}")]).unwrap_or_default();
    let k = scsi::kernel_lines(name, &extra, 12);
    if k.is_empty() {
        v.push(("the kernel said nothing of it in /dev/kmsg".into(), false));
    }
    for l in k {
        v.push((format!("kernel: {l}"), false));
    }
    v
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
fn lay_failure_block(_dev: &str, _sas: Option<u64>) -> Vec<(String, bool)> {
    vec![("no SCSI pass-through on this OS".into(), false)]
}

async fn run_local_boot(disk: &str, sources: &[String]) -> anyhow::Result<bool> {
        use crate::image::local_boot::{lay_local_boot, EspOutcome};

        let mut opened: Vec<(String, Arc<dyn BlockDevice>)> = Vec::new();
        for path in sources.iter().filter(|p| p.as_str() != disk) {
            let dev: Arc<dyn BlockDevice> = if is_nvme_tcp_uri(path) {
                let spec = crate::drive::nvmeof_dev::NvmeTcpSpec::parse(path)
                    .ok_or_else(|| anyhow::anyhow!("malformed nvme-tcp URI: {path}"))?;
                Arc::new(crate::drive::nvmeof_dev::NvmeofDevice::connect(&spec).await?)
            } else {
                inspect_storage(path).await?
            };
            opened.push((path.clone(), dev));
        }
        let dest: Arc<dyn BlockDevice> =
            open_storage(disk).await?;
        let r = lay_local_boot(disk, dest, opened)
            .await
            .map_err(|e| anyhow::anyhow!("local boot on {disk}: {e}"))?;

        match &r.esp {
            EspOutcome::NoSource => println!("Local boot: {disk}: no ESP on the image — nothing to start the kernel with"),
            EspOutcome::Unchanged => println!("Local boot: {disk}: ESP already current"),
            EspOutcome::Copied { bytes } => println!("Local boot: {disk}: ESP copied ({bytes} bytes)"),
            EspOutcome::Rebuilt { from_sector, to_sector, files } => println!(
                "Local boot: {disk}: ESP rebuilt at {to_sector}-byte sectors from {from_sector} ({files} file(s))"
            ),
        }
        for c in &r.copied {
            println!("Local boot: {disk}: boot pallet {c} copied and verified");
        }
        if r.already > 0 {
            println!("Local boot: {disk}: {} boot pallet(s) already present", r.already);
        }
        for g in &r.removed {
            println!("Local boot: {disk}: removed {g}");
        }
        for f in &r.failed {
            println!("Local boot: {disk}: not copied — {f}");
        }
        for (i, (name, version, pri)) in r.ladder.iter().enumerate() {
            let state = match r.states.get(i) {
                Some((_, true)) => "proven".to_string(),
                Some((tries, false)) => format!("tries {tries}"),
                None => String::new(),
            };
            println!("Local boot: {disk}: ladder {name} v{version} priority {pri} {state}");
        }
        if r.bootable() {
            println!("Local boot: {disk} boots on its own");
        } else {
            println!("Local boot: {disk} does not boot on its own yet");
        }
        Ok(r.bootable())
    }

    async fn open_slabs_and_restore(
        slab_paths: &[String],
        meta: Option<&str>,
    ) -> anyhow::Result<VolumeManager> {
        Ok(open_slabs_resuming(slab_paths, meta, false).await?.0)
    }

    /// A file out of a volume's filesystem on `slabs`, read-only (#262). The
    /// error carries `slab cat`'s exit code: 1 for the file, 2 for the volume.
    async fn volume_file_on_slabs(slabs: &[String], volume: &str, path: &str) -> Result<Vec<u8>, (i32, String)> {
        // A disk whose flow-over was cut short holds only part of its volumes
        // (#427): the rest is on the clone the boot resumes from, which /init
        // names in STORMBLOCK_RESUME_SOURCE. Opened the way boot-local opens
        // it, the clone attached for its data; never a claim of its own.
        let resume = std::env::var("STORMBLOCK_RESUME_SOURCE").is_ok_and(|v| !v.trim().is_empty());
        let mgr = if resume {
            open_slabs_resuming(slabs, None, true).await.map(|(m, _)| m)
        } else {
            open_slabs_and_restore(slabs, None).await
        }
        .map_err(|e| (2, format!("cannot read the slabs: {e}")))?;
        let id = mgr
            .find_volume(volume)
            .await
            .ok_or_else(|| (2, format!("no volume {volume} on these slabs")))?;
        let dev = mgr.get_volume(&id).ok_or_else(|| (2, format!("volume {volume} has no handle")))?;
        crate::fs::files::read_file(&dev, path).await.map_err(|e| (1, format!("{volume}: {e}")))
    }

    /// `slab salvage` (#775): read-only, see [`SlabAction::Salvage`].
    async fn slab_salvage(device: &str, superblock: Option<char>, volume: Option<&str>, out: Option<&str>) -> anyhow::Result<()> {
        let dev = inspect_storage(device).await?;
        let slabs: Vec<Slab> = match Slab::open(dev.clone()).await {
            Ok(s) => vec![s],
            Err(e) => {
                let found = crate::drive::discover::slabs_in_partitions(&dev).await;
                if found.is_empty() {
                    anyhow::bail!("not a slab ({e})");
                }
                found.into_iter().map(|f| f.slab).collect()
            }
        };
        let want = superblock.map(|c| c.to_ascii_uppercase());
        if want.is_some_and(|c| c != 'A' && c != 'B') {
            anyhow::bail!("--superblock is A or B");
        }
        let mut copied = false;
        for slab in &slabs {
            let role = if slab.is_data() { "data" } else { "system" };
            let read = match crate::volume::metav2::salvage_slab(slab).await {
                Ok(r) => r,
                Err(e) => {
                    println!("{device}: slab {} ({role}): {e}", slab.slab_id());
                    continue;
                }
            };
            if read.is_empty() {
                println!("{device}: slab {} ({role}): no superblock of its records checks", slab.slab_id());
                continue;
            }
            for r in &read {
                let strict = match &r.strict {
                    Ok(()) => "its tree reads".to_string(),
                    Err(e) => format!("an engine refuses its tree: {e}"),
                };
                println!(
                    "{device}: slab {} ({role}), superblock {} generation {}{}: {strict}",
                    slab.slab_id(),
                    r.which,
                    r.generation,
                    if r.newest { " (the newest)" } else { "" }
                );
                for n in &r.notes {
                    println!("  {n}");
                }
                match &r.doc {
                    Ok(doc) => {
                        let mut vols: Vec<_> = doc.volumes.iter().collect();
                        vols.sort_by(|a, b| a.name.cmp(&b.name));
                        println!("  {} volume(s):", vols.len());
                        for v in vols {
                            println!(
                                "    {} ({}, {} extent(s){}) {}",
                                v.name,
                                crate::mgmt::config::human_size(v.virtual_size),
                                v.extents.len(),
                                if v.sealed { ", sealed" } else { "" },
                                v.id
                            );
                        }
                    }
                    Err(e) => println!("  no document: {e}"),
                }
            }
            let (Some(volume), Some(out)) = (volume, out) else { continue };
            // The superblock asked, else the newest whose tree an engine
            // reads, else the newest that gives a document past its faults.
            // The newest is not always the fullest: a superblock written over
            // a torn tree can name a log start past records only its
            // predecessor replays (the test's: the volume's header, none of
            // its extents). Each superblock's count of extents is said above.
            let mut order: Vec<&crate::volume::metav2::Salvaged> = read.iter().collect();
            order.sort_by_key(|r| (r.strict.is_err(), std::cmp::Reverse(r.generation)));
            let Some((which, doc)) = order
                .into_iter()
                .filter(|r| want.is_none_or(|w| w == r.which))
                .find_map(|r| r.doc.as_ref().ok().map(|d| (r.which, d)))
            else {
                continue;
            };
            let Some(rec) = doc.volumes.iter().find(|v| v.name == volume || v.id.to_string() == volume) else {
                continue;
            };
            let extent_size = if rec.extent_size != 0 { rec.extent_size } else { doc.extent_size };
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(out)
                .map_err(|e| anyhow::anyhow!("{out}: {e} (a new file only)"))?;
            let (mapped, missing) = salvage_copy(&slabs, rec, extent_size, &mut f).await?;
            println!(
                "{volume} ({}) from superblock {which}: {} byte(s) to {out}, {mapped} extent(s) copied{}",
                rec.id,
                rec.virtual_size,
                if missing.is_empty() {
                    String::new()
                } else {
                    format!(", {} extent(s) on slabs not here, left zero: {}", missing.len(), missing.join(", "))
                }
            );
            copied = true;
            break;
        }
        if let (Some(volume), Some(_), false) = (volume, out, copied) {
            anyhow::bail!("no superblock's records here name a volume {volume}");
        }
        Ok(())
    }

    /// A volume's bytes, extent by extent from the first of its legs on these
    /// slabs; unmapped ranges zero (#775). Reads only.
    async fn salvage_copy(
        slabs: &[Slab],
        rec: &crate::volume::metadata::VolumeRecord,
        extent_size: u64,
        f: &mut std::fs::File,
    ) -> anyhow::Result<(usize, Vec<String>)> {
        use std::io::Write;
        anyhow::ensure!(extent_size > 0, "the records give no extent size");
        anyhow::ensure!(
            rec.parity.is_empty(),
            "{} keeps parity stripes: salvage copies mirrored and single-copy volumes only",
            rec.name
        );
        const CHUNK: u64 = 1 << 20;
        let mut buf = vec![0u8; CHUNK.min(extent_size) as usize];
        let zero = vec![0u8; buf.len()];
        let (mut mapped, mut missing) = (0usize, Vec::new());
        let extents = rec.virtual_size.div_ceil(extent_size);
        for vext in 0..extents {
            let len = extent_size.min(rec.virtual_size - vext * extent_size);
            let leg = rec.extents.get(&vext).and_then(|loc| {
                loc.legs().find_map(|g| slabs.iter().find(|s| s.slab_id() == g.slab_id).map(|s| (s, g.slot_idx)))
            });
            if rec.extents.contains_key(&vext) && leg.is_none() {
                missing.push(format!("{vext}"));
            }
            let mut done = 0u64;
            while done < len {
                let n = CHUNK.min(len - done) as usize;
                match leg {
                    Some((slab, slot)) => {
                        slab.read_slot(slot, done, &mut buf[..n])
                            .await
                            .map_err(|e| anyhow::anyhow!("extent {vext} (slot {slot}): {e}"))?;
                        f.write_all(&buf[..n])?;
                    }
                    None => f.write_all(&zero[..n])?,
                }
                done += n as u64;
            }
            if leg.is_some() {
                mapped += 1;
            }
        }
        f.sync_all()?;
        Ok((mapped, missing))
    }

    /// What `open_slabs_resuming` had to fetch from the appliance (#171).
    struct Resumed {
        /// The clone's attach URI, as the successor must open it.
        uri: String,
        /// The local slabs the flow-over resumes into.
        system_slab: Option<crate::drive::slab::SlabId>,
        data_slab: Option<crate::drive::slab::SlabId>,
    }

    /// The vendor GUID of stormbootx's volatile variables (#249).
    const STORMBOOT_GUID: &str = "ab361f54-0166-44a4-a088-1ac22e98ab76";

    /// This machine's name to the appliance, by the initramfs's rules (#249):
    /// `STORMBLOCK_BOOT_TAG` (what `/init` resolved and exported), else the name
    /// stormbootx claimed on (`StormBootTag`, a volatile EFI variable), else the
    /// SMBIOS serial (a Dell's service tag), else the SMBIOS UUID. The SMBIOS
    /// values are a guess: a MicroCloud's blades share one serial, and a resume
    /// that claimed by it got another machine's image (#259).
    fn machine_tag() -> Option<String> {
        let efivars = std::env::var("STORM_EFIVARS").unwrap_or_else(|_| "/sys/firmware/efi/efivars".into());
        let dmi = std::env::var("STORM_DMI").unwrap_or_else(|_| "/sys/class/dmi/id".into());
        let read = |f: String| std::fs::read_to_string(f).ok();
        machine_tag_from(
            std::env::var("STORMBLOCK_BOOT_TAG").ok(),
            std::fs::read(format!("{efivars}/StormBootTag-{STORMBOOT_GUID}")).ok(),
            read(format!("{dmi}/product_serial")),
            read(format!("{dmi}/product_uuid")),
        )
    }

    fn machine_tag_from(
        env: Option<String>,
        efivar: Option<Vec<u8>>,
        serial: Option<String>,
        uuid: Option<String>,
    ) -> Option<String> {
        if let Some(t) = env.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
            return Some(t);
        }
        // 4 attribute bytes, then the value: ASCII, no NUL (stormbootx#76). A
        // value outside the name alphabet is not one stormbootx would set — the
        // same check `/init` makes.
        if let Some(raw) = efivar.filter(|r| r.len() > 4) {
            let v: String = String::from_utf8_lossy(&raw[4..])
                .chars()
                .filter(|c| !matches!(c, '\0' | '\n' | '\r' | ' '))
                .collect();
            if !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c)) {
                return Some(v);
            }
        }
        let clean = |s: Option<String>| s.map(|s| s.trim().replace(' ', ""));
        if let Some(serial) = clean(serial) {
            let placeholder = matches!(serial.as_str(), "" | "NotSpecified" | "None" | "Unknown" | "ToBeFilledByO.E.M.")
                || serial.starts_with("Default");
            if !placeholder {
                return Some(serial);
            }
        }
        clean(uuid).filter(|u| !u.is_empty())
    }

    /// Extents the records place only on slabs not in `have`: no leg left to
    /// read them from (#259). Volumes with parity groups are left out — a lost
    /// data leg there is reconstructed, and a missing drive is their ordinary
    /// degraded state. Returns (volume name, extents) per volume affected.
    fn stranded_extents(
        docs: &[Option<crate::volume::metadata::VolumeMetadata>],
        have: &std::collections::HashSet<crate::drive::slab::SlabId>,
    ) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        for d in docs.iter().flatten() {
            for v in &d.volumes {
                if !v.parity.is_empty() {
                    continue;
                }
                let n = v
                    .extents
                    .values()
                    .filter(|loc| !loc.legs().any(|l| have.contains(&l.slab_id)))
                    .count();
                if n > 0 {
                    out.push((v.name.clone(), n));
                }
            }
        }
        out
    }

    /// Per volume, how many of its extents have a leg on one of `slabs`
    /// (#700): what a missing slab costs, said by name.
    fn volumes_with_extents_on(
        docs: &[Option<crate::volume::metadata::VolumeMetadata>],
        slabs: &std::collections::HashSet<crate::drive::slab::SlabId>,
    ) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        for d in docs.iter().flatten() {
            for v in &d.volumes {
                let n = v.extents.values().filter(|loc| loc.legs().any(|l| slabs.contains(&l.slab_id))).count()
                    + v.parity.values().filter(|g| g.legs.iter().any(|l| slabs.contains(&l.slab_id))).count();
                if n > 0 {
                    out.push((v.name.clone(), n));
                }
            }
        }
        out
    }

    /// Every slab a set of volume records places an extent on.
    fn slabs_named(docs: &[Option<crate::volume::metadata::VolumeMetadata>]) -> std::collections::HashSet<crate::drive::slab::SlabId> {
        let mut ids = std::collections::HashSet::new();
        for d in docs.iter().flatten() {
            for v in &d.volumes {
                for loc in v.extents.values() {
                    ids.extend(loc.legs().map(|l| l.slab_id));
                }
                for g in v.parity.values() {
                    ids.extend(g.legs.iter().map(|l| l.slab_id));
                }
            }
        }
        ids
    }

    /// Open the slabs and restore — and when the local records place extents on
    /// a slab that is not here, fetch it (#171).
    ///
    /// That is a flow-over cut short: the power went while the goldens were still
    /// moving from the appliance's clone onto this disk. The next boot claims a
    /// *new* clone, so those extents were dropped, the root came up with holes,
    /// and the node could not boot again. But every system golden is sealed and a
    /// claim is a clone of it, and cloning restamps the disk's GPT, never the
    /// slabs inside it: a fresh clone carries the same slabs, by id, holding the
    /// same bytes. So claim one, attach its slabs for their data only (their
    /// records are the image's and are never read), let the local records map
    /// onto them, and hand the flow-over on to finish. Only `boot-local` asks
    /// (`resume`), and only when an appliance is named (`STORMBLOCK_BOOTHOST`,
    /// which the initramfs exports): a claim releases the machine's earlier
    /// clones, which is not something a diagnostic may do.
    async fn open_slabs_resuming(
        slab_paths: &[String],
        meta: Option<&str>,
        resume: bool,
    ) -> anyhow::Result<(VolumeManager, Option<Resumed>)> {
        open_slabs_with_disks(slab_paths, meta, resume).await.map(|(m, r, _)| (m, r))
    }

    /// A stop: SIGINT, or SIGTERM — what a supervisor sends (#144). Created
    /// before the wait so a SIGTERM in between is queued for it rather than
    /// taking the default action (the process dying mid-way with nothing torn
    /// down and nothing saved).
    pub(crate) struct StopSignal {
        #[cfg(unix)]
        term: tokio::signal::unix::Signal,
    }

    impl StopSignal {
        pub(crate) fn new() -> anyhow::Result<Self> {
            Ok(StopSignal {
                #[cfg(unix)]
                term: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
            })
        }

        /// Wait for one; answers which.
        pub(crate) async fn wait(&mut self) -> anyhow::Result<&'static str> {
            #[cfg(unix)]
            {
                tokio::select! {
                    r = tokio::signal::ctrl_c() => { r?; Ok("SIGINT") }
                    _ = self.term.recv() => Ok("SIGTERM"),
                }
            }
            #[cfg(not(unix))]
            {
                tokio::signal::ctrl_c().await?;
                Ok("SIGINT")
            }
        }
    }

    /// Timing lines for a node phase (#303), like the initramfs's: `[adopt +2.31s]
    /// slabs opened (1.84s)` — the time since the phase began, and since the
    /// last line. On the console, so a boot's record says where its seconds
    /// went.
    pub(crate) struct Steps {
        tag: &'static str,
        t0: std::time::Instant,
        last: std::time::Instant,
    }

    impl Steps {
        pub(crate) fn new(tag: &'static str) -> Self {
            let now = std::time::Instant::now();
            Steps { tag, t0: now, last: now }
        }

        pub(crate) fn mark(&mut self, what: impl std::fmt::Display) {
            let now = std::time::Instant::now();
            let line = format!(
                "[{} +{:.2}s] {what} ({:.2}s)",
                self.tag,
                now.duration_since(self.t0).as_secs_f64(),
                now.duration_since(self.last).as_secs_f64()
            );
            println!("{line}");
            tracing::info!("{line}");
            self.last = now;
        }

        /// The time the phase began, for a line written on another thread.
        pub(crate) fn start(&self) -> std::time::Instant {
            self.t0
        }
    }

    /// A timing line from another thread (#303): `[tag +T s] what`.
    pub(crate) fn stamp(tag: &str, t0: std::time::Instant, what: impl std::fmt::Display) {
        let line = format!("[{tag} +{:.2}s] {what}", t0.elapsed().as_secs_f64());
        println!("{line}");
        tracing::info!("{line}");
    }

    /// The disk each slab path was opened from, as the engine holds it (#314).
    type OpenedDisks = Vec<(String, Arc<dyn BlockDevice>)>;

    /// Keep the disks the slabs were opened from as the state's boot disks:
    /// read by `/api/v1/pallets`, written by nothing (#314).
    async fn set_boot_disks(state: &AppState, disks: OpenedDisks) {
        *state.boot_disks.write().await = disks
            .into_iter()
            .map(|(path, device)| DriveInfo { device, path, labels: Default::default(), dhchap: false })
            .collect();
    }

    /// [`open_slabs_resuming`], and the disk device each slab path was opened
    /// from (#314): the whole disk a path names, whose GPT also carries its boot
    /// pallets — on a network-booted node the claimed clone's namespace.
    async fn open_slabs_with_disks(
        slab_paths: &[String],
        meta: Option<&str>,
        resume: bool,
    ) -> anyhow::Result<(VolumeManager, Option<Resumed>, OpenedDisks)> {
        let attached = attach_slab_devices(slab_paths).await?;
        open_slabs_on(slab_paths, attached, meta, resume).await
    }

    /// Attach the device behind each slab path: open the block device (or
    /// file), or connect the NVMe/TCP namespace. Nothing on it is read (#303):
    /// what `adopt-ublk` does while the incumbent still serves, so the stand-down
    /// window starts with the devices already there. Rule 8 (#171) stands: the
    /// slabs themselves — table, headers, slot tables, records — are read only
    /// after the incumbent has exited.
    async fn attach_slab_devices(slab_paths: &[String]) -> anyhow::Result<OpenedDisks> {
        use std::path::Path;
        for path in slab_paths {
            // A fabric URI is opened by attaching, not by statting a file — see the
            // scheme dispatch below. Only a local path is required to exist first:
            // FileDevice::open would create a missing path as an empty file and die
            // later with a misleading "bad slab magic", so name the real problem
            // (storage driver not loaded / wrong device) instead (#14).
            if !is_fabric_uri(path) && !Path::new(path).exists() {
                anyhow::bail!(
                    "slab device {path} does not exist — storage driver not loaded or wrong path?"
                );
            }
        }
        let mut disks: OpenedDisks = Vec::with_capacity(slab_paths.len());
        for path in slab_paths {
            // A slab is on a block device (O_DIRECT, #140), a namespace on the
            // fabric (NvmeofDevice), or — tests and development — a file. The diskless boot hands boot-local an
            // `nvme-tcp://` URI from the appliance claim; attaching it here is what
            // makes a remote root an ordinary slab, exactly as a local one.
            let dev: Arc<dyn BlockDevice> = if is_nvme_tcp_uri(path) {
                let spec = crate::drive::nvmeof_dev::NvmeTcpSpec::parse(path)
                    .ok_or_else(|| anyhow::anyhow!("malformed nvme-tcp URI: {path}"))?;
                Arc::new(crate::drive::nvmeof_dev::NvmeofDevice::connect(&spec).await?)
            } else {
                let dev = open_storage(path).await?;
                if !is_fabric_uri(path) && !crate::drive::is_block_device(path) {
                    // Real storage is a block device, opened O_DIRECT (#140). A
                    // slab in a regular file goes through the page cache: fine
                    // for a test or a laptop, not for a node, and said so.
                    println!(
                        "WARNING: {path} is a regular file, not a block device — a slab in a file is \
                         for tests and development only"
                    );
                    tracing::warn!("slab {path} is on a regular file (tests and development only)");
                }
                dev
            };
            disks.push((path.clone(), dev));
        }
        Ok(disks)
    }

    /// [`open_slabs_with_disks`] on devices [`attach_slab_devices`] attached.
    async fn open_slabs_on(
        slab_paths: &[String],
        attached: OpenedDisks,
        meta: Option<&str>,
        resume: bool,
    ) -> anyhow::Result<(VolumeManager, Option<Resumed>, OpenedDisks)> {
        use std::path::{Path, PathBuf};

        // 1. Open the slabs. A slab formatted by `image build` carries its own
        //    volumes.dat, so opening it is also how the metadata is found — an
        //    image has no filesystem to keep one in, and the "meta" directory
        //    beside `/dev/sda4` is `/dev/meta`, which is nothing (#62).
        let mut slabs = Vec::with_capacity(slab_paths.len());
        // The path each slab came from. One whole-disk path can yield several
        // slabs, so this is what the per-slab reporting below zips against —
        // `slab_paths` is no longer 1:1 with `slabs`.
        let mut slab_sources: Vec<String> = Vec::with_capacity(slab_paths.len());
        let mut disks: OpenedDisks = Vec::with_capacity(attached.len());
        // Where opening the slabs goes (#303): finding and opening each path's
        // slabs (the slot tables are read here), the records, the restore.
        let mut steps = Steps::new("slabs");
        for (path, dev) in attached {
            disks.push((path.clone(), dev.clone()));
            steps.mark(format_args!("{path}: attached"));
            let before = slabs.len();
            match Slab::open(dev.clone()).await {
                Ok(s) => {
                    slabs.push(s);
                    slab_sources.push(path.clone());
                }
                // A whole disk, or a disk image, rather than the partition the
                // slab is in. Both are the ordinary thing to be handed — a disk
                // image is what `image build` produces and what someone copies off
                // a node — and requiring the offset to be worked out by hand is
                // how a debugging tool ends up unused. The table says where the
                // partitions are; try each one, and take them all: a system slab
                // and a data slab sit in the same GPT.
                Err(first) => {
                    let (found, why): (Vec<Slab>, Vec<String>) = {
                        let (discovered, why) =
                            crate::drive::discover::slabs_in_partitions_why(&dev).await;
                        for f in &discovered {
                            let role = if f.slab.is_data() { "data slab" } else { "slab" };
                            println!("  {path}: {role} found in {}", f.label);
                        }
                        (discovered.into_iter().map(|f| f.slab).collect(), why)
                    };
                    if found.is_empty() {
                        // Every place a slab could be, and why it did not open:
                        // the whole drive's "bad slab magic" alone hid #301.
                        let why = if why.is_empty() { first.to_string() } else { why.join("; ") };
                        return Err(anyhow::anyhow!("open slab {path}: no slab opened ({why})"));
                    }
                    for s in found {
                        slabs.push(s);
                        slab_sources.push(path.clone());
                    }
                }
            }
            let opened: u64 = slabs[before..].iter().map(|s| s.total_slots()).sum();
            steps.mark(format_args!(
                "{path}: {} slab(s) opened, {opened} slot(s) in their tables",
                slabs.len() - before
            ));
        }

        // 2. Metadata: an explicit --meta wins, then each slab's own copy, then
        //    the "meta" directory beside the first slab.
        //
        //    **Each slab's own copy**, plural, because a node's mutable storage
        //    is a system slab and a data slab, and the second one's record has to
        //    survive the first being replaced by an install. A single merged copy
        //    living in one of them would recreate exactly the coupling the split
        //    exists to break (#88). A slab with no copy of its own is the older
        //    arrangement — one document naming every array, positionally — and
        //    still works.
        //    A fabric URI has no directory beside it: its "parent" is a relative
        //    path, which became a directory in the cwd — on a node, the root
        //    filesystem, which adopt-ublk must not touch (#190).
        let meta_dir: Option<PathBuf> = match meta {
            Some(m) => Some(PathBuf::from(m)),
            None if is_fabric_uri(&slab_paths[0]) => None,
            None => Some(
                Path::new(&slab_paths[0])
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("meta"),
            ),
        };
        let mut embedded: Vec<Option<crate::volume::metadata::VolumeMetadata>> =
            Vec::with_capacity(slabs.len());
        if meta.is_none() {
            for (path, slab) in slab_sources.iter().zip(&slabs) {
                // A data half whose records do not read is said by name (#775):
                // /init's root fallback reads the words and stops, rather than
                // installing over it and running the node diskless on the
                // claimed image's blank kept volumes (forge1, 2026-12-03).
                let doc = crate::volume::metav2::read_slab(slab).await.map_err(|e| {
                    if slab.is_data() {
                        anyhow::anyhow!("{} {}", data_half_unreadable(&slab.slab_id().to_string(), path), e)
                    } else {
                        anyhow::anyhow!("read slab metadata from {path}: {e}")
                    }
                })?;
                embedded.push(doc);
            }
        } else {
            embedded.resize_with(slabs.len(), || None);
        }
        steps.mark("records read");

        // Slabs the records need and that did not open here (#171).
        let mut fetched: Vec<(String, Slab)> = Vec::new();
        let mut resumed_uri: Option<String> = None;
        {
            let opened: std::collections::HashSet<_> = slabs.iter().map(|s| s.slab_id()).collect();
            let mut missing: std::collections::HashSet<_> =
                slabs_named(&embedded).into_iter().filter(|id| !opened.contains(id)).collect();
            if resume && !missing.is_empty() {
                let boothost = std::env::var("STORMBLOCK_BOOTHOST").ok().filter(|b| !b.trim().is_empty());
                // A test (or an operator by hand) can name the source directly.
                let given = std::env::var("STORMBLOCK_RESUME_SOURCE").ok().filter(|b| !b.trim().is_empty());
                let source: Option<String> = match (given, boothost, machine_tag()) {
                    (Some(src), _, _) => {
                        println!(
                            "The local records place extents on {} slab(s) not on this machine - a \
                             flow-over cut short. Finishing it from {src}.",
                            missing.len()
                        );
                        Some(src)
                    }
                    (None, Some(boothost), Some(tag)) => {
                        println!(
                            "The local records place extents on {} slab(s) not on this machine - a \
                             flow-over cut short. Claiming a fresh clone of {tag}'s image from {boothost} \
                             to finish it.",
                            missing.len()
                        );
                        // The URI names the host NQN the clone admits (#443).
                        Some(claim_boot_uri(&boothost, &tag, "boothost", 120, None).await?)
                    }
                    _ => None,
                };
                let tried = source.clone();
                match source {
                    Some(uri) => {
                        let dev: Arc<dyn BlockDevice> = if is_nvme_tcp_uri(&uri) {
                            let spec = crate::drive::nvmeof_dev::NvmeTcpSpec::parse(&uri)
                                .ok_or_else(|| anyhow::anyhow!("malformed nvme-tcp URI: {uri}"))?;
                            Arc::new(crate::drive::nvmeof_dev::NvmeofDevice::connect(&spec).await?)
                        } else {
                            open_storage(&uri).await?
                        };
                        let candidates: Vec<Slab> = match Slab::open(dev.clone()).await {
                            Ok(s) => vec![s],
                            Err(_) => crate::drive::discover::slabs_in_partitions(&dev)
                                .await
                                .into_iter()
                                .map(|f| f.slab)
                                .collect(),
                        };
                        for slab in candidates {
                            if missing.remove(&slab.slab_id()) {
                                println!("  {uri}: slab {} - the extents still to move", slab.slab_id().0);
                                fetched.push((uri.clone(), slab));
                            }
                        }
                        if !fetched.is_empty() {
                            resumed_uri = Some(uri);
                        }
                        if !missing.is_empty() {
                            println!(
                                "WARNING: {} slab(s) the records need are not in this machine's image either: {}",
                                missing.len(),
                                missing.iter().map(|m| m.0.to_string()).collect::<Vec<_>>().join(", ")
                            );
                            // Who has extents there, and how many (#700).
                            let on = volumes_with_extents_on(&embedded, &missing);
                            let total: usize = on.iter().map(|(_, n)| n).sum();
                            println!(
                                "  {total} extent(s) of {} volume(s) have a leg there: {}{}",
                                on.len(),
                                on.iter().take(20).map(|(v, n)| format!("{v} ({n})")).collect::<Vec<_>>().join(", "),
                                if on.len() > 20 { ", ..." } else { "" }
                            );
                        }
                    }
                    None => println!(
                        "WARNING: the local records place extents on {} slab(s) not on this machine \
                         (a flow-over cut short?), and no appliance or machine tag is known to fetch \
                         them from",
                        missing.len()
                    ),
                }
                // Booting on with those mappings dropped is a root that reads
                // holes: PID 1 died of SIGSEGV on server3 (#259). Stop, and say
                // what is missing and from where it was looked for.
                let mut have = opened.clone();
                have.extend(fetched.iter().map(|(_, s)| s.slab_id()));
                let stranded = stranded_extents(&embedded, &have);
                if !stranded.is_empty() {
                    let total: usize = stranded.iter().map(|(_, n)| n).sum();
                    let names: Vec<String> =
                        stranded.iter().take(8).map(|(v, n)| format!("{v} ({n})")).collect();
                    anyhow::bail!(
                        "refusing to boot: the local records place {total} extent(s) of {} volume(s) \
                         [{}{}] only on slab(s) {} - not on this machine, and not in the image claimed \
                         to finish the flow-over{}. That image is not the one this disk was laid from \
                         (the wrong machine name?), or the flow-over's source is gone (#259)",
                        stranded.len(),
                        names.join(", "),
                        if stranded.len() > 8 { ", ..." } else { "" },
                        missing.iter().map(|m| m.0.to_string()).collect::<Vec<_>>().join(", "),
                        match &tried {
                            Some(t) => format!(" ({t})"),
                            None => " (none was: no appliance or machine name known)".into(),
                        },
                    );
                }
            }
        }

        let primary = embedded.iter().position(|d| d.is_some());
        let (extent_size, from_slabs, source) = match primary {
            Some(i) => {
                let carriers: Vec<&str> = slab_sources
                    .iter()
                    .zip(&embedded)
                    .filter(|(_, d)| d.is_some())
                    .map(|(p, _)| p.as_str())
                    .collect();
                (
                    embedded[i].as_ref().unwrap().extent_size,
                    true,
                    format!("slab(s) {}", carriers.join(", ")),
                )
            }
            None => {
                let Some(meta_dir) = meta_dir.clone() else {
                    anyhow::bail!(
                        "no volume metadata: none of the slab(s) {} carries any, and no --meta was given",
                        slab_paths.join(", ")
                    );
                };
                // Either format: since #158 the directory keeps `metadata.v2`,
                // and reading only v1's `volumes.dat` refused every such
                // directory (the runtime tests, #222).
                let Some(doc) = VolumeManager::load_data_dir(&meta_dir).await? else {
                    anyhow::bail!(
                        "no volume metadata: none of the slab(s) {} carries any, and there is neither \
                         metadata.v2 nor volumes.dat in {}",
                        slab_paths.join(", "),
                        meta_dir.display()
                    );
                };
                if doc.arrays.is_empty() {
                    anyhow::bail!("metadata in {} records no arrays", meta_dir.display());
                }
                if slabs.len() > doc.arrays.len() {
                    anyhow::bail!(
                        "{} slab(s) opened but metadata records only {} array(s)",
                        slabs.len(),
                        doc.arrays.len()
                    );
                }
                let size = doc.extent_size;
                embedded[0] = Some(doc);
                (size, false, meta_dir.display().to_string())
            }
        };
        println!("Volume metadata from {source}");

        // Every document has to agree on the slot size: it is the unit the extent
        // maps are written in, and two slabs disagreeing about it is not something
        // to average out.
        for (path, doc) in slab_sources.iter().zip(&embedded) {
            if let Some(d) = doc {
                if d.extent_size != extent_size {
                    anyhow::bail!(
                        "slab {path} records a {}-byte extent and slab {} records {extent_size}",
                        d.extent_size,
                        slab_sources[primary.unwrap_or(0)]
                    );
                }
            }
        }

        // 3. Attach the slabs non-destructively (no reformat) and restore volumes.
        //    Runtime changes go back where the metadata came from.
        let mut mgr = if from_slabs {
            VolumeManager::new(extent_size)
        } else {
            VolumeManager::with_data_dir(extent_size, meta_dir.clone().expect("metadata came from a directory"))?
        };
        // Array ids: a slab that describes itself names its own; one that does
        // not falls back to the positional pairing the single-document layout
        // used, taking the next unclaimed record.
        let fallback: Vec<RaidArrayId> = embedded[primary.unwrap_or(0)]
            .as_ref()
            .map(|d| d.arrays.iter().map(|a| a.array_id).collect())
            .unwrap_or_default();
        let mut claimed: Vec<RaidArrayId> = embedded
            .iter()
            .filter_map(|d| d.as_ref().and_then(|d| d.arrays.first()).map(|a| a.array_id))
            .collect();
        let mut metadata_slabs = Vec::new();
        for ((path, slab), doc) in slab_sources.iter().zip(slabs).zip(&embedded) {
            let array_id = match doc.as_ref().and_then(|d| d.arrays.first()) {
                Some(rec) => rec.array_id,
                None => match fallback.iter().find(|a| !claimed.contains(a)) {
                    Some(next) => {
                        let next = *next;
                        claimed.push(next);
                        next
                    }
                    // An empty slab is a new array, not a pairing failure.
                    //
                    // The positional fallback exists for the old single-document
                    // layout, where a slab's record lived in another slab's
                    // document — so a slab with no metadata means "find its
                    // record over there". A slab that was formatted a second ago
                    // and has never held an extent has no record anywhere,
                    // because there is nothing to record. Refusing it broke the
                    // boot that laid one: `boot-local` formatted a local disk,
                    // put it in the handover, and the engine that adopted the
                    // devices died on
                    //
                    //   slab /dev/sda carries no metadata of its own and the
                    //   record names no further array to pair it with
                    //
                    // leaving the node with a login prompt, no engine, and a
                    // registry reporting "stormblockmk not ready after 120s".
                    //
                    // "Has a region of its own, and nothing in it" is the test.
                    //
                    // Not "no allocated slots": formatting a slab allocates some
                    // — the system slab on this drive came up with two the
                    // instant it was laid, its own reserved region — so counting
                    // them called a brand-new slab occupied and failed the boot a
                    // second time. And `read_metadata` returning `None` means the
                    // region is empty rather than unreadable, because a region
                    // that cannot be decoded is an error, not a `None`.
                    //
                    // A slab with no metadata region at all is the legacy layout
                    // this fallback was written for, and still pairs positionally.
                    None if slab.has_metadata_region() => {
                        let fresh = RaidArrayId(uuid::Uuid::new_v4());
                        tracing::info!(
                            "slab {path} is empty and names no array — opening it as a new one \
                             ({fresh})"
                        );
                        claimed.push(fresh);
                        fresh
                    }
                    None => anyhow::bail!(
                        "slab {path} keeps no metadata region of its own, holds {} allocated \
                         slot(s), and the record names no further array to pair it with — its \
                         extents belong to an array this boot cannot name",
                        slab.allocated_slots()
                    ),
                },
            };
            let role = slab.role();
            if slab.has_metadata_region() {
                metadata_slabs.push(slab.slab_id());
            }
            mgr.attach_slab(array_id, slab)
                .await
                .map_err(|e| anyhow::anyhow!("attach slab {path}: {e}"))?;
            println!("Attached {role} slab {path} (array {array_id})");
        }
        if !metadata_slabs.is_empty() {
            mgr.persist_to_slabs(metadata_slabs);
        }
        // Fetched slabs are sources of data only: registered, never read for
        // records nor written with them.
        for (uri, slab) in fetched {
            let role = slab.role();
            mgr.add_slab(slab).await;
            println!("Attached {role} slab {uri} (to finish the flow-over)");
        }
        mgr.restore().await?;
        steps.mark("restored");

        let resumed = match resumed_uri {
            None => None,
            Some(uri) => {
                let reg = mgr.registry().read().await;
                let local = |data: bool| {
                    reg.iter()
                        .find(|(id, s)| s.is_data() == data && mgr.is_metadata_slab(id))
                        .map(|(id, _)| *id)
                };
                Some(Resumed { uri, system_slab: local(false), data_slab: local(true) })
            }
        };
        Ok((mgr, resumed, disks))
    }

    /// adopt-ublk: take over the ublk devices an earlier server created.
    ///
    /// The handover the boot needs. The engine the initramfs started owns the slab
    /// and serves root, and it can never be restarted: `switch_root` deleted the
    /// filesystem its binary came from, so `/proc/<pid>/exe` reads `(deleted)` and
    /// nothing on the node could exec it again. That makes the one process the
    /// root filesystem depends on unrepeatable — a failure with no recovery path
    /// rather than one with a slow recovery path.
    ///
    /// So the long-term owner is a process that lives in a golden, can be
    /// upgraded, and can be put back by PID 1 when it dies. It takes over here.
    ///
    /// **The order matters and the caller owns it.** The previous server must be
    /// stopped before this runs: `START_USER_RECOVERY` is the kernel refusing to
    /// have two servers, not a way to have them briefly. The block device itself
    /// never goes away, so a filesystem mounted on it stays mounted throughout,
    /// and `UBLK_F_USER_RECOVERY_REISSUE` hands this server the I/O that was in
    /// flight rather than failing it.
    ///
    /// The slab needs no handover of its own: `Slab::open` reads the header and
    /// the slot table from disk and derives the free bitmap, so the on-disk state
    /// *is* the allocator. Opening it here, after the old engine has stopped, is
    /// the whole transfer.
    /// Mount the `/serve/v1` surface over an engine that is already assembled.
    ///
    /// Shared by the two ways this binary becomes a node's engine: the ordinary
    /// serve path, and `adopt-ublk`, which takes the devices over from the
    /// initramfs and then *is* the engine. Only the first one had it, so a node
    /// that booted through a handover answered 404 to every call the registry
    /// next door made — while its management API, one port along, was answering
    /// perfectly. Layer 2 belongs to the engine, not to one of its entry points.
    async fn start_serving(
        config: &crate::mgmt::config::StormBlockConfig,
        state: &Arc<AppState>,
        iscsi_bind: &str,
        nvmeof_bind: &str,
        reactor: &Arc<ReactorPool>,
    ) {
        match config.serve_config(iscsi_bind, nvmeof_bind) {
            Ok(serve_cfg) => {
                if let Err(e) = std::fs::create_dir_all(&serve_cfg.data_dir) {
                    tracing::error!(
                        "not serving /serve/v1: cannot create {} ({e}) — the wiring table has to \
                         survive a restart",
                        serve_cfg.data_dir
                    );
                    return;
                }
                #[cfg(feature = "iscsi")]
                let shared_iscsi = state.iscsi_target.read().await.clone();

                let wiring = crate::serve::wiring::WiringTable::load(&serve_cfg.data_dir);
                let status = Arc::new(crate::serve::status::MkStatus::new());
                tracing::info!(
                    "Serving /serve/v1 — advertising {}, portals {}..{}, state in {}",
                    serve_cfg.advertise_addr,
                    serve_cfg.portal_base,
                    serve_cfg.portal_base.saturating_add(serve_cfg.portal_span),
                    serve_cfg.data_dir,
                );
                let reconcile_secs = serve_cfg.reconcile_secs;
                let reap_secs = serve_cfg.reap_secs;
                let ctx = Arc::new(crate::serve::ctx::ServeContext::new(
                    serve_cfg,
                    state.clone(),
                    status,
                    #[cfg(feature = "iscsi")]
                    shared_iscsi,
                    reactor.clone(),
                    wiring,
                ));
                // Tell the API how to serve a volume as a subsystem of its own.
                // The settings live in the serve config and the API cannot see it,
                // so publish them: a claim then hands out the address that names
                // the volume rather than a namespace number in a shared subsystem
                // (#98).
                *state.per_volume.write().await = Some(crate::mgmt::PerVolumeServing {
                    nqn_prefix: ctx.cfg.nqn_prefix.clone(),
                    portal_base: ctx.cfg.portal_base,
                    portal_span: ctx.cfg.portal_span,
                    reactor: reactor.clone(),
                    serve: Arc::downgrade(&ctx),
                });
                // Readiness reflects what this engine has actually done.
                //
                // These flags were set by the profile that owned the serving layer
                // before it was promoted into the engine (#60); the fields came
                // across and the code that set them did not. Nothing set them
                // afterwards, so every node reported "slab not open", "volume
                // metadata not restored" and "management API not listening" while
                // demonstrably doing all three — and a registry asking whether the
                // storage was ready was told no, forever.
                //
                // Both are true by construction here: `start_serving` is only
                // reached with a volume manager built over attached slabs, in
                // either of the two ways this binary becomes a node's engine.
                ctx.status.set(&ctx.status.slab_open, true);
                ctx.status.set(&ctx.status.volumes_restored, true);
                // The transport, in the sense this layer means it: portals are
                // bound per export from the range above rather than one listener
                // held open, so what readiness can say is that the node is able to
                // bind them. A portal that then fails to bind surfaces as that
                // export staying pending, which is where it belongs.
                ctx.status.set(&ctx.status.nvmeof_listening, true);

                if state.serve.set(ctx.clone()).is_err() {
                    tracing::error!("serving context was already set — not starting a second one");
                    return;
                }
                tokio::spawn(crate::lockwatch::named("the serve reconciler", crate::serve::reconcile::run(ctx.clone())));
                tracing::debug!("export reconciler running every {reconcile_secs}s");
                if reap_secs > 0 {
                    tokio::spawn(crate::lockwatch::named("the serve reaper", crate::serve::reap::run(ctx)));
                    tracing::debug!("template reaper running every {reap_secs}s");
                }
            }
            // Not an error: a node that is not meant to serve, or has nowhere to
            // keep the wiring table, is a legitimate configuration. But it is
            // never silent — a consumer getting 404s from /serve/v1 has to be able
            // to find out why from this node's log.
            Err(why) => tracing::warn!("not serving /serve/v1: {why}"),
        }
    }

    /// Every block device this node has, with identity, firmware and health.
    ///
    /// From sysfs where sysfs knows, and from the drive itself where it does not:
    /// NVMe endurance and temperature live in a SMART log page reached by an admin
    /// command, not in a sysfs file, so a report built only from sysfs silently
    /// omits the two numbers most worth having.
    #[cfg(target_os = "linux")]
    fn collect_devices() -> String {
        use std::fmt::Write as _;
        let mut out = String::new();

        let read = |p: String| -> String {
            std::fs::read_to_string(&p).map(|s| s.trim().to_owned()).unwrap_or_default()
        };

        let Ok(blocks) = std::fs::read_dir("/sys/block") else {
            return "cannot read /sys/block\n".into();
        };
        let mut names: Vec<String> = blocks
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            // Virtual devices are this node's own doing and say nothing about its
            // media; ublk especially, since those are volumes we serve.
            .filter(|n| !n.starts_with("loop") && !n.starts_with("ram") && !n.starts_with("ublk"))
            .collect();
        names.sort();

        for n in names {
            let base = format!("/sys/block/{n}");
            let sectors: u64 = read(format!("{base}/size")).parse().unwrap_or(0);
            let bytes = sectors * 512;
            let rotational = read(format!("{base}/queue/rotational"));
            let model = {
                let m = read(format!("{base}/device/model"));
                if m.is_empty() { read(format!("{base}/device/name")) } else { m }
            };
            let _ = writeln!(
                out,
                "{n}: {} {}  {}  {}",
                read(format!("{base}/device/vendor")),
                model,
                crate::mgmt::config::human_size(bytes),
                if rotational == "1" { "rotational" } else { "solid state" },
            );
            for (label, path) in [
                ("serial", format!("{base}/device/serial")),
                ("firmware", format!("{base}/device/firmware_rev")),
                ("firmware", format!("{base}/device/rev")),
                ("wwid", format!("{base}/device/wwid")),
                ("queue depth", format!("{base}/device/queue_depth")),
                ("scheduler", format!("{base}/queue/scheduler")),
                ("logical block", format!("{base}/queue/logical_block_size")),
                ("physical block", format!("{base}/queue/physical_block_size")),
            ] {
                let v = read(path);
                if !v.is_empty() {
                    let _ = writeln!(out, "    {label:<16} {v}");
                }
            }
            // Temperature, where the kernel exposes it without an admin command.
            for hw in ["device/hwmon", "device/device/hwmon"] {
                if let Ok(rd) = std::fs::read_dir(format!("{base}/{hw}")) {
                    for e in rd.flatten() {
                        let t = read(format!("{}/temp1_input", e.path().display()));
                        if let Ok(milli) = t.parse::<i64>() {
                            let _ = writeln!(out, "    {:<16} {}°C", "temperature", milli / 1000);
                        }
                    }
                }
            }
            if n.starts_with("nvme") {
                let ctrl = n.split('n').next().unwrap_or(&n).to_owned();
                let _ = write!(out, "{}", nvme_smart(&format!("/dev/{ctrl}")));
            }
            out.push('\n');
        }
        out
    }

    /// NVMe SMART / Health Information (log page 0x02), by admin passthrough.
    ///
    /// The numbers here are the ones a sysfs-only report cannot have: endurance
    /// used, spare remaining, media errors, unsafe shutdowns. A drive at 95% of
    /// its endurance explains a class of behaviour that looks like a software
    /// problem right up until someone reads this counter.
    #[cfg(target_os = "linux")]
    fn nvme_smart(dev: &str) -> String {
        use std::fmt::Write as _;
        use std::os::unix::io::AsRawFd;

        #[repr(C)]
        #[derive(Default)]
        struct AdminCmd {
            opcode: u8,
            flags: u8,
            rsvd1: u16,
            nsid: u32,
            cdw2: u32,
            cdw3: u32,
            metadata: u64,
            addr: u64,
            metadata_len: u32,
            data_len: u32,
            cdw10: u32,
            cdw11: u32,
            cdw12: u32,
            cdw13: u32,
            cdw14: u32,
            cdw15: u32,
            timeout_ms: u32,
            result: u32,
        }
        // _IOWR('N', 0x41, struct nvme_admin_cmd), sizeof == 72.
        // libc's ioctl request type differs by target (c_ulong on glibc,
        // c_int on musl) and has changed across libc releases — keep the raw
        // value and cast at the call site.
        const NVME_IOCTL_ADMIN_CMD: u32 =
            (3u32 << 30) | (72u32 << 16) | ((b'N' as u32) << 8) | 0x41;

        let Ok(f) = std::fs::File::open(dev) else {
            return format!("    (no SMART: cannot open {dev})\n");
        };
        let mut buf = [0u8; 512];
        let mut cmd = AdminCmd {
            opcode: 0x02, // Get Log Page
            nsid: 0xffff_ffff,
            addr: buf.as_mut_ptr() as u64,
            data_len: buf.len() as u32,
            // Log id 0x02, number of dwords - 1 in the top half.
            cdw10: 0x02 | (((buf.len() / 4 - 1) as u32) << 16),
            ..Default::default()
        };
        // SAFETY: an ioctl on a file this process opened, with a buffer it owns.
        let rc = unsafe { libc::ioctl(f.as_raw_fd(), NVME_IOCTL_ADMIN_CMD as _, &mut cmd) };
        if rc != 0 {
            return format!("    (no SMART from {dev}: {})\n", std::io::Error::last_os_error());
        }

        let u16le = |o: usize| u16::from_le_bytes([buf[o], buf[o + 1]]);
        let u128le = |o: usize| {
            let mut v = [0u8; 16];
            v.copy_from_slice(&buf[o..o + 16]);
            u128::from_le_bytes(v)
        };
        let mut out = String::new();
        // Composite temperature is in kelvin.
        let kelvin = u16le(1);
        let _ = writeln!(out, "    {:<16} {}°C", "temperature", kelvin as i32 - 273);
        let _ = writeln!(out, "    {:<16} {}%", "spare left", buf[3]);
        let _ = writeln!(out, "    {:<16} {}% (endurance consumed)", "wear", buf[5]);
        let _ = writeln!(out, "    {:<16} {}", "critical warning", buf[0]);
        let _ = writeln!(out, "    {:<16} {}", "power-on hours", u128le(128));
        let _ = writeln!(out, "    {:<16} {}", "unsafe shutdowns", u128le(160));
        let _ = writeln!(out, "    {:<16} {}", "media errors", u128le(176));
        let _ = writeln!(out, "    {:<16} {}", "error log entries", u128le(192));
        out
    }

    #[cfg(not(target_os = "linux"))]
    fn collect_devices() -> String {
        "device inventory is read from sysfs and NVMe admin commands, which are Linux-only\n".into()
    }

    /// `must-gather` — one directory holding everything needed to explain a node.
    ///
    /// Modelled on `oc adm must-gather`, and for the same reason: the node with
    /// the problem is rarely the node in front of you, and asking someone to run
    /// eleven commands and paste the output loses the one that mattered. This
    /// collects what the kernel saw, what the storage layer thinks it has, and the
    /// contents of the log volumes, and puts them in one place.
    ///
    /// **Read-only throughout.** A diagnostic that can change what it is
    /// diagnosing is not one, so the volumes are mounted `ro` and released again.
    #[cfg(target_os = "linux")]
    async fn handle_must_gather(
        slab_paths: &[String],
        meta: Option<&str>,
        out: &str,
        extra_volumes: &[String],
        no_contents: bool,
        max_file_mb: u64,
    ) -> anyhow::Result<()> {
        use std::io::Write;

        let root = std::path::Path::new(out);
        std::fs::create_dir_all(root)?;
        let mut manifest = Vec::<String>::new();

        let write = |name: &str, body: &str| -> anyhow::Result<()> {
            let mut f = std::fs::File::create(root.join(name))?;
            f.write_all(body.as_bytes())?;
            Ok(())
        };
        // A command's output, or the reason there is none. An absent file would
        // leave the reader unable to tell "nothing to report" from "never ran".
        let run = |cmd: &str, args: &[&str]| -> String {
            match std::process::Command::new(cmd).args(args).output() {
                Ok(o) => {
                    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
                    if !o.stderr.is_empty() {
                        s.push_str("\n--- stderr ---\n");
                        s.push_str(&String::from_utf8_lossy(&o.stderr));
                    }
                    s
                }
                Err(e) => format!("({cmd}: {e})\n"),
            }
        };

        // --- the node itself ---
        let mut node = String::new();
        node.push_str(&format!("stormblock {}\n", env!("CARGO_PKG_VERSION")));
        for (label, path) in [
            ("kernel", "/proc/version"),
            ("cmdline", "/proc/cmdline"),
            ("uptime", "/proc/uptime"),
            ("meminfo", "/proc/meminfo"),
            ("mounts", "/proc/mounts"),
            ("modules", "/proc/modules"),
            ("partitions", "/proc/partitions"),
        ] {
            node.push_str(&format!("\n=== {label} ({path}) ===\n"));
            node.push_str(&std::fs::read_to_string(path).unwrap_or_else(|e| format!("({e})\n")));
        }
        write("node.txt", &node)?;
        manifest.push("node.txt — kernel, command line, memory, mounts, modules".into());

        write("dmesg.txt", &run("dmesg", &["-T"]))?;
        manifest.push("dmesg.txt — the kernel's account of this boot".into());

        // --- ublk: the devices, who serves them, what state they are in ---
        let mut ublk = String::new();
        match crate::drive::ublk::devices() {
            Ok(ids) if ids.is_empty() => ublk.push_str("no ublk devices\n"),
            Ok(ids) => {
                for id in ids {
                    let pid = crate::drive::ublk::server_pid(id)
                        .ok()
                        .flatten()
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "?".into());
                    let state = crate::drive::ublk::dev_state(id)
                        .ok()
                        .flatten()
                        .map(|s| match s {
                            0 => "DEAD".to_string(),
                            1 => "LIVE".to_string(),
                            2 => "QUIESCED".to_string(),
                            other => format!("state {other}"),
                        })
                        .unwrap_or_else(|| "?".into());
                    ublk.push_str(&format!("/dev/ublkb{id}  server {pid}  {state}\n"));
                }
            }
            Err(e) => ublk.push_str(&format!("(cannot enumerate: {e})\n")),
        }
        write("ublk.txt", &ublk)?;
        manifest.push("ublk.txt — exported devices, their servers and their state".into());

        // --- the node's configuration, as it actually is on disk ---
        //
        // Not as it was meant to be. Half the questions a bundle answers are
        // "what was this node configured to do", and the answer is a file someone
        // edited, a unit that was generated, or a default that was never
        // overridden — and which of those it is only shows in the file itself.
        {
            let dst = root.join("config");
            let mut n = 0;
            for dir in ["/etc/stormblock", "/etc/stormpump", "/etc/sbregistry", "/etc/registry"] {
                let src = std::path::Path::new(dir);
                if src.is_dir() {
                    n += copy_tree(src, &dst.join(dir.trim_start_matches('/')), 1024 * 1024)
                        .unwrap_or(0);
                }
            }
            for f in ["/proc/cmdline", "/etc/fstab", "/etc/resolv.conf"] {
                let p = std::path::Path::new(f);
                if p.is_file() {
                    let _ = std::fs::create_dir_all(&dst);
                    if std::fs::copy(p, dst.join(f.trim_start_matches('/').replace('/', "_"))).is_ok() {
                        n += 1;
                    }
                }
            }
            manifest.push(format!("config/ — {n} configuration file(s) as they are on this node"));
        }

        // --- the drives themselves: what they are, and how worn ---
        //
        // A storage node's most useful fact about itself is often the state of its
        // media. Model and firmware because a fault is frequently a firmware
        // revision rather than a drive; wear and temperature because a drive at
        // 95% endurance or 70°C explains a class of behaviour that looks like a
        // software problem right up until someone reads the counter.
        write("devices.txt", &collect_devices())?;
        manifest.push("devices.txt — every drive, its firmware, and its wear and temperature".into());

        // --- what the last crash left behind ---
        //
        // A panic that takes the kernel down cannot be logged by anything running
        // on it: the log service is gone with everything else, the file it was
        // writing may be short by whatever was still in the page cache, and the
        // network stack that would have carried it out is dead. What survives is
        // pstore — the kernel's own crash record, written to firmware-backed
        // storage on the way down and still there on the next boot.
        //
        // So this is the one part of a bundle that is about the *previous* boot,
        // and it is often the only account of the failure anyone will get.
        {
            let pstore = std::path::Path::new("/sys/fs/pstore");
            let mut found = 0;
            if pstore.is_dir() {
                let dst = root.join("crash");
                let _ = std::fs::create_dir_all(&dst);
                if let Ok(entries) = std::fs::read_dir(pstore) {
                    for e in entries.flatten() {
                        if std::fs::copy(e.path(), dst.join(e.file_name())).is_ok() {
                            found += 1;
                        }
                    }
                }
            }
            if found > 0 {
                manifest.push(format!(
                    "crash/ — {found} record(s) the kernel wrote on its way down in a previous boot"
                ));
            } else {
                // Said explicitly, because "no crash directory" and "a crash with
                // nothing recorded" are very different findings and both look like
                // an absent directory.
                write(
                    "crash.txt",
                    if pstore.is_dir() {
                        "/sys/fs/pstore is mounted and empty: no crash record from a previous boot\n"
                    } else {
                        "/sys/fs/pstore is not mounted: this kernel keeps no crash record, so a \
                         panic leaves nothing behind. Mount pstore to change that.\n"
                    },
                )?;
                manifest.push("crash.txt — whether this node can record a kernel crash at all".into());
            }
        }

        // --- the handover record, which says what this node was serving ---
        let hpath = std::path::Path::new(crate::drive::handover::DEFAULT_PATH);
        if let Ok(body) = std::fs::read_to_string(hpath) {
            write("handover.json", &body)?;
            manifest.push("handover.json — slabs and volumes the boot handed over".into());
        }

        // --- the supervisor's logs, which are on tmpfs and die with the boot ---
        let logs_src = std::path::Path::new("/run/stormpump/logs");
        if logs_src.is_dir() {
            let dst = root.join("stormpump-logs");
            std::fs::create_dir_all(&dst)?;
            let mut n = 0;
            if let Ok(entries) = std::fs::read_dir(logs_src) {
                for e in entries.flatten() {
                    if std::fs::copy(e.path(), dst.join(e.file_name())).is_ok() {
                        n += 1;
                    }
                }
            }
            manifest.push(format!("stormpump-logs/ — {n} supervised workload log(s)"));
        }

        // --- the storage layer ---
        //
        // The slabs this node is serving, unless told otherwise. Reading them is
        // the point of the exercise: an inventory is what says whether the volume
        // someone is asking about exists at all.
        let slabs: Vec<String> = if !slab_paths.is_empty() {
            slab_paths.to_vec()
        } else {
            crate::drive::handover::Record::read(hpath)
                .map(|r| r.slabs)
                .unwrap_or_default()
        };

        if slabs.is_empty() {
            write("volumes.txt", "no slab given and none in the handover record\n")?;
            manifest.push("volumes.txt — (no slab to read)".into());
        } else {
            let mgr = open_slabs_and_restore(&slabs, meta).await?;
            let mut names = mgr.list_volumes().await;
            names.sort_by(|a, b| a.1.cmp(&b.1));

            let mut inv = format!("slabs: {}\n\n", slabs.join(", "));
            inv.push_str(&format!("{:<30} {:>10} {:>10}  {}\n", "volume", "size", "mapped", "id"));
            for (id, name, size, used) in &names {
                inv.push_str(&format!(
                    "{:<30} {:>10} {:>10}  {id}\n",
                    name,
                    crate::mgmt::config::human_size(*size),
                    crate::mgmt::config::human_size(*used),
                ));
            }
            write("volumes.txt", &inv)?;
            manifest.push(format!("volumes.txt — {} volume(s) in the slab", names.len()));

            if !no_contents {
                // Which volumes to copy out. The name is the only signal available
                // without opening every filesystem, and it is the one the node's
                // own convention already carries: a data container is where a
                // workload keeps what it would otherwise lose.
                let wanted: Vec<_> = names
                    .iter()
                    .filter(|(_, n, ..)| {
                        let l = n.to_lowercase();
                        (l.contains("log") || l.contains("data") || extra_volumes.contains(n))
                            && !l.ends_with(".golden")
                    })
                    .collect();

                let gathered = root.join("volumes");
                std::fs::create_dir_all(&gathered)?;
                let mut copied = 0usize;
                for (id, name, ..) in wanted {
                    match gather_volume(&mgr, id, name, &gathered, max_file_mb).await {
                        Ok(n) => {
                            copied += 1;
                            manifest.push(format!("volumes/{name}/ — {n} file(s)"));
                        }
                        Err(e) => {
                            manifest.push(format!("volumes/{name}/ — not gathered: {e}"));
                        }
                    }
                }
                println!("  gathered {copied} volume(s)");
            }
        }

        // The index. Someone opening this directory should not have to guess what
        // is in it or which file answers their question.
        let mut index = String::from("stormblock must-gather\n\n");
        for line in &manifest {
            index.push_str(&format!("  {line}\n"));
        }
        index.push_str("\nEverything here was read without writing to the node.\n");
        write("README.txt", &index)?;

        println!("{}", index);
        println!("bundle: {}", root.display());
        println!("  tar it with: tar czf must-gather.tar.gz -C {} .", root.display());
        Ok(())
    }

    /// Copy one volume's files into the bundle, read-only.
    #[cfg(target_os = "linux")]
    async fn gather_volume(
        mgr: &crate::volume::VolumeManager,
        id: &crate::volume::VolumeId,
        name: &str,
        into: &std::path::Path,
        max_file_mb: u64,
    ) -> anyhow::Result<usize> {
        use crate::drive::ublk::UblkServer;

        let dev = mgr
            .get_volume(id)
            .ok_or_else(|| anyhow::anyhow!("volume has no device"))?;
        let dev_id = crate::drive::ublk::devices()?
            .into_iter()
            .max()
            .map_or(0, |m| m + 1);

        let (tx, rx) = tokio::sync::watch::channel(false);
        let thread = std::thread::Builder::new()
            .name(format!("gather-{dev_id}"))
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                let _ = rt.block_on(UblkServer::new(dev).with_dev_id(dev_id).run(rx));
            })?;

        let released = |tx: tokio::sync::watch::Sender<bool>, t: std::thread::JoinHandle<()>| {
            let _ = tx.send(true);
            let _ = t.join();
        };

        let ids = [dev_id];
        let pending = tokio::task::spawn_blocking(move || {
            crate::drive::ublk::wait_live(&ids, std::time::Duration::from_secs(30))
        })
        .await??;
        if !pending.is_empty() {
            released(tx, thread);
            anyhow::bail!("/dev/ublkb{dev_id} never came up");
        }

        let mnt = std::path::Path::new("/run/stormblock/gather").join(name);
        std::fs::create_dir_all(&mnt)?;
        let fs = match mount_volume(&format!("/dev/ublkb{dev_id}"), &mnt, true) {
            Ok(fs) => fs,
            Err(e) => {
                released(tx, thread);
                return Err(e);
            }
        };
        let _ = fs;

        let dst = into.join(name);
        let n = copy_tree(&mnt, &dst, max_file_mb * 1024 * 1024).unwrap_or(0);

        let c = std::ffi::CString::new(mnt.to_string_lossy().as_ref())?;
        // SAFETY: unmounting a path this process just mounted.
        unsafe { libc::umount(c.as_ptr()) };
        released(tx, thread);
        Ok(n)
    }

    /// Copy a directory tree, skipping anything too big to be worth sending.
    ///
    /// A must-gather that fills the disk it is written to has made the problem
    /// worse, so the cap is real and what it skipped is recorded in place of the
    /// file — the reader needs to know a log was there and was too large, which is
    /// itself a fact about the node.
    #[cfg(target_os = "linux")]
    fn copy_tree(from: &std::path::Path, to: &std::path::Path, max_bytes: u64) -> std::io::Result<usize> {
        use std::io::Write;
        std::fs::create_dir_all(to)?;
        let mut n = 0;
        for entry in std::fs::read_dir(from)?.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                if name == "lost+found" {
                    continue;
                }
                n += copy_tree(&path, &to.join(&name), max_bytes)?;
            } else if meta.is_file() {
                if meta.len() > max_bytes {
                    let mut f = std::fs::File::create(to.join(format!(
                        "{}.skipped",
                        name.to_string_lossy()
                    )))?;
                    writeln!(f, "{} bytes — over the must-gather limit", meta.len())?;
                    continue;
                }
                if std::fs::copy(&path, to.join(&name)).is_ok() {
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    #[cfg(not(target_os = "linux"))]
    async fn handle_must_gather(
        _slab_paths: &[String],
        _meta: Option<&str>,
        _out: &str,
        _extra_volumes: &[String],
        _no_contents: bool,
        _max_file_mb: u64,
    ) -> anyhow::Result<()> {
        anyhow::bail!("must-gather reads volumes through ublk, which is Linux-only")
    }

    /// `golden` — a filesystem image from a tar, without a mount.
    ///
    /// This is the build step every node image needs, and it has been done with
    /// `mkfs.ext4`, a loop mount, `tar -x` and root. All three requirements come
    /// from using the kernel to write the filesystem; none of them are necessary,
    /// because the ext4 writer here can do it directly — which is exactly how the
    /// registry lays a container image's layers into a volume.
    async fn handle_golden(
        out: &str,
        size: &str,
        label: Option<&str>,
        tars: &[String],
        whiteouts: bool,
        fsck: bool,
        read_only: bool,
    ) -> anyhow::Result<()> {
        use crate::fs::ext4::{Ext4Params, FsProfile};

        let bytes = crate::mgmt::config::parse_size(size)
            .map_err(|e| anyhow::anyhow!("--size {size}: {e}"))?;
        let name = label
            .map(|l| l.to_string())
            .or_else(|| {
                std::path::Path::new(out)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "golden".into());

        // A block device is written in place; a file is made fresh.
        //
        // In place because the point of naming a device here is that the golden
        // *is* the volume — attached from the appliance over NVMe/TCP, written
        // once, sealed. A golden that has to be built as a file and then copied
        // into a volume is a second full copy of every byte, and the copy is the
        // thing worth removing: a disk is a map over goldens, so the goldens have
        // to be volumes to be mapped.
        //
        // For a file, unlink first: a golden built over the remains of an older
        // one inherits whatever that one had past the new end.
        let on_device = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                std::fs::metadata(out).map(|m| m.file_type().is_block_device()).unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                false
            }
        };
        let dev: Arc<dyn BlockDevice> = if on_device {
            let dev = open_storage(out).await?;
            let have = dev.capacity_bytes();
            if have < bytes {
                anyhow::bail!(
                    "{out} is {have} bytes and --size asks for {bytes}: a golden cannot be \
                     larger than the volume it is written into"
                );
            }
            if have > bytes {
                // Not an error: a volume is often rounded up to a slot boundary.
                // The filesystem is made at --size and the rest is left alone.
                println!("  {name}: {out} is {have} bytes, formatting {bytes}");
            }
            dev
        } else {
            let _ = std::fs::remove_file(out);
            Arc::new(crate::drive::filedev::FileDevice::open_with_capacity(out, bytes).await?)
        };

        let params = Ext4Params {
            profile: FsProfile::Ext4,
            label: name.clone(),
            uuid: uuid::Uuid::new_v4(),
            // Nothing will write to this, so it carries neither the machinery for
            // surviving a write nor the space set aside for recovering from a full
            // filesystem. Both would be inherited by every clone on every node.
            journal: if read_only { Some(false) } else { None },
            reserved_percent: if read_only { 0.0 } else { 5.0 },
            ..Default::default()
        };
        let report = crate::fs::ext4::format(&dev, &params).await?;
        println!(
            "  {name}: {} blocks of {} bytes, {} inodes",
            report.blocks, report.block_size, report.inodes
        );

        let mut files = 0u64;
        for t in tars {
            let src: Box<dyn tokio::io::AsyncRead + Unpin + Send> = if t == "-" {
                Box::new(tokio::io::stdin())
            } else {
                Box::new(tokio::fs::File::open(t).await?)
            };
            // Sniffed from the content, so a caller can hand over .tar or .tar.gz
            // — or a pipe, where there is no name to go on — without saying which.
            let comp = crate::serve::tarfs::parse_compression(None)
                .map_err(|e| anyhow::anyhow!("{t}: {e}"))?;
            let r =
                crate::serve::tarfs::unpack(&dev, src, "/", comp, whiteouts).await?;
            let n = r.files + r.directories + r.symlinks + r.hard_links + r.devices;
            println!(
                "  {name}: {} file(s), {} dir(s), {} link(s) from {t}",
                r.files, r.directories, r.symlinks + r.hard_links
            );
            files += n as u64;
        }

        if fsck {
            let check = crate::fs::ext4::check(&dev).await?;
            if !check.is_clean() {
                // Name what failed (#86): each problem with the paths of the
                // inodes it names, the first GOLDEN_FINDINGS of them, and a
                // count per code in the error.
                let ex = crate::fs::ext4::explain(&dev, &check).await;
                for f in ex.findings.iter().take(GOLDEN_FINDINGS) {
                    // WARN reaches stderr in this command: once is enough.
                    tracing::warn!("{name}: {f}");
                }
                if ex.findings.len() > GOLDEN_FINDINGS {
                    tracing::warn!(
                        "{name}: … and {} more",
                        ex.findings.len() - GOLDEN_FINDINGS
                    );
                }
                if let Some(e) = &ex.walk_error {
                    tracing::warn!("{name}: paths incomplete: {e}");
                }
                anyhow::bail!(
                    "{name} does not check out after {files} entries — {} problem(s): {}; \
                     not shipping a golden every clone would inherit",
                    ex.findings.len(),
                    ex.summary()
                );
            }
            println!("  {name}: checks out");
        }

        dev.flush().await?;
        println!(
            "built: {out} ({}, {files} entries)",
            crate::mgmt::config::human_size(bytes)
        );
        Ok(())
    }

    /// `clone` — a golden into a slab (once) and a CoW clone of it (#87).
    async fn handle_clone(
        slab_paths: &[String],
        meta: Option<&str>,
        golden: &str,
        name: &str,
        size: Option<&str>,
    ) -> anyhow::Result<()> {
        use crate::image::offline;
        let size_bytes = match size {
            Some(s) => Some(crate::mgmt::config::parse_size(s).map_err(|e| anyhow::anyhow!("--size {s}: {e}"))?),
            None => None,
        };
        let mgr = open_slabs_or_fresh(slab_paths, meta).await?;
        let vm: Arc<crate::fs::template::VmLock> = Arc::new(crate::lockwatch::TrackedMutex::new(mgr));
        offline::clone_name_free(&vm, name).await.map_err(|e| anyhow::anyhow!(e))?;

        // A sealed volume already in the slab, by name or id; else a file.
        let in_slab = {
            let m = vm.lock().await;
            match m.find_volume(golden).await {
                Some(id) if m.is_sealed(&id) => Some(id),
                Some(_) => anyhow::bail!("{golden} is a volume in the slab and is not sealed: seal it first (golden --from-volume … --seal)"),
                None => None,
            }
        };
        let source = match in_slab {
            Some(id) => {
                println!("  golden {golden}: in the slab");
                id
            }
            None => {
                let path = std::path::Path::new(golden);
                if !path.exists() {
                    anyhow::bail!("{golden}: no such file, and no sealed volume of that name in the slab");
                }
                let imp = offline::import_golden(&vm, path).await.map_err(|e| anyhow::anyhow!(e))?;
                if imp.imported {
                    println!(
                        "  golden {}: imported from {golden} ({} written, sha256 {})",
                        imp.name,
                        crate::mgmt::config::human_size(imp.written),
                        imp.sha256
                    );
                    // Kept even if the clone fails: the next run finds it.
                    vm.lock()
                        .await
                        .persist_checked()
                        .await
                        .map_err(|e| anyhow::anyhow!("{}: imported and its record did not reach the slab: {e}", imp.name))?;
                } else {
                    println!("  golden {}: already in the slab (sha256 {})", imp.name, imp.sha256);
                }
                imp.id
            }
        };
        let mut spec = crate::fs::template::CloneSpec::new(name);
        spec.size_bytes = size_bytes;
        let r = crate::fs::template::clone_volume(&vm, source, &spec)
            .await
            .map_err(|e| anyhow::anyhow!("clone {name}: {e}"))?;
        vm.lock()
            .await
            .persist_checked()
            .await
            .map_err(|e| anyhow::anyhow!("the clone is made and its record did not reach the slab: {e}"))?;
        println!(
            "cloned: {name} ({}, {}{}) from {}",
            r.volume_id,
            crate::mgmt::config::human_size(r.size_bytes),
            r.fs_uuid.map(|u| format!(", filesystem {u}")).unwrap_or_default(),
            r.source
        );
        println!("attach it with: stormblock attach --slab {} --volume {name} --mount <dir>", slab_paths.join(" --slab "));
        Ok(())
    }

    /// The slabs as `open_slabs_and_restore` opens them, or — when none of
    /// them carries records yet because each was just formatted (`slab
    /// format`: a metadata region of its own, not one slot allocated) — an
    /// empty manager over them whose records go to those slabs (#87).
    /// Anything else that carries no records is refused as before.
    async fn open_slabs_or_fresh(slab_paths: &[String], meta: Option<&str>) -> anyhow::Result<VolumeManager> {
        let err = match open_slabs_and_restore(slab_paths, meta).await {
            Ok(m) => return Ok(m),
            Err(e) => e,
        };
        if meta.is_some() || !err.to_string().contains("no volume metadata") {
            return Err(err);
        }
        let mut slabs = Vec::new();
        for path in slab_paths {
            let dev = open_storage(path).await?;
            let slab = Slab::open(dev).await.map_err(|e| anyhow::anyhow!("open slab {path}: {e}"))?;
            if !slab.has_metadata_region() || slab.allocated_slots() > 0 {
                return Err(err);
            }
            if crate::volume::metav2::read_slab(&slab).await.ok().flatten().is_some() {
                return Err(err);
            }
            slabs.push((path.clone(), slab));
        }
        let slot = slabs[0].1.slot_size();
        if let Some((p, _)) = slabs.iter().find(|(_, s)| s.slot_size() != slot) {
            anyhow::bail!("slab {p} has another slot size than {}", slabs[0].0);
        }
        // As `open_slabs_on` opens an empty slab: a new array of its own, its
        // records written to it, so every later open names the same array.
        let mut mgr = VolumeManager::new(slot);
        let mut ids = Vec::new();
        for (path, slab) in slabs {
            ids.push(slab.slab_id());
            let role = slab.role();
            let array = RaidArrayId(uuid::Uuid::new_v4());
            mgr.attach_slab(array, slab)
                .await
                .map_err(|e| anyhow::anyhow!("attach slab {path}: {e}"))?;
            println!("Attached empty {role} slab {path} (freshly formatted, array {array})");
        }
        mgr.persist_to_slabs(ids);
        Ok(mgr)
    }

    /// `golden --from-volume` — a volume of a slab written out as a golden
    /// image (#87), with no engine running.
    async fn handle_golden_from_volume(
        slab_paths: &[String],
        meta: Option<&str>,
        volume: &str,
        out: &str,
        fsck: bool,
        seal: bool,
    ) -> anyhow::Result<()> {
        let mut mgr = open_slabs_and_restore(slab_paths, meta).await?;
        let id = resolve_boot_volume(&mgr, volume).await?;
        let dev = mgr.get_volume(&id).ok_or_else(|| anyhow::anyhow!("{volume} has no handle"))?;
        let fs = crate::fs::disk::probe(&dev).await;
        if fsck && fs.as_ref().is_some_and(|f| f.kind.starts_with("ext")) {
            let check = crate::fs::ext4::check(&dev).await?;
            if !check.is_clean() {
                let ex = crate::fs::ext4::explain(&dev, &check).await;
                for f in ex.findings.iter().take(GOLDEN_FINDINGS) {
                    tracing::warn!("{volume}: {f}");
                }
                anyhow::bail!(
                    "{volume} does not check out — {} problem(s): {}; not writing a golden every clone would inherit",
                    ex.findings.len(),
                    ex.summary()
                );
            }
            println!("  {volume}: checks out");
        }
        let written = crate::image::offline::export_volume(&dev, std::path::Path::new(out))
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        drop(dev);
        if seal && !mgr.is_sealed(&id) {
            mgr.seal_volume(id, fs).await.map_err(|e| anyhow::anyhow!("seal {volume}: {e}"))?;
            mgr.persist_checked()
                .await
                .map_err(|e| anyhow::anyhow!("{volume} sealed and its record did not reach the slab: {e}"))?;
            println!("  {volume}: sealed in the slab");
        }
        println!(
            "built: {out} ({}, {} of data) from {volume}",
            crate::mgmt::config::human_size(mgr.get_volume(&id).map(|d| d.capacity_bytes()).unwrap_or(0)),
            crate::mgmt::config::human_size(written)
        );
        Ok(())
    }

    /// `attach` — open a slab and export, or list, what is in it.
    ///
    /// Everything a node does with its storage happens through a volume it has
    /// already opened, which is fine until the node will not boot. Then the disk
    /// is a slab full of volumes and there is nothing that can look inside one:
    /// not `mount`, which sees an extent store rather than a filesystem, and not
    /// the engine, which only opens the volumes its own configuration names. This
    /// is the door — the same code paths the boot uses, pointed anywhere.
    #[cfg(target_os = "linux")]
    #[allow(clippy::too_many_arguments)]
    async fn handle_attach(
        slab_paths: &[String],
        meta: Option<&str>,
        volumes: &[String],
        all: bool,
        mount_at: Option<&str>,
        read_only: bool,
        force: bool,
    ) -> anyhow::Result<()> {
        use crate::drive::ublk::UblkServer;

        let mgr = open_slabs_and_restore(slab_paths, meta).await?;

        // Listing and attaching are the same command, because when a node will not
        // boot the first question is what is on the disk at all, and having to
        // know a volume's name before being allowed to ask is the wrong way round.
        let mut names = mgr.list_volumes().await;
        names.sort_by(|a, b| a.1.cmp(&b.1));

        if volumes.is_empty() && !all {
            println!("{} volume(s) in {}:", names.len(), slab_paths.join(", "));
            for (id, name, size, used) in &names {
                println!(
                    "  {:<28} {:>10} {:>10} mapped  {id}",
                    name,
                    crate::mgmt::config::human_size(*size),
                    crate::mgmt::config::human_size(*used),
                );
            }
            println!("\nAttach one with --volume <name>, or all of them with --all.");
            return Ok(());
        }

        let wanted: Vec<(crate::volume::VolumeId, String)> = if all {
            names.iter().map(|(id, n, ..)| (*id, n.clone())).collect()
        } else {
            let mut v = Vec::new();
            for sel in volumes {
                let id = resolve_boot_volume(&mgr, sel).await?;
                let name = names
                    .iter()
                    .find(|(i, ..)| *i == id)
                    .map(|(_, n, ..)| n.clone())
                    .unwrap_or_else(|| sel.clone());
                v.push((id, name));
            }
            v
        };

        // Whoever is already serving this volume is still serving it. Two writers
        // on one volume corrupt it, and the corruption is silent — each believes
        // its own copy-on-write mapping — so the check is on by default and the
        // override has to be typed.
        if !force && !read_only {
            let live = crate::drive::ublk::devices()?;
            let mut busy = Vec::new();
            for id in &live {
                if let Some(pid) = crate::drive::ublk::server_pid(*id)? {
                    if pid > 0 && pid != std::process::id() as i32 {
                        busy.push(format!("/dev/ublkb{id} (server {pid})"));
                    }
                }
            }
            if !busy.is_empty() {
                anyhow::bail!(
                    "this node is already serving {} — attaching writable would put two \
                     writers on one volume, which corrupts it silently. Use --ro to look, \
                     or --force if you know the other server is not touching what you want.",
                    busy.join(", ")
                );
            }
        }

        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut threads = Vec::new();
        let mut attached: Vec<(u32, String)> = Vec::new();
        let base = crate::drive::ublk::devices()?.into_iter().max().map_or(0, |m| m + 1);

        for (i, (id, name)) in wanted.iter().enumerate() {
            let Some(dev) = mgr.get_volume(id) else {
                eprintln!("  {name}: no such volume");
                continue;
            };
            let dev_id = base + i as u32;
            let rx = shutdown_rx.clone();
            let label = name.clone();
            let thread = std::thread::Builder::new()
                .name(format!("ublk-attach-{dev_id}"))
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime");
                    let server = UblkServer::new(dev).with_dev_id(dev_id);
                    if let Err(e) = rt.block_on(server.run(rx)) {
                        tracing::error!("attach {label} on /dev/ublkb{dev_id}: {e}");
                    }
                })?;
            threads.push(thread);
            attached.push((dev_id, name.clone()));
        }

        // Give the devices a moment to appear before anything tries to mount one.
        let ids: Vec<u32> = attached.iter().map(|(d, _)| *d).collect();
        let _ = tokio::task::spawn_blocking({
            let ids = ids.clone();
            move || crate::drive::ublk::wait_live(&ids, std::time::Duration::from_secs(30))
        })
        .await?;

        let mut mounted: Vec<String> = Vec::new();
        for (dev_id, name) in &attached {
            let path = format!("/dev/ublkb{dev_id}");
            match mount_at {
                None => println!("  {name:<28} {path}"),
                Some(dir) => {
                    let target = std::path::Path::new(dir).join(name);
                    std::fs::create_dir_all(&target)?;
                    match mount_volume(&path, &target, read_only) {
                        Ok(fs) => {
                            println!(
                                "  {name:<28} {path} -> {} ({fs}{})",
                                target.display(),
                                if read_only { ", ro" } else { "" }
                            );
                            mounted.push(target.to_string_lossy().into_owned());
                        }
                        // Not fatal, and worth being precise about: a volume that
                        // holds no filesystem is a perfectly good thing to attach,
                        // and the block device is still there to look at.
                        Err(e) => println!("  {name:<28} {path} (not mounted: {e})"),
                    }
                }
            }
        }

        println!("\nAttached {}. Ctrl+C to release.", attached.len());
        StopSignal::new()?.wait().await?;

        for m in mounted.iter().rev() {
            let c = std::ffi::CString::new(m.as_str()).unwrap_or_default();
            // SAFETY: unmounting a path this process mounted.
            if unsafe { libc::umount(c.as_ptr()) } != 0 {
                eprintln!("could not unmount {m}: {}", std::io::Error::last_os_error());
            }
        }
        let _ = shutdown_tx.send(true);
        let stuck = join_ublk_threads(threads, std::time::Duration::from_secs(10));
        if stuck > 0 {
            eprintln!("WARNING: {stuck} ublk export(s) did not finish their teardown");
        }
        // What was written allocated slots; the records naming them go back
        // to the slab, so the next open (a `golden --from-volume`, #87) reads
        // the maps rather than reconciling them from the slot tables.
        if !read_only {
            if let Err(e) = mgr.persist_checked().await {
                eprintln!("WARNING: the volume records were not written back to the slab: {e}");
            }
        }
        Ok(())
    }

    /// Mount a block device without being told what is on it.
    ///
    /// There is no `blkid` here and no reason to need one: the kernel refuses a
    /// filesystem it does not recognise, so trying the handful this node can
    /// produce and reporting which one worked is both the probe and the mount.
    #[cfg(target_os = "linux")]
    fn mount_volume(
        dev: &str,
        target: &std::path::Path,
        read_only: bool,
    ) -> anyhow::Result<&'static str> {
        let src = std::ffi::CString::new(dev)?;
        let dst = std::ffi::CString::new(target.to_string_lossy().as_ref())?;
        let flags = if read_only { libc::MS_RDONLY } else { 0 };
        let mut last = 0;
        for fs in ["ext4", "erofs", "vfat", "xfs", "ext2"] {
            let t = std::ffi::CString::new(fs)?;
            // SAFETY: all four pointers are valid NUL-terminated strings.
            let rc = unsafe {
                libc::mount(src.as_ptr(), dst.as_ptr(), t.as_ptr(), flags, std::ptr::null())
            };
            if rc == 0 {
                return Ok(fs);
            }
            last = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        }
        anyhow::bail!("no filesystem the kernel recognises ({})", std::io::Error::from_raw_os_error(last))
    }

    #[cfg(not(target_os = "linux"))]
    #[allow(clippy::too_many_arguments)]
    async fn handle_attach(
        _slab_paths: &[String],
        _meta: Option<&str>,
        _volumes: &[String],
        _all: bool,
        _mount_at: Option<&str>,
        _read_only: bool,
        _force: bool,
    ) -> anyhow::Result<()> {
        anyhow::bail!("attach exports volumes through ublk, which is Linux-only")
    }

    /// Whether [`seed_data_half`] runs without being asked.
    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SeedWhen {
        /// The data slab was laid this boot and its records are routed to it.
        Always,
        /// Only with `STORMBLOCK_SEED_DATA` set.
        Asked,
    }

    /// Take the local disk for this boot: lay it (or update its system half),
    /// register its slabs with `mgr` and seed the data half (#118). `boot-local`
    /// calls it before exporting anything; a test drives it the same way (#239).
    ///
    /// `Ok(None)`: the disk already holds everything this boot would copy.
    #[cfg(all(target_os = "linux", test))]
    pub(crate) async fn take_local_disk(
        mgr: &mut crate::volume::VolumeManager,
        disk: &str,
        local_tier: &str,
        local_disk_force: bool,
    ) -> anyhow::Result<Option<crate::drive::handover::FlowOver>> {
        Ok(take_local_disk_for(mgr, disk, local_tier, local_disk_force, None).await?.0)
    }

    /// The "already up to date" test of [`take_local_disk_for`]: the system half
    /// holds every volume this boot would copy, by id. Never with
    /// `STORMBLOCK_RELAY_SYSTEM_HALF=1` (#244), which the caller checks first.
    fn holds_everything(want: &std::collections::HashSet<uuid::Uuid>, have: &std::collections::HashSet<uuid::Uuid>) -> bool {
        !want.is_empty() && want.iter().all(|id| have.contains(id))
    }

    /// [`take_local_disk`], naming the release's root volume (`root`), whose
    /// `/etc/stormblock/data-volumes` and `/etc/os-release` an install over a
    /// node's disk reads (#311). Also returns what the install did with the
    /// node's data half, when it kept one.
    #[cfg(target_os = "linux")]
    pub(crate) async fn take_local_disk_for(
        mgr: &mut crate::volume::VolumeManager,
        disk: &str,
        local_tier: &str,
        local_disk_force: bool,
        root: Option<&str>,
    ) -> anyhow::Result<(Option<crate::drive::handover::FlowOver>, Option<crate::image::install::Report>)> {
        take_local_disk_paired(mgr, disk, local_tier, local_disk_force, root, &[], &[]).await
    }

    /// [`take_local_disk_for`], `disk` being one drive of a system pair
    /// (#350): the other drive's data slabs (`twin_data`) are part of the
    /// node's data half, its system slab (`twin_system`) is laid again.
    #[cfg(target_os = "linux")]
    async fn take_local_disk_paired(
        mgr: &mut crate::volume::VolumeManager,
        disk: &str,
        local_tier: &str,
        local_disk_force: bool,
        root: Option<&str>,
        twin_data: &[crate::drive::slab::SlabId],
        twin_system: &[crate::drive::slab::SlabId],
    ) -> anyhow::Result<(Option<crate::drive::handover::FlowOver>, Option<crate::image::install::Report>)> {
        let tier = parse_tier(local_tier).map_err(|e| anyhow::anyhow!("{e}"))?;
        let dest_dev: Arc<dyn BlockDevice> =
            open_storage(disk).await?;
        let mut layout =
            crate::image::local::LocalLayout::for_drive(dest_dev.capacity_bytes());
        layout.slot_size = mgr.slot_size();
        layout.tier = tier;
        // The table in the drive's own sector size: firmware parses a GPT
        // in the medium's block size, and `FileDevice` reports 4096 for
        // every drive (#123). A file has none, and follows the device.
        layout.lba = crate::drive::filedev::logical_sector_size(disk);

        // **A drive that is already this node's is updated, not replaced.**
        //
        // A reinstall is "boot a fresh image and flow over onto the disk
        // the last install used", and that disk carries two things: the
        // goldens, which this boot exists to replace, and the data slab,
        // which holds the node's CA key and its ServiceAccount signing key
        // and cannot be made again. Laying a fresh table destroys the
        // second to refresh the first; refusing the drive leaves the node
        // running from the appliance for the rest of its life. Neither is
        // an install.
        //
        // The partition types say which half is which — that is what they
        // are for (#88) — so the system half is formatted afresh, the data
        // half is opened and left alone, and the node boots normally with
        // the identity it already had. No force, because nothing is
        // destroyed that an install is not meant to destroy.
        //
        // **Force or not** (#311, owner 2026-10-06: an install never wipes data;
        // only the system half of the system drive). `--local-disk-force` still
        // answers for a drive whose data slab is not part of a node layout (an
        // abandoned install), never for a node's data half.
        // A node table whose data partitions hold no slab at all (#346): a
        // zeroed disk that kept its backup table, or a lay cut off before its
        // data slab was formatted. There is nothing in them to keep, so the
        // drive is laid fresh, both halves. A data slab that is there (its
        // magic present) and does not open is still refused below, and named;
        // a data partition that cannot be read is refused here.
        let data_half = crate::image::local::node_data_half_present(&dest_dev)
            .await
            .map_err(|e| anyhow::anyhow!("not installing over {disk}: its data partition cannot be read: {e}"))?;
        if data_half == Some(false) {
            println!(
                "Flow-over: {disk} carries a node table, but no slab is in its data partition \
                 (no slab magic): nothing to keep — laying both halves fresh (#346)"
            );
        }
        if data_half == Some(true) {
            // **And if it is already up to date, do nothing at all.**
            //
            // A node that netboots regularly would otherwise reformat its
            // own system half and re-copy every golden on every boot —
            // destroying a working local half to rebuild the same bytes,
            // and running from the appliance for the minutes that takes,
            // each time.
            //
            // By volume id, which is what a migration preserves: the
            // flow-over moves a volume's extents, it does not make a new
            // volume, so a system half that has already had this image
            // flowed onto it holds the same ids. A new build makes new
            // volumes and this comes out false, which is what should
            // happen.
            //
            // Conservative in the direction that costs least: a wrong
            // "not up to date" reformats and re-copies, which is wasteful;
            // a wrong "up to date" leaves the node booting from the
            // appliance. Neither loses anything, and only a superset
            // counts as up to date.
            let want: std::collections::HashSet<uuid::Uuid> = mgr
                .list_volumes()
                .await
                .into_iter()
                .map(|(id, ..)| id.0)
                .collect();
            let have = crate::image::local::system_slab_volumes(&dest_dev)
                .await
                .unwrap_or(None);
            // And only a disk that can boot on its own counts: one laid
            // before local boot existed holds every golden and has no
            // boot area, and the shortcut would leave it that way (#123).
            let boot_ready =
                crate::image::local::boot_ready(&dest_dev, &layout).await;
            // The boot already tried this disk and its root would not come up
            // (#244): `/init` says so, and the system half is laid again from
            // the image whatever the ids say — the same ids over broken bytes
            // are what sent it here. The data half is kept as in any install.
            let relay = std::env::var("STORMBLOCK_RELAY_SYSTEM_HALF").is_ok_and(|v| v.trim() == "1");
            if relay {
                println!(
                    "Flow-over: {disk}'s own root did not come up this boot — laying its system \
                     half again from the image, whatever it holds (#244)"
                );
            }
            if !boot_ready {
                println!(
                    "Flow-over: {disk} has no room to boot on its own (no boot area, or a \
                     table firmware cannot read) — laying the system half again"
                );
            }
            if let Some(have) = have.filter(|_| boot_ready && !relay) {
                if holds_everything(&want, &have) {
                    println!(
                        "Flow-over: {disk} already holds all {} volume(s) this boot would \
                         copy — nothing to do",
                        want.len()
                    );
                    println!(
                        "Flow-over: leaving it as it stands; the node boots from it next \
                         time, which is what the local-slab probe is for."
                    );
                    return Ok((None, None));
                }
                let missing = want.iter().filter(|id| !have.contains(id)).count();
                println!(
                    "Flow-over: {disk} holds {} of the {} volume(s) this boot carries; {} \
                     to copy",
                    want.len() - missing,
                    want.len(),
                    missing
                );
            }
            println!(
                "Flow-over: {disk} is already this node's — replacing the system half, \
                 keeping the data half (#311)"
            );
            // Everything that can refuse, before anything is written: the data
            // half's records must read and every leg they name must be in it.
            let release: std::collections::HashSet<String> =
                mgr.list_volumes().await.into_iter().map(|(_, n, _, _)| n).collect();
            let mut plan = crate::image::install::plan_paired(&dest_dev, None, &release, twin_data, twin_system)
                .await
                .map_err(|e| anyhow::anyhow!("not installing over {disk}, its data half untouched: {e}"))?;
            // What the node made in the system half is carried into the data
            // half first (#349): an install drops old system volumes, never a
            // partner's or a user's. Then the data half is planned again with
            // them in it.
            let mut carried = Vec::new();
            if !plan.carry.is_empty() {
                carried = crate::image::install::carry(&dest_dev, &plan)
                    .await
                    .map_err(|e| anyhow::anyhow!("not installing over {disk}: carrying the node's volumes out of the system half: {e}"))?;
                for c in &carried {
                    println!("Install: {c} — the node's, with extents in the system half: carried into the data half (#349, #369)");
                }
                plan = crate::image::install::plan_paired(&dest_dev, None, &release, twin_data, twin_system)
                    .await
                    .map_err(|e| anyhow::anyhow!("not installing over {disk}, its data half untouched: {e}"))?;
            }
            for d in &plan.dropped {
                println!("Install: {d} — the old release's, not in this one: dropped with the system half (#349)");
            }
            if let Some(line) = plan.system_relaid_line(disk) {
                println!("{line}");
                tracing::warn!("{line}");
            }
            // Said once a slab, not once an extent at every restore (#451).
            for (slab, held) in &plan.missing {
                let extents: usize = held.iter().map(|(_, n)| n).sum();
                let names: Vec<&str> = held.iter().map(|(n, _)| n.as_str()).collect();
                println!(
                    "Install: FINDING: {disk}'s data half records {extents} extent(s) of {} volume(s) on slab {}, \
                     which is in neither half of this disk: an earlier boot's appliance clone, its flow-over \
                     cut short. The release's own are taken from this release; anything else stops the \
                     install. {}",
                    held.len(),
                    slab.0,
                    names.join(", ")
                );
            }
            // Room for what the release brings into the data half (#172): the
            // node's data stays and the release's data volumes flow in beside
            // it. Laid without room, the flow-over stops on a full slab, and
            // after a power cycle every new write on the node fails (pvetest2,
            // 12.06 over 12.03: fastetcd read-only). Refused here, nothing
            // written, the node running from the appliance.
            {
                // The distinct data-half slots of the release's volumes the
                // node does not already hold (a reinstall of the same release
                // shares ids with it, #244, and those do not flow).
                let node_ids: std::collections::HashSet<crate::volume::VolumeId> =
                    plan.volumes.iter().map(|(id, _, _)| *id).collect();
                let data_slabs: std::collections::HashMap<crate::drive::slab::SlabId, u64> = mgr
                    .registry()
                    .read()
                    .await
                    .iter()
                    .filter(|(_, s)| s.is_data())
                    .map(|(id, s)| (*id, s.slot_size()))
                    .collect();
                let ids: Vec<crate::volume::VolumeId> = mgr
                    .list_volumes()
                    .await
                    .into_iter()
                    .map(|(id, _, _, _)| id)
                    .filter(|id| !node_ids.contains(id))
                    .collect();
                let _pin = crate::volume::gem::pin_resident(mgr.gem())
                    .await
                    .map_err(|e| anyhow::anyhow!("not installing over {disk}: loading the release's extent maps: {e}"))?;
                let mut slots: std::collections::HashSet<(crate::drive::slab::SlabId, u64)> = Default::default();
                {
                    let g = mgr.gem().read().await;
                    for id in &ids {
                        if let Some(m) = g.get_volume_map(id) {
                            for leg in m.all_legs() {
                                if data_slabs.contains_key(&leg.slab_id) {
                                    slots.insert((leg.slab_id, leg.slot_idx));
                                }
                            }
                        }
                    }
                }
                drop(_pin);
                let mut need: std::collections::BTreeMap<u64, u64> = Default::default();
                for (slab, _) in &slots {
                    *need.entry(data_slabs[slab]).or_default() += 1;
                }
                let free = crate::image::install::data_half_free(&dest_dev)
                    .await
                    .map_err(|e| anyhow::anyhow!("not installing over {disk}, its data half untouched: {e}"))?;
                if let Some(why) = crate::image::install::short_of_room(&need, &free) {
                    println!("Install: REFUSED over {disk}: {why}");
                    anyhow::bail!("not installing over {disk}, its data half untouched: {why}");
                }
            }
            let policy = match root {
                Some(r) => crate::image::stage::read_policy(mgr, r).await.unwrap_or_else(|e| {
                    println!("Install: the release's {} not read ({e}); every data volume is kept", crate::image::stage::POLICY_FILE);
                    Default::default()
                }),
                None => Default::default(),
            };
            let version = match root {
                Some(r) => match mgr.find_volume(r).await.and_then(|id| mgr.get_volume(&id)) {
                    Some(dev) => crate::fs::files::read_file(&dev, "/etc/os-release")
                        .await
                        .ok()
                        .and_then(|b| crate::image::install::version_id(&b)),
                    None => None,
                },
                None => None,
            }
            .unwrap_or_else(|| "new".into());
            let previous = match root {
                Some(r) => volume_file_on_slabs(&[disk.to_string()], r, "/etc/os-release")
                    .await
                    .ok()
                    .and_then(|b| crate::image::install::version_id(&b)),
                None => None,
            }
            .unwrap_or_else(|| "previous".into());
            println!(
                "Install: {previous} → {version} on {disk}: {} volume(s) in the data half, kept",
                plan.volumes.len()
            );
            let laid = crate::image::local::update_system_slab(dest_dev, &layout)
                .await
                .map_err(|e| anyhow::anyhow!("updating the system slab on {disk}: {e}"))?;
            let data_id = laid.data.slab_id();
            let system_id = laid.system.slab_id();
            let bulk_id = laid.bulk.as_ref().map(|b| b.slab_id());
            println!(
                "Flow-over: {disk} updated — data slab {data_id} kept ({}), system slab \
                 {system_id} replaced ({})",
                crate::mgmt::config::human_size(laid.data_bytes),
                crate::mgmt::config::human_size(laid.system_bytes),
            );
            mgr.registry().write().await.add(laid.system);
            // The node's data half, adopted: its records into this manager, and
            // each name the release also uses settled by the release's policy.
            let mut report =
                crate::image::install::adopt(mgr, laid.data, laid.bulk, &plan, &policy, &version, &previous)
                    .await
                    .map_err(|e| anyhow::anyhow!("keeping the data half on {disk}: {e}"))?;
            report.carried = carried;
            for k in &report.kept {
                println!("Install: {k} — the node's, kept");
            }
            for r in &report.relaid {
                println!("Install: {r} — the release's golden, recorded half-moved in the data half: taken whole from this release (#451)");
            }
            for d in &report.release_dropped {
                println!("Install: {d} — the old release's, recorded in the data half: re-laid with the system half (#369)");
            }
            for (n, to) in &report.aside {
                println!("Install: {n} — the release's from now on; the node's kept as {to}");
            }
            for m in &report.migrations {
                println!("Install: {} — to migrate from {} with {} (stormupdate runs it)", m.volume, m.node_volume, m.hook);
            }
            // The records go where the extents go, now that this manager holds
            // the data half's own records as well as the release's: a persist
            // writes both, and replaces nothing it did not read.
            let mut first = vec![data_id, system_id];
            first.extend(bulk_id);
            mgr.keep_metadata_in_first(&first);
            mgr.persist().await;
            // What the release keeps of its own data half (volumes it adds, ones
            // it replaces, its blanks) moves onto this disk in the background, as
            // on a fresh install (#285).
            let flow = crate::drive::handover::FlowOver {
                disk: disk.to_string(),
                system_slab: system_id.0.to_string(),
                data_slab: data_id.0.to_string(),
                data_flow: true,
                bulk_slab: bulk_id.map(|b| b.0.to_string()),
                data_disk: None,
                twin: None,
                legs: Vec::new(),
                leg_disks: Vec::new(),
            };
            println!(
                "Flow-over: {disk} is laid out and handed to the engine that adopts this boot"
            );
            return Ok((Some(flow), Some(report)));
        }

        // The target is about to be formatted. An operator supplies a path,
        // and a path proves nothing about what is on the device — so ask the
        // device (#88). A reinstall is exactly "boot a fresh image and flow
        // over onto the disk the previous install was on", and that disk is
        // where this node's CA and its ServiceAccount signing key live.
        if let Some(what) = data_slab_on(disk).await? {
            // The override exists because the guard cannot tell a live
            // identity from a dead one.
            //
            // A drive carrying a data slab from an install that was
            // abandoned — interrupted mid-migration, corrupted, replaced
            // — looks exactly like a drive carrying the identity of a
            // node that is running. The guard refuses both, forever, and
            // no sequence of boots recovers the drive: zeroing a header
            // is not something a node does to itself, and every policy
            // the survey offers is still refused right here.
            //
            // `--local-disk-force` is that sequence, and it is
            // deliberately not a policy. `assimilate=any` is a statement
            // about a fleet; this is a statement about one drive that
            // somebody has looked at. It names what it destroys first.
            if !local_disk_force {
                anyhow::bail!(
                    "refusing to format {disk} for flow-over: {what}. That partition holds \
                     this node's identity — its CA key and its ServiceAccount signing key — \
                     and nothing can mint it again. Point --local-disk at the system \
                     partition, at a drive that carries no data slab, or pass \
                     --local-disk-force if that identity is spent and you mean to destroy it"
                );
            }
            println!("Flow-over: {what} — destroying it, as --local-disk-force was given.");
            tracing::warn!("flow-over: --local-disk-force overrides the identity guard: {what}");
        }
        // Both halves, each onto a slab of its own role.
        //
        // This formatted the whole device as one slab — which takes
        // `SlabRole`'s default, System — and then drained only the non-data
        // slabs onto it. So the goldens came local and the *writes* did not:
        // every log line, every claim and every byte of `stormcos-state`
        // still landed in a clone on the appliance, for the life of the node.
        // One node can afford that. Twenty write to one appliance.
        //
        // The layout is the image's own, for the image's own reason: an
        // install replaces the system end and leaves the data end alone, and
        // the two are told apart from the partition table (#88).
        let laid = crate::image::local::lay_node_slabs(dest_dev, &layout)
            .await
            .map_err(|e| anyhow::anyhow!("laying slabs on {disk}: {e}"))?;
        let data_id = laid.data.slab_id();
        let system_id = laid.system.slab_id();
        let bulk_id = laid.bulk.as_ref().map(|b| b.slab_id());
        println!(
            "Flow-over: {disk} laid out — data slab {data_id} ({}), system slab {system_id} ({}){}",
            crate::mgmt::config::human_size(laid.data_bytes),
            crate::mgmt::config::human_size(laid.system_bytes),
            match bulk_id {
                Some(b) => format!(", bulk slab {b} ({}, 8 MiB extents)", crate::mgmt::config::human_size(laid.bulk_bytes)),
                None => String::new(),
            },
        );

        // The system half only, and not from here. **Do not migrate a
        // live data slab, and do not migrate anything from a process
        // that is about to be killed.**
        //
        // Migrating the data slab was tried on hardware and it corrupts:
        // the flow-over moves extents out from under mounted, actively
        // written filesystems, and the data slab is exactly the half
        // being written — logs, state, claims. Within a minute the node
        // reported
        //
        //   EXT4-fs error (device ublkb26): __ext4_find_entry:
        //       checksumming directory block 0
        //   capturing state: no ext2/3/4 superblock found (magic 0x0000)
        //
        // and stormdrive was in a restart loop. Goldens survive it
        // because nothing writes to them; a data volume does not.
        //
        // Migrating the *system* half from here is safe and still wrong,
        // because this process does not live long enough to finish. It is
        // the initramfs engine: twenty-six seconds after it laid these
        // slabs the successor adopted its ublk devices, and `switch_root`
        // had already deleted the filesystem its binary came from. The
        // copy is minutes. Every run of it was killed part-way, leaving a
        // slab that is real, incomplete and unable to boot the node —
        // which is precisely the shape the local-slab probe now has to
        // reject on the next boot.
        //
        // So the long-lived process does the long-running job. This lays
        // the structure, which is fast and bounded, and writes down what
        // it laid; the engine that adopts the devices moves the extents
        // at its leisure and is still there when they land.
        let mut flow = crate::drive::handover::FlowOver {
            disk: disk.to_string(),
            system_slab: system_id.0.to_string(),
            data_slab: data_id.0.to_string(),
            data_flow: false,
            bulk_slab: bulk_id.map(|b| b.0.to_string()),
            data_disk: None,
            twin: None,
            legs: Vec::new(),
            leg_disks: Vec::new(),
        };
        {
            let mut reg = mgr.registry().write().await;
            reg.add(laid.data);
            reg.add(laid.system);
            if let Some(b) = laid.bulk {
                reg.add(b);
            }
        }
        // **The records go where the extents go.** The slabs just laid
        // keep metadata of their own, and this manager was only ever
        // writing into the slabs it opened, which are the appliance
        // clone's. So a seeded data half had its extents on the drive and
        // its records on a clone the next boot never attaches, and the
        // engine that adopted the boot died on
        //
        //   Error: volume 'stormcert-data' not found in slab metadata
        //
        // Safe here, and only here: both slabs were formatted a moment
        // ago and hold nothing a persist could overwrite. The update path
        // above keeps a data slab that holds this node's records, and
        // writing this manager's view of it would replace them.
        let mut first = vec![data_id, system_id];
        first.extend(bulk_id);
        mgr.keep_metadata_in_first(&first);
        // **The data half moves in the background** (#285), like the system
        // half: the engine that adopts this boot empties the appliance's data
        // slabs into this one after the goldens, while the volumes on them are
        // mounted and written. Seeding it here, before anything is exported,
        // held the whole boot: 166 s of the Dell's 352 s install (11.79). It was
        // done here because moving a written slab corrupted it — the race the
        // slot fence closed (#239) — and the sources are quarantined from the
        // handover on, so a write to an extent still on the appliance goes to
        // this disk and the flow-over leaves it be. `STORMBLOCK_SEED_DATA_SYNC`
        // seeds it here, as before.
        if std::env::var_os("STORMBLOCK_SEED_DATA_SYNC").is_some() {
            seed_data_half(mgr, data_id, disk, SeedWhen::Always).await?;
        } else {
            flow.data_flow = true;
            println!(
                "Flow-over: the data half moves onto {disk} in the background, after the system half (#285)"
            );
        }
        println!(
            "Flow-over: {disk} is laid out and handed to the engine that adopts this boot"
        );
        Ok((Some(flow), None))
    }

    /// Put the writable half on the local disk, **now**, before anything is
    /// exported.
    ///
    /// The flow-over moves the goldens and deliberately does not move the data
    /// slab, because migrating a slab while a filesystem on it is being written
    /// corrupts it — tried on hardware, and within a minute the node reported
    /// `EXT4-fs error (device ublkb26): __ext4_find_entry: checksumming directory
    /// block 0` with its state store's superblock gone. That reasoning is sound
    /// and it left a hole: the data half was then never populated at all, so a
    /// drive that had flowed over held `stormpump` and every golden and none of
    /// `stormcert-data`, `stormcos-state`, `registry-data` or the logs. The node
    /// attached its own disk, restored 75 volumes, dropped 5712 extent mappings
    /// pointing into the appliance's slabs, and died on
    ///
    /// ```text
    /// Error: volume 'stormcert-data' not found in slab metadata
    /// ```
    ///
    /// The window where copying it *is* safe is this one. `boot-local` has
    /// attached the slabs and resolved the volumes, and it has not exported a
    /// single ublk device yet — so nothing is mounted, no filesystem is open, and
    /// not one byte has been written to any of these volumes this boot. It is the
    /// same argument the migration comment already makes for where the writable
    /// volumes belong; this is that place.
    ///
    /// Synchronous on purpose. It is the difference between a node that boots from
    /// its own disk next time and one that asks the appliance forever, and it is
    /// bounded — the data half is logs and state, not goldens.
    ///
    /// **Only into an empty data half.** A data slab that holds volumes holds this
    /// node's identity, and copying over it would destroy a CA key that cannot be
    /// minted again. Empty is the whole test, and it is asked of the drive rather
    /// than assumed from which code path got here.
    /// Take the node's drives for this boot (#402): [`take_local_disk_for`]
    /// when one drive carries both halves; with `system_disk` another drive,
    /// the system half goes there and the data half stays on (or is laid on)
    /// `disk`, see [`take_split`].
    #[cfg(target_os = "linux")]
    pub(crate) async fn take_local_disks(
        mgr: &mut crate::volume::VolumeManager,
        disk: &str,
        system_disk: Option<&str>,
        pair_disk: Option<&str>,
        local_tier: &str,
        local_disk_force: bool,
        root: Option<&str>,
    ) -> anyhow::Result<(Option<crate::drive::handover::FlowOver>, Option<crate::image::install::Report>)> {
        if let Some(b) = pair_disk.filter(|b| *b != disk) {
            return take_pair(mgr, disk, b, local_tier, local_disk_force, root).await;
        }
        match system_disk.filter(|s| *s != disk) {
            None => take_local_disk_for(mgr, disk, local_tier, local_disk_force, root).await,
            Some(sys) => take_split(mgr, disk, sys, local_tier, local_disk_force, root).await,
        }
    }

    /// A system pair (#350): `a` and `b` each laid as a whole node disk (boot
    /// area, system slab, data slab), their data slabs naming each other in
    /// their headers. The drive that already holds this node's data half is
    /// taken as [`take_local_disk_for`] takes one (an install over it keeps
    /// the data half); the other is laid fresh, or, when the two are already
    /// this node's pair, has its system half laid again and its data half
    /// kept. Both registered with `mgr`; the successor moves both halves onto
    /// the first drive and then mirrors every volume onto the second
    /// ([`pair_up`]). Everything that can refuse before anything is written.
    #[cfg(target_os = "linux")]
    pub(crate) async fn take_pair(
        mgr: &mut crate::volume::VolumeManager,
        a: &str,
        b: &str,
        local_tier: &str,
        local_disk_force: bool,
        root: Option<&str>,
    ) -> anyhow::Result<(Option<crate::drive::handover::FlowOver>, Option<crate::image::install::Report>)> {
        use crate::drive::slab::{SlabId, SlabRole};
        use crate::image::{local, partner};
        let tier = parse_tier(local_tier).map_err(|e| anyhow::anyhow!("{e}"))?;
        let a_dev: Arc<dyn BlockDevice> = open_storage(a).await?;
        let b_dev: Arc<dyn BlockDevice> = open_storage(b).await?;
        let node_half = |dev: Arc<dyn BlockDevice>, path: String| async move {
            local::node_data_half_present(&dev)
                .await
                .map(|h| h == Some(true))
                .map_err(|e| anyhow::anyhow!("not installing a pair over {path}: its data partition cannot be read: {e}"))
        };
        let a_node = node_half(a_dev.clone(), a.to_string()).await?;
        let b_node = node_half(b_dev.clone(), b.to_string()).await?;
        let (a_seen, b_seen) = (partner::seen_on(&a_dev).await, partner::seen_on(&b_dev).await);
        let paired = a_node && b_node && partner::pairs(&a_seen, &b_seen);
        if a_node && b_node && !paired {
            anyhow::bail!(
                "{a} and {b} each carry a node's data half and are not each other's pair: not installing \
                 a system pair over two installs (nothing written). Release one of them first"
            );
        }
        // The drive that keeps the node goes first: its data half is what an
        // install over it adopts.
        let (first, second, second_seen) = if b_node && !a_node { (b, a, a_seen) } else { (a, b, b_seen) };
        let second_dev: Arc<dyn BlockDevice> = if first == a { b_dev } else { a_dev };
        if !paired {
            if let Some(what) = data_slab_on(second).await? {
                if !local_disk_force {
                    anyhow::bail!("refusing to lay {second} as the second drive of a system pair: {what}");
                }
                println!("Install: {what} — destroying it, as --local-disk-force was given (#350)");
            }
        }
        let twin_data: Vec<SlabId> = if paired {
            second_seen.iter().filter(|s| s.role == SlabRole::Data).map(|s| s.id).collect()
        } else {
            Vec::new()
        };
        let twin_system: Vec<SlabId> = if paired {
            second_seen.iter().filter(|s| s.role != SlabRole::Data).map(|s| s.id).collect()
        } else {
            Vec::new()
        };
        println!(
            "Install: a system pair (#350): {first} and {second}, each a whole node disk; every volume mirrored \
             across them once the flow-over is done{}",
            if paired { " (already this node's pair: both system halves laid again, both data halves kept)" } else { "" }
        );
        // The pair made whole before anything is read for the install: a
        // volume with a leg on one drive only (made while the other was away)
        // is mirrored onto both, so the first drive's records name every
        // volume of the node and the install keeps them all.
        if paired {
            let (both, _) = open_slabs_resuming(&[first.to_string(), second.to_string()], None, false)
                .await
                .map_err(|e| anyhow::anyhow!("not installing over the pair: its slabs do not open together: {e}"))?;
            let (both, r) = crate::pair::pair_up(both).await;
            if r.legs_added > 0 || !r.is_whole() {
                say_pair(second, &r);
            }
            drop(both);
            if !r.is_whole() {
                anyhow::bail!(
                    "not installing over the pair {first} + {second} (nothing written): it is not whole ({} problem(s), \
                     above)",
                    r.problems.len()
                );
            }
        }
        let (flow, report) = take_local_disk_paired(mgr, first, local_tier, local_disk_force, root, &twin_data, &twin_system).await?;
        let Some(mut flow) = flow else {
            // The first drive holds everything already; the pair is kept by
            // the re-pairing at the next start.
            println!("Install: {first} is current; {second} is left as it is (re-paired at start, #350)");
            return Ok((None, report));
        };
        let mut layout = local::LocalLayout::for_drive(second_dev.capacity_bytes());
        layout.slot_size = mgr.slot_size();
        layout.tier = tier;
        layout.lba = crate::drive::filedev::logical_sector_size(second);
        let mut laid = if paired {
            local::update_system_slab(second_dev, &layout)
                .await
                .map_err(|e| anyhow::anyhow!("updating the system slab on {second}: {e}"))?
        } else {
            local::lay_node_slabs(second_dev, &layout).await.map_err(|e| anyhow::anyhow!("laying slabs on {second}: {e}"))?
        };
        let first_data = SlabId(
            uuid::Uuid::parse_str(&flow.data_slab).map_err(|e| anyhow::anyhow!("the flow-over's data slab: {e}"))?,
        );
        let first_system = SlabId(
            uuid::Uuid::parse_str(&flow.system_slab).map_err(|e| anyhow::anyhow!("the flow-over's system slab: {e}"))?,
        );
        let (bd, bs, bb) = (laid.data.slab_id(), laid.system.slab_id(), laid.bulk.as_ref().map(|s| s.slab_id()));
        laid.data
            .set_partner(Some(first_data))
            .await
            .map_err(|e| anyhow::anyhow!("pairing {second}'s data slab: {e}"))?;
        {
            let mut reg = mgr.registry().write().await;
            if let Some(d) = reg.get_mut(&first_data) {
                d.set_partner(Some(bd)).await.map_err(|e| anyhow::anyhow!("pairing {first}'s data slab: {e}"))?;
            }
            // A kept data half is already registered when an install over the
            // first drive adopted it with its records naming these slabs.
            if reg.get(&bd).is_none() {
                reg.add(laid.data);
            }
            reg.add(laid.system);
            if let Some(b) = laid.bulk {
                if reg.get(&b.slab_id()).is_none() {
                    reg.add(b);
                }
            }
        }
        let mut first_ids = vec![first_data, first_system, bd, bs];
        first_ids.extend(bb);
        mgr.keep_metadata_in_first(&first_ids);
        mgr.persist().await;
        println!(
            "Install: {second} laid as the pair's second drive — data slab {bd} (partner of {first_data}), system slab {bs}"
        );
        flow.twin = Some(crate::drive::handover::Twin {
            disk: second.to_string(),
            system_slab: bs.0.to_string(),
            data_slab: bd.0.to_string(),
            bulk_slab: bb.map(|b| b.0.to_string()),
        });
        Ok((Some(flow), report))
    }

    /// Move this node's system off the drive `from` onto `to` (#350,
    /// stormdrive's `move-system`), live: `to` laid as a whole node disk, both
    /// halves moved onto it extent by extent as a flow-over moves them (each
    /// extent fenced, read back), the boot area copied, the old drive's slabs
    /// let go, and a pointer left in their headers to where the system went:
    /// a boot from the old drive follows it and asks for the BIOS boot order.
    /// One drive of a system pair moves the same way, its partner kept. `from`
    /// may be left out on a node with one drive.
    #[cfg(target_os = "linux")]
    pub(crate) async fn system_move(
        state: &Arc<crate::mgmt::AppState>,
        from: Option<&str>,
        to: &str,
        force: bool,
    ) -> anyhow::Result<crate::pair::MoveReport> {
        use crate::drive::slab::{SlabId, SlabRole};
        use crate::image::{local, partner};
        // The node's own drives, by disk: their slabs and roles.
        let mut disks: std::collections::BTreeMap<String, Vec<(SlabId, SlabRole, Option<SlabId>)>> = Default::default();
        {
            let reg = state.slab_registry.read().await;
            for (id, s) in reg.iter() {
                if matches!(s.device().device_type(), crate::drive::DriveType::NvmeTcp | crate::drive::DriveType::Iscsi) {
                    continue;
                }
                disks.entry(s.device().drive_id().path.clone()).or_default().push((*id, s.role(), s.partner()));
            }
        }
        let with_system: Vec<&String> =
            disks.iter().filter(|(_, v)| v.iter().any(|(_, r, _)| *r == SlabRole::System)).map(|(d, _)| d).collect();
        let from: String = match from {
            Some(f) => {
                if !disks.contains_key(f) {
                    anyhow::bail!("{f} is not one of this node's drives ({})", disks.keys().cloned().collect::<Vec<_>>().join(", "));
                }
                f.to_string()
            }
            None => match with_system.as_slice() {
                [one] => (*one).clone(),
                [] => anyhow::bail!("this node runs from no drive of its own: nothing to move"),
                many => anyhow::bail!(
                    "this node's system is on {} drives (a pair): name the one to move with `from`",
                    many.iter().map(|d| d.as_str()).collect::<Vec<_>>().join(", ")
                ),
            },
        };
        if disks.contains_key(to) {
            anyhow::bail!("{to} is already one of this node's drives");
        }
        let old = disks.remove(&from).unwrap_or_default();
        let old_system: Vec<SlabId> = old.iter().filter(|(_, r, _)| *r == SlabRole::System).map(|(i, _, _)| *i).collect();
        let old_data: Vec<SlabId> = old.iter().filter(|(_, r, _)| *r == SlabRole::Data).map(|(i, _, _)| *i).collect();
        let partner_of_old: Option<SlabId> = old.iter().filter(|(_, r, _)| *r == SlabRole::Data).find_map(|(_, _, p)| *p);
        if old_system.is_empty() && old_data.is_empty() {
            anyhow::bail!("{from} carries none of this node's slabs");
        }
        if let Some(what) = data_slab_on(to).await? {
            if !force {
                anyhow::bail!("refusing to move the system onto {to}: {what}");
            }
            println!("System move: {what} — destroying it, as force was given (#350)");
        }
        let to_dev: Arc<dyn BlockDevice> = open_storage(to).await?;
        let (slot, tier) = {
            let reg = state.slab_registry.read().await;
            let first = old_system.first().or(old_data.first()).and_then(|i| reg.get(i));
            (first.map(|s| s.slot_size()), first.map(|s| s.tier()))
        };
        let mut layout = local::LocalLayout::for_drive(to_dev.capacity_bytes());
        if let Some(s) = slot {
            layout.slot_size = s;
        }
        if let Some(t) = tier {
            layout.tier = t;
        }
        layout.lba = crate::drive::filedev::logical_sector_size(to);
        println!("System move: {from} → {to} (#350): laying {to} as a whole node disk");
        let mut laid = local::lay_node_slabs(to_dev, &layout).await.map_err(|e| anyhow::anyhow!("laying slabs on {to}: {e}"))?;
        let (to_data, to_system, to_bulk) = (laid.data.slab_id(), laid.system.slab_id(), laid.bulk.as_ref().map(|b| b.slab_id()));
        if let Some(p) = partner_of_old {
            laid.data.set_partner(Some(p)).await.map_err(|e| anyhow::anyhow!("pairing {to}'s data slab: {e}"))?;
        }
        {
            let mut reg = state.slab_registry.write().await;
            reg.add(laid.data);
            reg.add(laid.system);
            if let Some(b) = laid.bulk {
                reg.add(b);
            }
        }
        {
            let mut vm = state.volume_manager.lock().await;
            let mut first = vec![to_data, to_system];
            first.extend(to_bulk);
            vm.keep_metadata_in_first(&first);
        }
        crate::volume::VolumeManager::persist_detached(&state.volume_manager).await;
        let persist = || async {
            crate::volume::VolumeManager::persist_detached(&state.volume_manager).await;
        };
        let mut moved = 0u64;
        for (srcs, dest, what) in [(&old_system, to_system, "system"), (&old_data, to_data, "data")] {
            if srcs.is_empty() {
                continue;
            }
            match flow_slabs_held(&state.gem, &state.slab_registry, srcs, dest, persist, None, 0, None).await {
                Some((m, 0)) => moved += m,
                Some((_, f)) => anyhow::bail!("{f} extent(s) of the {what} half did not move off {from}; it stays the node's"),
                None => anyhow::bail!("the {what} half stopped moving off {from}; it stays the node's"),
            }
        }
        crate::flowprogress::FLOW.finish("done");
        crate::volume::VolumeManager::persist_detached_checked(&state.volume_manager)
            .await
            .map_err(|e| anyhow::anyhow!("the moved records were not written: {e}"))?;
        // The pair's other drive now names the new one.
        if let Some(p) = partner_of_old {
            if let Some(ps) = state.slab_registry.write().await.get_mut(&p) {
                ps.set_partner(Some(to_data)).await.map_err(|e| anyhow::anyhow!("pairing the partner with {to}: {e}"))?;
            }
        }
        let bootable = match run_local_boot(to, std::slice::from_ref(&from)).await {
            Ok(b) => b,
            Err(e) => {
                println!("WARNING: system move: local boot on {to}: {e}");
                false
            }
        };
        // The old drive's slabs let go, then the pointer written into them.
        for id in old_system.iter().chain(&old_data) {
            let r = state.volume_manager.lock().await.retire_drained_slab(*id).await;
            if !matches!(r, Ok(true)) {
                anyhow::bail!("slab {} on {from} still holds something after the move ({r:?}); it is kept", id.0);
            }
        }
        crate::volume::VolumeManager::persist_detached(&state.volume_manager).await;
        // Opened to write: the pointer is a header write on each slab.
        let from_dev = open_storage(&from).await?;
        let mut pointed = 0;
        for mut s in partner::slabs_on(&from_dev).await {
            match s.set_moved_to(Some(to_data)).await {
                Ok(()) => pointed += 1,
                Err(e) => println!("WARNING: system move: the pointer on {from}'s slab {}: {e}", s.slab_id()),
            }
        }
        println!(
            "System move: done — {moved} extent(s) on {to}{}; {from} points to it ({pointed} slab(s)). \
             SET THE BIOS BOOT ORDER TO {to}",
            if bootable { ", which boots on its own" } else { " (NOT bootable on its own: see above)" }
        );
        crate::mgmt::slab_report::update_local_disk(
            "taken",
            Some(to),
            Some(format!("the system moved here from {from} (#350); set the BIOS boot order to {to}")),
            "system-move",
        );
        Ok(crate::pair::MoveReport {
            from,
            to: to.to_string(),
            extents_moved: moved,
            bootable,
            pointer_slabs: pointed,
            data_slab: to_data.0.to_string(),
        })
    }

    /// The bytes of the release's system half this manager holds (#402): the
    /// distinct slots its system volumes map, once each (a clone shares its
    /// golden's), at their slabs' slot size. What a stage copies again.
    async fn release_system_bytes(mgr: &crate::volume::VolumeManager) -> anyhow::Result<u64> {
        let sizes: std::collections::HashMap<crate::drive::slab::SlabId, u64> =
            mgr.registry().read().await.iter().map(|(id, s)| (*id, s.slot_size())).collect();
        let ids: Vec<crate::volume::VolumeId> = mgr
            .list_volumes()
            .await
            .into_iter()
            .map(|(id, ..)| id)
            .filter(|id| mgr.volume_role(id) == Some(crate::drive::slab::SlabRole::System))
            .collect();
        let _pin = crate::volume::gem::pin_resident(mgr.gem()).await?;
        let mut slots: std::collections::HashSet<(crate::drive::slab::SlabId, u64)> = Default::default();
        {
            let g = mgr.gem().read().await;
            for id in &ids {
                if let Some(m) = g.get_volume_map(id) {
                    slots.extend(m.all_legs().map(|l| (l.slab_id, l.slot_idx)));
                }
            }
        }
        Ok(slots.iter().map(|(s, _)| sizes.get(s).copied().unwrap_or(0)).sum())
    }

    /// The system half on a drive of its own, the data half on `data_disk`
    /// (#402, owner's A: the drive stormdrive designates `system` outranks
    /// the one the system half was on). Three shapes:
    ///
    /// - **the move**: `data_disk` carries both halves (the node so far): its
    ///   data half is kept where it is, every data volume adopted, the
    ///   node's own volumes in its system half carried into the data half,
    ///   and then its system half and boot area are retired;
    /// - **an update of a split node**: `system_disk` carries the system half
    ///   alone: its slab is formatted again, its boot area kept;
    /// - **a fresh pair**: neither carries a half: both laid.
    ///
    /// Everything that can refuse — the data half's records, the room the
    /// release's data needs, the room an update needs on the system drive —
    /// before anything is written. The system half is laid last: a failure
    /// after the old one is retired leaves the data half and no stale boot.
    #[cfg(target_os = "linux")]
    async fn take_split(
        mgr: &mut crate::volume::VolumeManager,
        data_disk: &str,
        sys_disk: &str,
        local_tier: &str,
        local_disk_force: bool,
        root: Option<&str>,
    ) -> anyhow::Result<(Option<crate::drive::handover::FlowOver>, Option<crate::image::install::Report>)> {
        use crate::image::local as local;
        let tier = parse_tier(local_tier).map_err(|e| anyhow::anyhow!("{e}"))?;
        let data_dev: Arc<dyn BlockDevice> = open_storage(data_disk).await?;
        let sys_dev: Arc<dyn BlockDevice> = open_storage(sys_disk).await?;
        let layout_for = |dev: &Arc<dyn BlockDevice>, path: &str| {
            let mut l = local::LocalLayout::for_drive(dev.capacity_bytes());
            l.slot_size = mgr.slot_size();
            l.tier = tier;
            l.lba = crate::drive::filedev::logical_sector_size(path);
            l
        };
        let sys_layout = layout_for(&sys_dev, sys_disk);
        let data_layout = layout_for(&data_dev, data_disk);
        println!("Install: the system half on {sys_disk}, a drive of its own; the data half on {data_disk} (#402)");

        let (sys_drive_data, sys_on_sys) = local::halves_on(&sys_dev).await;
        let (_, sys_on_data) = local::halves_on(&data_dev).await;
        if sys_drive_data.is_some() {
            anyhow::bail!(
                "{sys_disk} is to take the system half and carries a data half: not laying over a node's data"
            );
        }
        // Where the system half is now: what the plan reads and the install
        // replaces (its own drive) or retires (this node's one drive).
        let old_system: Option<(Arc<dyn BlockDevice>, &str)> = if sys_on_sys.is_some() {
            Some((sys_dev.clone(), sys_disk))
        } else if sys_on_data.is_some() {
            Some((data_dev.clone(), data_disk))
        } else {
            None
        };

        // Room for the next release beside this one (#402, #122).
        let release_bytes = release_system_bytes(mgr)
            .await
            .map_err(|e| anyhow::anyhow!("not installing: the release's extent maps do not load: {e}"))?;
        let slab_bytes = match sys_on_sys {
            Some(i) => {
                let g = crate::pallet::gpt::Gpt::read(&sys_dev).await.map_err(|e| anyhow::anyhow!("reading {sys_disk}'s table: {e}"))?;
                g.entries[i].size_bytes(g.block_size)
            }
            None => local::system_drive_slab_bytes(sys_dev.capacity_bytes(), sys_layout.boot_bytes),
        };
        // Never under the smallest system slab, which a lay refuses: asked
        // here, before anything on either drive is retired or laid.
        let need = local::update_room_needed(release_bytes).max(local::SYSTEM_SLAB_MIN);
        if slab_bytes < need {
            let why = format!(
                "{sys_disk} has room for a {} system slab, and an update needs {} (this release's system half is {}, \
                 and the next is staged beside it): not installing onto it",
                crate::mgmt::config::human_size(slab_bytes),
                crate::mgmt::config::human_size(need),
                crate::mgmt::config::human_size(release_bytes),
            );
            println!("Install: REFUSED: {why}");
            anyhow::bail!("{why}");
        }
        println!(
            "Install: {} system slab on {sys_disk}; this release's system half is {}, an update needs {}",
            crate::mgmt::config::human_size(slab_bytes),
            crate::mgmt::config::human_size(release_bytes),
            crate::mgmt::config::human_size(need),
        );

        // The data half: kept when it is there, laid when it is not.
        let present = local::data_half_present(&data_dev)
            .await
            .map_err(|e| anyhow::anyhow!("not installing over {data_disk}: its data partition cannot be read: {e}"))?;
        let keep = present == Some(true);
        let release: std::collections::HashSet<String> =
            mgr.list_volumes().await.into_iter().map(|(_, n, _, _)| n).collect();
        let mut plan = None;
        let mut carried = Vec::new();
        if keep {
            let old_sys = old_system.as_ref().map(|(d, _)| d);
            let mut p = crate::image::install::plan_split(&data_dev, old_sys, &release)
                .await
                .map_err(|e| anyhow::anyhow!("not installing over {data_disk}, its data half untouched: {e}"))?;
            if !p.carry.is_empty() {
                carried = crate::image::install::carry_split(&data_dev, old_sys, &p)
                    .await
                    .map_err(|e| anyhow::anyhow!("not installing over {data_disk}: carrying the node's volumes out of the system half: {e}"))?;
                for c in &carried {
                    println!("Install: {c} — the node's, with extents in the system half: carried into the data half (#349)");
                }
                p = crate::image::install::plan_split(&data_dev, old_sys, &release)
                    .await
                    .map_err(|e| anyhow::anyhow!("not installing over {data_disk}, its data half untouched: {e}"))?;
            }
            for d in &p.dropped {
                println!("Install: {d} — the old release's, not in this one: dropped with the system half (#349)");
            }
            if let Some(line) = p.system_relaid_line(old_system.as_ref().map(|(_, n)| *n).unwrap_or(data_disk)) {
                println!("{line}");
                tracing::warn!("{line}");
            }
            plan = Some(p);
        } else if let Some(what) = data_slab_on(data_disk).await? {
            if !local_disk_force {
                anyhow::bail!("refusing to lay a data half over {data_disk}: {what}");
            }
            println!("Install: {what} — destroying it, as --local-disk-force was given.");
        }

        // The old system half on the data drive: retired, before the new one
        // is laid (owner's A: stormuefi scans every drive).
        if sys_on_data.is_some() {
            let r = local::retire_system_half(&data_dev)
                .await
                .map_err(|e| anyhow::anyhow!("retiring the system half on {data_disk}: {e}"))?;
            println!(
                "Install: {data_disk}'s system half retired ({}): its data half kept where it was",
                r.removed.join(", ")
            );
        }
        let sys = if sys_on_sys.is_some() {
            local::reformat_system_drive(sys_dev, &sys_layout).await
        } else {
            local::lay_system_drive(sys_dev, &sys_layout).await
        }
        .map_err(|e| anyhow::anyhow!("laying the system half on {sys_disk}: {e}"))?;
        let system_id = sys.system.slab_id();
        mgr.registry().write().await.add(sys.system);

        let (data_id, bulk_id, report) = if keep {
            let (data, bulk, _) = crate::image::install::halves_split(&data_dev, None)
                .await
                .map_err(|e| anyhow::anyhow!("opening the data half on {data_disk}: {e}"))?;
            let (data_id, bulk_id) = (data.slab_id(), bulk.as_ref().map(|b| b.slab_id()));
            let policy = match root {
                Some(r) => crate::image::stage::read_policy(mgr, r).await.unwrap_or_default(),
                None => Default::default(),
            };
            let version = match root {
                Some(r) => match mgr.find_volume(r).await.and_then(|id| mgr.get_volume(&id)) {
                    Some(dev) => crate::fs::files::read_file(&dev, "/etc/os-release")
                        .await
                        .ok()
                        .and_then(|b| crate::image::install::version_id(&b)),
                    None => None,
                },
                None => None,
            }
            .unwrap_or_else(|| "new".into());
            let previous = "previous".to_string();
            let plan = plan.expect("planned above");
            let mut report = crate::image::install::adopt(mgr, data, bulk, &plan, &policy, &version, &previous)
                .await
                .map_err(|e| anyhow::anyhow!("keeping the data half on {data_disk}: {e}"))?;
            report.carried = carried;
            for k in &report.kept {
                println!("Install: {k} — the node's, kept");
            }
            (data_id, bulk_id, Some(report))
        } else {
            let d = local::lay_data_drive(data_dev, &data_layout)
                .await
                .map_err(|e| anyhow::anyhow!("laying the data half on {data_disk}: {e}"))?;
            let (data_id, bulk_id) = (d.data.slab_id(), d.bulk.as_ref().map(|b| b.slab_id()));
            let mut reg = mgr.registry().write().await;
            reg.add(d.data);
            if let Some(b) = d.bulk {
                reg.add(b);
            }
            (data_id, bulk_id, None)
        };
        // The pairing, on the system slab's header: either drive finds the
        // other by id at the next boot, whichever enumerates as sda (#402).
        // A format-1 slab has no room for it: said, not refused.
        if let Some(s) = mgr.registry().write().await.get_mut(&system_id) {
            if let Err(e) = s.set_partner(Some(data_id)).await {
                println!("Install: WARNING: {sys_disk} does not record its data slab {data_id}: {e}");
            }
        }
        let mut first = vec![data_id, system_id];
        first.extend(bulk_id);
        mgr.keep_metadata_in_first(&first);
        mgr.persist().await;
        println!(
            "Flow-over: system slab {system_id} on {sys_disk}, data slab {data_id} on {data_disk}; handed to \
             the engine that adopts this boot"
        );
        Ok((
            Some(crate::drive::handover::FlowOver {
                disk: sys_disk.to_string(),
                system_slab: system_id.0.to_string(),
                data_slab: data_id.0.to_string(),
                data_flow: true,
                bulk_slab: bulk_id.map(|b| b.0.to_string()),
                data_disk: Some(data_disk.to_string()),
                twin: None,
                legs: Vec::new(),
                leg_disks: Vec::new(),
            }),
            report,
        ))
    }

    #[cfg(target_os = "linux")]
    async fn seed_data_half(
        mgr: &crate::volume::VolumeManager,
        dest: crate::drive::slab::SlabId,
        disk: &str,
        when: SeedWhen,
    ) -> anyhow::Result<()> {
        // Every map in memory while the seed walks them (#158).
        let _pin = crate::volume::gem::pin_resident(mgr.gem()).await?;
        // Its own handle on the drive. The one the caller had was consumed laying
        // the slabs, and reading a partition table is cheap next to what follows.
        let dev: Arc<dyn BlockDevice> =
            open_storage(disk).await?;
        // **On for a data half laid this boot, and asked-for otherwise.**
        //
        // It was off everywhere, because the records did not survive: the manager
        // persisted its map only to the metadata slabs it chose when it opened,
        // which are the appliance's, and the local slabs were registered
        // afterwards. So the engine that adopted the boot opened the drive,
        // restored 68 volumes, and every data volume was missing:
        //
        //   Error: volume 'stormcert-data' not found in slab metadata
        //     (have: ... every golden and every *-logs, and none of the rest)
        //
        // The fresh-lay path now names the local slabs as metadata slabs, first,
        // before calling this, so the records land beside the extents (#118).
        // Leaving the data half on the appliance is what made every write to a
        // -data volume vanish at the next boot, because the appliance side is a
        // clone that the next boot claims afresh.
        //
        // A data slab kept from an earlier install is different. It holds this
        // node's records, and seeding into it before those are adopted over the
        // fresh clone's volumes of the same names would move extents that nothing
        // records. That is the upgrade path, and until it exists it is `Asked`.
        let asked = std::env::var("STORMBLOCK_SEED_DATA").is_ok();
        let refused = std::env::var("STORMBLOCK_NO_SEED_DATA").is_ok();
        if refused || (when == SeedWhen::Asked && !asked) {
            println!(
                "Flow-over: leaving the data half where it is — writes stay on the appliance{}",
                if refused { " (STORMBLOCK_NO_SEED_DATA)" } else { "" }
            );
            return Ok(());
        }

        // Per volume, not per slab.
        //
        // "Empty, or leave it alone" was too blunt by exactly one case, and it is
        // the case this node was in. The local data half is registered with the
        // engine from the boot that laid it, so ordinary allocation put *some*
        // volumes on it — twenty of them — while the ones the command line mounts
        // stayed on the appliance. A slab-wide test called that occupied and
        // skipped it, and the probe went on refusing the drive for seven missing
        // volumes, boot after boot, with the fix sitting behind a guard that would
        // never open.
        //
        // A volume already on this slab is this node's and is not touched. A
        // volume that is not here cannot be overwritten by being copied here,
        // because there is nothing of it here to overwrite. That is the whole
        // safety argument, and it holds per volume, which is the granularity the
        // danger actually has.
        let have = match crate::image::local::data_slab_volumes(&dev).await {
            Ok(Some(have)) => have,
            // Cannot say. An unanswerable question about identity is answered by
            // doing nothing: the node runs its writes on the appliance, which is
            // slower and is not destructive.
            Ok(None) | Err(_) => {
                println!(
                    "Flow-over: cannot read the data half of {disk} - leaving it alone; \
                     writes stay on the appliance"
                );
                return Ok(());
            }
        };
        if !have.is_empty() {
            println!(
                "Flow-over: the data half of {disk} already holds {} volume(s); those stay as they are",
                have.len()
            );
        }

        let sources: Vec<crate::drive::slab::SlabId> = {
            let reg = mgr.registry().read().await;
            // Never the bulk slab laid beside `dest` (#753).
            data_flow_sources(&reg, dest, &Default::default())
        };
        if sources.is_empty() {
            println!("Flow-over: no data slab to copy from; writes stay where they are");
            return Ok(());
        }

        // The work is decided before any of it is done.
        //
        // The old loop asked the map for "an extent still on the source" and
        // repeated until there were none, which cannot express "all but these".
        // Listing first, filtering by volume, then moving what is left says
        // exactly what will happen and lets it be counted before it starts.
        let todo: Vec<(crate::volume::VolumeId, u64)> = {
            let gem = mgr.gem().read().await;
            sources
                .iter()
                .flat_map(|s| gem.slab_extents(*s))
                .filter(|(vol, _, _)| !have.contains(&vol.0))
                .map(|(vol, vext, _)| (vol, vext))
                .collect()
        };
        if todo.is_empty() {
            println!("Flow-over: the data half of {disk} has everything this boot would copy");
            return Ok(());
        }
        // By uuid, because VolumeId is an identity and deliberately not ordered.
        let volumes: std::collections::HashSet<uuid::Uuid> =
            todo.iter().map(|(vol, _)| vol.0).collect();
        let volumes = volumes.len();
        println!(
            "Flow-over: seeding the data half of {disk} - {} volume(s), {} extent(s)",
            volumes,
            todo.len()
        );

        let engine = crate::placement::PlacementEngine::new();
        let started = std::time::Instant::now();
        let (mut moved, mut failed) = (0u64, 0u64);
        // The drain's cadence, for the same reason (see `drain::run`).
        const SEED_PERSIST_EVERY: u32 = 64;
        let mut since_persist = 0u32;
        for (vol, vext) in todo {
            // Under the slot fence, like every move (#239). Nothing is exported
            // yet, so nothing contends for it; it is what a move is made of.
            let Some(leg) = mgr.gem().read().await.lookup(vol, vext).map(|l| l.primary()) else {
                continue;
            };
            // A shared slot moves once, for every map that names it.
            if leg.slab_id == dest {
                moved += 1;
                continue;
            }
            let fence = crate::volume::fence::exclusive(leg).await;
            {
            let mut gem = mgr.gem().write().await;
            let mut reg = mgr.registry().write().await;
            match engine.migrate_leg_fenced(&mut gem, &mut reg, vol, vext, leg.slab_id, Some(dest), &fence).await {
                Ok(_) => moved += 1,
                Err(e) => {
                    failed += 1;
                    tracing::error!("seeding the data half: extent {vol:?}/{vext}: {e}");
                    // Giving up is safe and leaves a data half with holes, which
                    // the local-slab probe rejects - the node boots from the
                    // appliance rather than from an identity that is missing
                    // pieces.
                    if failed > 8 {
                        anyhow::bail!(
                            "gave up seeding the data half of {disk} after {failed} failures; \
                             {moved} extent(s) had moved"
                        );
                    }
                }
            }
            }
            // Durable map first, then the source slots it no longer names.
            //
            // The locks are dropped above so the persist can take what it needs.
            // Doing this as it goes, rather than only at the end, is what makes an
            // interruption harmless: the most a crash can cost is one batch's
            // worth of leaked slot, and never a volume that points at a slot the
            // slab has already freed — a source is freed only after the map that
            // stopped naming it is durable, and until then the slot table's newer
            // generation is what a restore takes.
            //
            // **In batches, not per extent.** Per extent was 3301 whole-map
            // writes to four metadata slabs, two of them on a spinning drive,
            // each flushed: 382.6 s on the R230, past the boot's 300 s wait for
            // the root, so PID 1 gave up and dropped to a shell one minute before
            // the seeding it was waiting for finished (#118).
            since_persist += 1;
            if since_persist >= SEED_PERSIST_EVERY {
                since_persist = 0;
                mgr.persist().await;
                let mut reg = mgr.registry().write().await;
                engine.release_owed(&mut reg).await;
            }
        }
        mgr.persist().await;
        {
            let mut reg = mgr.registry().write().await;
            engine.release_owed(&mut reg).await;
        }
        println!(
            "Flow-over: data half seeded - {moved} extent(s) onto {disk} in {:.1}s{}",
            started.elapsed().as_secs_f64(),
            if failed > 0 { format!(", {failed} failed") } else { String::new() }
        );
        Ok(())
    }

    /// Move every extent on `sources` onto `dest`, one per lock cycle, while the
    /// volumes on them are mounted and written (#239).
    ///
    /// Each extent is taken under the slot fence: the move waits for the I/O on
    /// that slot to finish, keeps new I/O out while it copies and rewrites the
    /// maps, and an I/O that looked the slot up meanwhile finds the copy. Without
    /// it a write landing after the copy was lost, and a copy-on-write reading
    /// the source after it was freed — discarded, so zeros on the appliance's
    /// thin clone — wrote those zeros into the clone: `cni-bin`'s root directory
    /// on 11.56, which Cilium was filling while this ran.
    ///
    /// The map is made durable (`persist`) before the sources it no longer
    /// names are freed, after every extent. The sources are quarantined for new
    /// allocations, and stay so once empty. `None` when it gave up: more than 16
    /// extents that would not move (the quarantine is lifted).
    /// Why a flow-over gave up (#172): its destination full — after a power
    /// cycle the sources are quarantined again and every new write on the
    /// node then fails (ENOSPC, then ext4 read-only) — or extents that would
    /// not move.
    async fn flow_stall_reason(
        reg: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        dest: crate::drive::slab::SlabId,
        half: &str,
    ) -> String {
        let said = FLOW_GAVE_UP_ON.lock().unwrap_or_else(|e| e.into_inner()).take();
        let base = flow_stall_base(reg, dest, half).await;
        match said {
            Some(what) => format!("{base}: {what}"),
            None => base,
        }
    }

    /// What the last flow-over that gave up could not move (#753), taken by
    /// [`flow_stall_reason`].
    static FLOW_GAVE_UP_ON: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

    /// The extents a flow-over could not move, by source and reason (#753).
    #[derive(Default)]
    pub(crate) struct FlowFailures {
        /// (source, reason) → (failures, the first extent's `volume/index`).
        by: std::collections::BTreeMap<(String, String), (u64, Option<String>)>,
    }

    impl FlowFailures {
        pub(crate) fn add(&mut self, source: &str, reason: &str, extent: Option<String>) {
            let e = self.by.entry((source.to_string(), reason.to_string())).or_insert((0, None));
            e.0 += 1;
            if e.1.is_none() {
                e.1 = extent;
            }
        }

        /// One line: each source and reason, most failures first, three at most.
        pub(crate) fn said(&self) -> Option<String> {
            let mut v: Vec<_> = self.by.iter().collect();
            v.sort_by_key(|e| std::cmp::Reverse(e.1 .0));
            let n = v.len();
            let mut parts: Vec<String> = v
                .into_iter()
                .take(3)
                .map(|((src, why), (count, first))| match first {
                    Some(x) => format!("{count} on {src}, first {x}: {why}"),
                    None => format!("{count} on {src}: {why}"),
                })
                .collect();
            if n > 3 {
                parts.push(format!("and {} other reason(s)", n - 3));
            }
            (!parts.is_empty()).then(|| parts.join("; "))
        }

        fn publish(&self) {
            *FLOW_GAVE_UP_ON.lock().unwrap_or_else(|e| e.into_inner()) = self.said();
        }
    }

    async fn flow_stall_base(
        reg: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        dest: crate::drive::slab::SlabId,
        half: &str,
    ) -> String {
        let r = reg.read().await;
        match r.get(&dest) {
            Some(s) if s.free_slots() == 0 => format!(
                "the local {half} slab is full ({} slot(s), none free): what is left stays remote, and \
                 once the node reboots nothing new can be written on this half (#172)",
                s.total_slots()
            ),
            Some(s) => format!(
                "extents that would not move ({} of {} slot(s) free on the local {half} slab)",
                s.free_slots(),
                s.total_slots()
            ),
            None => format!("the local {half} slab is gone"),
        }
    }

    #[cfg(target_os = "linux")]
    /// Quarantine the slabs a flow-over empties: every system slab but the one
    /// it fills. Nothing new is placed on them, and a write to an extent still on
    /// one goes to a fresh slot on a slab that stays (`ThinVolumeHandle`'s
    /// relocate-on-write) rather than in place.
    ///
    /// They are the appliance's per-boot clone. A boot cut short before the
    /// flow-over reaches an extent resumes from a fresh, pristine clone, so
    /// whatever was written in place there is gone at the next boot — while the
    /// copy-on-writes, which already land locally, are kept. A filesystem then
    /// reads a directory naming an inode its inode table never got (#239: the
    /// first free inodes of cadvisor, stormlb, vmimages, stormvm and stormimds on
    /// 11.57; hubble-relay's on 11.50). So this is set as soon as the boot knows
    /// a flow-over is coming, in the engine that laid the disk and again in the
    /// one that adopts it, before either serves a write.
    /// The slabs a flow-over lays on the node's own drives (#350): never a
    /// source, never quarantined.
    pub(crate) fn flow_locals(flow: &crate::drive::handover::FlowOver) -> std::collections::HashSet<crate::drive::slab::SlabId> {
        flow.local_slab_ids()
            .iter()
            .filter_map(|s| uuid::Uuid::parse_str(s).ok().map(crate::drive::slab::SlabId))
            .collect()
    }

    /// The data slabs a data-half flow-over empties into `dd` (#285): every
    /// data slab but `dd`, the flow-over's own (`locals`), and any other slab
    /// on `dd`'s drive (#753). That last is the disk's bulk slab (#156), its
    /// 8 MiB extents fitting no 1 MiB slot of `dd`: an install over server8's
    /// kept data half quarantined it as the appliance's and gave up on
    /// `stormblock-bulk`'s first volume, every time. Named by the record since
    /// #753; by its drive for one written before.
    pub(crate) fn data_flow_sources(
        reg: &crate::drive::slab_registry::SlabRegistry,
        dd: crate::drive::slab::SlabId,
        locals: &std::collections::HashSet<crate::drive::slab::SlabId>,
    ) -> Vec<crate::drive::slab::SlabId> {
        let dest_drive = reg.get(&dd).map(|s| s.device().drive_id().uuid);
        reg.iter()
            .filter(|(id, s)| {
                s.is_data()
                    && **id != dd
                    && !locals.contains(id)
                    && Some(s.device().drive_id().uuid) != dest_drive
            })
            .map(|(id, _)| *id)
            .collect()
    }

    pub(crate) async fn quarantine_flow_sources(
        mgr: &crate::volume::VolumeManager,
        flow: &crate::drive::handover::FlowOver,
    ) {
        let Ok(dest) = uuid::Uuid::parse_str(&flow.system_slab).map(crate::drive::slab::SlabId) else {
            return;
        };
        // The data half too, when it moves in the background (#285).
        let data_dest = if flow.data_flow {
            uuid::Uuid::parse_str(&flow.data_slab).ok().map(crate::drive::slab::SlabId)
        } else {
            None
        };
        // A system pair's second drive is local, never a source (#350).
        let locals = flow_locals(flow);
        let (sources, data_sources): (Vec<_>, Vec<_>) = {
            let mut reg = mgr.registry().write().await;
            let sources: Vec<_> = reg
                .iter()
                .filter(|(id, s)| !s.is_data() && **id != dest && !locals.contains(id))
                .map(|(id, _)| *id)
                .collect();
            let data_sources: Vec<_> = match data_dest {
                Some(dd) => data_flow_sources(&reg, dd, &locals),
                None => Vec::new(),
            };
            for s in sources.iter().chain(&data_sources) {
                reg.set_quarantined(*s, true);
            }
            (sources, data_sources)
        };
        // What the node reads from them is counted: moved first (#411).
        crate::flowhot::set_sources(&sources.iter().chain(&data_sources).copied().collect::<Vec<_>>());
        if !sources.is_empty() || !data_sources.is_empty() {
            println!(
                "Flow-over: {} appliance slab(s) quarantined — writes to what is still on them go to {}",
                sources.len() + data_sources.len(),
                flow.disk
            );
            // And the disk names what is still to come (#258), written now: a
            // power cut before the first extent moves must leave a disk that
            // says what it is missing, not one that looks like somebody else's.
            if !sources.is_empty() {
                mgr.record_flow_over(dest, sources);
            }
            if let (Some(dd), false) = (data_dest, data_sources.is_empty()) {
                mgr.record_flow_over(dd, data_sources);
            }
            mgr.persist().await;
        }
    }

    /// Extents a flow-over window holds at most (#331, #410):
    /// `STORMBLOCK_FLOW_WINDOW`, 64 (and never more than
    /// [`FLOW_WINDOW_BYTES`] of them). The pacing shrinks it.
    fn flow_window() -> usize {
        std::env::var("STORMBLOCK_FLOW_WINDOW").ok().and_then(|v| v.parse().ok()).filter(|n| *n > 0).unwrap_or(64)
    }

    /// Moves a flow-over makes between persists (#331, #410):
    /// `STORMBLOCK_FLOW_BATCH`, 256, across windows. Each persist flushes
    /// every slab, the source's over NVMe/TCP among them; one per window
    /// held a flow-over to a window per flush. A cut before the persist
    /// moves the batch again (durability rule 9).
    fn flow_batch() -> u64 {
        std::env::var("STORMBLOCK_FLOW_BATCH").ok().and_then(|v| v.parse().ok()).filter(|n| *n > 0).unwrap_or(256)
    }

    /// The longest a flow-over goes without a persist while it has moved
    /// something (#410): `STORMBLOCK_FLOW_PERSIST_SECS`, 10. What a cut can
    /// make it move again.
    fn flow_persist_every() -> std::time::Duration {
        let secs = std::env::var("STORMBLOCK_FLOW_PERSIST_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(10u64);
        std::time::Duration::from_secs(secs.max(1))
    }

    /// The largest write a flow-over makes on its destination (#401):
    /// neighbouring slots merged into one, `STORMBLOCK_FLOW_RUN_MB`, 32; 64
    /// on a rotating disk, which pays a seek for every write and, drive-managed
    /// SMR, writes a long sequential run best (#490).
    fn flow_run_bytes(rotational: bool) -> u64 {
        let mb = std::env::var("STORMBLOCK_FLOW_RUN_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(if rotational { 64u64 } else { 32 });
        mb << 20
    }

    /// A flow-over's window coalesced (#401); `STORMBLOCK_FLOW_COALESCE=0`
    /// moves one extent at a time as before, for measuring.
    fn flow_coalesce() -> bool {
        static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *V.get_or_init(|| std::env::var("STORMBLOCK_FLOW_COALESCE").map(|v| v.trim() != "0").unwrap_or(true))
    }

    /// The most a flow-over window holds in memory at once (#401): its
    /// sources are read before they are written.
    const FLOW_WINDOW_BYTES: u64 = 64 << 20;

    /// The size of the slot `leg` names (what a move of it copies).
    async fn slot_bytes(
        registry: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        leg: crate::volume::gem::Leg,
    ) -> u64 {
        registry.read().await.get(&leg.slab_id).map(|s| s.slot_size()).unwrap_or(0)
    }

    /// Sources a flow-over reads at once (#331, #410):
    /// `STORMBLOCK_FLOW_PARALLEL`, 16 — over the initiator's connections
    /// (`STORMBLOCK_NVME_TCP_QUEUES`, 8), so the network and the disk are
    /// busy at once.
    fn flow_parallel() -> usize {
        std::env::var("STORMBLOCK_FLOW_PARALLEL").ok().and_then(|v| v.parse().ok()).filter(|n| *n > 0).unwrap_or(16)
    }

    /// How long the node's volume I/O must be still before a successor's
    /// flow-over starts (#278).
    const FLOW_BOOT_QUIET: std::time::Duration = std::time::Duration::from_secs(10);

    /// The most a successor's flow-over waits for the node's boot (#278):
    /// `STORMBLOCK_FLOW_BOOT_GRACE_SECS`, 90 by default, 0 = no wait.
    ///
    /// An install boot's (#448) is `STORMBLOCK_FLOW_INSTALL_GRACE_SECS`, 20 by
    /// default: a booting node is never still for the quiet window (sbregistry
    /// and the probes poll the API), so the grace always ran to its bound, and
    /// on pve 90 of the 127 s from claim to `laid` were this wait. The grace
    /// was for a *reboot* during a flow-over on the Dell's SMR disk (#278);
    /// since #410 the flow-over paces itself on the foreground's measured
    /// latency, which is the protection that wait gave. A flow-over resumed
    /// after a cut keeps the 90 s.
    fn flow_boot_grace_for(install: bool) -> std::time::Duration {
        let var = |k: &str| std::env::var(k).ok().and_then(|v| v.trim().parse::<u64>().ok());
        let secs = if install {
            var("STORMBLOCK_FLOW_INSTALL_GRACE_SECS").unwrap_or(20)
        } else {
            var("STORMBLOCK_FLOW_BOOT_GRACE_SECS").unwrap_or(90)
        };
        std::time::Duration::from_secs(secs)
    }


    /// Wait for the node's boot before moving anything (#278).
    ///
    /// A successor starts its flow-over the moment it has adopted the devices,
    /// which is when the node above it boots: stormpump starts every unit,
    /// fastetcd and the apiserver read their state. On the Dell's SMR disk a
    /// reboot during the flow-over took stormpump 15 s instead of 8 and the
    /// apiserver 30 s instead of 15: the boot's reads queued behind the moves,
    /// and the per-move yield (#269) gives back one move's time, not the boot.
    /// So the first move waits until volume I/O (`FOREGROUND_IO`) has been
    /// still for `quiet`, or until `max` has passed — a node that never goes
    /// quiet still gets its flow-over. Answers how long it waited and whether
    /// the node went quiet.
    async fn wait_for_boot_quiet(max: std::time::Duration, quiet: std::time::Duration) -> (std::time::Duration, bool) {
        use std::sync::atomic::Ordering::Relaxed;
        let start = tokio::time::Instant::now();
        if max.is_zero() {
            return (std::time::Duration::ZERO, false);
        }
        let step = quiet.min(std::time::Duration::from_millis(500)).max(std::time::Duration::from_millis(1));
        let mut seen = crate::volume::thin::FOREGROUND_IO.load(Relaxed);
        let mut still_since = start;
        loop {
            let now = tokio::time::Instant::now();
            if now.duration_since(still_since) >= quiet {
                return (now.duration_since(start), true);
            }
            if now.duration_since(start) >= max {
                return (now.duration_since(start), false);
            }
            tokio::time::sleep(step).await;
            let cur = crate::volume::thin::FOREGROUND_IO.load(Relaxed);
            if cur != seen {
                seen = cur;
                still_since = tokio::time::Instant::now();
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn flow_system_half<P, F>(
        gem: &Arc<crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>>,
        sources: &[crate::drive::slab::SlabId],
        dest: crate::drive::slab::SlabId,
        persist: P,
        remaining: Option<&std::sync::atomic::AtomicI64>,
    ) -> Option<(u64, u64)>
    where
        P: Fn() -> F,
        F: std::future::Future<Output = ()>,
    {
        flow_slabs(gem, registry, sources, dest, persist, remaining, 0).await
    }

    /// Extents with a leg on any of `sources`: what a flow-over of them has left.
    pub(crate) async fn extents_on(
        gem: &crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>,
        sources: &[crate::drive::slab::SlabId],
    ) -> usize {
        let _pin = match crate::volume::gem::pin_resident(gem).await {
            Ok(p) => p,
            Err(e) => {
                tracing::error!("flow-over: loading extent maps: {e}");
                return usize::MAX;
            }
        };
        let g = gem.read().await;
        sources
            .iter()
            .map(|s| g.slab_extents(*s).iter().filter(|(_, _, loc)| loc.leg_on(*s).is_some()).count())
            .sum()
    }

    /// What a flow-over moved and has not let go of (#412): each source slot
    /// with the destination slot it was copied to, and the sources that read
    /// all zeros (unmapped, not copied). None of them is freed while held:
    /// a freed slot is discarded, and over NVMe/TCP that unmaps the clone's
    /// extent on forge, which the validation reads.
    #[derive(Default)]
    pub(crate) struct FlowHeld {
        pub moved: std::sync::Mutex<Vec<(crate::volume::gem::Leg, crate::volume::gem::Leg)>>,
        pub zeroed: std::sync::Mutex<Vec<crate::volume::gem::Leg>>,
    }

    /// [`flow_system_half`] for any half: `sources` into `dest`, with `extra`
    /// extents still to come after this run counted in `remaining` (#285: the
    /// data half after the system half, so the count never dips to 0 between).
    /// Tests only: the daemon runs `flow_slabs_held` (#412).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn flow_slabs<P, F>(
        gem: &Arc<crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>>,
        sources: &[crate::drive::slab::SlabId],
        dest: crate::drive::slab::SlabId,
        persist: P,
        remaining: Option<&std::sync::atomic::AtomicI64>,
        extra: usize,
    ) -> Option<(u64, u64)>
    where
        P: Fn() -> F,
        F: std::future::Future<Output = ()>,
    {
        flow_slabs_held(gem, registry, sources, dest, persist, remaining, extra, None).await
    }

    /// `flow_slabs`, keeping what it moved in `hold` (#412): its source
    /// slots are persisted away from but never freed, for the validation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn flow_slabs_held<P, F>(
        gem: &Arc<crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>>,
        registry: &Arc<crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>>,
        sources: &[crate::drive::slab::SlabId],
        dest: crate::drive::slab::SlabId,
        persist: P,
        remaining: Option<&std::sync::atomic::AtomicI64>,
        extra: usize,
        hold: Option<&FlowHeld>,
    ) -> Option<(u64, u64)>
    where
        P: Fn() -> F,
        F: std::future::Future<Output = ()>,
    {
        use crate::placement::PlacementError;
        // Every map in memory for the whole flow (#158): it walks them all.
        let _pin = match crate::volume::gem::pin_resident(gem).await {
            Ok(p) => p,
            Err(e) => {
                tracing::error!("flow-over: loading extent maps: {e}");
                return None;
            }
        };
        let engine = crate::placement::PlacementEngine::new();
        let (mut moved, mut failed) = (0u64, 0u64);
        // What would not move, by source and reason (#753): said when it gives
        // up, so the report names them rather than counting them.
        let mut why_failed = FlowFailures::default();
        // Looks that found the extent changed under them, in a row. An extent
        // that keeps changing is being written as fast as it can be looked at;
        // past this it counts as one that would not move.
        let mut again = 0u32;
        // Nothing new lands on a source while it is emptied, the way a drain
        // quarantines its drive: a copy-on-write in the meantime takes a slot on
        // the local disk, not one more on the appliance for this loop to chase —
        // or to leave behind once it has finished.
        {
            let mut r = registry.write().await;
            for s in sources {
                r.set_quarantined(*s, true);
            }
        }
        let give_up = || async {
            let mut r = registry.write().await;
            for s in sources {
                r.set_quarantined(*s, false);
            }
        };
        // What is left, for `/api/v1/health` (#260): the extents with a leg on
        // a source, counted from the lists this loop reads anyway. Sources not
        // reached yet keep their count from the start; nothing lands on them
        // meanwhile (quarantined above).
        let mut later: Vec<usize> = {
            let g = gem.read().await;
            sources
                .iter()
                .map(|s| g.slab_extents(*s).iter().filter(|(_, _, loc)| loc.leg_on(*s).is_some()).count())
                .collect()
        };
        let report = |n: usize| {
            if let Some(r) = remaining {
                r.store((n + extra) as i64, std::sync::atomic::Ordering::Relaxed);
            }
        };
        report(later.iter().sum());
        // Where the flow-over's time goes (#331): said every 100 moves and at
        // the end, so a slow one on a node says why.
        let mut spent = FlowSpent { began: Some(std::time::Instant::now()), ..Default::default() };
        // A rotating destination is written in longer runs (#490), and its
        // window holds two of them, so one run's sources arrive while the
        // other is written.
        let dest_rotational = registry.read().await.get(&dest).is_some_and(|s| s.device().rotational());
        // Each run read back as it is written (#239), unless the sources are
        // held for #412's validation (#490: decided A, 2026-10-22): that
        // compares every moved extent with the appliance, repairs it or puts
        // it back, before any source is let go, so the read-back only halved a
        // disk-bound destination's rate. `STORMBLOCK_FLOW_READBACK=1` keeps it.
        let read_back = hold.is_none()
            || std::env::var("STORMBLOCK_FLOW_READBACK").is_ok_and(|v| v.trim() == "1");
        let window_bytes = if dest_rotational { 2 * flow_run_bytes(true) } else { FLOW_WINDOW_BYTES };
        let mut pace = FlowPace::new(
            if dest_rotational { flow_window().max((window_bytes >> 20) as usize) } else { flow_window() },
            FlowPace::from_env(),
        );
        // Moves not yet persisted, and since when (#410): one persist for a
        // batch of them, not one a window.
        let (mut unpersisted, mut last_persist) = (0u64, std::time::Instant::now());
        // The node's own I/O while this moves is told from it without (#410).
        struct Moving;
        impl Drop for Moving {
            fn drop(&mut self) {
                crate::fglat::set_moving(false);
            }
        }
        let _moving = Moving;
        crate::flowprogress::FLOW.begin();
        for (i, &source) in sources.iter().enumerate() {
            later[i] = 0;
            let source_slot = registry.read().await.get(&source).map(|s| s.slot_size()).unwrap_or(1 << 20);
            // The source as a report names it (#753): its id, drive and slots.
            let source_said = match registry.read().await.get(&source) {
                Some(s) => format!("slab {source} on {} ({} KiB slots)", s.device().id().path, s.slot_size() >> 10),
                None => format!("slab {source}"),
            };
            // Its path (#407): the MTU and what one command carries, in health
            // and said once per source, so a 1500 hop or an older target's
            // 128 KiB commands are seen where the rate is.
            let fabric = registry.read().await.get(&source).and_then(|s| s.device().fabric_path());
            crate::flowprogress::FLOW.source(fabric);
            if let Some(dev) = registry.read().await.get(&source).map(|s| s.device().clone()) {
                crate::flowprogress::FLOW.source_device(&dev);
                let paths = dev.fabric_paths();
                if paths.len() > 1 {
                    let line = format!(
                        "flow-over: source {source} by {} NVMe/TCP paths: {}",
                        paths.len(),
                        paths
                            .iter()
                            .map(|p| match &p.interface {
                                Some(i) => format!("{} by {i}", p.addr),
                                None => p.addr.clone(),
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    println!("{line}");
                    tracing::info!("{line}");
                }
            }
            if let Some(p) = fabric {
                let line = format!(
                    "flow-over: source {source} over NVMe/TCP: path MTU {}{}, {} KiB per command ({} per {} KiB extent)",
                    if p.mtu == 0 { "unknown".to_string() } else { p.mtu.to_string() },
                    if p.jumbo { ", jumbo" } else { "" },
                    p.max_transfer >> 10,
                    (source_slot as u32).div_ceil(p.max_transfer.max(1)).max(1),
                    source_slot >> 10,
                );
                println!("{line}");
                tracing::info!("{line}");
            }
            let after: usize = later.iter().sum();
            // What is on the source, taken once per pass (#155: finding it walks
            // every map) and worked through; a pass that leaves anything behind
            // (an extent that changed under it) is followed by another.
            let mut batch: std::collections::VecDeque<(crate::volume::VolumeId, u64, crate::volume::gem::Leg)> =
                Default::default();
            // Moves made by the pass under way, and whether it had anything.
            let (mut pass_moved, mut pass_had) = (0u64, false);
            // Extents of the pass under way that failed, and passes in a row
            // that had some (#574): a failed extent stays on the source, so
            // the next pass lists it again, after a backoff.
            let (mut pass_failed, mut failing_passes) = (0u64, 0u32);
            // How hot each source slot is, as the batch was last ordered (#411).
            let (mut hits, mut sorted_at, mut sorted_gen) =
                (std::collections::HashMap::new(), std::time::Instant::now(), 0u64);
            loop {
                // Which slot, under the map's read lock only: the fence is waited
                // for with no lock held, since an I/O holding it may be waiting
                // for the map.
                if batch.is_empty() {
                    // A pass that found extents and moved none: they all changed
                    // under it. Past 64 such passes in a row, that counts as one
                    // that would not move.
                    if pass_had && pass_moved == 0 {
                        again += 1;
                        if again >= 64 {
                            again = 0;
                            failed += 1;
                            tracing::error!("flow-over: extents on {source:?} keep changing under the move");
                            why_failed.add(&source_said, "its extents keep changing under the move", None);
                            if failed > 16 {
                                if unpersisted > 0 {
                                    flow_persist(&engine, registry, &persist, &mut spent, hold.is_none()).await;
                                }
                                give_up().await;
                                why_failed.publish();
                                return None;
                            }
                        }
                    } else {
                        again = 0;
                    }
                    if pass_failed > 0 {
                        failing_passes += 1;
                        let wait = flow_retry_backoff(failing_passes);
                        let line = format!(
                            "Flow-over: {pass_failed} extent(s) on {source} did not move in that pass; trying \
                             them again in {:.1}s (pass {failing_passes} with failures, {failed} failure(s) of 16)",
                            wait.as_secs_f64()
                        );
                        println!("{line}");
                        tracing::warn!("{line}");
                        tokio::time::sleep(wait).await;
                    } else if pass_had {
                        failing_passes = 0;
                    }
                    let g = gem.read().await;
                    batch = g
                        .slab_extents(source)
                        .into_iter()
                        .filter_map(|(vol, vext, loc)| loc.leg_on(source).map(|leg| (vol, vext, leg)))
                        .collect();
                    drop(g);
                    (pass_moved, pass_had, pass_failed) = (0, !batch.is_empty(), 0);
                    // What the node reads first (#411).
                    hits = crate::flowhot::hits();
                    let hot = crate::flowhot::hot_first(&mut batch, &hits);
                    (sorted_at, sorted_gen) = (std::time::Instant::now(), crate::flowhot::generation());
                    if hot > 0 {
                        tracing::info!("flow-over: {hot} extent(s) the node reads from the appliance go first");
                    }
                } else if crate::flowhot::generation() != sorted_gen
                    && sorted_at.elapsed() >= std::time::Duration::from_secs(1)
                {
                    // Read since: moved up.
                    hits = crate::flowhot::hits();
                    crate::flowhot::hot_first(&mut batch, &hits);
                    (sorted_at, sorted_gen) = (std::time::Instant::now(), crate::flowhot::generation());
                }
                report(batch.len() + after);
                if batch.is_empty() {
                    break;
                }
                // A window of moves (#331), each slot once: a slot a golden
                // shares with its clones is listed once for each map, and one
                // move rewrites all of them.
                let mut seen = std::collections::HashSet::new();
                let cap = pace.window.min((window_bytes / source_slot.max(1)).max(1) as usize);
                let mut window = Vec::with_capacity(cap);
                while window.len() < cap {
                    let Some((vol, vext, leg)) = batch.pop_front() else { break };
                    if seen.insert(leg) {
                        if hits.contains_key(&leg) {
                            crate::flowprogress::FLOW.hot(1);
                        }
                        window.push((vol, vext, leg));
                    }
                }
                // Flat out (#410): the node's own I/O is given way to only when
                // it is measurably slower for this (the pacing below), never
                // for merely running.
                crate::fglat::set_moving(true);
                let started = std::time::Instant::now();
                // The window coalesced (#401): every source slot whose fence is
                // free right now is read in parallel, its copy written with its
                // neighbours in slot order and published in one sweep; one that
                // reads all zeros is unmapped, not copied. A fence never waited
                // on while others are held. The rest move one at a time as
                // before (#331): each holds only the fence on its own slot.
                let results: (Vec<_>, crate::placement::WindowTimes) = {
                    use futures_util::StreamExt;
                    let engine = &engine;
                    let (mut held, mut rest) = (Vec::new(), Vec::new());
                    for (vol, vext, leg) in window {
                        match flow_coalesce().then(|| crate::volume::fence::try_exclusive(leg)).flatten() {
                            Some(f) => held.push((vol, vext, leg, f)),
                            None => rest.push((vol, vext, leg)),
                        }
                    }
                    let mut results = Vec::with_capacity(held.len() + rest.len());
                    let mut times = crate::placement::WindowTimes::default();
                    if !held.is_empty() {
                        let items: Vec<_> = held.iter().map(|(v, e, l, f)| (*v, *e, *l, f)).collect();
                        let (outs, t) = engine
                            .migrate_window_unlocked(gem, registry, &items, dest, flow_run_bytes(dest_rotational), flow_parallel(), read_back)
                            .await;
                        times = t;
                        for ((vol, vext, leg, f), res) in held.into_iter().zip(outs) {
                            drop(f);
                            let res = match res {
                                Ok(crate::placement::WindowMove::Zeroed) => {
                                    crate::flowprogress::FLOW.zeroed(1);
                                    if let Some(h) = hold {
                                        h.zeroed.lock().unwrap_or_else(|e| e.into_inner()).push(leg);
                                    }
                                    Ok(())
                                }
                                Ok(crate::placement::WindowMove::Moved { dest_slot }) => {
                                    crate::flowprogress::FLOW.moved(1, slot_bytes(registry, leg).await);
                                    if let Some(h) = hold {
                                        h.moved
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .push((leg, crate::volume::gem::Leg::new(dest, dest_slot)));
                                    }
                                    Ok(())
                                }
                                Err(e) => Err(e),
                            };
                            results.push((vol, vext, res, std::time::Duration::ZERO));
                        }
                    }
                    let one: Vec<_> = futures_util::stream::iter(rest)
                        .map(|(vol, vext, leg)| async move {
                            let t = std::time::Instant::now();
                            let fence = crate::volume::fence::exclusive(leg).await;
                            let waited = t.elapsed();
                            let res = engine.migrate_leg_unlocked(gem, registry, vol, vext, leg, dest, &fence).await;
                            drop(fence);
                            if let Ok(r) = &res {
                                crate::flowprogress::FLOW.moved(1, slot_bytes(registry, leg).await);
                                if let Some(h) = hold {
                                    h.moved
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .push((leg, crate::volume::gem::Leg::new(r.dest_slab, r.dest_slot)));
                                }
                            }
                            (vol, vext, res.map(|_| ()), waited)
                        })
                        .buffer_unordered(flow_parallel().max(1))
                        .collect()
                        .await;
                    results.extend(one);
                    (results, times)
                };
                let (results, times) = results;
                spent.read += times.read;
                spent.write += times.write;
                spent.check += times.check;
                let copied = started.elapsed();
                let mut window_moved = 0u64;
                for (vol, vext, res, waited) in results {
                    spent.fence += waited;
                    match res {
                        Ok(_) => {
                            moved += 1;
                            pass_moved += 1;
                            window_moved += 1;
                        }
                        // The extent changed since the pass listed it (a
                        // copy-on-write took it, a discard freed it, another map's
                        // move took the slot): the next pass lists it again if it
                        // is still on the source.
                        Err(PlacementError::Busy { .. } | PlacementError::ExtentNotFound { .. }) => {}
                        // Still on the source (#574): listed again by the next
                        // pass, after a backoff. Only what is left on a
                        // source once it is done counts as not moved.
                        Err(e) => {
                            failed += 1;
                            pass_failed += 1;
                            tracing::error!(
                                "flow-over: extent {vol:?}/{vext}: {e}; it stays on the appliance and is tried again \
                                 in the next pass ({failed} failure(s) of 16)"
                            );
                            why_failed.add(&source_said, &e.to_string(), Some(format!("{}/{vext}", vol.0)));
                        }
                    }
                }
                spent.copy += copied;
                // The map, then the slots it no longer names — once for a
                // batch of moves (#331, #410), not once a window. Same order and
                // same reason as the data half: this runs on a machine that can
                // lose power at any point, and a slot table that has run ahead of
                // the map is a volume with a hole in it. Until this persist,
                // every source slot of the batch is still owed, never freed.
                unpersisted += window_moved;
                let give_up_now = failed > 16;
                if unpersisted > 0
                    && (unpersisted >= flow_batch() || last_persist.elapsed() >= flow_persist_every() || give_up_now)
                {
                    flow_persist(&engine, registry, &persist, &mut spent, hold.is_none()).await;
                    (unpersisted, last_persist) = (0, std::time::Instant::now());
                }
                // A handful of bad extents is a disk worth giving up on, and
                // giving up leaves the node exactly where it was: running from
                // the appliance.
                if give_up_now {
                    give_up().await;
                    why_failed.publish();
                    return None;
                }
                // Paced by the node's own I/O (#410): its latency while this
                // moves against its latency while it does not. Off the disk
                // during the pause, so the pause is also what measures it.
                let was = pace.paced;
                let pause = pace.after(FlowPace::signal());
                crate::flowprogress::FLOW.pace(pace.report());
                if pace.paced != was {
                    if pace.paced {
                        tracing::warn!("flow-over: backing off to {} at a time: {}", pace.window, pace.reason);
                    } else {
                        tracing::info!("flow-over: full speed again: {}", pace.reason);
                    }
                }
                if !pause.is_zero() {
                    crate::fglat::set_moving(false);
                    tokio::time::sleep(pause).await;
                    spent.paced += pause;
                    pace.paused += pause;
                }
                let before = spent.moves;
                spent.moves += window_moved;
                if spent.moves / 100 != before / 100 {
                    spent.say(moved);
                }
            }
        }
        if unpersisted > 0 {
            flow_persist(&engine, registry, &persist, &mut spent, hold.is_none()).await;
        }
        spent.say(moved);
        report(0);
        Some((moved, failed))
    }

    /// The wait before a pass that tries again what failed in the last one
    /// (#574): 0.5 s doubling to 10 s, `n` passes in a row with failures.
    pub(crate) fn flow_retry_backoff(n: u32) -> std::time::Duration {
        let ms = 500u64.saturating_mul(1u64 << n.saturating_sub(1).min(5));
        std::time::Duration::from_millis(ms.min(10_000))
    }

    /// A flow-over's persist (#331, #410): the map, then the source slots it
    /// no longer names are freed.
    async fn flow_persist<P, F>(
        engine: &crate::placement::PlacementEngine,
        registry: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        persist: &P,
        spent: &mut FlowSpent,
        release: bool,
    ) where
        P: Fn() -> F,
        F: std::future::Future<Output = ()>,
    {
        let t = std::time::Instant::now();
        persist().await;
        spent.persist += t.elapsed();
        spent.persists += 1;
        crate::flowprogress::FLOW.persisted();
        if !release {
            // Held for the validation (#412): freed once it passes.
            return;
        }
        let t = std::time::Instant::now();
        let mut r = registry.write().await;
        engine.release_owed(&mut r).await;
        drop(r);
        spent.release += t.elapsed();
    }

    /// Tries at writing a mismatched extent again before it counts as a
    /// drive that does not keep what it is given (#412).
    const VALIDATE_TRIES: u32 = 3;

    /// What a flow-over's validation found (#412).
    #[derive(Debug, Default)]
    pub(crate) struct Validation {
        /// Destination slots read back and found equal to their source.
        pub validated: u64,
        /// Destination slots only writable volumes name: written since the
        /// move, so not comparable (their golden's slots are checked).
        pub skipped: u64,
        /// Read back different from the source, at first.
        pub mismatched: u64,
        /// Of those, written again and then equal.
        pub repaired: u64,
        /// Still different after every try, or unreadable: (source, destination).
        pub unrepaired: Vec<(crate::volume::gem::Leg, crate::volume::gem::Leg, String)>,
        pub bytes: u64,
    }

    /// A slot's device, where its bytes start and how many: read and written
    /// with no lock held (#364).
    async fn slot_place(
        registry: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        leg: crate::volume::gem::Leg,
    ) -> Option<(Arc<dyn BlockDevice>, u64, u64)> {
        let r = registry.read().await;
        let s = r.get(&leg.slab_id)?;
        Some((s.device().clone(), s.data_offset() + leg.slot_idx * s.slot_size(), s.slot_size()))
    }

    /// Written again from the source until it reads back right, up to
    /// [`VALIDATE_TRIES`] times. `Ok(tries)`: equal after that many rewrites.
    async fn repair_slot(ddev: &Arc<dyn BlockDevice>, doff: u64, dest: crate::volume::gem::Leg, want: &[u8]) -> Result<u32, String> {
        use sha2::{Digest, Sha256};
        let want_hash = Sha256::digest(want);
        let mut got = vec![0u8; want.len()];
        for tries in 1..=VALIDATE_TRIES {
            {
                // Under the slot's fence: nothing else reads or moves it meanwhile.
                let _fence = crate::volume::fence::exclusive(dest).await;
                ddev.write(doff, want).await.map_err(|e| format!("writing it again: {e}"))?;
                ddev.flush().await.map_err(|e| format!("flushing it: {e}"))?;
            }
            ddev.read(doff, &mut got).await.map_err(|e| format!("reading it back: {e}"))?;
            if Sha256::digest(&got) == want_hash {
                return Ok(tries);
            }
        }
        Err(format!("reads back differently after {VALIDATE_TRIES} rewrites"))
    }

    /// One moved slot checked (#412): the destination read back from its
    /// device (O_DIRECT on a real drive: what the disk holds, not a cache)
    /// and the source read from forge's clone, sha256 against sha256. A
    /// mismatch goes to [`repair_slot`]. `Ok(tries)`: equal after that many
    /// rewrites (0 = equal as moved).
    async fn validate_slot(
        registry: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        src: crate::volume::gem::Leg,
        dest: crate::volume::gem::Leg,
    ) -> Result<u32, String> {
        use sha2::{Digest, Sha256};
        let (sdev, soff, slen) = slot_place(registry, src).await.ok_or("the source slab is gone")?;
        let (ddev, doff, dlen) = slot_place(registry, dest).await.ok_or("the destination slab is gone")?;
        if slen != dlen {
            return Err(format!("slot sizes differ: {slen} on the source, {dlen} here"));
        }
        let mut want = vec![0u8; slen as usize];
        sdev.read(soff, &mut want).await.map_err(|e| format!("reading the source: {e}"))?;
        let mut got = vec![0u8; dlen as usize];
        ddev.read(doff, &mut got).await.map_err(|e| format!("reading it back: {e}"))?;
        if Sha256::digest(&got) == Sha256::digest(&want) {
            return Ok(0);
        }
        repair_slot(&ddev, doff, dest, &want).await
    }

    /// The most one read of the validation takes from the disk, the flow-over's
    /// own run (#401): twice this is in memory, the disk's bytes and forge's.
    const VALIDATE_RUN_BYTES: u64 = 32 * 1024 * 1024;

    /// A window of moved slots, in destination order, as the reads the disk
    /// should be asked for (#544): neighbours on one slab together, up to
    /// `max_bytes`. Each run is one read.
    fn validation_runs(
        items: Vec<(crate::volume::gem::Leg, crate::volume::gem::Leg)>,
        slot_bytes_of: impl Fn(crate::drive::slab::SlabId) -> u64,
        max_bytes: u64,
    ) -> Vec<Vec<(crate::volume::gem::Leg, crate::volume::gem::Leg)>> {
        let mut runs: Vec<Vec<(crate::volume::gem::Leg, crate::volume::gem::Leg)>> = Vec::new();
        for item in items {
            let dest = item.1;
            if let Some(run) = runs.last_mut() {
                let last = run[run.len() - 1].1;
                let next_size = (run.len() as u64 + 1) * slot_bytes_of(dest.slab_id);
                if last.slab_id == dest.slab_id && last.slot_idx + 1 == dest.slot_idx && next_size <= max_bytes {
                    run.push(item);
                    continue;
                }
            }
            runs.push(vec![item]);
        }
        runs
    }

    /// One run checked (#544): the destination's neighbours in one read, their
    /// sources as they come from forge, compared extent by extent by sha256 off
    /// the runtime. What differs goes to [`repair_slot`] with the bytes already
    /// read. Any failure of the whole, a read error above all, sends each of
    /// its slots to [`validate_slot`] alone: a bad sector costs its own extent.
    async fn validate_run(
        registry: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        run: Vec<(crate::volume::gem::Leg, crate::volume::gem::Leg)>,
    ) -> Vec<(crate::volume::gem::Leg, crate::volume::gem::Leg, Result<u32, String>)> {
        use futures_util::StreamExt;
        use sha2::{Digest, Sha256};
        let whole = async {
            let (ddev, doff, slot) = slot_place(registry, run[0].1).await?;
            let slot = slot as usize;
            let dest_read = async {
                let mut buf = vec![0u8; run.len() * slot];
                match ddev.read(doff, &mut buf).await {
                    Ok(n) if n == buf.len() => Some(buf),
                    _ => None,
                }
            };
            let sources = futures_util::stream::iter(run.iter().copied())
                .map(|(src, _)| async move {
                    let (sdev, soff, slen) = slot_place(registry, src).await?;
                    if slen as usize != slot {
                        return None;
                    }
                    let mut want = vec![0u8; slen as usize];
                    sdev.read(soff, &mut want).await.ok()?;
                    Some(want)
                })
                .buffered(flow_parallel())
                .collect::<Vec<_>>();
            let (got, wants) = tokio::join!(dest_read, sources);
            let got = got?;
            let wants: Vec<Vec<u8>> = wants.into_iter().collect::<Option<_>>()?;
            let compared = tokio::task::spawn_blocking(move || {
                let same: Vec<bool> =
                    got.chunks(slot).zip(&wants).map(|(g, w)| Sha256::digest(g) == Sha256::digest(w)).collect();
                (same, wants)
            })
            .await
            .ok()?;
            Some((ddev, doff, slot as u64, compared))
        }
        .await;
        let mut out = Vec::with_capacity(run.len());
        match whole {
            Some((ddev, doff, slot, (same, wants))) => {
                for (i, ((src, dest), want)) in run.into_iter().zip(wants).enumerate() {
                    let r = if same[i] { Ok(0) } else { repair_slot(&ddev, doff + i as u64 * slot, dest, &want).await };
                    out.push((src, dest, r));
                }
            }
            None => {
                for (src, dest) in run {
                    let r = validate_slot(registry, src, dest).await;
                    out.push((src, dest, r));
                }
            }
        }
        out
    }

    /// Check what a flow-over moved before the node stops depending on forge
    /// (#412, the owner: "a post-flow-over validation via sha", on every
    /// flow-over). Every destination slot a sealed volume names is compared
    /// with its source; a slot only writable volumes name has been written
    /// since and is counted as skipped (its golden's slots are what is
    /// checked). Paced like the flow-over (#410). Reported in health.
    pub(crate) async fn validate_flow(
        gem: &crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>,
        registry: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        held: &FlowHeld,
        sealed: &std::collections::HashSet<crate::volume::VolumeId>,
    ) -> Validation {
        let moved: Vec<_> = held.moved.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut out = Validation::default();
        let began = std::time::Instant::now();
        // Which destination slots a sealed volume names now.
        let named: std::collections::HashSet<crate::volume::gem::Leg> = {
            let _pin = match crate::volume::gem::pin_resident(gem).await {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::error!("flow-over validation: loading extent maps: {e}");
                    None
                }
            };
            // Every sealed volume's own map: a slot a golden shares with its
            // clones is listed once by `slab_extents`, under whichever map it
            // meets first.
            let dests: std::collections::HashSet<_> = moved.iter().map(|(_, d)| d.slab_id).collect();
            let g = gem.read().await;
            sealed
                .iter()
                .filter_map(|vol| g.volume_extents(vol))
                .flat_map(|it| it.flat_map(|(_, loc)| loc.legs().collect::<Vec<_>>()))
                .filter(|leg| dests.contains(&leg.slab_id))
                .collect()
        };
        let mut seen = std::collections::HashSet::new();
        let mut items = Vec::new();
        for (src, dest) in moved {
            if !seen.insert(dest) {
                continue;
            }
            if named.contains(&dest) {
                items.push((src, dest));
            } else {
                out.skipped += 1;
            }
        }
        // In the order the disk holds them (#544): a window goes over the disk
        // once, and neighbours are one read.
        items.sort_by_key(|(_, dest): &(crate::volume::gem::Leg, crate::volume::gem::Leg)| (dest.slab_id.0, dest.slot_idx));
        let slot_sizes: std::collections::HashMap<crate::drive::slab::SlabId, u64> = {
            let r = registry.read().await;
            items.iter().filter_map(|(_, d)| r.get(&d.slab_id).map(|s| (d.slab_id, s.slot_size()))).collect()
        };
        let total = items.len() as u64;
        let report = |out: &Validation, state: &'static str| {
            let secs = began.elapsed().as_secs_f64();
            crate::flowprogress::FLOW.validation(crate::flowprogress::ValidationReport {
                state,
                total,
                validated: out.validated,
                skipped: out.skipped,
                mismatched: out.mismatched,
                repaired: out.repaired,
                unrepaired: out.unrepaired.len() as u64,
                bytes: out.bytes,
                seconds: secs,
                mb_per_s: if secs > 0.0 { out.bytes as f64 / 1e6 / secs } else { 0.0 },
            });
        };
        report(&out, "running");
        let line = format!("Flow-over: validating {total} extent(s) against the appliance by sha256 (#412)");
        println!("{line}");
        tracing::info!("{line}");
        let mut pace = FlowPace::new(flow_window(), FlowPace::from_env());
        let mut items = std::collections::VecDeque::from(items);
        while !items.is_empty() {
            let n = pace.window.min(items.len());
            let window: Vec<_> = items.drain(..n).collect();
            crate::fglat::set_moving(true);
            let mut results = Vec::with_capacity(window.len());
            for run in validation_runs(window, |id| slot_sizes.get(&id).copied().unwrap_or(0), VALIDATE_RUN_BYTES) {
                results.extend(validate_run(registry, run).await);
            }
            for (src, dest, r) in results {
                let len = slot_bytes(registry, dest).await;
                match r {
                    Ok(0) => {
                        out.validated += 1;
                        out.bytes += len;
                    }
                    Ok(tries) => {
                        out.validated += 1;
                        out.mismatched += 1;
                        out.repaired += 1;
                        out.bytes += len;
                        tracing::warn!(
                            "flow-over validation: slot {} of {} read back differently from the appliance's; \
                             written again, equal after {tries} rewrite(s)",
                            dest.slot_idx,
                            dest.slab_id
                        );
                    }
                    Err(why) => {
                        out.mismatched += 1;
                        tracing::error!(
                            "flow-over validation: slot {} of {} (from slot {} of {}): {why}",
                            dest.slot_idx,
                            dest.slab_id,
                            src.slot_idx,
                            src.slab_id
                        );
                        out.unrepaired.push((src, dest, why));
                    }
                }
            }
            report(&out, "running");
            let pause = pace.after(FlowPace::signal());
            if !pause.is_zero() {
                crate::fglat::set_moving(false);
                tokio::time::sleep(pause).await;
            }
        }
        crate::fglat::set_moving(false);
        report(&out, if out.unrepaired.is_empty() { "passed" } else { "corrupt" });
        let line = format!(
            "Flow-over: validated {} extent(s) in {:.1}s ({} repaired, {} not, {} written since and skipped)",
            out.validated,
            began.elapsed().as_secs_f64(),
            out.repaired,
            out.unrepaired.len(),
            out.skipped
        );
        println!("{line}");
        tracing::info!("{line}");
        out
    }

    /// Point every map that names a destination slot that would not read back
    /// right at its source again (#412): the node reads those extents from
    /// forge, correctly, rather than from a disk that does not keep them.
    /// The caller persists.
    pub(crate) async fn revert_to_sources(
        gem: &crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>,
        pairs: &[(crate::volume::gem::Leg, crate::volume::gem::Leg, String)],
    ) -> usize {
        let mut fences = Vec::with_capacity(pairs.len());
        for (_, dest, _) in pairs {
            fences.push(crate::volume::fence::exclusive(*dest).await);
        }
        let moves: std::collections::HashMap<_, _> = pairs.iter().map(|(src, dest, _)| (*dest, *src)).collect();
        let n = gem.write().await.rewrite_legs(&moves);
        drop(fences);
        n
    }

    /// After a flow-over (#412): validate what it moved, and let go of the
    /// appliance's slots only once that passes. `Err` is FlowOverCorrupt:
    /// the extents that would not read back are read from the appliance
    /// again (persisted), and the caller does not lay local boot, retire the
    /// sources or report the install. Cut anywhere (a power cut), nothing
    /// has been let go and nothing reported: the next boot moves and checks
    /// again (the install intent stays `install`, #220).
    pub(crate) async fn settle_flow<P, F>(
        gem: &crate::lockwatch::TrackedRwLock<crate::volume::gem::GlobalExtentMap>,
        registry: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        held: &FlowHeld,
        sealed: &std::collections::HashSet<crate::volume::VolumeId>,
        disk: &str,
        persist: P,
    ) -> Result<Validation, String>
    where
        P: Fn() -> F,
        F: std::future::Future<Output = ()>,
    {
        let checked = validate_flow(gem, registry, held, sealed).await;
        if !checked.unrepaired.is_empty() {
            let n = checked.unrepaired.len();
            let reverted = revert_to_sources(gem, &checked.unrepaired).await;
            persist().await;
            let why = format!(
                "FlowOverCorrupt: {n} extent(s) on {disk} do not read back what was written, after \
                 {VALIDATE_TRIES} rewrites each: the drive or its path is faulty. Those extents are read \
                 from the appliance again ({reverted} reference(s)); the node does not go local"
            );
            tracing::error!("flow-over: {why}");
            println!("ERROR: {why}");
            return Err(why);
        }
        let freed = free_held(registry, held).await;
        tracing::info!("flow-over: validated; {freed} source slot(s) on the appliance let go");
        Ok(checked)
    }

    /// Slots let go at a time: about a page of the slot table (#521).
    const FREE_HELD_BATCH: usize = 64;

    /// Free the source slots a flow-over held (#412), once its validation
    /// passed and the map naming their copies is durable.
    ///
    /// By batches, the round trips with no lock (#521): ~3,300 slots a table
    /// write and a discard each to forge, with the registry held, stopped
    /// every volume's I/O and every API call for 18.7 s on pvetest1. A slot is
    /// discarded while still owned, so nothing can have taken it; nothing
    /// reads it, since the map naming its copy is durable.
    pub(crate) async fn free_held(
        registry: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        held: &FlowHeld,
    ) -> usize {
        let mut by_slab: std::collections::HashMap<crate::drive::slab::SlabId, Vec<u64>> = Default::default();
        for (leg, _) in held.moved.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            by_slab.entry(leg.slab_id).or_default().push(leg.slot_idx);
        }
        for leg in held.zeroed.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            by_slab.entry(leg.slab_id).or_default().push(leg.slot_idx);
        }
        let mut freed = 0;
        for (id, mut slots) in by_slab {
            slots.sort_unstable();
            slots.dedup();
            let Some(table) = registry.read().await.get(&id).map(|s| s.table()) else { continue };
            for batch in slots.chunks(FREE_HELD_BATCH) {
                match free_held_batch(registry, id, &table, batch).await {
                    Ok(n) => freed += n,
                    Err(e) => tracing::warn!("flow-over: freeing {} slot(s) of {id} from {}: {e}", batch.len(), batch[0]),
                }
            }
        }
        freed
    }

    async fn free_held_batch(
        registry: &crate::lockwatch::TrackedRwLock<crate::drive::slab_registry::SlabRegistry>,
        id: crate::drive::slab::SlabId,
        table: &crate::drive::slottable::SlotTable,
        batch: &[u64],
    ) -> crate::drive::DriveResult<usize> {
        let pre = table.read_many(batch).await?;
        let (owned, discarder) = match registry.read().await.get(&id) {
            Some(slab) => slab.plan_free(batch, &pre).await?,
            None => return Ok(0),
        };
        if owned.len() != batch.len() {
            tracing::warn!("flow-over: {} of {} slot(s) of {id} were already free", batch.len() - owned.len(), batch.len());
        }
        if let Some(d) = discarder {
            d.discard(&owned).await;
        }
        match registry.write().await.get_mut(&id) {
            Some(slab) => slab.free_planned(&owned, &pre).await,
            None => Ok(0),
        }
    }

    /// The longest pause the pacing takes between two windows.
    const FLOW_PACE_MAX: std::time::Duration = std::time::Duration::from_secs(5);
    /// The shortest: long enough to see the node without the flow-over.
    const FLOW_PACE_MIN: std::time::Duration = std::time::Duration::from_millis(250);
    /// Requests in a window before its latency counts.
    const FLOW_PACE_SAMPLES: u64 = 5;

    /// What the pacing reads (#410): the p90 of the node's reads and writes
    /// and of its flushes, in the last few seconds of this flow-over moving,
    /// and over the last two minutes without it (its pauses, the boot grace
    /// before it), each with its count.
    #[derive(Debug, Default, Clone, Copy)]
    struct PaceSignal {
        io: Option<(std::time::Duration, u64)>,
        flush: Option<(std::time::Duration, u64)>,
        still_io: Option<(std::time::Duration, u64)>,
        still_flush: Option<(std::time::Duration, u64)>,
    }

    /// The thresholds (#410): a class is over when its p90 while moving is
    /// past its floor and past `ratio` × its p90 without the flow-over.
    #[derive(Debug, Clone, Copy)]
    struct PaceBounds {
        on: bool,
        io_floor: std::time::Duration,
        flush_floor: std::time::Duration,
        ratio: f64,
    }

    /// Pacing the flow-over to the node's own I/O (#410; it was the
    /// destination's flush time, #282, and any foreground I/O at all, #269).
    ///
    /// Flat out while the node's reads, writes and flushes take about what
    /// they take without the flow-over. When one class's p90 while it moves
    /// passes its floor (`STORMBLOCK_FLOW_FG_IO_MS` 25,
    /// `STORMBLOCK_FLOW_FG_FLUSH_MS` 100) and `STORMBLOCK_FLOW_FG_RATIO` (3)
    /// times what it takes without it, the window halves and the flow-over
    /// pauses about that long (0.25–5 s), which also measures the node
    /// without it; under, the window doubles back. A disk that is slow anyway
    /// (a drive-managed SMR disk, a DRAM-less SSD flushing what it was
    /// handed) is slow either way, and is moved onto at full speed: backing
    /// off from it bought nothing and held server8's SSD to ~1 MB/s.
    /// `STORMBLOCK_FLOW_PACE=0` turns it off.
    struct FlowPace {
        window: usize,
        max: usize,
        bounds: PaceBounds,
        paced: bool,
        /// The last thing the pacing went by, said in health.
        reason: String,
        last: PaceSignal,
        /// The node without the flow-over, as last measured.
        still_io: Option<std::time::Duration>,
        still_flush: Option<std::time::Duration>,
        paused: std::time::Duration,
        pauses: u64,
    }

    impl FlowPace {
        fn from_env() -> PaceBounds {
            let ms = |k: &str, d: u64| {
                std::time::Duration::from_millis(std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d))
            };
            PaceBounds {
                on: std::env::var("STORMBLOCK_FLOW_PACE").map(|v| v.trim() != "0").unwrap_or(true),
                io_floor: ms("STORMBLOCK_FLOW_FG_IO_MS", 25),
                flush_floor: ms("STORMBLOCK_FLOW_FG_FLUSH_MS", 100),
                ratio: std::env::var("STORMBLOCK_FLOW_FG_RATIO")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .filter(|r: &f64| *r >= 1.0)
                    .unwrap_or(3.0),
            }
        }

        fn new(max: usize, bounds: PaceBounds) -> Self {
            FlowPace {
                window: max.max(1),
                max: max.max(1),
                bounds,
                paced: false,
                reason: "starting: flat out".into(),
                last: PaceSignal::default(),
                still_io: None,
                still_flush: None,
                paused: std::time::Duration::ZERO,
                pauses: 0,
            }
        }

        /// The signal now, from `fglat`.
        fn signal() -> PaceSignal {
            use crate::fglat::{quantile, Class};
            let (busy, still) = (std::time::Duration::from_secs(5), std::time::Duration::from_secs(120));
            PaceSignal {
                io: quantile(Class::Io, true, busy, 0.9),
                flush: quantile(Class::Flush, true, busy, 0.9),
                still_io: quantile(Class::Io, false, still, 0.9),
                still_flush: quantile(Class::Flush, false, still, 0.9),
            }
        }

        /// After a window, given the signal: how long to pause before the next.
        fn after(&mut self, sig: PaceSignal) -> std::time::Duration {
            self.last = sig;
            let enough = |x: Option<(std::time::Duration, u64)>| x.filter(|(_, n)| *n >= FLOW_PACE_SAMPLES).map(|(d, _)| d);
            if let Some(d) = sig.still_io.filter(|(_, n)| *n >= 3).map(|(d, _)| d) {
                self.still_io = Some(d);
            }
            if let Some(d) = sig.still_flush.filter(|(_, n)| *n >= 3).map(|(d, _)| d) {
                self.still_flush = Some(d);
            }
            let b = self.bounds;
            let over = |what: &str, busy: Option<std::time::Duration>, still: Option<std::time::Duration>, floor| {
                let busy = busy?;
                let past_still = still.is_none_or(|s| busy.as_secs_f64() > b.ratio * s.as_secs_f64());
                (busy > floor && past_still).then(|| {
                    let without = still.map(|s| format!("{} ms", s.as_millis())).unwrap_or_else(|| "not measured yet".into());
                    (busy, format!("the node's {what} p90 is {} ms while moving, {without} without", busy.as_millis()))
                })
            };
            let worst = [
                over("reads/writes", enough(sig.io), self.still_io, b.io_floor),
                over("flushes", enough(sig.flush), self.still_flush, b.flush_floor),
            ]
            .into_iter()
            .flatten()
            .max_by_key(|(d, _)| *d);
            match worst {
                Some((busy, why)) if b.on => {
                    self.window = (self.window / 2).max(1);
                    self.paced = true;
                    self.pauses += 1;
                    self.reason = why;
                    busy.clamp(FLOW_PACE_MIN, FLOW_PACE_MAX)
                }
                _ => {
                    self.window = (self.window * 2).min(self.max);
                    if self.window == self.max {
                        self.paced = false;
                    }
                    self.reason = if !b.on {
                        "pacing off (STORMBLOCK_FLOW_PACE=0)".into()
                    } else if enough(sig.io).is_none() && enough(sig.flush).is_none() {
                        "the node is idle: flat out".into()
                    } else {
                        "the node's own I/O takes what it takes without the flow-over: flat out".into()
                    };
                    std::time::Duration::ZERO
                }
            }
        }

        fn report(&self) -> crate::flowprogress::Pace {
            let ms = |d: Option<(std::time::Duration, u64)>| d.map(|(d, _)| d.as_secs_f64() * 1e3);
            crate::flowprogress::Pace {
                window: self.window,
                max_window: self.max,
                state: if self.paced { "backing_off" } else { "full" },
                reason: self.reason.clone(),
                io_p90_ms: ms(self.last.io),
                flush_p90_ms: ms(self.last.flush),
                still_io_p90_ms: self.still_io.map(|d| d.as_secs_f64() * 1e3),
                still_flush_p90_ms: self.still_flush.map(|d| d.as_secs_f64() * 1e3),
                pauses: self.pauses,
                paused_seconds: self.paused.as_secs_f64(),
            }
        }
    }

    /// Where a flow-over's time went (#331).
    #[derive(Default)]
    struct FlowSpent {
        began: Option<std::time::Instant>,
        moves: u64,
        /// Persists made (#410: one a batch).
        persists: u64,
        fence: std::time::Duration,
        copy: std::time::Duration,
        /// Inside the copy (#490): reading the sources (over NVMe/TCP),
        /// writing the copies and reading them back. Reads overlap writes.
        read: std::time::Duration,
        write: std::time::Duration,
        check: std::time::Duration,
        persist: std::time::Duration,
        release: std::time::Duration,
        /// Pauses to let a slow destination disk drain (#282).
        paced: std::time::Duration,
    }

    impl FlowSpent {
        fn say(&mut self, moved: u64) {
            let began = *self.began.get_or_insert_with(std::time::Instant::now);
            let secs = began.elapsed().as_secs_f64().max(1e-9);
            let (zeroed, mb) = crate::flowprogress::FLOW.snapshot().map(|p| (p.zeroed, p.mb_per_s)).unwrap_or((0, 0.0));
            let line = format!(
                "flow-over: {moved} moved ({zeroed} all zeros, not copied) in {secs:.1}s ({:.0}/h, {mb:.1} MB/s): fence {:.1}s, copy {:.1}s (read {:.1}s, write {:.1}s, read back {:.1}s), persist {:.1}s ({} persists), release {:.1}s, paced {:.1}s",
                moved as f64 * 3600.0 / secs,
                self.fence.as_secs_f64(),
                self.copy.as_secs_f64(),
                self.read.as_secs_f64(),
                self.write.as_secs_f64(),
                self.check.as_secs_f64(),
                self.persist.as_secs_f64(),
                self.persists,
                self.release.as_secs_f64(),
                self.paced.as_secs_f64(),
            );
            println!("{line}");
            tracing::info!("{line}");
        }
    }

    /// Move the goldens onto the disk the boot laid out, in the background.
    ///
    /// Only the system half, and only ever the system half. A data slab is being
    /// written the whole time it is mounted — logs, state, claims — and moving its
    /// extents out from under a live filesystem corrupted every one of them on the
    /// first machine it was tried on.
    ///
    /// "The goldens survive it because nothing writes to them" was only half
    /// true. The system half holds clones that are written too (`cni-bin`, the
    /// `-logs` volumes), and every clone reads its golden's slots. The corruption
    /// was the move racing the I/O, not the writing itself. The slot fence closes
    /// that race (#239, see [`flow_system_half`]); the data half still moves only
    /// before anything is exported.
    ///
    /// The system half, its legs and the flow-over, from the running node
    /// (#623 step 3): what boot-local does with `--system-disk`,
    /// `--local-disk` and `--system-leg` before it hands over, done in the
    /// live engine. The system half is laid on `system_disk`, the data half on
    /// `data_disk` (the node-data set), each other leg's system slab given to
    /// the engine, the claim's slabs quarantined as the flow-over's sources,
    /// the handover record written (a restart of the engine finishes the
    /// flow-over), and the flow-over started.
    #[cfg(target_os = "linux")]
    pub(crate) async fn runtime_take(
        state: &Arc<AppState>,
        data_disk: &str,
        system_disk: &str,
        legs: &[String],
    ) -> anyhow::Result<String> {
        use crate::drive::handover::{InstallTicket, Record, DEFAULT_PATH, INSTALL_TICKET_PATH};
        let path = std::path::Path::new(DEFAULT_PATH);
        let mut record = Record::read(path);
        let root = record.as_ref().and_then(|r| r.devices.iter().find(|d| d.dev_id == 0).map(|d| d.volume.clone()));
        let sources: Vec<String> = record.as_ref().map(|r| r.slabs.clone()).unwrap_or_default();
        let (flow, _) = {
            let mut vm = state.volume_manager.lock().await;
            take_local_disks(&mut vm, data_disk, Some(system_disk), None, "hot", false, root.as_deref()).await?
        };
        let Some(mut flow) = flow else {
            anyhow::bail!("{system_disk} and {data_disk} hold this release already: nothing to flow over");
        };
        let mut ids = Vec::new();
        for leg in legs {
            let dev = open_storage(leg).await?;
            let found = crate::drive::discover::slabs_in_partitions(&dev).await;
            let registry = state.volume_manager.lock().await.registry().clone();
            for f in found.into_iter().filter(|f| f.slab.role() == crate::drive::slab::SlabRole::System) {
                ids.push(f.slab.slab_id().0.to_string());
                registry.write().await.add(f.slab);
            }
        }
        flow.legs = ids;
        flow.leg_disks = legs.to_vec();
        quarantine_flow_sources(&*state.volume_manager.lock().await, &flow).await;
        if let Some(r) = record.as_mut() {
            for p in [flow.disk.clone(), data_disk.to_string()].into_iter().chain(legs.iter().cloned()) {
                if !r.slabs.contains(&p) {
                    r.slabs.push(p);
                }
            }
            r.flow_over = Some(flow.clone());
            r.local_boot = Some(flow.disk.clone());
            r.system_legs = legs.to_vec();
            if let Err(e) = r.write(path) {
                tracing::warn!("install: the handover record not written ({e}): an engine restart would not finish this flow-over (#623)");
            }
        }
        let install = InstallTicket::read(std::path::Path::new(INSTALL_TICKET_PATH));
        let said = format!("onto {} (system) and {data_disk} (data), legs {}", flow.disk, legs.join(" "));
        spawn_flow_over(state, flow.clone(), Some((flow.disk.clone(), sources)), install);
        Ok(said)
    }

    /// One extent per lock cycle, so root I/O interleaves with the copy instead of
    /// stalling behind the whole migration.
    #[cfg(target_os = "linux")]
    fn spawn_flow_over(
        state: &Arc<AppState>,
        flow: crate::drive::handover::FlowOver,
        then_local_boot: Option<(String, Vec<String>)>,
        install: Option<crate::drive::handover::InstallTicket>,
    ) {
        use crate::drive::slab::SlabId;

        // A diagnostic boot touches no local drive (#629). /init laid none,
        // so no hand-over should name a flow-over; if one does, it is not run.
        if let Some(why) = crate::boot_mode::refuses("the flow-over") {
            tracing::error!("flow-over onto {}: {why}", flow.disk);
            return;
        }
        let Ok(dest) = uuid::Uuid::parse_str(&flow.system_slab).map(SlabId) else {
            tracing::warn!(
                "flow-over: the handover names system slab {} on {}, which is not a uuid — \
                 the goldens stay on the appliance",
                flow.system_slab,
                flow.disk
            );
            return;
        };
        // An install boot waits less for the node's boot (#448).
        let is_install = install.is_some();
        let gem_arc = state.gem.clone();
        let reg_arc = state.slab_registry.clone();
        let flow_remaining = state.flow_over_remaining.clone();
        let flow_stalled = state.flow_over_stalled.clone();
        let data_dir = state.data_dir.clone();
        // Weak, so a migration in flight cannot keep the whole engine alive past
        // a shutdown that is trying to end.
        let state_for_persist = Arc::downgrade(state);
        // An install that cannot finish says so (#574): a final state for
        // the installer, not a wait that times out.
        let install_failed = {
            let install = install.clone();
            move |why: String| {
                let install = install.clone();
                async move {
                    let _ = crate::install_progress::append(
                        std::path::Path::new(crate::install_progress::RUN),
                        "stage", "failed", "failed", &why, crate::install_progress::now(),
                    );
                    if let Some(t) = install {
                        report_install_stage(&t, "failed", Some(&why)).await;
                    }
                }
            }
        };
        tokio::spawn(crate::lockwatch::named("the flow-over", async move {
            // Every slab that is not a data slab and is not the destination. On a
            // node that has just adopted, that is the appliance's system slab —
            // the local one is registered too, and migrating it into itself would
            // be a long way of doing nothing.
            let locals = flow_locals(&flow);
            let sources: Vec<SlabId> = {
                let reg = reg_arc.read().await;
                reg.iter()
                    .filter(|(id, s)| !s.is_data() && **id != dest && !locals.contains(id))
                    .map(|(id, _)| *id)
                    .collect()
            };
            // The disk boots on its own once it holds everything — and only then.
            // An install the appliance asked for is done at that point, and only
            // at that point (#148): `local` on a disk that cannot boot would
            // leave the machine nothing to boot.
            let install_failed_boot = install_failed.clone();
            let local_boot = |job: Option<(String, Vec<String>)>| async move {
                let tried = job.is_some();
                let booted = match job {
                    Some((disk, sources)) => match run_local_boot(&disk, &sources).await {
                        Ok(bootable) => bootable,
                        Err(e) => {
                            println!("Local boot: {disk}: {e}");
                            tracing::warn!("local boot on {disk}: {e}");
                            false
                        }
                    },
                    None => false,
                };
                // The install's record on this host (#616): whatever the
                // appliance hears, the node's own page says it.
                let run = std::path::Path::new(crate::install_progress::RUN);
                let at = crate::install_progress::now();
                if booted {
                    let _ = crate::install_progress::append(run, "step", "flow-over", "done", "", at);
                    let _ = crate::install_progress::append(run, "step", "laid", "done", "the disk boots on its own", at);
                    let _ = crate::install_progress::append(run, "stage", "laid", "done", "", at);
                } else if tried {
                    let _ = crate::install_progress::append(run, "step", "laid", "failed", "the disk was laid and does not boot on its own", at);
                }
                match install {
                    // Laid: the intent goes back to local, and the report the
                    // first boot off the disk makes is left on the disk
                    // (through the state volume) for it (#220).
                    Some(t) if booted => {
                        let done = report_installed(&t, "laid").await == ReportOutcome::Done;
                        if done {
                            if let Some(dir) = data_dir.as_deref() {
                                let at = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0);
                                let rep = crate::drive::handover::InstallReport {
                                    ticket: t,
                                    state: "laid".into(),
                                    laid_at: at,
                                    reported_at: None,
                                    reason: None,
                                };
                                match rep.write(dir) {
                                    Ok(()) => println!("Install: laid; the first boot off this disk reports booted"),
                                    Err(e) => tracing::warn!("install report: {}: {e}", dir.display()),
                                }
                            }
                        }
                    }
                    Some(t) => {
                        println!(
                            "Install: not reported done to {} - the disk does not boot on its own; \
                             the intent stays install",
                            t.boothost
                        );
                        if tried {
                            install_failed_boot("the disk was laid and does not boot on its own".into()).await;
                        }
                    }
                    None => {}
                }
            };
            // And the data half, after the goldens, when this boot did not seed
            // it before exporting (#285): the appliance's data slabs into the
            // local data slab, while the volumes on them are written.
            let data_dest = if flow.data_flow { uuid::Uuid::parse_str(&flow.data_slab).ok().map(SlabId) } else { None };
            let data: Option<(SlabId, Vec<SlabId>)> = match data_dest {
                Some(dd) => {
                    let reg = reg_arc.read().await;
                    Some((dd, data_flow_sources(&reg, dd, &locals)))
                }
                None => None,
            };
            let data_left = match &data {
                Some((_, ds)) if !ds.is_empty() => extents_on(&gem_arc, ds).await,
                _ => 0,
            };
            // What the node stops depending on once everything has moved
            // (#358): the appliance's slabs, reached over the network. A local
            // slab is never retired here, whatever list it is in.
            let retire: Vec<SlabId> = {
                let reg = reg_arc.read().await;
                sources
                    .iter()
                    .chain(data.iter().flat_map(|(_, d)| d.iter()))
                    .filter(|id| {
                        reg.get(id).is_some_and(|s| {
                            matches!(
                                s.device().device_type(),
                                crate::drive::DriveType::NvmeTcp | crate::drive::DriveType::Iscsi
                            )
                        })
                    })
                    .copied()
                    .collect()
            };
            // Every slab the flow-over empties: what is left on them at the
            // end is what did not move (#574).
            let all_sources: Vec<SlabId> =
                sources.iter().chain(data.iter().flat_map(|(_, d)| d.iter())).copied().collect();
            let retire_sources = {
                let state_for_persist = state_for_persist.clone();
                move |retire: Vec<SlabId>| async move {
                    let Some(state) = state_for_persist.upgrade() else { return };
                    let mut retired = 0;
                    for id in retire {
                        // Only the bookkeeping under the manager; the persist
                        // after, with it let go (#364, #415).
                        let r = state.volume_manager.lock().await.retire_drained_slab(id).await;
                        match r {
                            Ok(true) => {
                                retired += 1;
                                println!(
                                    "Flow-over: slab {} (the appliance's) is no longer used; persists no longer flush it (#358)",
                                    id.0
                                )
                            }
                            Ok(false) => tracing::info!("flow-over: slab {} still holds something; kept", id.0),
                            Err(e) => tracing::warn!("flow-over: slab {}: {e}", id.0),
                        }
                    }
                    if retired > 0 {
                        crate::volume::VolumeManager::persist_detached(&state.volume_manager).await;
                    }
                }
            };
            if sources.is_empty() && data_left == 0 {
                flow_remaining.store(0, std::sync::atomic::Ordering::Relaxed);
                tracing::info!("flow-over: nothing left to move onto {}", flow.disk);
                local_boot(then_local_boot).await;
                retire_sources(retire).await;
                return;
            }
            println!(
                "Flow-over: moving {} slab(s) onto {} in the background{}",
                sources.len() + data.as_ref().map(|(_, d)| d.len()).unwrap_or(0),
                flow.disk,
                if data_left > 0 { format!(" (the data half, {data_left} extent(s), after the system half)") } else { String::new() }
            );
            // The node boots first (#278); what is left is reported meanwhile,
            // so a settle check (#260) does not read the wait as done.
            let grace = flow_boot_grace_for(is_install);
            if !grace.is_zero() {
                let left = extents_on(&gem_arc, &sources).await + data_left;
                flow_remaining.store(left as i64, std::sync::atomic::Ordering::Relaxed);
                let (waited, quiet) = wait_for_boot_quiet(grace, FLOW_BOOT_QUIET).await;
                println!(
                    "Flow-over: starting after {:.1}s ({})",
                    waited.as_secs_f64(),
                    if quiet {
                        format!("the node's volume I/O was still for {}s", FLOW_BOOT_QUIET.as_secs())
                    } else {
                        format!("the boot grace of {}s ran out", grace.as_secs())
                    }
                );
            }
            // Detached (#269): the manager is held only to take the records, so
            // the API does not wait behind the flushes of a persist that runs
            // after every extent moved.
            let persist = || async {
                if let Some(state) = state_for_persist.upgrade() {
                    crate::volume::VolumeManager::persist_detached(&state.volume_manager).await;
                }
            };
            // What the boot read from the appliance (#411): its initramfs
            // engine counted it and stood down before this one started.
            let n = crate::flowhot::load(std::path::Path::new(crate::flowhot::HANDOVER_FILE));
            if n > 0 {
                println!("Flow-over: {n} extent(s) the boot read from the appliance go first");
            }
            let (mut moved, mut failed) = (0u64, 0u64);
            // What it moved, its sources held until the validation (#412).
            let held = FlowHeld::default();
            if !sources.is_empty() {
                let Some((m, f)) = flow_slabs_held(
                    &gem_arc,
                    &reg_arc,
                    &sources,
                    dest,
                    persist,
                    Some(&*flow_remaining),
                    data_left,
                    Some(&held),
                )
                .await
                else {
                    let why = flow_stall_reason(&reg_arc, dest, "system").await;
                    tracing::error!(
                        "flow-over: too many failures — abandoning {}; the node keeps running from \
                         the appliance: {why}",
                        flow.disk
                    );
                    println!("WARNING: flow-over onto {} stopped: {why}", flow.disk);
                    crate::flowprogress::FLOW.finish("stopped");
                    *flow_stalled.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.clone());
                    install_failed(format!("the flow-over onto {} stopped: {why}", flow.disk)).await;
                    return;
                };
                moved += m;
                failed += f;
            }
            if let Some((data_dest, data_sources)) = data.filter(|(_, d)| !d.is_empty()) {
                let started = std::time::Instant::now();
                let Some((m, f)) = flow_slabs_held(
                    &gem_arc,
                    &reg_arc,
                    &data_sources,
                    data_dest,
                    persist,
                    Some(&*flow_remaining),
                    0,
                    Some(&held),
                )
                .await
                else {
                    let why = flow_stall_reason(&reg_arc, data_dest, "data").await;
                    tracing::error!(
                        "flow-over: too many failures in the data half — abandoning {}; its writes \
                         go on landing on it, and the rest stays on the appliance: {why}",
                        flow.disk
                    );
                    println!("WARNING: flow-over of the data half onto {} stopped: {why}", flow.disk);
                    crate::flowprogress::FLOW.finish("stopped");
                    *flow_stalled.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.clone());
                    install_failed(format!("the flow-over of the data half onto {} stopped: {why}", flow.disk)).await;
                    return;
                };
                println!(
                    "Flow-over: data half moved - {m} extent(s) onto {} in {:.1}s, in the background (#285)",
                    flow.disk,
                    started.elapsed().as_secs_f64()
                );
                moved += m;
                failed += f;
            }
            crate::flowhot::set_sources(&[]);
            // Its span ends here (#676): health's seconds and rates are of the
            // flow-over that ran, not the time since it started.
            crate::flowprogress::FLOW.finish("done");
            tracing::info!("flow-over complete: {moved} extent(s) migrated, {failed} failed");
            // The span health now holds still, said where a test install
            // can see it: its health is read after the reboot (#676).
            let span = crate::flowprogress::FLOW.span_said().map(|s| format!(" {s}")).unwrap_or_default();
            println!("Flow-over complete: {moved} extent(s) now on {}{span}", flow.disk);
            // What did not move is what is still on a source (#574), not the
            // failures along the way: a failed extent stays on its source and
            // the next pass moves it.
            let left = extents_on(&gem_arc, &all_sources).await;
            if failed > 0 && left == 0 {
                println!(
                    "Flow-over: {failed} failure(s) along the way; every extent moved on a later pass"
                );
            }
            if left == 0 {
                // Proven before the node stops depending on forge (#412):
                // every moved extent a sealed volume names, read back from
                // the disk and compared with the appliance's.
                let sealed: std::collections::HashSet<crate::volume::VolumeId> = match state_for_persist.upgrade() {
                    Some(st) => {
                        let vm = st.volume_manager.lock().await;
                        vm.volume_ids().into_iter().filter(|id| vm.is_sealed(id)).collect()
                    }
                    None => return,
                };
                if let Err(why) = settle_flow(&gem_arc, &reg_arc, &held, &sealed, &flow.disk, persist).await {
                    *flow_stalled.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.clone());
                    install_failed(format!("the flow-over onto {} did not validate: {why}", flow.disk)).await;
                    return;
                }
                // Every golden now on this disk, read once against the
                // digest it was sealed with (#384), in the background.
                if let Some(st) = state_for_persist.upgrade() {
                    st.check_goldens();
                }
                // A system pair (#350): every volume mirrored onto the second
                // drive, the goldens' two legs compared, and that drive made
                // bootable too. Either drive then boots the node alone.
                if let Some(t) = flow.twin.clone() {
                    if let Some(st) = state_for_persist.upgrade() {
                        println!("Pair: mirroring every volume onto {} (#350)", t.disk);
                        let r = crate::pair::pair_up_unlocked(&st.volume_manager).await;
                        say_pair(&t.disk, &r);
                        if r.is_whole() {
                            if let Some((_, srcs)) = then_local_boot.as_ref() {
                                match run_local_boot(&t.disk, srcs).await {
                                    Ok(true) => println!("Pair: {} boots on its own", t.disk),
                                    Ok(false) => println!("WARNING: pair: {} does not boot on its own", t.disk),
                                    Err(e) => println!("WARNING: pair: local boot on {}: {e}", t.disk),
                                }
                            }
                        }
                    }
                }
                // A `storage:` layout's system legs (#573): every system
                // volume mirrored onto each, so any leg keeps the system half.
                if !flow.legs.is_empty() {
                    if let Some(st) = state_for_persist.upgrade() {
                        let r = crate::pair::legs_up_unlocked(&st.volume_manager, flow.legs.len() + 1).await;
                        say_legs(&r);
                    }
                }
                let leg_boot = then_local_boot.clone();
                local_boot(then_local_boot).await;
                // Each leg made bootable too (#573): any drive of the system
                // starts the node alone. Its pallets come from the leg the
                // node booted from, and from where that leg's came.
                if let Some((first, srcs)) = leg_boot {
                    lay_leg_boots(&flow.leg_disks, &first, &srcs).await;
                }
                retire_sources(retire).await;
            } else {
                let left = if left == usize::MAX { "an unknown number of".to_string() } else { left.to_string() };
                let why = format!(
                    "{left} extent(s) did not move onto {} ({failed} failure(s))",
                    flow.disk
                );
                println!(
                    "Local boot: {} is left unbootable — {why}, and a \
                     disk that boots into incomplete slabs is worse than one that netboots",
                    flow.disk
                );
                *flow_stalled.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.clone());
                install_failed(why).await;
            }
        }));
    }

    /// Local boot on each system leg (#573): the ESP and the boot pallets,
    /// from `first` (the leg the node booted from) and `sources`. A leg that
    /// fails is said; the others go on.
    async fn lay_leg_boots(legs: &[String], first: &str, sources: &[String]) {
        for leg in legs.iter().filter(|l| l.as_str() != first) {
            let mut from: Vec<String> = vec![first.to_string()];
            from.extend(sources.iter().filter(|s| *s != leg && !legs.contains(s)).cloned());
            match run_local_boot(leg, &from).await {
                Ok(true) => println!("System legs: {leg} boots on its own (#573)"),
                Ok(false) => println!("WARNING: system legs: {leg} does not boot on its own"),
                Err(e) => println!("WARNING: system legs: local boot on {leg}: {e}"),
            }
        }
    }

    /// What making a pair did, on the console (#350).
    fn say_legs(r: &crate::pair::PairReport) {
        println!(
            "System legs: {} system volume(s) mirrored across the legs ({} leg(s) added, {} written); \
             {} golden(s) compared ({} extent(s)) (#573)",
            r.volumes,
            r.legs_added,
            crate::mgmt::config::human_size(r.bytes_copied),
            r.sealed_checked,
            r.extents_compared,
        );
        for p in r.problems.iter().take(20) {
            println!("WARNING: system legs: {p}");
        }
    }

    fn say_pair(disk: &str, r: &crate::pair::PairReport) {
        println!(
            "Pair: {} volume(s) mirrored onto {disk} ({} leg(s), {} written); {} golden(s) compared on both drives \
             ({} extent(s))",
            r.volumes,
            r.legs_added,
            crate::mgmt::config::human_size(r.bytes_copied),
            r.sealed_checked,
            r.extents_compared,
        );
        for p in r.problems.iter().take(20) {
            println!("WARNING: pair: {p}");
        }
        if r.problems.len() > 20 {
            println!("WARNING: pair: and {} more", r.problems.len() - 20);
        }
        if !r.is_whole() {
            tracing::warn!("pair onto {disk}: {} problem(s); the pair is degraded until mended", r.problems.len());
        }
    }

    /// Test hook (#190): fail the first N restores of `adopt-ublk`, after the
    /// stand-down, before anything is read. For `ci-adopt-retry-verify.sh`.
    const ADOPT_TEST_FAIL_RESTORES: &str = "STORMBLOCK_ADOPT_TEST_FAIL_RESTORES";

    /// Where `adopt-ublk` says it gave up with the devices held (#190).
    pub const ADOPT_FAILED_PATH: &str = "/run/stormblock/adopt-failed.json";

    /// `adopt-ublk`'s exit status when it gave up after the incumbent exited:
    /// every device is held in recovery with no server, and running adopt-ublk
    /// again is what takes them (EX_TEMPFAIL).
    pub const ADOPT_HELD_EXIT: i32 = 75;

    /// Give up loudly (#190): the console, the log, a record the boot unit and
    /// an operator can read, and exit 75. The devices are left held: stopping
    /// them would turn every read on the root into EIO, while held they wait for
    /// the next adopt-ublk, which takes them as it would from an incumbent.
    #[cfg(target_os = "linux")]
    fn adopt_failed(why: &str, dev_ids: &[u32]) -> ! {
        let devices: Vec<String> = dev_ids.iter().map(|id| format!("/dev/ublkb{id}")).collect();
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let record = serde_json::json!({
            "at": at,
            "error": why,
            "devices_held": devices,
            "exit": ADOPT_HELD_EXIT,
            "next": "run `stormblock adopt-ublk` again: it takes the held devices",
        });
        let path = std::path::Path::new(ADOPT_FAILED_PATH);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let written = serde_json::to_vec_pretty(&record)
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(path, b));
        let msg = format!(
            "FATAL: adopt-ublk gave up: {why}. The previous server has exited, so {} {} held \
             with no server — the root included; reads wait, nothing fails. Run adopt-ublk again \
             to take them ({}). Exit {ADOPT_HELD_EXIT}.",
            devices.join(", "),
            if devices.len() == 1 { "is" } else { "are" },
            match written {
                Ok(()) => format!("recorded in {ADOPT_FAILED_PATH}"),
                Err(e) => format!("{ADOPT_FAILED_PATH} not written: {e}"),
            }
        );
        println!("{msg}");
        eprintln!("{msg}");
        tracing::error!("{msg}");
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(ADOPT_HELD_EXIT)
    }

    /// Where the handover says how far it is (#303): `adopting` from just
    /// before the incumbent is stood down — from then until `serving`, I/O on
    /// every adopted device waits — and `serving` once they are live again,
    /// with how long it took. For a supervisor that would rather hold units
    /// than let them block in D state (stormpump).
    pub const HANDOVER_STATE_PATH: &str = "/run/stormblock/handover-state.json";

    #[cfg(target_os = "linux")]
    fn write_handover_state(state: &str, devices: usize, took: Option<std::time::Duration>) {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut v = serde_json::json!({ "state": state, "devices": devices, "at_ms": at, "pid": std::process::id() });
        if let Some(t) = took {
            v["took_ms"] = serde_json::json!(t.as_millis() as u64);
        }
        let path = std::path::Path::new(HANDOVER_STATE_PATH);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = crate::serve::wiring::write_atomic(path, &serde_json::to_vec_pretty(&v).unwrap_or_default()) {
            tracing::warn!("{HANDOVER_STATE_PATH}: {e}");
        }
    }

    /// A successful adopt clears an earlier one's failure record.
    #[cfg(target_os = "linux")]
    fn adopt_succeeded() {
        if std::fs::remove_file(ADOPT_FAILED_PATH).is_ok() {
            println!("adopt: the devices an earlier adopt-ublk left held are served again");
        }
    }

    /// What `adopt-ublk` checks before it stands the incumbent down (#190), and
    /// the slab paths to restore from. After the stand-down nothing this
    /// handover stands down answers until this process serves it, so every
    /// local path the restore reads must be on memory, a non-ublk disk, or a
    /// ublk device another live process serves (#607: stormraid's node-data
    /// set at `/dev/ublkb65535`, which keeps serving through the engine's
    /// handover) — `--meta`, a slab in a file, a slab device — and a fabric
    /// host name is resolved now (the resolver reads `/etc`, on the root).
    /// Refusing here is safe: the incumbent serves on.
    #[cfg(target_os = "linux")]
    async fn adopt_preflight(
        slab_paths: &[String],
        meta: Option<&str>,
        stood_down: &[u32],
    ) -> anyhow::Result<Vec<String>> {
        use crate::drive::backing::{backing, ublk_unsafe_why, Backing};
        let me = std::process::id() as i32;
        let server = |id: u32| crate::drive::ublk::server_pid(id).ok().flatten();
        let mut incumbents: Vec<i32> = Vec::new();
        for &id in stood_down {
            if let Some(pid) = server(id) {
                if pid > 0 && pid != me && !incumbents.contains(&pid) {
                    incumbents.push(pid);
                }
            }
        }
        let check = |what: &str, path: &str| -> anyhow::Result<()> {
            let b = backing(std::path::Path::new(path))
                .map_err(|e| anyhow::anyhow!("{what} {path}: cannot tell what it is stored on: {e}"))?;
            if b.is_safe() {
                return Ok(());
            }
            let why = match &b {
                Backing::Ublk(_) => match ublk_unsafe_why(&b.ublk_ids(), stood_down, &incumbents, me, server) {
                    None => {
                        let who: Vec<String> = b
                            .ublk_ids()
                            .iter()
                            .map(|&id| format!("/dev/ublkb{id} by process {}", server(id).unwrap_or(0)))
                            .collect();
                        println!(
                            "adopt: {what} {path} is on {b}, served by another process ({}): it answers through the handover",
                            who.join(", ")
                        );
                        return Ok(());
                    }
                    Some(why) => format!(" ({why})"),
                },
                _ => String::new(),
            };
            anyhow::bail!(
                "{what} {path} is on {b}{why}: after the stand-down nothing this handover stands \
                 down answers until this process serves it, so reading it would hang the handover. \
                 Put it on tmpfs, a disk of its own, or a ublk device another server keeps \
                 serving. The current server keeps serving."
            );
        };
        if let Some(m) = meta {
            check("--meta", m)?;
        }
        let mut out = Vec::with_capacity(slab_paths.len());
        for p in slab_paths {
            if is_nvme_tcp_uri(p) {
                let mut spec = crate::drive::nvmeof_dev::NvmeTcpSpec::parse(p)
                    .ok_or_else(|| anyhow::anyhow!("malformed nvme-tcp URI: {p}"))?;
                if spec.addr.parse::<std::net::SocketAddr>().is_err() {
                    let addr = tokio::net::lookup_host(spec.addr.as_str())
                        .await
                        .map_err(|e| anyhow::anyhow!("{p}: cannot resolve {}: {e}", spec.addr))?
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("{p}: {} resolves to nothing", spec.addr))?;
                    println!("adopt: {} is {addr} (resolved before the stand-down)", spec.addr);
                    spec.addr = addr.to_string();
                    out.push(spec.uri());
                    continue;
                }
            } else if !is_fabric_uri(p) {
                check("slab", p)?;
            }
            out.push(p.clone());
        }
        Ok(out)
    }

    #[cfg(target_os = "linux")]
    /// The `[[arrays]]` and `[[volumes]]` of the config, at the daemon's start
/// (#165): `--raid` and `--volume` are the command line's way of declaring
/// them, merged in by `merge_cli`. Returns what the targets export: the first
/// configured volume, else the first array.
///
/// Declarative, and never destructive:
/// - an array whose name is a set already assembled from its superblocks is
///   that set (and the unnamed set an older `--raid` made is "cli-array");
/// - an array is created only from drives that are opened, are no set's
///   member or spare, and carry no slab; otherwise it is not created and
///   the start says which drive and why. Creating formats its members, so
///   nothing that holds data is ever one;
/// - a volume is created when no volume of its name exists, on its array, at
///   its size and redundancy; one that exists is left as it is (never
///   resized). A volume that names no configured array is not created.
async fn startup_arrays_and_volumes(
    state: &Arc<AppState>,
    config: &StormBlockConfig,
    free: &[Arc<dyn BlockDevice>],
    holding_slabs: &[Arc<dyn BlockDevice>],
    assembled_sets: bool,
) -> anyhow::Result<Option<Arc<dyn BlockDevice>>> {
    use crate::raid::RaidArrayId;
    let same = |a: &Arc<dyn BlockDevice>, b: &Arc<dyn BlockDevice>| {
        Arc::as_ptr(a) as *const () == Arc::as_ptr(b) as *const ()
    };
    let opened: Vec<(String, Arc<dyn BlockDevice>)> =
        state.drives.read().await.iter().map(|d| (d.path.clone(), d.device.clone())).collect();
    let set_named = |name: &str| {
        let state = state.clone();
        let name = name.to_string();
        async move {
            state
                .arrays
                .read()
                .await
                .iter()
                .find(|(_, i)| i.array.name() == name)
                .map(|(id, i)| (*id, i.array.clone()))
        }
    };

    let mut arrays: Vec<(String, RaidArrayId, Arc<crate::raid::RaidArray>)> = Vec::new();
    for spec in &config.arrays {
        if let Some((id, a)) = set_named(&spec.name).await {
            tracing::info!("array '{}': assembled from its drives ({id}), not created again", spec.name);
            arrays.push((spec.name.clone(), id, a));
            continue;
        }
        if spec.name == "cli-array" && assembled_sets {
            // A set an older `--raid` made carries no name: the drives
            // already hold it, and creating again formatted the data away.
            let first = state.arrays.read().await.iter().next().map(|(id, i)| (*id, i.array.clone()));
            if let Some((id, a)) = first {
                tracing::info!("--raid: the drives already carry a RAID set ({id}); not creating another");
                arrays.push((spec.name.clone(), id, a));
            }
            continue;
        }
        let mut members = Vec::with_capacity(spec.drives.len());
        let mut refused = None;
        for path in &spec.drives {
            let Some((_, dev)) = opened.iter().find(|(p, _)| p == path) else {
                refused = Some(format!("{path} is not an opened drive (not in [[drives]], or it did not open)"));
                break;
            };
            if !free.iter().any(|d| same(d, dev)) {
                refused = Some(format!("{path} is a member or spare of another RAID set"));
                break;
            }
            if holding_slabs.iter().any(|d| same(d, dev)) {
                refused = Some(format!("{path} carries a slab (its data would be formatted away)"));
                break;
            }
            members.push(dev.clone());
        }
        if let Some(why) = refused {
            tracing::error!("array '{}' not created: {why}", spec.name);
            continue;
        }
        let name = if spec.name == "cli-array" { String::new() } else { spec.name.clone() };
        let array = crate::raid::RaidArray::create_with(crate::raid::CreateOptions {
            level: spec.level,
            members,
            stripe_size: Some(spec.stripe_kb * 1024),
            name,
            pool: String::new(),
        })
        .await
        .map_err(|e| anyhow::anyhow!("creating array '{}': {e}", spec.name))?;
        let id = array.array_id();
        tracing::info!(
            "array '{}' created: {} over {} drive(s), {} bytes, stripe {} KiB ({id})",
            spec.name,
            array.level(),
            array.member_count(),
            array.capacity_bytes(),
            spec.stripe_kb
        );
        let array = Arc::new(array);
        // The slab carries its volumes' records, so a restart that
        // reassembles the array finds them (#252).
        {
            let backing: Arc<dyn BlockDevice> = array.clone();
            let mut vm = state.volume_manager.lock().await;
            if let Err(e) = vm.add_array_slab(id, backing, false).await {
                tracing::error!("formatting the slab on array '{}': {e}", spec.name);
            }
        }
        crate::mgmt::raid_sets::register(state, array.clone()).await;
        arrays.push((spec.name.clone(), id, array));
    }

    let mut export: Option<Arc<dyn BlockDevice>> = None;
    if !config.volumes.is_empty() {
        let mut vm = state.volume_manager.lock().await;
        if vm.list_volumes().await.is_empty() {
            if let Err(e) = vm.restore().await {
                tracing::warn!("volume restore: {e}");
            }
        }
        let existing = vm.list_volumes().await;
        for spec in &config.volumes {
            if let Some((id, ..)) = existing.iter().find(|(_, n, ..)| *n == spec.name) {
                tracing::info!("volume '{}': there ({id}), left as it is", spec.name);
                if export.is_none() {
                    export = vm.get_volume(id);
                }
                continue;
            }
            let Some((_, array_id, _)) = arrays.iter().find(|(n, ..)| *n == spec.array) else {
                tracing::error!("volume '{}' not created: it names array '{}', which is not configured or was not created", spec.name, spec.array);
                continue;
            };
            let size = match crate::mgmt::config::parse_size(&spec.size) {
                Ok(n) => n,
                Err(e) => {
                    tracing::error!("volume '{}' not created: size '{}': {e}", spec.name, spec.size);
                    continue;
                }
            };
            let policy = match spec.redundancy.as_deref().map(crate::volume::RedundancyPolicy::parse).transpose() {
                Ok(p) => p.unwrap_or_default(),
                Err(e) => {
                    tracing::error!("volume '{}' not created: redundancy: {e}", spec.name);
                    continue;
                }
            };
            let created = if policy.is_none() {
                vm.create_volume(&spec.name, size, *array_id).await
            } else {
                vm.create_volume_with(&spec.name, size, crate::volume::CreateOptions::redundant(policy)).await
            };
            match created {
                Ok(id) => {
                    tracing::info!("volume '{}' created ({id}), {size} bytes, on array '{}'", spec.name, spec.array);
                    if export.is_none() {
                        export = vm.get_volume(&id);
                    }
                }
                Err(e) => tracing::error!("volume '{}' not created: {e}", spec.name),
            }
        }
        metrics::gauge!("stormblock_volumes_total").set(vm.list_volumes().await.len() as f64);
    }
    // No volume to export: the first array, raw, as `--raid` alone did.
    Ok(export.or_else(|| arrays.first().map(|(_, _, a)| a.clone() as Arc<dyn BlockDevice>)))
}

async fn handle_adopt_ublk(
        slab_paths: &[String],
        volumes: &[String],
        meta: Option<&str>,
        api: Option<&str>,
        data_dir: Option<&str>,
        config_path: &str,
        version_policy: crate::drive::handover::VersionPolicy,
    ) -> anyhow::Result<()> {
        use crate::drive::ublk::UblkServer;

        // This engine's record off the node from its first line (#685):
        // /init's logcast stopped at switch_root.
        if let Some(record) = crate::logging::record_path() {
            crate::logcast::follow_node_record(&record, "stormblock");
        }

        // What to adopt: the incumbent's own record, unless told otherwise.
        //
        // The kernel knows the devices exist and who serves them; only the server
        // that created them knows which volume is behind each. It writes that
        // down, so a handover needs no arguments at all — and cannot be given a
        // list that is short by one, which leaves the devices left off it mounted
        // with no server and the node unable to restart the engine, because its
        // own root is among them.
        // Where the handover's time goes (#303), on the console.
        let mut steps = Steps::new("adopt");
        let record = crate::drive::handover::Record::read(std::path::Path::new(
            crate::drive::handover::DEFAULT_PATH,
        ));

        // Which engine is being taken over (#189), decided before anything is
        // touched: refusing here leaves the incumbent serving.
        {
            use crate::drive::handover::{check_version, VersionCheck, ENGINE_VERSION};
            let check = check_version(record.as_ref(), ENGINE_VERSION);
            let (said, go) = check.verdict(ENGINE_VERSION, version_policy);
            if check == VersionCheck::Same {
                println!("adopt: {said}");
            } else if go {
                eprintln!("WARNING: adopt: {said}. Taking over anyway (--version-mismatch refuse to stop).");
                tracing::warn!("adopt: {said}");
            } else {
                anyhow::bail!(
                    "refused (--version-mismatch refuse): {said}. Nothing was stood down; the \
                     incumbent serves on"
                );
            }
        }

        let from_record = record.as_ref().map(|r| r.volumes_in_device_order());
        let volumes: &[String] = if !volumes.is_empty() {
            if let Some(recorded) = from_record.as_deref() {
                if recorded != volumes {
                    // Explicit wins — someone may be recovering a node by hand —
                    // but disagreeing with the incumbent is worth saying out loud,
                    // because the usual cause is a list that has drifted.
                    tracing::warn!(
                        "the volumes given differ from what the previous server recorded \
                         ({} given, {} recorded): using the ones given",
                        volumes.len(),
                        recorded.len()
                    );
                }
            }
            volumes
        } else {
            match from_record.as_deref() {
                Some(v) if !v.is_empty() => {
                    tracing::info!("adopting {} volume(s) from the handover record", v.len());
                    v
                }
                _ => anyhow::bail!(
                    "nothing to adopt: no volumes were given and no handover record at {} \
                     — the server being taken over is older than the record, so name its \
                     volumes with --volume, in device order",
                    crate::drive::handover::DEFAULT_PATH
                ),
            }
        };

        let slab_paths: &[String] = if !slab_paths.is_empty() {
            slab_paths
        } else {
            match record.as_ref().map(|r| r.slabs.as_slice()) {
                Some(s) if !s.is_empty() => s,
                _ => anyhow::bail!(
                    "no slab given and none in the handover record at {}",
                    crate::drive::handover::DEFAULT_PATH
                ),
            }
        };
        let meta = meta.or(record.as_ref().and_then(|r| r.meta.as_deref()));

        // Lock this process into RAM before anything else.
        //
        // The engine is about to stop the server that is exporting **its own
        // root**. Between that moment and the end of recovery there is no backing
        // store for this binary: a page fault on code not yet resident would wait
        // for a device this process is on its way to serving, and wait forever.
        // Locking first makes the window survivable — the pages cannot be
        // reclaimed while it is open.
        //
        // Best effort: a node where mlockall is refused still works, it is simply
        // relying on those pages happening to stay resident.
        // SAFETY: mlockall takes flags and touches nothing of ours.
        let locked = unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) } == 0;
        if locked {
            tracing::info!("adopt: locked into memory for the handover");
        } else {
            tracing::warn!(
                "adopt: could not lock memory ({}) — the handover relies on this \
                 binary's pages staying resident",
                std::io::Error::last_os_error()
            );
        }
        crate::oom::exempt_node_engine();

        // The incumbent stands down before anything is adopted. The kernel runs
        // one server per device, so this is the handover's first step rather than
        // an afterthought — and the kernel is asked who the incumbent is, because
        // it is the only party that actually knows.
        // Device n serves the nth volume of the record: the ids are known
        // without reading anything from the slabs.
        let dev_ids: Vec<u32> = (0..volumes.len() as u32).collect();

        // Refuse a handover that would abandon devices.
        //
        // Standing a server down stops every device that server has, not the ones
        // named here. A list that is short by one leaves that device mounted with
        // nothing behind it, and every I/O to it returns EIO — which is how a node
        // came up having adopted its root and lost its data volume, reporting
        // "Adopted 4 device(s)" and then failing to write to /data.
        //
        // The kernel knows which devices exist and who serves them, so this is
        // checkable before anything is stopped rather than discoverable afterwards.
        let orphans = crate::drive::ublk::also_served_by(&dev_ids)?;
        if !orphans.is_empty() {
            let names: Vec<String> =
                orphans.iter().map(|id| format!("/dev/ublkb{id}")).collect();
            anyhow::bail!(
                "the server being taken over also serves {} — adopting only the {} volume(s) \
                 named here would leave {} with no server at all, mounted and returning EIO. \
                 Name every volume it serves, in device order.",
                names.join(", "),
                dev_ids.len(),
                if orphans.len() == 1 { "it" } else { "them" }
            );
        }

        // Everything the restore will read, checked while the incumbent still
        // serves (#190): from the stand-down until this process serves the
        // devices, nothing on them answers — a read there is a hang, not an error.
        let restore_paths = adopt_preflight(slab_paths, meta, &dev_ids).await?;
        steps.mark(format_args!("{} volume(s) to adopt; what the restore reads checked", volumes.len()));
        // The window units wait in starts here: say so, for whoever holds them
        // (stormpump), until `serving`.
        write_handover_state("adopting", dev_ids.len(), None);
        let slab_paths_given = slab_paths;
        let slab_paths: &[String] = &restore_paths;
        // The devices attached while the incumbent still serves (#303, owner:
        // A): opening each block device and connecting each NVMe/TCP namespace
        // reads nothing from a slab, so rule 8 (#171) holds, and the window
        // the units wait in no longer pays for the connects. Failing here
        // leaves the incumbent serving. The first restore uses them; a retry
        // attaches afresh (a connection may be what failed).
        let pre_attached: std::sync::Mutex<Option<OpenedDisks>> =
            std::sync::Mutex::new(Some(attach_slab_devices(slab_paths).await?));
        steps.mark(format_args!("{} slab device(s) attached before the stand-down", slab_paths.len()));

        // Stand the incumbent down and wait for it to be gone, THEN read the
        // slabs (#171). ublk recovery holds every device's I/O in the gap; a
        // restore that fails there is retried (#190).
        // The disks the slabs are opened from, kept for the pallet reads (#314).
        let opened_disks: Arc<std::sync::Mutex<OpenedDisks>> = Default::default();
        let mut fail_restores: u32 = std::env::var(ADOPT_TEST_FAIL_RESTORES)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let taken = crate::drive::handover::take_over_retrying(
            || async {
                let ids = dev_ids.clone();
                let t0 = steps.start();
                tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    stamp("adopt", t0, "asking the incumbent to stand down");
                    let pids = crate::drive::ublk::stand_down(&ids, std::time::Duration::from_secs(15))?;
                    stamp("adopt", t0, format_args!("{} device(s) quiesced (the incumbent let go)", ids.len()));
                    crate::drive::ublk::wait_exited(&pids, std::time::Duration::from_secs(30));
                    stamp("adopt", t0, "the incumbent has exited; reading the slabs");
                    Ok(())
                })
                .await??;
                Ok(())
            },
            || {
                // A test's injected failure (ci-adopt-retry-verify.sh).
                let inject = fail_restores > 0;
                fail_restores = fail_restores.saturating_sub(1);
                let (opened_disks, record) = (&opened_disks, &record);
                let pre = pre_attached.lock().unwrap().take();
                async move {
                if inject {
                    anyhow::bail!("{ADOPT_TEST_FAIL_RESTORES}: an injected restore failure");
                }
                let attached = match pre {
                    Some(d) => d,
                    None => attach_slab_devices(slab_paths).await?,
                };
                let (mut mgr, _, disks) = open_slabs_on(slab_paths, attached, meta, false).await?;
                *opened_disks.lock().unwrap() = disks;

                // The drive this boot laid keeps the records first, as it does in the
                // engine that laid it (#118). The slabs open in handover order, appliance
                // first, and a volume with no extents yet is recorded in the first
                // metadata slab of its role. A PVC created and not yet written would
                // otherwise exist only on a clone the next boot does not attach.
                if let Some(flow) = record.as_ref().and_then(|r| r.flow_over.as_ref()) {
                    let local: Vec<crate::drive::slab::SlabId> = [&flow.data_slab, &flow.system_slab]
                        .into_iter()
                        .filter_map(|s| uuid::Uuid::parse_str(s).ok())
                        .map(crate::drive::slab::SlabId)
                        .filter(|id| mgr.is_metadata_slab(id))
                        .collect();
                    if !local.is_empty() {
                        mgr.keep_metadata_in_first(&local);
                    }
                    // Before anything is served, not when the flow-over starts.
                    quarantine_flow_sources(&mgr, flow).await;
                }

                // Resolve every volume before serving any. The incumbent is gone by
                // now, so a name that does not resolve leaves the devices held in
                // recovery with no server — loud, and retryable by running this
                // again — where half-adopting a set would serve some queues and
                // not others.
                let mut serving: Vec<(u32, String, Arc<dyn BlockDevice>)> = Vec::new();
                // Which volume each adopted device is, for the API's "in use" (#138).
                let mut adopted_ids: Vec<(u32, uuid::Uuid)> = Vec::new();
                for (i, selector) in volumes.iter().enumerate() {
                    let id = resolve_boot_volume(&mgr, selector).await?;
                    adopted_ids.push((i as u32, id.0));
                    let name = mgr
                        .get_volume_handle(&id)
                        .expect("resolved volume exists")
                        .name()
                        .await;
                    let dev = mgr.get_volume(&id).expect("resolved volume exists");
                    serving.push((i as u32, name, dev));
                }

                for (dev_id, name, dev) in &serving {
                    println!(
                        "  adopting /dev/ublkb{dev_id} ← {name} ({})",
                        crate::mgmt::config::human_size(dev.capacity_bytes())
                    );
                }
                Ok((mgr, serving, adopted_ids))
            }
        },
        crate::drive::handover::RestoreRetry::from_env(),
        |attempt, e, next| match next {
            Some(wait) => {
                println!(
                    "adopt: restore attempt {attempt} failed ({e:#}); every ublk device is held \
                     with no server — trying again in {}s",
                    wait.as_secs_f32()
                );
                tracing::error!("adopt: restore attempt {attempt} failed: {e:#}");
            }
            None => tracing::error!("adopt: restore attempt {attempt} failed, giving up: {e:#}"),
        },
    )
    .await;
    let (mgr, serving, adopted_ids) = match taken {
        Ok(v) => v,
        Err(crate::drive::handover::TakeOverError::StandDown(e)) => return Err(e),
        Err(e) => adopt_failed(&e.to_string(), &dev_ids),
    };
    // From here on a SIGTERM (a supervisor's stop, or the next adopt-ublk
    // standing this one down) is an orderly stop, not the default action
    // (#144).
    let mut stop = StopSignal::new()?;
    let slab_paths = slab_paths_given;
    steps.mark(format_args!("restored; serving {} device(s)", serving.len()));

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut threads = Vec::new();
    // As boot-local's (#522): the whole set counted against the limit first.
    let needed: u64 = serving.iter().map(|(_, _, d)| crate::drive::ublk::fds_for(&**d)).sum();
    match crate::fdlimit::room_for(needed) {
        Ok(f) => tracing::info!("{} device(s) need {needed} fds; {} open, limit {} (#522)", serving.len(), f.open, f.limit),
        Err(why) => adopt_failed(&format!("{} device(s) cannot all be served: {why}", serving.len()), &dev_ids),
    }
    for (dev_id, name, dev) in serving {
        let rx = shutdown_rx.clone();
        let thread = std::thread::Builder::new()
            .name(format!("ublk-adopt-{dev_id}"))
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                let listed = crate::mgmt::debug::register_runtime(format!("ublk-adopt-{dev_id} ({name})"), rt.handle().clone());
                let server = UblkServer::new(dev).adopting(dev_id);
                if let Err(e) = rt.block_on(server.run(rx)) {
                    tracing::error!("ublk adopt {dev_id} ({name}): {e}");
                }
                drop(listed);
            })?;
        threads.push(thread);
    }

    // Report what is actually being served, not what was attempted.
    //
    // Every adopt runs on its own thread and an adopt that fails does so
    // early, before serving; a thread still alive after the settle is one that
    // reached its I/O loop. Counting the spawns instead announced "Adopted 4
    // device(s)" in the same breath as four errors saying none of them had
    // been — the sort of report that sends the next session looking in the
    // wrong place.
    // Wait for the kernel to bring them back, not for the threads to look
    // busy. A thread that has not exited has reached its I/O loop; the device
    // is only readable once END_USER_RECOVERY has returned it to LIVE. Between
    // those two moments a read of a filesystem on one of these devices fails,
    // and the first thing this process does next is write to one.
    let not_live = tokio::task::spawn_blocking({
        let ids = dev_ids.clone();
        move || {
            crate::drive::ublk::wait_live(&ids, std::time::Duration::from_secs(30))
        }
    })
    .await??;
    for id in &not_live {
        tracing::error!("/dev/ublkb{id} did not come back after recovery");
    }
    steps.mark(format_args!(
        "{} of {} device(s) live again",
        dev_ids.len() - not_live.len(),
        dev_ids.len()
    ));
    let live = threads.iter().filter(|t| !t.is_finished()).count();
    if live == 0 {
        let _ = shutdown_tx.send(true);
        join_ublk_threads(threads, std::time::Duration::from_secs(10));
        // The incumbent is gone (#171): nobody serves them now.
        adopt_failed(
            &format!(
                "adopted none of {} device(s) — the errors above are the reason",
                dev_ids.len()
            ),
            &dev_ids,
        );
    }
    adopt_succeeded();
    write_handover_state("serving", live, Some(steps.start().elapsed()));
    // This engine is now the incumbent (#189): the next handover compares
    // with it, not with whoever wrote the record first.
    {
        let path = std::path::Path::new(crate::drive::handover::DEFAULT_PATH);
        if let Some(mut rec) = crate::drive::handover::Record::read(path) {
            if rec.engine_version.as_deref() != Some(crate::drive::handover::ENGINE_VERSION) {
                rec.engine_version = Some(crate::drive::handover::ENGINE_VERSION.to_string());
                if let Err(e) = rec.write(path) {
                    tracing::warn!("could not record this engine's version in {}: {e}", path.display());
                }
            }
        }
    }
    if live < threads.len() {
        tracing::warn!(
            "adopted {live} of {} device(s); the rest are named in the errors above",
            threads.len()
        );
    }
    println!("Adopted {live} device(s). Serving until Ctrl+C.");
    // Running from the appliance although the machine's own drive carries
    // slabs is the fault to name (#344): on the console, as the boot said it.
    if let Some(note) = crate::mgmt::slab_report::read_local_disk() {
        if matches!(note.state.as_str(), "refused" | "failed") {
            eprintln!(
                "WARNING: adopt: this node runs from the appliance; its own drive {} was {}: {} (#344)",
                note.drive_named(),
                note.state,
                note.reason.as_deref().unwrap_or("no reason recorded")
            );
        }
    }

    // Held out here so the capture on the way down can reach them; set inside
    // the block below, where the volume manager still exists.
    let mut state_store_final: Option<Arc<crate::state::StateStore>> = None;
    let mut data_dir_final: Option<String> = None;
    let mut state_final: Option<Arc<AppState>> = None;

    // The management API, in this process, over the manager that owns the
    // slab. There is nowhere else to put it: one writer per volume means a
    // second process cannot open the same slab to answer on its behalf, so an
    // engine that is serving its node's root and not answering questions about
    // it is an engine that is half here.
    if let Some(addr) = api {
        // The node's own config, not the defaults.
        //
        // The engine ships one — where to listen, where state lives, whether
        // to serve /serve/v1 — and building a default here quietly discarded
        // all of it. The visible symptom was the registry next door getting
        // 404s from /serve/v1 for every template it tried to build, because
        // the serving surface is configured and the configuration was never
        // read. The flags stay, as overrides, because a handover may need to
        // put the API somewhere the file does not say.
        let mut config = match crate::mgmt::config::StormBlockConfig::load(
            config_path,
        ) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("{config_path}: {e} — using defaults");
                crate::mgmt::config::StormBlockConfig::default()
            }
        };
        config.management.listen_addr = addr.to_string();
        // Which network carries what (#85): before any target binds.
        config.apply_networks().await;
        // The metadata the manager was restored from is where anything the API
        // creates has to persist to, or a template minted now is gone at the
        // next boot.
        if data_dir.is_some() {
            config.management.data_dir = data_dir.map(|d| d.to_string());
        }
        let data_dir = config.management.data_dir.clone();
        let data_dir = data_dir.as_deref();
        if let Some(d) = data_dir {
            std::fs::create_dir_all(d)
                .map_err(|e| anyhow::anyhow!("cannot create API state directory {d}: {e}"))?;
        }
        // The engine's own durable state.
        //
        // Its writers — the wiring table, the LUN map, the /v1 epochs, the
        // filesystem templates — go on doing synchronous file I/O into
        // `data_dir`, which on a node is tmpfs: fast, unable to block, and
        // unable to reach any volume this engine is responsible for. That last
        // property is the whole point; a data_dir on a served volume is a
        // cycle, and it wedged this node four seconds into every boot.
        //
        // What makes tmpfs survive a reboot is this volume. It is opened by
        // name, never exported and never mounted — read and written by the
        // ext4 library in-process, the same way a golden is built. See
        // `crate::state`.
        let state_store: Option<Arc<crate::state::StateStore>> = match data_dir {
            Some(dir) => match resolve_boot_volume(&mgr, STATE_VOLUME).await {
                Ok(id) => match mgr.get_volume(&id) {
                    Some(dev) => {
                        let store = Arc::new(
                            crate::state::StateStore::open_volume(dev).await,
                        );
                        match store.restore_into(std::path::Path::new(dir)).await {
                            Ok(0) => tracing::info!(
                                "state volume {STATE_VOLUME} is empty — this node has not written any yet"
                            ),
                            Ok(n) => tracing::info!(
                                "restored {n} state file(s) from volume {STATE_VOLUME}"
                            ),
                            Err(e) => tracing::error!("restoring state: {e}"),
                        }
                        Some(store)
                    }
                    None => None,
                },
                // No such volume: an image built before this, or a deployment
                // that keeps its data_dir somewhere already durable. Neither
                // is an error — say so once and carry on, because a node that
                // refuses to start over where it files its paperwork is worse
                // than one that files it somewhere less permanent.
                Err(_) => {
                    tracing::info!(
                        "no {STATE_VOLUME} volume — engine state stays in {dir} and does not survive a reboot"
                    );
                    None
                }
            },
            None => None,
        };

        state_store_final = state_store.clone();
        data_dir_final = data_dir.map(str::to_owned);

        // The install's record (#616): an install boot's `/init` events are
        // kept in the data directory (which the state volume carries across
        // reboots); any other boot shows the last install's, not its own.
        if let Some(dir) = data_dir {
            let install_boot = crate::drive::handover::InstallTicket::read(std::path::Path::new(
                crate::drive::handover::INSTALL_TICKET_PATH,
            ))
            .is_some();
            crate::mgmt::link::apply_policy(
                std::path::Path::new(crate::install_progress::RUN),
                std::path::Path::new(dir),
                install_boot,
            );
            match crate::install_progress::settle(
                std::path::Path::new(crate::install_progress::RUN),
                std::path::Path::new(dir),
                install_boot,
            ) {
                Ok(s) => tracing::info!("install record: {s:?} (#616)"),
                Err(e) => tracing::warn!("install record not kept: {e} (#616)"),
            }
        }

        let slab_registry = mgr.registry().clone();
        let gem = mgr.gem().clone();
        let state = Arc::new(AppState::new(config.clone(), mgr, slab_registry, gem));
        if let Some(store) = &state_store {
            let _ = state.state_store.set(store.clone());
        }
        state.start_eraser().await;
        state.start_digests();
        state.start_scrub();
        crate::mgmt::peers::start(&state);
        crate::mgmt::rollback::start(&state);
        // The first persist after a start writes its stores whole (the maps
        // were rebuilt from the slot tables). Made now, not by whoever clones
        // first (#521: 1.6 s against 0.2 s on the model, more on a real node).
        {
            let st = state.clone();
            tokio::spawn(async move {
                let t = std::time::Instant::now();
                crate::volume::VolumeManager::persist_detached(&st.volume_manager).await;
                tracing::info!("the first record after the handover written in {} ms", t.elapsed().as_millis());
            });
        }
        // Where a staged release's boot pallet goes (#122).
        *state.slab_paths.write().await = slab_paths.to_vec();
        // Their disks, so `/api/v1/pallets` lists and verifies the boot
        // pallet this node booted — on a netbooted node the claimed clone's
        // (#314).
        let disks = std::mem::take(&mut *opened_disks.lock().unwrap());
        set_boot_disks(&state, disks).await;
        // The boot devices this process now serves are in use, and a volume
        // listing must say so — they were recorded nowhere (#138).
        {
            let mut ublk = state.ublk_exports.lock().await;
            for (dev_id, id) in &adopted_ids {
                ublk.record_adopted(&id.to_string(), format!("/dev/ublkb{dev_id}"));
            }
        }
        // The serving surface too. An engine that took the devices over from
        // the initramfs *is* this node's engine, and layer 2 belongs to the
        // engine rather than to one of the two ways of becoming it.
        let reactor = Arc::new(ReactorPool::new(&ReactorConfig {
            core_count: 0,
            pin_cores: cfg!(target_os = "linux"),
        }));
        // The blanks this node's slabs carry are templates, here too.
        //
        // A node that took its devices over from the initramfs comes up
        // through this path and not through `serve`, so seeding the template
        // store in one of them seeds it on a build box and never on a node —
        // which is exactly what happened: the fix shipped, the node still
        // reported "0 of 5 blank size(s) sealed", and the difference was
        // which of the two ways of becoming this node's engine it had taken.
        mgmt::api::fstemplates::adopt_slab_templates(&state).await;
        // Forge mode (#206, #272, #287): the shared NVMe/TCP target, when
        // `--config` has an `[nvmeof]` section, else what this node was told
        // (`forge.json`), else on with the node's defaults: a single-node
        // cluster is its own forge. Before `/serve/v1`, as in the daemon.
        match config.nvmeof.as_ref() {
            Some(section) => match mgmt::forge::target_from(section, &config) {
                Ok(nvmeof) => match mgmt::forge::serve(&state, &reactor, Arc::new(nvmeof)).await {
                    Ok(()) => {
                        mgmt::forge::mark_configured(&state).await;
                        println!(
                            "  NVMe-oF target on {} ({}), from [nvmeof] in {config_path}",
                            section.listen_addr, section.nqn
                        );
                    }
                    Err(e) => {
                        println!("  NVMe-oF target not started: {e}");
                        tracing::error!("NVMe-oF target not started: {e}");
                    }
                },
                Err(e) => {
                    println!("  NVMe-oF target not started: {e}");
                    tracing::error!("NVMe-oF target not started: {e}");
                }
            },
            None => mgmt::forge::restore(&state, Some(mgmt::forge::default_settings(&state))).await,
        }
        // Answers a node asking for its appliance, while forge mode is on (#104).
        mgmt::finder::spawn_responder(state.clone());
        // The first node: forge mode on, booted from its own disk, no claim
        // this boot — its own trust for its own enrolment (#381).
        if mgmt::forge_trust::write_self(&state).await {
            println!("  forge trust: this node's own, in {}", mgmt::forge_trust::node_dir().display());
        }
        start_serving(&config, &state, "0.0.0.0:3260", "0.0.0.0:4420", &reactor).await;

        // Finish the flow-over the boot started.
        //
        // The initramfs engine laid the slabs and stopped there, because it
        // had seconds to live and the copy takes minutes; this process is the
        // one that is still here when the extents land. See
        // `drive::handover::FlowOver`.
        //
        // Then make the disk boot on its own (#123) — after the copy, never
        // before it: a disk that boots before its slabs are complete boots
        // into a probe that rejects them.
        let local_boot = record.as_ref().and_then(|r| {
            let disk = r.local_boot.clone()?;
            let sources: Vec<String> =
                r.slabs.iter().filter(|p| **p != disk).cloned().collect();
            Some((disk, sources))
        });
        let install = record.as_ref().and_then(|r| r.install.clone());
        // An install that kept this node's data half (#311): the release it
        // installed, and the migrations it left, for stormupdate.
        if let (Some(rep), Some(d)) = (record.as_ref().and_then(|r| r.installed.clone()), data_dir) {
            let at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let gens = crate::image::install::generations_after(&rep, at);
            match gens.save(std::path::Path::new(d)) {
                Ok(()) => println!(
                    "Install: {} recorded as this node's release ({} kept, {} to migrate)",
                    rep.version,
                    rep.kept.len(),
                    rep.migrations.len()
                ),
                Err(e) => tracing::warn!("install: the release generations not written in {d}: {e}"),
            }
        }
        // This machine's host secret (#247): kept across boots in the data
        // directory, and where stormupdate reads it.
        if let Some(d) = data_dir {
            match crate::drive::handover::carry_host_secret(
                std::path::Path::new(crate::drive::handover::HOST_SECRET_PATH),
                std::path::Path::new(d),
            ) {
                Some("kept") => tracing::info!("host secret from this boot's claim kept in {d}"),
                Some(_) => tracing::info!("host secret restored to {}", crate::drive::handover::HOST_SECRET_PATH),
                None => {}
            }
        }
        // The first boot off a laid disk says so (#220).
        if let (Some(r), Some(d)) = (record.as_ref(), data_dir) {
            if crate::drive::handover::local_only_boot(r) {
                let d = std::path::PathBuf::from(d);
                tokio::spawn(async move {
                    report_first_local_boot(&d).await;
                });
            }
        }
        if let Some(flow) = record.as_ref().and_then(|r| r.flow_over.clone()) {
            spawn_flow_over(&state, flow, local_boot, install);
        } else {
            // An install boot whose drive was refused (#756): no disk was
            // laid and no flow-over will report, so the install is reported
            // failed now, with the drive and why, and the installer has its
            // answer in seconds, not at a timeout. The intent stays install.
            if !crate::boot_mode::diagnostic() {
                let ticket = crate::drive::handover::InstallTicket::read(std::path::Path::new(
                    crate::drive::handover::INSTALL_TICKET_PATH,
                ));
                let why = crate::mgmt::slab_report::read_local_disk().and_then(|n| n.install_failure());
                if let (Some(t), Some(why)) = (ticket, why) {
                    println!("Install: FAILED: {why}");
                    let _ = crate::install_progress::append(
                        std::path::Path::new(crate::install_progress::RUN),
                        "stage", "failed", "failed", &why, crate::install_progress::now(),
                    );
                    tokio::spawn(async move {
                        report_install_stage(&t, "failed", Some(&why)).await;
                    });
                }
            }
            // No flow-over to wait for: the goldens here are this disk's
            // (#384); any that came with a digest and were never read
            // against it are, now.
            state.check_goldens();
            // A system pair (#350): mirrored onto both drives again when one
            // came back (or a pair was cut off before it was made); degraded
            // said when one is missing. After the boot's own I/O settles.
            {
                let st = state.clone();
                tokio::spawn(crate::lockwatch::named("the pair mend", async move {
                    if !crate::pair::is_pair(&*st.volume_manager.lock().await).await {
                        return;
                    }
                    let grace = flow_boot_grace_for(false);
                    if !grace.is_zero() {
                        wait_for_boot_quiet(grace, FLOW_BOOT_QUIET).await;
                    }
                    if let Some(r) = crate::pair::mend_at_start(&st.volume_manager).await {
                        if r.legs_added > 0 || !r.is_whole() {
                            say_pair("the other drive", &r);
                        }
                    }
                }));
            }
            // A `storage:` layout's system legs (#573): mirrored again onto
            // a leg that came back; degraded said when one is missing.
            let legs = record.as_ref().map(|r| r.system_legs.len()).unwrap_or(0);
            if legs > 0 {
                let st = state.clone();
                tokio::spawn(crate::lockwatch::named("the legs mend", async move {
                    let grace = flow_boot_grace_for(false);
                    if !grace.is_zero() {
                        wait_for_boot_quiet(grace, FLOW_BOOT_QUIET).await;
                    }
                    let r = crate::pair::legs_up_unlocked(&st.volume_manager, legs + 1).await;
                    if r.legs_added > 0 || !r.is_whole() {
                        say_legs(&r);
                    }
                }));
            }
            let leg_disks: Vec<String> = record.as_ref().map(|r| r.system_legs.clone()).unwrap_or_default();
            if let Some((disk, sources)) = local_boot {
                tokio::spawn(async move {
                    if let Err(e) = run_local_boot(&disk, &sources).await {
                        println!("Local boot: {disk}: {e}");
                        tracing::warn!("local boot on {disk}: {e}");
                    }
                    // The legs too (#573): a leg replaced since gets its ESP
                    // and pallets back.
                    lay_leg_boots(&leg_disks, &disk, &sources).await;
                });
            }
        }

        // Push the working directory down to the volume, on a timer.
        //
        // Only what changed is written, so a node whose state is not moving
        // writes nothing — which is what makes ten seconds a reasonable
        // interval rather than an expensive one. The interval bounds what a
        // node that stops without being asked can lose.
        if let (Some(store), Some(dir)) = (state_store.clone(), data_dir) {
            let dir = std::path::PathBuf::from(dir);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    if let Err(e) = store.capture_from(&dir).await {
                        tracing::warn!("capturing state: {e}");
                    }
                }
            });
        }

        state_final = Some(state.clone());
        tokio::spawn(async move {
            if let Err(e) = mgmt::start_management_server(state).await {
                tracing::error!("management API error: {e}");
            }
        });
        println!("  management API on {addr}");
    }

    let sig = stop.wait().await?;
    // An orderly stop (#144), within the ~10 s a supervisor (and a successor
    // standing this one down) waits. The devices are released for recovery
    // at once — never stopped: they outlive this process, and whoever comes
    // next adopts them — while the state and the metadata are written, each
    // bounded, side by side.
    println!(
        "adopt: {sig}: releasing {} ublk device(s) for recovery; final state capture and metadata",
        threads.len()
    );
    tracing::info!("adopt: {sig} — stopping");
    let _ = shutdown_tx.send(true);
    let release = tokio::task::spawn_blocking(move || {
        join_ublk_threads(threads, std::time::Duration::from_secs(10))
    });
    // Once more on the way down: a node asked to stop should not lose the last
    // thing it was told.
    let capture = async {
        if let (Some(store), Some(dir)) = (state_store_final.clone(), data_dir_final.as_deref()) {
            match tokio::time::timeout(
                std::time::Duration::from_secs(10),
                store.capture_from(std::path::Path::new(dir)),
            )
            .await
            {
                Ok(Ok(n)) => {
                    println!("adopt: final state capture: {n} file(s) written");
                    tracing::info!("captured {n} state file(s) before stopping");
                }
                Ok(Err(e)) => tracing::error!("capturing state before stopping: {e}"),
                Err(_) => tracing::error!("capturing state before stopping: not done within 10s"),
            }
        }
    };
    let persist = async {
        if let Some(state) = state_final.as_ref() {
            let flushed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let vm = state.volume_manager.lock().await;
                vm.persist().await;
                vm.durability_fault()
            })
            .await;
            match flushed {
                // Said as a FATAL of the stop (#628), on the console too.
                Ok(Some(why)) => {
                    let line = stop_durability_fatal("adopt", &why);
                    eprintln!("{line}");
                    tracing::error!("{line}");
                }
                Ok(None) => tracing::info!("volume metadata flushed"),
                Err(_) => tracing::warn!(
                    "volume metadata not flushed within 10s — something still holds the manager. \
                     Each slab's own copy stands, which is what adoption reads."
                ),
            }
        }
    };
    let ((), (), stuck) = tokio::join!(capture, persist, release);
    let stuck = stuck.unwrap_or(0);
    if stuck > 0 {
        eprintln!("WARNING: {stuck} ublk export(s) did not finish their teardown");
    }
    println!("adopt: stopped");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn handle_adopt_ublk(
    _slab_paths: &[String],
    _volumes: &[String],
    _meta: Option<&str>,
    _api: Option<&str>,
    _data_dir: Option<&str>,
    _config_path: &str,
    _version_policy: crate::drive::handover::VersionPolicy,
) -> anyhow::Result<()> {
    anyhow::bail!("ublk is Linux-only")
}

/// boot-local: attach an existing local slab (no reformat, no repartition),
/// restore volume metadata, export the boot volume as /dev/ublkb0.
/// The local-slab → ublk-root path stormcos boots through (issue #12).
#[allow(clippy::too_many_arguments)]
/// Resolve this machine's image and print where to attach it.
///
/// Everything diagnostic goes to stderr so stdout is exactly the URI and
/// nothing else — the caller substitutes it straight into `--slab`.
async fn handle_boot_claim(
    boothost: &str,
    tag: &str,
    namespace: &str,
    timeout_secs: u64,
    token: Option<&str>,
) -> anyhow::Result<()> {
    let uri = claim_boot_uri(boothost, tag, namespace, timeout_secs, token).await?;
    println!("{uri}");
    Ok(())
}

/// Claim this machine's image and answer the attach URI of the clone.
/// A claim's attach URI with the host NQN this machine connects as (#443).
///
/// 12.25's nodes connected to their own clone as the generic
/// `nqn.2024.io.stormblock:initiator` and forge refused them: the clone's
/// subsystem admits the boot host's NQNs only, and the engine that adopted
/// the boot had no `STORMBLOCK_HOST_NQN` in its environment. So the name goes
/// in the URI, which travels with the slab path everywhere. Ours (`mine`)
/// when the subsystem admits it (or names nobody), else the first it admits,
/// else the boot host default for `tag`. A URI that already says is kept.
fn claim_uri_with_host(uri: &str, admitted: &[String], mine: Option<&str>, tag: &str) -> String {
    if uri.contains("hostnqn=") || !uri.starts_with("nvme-tcp://") {
        return uri.to_string();
    }
    let mine = mine.map(str::trim).filter(|m| !m.is_empty());
    let host = match mine {
        Some(m) if admitted.is_empty() || admitted.iter().any(|a| a == m) => m.to_string(),
        _ => admitted
            .first()
            .cloned()
            .unwrap_or_else(|| format!("nqn.2026-09.lo.storm:host-{tag}")),
    };
    format!("{uri}{}hostnqn={host}", if uri.contains('?') { '&' } else { '?' })
}

async fn claim_boot_uri(
    boothost: &str,
    tag: &str,
    namespace: &str,
    timeout_secs: u64,
    token: Option<&str>,
) -> anyhow::Result<String> {
    let base = boothost.trim_end_matches('/');
    let base = if base.contains("://") { base.to_string() } else { format!("http://{base}") };
    let url = format!("{base}/api/v1/synonyms/{namespace}/{tag}/claim");
    eprintln!("boot-claim: {url}");

    // The in-house client, not reqwest: the binary deliberately does not carry
    // reqwest, and this runs in the initramfs where the binary is the payload.
    let token = token
        .map(|t| t.to_string())
        .or_else(|| std::env::var("STORMBLOCK_API_TOKEN").ok())
        .filter(|t| !t.trim().is_empty());
    // An attempt waits as long as the claim's whole budget (#424): a claim
    // makes the machine's clones, seconds on a busy appliance's disk, and an
    // attempt cut at 10 s sent a second claim to queue behind the first.
    // What a slow answer gets instead is a line every 10 s saying so.
    let client = crate::http::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs.max(10)))
        .bearer(token)
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    // Retry rather than fail: a node and the appliance it boots from can come
    // back from a power cut together, and whichever loses the race should
    // wait rather than drop someone to an initramfs shell.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let mut last: String;
    loop {
        // Named, so forge knows this is the boot's last claim (#354): an
        // override's `local` and `recovery` are reported done by it.
        let body = serde_json::json!({
            "agent": {"name": crate::mgmt::boot_override::INITRAMFS_AGENT, "version": env!("CARGO_PKG_VERSION")}
        });
        let left = deadline.saturating_duration_since(std::time::Instant::now()).max(std::time::Duration::from_secs(10));
        let sent = std::time::Instant::now();
        let request = tokio::time::timeout(left, client.post(&url).json(&body).send());
        tokio::pin!(request);
        let mut tick = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(10),
        );
        let answer = loop {
            tokio::select! {
                a = &mut request => break a.unwrap_or_else(|_| Err(crate::http::Error::Timeout(left))),
                _ = tick.tick() => eprintln!(
                    "boot-claim: still waiting for {base} ({} s) - it is making this machine's clone",
                    sent.elapsed().as_secs()
                ),
            }
        };
        match answer {
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
                        anyhow::anyhow!(
                            "claim returned {status} but not JSON: {e}: {}",
                            crate::mgmt::install_config::redacted(&body)
                        )
                    })?;
                    // Every path when the appliance has several (#90): the
                    // engine's initiator takes the multipath form.
                    let uri = v
                        .get("attach")
                        .and_then(|a| a.get("uri_multipath").or_else(|| a.get("uri")))
                        .and_then(|u| u.as_str())
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "claim answered without an attach URI — a volume id alone is not \
                                 bootable: {}",
                                crate::mgmt::install_config::redacted(&body)
                            )
                        })?;
                    if let Some(name) = v.get("volume").and_then(|x| x.get("name")).and_then(|x| x.as_str()) {
                        eprintln!("boot-claim: {tag} -> {name}");
                    }
                    // The host NQN this machine connects as rides in the URI
                    // (#443): every holder of it (boot-local, the handover
                    // record, the engine after switch_root) presents the name
                    // the clone's subsystem admits, never the generic default.
                    let admitted: Vec<String> = v["attach"]["host_nqns"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                        .unwrap_or_default();
                    let mine = std::env::var("STORMBLOCK_HOST_NQN").ok();
                    let uri = claim_uri_with_host(uri, &admitted, mine.as_deref(), tag);
                    note_install_ticket(&base, &v);
                    note_host_secret(&base, &v);
                    note_boot_override(&v);
                    // This machine's install-config, when forge keeps one
                    // (#459): staged for /init, never printed.
                    let staged = std::path::Path::new(crate::mgmt::install_config::STAGED);
                    match crate::mgmt::install_config::from_claim(staged, &v) {
                        Ok(w) if w == "none" => {}
                        Ok(w) => eprintln!("boot-claim: install-config from {base}: {w}"),
                        Err(e) => eprintln!("boot-claim: install-config from {base} not staged: {e}"),
                    }
                    // Forge's trust, for the node's enrolment (#381).
                    match crate::mgmt::forge_trust::from_claim(&crate::mgmt::forge_trust::node_dir(), &base, &v) {
                        Ok("written") => eprintln!("boot-claim: forge trust written to {}", crate::mgmt::forge_trust::node_dir().display()),
                        Ok(_) => eprintln!("boot-claim: {base} hands out no forge trust"),
                        Err(e) => eprintln!("boot-claim: forge trust from {base} not written: {e}"),
                    }
                    return Ok(uri);
                }
                // A tag nobody has decided for is a fleet decision that has
                // not been made. Say which name was missing: it is the thing
                // an operator has to create.
                if status.as_u16() == 404 {
                    anyhow::bail!(
                        "no image is assigned to this machine: {namespace}/{tag} does not exist \
                         on {base}. Create it with PUT /api/v1/synonyms/{namespace}/{tag}"
                    );
                }
                last = format!("{status}: {body}");
            }
            Err(e) => last = e.to_string(),
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("boot-claim failed after {timeout_secs}s: {last}");
        }
        eprintln!("boot-claim: {last} - retrying");
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

/// Leave the install the claim asked for where the initramfs and
/// `boot-local` look (#148): `intent: install` in the reply writes the
/// ticket, anything else removes a stale one. Never fails the claim — a
/// ticket that cannot be written is an install that does not happen, which
/// is the boot this machine would have had before intents existed.
fn note_install_ticket(base: &str, reply: &serde_json::Value) {
    use crate::drive::handover::{InstallTicket, INSTALL_TICKET_PATH};
    let path = std::path::Path::new(INSTALL_TICKET_PATH);
    let stated = reply.get("intent").and_then(|i| i.as_str());
    let intent = stated.unwrap_or("auto");
    eprintln!("boot-claim: intent {intent}{}", if stated.is_none() { " (none stated)" } else { "" });
    note_no_intent(std::path::Path::new(crate::drive::handover::NO_INTENT_PATH), base, stated.is_none());
    // `fresh` (#754) is an install whose drives the boot agent wiped first.
    let ticket = (intent == "install" || intent == "fresh")
        .then(|| {
            let host = reply.get("host")?.get("name")?.as_str()?;
            let volume = reply.get("volume")?.get("id")?.as_str()?;
            Some(InstallTicket { boothost: base.to_string(), host: host.to_string(), volume: volume.to_string() })
        })
        .flatten();
    match ticket {
        Some(t) => match t.write(path) {
            Ok(()) => eprintln!("boot-claim: install requested for {} - {} written", t.host, path.display()),
            Err(e) => eprintln!("boot-claim: install requested, but {}: {e} - booting as auto", path.display()),
        },
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Where `boot-claim` leaves what a boot override made of this boot (#354):
/// `local` (boot the disk, no installer) or `recovery` (boot the claimed
/// image, touch no local drive), for `/init`. Absent otherwise.
pub(crate) const BOOT_OVERRIDE_PATH: &str = "/run/stormblock/override";

fn note_boot_override(reply: &serde_json::Value) {
    let path = std::path::Path::new(BOOT_OVERRIDE_PATH);
    match reply.get("intent").and_then(|i| i.as_str()) {
        Some(a @ ("local" | "recovery")) => {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            match std::fs::write(path, format!("{a}\n")) {
                Ok(()) => eprintln!("boot-claim: a boot override says {a}"),
                Err(e) => eprintln!("boot-claim: {}: {e}", path.display()),
            }
        }
        _ => {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The secret works on the management API, and `base` may be the boot port,
/// which answers none of its verbs (#524). An engine that names no URL has no
/// boot port either.
fn host_secret_of(base: &str, reply: &serde_json::Value) -> Option<crate::drive::handover::HostSecret> {
    let secret = reply.get("host_secret")?.as_str()?;
    let host = reply.get("host")?.get("name")?.as_str()?;
    let appliance = reply.get("management_url").and_then(|u| u.as_str()).unwrap_or(base);
    Some(crate::drive::handover::HostSecret {
        appliance: appliance.to_string(),
        host: host.to_string(),
        secret: secret.to_string(),
    })
}

/// Keep the host secret a claim handed this machine (#247), for stormupdate.
/// Best effort: a machine without one is one that re-points with a token, as
/// before.
fn note_host_secret(base: &str, reply: &serde_json::Value) {
    use crate::drive::handover::HOST_SECRET_PATH;
    let Some(s) = host_secret_of(base, reply) else { return };
    if let Err(e) = s.write(std::path::Path::new(HOST_SECRET_PATH)) {
        eprintln!("boot-claim: {HOST_SECRET_PATH}: {e}");
    }
}

/// Note an appliance that stated no intent (#236, see `NO_INTENT_PATH`).
/// Best effort, like the ticket: a marker that cannot be written is a boot
/// that keeps the old behaviour.
fn note_no_intent(path: &std::path::Path, base: &str, none_stated: bool) {
    if none_stated {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(path, format!("{base}\n")) {
            eprintln!("boot-claim: {}: {e}", path.display());
        }
    } else {
        let _ = std::fs::remove_file(path);
    }
}

/// What an install report came to (#220).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReportOutcome {
    Done,
    /// The appliance answered no (4xx): asking again will not change it.
    Refused(String),
    /// Not reached in the hour it was tried.
    GaveUp(String),
}

/// Tell the appliance how far an install it asked for got (#148, #220).
/// `laid` from the installer's successor once the flow-over finished and the
/// disk boots on its own: the machine's intent goes back to `local` and its
/// record says `laid`. `booted` from the first boot off that disk: the
/// install is proven. Retried for an hour, never fatal.
/// Where `/init` writes which install-config this boot used (#459):
/// `media`, `forge` or `none`.
pub(crate) const INSTALL_CONFIG_SOURCE: &str = "/run/stormblock/install-config.source";

pub(crate) async fn report_installed(ticket: &crate::drive::handover::InstallTicket, stage: &str) -> ReportOutcome {
    report_install_stage(ticket, stage, None).await
}

/// `stormblock hba` (#611, #595): the card's rows.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn handle_hba(action: &HbaAction) -> anyhow::Result<()> {
    use crate::drive::mpt;
    use std::path::Path;
    match action {
        HbaAction::View { pci, no_probe, sys, dev } => {
            let (cards, errs) = mpt::cards(Path::new(dev), Path::new(sys), !no_probe);
            for e in errs {
                println!("{e}");
            }
            for c in cards.iter().filter(|c| pci.as_deref().is_none_or(|p| p == c.pci)) {
                for l in c.lines() {
                    println!("{l}");
                }
            }
        }
        HbaAction::Pending { sys, dev } => {
            let (cards, _) = mpt::cards(Path::new(dev), Path::new(sys), false);
            for c in &cards {
                for r in c.drives().filter(|r| r.linux.scsi.is_none()) {
                    println!("{}:sas-0x{:016x}", c.pci, r.device.sas_address);
                }
            }
        }
        HbaAction::Count { sys, dev } => {
            let (cards, _) = mpt::cards(Path::new(dev), Path::new(sys), false);
            for c in &cards {
                println!("{} {}", c.pci, c.drives().count());
            }
        }
        HbaAction::Json { sys, dev } => {
            let (cards, _) = mpt::cards(Path::new(dev), Path::new(sys), true);
            let rows: Vec<serde_json::Value> = cards.iter().flat_map(|c| c.rows_json()).collect();
            println!("{}", serde_json::Value::Array(rows));
        }
        HbaAction::Details { sas, sys, dev } => {
            let a = mpt::parse_addr(sas).ok_or_else(|| anyhow::anyhow!("hba details: {sas} is no SAS address"))?;
            let d = mpt::with_drive(Path::new(dev), Path::new(sys), a, crate::drive::scsi::details).map_err(anyhow::Error::msg)?;
            println!("{}", serde_json::to_string_pretty(&d)?);
        }
        HbaAction::Firmware { sas, file, confirm, mode, sys, devdir } => {
            let a = mpt::parse_addr(sas).ok_or_else(|| anyhow::anyhow!("hba firmware: {sas} is no SAS address"))?;
            if mpt::parse_addr(confirm) != Some(a) {
                anyhow::bail!("hba firmware: --confirm must be the drive's SAS address (0x{a:016x})");
            }
            let m = match mode.trim_start_matches("0x") {
                "0e" | "e" => 0x0E,
                "07" | "7" => 0x07,
                m => anyhow::bail!("hba firmware: --mode {m}: 0x0e or 0x07"),
            };
            let image = std::fs::read(file).map_err(|e| anyhow::anyhow!("hba firmware: {file}: {e}"))?;
            let lines = mpt::with_drive(Path::new(devdir), Path::new(sys), a, |t| crate::drive::scsi::download_microcode(t, &image, m))
                .map_err(anyhow::Error::msg)?
                .map_err(|e| anyhow::anyhow!("hba firmware: 0x{a:016x}: {e}"))?;
            for l in lines {
                println!("0x{a:016x}: {l}");
            }
        }
        HbaAction::Linkrate { sas, dev, max, watch, sys, devdir } => {
            let a = match (sas, dev) {
                (Some(s), _) => mpt::parse_addr(s).ok_or_else(|| anyhow::anyhow!("hba linkrate: {s} is no SAS address"))?,
                (None, Some(d)) => crate::mgmt::link::sas_of_dev(Path::new(sys), d).ok_or_else(|| anyhow::anyhow!("hba linkrate: {d} has no SAS address in sysfs"))?,
                (None, None) => anyhow::bail!("hba linkrate: --sas or --dev"),
            };
            let g = match max.as_str() {
                "hw" | "max" | "clear" => None,
                m => Some(m.parse::<f32>().map_err(|_| anyhow::anyhow!("hba linkrate: --max {m}: Gbit/s (6, 12) or hw"))?),
            };
            let (devp, sysp) = (Path::new(devdir), Path::new(sys));
            let bay = mpt::slot_of(devp, sysp, a).map(|s| format!("bay {s} ")).unwrap_or_default();
            let who = format!("{bay}(0x{a:016x})");
            let (drive, host) = mpt::set_link_max(devp, sysp, a, g);
            let drive_said = match &drive {
                Ok(s) => s.clone(),
                Err(e) => format!("the drive's own maximum not programmed: {e}"),
            };
            println!("{who}: {drive_said} (#646)");
            let host_said = host.map_err(|e| anyhow::anyhow!("hba linkrate: {who}: {e}"))?;
            println!("{who}: {host_said} (#642)");
            // The link negotiated again: up to 30 s for the reset.
            let mut up = None;
            for _ in 0..30 {
                std::thread::sleep(std::time::Duration::from_secs(1));
                if let Some((_, p, _)) = mpt::host_phy(devp, sysp, a).filter(|(_, p, _)| p.rate_mbps > 0) {
                    up = Some(p.rate_mbps);
                    break;
                }
            }
            let rates = mpt::with_drive(devp, sysp, a, crate::drive::scsi::phy_rates).ok().and_then(|r| r.ok()).unwrap_or_default();
            let programs = rates
                .first()
                .map(|p| format!("drive programmed {} (hardware {})", crate::drive::scsi::gbit(p.programmed_max_mbps), crate::drive::scsi::gbit(p.hardware_max_mbps)))
                .unwrap_or_else(|| "the drive's mode page 0x19/1 not read".into());
            let host_max = mpt::host_phy(devp, sysp, a).map(|(n, _, m)| format!("host {n} maximum {m}")).unwrap_or_default();
            match up {
                Some(r) => println!("{who}: negotiated {} Gbit after the reset; {programs}; {host_max} (#646)", crate::drive::scsi::gbit(r)),
                None => println!("{who}: WARNING: the link did not come back within 30 s of the reset; {programs}; {host_max} (#646)"),
            }
            if *watch > 0 && up.is_some() {
                let drive_before = link_sample(a).unwrap_or_default();
                let host_before = mpt::host_phy(devp, sysp, a);
                std::thread::sleep(std::time::Duration::from_secs(*watch));
                let drive_after = link_sample(a).unwrap_or_default();
                let mut moved: Vec<String> = crate::drive::scsi::link_moved(&drive_before, &drive_after).into_iter().map(|l| format!("drive {l}")).collect();
                if let (Some((n, b, _)), Some((_, af, _))) = (host_before, mpt::host_phy(devp, sysp, a)) {
                    moved.extend(crate::drive::scsi::link_moved(std::slice::from_ref(&b), std::slice::from_ref(&af)).into_iter().map(|l| format!("host {n} {l}")));
                }
                if moved.is_empty() {
                    println!("{who}: link counters over {watch} s: nothing moved, both sides (#646)");
                } else {
                    println!("{who}: link counters over {watch} s: {} (#646)", moved.join("; "));
                }
            }
        }
        HbaAction::Pages { sas, compare, json, sys, dev } => {
            use crate::drive::scsi;
            let (devp, sysp) = (Path::new(dev), Path::new(sys));
            let mut drives = Vec::new();
            for s in sas {
                let a = mpt::parse_addr(s).ok_or_else(|| anyhow::anyhow!("hba pages: {s} is no SAS address"))?;
                let d = mpt::with_drive(devp, sysp, a, scsi::details).map_err(anyhow::Error::msg)?;
                drives.push((format!("0x{a:016x}"), d));
            }
            if *json {
                let v: Vec<serde_json::Value> = drives
                    .iter()
                    .map(|(a, d)| serde_json::json!({"sas_address": a, "vendor": d.vendor, "product": d.product, "revision": d.revision, "vpd": d.vpd, "mode_pages": d.mode_pages}))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            let rows: Vec<(String, Vec<(String, String, Option<String>)>)> = drives
                .iter()
                .map(|(a, d)| {
                    let mut ps = Vec::new();
                    for v in &d.vpd {
                        let said = v.said.clone().or_else(|| (!v.strings.is_empty()).then(|| format!("strings: {}", v.strings.join(" | ")))).or(v.error.clone());
                        ps.push((format!("vpd {}", v.page), v.hex.clone(), said));
                    }
                    for m in &d.mode_pages {
                        ps.push((format!("mode {}", m.page), m.hex.clone(), m.said.clone()));
                        if !m.changeable.is_empty() {
                            ps.push((format!("mode {} changeable", m.page), m.changeable.clone(), None));
                        }
                    }
                    let who = format!("{a} ({} {} {})", d.vendor.as_deref().unwrap_or("?"), d.product.as_deref().unwrap_or("?"), d.revision.as_deref().unwrap_or("?"));
                    (who, ps)
                })
                .collect();
            if rows.len() > 1 || *compare {
                for l in scsi::compare_pages(&rows) {
                    println!("{l}");
                }
            } else {
                for (who, ps) in &rows {
                    println!("{who}");
                    for (k, h, said) in ps {
                        println!("  {k}: {}", said.as_deref().unwrap_or(""));
                        println!("    {h}");
                    }
                }
            }
        }
        HbaAction::Ready { sas, kick, sys, dev } => {
            use crate::drive::scsi;
            let a = mpt::parse_addr(sas).ok_or_else(|| anyhow::anyhow!("hba ready: {sas} is no SAS address"))?;
            let (devp, sysp) = (Path::new(dev), Path::new(sys));
            let r = match mpt::with_drive(devp, sysp, a, scsi::ready_round) {
                Ok(r) => r,
                Err(e) => {
                    println!("0x{a:016x}: {e}");
                    std::process::exit(1);
                }
            };
            let mut kicked = String::new();
            if *kick {
                mpt::rescan_for(sysp, a);
                kicked.push_str("; its host scanned");
                if let Some(phy) = mpt::link_reset_for(devp, sysp, a) {
                    kicked.push_str(&format!(", {phy} link reset"));
                }
            }
            let linux = mpt::match_linux(sysp, a);
            let has = linux.block.as_deref().map(|b| format!("; Linux: {b}"));
            println!("0x{a:016x}: {}{}{}", r.said(), has.clone().unwrap_or_else(|| "; no Linux device yet".into()), kicked);
            std::process::exit(if has.is_some() { 0 } else if r.ready { 2 } else { 3 });
        }
        HbaAction::WriteTest { sas, confirm, json, sys, dev } => {
            use crate::drive::scsi;
            let a = mpt::parse_addr(sas).ok_or_else(|| anyhow::anyhow!("hba write-test: {sas} is no SAS address"))?;
            if mpt::parse_addr(confirm) != Some(a) {
                anyhow::bail!("hba write-test: it overwrites LBA 0 and the last LBA of 0x{a:016x}: --confirm with its SAS address");
            }
            let (devp, sysp) = (Path::new(dev), Path::new(sys));
            let link = || {
                let (cards, _) = mpt::cards(devp, sysp, false);
                let want = format!("0x{a:016x}");
                cards.iter().flat_map(|c| c.rows_json()).find(|r| r["sas_address"] == want.as_str()).map(|r| {
                    format!("{} ({})", r["link"].as_str().unwrap_or("none"), r["state"].as_str().unwrap_or("?"))
                })
            };
            let m = mpt::with_drive(devp, sysp, a, |t| scsi::write_matrix(t, &link)).map_err(anyhow::Error::msg)?;
            for l in m.lines() {
                println!("0x{a:016x}: {l}");
            }
            if *json {
                println!("{}", serde_json::to_string_pretty(&m)?);
            }
        }
        HbaAction::ReadTest { sas, all, dev_name, mib, offset_pct, secs, out, json, sys, dev } => {
            let (devp, sysp) = (Path::new(dev), Path::new(sys));
            let mut list = Vec::new();
            let mut direct = Vec::new();
            for s in sas {
                list.push(mpt::parse_addr(s).ok_or_else(|| anyhow::anyhow!("hba read-test: {s} is no SAS address"))?);
            }
            // A drive on no SAS card (#661: SATA on the board's AHCI) is
            // tested through its own block device.
            for d in dev_name {
                match crate::mgmt::link::sas_of_dev(sysp, d) {
                    Some(a) => list.push(a),
                    None => direct.push(devp.join(d.trim_start_matches("/dev/"))),
                }
            }
            if (list.is_empty() && direct.is_empty()) || *all {
                let (cards, _) = mpt::cards(devp, sysp, false);
                for r in cards.iter().flat_map(|c| c.rows_json()) {
                    if r["present"] == true {
                        if let Some(a) = r["sas_address"].as_str().and_then(mpt::parse_addr) {
                            if !list.contains(&a) {
                                list.push(a);
                            }
                        }
                    }
                }
            }
            if list.is_empty() && direct.is_empty() {
                anyhow::bail!("hba read-test: no card lists a present drive");
            }
            let o = crate::drive::read_test::Opts {
                bytes: ((*mib).clamp(16, 16 << 10) / 4 * 4) << 20,
                offset_pct: *offset_pct,
                random_secs: *secs,
                ..Default::default()
            };
            let all = crate::mgmt::hba::run_read_tests_with(devp, sysp, &list, &direct, &o, &|l| println!("{l}"));
            if let Some(p) = out {
                std::fs::write(p, serde_json::to_vec(&all)?)?;
            }
            if *json {
                println!("{}", serde_json::to_string_pretty(&all)?);
            }
        }
        HbaAction::WriteCliff { dev, confirm, gib, offset_pct, step_mib, json } => {
            use crate::drive::read_test;
            let name = dev.trim_start_matches("/dev/").to_string();
            if confirm.trim_start_matches("/dev/") != name || name.is_empty() || name.contains('/') {
                anyhow::bail!("hba write-cliff: it overwrites {} GiB of /dev/{name}: --confirm with the same device", gib);
            }
            let why = crate::mgmt::drive_busy::offline_reasons(&name);
            if !why.is_empty() {
                anyhow::bail!("hba write-cliff: /dev/{name} is in use, nothing written: {}", why.join("; "));
            }
            let path = Path::new("/dev").join(&name);
            let size = std::fs::read_to_string(Path::new("/sys/block").join(&name).join("size"))
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|sectors| sectors * 512)
                .ok_or_else(|| anyhow::anyhow!("hba write-cliff: /dev/{name}: no size in /sys/block (a whole disk is asked)"))?;
            let mib = 1u64 << 20;
            let bytes = (*gib).clamp(1, 64) << 30;
            if size < bytes + 8 * mib {
                anyhow::bail!("hba write-cliff: /dev/{name} holds {} GiB, less than the {} GiB asked", size >> 30, gib);
            }
            let room = size - bytes - 8 * mib;
            let off = ((size / 100 * (*offset_pct).min(90) as u64).min(room) / mib) * mib;
            let mut w = read_test::BlockWriter::open(&path).map_err(|e| anyhow::anyhow!("hba write-cliff: {}: O_DIRECT open: {e}", path.display()))?;
            let c = read_test::write_cliff(&mut w, &name, off, bytes, 4 * mib, (*step_mib).max(4) * mib);
            for l in read_test::cliff_lines(&c) {
                println!("{l}");
            }
            if *json {
                println!("{}", serde_json::to_string_pretty(&c)?);
            }
            if c.error.is_some() {
                std::process::exit(1);
            }
        }
        HbaAction::Act { sas, action, block_size, pi, wait, sys, dev } => {
            use crate::drive::scsi;
            let a = mpt::parse_addr(sas).ok_or_else(|| anyhow::anyhow!("hba act: {sas} is no SAS address"))?;
            let act = scsi::Action::parse(action, *block_size, pi.as_deref()).map_err(anyhow::Error::msg)?;
            let (devp, sysp) = (Path::new(dev), Path::new(sys));
            let said = mpt::with_drive(devp, sysp, a, |t| scsi::act(t, act).map(|s| format!("{s} through {}", t.name())))
                .map_err(anyhow::Error::msg)?
                .map_err(|e| anyhow::anyhow!("hba act: 0x{a:016x}: {e}"))?;
            println!("0x{a:016x}: {said}");
            if *wait && matches!(act, scsi::Action::Format { .. }) {
                let start = std::time::Instant::now();
                // No "an hour ago": an Instant before the boot panics (an
                // install's first minutes).
                let mut last: Option<std::time::Instant> = None;
                // A progress read the card or the drive did not answer is
                // said and asked again (the format goes on regardless); five
                // minutes of nothing but errors ends the wait, loudly.
                let mut misses = 0u32;
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    let p = mpt::with_drive(devp, sysp, a, scsi::format_progress).and_then(|r| r);
                    match p {
                        Ok(None) => break,
                        Ok(Some(pct)) => {
                            misses = 0;
                            // One line a minute, the sg path's shape (#595).
                            if last.is_none_or(|l| l.elapsed() >= std::time::Duration::from_secs(60)) {
                                last = Some(std::time::Instant::now());
                                println!("{}", scsi::card_format_line(a, pct, start.elapsed().as_secs()));
                            }
                        }
                        Err(e) => {
                            misses += 1;
                            println!("0x{a:016x}: the format's progress not read ({e}); asked again in 10 s ({misses} in a row)");
                            if misses >= 30 {
                                anyhow::bail!("hba act: 0x{a:016x}: the format's progress unread for 5 min: {e}");
                            }
                        }
                    }
                }
                println!(
                    "0x{a:016x}: formatted (full) through the card in {}; the kernel asked to look again",
                    scsi::span(start.elapsed().as_secs())
                );
                mpt::rescan_for(sysp, a);
            }
        }
    }
    Ok(())
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
fn handle_hba(_action: &HbaAction) -> anyhow::Result<()> {
    Ok(())
}

/// `stormblock hotplug watch` (#593): drive events from the kernel's uevents,
/// a line each, until killed. A lost burst (ENOBUFS) is made up by a rescan.
#[cfg(target_os = "linux")]
fn handle_hotplug_watch(out: Option<&str>, say: bool, sys: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use crate::drive::uevent::{Listener, Sys, Tracker};
    // Listening before the drives are read: nothing slips between them.
    let l = Listener::open().map_err(|e| anyhow::anyhow!("hotplug: the kernel's uevents cannot be read: {e}"))?;
    let mut t = Tracker::new(Sys::new(sys));
    t.prime();
    let mut file = match out {
        Some(p) => Some(std::fs::OpenOptions::new().create(true).append(true).open(p)?),
        None => None,
    };
    let mut tell = |evs: Vec<crate::drive::uevent::DriveEvent>| -> std::io::Result<()> {
        for d in evs {
            let line = d.line();
            match file.as_mut() {
                Some(f) => {
                    writeln!(f, "{line}")?;
                    f.flush()?;
                }
                None => println!("{line}"),
            }
            if say {
                eprintln!("storage: {} (#593)", d.said());
            }
        }
        Ok(())
    };
    loop {
        match l.next(std::time::Duration::from_secs(5)) {
            Ok(Some(ev)) => {
                let d = t.on(&ev);
                tell(d.into_iter().collect())?;
            }
            Ok(None) => {}
            Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => tell(t.rescan())?,
            Err(e) => anyhow::bail!("hotplug: reading uevents: {e}"),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn handle_hotplug_watch(_out: Option<&str>, _say: bool, _sys: &str) -> anyhow::Result<()> {
    anyhow::bail!("hotplug watch: Linux only")
}

/// `stormblock install-report` (#573): one report of a long install step.
async fn handle_install_report(stage: &str, detail: &str) -> i32 {
    use crate::drive::handover::{InstallTicket, INSTALL_TICKET_PATH};
    let path = std::env::var("STORM_INSTALL_TICKET").unwrap_or_else(|_| INSTALL_TICKET_PATH.to_string());
    let Some(ticket) = InstallTicket::read(std::path::Path::new(&path)) else {
        return 3;
    };
    match report_install_once(&ticket, stage, Some(detail)).await {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("install-report: {why}");
            1
        }
    }
}

/// One report to the appliance, no retry: for a step said every minute.
async fn report_install_once(
    ticket: &crate::drive::handover::InstallTicket,
    stage: &str,
    reason: Option<&str>,
) -> Result<(), String> {
    let url = format!(
        "{}/api/v1/synonyms/boothost/{}/installed",
        ticket.boothost.trim_end_matches('/'),
        ticket.host
    );
    let client = crate::http::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("{url}: {e}"))?;
    let source = std::fs::read_to_string(INSTALL_CONFIG_SOURCE).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let body = serde_json::json!({ "volume": ticket.volume, "stage": stage, "install_config": source, "reason": reason });
    match client.post(&url).json(&body).send().await {
        Ok(resp) if resp.status().is_success() => Ok(()),
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            Err(format!("{url} answered {status}: {}", body.trim()))
        }
        Err(e) => Err(format!("{url}: {e}")),
    }
}

/// [`report_installed`] with a reason: `failed` (#574) says why the install
/// cannot finish, so the installer has a final answer, not a timeout.
pub(crate) async fn report_install_stage(
    ticket: &crate::drive::handover::InstallTicket,
    stage: &str,
    reason: Option<&str>,
) -> ReportOutcome {
    let url = format!(
        "{}/api/v1/synonyms/boothost/{}/installed",
        ticket.boothost.trim_end_matches('/'),
        ticket.host
    );
    let client = match crate::http::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("install report to {url}: {e}");
            return ReportOutcome::GaveUp(e.to_string());
        }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3600);
    loop {
        // Where the install's install-config came from (#459), as /init
        // wrote it down; never its content.
        let source = std::fs::read_to_string(INSTALL_CONFIG_SOURCE).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let body = serde_json::json!({ "volume": ticket.volume, "stage": stage, "install_config": source, "reason": reason });
        let last = match client.post(&url).json(&body).send().await {
            Ok(resp) if resp.status().is_success() => {
                match stage {
                    "booted" => println!("Install: reported to {url} that this machine booted from its own disk"),
                    "failed" => println!(
                        "Install: reported failed to {url}: {}; the intent stays install, so the next power cycle \
                         installs again",
                        reason.unwrap_or("")
                    ),
                    _ => println!("Install: reported laid to {url}; this machine's boot intent is local again"),
                }
                tracing::info!("install reported {stage} to {url}");
                return ReportOutcome::Done;
            }
            // Refused — not the clone the install is for, or no such host.
            // Asking again will not change the answer.
            Ok(resp) if (400..500).contains(&resp.status().as_u16()) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                println!("Install: {url} refused the {stage} report ({status}: {body})");
                tracing::warn!("install {stage} report refused by {url}: {status}: {body}");
                return ReportOutcome::Refused(format!("{status}: {body}"));
            }
            Ok(resp) => format!("{}", resp.status()),
            Err(e) => e.to_string(),
        };
        if std::time::Instant::now() >= deadline {
            match stage {
                "booted" => println!("Install: could not report booted to {url} ({last}); the next boot tries again"),
                "failed" => println!("Install: could not report failed to {url} ({last})"),
                _ => println!(
                    "Install: could not report laid to {url} ({last}); the intent stays install, \
                     so the next power cycle installs again"
                ),
            }
            tracing::error!("install {stage} report to {url} gave up: {last}");
            return ReportOutcome::GaveUp(last);
        }
        tracing::warn!("install {stage} report to {url}: {last} - retrying");
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}

/// The first boot off a laid disk (#220): an install report left `laid` in
/// the data directory is reported `booted`, then rewritten `reported` (or
/// `refused`). Not reached: left `laid`, for the next boot. Called only when
/// this boot ran from local slabs alone (`handover::local_only_boot`).
pub(crate) async fn report_first_local_boot(dir: &std::path::Path) -> Option<ReportOutcome> {
    use crate::drive::handover::InstallReport;
    let mut rep = InstallReport::read(dir).filter(|r| r.state == "laid")?;
    println!("Install: this is the first boot off the disk laid from {}; telling {}", rep.ticket.volume, rep.ticket.boothost);
    let _ = crate::install_progress::append(
        std::path::Path::new(crate::install_progress::RUN),
        "step", "booted", "done", "the first boot off the laid disk", crate::install_progress::now(),
    );
    let outcome = report_installed(&rep.ticket, "booted").await;
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    match &outcome {
        ReportOutcome::Done => {
            rep.state = "reported".into();
            rep.reported_at = Some(at);
        }
        ReportOutcome::Refused(why) => {
            rep.state = "refused".into();
            rep.reported_at = Some(at);
            rep.reason = Some(why.clone());
        }
        ReportOutcome::GaveUp(_) => return Some(outcome),
    }
    if let Err(e) = rep.write(dir) {
        tracing::warn!("install report: {}: {e}", dir.display());
    }
    Some(outcome)
}

/// The node's kept record of itself (#355, stormcos `docs/SYSTEM-DATA.md`):
/// config, install and boot history, drive history, assets, kernel logs. One
/// volume in the data half, which every install keeps (#311, #349) and only
/// a node reset wipes.
pub(crate) const SYSTEM_DATA_VOLUME: &str = "system-data";
/// Its size: thin, so it costs what is written.
const SYSTEM_DATA_BYTES: u64 = 4 << 30;

/// How many of a failed golden check's findings `golden` prints one by one
/// (#86); the rest are counted, and the error carries a count per code.
const GOLDEN_FINDINGS: usize = 20;
/// Where `boot-local` says which ublk device it is, for `/init` to mount.
pub(crate) const SYSTEM_DATA_DEV_FILE: &str = "/run/stormblock/system-data.dev";

/// `system-data`, made (ext4, in the data half) when this boot has a local
/// data half and the volume is not there yet. `None` on a diskless boot: its
/// data half is the appliance's clone, thrown away at the next boot.
/// A pending release ticket in `stormblock-state` (#291), run on the
/// manager: lent to the shared lock the clone path takes, then given back.
/// A release that fails part-way stops the boot: the ticket is still there,
/// and the next boot runs it again.
async fn run_release_ticket(mut mgr: crate::volume::VolumeManager) -> anyhow::Result<crate::volume::VolumeManager> {
    crate::release_erase::finish_interrupted(&mut mgr).await;
    let Some((store, ticket)) = crate::release_erase::pending_ticket(&mgr).await else {
        return Ok(mgr);
    };
    let vm = Arc::new(crate::fs::template::VmLock::new(mgr));
    let ran = crate::release_erase::run(&vm, &store, ticket).await;
    let mgr = Arc::try_unwrap(vm)
        .ok()
        .and_then(crate::lockwatch::TrackedMutex::into_inner)
        .ok_or_else(|| anyhow::anyhow!("release: the volume manager is still held"))?;
    let report = ran.map_err(|e| anyhow::anyhow!("release: {e}; the ticket stays, the next boot runs it again"))?;
    for f in &report.failed {
        tracing::warn!("release: {f}");
    }
    Ok(mgr)
}

pub(crate) async fn ensure_system_data(
    mgr: &mut crate::volume::VolumeManager,
) -> anyhow::Result<Option<crate::volume::VolumeId>> {
    use crate::drive::DriveType;
    let local_data = {
        let reg = mgr.registry().read().await;
        let any = reg.iter().any(|(id, s)| {
            s.is_data()
                && !reg.is_quarantined(id)
                && !matches!(s.device().device_type(), DriveType::NvmeTcp | DriveType::Iscsi)
        });
        any
    };
    if let Some(id) = mgr.find_volume(SYSTEM_DATA_VOLUME).await {
        return Ok(local_data.then_some(id));
    }
    if !local_data {
        return Ok(None);
    }
    let id = mgr
        .create_volume_with(
            SYSTEM_DATA_VOLUME,
            SYSTEM_DATA_BYTES,
            crate::volume::CreateOptions::default().in_role(crate::drive::slab::SlabRole::Data),
        )
        .await
        .map_err(|e| anyhow::anyhow!("creating {SYSTEM_DATA_VOLUME}: {e}"))?;
    let dev = mgr.get_volume(&id).ok_or_else(|| anyhow::anyhow!("{SYSTEM_DATA_VOLUME} has no device"))?;
    let params = crate::fs::ext4::Ext4Params {
        label: SYSTEM_DATA_VOLUME.to_string(),
        uuid: uuid::Uuid::new_v4(),
        assume_blank: true,
        ..Default::default()
    };
    crate::fs::ext4::format(&dev, &params)
        .await
        .map_err(|e| anyhow::anyhow!("formatting {SYSTEM_DATA_VOLUME}: {e}"))?;
    mgr.persist().await;
    println!("system-data: made in the data half ({}, ext4)", crate::mgmt::config::human_size(SYSTEM_DATA_BYTES));
    Ok(Some(id))
}

/// The words for a data half whose records do not read (#775). /init's root
/// fallback matches `DATA HALF UNREADABLE` in the engine's output and stops
/// by name instead of installing over the half: an install refuses it (#756)
/// and runs the node diskless, where every kept volume is the claimed
/// image's blank (forge1's `stormcert-data`, a new node CA).
pub const DATA_HALF_UNREADABLE: &str = "DATA HALF UNREADABLE";

/// Set by /init's root fallback (#775): the install it asks for keeps this
/// node's data half or stops; it never runs the node diskless.
fn keep_data_half() -> bool {
    std::env::var("STORMBLOCK_KEEP_DATA_HALF").is_ok_and(|v| v == "1")
}

fn data_half_unreadable(slab: &str, path: &str) -> String {
    format!(
        "{DATA_HALF_UNREADABLE}: the records of data slab {slab} on {path} do not read; \
         nothing is installed over it and no blank is put in its place (#775):"
    )
}

/// Prove each drive boot-local is about to write is the one the initramfs
/// chose (#351), by the identity it passed. A drive passed with no identity
/// (an operator's `--local-disk` by hand) is taken as named, its identity
/// said.
fn prove_chosen(
    disk: &str,
    system_disk: Option<&str>,
    (disk_id, system_id): (Option<&str>, Option<&str>),
) -> anyhow::Result<()> {
    for (path, want) in [(Some(disk), disk_id), (system_disk, system_id)] {
        let Some(path) = path else { continue };
        let Some(want) = want else {
            if let Some(id) = crate::drive::identity::of(path) {
                println!("Install: {path} is {} {} (wwn {}), taken as named", id.model, id.serial, id.wwn);
            }
            continue;
        };
        let want = crate::drive::identity::Expected::parse(want)
            .map_err(|e| anyhow::anyhow!("the identity given for {path} does not read: {e}"))?;
        match crate::drive::identity::prove(path, &want) {
            Ok(how) => println!("Install: {path} is the drive chosen ({how})"),
            Err(e) => anyhow::bail!("not writing {path}: it is not the drive chosen — {e} (#351)"),
        }
    }
    Ok(())
}

/// Every slab a record names (#768): each extent's legs and each parity
/// group's, of every volume the document holds.
fn records_name(doc: &crate::volume::metadata::VolumeMetadata) -> std::collections::HashSet<crate::drive::slab::SlabId> {
    let mut ids = std::collections::HashSet::new();
    for v in &doc.volumes {
        for loc in v.extents.values() {
            ids.extend(loc.legs().map(|l| l.slab_id));
        }
        for g in v.parity.values() {
            ids.extend(g.legs.iter().map(|l| l.slab_id));
        }
    }
    ids
}

/// The slabs found on a drive, and every slab their records name (#768).
async fn slabs_and_links(
    found: &[crate::drive::discover::FoundSlab],
) -> (Vec<crate::drive::slab::SlabId>, std::collections::HashSet<crate::drive::slab::SlabId>) {
    let mut ids = Vec::new();
    let mut named = std::collections::HashSet::new();
    for f in found {
        ids.push(f.slab.slab_id());
        if let Ok(Some(doc)) = crate::volume::metav2::read_slab(&f.slab).await {
            named.extend(records_name(&doc));
        }
    }
    (ids, named)
}

/// Whether a system leg is this node's (#768): one of its slabs is named by
/// the records of the slabs this boot runs from, or its own records name
/// one of those. A leg the install laid holds the system half's mirror, so
/// each names the other's slab as the extent's other copy. A leg left from a
/// layout an install replaced names only that layout's slabs: pvetest3 14.12,
/// 2026-11-30: the install took /dev/sda alone, vda/vdb/vdc kept the old
/// layout's legs, and the next boot read them beside sda: 28815 extents of
/// 543 volumes got an old copy, and ext4 found checksums invalid on pod-logs
/// and others.
pub(crate) fn leg_belongs(
    own_ids: &std::collections::HashSet<crate::drive::slab::SlabId>,
    own_named: &std::collections::HashSet<crate::drive::slab::SlabId>,
    leg_ids: &[crate::drive::slab::SlabId],
    leg_named: &std::collections::HashSet<crate::drive::slab::SlabId>,
) -> bool {
    leg_ids.iter().any(|i| own_named.contains(i)) || leg_named.iter().any(|i| own_ids.contains(i))
}

/// The system legs named to boot-local (#573) that are so: each drive read
/// for its slabs, and taken only when it has at least one and every one is a
/// System slab (what `image storage-lay` lays on a leg). Anything else, or a
/// drive named already, is said and left out; nothing is written either way.
///
/// With `own` (the local drives this boot runs from; every boot but an
/// install, whose legs are laid again, #700), a leg is also taken only when
/// it is linked to them ([`leg_belongs`], #768).
async fn system_legs_checked(
    legs: &[String],
    named: &[&str],
    own: Option<&[&str]>,
) -> Vec<(String, Vec<crate::drive::slab::SlabId>)> {
    let mut out: Vec<(String, Vec<crate::drive::slab::SlabId>)> = Vec::new();
    // What this boot's own slabs are and name: read once, for every leg.
    let mut own_ids = std::collections::HashSet::new();
    let mut own_named = std::collections::HashSet::new();
    for path in own.unwrap_or(&[]) {
        if is_fabric_uri(path) || !std::path::Path::new(path).exists() {
            continue;
        }
        let Ok(dev) = open_storage(path).await else { continue };
        let (found, _) = crate::drive::discover::slabs_in_partitions_why(&dev).await;
        let (ids, named) = slabs_and_links(&found).await;
        own_ids.extend(ids);
        own_named.extend(named);
    }
    for leg in legs {
        if named.contains(&leg.as_str()) || out.iter().any(|(p, _)| p == leg) {
            println!("System leg {leg}: named already, not opened twice (#573)");
            continue;
        }
        let dev = match open_storage(leg).await {
            Ok(d) => d,
            Err(e) => {
                println!("WARNING: system leg {leg}: not opened ({e}); the system half runs without it (#573)");
                continue;
            }
        };
        let (found, why) = crate::drive::discover::slabs_in_partitions_why(&dev).await;
        let roles: Vec<crate::drive::slab::SlabRole> = found.iter().map(|f| f.slab.role()).collect();
        if found.is_empty() || roles.iter().any(|r| *r != crate::drive::slab::SlabRole::System) {
            let what = if found.is_empty() {
                format!("no slab on it ({})", why.join("; "))
            } else {
                format!("its slabs are {roles:?}, not a System slab alone")
            };
            println!("WARNING: system leg {leg}: {what}; left alone, the system half runs without it (#573)");
            continue;
        }
        let ids: Vec<crate::drive::slab::SlabId> = found.iter().map(|f| f.slab.slab_id()).collect();
        // Not linked to this boot's slabs: another layout's leg (#768). With
        // no local slab of its own to judge by, as before.
        if !own_ids.is_empty() {
            let (_, leg_named) = slabs_and_links(&found).await;
            if !leg_belongs(&own_ids, &own_named, &ids, &leg_named) {
                let mut own_list: Vec<String> = own_ids.iter().map(|i| i.to_string()).collect();
                own_list.sort();
                println!(
                    "WARNING: system leg {leg}: another layout's, not this node's: its slab(s) {} are named by \
                     none of the records this boot runs from, and its records name none of their slabs ({}). \
                     Left alone, the system half runs without it: read beside this node's records, an old \
                     layout's legs put old copies of extents back into live volumes (#768). An install that \
                     takes the drive lays it again.",
                    ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", "),
                    own_list.join(", ")
                );
                continue;
            }
        }
        println!("System leg {leg}: {} System slab(s), opened beside the system drive (#573)", ids.len());
        out.push((leg.clone(), ids));
    }
    out
}

/// [`crate::image::storage::install_intent`] of `doc` written to `out`, 0600,
/// by a rename (#623); `out` removed when there is nothing to keep.
fn write_install_intent(doc: &str, out: &std::path::Path) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let kept = crate::image::storage::install_intent(doc);
    if kept.is_empty() {
        let _ = std::fs::remove_file(out);
        return Ok(());
    }
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = out.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(kept.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, out)?;
    Ok(())
}

/// Whether this boot-local is an install (#700): it boots the claimed image
/// (every slab a fabric URI) and has a local drive to lay a system half on.
fn install_boot(slab_paths: &[String], lays_local: bool, check: bool) -> bool {
    !check && lays_local && !slab_paths.is_empty() && slab_paths.iter().all(|p| p.contains("://"))
}

/// An install's system legs laid again (#700): each leg's system slab
/// formatted afresh, its table and boot area kept, and added to the engine,
/// as the system drive's is. A leg that will not lay is said and left out:
/// the system half runs without it, as with a leg that will not open.
async fn relay_system_legs(
    mgr: &crate::volume::VolumeManager,
    legs: Vec<(String, Vec<crate::drive::slab::SlabId>)>,
    local_tier: &str,
) -> Vec<(String, Vec<crate::drive::slab::SlabId>)> {
    let tier = match parse_tier(local_tier) {
        Ok(t) => t,
        Err(e) => {
            println!("WARNING: system legs: not laid again ({e}); the system half runs without them (#700)");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for (leg, old) in legs {
        match relay_system_leg(mgr, &leg, mgr.slot_size(), tier).await {
            Ok(id) => {
                println!(
                    "System leg {leg}: laid again with the system half (was slab {}, now {}) (#700)",
                    old.iter().map(|i| i.0.to_string()).collect::<Vec<_>>().join(", "),
                    id.0
                );
                out.push((leg, vec![id]));
            }
            Err(e) => println!("WARNING: system leg {leg}: not laid again ({e}); the system half runs without it (#700)"),
        }
    }
    out
}

/// One leg of [`relay_system_legs`]: its new system slab's id.
async fn relay_system_leg(
    mgr: &crate::volume::VolumeManager,
    leg: &str,
    slot_size: u64,
    tier: StorageTier,
) -> anyhow::Result<crate::drive::slab::SlabId> {
    let dev = open_storage(leg).await?;
    let mut layout = crate::image::local::LocalLayout::for_drive(dev.capacity_bytes());
    layout.slot_size = slot_size;
    layout.tier = tier;
    let sys = crate::image::local::reformat_system_drive(dev, &layout).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let id = sys.system.slab_id();
    mgr.registry().write().await.add(sys.system);
    Ok(id)
}

async fn handle_boot_local(
    slab_paths: &[String],
    meta: Option<&str>,
    volume: Option<&str>,
    boot_config: &str,
    image_store: Option<&str>,
    writable: &[String],
    local_disk: Option<&str>,
    local_tier: &str,
    local_disk_force: bool,
    system_disk: Option<&str>,
    disk_ids: (Option<&str>, Option<&str>),
    (pair_disk, pair_disk_id): (Option<&str>, Option<&str>),
    system_legs: &[String],
    check: bool,
) -> anyhow::Result<()> {
    // A node disk's data half takes any space the drive has gained, before
    // anything is open on it: nothing is mounted, nothing is exported, and a
    // grow is a table rewrite and a header write. Its own failure costs
    // nothing — the node boots on the data half it already had.
    for path in slab_paths {
        if is_fabric_uri(path) || !std::path::Path::new(path).exists() {
            continue;
        }
        let Ok(dev) = open_storage(path).await else {
            continue;
        };
        match crate::image::local::grow_data_half(dev).await {
            Ok(Some((was, now))) => println!(
                "{path}: the data half grew from {was} to {now} slots into the space after it"
            ),
            Ok(None) => {}
            Err(e) => println!("{path}: not growing the data half — {e}"),
        }
    }

    // A `storage:` layout's other system legs (#573), opened beside the
    // rest: only a drive whose slabs are System slabs alone, never one named
    // already.
    let named: Vec<&str> = slab_paths
        .iter()
        .map(String::as_str)
        .chain(local_disk)
        .chain(system_disk)
        .chain(pair_disk)
        .collect();
    let install = install_boot(slab_paths, local_disk.is_some() || system_disk.is_some() || pair_disk.is_some(), check);
    // Every boot but an install takes only legs linked to the drives it runs
    // from (#768); an install lays its legs again (#700, below).
    let legs = system_legs_checked(system_legs, &named, (!install).then_some(named.as_slice())).await;
    // An install boot (#700): the legs are the old system half's mirrors,
    // and their records are that half's. Read beside the claim, they put the
    // old release's volumes back live, with legs on the system slab the
    // install lays again (forge1 12.97: 16 volumes on sda's old slab, logs
    // EBADMSG, rustkube-node ENOEXEC), and their names hid them from the
    // install's carry and drop. So their records are not read: once the
    // system half is laid, each leg's system slab is laid again too.
    if install && !legs.is_empty() {
        println!(
            "System legs {}: an install - their records are the old system half's and are not read; \
             each is laid again with the system half (#700)",
            legs.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>().join(" ")
        );
    }
    let open_paths: Vec<String> = slab_paths
        .iter()
        .cloned()
        .chain(legs.iter().filter(|_| !install).map(|(p, _)| p.clone()))
        .collect();
    let (mut mgr, resumed) = open_slabs_resuming(&open_paths, meta, true).await?;
    if install {
        // The legs' old slabs are laid again, never opened: a volume the
        // install drops with mirrors there has nothing to release on them
        // (#761: 45 "slab not in registry" warnings on forge1 14.11).
        mgr.registry().write().await.set_relaid(legs.iter().flat_map(|(_, ids)| ids.iter().copied()));
    }
    // Everything in the release image this boot claimed is the release's
    // (#349), whatever the engine that composed it recorded: an install drops
    // what the next release no longer names, and carries what the node made.
    // Only a boot from the claim alone: a resumed flow-over also holds the
    // node's own disk, marked when its install began.
    if resumed.is_none() && !slab_paths.is_empty() && slab_paths.iter().all(|p| is_fabric_uri(p)) {
        let n = mgr.mark_all(crate::volume::metadata::Origin::Release);
        tracing::info!("{n} volume(s) of the claimed release image marked as the release's (#349)");
    }
    // A release asked for on the running node (#291): run here, from the
    // node's own disk, before anything is resolved, exported or mounted.
    if resumed.is_none() && !check && !slab_paths.is_empty() && slab_paths.iter().all(|p| !is_fabric_uri(p)) {
        mgr = run_release_ticket(mgr).await?;
        // The install-config's erase word (#788): stormcert-data laid again
        // empty, once, at the same point and on the same terms.
        let (m, _) = crate::erase_word::run(mgr, &crate::erase_word::STAGED)
            .await
            .map_err(|e| anyhow::anyhow!("erase word: {e}"))?;
        mgr = m;
    }
    // Booting from the machine's own disk is the disk taken (#344, #345): the
    // verdict says so, keeping the initramfs's inventory. A boot from the
    // appliance leaves the survey's verdict as it is.
    if let Some(local) = slab_paths.iter().find(|p| !is_fabric_uri(p)) {
        if slab_paths.iter().all(|p| !is_fabric_uri(p)) && local.starts_with("/dev/") {
            crate::mgmt::slab_report::update_local_disk("taken", Some(local), None, "boot-local");
        }
    }

    // 3. Resolve the boot volume: --volume wins, else boot.toml.
    let selector = match volume {
        Some(v) => v.to_string(),
        None => {
            let raw = std::fs::read_to_string(boot_config).map_err(|e| {
                anyhow::anyhow!(
                    "no --volume given and cannot read {boot_config}: {e}"
                )
            })?;
            let parsed: BootToml = toml::from_str(&raw)
                .map_err(|e| anyhow::anyhow!("parse {boot_config}: {e}"))?;
            parsed.boot.volume
        }
    };
    let root_id = resolve_boot_volume(&mgr, &selector).await?;
    let root_name = mgr
        .get_volume_handle(&root_id)
        .expect("resolved volume exists")
        .name()
        .await;

    // A local disk, taken before anything else is resolved (#311).
    // Optional zeroboot flow-over: migrate extents to a local disk in the
    //    background, one extent per lock cycle so root I/O keeps flowing.
    // What this boot laid down and did not fill, for the handover record
    // below. `None` on a node with no local disk, and on one whose disk was
    // refused — in both cases the successor has nothing to flow into and the
    // node runs from the appliance, which is what it did before any of this.
    let mut laid_flow_over: Option<crate::drive::handover::FlowOver> = None;
    let mut local_boot_disk: Option<String> = None;
    // What an install over this node's disk did with its data half (#311).
    let mut installed: Option<crate::image::install::Report> = None;
    if let Some(disk) = local_disk.filter(|_| !check) {
        // Flow-over is an optimisation, and an optimisation may not decide
        // whether a node boots.
        //
        // **Before the exports are resolved** (#311): an install over this
        // node's disk keeps its data half, and the volumes it mounts are then
        // the node's, by name, not the claimed image's fresh ones.
        //
        // Every one of these steps can fail for a reason that has nothing to
        // do with the root filesystem: the drive already carries a data slab,
        // it is smaller than a slab needs, it has developed a fault. The root
        // is already attached and serving by this point — from the appliance,
        // which is exactly where it lived before any of this existed. Failing
        // the whole boot for it costs a node that was otherwise fine.
        //
        // It did. `refusing to format /dev/sda for flow-over` propagated out
        // of `boot-local`, so `/dev/ublkb0` was never exported and the boot
        // ended as
        //
        //     FATAL: root device /dev/ublkb0 not found after 30s
        //     Dropping to shell...
        //
        // — a failure that names the root device and says nothing about the
        // local disk, for a node whose root was reachable the whole time.
        // The drives written are the drives chosen (#351, rule 5): proved by
        // their identity before the first byte, or not written at all.
        let proved = prove_chosen(disk, system_disk, disk_ids)
            .and_then(|()| match pair_disk {
                Some(p) => prove_chosen(p, None, (pair_disk_id, None)),
                None => Ok(()),
            });
        let flow_over = match proved {
            Ok(()) => {
                take_local_disks(&mut mgr, disk, system_disk, pair_disk, local_tier, local_disk_force, Some(&root_name)).await
            }
            Err(e) => Err(e),
        };
        match flow_over {
            Ok((f, report)) => {
                // Laid, updated or already current: the disk carries this
                // node's layout, and the successor makes it bootable — the
                // system drive, when the system half has its own (#402).
                local_boot_disk = Some(f.as_ref().map(|f| f.disk.clone()).unwrap_or_else(|| disk.to_string()));
                laid_flow_over = f;
                installed = report;
                crate::mgmt::slab_report::update_local_disk("taken", Some(disk), None, "boot-local");
            }
            // Said plainly, and on the console, because this is the one line
            // that explains why a node that was going to run locally is
            // running from the appliance instead. And kept for health (#344):
            // the flow-over onto the node's own disk is mandatory, so a node
            // that runs diskless names the drive and the reason.
            // Except under /init's root fallback (#775): that install was
            // asked for by a local boot, of a node whose kept volumes are in
            // the data half on this disk. Run diskless, each of them would be
            // the claimed image's blank (forge1: stormcert-data empty, a new
            // node CA). It stops instead, the disk untouched.
            Err(e) if keep_data_half() => {
                println!("Flow-over: not taking {disk} — {e}");
                println!(
                    "FATAL: {DATA_HALF_UNREADABLE}: this fallback install keeps {disk}'s data half or stops; \
                     run diskless, every kept volume would be a blank (#775)"
                );
                crate::mgmt::slab_report::update_local_disk_named("failed", disk, Some(e.to_string()), "boot-local");
                anyhow::bail!("{DATA_HALF_UNREADABLE}: not running diskless over {disk}: {e}");
            }
            Err(e) => {
                println!("Flow-over: not taking {disk} — {e}");
                println!("Flow-over: the node boots from the appliance, unaffected.");
                eprintln!("WARNING: this node runs from the appliance: {disk} could not be taken: {e} (#344)");
                tracing::warn!("flow-over disabled for {disk}: {e}");
                // By serial too (#756): the kernel's name is this boot's.
                crate::mgmt::slab_report::update_local_disk_named("failed", disk, Some(e.to_string()), "boot-local");
            }
        }
    }

    // The legs of an install (#700): laid again once the system half is,
    // then mirrored from it as on any boot. With no system half laid (the
    // disk refused), they are left as they are and not opened: the node
    // runs from the claim, and its next local boot opens them as before.
    let legs = if !install {
        legs
    } else if laid_flow_over.is_some() {
        relay_system_legs(&mgr, legs, local_tier).await
    } else {
        if !legs.is_empty() {
            println!("System legs: no system half was laid this boot - left as they are, not opened (#700)");
        }
        Vec::new()
    };

    let mut exports: Vec<(u32, String, Arc<dyn BlockDevice>)> = vec![(
        0,
        root_name.clone(),
        mgr.get_volume(&root_id).expect("resolved volume exists"),
    )];
    if let Some(sel) = image_store {
        let img_id = resolve_boot_volume(&mgr, sel).await?;
        let img_name = mgr
            .get_volume_handle(&img_id)
            .expect("resolved volume exists")
            .name()
            .await;
        exports.push((1, img_name, mgr.get_volume(&img_id).expect("resolved volume exists")));
    }

    // Writable thin volumes (var, containers) at the next indices after root
    // (0) and image-store (1). Order preserved so the caller maps each ublk
    // device to its mount point.
    let first_dev = exports.len() as u32;
    for (next_dev, sel) in (first_dev..).zip(writable) {
        let wid = resolve_boot_volume(&mgr, sel).await?;
        let wname = mgr
            .get_volume_handle(&wid)
            .expect("resolved volume exists")
            .name()
            .await;
        exports.push((next_dev, wname, mgr.get_volume(&wid).expect("resolved volume exists")));
    }

    println!("Boot volume: {root_name} ({})", root_id.0);
    for (dev_id, name, dev) in &exports {
        println!(
            "  /dev/ublkb{dev_id} ← {} ({})",
            name,
            crate::mgmt::config::human_size(dev.capacity_bytes())
        );
    }

    if check {
        println!("boot-local check OK");
        return Ok(());
    }

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // Write down what the next server will need. See drive::handover: the
    // kernel remembers the device but not the volume behind it, and two
    // hand-written lists that must agree in order is a defect waiting for the
    // day a node gains a volume.
    //
    // **After the flow-over, not before.** The record names the slabs the
    // successor opens, and a disk that has just been laid out is one of them
    // — written first, it named only the appliance, and the engine that took
    // the devices over never learned there was a local disk at all. It was
    // written 380 milliseconds before the disk was laid.
    {
        let mut slabs = slab_paths.to_vec();
        if let Some(f) = &laid_flow_over {
            // The disk itself, not its partitions: `open_slabs_and_restore`
            // reads the GPT and finds both slabs in it, which is the same
            // thing `rd.stormblock.slab=/dev/sda` does on a composed disk.
            slabs.push(f.disk.clone());
            // And the data half's drive, when it is another (#402).
            if let Some(d) = &f.data_disk {
                slabs.push(d.clone());
            }
            // And a system pair's second drive (#350).
            if let Some(t) = &f.twin {
                slabs.push(t.disk.clone());
            }
        }
        // A flow-over cut short and resumed from a fresh clone (#171): the
        // successor opens the clone too, and moves what is left onto this
        // disk.
        if let Some(r) = &resumed {
            slabs.push(r.uri.clone());
            if laid_flow_over.is_none() {
                if let (Some(sys), Some(data)) = (r.system_slab, r.data_slab) {
                    laid_flow_over = Some(crate::drive::handover::FlowOver {
                        disk: slab_paths.first().cloned().unwrap_or_default(),
                        system_slab: sys.0.to_string(),
                        data_slab: data.0.to_string(),
                        // What is left of either half (#285).
                        data_flow: true,
                        // Known by its drive (#753).
                        bulk_slab: None,
                        data_disk: None,
                        twin: None,
                        legs: Vec::new(),
                        leg_disks: Vec::new(),
                    });
                }
            }
        }
        // The system legs (#573): opened by the successor too, never a
        // source, every system volume mirrored onto them once the flow-over
        // is proved (or at its start, on a boot with none).
        for (p, _) in &legs {
            if !slabs.contains(p) {
                slabs.push(p.clone());
            }
        }
        if let Some(f) = laid_flow_over.as_mut() {
            f.legs = legs.iter().flat_map(|(_, ids)| ids.iter().map(|i| i.0.to_string())).collect();
            f.leg_disks = legs.iter().map(|(p, _)| p.clone()).collect();
        }
        // From here the appliance's system slabs are on their way out: a
        // write to an extent still on one lands on the local disk (#239).
        if let Some(f) = &laid_flow_over {
            quarantine_flow_sources(&mgr, f).await;
        }
        // The node's own record of itself (#355): made in the local data half
        // after the quarantine (so its blocks land on this disk), exported
        // after every other device (no index moves), mounted by /init.
        match ensure_system_data(&mut mgr).await {
            Ok(Some(id)) => {
                let dev_id = exports.iter().map(|(d, _, _)| *d).max().map_or(0, |d| d + 1);
                if let Some(vol) = mgr.get_volume(&id) {
                    exports.push((dev_id, SYSTEM_DATA_VOLUME.to_string(), vol));
                    let path = std::path::Path::new(SYSTEM_DATA_DEV_FILE);
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    if let Err(e) = std::fs::write(path, format!("/dev/ublkb{dev_id}\n")) {
                        tracing::warn!("system-data: could not write {}: {e}", path.display());
                    }
                    println!("  /dev/ublkb{dev_id} ← {SYSTEM_DATA_VOLUME} (the node's record of itself, #355)");
                }
            }
            Ok(None) => println!("system-data: no local data half this boot (diskless): none kept"),
            Err(e) => eprintln!("WARNING: system-data: {e} — this boot keeps no record (#355)"),
        }
        let record = crate::drive::handover::Record {
            slabs,
            meta: meta.map(|m| m.to_string()),
            devices: exports
                .iter()
                .map(|(dev_id, name, _)| crate::drive::handover::Device {
                    dev_id: *dev_id,
                    volume: name.clone(),
                })
                .collect(),
            flow_over: laid_flow_over.clone(),
            local_boot: local_boot_disk.clone(),
            installed: installed.clone(),
            engine_version: Some(crate::drive::handover::ENGINE_VERSION.to_string()),
            system_legs: legs.iter().map(|(p, _)| p.clone()).collect(),
            // An install the appliance asked for is done when this disk is
            // (#148) — only when there is a flow-over to finish. With none,
            // the intent stays `install` and the next boot tries again.
            install: {
                let t = crate::drive::handover::InstallTicket::read(std::path::Path::new(
                    crate::drive::handover::INSTALL_TICKET_PATH,
                ));
                match (&t, &laid_flow_over) {
                    (Some(t), None) => {
                        println!(
                            "Install: {} asked for an install and no local disk was laid; \
                             its intent stays install",
                            t.boothost
                        );
                        None
                    }
                    _ => t,
                }
            },
        };
        let path = std::path::Path::new(crate::drive::handover::DEFAULT_PATH);
        match record.write(path) {
            Ok(()) => tracing::info!(
                "handover record written to {} ({} device(s), {} slab(s){})",
                path.display(),
                record.devices.len(),
                record.slabs.len(),
                if record.flow_over.is_some() { ", flow-over pending" } else { "" }
            ),
            // Not fatal: the successor can still be told explicitly. But it is
            // the difference between a handover that needs no arguments and
            // one that needs the right ones, so it is never silent.
            Err(e) => tracing::warn!(
                "could not write the handover record to {}: {e} — a successor will \
                 have to be given --slab and --volume explicitly",
                path.display()
            ),
        }
    }

    // 5. Export via ublk (Linux 6.0+ with ublk_drv).
    #[cfg(target_os = "linux")]
    {
        use crate::drive::ublk::UblkServer;

        let (done_tx, mut done_rx) =
            tokio::sync::mpsc::unbounded_channel::<(u32, Result<(), String>)>();
        let total = exports.len();
        // An id already live is another's device (#605: the node-data set at
        // /dev/ublkb64, and stormcluster numbered 64 too: the data half
        // unusable, ENOSPC, no install report). /init mounts the exports by
        // their index, so none can move: refused whole, named.
        let wanted: Vec<u32> = exports.iter().map(|(d, _, _)| *d).collect();
        let live = crate::drive::ublk::devices().unwrap_or_default();
        let mut taken = crate::drive::ublk::clashes(&wanted, &live);
        if !taken.is_empty() {
            // A failed boot's devices (#763: pvetest1 14.11, the root that
            // would not mount; its engine stopped and released them for
            // recovery, and the fallback died on every id): no server, so
            // nothing adopts them. Removed; a live one is still refused.
            let (removed, still) = crate::drive::ublk::clear_orphans(&taken);
            if !removed.is_empty() {
                println!(
                    "  {} ublk device(s) of an engine that stopped removed, their ids wanted here: {} (#763)",
                    removed.len(),
                    removed.iter().map(|d| format!("/dev/ublkb{d}")).collect::<Vec<_>>().join(" ")
                );
            }
            taken = still;
        }
        if !taken.is_empty() {
            let names: Vec<String> = exports
                .iter()
                .filter(|(d, _, _)| taken.contains(d))
                .map(|(d, n, _)| format!("/dev/ublkb{d} ({n})"))
                .collect();
            tracing::error!("FATAL: ublk id(s) already in use by another device: {} (#605)", names.join(", "));
            anyhow::bail!("ublk id(s) already in use by another device: {} (#605)", names.join(", "));
        }
        // Every export at once holds its rings, eventfds and runtime (#522:
        // server8's 85 ran out at ~65 and 26 volumes never appeared, with
        // nothing on the console). Counted first, refused whole, named.
        let needed: u64 = exports.iter().map(|(_, _, d)| crate::drive::ublk::fds_for(&**d)).sum();
        match crate::fdlimit::room_for(needed) {
            Ok(f) => tracing::info!("{total} ublk export(s) need {needed} fds; {} open, limit {} (#522)", f.open, f.limit),
            Err(why) => {
                tracing::error!("FATAL: {total} ublk export(s) cannot all be served: {why}");
                anyhow::bail!("{total} ublk export(s) cannot all be served: {why}");
            }
        }
        let mut ublk_threads = Vec::new();
        for (dev_id, name, dev) in exports {
            // Recoverable, always, on the boot path. The process creating
            // these devices is the one the initramfs started, and
            // `switch_root` deletes the filesystem its binary came from — so
            // it can never be restarted, by anything, for the life of the
            // boot. Without this flag the engine serving root is a single
            // point of failure with no recovery path at all; with it, another
            // process can take the devices over, and stormpump can put the
            // engine back if it dies.
            //
            // The flag is fixed at creation, so this is the only moment it can
            // be asked for.
            let server = UblkServer::new(dev).with_dev_id(dev_id).recoverable(true);
            let rx = shutdown_rx.clone();
            let done = done_tx.clone();
            // UblkServer::run() holds raw pointers (not Send), so run on a
            // dedicated OS thread with its own tokio runtime.
            let thread = std::thread::Builder::new()
                .name(format!("ublk-local-{dev_id}"))
                .spawn(move || {
                    // One thread, as adopt-ublk serves the same device after
                    // the handover: a multi-thread runtime here was a worker
                    // per CPU for every export (#522: 85 × the X9's CPUs).
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("failed to create ublk tokio runtime");
                    rt.block_on(async move {
                        let res = server.run(rx).await;
                        match &res {
                            Ok(()) => tracing::info!("ublk#{dev_id} ({name}) stopped"),
                            Err(e) => tracing::error!("ublk#{dev_id} ({name}) error: {e}"),
                        }
                        let _ = done.send((dev_id, res.map_err(|e| e.to_string())));
                    });
                })
                .expect("failed to spawn ublk thread");
            ublk_threads.push(thread);
        }
        drop(done_tx);

        // Serve until Ctrl+C/SIGTERM — but if the root export (dev 0) dies,
        // or every server exits, fail instead of hanging the boot forever.
        println!("\nublk devices starting. Press Ctrl+C to stop.");
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut finished = 0usize;
        let mut fatal: Option<String> = None;
        loop {
            tokio::select! {
                r = tokio::signal::ctrl_c() => { r?; break; }
                _ = sigterm.recv() => break,
                msg = done_rx.recv() => match msg {
                    Some((dev_id, res)) => {
                        finished += 1;
                        if let Err(e) = res {
                            if dev_id == 0 {
                                fatal = Some(format!("root export /dev/ublkb0 failed: {e}"));
                                break;
                            }
                            eprintln!("WARNING: /dev/ublkb{dev_id} export failed: {e}");
                        }
                        if finished == total {
                            fatal = Some("all ublk exports exited".to_string());
                            break;
                        }
                    }
                    None => { fatal = Some("all ublk exports exited".to_string()); break; }
                }
            }
        }
        println!("Shutting down...");
        // How long the successor waits on this (#303): the devices are
        // released first, then the records written; it reads only after
        // this process has exited (#171).
        let mut steps = Steps::new("boot-local stop");
        let _ = shutdown_tx.send(true);
        let n = ublk_threads.len();
        let stuck = join_ublk_threads(ublk_threads, std::time::Duration::from_secs(10));
        if stuck > 0 {
            eprintln!("WARNING: {stuck} ublk export(s) did not finish their teardown");
        }
        steps.mark(format_args!("{} of {n} ublk device(s) released", n - stuck));
        // What this boot read from the appliance, for the successor's
        // flow-over to move first (#411).
        if !crate::flowhot::hits().is_empty() {
            match crate::flowhot::save(std::path::Path::new(crate::flowhot::HANDOVER_FILE)) {
                Ok(k) => steps.mark(format_args!("{k} hot extent(s) left for the flow-over")),
                Err(e) => tracing::warn!("{}: {e}", crate::flowhot::HANDOVER_FILE),
            }
        }
        // Capture extent maps mutated while serving (COW allocations) so
        // snapshots stay bootable across the next reattach (#13).
        mgr.persist().await;
        // The records the successor opens (#628): not written is a FATAL of
        // this stop, said in words, never a WARN scrolled past. The slabs'
        // own slot tables stand; the next engine reconciles from them.
        if let Some(why) = mgr.durability_fault() {
            let line = stop_durability_fatal("boot-local", &why);
            eprintln!("{line}");
            tracing::error!("{line}");
            steps.mark("volume metadata NOT persisted; exiting");
            anyhow::bail!("{line}");
        }
        steps.mark("volume metadata persisted; exiting");
        if let Some(msg) = fatal {
            anyhow::bail!("{msg} — is ublk_drv loaded (Linux 6.0+)?");
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = exports;
        let _ = shutdown_tx;
        anyhow::bail!("boot-local ublk export requires Linux 6.0+ with ublk_drv loaded");
    }

    #[cfg(target_os = "linux")]
    Ok(())
}

/// The line a stop says when the volume records it owes were not written
/// (#628): a FATAL of the stop, in words.
fn stop_durability_fatal(who: &str, why: &str) -> String {
    format!(
        "FATAL: {who} stop: DURABILITY: the volume records were NOT written on the way down ({why}). \
         The next engine reconciles the volumes from the slabs' slot tables; what changed since the \
         last records were written is only as good as that (#628)"
    )
}

#[cfg(feature = "iscsi")]
async fn handle_migrate_boot(
    source_portal: &str,
    source_port: u16,
    source_iqn: &str,
    target_device: &str,
    target_tier: &str,
) -> anyhow::Result<()> {
    let tier = parse_tier(target_tier)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    println!("Boot migration: iSCSI {}:{}/{} → {}", source_portal, source_port, source_iqn, target_device);

    // 1. Connect to iSCSI source and open the existing slab
    let iscsi = crate::drive::iscsi_dev::IscsiDevice::connect(source_portal, source_port, source_iqn)
        .await
        .map_err(|e| anyhow::anyhow!("iSCSI connect failed: {e}"))?;
    let iscsi_dev = Arc::new(iscsi) as Arc<dyn BlockDevice>;

    // Open existing slab on iSCSI device
    let source_slab = Slab::open(iscsi_dev).await
        .map_err(|e| anyhow::anyhow!("failed to open slab on iSCSI device: {e}"))?;
    let source_slab_id = source_slab.slab_id();

    println!("Source slab: {} ({} slots, {} allocated)", source_slab_id,
        source_slab.total_slots(), source_slab.allocated_slots());

    // 2. Open local target device
    let local_dev = open_storage(target_device).await?;

    // 3. Build registry + GEM from source slab
    let mut registry = crate::drive::slab_registry::SlabRegistry::new();
    let gem = crate::volume::gem::GlobalExtentMap::rebuild_from_slabs(
        std::iter::once((&source_slab_id, &source_slab))
    ).await?;
    registry.add(source_slab);

    println!("GEM rebuilt: {} extents across {} volumes",
        gem.total_extents(), gem.volume_count());

    // 4. Migrate via placement engine
    let engine = crate::placement::PlacementEngine::new();
    let (_tx, rx) = tokio::sync::watch::channel(false);

    let mut gem = gem;
    let result = crate::migrate::migrate_to_slab(
        &mut gem, &mut registry, &engine,
        source_slab_id, local_dev, tier, SLAB_SLOT_SIZE,
        &rx,
    ).await.map_err(|e| anyhow::anyhow!("migration failed: {e}"))?;

    println!("\nMigration complete:");
    println!("  Source slab: {}", result.source_slab);
    println!("  Dest slab:   {}", result.dest_slab);
    println!("  Migrated:    {} extents", result.migrated);
    println!("  Failed:      {} extents", result.failed);

    if result.failed > 0 {
        anyhow::bail!("{} extents failed to migrate", result.failed);
    }

    println!("\nAll data migrated to local device. Boot volumes now on {}", target_device);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::note_no_intent;

    /// #753: an install over a kept data half with a bulk slab (server8's
    /// 512 GB P210) moves the appliance's data slab into the data slab and
    /// leaves the disk's own bulk slab alone, whether the record names it or
    /// (an older one) not. It was quarantined as the appliance's and its
    /// 8 MiB extents fit no 1 MiB slot: "no suitable destination slab",
    /// seventeen times, and the install failed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_flow_over_never_takes_the_disks_own_bulk_slab_for_a_source() {
        use crate::image::local::{lay_node_slabs, LocalLayout};
        let disk = format!("emulated://p210-{}?size=600G", uuid::Uuid::new_v4().simple());
        let disk = crate::drive::open_path(&disk, false).await.unwrap();
        let mut layout = LocalLayout::for_drive(disk.capacity_bytes());
        layout.bulk = true;
        layout.slot_size = 1 << 20;
        let local = lay_node_slabs(disk.clone(), &layout).await.unwrap();
        let bulk = local.bulk.expect("a bulk slab");
        let (sys, data, bulk_id) = (local.system.slab_id(), local.data.slab_id(), bulk.slab_id());
        // The appliance's clone: its own drive, a system and a data slab.
        let clone = format!("emulated://clone-{}?size=200G", uuid::Uuid::new_v4().simple());
        let clone = crate::drive::open_path(&clone, false).await.unwrap();
        let mut cl = LocalLayout::for_drive(clone.capacity_bytes());
        cl.bulk = false;
        cl.slot_size = 1 << 20;
        let remote = lay_node_slabs(clone, &cl).await.unwrap();
        let remote_data = remote.data.slab_id();

        let mut reg = crate::drive::slab_registry::SlabRegistry::new();
        reg.add(local.system);
        reg.add(local.data);
        reg.add(bulk);
        reg.add(remote.system);
        reg.add(remote.data);

        let mut flow = crate::drive::handover::FlowOver {
            disk: "/dev/sda".into(),
            system_slab: sys.0.to_string(),
            data_slab: data.0.to_string(),
            data_flow: true,
            bulk_slab: None,
            data_disk: None,
            twin: None,
            legs: Vec::new(),
            leg_disks: Vec::new(),
        };
        // An older record: the bulk slab known by its drive.
        let sources = super::data_flow_sources(&reg, data, &super::flow_locals(&flow));
        assert_eq!(sources, vec![remote_data], "the appliance's data slab alone");
        // This release's: named.
        flow.bulk_slab = Some(bulk_id.0.to_string());
        let locals = super::flow_locals(&flow);
        assert!(locals.contains(&bulk_id));
        assert_eq!(super::data_flow_sources(&reg, data, &locals), vec![remote_data]);
    }

    /// #753: a flow-over that gives up names what would not move: the
    /// source, its slots, the first extent and the reason, not a count.
    #[test]
    fn a_flow_over_that_gives_up_names_what_would_not_move() {
        let (src, dest) = (
            crate::drive::slab::SlabId(uuid::Uuid::new_v4()),
            crate::drive::slab::SlabId(uuid::Uuid::new_v4()),
        );
        let e = crate::placement::PlacementError::SlotSize { source: src, size: 8 << 20, dest, dest_size: 1 << 20 };
        let why = e.to_string();
        assert!(why.contains("8192 KiB") && why.contains("1024 KiB"), "{why}");
        let mut f = super::FlowFailures::default();
        assert_eq!(f.said(), None);
        let on = format!("slab {src} on /dev/sda4 (8192 KiB slots)");
        for i in [0u64, 4, 16] {
            f.add(&on, &why, Some(format!("85e39fd7/{i}")));
        }
        f.add("slab x on nvme-tcp://a", "read failed", Some("v/1".into()));
        let said = f.said().unwrap();
        assert!(said.starts_with(&format!("3 on {on}, first 85e39fd7/0: {why}")), "{said}");
        assert!(said.contains("1 on slab x on nvme-tcp://a, first v/1: read failed"), "{said}");
    }

    /// #623: the kept words are written 0600; nothing kept, nothing left.
    #[test]
    fn the_install_intent_is_written_private_and_gone_when_empty() {
        use std::os::unix::fs::PermissionsExt;
        let w = tempfile::tempdir().unwrap();
        let out = w.path().join("run/install-intent.yaml");
        super::write_install_intent("apiToken: x\nmode: diagnostic\n", &out).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "mode: diagnostic\n");
        assert_eq!(std::fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o600);
        super::write_install_intent("apiToken: x\n", &out).unwrap();
        assert!(!out.exists());
    }

    /// #700: an install boot is the claim alone with a drive to lay; a
    /// node booting its own disk, or a check, is none.
    #[test]
    fn an_install_boot_is_the_claim_with_a_drive_to_lay() {
        let claim = vec!["nvme-tcp://192.0.2.1:4420/nqn.x?nsid=88".to_string()];
        assert!(super::install_boot(&claim, true, false));
        assert!(!super::install_boot(&claim, false, false), "no drive to lay: diskless");
        assert!(!super::install_boot(&claim, true, true), "a check lays nothing");
        assert!(!super::install_boot(&["/dev/sda".to_string()], true, false), "the node's own disk");
        let both = vec![claim[0].clone(), "/dev/sda".to_string()];
        assert!(!super::install_boot(&both, true, false), "a resumed flow-over holds the node's disk");
        assert!(!super::install_boot(&[], true, false));
    }

    /// #700 (forge1 12.97): an install's system leg is laid again, its old
    /// system half's volumes gone with it, its table and boot area kept, and
    /// the new slab given to the engine.
    #[tokio::test]
    async fn an_install_lays_a_system_leg_again_and_its_old_volumes_go() {
        use crate::placement::topology::StorageTier;
        let dir = tempfile::tempdir().unwrap();
        let leg = dir.path().join("sdb.raw").display().to_string();
        let dev: std::sync::Arc<dyn crate::drive::BlockDevice> = std::sync::Arc::new(
            crate::drive::filedev::FileDevice::open_with_capacity(&leg, 4 << 30).await.unwrap(),
        );
        let mut layout = crate::image::local::LocalLayout::for_drive(dev.capacity_bytes());
        layout.slot_size = crate::volume::DEFAULT_EXTENT_SIZE;
        let laid = crate::image::local::lay_system_drive(dev.clone(), &layout).await.unwrap();
        let old_id = laid.system.slab_id();
        // The old release's volume on the leg, written and recorded there.
        {
            let mut old = crate::volume::VolumeManager::new(crate::volume::DEFAULT_EXTENT_SIZE);
            old.add_slab(laid.system).await;
            old.keep_metadata_in_first(&[old_id]);
            let v = old.create_volume_any("stormd-logs", 64 << 20).await.unwrap();
            let d = old.get_volume(&v).unwrap();
            let bytes: Vec<u8> = (0..1usize << 20).map(|_| 0x5a).collect();
            d.write(0, &bytes).await.unwrap();
            d.flush().await.unwrap();
            old.persist_checked().await.unwrap();
        }
        let parts_before = crate::pallet::gpt::Gpt::read(&dev).await.unwrap().entries.len();
        let found = crate::drive::discover::slabs_in_partitions(&dev).await;
        assert_eq!(found.len(), 1);
        let doc = crate::volume::metav2::read_slab(&found[0].slab).await.unwrap().expect("its records");
        assert!(doc.volumes.iter().any(|v| v.name == "stormd-logs"), "the old volume is recorded on the leg");

        let mgr = crate::volume::VolumeManager::new(crate::volume::DEFAULT_EXTENT_SIZE);
        let id = super::relay_system_leg(&mgr, &leg, crate::volume::DEFAULT_EXTENT_SIZE, StorageTier::Hot).await.unwrap();
        assert_ne!(id, old_id, "a new system slab");
        assert!(mgr.registry().read().await.iter().any(|(i, _)| *i == id), "given to the engine");
        assert_eq!(crate::pallet::gpt::Gpt::read(&dev).await.unwrap().entries.len(), parts_before, "the table kept");
        let found = crate::drive::discover::slabs_in_partitions(&dev).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].slab.slab_id(), id);
        assert_eq!(found[0].slab.role(), crate::drive::slab::SlabRole::System);
        let doc = crate::volume::metav2::read_slab(&found[0].slab).await.unwrap();
        assert!(doc.is_none_or(|d| d.volumes.is_empty()), "no old volume left on the leg");
        assert_eq!(found[0].slab.free_slots(), found[0].slab.total_slots(), "nothing allocated");
    }

    /// #700: the warning for a slab nowhere names who has extents there.
    #[tokio::test]
    async fn the_volumes_on_a_missing_slab_are_counted_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.raw").display().to_string();
        let dev: std::sync::Arc<dyn crate::drive::BlockDevice> = std::sync::Arc::new(
            crate::drive::filedev::FileDevice::open_with_capacity(&path, 512 << 20).await.unwrap(),
        );
        let fmt = crate::drive::slab::SlabFormat::new(crate::volume::DEFAULT_EXTENT_SIZE, crate::placement::topology::StorageTier::Hot)
            .with_auto_metadata(dev.capacity_bytes());
        let slab = crate::drive::slab::Slab::format_with(dev, fmt).await.unwrap();
        let sid = slab.slab_id();
        let mut mgr = crate::volume::VolumeManager::new(crate::volume::DEFAULT_EXTENT_SIZE);
        mgr.add_slab(slab).await;
        mgr.keep_metadata_in_first(&[sid]);
        let v = mgr.create_volume_any("pod-logs", 16 << 20).await.unwrap();
        let d = mgr.get_volume(&v).unwrap();
        d.write(0, &[1u8; 4096]).await.unwrap();
        d.write(crate::volume::DEFAULT_EXTENT_SIZE, &[1u8; 4096]).await.unwrap();
        mgr.create_volume_any("empty", 16 << 20).await.unwrap();
        mgr.persist_checked().await.unwrap();
        let doc = {
            let reg = mgr.registry().read().await;
            let s = reg.iter().find(|(i, _)| **i == sid).map(|(_, s)| s).unwrap();
            crate::volume::metav2::read_slab(s).await.unwrap()
        };
        let missing: std::collections::HashSet<_> = [sid].into_iter().collect();
        assert_eq!(super::volumes_with_extents_on(std::slice::from_ref(&doc), &missing), vec![("pod-logs".to_string(), 2)]);
        let other: std::collections::HashSet<_> = [crate::drive::slab::SlabId(uuid::Uuid::new_v4())].into_iter().collect();
        assert!(super::volumes_with_extents_on(&[doc], &other).is_empty());
    }

    /// #625: a drive the kernel removed after its write (it left the SAS
    /// link) is told from one that is still there.
    #[test]
    fn a_drive_the_kernel_removed_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sdb")).unwrap();
        assert!(!super::drive_gone("/dev/sdb", dir.path()));
        assert!(super::drive_gone("/dev/sda", dir.path()));
        assert_eq!(super::drive_sas_address("/dev/no-such-disk-625"), None);
    }

    /// #413: the engines that serve the API keep metrics, the node's
    /// `adopt-ublk` among them (it answered 500 to every scrape); the tools
    /// do not.
    #[test]
    fn every_engine_that_serves_keeps_metrics() {
        use clap::Parser;
        let parse = |args: &[&str]| super::Cli::try_parse_from(args).unwrap().command;
        assert!(super::keeps_metrics(&parse(&["stormblock"])), "the daemon");
        assert!(super::keeps_metrics(&parse(&["stormblock", "adopt-ublk"])), "a node's engine");
        assert!(!super::keeps_metrics(&parse(&["stormblock", "slab", "list", "x"])), "a tool");
    }

    /// #681: what is not built is absent. `migrate` and `ublk` only logged
    /// where the work is done and exited 0; they are unknown commands now, and
    /// the commands that do that work parse.
    #[test]
    fn the_stub_subcommands_are_unknown() {
        use clap::Parser;
        for args in [
            &["stormblock", "migrate", "--local-disk", "/dev/sdb"][..],
            &["stormblock", "ublk", "--volume", "x"][..],
        ] {
            let e = super::Cli::try_parse_from(args).map(|_| ()).unwrap_err();
            use clap::error::ErrorKind::{InvalidSubcommand, UnknownArgument};
            assert!(matches!(e.kind(), InvalidSubcommand | UnknownArgument), "{args:?}: {e}");
        }
        let help = super::Cli::try_parse_from(["stormblock", "boot-local", "--help"]).map(|_| ()).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    /// #355: `system-data` is made in a local data half, as ext4, once; and
    /// not at all when the only data half is on its way out (an appliance's,
    /// quarantined) — a diskless boot keeps no record it would lose.
    #[tokio::test]
    async fn system_data_is_made_once_in_a_local_data_half() {
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        let dir = tempfile::tempdir().unwrap();
        let slab_of = |name: &str| {
            let path = dir.path().join(name).display().to_string();
            async move {
                let dev: std::sync::Arc<dyn crate::drive::BlockDevice> = std::sync::Arc::new(
                    crate::drive::filedev::FileDevice::open_with_capacity(&path, 512 << 20).await.unwrap(),
                );
                let fmt = SlabFormat::new(crate::volume::DEFAULT_EXTENT_SIZE, crate::placement::topology::StorageTier::Hot)
                    .with_role(SlabRole::Data)
                    .with_auto_metadata(dev.capacity_bytes());
                Slab::format_with(dev, fmt).await.unwrap()
            }
        };
        let mut mgr = crate::volume::VolumeManager::new(crate::volume::DEFAULT_EXTENT_SIZE);
        let away = slab_of("away.slab").await;
        let away_id = away.slab_id();
        mgr.add_slab(away).await;
        mgr.registry().write().await.set_quarantined(away_id, true);
        assert_eq!(super::ensure_system_data(&mut mgr).await.unwrap(), None, "no local data half: none");
        assert!(mgr.find_volume(super::SYSTEM_DATA_VOLUME).await.is_none());

        mgr.add_slab(slab_of("local.slab").await).await;
        let id = super::ensure_system_data(&mut mgr).await.unwrap().expect("made");
        let dev = mgr.get_volume(&id).unwrap();
        let layout = crate::fs::ext4::read_layout(&dev).await.expect("an ext4 filesystem");
        assert_eq!(layout.label, super::SYSTEM_DATA_VOLUME);
        assert_eq!(super::ensure_system_data(&mut mgr).await.unwrap(), Some(id), "made once, then kept");
        let g = mgr.gem().read().await;
        let legs: Vec<_> = g.get_volume_map(&id).map(|m| m.all_legs().map(|l| l.slab_id).collect()).unwrap_or_default();
        assert!(!legs.is_empty() && legs.iter().all(|s| *s != away_id), "on the local data half only");
    }

    /// #187 (#105): every systemd unit this repo ships stops the engine with
    /// time to spare. The engine's stop is the flush and the ublk teardown
    /// side by side, bounded at about 13 s; SIGKILL before that lands
    /// mid-teardown and leaves queue threads in `io_uring_enter` nothing can
    /// reap, and every restart after it fails.
    #[test]
    fn every_unit_outlasts_the_engines_stop() {
        const ENGINE_STOP_BUDGET_SECS: u64 = 13;
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("systemd");
        let mut units = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("service") {
                continue;
            }
            units += 1;
            let text = std::fs::read_to_string(&path).unwrap();
            let secs: u64 = text
                .lines()
                .find_map(|l| l.trim().strip_prefix("TimeoutStopSec="))
                .unwrap_or_else(|| panic!("{} sets no TimeoutStopSec (systemd's default is 90 s, but say it)", path.display()))
                .trim()
                .parse()
                .unwrap_or_else(|e| panic!("{}: TimeoutStopSec is not whole seconds: {e}", path.display()));
            assert!(
                secs > ENGINE_STOP_BUDGET_SECS,
                "{}: TimeoutStopSec={secs} is not above the engine's ~{ENGINE_STOP_BUDGET_SECS} s stop",
                path.display()
            );
        }
        assert!(units >= 2, "the units in {}", dir.display());
    }

    /// An appliance that states no intent (older than v20) leaves the marker
    /// the initramfs reads as "install without an intent" (#236); one that
    /// states any intent takes it away.
    #[test]
    fn no_intent_marker_follows_the_reply() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run/stormblock/no-intent");
        note_no_intent(&path, "http://forge:9090", true);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "http://forge:9090\n");
        note_no_intent(&path, "http://forge:9090", false);
        assert!(!path.exists());
        // Removing what is not there is not an error.
        note_no_intent(&path, "http://forge:9090", false);
    }
}

/// A fresh install's flow-over, on files, end to end (#239).
#[cfg(all(test, target_os = "linux"))]
mod install_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use sha2::{Digest, Sha256};

    use crate::drive::BlockDevice;
    use crate::volume::VolumeManager;

    const MIB: u64 = 1024 * 1024;

    /// sha256 of every volume the manager holds, by name, read through the
    /// volume the way a consumer reads it.
    async fn digests(mgr: &VolumeManager) -> BTreeMap<String, (String, Vec<u64>)> {
        digests_where(mgr, false).await
    }

    async fn digests_where(mgr: &VolumeManager, sealed_only: bool) -> BTreeMap<String, (String, Vec<u64>)> {
        let mut out = BTreeMap::new();
        for (id, name, size, _) in mgr.list_volumes().await {
            if sealed_only && !mgr.is_sealed(&id) {
                continue;
            }
            let vol: Arc<dyn BlockDevice> = mgr.get_volume(&id).unwrap();
            let mut whole = Sha256::new();
            // Per MiB too, so a mismatch names where it is.
            let mut per: Vec<u64> = Vec::new();
            let mut buf = vec![0u8; MIB as usize];
            let mut off = 0;
            while off < size {
                let n = (size - off).min(MIB) as usize;
                vol.read(off, &mut buf[..n]).await.unwrap();
                whole.update(&buf[..n]);
                let h = Sha256::digest(&buf[..n]);
                per.push(u64::from_le_bytes(h[..8].try_into().unwrap()));
                off += n as u64;
            }
            out.insert(name, (format!("{:x}", whole.finalize()), per));
        }
        out
    }

    fn compare(
        when: &str,
        want: &BTreeMap<String, (String, Vec<u64>)>,
        got: &BTreeMap<String, (String, Vec<u64>)>,
    ) -> Vec<String> {
        let mut bad = Vec::new();
        for (name, (h, per)) in want {
            match got.get(name) {
                None => bad.push(format!("{when}: volume {name} is missing")),
                Some((g, gper)) if g != h => {
                    let first = per.iter().zip(gper).position(|(a, b)| a != b);
                    bad.push(format!(
                        "{when}: volume {name} differs, first at MiB {first:?} of {}",
                        per.len()
                    ));
                }
                Some(_) => {}
            }
        }
        bad
    }

    fn mkfs_ext4() -> Option<String> {
        for p in ["/usr/sbin/mkfs.ext4", "/sbin/mkfs.ext4", "/usr/bin/mkfs.ext4"] {
            if std::path::Path::new(p).exists() {
                return Some(p.to_string());
            }
        }
        None
    }

    /// An image whose data slab carries an e2fsprogs blank (the shape of
    /// stormcos's `cni-bin`) and a golden of noise, installed onto an empty
    /// disk: every volume must read the same after the seed, and again from a
    /// fresh open of the image and the disk (the engine that adopts the boot).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_fresh_install_seeds_every_data_volume_byte_for_byte() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4 (the golden is made by it, #239)");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n).display().to_string();

        // The blank, exactly as stormcos makes it.
        let blank = p("cni-bin.img");
        std::fs::File::create(&blank).unwrap().set_len(256 * MIB).unwrap();
        let st = std::process::Command::new(&mkfs)
            .args(["-q", "-F", "-b", "4096", &blank])
            .status()
            .unwrap();
        assert!(st.success(), "mkfs.ext4 failed");
        // Noise, so a slot that lands in the wrong place cannot pass.
        let mut seed = 0x239u64;
        let mut noise = |len: u64| {
            let mut v = vec![0u8; len as usize];
            for c in v.chunks_mut(8) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                c.copy_from_slice(&seed.to_le_bytes()[..c.len()]);
            }
            v
        };
        let state = p("state.img");
        std::fs::write(&state, noise(37 * MIB + 4096)).unwrap();
        let root = p("root.img");
        std::fs::write(&root, noise(24 * MIB)).unwrap();

        let spec = format!(
            r#"
name = "install-239"
size = "1G"
[slab]
size = "rest"
[[slab.golden]]
name = "root"
file = "{root}"
[data_slab]
size = "512M"
[[data_slab.golden]]
name = "cni-bin"
file = "{blank}"
template = true
[[data_slab.golden]]
name = "state"
file = "{state}"
"#
        );
        let image = p("image.raw");
        crate::image::ImageBuilder::new(crate::image::ImageSpec::from_toml(&spec).unwrap())
            .build(std::path::Path::new(&image))
            .await
            .unwrap();

        // The install boot: the image's slabs, then the empty local disk.
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&image), None, true)
            .await
            .unwrap();
        let before = digests(&mgr).await;
        assert!(before.contains_key("cni-bin"), "volumes: {:?}", before.keys());
        let disk = p("disk.raw");
        std::fs::File::create(&disk).unwrap().set_len(80 * 1024 * MIB).unwrap();
        let flow = super::take_local_disk(&mut mgr, &disk, "hot", false)
            .await
            .unwrap()
            .expect("a fresh disk is laid");
        // The data half is not seeded before the boot goes on (#285): it
        // moves in the background, after the system half.
        assert!(flow.data_flow, "a fresh lay hands the data half to the successor");
        // What boot-local does before it writes the handover record.
        super::quarantine_flow_sources(&mgr, &flow).await;
        let mut bad = compare("after the lay", &before, &digests(&mgr).await);
        drop(mgr);

        // The engine that adopts the boot opens the image and the disk,
        // quarantines the sources, and moves the system half and then the
        // data half while the volumes are in use.
        let (succ, _) = super::open_slabs_resuming(&[image.clone(), flow.disk.clone()], None, true)
            .await
            .unwrap();
        super::quarantine_flow_sources(&succ, &flow).await;
        bad.extend(compare("after a fresh open", &before, &digests(&succ).await));
        let (sys_dest, data_dest) = (
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap()),
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap()),
        );
        let (sys_src, data_src): (Vec<_>, Vec<_>) = {
            let reg = succ.registry().read().await;
            (
                reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
            )
        };
        assert!(!data_src.is_empty(), "the image's data slab is a source");
        let data_left = super::extents_on(succ.gem(), &data_src).await;
        assert!(data_left > 0, "the data half is still on the image");
        let remaining = std::sync::atomic::AtomicI64::new(-1);
        super::flow_slabs(succ.gem(), succ.registry(), &sys_src, sys_dest, || succ.persist(), Some(&remaining), data_left)
            .await
            .expect("the system half moves");
        assert_eq!(
            remaining.load(std::sync::atomic::Ordering::Relaxed),
            data_left as i64,
            "between the halves, flow_over_remaining counts the data half (never 0 early)"
        );
        super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, || succ.persist(), Some(&remaining), 0)
            .await
            .expect("the data half moves");
        assert_eq!(remaining.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(super::extents_on(succ.gem(), &data_src).await, 0, "nothing left on the image's data slab");
        bad.extend(compare("after both halves moved", &before, &digests(&succ).await));
        drop(succ);

        // And the disk alone: what the node boots from next time.
        let (local, _) = super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, false)
            .await
            .unwrap();
        let alone = digests(&local).await;
        for name in ["cni-bin", "cni-bin.golden", "state", "state.golden"] {
            if let (Some(a), Some(b)) = (before.get(name), alone.get(name)) {
                if a.0 != b.0 {
                    bad.push(format!("the disk alone: volume {name} differs"));
                }
            } else {
                bad.push(format!("the disk alone: volume {name} is missing"));
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// #346: a node table whose data partition holds no slab (a zeroed disk
    /// that kept its table, a lay cut off before its data slab) is laid fresh,
    /// both halves, with no force. A data slab that is there (magic present)
    /// and does not open is still refused, the drive untouched.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_install_beside_a_hundred_drive_shelf_writes_only_the_system_drive() {
        // The owner's rule 5 (#351): "never destroy hundreds of drives". A
        // shelf of 100 drives, each with bytes of its own, and the system
        // drive: an install writes the system drive and nothing else; a
        // system drive that is not the drive chosen is not written at all.
        use sha2::Digest;
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n).display().to_string();
        let root = p("root.img");
        std::fs::write(&root, vec![0x5Au8; 8 * MIB as usize]).unwrap();
        let state = p("state.img");
        std::fs::write(&state, vec![0xA5u8; 8 * MIB as usize]).unwrap();
        let spec = format!(
            r#"
name = "install-351"
size = "1G"
[slab]
size = "rest"
[[slab.golden]]
name = "root"
file = "{root}"
[data_slab]
size = "256M"
[[data_slab.golden]]
name = "state"
file = "{state}"
"#
        );
        let image = p("image.raw");
        crate::image::ImageBuilder::new(crate::image::ImageSpec::from_toml(&spec).unwrap())
            .build(std::path::Path::new(&image))
            .await
            .unwrap();
        let shelf: Vec<String> = (0..100).map(|i| p(&format!("shelf-{i:03}.raw"))).collect();
        let digest = |path: &str| hex::encode(sha2::Sha256::digest(std::fs::read(path).unwrap()));
        let mut before = Vec::new();
        for (i, d) in shelf.iter().enumerate() {
            let mut bytes = vec![(i as u8).wrapping_mul(37) | 1; 2 * MIB as usize];
            bytes[..8].copy_from_slice(b"STORMRD1");
            std::fs::write(d, bytes).unwrap();
            before.push(digest(d));
        }
        let disk = p("system.raw");
        std::fs::File::create(&disk).unwrap().set_len(80 * 1024 * MIB).unwrap();
        let head = |path: &str| {
            let mut f = std::fs::File::open(path).unwrap();
            let mut b = vec![0u8; MIB as usize];
            std::io::Read::read_exact(&mut f, &mut b).unwrap();
            b
        };

        // Chosen as a drive with an identity this device does not have: not
        // written, the error naming why.
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&image), None, true).await.unwrap();
        let wrong = "wwn=naa.5000c500deadbeef;serial=SER-X;model=MODEL-X;size=1";
        let e = super::prove_chosen(&disk, None, (Some(wrong), None)).unwrap_err().to_string();
        assert!(e.contains("not the drive chosen") && e.contains("#351"), "{e}");
        assert!(head(&disk).iter().all(|b| *b == 0), "a drive not proved is not written");

        // The install, as boot-local runs it with the drive named.
        super::prove_chosen(&disk, None, (None, None)).unwrap();
        super::take_local_disks(&mut mgr, &disk, None, None, "hot", false, None).await.unwrap();
        drop(mgr);
        assert!(head(&disk).iter().any(|b| *b != 0), "the system drive was laid");
        for (d, b) in shelf.iter().zip(&before) {
            assert_eq!(&digest(d), b, "{d} changed: an install writes only the system drive");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_node_table_with_an_empty_data_partition_is_laid_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n).display().to_string();
        let root = p("root.img");
        std::fs::write(&root, vec![0x5Au8; 8 * MIB as usize]).unwrap();
        let state = p("state.img");
        std::fs::write(&state, vec![0xA5u8; 8 * MIB as usize]).unwrap();
        let spec = format!(
            r#"
name = "install-346"
size = "1G"
[slab]
size = "rest"
[[slab.golden]]
name = "root"
file = "{root}"
[data_slab]
size = "256M"
[[data_slab.golden]]
name = "state"
file = "{state}"
"#
        );
        let image = p("image.raw");
        crate::image::ImageBuilder::new(crate::image::ImageSpec::from_toml(&spec).unwrap())
            .build(std::path::Path::new(&image))
            .await
            .unwrap();
        let disk = p("disk.raw");
        std::fs::File::create(&disk).unwrap().set_len(80 * 1024 * MIB).unwrap();
        let open_disk = || async { crate::drive::open_path(&disk, false).await.unwrap() };
        let data_start = |dev: Arc<dyn BlockDevice>| async move {
            let (d, _) = crate::image::local::node_layout(&dev).await.unwrap().unwrap();
            let gpt = crate::pallet::gpt::Gpt::read(&dev).await.unwrap();
            gpt.entries[d].start_bytes(gpt.block_size)
        };

        // A first install lays the table and both slabs.
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&image), None, true).await.unwrap();
        super::take_local_disk(&mut mgr, &disk, "hot", false).await.unwrap().expect("laid");
        drop(mgr);
        let dev = open_disk().await;
        let at = data_start(dev.clone()).await;
        assert!(crate::image::local::slab_magic_at(&dev, at).await.unwrap(), "the data slab was laid");

        // Its data partition zeroed: the table stays, no slab in it.
        dev.write(at, &vec![0u8; MIB as usize]).await.unwrap();
        dev.flush().await.unwrap();
        assert_eq!(crate::image::local::node_data_half_present(&dev).await.unwrap(), Some(false));
        assert_eq!(super::data_slab_on(&disk).await.unwrap(), None, "an empty data partition is no identity");
        drop(dev);

        // The next install takes it fresh, both halves, with no force.
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&image), None, true).await.unwrap();
        let laid = super::take_local_disk(&mut mgr, &disk, "hot", false).await;
        let flow = laid.expect("a table with an empty data partition is laid fresh").expect("laid");
        assert!(flow.data_flow, "laid fresh: the data half is moved in");
        drop(mgr);
        let dev = open_disk().await;
        let at = data_start(dev.clone()).await;
        assert!(crate::image::local::slab_magic_at(&dev, at).await.unwrap(), "the data slab is laid again");

        // A data slab that is there and broken: magic, then a damaged header.
        let mut hdr = vec![0u8; 4096];
        dev.read(at, &mut hdr).await.unwrap();
        for b in &mut hdr[8..512] {
            *b ^= 0xFF;
        }
        dev.write(at, &hdr).await.unwrap();
        dev.flush().await.unwrap();
        drop(dev);
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&image), None, true).await.unwrap();
        let e = super::take_local_disk(&mut mgr, &disk, "hot", false).await.expect_err("a broken data slab is refused");
        assert!(e.to_string().contains("not installing over"), "{e}");
        let dev = open_disk().await;
        let mut back = vec![0u8; 4096];
        dev.read(at, &mut back).await.unwrap();
        assert_eq!(back, hdr, "the refused drive is untouched");
    }

    /// #285: the data half moves while it is written, and a boot cut short in
    /// the middle of it resumes from a fresh clone with every write kept. The
    /// writes land while their extents are still on the image (quarantined:
    /// they go to the disk), the move is cut part-way, the next boot opens the
    /// disk, fetches what it misses from the image and finishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_data_half_moves_while_written_and_a_cut_resumes_it() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n).display().to_string();
        let mut seed = 0x285u64;
        let mut noise = |len: u64| {
            let mut v = vec![0u8; len as usize];
            for c in v.chunks_mut(8) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                c.copy_from_slice(&seed.to_le_bytes()[..c.len()]);
            }
            v
        };
        let (root, state, logs) = (p("root.img"), p("state.img"), p("logs.img"));
        std::fs::write(&root, noise(16 * MIB)).unwrap();
        std::fs::write(&state, noise(32 * MIB)).unwrap();
        std::fs::write(&logs, noise(16 * MIB)).unwrap();
        let spec = format!(
            r#"
name = "install-285"
size = "1G"
[slab]
size = "rest"
[[slab.golden]]
name = "root"
file = "{root}"
[data_slab]
size = "512M"
[[data_slab.golden]]
name = "state"
file = "{state}"
[[data_slab.golden]]
name = "logs"
file = "{logs}"
"#
        );
        let image = p("image.raw");
        crate::image::ImageBuilder::new(crate::image::ImageSpec::from_toml(&spec).unwrap())
            .build(std::path::Path::new(&image))
            .await
            .unwrap();

        // The install boot lays the disk and hands both halves on.
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&image), None, true).await.unwrap();
        let disk = p("disk.raw");
        std::fs::File::create(&disk).unwrap().set_len(80 * 1024 * MIB).unwrap();
        let flow = super::take_local_disk(&mut mgr, &disk, "hot", false).await.unwrap().expect("laid");
        assert!(flow.data_flow);
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);

        // The successor: writes to the data half while it moves.
        let (succ, _) = super::open_slabs_resuming(&[image.clone(), flow.disk.clone()], None, true).await.unwrap();
        super::quarantine_flow_sources(&succ, &flow).await;
        let data_dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap());
        let data_src: Vec<_> = {
            let reg = succ.registry().read().await;
            reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect()
        };
        let total = super::extents_on(succ.gem(), &data_src).await;
        assert!(total >= 8, "enough of the data half to cut in the middle: {total}");
        let id = succ.find_volume("state").await.expect("the state volume");
        let vol = succ.get_volume(&id).unwrap();
        // Written before the move reaches them, and flushed: a consumer's
        // fsync. Every fourth MiB, so some extents are moved after being
        // written and some are written after being moved.
        for k in (0..32u64).step_by(4) {
            vol.write(k * MIB + 4096, &vec![0xA0 + k as u8; 8192]).await.unwrap();
        }
        vol.flush().await.unwrap();
        // Cut the move about half way: the persist after the Nth window
        // never comes back, and the move is dropped there. Windows of 4
        // (#331), so half way falls between two of them; the moves of a
        // window run at once as they do on a node.
        // A persist a window (#410: a window and a batch are set apart).
        std::env::set_var("STORMBLOCK_FLOW_WINDOW", "4");
        std::env::set_var("STORMBLOCK_FLOW_BATCH", "4");
        let n = (total / 2 / 4).max(1) as u64;
        let persists = std::sync::atomic::AtomicU64::new(0);
        let cut = tokio::sync::Notify::new();
        let persist = || {
            let c = persists.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let (succ, cut) = (&succ, &cut);
            async move {
                if c > n {
                    cut.notify_one();
                    std::future::pending::<()>().await
                }
                succ.persist().await
            }
        };
        tokio::select! {
            r = super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, persist, None, 0) => {
                panic!("the move was meant to be cut: {r:?}")
            }
            _ = cut.notified() => {}
        }
        let left = super::extents_on(succ.gem(), &data_src).await;
        assert!(left > 0 && left < total, "cut part-way: {left} of {total} left");
        let mut expect = vec![0u8; (32 * MIB) as usize];
        vol.read(0, &mut expect).await.unwrap();
        drop(vol);
        drop(succ);

        // The next boot: the disk, and the extents it misses from a fresh
        // clone (here, the image itself).
        std::env::set_var("STORMBLOCK_RESUME_SOURCE", &image);
        let (next, resumed) = super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, true).await.unwrap();
        std::env::remove_var("STORMBLOCK_RESUME_SOURCE");
        assert!(resumed.is_some(), "the boot resumes the flow-over");
        let id = next.find_volume("state").await.expect("the disk names the state volume");
        let vol = next.get_volume(&id).unwrap();
        let mut got = vec![0u8; (32 * MIB) as usize];
        vol.read(0, &mut got).await.unwrap();
        assert!(got == expect, "every write made while the data half moved is there after the cut");
        // And the rest moves.
        super::quarantine_flow_sources(&next, &flow).await;
        let data_src: Vec<_> = {
            let reg = next.registry().read().await;
            reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect()
        };
        super::flow_slabs(next.gem(), next.registry(), &data_src, data_dest, || next.persist(), None, 0)
            .await
            .expect("the rest of the data half moves");
        assert_eq!(super::extents_on(next.gem(), &data_src).await, 0);
        let mut after = vec![0u8; (32 * MIB) as usize];
        vol.read(0, &mut after).await.unwrap();
        assert!(after == expect, "and reads the same once it is all on the disk");
    }

    /// One writer's record (#172): what each block was last acknowledged as
    /// (a flush came back after the write), and what was written to it since
    /// without one. After a power cut a block must read as the acknowledged
    /// value, or as one written after it; never as anything older.
    #[derive(Default)]
    struct Acked {
        acked: std::collections::HashMap<u64, u64>,
        since: std::collections::HashMap<u64, Vec<u64>>,
    }

    fn tagged(block: u64, value: u64) -> Vec<u8> {
        let mut v = vec![0u8; 4096];
        for c in v.chunks_mut(16) {
            c[..8].copy_from_slice(&block.to_le_bytes());
            c[8..].copy_from_slice(&value.to_le_bytes());
        }
        v
    }

    /// A consumer of `vol`: 4 KiB writes to random blocks below `blocks`,
    /// an fsync (flush) every few, each acknowledged write recorded, until
    /// `stop`.
    async fn writer(
        vol: Arc<dyn BlockDevice>,
        blocks: u64,
        seed: u64,
        log: Arc<std::sync::Mutex<Acked>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    ) {
        let mut x = seed | 1;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut value = 0u64;
        let mut batch: Vec<(u64, u64)> = Vec::new();
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            let b = next() % blocks;
            value += 1;
            log.lock().unwrap().since.entry(b).or_default().push(value);
            if vol.write(b * 4096, &tagged(b, value)).await.is_err() {
                return;
            }
            batch.push((b, value));
            if batch.len() >= 16 {
                if vol.flush().await.is_err() {
                    return;
                }
                let mut l = log.lock().unwrap();
                for (b, v) in batch.drain(..) {
                    l.acked.insert(b, v);
                    if let Some(s) = l.since.get_mut(&b) {
                        s.retain(|w| *w > v);
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    }

    /// Every block of `vol` against what was acknowledged and the golden.
    async fn check_acked(what: &str, vol: &Arc<dyn BlockDevice>, golden: &[u8], log: &Acked) -> Vec<String> {
        let mut bad = Vec::new();
        let mut got = vec![0u8; golden.len()];
        if let Err(e) = vol.read(0, &mut got).await {
            return vec![format!("{what}: read: {e}")];
        }
        for (b, chunk) in got.chunks(4096).enumerate() {
            let b = b as u64;
            let original = &golden[(b * 4096) as usize..(b * 4096) as usize + chunk.len()];
            let since = log.since.get(&b).cloned().unwrap_or_default();
            let ok = match log.acked.get(&b) {
                Some(v) => chunk == tagged(b, *v).as_slice() || since.iter().any(|w| chunk == tagged(b, *w).as_slice()),
                None => chunk == original || since.iter().any(|w| chunk == tagged(b, *w).as_slice()),
            };
            if !ok {
                let read_as = if chunk == original {
                    "the golden's bytes".to_string()
                } else if chunk[..8] == b.to_le_bytes() {
                    format!("write {}", u64::from_le_bytes(chunk[8..16].try_into().unwrap()))
                } else if chunk.iter().all(|&c| c == 0) {
                    "zeros".to_string()
                } else {
                    "something else".to_string()
                };
                bad.push(format!(
                    "{what}: block {b} reads as {read_as}; acknowledged {:?}, since {:?}",
                    log.acked.get(&b),
                    since
                ));
            }
        }
        bad
    }

    /// Each written volume on `mgr` against its writer's record.
    async fn check_volumes(
        t: &str,
        when: &str,
        mgr: &VolumeManager,
        names: &[&str],
        goldens: &[Vec<u8>],
        logs: &[Arc<std::sync::Mutex<Acked>>],
    ) -> Vec<String> {
        let mut out = Vec::new();
        for ((name, golden), log) in names.iter().zip(goldens).zip(logs) {
            let Some(id) = mgr.find_volume(name).await else {
                out.push(format!("{t}, {when}: no volume {name}"));
                continue;
            };
            let v = mgr.get_volume(&id).unwrap();
            let snapshot = {
                let l = log.lock().unwrap();
                Acked { acked: l.acked.clone(), since: l.since.clone() }
            };
            out.extend(check_acked(&format!("{t}, {when}, {name}"), &v, golden, &snapshot).await);
        }
        out
    }

    /// #172: a power cut during the install boot's flow-over, at several
    /// points, with consumers writing a system and a data volume and every
    /// fsync logged. The disk is an emulated drive with a volatile cache
    /// (`emulated::crash`: what was not flushed is kept or lost at random).
    /// The next boot opens the disk and resumes from a fresh clone of the
    /// release; every acknowledged write must be there, and every byte nobody
    /// wrote must be the golden's — after the resume, after the flow-over
    /// finishes, and from the disk alone. The owner's acceptance on metal
    /// (BMC cut ×3) is this, on a real disk.
    ///
    /// `RELOCATE_OFF_239=1` writes owned extents in place on the claim, as
    /// before #239 (expected to fail: those writes are not on the fresh one).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_power_cut_anywhere_in_the_flow_over_keeps_every_acknowledged_write() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        if std::env::var("RELOCATE_OFF_239").is_ok() {
            crate::volume::fence::RELOCATE_OFF.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n).display().to_string();
        let mut seed = 0x172u64;
        let mut noise = |len: u64| {
            let mut v = vec![0u8; len as usize];
            for c in v.chunks_mut(8) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                c.copy_from_slice(&seed.to_le_bytes()[..c.len()]);
            }
            v
        };
        let (root, state) = (p("root.img"), p("state.img"));
        std::fs::write(&root, noise(24 * MIB)).unwrap();
        std::fs::write(&state, noise(32 * MIB)).unwrap();
        // A service golden as stormcentral builds one (#239): its clone is
        // stamped, so the clone owns its first extent on the claim, and a
        // write there is the one a resume from a fresh claim would lose if
        // it were left in place.
        let svc = mkfs_ext4().map(|mkfs| {
            let blank = p("svc.img");
            std::fs::File::create(&blank).unwrap().set_len(16 * MIB).unwrap();
            let st = std::process::Command::new(&mkfs)
                .args(["-q", "-F", "-b", "4096", "-O", "^has_journal", "-m", "0", &blank])
                .status()
                .unwrap();
            assert!(st.success(), "mkfs.ext4 failed");
            blank
        });
        let svc_spec = match &svc {
            Some(b) => format!("[[slab.golden]]\nname = \"svc\"\nfile = \"{b}\"\ntemplate = true\n"),
            None => {
                eprintln!("no mkfs.ext4: the owned-extent case (#239) is not covered");
                String::new()
            }
        };
        let names: Vec<&str> = if svc.is_some() { vec!["root", "state", "svc"] } else { vec!["root", "state"] };
        let spec = format!(
            r#"
name = "install-172"
size = "1G"
[slab]
size = "rest"
[[slab.golden]]
name = "root"
file = "{root}"
{svc_spec}[data_slab]
size = "512M"
[[data_slab.golden]]
name = "state"
file = "{state}"
"#
        );
        let image = p("image.raw");
        crate::image::ImageBuilder::new(crate::image::ImageSpec::from_toml(&spec).unwrap())
            .build(std::path::Path::new(&image))
            .await
            .unwrap();

        let mut bad: Vec<String> = Vec::new();
        // Where the power goes: early and late in the system half, and in
        // the data half (fractions of every extent the flow-over moves).
        for (trial, at) in [0.1f64, 0.6, 0.75, 0.95].into_iter().enumerate() {
            let t = format!("cut at {:.0}%", at * 100.0);
            // Each boot claims its own copy of the release.
            let claim = |n: String| {
                let c = p(&n);
                std::fs::copy(&image, &c).unwrap();
                c
            };
            let first = claim(format!("claim-{trial}-1.raw"));
            let disk = format!("emulated://cut172-{trial}-{}?size=80G&volatile=1", uuid::Uuid::new_v4().simple());

            // The install boot lays the disk and hands both halves on.
            let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&first), None, true).await.unwrap();
            let flow = super::take_local_disk(&mut mgr, &disk, "hot", false).await.unwrap().expect("laid");
            assert!(flow.data_flow);
            super::quarantine_flow_sources(&mgr, &flow).await;
            mgr.persist().await;
            drop(mgr);

            // The successor (`adopt-ublk`): the claim and the disk, records
            // first on the disk, sources quarantined; consumers writing.
            let mut succ = super::open_slabs_and_restore(&[first.clone(), flow.disk.clone()], None).await.unwrap();
            let (sys_dest, data_dest) = (
                crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap()),
                crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap()),
            );
            let local: Vec<_> = [data_dest, sys_dest].into_iter().filter(|id| succ.is_metadata_slab(id)).collect();
            succ.keep_metadata_in_first(&local);
            super::quarantine_flow_sources(&succ, &flow).await;
            let (sys_src, data_src): (Vec<_>, Vec<_>) = {
                let reg = succ.registry().read().await;
                (
                    reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                    reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
                )
            };
            let (sys_n, data_n) = (super::extents_on(succ.gem(), &sys_src).await, super::extents_on(succ.gem(), &data_src).await);
            assert!(sys_n >= 8 && data_n >= 8, "enough to cut in the middle: {sys_n} + {data_n}");
            // Each volume as the release has it: what a block nobody wrote
            // must still read as.
            let mut vols: Vec<Arc<dyn BlockDevice>> = Vec::new();
            let mut goldens: Vec<Vec<u8>> = Vec::new();
            for n in &names {
                let v = succ.get_volume(&succ.find_volume(n).await.unwrap()).unwrap();
                let mut g = vec![0u8; v.capacity_bytes().min(32 * MIB) as usize];
                v.read(0, &mut g).await.unwrap();
                vols.push(v);
                goldens.push(g);
            }
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let logs: Vec<Arc<std::sync::Mutex<Acked>>> = vols.iter().map(|_| Default::default()).collect();
            let writers: Vec<_> = vols
                .iter()
                .zip(&goldens)
                .zip(&logs)
                .enumerate()
                .map(|(i, ((v, g), l))| {
                    tokio::spawn(writer(v.clone(), g.len() as u64 / 4096, 0x9E37 + (trial * 7 + i) as u64, l.clone(), stop.clone()))
                })
                .collect();

            // The flow-over, system half then data half, until the power goes.
            // A persist per window of 2 moves made at once (#331). The cut is
            // by progress: at the first persist that finds at most the target
            // left (and at least 4, so the cut is never past the end). A move
            // of a slot a golden shares with its stamped clone drops two
            // extents at once, so a window of 2 drops at most 4: it cannot
            // jump from above the target to none. Counting windows could.
            std::env::set_var("STORMBLOCK_FLOW_WINDOW", "2");
            std::env::set_var("STORMBLOCK_FLOW_BATCH", "2");
            let target = (((sys_n + data_n) as f64 * (1.0 - at)).round() as usize).max(4);
            let cut = tokio::sync::Notify::new();
            let (sys_src, data_src) = (&sys_src, &data_src);
            let persist = || {
                let (succ, cut) = (&succ, &cut);
                async move {
                    let left = super::extents_on(succ.gem(), sys_src).await + super::extents_on(succ.gem(), data_src).await;
                    if left <= target {
                        cut.notify_one();
                        std::future::pending::<()>().await
                    }
                    succ.persist().await
                }
            };
            let flow_both = async {
                super::flow_slabs(succ.gem(), succ.registry(), sys_src, sys_dest, persist, None, data_n).await;
                super::flow_slabs(succ.gem(), succ.registry(), data_src, data_dest, persist, None, 0).await
            };
            tokio::select! {
                r = flow_both => panic!("{t}: the flow-over was meant to be cut: {r:?}"),
                _ = cut.notified() => {}
            }
            let left = super::extents_on(succ.gem(), sys_src).await + super::extents_on(succ.gem(), data_src).await;
            // The power goes: the consumers stop where they are, and the
            // disk keeps a random part of what it had not flushed.
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            for w in writers {
                w.await.unwrap();
            }
            drop(vols);
            drop(succ);
            let cached = crate::drive::emulated::crash(&disk, 0x172 + trial as u64, 0.5).expect("a volatile drive");
            let acked: usize = logs.iter().map(|l| l.lock().unwrap().acked.len()).sum();
            println!("{t}: {left} of {} extents left on the claim, {cached} cached writes cut, {acked} blocks acknowledged", sys_n + data_n);
            assert!(left > 0 && left < sys_n + data_n, "{t}: cut part-way");

            // The next boot: the disk, and a fresh claim of the same release
            // for what it misses.
            let second = claim(format!("claim-{trial}-2.raw"));
            std::env::set_var("STORMBLOCK_RESUME_SOURCE", &second);
            let opened = super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, true).await;
            std::env::remove_var("STORMBLOCK_RESUME_SOURCE");
            let (next, resumed) = match opened {
                Ok(o) => o,
                Err(e) => {
                    bad.push(format!("{t}: the next boot does not open the disk: {e}"));
                    continue;
                }
            };
            if resumed.is_none() {
                bad.push(format!("{t}: the next boot did not resume the flow-over"));
            }
            bad.extend(check_volumes(&t, "after the resume", &next, &names, &goldens, &logs).await);

            // The rest moves, and the disk alone is what the node boots next.
            let mut next = next;
            let local: Vec<_> = [data_dest, sys_dest].into_iter().filter(|id| next.is_metadata_slab(id)).collect();
            next.keep_metadata_in_first(&local);
            super::quarantine_flow_sources(&next, &flow).await;
            let (sys_src, data_src): (Vec<_>, Vec<_>) = {
                let reg = next.registry().read().await;
                (
                    reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                    reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
                )
            };
            super::flow_slabs(next.gem(), next.registry(), &sys_src, sys_dest, || next.persist(), None, 0).await;
            super::flow_slabs(next.gem(), next.registry(), &data_src, data_dest, || next.persist(), None, 0).await;
            let rest = super::extents_on(next.gem(), &sys_src).await + super::extents_on(next.gem(), &data_src).await;
            if rest != 0 {
                bad.push(format!("{t}: {rest} extents still on the claim after the resumed flow-over"));
            }
            bad.extend(check_volumes(&t, "after the flow-over finished", &next, &names, &goldens, &logs).await);
            next.persist().await;
            drop(next);
            // A clean power-off now loses nothing that was flushed.
            crate::drive::emulated::crash(&disk, 0x272 + trial as u64, 0.0);
            match super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, false).await {
                Ok((alone, _)) => bad.extend(check_volumes(&t, "the disk alone", &alone, &names, &goldens, &logs).await),
                Err(e) => bad.push(format!("{t}: the disk alone does not open: {e}")),
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// A file served with HTTP `Range` GETs, the way the appliance serves a
    /// release's `image.img`: what a stage reads N+1 from (#122).
    async fn range_server(file: String) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else { return };
                let file = file.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut b = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut b).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => req.extend_from_slice(&b[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&req).to_ascii_lowercase();
                    let size = std::fs::metadata(&file).unwrap().len();
                    let (a, z) = head
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes="))
                        .and_then(|r| r.trim().split_once('-'))
                        .map(|(a, z)| (a.parse::<u64>().unwrap(), z.parse::<u64>().unwrap().min(size - 1)))
                        .unwrap_or((0, size - 1));
                    let mut body = vec![0u8; (z - a + 1) as usize];
                    {
                        use std::os::unix::fs::FileExt;
                        std::fs::File::open(&file).unwrap().read_exact_at(&mut body, a).unwrap();
                    }
                    let h = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{z}/{size}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(h.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}/image.img")
    }

    /// The bytes of `name` on `mgr`, the whole volume.
    async fn volume_bytes(mgr: &VolumeManager, name: &str) -> Option<Vec<u8>> {
        let id = mgr.find_volume(name).await?;
        let v = mgr.get_volume(&id)?;
        let mut b = vec![0u8; v.capacity_bytes() as usize];
        v.read(0, &mut b).await.ok()?;
        Some(b)
    }

    /// Release 11.90 installed on a disk (from a claim of it, both halves
    /// flowed) and release 11.91 built beside it: `(disk, image 11.90, image
    /// 11.91, 11.90's svc, 11.91's svc, 11.91's logs)` (#122).
    async fn release_fixture(mkfs: String, dir: &tempfile::TempDir) -> (String, String, String, Vec<u8>, Vec<u8>, Vec<u8>) {
        let p = |n: &str| dir.path().join(n).display().to_string();
        let mut seed = 0x122u64;
        let mut noise = |len: u64| {
            let mut v = vec![0u8; len as usize];
            for c in v.chunks_mut(8) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                c.copy_from_slice(&seed.to_le_bytes()[..c.len()]);
            }
            v
        };
        // A root filesystem with what a release writes into it.
        let root_fs = |name: &str, policy: Option<&str>| {
            let tree = p(&format!("{name}-tree"));
            std::fs::create_dir_all(format!("{tree}/etc/stormblock")).unwrap();
            std::fs::write(format!("{tree}/etc/os-release"), format!("VERSION_ID={name}\n")).unwrap();
            if let Some(pol) = policy {
                std::fs::write(format!("{tree}/etc/stormblock/data-volumes"), pol).unwrap();
            }
            let img = p(&format!("{name}-root.img"));
            std::fs::File::create(&img).unwrap().set_len(16 * MIB).unwrap();
            let st = std::process::Command::new(&mkfs)
                .args(["-q", "-F", "-b", "4096", "-d", &tree, &img])
                .status()
                .unwrap();
            assert!(st.success(), "mkfs.ext4 -d failed");
            img
        };
        let release = |name: &str, files: Vec<(&str, Vec<u8>, bool)>, policy: Option<&str>| {
            let root = root_fs(name, policy);
            let mut sys = format!("[[slab.golden]]\nname = \"stormpump\"\nfile = \"{root}\"\n");
            let mut data = String::new();
            for (vol, bytes, is_data) in files {
                let f = p(&format!("{name}-{vol}.img"));
                std::fs::write(&f, bytes).unwrap();
                let mut entry = format!("[[{}.golden]]\nname = \"{vol}\"\nfile = \"{f}\"\n", if is_data { "data_slab" } else { "slab" });
                // #670: N+1 says whose each clone is; N (as forge1's
                // releases before it) says nothing.
                if name == "11.91" {
                    entry += &format!("owner = {{ kind = \"Service\", namespace = \"kube-system\", name = \"{vol}\" }}\n");
                }
                if is_data { data += &entry } else { sys += &entry }
            }
            let spec = format!("name = \"rel-{name}\"\nsize = \"1G\"\n[slab]\nsize = \"rest\"\n{sys}[data_slab]\nsize = \"512M\"\n{data}");
            let img = p(&format!("{name}.raw"));
            (spec, img)
        };
        let build = |spec: String, img: String| async move {
            crate::image::ImageBuilder::new(crate::image::ImageSpec::from_toml(&spec).unwrap())
                .build(std::path::Path::new(&img))
                .await
                .unwrap();
            img
        };
        let n_svc = noise(8 * MIB);
        let (spec, img) = release("11.90", vec![("svc", n_svc.clone(), false), ("state", noise(8 * MIB), true), ("logs", noise(4 * MIB), true)], None);
        let image_n = build(spec, img).await;
        let n1_svc = noise(8 * MIB);
        let n1_logs = noise(4 * MIB);
        let (spec, img) = release(
            "11.91",
            vec![("svc", n1_svc.clone(), false), ("state", noise(8 * MIB), true), ("logs", n1_logs.clone(), true), ("kubelet-data", noise(4 * MIB), true)],
            Some("# what 11.91 does to the node's data\nlogs replace\n"),
        );
        let image_n1 = build(spec, img).await;

        // Install N from a claim of it (a copy: the published image is never
        // written), lay the disk, flow both halves, and run from the disk.
        let claim = p("claim-11.90.raw");
        std::fs::copy(&image_n, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        let disk = p("disk.raw");
        std::fs::File::create(&disk).unwrap().set_len(80 * 1024 * MIB).unwrap();
        let flow = super::take_local_disk(&mut mgr, &disk, "hot", false).await.unwrap().expect("laid");
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);
        let (succ, _) = super::open_slabs_resuming(&[claim.clone(), flow.disk.clone()], None, true).await.unwrap();
        let (sys_dest, data_dest) = (
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap()),
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap()),
        );
        let (sys_src, data_src): (Vec<_>, Vec<_>) = {
            let reg = succ.registry().read().await;
            (
                reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
            )
        };
        super::flow_slabs(succ.gem(), succ.registry(), &sys_src, sys_dest, || succ.persist(), None, 0).await;
        super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, || succ.persist(), None, 0).await;
        succ.persist().await;
        drop(succ);
        (disk, image_n, image_n1, n_svc, n1_svc, n1_logs)
    }

    /// #311 (owner, 2026-10-06: "an install never wipes data; only the system
    /// half of the system drive"): release N installed and running, the node
    /// writing its data (`state`, which N+1 leaves to keep; `logs`, which N+1
    /// marks replace) and holding a volume no release names (a PVC); a second
    /// drive with known bytes beside it. Release N+1 installed over the disk
    /// from a claim of it, as a boot does: every byte of the node's data is
    /// there after the install, after the flow-over and from the disk alone,
    /// under the same ids; N+1 is held; the second drive is untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_install_over_a_node_keeps_every_byte_of_its_data_half() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::slab::SlabRole;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, _image_n, image_n1, _n_svc, n1_svc, n1_logs) = release_fixture(mkfs, &dir).await;

        // The node runs from its disk: its data, and a PVC.
        let (mut node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        for (vol, mark) in [("state", 0x51u8), ("logs", 0x52)] {
            let v = node.get_volume(&node.find_volume(vol).await.unwrap()).unwrap();
            v.write(4096, &[mark; 8192]).await.unwrap();
            v.flush().await.unwrap();
        }
        // #689: the node grew `state` past the release's blank (forge1's
        // registry-data, 4 -> 128 GiB through spec.sizeBytes, #655) and wrote
        // past the blank's end. A kept volume is kept by its id whatever its
        // size against the release's: the size is the node's.
        let grown = {
            let id = node.find_volume("state").await.unwrap();
            let blank = node.get_volume(&id).unwrap().capacity_bytes();
            node.resize_volume(id, blank * 4).await.unwrap();
            let v = node.get_volume(&id).unwrap();
            v.write(blank * 4 - 8192, &[0x5F; 8192]).await.unwrap();
            v.flush().await.unwrap();
            blank * 4
        };
        let pvc = node
            .create_volume_with("pvc-default-db", 16 * MIB, crate::volume::CreateOptions::default().in_role(SlabRole::Data))
            .await
            .unwrap();
        let pvc_bytes: Vec<u8> = (0..16 * MIB as usize).map(|i| (i % 241) as u8 ^ 0x5A).collect();
        {
            let v = node.get_volume(&pvc).unwrap();
            v.write(0, &pvc_bytes).await.unwrap();
            v.flush().await.unwrap();
        }
        node.persist().await;
        let state_id = node.find_volume("state").await.unwrap();
        let logs_id = node.find_volume("logs").await.unwrap();
        let state_before = volume_bytes(&node, "state").await.unwrap();
        let logs_before = volume_bytes(&node, "logs").await.unwrap();
        drop(node);

        // A second drive, which no install may touch.
        let extra = dir.path().join("extra.raw");
        let extra_bytes: Vec<u8> = (0..8 * MIB as usize).map(|i| (i % 253) as u8).collect();
        std::fs::write(&extra, &extra_bytes).unwrap();

        // Install N+1 over the disk, as `boot-local` does: from a claim of
        // it, no force.
        let claim = dir.path().join("claim-11.91.raw").display().to_string();
        std::fs::copy(&image_n1, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        // #690: the release declares `state` grows; the node's kept volume,
        // made before, takes it.
        let policy = crate::volume::metadata::GrowPolicy { max: grown * 2, step: 1 << 30 };
        let rel_state = mgr.find_volume("state").await.unwrap();
        mgr.set_grow_policy(rel_state, Some(policy)).unwrap();
        let (flow, report) = super::take_local_disk_for(&mut mgr, &disk, "hot", false, Some("stormpump")).await.unwrap();
        let flow = flow.expect("the system half laid again");
        let report = report.expect("the data half kept");
        assert!(flow.data_flow, "the release's own data volumes move in");
        assert_eq!((report.previous.as_str(), report.version.as_str()), ("11.90", "11.91"));
        assert_eq!(report.kept, vec!["state".to_string()], "{report:?}");
        assert!(report.aside.contains(&("logs".into(), "logs@11.90".into())), "{report:?}");
        assert!(report.migrations.is_empty());

        struct Expect {
            state_id: crate::volume::VolumeId,
            state_grown: u64,
            policy: crate::volume::metadata::GrowPolicy,
            logs_id: crate::volume::VolumeId,
            pvc: crate::volume::VolumeId,
            state_before: Vec<u8>,
            logs_before: Vec<u8>,
            pvc_bytes: Vec<u8>,
            n1_svc: Vec<u8>,
            n1_logs: Vec<u8>,
        }
        async fn check(m: &VolumeManager, when: &str, e: &Expect) {
            assert_eq!(m.find_volume("state").await, Some(e.state_id), "{when}: the node's state, by its id");
            let grown = m.get_volume(&e.state_id).unwrap().capacity_bytes();
            assert_eq!(grown, e.state_grown, "{when}: the grown state keeps its size (#689)");
            assert_eq!(m.grow_policy(&e.state_id), Some(e.policy), "{when}: the release's grow policy on the kept state (#690)");
            // #670: the kept state, unowned on the node, is claimed as N+1 says.
            let o = m.owner(&e.state_id).unwrap_or_else(|| panic!("{when}: the kept state has no owner"));
            assert_eq!((o.kind.as_str(), o.namespace.as_str(), o.name.as_str()), ("Service", "kube-system", "state"), "{when}");
            assert_eq!(volume_bytes(m, "state").await.unwrap(), e.state_before, "{when}: state");
            assert_eq!(m.find_volume("logs@11.90").await, Some(e.logs_id), "{when}: the node's logs, aside");
            // A rollback copy, marked so (#565), and the mark kept on disk.
            let mark = m.rollback(&e.logs_id).unwrap_or_else(|| panic!("{when}: logs@11.90 is marked a rollback copy"));
            assert_eq!((mark.of.as_str(), mark.from.as_str(), mark.generation), ("logs", "11.90", 1), "{when}");
            assert!(mark.set_aside_at > 0, "{when}");
            assert_eq!(volume_bytes(m, "logs@11.90").await.unwrap(), e.logs_before, "{when}: the node's logs");
            assert_eq!(volume_bytes(m, "logs").await.unwrap()[..e.n1_logs.len()], e.n1_logs[..], "{when}: logs, N+1's");
            assert_eq!(m.find_volume("pvc-default-db").await, Some(e.pvc), "{when}: the PVC, by its id");
            assert_eq!(volume_bytes(m, "pvc-default-db").await.unwrap(), e.pvc_bytes, "{when}: the PVC");
            assert!(m.find_volume("kubelet-data").await.is_some(), "{when}: the volume N+1 adds");
            assert_eq!(volume_bytes(m, "svc").await.unwrap()[..e.n1_svc.len()], e.n1_svc[..], "{when}: svc, N+1's");
            // One volume to a name.
            let mut names: Vec<String> = m.list_volumes().await.into_iter().map(|(_, n, _, _)| n).collect();
            let all = names.len();
            names.sort();
            names.dedup();
            assert_eq!(names.len(), all, "{when}: a name answered by two volumes: {names:?}");
        }
        let e = Expect { state_id, state_grown: grown, policy, logs_id, pvc, state_before, logs_before, pvc_bytes, n1_svc, n1_logs };
        check(&mgr, "after the install", &e).await;
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);

        // The successor: the flow-over, both halves.
        let (succ, _) = super::open_slabs_resuming(&[claim.clone(), flow.disk.clone()], None, true).await.unwrap();
        let (sys_dest, data_dest) = (
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap()),
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap()),
        );
        let (sys_src, data_src): (Vec<_>, Vec<_>) = {
            let reg = succ.registry().read().await;
            (
                reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
            )
        };
        check(&succ, "after the handover", &e).await;
        super::flow_slabs(succ.gem(), succ.registry(), &sys_src, sys_dest, || succ.persist(), None, 0).await;
        super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, || succ.persist(), None, 0).await;
        succ.persist().await;
        check(&succ, "after the flow-over", &e).await;
        drop(succ);

        // The disk alone, as the next boot opens it.
        let (alone, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        check(&alone, "from the disk alone", &e).await;
        drop(alone);
        let l = super::open_storage(&disk).await.unwrap();
        let i = super::open_storage(&image_n1).await.unwrap();
        let h = crate::image::local::release_held(&l, &i).await;
        assert!(matches!(h, crate::image::local::ReleaseHeld::Held { .. }), "N+1 held: {h:?}");
        assert_eq!(std::fs::read(&extra).unwrap(), extra_bytes, "the second drive");
    }

    /// #756 (server7, 14.09-flowsdn): the node's system half holds records
    /// that do not read (`metadata page 5 is named twice`), its data half
    /// records that do. The install no longer refuses the drive: it lays the
    /// system half again, as every install does, says so, and keeps every
    /// byte of the data half under its id. A data half that does not read
    /// still refuses (the rule of #311 is about the data).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_install_relays_a_system_half_whose_records_do_not_read() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::slab::SlabRole;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, _image_n, image_n1, _n_svc, n1_svc, _n1_logs) = release_fixture(mkfs, &dir).await;

        let (mut node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        let pvc = node
            .create_volume_with("pvc-default-db", 16 * MIB, crate::volume::CreateOptions::default().in_role(SlabRole::Data))
            .await
            .unwrap();
        let pvc_bytes: Vec<u8> = (0..16 * MIB as usize).map(|i| (i % 239) as u8 ^ 0x3C).collect();
        {
            let v = node.get_volume(&pvc).unwrap();
            v.write(0, &pvc_bytes).await.unwrap();
            v.flush().await.unwrap();
        }
        node.persist().await;
        drop(node);

        // The system half's tree names a page twice, as server7's did.
        let dev = super::open_storage(&disk).await.unwrap();
        {
            let (_, _, system) = crate::image::install::halves_split(&dev, None).await.unwrap();
            let system = system.expect("the node's system slab opens");
            let (mdev, off, size) = system.metadata_region().expect("a v2 metadata region");
            let page = crate::volume::metav2::name_a_page_twice(mdev, off, size).await.unwrap();
            let e = crate::volume::metav2::read_slab(&system).await.expect_err("the damaged records refuse");
            assert!(e.to_string().contains(&format!("metadata page {page} is named twice")), "{e}");
        }
        let release: std::collections::HashSet<String> = ["svc", "logs", "state"].iter().map(|s| s.to_string()).collect();
        let plan = crate::image::install::plan(&dev, &release).await.expect("a readable data half is planned (#756)");
        let why = plan.system_unreadable.clone().expect("the plan says the system half's records do not read");
        assert!(why.contains("is named twice"), "{why}");
        assert!(plan.dropped.is_empty(), "nothing of unreadable records is dropped by name: {:?}", plan.dropped);
        assert!(plan.volumes.iter().any(|(id, _, _)| *id == pvc), "the PVC is the data half's: {:?}", plan.volumes);
        let line = plan.system_relaid_line("/dev/sda").unwrap();
        assert!(line.contains("system half re-laid: records unreadable (") && line.contains("named twice"), "{line}");
        drop(dev);

        // The install, as boot-local runs it.
        let claim = dir.path().join("claim-11.91.raw").display().to_string();
        std::fs::copy(&image_n1, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        let (flow, report) = super::take_local_disk_for(&mut mgr, &disk, "hot", false, Some("stormpump"))
            .await
            .expect("an install over unreadable system-half records lays the system half again (#756)");
        let flow = flow.expect("the system half laid again");
        report.expect("the data half kept");
        assert_eq!(mgr.find_volume("pvc-default-db").await, Some(pvc), "the PVC, by its id");
        assert_eq!(volume_bytes(&mgr, "pvc-default-db").await.unwrap(), pvc_bytes, "the PVC's bytes");
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);

        // The laid system half reads again, and after the flow-over the disk
        // alone holds the release and the node's data.
        let (succ, _) = super::open_slabs_resuming(&[claim.clone(), flow.disk.clone()], None, true).await.unwrap();
        let (sys_dest, data_dest) = (
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap()),
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap()),
        );
        let (sys_src, data_src): (Vec<_>, Vec<_>) = {
            let reg = succ.registry().read().await;
            (
                reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
            )
        };
        super::flow_slabs(succ.gem(), succ.registry(), &sys_src, sys_dest, || succ.persist(), None, 0).await;
        super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, || succ.persist(), None, 0).await;
        succ.persist().await;
        drop(succ);
        let (alone, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        assert_eq!(volume_bytes(&alone, "pvc-default-db").await.unwrap(), pvc_bytes, "from the disk alone: the PVC");
        assert_eq!(volume_bytes(&alone, "svc").await.unwrap()[..n1_svc.len()], n1_svc[..], "from the disk alone: svc, N+1's");
        let dev = super::open_storage(&disk).await.unwrap();
        let (_, _, system) = crate::image::install::halves_split(&dev, None).await.unwrap();
        crate::volume::metav2::read_slab(&system.unwrap()).await.expect("the system half laid again reads");
    }

    /// #775 (forge1, 2026-12-03): the data half's records do not read
    /// (`metadata page 4 is named twice`). boot-local says so by name, in the
    /// words /init's root fallback stops on, never as a plain metadata error
    /// it falls back over. And `slab salvage` reads both superblocks past the
    /// fault, read-only, and copies the kept volume off byte for byte.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_data_half_whose_records_do_not_read_is_named_and_salvaged() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::slab::SlabRole;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, _image_n, _image_n1, _n_svc, _n1_svc, _n1_logs) = release_fixture(mkfs, &dir).await;

        let (mut node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        let kept = node
            .create_volume_with("stormcert-data", 16 * MIB, crate::volume::CreateOptions::default().in_role(SlabRole::Data))
            .await
            .unwrap();
        let bytes: Vec<u8> = (0..16 * MIB as usize).map(|i| (i % 251) as u8 ^ 0x5A).collect();
        {
            let v = node.get_volume(&kept).unwrap();
            v.write(0, &bytes).await.unwrap();
            v.flush().await.unwrap();
        }
        node.persist().await;
        drop(node);

        let dev = super::open_storage(&disk).await.unwrap();
        let data_id = {
            let (data, _, _) = crate::image::install::halves_split(&dev, None).await.unwrap();
            let (mdev, off, size) = data.metadata_region().expect("a v2 metadata region");
            crate::volume::metav2::name_a_page_twice(mdev, off, size).await.unwrap();
            data.slab_id()
        };
        drop(dev);

        let e = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false)
            .await
            .err()
            .expect("a data half whose records do not read does not open");
        let e = format!("{e:#}");
        assert!(e.contains(super::DATA_HALF_UNREADABLE), "said in /init's words: {e}");
        assert!(e.contains(&data_id.to_string()) && e.contains("is named twice"), "the slab and the fault: {e}");

        // Read past the fault: the newest superblock's tree is refused, its
        // entries still name the volume; the older one's tree reads, and the
        // copy takes it by default, its bytes whole.
        let dev = super::open_storage(&disk).await.unwrap();
        let (data, _, _) = crate::image::install::halves_split(&dev, None).await.unwrap();
        let read = crate::volume::metav2::salvage_slab(&data).await.unwrap();
        let newest = read.iter().find(|r| r.newest).expect("a newest superblock");
        assert!(newest.strict.as_ref().is_err_and(|e| e.contains("is named twice")), "the engine's verdict");
        assert!(newest.notes.iter().any(|n| n.contains("named twice")), "said: {:?}", newest.notes);
        let doc = newest.doc.as_ref().expect("a document past the fault");
        assert!(doc.volumes.iter().any(|v| v.id == kept), "the kept volume is named");
        let older = read.iter().find(|r| !r.newest).expect("the older superblock");
        assert!(older.strict.is_ok(), "the older superblock's tree reads: {:?}", older.strict);
        drop(data);
        drop(dev);

        let out = dir.path().join("stormcert-data.img");
        super::slab_salvage(&disk, None, Some("stormcert-data"), Some(out.to_str().unwrap())).await.unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), bytes, "the volume's bytes, from the damaged records");
        let again = super::slab_salvage(&disk, None, Some("stormcert-data"), Some(out.to_str().unwrap())).await;
        assert!(again.is_err(), "never over a file that is there");
        // Nothing was written: the records refuse as before.
        let e = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.err().expect("still refused");
        assert!(format!("{e:#}").contains(super::DATA_HALF_UNREADABLE));
    }

    /// #244: a disk that holds the release by id but whose root will not
    /// come up. Taken again with the same release, the shortcut leaves it as
    /// it is ("already holds all"), and the next boot fails the same way.
    /// With `STORMBLOCK_RELAY_SYSTEM_HALF=1` — what `/init` exports when it
    /// falls back from a root that did not mount — the system half is laid
    /// again from the image: the root reads the image's bytes from the disk
    /// alone, and the node's data keeps every byte under its id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_held_disk_whose_root_fails_is_laid_again_keeping_its_data() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, image_n, ..) = release_fixture(mkfs, &dir).await;

        // The node's data, and a root broken under its own id.
        let (mut node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        let state = node.find_volume("state").await.unwrap();
        {
            let v = node.get_volume(&state).unwrap();
            v.write(4096, &[0x51; 8192]).await.unwrap();
            v.flush().await.unwrap();
        }
        let root = node.find_volume("stormpump").await.unwrap();
        node.unseal_volume(root).await.unwrap();
        {
            let v = node.get_volume(&root).unwrap();
            v.write(0, &[0u8; 65536]).await.unwrap();
            v.flush().await.unwrap();
        }
        node.seal_volume(root, None).await.unwrap();
        node.persist().await;
        let state_before = volume_bytes(&node, "state").await.unwrap();
        drop(node);

        let claim = |n: &str| {
            let c = dir.path().join(n).display().to_string();
            std::fs::copy(&image_n, &c).unwrap();
            c
        };
        // The disk holds the release by id (what sent the boot to it).
        {
            let l = super::open_storage(&disk).await.unwrap();
            let i = super::open_storage(&image_n).await.unwrap();
            let h = crate::image::local::release_held(&l, &i).await;
            assert!(matches!(h, crate::image::local::ReleaseHeld::Held { .. }), "held by id: {h:?}");
        }
        let image_root = {
            let c = claim("claim-read.raw");
            let (m, _) = super::open_slabs_resuming(&[c], None, true).await.unwrap();
            volume_bytes(&m, "stormpump").await.unwrap()
        };
        assert_ne!(image_root[..65536], [0u8; 65536][..]);

        // The fallback: laid again from the image.
        let c2 = claim("claim-again-2.raw");
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&c2), None, true).await.unwrap();
        std::env::set_var("STORMBLOCK_RELAY_SYSTEM_HALF", "1");
        let r = super::take_local_disk_for(&mut mgr, &disk, "hot", false, Some("stormpump")).await;
        std::env::remove_var("STORMBLOCK_RELAY_SYSTEM_HALF");
        let (flow, report) = r.unwrap();
        let flow = flow.expect("the system half laid again");
        assert!(report.is_some(), "the data half kept, as in any install (#311)");
        assert_eq!(volume_bytes(&mgr, "state").await.unwrap(), state_before, "the node's state");
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);

        let (succ, _) = super::open_slabs_resuming(&[c2.clone(), flow.disk.clone()], None, true).await.unwrap();
        let (sys_dest, data_dest) = (
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap()),
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap()),
        );
        let (sys_src, data_src): (Vec<_>, Vec<_>) = {
            let reg = succ.registry().read().await;
            (
                reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
            )
        };
        super::flow_slabs(succ.gem(), succ.registry(), &sys_src, sys_dest, || succ.persist(), None, 0).await;
        super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, || succ.persist(), None, 0).await;
        succ.persist().await;
        drop(succ);

        let (alone, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        assert_eq!(volume_bytes(&alone, "stormpump").await.unwrap(), image_root, "the root, the image's again");
        assert_eq!(alone.find_volume("state").await, Some(state), "the node's state, by its id");
        assert_eq!(volume_bytes(&alone, "state").await.unwrap(), state_before, "the node's state, every byte");
    }

    /// #349 (owner, 2026-10-08: "old system volumes are disposable;
    /// partner/user apps/data are not"): what the node made in the system half
    /// — a VM disk created with no role, a registry golden (sealed), media
    /// recorded before origins were (unmarked) — is carried into the data
    /// half by the install, byte for byte, the golden still sealed; an old
    /// release's volume the new release does not name is dropped. Then from
    /// the disk alone, after the flow-over: the carried volumes are there, in
    /// the data half.
    /// #369: the Dell (11.99 over 11.98) stayed diskless. The data half's
    /// records held the old release's cilium, coredns and the rest, with
    /// extents in the system half, and the install refused them as data it
    /// would lose. A release volume is system class: the install goes on and
    /// drops its data-half record (it comes back with the release). A volume
    /// the node made in the same place is carried into the data half and
    /// kept (#349's carry), every byte.
    /// #369 reopened (12.02): the Dell's records predate origins, so they
    /// read unmarked. An unmarked one the release being installed names (or
    /// its `.golden`) is the release's, and dropped the same way.
    /// #172 (pvetest2, 12.06 over 12.03): a keep-data install over a data
    /// half with no room for what the release brings in was laid anyway; the
    /// flow-over stopped on a full slab, and after the power cycle every new
    /// write failed (fastetcd read-only). Refused now, before anything is
    /// written, naming the shortfall; the node's data is as it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_install_with_no_room_for_the_release_s_data_is_refused_and_writes_nothing() {
        use crate::drive::slab::SlabRole;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, _image_n, image_n1, ..) = release_fixture(mkfs, &dir).await;
        // The node fills its data half, leaving almost nothing free.
        let (mut node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        let (free, slot) = {
            let reg = node.registry().read().await;
            let s = reg.iter().find(|(_, s)| s.is_data()).map(|(_, s)| s).unwrap();
            (s.free_slots(), s.slot_size())
        };
        let fill = (free.saturating_sub(4)) * slot;
        let id = node
            .create_volume_with("filler", fill, crate::volume::CreateOptions::default().in_role(SlabRole::Data))
            .await
            .unwrap();
        let v = node.get_volume(&id).unwrap();
        let block = vec![0x5Au8; slot as usize];
        for e in 0..fill / slot {
            v.write(e * slot, &block).await.unwrap();
        }
        v.flush().await.unwrap();
        node.persist().await;
        drop(v);
        drop(node);

        let claim = dir.path().join("claim-n1.raw").display().to_string();
        std::fs::copy(&image_n1, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        let e = match super::take_local_disk_for(&mut mgr, &disk, "hot", false, Some("stormpump")).await {
            Ok(_) => panic!("an install with no room for the release's data must be refused"),
            Err(e) => e.to_string(),
        };
        assert!(e.contains("data half untouched") && e.contains("#172") && e.contains("free"), "{e}");
        drop(mgr);
        // Nothing written: the disk opens as it was, the node's data reads
        // back, and nothing of N+1 (kubelet-data is new in it) is on it.
        let (after, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        assert_eq!(after.find_volume("filler").await, Some(id));
        let mut b = vec![0u8; slot as usize];
        after.get_volume(&id).unwrap().read(0, &mut b).await.unwrap();
        assert_eq!(b, block, "the node's data, as it was");
        assert!(after.find_volume("kubelet-data").await.is_none(), "nothing of the release laid");
    }

    #[tokio::test]
    async fn a_release_volume_with_extents_outside_the_data_half_does_not_stop_an_install() {
        use crate::drive::slab::SlabRole;
        use crate::volume::metadata::Origin;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        for (name, origin, dropped) in [
            ("cilium-old", Origin::Release, true),
            ("svc.golden", Origin::Unmarked, true),
            ("vm-disk-stray", Origin::Node, false),
            ("media-stray", Origin::Unmarked, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (disk, _image_n, image_n1, ..) = release_fixture(mkfs.clone(), &dir).await;
            let (mut node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
            let id = node
                .create_volume_with(name, 8 * MIB, crate::volume::CreateOptions::default().in_role(SlabRole::System))
                .await
                .unwrap();
            let v = node.get_volume(&id).unwrap();
            v.write(0, &vec![0x69u8; 8 * MIB as usize]).await.unwrap();
            v.flush().await.unwrap();
            node.set_origin(id, origin);
            // One extent of it in the data half, the rest in the system half:
            // what the Dell's data half recorded.
            let data_slab = {
                let reg = node.registry().read().await;
                let found = reg.iter().find(|(_, s)| s.is_data()).map(|(id, _)| *id).unwrap();
                found
            };
            {
                let mut gem = node.gem().write().await;
                let mut reg = node.registry().write().await;
                crate::placement::PlacementEngine::new()
                    .migrate_extent(&mut gem, &mut reg, id, 0, Some(data_slab))
                    .await
                    .unwrap();
            }
            // #500 (server1, 12.52): an old release's volume whose record
            // also names an earlier release's appliance slab, never attached
            // again. Extent 1 on a slab of its own, left out at the install.
            if dropped {
                let path = dir.path().join("old-appliance.slab").display().to_string();
                let dev = Arc::new(crate::drive::filedev::FileDevice::open_with_capacity(&path, 64 * MIB).await.unwrap())
                    as Arc<dyn BlockDevice>;
                let extra = crate::drive::slab::Slab::format(dev, node.slot_size(), crate::placement::topology::StorageTier::Hot)
                    .await
                    .unwrap();
                let extra_id = extra.slab_id();
                node.registry().write().await.add(extra);
                let mut gem = node.gem().write().await;
                let mut reg = node.registry().write().await;
                crate::placement::PlacementEngine::new()
                    .migrate_extent(&mut gem, &mut reg, id, 1, Some(extra_id))
                    .await
                    .unwrap();
            }
            node.persist().await;
            drop(node);

            let claim = dir.path().join("claim-n1.raw").display().to_string();
            std::fs::copy(&image_n1, &claim).unwrap();
            let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
            // The WARNs of the install (what reaches the console, #243).
            #[derive(Clone, Default)]
            struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
            impl std::io::Write for Buf {
                fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(b);
                    Ok(b.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let warns = Buf::default();
            let w = warns.clone();
            let sub = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .with_writer(move || w.clone())
                .finish();
            let guard = tracing::subscriber::set_default(sub);
            let r = super::take_local_disk_for(&mut mgr, &disk, "hot", false, Some("stormpump")).await;
            drop(guard);
            let (flow, report) = r.unwrap_or_else(|e| panic!("{name}: the install refused: {e}"));
            assert!(flow.is_some(), "{name}: laid");
            let report = report.expect("an install report");
            let warns = String::from_utf8(warns.0.lock().unwrap().clone()).unwrap();
            assert!(!warns.contains("not attached"), "{name}: a stray's drop is no WARN (#500): {warns}");
            if dropped {
                assert_eq!(report.release_dropped, vec![name.to_string()], "{report:?}");
                // The release may bring a volume of that name back (its
                // own `svc.golden`); the node's is gone.
                assert!(mgr.get_volume(&id).is_none(), "{name}: the node's record dropped, it comes back with the release");
                // What it dropped on the slab not attached was its own: no
                // volume the node keeps lost a mapping (#500).
                assert!(mgr.lost_mappings().is_empty(), "{name}: {:?}", mgr.lost_mappings());
            } else {
                assert!(report.release_dropped.is_empty(), "{report:?}");
                assert!(report.carried.contains(&name.to_string()), "{name}: carried: {report:?}");
                assert_eq!(
                    volume_bytes(&mgr, name).await.as_deref(),
                    Some(&vec![0x69u8; 8 * MIB as usize][..]),
                    "{name}: kept, every byte"
                );
                let id = mgr.find_volume(name).await.unwrap();
                let _pin = crate::volume::gem::pin_resident(mgr.gem()).await.unwrap();
                let reg = mgr.registry().read().await;
                let gem = mgr.gem().read().await;
                let m = gem.get_volume_map(&id).expect("its map");
                for (_, loc) in m.extents.iter() {
                    for l in loc.legs() {
                        assert!(reg.get(&l.slab_id).is_some_and(|s| s.is_data()), "{name}: in the data half");
                    }
                }
            }
        }
    }

    /// #451 (server2, 12.27 over 12.14): an install whose flow-over was cut
    /// short (an evening power-off two minutes in) leaves the data half
    /// recording the release's data goldens with extents still on that
    /// boot's forge clone. The next release carries the same golden under
    /// the same id (an unchanged blank: forge composes it in by id) on a
    /// clone whose slab ids are its own, so the old clone's slab is never
    /// attached again. The install must lay the golden from the release:
    /// every byte the release's, with no extent dropped, after the install,
    /// after the handover and the flow-over, and from the disk alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_data_half_cut_short_mid_flow_over_gets_its_goldens_from_the_release() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::slab::SlabRole;
        use crate::volume::metadata::Origin;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, image_n, image_n1, ..) = release_fixture(mkfs, &dir).await;

        // N+1's golden: its id and its bytes.
        let peek = dir.path().join("peek-n1.raw").display().to_string();
        std::fs::copy(&image_n1, &peek).unwrap();
        let (golden_id, golden_bytes) = {
            let (m, _) = super::open_slabs_resuming(std::slice::from_ref(&peek), None, true).await.unwrap();
            let id = m.find_volume("kubelet-data.golden").await.expect("N+1 carries the golden");
            (id, volume_bytes(&m, "kubelet-data.golden").await.unwrap())
        };
        std::fs::remove_file(&peek).unwrap();

        // The node's data half as a cut flow-over leaves it: the golden under
        // that id, half its extents on the disk and half still on the boot's
        // clone (a copy of N's image, attached as that boot had it).
        let old_clone = dir.path().join("clone-n-cut.raw").display().to_string();
        std::fs::copy(&image_n, &old_clone).unwrap();
        let slot: u64;
        {
            let (mut node, _) = super::open_slabs_resuming(&[disk.clone(), old_clone.clone()], None, false).await.unwrap();
            let opts = crate::volume::CreateOptions { id: Some(golden_id), ..Default::default() }.in_role(SlabRole::Data);
            let id = node.create_volume_with("kubelet-data.golden", golden_bytes.len() as u64, opts).await.unwrap();
            let v = node.get_volume(&id).unwrap();
            v.write(0, &vec![0x5Cu8; golden_bytes.len()]).await.unwrap();
            v.flush().await.unwrap();
            let (local_data, clone_data) = {
                let reg = node.registry().read().await;
                let datas: Vec<_> = reg.iter().filter(|(_, s)| s.is_data()).map(|(id, s)| (*id, s.device().id().path.clone())).collect();
                let local = datas.iter().find(|(_, p)| p.starts_with(&disk)).map(|(id, _)| *id).expect("the disk's data slab");
                let clone = datas.iter().find(|(_, p)| p.starts_with(&old_clone)).map(|(id, _)| *id).expect("the clone's data slab");
                (local, clone)
            };
            let extents = golden_bytes.len() as u64 / node.slot_size();
            for e in 0..extents {
                let to = if e % 2 == 0 { local_data } else { clone_data };
                let mut gem = node.gem().write().await;
                let mut reg = node.registry().write().await;
                let _ = crate::placement::PlacementEngine::new().migrate_extent(&mut gem, &mut reg, id, e, Some(to)).await;
            }
            node.seal_volume(id, None).await.unwrap();
            node.set_origin(id, Origin::Release);
            // A PVC the node cloned from it, wholly on the disk: it shares
            // the golden's local slots (the even extents) and wrote its own
            // over the rest, moved onto the disk as well.
            let pvc = node.create_snapshot(id, "pvc-from-golden").await.unwrap();
            let pv = node.get_volume(&pvc).unwrap();
            let es = node.slot_size();
            slot = es;
            for e in (1..extents).step_by(2) {
                pv.write(e * es, &vec![0xA7u8; es as usize]).await.unwrap();
            }
            pv.flush().await.unwrap();
            for e in (1..extents).step_by(2) {
                let mut gem = node.gem().write().await;
                let mut reg = node.registry().write().await;
                let _ = crate::placement::PlacementEngine::new().migrate_extent(&mut gem, &mut reg, pvc, e, Some(local_data)).await;
            }
            node.persist().await;
        }
        std::fs::remove_file(&old_clone).unwrap();
        // What the PVC holds: the golden's bytes where it shares them, its own
        // elsewhere.
        let pvc_bytes: Vec<u8> = {
            let es = slot;
            (0..golden_bytes.len()).map(|i| if (i as u64 / es) % 2 == 1 { 0xA7 } else { 0x5C }).collect()
        };

        // N+1 installed over it from its own claim; N's clone is gone.
        let claim = dir.path().join("claim-n1-451.raw").display().to_string();
        std::fs::copy(&image_n1, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        let (flow, report) = super::take_local_disk_for(&mut mgr, &disk, "hot", false, Some("stormpump"))
            .await
            .unwrap_or_else(|e| panic!("the install refused: {e}"));
        let flow = flow.expect("laid");
        let report = report.expect("an install report");
        assert_eq!(report.relaid, vec!["kubelet-data.golden".to_string()], "{report:?}");
        assert_eq!(volume_bytes(&mgr, "kubelet-data.golden").await.unwrap(), golden_bytes, "after the install");
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);

        let (succ, _) = super::open_slabs_resuming(&[claim.clone(), flow.disk.clone()], None, true).await.unwrap();
        assert_eq!(succ.find_volume("kubelet-data.golden").await, Some(golden_id), "one golden, the release's id");
        assert_eq!(volume_bytes(&succ, "kubelet-data.golden").await.unwrap(), golden_bytes, "after the handover");
        assert_eq!(volume_bytes(&succ, "pvc-from-golden").await.unwrap(), pvc_bytes, "the node's PVC after the handover");
        let sys_dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap());
        let data_dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap());
        let (sys_src, data_src): (Vec<_>, Vec<_>) = {
            let reg = succ.registry().read().await;
            (
                reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
            )
        };
        super::flow_slabs(succ.gem(), succ.registry(), &sys_src, sys_dest, || succ.persist(), None, 0).await;
        super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, || succ.persist(), None, 0).await;
        succ.persist().await;
        assert_eq!(volume_bytes(&succ, "kubelet-data.golden").await.unwrap(), golden_bytes, "after the flow-over");
        drop(succ);
        let (alone, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        assert_eq!(volume_bytes(&alone, "kubelet-data.golden").await.unwrap(), golden_bytes, "from the disk alone");
        assert_eq!(volume_bytes(&alone, "pvc-from-golden").await.unwrap(), pvc_bytes, "the node's PVC from the disk alone");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_install_carries_the_nodes_system_half_volumes_and_drops_the_old_releases() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::slab::SlabRole;
        use crate::volume::metadata::Origin;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, _image_n, image_n1, ..) = release_fixture(mkfs, &dir).await;
        let (mut node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        assert_eq!(node.origin(&node.find_volume("svc").await.unwrap()), Origin::Release, "an image build lays the release's");
        let mut made = Vec::new();
        for (name, mark, seal, origin) in [
            ("vm-disk-1", 0xD1u8, false, None),
            ("img-0123456789ab-root", 0xD2, true, None),
            ("media-old", 0xD3, true, Some(Origin::Unmarked)),
            ("old-release-golden", 0xD4, true, Some(Origin::Release)),
        ] {
            let id = node
                .create_volume_with(name, 8 * MIB, crate::volume::CreateOptions::default().in_role(SlabRole::System))
                .await
                .unwrap();
            let v = node.get_volume(&id).unwrap();
            v.write(0, &vec![mark; 8 * MIB as usize]).await.unwrap();
            v.flush().await.unwrap();
            if seal {
                node.seal_volume(id, None).await.unwrap();
            }
            if let Some(o) = origin {
                node.set_origin(id, o);
            }
            made.push((name, mark, seal, id));
        }
        assert_eq!(node.origin(&made[0].3), Origin::Node, "a create is the node's");
        node.persist().await;
        drop(node);

        // Install N+1 over it, as a boot does.
        let claim = dir.path().join("claim-n1.raw").display().to_string();
        std::fs::copy(&image_n1, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        let (flow, report) = super::take_local_disk_for(&mut mgr, &disk, "hot", false, Some("stormpump"))
            .await
            .expect("the install carries the node's volumes rather than stopping");
        let flow = flow.expect("laid");
        let report = report.expect("an install report");
        let mut carried = report.carried.clone();
        carried.sort();
        assert_eq!(carried, vec!["img-0123456789ab-root", "media-old", "vm-disk-1"], "{report:?}");
        let data_slab = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap());
        for (name, mark, seal, id) in &made[..3] {
            assert_eq!(mgr.find_volume(name).await, Some(*id), "{name}: carried under its id");
            assert_eq!(volume_bytes(&mgr, name).await.unwrap(), vec![*mark; 8 * MIB as usize], "{name}: every byte");
            assert_eq!(mgr.is_sealed(id), *seal, "{name}: sealed as it was");
            let g = mgr.gem().read().await;
            let m = g.get_volume_map(id).expect("mapped");
            assert!(m.all_legs().all(|l| l.slab_id == data_slab), "{name}: in the data half");
        }
        assert_eq!(mgr.find_volume("old-release-golden").await, None, "the old release's own volume is dropped");
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);

        // The flow-over, then the disk alone.
        let (succ, _) = super::open_slabs_resuming(&[claim.clone(), flow.disk.clone()], None, true).await.unwrap();
        let (sys_dest, data_dest) = (
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap()),
            data_slab,
        );
        let (sys_src, data_src): (Vec<_>, Vec<_>) = {
            let reg = succ.registry().read().await;
            (
                reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
            )
        };
        super::flow_slabs(succ.gem(), succ.registry(), &sys_src, sys_dest, || succ.persist(), None, 0).await;
        super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, || succ.persist(), None, 0).await;
        succ.persist().await;
        drop(succ);
        let (alone, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        for (name, mark, seal, id) in &made[..3] {
            assert_eq!(alone.find_volume(name).await, Some(*id), "{name}: from the disk alone");
            assert_eq!(volume_bytes(&alone, name).await.unwrap(), vec![*mark; 8 * MIB as usize], "{name}: from the disk alone");
            assert_eq!(alone.is_sealed(id), *seal);
        }
        assert_eq!(alone.find_volume("old-release-golden").await, None);
        assert_eq!(alone.origin(&made[1].3), Origin::Node, "the origin travels with the volume");
    }

    /// #723 (stormcos#942, an X9's drive-managed SMR disk): a keep-data
    /// install carried the node's container clones out of the system half an
    /// extent at a time, a table write for every share of every slot, a
    /// minute with nothing said. The carry is a window of sources written in
    /// slot order as long runs: the node's golden and its clones, sharing
    /// slots, land as one run in the data half, every byte as it was, each
    /// moved slot's share count on the disk's own table (published with its
    /// entry, not written once a share), an all-zero slot unmapped rather
    /// than copied; then from the disk alone after the flow-over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_install_carries_a_golden_and_its_clones_as_one_run_with_their_shares() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::slab::SlabRole;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, _image_n, image_n1, ..) = release_fixture(mkfs, &dir).await;
        let (mut node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        let slot = node.slot_size();
        let extents = 8u64;
        let golden = node
            .create_volume_with("ctr-golden", extents * slot, crate::volume::CreateOptions::default().in_role(SlabRole::System))
            .await
            .unwrap();
        {
            let v = node.get_volume(&golden).unwrap();
            for e in 0..extents {
                // Extent 3 written all zeros: unmapped by the carry.
                let mark = if e == 3 { 0 } else { 0xC0 + e as u8 };
                v.write(e * slot, &vec![mark; slot as usize]).await.unwrap();
            }
            v.flush().await.unwrap();
        }
        node.seal_volume(golden, None).await.unwrap();
        let mut clones = Vec::new();
        for i in 0..3u8 {
            let name = format!("ctr-ct-{i}");
            let id = node.create_snapshot(golden, &name).await.unwrap();
            // Each clone writes one extent of its own; the rest it shares.
            let v = node.get_volume(&id).unwrap();
            v.write(i as u64 * slot, &vec![0xE0 + i; slot as usize]).await.unwrap();
            v.flush().await.unwrap();
            clones.push((name, id, i));
        }
        node.persist().await;
        let want = all_bytes(&node).await;
        drop(node);

        let claim = dir.path().join("claim-n1.raw").display().to_string();
        std::fs::copy(&image_n1, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        let (flow, report) = super::take_local_disk_for(&mut mgr, &disk, "hot", false, Some("stormpump"))
            .await
            .expect("the install carries the node's golden and clones");
        let flow = flow.expect("laid");
        let report = report.expect("an install report");
        let mut carried = report.carried.clone();
        carried.sort();
        assert_eq!(carried, vec!["ctr-ct-0", "ctr-ct-1", "ctr-ct-2", "ctr-golden"], "{report:?}");
        let data_slab = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap());
        let ids: Vec<_> = std::iter::once(golden).chain(clones.iter().map(|(_, id, _)| *id)).collect();
        // Every slot the carried maps name, and how many maps name it.
        let mut named: std::collections::BTreeMap<u64, u32> = std::collections::BTreeMap::new();
        {
            let g = mgr.gem().read().await;
            for id in &ids {
                let m = g.get_volume_map(id).expect("mapped");
                assert!(m.all_legs().all(|l| l.slab_id == data_slab), "{id:?}: in the data half");
                for l in m.all_legs() {
                    *named.entry(l.slot_idx).or_default() += 1;
                }
            }
            for id in &ids {
                assert!(g.lookup(*id, 3).is_none(), "{id:?}: the golden's all-zero extent is unmapped, not copied");
            }
        }
        for (name, bytes) in &want {
            if name.starts_with("ctr-") {
                assert_eq!(volume_bytes(&mgr, name).await.as_ref(), Some(bytes), "{name}: every byte");
            }
        }
        // The golden's own seven slots and the clones' three: the golden's
        // were copied as one run (they were in slot order in the system half).
        let golden_slots: Vec<u64> = {
            let g = mgr.gem().read().await;
            let m = g.get_volume_map(&golden).unwrap();
            let mut v: Vec<u64> = m.all_legs().map(|l| l.slot_idx).collect();
            v.sort_unstable();
            v
        };
        assert_eq!(golden_slots.len(), (extents - 1) as usize);
        assert_eq!(
            golden_slots.last().unwrap() - golden_slots[0] + 1,
            golden_slots.len() as u64,
            "the golden's slots land as one run: {golden_slots:?}"
        );
        drop(mgr);
        // The share counts as the disk's own table has them, read afresh.
        {
            let dev = Arc::new(crate::drive::filedev::FileDevice::open(&disk).await.unwrap()) as Arc<dyn BlockDevice>;
            let (data, ..) = crate::image::install::halves_split(&dev, None).await.unwrap();
            assert_eq!(data.slab_id(), data_slab);
            for (idx, maps) in &named {
                assert_eq!(data.shares(*idx).await, *maps, "slot {idx}: its share count on the disk");
            }
        }

        flow_into(&claim, &flow).await;
        let (alone, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        for (name, bytes) in &want {
            if name.starts_with("ctr-") {
                assert_eq!(volume_bytes(&alone, name).await.as_ref(), Some(bytes), "{name}: from the disk alone");
            }
        }
    }

    /// One install of `image` over `disk`, as a boot and its successor do it:
    /// claim, take the disk (the plan and the adopt), flow both halves over,
    /// persist. The install's report.
    /// The successor's flow-over, both halves, onto wherever `flow` says.
    async fn flow_into(claim: &str, flow: &crate::drive::handover::FlowOver) {
        drop(flow_into_keeping(claim, flow).await);
    }

    /// [`flow_into`], the successor's manager handed back (for a pair, #350).
    async fn flow_into_keeping(claim: &str, flow: &crate::drive::handover::FlowOver) -> VolumeManager {
        let mut paths = vec![claim.to_string(), flow.disk.clone()];
        paths.extend(flow.data_disk.clone());
        paths.extend(flow.twin.as_ref().map(|t| t.disk.clone()));
        let (succ, _) = super::open_slabs_resuming(&paths, None, true).await.unwrap();
        let sys_dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap());
        let data_dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap());
        let locals = super::flow_locals(flow);
        let (sys_src, data_src): (Vec<_>, Vec<_>) = {
            let reg = succ.registry().read().await;
            (
                reg.iter().filter(|(id, s)| !s.is_data() && !locals.contains(id)).map(|(id, _)| *id).collect(),
                super::data_flow_sources(&reg, data_dest, &locals),
            )
        };
        super::flow_slabs(succ.gem(), succ.registry(), &sys_src, sys_dest, || succ.persist(), None, 0).await;
        super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, || succ.persist(), None, 0).await;
        succ.persist().await;
        succ
    }

    /// Every volume's bytes, by name.
    async fn all_bytes(mgr: &VolumeManager) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        for (_, name, ..) in mgr.list_volumes().await {
            if let Some(b) = volume_bytes(mgr, &name).await {
                out.insert(name, b);
            }
        }
        out
    }

    /// #350 (owner's system pair, decided 1B + 2A): release N installed onto
    /// two blank drives as a pair: each laid as a whole node disk, the data
    /// slabs naming each other, every volume mirrored across the two once
    /// the flow-over is done (a leg on each drive, the goldens' legs
    /// compared). Each drive alone then reads every volume, every byte. The
    /// node writes its data; release N+1 installed over the pair keeps it
    /// (both data halves kept, both system halves laid again), and each
    /// drive alone still reads it, and N+1's goldens.
    /// #350 (stormdrive's move-system): a node installed on one drive moves
    /// its system onto another, live, through `POST /api/v1/system/move`
    /// (admin). The new drive alone then reads every volume, every byte; the
    /// old drive's slabs name the new drive's data slab (the pointer a boot
    /// from it follows) and hold nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_system_moves_to_another_drive_and_the_old_one_points_to_it() {
        let _serial = crate::testlock::flow().await; // #585: process-wide flow-over state
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, ..) = release_fixture(mkfs, &dir).await;
        let to = dir.path().join("moved-to.raw").display().to_string();
        std::fs::File::create(&to).unwrap().set_len(40 * 1024 * MIB).unwrap();
        let (node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        let want = all_bytes(&node).await;
        assert!(want.contains_key("svc") && want.contains_key("state"));
        let data_dir = dir.path().join("engine-move");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut config = crate::mgmt::config::StormBlockConfig::default();
        config.management.data_dir = Some(data_dir.display().to_string());
        config.management.admin_token = Some("admin-350".into());
        let (reg, gem) = (node.registry().clone(), node.gem().clone());
        let state = Arc::new(crate::mgmt::AppState::new(config, node, reg, gem));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/v1/system/move", l.local_addr().unwrap());
        let router = crate::mgmt::api::router(state.clone());
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let c = crate::http::Client::new();
        let body = serde_json::json!({ "to": to });
        // Admin only: serve::api::tests::a_system_move_is_the_admins (this router has no auth layer).
        let r = c.post(&base).bearer(Some("admin-350")).json(&body).send().await.unwrap();
        let code = r.status().as_u16();
        assert_eq!(code, 202, "{}", String::from_utf8_lossy(&r.bytes()));
        let started = std::time::Instant::now();
        let st = loop {
            assert!(started.elapsed() < std::time::Duration::from_secs(300), "the move did not end in 5 min");
            let r = c.get(&base).bearer(Some("admin-350")).send().await.unwrap();
            let j: serde_json::Value = r.json().await.unwrap();
            if j["state"] != "moving" {
                break j;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        assert_eq!(st["state"], "done", "{st}");
        assert_eq!(st["report"]["from"], disk.as_str());
        let to_data = st["report"]["data_slab"].as_str().unwrap().to_string();
        drop(state);

        let (alone, _) = super::open_slabs_resuming(std::slice::from_ref(&to), None, false).await.unwrap();
        assert_eq!(all_bytes(&alone).await, want, "the new drive alone reads every volume, every byte");
        drop(alone);
        let old = super::open_storage(&disk).await.unwrap();
        let slabs = crate::image::partner::slabs_on(&old).await;
        assert!(!slabs.is_empty());
        for s in &slabs {
            assert_eq!(s.moved_to().map(|m| m.0.to_string()), Some(to_data.clone()), "the old drive points to the new one");
            assert_eq!(s.allocated_slots(), 0, "and holds nothing");
        }
        // ci-pair-verify.sh boots the shipped /init from the old drive first.
        if let Ok(out) = std::env::var("STORMBLOCK_PAIR_OUT") {
            for (src, name) in [(&disk, "moved-from.raw"), (&to, "moved-to.raw")] {
                let st = std::process::Command::new("cp")
                    .args(["--sparse=always", src.as_str(), &format!("{out}/{name}")])
                    .status()
                    .unwrap();
                assert!(st.success(), "copying {src} to {out}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_system_pair_installs_onto_two_drives_and_either_boots_alone() {
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (_disk, image_n, image_n1, n_svc, n1_svc, _) = release_fixture(mkfs, &dir).await;
        let p = |n: &str| dir.path().join(n).display().to_string();
        let (a, b) = (p("pair-a.raw"), p("pair-b.raw"));
        for d in [&a, &b] {
            std::fs::File::create(d).unwrap().set_len(40 * 1024 * MIB).unwrap();
        }
        let install = |image: String, claim: String| {
            let (a, b) = (a.clone(), b.clone());
            async move {
                std::fs::copy(&image, &claim).unwrap();
                let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
                let (flow, report) = super::take_local_disks(&mut mgr, &a, None, Some(&b), "hot", false, Some("stormpump"))
                    .await
                    .expect("a pair is taken");
                let flow = flow.expect("laid");
                super::quarantine_flow_sources(&mgr, &flow).await;
                drop(mgr);
                let succ = flow_into_keeping(&claim, &flow).await;
                let (succ, r) = crate::pair::pair_up(succ).await;
                assert!(r.is_whole(), "{r:?}");
                assert!(r.sealed_checked > 0 && r.extents_compared > 0, "the goldens compared: {r:?}");
                drop(succ);
                (flow, report)
            }
        };

        // N onto two blank drives.
        let (flow, report) = install(image_n.clone(), p("claim-pair-n.raw")).await;
        assert!(report.is_none(), "nothing to keep on blank drives");
        assert_eq!(flow.disk, a);
        let twin = flow.twin.clone().expect("the second drive named");
        assert_eq!(twin.disk, b);
        let (a_data, b_data) = (
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap()),
            crate::drive::slab::SlabId(uuid::Uuid::parse_str(&twin.data_slab).unwrap()),
        );
        // Paired on the disks: each drive's data slab names the other's.
        let a_seen = crate::image::partner::seen_on(&super::open_storage(&a).await.unwrap()).await;
        let b_seen = crate::image::partner::seen_on(&super::open_storage(&b).await.unwrap()).await;
        assert!(a_seen.iter().any(|s| s.id == a_data && s.partner == Some(b_data)), "{a_seen:?}");
        assert!(b_seen.iter().any(|s| s.id == b_data && s.partner == Some(a_data)), "{b_seen:?}");
        assert!(crate::image::partner::pairs(&a_seen, &b_seen));

        // Both drives: every extent of every volume has a leg on each.
        let (both, _) = super::open_slabs_resuming(&[a.clone(), b.clone()], None, false).await.unwrap();
        assert!(crate::pair::is_pair(&both).await);
        let on = |dev: &str| {
            let dev = dev.to_string();
            async move {
                crate::image::partner::seen_on(&super::open_storage(&dev).await.unwrap())
                    .await
                    .iter()
                    .map(|s| s.id)
                    .collect::<std::collections::HashSet<_>>()
            }
        };
        let (on_a, on_b) = (on(&a).await, on(&b).await);
        {
            let _pin = crate::volume::gem::pin_resident(both.gem()).await.unwrap();
            let g = both.gem().read().await;
            for id in both.volume_ids() {
                let Some(m) = g.get_volume_map(&id) else { continue };
                for (v, loc) in m.extents.iter() {
                    let legs: Vec<_> = loc.legs().map(|l| l.slab_id).collect();
                    assert!(legs.iter().any(|s| on_a.contains(s)) && legs.iter().any(|s| on_b.contains(s)),
                        "{} extent {v}: a leg on each drive: {legs:?}", id.0);
                }
            }
        }
        let want = all_bytes(&both).await;
        assert_eq!(want.get("svc"), Some(&n_svc));
        drop(both);
        for alone in [&a, &b] {
            let (m, _) = super::open_slabs_resuming(std::slice::from_ref(alone), None, false).await.unwrap();
            assert_eq!(all_bytes(&m).await, want, "{alone} alone reads every volume, every byte");
        }

        // The node writes its data (from both drives), then N+1 over the pair.
        let (mut node, _) = super::open_slabs_resuming(&[a.clone(), b.clone()], None, false).await.unwrap();
        let v = node.get_volume(&node.find_volume("state").await.unwrap()).unwrap();
        v.write(4096, &[0x35u8; 8192]).await.unwrap();
        v.flush().await.unwrap();
        let pvc = node
            .create_volume_with("pvc-pair", 4 * MIB, crate::volume::CreateOptions::default().in_role(crate::drive::slab::SlabRole::Data))
            .await
            .unwrap();
        {
            let v = node.get_volume(&pvc).unwrap();
            v.write(0, &[0x77u8; 4 * MIB as usize]).await.unwrap();
            v.flush().await.unwrap();
        }
        node.persist().await;
        let state_before = volume_bytes(&node, "state").await.unwrap();
        drop(node);

        let (flow, report) = install(image_n1.clone(), p("claim-pair-n1.raw")).await;
        let report = report.expect("an install over the pair keeps the data half");
        assert!(report.kept.contains(&"state".to_string()), "{report:?}");
        assert!(flow.twin.is_some());
        for alone in [&a, &b] {
            let (m, _) = super::open_slabs_resuming(std::slice::from_ref(alone), None, false).await.unwrap();
            assert_eq!(volume_bytes(&m, "state").await.as_ref(), Some(&state_before), "{alone} alone: the node's state");
            assert_eq!(volume_bytes(&m, "pvc-pair").await, Some(vec![0x77u8; 4 * MIB as usize]), "{alone} alone: the PVC");
            assert_eq!(volume_bytes(&m, "svc").await.as_ref(), Some(&n1_svc), "{alone} alone: N+1's golden");
        }
        // ci-pair-verify.sh boots the shipped /init from these two drives.
        if let Ok(out) = std::env::var("STORMBLOCK_PAIR_OUT") {
            for (src, name) in [(&a, "pair-a.raw"), (&b, "pair-b.raw")] {
                let st = std::process::Command::new("cp")
                    .args(["--sparse=always", src.as_str(), &format!("{out}/{name}")])
                    .status()
                    .unwrap();
                assert!(st.success(), "copying {src} to {out}");
            }
        }
    }

    /// #402 (owner's A): N installed on one drive, the node's data on it; N+1
    /// installed with a drive of its own for the system half, as `/init` asks
    /// when stormdrive designates one. The data half stays where it was (same
    /// partition, same slab, every byte, under the same ids), the old system
    /// half and boot area are gone from it, the system slab on the new drive
    /// is sized to it and holds N+1; after the flow-over and from the two
    /// drives alone. Then N again over the split node: the system drive's
    /// slab laid again, the data kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_system_half_moves_to_a_drive_of_its_own_and_the_data_stays_where_it_was() {
        use crate::drive::slab::SlabRole;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (hdd, image_n, image_n1, ..) = release_fixture(mkfs, &dir).await;

        // The node's data: `state` written, and a PVC.
        let (mut node, _) = super::open_slabs_resuming(std::slice::from_ref(&hdd), None, false).await.unwrap();
        let v = node.get_volume(&node.find_volume("state").await.unwrap()).unwrap();
        v.write(4096, &[0x51u8; 8192]).await.unwrap();
        v.flush().await.unwrap();
        let pvc = node
            .create_volume_with("pvc-default-db", 16 * MIB, crate::volume::CreateOptions::default().in_role(SlabRole::Data))
            .await
            .unwrap();
        let pvc_bytes: Vec<u8> = (0..16 * MIB as usize).map(|i| (i % 241) as u8 ^ 0x5A).collect();
        {
            let v = node.get_volume(&pvc).unwrap();
            v.write(0, &pvc_bytes).await.unwrap();
            v.flush().await.unwrap();
        }
        node.persist().await;
        let state_id = node.find_volume("state").await.unwrap();
        let state_before = volume_bytes(&node, "state").await.unwrap();
        drop(node);
        let hdd_dev = super::open_storage(&hdd).await.unwrap();
        let (data_i, _) = crate::image::local::node_layout(&hdd_dev).await.unwrap().expect("both halves");
        let before = crate::pallet::gpt::Gpt::read(&hdd_dev).await.unwrap();
        let data_at = (before.entries[data_i].first_lba, before.entries[data_i].last_lba);
        let (data_slab, _, _) = crate::image::install::halves_split(&hdd_dev, None).await.unwrap();
        let data_id = data_slab.slab_id();
        drop((data_slab, hdd_dev));

        // The system drive: 20 GiB, sparse.
        let ssd = dir.path().join("ssd.raw").display().to_string();
        std::fs::File::create(&ssd).unwrap().set_len(20 * 1024 * MIB).unwrap();

        let claim = dir.path().join("claim-11.91.raw").display().to_string();
        std::fs::copy(&image_n1, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        let (flow, report) = super::take_local_disks(&mut mgr, &hdd, Some(&ssd), None, "hot", false, Some("stormpump")).await.unwrap();
        let flow = flow.expect("laid");
        assert_eq!(flow.disk, ssd, "the system drive is where local boot goes");
        assert_eq!(flow.data_disk.as_deref(), Some(hdd.as_str()));
        assert_eq!(flow.data_slab, data_id.0.to_string(), "the same data slab");
        let report = report.expect("the data half kept");
        assert_eq!(report.kept, vec!["state".to_string()], "{report:?}");
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);

        // The HDD: the data half where it was, nothing of the system half.
        let hdd_dev = super::open_storage(&hdd).await.unwrap();
        let (d, sys) = crate::image::local::halves_on(&hdd_dev).await;
        assert!(sys.is_none(), "the old system half is retired");
        let after = crate::pallet::gpt::Gpt::read(&hdd_dev).await.unwrap();
        let d = d.expect("the data half");
        assert_eq!((after.entries[d].first_lba, after.entries[d].last_lba), data_at, "the data partition did not move");
        assert!(after.partitions().all(|(_, e)| e.type_guid != crate::image::type_guid::ESP
            && e.type_guid != crate::pallet::PALLET_TYPE_GUID), "no boot area left to boot the old release");
        drop(hdd_dev);
        // The SSD: one system slab, sized to it.
        let ssd_dev = super::open_storage(&ssd).await.unwrap();
        let (sd, ss) = crate::image::local::halves_on(&ssd_dev).await;
        assert!(sd.is_none() && ss.is_some(), "the system half alone");
        let g = crate::pallet::gpt::Gpt::read(&ssd_dev).await.unwrap();
        let laid = g.entries[ss.unwrap()].size_bytes(g.block_size);
        assert_eq!(laid, crate::image::local::system_drive_slab_bytes(ssd_dev.capacity_bytes(),
            crate::image::local::LocalLayout::for_drive(ssd_dev.capacity_bytes()).boot_bytes));
        // Paired on the disk: each drive finds the other by id (#402).
        let seen = crate::image::partner::seen_on(&ssd_dev).await;
        assert_eq!(seen.iter().filter_map(|s| s.partner).collect::<Vec<_>>(), vec![data_id], "the SSD names the HDD's data slab");
        drop(ssd_dev);
        let among = vec![hdd.clone(), ssd.clone(), image_n.clone()];
        let hdd_seen = crate::image::partner::seen_on(&super::open_storage(&hdd).await.unwrap()).await;
        assert_eq!(crate::image::partner::find_among(&hdd_seen, &among, &hdd).await, vec![ssd.clone()], "from the HDD");
        assert_eq!(crate::image::partner::find_among(&seen, &among, &ssd).await, vec![hdd.clone()], "from the SSD");

        flow_into(&claim, &flow).await;
        let check = |when: &'static str| {
            let (ssd, hdd, state_before, pvc_bytes) = (ssd.clone(), hdd.clone(), state_before.clone(), pvc_bytes.clone());
            async move {
                let (m, _) = super::open_slabs_resuming(&[ssd.clone(), hdd.clone()], None, false).await.unwrap();
                assert_eq!(m.find_volume("state").await, Some(state_id), "{when}: state, by its id");
                assert_eq!(volume_bytes(&m, "state").await.unwrap(), state_before, "{when}: state");
                assert_eq!(m.find_volume("pvc-default-db").await, Some(pvc), "{when}: the PVC");
                assert_eq!(volume_bytes(&m, "pvc-default-db").await.unwrap(), pvc_bytes, "{when}: the PVC's bytes");
                assert!(m.find_volume("kubelet-data").await.is_some(), "{when}: what N+1 adds");
                assert_eq!(m.volume_role(&m.find_volume("svc").await.unwrap()), Some(SlabRole::System), "{when}");
            }
        };
        check("from the two drives after the flow-over").await;
        // ci-split-verify.sh boots the shipped /init from these two drives.
        if let Ok(out) = std::env::var("STORMBLOCK_SPLIT_OUT") {
            for (src, name) in [(&ssd, "ssd.raw"), (&hdd, "hdd.raw")] {
                let st = std::process::Command::new("cp")
                    .args(["--sparse=always", src.as_str(), &format!("{out}/{name}")])
                    .status()
                    .unwrap();
                assert!(st.success(), "copying {src} to {out}");
            }
        }
        let i = super::open_storage(&image_n1).await.unwrap();
        let l = super::open_storage(&ssd).await.unwrap();
        let d = super::open_storage(&hdd).await.unwrap();
        let h = crate::image::local::release_held_on(&[l.clone(), d.clone()], &i).await;
        assert!(matches!(h, crate::image::local::ReleaseHeld::Held { .. }), "N+1 held on the two drives: {h:?}");
        let h = crate::image::local::release_held(&l, &i).await;
        assert!(matches!(h, crate::image::local::ReleaseHeld::NotHeld { .. }), "the system drive alone is half of it: {h:?}");
        drop((i, l, d));

        // N again, over the split node: the system drive laid again in place.
        let claim_n = dir.path().join("claim-11.90.raw").display().to_string();
        std::fs::copy(&image_n, &claim_n).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim_n), None, true).await.unwrap();
        let (flow, report) = super::take_local_disks(&mut mgr, &hdd, Some(&ssd), None, "hot", false, Some("stormpump")).await.unwrap();
        let flow = flow.expect("laid again");
        assert!(report.is_some(), "the data half kept again");
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);
        flow_into(&claim_n, &flow).await;
        let (m, _) = super::open_slabs_resuming(&[ssd.clone(), hdd.clone()], None, false).await.unwrap();
        assert_eq!(volume_bytes(&m, "state").await.unwrap(), state_before, "state, after going back to N");
        assert_eq!(volume_bytes(&m, "pvc-default-db").await.unwrap(), pvc_bytes, "the PVC, after going back to N");
    }

    /// #402: a system drive with no room to stage the next release beside
    /// this one is refused, with the numbers, and nothing is written to
    /// either drive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_system_drive_without_room_for_an_update_is_refused_and_nothing_written() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (hdd, _image_n, image_n1, ..) = release_fixture(mkfs, &dir).await;
        // Nothing written: any write moves a file's modification time.
        let mtime = |p: &str| std::fs::metadata(p).unwrap().modified().unwrap();
        // Room for one system half, not two, and under the smallest system
        // slab a drive is laid with: refused before either drive is touched.
        let ssd = dir.path().join("small-ssd.raw").display().to_string();
        std::fs::File::create(&ssd).unwrap().set_len(96 * MIB).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (hdd_before, ssd_before) = (mtime(&hdd), mtime(&ssd));
        let claim = dir.path().join("claim-11.91.raw").display().to_string();
        std::fs::copy(&image_n1, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        let e = super::take_local_disks(&mut mgr, &hdd, Some(&ssd), None, "hot", false, Some("stormpump"))
            .await
            .expect_err("no room for an update");
        let e = e.to_string();
        assert!(e.contains("an update needs"), "{e}");
        assert_eq!(mtime(&hdd), hdd_before, "the HDD untouched");
        assert_eq!(mtime(&ssd), ssd_before, "the SSD untouched");
    }

    async fn install_over(dir: &tempfile::TempDir, disk: &str, image: &str, tag: &str) -> crate::image::install::Report {
        let claim = dir.path().join(format!("claim-{tag}.raw")).display().to_string();
        std::fs::copy(image, &claim).unwrap();
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
        let (flow, report) = super::take_local_disk_for(&mut mgr, disk, "hot", false, Some("stormpump"))
            .await
            .unwrap_or_else(|e| panic!("install {tag}: {e}"));
        let flow = flow.expect("laid");
        let report = report.expect("an install report");
        super::quarantine_flow_sources(&mgr, &flow).await;
        drop(mgr);
        let (succ, _) = super::open_slabs_resuming(&[claim.clone(), flow.disk.clone()], None, true).await.unwrap();
        let sys_dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap());
        let data_dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap());
        let (sys_src, data_src): (Vec<_>, Vec<_>) = {
            let reg = succ.registry().read().await;
            (
                reg.iter().filter(|(id, s)| !s.is_data() && **id != sys_dest).map(|(id, _)| *id).collect(),
                reg.iter().filter(|(id, s)| s.is_data() && **id != data_dest).map(|(id, _)| *id).collect(),
            )
        };
        super::flow_slabs(succ.gem(), succ.registry(), &sys_src, sys_dest, || succ.persist(), None, 0).await;
        super::flow_slabs(succ.gem(), succ.registry(), &data_src, data_dest, || succ.persist(), None, 0).await;
        succ.persist().await;
        report
    }

    /// A claim as a PVC is made (#385): a clone of the node's sealed blank,
    /// both role-less (the system half, #317), with its own bytes.
    async fn make_claim(disk: &str, blank: &str, claim: &str, mark: u8) -> crate::volume::VolumeId {
        use crate::drive::slab::SlabRole;
        let (mut node, _) = super::open_slabs_resuming(&[disk.to_string()], None, false).await.unwrap();
        let b = match node.find_volume(blank).await {
            Some(b) => b,
            None => {
                let b = node.create_volume_with(blank, 8 * MIB, crate::volume::CreateOptions::default().in_role(SlabRole::System)).await.unwrap();
                let v = node.get_volume(&b).unwrap();
                v.write(0, &vec![0xB0u8; 8 * MIB as usize]).await.unwrap();
                v.flush().await.unwrap();
                node.seal_volume(b, None).await.unwrap();
                b
            }
        };
        let c = node.create_snapshot(b, claim).await.unwrap();
        let v = node.get_volume(&c).unwrap();
        v.write(MIB, &vec![mark; 2 * MIB as usize]).await.unwrap();
        v.flush().await.unwrap();
        node.persist().await;
        c
    }

    fn claim_bytes(mark: u8) -> Vec<u8> {
        let mut want = vec![0xB0u8; 8 * MIB as usize];
        want[MIB as usize..3 * MIB as usize].fill(mark);
        want
    }

    /// #385: N installed, a claim made; N+1 over it (the claim carried into
    /// the data half); a second claim made; N again over that. Both claims
    /// survive, every byte, after each install and from the disk alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_install_back_to_the_older_release_keeps_every_claim() {
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, image_n, image_n1, ..) = release_fixture(mkfs, &dir).await;

        let first = make_claim(&disk, "pvc-ext4j-8m", "gate-1", 0xC1).await;
        let up = install_over(&dir, &disk, &image_n1, "up").await;
        {
            let (alone, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
            assert_eq!(alone.find_volume("gate-1").await, Some(first), "after N+1: {up:?}");
            assert_eq!(volume_bytes(&alone, "gate-1").await.unwrap(), claim_bytes(0xC1), "after N+1");
        }
        let second = make_claim(&disk, "pvc-ext4j-8m", "gate-2", 0xC2).await;
        let down = install_over(&dir, &disk, &image_n, "down").await;
        let (alone, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        for (name, id, mark) in [("gate-1", first, 0xC1u8), ("gate-2", second, 0xC2)] {
            assert_eq!(alone.find_volume(name).await, Some(id), "{name} after going back to N: {down:?}");
            assert_eq!(volume_bytes(&alone, name).await.unwrap(), claim_bytes(mark), "{name} after going back to N");
        }
    }

    /// #122: release N installed, the node running from its disk and writing
    /// its data volumes; release N+1 staged over HTTP from its published
    /// image, activated, the disk reopened alone, rolled back. N+1's policy
    /// file (in its root, `stormpump`) says `logs replace`; `state` is left
    /// to the default (keep); N+1 adds `kubelet-data`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_release_stages_activates_and_rolls_back_on_a_running_node() {
        use crate::image::stage;
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, image_n, image_n1, n_svc, n1_svc, n1_logs) = release_fixture(mkfs, &dir).await;
        let held = |image: String| {
            let disk = disk.clone();
            async move {
                let l = super::open_storage(&disk).await.unwrap();
                let i = super::open_storage(&image).await.unwrap();
                crate::image::local::release_held(&l, &i).await
            }
        };
        { let h = held(image_n.clone()).await; assert!(matches!(h, crate::image::local::ReleaseHeld::Held { .. }), "{}: {h:?}", "installed: N held"); }
        { let h = held(image_n1.clone()).await; assert!(matches!(h, crate::image::local::ReleaseHeld::NotHeld { .. }), "{}: {h:?}", "N+1 not yet"); }

        // The node runs from its disk and writes its data.
        let (node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        for (vol, mark) in [("state", 0x51u8), ("logs", 0x52)] {
            let v = node.get_volume(&node.find_volume(vol).await.unwrap()).unwrap();
            v.write(4096, &[mark; 8192]).await.unwrap();
            v.flush().await.unwrap();
        }
        // #670: the node's state was claimed before N+1 said whose it is;
        // a claim is never replaced by the release's.
        let mut node = node;
        let claim = crate::volume::metadata::Owner { kind: "PersistentVolumeClaim".into(), namespace: "default".into(), name: "mine".into(), uid: Some("u1".into()) };
        let state_id = node.find_volume("state").await.unwrap();
        node.set_owner(state_id, Some(claim.clone())).await.unwrap();
        let state_before = volume_bytes(&node, "state").await.unwrap();
        let logs_before = volume_bytes(&node, "logs").await.unwrap();
        let node = crate::lockwatch::TrackedMutex::new(node);

        // Stage N+1 from its published image, over HTTP.
        let url = range_server(image_n1.clone()).await;
        let image = Arc::new(crate::drive::httpdev::HttpDevice::open(&url).await.unwrap()) as Arc<dyn BlockDevice>;
        let opts = stage::StageOptions { version: "11.91".into(), root: "stormpump".into(), source: url.clone() };

        // #695: a stage cancelled once its first volume is laid stops there,
        // and deleting what it recorded leaves the node as it was.
        {
            let names = || async {
                let mut n: Vec<String> = node.lock().await.list_volumes().await.into_iter().map(|v| v.1).collect();
                n.sort();
                n
            };
            let before = names().await;
            let image = Arc::new(crate::drive::httpdev::HttpDevice::open(&url).await.unwrap()) as Arc<dyn BlockDevice>;
            let progress = stage::Progress::default();
            let mut laid = None;
            let err = stage::stage(&node, image, &opts, &progress, |g| {
                laid = Some(g.clone());
                progress.cancel();
            })
            .await
            .expect_err("a cancelled stage stops");
            assert!(err.is::<stage::Cancelled>(), "{err}");
            let laid = laid.expect("a volume was laid before the cancel");
            assert_eq!(laid.volumes.len(), 1, "it stops before its next volume: {:?}", laid.volumes);
            assert!(!laid.complete);
            use std::sync::atomic::Ordering::Relaxed;
            assert!(progress.volumes_done.load(Relaxed) < progress.volumes_total.load(Relaxed));
            assert_eq!(progress.bytes_copied.load(Relaxed), 0, "the copy stops at its first extent");
            assert_ne!(names().await, before, "the volume it laid is there until discarded");
            assert_eq!(stage::delete_generation(&node, &laid).await.unwrap(), 1);
            assert_eq!(names().await, before, "discarded: the node as it was");
        }

        let progress = stage::Progress::default();
        let (gen, plan) = stage::stage(&node, image, &opts, &progress, |_| {}).await.expect("staged");
        assert!(gen.complete);
        let action = |name: &str| plan.iter().find(|i| i.name == name).map(|i| (i.action.clone(), i.staged_as.clone()));
        assert_eq!(action("state").unwrap().0, stage::Action::Kept, "a data volume the node has is kept by default");
        assert!(action("logs").unwrap().1.is_some(), "logs replace: staged");
        assert!(action("kubelet-data").unwrap().1.is_some(), "a volume N+1 adds is staged");
        assert!(matches!(action("svc").unwrap().0, stage::Action::Clone { .. }), "a clone is a clone of its staged golden");
        assert_eq!(gen.kept, vec!["state".to_string()]);
        {
            // #670: every staged clone is born with N+1's owner; a golden
            // has none; the node's kept state keeps the claim it had.
            let m = node.lock().await;
            for vol in ["svc", "logs", "kubelet-data"] {
                let id = m.find_volume(&format!("{vol}@11.91")).await.unwrap_or_else(|| panic!("{vol}@11.91"));
                let o = m.owner(&id).unwrap_or_else(|| panic!("{vol}@11.91 was staged unowned"));
                assert_eq!((o.kind.as_str(), o.namespace.as_str(), o.name.as_str()), ("Service", "kube-system", vol));
            }
            let g = m.find_volume("svc.golden@11.91").await.unwrap();
            assert_eq!(m.owner(&g), None, "a golden is the release's, owned by no service");
            assert_eq!(m.owner(&state_id), Some(&claim), "a claim is never replaced");
        }
        {
            let m = node.lock().await;
            let v = m.find_volume("svc.golden@11.91").await.expect("the staged golden");
            let image_id = plan.iter().find(|i| i.name == "svc.golden").unwrap().id;
            assert_eq!(v, image_id, "a golden keeps the release's id");
            assert!(m.is_sealed(&v));
            assert_eq!(volume_bytes(&m, "svc@11.91").await.unwrap()[..n1_svc.len()], n1_svc[..], "the staged clone reads N+1's bytes");
            assert_eq!(volume_bytes(&m, "svc").await.unwrap()[..n_svc.len()], n_svc[..], "N untouched");
        }
        // Both releases are held now; N's still under its plain names.
        { let h = held(image_n1.clone()).await; assert!(matches!(h, crate::image::local::ReleaseHeld::Held { .. }), "{}: {h:?}", "staged: N+1 held"); }
        { let h = held(image_n.clone()).await; assert!(matches!(h, crate::image::local::ReleaseHeld::Held { .. }), "{}: {h:?}", "staged: N still held"); }
        // A golden still being copied (unsealed) is not held.
        {
            let mut m = node.lock().await;
            let g = m.find_volume("logs.golden@11.91").await.unwrap();
            m.unseal_volume(g).await.unwrap();
            m.persist().await;
        }
        { let h = held(image_n1.clone()).await; assert!(matches!(h, crate::image::local::ReleaseHeld::NotHeld { .. }), "{}: {h:?}", "an unsealed copy is not held"); }
        {
            let mut m = node.lock().await;
            let g = m.find_volume("logs.golden@11.91").await.unwrap();
            m.seal_volume(g, None).await.unwrap();
            m.persist().await;
        }

        // Activate.
        {
            let mut m = node.lock().await;
            let (renames, moved) = stage::activation_renames(&m, &gen, "11.90").await.unwrap();
            stage::apply_renames(&mut m, &renames).await.unwrap();
            assert!(moved.iter().any(|v| v.name == "logs"), "the node's logs goes aside");
            assert!(!moved.iter().any(|v| v.name == "state"), "the node's state stays");
        }
        let verify = |when: &'static str, active_n1: bool| {
            let disk = disk.clone();
            let (state_before, logs_before, n_svc, n1_svc, n1_logs) = (state_before.clone(), logs_before.clone(), n_svc.clone(), n1_svc.clone(), n1_logs.clone());
            async move {
                let (m, _) = super::open_slabs_resuming(&[disk], None, false).await.unwrap();
                let root = m.get_volume(&m.find_volume("stormpump").await.unwrap()).unwrap();
                let osr = String::from_utf8(crate::fs::files::read_file(&root, "/etc/os-release").await.unwrap()).unwrap();
                assert_eq!(osr.trim(), if active_n1 { "VERSION_ID=11.91" } else { "VERSION_ID=11.90" }, "{when}: the root");
                let svc = volume_bytes(&m, "svc").await.unwrap();
                assert_eq!(&svc[..n_svc.len()], if active_n1 { &n1_svc[..] } else { &n_svc[..] }, "{when}: svc");
                assert_eq!(volume_bytes(&m, "state").await.unwrap(), state_before, "{when}: the node's state, kept");
                let logs = volume_bytes(&m, "logs").await.unwrap();
                if active_n1 {
                    assert_eq!(logs[..n1_logs.len()], n1_logs[..], "{when}: logs replaced by N+1's");
                    assert_eq!(volume_bytes(&m, "logs@11.90").await.unwrap(), logs_before, "{when}: the node's logs kept aside");
                    assert!(m.find_volume("kubelet-data").await.is_some(), "{when}: the volume N+1 adds");
                } else {
                    assert_eq!(logs, logs_before, "{when}: the node's logs back");
                }
                m.find_volume("logs@11.91").await.is_some()
            }
        };
        assert!(!verify("after activate, the disk alone", true).await);
        { let h = held(image_n1.clone()).await; assert!(matches!(h, crate::image::local::ReleaseHeld::Held { .. }), "{}: {h:?}", "activated: N+1 held"); }
        { let h = held(image_n.clone()).await; assert!(matches!(h, crate::image::local::ReleaseHeld::Held { .. }), "{}: {h:?}", "activated: N held (rollback)"); }

        // Roll back.
        {
            let mut m = node.lock().await;
            let previous = stage::Generation {
                version: "11.90".into(),
                volumes: m.list_volumes().await.into_iter().filter_map(|(id, n, _, _)| n.strip_suffix("@11.90").map(|b| stage::GenVolume { id, name: b.to_string() })).collect(),
                complete: true,
                pallet: None,
                migrations: Vec::new(),
                kept: Vec::new(),
                source: None,
                at: 0,
            };
            let renames = stage::rollback_renames(&gen, &previous);
            stage::apply_renames(&mut m, &renames).await.unwrap();
        }
        assert!(verify("after rollback, the disk alone", false).await, "N+1's kept aside as logs@11.91");

        // Discarding the staged release leaves N whole.
        stage::delete_generation(&node, &gen).await.unwrap();
        assert!(!verify("after discarding 11.91", false).await, "N+1's volumes gone");
    }

    /// #122 over the API, as stormupdate drives it: stage (a job), the
    /// generations record, activate, rollback, discard, and the generation
    /// before last removed by the next stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stormupdate_stages_activates_and_rolls_back_over_the_api() {
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (disk, image_n, image_n1, _n_svc, _n1_svc, _n1_logs) = release_fixture(mkfs, &dir).await;
        let (node, _) = super::open_slabs_resuming(std::slice::from_ref(&disk), None, false).await.unwrap();
        let data_dir = dir.path().join("engine");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut config = crate::mgmt::config::StormBlockConfig::default();
        config.management.data_dir = Some(data_dir.display().to_string());
        let (reg, gem) = (node.registry().clone(), node.gem().clone());
        let state = Arc::new(crate::mgmt::AppState::new(config, node, reg, gem));
        *state.slab_paths.write().await = vec![disk.clone()];
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/v1/releases", l.local_addr().unwrap());
        let router = crate::mgmt::api::router(state.clone());
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let c = reqwest::Client::new();
        let names = || {
            let state = state.clone();
            async move {
                let vm = state.volume_manager.lock().await;
                let mut n: Vec<String> = vm.list_volumes().await.into_iter().map(|v| v.1).collect();
                n.sort();
                n
            }
        };
        let stage = |version: &'static str, source: String| {
            let (c, base) = (c.clone(), base.clone());
            async move {
                // The node's own record says what it runs once it has one;
                // before that, stormupdate says.
                let body = if version == "11.92" {
                    serde_json::json!({"source": source})
                } else {
                    serde_json::json!({"source": source, "current": "11.90"})
                };
                let r = c.post(format!("{base}/{version}/stage")).json(&body).send().await.unwrap();
                assert_eq!(r.status(), 202, "stage {version}: {}", r.text().await.unwrap());
                loop {
                    let v: serde_json::Value = c.get(format!("{base}/{version}/stage")).send().await.unwrap().json().await.unwrap();
                    match v["state"].as_str() {
                        Some("running") => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
                        _ => return v,
                    }
                }
            }
        };

        let url = range_server(image_n1.clone()).await;
        let job = stage("11.91", url.clone()).await;
        assert_eq!(job["state"], "complete", "{job}");
        assert_eq!(job["generation"]["complete"], true);
        assert!(job["volumes_done"].as_u64().unwrap() > 0 && job["bytes_copied"].as_u64().unwrap() > 0, "{job}");
        let g: serde_json::Value = c.get(format!("{base}/generations")).send().await.unwrap().json().await.unwrap();
        assert_eq!((g["current"]["version"].as_str(), g["staged"]["version"].as_str()), (Some("11.90"), Some("11.91")), "{g}");
        assert!(names().await.contains(&"logs@11.91".to_string()));
        // Another stage while one is recorded is fine; one while running is not
        // tested here (timing). Activating something not staged is a 404.
        assert_eq!(c.post(format!("{base}/11.99/activate")).send().await.unwrap().status(), 404);

        let r = c.post(format!("{base}/11.91/activate")).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let a: serde_json::Value = r.json().await.unwrap();
        assert_eq!(a["previous"], "11.90");
        let n = names().await;
        assert!(n.contains(&"logs".to_string()) && n.contains(&"logs@11.90".to_string()) && !n.contains(&"logs@11.91".to_string()), "{n:?}");
        assert!(n.contains(&"kubelet-data".to_string()) && n.contains(&"state".to_string()));
        let g: serde_json::Value = c.get(format!("{base}/generations")).send().await.unwrap().json().await.unwrap();
        assert_eq!((g["current"]["version"].as_str(), g["previous"]["version"].as_str()), (Some("11.91"), Some("11.90")), "{g}");
        assert!(g["staged"].is_null());
        // Held for both, from the disk alone, as the next boot asks.
        let held = |image: String| {
            let disk = disk.clone();
            async move {
                let l = super::open_storage(&disk).await.unwrap();
                let i = super::open_storage(&image).await.unwrap();
                crate::image::local::release_held(&l, &i).await
            }
        };
        for img in [&image_n, &image_n1] {
            let h = held(img.clone()).await;
            assert!(matches!(h, crate::image::local::ReleaseHeld::Held { .. }), "{img}: {h:?}");
        }

        // Rollback, and N+1 is staged again (whole), ready to activate.
        let r = c.post(format!("{base}/rollback")).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let n = names().await;
        assert!(n.contains(&"logs@11.91".to_string()) && !n.contains(&"logs@11.90".to_string()), "{n:?}");
        let g: serde_json::Value = c.get(format!("{base}/generations")).send().await.unwrap().json().await.unwrap();
        assert_eq!((g["current"]["version"].as_str(), g["staged"]["version"].as_str()), (Some("11.90"), Some("11.91")), "{g}");
        assert_eq!(c.post(format!("{base}/rollback")).send().await.unwrap().status(), 409, "nothing before 11.90");

        // Discarded: nothing of 11.91 is left.
        let r = c.delete(format!("{base}/11.91/stage")).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert!(!names().await.iter().any(|n| n.ends_with("@11.91")), "{:?}", names().await);

        // #695: a running stage is cancelled at once. It is held behind the
        // volume manager's lock (it lists the node's volumes before its
        // first), so the DELETE finds it running.
        {
            let vm_held = state.volume_manager.lock().await;
            let body = serde_json::json!({"source": url.clone(), "current": "11.90"});
            let r = c.post(format!("{base}/11.91/stage")).json(&body).send().await.unwrap();
            assert_eq!(r.status(), 202, "{}", r.text().await.unwrap());
            let r = c.delete(format!("{base}/11.91/stage")).send().await.unwrap();
            assert_eq!(r.status(), 202, "a running stage cancelled");
            let v: serde_json::Value = r.json().await.unwrap();
            assert_eq!(v["state"], "cancelled", "{v}");
            let v: serde_json::Value = c.get(format!("{base}/11.91/stage")).send().await.unwrap().json().await.unwrap();
            assert_eq!(v["state"], "cancelled", "{v}");
            assert_eq!(c.delete(format!("{base}/11.91/stage")).send().await.unwrap().status(), 202, "asked again: the same");
            assert_eq!(c.post(format!("{base}/11.91/stage")).json(&body).send().await.unwrap().status(), 409, "no stage while one is discarded");
            drop(vm_held);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let r = c.get(format!("{base}/11.91/stage")).send().await.unwrap();
            if r.status() == 404 {
                break;
            }
            let v: serde_json::Value = r.json().await.unwrap();
            assert_eq!(v["state"], "cancelled", "{v}");
            assert!(std::time::Instant::now() < deadline, "the cancelled stage never went: {v}");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!names().await.iter().any(|n| n.ends_with("@11.91")), "{:?}", names().await);
        let g: serde_json::Value = c.get(format!("{base}/generations")).send().await.unwrap().json().await.unwrap();
        assert!(g["staged"].is_null(), "{g}");

        // Staged and activated again; then the next stage removes 11.90's
        // volumes, keeping only what something else is cloned from.
        assert_eq!(stage("11.91", url.clone()).await["state"], "complete");
        assert_eq!(c.post(format!("{base}/11.91/activate")).send().await.unwrap().status(), 200);
        assert!(names().await.contains(&"logs@11.90".to_string()));
        let job = stage("11.92", url).await;
        assert_eq!(job["state"], "complete", "{job}");
        let n = names().await;
        assert!(!n.contains(&"logs@11.90".to_string()), "the generation before last is gone: {n:?}");
        assert!(n.contains(&"state.golden@11.90".to_string()), "the node's kept state is cloned from it: {n:?}");
        assert!(n.contains(&"state".to_string()));
    }

    /// The appliance, as the node sees it: a device a network round trip
    /// away. Each I/O takes a millisecond or two, which is the window a move
    /// used to land in between an I/O finding its slot and using it.
    struct Remote(Arc<dyn BlockDevice>, Arc<Gate>);

    /// Stops the next read inside the device, after the I/O has found its
    /// slot and before it reads it, until the test lets it go.
    #[derive(Default)]
    struct Gate {
        armed: std::sync::atomic::AtomicBool,
        jitter: std::sync::atomic::AtomicBool,
        arrived: tokio::sync::Notify,
        go: tokio::sync::Notify,
    }

    /// 0–4 ms, different for every I/O: a round trip that is not always the
    /// same length, so an I/O that found its slot first can land last.
    async fn round_trip() {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x239);
        let n = N.fetch_add(0x9E37_79B9_7F4A_7C15, std::sync::atomic::Ordering::Relaxed);
        let us = (n.wrapping_mul(0xBF58_476D_1CE4_E5B9) >> 40) % 4000;
        tokio::time::sleep(std::time::Duration::from_micros(us)).await;
    }

    #[async_trait::async_trait]
    impl BlockDevice for Remote {
        fn id(&self) -> &crate::drive::DeviceId {
            self.0.id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.0.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.0.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.0.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.0.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            if self.1.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.1.arrived.notify_one();
                self.1.go.notified().await;
            }
            if self.1.jitter.load(std::sync::atomic::Ordering::Relaxed) {
                round_trip().await;
            }
            self.0.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            if self.1.jitter.load(std::sync::atomic::Ordering::Relaxed) {
                round_trip().await;
            }
            self.0.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            self.0.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            if self.1.jitter.load(std::sync::atomic::Ordering::Relaxed) {
                round_trip().await;
            }
            self.0.discard(offset, len).await
        }
        fn discard_granularity(&self) -> u32 {
            self.0.discard_granularity()
        }
        fn smart_status(&self) -> crate::drive::DriveResult<crate::drive::SmartData> {
            self.0.smart_status()
        }
    }

    /// A flow-over move stuck reading the appliance holds nothing the rest
    /// of the node needs (#269): the map and the registry are free, and a
    /// write and flush on another volume finish meanwhile. On the Dell (11.78)
    /// each copy held both write locks, and clones and volume listings timed
    /// out at 60 s for the whole install.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flow_over_copy_holds_no_lock_the_node_needs() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::placement::topology::StorageTier;
        use std::sync::atomic::Ordering;

        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 16;
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Gate::default());
        let slab = |name: &str, gate: Option<Arc<Gate>>| {
            let path = dir.path().join(name).display().to_string();
            async move {
                let mut dev = Arc::new(FileDevice::open_with_capacity(&path, 4 * EXTENTS * SLOT).await.unwrap())
                    as Arc<dyn BlockDevice>;
                if let Some(g) = gate {
                    dev = Arc::new(Remote(dev, g));
                }
                Slab::format_with(dev, SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System))
                    .await
                    .unwrap()
            }
        };
        let mut mgr = VolumeManager::new(SLOT);
        let source = slab("appliance.slab", Some(gate.clone())).await;
        let source_id = source.slab_id();
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("golden", EXTENTS * SLOT).await.unwrap();
        let g = mgr.get_volume(&golden).unwrap();
        g.write(0, &vec![0x5A; (EXTENTS * SLOT) as usize]).await.unwrap();
        g.flush().await.unwrap();
        let local = slab("local.slab", None).await;
        let local_id = local.slab_id();
        mgr.add_slab(local).await;
        // A volume of the node's, written while the move is stuck.
        let app = mgr.create_volume_any("app", 4 * SLOT).await.unwrap();
        let app = mgr.get_volume(&app).unwrap();

        gate.armed.store(true, Ordering::SeqCst);
        let sources = [source_id];
        let flow = super::flow_system_half(mgr.gem(), mgr.registry(), &sources, local_id, || mgr.persist(), None);
        let check = async {
            gate.arrived.notified().await;
            // The move is inside its read of the appliance's slot now.
            assert!(mgr.gem().try_write().is_ok(), "the extent map is free during the copy");
            assert!(mgr.registry().try_write().is_ok(), "the registry is free during the copy");
            let io = async {
                app.write(0, &vec![0xA5; SLOT as usize]).await.unwrap();
                app.flush().await.unwrap();
            };
            // The move stays held until the I/O is done: what is measured is
            // that it finishes *before* the gate opens, not within a wall
            // clock (#297: 2 s failed once on a loaded build box). A lock the
            // move held would keep it from finishing at all; the bound only
            // stops a deadlock from hanging the suite.
            let done = tokio::time::timeout(std::time::Duration::from_secs(60), io).await;
            gate.go.notify_one();
            assert!(done.is_ok(), "a write and flush on another volume finish while a move is stuck (gate still closed)");
        };
        let (flowed, ()) = tokio::join!(flow, check);
        let (moved, failed) = flowed.expect("the flow-over finished");
        assert_eq!((moved, failed), (EXTENTS, 0));
        let mut back = vec![0u8; (EXTENTS * SLOT) as usize];
        g.read(0, &mut back).await.unwrap();
        assert!(back.iter().all(|&b| b == 0x5A), "the golden reads as written after the move");
        let mut back = vec![0u8; SLOT as usize];
        app.read(0, &mut back).await.unwrap();
        assert!(back.iter().all(|&b| b == 0xA5));
    }

    /// A source that answers one whole-extent read wrongly (#574: `short
    /// read: wanted 1048576, got 4096`, an error no retry below took).
    /// Armed by the test: the next whole-extent read fails, once.
    struct FailsOnce(Arc<dyn BlockDevice>, u64, Arc<std::sync::atomic::AtomicBool>);

    #[async_trait::async_trait]
    impl BlockDevice for FailsOnce {
        fn id(&self) -> &crate::drive::DeviceId {
            self.0.id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.0.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.0.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.0.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.0.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            if buf.len() as u64 == self.1 && self.2.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::drive::DriveError::Io(std::io::Error::other(format!(
                    "short read: wanted {}, got 4096",
                    buf.len()
                ))));
            }
            self.0.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            self.0.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            self.0.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.0.discard(offset, len).await
        }
    }

    /// #574: one extent whose read fails stays on the source and the next
    /// pass moves it. Nothing is left on the appliance at the end, which is
    /// what the install's "did not move" now counts (not the one failure on
    /// the way), and every byte reads as written.
    #[tokio::test]
    async fn an_extent_whose_read_failed_once_moves_on_the_next_pass() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::placement::topology::StorageTier;

        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 12;
        let dir = tempfile::tempdir().unwrap();
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let slab = |name: &str, fails: bool| {
            let path = dir.path().join(name).display().to_string();
            let armed = armed.clone();
            async move {
                let mut dev = Arc::new(FileDevice::open_with_capacity(&path, 4 * EXTENTS * SLOT).await.unwrap())
                    as Arc<dyn BlockDevice>;
                if fails {
                    dev = Arc::new(FailsOnce(dev, SLOT, armed));
                }
                Slab::format_with(dev, SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System))
                    .await
                    .unwrap()
            }
        };
        let mut mgr = VolumeManager::new(SLOT);
        let source = slab("appliance.slab", true).await;
        let source_id = source.slab_id();
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("golden", EXTENTS * SLOT).await.unwrap();
        let g = mgr.get_volume(&golden).unwrap();
        let bytes: Vec<u8> = (0..EXTENTS * SLOT).map(|i| (i / 4096 % 251) as u8).collect();
        g.write(0, &bytes).await.unwrap();
        g.flush().await.unwrap();
        // The appliance's next whole-extent read fails.
        drop(g);
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let local = slab("local.slab", false).await;
        let local_id = local.slab_id();
        mgr.add_slab(local).await;

        let t = std::time::Instant::now();
        let (moved, failed) = super::flow_system_half(mgr.gem(), mgr.registry(), &[source_id], local_id, || mgr.persist(), None)
            .await
            .expect("one failed read is no reason to give up");
        assert!(!armed.load(std::sync::atomic::Ordering::SeqCst), "the failure was met");
        assert_eq!((moved, failed), (EXTENTS, 1), "every extent moved; the one failure was tried again");
        assert!(t.elapsed() >= super::flow_retry_backoff(1), "the pass after a failure waited first");
        assert_eq!(super::extents_on(mgr.gem(), &[source_id]).await, 0, "nothing is left on the appliance");
        let g = mgr.get_volume(&golden).unwrap();
        let mut back = vec![0u8; bytes.len()];
        g.read(0, &mut back).await.unwrap();
        assert!(back == bytes, "every byte reads as written after the move");
    }

    #[test]
    fn the_wait_before_a_retry_pass_doubles_to_ten_seconds() {
        let ms = |n| super::flow_retry_backoff(n).as_millis();
        assert_eq!((ms(1), ms(2), ms(3), ms(5), ms(6), ms(40)), (500, 1000, 2000, 8000, 10_000, 10_000));
    }

    /// What `/api/v1/health` reports as `flow_over_remaining` (#260): the
    /// extents still on a source, from the first look to 0 when the move is
    /// done, never going up on the way.
    #[tokio::test]
    async fn the_flow_over_counts_down_what_is_left_on_the_appliance() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::placement::topology::StorageTier;
        use std::sync::atomic::{AtomicI64, Ordering};

        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 24;
        // A persist for every extent, so each one's count is seen (#410: one
        // persist a batch otherwise).
        std::env::set_var("STORMBLOCK_FLOW_WINDOW", "1");
        std::env::set_var("STORMBLOCK_FLOW_BATCH", "1");
        let dir = tempfile::tempdir().unwrap();
        let slab = |name: &str| {
            let path = dir.path().join(name).display().to_string();
            async move {
                let dev = Arc::new(FileDevice::open_with_capacity(&path, 4 * EXTENTS * SLOT).await.unwrap())
                    as Arc<dyn BlockDevice>;
                Slab::format_with(dev, SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System))
                    .await
                    .unwrap()
            }
        };
        let mut mgr = VolumeManager::new(SLOT);
        let source = slab("appliance.slab").await;
        let source_id = source.slab_id();
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("golden", EXTENTS * SLOT).await.unwrap();
        let g = mgr.get_volume(&golden).unwrap();
        g.write(0, &vec![0x5A; (EXTENTS * SLOT) as usize]).await.unwrap();
        g.flush().await.unwrap();
        let local = slab("local.slab").await;
        let local_id = local.slab_id();
        mgr.add_slab(local).await;

        let remaining = AtomicI64::new(-1);
        let seen = std::sync::Mutex::new(Vec::new());
        let (moved, failed) = super::flow_system_half(
            mgr.gem(),
            mgr.registry(),
            &[source_id],
            local_id,
            || {
                seen.lock().unwrap().push(remaining.load(Ordering::Relaxed));
                mgr.persist()
            },
            Some(&remaining),
        )
        .await
        .expect("the flow-over finished");
        assert_eq!((moved, failed), (EXTENTS, 0));
        assert_eq!(remaining.load(Ordering::Relaxed), 0, "done is 0");
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.first(), Some(&(EXTENTS as i64)), "the first extent moved with all of them left");
        assert!(seen.windows(2).all(|w| w[1] < w[0]), "one fewer per extent moved: {seen:?}");
    }

    /// #401: what a slow (SMR) disk is asked to do by a flow-over. The
    /// copies land as a few large writes in ascending order, not one write
    /// per extent in whatever order they finished; an extent that is all
    /// zeros is unmapped from every map naming it (a golden and its clone)
    /// rather than copied, and reads back as zeros; every other byte reads
    /// back as it was, and nothing is left on the source.
    #[tokio::test]
    async fn a_flow_over_writes_large_runs_in_disk_order_and_does_not_copy_zeros() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::drive::DriveResult;
        use crate::placement::topology::StorageTier;

        struct Recorded {
            inner: Arc<dyn BlockDevice>,
            writes: Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
        }
        #[async_trait::async_trait]
        impl BlockDevice for Recorded {
            fn id(&self) -> &crate::drive::DeviceId { self.inner.id() }
            fn capacity_bytes(&self) -> u64 { self.inner.capacity_bytes() }
            fn block_size(&self) -> u32 { self.inner.block_size() }
            fn optimal_io_size(&self) -> u32 { self.inner.optimal_io_size() }
            fn device_type(&self) -> crate::drive::DriveType { self.inner.device_type() }
            async fn read(&self, offset: u64, buf: &mut [u8]) -> DriveResult<usize> { self.inner.read(offset, buf).await }
            async fn write(&self, offset: u64, buf: &[u8]) -> DriveResult<usize> {
                self.writes.lock().unwrap().push((offset, buf.len() as u64));
                self.inner.write(offset, buf).await
            }
            async fn flush(&self) -> DriveResult<()> { self.inner.flush().await }
            async fn discard(&self, offset: u64, len: u64) -> DriveResult<()> { self.inner.discard(offset, len).await }
            async fn write_zeroes(&self, offset: u64, len: u64) -> DriveResult<()> { self.inner.write_zeroes(offset, len).await }
        }

        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 48;
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name).display().to_string();
        let format = |dev: Arc<dyn BlockDevice>| async move {
            Slab::format_with(dev, SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System)).await.unwrap()
        };
        let mut mgr = VolumeManager::new(SLOT);
        let src_dev: Arc<dyn BlockDevice> =
            Arc::new(FileDevice::open_with_capacity(&file("appliance.slab"), 4 * EXTENTS * SLOT).await.unwrap());
        let source = format(src_dev).await;
        let source_id = source.slab_id();
        mgr.add_slab(source).await;

        // Every third extent is all zeros (written, so mapped); the rest
        // carry their own index.
        let golden = mgr.create_volume_any("golden", EXTENTS * SLOT).await.unwrap();
        let g = mgr.get_volume(&golden).unwrap();
        let byte = |e: u64| if e % 3 == 0 { 0u8 } else { (e as u8).wrapping_add(1) };
        for e in 0..EXTENTS {
            g.write(e * SLOT, &vec![byte(e); SLOT as usize]).await.unwrap();
        }
        g.flush().await.unwrap();
        let clone = mgr.create_snapshot(golden, "clone").await.unwrap();
        let mapped = |m: &VolumeManager, v| {
            let gem = m.gem().clone();
            async move { gem.read().await.get_volume_map(&v).map(|m| m.extents.len()).unwrap_or(0) }
        };
        assert_eq!(mapped(&mgr, golden).await, EXTENTS as usize);

        let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let dst_dev: Arc<dyn BlockDevice> = Arc::new(Recorded {
            inner: Arc::new(FileDevice::open_with_capacity(&file("local.slab"), 4 * EXTENTS * SLOT).await.unwrap()),
            writes: writes.clone(),
        });
        let local = format(dst_dev).await;
        let (local_id, data_at) = (local.slab_id(), local.data_offset());
        mgr.add_slab(local).await;
        writes.lock().unwrap().clear();

        let (moved, failed) = super::flow_system_half(mgr.gem(), mgr.registry(), &[source_id], local_id, || mgr.persist(), None)
            .await
            .expect("the flow-over finished");
        let zeros = (0..EXTENTS).filter(|e| e % 3 == 0).count() as u64;
        assert_eq!((moved, failed), (EXTENTS, 0), "every extent moved or unmapped, none failed");

        // The copies: slot-sized or larger writes in the data region.
        let data: Vec<(u64, u64)> =
            writes.lock().unwrap().iter().copied().filter(|(at, len)| *at >= data_at && *len >= SLOT).collect();
        let copied: u64 = data.iter().map(|(_, len)| len / SLOT).sum();
        assert_eq!(copied, EXTENTS - zeros, "only the extents with data are written: {data:?}");
        assert!(data.len() <= 2, "the window's copies merged into a run or two, not {}: {data:?}", data.len());
        assert!(data.windows(2).all(|w| w[0].0 < w[1].0), "ascending: {data:?}");

        // Zeros: unmapped in the golden and in its clone, read back as zeros.
        assert_eq!(mapped(&mgr, golden).await, (EXTENTS - zeros) as usize);
        assert_eq!(mapped(&mgr, clone).await, (EXTENTS - zeros) as usize);
        for v in [golden, clone] {
            let h = mgr.get_volume(&v).unwrap();
            for e in 0..EXTENTS {
                let mut back = vec![0xEEu8; SLOT as usize];
                h.read(e * SLOT, &mut back).await.unwrap();
                assert!(back.iter().all(|b| *b == byte(e)), "volume {v:?} extent {e}");
            }
        }
        assert_eq!(super::extents_on(mgr.gem(), &[source_id]).await, 0, "nothing left on the source");
        let snap = crate::flowprogress::FLOW.snapshot().unwrap();
        assert_eq!(snap.zeroed, zeros);
        assert_eq!(snap.bytes, (EXTENTS - zeros) * SLOT);
    }

    /// #410: the pacing rule. A class is over when its p90 while moving is
    /// past its floor and past 3× its p90 without the flow-over: half the
    /// window, a pause about that long (0.25–5 s). Otherwise the window
    /// doubles back. A disk slow either way is not paced; neither is an idle
    /// node; nor a node never seen without the flow-over, below its floor.
    #[test]
    fn the_flow_over_backs_off_only_when_it_slows_the_node() {
        use std::time::Duration;
        let ms = Duration::from_millis;
        let sig = |io: Option<u64>, flush: Option<u64>, still_io: Option<u64>, still_flush: Option<u64>| super::PaceSignal {
            io: io.map(|v| (ms(v), 50)),
            flush: flush.map(|v| (ms(v), 50)),
            still_io: still_io.map(|v| (ms(v), 50)),
            still_flush: still_flush.map(|v| (ms(v), 50)),
        };
        let bounds = super::PaceBounds { on: true, io_floor: ms(25), flush_floor: ms(100), ratio: 3.0 };
        let mut p = super::FlowPace::new(64, bounds);
        assert_eq!((p.after(sig(None, None, None, None)), p.window), (Duration::ZERO, 64), "idle");
        assert!(p.reason.contains("idle"), "{}", p.reason);
        // server8's SSD: flushes of a second whether moving or not. Flat out.
        assert_eq!((p.after(sig(Some(2), Some(1000), Some(1), Some(900))), p.window), (Duration::ZERO, 64));
        assert!(!p.paced);
        // The node's flushes go from 30 ms to 400 ms while moving: back off.
        assert_eq!((p.after(sig(Some(2), Some(400), Some(1), Some(30))), p.window), (ms(400), 32));
        assert!(p.paced && p.reason.contains("flushes"), "{}", p.reason);
        // Reads too; a long one is bounded.
        assert_eq!((p.after(sig(Some(9000), None, Some(5), None)), p.window), (Duration::from_secs(5), 16));
        // Under the floor is never over, however many times the baseline.
        assert_eq!(p.after(sig(Some(20), Some(90), Some(1), Some(1))), Duration::ZERO);
        // A baseline is kept once measured: a window with none still has it.
        assert_eq!(p.after(sig(Some(2), Some(400), None, None)), ms(400), "30 ms without, as before");
        // No baseline at all: past the floor is over (and the pause measures one).
        let mut fresh = super::FlowPace::new(64, bounds);
        assert_eq!(fresh.after(sig(None, Some(300), None, None)), ms(300));
        assert!(fresh.reason.contains("not measured yet"), "{}", fresh.reason);
        // Too few requests to judge: not paced.
        let mut few = super::FlowPace::new(64, bounds);
        let thin = super::PaceSignal { flush: Some((ms(900), 2)), ..Default::default() };
        assert_eq!(few.after(thin), Duration::ZERO);
        // Back to full speed, said.
        for _ in 0..8 {
            p.after(sig(Some(2), Some(40), Some(1), Some(30)));
        }
        assert_eq!(p.window, 64);
        assert!(!p.paced);
        let r = p.report();
        assert_eq!((r.state, r.window, r.max_window), ("full", 64, 64));
        assert_eq!(r.still_flush_p90_ms, Some(30.0));
        let mut off = super::FlowPace::new(64, super::PaceBounds { on: false, ..bounds });
        assert_eq!((off.after(sig(Some(9000), Some(9000), Some(1), Some(1))), off.window), (Duration::ZERO, 64), "off");
    }

    /// #410, end to end: a destination whose flushes take 300 ms (and a node
    /// with no I/O of its own) is moved onto at full speed, with one persist
    /// for a batch of moves rather than one a window; #282's pacing on the
    /// destination's flush time held it to one extent per flush.
    #[tokio::test]
    async fn a_flow_over_runs_flat_out_onto_a_slow_flushing_disk_and_persists_in_batches() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::placement::topology::StorageTier;

        std::env::set_var("STORMBLOCK_FLOW_WINDOW", "8");
        std::env::set_var("STORMBLOCK_FLOW_BATCH", "16");
        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 64;
        let dir = tempfile::tempdir().unwrap();
        let slab = |name: &str| {
            let path = dir.path().join(name).display().to_string();
            async move {
                let dev = Arc::new(FileDevice::open_with_capacity(&path, 4 * EXTENTS * SLOT).await.unwrap())
                    as Arc<dyn BlockDevice>;
                Slab::format_with(dev, SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System))
                    .await
                    .unwrap()
            }
        };
        let mut mgr = VolumeManager::new(SLOT);
        let source = slab("appliance.slab").await;
        let source_id = source.slab_id();
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("golden", EXTENTS * SLOT).await.unwrap();
        let g = mgr.get_volume(&golden).unwrap();
        g.write(0, &vec![0x5A; (EXTENTS * SLOT) as usize]).await.unwrap();
        g.flush().await.unwrap();
        let local = slab("local.slab").await;
        let local_id = local.slab_id();
        let disk = local.device().drive_id().path;
        mgr.add_slab(local).await;

        let persists = std::sync::atomic::AtomicU64::new(0);
        let (moved, failed) = super::flow_system_half(
            mgr.gem(),
            mgr.registry(),
            &[source_id],
            local_id,
            || {
                // The destination's flush, as a slow disk's would be recorded.
                persists.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                crate::drive::flushgate::record_for_test(&disk, std::time::Duration::from_millis(300));
                mgr.persist()
            },
            None,
        )
        .await
        .expect("the flow-over finished");
        assert_eq!((moved, failed), (EXTENTS, 0), "everything moved");
        // 64 moves, 16 to a persist: 4 (not 8 windows' worth, nor 64).
        let n = persists.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(n, 4, "one persist a batch");
        let snap = crate::flowprogress::FLOW.snapshot().unwrap();
        let pace = snap.pace.expect("the pace is reported");
        assert_eq!((pace.state, pace.window, pace.pauses), ("full", 8, 0), "{pace:?}");
        assert_eq!(snap.persists, 4);
        let mut data = vec![0u8; (EXTENTS * SLOT) as usize];
        g.read(0, &mut data).await.unwrap();
        assert!(data.iter().all(|b| *b == 0x5A), "the golden reads as it was");
    }

    /// #410, end to end: a node whose flushes go from a few ms without the
    /// flow-over to 400 ms with it is given way to: the flow-over backs off
    /// (smaller windows, pauses, said in health) and still moves everything.
    #[tokio::test]
    async fn a_flow_over_backs_off_when_the_node_is_slower_for_it() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::fglat::{record_for_test, Class};
        use crate::placement::topology::StorageTier;
        use std::time::Duration;

        std::env::set_var("STORMBLOCK_FLOW_WINDOW", "8");
        std::env::set_var("STORMBLOCK_FLOW_BATCH", "8");
        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 32;
        let dir = tempfile::tempdir().unwrap();
        let slab = |name: &str| {
            let path = dir.path().join(name).display().to_string();
            async move {
                let dev = Arc::new(FileDevice::open_with_capacity(&path, 4 * EXTENTS * SLOT).await.unwrap())
                    as Arc<dyn BlockDevice>;
                Slab::format_with(dev, SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System))
                    .await
                    .unwrap()
            }
        };
        let mut mgr = VolumeManager::new(SLOT);
        let source = slab("appliance.slab").await;
        let source_id = source.slab_id();
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("golden", EXTENTS * SLOT).await.unwrap();
        let g = mgr.get_volume(&golden).unwrap();
        g.write(0, &vec![0x5A; (EXTENTS * SLOT) as usize]).await.unwrap();
        g.flush().await.unwrap();
        let local = slab("local.slab").await;
        let local_id = local.slab_id();
        mgr.add_slab(local).await;

        // The node without the flow-over: 5 ms flushes.
        record_for_test(Class::Flush, false, Duration::from_millis(5), 20);
        let t = std::time::Instant::now();
        let (moved, failed) = super::flow_system_half(
            mgr.gem(),
            mgr.registry(),
            &[source_id],
            local_id,
            || {
                // While it moves: the node's fsyncs take 400 ms.
                record_for_test(Class::Flush, true, Duration::from_millis(400), 20);
                mgr.persist()
            },
            None,
        )
        .await
        .expect("the flow-over finished");
        assert_eq!((moved, failed), (EXTENTS, 0), "everything moved");
        let pace = crate::flowprogress::FLOW.snapshot().unwrap().pace.expect("the pace is reported");
        assert!(pace.pauses >= 2, "{pace:?}");
        assert!(pace.window < 8, "the window shrank: {pace:?}");
        assert!(pace.reason.contains("flushes"), "{pace:?}");
        assert_eq!(pace.still_flush_p90_ms.map(|v| v.round() as u64), Some(5), "{pace:?}");
        assert!(t.elapsed() >= Duration::from_millis(800), "it paused: {:?}", t.elapsed());
    }

    /// #411: what the node reads from the appliance moves first. Extents
    /// 20–23 of a golden are read while it is still on the appliance; with
    /// windows of 4 the first window is those four, and health counts them.
    #[tokio::test]
    async fn the_extents_the_node_reads_from_the_appliance_move_first() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::placement::topology::StorageTier;
        std::env::set_var("STORMBLOCK_FLOW_WINDOW", "4");
        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 32;
        let dir = tempfile::tempdir().unwrap();
        let slab = |name: &str| {
            let path = dir.path().join(name).display().to_string();
            async move {
                let dev = Arc::new(FileDevice::open_with_capacity(&path, 4 * EXTENTS * SLOT).await.unwrap())
                    as Arc<dyn BlockDevice>;
                Slab::format_with(dev, SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System))
                    .await
                    .unwrap()
            }
        };
        let mut mgr = VolumeManager::new(SLOT);
        let source = slab("appliance.slab").await;
        let source_id = source.slab_id();
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("golden", EXTENTS * SLOT).await.unwrap();
        let g = mgr.get_volume(&golden).unwrap();
        g.write(0, &vec![0x5A; (EXTENTS * SLOT) as usize]).await.unwrap();
        g.flush().await.unwrap();
        let local = slab("local.slab").await;
        let local_id = local.slab_id();
        mgr.add_slab(local).await;

        crate::flowhot::set_sources(&[source_id]);
        let mut buf = vec![0u8; 4096];
        for e in 20..24u64 {
            for _ in 0..3 {
                g.read(e * SLOT, &mut buf).await.unwrap();
            }
        }
        let hot: std::collections::HashSet<_> = {
            let gem = mgr.gem().read().await;
            (20..24u64).map(|e| gem.lookup(golden, e).unwrap().primary()).collect()
        };
        assert_eq!(crate::flowhot::hits().len(), 4, "four slots read from the appliance");

        let held = super::FlowHeld::default();
        let (moved, failed) = super::flow_slabs_held(
            mgr.gem(),
            mgr.registry(),
            &[source_id],
            local_id,
            || mgr.persist(),
            None,
            0,
            Some(&held),
        )
        .await
        .expect("the flow-over finished");
        assert_eq!((moved, failed), (EXTENTS, 0));
        let first: std::collections::HashSet<_> = held.moved.lock().unwrap()[..4].iter().map(|(src, _)| *src).collect();
        assert_eq!(first, hot, "the first window is what the node read");
        assert_eq!(crate::flowprogress::FLOW.snapshot().unwrap().hot_moved, 4);

        // And what the boot counted reaches its successor's flow-over.
        let file = dir.path().join("hot-extents.json");
        assert_eq!(crate::flowhot::save(&file).unwrap(), 4);
        let saved: Vec<(crate::volume::gem::Leg, u32)> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert!(saved.iter().all(|(l, n)| hot.contains(l) && *n == 3), "{saved:?}");
    }

    /// A drive that hands back a flipped byte at `bad` whatever was written
    /// there (#412: a faulty disk or path).
    struct Flipping {
        inner: Arc<dyn BlockDevice>,
        bad: std::sync::atomic::AtomicU64,
        /// Every read takes this long (a far appliance).
        delay_ms: std::sync::atomic::AtomicU64,
        /// A read over this byte fails (a bad sector, #544).
        unreadable: std::sync::atomic::AtomicU64,
        /// Every read: where, how long.
        reads: std::sync::Mutex<Vec<(u64, u64)>>,
    }

    #[async_trait::async_trait]
    impl BlockDevice for Flipping {
        fn id(&self) -> &crate::drive::DeviceId {
            self.inner.id()
        }
        fn drive_id(&self) -> crate::drive::DeviceId {
            self.inner.drive_id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.inner.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.inner.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.inner.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            let d = self.delay_ms.load(std::sync::atomic::Ordering::Relaxed);
            if d > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(d)).await;
            }
            self.reads.lock().unwrap().push((offset, buf.len() as u64));
            let sector = self.unreadable.load(std::sync::atomic::Ordering::Relaxed);
            if sector != u64::MAX && sector >= offset && sector < offset + buf.len() as u64 {
                return Err(std::io::Error::other("a bad sector").into());
            }
            let n = self.inner.read(offset, buf).await?;
            let bad = self.bad.load(std::sync::atomic::Ordering::Relaxed);
            if bad != u64::MAX && bad >= offset && bad < offset + buf.len() as u64 {
                buf[(bad - offset) as usize] ^= 0xFF;
            }
            Ok(n)
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            self.inner.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.inner.discard(offset, len).await
        }
        fn smart_status(&self) -> crate::drive::DriveResult<crate::drive::SmartData> {
            self.inner.smart_status()
        }
    }

    /// A golden of `EXTENTS` extents and a clone that wrote one of its own,
    /// flowed from an appliance slab onto a local one with the sources held
    /// (#412). The manager, the held moves, the local slab, its device.
    async fn flowed_for_validation(
        dir: &std::path::Path,
        flipping: bool,
    ) -> (VolumeManager, super::FlowHeld, crate::drive::slab::SlabId, Arc<Flipping>, crate::volume::VolumeId) {
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::placement::topology::StorageTier;
        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 16;
        let open = |name: &str| {
            let path = dir.join(name).display().to_string();
            async move {
                Arc::new(FileDevice::open_with_capacity(&path, 4 * EXTENTS * SLOT).await.unwrap()) as Arc<dyn BlockDevice>
            }
        };
        let fmt = || SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System);
        let mut mgr = VolumeManager::new(SLOT);
        let src_dev = Arc::new(Flipping {
            inner: open("appliance.slab").await,
            bad: u64::MAX.into(),
            delay_ms: 0.into(),
            unreadable: u64::MAX.into(),
            reads: Default::default(),
        });
        let source = Slab::format_with(src_dev.clone() as Arc<dyn BlockDevice>, fmt()).await.unwrap();
        let source_id = source.slab_id();
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("golden", EXTENTS * SLOT).await.unwrap();
        let g = mgr.get_volume(&golden).unwrap();
        let content: Vec<u8> = (0..EXTENTS * SLOT).map(|i| (i % 251) as u8).collect();
        g.write(0, &content).await.unwrap();
        g.flush().await.unwrap();
        mgr.seal_volume(golden, None).await.unwrap();
        let clone = mgr.create_snapshot(golden, "svc").await.unwrap();
        let c = mgr.get_volume(&clone).unwrap();
        c.write(0, &[7u8; 4096]).await.unwrap();
        c.flush().await.unwrap();
        let dev = Arc::new(Flipping {
            inner: open("local.slab").await,
            bad: u64::MAX.into(),
            delay_ms: 0.into(),
            unreadable: u64::MAX.into(),
            reads: Default::default(),
        });
        let local = Slab::format_with(dev.clone() as Arc<dyn BlockDevice>, fmt()).await.unwrap();
        let local_id = local.slab_id();
        mgr.add_slab(local).await;
        let held = super::FlowHeld::default();
        let (moved, failed) = super::flow_slabs_held(
            mgr.gem(),
            mgr.registry(),
            &[source_id],
            local_id,
            || mgr.persist(),
            None,
            0,
            Some(&held),
        )
        .await
        .expect("the flow-over finished");
        assert_eq!((moved, failed), (EXTENTS + 1, 0), "the golden's extents and the clone's own one");
        assert_eq!(held.moved.lock().unwrap().len() as u64, EXTENTS + 1);
        // Held: nothing freed on the source yet.
        let used = mgr.registry().read().await.get(&source_id).unwrap().allocated_slots();
        assert_eq!(used, EXTENTS + 1, "the source slots are kept until the validation passes");
        let _ = flipping;
        *SOURCE_DEV.lock().unwrap() = Some(src_dev);
        (mgr, held, local_id, dev, golden)
    }

    /// #544: the validation asks a spinning disk for what it holds in order,
    /// neighbours in one read, however the flow-over listed them.
    #[tokio::test]
    async fn the_validation_reads_the_disk_in_order_and_merges_neighbours() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        let dir = tempfile::tempdir().unwrap();
        let (mgr, held, local_id, dev, _golden) = flowed_for_validation(dir.path(), false).await;
        held.moved.lock().unwrap().reverse();
        let (data_at, slot) = {
            let r = mgr.registry().read().await;
            let s = r.get(&local_id).unwrap();
            (s.data_offset(), s.slot_size())
        };
        dev.reads.lock().unwrap().clear();
        let v = super::validate_flow(mgr.gem(), mgr.registry(), &held, &sealed_of(&mgr)).await;
        assert_eq!((v.validated, v.mismatched, v.skipped), (16, 0, 1), "{v:?}");
        let reads: Vec<(u64, u64)> = dev.reads.lock().unwrap().iter().copied().filter(|(at, _)| *at >= data_at).collect();
        assert!(reads.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0), "in disk order: {reads:?}");
        assert_eq!(reads.iter().map(|(_, n)| n).sum::<u64>(), 16 * slot, "each checked extent read once: {reads:?}");
        assert!(reads.len() <= 2, "neighbours in one read (the slot skipped splits them at most once): {reads:?}");
    }

    /// #544: what makes a read: neighbours on one slab, up to the bound.
    #[test]
    fn a_validation_run_is_neighbours_on_one_slab_up_to_its_bound() {
        use crate::drive::slab::SlabId;
        use crate::volume::gem::Leg;
        let (a, b) = (SlabId(uuid::Uuid::from_u128(1)), SlabId(uuid::Uuid::from_u128(2)));
        let leg = |slab_id, slot_idx| Leg { slab_id, slot_idx };
        let item = |slab, slot| (leg(a, 1000 + slot), leg(slab, slot));
        let shape = |items: Vec<_>, max| -> Vec<Vec<u64>> {
            super::validation_runs(items, |_| 10, max)
                .into_iter()
                .map(|r| r.into_iter().map(|(_, d): (Leg, Leg)| d.slot_idx).collect())
                .collect()
        };
        assert_eq!(shape(vec![item(a, 0), item(a, 1), item(a, 2)], 100), vec![vec![0, 1, 2]]);
        assert_eq!(shape(vec![item(a, 0), item(a, 2), item(a, 3)], 100), vec![vec![0], vec![2, 3]], "a gap");
        assert_eq!(shape(vec![item(a, 0), item(b, 1)], 100), vec![vec![0], vec![1]], "another slab");
        assert_eq!(shape(vec![item(a, 0), item(a, 1), item(a, 2)], 20), vec![vec![0, 1], vec![2]], "the bound");
        assert_eq!(shape(vec![item(a, 0), item(a, 1)], 5), vec![vec![0], vec![1]], "a slot past the bound is alone");
    }

    /// #544: a read of many extents that fails costs only the extent with the
    /// bad sector: the rest are checked alone and pass, and that one is named.
    #[tokio::test]
    async fn a_bad_sector_in_a_merged_read_costs_only_its_extent() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        let dir = tempfile::tempdir().unwrap();
        let (mgr, held, local_id, dev, _golden) = flowed_for_validation(dir.path(), false).await;
        let (_, dest) = *held.moved.lock().unwrap().iter().find(|(src, _)| src.slot_idx == 3).expect("a moved slot");
        let off = {
            let r = mgr.registry().read().await;
            let s = r.get(&local_id).unwrap();
            s.data_offset() + dest.slot_idx * s.slot_size()
        };
        dev.unreadable.store(off + 100, std::sync::atomic::Ordering::Relaxed);
        let v = super::validate_flow(mgr.gem(), mgr.registry(), &held, &sealed_of(&mgr)).await;
        assert_eq!((v.validated, v.mismatched, v.repaired, v.skipped), (15, 1, 0, 1), "{v:?}");
        assert_eq!(v.unrepaired.len(), 1);
        assert_eq!(v.unrepaired[0].1, dest, "the extent with the bad sector");
        assert!(v.unrepaired[0].2.contains("reading it back"), "{}", v.unrepaired[0].2);
    }

    /// The appliance's drive of the last [`flowed_for_validation`], to slow.
    static SOURCE_DEV: std::sync::Mutex<Option<Arc<Flipping>>> = std::sync::Mutex::new(None);

    fn sealed_of(mgr: &VolumeManager) -> std::collections::HashSet<crate::volume::VolumeId> {
        mgr.volume_ids().into_iter().filter(|id| mgr.is_sealed(id)).collect()
    }

    /// #412: a byte flipped on the local disk after the flow-over is caught
    /// by the validation and written again from the appliance; the clone's
    /// own extent (written since: not comparable) is skipped; the held
    /// source slots are freed only after it passes.
    #[tokio::test]
    async fn the_validation_catches_a_flipped_byte_and_repairs_it_from_the_appliance() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        let dir = tempfile::tempdir().unwrap();
        let (mgr, held, local_id, dev, golden) = flowed_for_validation(dir.path(), false).await;
        // A byte of a golden's slot changes on the disk.
        let (_, dest) = *held
            .moved
            .lock()
            .unwrap()
            .iter()
            .find(|(src, _)| src.slot_idx == 3)
            .expect("a moved slot");
        let (off, slot) = {
            let r = mgr.registry().read().await;
            let s = r.get(&local_id).unwrap();
            (s.data_offset() + dest.slot_idx * s.slot_size(), s.slot_size())
        };
        let mut b = vec![0u8; 1];
        dev.inner.read(off + 100, &mut b).await.unwrap();
        b[0] ^= 0x5A;
        dev.inner.write(off + 100, &b).await.unwrap();

        let v = super::validate_flow(mgr.gem(), mgr.registry(), &held, &sealed_of(&mgr)).await;
        assert_eq!((v.validated, v.mismatched, v.repaired, v.skipped), (16, 1, 1, 1), "{v:?}");
        assert!(v.unrepaired.is_empty());
        assert_eq!(v.bytes, 16 * slot);
        let report = crate::flowprogress::FLOW.snapshot().unwrap().validation.unwrap();
        assert_eq!((report.state, report.repaired, report.total), ("passed", 1, 16));
        // What the golden reads is what was written.
        let g = mgr.get_volume(&golden).unwrap();
        let mut back = vec![0u8; (16 * slot) as usize];
        g.read(0, &mut back).await.unwrap();
        assert!(back.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8), "the golden reads as written");
        // Then the sources go.
        let freed = super::free_held(mgr.registry(), &held).await;
        assert_eq!(freed, 17);
    }

    /// A drive that acknowledges a write it did not make (#490): the first
    /// write of at least `big` bytes lands with one byte changed. Counts the
    /// reads of at least `big` bytes (a read-back of a copy is one).
    struct Lying {
        inner: Arc<dyn BlockDevice>,
        big: u64,
        lie: std::sync::atomic::AtomicBool,
        big_reads: std::sync::atomic::AtomicU64,
    }

    #[async_trait::async_trait]
    impl BlockDevice for Lying {
        fn id(&self) -> &crate::drive::DeviceId {
            self.inner.id()
        }
        fn drive_id(&self) -> crate::drive::DeviceId {
            self.inner.drive_id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.inner.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.inner.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.inner.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            if buf.len() as u64 >= self.big {
                self.big_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            if buf.len() as u64 >= self.big && self.lie.swap(false, std::sync::atomic::Ordering::Relaxed) {
                let mut wrong = buf.to_vec();
                wrong[100] ^= 0x5A;
                self.inner.write(offset, &wrong).await?;
                return Ok(buf.len());
            }
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            self.inner.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.inner.discard(offset, len).await
        }
        fn discard_granularity(&self) -> u32 {
            self.inner.discard_granularity()
        }
    }

    /// The appliance's slab with a sealed golden of 16 extents, and a local
    /// slab on `dest`, for #490's read-back tests.
    async fn golden_and_dest(
        dir: &std::path::Path,
        dest: impl FnOnce(Arc<dyn BlockDevice>) -> Arc<dyn BlockDevice>,
    ) -> (VolumeManager, crate::drive::slab::SlabId, crate::drive::slab::SlabId, crate::volume::VolumeId) {
        golden_on_and_dest(dir, |d| d, dest).await
    }

    /// [`golden_and_dest`], with the appliance's device wrapped too.
    async fn golden_on_and_dest(
        dir: &std::path::Path,
        appliance: impl FnOnce(Arc<dyn BlockDevice>) -> Arc<dyn BlockDevice>,
        dest: impl FnOnce(Arc<dyn BlockDevice>) -> Arc<dyn BlockDevice>,
    ) -> (VolumeManager, crate::drive::slab::SlabId, crate::drive::slab::SlabId, crate::volume::VolumeId) {
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::placement::topology::StorageTier;
        const SLOT: u64 = 64 * 1024;
        let open = |name: &str| {
            let path = dir.join(name).display().to_string();
            async move { Arc::new(FileDevice::open_with_capacity(&path, 64 * SLOT).await.unwrap()) as Arc<dyn BlockDevice> }
        };
        let fmt = || SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System);
        let mut mgr = VolumeManager::new(SLOT);
        let source = Slab::format_with(appliance(open("appliance.slab").await), fmt()).await.unwrap();
        let source_id = source.slab_id();
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("golden", 16 * SLOT).await.unwrap();
        let g = mgr.get_volume(&golden).unwrap();
        let content: Vec<u8> = (0..16 * SLOT).map(|i| (i % 251) as u8).collect();
        g.write(0, &content).await.unwrap();
        g.flush().await.unwrap();
        mgr.seal_volume(golden, None).await.unwrap();
        let local = Slab::format_with(dest(open("local.slab").await), fmt()).await.unwrap();
        let local_id = local.slab_id();
        mgr.add_slab(local).await;
        (mgr, source_id, local_id, golden)
    }

    /// An appliance a round trip away, once `ms` is set.
    struct AfarAppliance {
        inner: Arc<dyn BlockDevice>,
        ms: Arc<std::sync::atomic::AtomicU64>,
    }

    impl AfarAppliance {
        async fn trip(&self) {
            let ms = self.ms.load(std::sync::atomic::Ordering::Relaxed);
            if ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
        }
    }

    #[async_trait::async_trait]
    impl BlockDevice for AfarAppliance {
        fn id(&self) -> &crate::drive::DeviceId {
            self.inner.id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.inner.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.inner.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.inner.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            self.trip().await;
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            self.trip().await;
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            self.trip().await;
            self.inner.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.trip().await;
            self.inner.discard(offset, len).await
        }
    }

    /// #521: pvetest1 12.66, right after a validation: `the slab registry
    /// (write) was held 18.7s by the flow-over`, 47 waiting, `GET /volumes`
    /// 18.5 s. Letting go of ~3,300 source slots made its round trips to forge
    /// (table entry, discard) one slot at a time with the registry held, and
    /// every volume's I/O and every API call read the registry. A reader now
    /// waits for one batch's table write, whatever the slots' round trips add
    /// up to; and every slot is still let go, on the device too.
    #[tokio::test]
    async fn letting_go_of_a_flow_overs_sources_keeps_no_reader_waiting() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        const TRIP_MS: u64 = 50;
        let dir = tempfile::tempdir().unwrap();
        let ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let m2 = ms.clone();
        let (mgr, source_id, local_id, _golden) = golden_on_and_dest(
            dir.path(),
            move |inner| Arc::new(AfarAppliance { inner, ms: m2 }) as Arc<dyn BlockDevice>,
            |d| d,
        )
        .await;
        let held = super::FlowHeld::default();
        let (moved, failed) = super::flow_slabs_held(
            mgr.gem(), mgr.registry(), &[source_id], local_id, || mgr.persist(), None, 0, Some(&held),
        )
        .await
        .expect("the flow-over finished");
        assert_eq!((moved, failed), (16, 0));

        ms.store(TRIP_MS, std::sync::atomic::Ordering::Relaxed);
        let done = std::sync::atomic::AtomicBool::new(false);
        let reader = async {
            let mut worst = std::time::Duration::ZERO;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let asked = std::time::Instant::now();
                drop(mgr.registry().read().await);
                worst = worst.max(asked.elapsed());
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            worst
        };
        let letting_go = async {
            let freed = super::free_held(mgr.registry(), &held).await;
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            freed
        };
        let (freed, worst) = tokio::join!(letting_go, reader);
        assert_eq!(freed, 16, "every source let go");
        // One slot at a time: 16 × (table entry + discard) = at least 1.6 s.
        assert!(worst < std::time::Duration::from_millis(800), "a reader waited {worst:?}");
        assert_eq!(mgr.registry().read().await.get(&source_id).unwrap().allocated_slots(), 0);
    }

    /// #490 (decided A): a flow-over whose sources are held for #412's
    /// validation writes its copies without reading them back. A drive that
    /// acknowledges a write it did not make is then not caught at the copy
    /// but by the validation, which repairs the extent from the appliance
    /// before any source is let go: the golden reads as written throughout
    /// what the node is left with.
    #[tokio::test]
    async fn a_held_flow_over_skips_the_read_back_and_the_validation_catches_a_lying_drive() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        const SLOT: u64 = 64 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let lying = std::sync::Arc::new(std::sync::Mutex::new(None::<Arc<Lying>>));
        let l2 = lying.clone();
        let (mgr, source_id, local_id, golden) = golden_and_dest(dir.path(), move |inner| {
            let d = Arc::new(Lying { inner, big: SLOT, lie: true.into(), big_reads: 0.into() });
            *l2.lock().unwrap() = Some(d.clone());
            d as Arc<dyn BlockDevice>
        })
        .await;
        let dev = lying.lock().unwrap().clone().unwrap();
        let held = super::FlowHeld::default();
        let (moved, failed) = super::flow_slabs_held(
            mgr.gem(), mgr.registry(), &[source_id], local_id, || mgr.persist(), None, 0, Some(&held),
        )
        .await
        .expect("the flow-over finished");
        assert_eq!((moved, failed), (16, 0), "the lie is not seen at the copy");
        assert!(!dev.lie.load(std::sync::atomic::Ordering::Relaxed), "the drive lied once");
        assert_eq!(dev.big_reads.load(std::sync::atomic::Ordering::Relaxed), 0, "no copy read back");
        assert_eq!(
            mgr.registry().read().await.get(&source_id).unwrap().allocated_slots(),
            16,
            "every source held until the validation"
        );

        let v = super::validate_flow(mgr.gem(), mgr.registry(), &held, &sealed_of(&mgr)).await;
        assert_eq!((v.validated, v.mismatched, v.repaired), (16, 1, 1), "{v:?}");
        assert!(v.unrepaired.is_empty(), "{v:?}");
        let g = mgr.get_volume(&golden).unwrap();
        let mut back = vec![0u8; (16 * SLOT) as usize];
        g.read(0, &mut back).await.unwrap();
        assert!(back.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8), "the golden reads as written");
        assert_eq!(super::free_held(mgr.registry(), &held).await, 16, "the sources go once it passed");
    }

    /// #490: without a hold (no validation follows), every copy is read back
    /// as it is written (#239), and a lying drive's copy fails at the move.
    #[tokio::test]
    async fn a_flow_over_without_a_validation_reads_every_copy_back() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        const SLOT: u64 = 64 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let lying = std::sync::Arc::new(std::sync::Mutex::new(None::<Arc<Lying>>));
        let l2 = lying.clone();
        let (mgr, source_id, local_id, _golden) = golden_and_dest(dir.path(), move |inner| {
            let d = Arc::new(Lying { inner, big: SLOT, lie: true.into(), big_reads: 0.into() });
            *l2.lock().unwrap() = Some(d.clone());
            d as Arc<dyn BlockDevice>
        })
        .await;
        let dev = lying.lock().unwrap().clone().unwrap();
        let r = super::flow_slabs_held(mgr.gem(), mgr.registry(), &[source_id], local_id, || mgr.persist(), None, 0, None).await;
        assert!(dev.big_reads.load(std::sync::atomic::Ordering::Relaxed) > 0, "the copies were read back");
        let (moved, failed) = r.expect("the flow-over finished");
        // The lie fails its run at the read-back (every extent of it), and
        // the next pass moves them.
        assert_eq!(moved, 16);
        assert!(failed >= 1, "the lying copy failed at the read-back");
        let g = mgr.get_volume(&_golden).unwrap();
        let mut back = vec![0u8; (16 * SLOT) as usize];
        g.read(0, &mut back).await.unwrap();
        assert!(back.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8), "the golden reads as written");
    }

    /// #412: a power cut during the validation lets go of nothing: the
    /// appliance's slots are all still held and the validation is not
    /// passed, so nothing that follows it (local boot, the install report)
    /// has happened. Run again (the next boot's), it passes, and only then
    /// are the sources freed.
    #[tokio::test]
    async fn a_cut_during_the_validation_lets_go_of_nothing() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        std::env::set_var("STORMBLOCK_FLOW_WINDOW", "2");
        std::env::set_var("STORMBLOCK_FLOW_PARALLEL", "1");
        let dir = tempfile::tempdir().unwrap();
        let (mgr, held, _local_id, _dev, _golden) = flowed_for_validation(dir.path(), false).await;
        let source_id = held.moved.lock().unwrap()[0].0.slab_id;
        let src_dev = SOURCE_DEV.lock().unwrap().clone().unwrap();
        src_dev.delay_ms.store(40, std::sync::atomic::Ordering::Relaxed);
        let sealed = sealed_of(&mgr);
        let cut = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            super::settle_flow(mgr.gem(), mgr.registry(), &held, &sealed, "local.slab", || mgr.persist()),
        )
        .await;
        assert!(cut.is_err(), "cut part-way");
        let report = crate::flowprogress::FLOW.snapshot().unwrap().validation.unwrap();
        assert_eq!(report.state, "running", "not passed: {report:?}");
        assert!(report.validated > 0 && report.validated < report.total, "part-way: {report:?}");
        assert_eq!(
            mgr.registry().read().await.get(&source_id).unwrap().allocated_slots(),
            17,
            "every source slot still held"
        );
        src_dev.delay_ms.store(0, std::sync::atomic::Ordering::Relaxed);
        let v = super::settle_flow(mgr.gem(), mgr.registry(), &held, &sealed, "local.slab", || mgr.persist())
            .await
            .expect("it passes when run again");
        assert_eq!(v.validated, 16);
        assert_eq!(crate::flowprogress::FLOW.snapshot().unwrap().validation.unwrap().state, "passed");
        assert_eq!(mgr.registry().read().await.get(&source_id).unwrap().allocated_slots(), 0, "let go once passed");
    }

    /// #412: a drive that keeps reading back a wrong byte is FlowOverCorrupt:
    /// the extent fails after every rewrite, its maps are pointed back at the
    /// appliance's slot, and the volume reads right (from there).
    #[tokio::test]
    async fn a_drive_that_does_not_keep_what_it_is_given_is_corrupt_and_read_from_the_appliance() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        let dir = tempfile::tempdir().unwrap();
        let (mgr, held, local_id, dev, golden) = flowed_for_validation(dir.path(), true).await;
        let (src, dest) = *held.moved.lock().unwrap().iter().find(|(s, _)| s.slot_idx == 5).unwrap();
        let off = {
            let r = mgr.registry().read().await;
            let s = r.get(&local_id).unwrap();
            s.data_offset() + dest.slot_idx * s.slot_size()
        };
        dev.bad.store(off + 777, std::sync::atomic::Ordering::Relaxed);

        let v = super::validate_flow(mgr.gem(), mgr.registry(), &held, &sealed_of(&mgr)).await;
        assert_eq!(v.unrepaired.len(), 1, "{v:?}");
        assert_eq!((v.unrepaired[0].0, v.unrepaired[0].1), (src, dest));
        assert!(v.unrepaired[0].2.contains("rewrites"), "{}", v.unrepaired[0].2);
        assert_eq!(crate::flowprogress::FLOW.snapshot().unwrap().validation.unwrap().state, "corrupt");
        let n = super::revert_to_sources(mgr.gem(), &v.unrepaired).await;
        assert!(n >= 1, "the golden's map (and its clone's) point at the appliance again: {n}");
        // The golden reads right: that extent comes from the appliance.
        let g = mgr.get_volume(&golden).unwrap();
        let mut back = vec![0u8; 64 * 1024 * 16];
        g.read(0, &mut back).await.unwrap();
        assert!(back.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8), "read from the appliance, correct");
    }

    /// The background flow-over moves a golden's slots while a clone of it
    /// is written and read (#239): what cni-bin went through on 11.56 while
    /// Cilium filled it. Every write must be there afterwards and the golden
    /// must read as it was, throughout.
    ///
    /// `FENCE_OFF_239=1` runs it without the slot fence, to see the race it
    /// closes (expected to fail then; not part of the routine check).
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn the_flow_over_moves_a_live_clone_without_losing_a_byte() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::placement::topology::StorageTier;

        if std::env::var("FENCE_OFF_239").is_ok() {
            crate::volume::fence::OFF.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 1024;
        const BLOCK: usize = 4096;
        let dir = tempfile::tempdir().unwrap();
        let slab = |name: &str, remote: bool| {
            let path = dir.path().join(name).display().to_string();
            async move {
                let mut dev = Arc::new(
                    FileDevice::open_with_capacity(&path, 3 * EXTENTS * SLOT).await.unwrap(),
                ) as Arc<dyn BlockDevice>;
                if remote {
                    let gate = Arc::new(Gate::default());
                    gate.jitter.store(true, std::sync::atomic::Ordering::Relaxed);
                    dev = Arc::new(Remote(dev, gate));
                }
                Slab::format_with(dev, SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System))
                    .await
                    .unwrap()
            }
        };

        // The appliance's system slab, holding a golden and its clone.
        let mut mgr = VolumeManager::new(SLOT);
        let source = slab("appliance.slab", true).await;
        let source_id = source.slab_id();
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("cni-bin.golden", EXTENTS * SLOT).await.unwrap();
        let mut seed = 0x239u64;
        let mut content = vec![0u8; (EXTENTS * SLOT) as usize];
        for c in content.chunks_mut(8) {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            c.copy_from_slice(&seed.to_le_bytes());
        }
        let g = mgr.get_volume(&golden).unwrap();
        g.write(0, &content).await.unwrap();
        g.flush().await.unwrap();
        mgr.seal_volume(golden, None).await.unwrap();
        let clone = mgr.create_snapshot(golden, "cni-bin").await.unwrap();
        // The local disk's system slab, laid by the install.
        let local = slab("local.slab", false).await;
        let local_id = local.slab_id();
        mgr.add_slab(local).await;

        let content = Arc::new(content);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bad = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        // Writers, each on its own blocks of the clone, keeping what they
        // wrote; readers of the golden, which must never change.
        let mut writers = Vec::new();
        for w in 0..8u64 {
            let vol = mgr.get_volume(&clone).unwrap();
            let stop = stop.clone();
            writers.push(tokio::spawn(async move {
                let mut mine: std::collections::HashMap<u64, u8> = Default::default();
                let blocks = EXTENTS * SLOT / BLOCK as u64;
                let mut x = 0x9E37_79B9u64 ^ w;
                let mut n = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || n < 256 {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    // Block b belongs to writer b % 8.
                    let b = ((x >> 33) % (blocks / 8)) * 8 + w;
                    let tag = (n % 250) as u8 + 1;
                    vol.write(b * BLOCK as u64, &vec![tag; BLOCK]).await.unwrap();
                    mine.insert(b, tag);
                    n += 1;
                }
                mine
            }));
        }
        let mut readers = Vec::new();
        for r in 0..4u64 {
            let vol = mgr.get_volume(&golden).unwrap();
            let (stop, content, bad) = (stop.clone(), content.clone(), bad.clone());
            readers.push(tokio::spawn(async move {
                let mut x = 0xC0FFEEu64 ^ r;
                let mut buf = vec![0u8; BLOCK];
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let off = ((x >> 33) % (EXTENTS * SLOT / BLOCK as u64)) * BLOCK as u64;
                    vol.read(off, &mut buf).await.unwrap();
                    if buf[..] != content[off as usize..off as usize + BLOCK] {
                        bad.lock().unwrap().push(format!("the golden read wrong at byte {off}"));
                    }
                }
            }));
        }

        let flowed = super::flow_system_half(
            mgr.gem(),
            mgr.registry(),
            &[source_id],
            local_id,
            || mgr.persist(),
            None,
        )
        .await;
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut wrote = std::collections::HashMap::new();
        for w in writers {
            wrote.extend(w.await.unwrap());
        }
        for r in readers {
            r.await.unwrap();
        }
        let (moved, failed) = flowed.expect("the flow-over finished");
        assert_eq!(failed, 0);
        assert!(moved >= EXTENTS, "moved {moved}");
        {
            let g = mgr.gem().read().await;
            let left: Vec<String> = g
                .slab_extents(source_id)
                .into_iter()
                .map(|(v, x, l)| {
                    let who = if v == golden { "golden" } else if v == clone { "clone" } else { "other" };
                    format!("{who}/{x} {:?} refs {} gen {} (golden maps {:?}, clone maps {:?})", l.legs().collect::<Vec<_>>(), l.ref_count, l.generation,
                        g.lookup(golden, x).map(|l| l.primary()), g.lookup(clone, x).map(|l| l.primary()))
                })
                .collect();
            assert!(left.is_empty(), "all moved; left on the source: {left:#?}");
        }

        // The clone: the golden, with every write on top.
        let mut want = (*content).clone();
        for (b, tag) in &wrote {
            let at = *b as usize * BLOCK;
            want[at..at + BLOCK].fill(*tag);
        }
        let mut got = vec![0u8; want.len()];
        mgr.get_volume(&clone).unwrap().read(0, &mut got).await.unwrap();
        let mut bad = bad.lock().unwrap().clone();
        bad.truncate(8);
        for (i, (a, b)) in want.chunks(BLOCK).zip(got.chunks(BLOCK)).enumerate() {
            if a != b {
                bad.push(format!(
                    "the clone's block {i} (extent {}) reads {} where {} was expected",
                    i as u64 * BLOCK as u64 / SLOT,
                    if b.iter().all(|&v| v == 0) { "zeros".to_string() } else { format!("{:#04x}..", b[0]) },
                    if wrote.contains_key(&(i as u64)) { "a write" } else { "the golden" },
                ));
                if bad.len() > 24 {
                    break;
                }
            }
        }
        let mut gold = vec![0u8; content.len()];
        mgr.get_volume(&golden).unwrap().read(0, &mut gold).await.unwrap();
        if gold[..] != content[..] {
            bad.push("the golden changed".into());
        }
        assert!(bad.is_empty(), "{} writes; {}", wrote.len(), bad.join("\n"));
    }

    /// The interleaving itself, made to happen (#239): an I/O finds its slot
    /// in the map and is held inside the device read; the flow-over moves
    /// that slot and frees it — a discard, zeros — and then the I/O reads.
    /// A read of the golden and a copy-on-write of the clone, both.
    ///
    /// With the fence the move waits for the I/O, and both read the golden's
    /// bytes. `FENCE_OFF_239=1` shows what it did before: zeros.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_io_that_found_its_slot_before_a_move_reads_what_was_there() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use crate::drive::filedev::FileDevice;
        use crate::drive::slab::{Slab, SlabFormat, SlabRole};
        use crate::placement::topology::StorageTier;

        if std::env::var("FENCE_OFF_239").is_ok() {
            crate::volume::fence::OFF.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        const SLOT: u64 = 64 * 1024;
        const EXTENTS: u64 = 16;
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Gate::default());
        let open = |name: &str| {
            let path = dir.path().join(name).display().to_string();
            async move {
                Arc::new(FileDevice::open_with_capacity(&path, 4 * EXTENTS * SLOT).await.unwrap())
                    as Arc<dyn BlockDevice>
            }
        };
        let fmt = || SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System);
        let remote = Arc::new(Remote(open("appliance.slab").await, gate.clone())) as Arc<dyn BlockDevice>;
        let source = Slab::format_with(remote, fmt()).await.unwrap();
        let source_id = source.slab_id();
        let mut mgr = VolumeManager::new(SLOT);
        mgr.add_slab(source).await;
        let golden = mgr.create_volume_any("cni-bin.golden", EXTENTS * SLOT).await.unwrap();
        let content: Vec<u8> = (0..EXTENTS * SLOT).map(|i| (i / 4096 % 251) as u8 + 1).collect();
        let g = mgr.get_volume(&golden).unwrap();
        g.write(0, &content).await.unwrap();
        g.flush().await.unwrap();
        mgr.seal_volume(golden, None).await.unwrap();
        let clone = mgr.create_snapshot(golden, "cni-bin").await.unwrap();
        let local = Slab::format_with(open("local.slab").await, fmt()).await.unwrap();
        let local_id = local.slab_id();
        mgr.add_slab(local).await;
        let mgr = Arc::new(mgr);

        let mut bad = Vec::new();
        // 1. A read of the golden. 2. The clone's first write to a shared
        // extent: a copy-on-write, which reads the whole slot first.
        for (what, vext) in [("a read of the golden", 3u64), ("a copy-on-write of the clone", 5)] {
            gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
            let io = {
                let mgr = mgr.clone();
                tokio::spawn(async move {
                    if vext == 3 {
                        let mut buf = vec![0u8; SLOT as usize];
                        mgr.get_volume(&golden).unwrap().read(vext * SLOT, &mut buf).await.unwrap();
                        buf
                    } else {
                        let v = mgr.get_volume(&clone).unwrap();
                        v.write(vext * SLOT, &[0xEE; 4096]).await.unwrap();
                        let mut buf = vec![0u8; SLOT as usize];
                        v.read(vext * SLOT, &mut buf).await.unwrap();
                        buf
                    }
                })
            };
            gate.arrived.notified().await;
            // The move, while that I/O is inside the device.
            let flow = {
                let mgr = mgr.clone();
                tokio::spawn(async move {
                    super::flow_system_half(mgr.gem(), mgr.registry(), &[source_id], local_id, || {
                        mgr.persist()
                    }, None)
                    .await
                })
            };
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            gate.go.notify_one();
            let got = io.await.unwrap();
            flow.await.unwrap().expect("the flow-over finished");
            let mut want = content[(vext * SLOT) as usize..((vext + 1) * SLOT) as usize].to_vec();
            if vext == 5 {
                want[..4096].fill(0xEE);
            }
            if got != want {
                let zeros = got.chunks(4096).filter(|b| b.iter().all(|&v| v == 0)).count();
                bad.push(format!(
                    "{what}: extent {vext} read wrong ({zeros} of {} blocks zeros)",
                    SLOT / 4096
                ));
            }
            // Put everything back on the appliance for the next case.
            mgr.registry().write().await.set_quarantined(source_id, false);
            super::flow_system_half(mgr.gem(), mgr.registry(), &[local_id], source_id, || mgr.persist(), None)
                .await
                .unwrap();
            mgr.registry().write().await.set_quarantined(local_id, false);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    async fn digests_where_unsealed(mgr: &VolumeManager) -> BTreeMap<String, (String, Vec<u64>)> {
        let all = digests(mgr).await;
        let mut out = BTreeMap::new();
        for (id, name, ..) in mgr.list_volumes().await {
            if !mgr.is_sealed(&id) {
                if let Some(d) = all.get(&name) {
                    out.insert(name, d.clone());
                }
            }
        }
        out
    }

    /// Every MiB but the first (which the live writers own) as it was.
    async fn compare_rest(
        when: &str,
        want: &BTreeMap<String, (String, Vec<u64>)>,
        mgr: &VolumeManager,
    ) -> Vec<String> {
        let got = digests(mgr).await;
        let mut bad = Vec::new();
        for (name, (_, per)) in want {
            match got.get(name) {
                None => bad.push(format!("{when}: {name} missing")),
                Some((_, g)) => {
                    if let Some(i) = (1..per.len()).find(|&i| per[i] != g[i]) {
                        bad.push(format!("{when}: {name} differs at MiB {i}"));
                    }
                }
            }
        }
        bad
    }

    /// A write the node made during its install boot must survive the boot
    /// being cut short (#239, reopened). Until the flow-over reaches it, a
    /// clone's private extent — the slot its UUID stamp copied, where an
    /// ext4's inode table is — is on the appliance's per-boot clone, while
    /// its copy-on-writes land on the local disk. The next boot claims a
    /// fresh, pristine clone of the release to finish the flow-over from. A
    /// write left in place on the old one is gone, and the volume reads a
    /// directory that names an inode its inode table never got: what
    /// cadvisor, stormlb, vmimages, stormvm and stormimds read on 11.57
    /// (#155–#164, the first free inodes), and hubble-relay on 11.50 (#1410).
    ///
    /// `RELOCATE_OFF_239=1` writes in place as before (expected to fail).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_write_during_the_install_boot_survives_a_flow_over_cut_short() {
        let Some(mkfs) = mkfs_ext4() else {
            eprintln!("SKIP: needs e2fsprogs mkfs.ext4");
            return;
        };
        if std::env::var("RELOCATE_OFF_239").is_ok() {
            crate::volume::fence::RELOCATE_OFF.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n).display().to_string();
        // A service golden the way stormcentral builds one, so the image's
        // clone of it is stamped and owns its first extent.
        let blank = p("svc.img");
        std::fs::File::create(&blank).unwrap().set_len(32 * MIB).unwrap();
        let st = std::process::Command::new(&mkfs)
            .args(["-q", "-F", "-b", "4096", "-O", "^has_journal", "-m", "0", &blank])
            .status()
            .unwrap();
        assert!(st.success(), "mkfs.ext4 failed");
        let spec = format!(
            r#"
name = "resume-239"
size = "512M"
[slab]
size = "rest"
[[slab.golden]]
name = "svc"
file = "{blank}"
template = true
[data_slab]
size = "64M"
"#
        );
        let image = p("image.raw");
        crate::image::ImageBuilder::new(crate::image::ImageSpec::from_toml(&spec).unwrap())
            .build(std::path::Path::new(&image))
            .await
            .unwrap();
        // Each boot claims its own copy of the release.
        let claim = |n: &str| {
            let c = p(n);
            std::fs::copy(&image, &c).unwrap();
            c
        };

        // Boot 1: lay the disk, then the successor starts the flow-over
        // (its sources quarantined) and the node writes the clone: a block in
        // its first extent, which it owns, and one in an extent it shares.
        let disk = p("disk.raw");
        std::fs::File::create(&disk).unwrap().set_len(40 * 1024 * MIB).unwrap();
        let first = claim("claim1.raw");
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&first), None, true).await.unwrap();
        let flow = super::take_local_disk(&mut mgr, &disk, "hot", true).await.unwrap().expect("laid");
        drop(mgr);
        let mut mgr = super::open_slabs_and_restore(&[first.clone(), flow.disk.clone()], None).await.unwrap();
        let dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap());
        let data = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap());
        let local: Vec<_> = [data, dest].into_iter().filter(|id| mgr.is_metadata_slab(id)).collect();
        mgr.keep_metadata_in_first(&local);
        super::quarantine_flow_sources(&mgr, &flow).await;
        let svc = super::resolve_boot_volume(&mgr, "svc").await.unwrap();
        let v = mgr.get_volume(&svc).unwrap();
        // Block 16 is in the first MiB (owned), block 600 past it (shared).
        for b in [16u64, 600] {
            v.write(b * 4096, &[0xA5; 4096]).await.unwrap();
        }
        v.flush().await.unwrap();
        mgr.persist().await;
        // Power cut: the flow-over moved nothing yet.
        drop(v);
        drop(mgr);

        // Boot 2: the disk, and a fresh claim to finish the flow-over from.
        let second = claim("claim2.raw");
        std::env::set_var("STORMBLOCK_RESUME_SOURCE", &second);
        let (mgr, resumed) = super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, true).await.unwrap();
        std::env::remove_var("STORMBLOCK_RESUME_SOURCE");
        let svc = super::resolve_boot_volume(&mgr, "svc").await.unwrap();
        let v = mgr.get_volume(&svc).unwrap();
        let mut bad = Vec::new();
        for b in [16u64, 600] {
            let mut got = vec![0u8; 4096];
            v.read(b * 4096, &mut got).await.unwrap();
            if got != [0xA5; 4096] {
                bad.push(format!(
                    "block {b} ({}) is not what boot 1 wrote",
                    if b < 256 { "the clone's own first extent" } else { "a shared extent" }
                ));
            }
        }
        assert!(bad.is_empty(), "resumed from {:?}: {}", resumed.map(|r| r.uri), bad.join("; "));
    }

    /// Every volume name the slabs on `disk` record, read the way the
    /// initramfs probe reads them (`slab volumes`).
    async fn names_on_disk(disk: &str) -> std::collections::BTreeSet<String> {
        let dev = super::open_storage(disk).await.unwrap();
        let mut names = std::collections::BTreeSet::new();
        for f in crate::drive::discover::slabs_in_partitions(&dev).await {
            if let Ok(Some(doc)) = crate::volume::metav2::read_slab(&f.slab).await {
                for v in doc.volumes {
                    names.insert(v.name);
                }
            }
        }
        names
    }

    /// A power cut during the install's flow-over, before it moved anything
    /// (#258): the disk alone must still name every volume the node boots, or
    /// the initramfs reads it as "missing N mounted volume(s)", asks the
    /// appliance, and — with no boot intent — installs over it, destroying
    /// the data half (11.63 on server3: 0 of 300 objects). And the next boot,
    /// from the disk, finishes the flow-over from a fresh clone (#171) with
    /// every volume as the image had it and the data half's writes kept.
    ///
    /// `RECORD_FLOW_OFF_258=1` records as before (expected to fail).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_power_cut_before_the_flow_over_moves_anything_keeps_the_disk_bootable() {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n).display().to_string();
        let mut seed = 0x258u64;
        let mut noise = |len: u64| {
            let mut v = vec![0u8; len as usize];
            for c in v.chunks_mut(8) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                c.copy_from_slice(&seed.to_le_bytes()[..c.len()]);
            }
            v
        };
        let root = p("root.img");
        std::fs::write(&root, noise(6 * MIB)).unwrap();
        let pump = p("pump.img");
        std::fs::write(&pump, noise(5 * MIB + 4096)).unwrap();
        let state = p("state.img");
        std::fs::write(&state, noise(4 * MIB)).unwrap();
        let spec = format!(
            r#"
name = "cut-258"
size = "512M"
[slab]
size = "rest"
[[slab.golden]]
name = "stormpump"
file = "{root}"
[[slab.golden]]
name = "pump-svc"
file = "{pump}"
[data_slab]
size = "64M"
[[data_slab.golden]]
name = "state"
file = "{state}"
"#
        );
        let image = p("image.raw");
        crate::image::ImageBuilder::new(crate::image::ImageSpec::from_toml(&spec).unwrap())
            .build(std::path::Path::new(&image))
            .await
            .unwrap();
        let claim = |n: &str| {
            let c = p(n);
            std::fs::copy(&image, &c).unwrap();
            c
        };

        // Boot 1, the install: lay the disk (fresh, as #236 does), then the
        // engine that adopts it starts the flow-over and the node writes its
        // state.
        let disk = p("disk.raw");
        std::fs::File::create(&disk).unwrap().set_len(40 * 1024 * MIB).unwrap();
        let first = claim("claim1.raw");
        let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&first), None, true).await.unwrap();
        let want = digests(&mgr).await;
        let flow = super::take_local_disk(&mut mgr, &disk, "hot", true).await.unwrap().expect("laid");
        drop(mgr);
        let mut mgr = super::open_slabs_and_restore(&[first.clone(), flow.disk.clone()], None).await.unwrap();
        let dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap());
        let data = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap());
        let local: Vec<_> = [data, dest].into_iter().filter(|id| mgr.is_metadata_slab(id)).collect();
        mgr.keep_metadata_in_first(&local);
        super::quarantine_flow_sources(&mgr, &flow).await;
        let st = super::resolve_boot_volume(&mgr, "state").await.unwrap();
        let v = mgr.get_volume(&st).unwrap();
        v.write(MIB + 8192, &[0x58; 4096]).await.unwrap();
        v.flush().await.unwrap();
        mgr.persist().await;
        // The power goes: nothing has moved yet.
        drop(v);
        drop(mgr);

        // What the probe reads off the disk: every volume, not just the ones
        // the flow-over reached.
        let on_disk = names_on_disk(&flow.disk).await;
        let missing: Vec<_> = want.keys().filter(|n| !on_disk.contains(*n)).collect();
        assert!(missing.is_empty(), "the disk does not name {missing:?} (it names {on_disk:?})");
        // And the release question the probe asks next says "the same
        // release, cut short" (exit 3: boot it), not "not held" (install).
        let held = crate::image::local::release_held(
            &super::open_storage(&flow.disk).await.unwrap(),
            &super::open_storage(&image).await.unwrap(),
        )
        .await;
        assert!(
            matches!(held, crate::image::local::ReleaseHeld::Unfinished { .. }),
            "slab holds after the cut: {held:?}"
        );

        // Boot 2 claimed as the wrong machine (#259: the SMBIOS serial the
        // blades share, another machine's release): its clone does not carry
        // the slab the records need. The boot stops, naming it, rather than
        // dropping every mapping there and coming up on a root of holes.
        let other = p("other.raw");
        crate::image::ImageBuilder::new(crate::image::ImageSpec::from_toml(&spec).unwrap())
            .build(std::path::Path::new(&other))
            .await
            .unwrap();
        std::env::set_var("STORMBLOCK_RESUME_SOURCE", &other);
        let wrong = super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, true).await;
        std::env::remove_var("STORMBLOCK_RESUME_SOURCE");
        match wrong {
            Ok(_) => panic!("the boot resumed from another machine's image and came up"),
            Err(e) => assert!(e.to_string().contains("refusing to boot"), "{e}"),
        }

        // Boot 2, from the disk, finishing the flow-over from a fresh claim.
        let second = claim("claim2.raw");
        std::env::set_var("STORMBLOCK_RESUME_SOURCE", &second);
        let (mgr, resumed) = super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, true).await.unwrap();
        std::env::remove_var("STORMBLOCK_RESUME_SOURCE");
        assert!(resumed.is_some(), "the boot from the disk did not resume the flow-over");
        let got = digests(&mgr).await;
        let mut bad = compare("after the cut", &want.iter().filter(|(n, _)| *n != "state").map(|(k, v)| (k.clone(), v.clone())).collect(), &got);
        let st = super::resolve_boot_volume(&mgr, "state").await.unwrap();
        let mut back = vec![0u8; 4096];
        mgr.get_volume(&st).unwrap().read(MIB + 8192, &mut back).await.unwrap();
        if back != [0x58; 4096] {
            bad.push("the data half's write before the cut is gone".into());
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// The resume claims as the machine the firmware claimed as (#259):
    /// `/init`'s export, then stormbootx's `StormBootTag`, and only then the
    /// SMBIOS guess.
    #[test]
    fn the_resume_names_the_machine_as_the_firmware_did() {
        let fw = |v: &str| {
            let mut b = vec![6u8, 0, 0, 0];
            b.extend_from_slice(v.as_bytes());
            Some(b)
        };
        let serial = Some("S11075924402016\n".to_string());
        let uuid = Some("4c4c4544-0000\n".to_string());
        let t = super::machine_tag_from;
        assert_eq!(t(Some("server3".into()), fw("other"), serial.clone(), uuid.clone()).as_deref(), Some("server3"));
        assert_eq!(t(None, fw("server3"), serial.clone(), uuid.clone()).as_deref(), Some("server3"));
        assert_eq!(t(Some("  ".into()), fw("server3"), serial.clone(), None).as_deref(), Some("server3"));
        // Not a name: ignored, as /init ignores it.
        assert_eq!(t(None, fw("a/b"), serial.clone(), None).as_deref(), Some("S11075924402016"));
        assert_eq!(t(None, Some(vec![6, 0, 0, 0]), serial.clone(), None).as_deref(), Some("S11075924402016"));
        assert_eq!(t(None, None, serial, uuid.clone()).as_deref(), Some("S11075924402016"));
        assert_eq!(t(None, None, Some("To Be Filled By O.E.M.".into()), uuid).as_deref(), Some("4c4c4544-0000"));
        assert_eq!(t(None, None, None, None), None);
    }

    /// Every unsealed volume overwritten, its first 64 MiB, with noise.
    async fn noise_over_clones(mgr: &VolumeManager) {
        let mut x = 0x239u64;
        for (id, _name, size, _) in mgr.list_volumes().await {
            if mgr.is_sealed(&id) {
                continue;
            }
            let v = mgr.get_volume(&id).unwrap();
            let mut buf = vec![0u8; MIB as usize];
            let mut off = 0;
            while off < size.min(64 * MIB) {
                for c in buf.chunks_mut(8) {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    c.copy_from_slice(&x.to_le_bytes());
                }
                let n = (size - off).min(MIB) as usize;
                v.write(off, &buf[..n]).await.unwrap();
                off += n as u64;
            }
            v.flush().await.unwrap();
        }
    }

    /// `compare`, for the sealed volumes only.
    async fn compare_sealed(
        when: &str,
        want: &BTreeMap<String, (String, Vec<u64>)>,
        mgr: &VolumeManager,
    ) -> Vec<String> {
        let sealed: std::collections::HashSet<String> = mgr
            .list_volumes()
            .await
            .into_iter()
            .filter(|(id, ..)| mgr.is_sealed(id))
            .map(|(_, n, ..)| n)
            .collect();
        let want: BTreeMap<_, _> = want.iter().filter(|(n, _)| sealed.contains(*n)).map(|(k, v)| (k.clone(), v.clone())).collect();
        eprintln!("{when}: checking {} sealed volumes", want.len());
        compare(when, &want, &digests_where(mgr, true).await)
    }

    /// A real release (#239, reopened): `AUDIT_239_IMAGE` names a copy of a
    /// published image (`slab_audit fetch`). Installed fresh onto an empty
    /// disk with the system half flowed over, every volume must read as the
    /// image's; then every clone is overwritten with noise (a node that ran)
    /// and the same image installed fresh over that disk, which must leave
    /// no noise behind anywhere. Not routine: it needs the image.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn a_real_release_installs_byte_for_byte() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        let Ok(image) = std::env::var("AUDIT_239_IMAGE") else {
            eprintln!("SKIP: set AUDIT_239_IMAGE to a release image");
            return;
        };
        let dir = std::path::PathBuf::from(std::env::var("TMPDIR").unwrap_or_else(|_| "tmp".into()));
        let disk = dir.join("audit-239-disk.raw").display().to_string();
        let _ = std::fs::remove_file(&disk);
        std::fs::File::create(&disk).unwrap().set_len(200 * 1024 * MIB).unwrap();

        let mut bad = Vec::new();
        let mut before = BTreeMap::new();
        // `AUDIT_239_ROUNDS=used` runs the second only (the disk is laid
        // fresh by it all the same, over an empty file).
        let only_used = std::env::var("AUDIT_239_ROUNDS").is_ok_and(|r| r == "used");
        for round in ["fresh disk", "over a used disk"] {
            if only_used && round == "fresh disk" {
                continue;
            }
            // Every boot claims a fresh clone of the release: a pristine copy.
            let claim = dir.join("audit-239-claim.raw").display().to_string();
            let st = std::process::Command::new("cp")
                .args(["--sparse=always", "--reflink=auto", &image, &claim])
                .status()
                .unwrap();
            assert!(st.success(), "copying the image");
            let (mut mgr, _) = super::open_slabs_resuming(std::slice::from_ref(&claim), None, true).await.unwrap();
            if before.is_empty() {
                before = digests(&mgr).await;
                eprintln!("{} volumes in the image", before.len());
            }
            let flow = super::take_local_disk(&mut mgr, &disk, "hot", true)
                .await
                .unwrap()
                .expect("the disk is laid");
            bad.extend(compare(&format!("{round}: after the seed"), &before, &digests(&mgr).await));
            let dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.system_slab).unwrap());
            let data_dest = crate::drive::slab::SlabId(uuid::Uuid::parse_str(&flow.data_slab).unwrap());
            // The second time, as on a node: the initramfs engine's consumers
            // write the clones, the engine stops, and its successor opens the
            // claim and the disk from their records (`adopt-ublk`) and runs
            // the flow-over itself. It must see every write the first made.
            let used = round == "over a used disk";
            let mut after_noise = BTreeMap::new();
            if used {
                noise_over_clones(&mgr).await;
                bad.extend(compare_sealed(&format!("{round}: goldens after the incumbent's writes"), &before, &mgr).await);
                after_noise = digests_where_unsealed(&mgr).await;
                mgr.persist().await;
                drop(mgr);
                let mut succ = super::open_slabs_and_restore(&[claim.clone(), flow.disk.clone()], None).await.unwrap();
                let local: Vec<_> = [data_dest, dest].into_iter().filter(|id| succ.is_metadata_slab(id)).collect();
                if !local.is_empty() {
                    succ.keep_metadata_in_first(&local);
                }
                let got = digests(&succ).await;
                bad.extend(compare(&format!("{round}: the successor's clones"), &after_noise, &got));
                bad.extend(compare(&format!("{round}: the successor's goldens"), &before.iter().filter(|(n, _)| !after_noise.contains_key(*n)).map(|(k, v)| (k.clone(), v.clone())).collect(), &got));
                mgr = succ;
            }
            let sources: Vec<_> = {
                let reg = mgr.registry().read().await;
                reg.iter().filter(|(id, s)| !s.is_data() && **id != dest).map(|(id, _)| *id).collect()
            };
            // And while the move runs, one writer per clone keeps rewriting
            // the blocks of its first extent — where an ext4's inode table is,
            // the block the node lost — against a model of what it wrote.
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut writers = Vec::new();
            if used {
                for (id, name, _, _) in mgr.list_volumes().await {
                    if mgr.is_sealed(&id) {
                        continue;
                    }
                    let v = mgr.get_volume(&id).unwrap();
                    let stop = stop.clone();
                    writers.push(tokio::spawn(async move {
                        let mut model = vec![0u8; MIB as usize];
                        v.read(0, &mut model).await.unwrap();
                        let mut x = 0x5EEDu64 ^ name.len() as u64;
                        let mut n = 0u64;
                        while !stop.load(std::sync::atomic::Ordering::Relaxed) || n < 64 {
                            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                            let b = ((x >> 33) % 256) as usize;
                            let blk = vec![(n % 251) as u8 + 1; 4096];
                            v.write(b as u64 * 4096, &blk).await.unwrap();
                            model[b * 4096..(b + 1) * 4096].copy_from_slice(&blk);
                            n += 1;
                        }
                        v.flush().await.unwrap();
                        (name, v, model, n)
                    }));
                }
            }
            let (moved, failed) =
                super::flow_system_half(mgr.gem(), mgr.registry(), &sources, dest, || mgr.persist(), None)
                    .await
                    .expect("the flow-over finished");
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let mut models = BTreeMap::new();
            for w in writers {
                let (name, v, model, n) = w.await.unwrap();
                let mut got = vec![0u8; MIB as usize];
                v.read(0, &mut got).await.unwrap();
                let lost: Vec<usize> =
                    (0..256).filter(|&b| got[b * 4096..(b + 1) * 4096] != model[b * 4096..(b + 1) * 4096]).collect();
                if !lost.is_empty() {
                    bad.push(format!("{round}: clone {name}: {} of 256 blocks of extent 0 not as written ({n} writes), first {:?}", lost.len(), &lost[..lost.len().min(8)]));
                }
                models.insert(name, model);
            }
            eprintln!("{round}: moved {moved}, failed {failed}, {} live writers", models.len());
            if used {
                bad.extend(compare_rest(&format!("{round}: clones after the flow-over"), &after_noise, &mgr).await);
                bad.extend(compare_sealed(&format!("{round}: goldens after the flow-over"), &before, &mgr).await);
            } else {
                bad.extend(compare(&format!("{round}: after the flow-over"), &before, &digests(&mgr).await));
            }
            if used {
                bad.extend(compare_sealed(&format!("{round}: goldens after writes in the engine that moved them"), &before, &mgr).await);
                mgr.persist().await;
            }
            drop(mgr);

            let (local, _) = super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, false).await.unwrap();
            if used {
                bad.extend(compare_sealed(&format!("{round}: goldens on the disk alone"), &before, &local).await);
                for (name, model) in &models {
                    let Ok(id) = super::resolve_boot_volume(&local, name).await else {
                        bad.push(format!("{round}: clone {name} missing on the disk alone"));
                        continue;
                    };
                    let mut got = vec![0u8; MIB as usize];
                    local.get_volume(&id).unwrap().read(0, &mut got).await.unwrap();
                    if &got != model {
                        bad.push(format!("{round}: clone {name}: extent 0 on the disk alone is not what was written"));
                    }
                }
            } else {
                bad.extend(compare(&format!("{round}: the disk alone"), &before, &digests(&local).await));
            }
            // A node that ran: every clone written over, and through the
            // live engine first, the map the move just rewrote. No golden
            // may change: a clone that writes in place into a slot it shares
            // is a golden that reads as the clone (#239).
            if round == "fresh disk" {
                drop(local);
                let (live, _) = super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, false).await.unwrap();
                noise_over_clones(&live).await;
                bad.extend(compare_sealed(&format!("{round}: goldens after the clones were written"), &before, &live).await);
                live.persist().await;
                drop(live);
                let (local, _) = super::open_slabs_resuming(std::slice::from_ref(&flow.disk), None, false).await.unwrap();
                bad.extend(compare_sealed(&format!("{round}: goldens after a reopen"), &before, &local).await);
                drop(local);
                continue;
            }
            drop(local);
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }
}

/// Forge mode on an adopting engine (#206): what a bastion's `adopt-ublk`
/// does with an `[nvmeof]` section, and what it does without one.
#[cfg(test)]
mod forge_mode_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;
    use crate::drive::nvmeof_dev::{NvmeTcpSpec, NvmeofDevice};
    use crate::mgmt::config::NvmeofExportConfig;

    const MIB: u64 = 1024 * 1024;
    const SHARED: &str = "nqn.2026-10.test:bastion";

    fn section(listen: &str) -> NvmeofExportConfig {
        NvmeofExportConfig {
            listen_addr: listen.into(),
            nqn: SHARED.into(),
            export_drives: true,
            allow_any_host: false,
            allowed_hosts: Vec::new(),
            require_dhchap: false,
            boothost_host_nqn: None,
        }
    }

    /// A stormcos node's own config has no `[nvmeof]`: its forge is the
    /// persisted state's, or the node's default (#287), never the config's.
    #[test]
    fn no_section_no_target() {
        let c = StormBlockConfig::default();
        assert!(c.nvmeof.is_none(), "a stormcos node's config names no [nvmeof]");
        assert!(
            mgmt::forge::target_from(&section("not an address"), &c).is_err(),
            "a bad listen_addr is said, not guessed"
        );
    }

    /// With `[nvmeof]`, a boothost claim answers with an NVMe/TCP attach a
    /// booting machine can connect to as its host NQN, and read the image.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_bastion_answers_a_boot_claim_with_something_to_attach() {
        let dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut config = StormBlockConfig::default();
        config.management.data_dir = Some(dir.path().to_string_lossy().to_string());
        config.management.advertised_addr = Some("127.0.0.1".into());
        config.nvmeof = Some(section(&format!("127.0.0.1:{port}")));

        let mut vm = VolumeManager::new(MIB);
        let array = RaidArrayId(uuid::Uuid::new_v4());
        let dev = FileDevice::open_with_capacity(dir.path().join("pool.bin").to_str().unwrap(), 128 * MIB)
            .await
            .unwrap();
        vm.add_backing_device(array, Arc::new(dev)).await;
        let golden = vm.create_volume("release-11.79", 8 * MIB, array).await.unwrap();
        let image: Vec<u8> = (0..MIB as usize).map(|i| (i % 253) as u8).collect();
        let g = vm.get_volume(&golden).unwrap();
        g.write(0, &image).await.unwrap();
        g.flush().await.unwrap();
        vm.seal_volume(golden, None).await.unwrap();
        let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
        let state = Arc::new(AppState::new(config.clone(), vm, reg, gem));

        // What adopt-ublk does with the config.
        let target = mgmt::forge::target_from(config.nvmeof.as_ref().unwrap(), &config).unwrap();
        let reactor = Arc::new(ReactorPool::new(&ReactorConfig { core_count: 1, pin_cores: false }));
        mgmt::forge::serve(&state, &reactor, Arc::new(target)).await.unwrap();
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        for _ in 0..200 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = listener.local_addr().unwrap();
        let router = mgmt::api::router(state.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let c = reqwest::Client::new();
        let r = c
            .post(format!("http://{api}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "boothost", "name": "server8", "volume": golden.0.to_string()}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "boothost synonym: {}", r.status());
        let claim: serde_json::Value = c
            .post(format!("http://{api}/api/v1/synonyms/boothost/server8/claim"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let attach = &claim["attach"];
        assert_eq!(attach["protocol"], "nvme-tcp", "the claim names something to attach: {claim}");
        assert_eq!(attach["port"], port);
        let nqn = attach["nqn"].as_str().unwrap().to_string();
        let nsid = attach["nsid"].as_u64().unwrap() as u32;
        let host = attach["host_nqns"][0].as_str().unwrap().to_string();

        // The machine connects as itself and reads its image.
        let spec = NvmeTcpSpec { addr: addr.to_string(), nqn, nsid, host_nqn: Some(host), dhchap: None, ..Default::default() };
        let dev = NvmeofDevice::connect(&spec).await.expect("the booting machine connects");
        let mut back = vec![0u8; MIB as usize];
        dev.read(0, &mut back).await.unwrap();
        assert_eq!(back, image, "the clone reads as the release it was claimed from");
    }

    /// #524: the real client through the boot port's filter: the verbs a boot
    /// uses are all it asks, and the machine reads its image from what it got.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boot_claim_gets_its_image_through_the_boot_port() {
        let dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut config = StormBlockConfig::default();
        config.management.data_dir = Some(dir.path().to_string_lossy().to_string());
        config.management.advertised_addr = Some("127.0.0.1".into());
        config.nvmeof = Some(section(&format!("127.0.0.1:{port}")));

        let mut vm = VolumeManager::new(MIB);
        let array = RaidArrayId(uuid::Uuid::new_v4());
        let dev = FileDevice::open_with_capacity(dir.path().join("pool.bin").to_str().unwrap(), 128 * MIB)
            .await
            .unwrap();
        vm.add_backing_device(array, Arc::new(dev)).await;
        let golden = vm.create_volume("release", 8 * MIB, array).await.unwrap();
        let image: Vec<u8> = (0..MIB as usize).map(|i| (i % 251) as u8).collect();
        let g = vm.get_volume(&golden).unwrap();
        g.write(0, &image).await.unwrap();
        g.flush().await.unwrap();
        vm.seal_volume(golden, None).await.unwrap();
        let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
        let state = Arc::new(AppState::new(config.clone(), vm, reg, gem));
        let target = mgmt::forge::target_from(config.nvmeof.as_ref().unwrap(), &config).unwrap();
        let reactor = Arc::new(ReactorPool::new(&ReactorConfig { core_count: 1, pin_cores: false }));
        mgmt::forge::serve(&state, &reactor, Arc::new(target)).await.unwrap();

        // The assignment is made on the API, the claim on the boot port.
        let full = mgmt::api::router(state.clone());
        let api = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_at = api.local_addr().unwrap();
        let app = full.clone();
        tokio::spawn(async move { axum::serve(api, app).await.unwrap() });
        let boot = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let boot_at = boot.local_addr().unwrap();
        let app = mgmt::boot_listen::router(full);
        tokio::spawn(async move { axum::serve(boot, app).await.unwrap() });
        let r = reqwest::Client::new()
            .post(format!("http://{api_at}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "boothost", "name": "server8", "volume": golden.0.to_string()}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "boothost synonym: {}", r.status());

        let uri = super::claim_boot_uri(&format!("http://{boot_at}"), "server8", "boothost", 30, None)
            .await
            .expect("the claim works through the boot port");
        assert!(uri.starts_with("nvme-tcp://"), "{uri}");
        let dev = crate::drive::open_path(&uri, true).await.expect("the machine connects with what it got");
        let mut back = vec![0u8; MIB as usize];
        dev.read(0, &mut back).await.unwrap();
        assert_eq!(back, image, "the clone reads as the release it was claimed from");
    }

    #[test]
    fn the_host_secret_keeps_the_management_api_not_the_boot_port() {
        let boot = "http://forge:9089";
        let reply = serde_json::json!({
            "host_secret": "s", "host": {"name": "server8"}, "management_url": "https://forge:9090",
        });
        let s = super::host_secret_of(boot, &reply).unwrap();
        assert_eq!((s.appliance.as_str(), s.host.as_str(), s.secret.as_str()), ("https://forge:9090", "server8", "s"));
        // An older engine names none, and has no boot port.
        let older = serde_json::json!({"host_secret": "s", "host": {"name": "server8"}});
        assert_eq!(super::host_secret_of("http://forge:9090", &older).unwrap().appliance, "http://forge:9090");
        assert!(super::host_secret_of(boot, &serde_json::json!({"host": {"name": "x"}})).is_none());
    }

    #[test]
    fn a_claim_uri_carries_the_host_nqn_the_clone_admits() {
        let u = "nvme-tcp://10.0.0.1:4420/nqn.f:stormcos:host:pvetest2?nsid=3";
        let admitted = vec!["nqn.2026-09.lo.storm:host-pvetest2".to_string()];
        assert_eq!(
            super::claim_uri_with_host(u, &admitted, None, "pvetest2"),
            format!("{u}&hostnqn=nqn.2026-09.lo.storm:host-pvetest2"),
            "no name in the environment (12.25): the one the subsystem admits"
        );
        assert_eq!(
            super::claim_uri_with_host(u, &admitted, Some("nqn.2026-09.lo.storm:host-pvetest2"), "pvetest2"),
            format!("{u}&hostnqn=nqn.2026-09.lo.storm:host-pvetest2")
        );
        assert_eq!(
            super::claim_uri_with_host(u, &admitted, Some("nqn.2024.io.stormblock:initiator"), "pvetest2"),
            format!("{u}&hostnqn=nqn.2026-09.lo.storm:host-pvetest2"),
            "a name the subsystem does not admit is not presented"
        );
        assert_eq!(
            super::claim_uri_with_host("nvme-tcp://h:4420/n", &[], None, "x"),
            "nvme-tcp://h:4420/n?hostnqn=nqn.2026-09.lo.storm:host-x",
            "an older forge names no hosts: the boot host default"
        );
        let given = format!("{u}&hostnqn=nqn.other");
        assert_eq!(super::claim_uri_with_host(&given, &admitted, None, "p"), given, "a URI that says is kept");
        assert_eq!(super::claim_uri_with_host("/dev/sda", &admitted, None, "p"), "/dev/sda");
    }

    /// #443/#445: one clone, one host. A machine forge has never seen claims
    /// through `boothost/default` and gets a clone of its own; the URI the
    /// claim hands back connects as the host it was made for with nothing in
    /// the environment (12.25's engine after switch_root); the generic name
    /// is refused, and so is another host on this one's clone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn each_new_host_gets_its_own_clone_and_connects_to_it_by_the_claims_uri() {
        let dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut config = StormBlockConfig::default();
        config.management.data_dir = Some(dir.path().to_string_lossy().to_string());
        config.management.advertised_addr = Some("127.0.0.1".into());
        config.nvmeof = Some(section(&format!("127.0.0.1:{port}")));

        let mut vm = VolumeManager::new(MIB);
        let array = RaidArrayId(uuid::Uuid::new_v4());
        let dev = FileDevice::open_with_capacity(dir.path().join("pool.bin").to_str().unwrap(), 128 * MIB)
            .await
            .unwrap();
        vm.add_backing_device(array, Arc::new(dev)).await;
        let golden = vm.create_volume("release-12.25", 8 * MIB, array).await.unwrap();
        let image: Vec<u8> = (0..MIB as usize).map(|i| (i % 251) as u8).collect();
        let g = vm.get_volume(&golden).unwrap();
        g.write(0, &image).await.unwrap();
        g.flush().await.unwrap();
        vm.seal_volume(golden, None).await.unwrap();
        let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
        let mut st = AppState::new(config.clone(), vm, reg, gem);
        // No grace (#97): the next claim of a host releases its last clone
        // at once, as a boot minutes later does (#445's fourth point).
        st.claim_grace = std::time::Duration::ZERO;
        let state = Arc::new(st);
        let target = mgmt::forge::target_from(config.nvmeof.as_ref().unwrap(), &config).unwrap();
        let reactor = Arc::new(ReactorPool::new(&ReactorConfig { core_count: 1, pin_cores: false }));
        mgmt::forge::serve(&state, &reactor, Arc::new(target)).await.unwrap();
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        for _ in 0..200 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = listener.local_addr().unwrap();
        let router = mgmt::api::router(state.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let r = reqwest::Client::new()
            .post(format!("http://{api}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "boothost", "name": "default", "volume": golden.0.to_string()}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "boothost/default: {}", r.status());
        // The boot clones of a host, by their name (`boothost-<tag>`).
        let clones_of = |tag: &'static str| {
            let state = state.clone();
            async move {
                state
                    .volume_manager
                    .lock()
                    .await
                    .list_volumes()
                    .await
                    .into_iter()
                    .filter(|(_, n, ..)| n == &format!("boothost-{tag}"))
                    .map(|(id, ..)| id)
                    .collect::<Vec<_>>()
            }
        };

        // Neither machine was ever seen; this process has no STORMBLOCK_HOST_NQN.
        assert!(std::env::var("STORMBLOCK_HOST_NQN").is_err(), "the test runs as 12.25's engine did");
        let base = format!("http://{api}");
        let u1 = super::claim_boot_uri(&base, "pvetest2", "boothost", 30, None).await.expect("a new host is not refused");
        let u2 = super::claim_boot_uri(&base, "blade7", "boothost", 30, None).await.expect("nor is a second");
        let s1 = NvmeTcpSpec::parse(&u1).unwrap();
        let s2 = NvmeTcpSpec::parse(&u2).unwrap();
        assert_ne!(s1.nqn, s2.nqn, "each host its own subsystem: {u1} {u2}");
        assert!(s1.host_nqn.as_deref().is_some_and(|h| h.ends_with("host-pvetest2")), "{u1}");

        // Each connects to its own clone by the URI alone and reads the release.
        for spec in [&s1, &s2] {
            let dev = NvmeofDevice::connect(spec).await.expect("the claim's URI connects");
            let mut back = vec![0u8; MIB as usize];
            dev.read(0, &mut back).await.unwrap();
            assert_eq!(back, image);
        }
        // The two are clones of their own: a write to one is not in the other.
        let d1 = NvmeofDevice::connect(&s1).await.unwrap();
        d1.write(0, &[0xEEu8; 4096]).await.unwrap();
        d1.flush().await.unwrap();
        let d2 = NvmeofDevice::connect(&s2).await.unwrap();
        let mut b2 = vec![0u8; 4096];
        d2.read(0, &mut b2).await.unwrap();
        assert_eq!(&b2[..], &image[..4096], "blade7's clone is not pvetest2's");

        // The generic name (12.25's bug) and another host are refused.
        let generic = NvmeTcpSpec { host_nqn: Some("nqn.2024.io.stormblock:initiator".into()), ..s1.clone() };
        assert!(NvmeofDevice::connect(&generic).await.is_err(), "the generic initiator name is not pvetest2");
        let other = NvmeTcpSpec { host_nqn: s2.host_nqn.clone(), ..s1.clone() };
        assert!(NvmeofDevice::connect(&other).await.is_err(), "blade7 does not reach pvetest2's clone");
        drop((d1, d2));

        // A released claim frees its clone (#445): pvetest2 boots again, gets
        // a new clone, and the old one is out of its subsystem and gone. One
        // clone per host, before and after; blade7's is untouched.
        let first = clones_of("pvetest2").await;
        assert_eq!(first.len(), 1, "one clone for pvetest2: {first:?}");
        let blade7 = clones_of("blade7").await;
        let u1b = super::claim_boot_uri(&base, "pvetest2", "boothost", 30, None).await.expect("the next boot claims");
        let again = clones_of("pvetest2").await;
        assert_eq!(again.len(), 1, "still one clone for pvetest2: {again:?}");
        assert_ne!(again, first, "a fresh clone for the new boot");
        assert!(state.volume_manager.lock().await.get_volume(&first[0]).is_none(), "the released clone is deleted");
        let old_ns = NvmeTcpSpec { nsid: s1.nsid, ..NvmeTcpSpec::parse(&u1b).unwrap() };
        if old_ns.nsid != NvmeTcpSpec::parse(&u1b).unwrap().nsid {
            assert!(NvmeofDevice::connect(&old_ns).await.is_err(), "the released clone's namespace is gone: {u1}");
        }
        let d1b = NvmeofDevice::connect(&NvmeTcpSpec::parse(&u1b).unwrap()).await.expect("the new clone connects");
        let mut fresh = vec![0u8; 4096];
        d1b.read(0, &mut fresh).await.unwrap();
        assert_eq!(&fresh[..], &image[..4096], "the new boot starts from the release, not the last boot's writes");
        assert_eq!(clones_of("blade7").await, blade7, "blade7's clone is untouched by pvetest2's boot");
    }

    /// A destination disk whose flushes take `delay` (#410: a DRAM-less SSD
    /// such as server8's Patriot P210 writing back what it was handed). Its
    /// flushes are recorded under the disk's own name, as `flushgate::recent`
    /// reads them.
    struct SlowFlush {
        inner: Arc<dyn BlockDevice>,
        delay: std::time::Duration,
        gate: crate::drive::flushgate::FlushGate,
    }

    #[async_trait::async_trait]
    impl BlockDevice for SlowFlush {
        fn id(&self) -> &crate::drive::DeviceId {
            self.inner.id()
        }
        fn drive_id(&self) -> crate::drive::DeviceId {
            self.inner.drive_id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.inner.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.inner.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.inner.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            let (inner, delay) = (self.inner.clone(), self.delay);
            let label = self.inner.drive_id().path;
            self.gate
                .flush(&label, || async move {
                    tokio::time::sleep(delay).await;
                    inner.flush().await
                })
                .await
        }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.inner.discard(offset, len).await
        }
        fn discard_granularity(&self) -> u32 {
            self.inner.discard_granularity()
        }
        fn smart_status(&self) -> crate::drive::DriveResult<crate::drive::SmartData> {
            self.inner.smart_status()
        }
    }

    /// One actuator (#490): an I/O at a time, a seek when it does not start
    /// where the last one ended, then its bytes at `mbps`. What a rotating
    /// destination (or a disk-bound appliance) is to the flow-over.
    struct OneArm {
        inner: Arc<dyn BlockDevice>,
        mbps: f64,
        seek: std::time::Duration,
        arm: tokio::sync::Mutex<u64>,
    }

    impl OneArm {
        async fn time(&self, offset: u64, len: usize) {
            let mut at = self.arm.lock().await;
            let mut d = std::time::Duration::from_secs_f64(len as f64 / (self.mbps * 1e6));
            if *at != offset {
                d += self.seek;
            }
            *at = offset + len as u64;
            tokio::time::sleep(d).await;
        }
    }

    #[async_trait::async_trait]
    impl BlockDevice for OneArm {
        fn id(&self) -> &crate::drive::DeviceId {
            self.inner.id()
        }
        fn drive_id(&self) -> crate::drive::DeviceId {
            self.inner.drive_id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.inner.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.inner.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            crate::drive::DriveType::SasHdd
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            self.time(offset, buf.len()).await;
            self.inner.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            self.time(offset, buf.len()).await;
            self.inner.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            self.inner.flush().await
        }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.inner.discard(offset, len).await
        }
        fn discard_granularity(&self) -> u32 {
            self.inner.discard_granularity()
        }
        fn smart_status(&self) -> crate::drive::DriveResult<crate::drive::SmartData> {
            self.inner.smart_status()
        }
    }

    /// #331: the flow-over's rate, modelled on a netbooted install. An
    /// appliance engine serves a release slab (goldens, and clones of them
    /// that wrote an extent each) as a sealed volume over NVMe/TCP; the node
    /// opens it with the real initiator, as `boot-local` does, adds its local
    /// system slab and runs the flow-over with the persist `spawn_flow_over`
    /// uses, while a foreground writer runs. Prints the rate and where the
    /// time went (`FlowSpent`). Knobs: FLOW_MODEL_EXTENTS (1500),
    /// FLOW_MODEL_GOLDENS (30), FLOW_MODEL_FOREGROUND (1),
    /// FLOW_MODEL_DEST_FLUSH_MS (0: the destination's flushes take this, #410),
    /// FLOW_MODEL_DEST_MBPS / FLOW_MODEL_DEST_SEEK_MS (0: the destination is
    /// one actuator at that rate, seeking between I/Os that do not follow on,
    /// #490).
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore]
    async fn flow_over_rate_model() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        use std::time::{Duration, Instant};
        let env = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let extents = env("FLOW_MODEL_EXTENTS", 1500);
        let goldens = env("FLOW_MODEL_GOLDENS", 30).max(1);
        let foreground = env("FLOW_MODEL_FOREGROUND", 1) == 1;
        let per = extents.div_ceil(goldens);
        let dir = tempfile::tempdir().unwrap();
        let t0 = Instant::now();

        // The appliance and the release slab it serves.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut config = StormBlockConfig::default();
        let forge_dir = dir.path().join("forge");
        std::fs::create_dir_all(&forge_dir).unwrap();
        config.management.data_dir = Some(forge_dir.to_string_lossy().to_string());
        config.management.advertised_addr = Some("127.0.0.1".into());
        config.nvmeof = Some(section(&format!("127.0.0.1:{port}")));
        let mut vm = VolumeManager::new(MIB);
        let array = RaidArrayId(uuid::Uuid::new_v4());
        let release_bytes = (extents * 2 + 512) * MIB;
        let pool = FileDevice::open_with_capacity(dir.path().join("pool.bin").to_str().unwrap(), release_bytes + 512 * MIB)
            .await
            .unwrap();
        vm.add_backing_device(array, Arc::new(pool)).await;
        let release = vm.create_volume("release", release_bytes, array).await.unwrap();
        {
            let dev = vm.get_volume(&release).unwrap();
            let fmt = crate::drive::slab::SlabFormat::new(MIB, StorageTier::Hot)
                .with_role(SlabRole::System)
                .with_auto_metadata(release_bytes);
            let slab = Slab::format_with(dev, fmt).await.unwrap();
            let sid = slab.slab_id();
            let mut fill = VolumeManager::new(MIB);
            fill.add_slab(slab).await;
            fill.persist_to_slabs(vec![sid]);
            let block: Vec<u8> = (0..MIB as usize).map(|i| (i % 251) as u8 + 1).collect();
            for g in 0..goldens {
                let id = fill.create_volume_any(&format!("golden-{g}"), per * MIB).await.unwrap();
                let h = fill.get_volume(&id).unwrap();
                for e in 0..per {
                    h.write(e * MIB, &block).await.unwrap();
                }
                h.flush().await.unwrap();
                fill.seal_volume(id, None).await.unwrap();
                // A service clone of it that wrote an extent of its own.
                let c = fill.create_snapshot(id, &format!("svc-{g}")).await.unwrap();
                let ch = fill.get_volume(&c).unwrap();
                ch.write(0, &[7u8; 4096]).await.unwrap();
                ch.flush().await.unwrap();
            }
            fill.persist().await;
        }
        vm.seal_volume(release, None).await.unwrap();
        let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
        let forge = Arc::new(AppState::new(config.clone(), vm, reg, gem));
        let target = mgmt::forge::target_from(config.nvmeof.as_ref().unwrap(), &config).unwrap();
        let reactor = Arc::new(ReactorPool::new(&ReactorConfig { core_count: 2, pin_cores: false }));
        mgmt::forge::serve(&forge, &reactor, Arc::new(target)).await.unwrap();
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        for _ in 0..200 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let forge_api = listener.local_addr().unwrap();
        let router = mgmt::api::router(forge.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let c = reqwest::Client::new();
        c.post(format!("http://{forge_api}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "boothost", "name": "node", "volume": release.0.to_string()}))
            .send()
            .await
            .unwrap();
        let claim: serde_json::Value = c
            .post(format!("http://{forge_api}/api/v1/synonyms/boothost/node/claim"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let a = &claim["attach"];
        let uri = NvmeTcpSpec {
            addr: addr.to_string(),
            nqn: a["nqn"].as_str().unwrap().to_string(),
            nsid: a["nsid"].as_u64().unwrap() as u32,
            host_nqn: Some(a["host_nqns"][0].as_str().unwrap().to_string()),
            dhchap: None,
            ..Default::default()
        }
        .uri();
        let built = t0.elapsed();

        // The node: the clone over NVMe/TCP, and its own system slab.
        let (mut node, _, _) = super::open_slabs_with_disks(&[uri], None, false).await.unwrap();
        let src = *node.registry().read().await.iter().next().unwrap().0;
        let local = Arc::new(
            FileDevice::open_with_capacity(dir.path().join("sda.bin").to_str().unwrap(), release_bytes)
                .await
                .unwrap(),
        ) as Arc<dyn BlockDevice>;
        let (dest_mbps, dest_seek) = (env("FLOW_MODEL_DEST_MBPS", 0), env("FLOW_MODEL_DEST_SEEK_MS", 0));
        let local = if dest_mbps > 0 {
            Arc::new(OneArm {
                inner: local,
                mbps: dest_mbps as f64,
                seek: Duration::from_millis(dest_seek),
                arm: Default::default(),
            }) as Arc<dyn BlockDevice>
        } else {
            local
        };
        let dest_flush = env("FLOW_MODEL_DEST_FLUSH_MS", 0);
        let local = if dest_flush > 0 {
            Arc::new(SlowFlush { inner: local, delay: Duration::from_millis(dest_flush), gate: Default::default() })
                as Arc<dyn BlockDevice>
        } else {
            local
        };
        let fmt = crate::drive::slab::SlabFormat::new(MIB, StorageTier::Hot)
            .with_role(SlabRole::System)
            .with_auto_metadata(release_bytes);
        let dest_slab = Slab::format_with(local, fmt).await.unwrap();
        let dest = dest_slab.slab_id();
        node.add_slab(dest_slab).await;
        node.keep_metadata_in_first(&[dest]);
        node.record_flow_over(dest, vec![src]);
        node.persist().await;
        let svc = node.find_volume("svc-0").await.unwrap();
        let svc = node.get_volume(&svc).unwrap();
        let mut ncfg = StormBlockConfig::default();
        ncfg.management.data_dir = Some(dir.path().join("node").display().to_string());
        std::fs::create_dir_all(dir.path().join("node")).unwrap();
        let (reg, gem) = (node.registry().clone(), node.gem().clone());
        let state = Arc::new(AppState::new(ncfg, node, reg, gem));
        let left = super::extents_on(&state.gem, &[src]).await;

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fg = {
            let stop = stop.clone();
            tokio::spawn(async move {
                let mut n = 0u64;
                while foreground && !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    svc.write((1 + n % 64) * 4096, &[n as u8; 4096]).await.unwrap();
                    svc.flush().await.unwrap();
                    n += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        };
        let st = state.clone();
        let persist = move || {
            let st = st.clone();
            async move { crate::volume::VolumeManager::persist_detached(&st.volume_manager).await }
        };
        let t = Instant::now();
        let held = super::FlowHeld::default();
        let r = super::flow_slabs_held(&state.gem, &state.slab_registry, &[src], dest, &persist, None, 0, Some(&held)).await;
        let secs = t.elapsed().as_secs_f64();
        // The validation every flow-over ends with (#412), over the same path.
        let sealed: std::collections::HashSet<crate::volume::VolumeId> = {
            let vm = state.volume_manager.lock().await;
            vm.volume_ids().into_iter().filter(|id| vm.is_sealed(id)).collect()
        };
        let tv = Instant::now();
        let v = super::settle_flow(&state.gem, &state.slab_registry, &held, &sealed, "sda.bin", &persist)
            .await
            .expect("the validation passes");
        let vsecs = tv.elapsed().as_secs_f64();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        fg.await.unwrap();
        let (moved, failed) = r.expect("the flow-over finished");
        println!(
            "FLOW-MODEL {}",
            serde_json::json!({
                "extents_on_source": left, "moved": moved, "failed": failed, "secs": secs,
                "extents_per_hour": moved as f64 * 3600.0 / secs, "mb_per_s": moved as f64 / secs,
                "foreground": foreground, "built_secs": built.as_secs_f64(), "dest_flush_ms": dest_flush,
                "dest_mbps": dest_mbps, "dest_seek_ms": dest_seek,
                "validated": v.validated, "validate_skipped": v.skipped, "validate_secs": vsecs,
                "validate_mb_per_s": v.bytes as f64 / 1e6 / vsecs.max(1e-9),
            })
        );
        assert_eq!(failed, 0);
        assert_eq!(super::extents_on(&state.gem, &[src]).await, 0, "everything moved");
    }

    /// #314: a network-booted node's engine lists and verifies the boot
    /// pallet of the clone it booted from. The appliance serves a release
    /// disk (GPT: slabs + a boot pallet) as a golden; the node claims it,
    /// opens its slabs over NVMe/TCP as `adopt-ublk` does, and its own API
    /// answers `GET /api/v1/pallets/{id}` and `POST …/verify` — read-only:
    /// no pallet verb writes to the shared clone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_netbooted_node_lists_and_verifies_the_boot_pallet_it_booted() {
        use crate::pallet::{BytesContent, MemberKind, MemberSpec, PalletKind, PalletManager, PalletStore};
        use crate::pallet::manager::PublishSpec;

        const DISK: u64 = 256 * MIB;
        let dir = tempfile::tempdir().unwrap();

        // The release disk, laid as an image is: slabs, a boot area, and the
        // boot pallet in it.
        let disk_path = dir.path().join("release.disk").to_string_lossy().to_string();
        let disk: Arc<dyn BlockDevice> =
            Arc::new(FileDevice::open_with_capacity(&disk_path, DISK).await.unwrap());
        let mut layout = crate::image::local::LocalLayout::for_drive(DISK);
        layout.system_bytes = 96 * MIB;
        layout.slot_size = MIB;
        layout.lba = Some(4096);
        layout.boot_bytes = 32 * MIB;
        layout.bulk = false;
        let laid = crate::image::local::lay_node_slabs(disk.clone(), &layout).await.unwrap();
        {
            // A volume on it, so its slabs carry records as a release's do.
            let mut m = VolumeManager::new(MIB);
            let ids = vec![laid.system.slab_id(), laid.data.slab_id()];
            m.add_slab(laid.system).await;
            m.add_slab(laid.data).await;
            m.persist_to_slabs(ids);
            let root = m.create_volume_any("stormpump", 4 * MIB).await.unwrap();
            let h = m.get_volume(&root).unwrap();
            h.write(0, &vec![7u8; 4096]).await.unwrap();
            h.flush().await.unwrap();
            m.persist().await;
        }
        let kernel = b"vmlinuz 11.89 ".repeat(30_000);
        let pallet_id = {
            let mut store = PalletStore::new(Vec::new());
            store.add_drive(disk_path.clone(), disk.clone());
            let mut spec = PublishSpec::new("kernel1", PalletKind::Boot)
                .member(MemberSpec::new("kernel", "kernel", MemberKind::Kernel, Arc::new(BytesContent(kernel.clone()))))
                .member(MemberSpec::new(
                    "cmdline",
                    "cmdline",
                    MemberKind::BootConfig,
                    Arc::new(BytesContent(b"root=/dev/ublkb0".to_vec())),
                ));
            spec.version_label = "11.89".into();
            spec.priority = Some(15);
            PalletManager::new(store).publish(spec).await.unwrap().id
        };
        disk.flush().await.unwrap();

        // The appliance: that disk as a sealed golden, served over NVMe/TCP.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut config = StormBlockConfig::default();
        let forge_dir = dir.path().join("forge");
        std::fs::create_dir_all(&forge_dir).unwrap();
        config.management.data_dir = Some(forge_dir.to_string_lossy().to_string());
        config.management.advertised_addr = Some("127.0.0.1".into());
        config.nvmeof = Some(section(&format!("127.0.0.1:{port}")));
        let mut vm = VolumeManager::new(MIB);
        let array = RaidArrayId(uuid::Uuid::new_v4());
        let pool = FileDevice::open_with_capacity(dir.path().join("pool.bin").to_str().unwrap(), 512 * MIB)
            .await
            .unwrap();
        vm.add_backing_device(array, Arc::new(pool)).await;
        let golden = vm.create_volume("release-11.89", DISK, array).await.unwrap();
        {
            let g = vm.get_volume(&golden).unwrap();
            let mut buf = vec![0u8; MIB as usize];
            for off in (0..DISK).step_by(MIB as usize) {
                disk.read(off, &mut buf).await.unwrap();
                if buf.iter().any(|b| *b != 0) {
                    g.write(off, &buf).await.unwrap();
                }
            }
            g.flush().await.unwrap();
        }
        vm.seal_volume(golden, None).await.unwrap();
        let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
        let forge = Arc::new(AppState::new(config.clone(), vm, reg, gem));
        let target = mgmt::forge::target_from(config.nvmeof.as_ref().unwrap(), &config).unwrap();
        let reactor = Arc::new(ReactorPool::new(&ReactorConfig { core_count: 1, pin_cores: false }));
        mgmt::forge::serve(&forge, &reactor, Arc::new(target)).await.unwrap();
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        for _ in 0..200 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let serve = |state: Arc<AppState>| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api = listener.local_addr().unwrap();
            let router = mgmt::api::router(state);
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            api
        };
        let forge_api = serve(forge.clone()).await;
        let c = reqwest::Client::new();
        let r = c
            .post(format!("http://{forge_api}/api/v1/synonyms"))
            .json(&serde_json::json!({"namespace": "boothost", "name": "server3", "volume": golden.0.to_string()}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "boothost synonym: {}", r.status());
        let claim: serde_json::Value = c
            .post(format!("http://{forge_api}/api/v1/synonyms/boothost/server3/claim"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let attach = &claim["attach"];
        let uri = NvmeTcpSpec {
            addr: addr.to_string(),
            nqn: attach["nqn"].as_str().unwrap().to_string(),
            nsid: attach["nsid"].as_u64().unwrap() as u32,
            host_nqn: Some(attach["host_nqns"][0].as_str().unwrap().to_string()),
            dhchap: None,
            ..Default::default()
        }
        .uri();

        // The node: its slabs from the claimed clone, as adopt-ublk opens them.
        let (node, _, disks) = super::open_slabs_with_disks(std::slice::from_ref(&uri), None, false).await.unwrap();
        assert!(node.registry().read().await.iter().count() >= 2, "the clone's slabs opened");
        let node_dir = dir.path().join("node");
        std::fs::create_dir_all(&node_dir).unwrap();
        let mut node_config = StormBlockConfig::default();
        node_config.management.data_dir = Some(node_dir.to_string_lossy().to_string());
        let (reg, gem) = (node.registry().clone(), node.gem().clone());
        let state = Arc::new(AppState::new(node_config, node, reg, gem));
        let api = serve(state.clone()).await;
        let pallet = format!("http://{api}/api/v1/pallets/{pallet_id}");

        // Before #314: the engine held the clone and listed nothing on it.
        let r = c.get(&pallet).send().await.unwrap();
        assert_eq!(r.status(), 404, "no boot disks: not listed");

        super::set_boot_disks(&state, disks).await;
        let got: serde_json::Value = c.get(&pallet).send().await.unwrap().json().await.unwrap();
        assert_eq!(got["name"], "kernel1", "{got}");
        assert_eq!(got["kind"], "boot", "{got}");
        assert_eq!(got["drive"], uri.as_str(), "on the claimed clone: {got}");
        let members = got["members"].as_array().unwrap();
        assert_eq!(members.len(), 2, "{got}");
        let k = members.iter().find(|m| m["name"] == "kernel").unwrap();
        assert_eq!(k["byte_len"], kernel.len() as u64);
        assert!(k["digest"].as_str().is_some_and(|d| !d.is_empty()), "{got}");

        let v: serde_json::Value =
            c.post(format!("{pallet}/verify")).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true, "every member re-read over NVMe/TCP: {v}");

        let list: serde_json::Value =
            c.get(format!("http://{api}/api/v1/pallets?kind=boot")).send().await.unwrap().json().await.unwrap();
        assert_eq!(list["count"], 1, "{list}");

        // Read-only: no verb writes to the shared clone.
        for verb in ["activate", "successful"] {
            let r = c.post(format!("{pallet}/{verb}")).send().await.unwrap();
            assert_eq!(r.status(), 404, "{verb} does not reach a boot disk");
        }
        let r = c.delete(&pallet).send().await.unwrap();
        assert_eq!(r.status(), 404, "delete does not reach a boot disk");

        // #322: the open health says this node runs from a remote slab, and
        // names it by transport only.
        let h = c.get(format!("http://{api}/api/v1/health")).send().await.unwrap().text().await.unwrap();
        let hv: serde_json::Value = serde_json::from_str(&h).unwrap();
        assert_eq!(hv["slabs"]["diskless"], true, "{h}");
        assert_eq!(hv["slabs"]["system"], "remote", "{h}");
        assert!(
            hv["slabs"]["items"].as_array().unwrap().iter().all(|i| i["source"] == "remote" && i["transport"] == "nvme-tcp"),
            "{h}"
        );
        assert!(!h.contains("nvme-tcp://") && !h.contains("nqn.") && !h.contains("127.0.0.1"), "health names no remote slab: {h}");
        let v: serde_json::Value =
            c.post(format!("{pallet}/verify")).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true, "still whole: {v}");
    }

    /// #552: a node booted from its local disk holds it only as a boot disk,
    /// and every boot spends a try. Its engine marks the pallet it booted, on
    /// the disk, so the tries stop running out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_marks_the_pallet_it_booted_from_its_own_disk() {
        use crate::pallet::manager::PublishSpec;
        use crate::pallet::{BytesContent, MemberKind, MemberSpec, PalletKind, PalletManager, PalletStore};
        const DISK: u64 = 256 * MIB;
        let dir = tempfile::tempdir().unwrap();
        let disk_path = dir.path().join("node.disk").to_string_lossy().to_string();
        let disk: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_with_capacity(&disk_path, DISK).await.unwrap());
        let mut layout = crate::image::local::LocalLayout::for_drive(DISK);
        layout.system_bytes = 96 * MIB;
        layout.slot_size = MIB;
        layout.boot_bytes = 32 * MIB;
        layout.bulk = false;
        crate::image::local::lay_node_slabs(disk.clone(), &layout).await.unwrap();
        let pallet_id = {
            let mut store = PalletStore::new(Vec::new());
            store.add_drive(disk_path.clone(), disk.clone());
            let mut spec = PublishSpec::new("kernel1", PalletKind::Boot)
                .member(MemberSpec::new("cmdline", "cmdline", MemberKind::BootConfig, Arc::new(BytesContent(b"x".to_vec()))));
            spec.priority = Some(14);
            PalletManager::new(store).publish(spec).await.unwrap().id
        };
        let node = VolumeManager::new(MIB);
        let (reg, gem) = (node.registry().clone(), node.gem().clone());
        let state = Arc::new(AppState::new(StormBlockConfig::default(), node, reg, gem));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = listener.local_addr().unwrap();
        let router = mgmt::api::router(state.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let c = reqwest::Client::new();
        let pallet = format!("http://{api}/api/v1/pallets/{pallet_id}");

        assert_eq!(c.post(format!("{pallet}/successful")).send().await.unwrap().status(), 404, "a disk it does not hold");
        super::set_boot_disks(&state, vec![(disk_path.clone(), disk.clone())]).await;
        let r = c.post(format!("{pallet}/successful")).send().await.unwrap();
        assert_eq!(r.status(), 200);

        // On the disk, as the loader reads it.
        let mut store = PalletStore::new(Vec::new());
        store.add_drive(disk_path, disk);
        let found = store.find(pallet_id).await.unwrap();
        assert!(found.attributes.successful, "{:?}", found.attributes);
        // A write verb beyond this one still does not reach a boot disk.
        assert_eq!(c.delete(&pallet).send().await.unwrap().status(), 404);
    }
}

/// `slab cat` (#262): the initramfs reads the root volume's mount list this
/// way, before anything is exported.
#[cfg(test)]
mod slab_cat_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;
    use crate::drive::slab::SlabFormat;

    #[tokio::test]
    async fn a_file_comes_out_of_a_volume_on_a_slab_with_nothing_attached() {
        const SLOT: u64 = 64 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("system.slab").display().to_string();
        let list = "# volumes /init mounts\nfastetcd:/p/fastetcd\n\nfastetcd-data:/d/fastetcd\n";
        {
            let dev = Arc::new(FileDevice::open_with_capacity(&path, 128 * 1024 * 1024).await.unwrap())
                as Arc<dyn BlockDevice>;
            let slab = Slab::format_with(
                dev,
                SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::System).with_metadata(4 * 1024 * 1024),
            )
            .await
            .unwrap();
            let id = slab.slab_id();
            let mut mgr = VolumeManager::new(SLOT);
            mgr.add_slab(slab).await;
            mgr.keep_metadata_in_first(&[id]);
            let root = mgr.create_volume_any("stormpump", 32 * 1024 * 1024).await.unwrap();
            let h = mgr.get_volume(&root).unwrap();
            crate::fs::ext4::format(&h, &crate::fs::ext4::Ext4Params::default()).await.unwrap();
            crate::fs::files::write_files(&h, &[crate::fs::files::SeedFile::new("/etc/stormblock/mounts", list)])
                .await
                .unwrap();
            h.flush().await.unwrap();
            mgr.persist().await;
        }

        let paths = vec![path];
        let got = volume_file_on_slabs(&paths, "stormpump", "/etc/stormblock/mounts").await.unwrap();
        assert_eq!(got, list.as_bytes());
        match volume_file_on_slabs(&paths, "stormpump", "/etc/stormblock/nothing").await {
            Err((1, _)) => {}
            other => panic!("no such file is exit 1: {other:?}"),
        }
        match volume_file_on_slabs(&paths, "no-such-volume", "/etc/stormblock/mounts").await {
            Err((2, _)) => {}
            other => panic!("no such volume is exit 2: {other:?}"),
        }
    }
}

/// A release erase (#291) as `boot-local` runs it, on a node laid as an
/// install leaves one.
#[cfg(test)]
mod release_erase_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;
    use crate::drive::slab::SlabFormat;
    use crate::fs::files::{exists, read_file, write_files, SeedFile};
    use crate::release_erase::{Ticket, REPORT, TICKET};
    use crate::volume::VolumeId;
    use crate::volume::metadata::Origin;

    const SLOT: u64 = 64 * 1024;
    const SIZE: u64 = 16 * 1024 * 1024;

    async fn ext4(mgr: &mut VolumeManager, name: &str, files: &[(&str, &str)]) -> VolumeId {
        let id = mgr.create_volume_any(name, SIZE).await.unwrap();
        let dev = mgr.get_volume(&id).unwrap();
        crate::fs::ext4::format(&dev, &crate::fs::ext4::Ext4Params::default()).await.unwrap();
        let seeds: Vec<SeedFile> = files.iter().map(|(p, c)| SeedFile::new(*p, *c)).collect();
        write_files(&dev, &seeds).await.unwrap();
        dev.flush().await.unwrap();
        id
    }

    async fn golden(mgr: &mut VolumeManager, name: &str, files: &[(&str, &str)], origin: Origin) -> VolumeId {
        let id = ext4(mgr, name, files).await;
        let fs = crate::fs::disk::probe(&mgr.get_volume(&id).unwrap()).await;
        mgr.seal_volume(id, fs).await.unwrap();
        mgr.set_origin(id, origin);
        id
    }

    async fn clone_of(mgr: &mut VolumeManager, g: VolumeId, name: &str, origin: Origin, files: &[(&str, &str)]) -> VolumeId {
        let id = mgr.create_snapshot(g, name).await.unwrap();
        mgr.set_origin(id, origin);
        let fs = mgr.fs_info(&g).cloned();
        mgr.set_fs_info(id, fs).await.unwrap();
        if !files.is_empty() {
            let dev = mgr.get_volume(&id).unwrap();
            let seeds: Vec<SeedFile> = files.iter().map(|(p, c)| SeedFile::new(*p, *c)).collect();
            write_files(&dev, &seeds).await.unwrap();
            dev.flush().await.unwrap();
        }
        id
    }

    async fn names(mgr: &VolumeManager) -> Vec<String> {
        let mut v = Vec::new();
        for id in mgr.volume_ids() {
            v.push(mgr.get_volume_handle(&id).unwrap().name().await);
        }
        v.sort();
        v
    }

    async fn file(mgr: &VolumeManager, vol: &str, path: &str) -> Option<String> {
        let id = mgr.find_volume(vol).await?;
        let dev = mgr.get_volume(&id)?;
        if !exists(&dev, path).await.unwrap_or(false) {
            return None;
        }
        read_file(&dev, path).await.ok().map(|b| String::from_utf8(b).unwrap())
    }

    /// #788: the install-config's erase word, as boot-local runs it from the
    /// node's own disk: `stormcert-data` laid again empty from its blank
    /// golden, once per id; any other volume, an appliance without the
    /// owner's word, refused with nothing erased; a run cut after its delete
    /// laid by the next.
    #[tokio::test]
    async fn the_erase_word_lays_stormcert_data_again_empty_once() {
        use crate::erase_word::{run, Ran, RECORD};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.slab").display().to_string();
        let staged = dir.path().join("install-config.yaml");
        let old_cert;
        let word = "erase:\n  volume: stormcert-data\n  id: c2-1711-3\n";
        {
            let dev = Arc::new(FileDevice::open_with_capacity(&path, 512 * 1024 * 1024).await.unwrap()) as Arc<dyn BlockDevice>;
            let slab = Slab::format_with(
                dev,
                SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::Data).with_metadata(8 * 1024 * 1024),
            )
            .await
            .unwrap();
            let sid = slab.slab_id();
            let mut mgr = VolumeManager::new(SLOT);
            mgr.add_slab(slab).await;
            mgr.keep_metadata_in_first(&[sid]);
            let g_state = golden(&mut mgr, "stormcos-state.golden", &[("/config/stormcos.toml", "[node]\n")], Origin::Release).await;
            let g_engine = golden(&mut mgr, "stormblock-state.golden", &[("/engine/.keep", "")], Origin::Release).await;
            let g_cert = golden(&mut mgr, "golden-stormcert-data", &[], Origin::Release).await;
            // The live trigger: the word in the node's own install-config.
            clone_of(&mut mgr, g_state, "stormcos-state", Origin::Release, &[("/config/install-config.yaml", word)]).await;
            clone_of(&mut mgr, g_engine, "stormblock-state", Origin::Release, &[]).await;
            old_cert = clone_of(&mut mgr, g_cert, "stormcert-data", Origin::Release, &[("/ca/ca.key", "the node CA's key")]).await;
            mgr.persist().await;
        }
        let paths = vec![path.clone()];
        let (mgr, _) = open_slabs_resuming(&paths, None, true).await.unwrap();
        assert_eq!(file(&mgr, "stormcert-data", "/ca/ca.key").await.as_deref(), Some("the node CA's key"));

        // Another volume, staged ahead of the node's own: refused, nothing erased.
        std::fs::write(&staged, "erase:\n  volume: fastetcd-data\n  id: x\n").unwrap();
        let st = [staged.to_str().unwrap()];
        let (mgr, ran) = run(mgr, &st).await.unwrap();
        assert!(matches!(&ran, Ran::Refused(w) if w.contains("stormcert-data alone")), "{ran:?}");
        assert!(file(&mgr, "stormcert-data", "/ca/ca.key").await.is_some());
        std::fs::remove_file(&staged).unwrap();

        // An appliance (a boot host in its state) without the owner's word: refused.
        let store = crate::state::StateStore::open_volume(mgr.get_volume(&mgr.find_volume("stormblock-state").await.unwrap()).unwrap()).await;
        let mut syn = crate::volume::synonym::SynonymStore::in_memory();
        syn.set_aliases("server7", &[]).unwrap();
        store.put("synonyms.json", serde_json::to_vec(&syn).unwrap()).await.unwrap();
        let (mgr, ran) = run(mgr, &[]).await.unwrap();
        assert!(matches!(&ran, Ran::Refused(w) if w.contains("appliance")), "{ran:?}");
        assert!(file(&mgr, "stormcert-data", "/ca/ca.key").await.is_some(), "an appliance's CA kept");
        store.put("synonyms.json", serde_json::to_vec(&crate::volume::synonym::SynonymStore::in_memory()).unwrap()).await.unwrap();

        // A node: the word runs, from stormcos-state.
        let (mgr, ran) = run(mgr, &[]).await.unwrap();
        let Ran::Done(o) = &ran else { panic!("{ran:?}") };
        assert_eq!(o.state, "done");
        assert!(o.source.contains("stormcos-state"), "{o:?}");
        let new = mgr.find_volume("stormcert-data").await.expect("laid again under the same name");
        assert_ne!(new, old_cert);
        assert!(mgr.get_volume_handle(&old_cert).is_none(), "the old one deleted");
        assert_eq!(file(&mgr, "stormcert-data", "/ca/ca.key").await, None, "empty: the CA is gone");
        assert_eq!(mgr.origin(&new), Origin::Release, "of the same origin");
        assert!(mgr.parent(&new).is_some_and(|p| mgr.is_sealed(&p)), "a clone of the blank golden");
        let rec: crate::erase_word::Record = serde_json::from_slice(&store.get(RECORD).await.unwrap()).unwrap();
        assert_eq!(rec["c2-1711-3"].state, "done");

        // Once: the word still there, the next boot does nothing.
        let (mut mgr, ran) = run(mgr, &[]).await.unwrap();
        assert_eq!(ran, Ran::AlreadyDone);
        assert_eq!(mgr.find_volume("stormcert-data").await, Some(new));

        // A run cut after its delete (the record `running`, no volume):
        // the next boot lays it.
        let g = mgr.parent(&new).unwrap();
        mgr.delete_volume(new).await.unwrap();
        mgr.persist().await;
        let mut cut = rec.clone();
        cut.get_mut("c2-1711-3").unwrap().state = "running".into();
        cut.get_mut("c2-1711-3").unwrap().from = Some(g.0.to_string());
        store.put(RECORD, serde_json::to_vec(&cut).unwrap()).await.unwrap();
        let (mgr, ran) = run(mgr, &[]).await.unwrap();
        assert!(matches!(&ran, Ran::Done(o) if o.state == "done"), "{ran:?}");
        assert!(mgr.find_volume("stormcert-data").await.is_some(), "laid by the next boot");

        // Persisted: a reopen sees what the run left.
        drop(mgr);
        let (mgr, _) = open_slabs_resuming(&paths, None, true).await.unwrap();
        assert!(mgr.find_volume("stormcert-data").await.is_some());
        assert_eq!(file(&mgr, "stormcert-data", "/ca/ca.key").await, None);
    }

    /// #791: the word delivered to a running node with no shell, through
    /// the API's path (`erase_word::keep`: the engine's data directory
    /// captured to `stormblock-state`), then reboots from the node's own
    /// disk: erased once; the next boot does nothing; every boot says what it
    /// did, a word or none, in `erase-word-last.json`.
    #[tokio::test]
    async fn an_erase_word_kept_through_the_api_runs_once_across_reboots() {
        use crate::erase_word::{keep, run, Last, Pending, Ran, LAST, PENDING, RECORD};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.slab").display().to_string();
        let engine_dir = dir.path().join("engine");
        std::fs::create_dir_all(&engine_dir).unwrap();
        let old_cert;
        {
            let dev = Arc::new(FileDevice::open_with_capacity(&path, 512 * 1024 * 1024).await.unwrap()) as Arc<dyn BlockDevice>;
            let slab = Slab::format_with(
                dev,
                SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::Data).with_metadata(8 * 1024 * 1024),
            )
            .await
            .unwrap();
            let sid = slab.slab_id();
            let mut mgr = VolumeManager::new(SLOT);
            mgr.add_slab(slab).await;
            mgr.keep_metadata_in_first(&[sid]);
            let g_state = golden(&mut mgr, "stormcos-state.golden", &[("/config/stormcos.toml", "[node]\n")], Origin::Release).await;
            let g_engine = golden(&mut mgr, "stormblock-state.golden", &[("/engine/.keep", "")], Origin::Release).await;
            let g_cert = golden(&mut mgr, "golden-stormcert-data", &[], Origin::Release).await;
            // The node's own install-config has no word: the API is the route.
            clone_of(&mut mgr, g_state, "stormcos-state", Origin::Release, &[("/config/install-config.yaml", "sshKey: x\n")]).await;
            let engine = clone_of(&mut mgr, g_engine, "stormblock-state", Origin::Release, &[]).await;
            old_cert = clone_of(&mut mgr, g_cert, "stormcert-data", Origin::Release, &[("/ca/ca.key", "the node CA's key")]).await;
            mgr.persist().await;

            // A boot with no word says so.
            let (m, ran) = run(mgr, &[]).await.unwrap();
            assert_eq!(ran, Ran::None);
            mgr = m;
            let store = crate::state::StateStore::open_volume(mgr.get_volume(&engine).unwrap()).await;
            let last: Last = serde_json::from_slice(&store.get(LAST).await.unwrap()).unwrap();
            assert_eq!(last.outcome, "none");
            assert_eq!(last.read, ["stormblock-state:erase-word.json", "stormcos-state:/config/install-config.yaml"]);

            // The running engine is asked (PUT /api/v1/erase-word).
            let p = Pending {
                volume: "stormcert-data".into(),
                id: "c2nr0q2-1711-3".into(),
                appliance: None,
                state: "pending".into(),
                asked_at: 1,
                asked_by: "admin".into(),
            };
            keep(&engine_dir, &store, &p).await.unwrap();
            mgr.persist().await;
        }

        // Reboot: the word runs.
        let paths = vec![path.clone()];
        let (mgr, _) = open_slabs_resuming(&paths, None, true).await.unwrap();
        assert!(file(&mgr, "stormcert-data", "/ca/ca.key").await.is_some());
        let (mgr, ran) = run(mgr, &[]).await.unwrap();
        let Ran::Done(o) = &ran else { panic!("{ran:?}") };
        assert_eq!((o.state.as_str(), o.source.as_str()), ("done", "stormblock-state:erase-word.json"));
        assert!(mgr.get_volume_handle(&old_cert).is_none(), "the old one deleted");
        assert_eq!(file(&mgr, "stormcert-data", "/ca/ca.key").await, None, "empty: the CA is gone");
        let new = mgr.find_volume("stormcert-data").await.unwrap();
        let store = crate::state::StateStore::open_volume(mgr.get_volume(&mgr.find_volume("stormblock-state").await.unwrap()).unwrap()).await;
        let last: Last = serde_json::from_slice(&store.get(LAST).await.unwrap()).unwrap();
        assert_eq!((last.outcome.as_str(), last.id.as_deref()), ("done", Some("c2nr0q2-1711-3")));
        let p: Pending = serde_json::from_slice(&store.get(PENDING).await.unwrap()).unwrap();
        assert_eq!(p.state, "ran", "the API's word taken");

        // Reboot again: nothing.
        drop(mgr);
        let (mgr, _) = open_slabs_resuming(&paths, None, true).await.unwrap();
        let (mgr, ran) = run(mgr, &[]).await.unwrap();
        assert_eq!(ran, Ran::None, "the API's word is taken, the install-config has none");
        assert_eq!(mgr.find_volume("stormcert-data").await, Some(new), "not erased again");
        let store = crate::state::StateStore::open_volume(mgr.get_volume(&mgr.find_volume("stormblock-state").await.unwrap()).unwrap()).await;
        let rec: crate::erase_word::Record = serde_json::from_slice(&store.get(RECORD).await.unwrap()).unwrap();
        assert_eq!(rec["c2nr0q2-1711-3"].state, "done");

        // The same word put back pending (an engine restored from an older
        // capture): its id keeps it from running again.
        let mut again = p.clone();
        again.state = "pending".into();
        store.put(PENDING, serde_json::to_vec(&again).unwrap()).await.unwrap();
        let (mgr, ran) = run(mgr, &[]).await.unwrap();
        assert_eq!(ran, Ran::AlreadyDone);
        assert_eq!(mgr.find_volume("stormcert-data").await, Some(new));

        // A refused word is recorded by id with why, and readable.
        let bad = dir.path().join("install-config.yaml");
        std::fs::write(&bad, "erase:\n  volume: fastetcd-data\n  id: wrong-1\n").unwrap();
        let (_mgr, ran) = run(mgr, &[bad.to_str().unwrap()]).await.unwrap();
        assert!(matches!(ran, Ran::Refused(_)));
        let rec: crate::erase_word::Record = serde_json::from_slice(&store.get(RECORD).await.unwrap()).unwrap();
        assert_eq!(rec["wrong-1"].state, "refused");
        assert!(rec["wrong-1"].why.as_deref().is_some_and(|w| w.contains("stormcert-data alone")));
        let last: Last = serde_json::from_slice(&store.get(LAST).await.unwrap()).unwrap();
        assert_eq!(last.outcome, "refused");
    }

    #[tokio::test]
    async fn a_release_keeps_the_releases_goldens_and_the_record_and_lays_the_rest_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.slab").display().to_string();
        let declared = "[node]\nhostname = \"stormblock1\"\n\n[cluster]\nrole = \"master\"\n\n[network]\nmode = \"static\"\n";
        let (old_etcd, old_uuid);
        {
            let dev = Arc::new(FileDevice::open_with_capacity(&path, 512 * 1024 * 1024).await.unwrap()) as Arc<dyn BlockDevice>;
            let slab = Slab::format_with(
                dev,
                SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::Data).with_metadata(8 * 1024 * 1024),
            )
            .await
            .unwrap();
            let sid = slab.slab_id();
            let mut mgr = VolumeManager::new(SLOT);
            mgr.add_slab(slab).await;
            mgr.keep_metadata_in_first(&[sid]);
            // The release's: goldens and the clones an install laid of them.
            let g_state = golden(&mut mgr, "stormcos-state.golden", &[("/config/stormcos.toml", "[node]\n")], Origin::Release).await;
            let g_engine = golden(&mut mgr, "stormblock-state.golden", &[("/engine/.keep", "")], Origin::Release).await;
            let g_etcd = golden(&mut mgr, "fastetcd-data.golden", &[("/README", "empty")], Origin::Release).await;
            let g_pvc = golden(&mut mgr, "pvc-ext4j-64m.golden", &[], Origin::Release).await;
            clone_of(
                &mut mgr,
                g_state,
                "stormcos-state",
                Origin::Release,
                &[("/config/stormcos.toml", declared), ("/config/install-config.yaml", "sshKey: ssh-ed25519 AAAA\n"), ("/config/joined", "cluster-x")],
            )
            .await;
            let engine = clone_of(&mut mgr, g_engine, "stormblock-state", Origin::Release, &[]).await;
            old_etcd = clone_of(&mut mgr, g_etcd, "fastetcd-data", Origin::Release, &[("/member/db", "the cluster's etcd")]).await;
            old_uuid = mgr.fs_info(&old_etcd).and_then(|f| f.uuid);
            // The node's and the cluster's.
            clone_of(&mut mgr, g_pvc, "pvc-0001", Origin::Node, &[("/data", "a workload's")]).await;
            golden(&mut mgr, "golden-customer-app", &[("/app", "customer image")], Origin::Node).await;
            ext4(&mut mgr, "old-unmarked", &[("/x", "from before #349")]).await;
            let rec = ext4(&mut mgr, "system-data", &[("/history/boots", "kept")]).await;
            mgr.set_origin(rec, Origin::Node);
            // The ticket, as the live call leaves it in stormblock-state.
            let store = crate::state::StateStore::open_volume(mgr.get_volume(&engine).unwrap()).await;
            let t = Ticket {
                id: "t-1".into(),
                erase: crate::drive::erase::EraseLevel::Once,
                asked_at: 1,
                asked_by: "admin".into(),
                force: false,
                state: "pending".into(),
                declaration: None,
                relay: None,
            };
            store.put(TICKET, serde_json::to_vec(&t).unwrap()).await.unwrap();
            mgr.persist().await;
        }

        let paths = vec![path.clone()];
        let (mgr, _) = open_slabs_resuming(&paths, None, true).await.unwrap();
        let mgr = run_release_ticket(mgr).await.unwrap();
        let want = [
            "fastetcd-data",
            "fastetcd-data.golden",
            "pvc-ext4j-64m.golden",
            "stormblock-state",
            "stormblock-state.golden",
            "stormcos-state",
            "stormcos-state.golden",
            "system-data",
        ];
        assert_eq!(names(&mgr).await, want);
        // Laid fresh: a new volume, a new identity, nothing of the cluster's.
        let etcd = mgr.find_volume("fastetcd-data").await.unwrap();
        assert_ne!(etcd, old_etcd);
        assert_eq!(mgr.origin(&etcd), Origin::Release);
        assert!(mgr.fs_info(&etcd).and_then(|f| f.uuid).is_some_and(|u| Some(u) != old_uuid));
        assert_eq!(file(&mgr, "fastetcd-data", "/member/db").await, None);
        assert_eq!(file(&mgr, "fastetcd-data", "/README").await.as_deref(), Some("empty"));
        // The declaration back, the role not; nothing else of /state.
        let toml = file(&mgr, "stormcos-state", "/config/stormcos.toml").await.unwrap();
        assert!(toml.contains("stormblock1") && toml.contains("static") && !toml.contains("master"), "{toml}");
        assert!(file(&mgr, "stormcos-state", "/config/install-config.yaml").await.unwrap().contains("sshKey"));
        assert_eq!(file(&mgr, "stormcos-state", "/config/joined").await, None);
        assert_eq!(file(&mgr, "system-data", "/history/boots").await.as_deref(), Some("kept"));
        // The fresh state volume: the report, no ticket.
        let st = crate::state::StateStore::open_volume(mgr.get_volume(&mgr.find_volume("stormblock-state").await.unwrap()).unwrap()).await;
        assert!(st.get(TICKET).await.is_none(), "the ticket went with the old state volume");
        let r: crate::release_erase::Report = serde_json::from_slice(&st.get(REPORT).await.unwrap()).unwrap();
        assert_eq!(r.ticket, "t-1");
        for gone in ["pvc-0001", "golden-customer-app", "old-unmarked"] {
            assert!(r.erased.iter().any(|n| n == gone), "{gone} erased: {r:?}");
        }
        assert!(r.relaid.iter().any(|n| n == "stormblock-state") && r.relaid.iter().any(|n| n == "fastetcd-data"));
        assert!(r.slots > 0 && r.failed.is_empty(), "{r:?}");
        assert!(r.carried.iter().any(|p| p == "/config/stormcos.toml"));
        drop(mgr);

        // From the disk alone: the same, and no second run. What was freed
        // is still waiting to be overwritten (#286): the successor's eraser
        // takes it from the slot table.
        let (mgr, _) = open_slabs_resuming(&paths, None, true).await.unwrap();
        assert_eq!(names(&mgr).await, want);
        let waiting: u64 = mgr.registry().read().await.iter().map(|(_, s)| s.erasing_slots()).sum();
        assert_eq!(waiting, r.slots, "every freed slot queued for overwrite, across a reopen");
        let mut again = run_release_ticket(mgr).await.unwrap();
        assert_eq!(names(&again).await, want);
        // A cut between the old state volume's delete and the rename: the
        // next boot gives the fresh one its name.
        let st = again.find_volume("stormblock-state").await.unwrap();
        again.rename_volume(st, "stormblock-state.release-new").await.unwrap();
        again.persist().await;
        let again = run_release_ticket(again).await.unwrap();
        assert_eq!(names(&again).await, want);
        assert!(file(&again, "stormcos-state", "/config/install-config.yaml").await.is_some());
    }

    /// The ticket in `stormblock-state`, as the disk has it now.
    async fn ticket_on(mgr: &VolumeManager) -> Option<Ticket> {
        let id = mgr.find_volume("stormblock-state").await?;
        let st = crate::state::StateStore::open_volume(mgr.get_volume(&id)?).await;
        serde_json::from_slice(&st.get(TICKET).await?).ok()
    }

    /// #716, findings bf72463adfbf and e535779343ee: a step that fails stops
    /// the run before the state volume is touched, and the ticket keeps the
    /// plan of what is laid again (saved before the first delete), so a run
    /// cut after its deletes lays those volumes back, the declaration in
    /// `stormcos-state`, though nothing of them is left to plan from.
    #[tokio::test]
    async fn a_release_that_fails_or_is_cut_keeps_its_ticket_and_lays_its_plan_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.slab").display().to_string();
        let declared = "[node]\nhostname = \"stormblock1\"\n\n[cluster]\nrole = \"master\"\n";
        let (old_engine, pvc);
        {
            let dev = Arc::new(FileDevice::open_with_capacity(&path, 512 * 1024 * 1024).await.unwrap()) as Arc<dyn BlockDevice>;
            let slab = Slab::format_with(
                dev,
                SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::Data).with_metadata(8 * 1024 * 1024),
            )
            .await
            .unwrap();
            let sid = slab.slab_id();
            let mut mgr = VolumeManager::new(SLOT);
            mgr.add_slab(slab).await;
            mgr.keep_metadata_in_first(&[sid]);
            let g_state = golden(&mut mgr, "stormcos-state.golden", &[("/config/stormcos.toml", "[node]\n")], Origin::Release).await;
            let g_engine = golden(&mut mgr, "stormblock-state.golden", &[("/engine/.keep", "")], Origin::Release).await;
            let g_etcd = golden(&mut mgr, "fastetcd-data.golden", &[("/README", "empty")], Origin::Release).await;
            clone_of(&mut mgr, g_state, "stormcos-state", Origin::Release, &[("/config/stormcos.toml", declared)]).await;
            old_engine = clone_of(&mut mgr, g_engine, "stormblock-state", Origin::Release, &[]).await;
            clone_of(&mut mgr, g_etcd, "fastetcd-data", Origin::Release, &[("/member/db", "the cluster's etcd")]).await;
            pvc = ext4(&mut mgr, "pvc-0001", &[("/data", "a workload's")]).await;
            mgr.set_origin(pvc, Origin::Node);
            let store = crate::state::StateStore::open_volume(mgr.get_volume(&old_engine).unwrap()).await;
            let t = Ticket {
                id: "t-716".into(),
                erase: crate::drive::erase::EraseLevel::Once,
                asked_at: 1,
                asked_by: "admin".into(),
                force: false,
                state: "pending".into(),
                declaration: None,
                relay: None,
            };
            store.put(TICKET, serde_json::to_vec(&t).unwrap()).await.unwrap();
            mgr.persist().await;
        }
        let paths = vec![path.clone()];

        // A delete that fails (the PVC held, as something serving it would):
        // the run is an error, the boot stops, the old state volume and its
        // ticket stay, now with the plan and the declaration in it.
        let (mgr, _) = open_slabs_resuming(&paths, None, true).await.unwrap();
        mgr.holds().hold(pvc.0, "a test's hold");
        let err = run_release_ticket(mgr).await.err().expect("a delete that failed is no release done");
        assert!(err.to_string().contains("pvc-0001: not deleted"), "{err}");
        assert!(err.to_string().contains("the ticket stays"), "{err}");
        let (mut mgr, _) = open_slabs_resuming(&paths, None, true).await.unwrap();
        assert_eq!(mgr.find_volume("stormblock-state").await, Some(old_engine), "the old state volume is still the one read");
        assert!(mgr.find_volume("stormblock-state.release-new").await.is_none());
        assert!(mgr.find_volume("pvc-0001").await.is_some(), "the held volume was not deleted");
        let t = ticket_on(&mgr).await.expect("the ticket is still there");
        assert!(t.pending());
        let mut planned: Vec<String> = t.relay.clone().unwrap().into_iter().map(|r| r.name).collect();
        planned.sort();
        assert_eq!(planned, ["fastetcd-data", "stormblock-state", "stormcos-state"], "the plan saved before the first delete");
        assert!(t.declaration.as_ref().unwrap().files.contains_key("/config/stormcos.toml"));

        // A cut after the deletes: stormcos-state and fastetcd-data gone,
        // nothing laid yet. Nothing of them is left to plan from; the
        // ticket's plan lays them back, the declaration written again.
        for gone in ["stormcos-state", "fastetcd-data"] {
            let id = mgr.find_volume(gone).await.unwrap();
            mgr.delete_volume(id).await.unwrap();
        }
        mgr.persist().await;
        drop(mgr);
        let (mgr, _) = open_slabs_resuming(&paths, None, true).await.unwrap();
        let mgr = run_release_ticket(mgr).await.unwrap();
        assert_eq!(
            names(&mgr).await,
            [
                "fastetcd-data",
                "fastetcd-data.golden",
                "stormblock-state",
                "stormblock-state.golden",
                "stormcos-state",
                "stormcos-state.golden",
            ]
        );
        assert_eq!(file(&mgr, "fastetcd-data", "/README").await.as_deref(), Some("empty"));
        assert_eq!(file(&mgr, "fastetcd-data", "/member/db").await, None);
        let toml = file(&mgr, "stormcos-state", "/config/stormcos.toml").await.unwrap();
        assert!(toml.contains("stormblock1") && !toml.contains("master"), "{toml}");
        assert_ne!(mgr.find_volume("stormblock-state").await, Some(old_engine));
        assert!(ticket_on(&mgr).await.is_none(), "the ticket went with the old state volume, once all of it was done");
        let st = crate::state::StateStore::open_volume(mgr.get_volume(&mgr.find_volume("stormblock-state").await.unwrap()).unwrap()).await;
        let r: crate::release_erase::Report = serde_json::from_slice(&st.get(REPORT).await.unwrap()).unwrap();
        assert!(r.failed.is_empty(), "{r:?}");
        assert!(r.erased.iter().any(|n| n == "pvc-0001"), "{r:?}");
        for n in ["fastetcd-data", "stormcos-state", "stormblock-state"] {
            assert!(r.relaid.iter().any(|x| x == n), "{n} laid again: {r:?}");
        }
    }
}

/// `clone` and `golden --from-volume` (#87): a golden into a slab with no
/// engine, a CoW clone of it written as a consumer would, and the result out
/// again as a golden image.
#[cfg(test)]
mod offline_clone_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;
    use crate::drive::slab::SlabFormat;
    use crate::fs::files::{read_file, write_files, SeedFile};

    async fn ext4_image(path: &str, size: u64, files: &[(&str, &str)]) {
        let dev = Arc::new(FileDevice::open_with_capacity(path, size).await.unwrap()) as Arc<dyn BlockDevice>;
        crate::fs::ext4::format(&dev, &crate::fs::ext4::Ext4Params::default()).await.unwrap();
        let seeds: Vec<SeedFile> = files.iter().map(|(p, c)| SeedFile::new(*p, *c)).collect();
        write_files(&dev, &seeds).await.unwrap();
        dev.flush().await.unwrap();
    }

    async fn read_from(path: &str, file: &str) -> Option<Vec<u8>> {
        let dev = Arc::new(FileDevice::open(path).await.unwrap()) as Arc<dyn BlockDevice>;
        read_file(&dev, file).await.ok()
    }

    #[tokio::test]
    async fn a_golden_is_cloned_in_a_slab_written_and_written_out_again() {
        const SLOT: u64 = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n).display().to_string();
        let slab = p("work.slab");
        {
            let dev = Arc::new(FileDevice::open_with_capacity(&slab, 512 * 1024 * 1024).await.unwrap())
                as Arc<dyn BlockDevice>;
            Slab::format_with(
                dev,
                SlabFormat::new(SLOT, StorageTier::Hot).with_role(SlabRole::Data).with_metadata(4 * 1024 * 1024),
            )
            .await
            .unwrap();
        }
        let base = p("fedora.img");
        ext4_image(&base, 64 * 1024 * 1024, &[("/etc/os-release", "NAME=base\n")]).await;
        let slabs = vec![slab.clone()];

        // Import + clone into the freshly formatted slab; a second clone
        // imports nothing.
        handle_clone(&slabs, None, &base, "work1", None).await.unwrap();
        let arrays = |m: &VolumeManager| m.array_slab_pairs().into_iter().map(|(a, _)| a).collect::<Vec<_>>();
        let first = arrays(&open_slabs_and_restore(&slabs, None).await.unwrap());
        assert_eq!(first.len(), 1);
        assert_eq!(arrays(&open_slabs_and_restore(&slabs, None).await.unwrap()), first, "one array, every open");
        handle_clone(&slabs, None, &base, "work2", Some("128M")).await.unwrap();
        let err = handle_clone(&slabs, None, &base, "work1", None).await.unwrap_err();
        assert!(err.to_string().contains("already holds a volume named work1"), "{err}");
        let (golden, golden_fs, w1_fs, w2_size) = {
            let mgr = open_slabs_and_restore(&slabs, None).await.unwrap();
            let names = mgr.list_volumes().await;
            let goldens: Vec<_> = names.iter().filter(|(_, n, ..)| n.starts_with("golden-fedora-")).collect();
            assert_eq!(goldens.len(), 1, "imported once: {names:?}");
            let g = goldens[0].0;
            assert!(mgr.is_sealed(&g));
            let w1 = mgr.find_volume("work1").await.unwrap();
            let w2 = mgr.find_volume("work2").await.unwrap();
            assert!(!mgr.is_sealed(&w1));
            (
                g,
                mgr.fs_info(&g).and_then(|f| f.uuid),
                mgr.fs_info(&w1).and_then(|f| f.uuid),
                mgr.get_volume(&w2).unwrap().capacity_bytes(),
            )
        };
        assert!(golden_fs.is_some() && w1_fs.is_some() && golden_fs != w1_fs, "a clone has its own identity");
        assert!(w2_size >= 128 * 1024 * 1024);

        // A consumer writes into the clone (what `attach --mount` hands over),
        // and releases it: the records go back to the slab.
        {
            let mgr = open_slabs_and_restore(&slabs, None).await.unwrap();
            let w1 = mgr.find_volume("work1").await.unwrap();
            let h = mgr.get_volume(&w1).unwrap();
            write_files(&h, &[SeedFile::new("/usr/bin/tool", "installed\n")]).await.unwrap();
            h.flush().await.unwrap();
            mgr.persist_checked().await.unwrap();
        }

        // Out again as a golden image, and sealed in the slab too.
        let out = p("new.img");
        handle_golden_from_volume(&slabs, None, "work1", &out, true, true).await.unwrap();
        assert_eq!(read_from(&out, "/usr/bin/tool").await.as_deref(), Some(&b"installed\n"[..]));
        assert_eq!(read_from(&out, "/etc/os-release").await.as_deref(), Some(&b"NAME=base\n"[..]));
        assert!(std::fs::metadata(&out).unwrap().len() >= 64 * 1024 * 1024);

        // The golden did not change; the sealed work1 clones again by name.
        {
            let mgr = open_slabs_and_restore(&slabs, None).await.unwrap();
            let g = mgr.get_volume(&golden).unwrap();
            assert!(read_file(&g, "/usr/bin/tool").await.is_err(), "the golden is untouched");
            let w1 = mgr.find_volume("work1").await.unwrap();
            assert!(mgr.is_sealed(&w1));
        }
        handle_clone(&slabs, None, "work1", "work3", None).await.unwrap();
        {
            let mgr = open_slabs_and_restore(&slabs, None).await.unwrap();
            let w3 = mgr.find_volume("work3").await.unwrap();
            let h = mgr.get_volume(&w3).unwrap();
            assert_eq!(read_file(&h, "/usr/bin/tool").await.unwrap(), b"installed\n");
        }

        // The written-out image is a golden of its own: a different content,
        // so a second import, next to the first.
        handle_clone(&slabs, None, &out, "work4", None).await.unwrap();
        let mgr = open_slabs_and_restore(&slabs, None).await.unwrap();
        let goldens = mgr.list_volumes().await.into_iter().filter(|(_, n, ..)| n.starts_with("golden-")).count();
        assert_eq!(goldens, 2);
        // An unsealed volume is not a golden to clone.
        let err = handle_clone(&slabs, None, "work2", "work5", None).await.unwrap_err();
        assert!(err.to_string().contains("not sealed"), "{err}");
    }
}

/// #269 on server3: the node's API during a flow-over onto one spinning disk.
///
/// A model of the node, run through the code `adopt-ublk` runs: the
/// appliance's slab (slow: forge reads at ~2.5 MB/s), the local system and
/// data slabs on one 7200 rpm disk (one actuator, a seek per I/O, slow cache
/// flushes), the node's own I/O (a volume written and fsync'd, a golden
/// read), the flow-over `spawn_flow_over` starts, and the API through the
/// real router: listing volumes and cloning a PVC template, timed. A request
/// still waiting at 5 s prints where everything is parked (task dump, locks).
///
/// Ignored in the routine check (minutes, and it measures): run it with
/// `cargo nextest run --run-ignored only server3_api_during_flow_over`.
#[cfg(all(test, target_os = "linux"))]
mod flow_over_api_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;
    use crate::drive::slab::SlabFormat;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// One spinning disk: every I/O of every partition on it goes through
    /// one actuator.
    struct Disk {
        /// The device's flush coalescing, as SasDevice has it (#269).
        flushes: crate::drive::flushgate::FlushGate,
        actuator: tokio::sync::Mutex<()>,
        on: AtomicBool,
        seek: Duration,
        bytes_per_sec: f64,
        flush: Duration,
    }

    impl Disk {
        async fn io(&self, len: usize) -> Option<tokio::sync::MutexGuard<'_, ()>> {
            if !self.on.load(Ordering::Relaxed) {
                return None;
            }
            let g = self.actuator.lock().await;
            tokio::time::sleep(self.seek + Duration::from_secs_f64(len as f64 / self.bytes_per_sec)).await;
            Some(g)
        }
    }

    struct OnDisk(Arc<dyn BlockDevice>, Arc<Disk>);

    #[async_trait::async_trait]
    impl BlockDevice for OnDisk {
        fn id(&self) -> &crate::drive::DeviceId {
            self.0.id()
        }
        fn capacity_bytes(&self) -> u64 {
            self.0.capacity_bytes()
        }
        fn block_size(&self) -> u32 {
            self.0.block_size()
        }
        fn optimal_io_size(&self) -> u32 {
            self.0.optimal_io_size()
        }
        fn device_type(&self) -> crate::drive::DriveType {
            self.0.device_type()
        }
        async fn read(&self, offset: u64, buf: &mut [u8]) -> crate::drive::DriveResult<usize> {
            let _g = self.1.io(buf.len()).await;
            self.0.read(offset, buf).await
        }
        async fn write(&self, offset: u64, buf: &[u8]) -> crate::drive::DriveResult<usize> {
            let _g = self.1.io(buf.len()).await;
            self.0.write(offset, buf).await
        }
        async fn flush(&self) -> crate::drive::DriveResult<()> {
            let disk = self.1.clone();
            let inner = self.0.clone();
            self.1
                .flushes
                .flush("model-disk", || async move {
                    if disk.on.load(Ordering::Relaxed) {
                        let _g = disk.actuator.lock().await;
                        tokio::time::sleep(disk.flush).await;
                    }
                    inner.flush().await
                })
                .await
        }
        async fn discard(&self, offset: u64, len: u64) -> crate::drive::DriveResult<()> {
            self.0.discard(offset, len).await
        }
        fn discard_granularity(&self) -> u32 {
            self.0.discard_granularity()
        }
        fn smart_status(&self) -> crate::drive::DriveResult<crate::drive::SmartData> {
            self.0.smart_status()
        }
    }

    fn pct(v: &mut [f64], p: f64) -> f64 {
        if v.is_empty() {
            return 0.0;
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[((v.len() as f64 - 1.0) * p).round() as usize]
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn server3_api_during_flow_over() {
        let _serial = crate::testlock::flow().await; // #585: process-wide state, one test at a time
        std::env::set_var("STORMBLOCK_TASK_DUMP", "1"); // a model that dumps (#368: off by default)
        const SLOT: u64 = 1024 * 1024;
        const MIB: u64 = 1024 * 1024;
        let run_for = Duration::from_secs(
            std::env::var("FLOW_API_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(90),
        );
        let dir = tempfile::tempdir().unwrap();
        // The node's one disk, and forge's (spinning too, ~2.5 MB/s to a node).
        let local = Arc::new(Disk {
            flushes: Default::default(),
            actuator: tokio::sync::Mutex::new(()),
            on: AtomicBool::new(false),
            seek: Duration::from_millis(8),
            bytes_per_sec: 150e6,
            // 25 ms for a CMR disk; a drive-managed SMR disk (server3's
            // ST2000DM008) drains its media cache on a flush: seconds.
            flush: Duration::from_millis(
                std::env::var("FLOW_API_FLUSH_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(25),
            ),
        });
        let forge = Arc::new(Disk {
            flushes: Default::default(),
            actuator: tokio::sync::Mutex::new(()),
            on: AtomicBool::new(false),
            seek: Duration::from_millis(4),
            bytes_per_sec: 2.5e6,
            flush: Duration::from_millis(10),
        });
        let open = |name: &str, size: u64, disk: Arc<Disk>| {
            let path = dir.path().join(name).display().to_string();
            async move {
                let f = Arc::new(FileDevice::open_with_capacity(&path, size).await.unwrap()) as Arc<dyn BlockDevice>;
                Arc::new(OnDisk(f, disk)) as Arc<dyn BlockDevice>
            }
        };
        let fmt = |role: SlabRole| SlabFormat::new(SLOT, StorageTier::Hot).with_role(role).with_metadata(8 * MIB);

        let mut mgr = VolumeManager::new(SLOT);
        // The appliance clone's system slab: goldens, still to move.
        let src = Slab::format_with(open("forge-system.slab", 1024 * MIB, forge.clone()).await, fmt(SlabRole::System))
            .await
            .unwrap();
        let src_id = src.slab_id();
        mgr.add_slab(src).await;
        let mut goldens = Vec::new();
        for i in 0..6 {
            let v = mgr.create_volume_any(&format!("golden-{i}"), 64 * MIB, ).await.unwrap();
            let h = mgr.get_volume(&v).unwrap();
            h.write(0, &vec![(i as u8) + 1; (64 * MIB) as usize]).await.unwrap();
            h.flush().await.unwrap();
            mgr.seal_volume(v, None).await.unwrap();
            goldens.push(v);
        }
        // The node's own disk: system slab (where the goldens go) and data.
        let sys = Slab::format_with(open("sda-system.slab", 1024 * MIB, local.clone()).await, fmt(SlabRole::System))
            .await
            .unwrap();
        let sys_id = sys.slab_id();
        mgr.add_slab(sys).await;
        let data = Slab::format_with(open("sda-data.slab", 1024 * MIB, local.clone()).await, fmt(SlabRole::Data))
            .await
            .unwrap();
        let data_id = data.slab_id();
        mgr.add_slab(data).await;
        mgr.keep_metadata_in_first(&[data_id, sys_id]);

        let mut config = StormBlockConfig::default();
        config.management.data_dir = Some(dir.path().join("engine").display().to_string());
        std::fs::create_dir_all(dir.path().join("engine")).unwrap();
        let (reg, gem) = (mgr.registry().clone(), mgr.gem().clone());
        let state = Arc::new(AppState::new(config, mgr, reg, gem));
        crate::mgmt::debug::start(state.clone());

        // The PVC blank every claim clones, and a volume the node writes.
        let tpl = crate::fs::template::create(
            &state.volume_manager,
            &state.fstemplates,
            &crate::fs::template::TemplateSpec::new("pvc-ext4j-64m", 64 * MIB),
        )
        .await
        .unwrap();
        let app = {
            let mut vm = state.volume_manager.lock().await;
            let id = vm.create_volume_any("fastetcd-data", 256 * MIB).await.unwrap();
            vm.get_volume(&id).unwrap()
        };

        // The flow-over, as adopt-ublk starts it: sources quarantined and
        // recorded, then moved with a persist after each extent.
        {
            let vm = state.volume_manager.lock().await;
            vm.registry().write().await.set_quarantined(src_id, true);
            vm.record_flow_over(sys_id, vec![src_id]);
            vm.persist().await;
        }
        local.on.store(true, Ordering::Relaxed);
        forge.on.store(true, Ordering::Relaxed);
        let flow = {
            let st = state.clone();
            let (gem, reg) = (state.gem.clone(), state.slab_registry.clone());
            tokio::spawn(async move {
                // As spawn_flow_over persists (#269).
                let persist = move || {
                    let st = st.clone();
                    async move { crate::volume::VolumeManager::persist_detached(&st.volume_manager).await }
                };
                super::flow_system_half(&gem, &reg, &[src_id], sys_id, persist, None).await
            })
        };

        // The node's own I/O: fsync'd writes (fastetcd), and reads of a golden
        // (a container's executable).
        let stop = Arc::new(AtomicBool::new(false));
        let fg = {
            let (stop, app) = (stop.clone(), app.clone());
            tokio::spawn(async move {
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    app.write((n % 64) * 4096, &[n as u8; 4096]).await.unwrap();
                    app.flush().await.unwrap();
                    n += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
        };
        let rd = {
            let stop = stop.clone();
            let g = state.volume_manager.lock().await.get_volume(&goldens[0]).unwrap();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let _ = g.read((n * 7919 % 1000) * 65536, &mut buf).await;
                    n += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        };

        // The API, as the kubelet asks it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = listener.local_addr().unwrap();
        let router = crate::mgmt::api::router(state.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let c = reqwest::Client::builder().timeout(Duration::from_secs(120)).build().unwrap();
        let mut lat: std::collections::BTreeMap<&str, Vec<f64>> = Default::default();
        let mut dumped = 0;
        let began = Instant::now();
        let mut i = 0;
        while began.elapsed() < run_for {
            for (what, method, url, body) in [
                ("list", reqwest::Method::GET, format!("http://{api}/api/v1/volumes"), None),
                (
                    "clone",
                    reqwest::Method::POST,
                    format!("http://{api}/api/v1/fstemplates/{}/clone", tpl.id),
                    Some(serde_json::json!({"name": format!("pvc-perf-{i}")})),
                ),
            ] {
                let mut req = c.request(method, &url);
                if let Some(b) = body {
                    req = req.json(&b);
                }
                let t = Instant::now();
                let send = req.send();
                tokio::pin!(send);
                let res = loop {
                    tokio::select! {
                        r = &mut send => break r,
                        _ = tokio::time::sleep(Duration::from_secs(5)), if dumped < 2 && t.elapsed() < Duration::from_secs(6) => {
                            dumped += 1;
                            eprintln!("=== {what} waiting 5 s ===\n{}\n{}",
                                crate::mgmt::debug::locks(&state),
                                crate::mgmt::debug::task_dump(Duration::from_secs(5)).await);
                        }
                    }
                };
                let secs = t.elapsed().as_secs_f64();
                lat.entry(what).or_default().push(secs);
                match res {
                    Ok(r) if r.status().is_success() => {}
                    Ok(r) => eprintln!("{what}: {}", r.status()),
                    Err(e) => eprintln!("{what}: {e}"),
                }
            }
            i += 1;
        }
        stop.store(true, Ordering::Relaxed);
        let left = state.gem.read().await.slab_extents(src_id).len();
        flow.abort();
        fg.abort();
        rd.abort();
        let mut worst = 0.0f64;
        for (what, v) in lat.iter_mut() {
            let n = v.len();
            let (p50, p99, max) = (pct(v, 0.5), pct(v, 0.99), pct(v, 1.0));
            worst = worst.max(p99);
            eprintln!("{what:>6}: n={n} p50={p50:.3}s p99={p99:.3}s max={max:.3}s");
        }
        eprintln!("flow-over: {left} extent(s) still on the appliance after {:.0}s", began.elapsed().as_secs_f64());
        eprint!("{}", crate::drive::flushgate::summary(Duration::from_secs(600)));
        assert!(worst < 1.0, "API p99 {worst:.3}s during the flow-over (#269): over 1 s");
    }
}

#[cfg(test)]
mod flow_boot_grace_tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    /// A node whose boot has gone quiet: the flow-over starts once its
    /// volume I/O has been still for the quiet window (#278).
    #[tokio::test]
    async fn a_quiet_node_gets_its_flow_over_after_the_quiet_window() {
        let _serial = crate::testlock::flow().await; // #585: process-wide flow-over state
        let busy = tokio::spawn(async {
            for _ in 0..10 {
                crate::volume::thin::FOREGROUND_IO.fetch_add(1, Relaxed);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let (waited, quiet) = wait_for_boot_quiet(Duration::from_secs(20), Duration::from_millis(400)).await;
        busy.await.unwrap();
        assert!(quiet, "the node went quiet");
        // Booting for ~0.5 s, then 0.4 s still.
        assert!(waited >= Duration::from_millis(850) && waited < Duration::from_secs(5), "{waited:?}");
    }

    /// A node that never goes quiet still gets its flow-over at the bound.
    #[tokio::test]
    async fn a_busy_node_gets_its_flow_over_at_the_bound() {
        let _serial = crate::testlock::flow().await; // #585: process-wide flow-over state
        let busy = tokio::spawn(async {
            loop {
                crate::volume::thin::FOREGROUND_IO.fetch_add(1, Relaxed);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let (waited, quiet) = wait_for_boot_quiet(Duration::from_secs(2), Duration::from_millis(400)).await;
        busy.abort();
        assert!(!quiet);
        assert!(waited >= Duration::from_secs(2) && waited < Duration::from_secs(4), "{waited:?}");
    }

    /// #448: an install boot's flow-over waits 20 s for the boot, a resumed
    /// one 90 s (#278); each its own variable.
    #[test]
    fn an_install_boot_waits_less_than_a_resumed_flow_over() {
        let _serial = crate::testlock::flow_blocking(); // #585: process-wide state, one test at a time
        // Neither variable set in this test's process (nextest: one process
        // a test).
        if std::env::var_os("STORMBLOCK_FLOW_INSTALL_GRACE_SECS").is_some()
            || std::env::var_os("STORMBLOCK_FLOW_BOOT_GRACE_SECS").is_some()
        {
            return;
        }
        assert_eq!(flow_boot_grace_for(true), Duration::from_secs(20));
        assert_eq!(flow_boot_grace_for(false), Duration::from_secs(90));
    }

    #[tokio::test]
    async fn no_grace_is_no_wait() {
        let (waited, quiet) = wait_for_boot_quiet(Duration::ZERO, Duration::from_secs(10)).await;
        assert_eq!((waited, quiet), (Duration::ZERO, false));
    }
}

#[cfg(test)]
mod relay_tests {
    use std::collections::HashSet;

    /// #244: the shortcut that leaves a disk as it is ("already holds all")
    /// answers by id, which a broken root keeps; the fallback bypasses it.
    #[test]
    fn a_disk_holding_every_id_is_up_to_date_unless_relaid() {
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        let want: HashSet<_> = [a, b].into();
        let have: HashSet<_> = [a, b, uuid::Uuid::new_v4()].into();
        assert!(super::holds_everything(&want, &have));
        assert!(!super::holds_everything(&want, &[a].into()));
        assert!(!super::holds_everything(&HashSet::new(), &have), "nothing wanted is not up to date");
        // The caller's gate: relay set, the shortcut is not asked at all.
        std::env::set_var("STORMBLOCK_RELAY_SYSTEM_HALF", "1");
        let relay = std::env::var("STORMBLOCK_RELAY_SYSTEM_HALF").is_ok_and(|v| v.trim() == "1");
        std::env::remove_var("STORMBLOCK_RELAY_SYSTEM_HALF");
        assert!(relay);
        assert!(Some(have).filter(|_| !relay).is_none());
    }
}

/// #133: an installed node's system disk is listed by `/api/v1/drives`,
/// marked `system`, and nothing in the drive API changes it.
#[cfg(test)]
mod system_disk_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;

    #[tokio::test]
    async fn the_system_disk_is_a_listed_drive_that_the_drive_api_does_not_change() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("sda.img").display().to_string();
        {
            let dev = Arc::new(FileDevice::open_with_capacity(&disk, 1 << 30).await.unwrap()) as Arc<dyn BlockDevice>;
            let layout = crate::image::local::LocalLayout::for_drive(dev.capacity_bytes());
            let laid = crate::image::local::lay_node_slabs(dev, &layout).await.unwrap();
            // An installed disk carries its record: a volume, persisted.
            let ids = [laid.system.slab_id(), laid.data.slab_id()];
            let mut mgr = VolumeManager::new(laid.system.slot_size());
            mgr.add_slab(laid.system).await;
            mgr.add_slab(laid.data).await;
            mgr.keep_metadata_in_first(&ids);
            mgr.create_volume_any("root", 16 * 1024 * 1024).await.unwrap();
            mgr.persist().await;
        }
        // As adopt-ublk opens it: the slabs from the disk, the disk kept.
        let (vm, _, disks) = super::open_slabs_with_disks(std::slice::from_ref(&disk), None, false).await.unwrap();
        let slabs = vm.registry().read().await.iter().count();
        assert!(slabs >= 2, "both halves opened");
        let node_dir = dir.path().join("node");
        std::fs::create_dir_all(&node_dir).unwrap();
        let mut config = StormBlockConfig::default();
        config.management.data_dir = Some(node_dir.display().to_string());
        let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
        let state = Arc::new(AppState::new(config, vm, reg, gem));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = listener.local_addr().unwrap();
        let router = mgmt::api::router(state.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let c = reqwest::Client::new();
        let base = format!("http://{api}/api/v1/drives");

        // Before: the disk that holds the node's root was no drive at all.
        let list: serde_json::Value = c.get(&base).send().await.unwrap().json().await.unwrap();
        assert_eq!(list["count"], 0, "{list}");

        super::set_boot_disks(&state, disks).await;
        let list: serde_json::Value = c.get(&base).send().await.unwrap().json().await.unwrap();
        assert_eq!(list["count"], 1, "{list}");
        let d = &list["items"][0];
        assert_eq!(d["path"], disk.as_str(), "{d}");
        assert_eq!(d["system"], true, "{d}");
        let id = d["uuid"].as_str().unwrap().to_string();
        let one: serde_json::Value = c.get(format!("{base}/{id}")).send().await.unwrap().json().await.unwrap();
        assert_eq!(one["system"], true, "{one}");
        let on: serde_json::Value = c.get(format!("{base}/{id}/slabs")).send().await.unwrap().json().await.unwrap();
        assert_eq!(on["count"].as_u64().unwrap() as usize, slabs, "its slabs are named under it: {on}");

        // Nothing in the drive API changes it.
        let r = c.delete(format!("{base}/{id}")).send().await.unwrap();
        assert_eq!(r.status(), 409, "close");
        let r = c.post(format!("{base}/{id}/drain")).send().await.unwrap();
        assert_eq!(r.status(), 409, "drain");
        let r = c.post(format!("{base}/{id}/adopt")).send().await.unwrap();
        assert_eq!(r.status(), 409, "adopt");
        let r = c.post(format!("{base}/{id}/health")).json(&serde_json::json!({"state": "failing"})).send().await.unwrap();
        assert_eq!(r.status(), 409, "a failing report");
        let r = c.put(format!("{base}/{id}/labels")).json(&serde_json::json!({"labels": {"shelf": "x"}})).send().await.unwrap();
        assert_eq!(r.status(), 409, "labels");
        let r = c.post(format!("{base}/{id}/emulate")).json(&serde_json::json!({"failed": true})).send().await.unwrap();
        assert_eq!(r.status(), 409, "emulate");
        let r = c.post(&base).json(&serde_json::json!({"path": disk})).send().await.unwrap();
        assert_eq!(r.status(), 409, "a second open of it");
        let msg = r.text().await.unwrap();
        assert!(msg.contains("system disk"), "{msg}");
        {
            let reg = state.slab_registry.read().await;
            assert!(reg.iter().all(|(sid, _)| !reg.is_quarantined(sid)), "nothing quarantined");
        }

        // The kube surface says the same.
        let k: serde_json::Value = c
            .get(format!("http://{api}/apis/storage.storm.io/v1/drives"))
            .send().await.unwrap().json().await.unwrap();
        let items = k["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{k}");
        assert_eq!(items[0]["status"]["system"], true, "{k}");
        let r = c
            .patch(format!("http://{api}/apis/storage.storm.io/v1/drives/{id}"))
            .json(&serde_json::json!({"spec": {"drain": true}}))
            .send().await.unwrap();
        assert_eq!(r.status(), 409, "a drain through the kube surface");
    }
}

/// #220: the first boot off a laid disk reports `booted` and rewrites the
/// report `reported`; a refusal is kept as `refused` with why; nothing laid,
/// nothing sent.
#[cfg(test)]
mod first_local_boot_tests {
    use crate::drive::handover::{InstallReport, InstallTicket};

    async fn appliance(status: u16) -> (String, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        use axum::{routing::post, Json, Router};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let app = Router::new().route(
            "/api/v1/synonyms/boothost/server1/installed",
            post(move |Json(v): Json<serde_json::Value>| {
                let s2 = s2.clone();
                async move {
                    s2.lock().unwrap().push(v);
                    (axum::http::StatusCode::from_u16(status).unwrap(), "{}")
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    fn laid(base: &str) -> InstallReport {
        InstallReport {
            ticket: InstallTicket { boothost: base.into(), host: "server1".into(), volume: "0b7c7a1e-0000-4000-8000-000000000001".into() },
            state: "laid".into(),
            laid_at: 1,
            reported_at: None,
            reason: None,
        }
    }

    #[tokio::test]
    async fn the_first_boot_off_a_laid_disk_reports_booted_once() {
        let dir = tempfile::tempdir().unwrap();
        let (base, seen) = appliance(200).await;
        // Nothing laid: nothing sent.
        assert_eq!(super::report_first_local_boot(dir.path()).await, None);
        laid(&base).write(dir.path()).unwrap();
        assert_eq!(super::report_first_local_boot(dir.path()).await, Some(super::ReportOutcome::Done));
        let sent = seen.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!((sent[0]["stage"].as_str(), sent[0]["volume"].as_str()), (Some("booted"), Some("0b7c7a1e-0000-4000-8000-000000000001")));
        let r = InstallReport::read(dir.path()).unwrap();
        assert_eq!(r.state, "reported");
        assert!(r.reported_at.is_some());
        // The next boot: already reported, nothing sent.
        assert_eq!(super::report_first_local_boot(dir.path()).await, None);
        assert_eq!(seen.lock().unwrap().len(), 1);
        // Written through a dot-file the state capture skips: nothing else left.
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into()).collect();
        assert_eq!(names, vec![crate::drive::handover::INSTALL_REPORT_FILE.to_string()]);
    }

    #[tokio::test]
    async fn a_refused_report_is_kept_with_why_and_not_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let (base, seen) = appliance(409).await;
        laid(&base).write(dir.path()).unwrap();
        assert!(matches!(super::report_first_local_boot(dir.path()).await, Some(super::ReportOutcome::Refused(_))));
        let r = InstallReport::read(dir.path()).unwrap();
        assert_eq!(r.state, "refused");
        assert!(r.reason.unwrap().contains("409"));
        assert_eq!(super::report_first_local_boot(dir.path()).await, None);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }
}

/// #165: `[[arrays]]` and `[[volumes]]` act at the daemon's start: created
/// once, found again by name, never formatted over a drive that holds data.
#[cfg(test)]
mod config_arrays_tests {
    use super::*;
    use crate::drive::filedev::FileDevice;
    use crate::mgmt::config::{ArrayConfig, VolumeConfig};
    use crate::mgmt::DriveInfo;

    /// A daemon's start over `paths`: drives opened, sets assembled, slabs
    /// adopted, then the config's arrays and volumes.
    async fn start(dir: &std::path::Path, paths: &[String], config: &StormBlockConfig) -> (Arc<AppState>, Option<Arc<dyn BlockDevice>>) {
        let mut config = config.clone();
        config.management.data_dir = Some(dir.join("data").display().to_string());
        let vm = VolumeManager::new(crate::drive::slab::DEFAULT_SLOT_SIZE);
        let (reg, gem) = (vm.registry().clone(), vm.gem().clone());
        let state = Arc::new(AppState::new(config.clone(), vm, reg, gem));
        let mut drives: Vec<Arc<dyn BlockDevice>> = Vec::new();
        for p in paths {
            let dev = Arc::new(FileDevice::open_with_capacity(p, 256 << 20).await.unwrap()) as Arc<dyn BlockDevice>;
            state.drives.write().await.push(DriveInfo { device: dev.clone(), path: p.clone(), labels: Default::default(), dhchap: false });
            drives.push(dev);
        }
        let (report, claimed) = crate::mgmt::raid_sets::assemble_and_adopt(&state, &drives).await;
        let assembled = report.arrays.iter().any(|a| !a.already);
        drives.retain(|d| !claimed.iter().any(|c| std::ptr::addr_eq(Arc::as_ptr(c), Arc::as_ptr(d))));
        let mut holding = Vec::new();
        let mut found = Vec::new();
        for d in &drives {
            let on = crate::drive::discover::slabs_in_partitions(d).await;
            if !on.is_empty() {
                holding.push(d.clone());
            }
            found.extend(on);
        }
        if !found.is_empty() {
            state.volume_manager.lock().await.adopt_slabs(found).await.unwrap();
        }
        let export = super::startup_arrays_and_volumes(&state, &config, &drives, &holding, assembled).await.unwrap();
        (state, export)
    }

    fn config(drives: &[String]) -> StormBlockConfig {
        StormBlockConfig {
            arrays: vec![ArrayConfig { name: "data".into(), level: crate::raid::RaidLevel::Raid1, drives: drives.to_vec(), stripe_kb: 64 }],
            volumes: vec![
                VolumeConfig { name: "vol0".into(), size: "64M".into(), array: "data".into(), redundancy: None },
                VolumeConfig { name: "lost".into(), size: "64M".into(), array: "nowhere".into(), redundancy: None },
            ],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_configs_arrays_and_volumes_are_made_once_and_found_again() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<String> = (0..2).map(|i| dir.path().join(format!("d{i}.img")).display().to_string()).collect();
        let cfg = config(&paths);

        let (state, export) = start(dir.path(), &paths, &cfg).await;
        let names: Vec<String> = state.arrays.read().await.values().map(|i| i.array.name()).collect();
        assert_eq!(names, vec!["data".to_string()], "the array is made, under its name");
        let vols = state.volume_manager.lock().await.list_volumes().await;
        assert_eq!(vols.iter().map(|v| v.1.as_str()).collect::<Vec<_>>(), vec!["vol0"], "vol0 made; 'lost' names no array");
        let export = export.expect("the volume is what is exported");
        assert_eq!(export.capacity_bytes(), 64 << 20);
        export.write(0, &[0x5A; 4096]).await.unwrap();
        export.flush().await.unwrap();
        state.volume_manager.lock().await.persist().await;
        let first = vols[0].0;
        drop((state, export));

        // A restart: the set is assembled from its drives, found by name, and
        // vol0 is the same volume with the same bytes.
        let (state, export) = start(dir.path(), &paths, &cfg).await;
        assert_eq!(state.arrays.read().await.len(), 1, "not created a second time");
        let vols = state.volume_manager.lock().await.list_volumes().await;
        assert_eq!(vols.len(), 1);
        assert_eq!(vols[0].0, first, "the same volume");
        let mut b = vec![0u8; 4096];
        export.unwrap().read(0, &mut b).await.unwrap();
        assert!(b.iter().all(|x| *x == 0x5A), "its data kept");
    }

    #[tokio::test]
    async fn an_array_is_never_made_over_a_drive_that_holds_a_slab() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<String> = (0..2).map(|i| dir.path().join(format!("d{i}.img")).display().to_string()).collect();
        // The second drive already carries a slab.
        let dev = Arc::new(FileDevice::open_with_capacity(&paths[1], 256 << 20).await.unwrap()) as Arc<dyn BlockDevice>;
        crate::drive::slab::Slab::format_with(
            dev,
            crate::drive::slab::SlabFormat::new(crate::drive::slab::DEFAULT_SLOT_SIZE, crate::placement::topology::StorageTier::Hot)
                .with_auto_metadata(256 << 20),
        )
        .await
        .unwrap();
        let (state, _) = start(dir.path(), &paths, &config(&paths)).await;
        assert!(state.arrays.read().await.is_empty(), "not created");
        let again = Arc::new(FileDevice::open_with_capacity(&paths[1], 256 << 20).await.unwrap()) as Arc<dyn BlockDevice>;
        assert!(!crate::drive::discover::slabs_in_partitions(&again).await.is_empty(), "the slab is still there");
    }

    #[test]
    fn a_file_that_sets_what_nothing_builds_is_told_so() {
        let keys = crate::mgmt::config::retired_keys(
            "[boot]\ntemplates_dir = \"/x\"\n[cluster]\nenabled = true\nreplication_mode = \"sync\"\nreplication_factor = 3\n",
        );
        assert_eq!(keys.len(), 3, "{keys:?}");
        assert!(crate::mgmt::config::retired_keys("[cluster]\nenabled = true\n[reactor]\ncores = 2\n").is_empty());
        let c: StormBlockConfig = toml::from_str("[boot]\nserver_addr = \"x\"\n[reactor]\ncores = 3\npin_cores = false\n").unwrap();
        assert_eq!((c.reactor.cores, c.reactor.pin_cores), (3, false), "a file with [boot] still loads; [reactor] is read");
    }
}

#[cfg(test)]
mod boot_claim_wait_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// An appliance whose claim takes 12 s (#424: pvetest1 waited behind
    /// another machine's on 12.21): one request, answered, no second claim
    /// sent behind the first. The initramfs cut an attempt at 10 s.
    #[tokio::test]
    async fn a_claim_that_takes_longer_than_ten_seconds_is_waited_for_not_sent_again() {
        let asked = Arc::new(AtomicUsize::new(0));
        let a = asked.clone();
        let app = axum::Router::new().route(
            "/api/v1/synonyms/boothost/{tag}/claim",
            axum::routing::post(move || {
                let a = a.clone();
                async move {
                    a.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_secs(12)).await;
                    axum::Json(serde_json::json!({
                        "volume": {"name": "boothost-slow"},
                        "attach": {"uri": "nvme-tcp://192.0.2.1:4420/nqn.test?nsid=1"}
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let t = std::time::Instant::now();
        let uri = super::claim_boot_uri(&addr.to_string(), "slow", "boothost", 120, None).await.unwrap();
        // With the host NQN this machine connects as (#443).
        assert_eq!(uri, "nvme-tcp://192.0.2.1:4420/nqn.test?nsid=1&hostnqn=nqn.2026-09.lo.storm:host-slow");
        assert!(t.elapsed() >= std::time::Duration::from_secs(12));
        assert_eq!(asked.load(Ordering::SeqCst), 1, "a second claim was sent behind the first");
        server.abort();
    }

    /// #474: the initramfs's `boot-claim` against a laptop's
    /// `stormboot-serve` as against forge. The claim answers the URI with
    /// this machine's host NQN in it, and the engine's initiator opens it
    /// as `boot-local` does: the image's bytes, and a write that stays in
    /// the node's own overlay.
    #[tokio::test]
    async fn a_node_claims_and_opens_its_image_from_stormboot_serve() {
        use stormblock_nvmeof::boothost::{Boothost, Intent, Policy};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.img");
        let bytes: Vec<u8> = (0..(1usize << 20) + 2048).map(|i| (i * 13 % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let image = Arc::new(stormblock_nvmeof::image::Image::open(&path, 4096).unwrap());
        let target = stormblock_nvmeof::server::BootTarget::new(image, dir.path().join("o"), "nqn.2026-10.lo.storm:t", 1 << 20);
        let nvme = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nvme_port = nvme.local_addr().unwrap().port();
        tokio::spawn(target.clone().run(nvme));
        let boot = Boothost::new(
            target,
            Policy { hosts: vec![("server8".into(), None)], any_host: false, intent: Intent::Install, nvme_port, advertise: None },
        );
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = http.local_addr().unwrap();
        let app = boot.router().into_make_service_with_connect_info::<std::net::SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(http, app).await.unwrap() });

        let uri = super::claim_boot_uri(&addr.to_string(), "server8", "boothost", 10, None).await.unwrap();
        assert!(uri.starts_with(&format!("nvme-tcp://127.0.0.1:{nvme_port}/nqn.2026-10.lo.storm:t:host:server8?nsid=1")), "{uri}");
        assert!(uri.ends_with("&hostnqn=nqn.2026-09.lo.storm:host-server8"), "{uri}");
        let dev = crate::drive::open_path(&uri, false).await.unwrap();
        assert_eq!(dev.capacity_bytes(), (bytes.len() as u64).div_ceil(4096) * 4096);
        let mut got = vec![0u8; bytes.len()];
        dev.read(0, &mut got).await.unwrap();
        assert_eq!(got, bytes, "the node reads the image");
        dev.write(8192, &[0xAB; 4096]).await.unwrap();
        dev.flush().await.unwrap();
        let mut back = vec![0u8; 4096];
        dev.read(8192, &mut back).await.unwrap();
        assert_eq!(back, vec![0xAB; 4096]);
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "the image file is never written");
        // A name the laptop does not serve: no image, said as forge says it.
        let err = super::claim_boot_uri(&addr.to_string(), "server9", "boothost", 1, None).await.unwrap_err();
        assert!(err.to_string().contains("no image is assigned"), "{err}");
        server.abort();
    }
}

#[cfg(test)]
mod leg_link_tests {
    use crate::drive::slab::SlabId;
    use std::collections::HashSet;

    /// #768 (pvetest3 14.12): a leg whose slabs this boot's records do not
    /// name, and whose records name none of this boot's slabs, is another
    /// layout's and is not taken; a leg linked either way is.
    #[test]
    fn a_leg_is_taken_only_when_linked_to_the_boots_records() {
        let sda_system = SlabId::new();
        let sda_data = SlabId::new();
        let own_ids: HashSet<SlabId> = [sda_system, sda_data].into();
        let vda_now = SlabId::new();
        // This install's records: extents mirrored on sda's system slab and vda's leg.
        let own_named: HashSet<SlabId> = [sda_system, sda_data, vda_now].into();
        let vda_named: HashSet<SlabId> = [sda_system, vda_now].into();
        assert!(super::leg_belongs(&own_ids, &own_named, &[vda_now], &vda_named), "this install's leg");
        // Linked one way only: still this node's.
        assert!(super::leg_belongs(&own_ids, &HashSet::from([sda_system]), &[vda_now], &vda_named));
        assert!(super::leg_belongs(&own_ids, &own_named, &[vda_now], &HashSet::new()));

        // The old layout: its legs name the old sda slab and the old set's.
        let old_sda = SlabId::new();
        let old_set = SlabId::new();
        let vdb_old = SlabId::new();
        let vdb_named: HashSet<SlabId> = [old_sda, old_set, vdb_old].into();
        let own_now: HashSet<SlabId> = [sda_system, sda_data].into();
        assert!(!super::leg_belongs(&own_ids, &own_now, &[vdb_old], &vdb_named), "another layout's leg");
        assert!(!super::leg_belongs(&own_ids, &own_now, &[vdb_old], &HashSet::new()), "no records, not named");
    }

    /// #768, end to end on files: a leg this node mirrors onto (records
    /// naming the boot slab) is taken, and one another layout left (records
    /// naming only its own slabs) is refused, by `system_legs_checked`.
    #[tokio::test]
    async fn another_layouts_leg_is_left_out_at_boot() {
        use crate::drive::slab::Slab;
        use crate::placement::StorageTier;
        use crate::volume::redundancy::RedundancyPolicy;
        use crate::volume::thin::ResyncOptions;
        use crate::volume::VolumeManager;
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let slot = 64 * 1024;
        let p = |n: &str| dir.path().join(n).display().to_string();
        let (boot, leg, old) = (p("sda.raw"), p("vda.raw"), p("vdb.raw"));
        async fn slab_file(path: &str, slot: u64) -> Slab {
            let dev: Arc<dyn crate::drive::BlockDevice> =
                Arc::new(crate::drive::filedev::FileDevice::open_with_capacity(path, 32 * 1024 * 1024).await.unwrap());
            // A records region of its own, as a laid leg has.
            let fmt = crate::drive::slab::SlabFormat::new(slot, StorageTier::Hot).with_auto_metadata(dev.capacity_bytes());
            Slab::format_with(dev, fmt).await.unwrap()
        }

        // This node: a volume on the boot slab, mirrored onto the leg.
        {
            let mut mgr = VolumeManager::new(slot);
            let (a, b) = (slab_file(&boot, slot).await, slab_file(&leg, slot).await);
            let ids = [a.slab_id(), b.slab_id()];
            mgr.add_slab(a).await;
            mgr.add_slab(b).await;
            mgr.keep_metadata_in_first(&ids);
            let v = mgr.create_volume_with("stormd-logs", 4 * slot, crate::volume::CreateOptions::default()).await.unwrap();
            let vol = mgr.get_volume(&v).unwrap();
            vol.write(0, &vec![7u8; 4 * slot as usize]).await.unwrap();
            vol.flush().await.unwrap();
            let h = mgr.get_volume_handle(&v).unwrap();
            h.set_redundancy(RedundancyPolicy::mirror(2)).unwrap();
            let r = h.resync_with(&ResyncOptions::default()).await;
            assert!(r.errors.is_empty() && r.unrecoverable == 0, "{r:?}");
            mgr.persist().await;
        }
        // Another layout's leg: its own volume of the same name, its own slab.
        {
            let mut other = VolumeManager::new(slot);
            let c = slab_file(&old, slot).await;
            let id = c.slab_id();
            other.add_slab(c).await;
            other.keep_metadata_in_first(&[id]);
            let o = other.create_volume_with("stormd-logs", 4 * slot, crate::volume::CreateOptions::default()).await.unwrap();
            let vol = other.get_volume(&o).unwrap();
            vol.write(0, &vec![9u8; 4 * slot as usize]).await.unwrap();
            vol.flush().await.unwrap();
            other.persist().await;
        }

        let legs = vec![leg.clone(), old.clone()];
        let own = [boot.as_str()];
        let got = super::system_legs_checked(&legs, &own, Some(&own)).await;
        let taken: Vec<&str> = got.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(taken, vec![leg.as_str()], "this node's leg taken, the old layout's left out");
        // No local slab to judge by (an install, whose legs #700 lays again): as before.
        let got = super::system_legs_checked(&legs, &own, None).await;
        assert_eq!(got.len(), 2);
    }
}
