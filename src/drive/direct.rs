//! Asynchronous `O_DIRECT` I/O on a raw block device (#140).
//!
//! The owner's direction: "we will get rid of the file/block copies … I don't
//! want any file IO." Every drive is a block device, opened `O_DIRECT`, and
//! this is how its I/O is done:
//!
//! * **io_uring**, on a thread of its own. Requests arrive over a channel, an
//!   eventfd wakes the ring when one does, and many are in flight at once.
//!   Every buffer is owned by its operation until the kernel is done with it:
//!   an async caller can be dropped mid-request, and a buffer freed while the
//!   kernel still writes into it is memory corruption.
//! * **`pread`/`pwrite` on the blocking pool** where io_uring cannot be had —
//!   RouterOS, or a container with it disabled. Still `O_DIRECT`, still
//!   concurrent.
//!
//! What this replaced (`SasDevice` as it was) held a `std::Mutex` across
//! `submit_and_wait` on the executor thread: queue depth one per drive, and a
//! runtime worker blocked for the length of every disk operation.
//!
//! Buffers handed in here must satisfy `O_DIRECT` — page-aligned [`DmaBuf`]s
//! of whole logical blocks at block-aligned offsets. Making an arbitrary
//! request into one is the device's job (see `SasDevice`).

use std::collections::{HashMap, VecDeque};
use std::os::unix::io::RawFd;
use std::sync::mpsc;

use super::dma::DmaBuf;
use super::{DriveError, DriveResult};

enum Kind {
    Read,
    Write,
    /// A write durable when it completes (#409): `RWF_DSYNC`, which the
    /// block layer sends as a FUA write to a drive that has FUA and as a
    /// write and a flush to one that does not.
    WriteDsync,
    Sync,
}

/// `RWF_DSYNC` (include/uapi/linux/fs.h).
const RWF_DSYNC: i32 = 0x2;

struct Op {
    kind: Kind,
    offset: u64,
    buf: DmaBuf,
    len: usize,
    reply: tokio::sync::oneshot::Sender<(i32, DmaBuf)>,
}

/// How a device's I/O is carried out.
pub struct DirectIo {
    engine: Engine,
    /// The requests sent to the ring and not answered yet, kept on the
    /// callers' side so they are counted while the ring's thread sleeps
    /// (#752).
    waiting: std::sync::Arc<Waiting>,
}

/// A drive ring's unanswered requests: when each was sent (#752).
pub struct Waiting {
    device: String,
    next: std::sync::atomic::AtomicU64,
    sent: std::sync::Mutex<std::collections::BTreeMap<u64, std::time::Instant>>,
}

/// Every live drive ring's [`Waiting`], for the watchdog.
static RINGS: std::sync::Mutex<Vec<std::sync::Weak<Waiting>>> = std::sync::Mutex::new(Vec::new());

/// One request's place in [`Waiting`], given back however its caller ends.
struct Sent<'a>(&'a Waiting, u64);

impl Drop for Sent<'_> {
    fn drop(&mut self) {
        self.0.sent.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.1);
    }
}

impl Waiting {
    fn new(device: String) -> std::sync::Arc<Waiting> {
        let w = std::sync::Arc::new(Waiting {
            device,
            next: std::sync::atomic::AtomicU64::new(0),
            sent: Default::default(),
        });
        let mut rings = RINGS.lock().unwrap_or_else(|e| e.into_inner());
        rings.retain(|r| r.strong_count() > 0);
        rings.push(std::sync::Arc::downgrade(&w));
        w
    }

    fn sent(&self) -> Sent<'_> {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.sent.lock().unwrap_or_else(|e| e.into_inner()).insert(id, std::time::Instant::now());
        Sent(self, id)
    }
}

/// A drive whose ring has a request unanswered for `after` or more.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DriveWait {
    pub device: String,
    pub unanswered: usize,
    pub oldest_secs: f64,
}

