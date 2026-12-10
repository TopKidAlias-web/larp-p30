//! Which of the host's processors the title runs on.
//!
//! The console is uniform: eight cores of one kind with two hardware
//! threads each, seven of them the title's, which are the fourteen
//! processors its masks count. The title places its threads by those
//! numbers with `SetThreadGroupAffinity`, its only placement call (the five
//! recording threads share 8 to 12). On the console that only keeps groups
//! of threads apart; it says nothing about which of a host's cores are the
//! better ones, and a host has kinds: cores with a larger shared cache, or
//! cores of a faster class.
//!
//! `LARP_CORES` says what is done:
//! - `fast`, the default: the threads that run the title are bound to the
//!   host's better cores ([`better`]), with the layer's threads that do a
//!   frame's work beside them, and the title's masks are not passed on: the
//!   host's scheduler spreads those threads over those cores. Every other
//!   thread runs on all the processors the process was started with, so
//!   that compiles and writes do not take processors from the title's
//!   threads while the others idle: the layer's pipeline workers, its
//!   writers and watchers, the emulated console units (storage, XMA), and
//!   the host libraries' threads (the host D3D12's, the card driver's, the
//!   host's thread pool). The process itself is not bound: a thread's mask
//!   must lie inside its process's. A new thread starts with its process's
//!   mask, not its creator's (on Windows; Wine's server does the same), so
//!   each thread is bound by itself, before it runs anything of its own:
//!   - the title's main thread first thing (`spawn_main`'s start, [`title_thread`]);
//!   - every thread a title image creates: the title's `CreateThread` is
//!     this module's, which creates it suspended and binds it ([`CreateThread`]);
//!   - the layer's threads that run title code (the task queues' workers,
//!     delayed deliveries and completions, input callbacks, suspend
//!     routines) as each starts ([`title_thread`]);
//!   - the layer's frame threads as each starts (`larp_gpu::on_frame_thread`).
//!
//!   A mask a title image gives a thread with `SetThreadAffinityMask` (the
//!   video library's, for its own threads: one console processor) is not
//!   passed on either ([`SetThreadAffinityMask`]): it would take the thread
//!   off those cores, or put it on one processor of them.
//!
//!   A thread the card driver starts from the host's own side under Proton
//!   is not a Windows thread: it takes its creator's mask (Linux), which is
//!   all of the process's processors unless a bound thread created it. A host
//!   whose cores are all alike to the process binds nothing.
//! - `title`: the process is not bound, and a mask of console processors is
//!   translated: each console processor is one host core, taken in the
//!   host's order, and the thread may run on every hardware thread of the
//!   cores its mask names. (The call as it was put the five recording
//!   threads on two cores and a half on Windows, which numbers a core's two
//!   hardware threads next to each other: the other hardware thread of a
//!   recording thread's core busy for 76 to 84% of its running time, kernel
//!   traces.) A host that cannot give each console processor
//!   a core of its own gets no placement.
//! - `free`: nothing is bound and no mask is passed on.
//!
//! Two switches, off unless set, change that:
//! - `LARP_CORES_EFFICIENT`: the whole process runs on the host's cores of
//!   its slowest kind only (the efficient cores of a hybrid processor),
//!   whatever `LARP_CORES` says: the process's mask is set to them, which
//!   moves every thread it has and every thread it starts there (the host
//!   libraries' too), and the title's masks are not passed on, as in `fast`.
//!   For a host whose faster cores are not to be trusted; it costs speed.
//!   A host whose cores are all alike binds nothing.
//! - `LARP_BACKGROUND_APART`: where the title's threads are bound (`fast`),
//!   the layer's background workers (pipeline compiles once the title
//!   plays, the DirectStorage decompressors, the pipeline blob writer and
//!   the COM reaper) are bound to the process's other processors. Below the
//!   title's threads in priority they still took the other hardware thread
//!   of a core a title thread runs on, which a priority cannot keep: two
//!   hardware threads share one core's units. The host libraries' threads
//!   (the card driver's among them) are left where they are.
#![allow(non_snake_case)]
// Title code calls this through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, OnceLock};

use crate::modules::files::host;
use crate::{HleModule, hle_export};

/// `GROUP_AFFINITY`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GroupAffinity {
    mask: usize,
    group: u16,
    reserved: [u16; 3],
}

/// Processors the console gives a title, numbered from 0.
const CONSOLE_PROCESSORS: usize = 14;

/// Why the host has no core for each console processor.
#[derive(Clone, Copy)]
enum NoCores {
    /// The host would not describe its cores.
    NotTold,
    /// Its processors are in more than one group: a thread's mask names
    /// processors of one group only.
    Groups,
    /// It has this many cores of its fastest kind, fewer than the console
    /// has processors.
    Few(usize),
}

/// The host's cores of its fastest kind in the host's order, as the mask of
/// each core's processors: the first [`CONSOLE_PROCESSORS`] of them, one
/// for each console processor.
fn cores() -> &'static Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    static CORES: OnceLock<Result<[u64; CONSOLE_PROCESSORS], NoCores>> = OnceLock::new();
    CORES.get_or_init(|| {
        let cores = host_cores();
        match &cores {
            Ok(cores) => tracing::info!(
                "thread placement: a console processor is a host core; console processors 0 to {} are the host's \
                 processors {}",
                CONSOLE_PROCESSORS - 1,
                cores.iter().map(|&core| listed(core)).collect::<Vec<_>>().join(", ")
            ),
            Err(why) => tracing::info!(
                "thread placement: the host has no core for each of the console's {CONSOLE_PROCESSORS} processors \
                 ({}); the title's placement of its threads is not passed on",
                match why {
                    NoCores::NotTold => "it would not describe its cores".to_owned(),
                    NoCores::Groups => "its processors are in more than one group".to_owned(),
                    NoCores::Few(cores) => format!("it has {cores} cores of its fastest kind"),
                }
            ),
        }
        cores
    })
}

