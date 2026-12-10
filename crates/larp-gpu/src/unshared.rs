//! `LARP_UNSHARED` ([`ON`]): what the recording threads did at every draw to
//! one line of memory they all share, done without it.
//!
//! Measured on a streaming drive (L40, 712-722 s, 379 frames): of the 73
//! processor samples a frame in this layer's code, 19 lay at an atomic
//! read-modify-write, and over four of those at a line that all eight
//! recording threads write at every draw. Those are:
//!
//! - the count of references on the copies that last for the run, taken and
//!   let go at every look-up of one (the fed heap's, the large buffers of
//!   [`crate::pieces`]), and the lock over the list of the latter: such a
//!   copy is never let go, so it is lent with nothing counted ([`Lent`]);
//! - the counts of draws, dispatches and constant views read in place: a
//!   thread counts on a line of its own ([`Tally`]);
//! - the note that a pipeline was bound once: written at the first bind only.
//!
//! Flip class: clean. Each is decided anew at each use, what either side
//! gives is the same copy or the same count, and nothing is kept.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::shadow::Shadow;

/// The switch. It may turn while the title runs.
pub(crate) static ON: larp_core::live::Live = larp_core::live::Live::new("LARP_UNSHARED");

/// A copy as a look-up gives it: lent, where it lasts for the run, with
/// nothing counted; else with a reference of its own.
#[derive(Clone)]
pub(crate) enum Lent {
    Lasting(&'static Arc<Shadow>),
    Counted(Arc<Shadow>),
}

impl std::ops::Deref for Lent {
    type Target = Arc<Shadow>;

    #[inline]
    fn deref(&self) -> &Arc<Shadow> {
        match self {
            Lent::Lasting(copy) => copy,
            Lent::Counted(copy) => copy,
        }
    }
}

impl Lent {
    /// The lasting copy `copy`: lent with the switch on, counted as before
    /// with it off.
    #[inline]
    pub(crate) fn lasting(copy: &'static Arc<Shadow>) -> Lent {
        if ON.on() { Lent::Lasting(copy) } else { Lent::Counted(copy.clone()) }
    }
}

/// A number in a pair of lines of its own (a processor fetches them in
/// pairs): a write of it takes no other number's line.
#[repr(align(128))]
pub(crate) struct Apart(pub(crate) AtomicU64);

/// Lines a [`Tally`] has for threads. More threads than this share some,
/// which costs time and no counts.
const PLACES: usize = 64;

/// A count that many threads add to and few read.
pub(crate) struct Tally {
    all: Apart,
    own: [Apart; PLACES],
}

impl Tally {
    pub(crate) const fn new() -> Tally {
        Tally { all: Apart(AtomicU64::new(0)), own: [const { Apart(AtomicU64::new(0)) }; PLACES] }
    }

    #[inline]
    pub(crate) fn add(&self, n: u64) {
        let to = if ON.on() { &self.own[place()] } else { &self.all };
        to.0.fetch_add(n, Relaxed);
    }

    /// All that was added, either way.
    pub(crate) fn total(&self) -> u64 {
        self.own.iter().fold(self.all.0.load(Relaxed), |sum, c| sum.wrapping_add(c.0.load(Relaxed)))
    }

    /// All that was added since the last take.
    pub(crate) fn take(&self) -> u64 {
        self.own.iter().fold(self.all.0.swap(0, Relaxed), |sum, c| sum.wrapping_add(c.0.swap(0, Relaxed)))
    }
}

/// The calling thread's place in every [`Tally`].
#[inline]
fn place() -> usize {
    thread_local! {
        static PLACE: usize = {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            NEXT.fetch_add(1, Relaxed) as usize % PLACES
        };
    }
    PLACE.with(|p| *p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tally_holds_what_every_thread_added_on_both_sides() {
        static T: Tally = Tally::new();
        std::thread::scope(|s| {
            for _ in 0..PLACES + 9 {
                s.spawn(|| {
                    for _ in 0..1000 {
                        T.add(1);
                        T.own[place()].0.fetch_add(2, Relaxed);
                    }
                });
            }
        });
        let all = (PLACES as u64 + 9) * 3000;
        assert_eq!(T.total(), all);
        assert_eq!(T.take(), all);
        assert_eq!(T.total(), 0);
    }

    #[test]
    fn a_line_of_its_own() {
        assert_eq!(std::mem::align_of::<Apart>(), 128);
        assert_eq!(std::mem::size_of::<Apart>(), 128);
    }

    /// Not a test: the cost a thread pays for the copy and the count of one
    /// look-up, eight threads at once, shared against not. Runs of the two
    /// alternate. `cargo test --release -p larp-gpu unshared -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn cost() {
        const N: u32 = 400_000;
        let lock: &'static std::sync::RwLock<Vec<Option<Arc<u64>>>> =
            Box::leak(Box::new(std::sync::RwLock::new(vec![Some(Arc::new(7u64))])));
        let copy: &'static Arc<u64> = Box::leak(Box::new(lock.read().unwrap()[0].clone().unwrap()));
        static COUNT: Tally = Tally::new();
        let threads = |f: &(dyn Fn() + Sync)| -> f64 {
            let gate = std::sync::Barrier::new(8);
            let each: Vec<f64> = std::thread::scope(|s| {
                let t: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            gate.wait();
                            let at = std::time::Instant::now();
                            for _ in 0..N {
                                f();
                                // (Some work between, as a draw has.)
                                for k in 0..40u64 {
                                    std::hint::black_box(k);
                                }
                            }
                            at.elapsed().as_nanos() as f64 / f64::from(N)
                        })
                    })
                    .collect();
                t.into_iter().map(|t| t.join().unwrap()).collect()
            });
            each.iter().sum::<f64>() / 8.0
        };
        let work = || {};
        let pieces_before = || drop(std::hint::black_box(lock.read().unwrap()[0].clone()));
        let fed_before = || drop(std::hint::black_box(copy.clone()));
        let after = || {
            std::hint::black_box(copy);
        };
        let count_before = || {
            COUNT.all.0.fetch_add(1, Relaxed);
        };
        let count_after = || {
            COUNT.own[place()].0.fetch_add(1, Relaxed);
        };
        let cases: [(&str, &(dyn Fn() + Sync)); 6] = [
            ("nothing", &work),
            ("piece, lock and count", &pieces_before),
            ("lasting copy, counted", &fed_before),
            ("lasting copy, lent", &after),
            ("one count", &count_before),
            ("count of its own", &count_after),
        ];
        let mut got = vec![Vec::new(); cases.len()];
        for _ in 0..9 {
            for (i, (_, f)) in cases.iter().enumerate() {
                got[i].push(threads(f));
            }
        }
        for (i, (name, _)) in cases.iter().enumerate() {
            got[i].sort_by(f64::total_cmp);
            println!("{name}: {:.1} ns a use (median of 9; {:.1} to {:.1})", got[i][4], got[i][0], got[i][8]);
        }
    }
}
