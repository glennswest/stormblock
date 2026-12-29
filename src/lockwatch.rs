//! Who holds the engine's locks, and who waits on them (#365, #364).
//!
//! The Dell's engine stalled for hours behind its volume manager and slab
//! registry, and the log could say only that they were HELD. The watchdog's
//! answer was a dump of every thread and task every few seconds, which
//! flooded the log path until the shipper dropped 21,191 lines, the lines
//! naming the holder among them.
//!
//! So the three engine-wide locks (the volume manager, the slab registry,
//! the extent map) are [`TrackedMutex`] and [`TrackedRwLock`]: the tokio
//! locks they wrap, with the same methods, whose guards record **who** holds
//! them (the activity: an API request by id and route, or a named background
//! task), since when, and who waits. Then:
//!
//! * a hold over [`HOLD_LOG`] is logged when it ends, with its holder and its
//!   length; a wait over [`HOLD_LOG`] likewise, with what it waited on;
//! * [`snapshot`] answers who holds and who waits right now, for
//!   `/debug/locks` and the watchdog's one-line stall summary;
//! * an API request's time spent waiting on locks is added up
//!   ([`Activity::lock_wait`]) and logged with the request.
//!
//! Every record is held by a guard and removed when the guard drops, so an
//! early return, an error, a panic or a cancelled request leaves nothing
//! behind (#364: nothing forgets a lock).

use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::panic::Location;
use std::time::{Duration, Instant};

/// A hold or a wait longer than this is logged when it ends.
pub const HOLD_LOG: Duration = Duration::from_millis(50);
/// A hold longer than this is logged at WARN rather than INFO.
pub const HOLD_WARN: Duration = Duration::from_millis(50);
/// A write hold this long is stuck (#752): the watchdog says so at ERROR,
/// once a hold, with where it was taken.
pub const WRITE_STUCK: Duration = Duration::from_secs(60);

/// What the current task is doing, for naming it as a lock holder.
#[derive(Clone)]
pub struct Activity {
    pub name: Arc<str>,
    wait_us: Arc<AtomicU64>,
    /// An API request (#364): the shared volume manager's persists inside it
    /// are owed, and made by the request's middleware after every lock is
    /// released, before it answers.
    api: bool,
    owes_persist: Arc<std::sync::atomic::AtomicBool>,
    /// Where the time went (#521): each [`step`] and the time since the last.
    steps: Arc<std::sync::Mutex<Steps>>,
}

struct Steps {
    last: Instant,
    done: Vec<(&'static str, Duration)>,
}

impl Activity {
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        Activity {
            name: name.into(),
            wait_us: Arc::new(AtomicU64::new(0)),
            api: false,
            owes_persist: Default::default(),
            steps: Arc::new(std::sync::Mutex::new(Steps { last: Instant::now(), done: Vec::new() })),
        }
    }
    /// See [`step`]: for code outside the activity's scope (its middleware).
    pub fn step(&self, name: &'static str) {
        let mut s = self.steps.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let took = now - s.last;
        s.last = now;
        if s.done.len() < 32 {
            s.done.push((name, took));
        }
    }
    /// The steps so far, as ` steps a=1ms b=20ms` for a request's line; empty
    /// when it marked none.
    pub fn steps_line(&self) -> String {
        let s = self.steps.lock().unwrap_or_else(|e| e.into_inner());
        if s.done.is_empty() {
            return String::new();
        }
        let mut out = String::from(" steps");
        for (name, took) in &s.done {
            out.push_str(&format!(" {name}={}ms", took.as_millis()));
        }
        out
    }
    /// An API request's activity (see `api`).
    pub fn request(name: impl Into<Arc<str>>) -> Self {
        Activity { api: true, ..Activity::new(name) }
    }
    /// Whether a persist was owed inside this activity (and clears it).
    pub fn take_owed_persist(&self) -> bool {
        self.owes_persist.swap(false, Ordering::SeqCst)
    }
    /// Time spent waiting on tracked locks inside this activity so far.
    pub fn lock_wait(&self) -> Duration {
        Duration::from_micros(self.wait_us.load(Ordering::Relaxed))
    }
}

tokio::task_local! {
    static ACTIVITY: Activity;
}

/// The step that ends here took the time since the last one (#521): what a
/// request's `api:` line says it spent its time on. Nothing outside a request's
/// activity, and at most 32 a request, so a loop cannot grow it.
pub fn step(name: &'static str) {
    let _ = ACTIVITY.try_with(|a| a.step(name));
}

/// Run `fut` as `activity`: every tracked lock it takes is held in that name.
pub async fn scope<F: Future>(activity: Activity, fut: F) -> F::Output {
    ACTIVITY.scope(activity, fut).await
}

