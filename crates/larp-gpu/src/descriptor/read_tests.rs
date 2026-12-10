use std::cell::{Cell, RefCell};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

#[derive(Debug, PartialEq)]
enum Step {
    Slept { spins: u32, duration: Duration },
    Copied,
}

thread_local! {
    static SPINS: Cell<u32> = const { Cell::new(0) };
    static STEPS: RefCell<Option<Sender<(Step, Sender<()>)>>> = const { RefCell::new(None) };
}

// Only the instrumented reader pauses. Dropping the reply lets it continue.
fn pause_at(step: Step) {
    STEPS.with_borrow(|steps| {
        if let Some(steps) = steps {
            let (resume, wait) = channel();
            if steps.send((step, resume)).is_ok() {
                let _ = wait.recv();
            }
        }
    });
}

pub(super) fn spin_loop() {
    std::hint::spin_loop();
    SPINS.set(SPINS.get().saturating_add(1));
}

pub(super) fn sleep(duration: Duration) {
    std::thread::sleep(duration);
    pause_at(Step::Slept {
        spins: SPINS.replace(0),
        duration,
    });
}

pub(super) fn read_words<const N: usize>(handle: u64) -> [u32; N] {
    let words = super::read_words(handle);
    pause_at(Step::Copied);
    words
}

#[test]
fn contended_reader_retries_until_the_record_is_published() {
    #[repr(align(32))]
    struct Slot([u32; 8]);
    let mut slot = Slot([0; 8]);
    let record = &raw mut slot.0;
    let handle = record as u64;
    let first = [1; 8];
    let last = [2; 8];

    std::thread::scope(|scope| {
        let (steps, events) = channel();
        let next = || {
            events
                .recv_timeout(Duration::from_secs(10))
                .expect("reader did not reach checkpoint")
        };
        let writer = super::writing(handle);
        // SAFETY: this aligned slot outlives the reader; it has not started yet.
        unsafe { (*record)[0] = first[0] };
        let reader = scope.spawn(move || {
            STEPS.set(Some(steps));
            super::read_record::<8>(handle)
        });

        let (step, resume) = next();
        assert_eq!(
            step,
            Step::Slept {
                spins: super::READ_SPINS,
                duration: Duration::from_millis(1)
            }
        );
        // SAFETY: the reader is paused after sleeping. Finish the partial record.
        unsafe { record.write(first) };
        drop(writer);
        drop(resume);

        // Other tests may briefly write a different slot in the same stripe.
        let resume = loop {
            let (step, resume) = next();
            if step == Step::Copied {
                break resume;
            }
        };
        let writer = super::writing(handle);
        // SAFETY: the reader copied the first record and is paused before validation.
        unsafe { record.write(last) };
        drop(writer);
        drop(events);
        drop(resume);
        assert_eq!(reader.join().unwrap(), last);
    });
}

#[test]
fn a_record_is_its_slot_as_it_lies() {
    #[repr(align(32))]
    struct Slot([u32; 8]);
    let slot = Slot([super::VIEW_TAG, 1, 2, 3, 4, 5, 6, 7]);
    let r = super::staged_record((&raw const slot.0) as u64).expect("a view's record");
    assert_eq!((r.i, r.generation, r.carried), (1, 2, [3, 4, 5, 6, 7]));
    assert_eq!(std::mem::size_of::<super::Record>(), 32);
}

#[test]
fn every_record_has_one_stripe_either_way() {
    for k in 0..1u64 << 16 {
        let handle = 0x2_4000_0000 + k * 32;
        assert!(super::stripe_of(handle, false) < super::STRIPES_IN_ROW);
        let at = super::stripe_of(handle, true);
        assert!(at < super::STRIPES);
        // By 4 KiB: every byte of a slot, and its neighbours, the same.
        assert_eq!(at, super::stripe_of(handle & !4095, true));
    }
}

/// Not a test: eight threads, each writing records at a place of its own and
/// reading each twice, as a table's making and a bind do; by the stripes in a
/// row and by place, alternately.
/// `cargo test --release -p larp-gpu stripe_cost -- --ignored --nocapture`
#[test]
#[ignore]
fn stripe_cost() {
    use std::sync::atomic::{AtomicU64, Ordering, fence};
    let run = |by_place: bool| -> f64 {
        let gate = std::sync::Barrier::new(8);
        let gate = &gate;
        let each: Vec<f64> = std::thread::scope(|s| {
            let t: Vec<_> = (0..8u64)
                .map(|t| {
                    s.spawn(move || {
                        #[repr(align(4096))]
                        struct Page([u64; 8192]);
                        let mut page = Box::new(Page([0; 8192]));
                        let base = page.0.as_mut_ptr() as u64;
                        let at = |h: u64| -> &AtomicU64 { &super::STRIPE[super::stripe_of(h, by_place)].0 };
                        gate.wait();
                        let start = std::time::Instant::now();
                        let mut sum = t;
                        for k in 0..400_000u64 {
                            let h = base + k % 2048 * 32;
                            at(h).fetch_add(1, Ordering::Relaxed);
                            fence(Ordering::Release);
                            // SAFETY: inside the page.
                            unsafe { (h as *mut u64).write_volatile(k) };
                            at(h).fetch_add(super::STRIPE_DONE - 1, Ordering::Release);
                            for _ in 0..2 {
                                let before = at(h).load(Ordering::Acquire);
                                // SAFETY: as above.
                                sum = sum.wrapping_add(unsafe { (h as *const u64).read_volatile() });
                                fence(Ordering::Acquire);
                                sum = sum.wrapping_add(at(h).load(Ordering::Relaxed) ^ before);
                            }
                            for j in 0..30u64 {
                                std::hint::black_box(j);
                            }
                        }
                        std::hint::black_box(sum);
                        start.elapsed().as_nanos() as f64 / 400_000.0
                    })
                })
                .collect();
            t.into_iter().map(|t| t.join().unwrap()).collect()
        });
        each.iter().sum::<f64>() / 8.0
    };
    let mut got = [Vec::new(), Vec::new()];
    for _ in 0..9 {
        for by_place in [false, true] {
            got[usize::from(by_place)].push(run(by_place));
        }
    }
    for (name, g) in ["64 in a row", "by 4 KiB"].iter().zip(&mut got) {
        g.sort_by(f64::total_cmp);
        println!("{name}: {:.1} ns a record written once and read twice (median of 9; {:.1} to {:.1})", g[4], g[0], g[8]);
    }
}
