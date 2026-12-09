//! What our threads are waiting for when the title stops making frames.
//!
//! Each thread that waits at one of our locks or conditions notes what it
//! waits for in a slot of its own ([`doing`]: a word, an address or number,
//! and since when), and puts back what it noted before when the wait ends.
//! The noting is a few atomic stores, made only where a thread is about to
//! block (a lock found held, a condition waited on), so it costs nothing
//! on the paths that do not wait.
//!
//! A thread of ours ([`start`]) looks at the frame count once a second.
//! When no frame has begun for `LARP_STALL_S` seconds (20 by default; 0
//! turns it off) it says, once per stall, every slot that is not idle: the
//! thread (its id and name), what it waits for, where, and for how long;
//! and the state of the locks it can look at without waiting (the guards'
//! and the journal's: held or free, and the thread that last took each).
//! One run stopped for 4 min 30 s with nothing said; this says who waits for
//! whom.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// What a thread is doing, as noted in its slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum Doing {
    /// Nothing noted (running, or never waited).
    Nothing = 0,
    /// A kept thread with nothing to do (`crate::shadow`'s wide refresh).
    Idle,
    /// Waiting for the guards' lock (`crate::watch`).
    GuardsLock,
    /// Waiting for the write-watch journal's lock.
    JournalLock,
    /// Waiting to read title memory in place while the runtime changes its
    /// mapping (argument: the address).
    ReadingWait,
    /// The runtime waiting to change title memory's mapping until reads in
    /// place end (argument: the address).
    ChangeWait,
    /// Our handler of a write to a guarded block (argument: the address).
    Handler,
    /// Waiting for the card (a fence).
    CardWait,
    /// Waiting for the line of submissions sent ahead to move (a flight
    /// landed, joined, or the relay moved).
    LineWait,
    /// Waiting for the other threads' jobs of a wide refresh.
    WideWait,
    /// Waiting for a pipeline another thread makes.
    PipelineWait,
    /// Making a pipeline on this thread (a draw or dispatch waits for it).
    PipelineMake,
    /// The title's own `Sleep` (its polls where a pool ran out, or at a
    /// fence; argument: the place in its image). Noted under
    /// `LARP_SPIKE_MS` only.
    TitleSleep,
}

impl Doing {
    fn from(n: u32) -> Doing {
        const ALL: [Doing; KINDS] = [
            Doing::Nothing,
            Doing::Idle,
            Doing::GuardsLock,
            Doing::JournalLock,
            Doing::ReadingWait,
            Doing::ChangeWait,
            Doing::Handler,
            Doing::CardWait,
            Doing::LineWait,
            Doing::WideWait,
            Doing::PipelineWait,
            Doing::PipelineMake,
            Doing::TitleSleep,
        ];
        ALL.get(n as usize).copied().unwrap_or(Doing::Nothing)
    }
}

/// Threads with a slot at most; later ones note nothing.
const SLOTS: usize = 256;

/// A cache line of its own: only its thread writes it, and a slot shared
/// a line with two others before (each store of one thread took the line
/// from the others).
#[repr(align(64))]
struct Slot {
    /// The thread's id (0: free).
    thread: AtomicU32,
    what: AtomicU32,
    arg: AtomicU64,
    /// Milliseconds since the process's clock began, as [`COARSE`] had it.
    since: AtomicU64,
    /// Under `LARP_SPIKE_MS`: nanoseconds this thread spent in each kind of
    /// wait ([`Doing`]), and the waits, summed when each ends (only the
    /// thread itself adds, with a plain store).
    waited: [AtomicU64; KINDS],
    waits: [AtomicU64; KINDS],
    /// Notes made ([`doing`]) and locks taken ([`took`]) by the thread
    /// (diagnostics; only the thread itself counts, with a plain store).
    #[cfg(feature = "diagnostics")]
    counts: [AtomicU64; 2],
}

/// Kinds of [`Doing`].
const KINDS: usize = 13;

static SLOT: [Slot; SLOTS] = [const {
    Slot {
        thread: AtomicU32::new(0),
        what: AtomicU32::new(0),
        arg: AtomicU64::new(0),
        since: AtomicU64::new(0),
        waited: [const { AtomicU64::new(0) }; KINDS],
        waits: [const { AtomicU64::new(0) }; KINDS],
        #[cfg(feature = "diagnostics")]
        counts: [const { AtomicU64::new(0) }; 2],
    }
}; SLOTS];

/// The process's clock in milliseconds ([`now_ms`]) as the thread that
/// watches for stalls last read it (every 100 ms): what a note stores,
/// with no clock read of its own. One run: 8,346 notes and 26,239 locks
/// taken a frame, each with a read of the clock.
static COARSE: AtomicU64 = AtomicU64::new(0);

/// [`COARSE`], or the clock itself while nothing keeps it (the watching
/// thread not started, or `LARP_STALL_S=0`).
fn coarse() -> u64 {
    match COARSE.load(Relaxed) {
        0 => now_ms(),
        at => at,
    }
}
static TAKEN: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// This thread's slot (`u32::MAX`: none yet; `SLOTS`: none left).
    static MINE: std::cell::Cell<u32> = const { std::cell::Cell::new(u32::MAX) };
}

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

