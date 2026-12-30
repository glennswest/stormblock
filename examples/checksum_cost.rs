//! What the checksums under a slab cost (#869): the same I/O on one drive,
//! past them and through them.
//!
//! `cargo run --release --example checksum_cost -- <file or block device> [MiB a side] [rounds] [--destroy]`
//!
//! **Everything on the device is lost.** A block device needs `--destroy`
//! as the last word; a file is made, and removed at the end, and goes
//! through the page cache: its figures say nothing about a drive.
//!
//! One slab with checksums. Every other 64 MiB of it is written and read
//! past them (the drive as the engine opens it), the rest through them, so
//! neither side has the better part of the drive. The two take turns, and
//! which goes first changes every round, so what one leaves behind falls on
//! both. The cost is the median of the rounds' own costs, each against the
//! run beside it. Writing the checksums back counts as part of the writes.
//! `STORMBLOCK_SUMS_CACHE_MB=1` shows reads whose checksums are not in memory.

use std::sync::Arc;
use std::time::{Duration, Instant};

use stormblock::drive::slab::Slab;
use stormblock::drive::BlockDevice;
use stormblock::placement::topology::StorageTier;

const SLOT: u64 = 1 << 20;
const STRIPE: u64 = 64 << 20;
/// How long one run takes: `STORMBLOCK_COST_SECS`, else 3 s. A spinning drive
/// does too little in 3 s for the checksums' write-back to be a share of it.
fn run_for() -> Duration {
    let secs = std::env::var("STORMBLOCK_COST_SECS").ok().and_then(|v| v.parse().ok()).filter(|n| *n > 0);
    Duration::from_secs(secs.unwrap_or(3))
}

/// The side's own bytes, spread over every other [`STRIPE`] of the slab.
#[derive(Clone, Copy)]
struct Area {
    base: u64,
    side: u64,
    span: u64,
}

impl Area {
    fn at(&self, off: u64) -> u64 {
        self.base + (off / STRIPE * 2 + self.side) * STRIPE + off % STRIPE
    }
}

#[derive(Clone, Copy)]
struct Load {
    name: &'static str,
    len: u64,
    depth: u64,
    write: bool,
    random: bool,
}

/// CPU this process has used, in seconds.
fn cpu() -> f64 {
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    let s = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    s(u.ru_utime) + s(u.ru_stime)
}

/// `l.depth` tasks at once for [`run_for`]: I/Os a second, and CPU microseconds
/// an I/O. A write's run ends when it is flushed, checksums included.
async fn run(slab: &Slab, dev: &Arc<dyn BlockDevice>, a: Area, l: Load, seed: u64) -> (f64, f64) {
    let long = run_for();
    let (began, used) = (Instant::now(), cpu());
    let mut tasks = Vec::new();
    for t in 0..l.depth {
        let dev = dev.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![(seed + t) as u8 | 1; l.len as usize];
            let mut at = t * (a.span / l.depth) / l.len;
            let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed * 64 + t + 1);
            let mut n = 0u64;
            while began.elapsed() < long {
                if l.random {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    at = x;
                } else {
                    at += 1;
                }
                let off = a.at(at % (a.span / l.len) * l.len);
                if l.write {
                    dev.write(off, &buf).await.expect("write");
                } else {
                    dev.read(off, &mut buf).await.expect("read");
                }
                n += 1;
            }
            n
        }));
    }
    let mut n = 0;
    for t in tasks {
        n += t.await.expect("task");
    }
    if l.write {
        dev.flush().await.expect("flush");
        if a.side == 1 {
            slab.sums().expect("checksums").tidy(Duration::ZERO).await.expect("checksums written");
        }
    }
    (n as f64 / began.elapsed().as_secs_f64(), (cpu() - used) * 1e6 / n as f64)
}

fn median(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    (v[(v.len() - 1) / 2] + v[v.len() / 2]) / 2.0
}