/// Run `fut` under `name` (a background task's).
pub async fn named<F: Future>(name: impl Into<Arc<str>>, fut: F) -> F::Output {
    ACTIVITY.scope(Activity::new(name), fut).await
}

/// `tokio::spawn`, keeping the spawner's activity name: a task a request
/// starts holds its locks in the request's name.
pub fn spawn_inheriting<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match ACTIVITY.try_with(|a| a.name.clone()) {
        Ok(name) => tokio::spawn(named(name, fut)),
        Err(_) => tokio::spawn(fut),
    }
}

/// `tokio::spawn` for work of a request that goes on when its caller hangs
/// up (#877): in the request's name, its steps in the request's `api:` line.
/// Its persists are made, never owed: a middleware that is gone pays nothing.
pub fn spawn_whole<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match ACTIVITY.try_with(|a| Activity { api: false, ..a.clone() }) {
        Ok(a) => tokio::spawn(scope(a, fut)),
        Err(_) => tokio::spawn(fut),
    }
}

/// [`spawn_inheriting`] for work a request starts that changes the shared
/// volume manager (#364): the task runs as a request, so its persists are
/// owed rather than made under the manager's lock, and `pay` makes the owed
/// persist once the work is done and has let go of every lock. A request
/// that awaits it answers after that; one that gave up does not stop it.
pub fn spawn_owing<F, P, PF>(fut: F, pay: P) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
    P: FnOnce() -> PF + Send + 'static,
    PF: Future<Output = ()> + Send + 'static,
{
    let name = ACTIVITY.try_with(|a| a.name.clone()).unwrap_or_else(|_| "background work".into());
    let activity = Activity::request(name);
    tokio::spawn(async move {
        let out = scope(activity.clone(), fut).await;
        if activity.take_owed_persist() {
            scope(activity, pay()).await;
        }
        out
    })
}

/// The current task's name: its activity, else its tokio task id, else the
/// thread's name.
pub fn current_name() -> Arc<str> {
    if let Ok(n) = ACTIVITY.try_with(|a| a.name.clone()) {
        return n;
    }
    if let Some(id) = tokio::task::try_id() {
        return format!("task {id}").into();
    }
    std::thread::current().name().unwrap_or("a thread").to_string().into()
}

/// Inside an API request: note that the shared volume manager owes a
/// persist, to be made by the request's middleware once every lock is
/// released (#364). `false` outside one: persist now, as always.
pub fn owe_persist() -> bool {
    ACTIVITY
        .try_with(|a| {
            if a.api {
                a.owes_persist.store(true, Ordering::SeqCst);
            }
            a.api
        })
        .unwrap_or(false)
}

fn add_wait(d: Duration) {
    let _ = ACTIVITY.try_with(|a| a.wait_us.fetch_add(d.as_micros() as u64, Ordering::Relaxed));
}

static NEXT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct Entry {
    id: u64,
    who: Arc<str>,
    since: Instant,
    write: bool,
    /// The tokio task that took it, for [`assert_not_held`].
    task: Option<tokio::task::Id>,
    /// Where in the engine it was taken (#752): a holder in no named
    /// activity is `task N` and nothing else without it.
    at: &'static Location<'static>,
}

/// One lock's holders and waiters.
pub struct LockState {
    name: &'static str,
    holders: StdMutex<Vec<Entry>>,
    waiters: StdMutex<Vec<Entry>>,
}

fn all() -> &'static StdMutex<Vec<Weak<LockState>>> {
    static ALL: OnceLock<StdMutex<Vec<Weak<LockState>>>> = OnceLock::new();
    ALL.get_or_init(Default::default)
}

impl LockState {
    fn new(name: &'static str) -> Arc<Self> {
        let s = Arc::new(LockState { name, holders: Default::default(), waiters: Default::default() });
        let mut a = all().lock().unwrap_or_else(|e| e.into_inner());
        a.retain(|w| w.strong_count() > 0);
        a.push(Arc::downgrade(&s));
        s
    }

    fn wait(self: &Arc<Self>, write: bool, at: &'static Location<'static>) -> WaitMark {
        let e = Entry { id: NEXT.fetch_add(1, Ordering::Relaxed), who: current_name(), since: Instant::now(), write, task: tokio::task::try_id(), at };
        // Who it is behind (#793): the holders as it starts to wait, else
        // the waiters queued ahead of it (a writer a read lines up behind).
        let behind = {
            let h = self.holders.lock().unwrap_or_else(|p| p.into_inner());
            if h.is_empty() {
                None
            } else {
                Some(h.clone())
            }
        };
        let mut w = self.waiters.lock().unwrap_or_else(|p| p.into_inner());
        let behind = behind.unwrap_or_else(|| w.clone());
        w.push(e.clone());
        WaitMark { state: self.clone(), entry: e, behind }
    }