fn slot() -> Option<&'static Slot> {
    let i = MINE.try_with(|m| {
        if m.get() == u32::MAX {
            let i = TAKEN.fetch_add(1, Relaxed).min(SLOTS as u32);
            if (i as usize) < SLOTS {
                SLOT[i as usize].thread.store(thread_id(), Relaxed);
            }
            m.set(i);
        }
        m.get()
    });
    i.ok().and_then(|i| SLOT.get(i as usize))
}

/// What [`doing`] returns: puts the slot back as it was when dropped.
pub(crate) struct Noted {
    before: Option<(u32, u64, u64)>,
    /// Under `LARP_SPIKE_MS`: the kind noted and when the wait began.
    timed: Option<(u32, std::time::Instant)>,
    /// The profiler's zone of it (`larp_tracy`).
    #[allow(dead_code)]
    zone: larp_tracy::Zone,
}

/// The profiler's zone of `what`.
fn zone(what: Doing) -> larp_tracy::Zone {
    use larp_tracy::location as at;
    if !larp_tracy::connected() {
        return larp_tracy::Zone::off();
    }
    larp_tracy::Zone::at(match what {
        Doing::Nothing => return larp_tracy::Zone::off(),
        Doing::Idle => at!("idle"),
        Doing::GuardsLock => at!("wait: the guards' lock"),
        Doing::JournalLock => at!("wait: the write-watch journal's lock"),
        Doing::ReadingWait => at!("wait: reading in place while the mapping changes"),
        Doing::ChangeWait => at!("wait: a mapping change until reads in place end"),
        Doing::Handler => at!("guard fault: a write to a guarded block"),
        Doing::CardWait => at!("wait: the card (a fence)"),
        Doing::LineWait => at!("wait: the line of flights"),
        Doing::WideWait => at!("wait: the other threads' refresh jobs"),
        Doing::PipelineWait => at!("pipeline: wait for another thread's"),
        Doing::PipelineMake => at!("pipeline: make here"),
        Doing::TitleSleep => at!("the title's Sleep"),
    })
}

impl Drop for Noted {
    fn drop(&mut self) {
        if let (Some((what, began)), Some(s)) = (self.timed, slot()) {
            let i = what as usize;
            let ns = began.elapsed().as_nanos() as u64;
            s.waited[i].store(s.waited[i].load(Relaxed) + ns, Relaxed);
            s.waits[i].store(s.waits[i].load(Relaxed) + 1, Relaxed);
        }
        if let (Some((what, arg, since)), Some(s)) = (self.before, slot()) {
            s.what.store(what, Relaxed);
            s.arg.store(arg, Relaxed);
            s.since.store(since, Relaxed);
        }
    }
}

/// Notes in this thread's slot that it is doing `what` (at `arg`) until
/// what this returns is dropped: plain stores into the thread's own cache
/// line, the time from [`COARSE`].
pub(crate) fn doing(what: Doing, arg: u64) -> Noted {
    let zone = zone(what);
    let Some(s) = slot() else {
        return Noted { before: None, timed: None, zone };
    };
    let timed = (spike_ms() != 0).then(|| (what as u32, std::time::Instant::now()));
    #[cfg(feature = "diagnostics")]
    s.counts[0].store(s.counts[0].load(Relaxed) + 1, Relaxed);
    let before = (s.what.load(Relaxed), s.arg.load(Relaxed), s.since.load(Relaxed));
    s.arg.store(arg, Relaxed);
    s.since.store(coarse(), Relaxed);
    s.what.store(what as u32, Relaxed);
    Noted { before: Some(before), timed, zone }
}

/// `LARP_SPIKE_MS`: a frame that took longer than this many milliseconds
/// from the present before it is said with where our threads waited in it
/// ([`presented`]). 0 or unset: off, and nothing is timed.
pub fn spikes_on() -> bool {
    spike_ms() != 0
}

/// Under `LARP_SPIKE_MS`, the title's storage requests since the last
/// present: of status entries written, the count and the longest from the
/// submission to the write; of requests a worker took, the longest wait for
/// one (microseconds).
static STORAGE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// The same over 600 presents, and the frames with a status over 20 ms.
static WINDOW: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A storage status entry written `us` after its submission (`status`), or
/// a request taken by a worker `us` after it was queued.
pub fn storage(status: bool, us: u64) {
    if status {
        STORAGE[0].fetch_add(1, Relaxed);
        STORAGE[1].fetch_max(us, Relaxed);
    } else {
        STORAGE[2].fetch_max(us, Relaxed);
    }
}

