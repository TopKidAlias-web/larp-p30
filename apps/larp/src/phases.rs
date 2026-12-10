//! `LARP_PHASE_LOG`: how long the title's render phases take on its
//! recording threads, and how evenly they are spread over them. It only
//! measures.
//!
//! The title's render thread hands a run of phases to its recording threads
//! (five, or what `LARP_SUBRENDER_WORKERS` asks) through one first-in
//! first-out queue (title+0x9C3_BA30, under a lock), waits for the jobs in
//! the run's order and sends each one's list in that order. A long phase far
//! back in the list is begun last, and all wait for the one thread on it.
//!
//! Taking the longest first (port-gellhorn c4dd2f2) was built here and taken
//! out: the order jobs are begun in is something the title relies on. Each
//! job counts the unfinished jobs ahead of it (job + 0x24, taken down for
//! the jobs behind as one ends, title+0x4DE_B5A0), and while that is four or
//! fewer it has a share of the recording memory's pages reserved
//! (title+0x55C_C030, +0x4DE_B640); above that it has none. With five threads
//! taking jobs first-in first-out no running job is ever past four. One
//! moved ahead of its turn records with no reservation.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// The number of the phase that begins a frame's draws.
const FRAME_BEGINS: u32 = 62;

/// Whether the title's calls of its phases are to be hooked for this.
pub fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_PHASE_LOG"))
}

/// A phase is about to be recorded on this thread.
pub fn begin(id: u32) -> Option<Instant> {
    if !asked() {
        return None;
    }
    if id == FRAME_BEGINS {
        frame_began();
    }
    Some(Instant::now())
}

/// The phase [`begin`] was told of has been recorded.
pub fn end(id: u32, begun: Option<Instant>) {
    let Some(begun) = begun else { return };
    let ended = Instant::now();
    static CLOCK: OnceLock<Instant> = OnceLock::new();
    let clock = *CLOCK.get_or_init(|| begun);
    let us = |at: Instant| at.saturating_duration_since(clock).as_secs_f64() * 1e6;
    let call = Call { id, thread: WORKER.get(), begun: us(begun), ended: us(ended) };
    FRAME.lock().unwrap_or_else(|e| e.into_inner()).calls.push(call);
}

thread_local! {
    /// The calling thread's number if it is a recording thread (it has come
    /// to the queue, [`take_locked`]), else 0.
    static WORKER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// ---- which threads record ----

/// The function the hooked call named (the lock's take).
static TAKE_LOCK: AtomicUsize = AtomicUsize::new(0);

/// Hooks the recording threads' take of a job, which tells them apart from
/// the render thread. Before the title runs, once its calls of phases are
/// hooked.
pub fn place(phases: larp_game::hooks::RenderPhases, base: usize) {
    if !asked() {
        return;
    }
    tracing::info!("render phases: their times are logged every 300 frames (LARP_PHASE_LOG)");
    let take = phases.take_lock;
    let site = base + take.rva;
    let b = take.bytes;
    let rel = i32::from_le_bytes([b[1], b[2], b[3], b[4]]);
    TAKE_LOCK.store((site + 5).wrapping_add_signed(rel as isize), Release);
    // SAFETY: the table is for this exact image (its hash), mapped at
    // `base`; the call's bytes are compared before they change, and no
    // title code runs yet.
    if let Err(e) = unsafe { larp_loader::call_site(site, &b, take_locked as *const () as usize) } {
        tracing::warn!(
            "hook: the phase queue's take at title+{:#x} not placed: {e}; every phase is counted as the render thread's",
            take.rva
        );
    }
}

/// In place of the lock's take before a recording thread takes its next
/// job: the same, with the thread noted.
extern "system" fn take_locked(lock: usize) -> u64 {
    // SAFETY: the function the call named, as [`place`] read it.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(TAKE_LOCK.load(Acquire)) };
    if WORKER.get() == 0 {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        WORKER.set(NEXT.fetch_add(1, Relaxed));
    }
    original(lock)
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

    fn line(&self, name: impl Fn(u32) -> String) -> String {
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
             the render thread itself {:.2}; the longest: {}",
            self.frames,
            ms(self.span),
            self.threads,
            ms(self.shared),
            ms(self.any),
            ms(self.few),
            ms(self.even),
            ms(self.alone),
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
        tracing::info!("{}", sums.line(crate::hooks::phase_name));
    }
}

#[cfg(test)]
mod tests {
    use super::{Call, Sums};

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
        assert!(sums.line(|id| id.to_string()).contains("1 0.09 ms (1.0 calls"));
    }
}