/// `RelationProcessorCore`.
const CORE: u32 = 0;
/// `RelationCache`.
const CACHE: u32 = 2;

/// The host's description of itself by `relation`
/// (`GetLogicalProcessorInformationEx`): of each entry, its bytes.
fn described(relation: u32) -> Option<Vec<Vec<u8>>> {
    let describe = host!("kernel32.dll", "GetLogicalProcessorInformationEx": extern "system" fn(u32, *mut u8, *mut u32) -> i32);
    let mut len = 0u32;
    describe(relation, std::ptr::null_mut(), &mut len);
    // (In 8-byte words: the entries hold 8-byte masks.)
    let mut words = vec![0u64; (len as usize).div_ceil(8)];
    if len == 0 || describe(relation, words.as_mut_ptr().cast(), &mut len) == 0 {
        return None;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
    let mut entries = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = word(&bytes, at + 4, 4) as usize;
        if size < 8 || at + size > bytes.len() {
            return None;
        }
        if word(&bytes, at, 4) as u32 == relation {
            entries.push(bytes[at..at + size].to_vec());
        }
        at += size;
    }
    Some(entries)
}

/// The `n` bytes of `bytes` at `at` as a number.
fn word(bytes: &[u8], at: usize, n: usize) -> u64 {
    bytes[at..at + n].iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b))
}

/// The host's cores: of each, its efficiency class and its processors.
fn classed_cores() -> Result<Vec<(u8, u64)>, NoCores> {
    /// A `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` of a core with one group:
    /// relationship and size, flags, efficiency class, 20 reserved bytes,
    /// the group count at 30, the group's mask at 32 and its number at 40.
    const ENTRY: usize = 48;
    let mut found = Vec::new();
    for entry in described(CORE).ok_or(NoCores::NotTold)? {
        if entry.len() < ENTRY {
            return Err(NoCores::NotTold);
        }
        if word(&entry, 30, 2) != 1 || word(&entry, 40, 2) != 0 {
            return Err(NoCores::Groups);
        }
        found.push((entry[9], word(&entry, 32, 8)));
    }
    Ok(found)
}

/// The processors under the largest L3 cache(s), restricted to the fastest core class.
///
/// On symmetric multi-CCD CPUs, equally sized L3 domains would otherwise be
/// unioned and disable `fast` placement. Pick the lowest-numbered domain only
/// when it can provide all console processors; otherwise preserve the union.
fn largest_cache_mask(caches: &[(u64, u64)], fast: u64) -> u64 {
    let largest = caches
        .iter()
        .filter(|(_, mask)| *mask & fast != 0)
        .map(|(size, _)| *size)
        .max();
    let Some(largest) = largest else {
        return 0;
    };
    let mut masks: Vec<u64> = caches
        .iter()
        .filter(|(size, mask)| *size == largest && *mask & fast != 0)
        .map(|(_, mask)| *mask & fast)
        .collect();
    masks.sort_unstable();
    masks.dedup();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() > 1
        && let Some(mask) = masks
            .iter()
            .copied()
            .find(|mask| mask.count_ones() >= CONSOLE_PROCESSORS as u32)
    {
        return mask;
    }
    masks.into_iter().fold(0, |all, mask| all | mask)
}

/// The host's better cores, as a mask of their processors: of its cores of
/// the fastest class, those under the largest third-level cache where cache
/// sizes differ, or one sufficiently large domain when equal-sized L3 caches
/// span multiple CCDs; otherwise all of that class. `None` where the host
/// does not describe its cores or has several processor groups.
fn better() -> Option<u64> {
    /// A cache's entry: its level at 8, its size at 12, its processors'
    /// mask at 40 and their group at 48.
    const ENTRY: usize = 56;
    let cores = classed_cores().ok()?;
    let fastest = cores.iter().map(|core| core.0).max()?;
    let fast = cores.iter().filter(|core| core.0 == fastest).fold(0, |all, core| all | core.1);
    // (size, the processors under it) of each third-level cache over them.
    let caches: Vec<(u64, u64)> = described(CACHE)
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry.len() >= ENTRY && entry[8] == 3 && word(entry, 48, 2) == 0)
        .map(|entry| (word(entry, 12, 4), word(entry, 40, 8)))
        .filter(|cache| cache.1 & fast != 0)
        .collect();
    let under = largest_cache_mask(&caches, fast);
    Some(if under & fast != 0 { under & fast } else { fast })
}

/// Whether the process runs on its host's slowest cores only
/// (`LARP_CORES_EFFICIENT`, the module's text), read once.
fn efficient_only() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_CORES_EFFICIENT"))
}

/// The processors of the host's cores of its slowest class, where it has
/// more than one class; `None` otherwise or where it does not describe its
/// cores in one group.
fn slowest() -> Option<u64> {
    slowest_of(&classed_cores().ok()?)
}

/// [`slowest`] of the cores `cores` (efficiency class, processors).
fn slowest_of(cores: &[(u8, u64)]) -> Option<u64> {
    let lowest = cores.iter().map(|core| core.0).min()?;
    let highest = cores.iter().map(|core| core.0).max()?;
    (lowest != highest).then(|| cores.iter().filter(|core| core.0 == lowest).fold(0, |all, core| all | core.1))
}

