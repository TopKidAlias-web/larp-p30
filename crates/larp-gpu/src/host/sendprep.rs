//! `LARP_SEND_AS_PREPARED=report`: what a large submission would gain by
//! going to the card in two parts, the first while the second is prepared.
//! It only counts: nothing is sent otherwise than without it.
//!
//! A cut is counted only where the second part's preparing is the same
//! whether the first is in the air or not ([`closed`]): nothing it reads,
//! copies or refreshes meets what the first part's shaders write, none of
//! its steps may touch title memory anywhere, and no flight in the air
//! already changes how any of it is prepared. Then the two parts are two
//! submissions in a row to one queue, in the order the title gave.
//! (The idea of cutting at lists is vodka's, `host/sendprep.rs` of 0.4.14;
//! its checks are looser and this shares no code with it.)

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use super::{HostList, PLANNED, Step, blocked_by, declared_writes, join_ranges, line, touches};

/// Steps (and lists) below which a submission is not worth cutting.
const LEAST: usize = 256;
/// Places tried in one submission.
const TRIES: usize = 4;

pub(super) fn reports() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_SEND_AS_PREPARED").is_ok_and(|v| v.trim().eq_ignore_ascii_case("report")))
}

/// Why there is no cut, or that there is one: places in [`COUNTS`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Found {
    Small,
    Flights,
    Twice,
    Anywhere,
    Reads,
    Writes,
    Cut,
}
const NAMES: [&str; 7] = [
    "too small",
    "met by flights in the air",
    "a list named twice",
    "steps that may touch anything, or a wait for earlier work",
    "reads what the first part writes",
    "writes what the first part reads",
    "cut",
];
static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
/// Microseconds the first parts could have gone earlier, and of them those
/// the graphics queue had nothing to run.
static EARLIER: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// What one host list's steps touch.
#[derive(Default, Clone)]
struct List {
    weight: usize,
    anywhere: bool,
    /// Title memory read or refreshed, and written by copies on the CPU.
    reads: Vec<(usize, usize)>,
    copies: Vec<(usize, usize)>,
    /// What its shaders, read-backs and bottom-of-pipe writes write.
    writes: Vec<(usize, usize)>,
    /// The host copies refreshed, and those shaders write.
    refreshed: Vec<usize>,
    written: Vec<usize>,
}

/// Whether what `rest` prepares is apart from what `first` does.
fn closed(first: &[List], rest: &[List]) -> Found {
    if rest.iter().any(|l| l.anywhere) {
        return Found::Anywhere;
    }
    let (mut writes, mut reads) = (Vec::new(), Vec::new());
    join_ranges(&mut writes, first.iter().flat_map(|l| l.writes.iter().copied()));
    join_ranges(&mut reads, first.iter().flat_map(|l| l.reads.iter().copied()));
    let met = |of: &[(usize, usize)], with: &[(usize, usize)]| of.iter().any(|&(a, b)| touches(with, a, b));
    // A refresh leaves alone what shaders may be writing, anywhere in the
    // copy it is of: one written by the first part is prepared otherwise.
    let copy_met = rest.iter().flat_map(|l| &l.refreshed).any(|c| first.iter().any(|l| l.written.contains(c)));
    if copy_met || rest.iter().any(|l| met(&l.reads, &writes) || met(&l.copies, &writes)) {
        return Found::Reads;
    }
    if rest.iter().any(|l| met(&l.copies, &reads)) {
        return Found::Writes;
    }
    Found::Cut
}

/// The first place, at a third of the weight or behind it, where the lists
/// can be cut.
fn place(lists: &[List]) -> Result<usize, Found> {
    let total: usize = lists.iter().map(|l| l.weight).sum();
    if lists.len() < 2 || total < LEAST {
        return Err(Found::Small);
    }
    let (mut weight, mut tries, mut why) = (0, 0, Found::Small);
    for at in 1..lists.len() {
        weight += lists[at - 1].weight;
        if weight * 3 < total {
            continue;
        }
        if tries == TRIES || (total - weight) * 8 < total {
            break;
        }
        tries += 1;
        match closed(&lists[..at], &lists[at..]) {
            Found::Cut => return Ok(at),
            found => why = found,
        }
    }
    Err(why)
}

