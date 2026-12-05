//! The install path's log over the network (#477).
//!
//! A BMC's serial-over-LAN that dies mid-install (server8, #476) took the
//! installer's output with it: stormpump and stormd put their lines on the
//! stormcast group, but nothing in the initramfs did. `stormblock logcast`
//! runs from /init's first lines and follows what the initramfs prints:
//! /init's own lines (`init.log`, written by the console fan-out) and the
//! engine's (`engine.log`, every line, not the console's collapsed view).
//!
//! - **When**: every line is kept from the start. Nothing is sent until a
//!   destination is reachable (a route to it) and the node has a name, or
//!   [`NAME_WAIT`] passed with an address and none; then the backlog goes
//!   first, in order, each line with the time it was read. At most
//!   [`KEEP_LINES`] lines and [`KEEP_BYTES`] bytes wait; past that the oldest
//!   go, and the destination is told how many.
//! - **Where**: the stormcast group ([`stormcast::DEFAULT_GROUP`]) always,
//!   and a unicast collector when one is named, because multicast does not
//!   leave the subnet: `stormpump.syslog=<host[:port]>` on the kernel command
//!   line (the key stormpump reads), else a top-level `syslog:` in the
//!   install-config the boot media or forge handed down (as stormbootx reads
//!   it, stormbootx#162), else the collector an earlier boot's
//!   install-config named, kept in system-data (#804), else stormbootx's own
//!   (`StormBootSyslog`, #804). Port 514 when bare. `off` sends nothing at all.
//!   Each destination has its own place in the backlog, so a collector named
//!   late (forge's install-config arrives with the claim) still gets the boot
//!   from its first line.
//! - **HOSTNAME** is the kernel's hostname when the line is sent (/init sets
//!   it from DHCP, DNS or `storm-<mac>`, #238); TIMESTAMP the line's own
//!   time, or `-` while the clock reads before 2020 (stormcast's rule).
//!
//! Best effort by construction: nothing here waits on a collector, fails a
//! boot, or writes to the console (its own few lines go to a status file,
//! and over the network).

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Lines kept while nothing can be sent.
pub const KEEP_LINES: usize = 100_000;
/// Bytes kept while nothing can be sent.
pub const KEEP_BYTES: usize = 16 << 20;
/// How long a reachable destination waits for the node's name.
pub const NAME_WAIT: Duration = Duration::from_secs(15);
/// Frames sent before a short pause, so a backlog does not overrun the
/// socket's buffer (the emitter never blocks; a full buffer drops).
const BATCH: usize = 64;
/// The APP-NAME of logcast's own lines.
pub const SELF_TAG: &str = "stormblock-logcast";

/// Where the network log goes, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `off`: nothing goes out, not even to the group.
    Off,
    /// Nothing named: the group alone.
    None,
    /// A collector, `host:port` (port 514 added when bare).
    At(String),
}

/// A target as written: `off`, empty (none), or `host[:port]`.
pub fn parse_target(v: &str) -> Target {
    let v = v.trim();
    if v.is_empty() {
        return Target::None;
    }
    if v.eq_ignore_ascii_case("off") {
        return Target::Off;
    }
    // `host:port`, `[v6]:port` or a bare host; a bare v6 address is many
    // colons and no brackets.
    let has_port = if v.starts_with('[') {
        v.contains("]:")
    } else {
        v.matches(':').count() == 1
    };
    if has_port {
        Target::At(v.to_string())
    } else if v.contains(':') {
        Target::At(format!("[{v}]:514"))
    } else {
        Target::At(format!("{v}:514"))
    }
}

/// `stormpump.syslog=` on a kernel command line.
pub fn cmdline_target(cmdline: &str) -> Option<Target> {
    cmdline.split_whitespace().find_map(|t| t.strip_prefix("stormpump.syslog=")).map(parse_target)
}

/// The value of a top-level `syslog:` key in install-config.yaml, quotes
/// taken off and a trailing comment dropped (stormbootx's `yaml_syslog`).
/// Only a key at column 0: a `syslog:` under a host is not the install's.
pub fn yaml_syslog(text: &str) -> Option<&str> {
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("syslog:") else { continue };
        let mut v = rest.trim();
        if let Some(i) = v.find(" #") {
            v = v[..i].trim_end();
        }
        let quoted = |q: char| v.len() >= 2 && v.starts_with(q) && v.ends_with(q);
        if quoted('"') || quoted('\'') {
            v = &v[1..v.len() - 1];
        }
        return (!v.is_empty()).then_some(v);
    }
    None
}

/// A file followed from its start, a line at a time.
struct Follow {
    path: PathBuf,
    tag: String,
    file: Option<std::fs::File>,
    offset: u64,
    partial: Vec<u8>,
    /// Begin at the file's end as it is at the first open (#685: the node
    /// engine's follower, whose record already holds the initramfs's lines,
    /// sent by the initramfs's own logcast).
    from_end: bool,
}

impl Follow {
    fn new(path: PathBuf, tag: String, from_end: bool) -> Follow {
        Follow { path, tag, file: None, offset: 0, partial: Vec::new(), from_end }
    }

    /// Whatever whole lines were added since the last read. A file that was
    /// truncated (/init empties the engine's log before each start) is read
    /// again from its start. `last`: the partial line at the end counts too.
    fn read(&mut self, last: bool) -> Vec<String> {
        if self.file.is_none() {
            // Opened once: after switch_root the path is gone, the open file
            // is not.
            self.file = std::fs::File::open(&self.path).ok();
            self.offset = 0;
            if std::mem::take(&mut self.from_end) {
                if let Some(m) = self.file.as_ref().and_then(|f| f.metadata().ok()) {
                    self.offset = m.len();
                }
            }
        }
        let mut out = Vec::new();
        let Some(f) = self.file.as_mut() else { return out };
        if let Ok(m) = f.metadata() {
            if m.len() < self.offset {
                self.offset = 0;
                self.partial.clear();
            }
        }
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return out;
        }
        let mut buf = Vec::new();
        if let Ok(n) = f.take(4 << 20).read_to_end(&mut buf) {
            self.offset += n as u64;
        }
        self.partial.extend_from_slice(&buf);
        while let Some(i) = self.partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=i).collect();
            out.push(String::from_utf8_lossy(&line[..line.len() - 1]).trim_end_matches('\r').to_string());
        }
        if last && !self.partial.is_empty() {
            out.push(String::from_utf8_lossy(&std::mem::take(&mut self.partial)).to_string());
        }
        out
    }
}