/// What `LARP_CORES` asks for (the module's text).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Fast,
    Title,
    Free,
}

/// The mode, read when first asked ([`start`]).
fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = parse_mode(std::env::var_os("LARP_CORES").as_deref());
        if mode == Mode::Free {
            tracing::info!("thread placement: LARP_CORES=free; nothing is bound");
        }
        mode
    })
}

/// `LARP_CORES` (`fast`, `title` or `free`), as [`larp_core::switch::word`]
/// reads it: anything else is [`Mode::Fast`].
fn parse_mode(value: Option<&std::ffi::OsStr>) -> Mode {
    match larp_core::switch::word_in("LARP_CORES", value, &["fast", "title", "free"]) {
        Some("title") => Mode::Title,
        Some("free") => Mode::Free,
        _ => Mode::Fast,
    }
}

/// Reads the mode and, in [`Mode::Fast`], which processors threads are
/// bound to, and has the layer's frame threads bound as they start. Called
/// once, before any title code runs.
pub fn start() {
    if bound_to().is_some() {
        larp_gpu::on_frame_thread(frame_thread);
        #[cfg(feature = "diagnostics")]
        larp_gpu::on_report(report);
    }
    if background_mask().is_some() {
        larp_gpu::on_background_thread(background_thread);
    }
}

/// The processors the title's threads and the layer's frame threads are
/// bound to (the module's text): in [`Mode::Fast`] the host's better cores
/// within the process's processors, where they are fewer than those;
/// otherwise none, and nothing is bound.
fn bound_to() -> Option<usize> {
    static BOUND: OnceLock<Option<usize>> = OnceLock::new();
    *BOUND.get_or_init(|| {
        if efficient_only() {
            efficient()
        } else if mode() == Mode::Fast {
            chosen()
        } else {
            None
        }
    })
}

/// The process's processors as it was started (`GetProcessAffinityMask`),
/// before [`efficient`] changes them; `None` where the host would not say.
fn process_processors() -> Option<u64> {
    static ALLOWED: OnceLock<Option<u64>> = OnceLock::new();
    *ALLOWED.get_or_init(|| {
        let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
        let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
        let (mut allowed, mut system) = (0usize, 0usize);
        (get(process, &mut allowed, &mut system) != 0).then_some(allowed as u64)
    })
}

/// [`bound_to`] under `LARP_CORES_EFFICIENT`: the process's processors set
/// to the host's slowest cores among them (the module's text), and those.
fn efficient() -> Option<usize> {
    let Some(allowed) = process_processors() else {
        tracing::warn!("thread placement: the host would not say the process's processors; nothing is bound");
        return None;
    };
    let wanted = slowest().unwrap_or(0) & allowed;
    if wanted == 0 || wanted == allowed {
        tracing::info!(
            processors = listed(allowed),
            "thread placement: LARP_CORES_EFFICIENT, but the process has no cores of a slower kind; nothing is bound"
        );
        return None;
    }
    let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
    let set = host!("kernel32.dll", "SetProcessAffinityMask": extern "system" fn(*mut c_void, usize) -> i32);
    if set(process, wanted as usize) == 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "thread placement: LARP_CORES_EFFICIENT, but the host refused the process's mask; nothing is bound"
        );
        return None;
    }
    tracing::info!(
        bound = listed(wanted),
        left = listed(allowed & !wanted),
        "thread placement: LARP_CORES_EFFICIENT: the process and all of its threads run on the host's slowest cores only; \
         the title's own masks are not passed on"
    );
    Some(wanted as usize)
}

/// The processors the layer's background workers are bound to under
/// `LARP_BACKGROUND_APART` (the module's text): the process's that the
/// title's threads are not bound to. `None` when the switch is off, when
/// nothing is bound, or no processor is left.
fn background_mask() -> Option<usize> {
    static APART: OnceLock<Option<usize>> = OnceLock::new();
    *APART.get_or_init(|| {
        if !larp_core::switch::on("LARP_BACKGROUND_APART") {
            return None;
        }
        if efficient_only() {
            // (Every thread is on the slowest cores already; the others are
            // outside the process's processors now.)
            tracing::info!("thread placement: LARP_BACKGROUND_APART is not used under LARP_CORES_EFFICIENT");
            return None;
        }
        let (Some(bound), Some(allowed)) = (bound_to(), process_processors()) else {
            tracing::info!("thread placement: LARP_BACKGROUND_APART, but the title's threads are not bound; nothing more is bound");
            return None;
        };
        let rest = apart_from(allowed, bound as u64);
        match rest {
            Some(rest) => tracing::info!(
                background = listed(rest),
                title = listed(bound as u64),
                "thread placement: LARP_BACKGROUND_APART: the layer's background workers (pipeline compiles once the \
                 title plays, DirectStorage decompression, the blob writer, the reaper) run apart from the title's threads"
            ),
            None => tracing::info!(
                "thread placement: LARP_BACKGROUND_APART, but no processor is left beside the title's; nothing more is bound"
            ),
        }
        rest.map(|rest| rest as usize)
    })
}

/// The processors of `allowed` outside `bound`, if any.
fn apart_from(allowed: u64, bound: u64) -> Option<u64> {
    let rest = allowed & !bound;
    (rest != 0).then_some(rest)
}

