//! The title's render phases on its recording threads: how long each takes
//! (`LARP_PHASE_LOG`), and the two longest of a frame taken first
//! (`LARP_PHASE_ORDER`, may turn while the title runs).
//!
//! The title's render thread hands a run of phases to its recording threads
//! (five, or what `LARP_SUBRENDER_WORKERS` asks) through one first-in
//! first-out queue, waits for the jobs in the run's order and sends each
//! one's list in that order (`larp_game::hooks::PhaseQueue`). A long phase
//! that stands far back in the list is begun last, and the render thread and
//! the card then wait for the one thread that records it. With the switch, a
//! recording thread about to take a job first has the longest queued one
//! moved to the front, twice a frame at most: which thread records a phase,
//! and when, is the only thing that changes. The lists are sent in the
//! title's order as before, and any two phases of a run already record side
//! by side.
//!
//! What it relies on is that jobs of one run do not depend on each other's
//! being begun: the title gives that up itself by running them on several
//! threads, but a dependency a first-in first-out start happened to satisfy
//! would be new. Found and measured in port-gellhorn (commit c4dd2f2,
//! `LARP_PHASE_ORDER`, the same title; median 40.9 -> 36.9 ms a frame with
//! eight threads on another host, every long phase first or four a frame
//! gave less: the short phases at the list's head then reach the sender
//! late). The queue's layout was checked against the image here.
//!
//! Flip class: clean. It is decided anew at each take; nothing is kept but
//! the phases' mean times.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicU32, AtomicUsize};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use larp_core::live::Live;

static ORDER: Live = Live::new("LARP_PHASE_ORDER");

/// The number of the phase that begins a frame's draws.
const FRAME_BEGINS: u32 = 62;
/// Jobs moved to the front in one frame, at most.
const MOVES: u32 = 2;
/// A phase that takes this long (microseconds, the mean of its last calls)
/// is worth a move. `LARP_PHASE_HEAVY_US` says another number.
const HEAVY_US: u32 = 1500;
const RING: i64 = 128;

fn logged() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_PHASE_LOG"))
}

/// Whether the title's calls of its phases are to be hooked for this.
pub fn asked() -> bool {
    ORDER.asked() || logged()
}

fn heavy() -> u32 {
    static US: OnceLock<u32> = OnceLock::new();
    *US.get_or_init(|| std::env::var("LARP_PHASE_HEAVY_US").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(HEAVY_US))
}

/// Per phase number, the microseconds a call of it takes: a mean that
/// follows its last eight calls or so. 0: not seen yet.
static COST: [AtomicU32; 256] = [const { AtomicU32::new(0) }; 256];
/// Jobs moved since the frame began.
static MOVED: AtomicU32 = AtomicU32::new(0);
/// Jobs moved since the last line.
static MOVES_MADE: AtomicU32 = AtomicU32::new(0);

/// A phase is about to be recorded on this thread.
pub fn begin(id: u32) -> Option<Instant> {
    if !asked() {
        return None;
    }
    if id == FRAME_BEGINS {
        MOVED.store(0, Relaxed);
        if logged() {
            frame_began();
        }
    }
    Some(Instant::now())
}

/// The phase [`begin`] was told of has been recorded.
pub fn end(id: u32, begun: Option<Instant>) {
    let Some(begun) = begun else { return };
    let ended = Instant::now();
    if let Some(cost) = COST.get(id as usize) {
        let us = (ended - begun).as_micros().min(1_000_000) as u32;
        let was = cost.load(Relaxed);
        cost.store(if was == 0 { us.max(1) } else { ((was * 7 + us) / 8).max(1) }, Relaxed);
    }
    if logged() {
        static CLOCK: OnceLock<Instant> = OnceLock::new();
        let clock = *CLOCK.get_or_init(|| begun);
        let us = |at: Instant| at.saturating_duration_since(clock).as_secs_f64() * 1e6;
        let call = Call { id, thread: WORKER.get(), begun: us(begun), ended: us(ended) };
        FRAME.lock().unwrap_or_else(|e| e.into_inner()).calls.push(call);
    }
}