/// Every drive ring with a request unanswered for `after` or more, the
/// longest first (#752): what a lock held across a table read or write, or a
/// ublk queue whose writes stop, may be waiting on.
pub fn waiting(after: std::time::Duration) -> Vec<DriveWait> {
    let rings: Vec<_> = RINGS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(|r| r.upgrade()).collect();
    let mut out: Vec<DriveWait> = rings
        .iter()
        .filter_map(|w| {
            let sent = w.sent.lock().unwrap_or_else(|e| e.into_inner());
            let oldest = sent.values().map(|t| t.elapsed()).max()?;
            (oldest >= after).then(|| DriveWait {
                device: w.device.clone(),
                unanswered: sent.values().filter(|t| t.elapsed() >= after).count(),
                oldest_secs: oldest.as_secs_f64(),
            })
        })
        .collect();
    out.sort_by(|a, b| b.oldest_secs.total_cmp(&a.oldest_secs));
    out
}

/// [`waiting`] as one line: `/dev/sdb 3 unanswered, oldest 5384s; …`, or
/// `none`.
pub fn waiting_line(after: std::time::Duration) -> String {
    let w = waiting(after);
    if w.is_empty() {
        return "none".to_string();
    }
    w.iter()
        .take(8)
        .map(|d| format!("{} {} unanswered, oldest {:.0}s", d.device, d.unanswered, d.oldest_secs))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The path the fd was opened at, for the lines that name a drive.
fn device_name(fd: RawFd) -> String {
    std::fs::read_link(format!("/proc/self/fd/{fd}"))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| format!("fd {fd}"))
}

enum Engine {
    Uring { tx: Option<mpsc::Sender<Op>>, wake: RawFd, thread: Option<std::thread::JoinHandle<()>> },
    /// A duplicate of the device's fd, shared by every operation in flight:
    /// a request whose caller has gone keeps it open until it finishes, so it
    /// can never land on an fd number the process has since reused.
    Blocking(std::sync::Arc<std::os::fd::OwnedFd>),
}

impl DirectIo {
    /// io_uring when the kernel gives one, the blocking pool otherwise.
    /// `fd` stays the caller's; the ring thread works on a duplicate of it.
    pub fn new(fd: RawFd) -> DirectIo {
        match Self::uring(fd) {
            Ok(engine) => DirectIo { engine, waiting: Waiting::new(device_name(fd)) },
            Err(e) => {
                tracing::info!("io_uring unavailable ({e}); O_DIRECT through the blocking pool");
                Self::blocking(fd)
            }
        }
    }