/// Places the calling thread, one of the layer's background workers:
/// apart from the title's processors (`apart`), or on all of the process's.
/// Nothing unless [`background_mask`] has processors.
pub fn background_thread(apart: bool) {
    let Some(rest) = background_mask() else { return };
    let mask = if apart { rest as u64 } else { process_processors().unwrap_or(rest as u64) };
    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
    if set(current_thread(), mask as usize) == 0 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "thread placement: the host refused to place a background worker; it runs where it was"
            )
        });
    }
}

fn chosen() -> Option<usize> {
    let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
    let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
    let (mut allowed, mut system) = (0usize, 0usize);
    if get(process, &mut allowed, &mut system) == 0 {
        tracing::warn!("thread placement: the host would not say the process's processors; nothing is bound");
        return None;
    }
    let Some(better) = better() else {
        tracing::info!("thread placement: the host does not describe its cores in one group; nothing is bound");
        return None;
    };
    // (Inside what the process was started with.)
    let wanted = better & allowed as u64;
    if wanted == 0 || wanted == allowed as u64 {
        tracing::info!(
            processors = listed(allowed as u64),
            "thread placement: the host's cores are all alike to the process; nothing is bound"
        );
        return None;
    }
    tracing::info!(
        bound = listed(wanted),
        free = listed(allowed as u64),
        "thread placement: the title's threads and the layer's frame threads are bound to the host's better cores \
         as each starts; every other thread (pipeline compiles, the layer's writers, storage and XMA, the host \
         libraries' threads) runs on all of the process's processors"
    );
    Some(wanted as usize)
}

/// Whose a bound thread is.
#[derive(Clone, Copy)]
enum Side {
    Title,
    Layer,
}

/// Threads bound so far: the title's, the layer's frame threads; and binds
/// the host refused.
static BOUND_THREADS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Binds `thread` to [`bound_to`]'s processors, if any.
fn bind(thread: *mut c_void, side: Side) {
    let Some(mask) = bound_to() else { return };
    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
    if set(thread, mask) == 0 {
        if BOUND_THREADS[2].fetch_add(1, Relaxed) == 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "thread placement: the host refused to bind a thread; it runs on all of the process's processors"
            );
        }
        return;
    }
    BOUND_THREADS[side as usize].fetch_add(1, Relaxed);
}

fn current_thread() -> *mut c_void {
    host!("kernel32.dll", "GetCurrentThread": extern "system" fn() -> *mut c_void)()
}

/// Binds the calling thread, one that runs title code, where the title's
/// threads run (the module's text). Called first by such a thread.
pub fn title_thread() {
    bind(current_thread(), Side::Title);
}

/// [`title_thread`] for a thread of the layer's that does a frame's work
/// (`larp_gpu::on_frame_thread`).
fn frame_thread() {
    bind(current_thread(), Side::Layer);
}

/// The report's line, when threads were bound since the last one.
#[cfg(feature = "diagnostics")]
fn report() {
    static SAID: Mutex<[u64; 3]> = Mutex::new([0; 3]);
    let now: [u64; 3] = std::array::from_fn(|i| BOUND_THREADS[i].load(Relaxed));
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if *said == now {
        return;
    }
    *said = now;
    tracing::debug!(
        "thread placement: bound to the better cores so far: {} title threads, {} of the layer's frame threads; \
         {} binds refused",
        now[0],
        now[1],
        now[2]
    );
}

/// `CREATE_SUSPENDED`.
const CREATE_SUSPENDED: u32 = 4;

/// A title image's new thread, bound where the title's threads run (the
/// module's text) before it runs: created suspended, bound, then let go
/// unless the title asked for it suspended.
pub extern "system" fn CreateThread(
    attributes: *const c_void,
    stack: usize,
    start: *const c_void,
    parameter: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> *mut c_void {
    let create = host!("kernel32.dll", "CreateThread": extern "system" fn(*const c_void, usize, *const c_void, *mut c_void, u32, *mut u32) -> *mut c_void);
    if bound_to().is_none() {
        return create(attributes, stack, start, parameter, flags, id);
    }
    let thread = create(attributes, stack, start, parameter, flags | CREATE_SUSPENDED, id);
    if thread.is_null() {
        return thread;
    }
    bind(thread, Side::Title);
    if flags & CREATE_SUSPENDED == 0 {
        host!("kernel32.dll", "ResumeThread": extern "system" fn(*mut c_void) -> u32)(thread);
    }
    thread
}

/// A title image's mask for a thread: in [`Mode::Fast`] not passed on (the
/// module's text; the answer is the mask the thread is taken to have, the
/// better cores); in the other modes the host's call as it is.
pub extern "system" fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize {
    static SAID: std::sync::Once = std::sync::Once::new();
    match bound_to() {
        Some(bound) => {
            SAID.call_once(|| {
                tracing::debug!(
                    asked = listed(mask as u64),
                    "thread placement: a title image places a thread with SetThreadAffinityMask; not passed on"
                )
            });
            bound
        }
        None => {
            // (A mask of the title's own for a thread: no turn touches it.)
            let mut turns = turns::placing();
            if let Some(turns) = &mut turns {
                turns.placed(thread, GroupAffinity { mask, group: 0, reserved: [0; 3] }, None);
            }
            host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize)(thread, mask)
        }
    }
}