    /// Whether the current task already holds this lock (#752): asking for
    /// it again waits on itself. A write held, or a write asked for, never
    /// ends (`Some((true, …))`); a read under a read waits only once a
    /// writer queues between them (`Some((false, …))`). The message names
    /// both call sites.
    fn reentry(&self, write: bool, at: &'static Location<'static>) -> Option<(bool, String)> {
        let me = tokio::task::try_id()?;
        let holders = self.holders.lock().unwrap_or_else(|p| p.into_inner());
        let mine = holders.iter().find(|e| e.task == Some(me))?;
        let certain = mine.write || write;
        Some((
            certain,
            format!(
                "lock: DEADLOCK: {} asks for the {}{} at {} while it holds it{} since {} ({:.1}s ago){} (#752)",
                mine.who,
                self.name,
                if write { " (write)" } else { " (read)" },
                site(at),
                if mine.write { " (write)" } else { " (read)" },
                site(mine.at),
                mine.since.elapsed().as_secs_f64(),
                if certain { ": it waits on itself, and everything behind it on it" } else { ": it waits on itself once a writer queues" }
            ),
        ))
    }

    /// [`reentry`](Self::reentry), said once a call site: ERROR (a certain
    /// one, and a panic with `STORMBLOCK_LOCK_ASSERT=1`, so a test that
    /// reaches one fails at the line) or WARN.
    fn check_reentry(&self, write: bool, at: &'static Location<'static>) {
        let Some((certain, msg)) = self.reentry(write, at) else { return };
        let set = |v: &str| std::env::var_os(v).as_deref() == Some(std::ffi::OsStr::new("1"));
        if certain && (set("STORMBLOCK_LOCK_ASSERT") || set("STORMBLOCK_LOCK_REENTRY_ASSERT")) {
            panic!("{msg}");
        }
        // Once a pair of sites: a read under a read on the I/O path would
        // otherwise be a line an I/O.
        static SAID: OnceLock<StdMutex<std::collections::HashSet<(&'static str, u32, &'static str)>>> = OnceLock::new();
        if !SAID.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner()).insert((at.file(), at.line(), self.name)) {
            return;
        }
        if certain {
            tracing::error!("{msg}");
        } else {
            tracing::warn!("{msg}");
        }
    }

    fn hold(self: &Arc<Self>, write: bool, at: &'static Location<'static>) -> HoldMark {
        let e = Entry { id: NEXT.fetch_add(1, Ordering::Relaxed), who: current_name(), since: Instant::now(), write, task: tokio::task::try_id(), at };
        self.holders.lock().unwrap_or_else(|p| p.into_inner()).push(e.clone());
        HoldMark { state: self.clone(), entry: e }
    }
}

/// A call site as the lock lines say it: `src/volume/thin.rs:1806`.
pub fn site(at: &Location<'_>) -> String {
    format!("{}:{}", at.file(), at.line())
}

fn mode(write: bool, rw: bool) -> &'static str {
    match (rw, write) {
        (false, _) => "",
        (true, true) => " (write)",
        (true, false) => " (read)",
    }
}

/// A waiter's record, removed when the wait ends however it ends (acquired,
/// or the waiting future dropped).
struct WaitMark {
    state: Arc<LockState>,
    entry: Entry,
    /// The holders (or the waiters ahead) when the wait began.
    behind: Vec<Entry>,
}

impl WaitMark {
    fn done(self, rw: bool) {
        let waited = self.entry.since.elapsed();
        add_wait(waited);
        if waited >= HOLD_LOG {
            tracing::info!(
                "lock: {} waited {:.1}s for the {}{} at {}{}",
                self.entry.who,
                waited.as_secs_f64(),
                self.state.name,
                mode(self.entry.write, rw),
                site(self.entry.at),
                behind_said(&self.behind, rw)
            );
        }
    }
}

/// `; behind X at file:line (write)` for a wait's
/// line (#793): who held the lock, or queued for it, as the wait began; at
/// most three named.
fn behind_said(behind: &[Entry], rw: bool) -> String {
    if behind.is_empty() {
        return String::new();
    }
    let named: Vec<String> = behind
        .iter()
        .take(3)
        .map(|e| format!("{} at {}{}", e.who, site(e.at), mode(e.write, rw)))
        .collect();
    let more = behind.len().saturating_sub(3);
    format!("; behind {}{}", named.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() })
}

