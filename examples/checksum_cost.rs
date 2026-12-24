//! What the checksums under a slab cost (#869): the same I/O on one slab
//! without them and with them.
//!
//! `cargo run --release --example checksum_cost -- <file or block device> [MiB]`
//!
//! **Everything on the device is lost.** A block device needs `--destroy`
//! as the last word; a file is made, and removed at the end.

use std::sync::Arc;
use std::time::{Duration, Instant};

use stormblock::drive::slab::Slab;
use stormblock::drive::BlockDevice;
use stormblock::placement::topology::StorageTier;

const SLOT: u64 = 1 << 20;
const RUN: Duration = Duration::from_secs(5);

/// `depth` tasks at once for [`RUN`]: MiB/s and I/Os a second.
async fn run(dev: &Arc<dyn BlockDevice>, base: u64, span: u64, len: u64, depth: u64, write: bool, random: bool) -> (f64, f64) {
    let began = Instant::now();
    let mut tasks = Vec::new();
    for t in 0..depth {
        let dev = dev.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![t as u8 + 1; len as usize];
            let mut at = t * (span / depth) / len;
            let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(t + 1);
            let mut n = 0u64;
            while began.elapsed() < RUN {
                if random {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    at = x;
                } else {
                    at += 1;
                }
                let off = base + at % (span / len) * len;
                if write {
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
    if write {
        dev.flush().await.expect("flush");
    }
    let s = began.elapsed().as_secs_f64();
    ((n * len) as f64 / s / (1 << 20) as f64, n as f64 / s)
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        eprintln!("usage: checksum_cost <file or block device> [MiB] [--destroy]");
        std::process::exit(2);
    };
    let mib: u64 = args.get(1).and_then(|m| m.parse().ok()).unwrap_or(4096);
    let is_dev = path.starts_with("/dev/");
    if is_dev && args.last().map(String::as_str) != Some("--destroy") {
        eprintln!("{path}: everything on it would be lost; say --destroy");
        std::process::exit(2);
    }
    if !is_dev {
        let f = std::fs::File::create_new(path).expect("a new file");
        f.set_len((mib + 64) << 20).expect("its size");
    }
    println!("{:<22} {:>14} {:>14} {:>8}", "", "without", "with", "cost");
    let mut without = Vec::new();
    for sums in [false, true] {
        let drive = stormblock::drive::open_one_drive(path).await.expect("open");
        let mut slab = Slab::format(Arc::from(drive), SLOT, StorageTier::Hot).await.expect("format");
        if sums {
            slab.make_sums().await.expect("checksums");
        }
        // Past the checksums' own slots.
        let skip = slab.sums().map(|s| s.layout().slots()).unwrap_or(0);
        let base = slab.data_offset() + skip * SLOT;
        let span = (slab.total_slots() - skip).min(mib) / 64 * 64 * SLOT;
        let dev = slab.device().clone();
        // Every block written once, so every read has a checksum to match.
        let mut at = 0;
        while at < span {
            dev.write(base + at, &vec![7u8; SLOT as usize]).await.expect("fill");
            at += SLOT;
        }
        dev.flush().await.expect("flush");
        let rows = [
            ("write 1 MiB x8", SLOT, 8, true, false),
            ("read 1 MiB x8", SLOT, 8, false, false),
            ("random write 4 KiB x32", 4096, 32, true, true),
            ("random read 4 KiB x32", 4096, 32, false, true),
            ("random write 4 KiB x1", 4096, 1, true, true),
            ("random read 4 KiB x1", 4096, 1, false, true),
        ];
        for (i, (name, len, depth, write, random)) in rows.into_iter().enumerate() {
            let (mbs, iops) = run(&dev, base, span, len, depth, write, random).await;
            let (v, unit) = if len == SLOT { (mbs, "MiB/s") } else { (iops, "IOPS") };
            if !sums {
                without.push(v);
            } else {
                println!("{name:<22} {:>8.0} {unit:<5} {v:>8.0} {unit:<5} {:>6.1}%", without[i], 100.0 * (1.0 - v / without[i]));
            }
        }
    }
    if !is_dev {
        let _ = std::fs::remove_file(path);
    }
}