fn host_cores() -> Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    // (efficiency class, the core's processors)
    let found = classed_cores()?;
    // On a host with two kinds of core, the faster kind (the higher class).
    let fastest = found.iter().map(|core| core.0).max().ok_or(NoCores::NotTold)?;
    let mut masks: Vec<u64> = found.iter().filter(|core| core.0 == fastest && core.1 != 0).map(|core| core.1).collect();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() < CONSOLE_PROCESSORS {
        return Err(NoCores::Few(masks.len()));
    }
    let cores: [u64; CONSOLE_PROCESSORS] = std::array::from_fn(|k| masks[k]);
    if recording_cache()
        && let Some(better) = better()
    {
        let moved = recording_first(cores, better);
        if moved != cores {
            tracing::info!(
                "thread placement: LARP_CORES_RECORDING_CACHE: console processors {RECORDING}-{} (the title's list \
                 recording threads) on the host's cores with the larger cache first",
                CONSOLE_PROCESSORS - 1
            );
        }
        return Ok(moved);
    }
    Ok(cores)
}

/// The first console processor of those the title's list-recording threads
/// are placed on (8 to 13).
const RECORDING: usize = 8;

/// `LARP_CORES_RECORDING_CACHE` (on unless `0`/`off`), under `LARP_CORES=title`:
/// the console processors the title's list-recording threads run on are the
/// host's cores under the larger L3 cache.
///
/// L22's capture (4 s, 9950X3D: processors 0-15 under the 96 MB L3, 16-31
/// under 32 MB): the eight threads recording lists (`draw::State::bind`,
/// `list::with_state`) ran 0% of their 16,289 samples on the larger cache,
/// the title's other threads 59%: console processors 8-13 are the host's
/// cores 8-13, all on the second die. L20's wake chain put those threads in
/// front of 40% of the card's idle waiting for the CPU. Same CPU, same
/// split (recording threads on the larger cache, the others beside them):
/// pasamert24/larp `pr-cores-split` 2cbf5e7, issue #3712, 20.6 -> 18.1 ms a
/// frame at 7.5-10k draws.
fn recording_cache() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("LARP_CORES_RECORDING_CACHE").map(|v| v.trim().to_ascii_lowercase()).as_deref(),
            Ok("0" | "off" | "false" | "no")
        )
    })
}

/// `cores` (one host core per console processor, in the host's order) with
/// the console processors from [`RECORDING`] on the first cores whose
/// processors are all in `better`, and the others on the rest in order.
/// Unchanged where `better` holds too few of them, or all of them.
fn recording_first(cores: [u64; CONSOLE_PROCESSORS], better: u64) -> [u64; CONSOLE_PROCESSORS] {
    let want = CONSOLE_PROCESSORS - RECORDING;
    let (big, rest): (Vec<u64>, Vec<u64>) = cores.iter().partition(|&&core| core & better == core);
    if big.len() < want || big.len() == CONSOLE_PROCESSORS {
        return cores;
    }
    let mut order = big[..want].to_vec();
    let others: Vec<u64> = big[want..].iter().chain(rest.iter()).copied().collect();
    let mut out = cores;
    for (k, slot) in out.iter_mut().enumerate() {
        *slot = if k >= RECORDING { order.remove(0) } else { others[k] };
    }
    out
}

/// The processors of `mask` as text: "8-12", "0-7, 13".
fn listed(mask: u64) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    while n < 64 {
        if mask >> n & 1 == 0 {
            n += 1;
            continue;
        }
        let first = n;
        while n < 64 && mask >> n & 1 == 1 {
            n += 1;
        }
        out.push(if n - 1 == first { format!("{first}") } else { format!("{first}-{}", n - 1) });
    }
    out.join(", ")
}

/// What the layer does with a mask the title places a thread with, in
/// [`Mode::Title`].
enum Placed {
    /// A mask of console processors: these host processors.
    Host(u64),
    /// A mask of console processors on a host with no core for each: the
    /// thread is not placed.
    Dropped,
    /// Not console processors (no processor, or one past the console's:
    /// the title's mask of "all", which it makes from the host's own
    /// count): to the host as it is.
    AsItIs,
}

fn placed(mask: u64) -> Placed {
    if mask == 0 || mask >> CONSOLE_PROCESSORS != 0 {
        return Placed::AsItIs;
    }
    match cores() {
        Ok(cores) => Placed::Host(with_spare(
            mask,
            (0..CONSOLE_PROCESSORS).filter(|k| mask >> k & 1 == 1).fold(0, |host, k| host | cores[k]),
            spare_cores(),
        )),
        Err(_) => Placed::Dropped,
    }
}

/// `LARP_CORES_SPARE` (off unless set), under `LARP_CORES=title`: a thread
/// the title places on two or more of console processors 0 to 7 (its job
/// workers' group) may also run on the host's cores of the fastest kind
/// that no console processor is given ([`spare_cores`]; on a 16-core host,
/// the last two).
///
/// L29's aim-and-flick capture (9950X3D, 17 s): the title's eight job
/// threads ran only on console processors 0-7 (host processors 12-27); each
/// ran 16-20 ms a frame with the other hardware thread of its core busy for
/// 24-66% of that time, two thirds of it with another job thread, while
/// host processors 28-31 sat 79-84% idle. A placement only: no thread does
/// other work, and every mask still holds every processor it held.
///
/// Named in `LARP_AB`, it turns while the title runs: the threads so placed
/// are placed again at each turn ([`turns`]), with exactly the mask the
/// other side gives them.
fn spare_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    ON.get_or_init(|| {
        let on = larp_core::switch::on("LARP_CORES_SPARE");
        if on || turns::named() {
            tracing::info!(
                turns = turns::named(),
                "thread placement: LARP_CORES_SPARE: the title's threads placed on two or more of console processors \
                 0-7 may also run on the host's processors {}",
                spare_cores().map(listed).unwrap_or_else(|| "(none)".into())
            );
        }
        on
    });
    SPARE.on()
}