/// A line waiting to be sent.
#[derive(Debug, Clone)]
struct Line {
    ts: String,
    tag: String,
    msg: String,
}

/// One place lines go.
struct Dest {
    /// What the status says: `group 239.255.42.1:5514`, `stormcentral:5514`.
    label: String,
    /// The name to look up, for a collector given by name.
    name: Option<String>,
    addr: Option<SocketAddr>,
    looked_up: Option<Instant>,
    emitter: Option<(String, stormcast::Emitter)>,
    /// The next line's sequence number.
    next: u64,
    started: bool,
    sent: u64,
    /// The collector as written (`None`: the group).
    collector: Option<String>,
}

impl Dest {
    fn new(spec: &str, label: String) -> Dest {
        let addr = spec.parse::<SocketAddr>().ok();
        let name = addr.is_none().then(|| spec.to_string());
        Dest { label, name, addr, looked_up: None, emitter: None, next: 0, started: false, sent: 0, collector: None }
    }

    fn collector(spec: &str, label: String) -> Dest {
        Dest { collector: Some(spec.to_string()), ..Dest::new(spec, label) }
    }

    /// Look a named collector up, at most every 5 s until it answers.
    fn resolve(&mut self) {
        if self.addr.is_some() {
            return;
        }
        let Some(name) = self.name.as_ref() else { return };
        if self.looked_up.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return;
        }
        self.looked_up = Some(Instant::now());
        self.addr = name.to_socket_addrs().ok().and_then(|it| {
            let all: Vec<SocketAddr> = it.collect();
            all.iter().find(|a| a.is_ipv4()).or(all.first()).copied()
        });
    }
}

/// Whether this machine has a route to `addr` (a UDP connect sends nothing).
pub fn routes(addr: SocketAddr) -> bool {
    let bind: SocketAddr = if addr.is_ipv4() { "0.0.0.0:0".parse().unwrap() } else { "[::]:0".parse().unwrap() };
    let Ok(sock) = UdpSocket::bind(bind) else { return false };
    if sock.connect(addr).is_err() {
        return false;
    }
    match sock.local_addr().map(|a| a.ip()) {
        Ok(ip) if ip.is_unspecified() => false,
        Ok(ip) if ip.is_loopback() => addr.ip().is_loopback(),
        Ok(_) => true,
        Err(_) => false,
    }
}

/// The kernel's hostname, when /init has set one.
fn kernel_hostname(path: &Path) -> Option<String> {
    let h = std::fs::read_to_string(path).ok()?;
    let h = h.trim();
    (!h.is_empty() && h != "(none)" && h != "localhost").then(|| h.to_string())
}

/// What `stormblock logcast` is told.
#[derive(Debug, Clone)]
pub struct Options {
    /// Files to follow, each with the APP-NAME its lines carry.
    pub follow: Vec<(PathBuf, String)>,
    /// The kernel command line, read once (gone after switch_root).
    pub cmdline: PathBuf,
    /// install-config files to look in for `syslog:`, in order, until one
    /// names a target.
    pub install_configs: Vec<PathBuf>,
    /// The group (`off`: none; tests).
    pub group: String,
    /// The kernel's hostname.
    pub hostname: PathBuf,
    /// Where logcast's own few lines go besides the network.
    pub status: Option<PathBuf>,
    /// How long a stop waits for a destination to become reachable.
    pub drain: Duration,
    /// How often the files are read.
    pub tick: Duration,
    /// The APP-NAME of a file whose lines the console also shows, and so
    /// /init's own log holds a copy of (the engine follower writes through
    /// /init's fan-out): those copies, and the follower's `... and N more
    /// line(s) like that` notes, are not sent again.
    pub console_copy: Option<String>,
    /// Follow each file from its end as it is when first opened, not its
    /// start (#685).
    pub from_end: bool,
    /// The collector as settled, the address alone (#685): written when one
    /// is found in an install-config, read before them. /init deletes the
    /// install-configs before switch_root (their secrets), so the node
    /// engine's follower finds its collector here, under `/run`, which
    /// switch_root keeps.
    pub target_file: Option<PathBuf>,
    /// The collector an install-config named, kept in the node's
    /// system-data (#804): written there once its directory exists (/init
    /// mounts system-data late), read when the command line and the
    /// install-configs name none. A local boot has neither, so without it
    /// nothing left the subnet after the install (C2NR0Q2).
    pub kept_file: Option<PathBuf>,
    /// stormbootx's collector (#804), as /init found it in the volatile EFI
    /// variable `StormBootSyslog`: the last fallback.
    pub firmware_file: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            follow: Vec::new(),
            cmdline: "/proc/cmdline".into(),
            install_configs: vec![
                "/run/stormblock/install-config.yaml".into(),
                "/run/stormblock/install-config.forge.yaml".into(),
            ],
            group: stormcast::DEFAULT_GROUP.to_string(),
            hostname: "/proc/sys/kernel/hostname".into(),
            status: Some("/run/stormblock/logcast.status".into()),
            drain: Duration::from_secs(3),
            tick: Duration::from_millis(250),
            console_copy: None,
            from_end: false,
            target_file: Some(TARGET_FILE.into()),
            kept_file: Some(KEPT_FILE.into()),
            firmware_file: Some(FIRMWARE_FILE.into()),
        }
    }
}

/// Where the settled collector is kept (`Options::target_file`).
pub const TARGET_FILE: &str = "/run/stormblock/logcast.target";
/// Where the install's collector is kept across boots (`Options::kept_file`):
/// system-data, as /init mounts it.
pub const KEPT_FILE: &str = "/run/stormblock/system-data/config/logcast.target";
/// stormbootx's collector, as /init writes it (`Options::firmware_file`).
pub const FIRMWARE_FILE: &str = "/run/stormblock/logcast.firmware";

/// Where a collector came from, the first the most binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Cmdline,
    /// The target file another logcast wrote (#685).
    Settled,
    InstallConfig,
    /// Kept from an earlier boot's install-config (#804).
    Kept,
    /// stormbootx's (#804).
    Firmware,
}

impl Source {
    /// A collector from here stands only until an install-config names one
    /// (forge's comes with the claim, after logcast starts).
    fn provisional(self) -> bool {
        self >= Source::Kept
    }
}