/// One storage request as a worker ran it, under `LARP_SPIKE_MS`
/// (microseconds): what a spike line names as the request a slow status
/// waited for, and the longest request of the frame.
#[derive(Clone, Copy, Default, Debug)]
pub struct StorageRun {
    /// From the title's Submit to a worker taking it.
    pub queued: u64,
    /// From a worker taking it to its end, the landing included.
    pub ran: u64,
    /// Exclusive time in dstorage's phases (read, inflate, unpack, write,
    /// store), then the landing into a mip buffer (`mips::landed`: detiling
    /// and queueing its uploads) and, of that, the wait for the mips lock.
    pub phases: [u64; 7],
    pub source: u32,
    pub destination: u32,
    pub zlib: bool,
    /// BCPack's BC format, 0 for none.
    pub bc: u8,
    pub memory: bool,
}

impl std::fmt::Display for StorageRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |us: u64| us as f64 / 1e3;
        let kind = match (self.zlib, self.bc) {
            (false, 0) => "plain".to_string(),
            (true, 0) => "zlib".to_string(),
            (false, bc) => format!("BC{bc}"),
            (true, bc) => format!("zlib+BC{bc}"),
        };
        let p = self.phases;
        write!(
            f,
            "{kind} {} KiB from {} into {} KiB: waited {:.1} ms for a worker, ran {:.1} ms (read {:.1}, inflate {:.1}, \
             unpack {:.1}, write {:.1}, store {:.1}, landing {:.1} of which the mips lock {:.1})",
            self.source / 1024,
            if self.memory { "memory" } else { "a file" },
            self.destination / 1024,
            ms(self.queued),
            ms(self.ran),
            ms(p[0]),
            ms(p[1]),
            ms(p[2]),
            ms(p[3]),
            ms(p[4]),
            ms(p[5]),
            ms(p[6]),
        )
    }
}

/// Since the last present: the request that ran longest, and the slowest
/// status entry with the count of reads submitted before it and the request
/// whose end wrote it (none: nothing was left to wait for at its Submit).
#[derive(Default)]
struct Runs {
    longest: Option<StorageRun>,
    status: Option<(u64, u32, Option<StorageRun>)>,
}

static RUNS: std::sync::Mutex<Runs> = std::sync::Mutex::new(Runs { longest: None, status: None });

/// A worker ran `run` (under `LARP_SPIKE_MS`).
pub fn storage_ran(run: &StorageRun) {
    let mut runs = RUNS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if runs.longest.is_none_or(|l| l.queued + l.ran < run.queued + run.ran) {
        runs.longest = Some(*run);
    }
}

/// A status entry was written `us` after its Submit, with `ahead` reads
/// submitted before it on its queue then, by the end of `by` (under
/// `LARP_SPIKE_MS`).
pub fn storage_released(us: u64, ahead: u32, by: Option<&StorageRun>) {
    let mut runs = RUNS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if runs.status.is_none_or(|s| s.0 < us) {
        runs.status = Some((us, ahead, by.copied()));
    }
}

fn spike_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        let ms = std::env::var("LARP_SPIKE_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if ms != 0 {
            tracing::info!("spikes: a frame over {ms} ms is said with where our threads waited in it (LARP_SPIKE_MS)");
        }
        ms
    })
}

/// What [`presented`] keeps from one present to the next.
struct Last {
    at: std::time::Instant,
    /// Each slot's [`Slot::waited`] and [`Slot::waits`] at that present.
    waited: Vec<[u64; KINDS]>,
    waits: Vec<[u64; KINDS]>,
    frames: u64,
    said: u64,
}

/// The process's threads and the processor cycles each had used at the last
/// present (`QueryThreadCycleTime`). The threads are found by a thread of
/// its own every [`FIND_EVERY`] ([`finder`]): a snapshot of the system's
/// threads took tens of milliseconds, and taken on the present's thread it
/// made a long frame of its own every 120 presents (runs L8 to L12).
#[derive(Default)]
struct Cycles {
    threads: std::collections::HashMap<u32, (usize, usize, u64)>,
}

const FIND_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// The threads found, shared with the finder; read at a present only when
/// the finder does not hold it (its hold is the merge, not the snapshot).
static FOUND: std::sync::Mutex<Option<Cycles>> = std::sync::Mutex::new(None);

/// Starts the finder once.
fn finder() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        *FOUND.lock().unwrap_or_else(|e| e.into_inner()) = Some(Cycles::default());
        let _ = std::thread::Builder::new().name("larp-hitch-sampler".into()).spawn(sampler);
        let _ = std::thread::Builder::new().name("larp-spike-finder".into()).spawn(|| loop {
            let alive = snapshot();
            {
                let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = found.as_mut() {
                    c.merge(&alive);
                }
            }
            std::thread::sleep(FIND_EVERY);
        });
    });
}

/// Under `LARP_SPIKE_MS`: when the last present was (microseconds from
/// [`base`]) and the presents so far, for the [`sampler`].
static PRESENT_AT: AtomicU64 = AtomicU64::new(0);
static PRESENTS: AtomicU64 = AtomicU64::new(0);

fn base() -> &'static std::time::Instant {
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    BASE.get_or_init(std::time::Instant::now)
}