static SPARE: larp_core::live::Live = larp_core::live::Live::new("LARP_CORES_SPARE");

/// `LARP_CORES_SPARE` turned while the title runs (`LARP_AB`).
///
/// Flip class: clean. What a thread may run on is all that changes, the
/// host takes a new mask for a running thread at any moment, and the mask
/// put back is the very one the other side gives; no thread's work,
/// priority or order changes. Every thread placed with a mask the spare
/// cores join is kept by a handle of our own, so its number cannot pass to
/// another thread; a watcher asks the switch ten times a second and places
/// them at a turn. One lock spans a placement and its note, so a placement
/// of the title's that meets a turn ends on the side the switch has.
mod turns {
    use super::{GroupAffinity, SPARE, host, spare_cores};
    use std::ffi::c_void;
    use std::sync::{Mutex, MutexGuard, Once, OnceLock};

    /// A thread kept: our handle of it, its number, the group it was placed
    /// with, the mask without the spare cores.
    struct Kept {
        thread: usize,
        id: u32,
        place: GroupAffinity,
        plain: u64,
    }

    static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

    /// Whether `LARP_AB` names the switch.
    pub(super) fn named() -> bool {
        static NAMED: OnceLock<bool> = OnceLock::new();
        *NAMED.get_or_init(|| {
            std::env::var("LARP_AB").is_ok_and(|v| v.split(',').any(|n| n.trim() == "LARP_CORES_SPARE"))
        })
    }

    /// The mask of a thread whose own is `plain`, on the side `on`.
    pub(super) fn mask(plain: u64, spare: u64, on: bool) -> u64 {
        if on { plain | spare } else { plain }
    }

    /// Held by a placement of the title's from before it asks the switch
    /// until the thread is noted.
    pub(super) struct Placing(MutexGuard<'static, Vec<Kept>>);

    pub(super) fn placing() -> Option<Placing> {
        named().then(|| Placing(KEPT.lock().unwrap_or_else(|e| e.into_inner())))
    }

    impl Placing {
        /// `thread` was placed as `place` says; `plain`: its mask without
        /// the spare cores if they join it, else none.
        pub(super) fn placed(&mut self, thread: *mut c_void, place: GroupAffinity, plain: Option<u64>) {
            let id = host!("kernel32.dll", "GetThreadId": extern "system" fn(*mut c_void) -> u32)(thread);
            if id == 0 {
                return;
            }
            let at = self.0.iter().position(|k| k.id == id);
            match (at, plain) {
                (Some(at), Some(plain)) => (self.0[at].place, self.0[at].plain) = (place, plain),
                (Some(at), None) => {
                    let kept = self.0.swap_remove(at);
                    host!("kernel32.dll", "CloseHandle": extern "system" fn(*mut c_void) -> i32)(kept.thread as *mut c_void);
                }
                (None, Some(plain)) => {
                    let Some(thread) = own(thread) else { return };
                    self.0.push(Kept { thread, id, place, plain });
                    static WATCH: Once = Once::new();
                    WATCH.call_once(watch);
                }
                (None, None) => {}
            }
        }
    }

    /// A handle of our own to `thread`.
    fn own(thread: *mut c_void) -> Option<usize> {
        let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
        let mut ours: *mut c_void = std::ptr::null_mut();
        const SAME_ACCESS: u32 = 2;
        let done = host!("kernel32.dll", "DuplicateHandle": extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut *mut c_void, u32, i32, u32) -> i32)(
            process, thread, process, &mut ours, 0, 0, SAME_ACCESS,
        );
        (done != 0 && !ours.is_null()).then_some(ours as usize)
    }

    fn watch() {
        let watcher = std::thread::Builder::new().name("larp-placement".into()).spawn(|| {
            let mut was = None;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
                let on = SPARE.on();
                if was == Some(on) {
                    continue;
                }
                was = Some(on);
                let set = host!("kernel32.dll", "SetThreadGroupAffinity": extern "system" fn(*mut c_void, *const GroupAffinity, *mut GroupAffinity) -> i32);
                let spare = spare_cores().unwrap_or(0);
                let mut done = 0;
                for k in kept.iter() {
                    let place = GroupAffinity { mask: mask(k.plain, spare, on) as usize, ..k.place };
                    done += usize::from(set(k.thread as *mut c_void, &place, std::ptr::null_mut()) != 0);
                }
                tracing::info!(
                    on,
                    threads = kept.len(),
                    done,
                    "thread placement: LARP_CORES_SPARE turned: the title's job threads placed again"
                );
            }
        });
        if watcher.is_err() {
            tracing::warn!("thread placement: no thread to turn LARP_CORES_SPARE with; it stays as it is");
        }
    }
}

/// The processors of the host's cores of its fastest kind that no console
/// processor is given, when [`spare_on`]; `None` otherwise or where there are
/// none.
fn spare_cores() -> Option<u64> {
    static SPARE: OnceLock<Option<u64>> = OnceLock::new();
    *SPARE.get_or_init(|| {
        if !larp_core::switch::on("LARP_CORES_SPARE") && !turns::named() {
            return None;
        }
        let given = cores().as_ref().ok()?.iter().fold(0, |all, core| all | core);
        let found = classed_cores().ok()?;
        let fastest = found.iter().map(|core| core.0).max()?;
        let spare = found.iter().filter(|core| core.0 == fastest).fold(0, |all, core| all | core.1) & !given;
        (spare != 0).then_some(spare)
    })
}