    /// The blocking-pool engine, whatever the kernel offers — also what a
    /// test of it asks for.
    pub fn blocking(fd: RawFd) -> DirectIo {
        use std::os::fd::FromRawFd;
        let dup = unsafe { libc::dup(fd) };
        assert!(dup >= 0, "dup of a device fd failed: {}", std::io::Error::last_os_error());
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) };
        DirectIo { engine: Engine::Blocking(std::sync::Arc::new(owned)), waiting: Waiting::new(device_name(fd)) }
    }

    pub fn engine_name(&self) -> &'static str {
        match self.engine {
            Engine::Uring { .. } => "io_uring",
            Engine::Blocking(_) => "blocking",
        }
    }

    fn uring(fd: RawFd) -> std::io::Result<Engine> {
        Self::uring_with(fd, 256, None, WAIT_BACKSTOP)
    }

    /// A ring of `entries`, at most `max_inflight` requests in flight (the
    /// completion queue's size less the wake's, by default), waiting at most
    /// `backstop`: what the tests vary.
    fn uring_with(
        fd: RawFd,
        entries: u32,
        max_inflight: Option<usize>,
        backstop: std::time::Duration,
    ) -> std::io::Result<Engine> {
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
        if wake < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let dup = unsafe { libc::dup(fd) };
        if dup < 0 {
            unsafe { libc::close(wake) };
            return Err(std::io::Error::last_os_error());
        }
        let (tx, rx) = mpsc::channel::<Op>();
        // The ring is built on its own thread (#505): with SINGLE_ISSUER the
        // kernel takes the task that creates it as the only one that submits.
        let (ready_tx, ready_rx) = mpsc::sync_channel::<std::io::Result<()>>(1);
        let thread = std::thread::Builder::new()
            .name("stormblock-uring".into())
            .spawn(move || match crate::drive::ringsetup::build::<io_uring::squeue::Entry, io_uring::cqueue::Entry>(entries) {
                Ok((ring, _)) => {
                    let _ = ready_tx.send(Ok(()));
                    let cq = ring.params().cq_entries() as usize;
                    let max = max_inflight.unwrap_or(cq.saturating_sub(1)).clamp(1, cq.saturating_sub(1).max(1));
                    ring_loop(ring, dup, wake, rx, max, backstop)
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    unsafe { libc::close(dup) };
                }
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Engine::Uring { tx: Some(tx), wake, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                unsafe { libc::close(wake) };
                Err(e)
            }
            Err(_) => {
                unsafe { libc::close(wake) };
                Err(std::io::Error::other("the io_uring thread ended before its ring was built"))
            }
        }
    }

    async fn submit(&self, kind: Kind, offset: u64, buf: DmaBuf, len: usize) -> DriveResult<(usize, DmaBuf)> {
        match &self.engine {
            Engine::Uring { tx, wake, .. } => {
                let _sent = self.waiting.sent();
                let (reply, rx) = tokio::sync::oneshot::channel();
                tx.as_ref()
                    .ok_or(DriveError::DeviceNotReady)?
                    .send(Op { kind, offset, buf, len, reply })
                    .map_err(|_| DriveError::DeviceNotReady)?;
                let one: u64 = 1;
                unsafe { libc::write(*wake, &one as *const u64 as *const libc::c_void, 8) };
                let (res, buf) = rx.await.map_err(|_| DriveError::DeviceNotReady)?;
                if res < 0 {
                    return Err(DriveError::Io(std::io::Error::from_raw_os_error(-res)));
                }
                Ok((res as usize, buf))
            }
            Engine::Blocking(fd) => {
                let _sent = self.waiting.sent();
                let fd = fd.clone();
                tokio::task::spawn_blocking(move || {
                    use std::os::fd::AsRawFd;
                    blocking_op(fd.as_raw_fd(), kind, offset, buf, len)
                })
                    .await
                    .map_err(|e| DriveError::Other(e.into()))?
            }
        }
    }

    /// Read `len` bytes at `offset` into a fresh aligned buffer. Short reads
    /// are continued; a read past the end of the device returns what there is.
    pub async fn read(&self, offset: u64, len: usize) -> DriveResult<DmaBuf> {
        let mut out = DmaBuf::alloc(len);
        let mut done = 0usize;
        while done < len {
            let (n, chunk) = self.submit(Kind::Read, offset + done as u64, DmaBuf::alloc(len - done), len - done).await?;
            out[done..done + n].copy_from_slice(&chunk[..n]);
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(out)
    }

    /// Write all of `buf[..len]` at `offset`.
    pub async fn write(&self, offset: u64, buf: DmaBuf, len: usize) -> DriveResult<usize> {
        write_all(offset, buf, len, |off, b, l| self.submit(Kind::Write, off, b, l)).await
    }

    /// Write all of `buf[..len]` at `offset`, durable when it returns (#409).
    pub async fn write_dsync(&self, offset: u64, buf: DmaBuf, len: usize) -> DriveResult<usize> {
        write_all(offset, buf, len, |off, b, l| self.submit(Kind::WriteDsync, off, b, l)).await
    }

    pub async fn sync(&self) -> DriveResult<()> {
        // A one-byte buffer, never touched: `DmaBuf::alloc(0)` would be a
        // zero-size allocation.
        self.submit(Kind::Sync, 0, DmaBuf::alloc(1), 0).await.map(|_| ())
    }
}

/// Write all of `buf[..len]` at `offset` through `submit`, continuing a
/// short write from where it stopped. The rest is always taken from the
/// caller's buffer: the buffer a retry hands back holds only that retry's
/// suffix, and slicing it at the cumulative count ran past its end on a
/// second short write (#367).
async fn write_all<F, Fut>(offset: u64, buf: DmaBuf, len: usize, mut submit: F) -> DriveResult<usize>
where
    F: FnMut(u64, DmaBuf, usize) -> Fut,
    Fut: std::future::Future<Output = DriveResult<(usize, DmaBuf)>>,
{
    let (mut n, buf) = submit(offset, buf, len).await?;
    while n < len {
        // A short O_DIRECT write is rare and stops on a block boundary;
        // finish it from where it stopped.
        let mut rest = DmaBuf::alloc(len - n);
        rest[..len - n].copy_from_slice(&buf[n..len]);
        let (m, _) = submit(offset + n as u64, rest, len - n).await?;
        if m == 0 {
            return Err(DriveError::Io(std::io::Error::new(std::io::ErrorKind::WriteZero, "short write")));
        }
        n += m;
    }
    Ok(len)
}

impl Drop for DirectIo {
    fn drop(&mut self) {
        if let Engine::Uring { tx, wake, thread } = &mut self.engine {
            // Hang up, wake the ring, and let it finish what is in flight.
            drop(tx.take());
            let one: u64 = 1;
            unsafe { libc::write(*wake, &one as *const u64 as *const libc::c_void, 8) };
            if let Some(t) = thread.take() {
                let _ = t.join();
            }
            unsafe { libc::close(*wake) };
        }
    }
}

fn blocking_op(fd: RawFd, kind: Kind, offset: u64, mut buf: DmaBuf, len: usize) -> DriveResult<(usize, DmaBuf)> {
    let r = unsafe {
        match kind {
            Kind::Read => libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, len, offset as libc::off_t),
            Kind::Write => libc::pwrite(fd, buf.as_ptr() as *const libc::c_void, len, offset as libc::off_t),
            Kind::WriteDsync => {
                // pwritev2 by number: the musl build's libc has no wrapper.
                // On a 64-bit kernel the offset is the low word alone.
                let iov = libc::iovec { iov_base: buf.as_ptr() as *mut libc::c_void, iov_len: len };
                libc::syscall(libc::SYS_pwritev2, fd, &iov as *const libc::iovec, 1, offset as libc::c_long, 0 as libc::c_long, RWF_DSYNC) as isize
            }
            Kind::Sync => libc::fsync(fd) as isize,
        }
    };
    if r < 0 {
        return Err(DriveError::Io(std::io::Error::last_os_error()));
    }
    Ok((r as usize, buf))
}