/// Under `LARP_SPIKE_MS`: while a frame runs on with no present, at twice
/// the limit (at least 100 ms), three times that and eight times that, the
/// stacks of the title's threads, ours and any other that ran over 20
/// million cycles in the frame so far, one line per distinct stack: where
/// each thread of a hitch is, running or waiting, read while the hitch
/// lasts instead of inferred from the waits we note.
fn sampler() {
    let first = (spike_ms() * 2).max(100) * 1000;
    let marks = [first, first * 3, first * 8];
    let (mut seen, mut next) = (u64::MAX, 0usize);
    let mut stack = vec![0u8; STACK_BYTES];
    loop {
        std::thread::sleep(std::time::Duration::from_millis(10));
        let frame = PRESENTS.load(Relaxed);
        if frame == 0 {
            continue;
        }
        if frame != seen {
            (seen, next) = (frame, 0);
        }
        let since = (base().elapsed().as_micros() as u64).saturating_sub(PRESENT_AT.load(Relaxed));
        if next < marks.len() && since >= marks[next] {
            next += 1;
            sample(frame, since, &mut stack);
        }
    }
}

/// Bytes of a thread's stack read above its stack pointer.
const STACK_BYTES: usize = 32 * 1024;

/// A loaded module: start, end and file name.
struct Module(usize, usize, String);

fn modules() -> Vec<Module> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
    use windows_sys::Win32::System::ProcessStatus::{K32EnumProcessModules, K32GetModuleInformation, MODULEINFO};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut list = Vec::new();
    // SAFETY: plain queries into buffers of ours.
    unsafe {
        let process = GetCurrentProcess();
        let mut handles = vec![std::ptr::null_mut(); 1024];
        let mut needed = 0u32;
        if K32EnumProcessModules(process, handles.as_mut_ptr(), (handles.len() * 8) as u32, &mut needed) == 0 {
            return list;
        }
        handles.truncate((needed as usize / 8).min(handles.len()));
        for h in handles {
            let mut info: MODULEINFO = std::mem::zeroed();
            if K32GetModuleInformation(process, h, &mut info, size_of::<MODULEINFO>() as u32) == 0 {
                continue;
            }
            let mut name = [0u16; 260];
            let n = GetModuleFileNameW(h, name.as_mut_ptr(), 260) as usize;
            let path = String::from_utf16_lossy(&name[..n]);
            let file = path.rsplit(['\\', '/']).next().unwrap_or("").to_string();
            let start = info.lpBaseOfDll as usize;
            list.push(Module(start, start + info.SizeOfImage as usize, file));
        }
    }
    list.sort_unstable_by_key(|m| m.0);
    list
}

fn module_at(list: &[Module], address: usize) -> Option<&Module> {
    let i = list.partition_point(|m| m.0 <= address);
    list.get(i.checked_sub(1)?).filter(|m| address < m.1)
}

/// Whether the page of `address` is committed, readable code (no guard: a
/// guarded page of the title's is never touched here).
fn executable(pages: &mut HashMap<usize, bool>, address: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
        PAGE_GUARD, VirtualQuery,
    };
    *pages.entry(address & !0xfff).or_insert_with(|| {
        // SAFETY: a query of our own address space.
        unsafe {
            let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            if VirtualQuery(address as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) == 0 {
                return false;
            }
            let p = info.Protect;
            info.State == MEM_COMMIT
                && p & PAGE_GUARD == 0
                && p & (PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY) != 0
        }
    })
}

/// Whether the bytes before `ret` end a call (`call rel32`, `call [rip+x]`,
/// `call reg`, `call [reg]`, `call [reg+x]`): a return address, not a
/// number that happens to point into code.
fn after_call(list: &[Module], pages: &mut HashMap<usize, bool>, ret: usize) -> bool {
    let Some(m) = module_at(list, ret) else { return false };
    if ret < m.0 + 8 || !executable(pages, ret - 7) || !executable(pages, ret - 1) {
        return false;
    }
    // SAFETY: committed, readable code pages of a loaded module.
    let b = unsafe { std::slice::from_raw_parts((ret - 7) as *const u8, 7) };
    b[2] == 0xe8
        || (b[1] == 0xff && b[2] & 0x38 == 0x10)
        || (b[5] == 0xff && (b[6] & 0xf8 == 0xd0 || b[6] & 0xf8 == 0x10))
        || (b[4] == 0xff && b[5] & 0xf8 == 0x50)
        || (b[3] == 0xff && b[4] & 0xf8 == 0x50)
}