impl Drop for WaitMark {
    fn drop(&mut self) {
        let mut w = self.state.waiters.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(i) = w.iter().position(|e| e.id == self.entry.id) {
            w.remove(i);
        }
    }
}

/// A holder's record, removed when its guard drops.
struct HoldMark {
    state: Arc<LockState>,
    entry: Entry,
}

impl HoldMark {
    fn release(&self, rw: bool) {
        let held = self.entry.since.elapsed();
        if held >= HOLD_WARN {
            tracing::warn!(
                "lock: the {}{} was held {:.1}s by {} at {}",
                self.state.name,
                mode(self.entry.write, rw),
                held.as_secs_f64(),
                self.entry.who,
                site(self.entry.at)
            );
        } else if held >= HOLD_LOG {
            tracing::info!(
                "lock: the {}{} was held {:.1}s by {} at {}",
                self.state.name,
                mode(self.entry.write, rw),
                held.as_secs_f64(),
                self.entry.who,
                site(self.entry.at)
            );
        }
    }
}

impl Drop for HoldMark {
    fn drop(&mut self) {
        let mut h = self.state.holders.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(i) = h.iter().position(|e| e.id == self.entry.id) {
            h.remove(i);
        }
    }
}

/// The short name of a lock over `T`: the three engine-wide ones by what
/// they are, anything else by its type.
fn name_of<T>() -> &'static str {
    let full = std::any::type_name::<T>();
    match full.rsplit("::").next().unwrap_or(full) {
        "VolumeManager" => "volume manager",
        "SlabRegistry" => "slab registry",
        "GlobalExtentMap" => "extent map",
        // #571: the two the kube list deadlocked with, named in a stall.
        "V1State" => "/v1 state",
        "UblkExportManager" => "ublk exports",
        _ => full,
    }
}

// ── Mutex ─────────────────────────────────────────────────────────────────

/// A `tokio::sync::Mutex` whose holder and waiters are known.
pub struct TrackedMutex<T> {
    inner: Arc<tokio::sync::Mutex<T>>,
    state: Arc<LockState>,
}

impl<T> TrackedMutex<T> {
    pub fn new(value: T) -> Self {
        TrackedMutex { inner: Arc::new(tokio::sync::Mutex::new(value)), state: LockState::new(name_of::<T>()) }
    }

    /// The value back, when nothing else holds the lock (#291: `boot-local`
    /// lends its manager to the shared-lock paths and takes it back).
    pub fn into_inner(self) -> Option<T> {
        Arc::try_unwrap(self.inner).ok().map(tokio::sync::Mutex::into_inner)
    }

    /// Not an `async fn`, so the caller's line is known (#752):
    /// `#[track_caller]` reaches through a plain function, not an async one.
    #[track_caller]
    pub fn lock(&self) -> impl Future<Output = TrackedMutexGuard<'_, T>> + '_ {
        let at = Location::caller();
        async move {
            lock_order(self.state.name);
            self.state.check_reentry(true, at);
            let wait = self.state.wait(true, at);
            let guard = self.inner.lock().await;
            wait.done(false);
            TrackedMutexGuard { guard, hold: self.state.hold(true, at) }
        }
    }

    #[track_caller]
    pub fn try_lock(&self) -> Result<TrackedMutexGuard<'_, T>, tokio::sync::TryLockError> {
        let at = Location::caller();
        let guard = self.inner.try_lock()?;
        Ok(TrackedMutexGuard { guard, hold: self.state.hold(true, at) })
    }

    #[track_caller]
    pub fn lock_owned(self: Arc<Self>) -> impl Future<Output = OwnedTrackedMutexGuard<T>> {
        let at = Location::caller();
        async move {
            lock_order(self.state.name);
            self.state.check_reentry(true, at);
            let wait = self.state.wait(true, at);
            let guard = self.inner.clone().lock_owned().await;
            wait.done(false);
            OwnedTrackedMutexGuard { guard, hold: self.state.hold(true, at) }
        }
    }
}

pub struct TrackedMutexGuard<'a, T> {
    guard: tokio::sync::MutexGuard<'a, T>,
    hold: HoldMark,
}

impl<T> Drop for TrackedMutexGuard<'_, T> {
    fn drop(&mut self) {
        self.hold.release(false);
    }
}

impl<T> Deref for TrackedMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for TrackedMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

pub struct OwnedTrackedMutexGuard<T> {
    guard: tokio::sync::OwnedMutexGuard<T>,
    hold: HoldMark,
}

impl<T> Drop for OwnedTrackedMutexGuard<T> {
    fn drop(&mut self) {
        self.hold.release(false);
    }
}