/// How long the ring thread sleeps at most before it looks at its channel
/// again (#752). The eventfd read is what wakes it for a new request; this
/// bounds what a lost wake costs to a second, where before it was every
/// request to the drive for ever.
const WAIT_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(1);

/// The ring's own thread. It owns `fd` (a duplicate) and closes it on exit.
/// At most `max_inflight` requests are in the kernel at once.
///
/// #752/#764: a new request is sent on the channel and the eventfd written;
/// the eventfd's armed read completes and wakes the thread. Its re-arm used
/// to be a push whose failure was ignored, and nothing bounded the requests
/// in flight against the completion queue. Unarmed, the thread slept in
/// `io_uring_enter` (state S, no thread in D) once the requests in flight had
/// finished, and every later I/O to the drive waited for ever: a ublk queue's
/// writes first, then whatever held a lock across a slot table read or
/// write, the slab registry among them, and the node with it. Now the wake
/// is re-armed before any request takes a slot (and a failed push said),
/// requests in flight stay under the completion queue's size, and the wait
/// itself ends after [`WAIT_BACKSTOP`].
fn ring_loop(
    mut ring: io_uring::IoUring,
    fd: RawFd,
    wake: RawFd,
    rx: mpsc::Receiver<Op>,
    max_inflight: usize,
    backstop: std::time::Duration,
) {
    use io_uring::{opcode, types};
    const WAKE: u64 = u64::MAX;
    let mut wake_buf = [0u8; 8];
    let mut next: u64 = 0;
    let mut inflight: HashMap<u64, Op> = HashMap::new();
    let mut pending: VecDeque<Op> = VecDeque::new();
    let mut hung_up = false;
    // Whether the eventfd's read is on the ring (queued or in the kernel).
    let mut wake_armed = false;
    let mut said_unarmed = false;
    let ts = types::Timespec::new().sec(backstop.as_secs()).nsec(backstop.subsec_nanos());
    let args = types::SubmitArgs::new().timespec(&ts);

    let arm_wake = |ring: &mut io_uring::IoUring, buf: &mut [u8; 8]| -> bool {
        let sqe = opcode::Read::new(types::Fd(wake), buf.as_mut_ptr(), 8).build().user_data(WAKE);
        // Safety: the buffer lives in this thread's frame for the ring's life.
        if unsafe { ring.submission().push(&sqe).is_ok() } {
            return true;
        }
        // The queue holds entries the kernel has not taken yet: hand them
        // over and try once more.
        let _ = ring.submit();
        unsafe { ring.submission().push(&sqe).is_ok() }
    };

    loop {
        if !wake_armed && !hung_up {
            wake_armed = arm_wake(&mut ring, &mut wake_buf);
            if !wake_armed && !said_unarmed {
                said_unarmed = true;
                tracing::error!(
                    "drive io_uring: SQ full re-arming the eventfd; new requests are seen within {}s instead (#752)",
                    backstop.as_secs_f64()
                );
            } else if wake_armed {
                said_unarmed = false;
            }
        }
        loop {
            match rx.try_recv() {
                Ok(op) => pending.push_back(op),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    hung_up = true;
                    break;
                }
            }
        }
        while inflight.len() < max_inflight {
            let Some(mut op) = pending.pop_front() else { break };
            let tag = next;
            next = next.wrapping_add(1) % (u64::MAX - 1);
            let sqe = match op.kind {
                Kind::Read => opcode::Read::new(types::Fd(fd), op.buf.as_mut_ptr(), op.len as u32)
                    .offset(op.offset)
                    .build(),
                Kind::Write => opcode::Write::new(types::Fd(fd), op.buf.as_ptr(), op.len as u32)
                    .offset(op.offset)
                    .build(),
                Kind::WriteDsync => opcode::Write::new(types::Fd(fd), op.buf.as_ptr(), op.len as u32)
                    .offset(op.offset)
                    .rw_flags(RWF_DSYNC)
                    .build(),
                Kind::Sync => opcode::Fsync::new(types::Fd(fd)).build(),
            }
            .user_data(tag);
            // Safety: the buffer moves into `inflight` and stays there — at a
            // stable heap address — until its completion is reaped.
            let pushed = unsafe { ring.submission().push(&sqe).is_ok() };
            if !pushed {
                pending.push_front(op);
                break;
            }
            inflight.insert(tag, op);
        }
        if hung_up && inflight.is_empty() && pending.is_empty() {
            break;
        }
        // One completion, or the backstop: whichever comes first.
        match ring.submitter().submit_with_args(1, &args) {
            Ok(_) => {}
            Err(ref e) if e.raw_os_error() == Some(libc::ETIME) || e.raw_os_error() == Some(libc::EINTR) => {}
            Err(e) => {
                tracing::error!("io_uring submit failed: {e}; failing {} request(s)", inflight.len());
                for (_, op) in inflight.drain() {
                    let _ = op.reply.send((-libc::EIO, op.buf));
                }
                for op in pending.drain(..) {
                    let _ = op.reply.send((-libc::EIO, op.buf));
                }
                if hung_up {
                    break;
                }
                continue;
            }
        }
        let done: Vec<(u64, i32)> = ring.completion().map(|c| (c.user_data(), c.result())).collect();
        for (tag, res) in done {
            if tag == WAKE {
                wake_armed = false;
                continue;
            }
            if let Some(op) = inflight.remove(&tag) {
                let _ = op.reply.send((res, op.buf));
            }
        }
    }
    // The ring first: its teardown cancels an eventfd read still armed,
    // while `wake_buf` it reads into is alive.
    drop(ring);
    unsafe { libc::close(fd) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file of `len` bytes of a known pattern, opened for the ring.
    #[cfg(target_os = "linux")]
    fn pattern_file(len: usize) -> (tempfile::NamedTempFile, std::fs::File, Vec<u8>) {
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        let want: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        f.write_all(&want).unwrap();
        f.flush().unwrap();
        let file = std::fs::OpenOptions::new().read(true).write(true).open(f.path()).unwrap();
        (f, file, want)
    }

    /// #752/#764: a ring of 4 entries (a completion queue of 8, so at most 2
    /// requests in flight) under 300 requests at once serves every one, with
    /// the right bytes: more requests than either queue holds, where the
    /// eventfd's re-arm used to be lost and the thread to sleep for ever.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_more_requests_than_the_ring_holds_are_all_served() {
        use std::os::fd::AsRawFd;
        let (_keep, file, want) = pattern_file(300 * 4096);
        let engine = match DirectIo::uring_with(file.as_raw_fd(), 4, Some(2), std::time::Duration::from_secs(60)) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("no io_uring here ({e}); nothing to test");
                return;
            }
        };
        let io = std::sync::Arc::new(DirectIo { engine, waiting: Waiting::new("test".into()) });
        let tasks: Vec<_> = (0..300u64)
            .map(|i| {
                let io = io.clone();
                tokio::spawn(async move { (i, io.read(i * 4096, 4096).await) })
            })
            .collect();
        let all = tokio::time::timeout(std::time::Duration::from_secs(20), futures::future::join_all(tasks))
            .await
            .expect("every request answered: none waits on a lost wake");
        for t in all {
            let (i, got) = t.unwrap();
            let got = got.unwrap();
            let at = (i * 4096) as usize;
            assert_eq!(&got[..4096], &want[at..at + 4096], "request {i} read its own bytes");
        }
    }

    /// #752: a request is counted from when it is sent until its answer,
    /// and named by its drive once it has waited past the bound.
    #[test]
    fn an_unanswered_request_is_named_by_its_drive() {
        let w = Waiting::new("/dev/test-752".into());
        let sent = w.sent();
        let mine = |after| waiting(after).into_iter().find(|d| d.device == "/dev/test-752");
        let now = mine(std::time::Duration::ZERO).expect("counted while unanswered");
        assert_eq!(now.unanswered, 1);
        assert!(mine(std::time::Duration::from_secs(3600)).is_none(), "not past an hour yet");
        assert!(waiting_line(std::time::Duration::ZERO).contains("/dev/test-752 1 unanswered"));
        drop(sent);
        assert!(mine(std::time::Duration::ZERO).is_none(), "answered, gone");
    }

    /// #752: a request whose wake never comes (sent on the channel, the
    /// eventfd not written) is still served, within the wait's backstop.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_request_with_its_wake_lost_is_served_within_the_backstop() {
        use std::os::fd::AsRawFd;
        let (_keep, file, want) = pattern_file(4096);
        let engine = match DirectIo::uring_with(file.as_raw_fd(), 8, None, std::time::Duration::from_millis(200)) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("no io_uring here ({e}); nothing to test");
                return;
            }
        };
        let Engine::Uring { tx, .. } = &engine else { unreachable!() };
        // Let the thread settle into its wait first.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let (reply, rx) = tokio::sync::oneshot::channel();
        tx.as_ref()
            .unwrap()
            .send(Op { kind: Kind::Read, offset: 0, buf: DmaBuf::alloc(4096), len: 4096, reply })
            .unwrap();
        // No eventfd write: the wake is lost.
        let (res, buf) = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .expect("served within the backstop, not never")
            .unwrap();
        assert_eq!(res, 4096);
        assert_eq!(&buf[..4096], &want[..]);
        drop(engine);
    }

    /// #367: a 12 KiB write that lands 4 KiB, then 4 KiB, then the rest,
    /// writes every byte where it belongs (it used to slice past the end
    /// of the retry's buffer and panic).
    #[tokio::test]
    async fn two_short_writes_in_a_row_finish_the_write() {
        let len = 12 * 1024;
        let mut src = DmaBuf::alloc(len);
        for (i, b) in src[..len].iter_mut().enumerate() {
            *b = (i / 7) as u8;
        }
        let want = src[..len].to_vec();
        let disk = std::sync::Arc::new(std::sync::Mutex::new(vec![0u8; len]));
        let d = disk.clone();
        let n = write_all(0, src, len, move |off, b, l| {
            let d = d.clone();
            async move {
                let m = l.min(4096);
                d.lock().unwrap()[off as usize..off as usize + m].copy_from_slice(&b[..m]);
                Ok((m, b))
            }
        })
        .await
        .unwrap();
        assert_eq!(n, len);
        assert_eq!(*disk.lock().unwrap(), want);
    }
}