/// Reads thread `id`'s instruction pointer and the top of its stack into
/// `stack` while it is suspended (nothing is allocated, locked or logged
/// meanwhile). Returns the instruction pointer and the bytes read.
fn capture(id: u32, stack: &mut [u8]) -> Option<(usize, usize)> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, GetThreadContext};
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
    };
    // SAFETY: a handle opened and closed here; the bytes copied lie between
    // the suspended thread's stack pointer and its stack's base, committed.
    unsafe {
        let h = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, id);
        if h.is_null() {
            return None;
        }
        // ThreadBasicInformation: the exit status, then the TEB, whose
        // second pointer is the stack's base.
        let mut basic = [0usize; 6];
        let teb = if NtQueryInformationThread(h as isize, 0, basic.as_mut_ptr().cast(), 48, std::ptr::null_mut()) >= 0 {
            basic[1]
        } else {
            0
        };
        let top = if teb != 0 { *((teb + 8) as *const usize) } else { 0 };
        let mut context: CONTEXT = std::mem::zeroed();
        context.ContextFlags = 0x0010_0001; // CONTEXT_CONTROL (AMD64)
        let mut got = None;
        if top != 0 && SuspendThread(h) != u32::MAX {
            if GetThreadContext(h, &mut context) != 0 {
                let sp = context.Rsp as usize;
                let n = if sp != 0 && sp < top { (top - sp).min(stack.len()) & !7 } else { 0 };
                std::ptr::copy_nonoverlapping(sp as *const u8, stack.as_mut_ptr(), n);
                got = Some((context.Rip as usize, n));
            }
            ResumeThread(h);
        }
        CloseHandle(h);
        got
    }
}

/// One hitch sample ([`sampler`]): `since` microseconds after the present
/// of frame `frame`.
fn sample(frame: u64, since: u64, stack: &mut [u8]) {
    // SAFETY: plain call.
    let me = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let threads: Vec<(u32, usize, u64)> = {
        let found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
        let Some(c) = found.as_ref() else { return };
        c.threads.iter().map(|(&id, t)| (id, t.1, cycles_of(t.0).saturating_sub(t.2))).collect()
    };
    let list = modules();
    let title = |start: usize| module_at(&list, start).is_some_and(|m| m.2.starts_with("larp-image"));
    let mut pages = HashMap::new();
    let mut groups: HashMap<Vec<String>, Vec<(u32, String, u64)>> = HashMap::new();
    for (id, start, cycles) in threads {
        if id == me {
            continue;
        }
        let name = name_of(id);
        let ours = name.starts_with("larp") || name.starts_with("dstorage") || name.starts_with("title");
        if !(ours || title(start) || cycles > 20_000_000) {
            continue;
        }
        let Some((ip, n)) = capture(id, stack) else { continue };
        let mut at = vec![ip];
        for word in stack[..n].chunks_exact(8) {
            if at.len() >= 24 {
                break;
            }
            let w = usize::from_le_bytes(word.try_into().unwrap_or_default());
            if after_call(&list, &mut pages, w) {
                at.push(w);
            }
        }
        let places: Vec<String> = at
            .iter()
            .map(|&a| match module_at(&list, a) {
                Some(m) => format!("{}+{:#x}", m.2.trim_end_matches(".dll"), a - m.0),
                None => format!("{a:#x}"),
            })
            .collect();
        let who = if name.is_empty() { module_at(&list, start).map_or_else(String::new, |m| m.2.clone()) } else { name };
        groups.entry(places).or_default().push((id, who, cycles));
    }
    let mut groups: Vec<(Vec<String>, Vec<(u32, String, u64)>)> = groups.into_iter().collect();
    groups.sort_unstable_by_key(|g| std::cmp::Reverse(g.1.iter().map(|t| t.2).max().unwrap_or(0)));
    for (places, threads) in groups.iter().take(40) {
        let who: Vec<String> = threads.iter().map(|(id, n, c)| format!("{id} \"{n}\" {:.0} Mc", *c as f64 / 1e6)).collect();
        tracing::warn!(
            "hitch: frame {frame}, {:.0} ms with no present: {} at {}",
            since as f64 / 1e3,
            who.join(", "),
            places.join(" < ")
        );
    }
}

/// This process's thread ids, by a snapshot of the system's threads.
fn snapshot() -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    let mut ids = Vec::new();
    // SAFETY: a snapshot read and closed here.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE {
            return ids;
        }
        let me = GetCurrentProcessId();
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut ok = Thread32First(snap, &mut entry) != 0;
        while ok {
            if entry.th32OwnerProcessID == me {
                ids.push(entry.th32ThreadID);
            }
            ok = Thread32Next(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
    }
    ids
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryThreadCycleTime(thread: isize, cycles: *mut u64) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationThread(thread: isize, class: u32, info: *mut std::ffi::c_void, len: u32, ret: *mut u32) -> i32;
}

impl Cycles {
    /// Opens the threads of `alive` not yet known and closes those gone.
    fn merge(&mut self, alive: &[u32]) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenThread, THREAD_QUERY_INFORMATION};
        if alive.is_empty() {
            return;
        }
        // SAFETY: handles kept in the map and closed when their thread is
        // gone, under the lock every reader holds.
        unsafe {
            for &id in alive {
                if let std::collections::hash_map::Entry::Vacant(v) = self.threads.entry(id) {
                    let h = OpenThread(THREAD_QUERY_INFORMATION, 0, id);
                    if !h.is_null() {
                        let mut start = 0usize;
                        NtQueryInformationThread(h as isize, 9, (&raw mut start).cast(), 8, std::ptr::null_mut());
                        v.insert((h as usize, start, cycles_of(h as usize)));
                    }
                }
            }
            let alive: std::collections::HashSet<u32> = alive.iter().copied().collect();
            self.threads.retain(|id, t| {
                let keep = alive.contains(id);
                if !keep {
                    CloseHandle(t.0 as _);
                }
                keep
            });
        }
    }

    /// Each thread's cycles since the last call, and the counts kept.
    fn since(&mut self) -> Vec<(u64, u32, usize)> {
        self.threads
            .iter_mut()
            .map(|(&id, t)| {
                let now = cycles_of(t.0);
                let d = now.saturating_sub(t.2);
                t.2 = now;
                (d, id, t.1)
            })
            .collect()
    }
}