fn looked_at(run: &HostList) -> List {
    let mut l = List { anywhere: run.repeat().syncs, ..List::default() };
    for (shadow, ranges) in declared_writes(&[run]) {
        l.written.push(std::sync::Arc::as_ptr(&shadow) as usize);
        l.writes.extend(ranges);
    }
    let d = run.deferred();
    l.weight = 1 + d.copies.len();
    for step in &d.copies {
        match step {
            &Step::Copy(dst, src, len, _) => {
                l.reads.push((src, src + len));
                l.copies.push((dst, dst + len));
            }
            &Step::Fill(_, src, len, _) | &Step::HostRead(src, len, _) => l.reads.push((src, src + len)),
            Step::Refresh(copy, at, len, _) | Step::Exact(copy, at, len, _) => {
                l.reads.push((*at, *at + *len));
                l.refreshed.push(std::sync::Arc::as_ptr(copy) as usize);
            }
            Step::Run(_) => l.anywhere = true,
            Step::Host(_) | Step::GpuWrite(..) => {}
        }
    }
    l.writes.extend(d.writes.iter().map(|&(at, _, len)| (at, at.saturating_add(len))));
    for &(_, at, [row, rows, pitch]) in &d.backs {
        if row > 0 && rows > 0 {
            l.writes.push((at, at.saturating_add((rows - 1).saturating_mul(pitch).saturating_add(row))));
        }
    }
    l.refreshed.sort_unstable();
    l.refreshed.dedup();
    l
}

/// The run at which a submission about to be prepared could be cut, under
/// the submission lock, its steps planned ([`super::plan_card_order`]).
pub(super) fn cut(runs: &[&HostList]) -> Option<usize> {
    let found = (|| {
        if runs.len() < 2 || runs.iter().map(|r| 1 + r.deferred().copies.len()).sum::<usize>() < LEAST {
            return Err(Found::Small);
        }
        let mut seen = std::collections::HashSet::new();
        if !runs.iter().all(|r| seen.insert(std::ptr::from_ref(*r) as usize)) {
            return Err(Found::Twice);
        }
        let flown = line().written.clone();
        let owners: Vec<_> = flown.iter().map(|&(a, b)| (0, a, b)).collect();
        if PLANNED.with(|p| !p.borrow().is_empty()) || blocked_by(&flown, &owners, runs, false).is_some() {
            return Err(Found::Flights);
        }
        place(&runs.iter().map(|r| looked_at(r)).collect::<Vec<_>>())
    })();
    COUNTS[found.map_or_else(|why| why, |_| Found::Cut) as usize].fetch_add(1, Relaxed);
    found.ok()
}

/// The submission goes to the card now; its first part could have at
/// `ready`. The card's queue has been idle since `idle`, if it is.
pub(super) fn sent(ready: Instant, idle: Option<Instant>) {
    EARLIER[0].fetch_add(ready.elapsed().as_micros() as u64, Relaxed);
    if let Some(idle) = idle {
        EARLIER[1].fetch_add(idle.max(ready).elapsed().as_micros() as u64, Relaxed);
    }
}

/// With the frame line.
pub(super) fn report(frames: f64) {
    if !reports() {
        return;
    }
    let frames = frames.max(1.0);
    let why: Vec<String> = NAMES
        .iter()
        .zip(&COUNTS)
        .map(|(name, n)| format!("{name} {:.2}", n.swap(0, Relaxed) as f64 / frames))
        .collect();
    let [earlier, idle] = EARLIER.each_ref().map(|n| n.swap(0, Relaxed) as f64 / 1000.0 / frames);
    tracing::info!(
        "send as prepared, report only, per frame: submissions {}; the first parts could have gone {earlier:.2} ms earlier, \
         {idle:.2} ms of it with the graphics queue idle",
        why.join(", ")
    );
}

#[cfg(test)]
mod tests {
    use super::{Found, List, closed, place};

    fn list(weight: usize) -> List {
        List { weight, ..List::default() }
    }

    #[test]
    fn parts_that_share_nothing_are_cut_at_a_third() {
        assert_eq!(place(&vec![list(100); 6]), Ok(2));
        assert_eq!(place(&vec![list(10); 6]), Err(Found::Small));
        assert_eq!(place(&[list(1000)]), Err(Found::Small));
        // Next to nothing would be left behind the cut.
        assert_eq!(place(&[list(1000), list(10)]), Err(Found::Small));
    }

    #[test]
    fn a_second_part_that_depends_on_the_first_is_not_cut() {
        let first = [List { writes: vec![(100, 200)], reads: vec![(500, 600)], written: vec![7], ..list(1) }];
        let rest = |l: List| closed(&first, &[l]);
        assert_eq!(rest(List { reads: vec![(200, 300)], copies: vec![(0, 100)], refreshed: vec![8], ..list(1) }), Found::Cut);
        assert_eq!(rest(List { reads: vec![(199, 300)], ..list(1) }), Found::Reads);
        assert_eq!(rest(List { copies: vec![(0, 101)], ..list(1) }), Found::Reads);
        assert_eq!(rest(List { refreshed: vec![7], ..list(1) }), Found::Reads);
        assert_eq!(rest(List { copies: vec![(599, 700)], ..list(1) }), Found::Writes);
        assert_eq!(rest(List { anywhere: true, ..list(1) }), Found::Anywhere);
    }

    #[test]
    fn a_later_place_is_tried_where_the_first_is_not_free() {
        let mut lists = vec![list(100); 6];
        lists[1].writes = vec![(0, 10)];
        lists[2].reads = vec![(5, 6)];
        assert_eq!(place(&lists), Ok(3));
    }
}