impl<T> Deref for OwnedTrackedMutexGuard<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for OwnedTrackedMutexGuard<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

// ── RwLock ────────────────────────────────────────────────────────────────

/// A `tokio::sync::RwLock` whose holders (readers and the writer) and
/// waiters are known.
pub struct TrackedRwLock<T> {
    inner: tokio::sync::RwLock<T>,
    state: Arc<LockState>,
}

impl<T> TrackedRwLock<T> {
    pub fn new(value: T) -> Self {
        TrackedRwLock { inner: tokio::sync::RwLock::new(value), state: LockState::new(name_of::<T>()) }
    }

    #[track_caller]
    pub fn read(&self) -> impl Future<Output = TrackedReadGuard<'_, T>> + '_ {
        let at = Location::caller();
        async move {
            self.state.check_reentry(false, at);
            let wait = self.state.wait(false, at);
            let guard = self.inner.read().await;
            wait.done(true);
            TrackedReadGuard { guard, hold: self.state.hold(false, at) }
        }
    }

    #[track_caller]
    pub fn write(&self) -> impl Future<Output = TrackedWriteGuard<'_, T>> + '_ {
        let at = Location::caller();
        async move {
            self.state.check_reentry(true, at);
            let wait = self.state.wait(true, at);
            let guard = self.inner.write().await;
            wait.done(true);
            TrackedWriteGuard { guard, hold: self.state.hold(true, at) }
        }
    }

    #[track_caller]
    pub fn try_read(&self) -> Result<TrackedReadGuard<'_, T>, tokio::sync::TryLockError> {
        let at = Location::caller();
        let guard = self.inner.try_read()?;
        Ok(TrackedReadGuard { guard, hold: self.state.hold(false, at) })
    }

    #[track_caller]
    pub fn try_write(&self) -> Result<TrackedWriteGuard<'_, T>, tokio::sync::TryLockError> {
        let at = Location::caller();
        let guard = self.inner.try_write()?;
        Ok(TrackedWriteGuard { guard, hold: self.state.hold(true, at) })
    }
}

pub struct TrackedReadGuard<'a, T> {
    guard: tokio::sync::RwLockReadGuard<'a, T>,
    hold: HoldMark,
}

impl<T> Drop for TrackedReadGuard<'_, T> {
    fn drop(&mut self) {
        self.hold.release(true);
    }
}

impl<T> Deref for TrackedReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

pub struct TrackedWriteGuard<'a, T> {
    guard: tokio::sync::RwLockWriteGuard<'a, T>,
    hold: HoldMark,
}

impl<T> Drop for TrackedWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.hold.release(true);
    }
}

impl<T> Deref for TrackedWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for TrackedWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

// ── Nothing held across I/O ──────────────────────────────────────────────

/// Does the current task hold the lock called `lock` (`"volume manager"`)?
pub fn current_task_holds(lock: &str) -> bool {
    let Some(me) = tokio::task::try_id() else { return false };
    let states: Vec<Arc<LockState>> = {
        let a = all().lock().unwrap_or_else(|e| e.into_inner());
        a.iter().filter_map(|w| w.upgrade()).collect()
    };
    states.iter().filter(|s| s.name == lock).any(|s| {
        s.holders.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| e.task == Some(me))
    })
}

/// The rule of #364: the volume manager's lock is never held across I/O.
/// Called where the engine flushes a device: a holder there is reported, at
/// WARN once a minute, and with `STORMBLOCK_LOCK_ASSERT=1` (the #364 tests)
/// is a panic, so a path that breaks the rule fails its test.
/// The lock order (#571): `/v1` state and the ublk exports are taken before
/// the volume manager, never under it. The `/v1` handlers take `v1` then the
/// manager, and the in-use check took `ublk_exports` then the manager; a task
/// that held the manager and asked for either deadlocked with them (pvetest1,
/// an hour at start). Said like [`assert_not_held`]: WARN, or a panic in the
/// lock tests.
fn lock_order(taking: &'static str) {
    if matches!(taking, "/v1 state" | "ublk exports") {
        assert_not_held("volume manager", &format!("taking the {taking} (#571: the {taking} is taken before the manager)"));
    }
}

pub fn assert_not_held(lock: &str, across: &str) {
    if !current_task_holds(lock) {
        return;
    }
    let strict = std::env::var_os("STORMBLOCK_LOCK_ASSERT").as_deref() == Some(std::ffi::OsStr::new("1"));
    let msg = format!("lock: the {lock} is held by {} across {across} (#364)", current_name());
    if strict {
        panic!("{msg}");
    }
    static LAST: StdMutex<Option<Instant>> = StdMutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.map(|t| t.elapsed() >= Duration::from_secs(60)).unwrap_or(true) {
        *last = Some(Instant::now());
        tracing::warn!("{msg}");
    }
}