/// A thread's processor cycles so far.
fn cycles_of(handle: usize) -> u64 {
    let mut c = 0u64;
    // SAFETY: an open thread handle.
    unsafe { QueryThreadCycleTime(handle as isize, &mut c) };
    c
}

/// Where `address` lies: a module's file name and the offset in it.
fn place_of(address: usize) -> String {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
        GetModuleHandleExW,
    };
    let mut module = std::ptr::null_mut();
    // SAFETY: plain queries; the module is not held.
    unsafe {
        if address == 0
            || GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                address as *const u16,
                &mut module,
            ) == 0
        {
            return format!("{address:#x}");
        }
        let mut name = [0u16; 260];
        let n = GetModuleFileNameW(module, name.as_mut_ptr(), 260) as usize;
        let path = String::from_utf16_lossy(&name[..n]);
        let file = path.rsplit(['\\', '/']).next().unwrap_or("").to_string();
        format!("{file}+{:#x}", address - module as usize)
    }
}

/// A picture of frame `frame` is being presented (`Host::present`). Under
/// `LARP_SPIKE_MS`, when the time since the last present is over it, says
/// the frame's time, how long our threads waited in it by kind (summed over
/// threads, with the count of waits), and the threads that waited longest.
/// Idle is a thread of ours with nothing to do: work that had not come.
pub(crate) fn presented(frame: u64) {
    let limit = spike_ms();
    if limit == 0 {
        return;
    }
    static LAST: std::sync::Mutex<Option<Last>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    PRESENT_AT.store(now.duration_since(*base()).as_micros() as u64, Relaxed);
    PRESENTS.fetch_add(1, Relaxed);
    let taken = (TAKEN.load(Relaxed) as usize).min(SLOTS);
    let read = |field: fn(&Slot) -> &[AtomicU64; KINDS]| -> Vec<[u64; KINDS]> {
        SLOT[..taken].iter().map(|s| std::array::from_fn(|k| field(s)[k].load(Relaxed))).collect()
    };
    let (waited, waits) = (read(|s| &s.waited), read(|s| &s.waits));
    let Some(l) = last.as_mut() else {
        finder();
        *last = Some(Last { at: now, waited, waits, frames: 0, said: 0 });
        return;
    };
    // The finder holds the lock only to merge; a present that meets it held
    // counts its cycles with the next one's.
    let runs = std::mem::take(&mut *RUNS.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    let mut busy = match FOUND.try_lock() {
        Ok(mut found) => found.as_mut().map_or_else(Vec::new, Cycles::since),
        Err(_) => Vec::new(),
    };
    let ms = now.duration_since(l.at).as_secs_f64() * 1e3;
    l.frames += 1;
    if ms > limit as f64 {
        let before = |v: &Vec<[u64; KINDS]>, i: usize, k: usize| v.get(i).map_or(0, |a| a[k]);
        let mut kinds = [(0u64, 0u64); KINDS];
        let mut threads: Vec<(u64, usize, usize)> = Vec::new();
        for i in 0..taken {
            let mut most = (0u64, 0usize);
            for k in 1..KINDS {
                let d = waited[i][k].saturating_sub(before(&l.waited, i, k));
                let n = waits[i][k].saturating_sub(before(&l.waits, i, k));
                kinds[k].0 += d;
                kinds[k].1 += n;
                if k != Doing::Idle as usize && d > most.0 {
                    most = (d, k);
                }
            }
            if most.0 > 0 {
                threads.push((most.0, i, most.1));
            }
        }
        threads.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let by_kind: Vec<String> = (1..KINDS)
            .filter(|&k| kinds[k].1 > 0)
            .map(|k| format!("{:?} {:.1} ms ({})", Doing::from(k as u32), kinds[k].0 as f64 / 1e6, kinds[k].1))
            .collect();
        let longest: Vec<String> = threads
            .iter()
            .take(4)
            .map(|&(ns, i, k)| {
                let thread = SLOT[i].thread.load(Relaxed);
                format!("{thread} \"{}\" {:?} {:.1} ms", name_of(thread), Doing::from(k as u32), ns as f64 / 1e6)
            })
            .collect();
        busy.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let all: u64 = busy.iter().map(|b| b.0).sum();
        let ran: Vec<String> = busy
            .iter()
            .take(8)
            .map(|&(c, id, start)| {
                let name = name_of(id);
                let who = if name.is_empty() { place_of(start) } else { format!("\"{name}\"") };
                format!("{id} {who} {:.1} Mc", c as f64 / 1e6)
            })
            .collect();
        l.said += 1;
        let storage = [STORAGE[0].load(Relaxed), STORAGE[1].load(Relaxed), STORAGE[2].load(Relaxed)];
        tracing::warn!(
            "spike: frame {frame} took {ms:.1} ms (over {limit}; {} of {} frames so far); our threads waited: {}; longest: {}; \
             storage: {} statuses written, slowest {:.1} ms from submission, longest wait for a worker {:.1} ms; \
             slowest status: {}; longest request: {}; \
             cycles in the frame (millions; ~5 a millisecond): all threads {:.0}, most: {}",
            l.said,
            l.frames,
            if by_kind.is_empty() { "nothing noted".into() } else { by_kind.join(", ") },
            if longest.is_empty() { "none".into() } else { longest.join("; ") },
            storage[0],
            storage[1] as f64 / 1e3,
            storage[2] as f64 / 1e3,
            match runs.status {
                Some((us, ahead, Some(by))) => format!(
                    "{:.1} ms, {ahead} reads submitted before it on its queue, written at the end of {by}",
                    us as f64 / 1e3
                ),
                Some((us, ahead, None)) => format!("{:.1} ms, {ahead} reads before it, written at its Submit", us as f64 / 1e3),
                None => "none".into(),
            },
            runs.longest.map_or_else(|| "none".into(), |r| r.to_string()),
            all as f64 / 1e6,
            ran.join("; "),
        );
    }
    // The storage times start again with each present; every 600 presents
    // a line says those of all frames, to set the spike lines against.
    let st = [STORAGE[0].swap(0, Relaxed), STORAGE[1].swap(0, Relaxed), STORAGE[2].swap(0, Relaxed)];
    WINDOW[0].fetch_add(st[0], Relaxed);
    WINDOW[1].fetch_max(st[1], Relaxed);
    WINDOW[2].fetch_max(st[2], Relaxed);
    if st[1] > 20_000 {
        WINDOW[3].fetch_add(1, Relaxed);
    }
    if l.frames % 600 == 0 {
        let w: Vec<u64> = WINDOW.iter().map(|a| a.swap(0, Relaxed)).collect();
        tracing::info!(
            "storage over the last 600 frames: {} statuses written, slowest {:.1} ms from submission, longest wait for a worker {:.1} ms, \
             frames with a status over 20 ms: {}",
            w[0],
            w[1] as f64 / 1e3,
            w[2] as f64 / 1e3,
            w[3]
        );
    }
    l.at = now;
    l.waited = waited;
    l.waits = waits;
}

/// Diagnostics: notes made ([`doing`]) and locks taken ([`took`]) since
/// the last call, all threads: summed from the slots.
#[cfg(feature = "diagnostics")]
pub(crate) fn notes() -> [u64; 2] {
    static LAST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let taken = (TAKEN.load(Relaxed) as usize).min(SLOTS);
    std::array::from_fn(|i| {
        let all: u64 = SLOT[..taken].iter().map(|s| s.counts[i].load(Relaxed)).sum();
        all.saturating_sub(LAST[i].swap(all, Relaxed))
    })
}

/// The thread that last took a lock of [`crate::watch`] (0 the guards', 1
/// the journal's), and when ([`COARSE`]).
pub(crate) static TAKER: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];