/// A target file's value: its first line, `off` or `host[:port]`; empty
/// is nothing.
fn read_target_file(p: &Path) -> Option<Target> {
    let text = std::fs::read_to_string(p).ok()?;
    let v = text.lines().next().unwrap_or("").trim();
    match parse_target(v) {
        Target::None => None,
        t => Some(t),
    }
}

/// How a target is written to a target file.
fn target_text(t: &Target) -> Option<String> {
    match t {
        Target::Off => Some("off".to_string()),
        Target::At(spec) => Some(spec.clone()),
        Target::None => None,
    }
}

/// The follower: lines in, frames out.
pub struct Logcast {
    opts: Options,
    files: Vec<Follow>,
    lines: VecDeque<Line>,
    bytes: usize,
    /// Sequence number of `lines[0]`.
    base: u64,
    dests: Vec<Dest>,
    /// The collector, once settled (cmdline, an install-config, or none).
    target: Option<Target>,
    /// Where `target` came from.
    source: Option<Source>,
    /// An install-config's collector still to be kept in `kept_file` (its
    /// directory is not there until /init mounts system-data).
    keep: Option<String>,
    cmdline: String,
    host: Option<String>,
    reachable_since: Option<Instant>,
    /// Lines of the `console_copy` file whose copy in another file is still
    /// to come (oldest first, at most [`COPIES_KEPT`]), and how many of each.
    copies: VecDeque<String>,
    copies_by: std::collections::HashMap<String, usize>,
    /// Stand-in for [`routes`] (tests).
    pub route: fn(SocketAddr) -> bool,
}

/// Copies waited for at most: the console shows a flood as three lines and
/// a count, so most of a flood's lines never come back.
const COPIES_KEPT: usize = 4096;

/// The engine follower's note for a collapsed run (the console's, not the
/// engine's).
fn follower_note(line: &str) -> bool {
    line.starts_with("  ... and ") && line.contains(" more line(s) like that")
}

impl Logcast {
    pub fn new(opts: Options) -> Logcast {
        let cmdline = std::fs::read_to_string(&opts.cmdline).unwrap_or_default();
        let files = opts.follow.iter().map(|(p, t)| Follow::new(p.clone(), t.clone(), opts.from_end)).collect();
        let mut lc = Logcast {
            opts,
            files,
            lines: VecDeque::new(),
            bytes: 0,
            base: 0,
            dests: Vec::new(),
            target: None,
            source: None,
            keep: None,
            cmdline,
            host: None,
            reachable_since: None,
            copies: VecDeque::new(),
            copies_by: std::collections::HashMap::new(),
            route: routes,
        };
        let off = matches!(cmdline_target(&lc.cmdline), Some(Target::Off));
        if !off && !lc.opts.group.eq_ignore_ascii_case("off") {
            let g = lc.opts.group.clone();
            lc.dests.push(Dest::new(&g, format!("group {g}")));
        }
        lc
    }

