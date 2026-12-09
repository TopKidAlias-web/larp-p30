//! Where the title's frame stands in the layer, with the card's time
//! summed (`LARP_CARD_TIMES`; nothing otherwise): what the frame line
//! cannot say when no thread and not the card is at its limit.
//!
//! The title's frame is a chain of its own threads:
//! its update thread
//! waits for its render thread, which waits for its submit thread's
//! present and for the card's fence to reach the frame before's value,
//! while the submit thread runs the calls it is posted and waits for the
//! flip event before each present. The layer answers three of those: how
//! long each call of the title's takes ([`call`]), how long the wait for a
//! frame event sleeps ([`slept`]), and how long after the title's signal
//! of a fence the fence has its value ([`signalled`], [`reached`]), which
//! is what the render thread reads from the fence's memory.
//!
//! The title's own waits are semaphores between its threads, and polls
//! with `Sleep`: a spin with `Sleep(0)` on the fence's memory where its
//! render thread ends a frame, and `Sleep(1)` loops where a pool has run
//! out (its transient pages, its command lists, its job slots).
//! The `Sleep` calls are counted by the place in the
//! title that made them ([`title_sleep`]), with the time of the loop
//! around each: how long the render thread stands at the fence, and
//! whether a pool runs out in a frame at all.
//!
//! When in the frame its threads work is told by what they call: the draws
//! they record and the submissions they make, by the millisecond since the
//! present before ([`happened`]). A stretch of the frame with neither is
//! one in which the title records nothing and submits nothing. What its
//! threads do otherwise is theirs, and is in the sampled profile's shares
//! of a processor by thread.

use std::cell::Cell;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::{Relaxed, SeqCst}};
use std::time::{Duration, Instant};

/// A call of the title's into the layer that its frame's threads make.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Call {
    /// `ExecuteCommandLists` of a queue.
    Execute,
    /// A queue's `Signal` of a fence.
    Signal,
    /// A queue's `Wait` for a fence.
    Wait,
    /// The present.
    Present,
    /// A wait for a frame event that may not block for a whole interval
    /// (the poll of the origin event that takes the frame's token).
    EventPoll,
    /// A wait for a frame event that blocks (the flip event before each
    /// present).
    EventWait,
}

const CALLS: usize = 6;
const NAMES: [&str; CALLS] = [
    "ExecuteCommandLists",
    "a queue's Signal",
    "a queue's Wait",
    "the present",
    "polls of a frame event",
    "blocking waits for a frame event",
];

/// Something the title's threads do in a frame, placed in the frame by
/// when it happens ([`happened`]).
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Then {
    /// A draw or dispatch recorded.
    Draw,
    /// An `ExecuteCommandLists` begun.
    Execute,
}

/// The milliseconds after a present that have a count of their own; what
/// happens later is counted in the last.
const SLICES: usize = 48;

/// Per [`Then`] and per millisecond since the present before: how many
/// since the last report.
static AFTER_PRESENT: [[AtomicU64; SLICES]; 2] = [const { [const { AtomicU64::new(0) }; SLICES] }; 2];

/// When the title's last present began, in [`now`]'s nanoseconds.
static PRESENT_AT: AtomicU64 = AtomicU64::new(0);