/// This thread took lock `which` of [`TAKER`]. Stored only where it
/// changes: a thread that takes the lock again and again within the same
/// tenth of a second reads the line and leaves it shared.
pub(crate) fn took(which: usize) {
    #[cfg(feature = "diagnostics")]
    if let Some(s) = slot() {
        s.counts[1].store(s.counts[1].load(Relaxed) + 1, Relaxed);
    }
    let (thread, at) = (u64::from(thread_id()), coarse());
    if TAKER[which][0].load(Relaxed) != thread {
        TAKER[which][0].store(thread, Relaxed);
    }
    if TAKER[which][1].load(Relaxed) != at {
        TAKER[which][1].store(at, Relaxed);
    }
}

/// The seconds without a new frame after which the stall is said
/// (`LARP_STALL_S`, 20 by default; 0: never).
fn after_s() -> u64 {
    static S: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *S.get_or_init(|| parse_stall_s(std::env::var("LARP_STALL_S").ok().as_deref()))
}

/// `LARP_STALL_S`'s value in seconds, 20 when unset or not a number.
/// Trimmed like the other env numbers: `set LARP_STALL_S=0 && ...` in
/// cmd keeps the space, and a padded `0` must still turn the watcher off.
fn parse_stall_s(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(20)
}

#[cfg(test)]
mod tests {
    use super::parse_stall_s;

    #[test]
    fn parse_stall_s_reads_a_padded_number_and_defaults_to_20() {
        assert_eq!(parse_stall_s(None), 20);
        assert_eq!(parse_stall_s(Some("30")), 30);
        assert_eq!(parse_stall_s(Some(" 30 ")), 30);
        assert_eq!(parse_stall_s(Some("0 ")), 0); // padded 0 still disables: start() checks == 0
        assert_eq!(parse_stall_s(Some("soon")), 20);
        assert_eq!(parse_stall_s(Some("-1")), 20);
    }
}