// ── What is held now ──────────────────────────────────────────────────────

/// One holder or waiter, as reported.
#[derive(Debug, Clone)]
pub struct Party {
    pub who: Arc<str>,
    pub secs: f64,
    pub write: bool,
    /// Where it was taken, `file:line` (#752).
    pub at: String,
    /// This hold or wait, apart from every other (the watchdog says a stuck
    /// write once a hold).
    pub id: u64,
}

/// One lock's holders and waiters right now, longest first.
#[derive(Debug, Clone)]
pub struct LockView {
    pub lock: &'static str,
    pub holders: Vec<Party>,
    pub waiters: Vec<Party>,
}

/// Every tracked lock, now.
pub fn snapshot() -> Vec<LockView> {
    let states: Vec<Arc<LockState>> = {
        let a = all().lock().unwrap_or_else(|e| e.into_inner());
        a.iter().filter_map(|w| w.upgrade()).collect()
    };
    let view = |v: &StdMutex<Vec<Entry>>| -> Vec<Party> {
        let mut p: Vec<Party> = v
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|e| Party { who: e.who.clone(), secs: e.since.elapsed().as_secs_f64(), write: e.write, at: site(e.at), id: e.id })
            .collect();
        p.sort_by(|a, b| b.secs.total_cmp(&a.secs));
        p
    };
    states
        .iter()
        .map(|s| LockView { lock: s.name, holders: view(&s.holders), waiters: view(&s.waiters) })
        .collect()
}

/// Write holds past [`WRITE_STUCK`] (#752): `(hold id, the lock's line)`,
/// for the watchdog to say once each.
pub fn stuck_writes(snap: &[LockView]) -> Vec<(u64, String)> {
    snap.iter()
        .filter_map(|v| {
            let h = v.holders.iter().find(|h| h.write && h.secs >= WRITE_STUCK.as_secs_f64())?;
            Some((h.id, line(v)))
        })
        .collect()
}

/// `snapshot` as text: one line per lock that is held or waited on, naming
/// its oldest holder and how many wait. Names routes and task names, never
/// volume data.
pub fn summary() -> String {
    let mut out = String::new();
    for v in snapshot() {
        if v.holders.is_empty() && v.waiters.is_empty() {
            continue;
        }
        out.push_str(&line(&v));
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("locks: none held\n");
    }
    out
}