thread_local! {
    /// The calling thread's number if it is a recording thread (it has come
    /// to the queue, [`take_locked`]), else 0.
    static WORKER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// ---- the order ----

/// The function the hooked call named (the lock's take), and the queue's
/// ring, index last taken and count.
static TAKE_LOCK: AtomicUsize = AtomicUsize::new(0);
static QUEUE: OnceLock<(usize, usize, usize)> = OnceLock::new();

/// Hooks the recording threads' take of a job, if the order or the log is
/// asked for. Before the title runs, once its calls of phases are hooked.
pub fn place(phases: larp_game::hooks::RenderPhases, base: usize) {
    if logged() {
        tracing::info!("render phases: their times are logged every 300 frames (LARP_PHASE_LOG)");
    }
    if !asked() {
        return;
    }
    let q = phases.queue;
    let site = base + q.take_lock.rva;
    let b = q.take_lock.bytes;
    let rel = i32::from_le_bytes([b[1], b[2], b[3], b[4]]);
    TAKE_LOCK.store((site + 5).wrapping_add_signed(rel as isize), Release);
    let _ = QUEUE.set((base + q.ring, base + q.read, base + q.count));
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`; the call's bytes are compared before they change, and no
    // title code runs yet.
    match unsafe { larp_loader::call_site(site, &b, take_locked as *const () as usize) } {
        Ok(()) if !ORDER.asked() => {}
        Ok(()) => tracing::info!(
            heavy_us = heavy(),
            "render phases: LARP_PHASE_ORDER: the recording threads may take the {MOVES} longest queued phases of a frame first"
        ),
        Err(e) => tracing::warn!(
            "hook: the phase queue's take at title+{:#x} not placed: {e}; phases are taken in the title's order",
            q.take_lock.rva
        ),
    }
}

/// In place of the lock's take before a recording thread takes its next
/// job: the lock, then [`longest_first`].
extern "system" fn take_locked(lock: usize) -> u64 {
    // SAFETY: the function the call named, as [`place`] read it.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(TAKE_LOCK.load(Acquire)) };
    let result = original(lock);
    if WORKER.get() == 0 {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        WORKER.set(NEXT.fetch_add(1, Relaxed));
    }
    if ORDER.on()
        && MOVED.load(Relaxed) < MOVES
        && let Some(&(ring, read, count)) = QUEUE.get()
    {
        // SAFETY: the title's queue, under its lock, just taken; a job
        // queued has its phase's record at +0, whose number is at +0x1C.
        let moved = unsafe {
            longest_first(ring as *mut usize, (read as *const i32).read(), (count as *const i32).read(), heavy(), |job| {
                let record = (job as *const usize).read();
                if record == 0 { 0 } else { ((record + 0x1C) as *const u32).read_unaligned() }
            })
        };
        if moved {
            MOVED.fetch_add(1, Relaxed);
            MOVES_MADE.fetch_add(1, Relaxed);
        }
    }
    result
}

/// Of the `count` jobs queued after index `read` of the ring, up to the
/// first null one (a run's end), the one whose phase takes longest goes to
/// the front if it takes `least` microseconds or more; the others keep
/// their order. Whether one moved.
///
/// # Safety
/// `ring` is the queue's ring of [`RING`] job pointers, held under its
/// lock; `phase` may be called with any job queued in it that is not null.
unsafe fn longest_first(ring: *mut usize, read: i32, count: i32, least: u32, phase: impl Fn(usize) -> u32) -> bool {
    let slot = |j: i64| (i64::from(read) + 1 + j).rem_euclid(RING) as usize;
    let (mut best, mut most) = (0, 0);
    for j in 0..i64::from(count).clamp(0, RING) {
        // SAFETY: by contract.
        let job = unsafe { ring.add(slot(j)).read() };
        if job == 0 {
            break;
        }
        let cost = COST.get(phase(job) as usize).map_or(0, |c| c.load(Relaxed));
        if cost > most {
            (best, most) = (j, cost);
        }
    }
    if best == 0 || most < least {
        return false;
    }
    // SAFETY: by contract.
    unsafe {
        let long = ring.add(slot(best)).read();
        for j in (0..best).rev() {
            ring.add(slot(j + 1)).write(ring.add(slot(j)).read());
        }
        ring.add(slot(0)).write(long);
    }
    true
}

// ---- the log ----

/// One call of a phase (microseconds).
#[derive(Clone, Copy)]
struct Call {
    id: u32,
    /// The recording thread's number, 0 for the render thread.
    thread: usize,
    begun: f64,
    ended: f64,
}

/// What the line says, summed over frames (microseconds but for the counts).
#[derive(Default)]
struct Sums {
    frames: u32,
    /// From a frame's first phase's begin to its last one's end.
    span: f64,
    /// Phases' time on the render thread, and on the recording threads.
    alone: f64,
    shared: f64,
    /// The time at least one recording thread recorded, and of it the time
    /// no more than two did.
    any: f64,
    few: f64,
    /// What `any` would be with the recording spread evenly: each frame's
    /// `shared` over its recording threads, or its longest phase if more.
    even: f64,
    threads: usize,
    /// Per phase: calls, time, the longest call, the sum of the begins after
    /// the frame's first.
    of: BTreeMap<u32, [f64; 4]>,
}

impl Sums {
    /// Adds a frame's calls.
    fn add(&mut self, calls: &[Call]) {
        let first = calls.iter().map(|c| c.begun).fold(f64::INFINITY, f64::min);
        let last = calls.iter().map(|c| c.ended).fold(0.0, f64::max);
        if calls.is_empty() {
            return;
        }
        self.frames += 1;
        self.span += last - first;
        // (when, one thread more or fewer records)
        let mut turns = Vec::new();
        let mut threads = Vec::new();
        let (mut shared, mut longest) = (0.0, 0.0f64);
        for c in calls {
            let took = c.ended - c.begun;
            let of = self.of.entry(c.id).or_default();
            of[0] += 1.0;
            of[1] += took;
            of[2] = of[2].max(took);
            of[3] += c.begun - first;
            if c.thread == 0 {
                self.alone += took;
                continue;
            }
            shared += took;
            longest = longest.max(took);
            turns.extend([(c.begun, 1), (c.ended, -1)]);
            if !threads.contains(&c.thread) {
                threads.push(c.thread);
            }
        }
        turns.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let (mut at, mut busy) = (first, 0);
        for (when, change) in turns {
            if busy > 0 {
                self.any += when - at;
            }
            if busy == 1 || busy == 2 {
                self.few += when - at;
            }
            (at, busy) = (when, busy + change);
        }
        self.shared += shared;
        self.even += longest.max(shared / threads.len().max(1) as f64);
        self.threads = self.threads.max(threads.len());
    }

    fn line(&self, moves: u32, name: impl Fn(u32) -> String) -> String {
        let frames = f64::from(self.frames.max(1));
        let ms = |us: f64| us / 1000.0 / frames;
        let mut of: Vec<_> = self.of.iter().collect();
        of.sort_by(|a, b| b.1[1].total_cmp(&a.1[1]));
        let of: Vec<String> = of
            .iter()
            .take(14)
            .map(|&(&id, &[calls, took, longest, begun])| {
                format!(
                    "{} {:.2} ms ({:.1} calls, the longest {:.1}, begun at {:.1})",
                    name(id),
                    ms(took),
                    calls / frames,
                    longest / 1000.0,
                    begun / calls / 1000.0
                )
            })
            .collect();
        format!(
            "render phases per frame over {} frames: {:.2} ms from the first's begin to the last's end; the recording threads \
             ({}) record {:.2} ms of phases in {:.2} ms, of it {:.2} with one or two at it; evenly spread it would be {:.2}; \
             the render thread itself {:.2}; moved to the front {:.1} (LARP_PHASE_ORDER {}); the longest: {}",
            self.frames,
            ms(self.span),
            self.threads,
            ms(self.shared),
            ms(self.any),
            ms(self.few),
            ms(self.even),
            ms(self.alone),
            f64::from(moves) / frames,
            if ORDER.on() { "on" } else { "off" },
            of.join("; ")
        )
    }
}

struct Frame {
    calls: Vec<Call>,
    sums: Sums,
}

static FRAME: Mutex<Frame> = Mutex::new(Frame {
    calls: Vec::new(),
    sums: Sums { frames: 0, span: 0.0, alone: 0.0, shared: 0.0, any: 0.0, few: 0.0, even: 0.0, threads: 0, of: BTreeMap::new() },
});

/// A frame's draws begin: the one before is summed, and every 300 the line
/// is said.
fn frame_began() {
    let done = {
        let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        let Frame { calls, sums } = &mut *frame;
        sums.add(calls);
        calls.clear();
        (sums.frames >= 300).then(|| std::mem::take(sums))
    };
    if let Some(sums) = done {
        tracing::info!("{}", sums.line(MOVES_MADE.swap(0, Relaxed), crate::hooks::phase_name));
    }
}

#[cfg(test)]
mod tests {
    use super::{COST, Call, Sums, longest_first};
    use std::sync::atomic::Ordering::Relaxed;

    /// Jobs are their phase's number here.
    fn order(ring: &mut [usize; 128], read: i32, count: i32) -> bool {
        // SAFETY: a ring of 128; a job is looked at only by the closure.
        unsafe { longest_first(ring.as_mut_ptr(), read, count, 1000, |job| job as u32) }
    }

    #[test]
    fn the_longest_job_of_the_run_goes_first_and_the_others_keep_their_order() {
        for (id, us) in [(200, 100), (201, 2000), (202, 50), (203, 5000), (204, 90_000), (210, 999)] {
            COST[id].store(us, Relaxed);
        }
        let mut ring = [0usize; 128];
        // Taken up to 125: the queue goes round the ring's end. 204 is
        // behind a null: of another run.
        for (j, job) in [200, 201, 202, 203, 0, 204].into_iter().enumerate() {
            ring[(126 + j) % 128] = job;
        }
        assert!(order(&mut ring, 125, 6));
        assert_eq!([ring[126], ring[127], ring[0], ring[1], ring[2], ring[3]], [203, 200, 201, 202, 0, 204]);
        // It is first already: nothing moves.
        let before = ring;
        assert!(!order(&mut ring, 125, 6));
        // Taken: the next longest.
        assert!(order(&mut ring, 126, 5));
        assert_eq!([ring[127], ring[0], ring[1], ring[2]], [201, 200, 202, 0]);
        // Not queued yet, or none long enough: nothing moves.
        let mut ring = before;
        assert!(!order(&mut ring, 126, 0));
        ring[0] = 210;
        ring[1] = 202;
        assert!(!order(&mut ring, 127, 2));
    }

    #[test]
    fn the_queue_may_begin_anew_at_index_zero() {
        COST[220].store(4000, Relaxed);
        COST[221].store(10, Relaxed);
        let mut ring = [0usize; 128];
        (ring[0], ring[1]) = (221, 220);
        assert!(order(&mut ring, 127, 2));
        assert_eq!([ring[0], ring[1], ring[127]], [220, 221, 0]);
    }

    #[test]
    fn a_frame_is_summed_by_how_many_record() {
        let call = |id, thread, begun, ended| Call { id, thread, begun, ended };
        let mut sums = Sums::default();
        // The render thread 0 to 10; three threads 10 to 40, one of them on
        // to 100.
        sums.add(&[call(62, 0, 0.0, 10.0), call(1, 1, 10.0, 100.0), call(2, 2, 10.0, 40.0), call(3, 3, 10.0, 40.0)]);
        assert_eq!((sums.span, sums.alone, sums.shared), (100.0, 10.0, 150.0));
        assert_eq!((sums.any, sums.few), (90.0, 60.0));
        assert_eq!(sums.even, 90.0, "the longest phase bounds it");
        sums.add(&[]);
        assert_eq!(sums.frames, 1);
        assert!(sums.line(0, |id| id.to_string()).contains("1 0.09 ms (1.0 calls"));
    }
}