/// Starts the thread that watches for stalls, once.
pub(crate) fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if after_s() == 0 {
        return;
    }
    ONCE.call_once(|| {
        COARSE.store(now_ms(), Relaxed);
        let _ = std::thread::Builder::new().name("larp-stall".into()).spawn(|| {
            let mut frame = crate::frame::current();
            let mut since = std::time::Instant::now();
            // Said at the time, and once more at three times it (what
            // moved between the two tells a slow wait from a stuck one).
            let mut said = 0;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                COARSE.store(now_ms(), Relaxed);
                crate::host::tick();
                let now = crate::frame::current();
                if now != frame {
                    (frame, since, said) = (now, std::time::Instant::now(), 0);
                    continue;
                }
                let s = since.elapsed().as_secs();
                if (said == 0 && s >= after_s()) || (said == 1 && s >= 3 * after_s()) {
                    said += 1;
                    say(&format!("no frame begun for {s} s (frame {frame})"));
                    if said == 2 {
                        stacks("still no frame");
                    }
                }
            }
        });
    });
}

/// What prints every thread's stack (`larp_loader::dump_stacks`,
/// [`stacks_with`]).
static STACKS: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Keeps `dump` for [`stacks`].
pub(crate) fn stacks_with(dump: fn()) {
    let _ = STACKS.set(dump);
}

/// Every thread's stack, once per run: where each thread waits during a
/// stall (at a lock of ours, the title's, or in the system). At the second
/// report of a stall, three times `LARP_STALL_S` without a frame: a
/// title that has stopped for good says nothing else, and no debugger
/// attaches from outside under Proton. `LARP_STACKS` (diagnostics
/// builds) prints them at set times instead.
fn stacks(why: &str) {
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(dump) = STACKS.get() else { return };
    if DONE.swap(true, Relaxed) {
        return;
    }
    tracing::warn!("stall: {why}; every thread's stack follows (said once)");
    dump();
}

/// The name a thread was given (`SetThreadDescription`), if any.
fn name_of(thread: u32) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: a handle opened and closed here; the description is the
    // system's string, freed with `LocalFree`.
    unsafe {
        let handle = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, thread);
        if handle.is_null() {
            return String::new();
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        let ok = GetThreadDescription(handle, &mut text) >= 0 && !text.is_null();
        let mut name = String::new();
        if ok {
            let mut n = 0;
            while *text.add(n) != 0 && n < 256 {
                n += 1;
            }
            name = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            windows_sys::Win32::Foundation::LocalFree(text.cast());
        }
        CloseHandle(handle);
        name
    }
}

/// Says what every thread with a slot is waiting for, and the locks'
/// state, under `why`.
pub(crate) fn say(why: &str) {
    let now = now_ms();
    let taken = (TAKEN.load(Relaxed) as usize).min(SLOTS);
    let mut lines = Vec::new();
    let mut idle = 0;
    for s in &SLOT[..taken] {
        let what = Doing::from(s.what.load(Relaxed));
        match what {
            Doing::Nothing => continue,
            Doing::Idle => {
                idle += 1;
                continue;
            }
            _ => {}
        }
        let thread = s.thread.load(Relaxed);
        let arg = s.arg.load(Relaxed);
        let at = format!("at {arg:#x}");
        lines.push(format!(
            "thread {thread} \"{}\": {what:?} {at} for {} ms",
            name_of(thread),
            now.saturating_sub(s.since.load(Relaxed))
        ));
    }
    // What waiting queues hold: a title thread may wait for a fence whose
    // signal a queue holds behind a wait (`crate::queue::held_report`).
    let queues = crate::queue::held_report();
    let locks = crate::watch::locks_state();
    let taker = |w: usize| {
        let (t, at) = (TAKER[w][0].load(Relaxed), TAKER[w][1].load(Relaxed));
        format!("last taken by thread {t} \"{}\" {} ms ago", name_of(t as u32), now.saturating_sub(at))
    };
    let head = format!(
        "stall: {why}; {}; {} threads of ours noted a wait ({idle} more idle); guards' lock {} ({}), journal's {} ({}); {}",
        crate::host::submitting_now(),
        lines.len(),
        if locks.0 { "held" } else { "free" },
        taker(0),
        if locks.1 { "held" } else { "free" },
        taker(1),
        locks.2
    );
    // Into a file of its own first (`stalls.log` in `LARP_DATA_DIR`):
    // if what stopped the title is the log itself (a writer that no
    // longer reads the output), the lines below never come out.
    if let Some(dir) = std::env::var_os("LARP_DATA_DIR") {
        use std::io::Write;
        if let Ok(mut file) =
            std::fs::OpenOptions::new().create(true).append(true).open(std::path::Path::new(&dir).join("stalls.log"))
        {
            let _ = writeln!(file, "{head}");
            for line in lines.iter().chain(&queues) {
                let _ = writeln!(file, "  {line}");
            }
        }
    }
    tracing::warn!("{head}");
    for line in lines.iter().chain(&queues) {
        tracing::warn!("  stall: {line}");
    }
}