/// The host processors for a title mask `console` already translated to
/// `host`: with `spare` added where the mask names two or more of console
/// processors 0 to [`RECORDING`] - 1 (the module's text at [`spare_on`]).
fn with_spare(console: u64, host: u64, spare: Option<u64>) -> u64 {
    match spare {
        Some(spare) if spare_joins(console) && spare_on() => host | spare,
        _ => host,
    }
}

/// Whether the spare cores join a thread the title places on `console`.
fn spare_joins(console: u64) -> bool {
    console >> CONSOLE_PROCESSORS == 0 && (console & ((1u64 << RECORDING) - 1)).count_ones() >= 2
}

/// Says each mask of console processors the title places threads with once,
/// with what became of it.
fn said(mask: u64, host: Option<u64>, done: bool) {
    static SAID: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.contains(&mask) {
        return;
    }
    said.push(mask);
    match host {
        Some(host) => tracing::debug!(
            console = listed(mask),
            host = listed(host),
            accepted = done,
            "thread placement: the title places a thread on console processors; it runs on the host's"
        ),
        None => tracing::debug!(console = listed(mask), "thread placement: the title places a thread on console processors; not passed on"),
    }
}

/// The title's placement of a thread: not passed on, or translated from the
/// console's processors to the host's, by the mode (the module's text).
pub extern "system" fn SetThreadGroupAffinity(
    thread: *mut c_void,
    affinity: *const GroupAffinity,
    previous: *mut GroupAffinity,
) -> i32 {
    let set = host!("kernel32.dll", "SetThreadGroupAffinity": extern "system" fn(*mut c_void, *const GroupAffinity, *mut GroupAffinity) -> i32);
    if affinity.is_null() {
        return set(thread, affinity, previous);
    }
    // SAFETY: the title passes a `GROUP_AFFINITY`.
    let asked = unsafe { affinity.read_unaligned() };
    // (With the switch in `LARP_AB`: from here until the thread is noted.)
    let mut turns = turns::placing();
    let placed = if mode() == Mode::Title && !efficient_only() { placed(asked.mask as u64) } else { Placed::Dropped };
    match placed {
        Placed::AsItIs => {
            if let Some(turns) = &mut turns {
                turns.placed(thread, asked, None);
            }
            set(thread, affinity, previous)
        }
        Placed::Host(mask) => {
            // (The group as the title has it: it reads the thread's own
            // first, and the cores are all of group 0.)
            let host = GroupAffinity { mask: mask as usize, ..asked };
            let done = set(thread, &host, previous);
            if let Some(turns) = &mut turns
                && done != 0
            {
                let spare = spare_cores().filter(|_| spare_joins(asked.mask as u64));
                turns.placed(thread, host, spare.map(|spare| mask & !spare));
            }
            said(asked.mask as u64, Some(mask), done != 0);
            done
        }
        Placed::Dropped => {
            said(asked.mask as u64, None, true);
            if previous.is_null() {
                return 1;
            }
            // What the thread has, as the call would have told it.
            let get = host!("kernel32.dll", "GetThreadGroupAffinity": extern "system" fn(*mut c_void, *mut GroupAffinity) -> i32);
            get(thread, previous)
        }
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "placement",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports: vec![hle_export!(SetThreadGroupAffinity), hle_export!(SetThreadAffinityMask), hle_export!(CreateThread)],
    }
}

#[cfg(test)]
mod tests {
    use super::{CONSOLE_PROCESSORS, Mode, apart_from, largest_cache_mask, parse_mode, recording_first, slowest_of, with_spare};

    #[test]
    fn spare_cores_join_only_masks_of_two_or_more_job_processors() {
        // (Off unless LARP_CORES_SPARE is set: the test process sets it.)
        // SAFETY: tests in this module do not read the variable elsewhere.
        unsafe { std::env::set_var("LARP_CORES_SPARE", "1") };
        let spare = Some(0xf000_0000u64);
        // Two job processors: the spare cores join.
        assert_eq!(with_spare(0b11, 0x000f_0000, spare), 0xf00f_0000);
        // All of 0-7: joins; every processor it held is kept.
        assert_eq!(with_spare(0xff, 0x0fff_f000, spare), 0xffff_f000);
        // One job processor: unchanged.
        assert_eq!(with_spare(0b100, 0x0003_0000, spare), 0x0003_0000);
        // Recording processors only (8-13): unchanged.
        assert_eq!(with_spare(0x3f00, 0x0000_0fff, spare), 0x0000_0fff);
        // One job processor and recording ones: unchanged.
        assert_eq!(with_spare(0x3f01, 0x0000_3fff, spare), 0x0000_3fff);
        // No spare cores: unchanged.
        assert_eq!(with_spare(0xff, 0x0fff_f000, None), 0x0fff_f000);
    }

    #[test]
    fn a_turn_of_the_spare_cores_puts_back_the_very_mask() {
        let (plain, spare) = (0x0fff_f000u64, 0xf000_0000u64);
        let on = super::turns::mask(plain, spare, true);
        assert_eq!(on, 0xffff_f000);
        assert_eq!(on & !spare, plain, "what is kept as the thread's own when it is placed with the switch on");
        assert_eq!(super::turns::mask(on & !spare, spare, false), plain);
        // The title's mask of all, and one past the console's: not ours.
        assert!(!super::spare_joins(0xffff_ffff));
        assert!(super::spare_joins(0xff));
        assert!(!super::spare_joins(0x3f01));
    }