/// One lock's line: `the volume manager: held 41.2s by POST … (req 39); 6
/// waiting, the longest 40.1s (GET … (req 42))`.
pub fn line(v: &LockView) -> String {
    let held = match v.holders.first() {
        Some(h) if v.holders.len() == 1 => {
            format!("held {:.1}s by {}{} at {}", h.secs, h.who, if h.write { " (write)" } else { "" }, h.at)
        }
        Some(h) => format!(
            "held by {} ({} readers), the oldest {:.1}s by {} at {}",
            v.holders.len(),
            v.holders.iter().filter(|p| !p.write).count(),
            h.secs,
            h.who,
            h.at
        ),
        None => "free".to_string(),
    };
    let waiting = match v.waiters.first() {
        Some(w) => format!("; {} waiting, the longest {:.1}s ({} at {})", v.waiters.len(), w.secs, w.who, w.at),
        None => String::new(),
    };
    format!("the {}: {held}{waiting}", v.lock)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #793: a long wait names who it was behind, three at most.
    #[test]
    fn a_wait_names_the_holders_it_was_behind() {
        let at = Location::caller();
        let e = |n: u64, who: &str, write: bool| Entry { id: n, who: Arc::from(who), since: Instant::now(), write, task: None, at };
        assert_eq!(behind_said(&[], true), "");
        let line = behind_said(&[e(1, "POST /api/v1/volumes/{id}/fsck (req 7)", true)], true);
        assert!(line.starts_with("; behind POST /api/v1/volumes/{id}/fsck (req 7) at src/lockwatch.rs:"), "{line}");
        assert!(line.ends_with(" (write)"), "{line}");
        let four: Vec<Entry> = (1..=4).map(|n| e(n, "task", false)).collect();
        let line = behind_said(&four, false);
        assert!(line.ends_with(" and 1 more"), "{line}");
        assert!(!line.contains("(read)"), "a mutex says no mode: {line}");
    }

    // Each test its own lock type: `snapshot()` is every lock in the
    // process, and other tests' real volume managers are in it too (#585).
    struct NamedLock;
    struct PanicLock;
    struct CancelLock;
    struct WaitLock;

    #[tokio::test]
    async fn a_holder_is_named_and_gone_when_its_guard_drops() {
        let m = Arc::new(TrackedMutex::new(NamedLock));
        let g = named("POST /api/v1/volumes/x/clone (req 39)", async { m.lock().await }).await;
        let held = |s: &[LockView]| -> Vec<String> {
            s.iter().filter(|v| v.lock == name_of::<NamedLock>()).flat_map(|v| v.holders.iter().map(|h| h.who.to_string())).collect()
        };
        assert_eq!(held(&snapshot()), vec!["POST /api/v1/volumes/x/clone (req 39)".to_string()]);
        // A waiter is listed while it waits, and gone when it is dropped
        // (a request whose client went away).
        let m2 = m.clone();
        let waiter = tokio::spawn(named("GET /api/v1/volumes (req 42)", async move { m2.lock().await; }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let v = snapshot().into_iter().find(|v| v.lock == name_of::<NamedLock>()).unwrap();
        assert_eq!(v.waiters.len(), 1);
        assert!(line(&v).contains("held") && line(&v).contains("1 waiting") && line(&v).contains("req 42"), "{}", line(&v));
        waiter.abort();
        let _ = waiter.await;
        assert!(snapshot().iter().find(|v| v.lock == name_of::<NamedLock>()).unwrap().waiters.is_empty());
        drop(g);
        assert!(held(&snapshot()).is_empty(), "a dropped guard leaves no holder");
    }

    #[tokio::test]
    async fn a_panic_while_holding_leaves_the_lock_free_and_unclaimed() {
        let m = Arc::new(TrackedMutex::new(PanicLock));
        let m2 = m.clone();
        let r = tokio::spawn(async move {
            let _g = m2.lock().await;
            panic!("an operation fails halfway");
        })
        .await;
        assert!(r.is_err());
        assert!(m.try_lock().is_ok(), "the next caller proceeds at once");
        let v = snapshot().into_iter().find(|v| v.lock == name_of::<PanicLock>());
        assert!(v.map(|v| v.holders.is_empty()).unwrap_or(true));
    }

    /// Nothing exits holding a lock (#364): a holder cancelled while it
    /// waits on I/O (a request whose client went away, a job aborted), and
    /// one that returns an error halfway, leave the lock free and no holder
    /// named.
    #[tokio::test]
    async fn a_holder_cancelled_mid_io_or_failing_leaves_the_lock_free_and_unclaimed() {
        let m = Arc::new(TrackedMutex::new(CancelLock));
        let unclaimed = || {
            snapshot()
                .into_iter()
                .filter(|v| v.lock == name_of::<CancelLock>())
                .all(|v| v.holders.iter().all(|h| !h.who.contains("cancelled") && !h.who.contains("failing")))
        };

        let m2 = m.clone();
        let t = tokio::spawn(named("cancelled holder", async move {
            let _g = m2.lock().await;
            tokio::time::sleep(Duration::from_secs(3600)).await; // the I/O that never answers
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(m.try_lock().is_err(), "held while it waits");
        t.abort();
        let _ = t.await;
        assert!(m.try_lock().is_ok(), "free once cancelled");
        assert!(unclaimed());

        async fn halfway(m: &TrackedMutex<CancelLock>) -> Result<(), &'static str> {
            let _g = m.lock().await;
            tokio::task::yield_now().await;
            Err("the device said no")?;
            Ok(())
        }
        assert!(named("failing holder", halfway(&m)).await.is_err());
        assert!(m.try_lock().is_ok(), "free after an error");
        assert!(unclaimed());
    }

    struct SiteLock;

    /// #752 (pvetest3: `held 5384.1s by task 528007 (write)`): a holder in
    /// no named activity is still placed, by the line that took the lock;
    /// a waiter too.
    #[tokio::test]
    async fn a_holder_is_placed_by_the_line_that_took_it() {
        let l = Arc::new(TrackedRwLock::new(SiteLock));
        let line_of_write = line!() + 1;
        let g = l.write().await;
        let v = snapshot().into_iter().find(|v| v.lock == name_of::<SiteLock>()).unwrap();
        let here = format!("{}:{line_of_write}", file!());
        assert_eq!(v.holders[0].at, here);
        let said = line(&v);
        assert!(said.contains(&format!("(write) at {here}")), "{said}");
        let l2 = l.clone();
        let waiter = tokio::spawn(async move {
            let _r = l2.read().await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let v = snapshot().into_iter().find(|v| v.lock == name_of::<SiteLock>()).unwrap();
        assert!(v.waiters[0].at.starts_with(file!()), "{:?}", v.waiters[0].at);
        assert!(line(&v).contains("1 waiting") && line(&v).contains(" at src/lockwatch.rs:"), "{}", line(&v));
        drop(g);
        waiter.await.unwrap();
        // A try_ and a Mutex say their caller too.
        let m = TrackedMutex::new(SiteLock);
        let at = format!("{}:{}", file!(), line!() + 1);
        let _g = m.try_lock().unwrap();
        let v = snapshot().into_iter().filter(|v| v.lock == name_of::<SiteLock>()).find(|v| !v.holders.is_empty()).unwrap();
        assert_eq!(v.holders[0].at, at);
    }

    struct ReentryLock;

    /// #752: a task that asks again for a lock it holds is said, with both
    /// sites: certain under a write, possible for a read under a read; never
    /// for another task, nor once the guard is gone.
    #[tokio::test]
    async fn a_task_asking_again_for_a_lock_it_holds_is_said_with_both_sites() {
        // In a task of its own: a holder is known by its tokio task id, and a
        // `#[tokio::test]` body is no task (`try_id()` is `None` there).
        tokio::spawn(reentry_in_a_task()).await.unwrap();
    }

    async fn reentry_in_a_task() {
        let l = Arc::new(TrackedRwLock::new(ReentryLock));
        let here = Location::caller();
        let g = named("the eraser", l.write()).await;
        let (certain, msg) = named("the eraser", async { l.state.reentry(false, here) }).await.expect("held by this task");
        assert!(certain, "a read under its own write never ends");
        assert!(msg.contains("DEADLOCK: the eraser asks for the") && msg.contains("(read) at src/lockwatch.rs:"), "{msg}");
        assert!(msg.contains("while it holds it (write) since src/lockwatch.rs:"), "{msg}");
        // Another task holds nothing: no reentry.
        let l2 = l.clone();
        assert!(tokio::spawn(async move { l2.state.reentry(true, Location::caller()) }).await.unwrap().is_none());
        drop(g);
        assert!(l.state.reentry(true, here).is_none(), "nothing held once the guard drops");
        let r = l.read().await;
        let (certain, msg) = l.state.reentry(false, here).unwrap();
        assert!(!certain && msg.contains("once a writer queues"), "{msg}");
        assert!(l.state.reentry(true, here).unwrap().0, "a write under its own read never ends");
        drop(r);
    }

    /// Only a write hold past [`WRITE_STUCK`] is stuck: a long read, or a
    /// young write, is not.
    #[test]
    fn a_write_hold_past_the_bound_is_stuck() {
        let p = |secs: f64, write: bool, id: u64| Party { who: "task 528007".into(), secs, write, at: "src/drive/slab.rs:1".into(), id };
        let v = |holders| LockView { lock: "slab registry", holders, waiters: vec![p(5384.0, false, 9)] };
        let stuck = stuck_writes(&[v(vec![p(5384.1, true, 7)]), v(vec![p(5000.0, false, 8)]), v(vec![p(30.0, true, 6)])]);
        assert_eq!(stuck.len(), 1, "{stuck:?}");
        assert_eq!(stuck[0].0, 7);
        assert!(stuck[0].1.contains("held 5384.1s by task 528007 (write) at src/drive/slab.rs:1"), "{}", stuck[0].1);
    }

    #[tokio::test]
    async fn steps_say_where_a_request_spent_its_time() {
        let a = Activity::request("t");
        assert_eq!(a.steps_line(), "");
        scope(a.clone(), async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            step("first");
            step("second");
        })
        .await;
        let line = a.steps_line();
        assert!(line.starts_with(" steps first="), "{line}");
        let first: u64 = line.split("first=").nth(1).unwrap().split("ms").next().unwrap().parse().unwrap();
        assert!(first >= 30, "{line}");
        assert!(line.contains(" second="), "{line}");
        step("outside a request is nothing");
    }

    #[tokio::test]
    async fn lock_wait_is_added_up_for_the_activity() {
        let m = Arc::new(TrackedMutex::new(WaitLock));
        let g = m.lock().await;
        let a = Activity::new("GET /api/v1/fstemplates (req 7)");
        let a2 = a.clone();
        let m2 = m.clone();
        let t = tokio::spawn(scope(a2, async move {
            let _g = m2.lock().await;
        }));
        tokio::time::sleep(Duration::from_millis(120)).await;
        drop(g);
        t.await.unwrap();
        assert!(a.lock_wait() >= Duration::from_millis(100), "{:?}", a.lock_wait());
    }
}