/// Nanoseconds since the first look at the clock here.
fn now() -> u64 {
    static FIRST: OnceLock<Instant> = OnceLock::new();
    FIRST.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// `what` happens now.
pub(crate) fn happened(what: Then) {
    if !crate::cardzones::times() {
        return;
    }
    let ms = now().saturating_sub(PRESENT_AT.load(Relaxed)) / 1_000_000;
    AFTER_PRESENT[what as usize][(ms as usize).min(SLICES - 1)].fetch_add(1, Relaxed);
}

/// Per [`Call`] since the last report: calls, their microseconds, the
/// longest one's.
static IN: [[AtomicU64; 3]; CALLS] = [const { [const { AtomicU64::new(0) }; 3] }; CALLS];

/// Since the last report: waits for a frame event that slept, and their
/// microseconds asleep.
static SLEPT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

thread_local! {
    /// Whether this thread is inside a call counted here: a call of the
    /// title's that another one makes (the extended form of one) counts
    /// once.
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

/// A call being timed ([`call`]).
pub(crate) struct Timed(Option<(Call, Instant)>);

/// The title made the call `what` on this thread: timed until what this
/// returns is dropped.
pub(crate) fn call(what: Call) -> Timed {
    if !crate::cardzones::times() || INSIDE.replace(true) {
        return Timed(None);
    }
    match what {
        Call::Present => PRESENT_AT.store(now(), Relaxed),
        Call::Execute => happened(Then::Execute),
        _ => {}
    }
    Timed(Some((what, Instant::now())))
}

impl Drop for Timed {
    fn drop(&mut self) {
        let Some((what, since)) = self.0 else { return };
        INSIDE.set(false);
        let us = since.elapsed().as_micros() as u64;
        let sum = &IN[what as usize];
        sum[0].fetch_add(1, Relaxed);
        sum[1].fetch_add(us, Relaxed);
        sum[2].fetch_max(us, Relaxed);
    }
}

/// A wait for a frame event slept `us` microseconds.
pub(crate) fn slept(us: u64) {
    if us > 0 && crate::cardzones::times() {
        SLEPT[0].fetch_add(1, Relaxed);
        SLEPT[1].fetch_add(us, Relaxed);
    }
}

/// The title's signals of fences that have not reached their value, and
/// per fence (its address) since the last report: signals that reached
/// theirs, the microseconds from the signal's call to the value, the
/// longest.
struct Fences {
    pending: Vec<(usize, u64, Instant)>,
    sums: Vec<(usize, [u64; 3])>,
}

static FENCES: Mutex<Fences> = Mutex::new(Fences { pending: Vec::new(), sums: Vec::new() });

/// Signals kept at most: a fence that never takes a value signalled (one
/// released, or moved only by a list's write into its memory) is dropped
/// from the pending ones here.
const PENDING_MOST: usize = 4096;

/// The title called a queue's `Signal` of `fence` to `value`.
pub(crate) fn signalled(fence: usize, value: u64) {
    if !crate::cardzones::times() {
        return;
    }
    let mut fences = FENCES.lock().unwrap_or_else(|e| e.into_inner());
    if fences.pending.len() >= PENDING_MOST {
        fences.pending.clear();
    }
    fences.pending.push((fence, value, Instant::now()));
}

/// `fence` has taken `value`: the title's signals of it up to there have
/// what they asked for.
pub(crate) fn reached(fence: usize, value: u64) {
    if !crate::cardzones::times() {
        return;
    }
    let mut fences = FENCES.lock().unwrap_or_else(|e| e.into_inner());
    let Fences { pending, sums } = &mut *fences;
    pending.retain(|&(f, v, since)| {
        if f != fence || v > value {
            return true;
        }
        let us = since.elapsed().as_micros() as u64;
        let at = sums.iter().position(|s| s.0 == fence).unwrap_or_else(|| {
            sums.push((fence, [0; 3]));
            sums.len() - 1
        });
        let sum = &mut sums[at].1;
        (sum[0], sum[1], sum[2]) = (sum[0] + 1, sum[1] + us, sum[2].max(us));
        false
    });
}

/// The places in the title that call `Sleep`, at most, and one more that
/// sums the calls of any further place (its `at` stays 0).
const PLACES: usize = 256;

/// A place in the title that calls `Sleep` (its offset in the title's
/// image plus one; 0: none yet), and since the last report: its calls,
/// their nanoseconds asleep, the nanoseconds between one call's return
/// and the next from the same place where that was a loop ([`LOOP_GAP`]),
/// and the most milliseconds it asked for.
struct Place {
    at: AtomicUsize,
    sums: [AtomicU64; 4],
}

static SLEEPS: [Place; PLACES + 1] =
    [const { Place { at: AtomicUsize::new(0), sums: [const { AtomicU64::new(0) }; 4] } }; PLACES + 1];

/// The sums of the place `key`, which takes a free one the first time.
fn place(key: usize) -> &'static [AtomicU64; 4] {
    for place in &SLEEPS[..PLACES] {
        let at = match place.at.load(Relaxed) {
            0 => place.at.compare_exchange(0, key, Relaxed, Relaxed).err().unwrap_or(key),
            at => at,
        };
        if at == key {
            return &place.sums;
        }
    }
    &SLEEPS[PLACES].sums
}

/// Two `Sleep` calls from one place on one thread are passes of one loop
/// when the second comes this soon after the first returned: the title's
/// polls test a word and sleep again.
const LOOP_GAP: Duration = Duration::from_micros(100);

thread_local! {
    /// This thread's last `Sleep` counted: the place, and when it returned.
    static LAST_SLEEP: Cell<Option<(usize, Instant)>> = const { Cell::new(None) };
}

/// The title called `Sleep(ms)` from `at` (the return address's offset in
/// its image; 0: from below it), and `sleep` makes the call.
pub fn title_sleep(at: usize, ms: u32, sleep: impl FnOnce()) {
    // Timed per thread for `LARP_SPIKE_MS` (nothing without it).
    let _noted = crate::stall::spikes_on().then(|| crate::stall::doing(crate::stall::Doing::TitleSleep, at as u64));
    if !crate::cardzones::times() {
        return sleep();
    }
    let key = at + 1;
    let sums = place(key);
    let began = Instant::now();
    if let Some((last, returned)) = LAST_SLEEP.get()
        && last == key
    {
        let gap = began.duration_since(returned);
        if gap < LOOP_GAP {
            sums[2].fetch_add(gap.as_nanos() as u64, Relaxed);
        }
    }
    sleep();
    let returned = Instant::now();
    sums[0].fetch_add(1, Relaxed);
    sums[1].fetch_add(returned.duration_since(began).as_nanos() as u64, Relaxed);
    sums[3].fetch_max(u64::from(ms), Relaxed);
    LAST_SLEEP.set(Some((key, returned)));
}

/// `LARP_FENCE_POLL_AT`: the places in the title (offsets in its image, as
/// the report of its `Sleep` calls names them, `+0x...`) whose `Sleep(0)`
/// and `Sleep(1)` poll a fence or a word the card's work stores, and so
/// wait instead for the next fence the layer sets or bottom-of-pipe word it
/// stores ([`moved`], [`wait_for_move`]). Empty (unset, the default): none,
/// and every `Sleep` is the host's.
///
/// What it is for: the title's render thread ends a frame spinning with
/// `Sleep(0)` on the fence of the frame before, and its pools' `Sleep(1)`
/// loops wait for the card to give pages, lists or slots back. A
/// `Sleep(0)` spin keeps a processor busy (the other hardware thread of its
/// core runs slower, and the title's threads and the layer's frame threads
/// share the host's better cores), and on a processor with other threads
/// ready it may give them the rest of a time slice before it looks again;
/// a `Sleep(1)` sleeps a whole timer step (1 ms at the least) after the
/// card has given back what it waits for. Here the thread sleeps until a
/// fence moves or a word is stored, and looks at once then.
///
/// What it keeps: the title's own test of its word is unchanged and decides
/// when its loop ends; only how long each `Sleep` takes changes: at most a
/// millisecond (a `Sleep(0)` may take a whole time slice on the host; a
/// `Sleep(1)` takes about as long as the host's). A `Sleep`
/// returns at once when a fence moved or a word was stored since this
/// thread's last one returned, which the title may not have seen yet. A
/// place that polls something else (a spin lock) only waits up to that
/// millisecond each time: list only places the report shows looping at a
/// fence.
fn fence_poll_places() -> &'static [usize] {
    static PLACES: OnceLock<Vec<usize>> = OnceLock::new();
    PLACES.get_or_init(|| {
        let places = parse_places(std::env::var("LARP_FENCE_POLL_AT").ok().as_deref());
        if !places.is_empty() {
            let listed: Vec<String> = places.iter().map(|at| format!("+{at:#x}")).collect();
            tracing::info!(
                "the title's Sleep(0) and Sleep(1) at {} wait for the next fence set or word stored (LARP_FENCE_POLL_AT)",
                listed.join(", ")
            );
        }
        places
    })
}