#[tokio::main]
async fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let destroy = args.last().map(String::as_str) == Some("--destroy");
    if destroy {
        args.pop();
    }
    let num = |i: usize, default: u64| match args.get(i) {
        None => default,
        Some(v) => v.parse().ok().filter(|n| *n > 0).unwrap_or_else(|| {
            eprintln!("{v}: not a number");
            std::process::exit(2);
        }),
    };
    let Some(path) = args.first() else {
        eprintln!("usage: checksum_cost <file or block device> [MiB a side] [rounds] [--destroy]");
        std::process::exit(2);
    };
    let (mib, rounds) = (num(1, 4096), num(2, 7));
    let is_dev = path.starts_with("/dev/");
    if is_dev && !destroy {
        eprintln!("{path}: everything on it would be lost; say --destroy");
        std::process::exit(2);
    }
    if !is_dev {
        let f = std::fs::File::create_new(path).expect("a new file");
        f.set_len((mib * 2 + 256) << 20).expect("its size");
        println!("{path} is a file: through the page cache, not a drive's figures");
    }
    let drive: Arc<dyn BlockDevice> = Arc::from(stormblock::drive::open_one_drive(path).await.expect("open"));
    let mut slab = Slab::format(drive.clone(), SLOT, StorageTier::Hot).await.expect("format");
    slab.make_sums().await.expect("checksums");
    // Past the checksums' own slots.
    let skip = slab.sums().expect("checksums").layout().slots();
    let base = slab.data_offset() + skip * SLOT;
    let span = ((slab.total_slots() - skip) * SLOT / (2 * STRIPE)).min(mib * SLOT / STRIPE) * STRIPE;
    if span == 0 {
        eprintln!("{path}: too small, or fewer than 64 MiB a side asked for");
        std::process::exit(2);
    }
    let sides = [drive, slab.device().clone()];
    let area = |side: usize| Area { base, side: side as u64, span };
    // Every block written once, so every read has a checksum to match.
    for (side, dev) in sides.iter().enumerate() {
        let mut at = 0;
        while at < span {
            dev.write(area(side).at(at), &vec![7u8; SLOT as usize]).await.expect("fill");
            at += SLOT;
        }
        dev.flush().await.expect("flush");
    }
    slab.sums().expect("checksums").tidy(Duration::ZERO).await.expect("checksums written");

    let load = |name, len, depth, write, random| Load { name, len, depth, write, random };
    let loads = [
        load("write 1 MiB x8", SLOT, 8, true, false),
        load("read 1 MiB x8", SLOT, 8, false, false),
        load("random write 4 KiB x32", 4096, 32, true, true),
        load("random read 4 KiB x32", 4096, 32, false, true),
        load("random write 4 KiB x1", 4096, 1, true, true),
        load("random read 4 KiB x1", 4096, 1, false, true),
    ];
    println!("{} MiB a side, {rounds} rounds of {} s a run; medians", span >> 20, run_for().as_secs());
    println!(
        "{:<24}{:>10}{:>10} {:<7}{:>8}  {:<17}{:>10}{:>10}",
        "", "without", "with", "", "cost", "(its rounds)", "CPU us", "with"
    );
    // [load][side] = (rates, CPU an I/O)
    let mut seen = vec![[(Vec::new(), Vec::new()), (Vec::new(), Vec::new())]; loads.len()];
    for round in 0..rounds {
        for (i, l) in loads.iter().enumerate() {
            let first = ((round + i as u64) % 2) as usize;
            for side in [first, 1 - first] {
                let (rate, us) = run(&slab, &sides[side], area(side), *l, round).await;
                seen[i][side].0.push(rate);
                seen[i][side].1.push(us);
            }
        }
    }
    for (l, [without, with]) in loads.iter().zip(&seen) {
        let mut costs: Vec<f64> = without.0.iter().zip(&with.0).map(|(a, b)| 100.0 * (1.0 - b / a)).collect();
        costs.sort_by(f64::total_cmp);
        let (unit, by) = if l.len == SLOT { ("MiB/s", (l.len >> 20) as f64) } else { ("IOPS", 1.0) };
        println!(
            "{:<24}{:>10.0}{:>10.0} {unit:<7}{:>7.1}%  {:<17}{:>10.1}{:>10.1}",
            l.name,
            median(&without.0) * by,
            median(&with.0) * by,
            median(&costs),
            format!("({:.0} to {:.0})", costs[0], costs[costs.len() - 1]),
            median(&without.1),
            median(&with.1),
        );
    }
    let bad = slab.sums().expect("checksums").stats().mismatches;
    println!("checksums that did not match: {bad}");
    if !is_dev {
        let _ = std::fs::remove_file(path);
    }
    if bad != 0 {
        std::process::exit(1);
    }
}