    #[test]
    fn recording_processors_go_to_the_larger_cache() {
        // A 9950X3D: cores of two processors each, 0-15 under the larger L3.
        let cores: [u64; CONSOLE_PROCESSORS] = std::array::from_fn(|k| 0b11 << (2 * k));
        let moved = recording_first(cores, 0xffff);
        for k in 8..CONSOLE_PROCESSORS {
            assert_eq!(moved[k] & 0xffff, moved[k], "console {k} on the larger cache");
        }
        // Every core used once.
        let mut all: Vec<u64> = moved.to_vec();
        all.sort_unstable();
        let mut want: Vec<u64> = cores.to_vec();
        want.sort_unstable();
        assert_eq!(all, want);
        assert_eq!(moved[8], cores[0]);
        assert_eq!(moved[0], cores[6]);
        assert_eq!(moved[2], cores[8]);
        // No larger cache, or too little of it: as it was.
        assert_eq!(recording_first(cores, u64::MAX), cores);
        assert_eq!(recording_first(cores, 0b1111), cores);
    }

    use std::ffi::OsStr;

    #[test]
    fn cores_mode_reads_each_word_whatever_its_case() {
        let mode = |v: &str| parse_mode(Some(OsStr::new(v)));
        assert_eq!(parse_mode(None), Mode::Fast, "unset");
        assert_eq!(mode("fast"), Mode::Fast);
        assert_eq!(mode("title"), Mode::Title);
        assert_eq!(mode("free"), Mode::Free);
        assert_eq!(mode("FREE"), Mode::Free);
        assert_eq!(mode(" Title\r"), Mode::Title);
    }

    #[test]
    fn cores_mode_reads_empty_and_other_values_as_fast() {
        let mode = |v: &str| parse_mode(Some(OsStr::new(v)));
        for value in ["", " ", "fre", "freely", "1"] {
            assert_eq!(mode(value), Mode::Fast, "{value:?}");
        }
    }

    #[test]
    fn symmetric_l3_domains_choose_one_console_sized_domain() {
        let first = 0xffff;
        let second = 0xffff_0000;
        assert_eq!(
            largest_cache_mask(&[(32, second), (32, first)], first | second),
            first
        );
    }

    #[test]
    fn symmetric_l3_domains_smaller_than_console_keep_the_union() {
        let first = 0x0fff;
        let second = 0x0fff_0000;
        assert_eq!(
            largest_cache_mask(&[(32, first), (32, second)], first | second),
            first | second
        );
    }

    #[test]
    fn symmetric_l3_tie_uses_the_exact_console_processor_threshold() {
        let fourteen = (1u64 << CONSOLE_PROCESSORS) - 1;
        let second_fourteen = fourteen << 16;
        assert_eq!(
            largest_cache_mask(
                &[(32, second_fourteen), (32, fourteen)],
                fourteen | second_fourteen
            ),
            fourteen
        );

        let thirteen = (1u64 << (CONSOLE_PROCESSORS - 1)) - 1;
        let second_thirteen = thirteen << 16;
        assert_eq!(
            largest_cache_mask(
                &[(32, second_thirteen), (32, thirteen)],
                thirteen | second_thirteen
            ),
            thirteen | second_thirteen
        );
    }

    #[test]
    fn unequal_l3_sizes_keep_the_largest_domain() {
        let first = 0xffff;
        let second = 0xffff_0000;
        assert_eq!(
            largest_cache_mask(&[(32, first), (96, second)], first | second),
            second
        );
    }

    #[test]
    fn a_single_largest_l3_domain_keeps_existing_selection() {
        let larger_cache = 0x0fff;
        let smaller_cache = 0xffff_0000;
        assert_eq!(
            largest_cache_mask(
                &[(96, larger_cache), (32, smaller_cache)],
                larger_cache | smaller_cache
            ),
            larger_cache
        );
    }

    #[test]
    fn selected_l3_mask_is_limited_to_the_fastest_class() {
        let first = 0xffff;
        let fastest = 0x00ff;
        assert_eq!(largest_cache_mask(&[(96, first)], fastest), fastest);
    }

    /// An i9-14900K as Windows describes it: eight faster cores of two
    /// hardware threads (0 to 15, class 1), sixteen efficient ones (16 to
    /// 31, class 0).
    fn raptor_lake() -> Vec<(u8, u64)> {
        let fast = (0..8).map(|core| (1u8, 0b11u64 << (2 * core)));
        let efficient = (16..32).map(|processor| (0u8, 1u64 << processor));
        fast.chain(efficient).collect()
    }

    #[test]
    fn the_slowest_cores_of_a_hybrid_host_are_its_efficient_ones() {
        assert_eq!(slowest_of(&raptor_lake()), Some(0xffff_0000));
    }

    #[test]
    fn a_host_of_one_kind_of_core_has_no_slowest() {
        let alike: Vec<(u8, u64)> = (0..8).map(|core| (0u8, 0b11u64 << (2 * core))).collect();
        assert_eq!(slowest_of(&alike), None);
        assert_eq!(slowest_of(&[]), None);
    }

    #[test]
    fn background_workers_take_the_processors_the_title_does_not() {
        assert_eq!(apart_from(0xffff_ffff, 0xffff), Some(0xffff_0000));
        assert_eq!(apart_from(0xffff, 0xffff), None, "nothing left");
        assert_eq!(apart_from(0x00ff_ffff, 0xffff), Some(0x00ff_0000), "inside the process's processors only");
    }

    #[test]
    fn no_l3_cache_data_returns_an_empty_mask() {
        assert_eq!(largest_cache_mask(&[], u64::MAX), 0);
    }
}