/// [`fence_poll_places`]' value: offsets in hex (`+0x1a2b`, `0x1a2b` or
/// `1a2b`), separated by commas, semicolons or spaces. What does not read
/// as one is left out, with a warning.
fn parse_places(value: Option<&str>) -> Vec<usize> {
    let Some(value) = value else { return Vec::new() };
    let mut places = Vec::new();
    for word in value.split([',', ';', ' ', '\t']).map(str::trim).filter(|w| !w.is_empty()) {
        let digits = word.trim_start_matches('+');
        let digits = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")).unwrap_or(digits);
        match usize::from_str_radix(digits, 16) {
            Ok(at) if !places.contains(&at) => places.push(at),
            Ok(_) => {}
            Err(_) => tracing::warn!("LARP_FENCE_POLL_AT: {word:?} is not an offset in hex; left out"),
        }
    }
    places
}

/// Whether the title's `Sleep` from `at` (its offset in the title's image)
/// waits for a fence instead ([`fence_poll_places`]).
pub fn fence_poll_place(at: usize) -> bool {
    let places = fence_poll_places();
    !places.is_empty() && places.contains(&at)
}

/// Fences set and words stored by the layer so far ([`moved`]).
static MOVES: AtomicU64 = AtomicU64::new(0);
/// Threads in [`wait_for_move`]'s wait now: [`moved`] takes the lock to
/// wake them only when there are some.
static MOVE_WAITERS: AtomicUsize = AtomicUsize::new(0);
/// What [`wait_for_move`] sleeps on.
static MOVE_GATE: (Mutex<()>, std::sync::Condvar) = (Mutex::new(()), std::sync::Condvar::new());