    /// Lines dropped from the front so far.
    fn note(&mut self, msg: String) {
        if let Some(p) = self.opts.status.as_ref() {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "{msg}");
            }
        }
        self.push(SELF_TAG.to_string(), msg);
    }

    fn push(&mut self, tag: String, msg: String) {
        self.bytes += msg.len() + tag.len();
        self.lines.push_back(Line { ts: stormcast::now_rfc3339(), tag, msg });
        while self.lines.len() > KEEP_LINES || self.bytes > KEEP_BYTES {
            if let Some(l) = self.lines.pop_front() {
                self.bytes -= l.msg.len() + l.tag.len();
                self.base += 1;
            } else {
                break;
            }
        }
    }

    /// Settle the collector: the command line's, else the target file
    /// another logcast wrote, else the first install-config naming one, else
    /// the one kept from an earlier install, else stormbootx's. Looked at
    /// again each pass until one is found; a kept or stormbootx collector is
    /// looked past each pass until an install-config names one (forge's
    /// arrives with the claim), which then replaces it.
    fn settle_target(&mut self) {
        self.keep_collector();
        if self.source.is_some_and(|s| !s.provisional()) {
            return;
        }
        let first = self.source.is_none();
        let mut found: Option<(Target, String, Source)> = None;
        if first {
            found = cmdline_target(&self.cmdline).map(|t| (t, "the kernel command line".to_string(), Source::Cmdline));
        }
        // What /init's logcast settled (#685): an address, or `off`. Only
        // at the first look: once this logcast settles, it writes the file.
        if found.is_none() && first {
            if let Some(p) = self.opts.target_file.as_ref() {
                if let Some(t) = read_target_file(p) {
                    found = Some((t, format!("the collector settled at boot, {}", p.display()), Source::Settled));
                }
            }
        }
        if found.is_none() {
            for p in &self.opts.install_configs {
                // Its content is never printed: an install-config carries
                // secrets (#275). Only the one key is read.
                if let Ok(text) = std::fs::read_to_string(p) {
                    if let Some(v) = yaml_syslog(&text) {
                        found = Some((parse_target(v), format!("syslog in {}", p.display()), Source::InstallConfig));
                        break;
                    }
                }
            }
        }
        let fallbacks = [
            (self.opts.kept_file.as_ref(), Source::Kept, "the collector kept from the install"),
            (self.opts.firmware_file.as_ref(), Source::Firmware, "stormbootx's collector, StormBootSyslog"),
        ];
        for (p, src, what) in fallbacks {
            if found.is_some() || self.source.is_some_and(|s| s <= src) {
                break;
            }
            if let Some(t) = p.and_then(|p| read_target_file(p).map(|t| (t, p))) {
                found = Some((t.0, format!("{what}, {}", t.1.display()), src));
            }
        }
        let Some((t, from, src)) = found else { return };
        if self.target.as_ref() == Some(&t) {
            // The same collector, from a more binding source: it stays,
            // with what it has had.
            self.source = Some(src);
        } else {
            self.apply(&t, &from);
            self.target = Some(t.clone());
            self.source = Some(src);
        }
        // Kept for the node engine's follower and stormpump (#685): the
        // address alone, never the install-config it came from.
        if src >= Source::InstallConfig {
            if let (Some(p), Some(v)) = (self.opts.target_file.clone(), target_text(&t)) {
                if let Err(e) = std::fs::write(&p, format!("{v}\n")) {
                    self.note(format!("logcast: the collector not kept for the node engine ({}: {e})", p.display()));
                }
            }
        }
        // And for later boots (#804), once system-data is there.
        if src == Source::InstallConfig {
            self.keep = target_text(&t);
            self.keep_collector();
        }
    }

    /// Write an install-config's collector to `kept_file` once its directory
    /// exists, unless it already says so.
    fn keep_collector(&mut self) {
        let Some(v) = self.keep.clone() else { return };
        let Some(p) = self.opts.kept_file.clone() else {
            self.keep = None;
            return;
        };
        if !p.parent().is_some_and(|d| d.is_dir()) {
            return;
        }
        self.keep = None;
        if std::fs::read_to_string(&p).is_ok_and(|was| was.lines().next().unwrap_or("").trim() == v) {
            return;
        }
        let tmp = p.with_extension("target.new");
        let written = std::fs::write(&tmp, format!("{v}\n")).and_then(|_| std::fs::rename(&tmp, &p));
        match written {
            Ok(()) => self.note(format!("logcast: the install's collector kept for later boots: {v}, in {}", p.display())),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                self.note(format!("logcast: the install's collector not kept for later boots ({}: {e})", p.display()));
            }
        }
    }

    /// Send to `t` from now on, in place of the collector there was.
    fn apply(&mut self, t: &Target, from: &str) {
        let was_off = matches!(self.target, Some(Target::Off));
        self.dests.retain(|d| d.collector.is_none());
        match t {
            Target::Off => {
                self.dests.clear();
                self.note(format!("logcast: nothing sent over the network (syslog off, {from})"));
            }
            Target::None => {}
            Target::At(spec) => {
                let group = self.opts.group.clone();
                let group_off = group.eq_ignore_ascii_case("off") || matches!(cmdline_target(&self.cmdline), Some(Target::Off));
                if was_off && !group_off && self.dests.is_empty() {
                    self.dests.push(Dest::new(&group, format!("group {group}")));
                }
                let same = spec.parse::<SocketAddr>().ok().zip(group.parse::<SocketAddr>().ok()).is_some_and(|(a, b)| a == b);
                if !same {
                    self.dests.push(Dest::collector(spec, format!("{spec} ({from})")));
                }
            }
        }
    }

    /// Read what the files added; `last`: the end of each counts as a line.
    pub fn read(&mut self, last: bool) {
        let copied = self.opts.console_copy.clone();
        // The copied file first: its lines are written before their copy.
        let mut order: Vec<usize> = (0..self.files.len()).collect();
        order.sort_by_key(|i| Some(&self.files[*i].tag) != copied.as_ref());
        let mut new = Vec::new();
        for i in order {
            let f = &mut self.files[i];
            for l in f.read(last) {
                new.push((f.tag.clone(), l));
            }
        }
        for (tag, l) in new {
            if let Some(c) = copied.as_ref() {
                if tag == *c {
                    self.copies.push_back(l.clone());
                    *self.copies_by.entry(l.clone()).or_default() += 1;
                    while self.copies.len() > COPIES_KEPT {
                        if let Some(old) = self.copies.pop_front() {
                            self.forget_copy(&old);
                        }
                    }
                } else if follower_note(&l) {
                    continue;
                } else if self.copies_by.get(&l).is_some_and(|n| *n > 0) {
                    // The console's copy of a line already kept.
                    self.forget_copy(&l);
                    if let Some(i) = self.copies.iter().position(|c| *c == l) {
                        self.copies.remove(i);
                    }
                    continue;
                }
            }
            self.push(tag, l);
        }
    }

    fn forget_copy(&mut self, l: &str) {
        if let Some(n) = self.copies_by.get_mut(l) {
            *n -= 1;
            if *n == 0 {
                self.copies_by.remove(l);
            }
        }
    }

    /// Send what each reachable destination has not had.
    pub fn send(&mut self) {
        self.settle_target();
        if let Some(h) = kernel_hostname(&self.opts.hostname) {
            self.host = Some(h);
        }
        let route = self.route;
        let mut any = false;
        for d in &mut self.dests {
            d.resolve();
            if d.addr.is_some_and(route) {
                any = true;
            }
        }
        if !any {
            return;
        }
        let since = *self.reachable_since.get_or_insert_with(Instant::now);
        let host = match self.host.clone() {
            Some(h) => h,
            None if since.elapsed() >= NAME_WAIT => "-".to_string(),
            None => return,
        };
        let mut notes = Vec::new();
        for d in &mut self.dests {
            let Some(addr) = d.addr else { continue };
            if !route(addr) {
                continue;
            }
            if d.emitter.as_ref().is_none_or(|(h, _)| *h != host) {
                d.emitter = stormcast::Emitter::new(addr, host.clone()).map(|e| (host.clone(), e));
            }
            let Some((_, e)) = d.emitter.as_ref() else { continue };
            if !d.started {
                d.started = true;
                notes.push(format!("logcast: the boot's log to {} (APP-NAMEs {})", d.label, self.files.iter().map(|f| f.tag.as_str()).collect::<Vec<_>>().join(", ")));
            }
            if d.next < self.base {
                let lost = self.base - d.next;
                e.send(SELF_TAG, stormcast::Severity::Warning, &format!("logcast: {lost} line(s) dropped before {} could be reached (kept at most {KEEP_LINES} lines, {} MiB)", d.label, KEEP_BYTES >> 20));
                d.next = self.base;
            }
            let start = (d.next - self.base) as usize;
            for (i, l) in self.lines.iter().skip(start).enumerate() {
                e.send_at(&l.ts, &l.tag, stormcast::Severity::of(&l.msg), &l.msg);
                d.sent += 1;
                if i % BATCH == BATCH - 1 {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            d.next = self.base + self.lines.len() as u64;
        }
        for n in notes {
            self.note(n);
        }
    }

    /// Whether every destination that could be reached has every line.
    fn drained(&self) -> bool {
        let end = self.base + self.lines.len() as u64;
        self.dests.iter().all(|d| d.next >= end)
    }

    /// Frames sent to each destination, by label (tests, the status).
    pub fn sent(&self) -> Vec<(String, u64)> {
        self.dests.iter().map(|d| (d.label.clone(), d.sent)).collect()
    }

    /// Run until `stop` is set, then read to the end and send, waiting at
    /// most [`Options::drain`] for a destination to become reachable.
    pub fn run(&mut self, stop: &AtomicBool) {
        while !stop.load(Ordering::Relaxed) {
            self.read(false);
            self.send();
            std::thread::sleep(self.opts.tick);
        }
        self.read(true);
        let until = Instant::now() + self.opts.drain;
        loop {
            self.send();
            if self.drained() || Instant::now() >= until {
                break;
            }
            std::thread::sleep(self.opts.tick.min(Duration::from_millis(200)));
        }
        let sent = self.sent().into_iter().map(|(l, n)| format!("{n} to {l}")).collect::<Vec<_>>().join(", ");
        if let Some(p) = self.opts.status.as_ref() {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                let _ = writeln!(f, "logcast: stopped ({})", if sent.is_empty() { "nothing sent".to_string() } else { sent });
            }
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// Whether the node engine's own follower runs ([`follow_node_record`]).
static NODE_FOLLOWER: AtomicBool = AtomicBool::new(false);

/// How long a dying engine gives its follower to send its last lines: more
/// than one [`Options::tick`].
pub const LAST_LINES_WAIT: Duration = Duration::from_millis(600);

/// The node engine's record off the node for as long as the engine runs
/// (#685). /init's logcast stops at switch_root (above), and what carries the
/// node's log from there (stormpump) sends to the group only (stormpump#227),
/// which does not leave the node's subnet: 12.96's pvetest2 and pvetest3
/// lost their engines and nothing the engines said reached anyone. This
/// follows `record` from its end as it is now (the initramfs's lines were
/// sent before switch_root) and sends each line to the same destinations
/// /init's logcast did: the group, and the collector `stormpump.syslog=` or
/// an install-config's `syslog:` names. Lines are sent within a tick of being
/// written, so what the engine wrote before a kill has left the node; a
/// panic waits [`LAST_LINES_WAIT`] for its own line (see
/// `logging::abort_on_panic`). Best effort, on a thread of its own: nothing
/// here blocks the engine.
pub fn follow_node_record(record: &Path, tag: &str) {
    let opts = Options {
        follow: vec![(record.to_path_buf(), tag.to_string())],
        status: Some(record.with_file_name("logcast-engine.status")),
        from_end: true,
        ..Default::default()
    };
    let spawned = std::thread::Builder::new().name("logcast".into()).spawn(move || {
        static NEVER: AtomicBool = AtomicBool::new(false);
        Logcast::new(opts).run(&NEVER);
    });
    match spawned {
        Ok(_) => {
            NODE_FOLLOWER.store(true, Ordering::Relaxed);
            tracing::info!("log: this engine's record goes off the node as it is written, as /init's did (#477, #685)");
        }
        Err(e) => tracing::warn!("log: this engine's record stays on the node: no thread for its follower ({e}) (#685)"),
    }
}

/// Whether [`follow_node_record`] started a follower in this process.
pub fn node_follower_running() -> bool {
    NODE_FOLLOWER.load(Ordering::Relaxed)
}

/// `stormblock logcast`: follow, buffer, send, until SIGTERM or SIGINT.
pub fn main(opts: Options) {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        // Its stdout and stderr may be a console that goes away.
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    Logcast::new(opts).run(&STOP);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_read_as_stormpump_and_stormbootx_read_them() {
        assert_eq!(parse_target("off"), Target::Off);
        assert_eq!(parse_target(""), Target::None);
        assert_eq!(parse_target("stormcentral.g8.lo"), Target::At("stormcentral.g8.lo:514".into()));
        assert_eq!(parse_target("192.168.8.10:5514"), Target::At("192.168.8.10:5514".into()));
        assert_eq!(parse_target("fd00::1"), Target::At("[fd00::1]:514".into()));
        assert_eq!(parse_target("[fd00::1]:5514"), Target::At("[fd00::1]:5514".into()));
        assert_eq!(cmdline_target("quiet stormpump.syslog=10.0.0.1:5514 x"), Some(Target::At("10.0.0.1:5514".into())));
        assert_eq!(cmdline_target("quiet"), None);
        assert_eq!(yaml_syslog("apiVersion: v1\nsyslog: \"stormcentral.g8.lo:5514\" # the collector\n"), Some("stormcentral.g8.lo:5514"));
        assert_eq!(yaml_syslog("hosts:\n  syslog: nested\n"), None);
        assert_eq!(yaml_syslog("syslog: ''\n"), None);
    }

    /// A UDP listener on loopback, standing in for a collector.
    fn collector() -> (UdpSocket, SocketAddr) {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let a = s.local_addr().unwrap();
        (s, a)
    }

    fn frames(s: &UdpSocket) -> Vec<String> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 16 << 10];
        while let Ok(n) = s.recv(&mut buf) {
            out.push(String::from_utf8_lossy(&buf[..n]).to_string());
        }
        out
    }

    static NET: AtomicBool = AtomicBool::new(false);
    fn net(_: SocketAddr) -> bool {
        NET.load(Ordering::Relaxed)
    }

    /// #477: every line /init and the engine print is kept from the first,
    /// sent in order once the collector can be reached and the node has a
    /// name, with its APP-NAME and the node's name; a truncated engine log is
    /// read from its start; a stop sends the last unterminated line.
    #[test]
    fn the_boot_is_kept_until_the_network_is_up_then_sent_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.log");
        let engine = dir.path().join("engine.log");
        let host = dir.path().join("hostname");
        let cmdline = dir.path().join("cmdline");
        let (col, at) = collector();
        std::fs::write(&cmdline, format!("console=ttyS0 stormpump.syslog={at}\n")).unwrap();
        std::fs::write(&init, "early line one\nERROR: early two\n").unwrap();
        let mut lc = Logcast::new(Options {
            follow: vec![(init.clone(), "stormblock-init".into()), (engine.clone(), "stormblock".into())],
            cmdline,
            install_configs: vec![],
            group: "off".into(),
            hostname: host.clone(),
            status: Some(dir.path().join("status")),
            drain: Duration::from_millis(300),
            tick: Duration::from_millis(10),
            console_copy: None,
            from_end: false,
            target_file: None,
            kept_file: None,
            firmware_file: None,
        });
        lc.route = net;
        NET.store(false, Ordering::Relaxed);
        lc.read(false);
        lc.send();
        // No network: nothing out.
        assert!(frames(&col).is_empty());
        std::fs::write(&engine, "Flow-over: from the engine\n").unwrap();
        lc.read(false);
        // The network, but no name yet: still nothing.
        NET.store(true, Ordering::Relaxed);
        lc.send();
        assert!(frames(&col).is_empty(), "waits for the node's name");
        std::fs::write(&host, "server8\n").unwrap();
        lc.send();
        let got = frames(&col);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[0].starts_with("<134>1 "), "an ordinary line is info: {}", got[0]);
        assert!(got[0].contains(" server8 stormblock-init - - - early line one"), "{}", got[0]);
        assert!(got[1].starts_with("<131>1 "), "an ERROR line is severity 3: {}", got[1]);
        assert!(got[2].contains(" server8 stormblock - - - Flow-over: from the engine"), "{}", got[2]);
        // The engine's log emptied for a restart, then a partial last line.
        std::fs::write(&engine, "").unwrap();
        lc.read(false);
        std::fs::write(&engine, "restarted\nno newline").unwrap();
        let stop = AtomicBool::new(true);
        lc.run(&stop);
        let got = frames(&col);
        let msgs: Vec<String> = got.iter().map(|f| f.split(" - - - ").nth(1).unwrap().to_string()).collect();
        assert!(msgs[0].starts_with("logcast: the boot's log to 127.0.0.1:"), "{msgs:?}");
        assert!(got[0].contains(" server8 stormblock-logcast "), "{}", got[0]);
        assert_eq!(&msgs[1..], &["restarted", "no newline"]);
        let status = std::fs::read_to_string(dir.path().join("status")).unwrap();
        assert!(status.contains("logcast: stopped (6 to 127.0.0.1:"), "{status}");
    }

    /// #477: a collector named late (forge's install-config comes with the
    /// claim) gets the boot from its first line; `off` sends nothing.
    #[test]
    fn a_collector_named_late_gets_the_whole_boot_and_off_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.log");
        let host = dir.path().join("hostname");
        let cfg = dir.path().join("install-config.forge.yaml");
        std::fs::write(&host, "blade7").unwrap();
        std::fs::write(&init, "a\nb\nc\n").unwrap();
        let (col, at) = collector();
        let opts = Options {
            follow: vec![(init.clone(), "stormblock-init".into())],
            cmdline: dir.path().join("none"),
            install_configs: vec![dir.path().join("install-config.yaml"), cfg.clone()],
            group: "off".into(),
            hostname: host,
            status: None,
            drain: Duration::from_millis(100),
            tick: Duration::from_millis(10),
            console_copy: None,
            from_end: false,
            target_file: None,
            kept_file: None,
            firmware_file: None,
        };
        let mut lc = Logcast::new(opts.clone());
        lc.route = routes;
        lc.read(false);
        lc.send();
        assert!(frames(&col).is_empty(), "nothing named yet");
        std::fs::write(&cfg, format!("pullSecret: secret\nsyslog: {at}\n")).unwrap();
        lc.send();
        let got = frames(&col);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[0].ends_with(" a") && got[2].ends_with(" c"));
        assert!(!got.iter().any(|f| f.contains("pullSecret")), "the install-config's content is never sent");

        std::fs::write(&cfg, "syslog: off\n").unwrap();
        let mut lc = Logcast::new(Options { group: stormcast::DEFAULT_GROUP.into(), ..opts });
        lc.route = routes;
        lc.read(false);
        lc.send();
        assert!(lc.sent().is_empty(), "off: no destination at all, the group included");
    }

    /// #685: /init's logcast settles the collector from forge's
    /// install-config and keeps the address (only) in the target file; /init
    /// then deletes the install-config before switch_root. The node engine's
    /// follower, started after, has no install-config to read and still
    /// sends to that collector. `off` is kept as `off`.
    #[test]
    fn the_node_engines_follower_finds_the_collector_init_settled() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.log");
        let record = dir.path().join("stormblock.log");
        let host = dir.path().join("hostname");
        let cfg = dir.path().join("install-config.forge.yaml");
        let target = dir.path().join("logcast.target");
        std::fs::write(&host, "pvetest2").unwrap();
        std::fs::write(&init, "before switch_root\n").unwrap();
        let (col, at) = collector();
        std::fs::write(&cfg, format!("pullSecret: secret\nsyslog: {at}\n")).unwrap();
        let init_opts = Options {
            follow: vec![(init.clone(), "stormblock-init".into())],
            cmdline: dir.path().join("none"),
            install_configs: vec![cfg.clone()],
            group: "off".into(),
            hostname: host.clone(),
            status: None,
            drain: Duration::from_millis(100),
            tick: Duration::from_millis(10),
            console_copy: None,
            from_end: false,
            target_file: Some(target.clone()),
            kept_file: None,
            firmware_file: None,
        };
        let mut lc = Logcast::new(init_opts.clone());
        lc.route = routes;
        lc.read(false);
        lc.send();
        assert_eq!(frames(&col).len(), 1, "/init's own line");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), format!("{at}\n"), "the address alone is kept");

        // switch_root: the install-config is gone; the engine's record has
        // the initramfs's lines, then the engine's.
        std::fs::remove_file(&cfg).unwrap();
        std::fs::write(&record, "an initramfs line, sent already\n").unwrap();
        let mut node = Logcast::new(Options {
            follow: vec![(record.clone(), "stormblock".into())],
            from_end: true,
            status: None,
            ..init_opts.clone()
        });
        node.route = routes;
        node.read(false);
        std::fs::write(&record, "an initramfs line, sent already\noom: the engine's oom_score_adj is -1000\n").unwrap();
        node.read(false);
        node.send();
        let got = frames(&col);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains(" pvetest2 stormblock - - - oom: the engine's oom_score_adj is -1000"), "{}", got[0]);

        // `off` settled at boot: the node engine sends nothing either.
        std::fs::write(&target, "off\n").unwrap();
        let mut node = Logcast::new(Options { follow: vec![(record, "stormblock".into())], group: stormcast::DEFAULT_GROUP.into(), ..init_opts });
        node.route = routes;
        node.read(false);
        node.send();
        assert!(node.sent().is_empty(), "off: no destination at all, the group included");
    }

    fn opts_in(dir: &Path, follow: &Path) -> Options {
        Options {
            follow: vec![(follow.to_path_buf(), "stormblock-init".into())],
            cmdline: dir.join("cmdline"),
            install_configs: vec![dir.join("install-config.yaml"), dir.join("install-config.forge.yaml")],
            group: "off".into(),
            hostname: dir.join("hostname"),
            status: None,
            drain: Duration::from_millis(100),
            tick: Duration::from_millis(10),
            console_copy: None,
            from_end: false,
            target_file: Some(dir.join("logcast.target")),
            kept_file: Some(dir.join("system-data/config/logcast.target")),
            firmware_file: Some(dir.join("logcast.firmware")),
        }
    }

    fn msgs(frames: &[String]) -> Vec<String> {
        frames.iter().map(|f| f.split(" - - - ").nth(1).unwrap_or("").to_string()).collect()
    }

    /// The followed lines alone, logcast's own left out.
    fn plain(frames: &[String]) -> Vec<String> {
        msgs(frames).into_iter().filter(|m| !m.starts_with("logcast: ")).collect()
    }

    /// #804: an install's collector (forge's install-config) is kept in
    /// system-data once /init mounts it, the address alone. The next boot,
    /// local, has no install-config and no cmdline: it sends to the kept
    /// collector, says so, and leaves it in the target file for stormpump.
    #[test]
    fn a_local_boot_sends_to_the_collector_the_install_named() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let init = d.join("init.log");
        std::fs::write(d.join("hostname"), "stormblock1").unwrap();
        std::fs::write(d.join("cmdline"), "console=ttyS0").unwrap();
        std::fs::write(&init, "install line\n").unwrap();
        let (col, at) = collector();
        let kept = d.join("system-data/config/logcast.target");

        // The install boot: forge's install-config names the collector.
        std::fs::write(d.join("install-config.forge.yaml"), format!("pullSecret: secret\nsyslog: {at}\n")).unwrap();
        let mut lc = Logcast::new(opts_in(d, &init));
        lc.route = routes;
        lc.read(false);
        lc.send();
        assert_eq!(msgs(&frames(&col)), vec!["install line"]);
        assert_eq!(std::fs::read_to_string(d.join("logcast.target")).unwrap(), format!("{at}\n"));
        assert!(!kept.exists(), "system-data is not mounted yet");
        // /init mounts system-data and makes config/.
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        lc.send();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), format!("{at}\n"), "the address alone, kept");
        let got = msgs(&frames(&col));
        assert!(got.iter().any(|m| m.starts_with("logcast: the install's collector kept for later boots: 127.0.0.1:")), "{got:?}");
        assert!(!std::fs::read_to_string(&kept).unwrap().contains("secret"));

        // The local boot: /run is new, nothing is claimed.
        std::fs::remove_file(d.join("install-config.forge.yaml")).unwrap();
        std::fs::remove_file(d.join("logcast.target")).unwrap();
        std::fs::write(&init, "local boot line\n").unwrap();
        let mut lc = Logcast::new(opts_in(d, &init));
        lc.route = routes;
        lc.read(false);
        lc.send();
        lc.send();
        let got = msgs(&frames(&col));
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0], "local boot line");
        assert!(
            got[1].starts_with(&format!("logcast: the boot's log to {at} (the collector kept from the install, {}", kept.display())),
            "{got:?}"
        );
        assert_eq!(std::fs::read_to_string(d.join("logcast.target")).unwrap(), format!("{at}\n"), "stormpump reads it there");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), format!("{at}\n"), "kept, not rewritten");
    }

    /// #804: a kept or stormbootx collector stands until an install-config
    /// names one; that one gets the boot from its first line, replaces the
    /// kept one, and the old collector gets nothing more. stormbootx's is
    /// looked past for the kept one.
    #[test]
    fn a_kept_collector_gives_way_to_an_install_configs() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let init = d.join("init.log");
        std::fs::write(d.join("hostname"), "c2nr0q2").unwrap();
        std::fs::write(&init, "one\n").unwrap();
        let (fw_col, fw_at) = collector();
        let (old_col, old_at) = collector();
        let (new_col, new_at) = collector();
        let kept = d.join("system-data/config/logcast.target");

        // stormbootx's alone: it is used.
        std::fs::write(d.join("logcast.firmware"), format!("{fw_at}\n")).unwrap();
        let mut lc = Logcast::new(opts_in(d, &init));
        lc.route = routes;
        lc.read(false);
        lc.send();
        lc.send();
        let got = frames(&fw_col);
        assert!(msgs(&got).iter().any(|m| m.contains("(stormbootx's collector, StormBootSyslog, ")), "{got:?}");
        assert_eq!(plain(&got), vec!["one"]);
        // system-data comes up with a kept collector: it takes over.
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, format!("{old_at}\n")).unwrap();
        std::fs::write(&init, "one\ntwo\n").unwrap();
        lc.read(false);
        lc.send();
        assert!(frames(&fw_col).is_empty(), "stormbootx's gets nothing more");
        let got = frames(&old_col);
        assert_eq!(plain(&got), vec!["one", "two"], "the kept one gets the boot from its first line: {got:?}");
        assert_eq!(std::fs::read_to_string(d.join("logcast.target")).unwrap(), format!("{old_at}\n"));
        // A claim's install-config names another: it replaces the kept one,
        // and is kept in its place.
        std::fs::write(d.join("install-config.forge.yaml"), format!("syslog: {new_at}\n")).unwrap();
        std::fs::write(&init, "one\ntwo\nthree\n").unwrap();
        lc.read(false);
        lc.send();
        assert!(frames(&old_col).is_empty(), "the kept collector gets nothing more");
        let got = frames(&new_col);
        assert_eq!(plain(&got), vec!["one", "two", "three"], "{got:?}");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), format!("{new_at}\n"));
        assert_eq!(std::fs::read_to_string(d.join("logcast.target")).unwrap(), format!("{new_at}\n"));
        // Settled by the install-config: a kept file changed under it is
        // not read again.
        std::fs::write(&kept, format!("{old_at}\n")).unwrap();
        std::fs::write(&init, "one\ntwo\nthree\nfour\n").unwrap();
        lc.read(false);
        lc.send();
        assert!(frames(&old_col).is_empty());
        let got = frames(&new_col);
        assert!(msgs(&got).iter().any(|m| m.contains("(syslog in ")), "{got:?}");
        assert_eq!(plain(&got), vec!["four"]);
    }

    /// #804: `off` from an install-config is kept as `off`, and a later
    /// boot with nothing else named sends nothing, the group included. The
    /// command line still wins over what is kept.
    #[test]
    fn off_is_kept_as_off_and_the_command_line_wins() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let init = d.join("init.log");
        std::fs::write(d.join("hostname"), "n1").unwrap();
        std::fs::write(&init, "x\n").unwrap();
        let kept = d.join("system-data/config/logcast.target");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(d.join("install-config.yaml"), "syslog: off\n").unwrap();
        let mut lc = Logcast::new(Options { group: stormcast::DEFAULT_GROUP.into(), ..opts_in(d, &init) });
        lc.route = routes;
        lc.read(false);
        lc.send();
        assert!(lc.sent().is_empty());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "off\n");

        std::fs::remove_file(d.join("install-config.yaml")).unwrap();
        std::fs::remove_file(d.join("logcast.target")).unwrap();
        let mut lc = Logcast::new(Options { group: stormcast::DEFAULT_GROUP.into(), ..opts_in(d, &init) });
        lc.route = routes;
        lc.read(false);
        lc.send();
        assert!(lc.sent().is_empty(), "off, kept: no destination at all");

        let (col, at) = collector();
        std::fs::remove_file(d.join("logcast.target")).unwrap();
        std::fs::write(d.join("cmdline"), format!("stormpump.syslog={at}")).unwrap();
        let mut lc = Logcast::new(opts_in(d, &init));
        lc.route = routes;
        lc.read(false);
        lc.send();
        lc.send();
        let got = msgs(&frames(&col));
        assert!(got.iter().any(|m| m.contains("(the kernel command line)")), "{got:?}");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "off\n", "a command line's collector is not kept");
    }

    /// #477: the engine's lines reach /init's log too (the follower writes
    /// through the fan-out), collapsed: they are sent once, from the
    /// engine's log, whole; /init's own lines all go.
    #[test]
    fn the_consoles_copy_of_the_engines_lines_is_not_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.log");
        let engine = dir.path().join("engine.log");
        let host = dir.path().join("hostname");
        std::fs::write(&host, "blade3").unwrap();
        let (col, at) = collector();
        let cmdline = dir.path().join("cmdline");
        std::fs::write(&cmdline, format!("stormpump.syslog={at}")).unwrap();
        // The engine floods; the console showed three and a count. /init
        // printed one line of its own, the same text as none of them.
        let flood: Vec<String> = (1..=10).map(|i| format!("slab {i} not attached")).collect();
        std::fs::write(&engine, flood.join("\n") + "\nengine: done\n").unwrap();
        std::fs::write(
            &init,
            "INSTALL: over sda\nslab 1 not attached\nslab 2 not attached\nslab 3 not attached\n  ... and 7 more line(s) like that (all of them in /run/stormblock/engine.log)\nengine: done\nslab 1 not attached\n",
        )
        .unwrap();
        let mut lc = Logcast::new(Options {
            follow: vec![(init, "stormblock-init".into()), (engine, "stormblock".into())],
            cmdline,
            install_configs: vec![],
            group: "off".into(),
            hostname: host,
            status: None,
            drain: Duration::from_millis(100),
            tick: Duration::from_millis(10),
            console_copy: Some("stormblock".into()),
            from_end: false,
            target_file: None,
            kept_file: None,
            firmware_file: None,
        });
        lc.route = routes;
        lc.read(false);
        lc.send();
        let got: Vec<(String, String)> = frames(&col)
            .iter()
            .map(|f| {
                let mut it = f.splitn(8, ' ');
                let tag = it.nth(3).unwrap().to_string();
                (tag, f.split(" - - - ").nth(1).unwrap().to_string())
            })
            .collect();
        let engine_lines: Vec<&str> = got.iter().filter(|(t, _)| t == "stormblock").map(|(_, m)| m.as_str()).collect();
        let init_lines: Vec<&str> = got.iter().filter(|(t, _)| t == "stormblock-init").map(|(_, m)| m.as_str()).collect();
        assert_eq!(engine_lines.len(), 11, "the engine's log whole: {engine_lines:?}");
        // A second "slab 1 not attached" in /init's log has no engine line
        // left to be a copy of: it is /init's.
        assert_eq!(init_lines, vec!["INSTALL: over sda", "slab 1 not attached"]);
    }

    /// #685: the node engine's follower begins at the record's end as it
    /// is at adopt (the initramfs's lines went out before switch_root), and
    /// every line written after it goes.
    #[test]
    fn the_node_engines_record_is_followed_from_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("stormblock.log");
        let host = dir.path().join("hostname");
        let cmdline = dir.path().join("cmdline");
        std::fs::write(&host, "pvetest2").unwrap();
        let (col, at) = collector();
        std::fs::write(&cmdline, format!("stormpump.syslog={at}")).unwrap();
        std::fs::write(&record, "initramfs engine: one\ninitramfs engine: two\n").unwrap();
        let mut lc = Logcast::new(Options {
            follow: vec![(record.clone(), "stormblock".into())],
            cmdline,
            install_configs: vec![],
            group: "off".into(),
            hostname: host,
            status: None,
            drain: Duration::from_millis(100),
            tick: Duration::from_millis(10),
            console_copy: None,
            from_end: true,
            target_file: None,
            kept_file: None,
            firmware_file: None,
        });
        lc.route = routes;
        lc.read(false);
        lc.send();
        assert!(frames(&col).is_empty(), "what the record held at adopt is not sent again");
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&record).unwrap();
        writeln!(f, "adopt: locked into memory for the handover").unwrap();
        writeln!(f, "FATAL: adopt-ublk: panic on thread 'x': boom").unwrap();
        lc.read(false);
        lc.send();
        // logcast's own note first, then the two lines and nothing older.
        let got = frames(&col);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[0].contains(" stormblock-logcast ") && got[0].contains("logcast: the boot's log to 127.0.0.1:"), "{}", got[0]);
        assert!(got[1].ends_with(" adopt: locked into memory for the handover"), "{}", got[1]);
        assert!(got[2].contains(" pvetest2 stormblock ") && got[2].ends_with("boom"), "{}", got[2]);
        assert!(!got.iter().any(|f| f.contains("initramfs engine")), "{got:?}");
    }
}