/// With [`fence_poll_places`]: per frame report, the `Sleep` calls made a
/// wait for a fence: those that returned at once (a move since the
/// thread's last), those a move woke, those that waited their whole time.
static MOVE_WAITS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

thread_local! {
    /// [`MOVES`] when this thread's last [`wait_for_move`] returned.
    static MOVES_SEEN: Cell<u64> = const { Cell::new(u64::MAX) };
}

/// The layer set a fence or stored a word the card's work writes (a
/// bottom-of-pipe write) in title memory: a poll that waits for one looks
/// again ([`wait_for_move`]). Nothing without [`fence_poll_places`].
pub(crate) fn moved() {
    if fence_poll_places().is_empty() {
        return;
    }
    MOVES.fetch_add(1, SeqCst);
    if MOVE_WAITERS.load(SeqCst) > 0 {
        let _gate = MOVE_GATE.0.lock().unwrap_or_else(|e| e.into_inner());
        MOVE_GATE.1.notify_all();
    }
}

/// In place of the title's `Sleep(ms)` (0 or 1) at a place that polls a
/// fence ([`fence_poll_places`]): returns at once when a fence moved since
/// this thread's last call returned, else when one moves, or after a
/// millisecond.
pub fn wait_for_move(ms: u32) {
    let seen = MOVES_SEEN.get();
    let now = MOVES.load(SeqCst);
    if now != seen {
        MOVES_SEEN.set(now);
        MOVE_WAITS[0].fetch_add(1, Relaxed);
        return;
    }
    let until = Instant::now() + Duration::from_millis(u64::from(ms.max(1)));
    MOVE_WAITERS.fetch_add(1, SeqCst);
    let mut woken = false;
    {
        let mut gate = MOVE_GATE.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if MOVES.load(SeqCst) != seen {
                woken = true;
                break;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            gate = MOVE_GATE.1.wait_timeout(gate, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
    MOVE_WAITERS.fetch_sub(1, SeqCst);
    MOVES_SEEN.set(MOVES.load(SeqCst));
    MOVE_WAITS[if woken { 1 } else { 2 }].fetch_add(1, Relaxed);
}

/// The report's line for [`wait_for_move`], when it was used.
fn move_waits(frames: f64) {
    let [passed, woken, whole] = MOVE_WAITS.each_ref().map(|c| c.swap(0, Relaxed));
    if passed + woken + whole == 0 {
        return;
    }
    tracing::info!(
        "the title's Sleep at its fence polls (LARP_FENCE_POLL_AT), per frame over {frames:.0} frames: {:.1} returned at \
         once (a fence had moved), {:.1} woken by a fence or word, {:.1} waited their whole time",
        passed as f64 / frames,
        woken as f64 / frames,
        whole as f64 / frames,
    );
}

/// The report's line for the title's `Sleep` calls.
fn sleeps(frames: f64) {
    let mut places: Vec<(usize, [u64; 4])> = SLEEPS
        .iter()
        .filter_map(|p| {
            let sums = p.sums.each_ref().map(|c| c.swap(0, Relaxed));
            (sums[0] > 0).then(|| (p.at.load(Relaxed), sums))
        })
        .collect();
    if places.is_empty() {
        return;
    }
    places.sort_by_key(|p| std::cmp::Reverse(p.1[1] + p.1[2]));
    let ms = |ns: u64| ns as f64 / 1e6 / frames;
    let all: u64 = places.iter().map(|p| p.1[1] + p.1[2]).sum();
    let named: Vec<String> = places
        .iter()
        .take(12)
        .map(|&(at, [calls, asleep, between, most])| {
            let place = match at {
                0 => "further places".to_owned(),
                1 => "below the title's image".to_owned(),
                at => format!("+{:#x}", at - 1),
            };
            format!(
                "{place} Sleep({most}) {:.1} calls, {:.3} ms asleep, {:.3} ms between the calls of a loop",
                calls as f64 / frames,
                ms(asleep),
                ms(between)
            )
        })
        .collect();
    tracing::info!(
        "the title's own Sleep calls (LARP_CARD_TIMES), per frame over {frames:.0} frames, by the place in the title's image that called (the return address; the heaviest of {} places, {:.2} ms in all of them, threads added up): {}",
        places.len(),
        ms(all),
        named.join("; "),
    );
}

/// Behind the report of the card's time: the sums here since the last
/// report, `frames` being the frames of that time.
pub(crate) fn report(frames: f64) {
    sleeps(frames);
    move_waits(frames);
    // A frame's count in each millisecond, as far as the last that has one.
    let by_ms = |what: Then, decimals: usize| {
        let mut counts: Vec<u64> = AFTER_PRESENT[what as usize].iter().map(|c| c.swap(0, Relaxed)).collect();
        counts.truncate(counts.iter().rposition(|&n| n > 0).map_or(0, |last| last + 1));
        counts.iter().map(|&n| format!("{:.decimals$}", n as f64 / frames)).collect::<Vec<_>>().join(" ")
    };
    let (draws, executes) = (by_ms(Then::Draw, 0), by_ms(Then::Execute, 1));
    if !draws.is_empty() {
        tracing::info!(
            "the title's frame by the millisecond after its present (LARP_CARD_TIMES), per frame over {frames:.0} frames, \
             from the first millisecond on (the {SLICES}th has all that came later): draws and dispatches recorded: {draws}; \
             ExecuteCommandLists begun: {executes}",
        );
    }
    let calls: Vec<String> = IN
        .iter()
        .zip(NAMES)
        .filter_map(|(sum, name)| {
            let [n, us, longest] = sum.each_ref().map(|c| c.swap(0, Relaxed));
            (n > 0).then(|| {
                format!("{name} {:.2} ({:.1}, {:.2})", us as f64 / 1e3 / frames, n as f64 / frames, longest as f64 / 1e3)
            })
        })
        .collect();
    let [slept, slept_us] = SLEPT.each_ref().map(|c| c.swap(0, Relaxed));
    let mut sums = std::mem::take(&mut FENCES.lock().unwrap_or_else(|e| e.into_inner()).sums);
    sums.sort_by_key(|s| std::cmp::Reverse(s.1[0]));
    let fences: Vec<String> = sums
        .iter()
        .map(|&(fence, [n, us, longest])| {
            format!(
                "{fence:#x} {:.1} a frame, {:.2} ms on average, {:.2} at most",
                n as f64 / frames,
                us as f64 / 1e3 / n.max(1) as f64,
                longest as f64 / 1e3
            )
        })
        .collect();
    if calls.is_empty() && fences.is_empty() {
        return;
    }
    tracing::info!(
        "the title's frame in the layer (LARP_CARD_TIMES), per frame over {frames:.0} frames: its calls as ms inside (calls a \
         frame, the longest in ms): {}; of the waits for a frame event {:.1} a frame slept, {:.2} ms; from the title's signal \
         of a fence to the fence's value: {}",
        calls.join("; "),
        slept as f64 / frames,
        slept_us as f64 / 1e3 / frames,
        if fences.is_empty() { "none signalled".to_owned() } else { fences.join("; ") },
    );
}

#[cfg(test)]
mod tests {
    use super::parse_places;

    #[test]
    fn fence_poll_places_read_as_hex_offsets() {
        assert!(parse_places(None).is_empty());
        assert!(parse_places(Some("")).is_empty());
        assert_eq!(parse_places(Some("+0x1a2b")), vec![0x1a2b]);
        assert_eq!(parse_places(Some("+0x10, 0X20;30 +0x10")), vec![0x10, 0x20, 0x30]);
        assert_eq!(parse_places(Some("zz, +0x40")), vec![0x40]);
    }
}
