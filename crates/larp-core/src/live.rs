//! Switches that change while the title runs, and a test that alternates
//! them by itself.
//!
//! A [`Live`] reads its variable as [`crate::switch::on`] does, once, unless
//! `LARP_AB` names it: `LARP_AB=LARP_X,LARP_Y` turns each named switch on and
//! off through the run, one at a time, the others off, in the order off, on,
//! on, off for each ([`phase`]). A phase is [`LINES`] of the frame lines in the log
//! (about five seconds each), and changes where one ends, so a frame line is
//! of one phase. Each change is said in the log (`live: ...`). Nothing
//! changes outside the world ([`WORLD`] draws a frame).
//!
//! Only for a change that is right at any moment, whichever way it stood a
//! moment ago: what it decides must be decided again at each use, or the
//! user of both sides must accept what the other made.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

const OFF: u8 = 1;
const ON: u8 = 2;

/// Frame lines a phase lasts. The first of them is for settling: leave it
/// out of what is compared.
pub const LINES: u32 = 3;
/// Draws a frame from which a frame line is of the world.
pub const WORLD: f64 = 3000.0;

/// The switches asked of so far.
static KNOWN: Mutex<Vec<&'static Live>> = Mutex::new(Vec::new());

/// A switch that may change while the title runs: a `static`, asked with
/// [`Live::on`] at each use.
pub struct Live {
    name: &'static str,
    /// 0 until first asked, then [`OFF`] or [`ON`].
    state: AtomicU8,
}

impl Live {
    pub const fn new(name: &'static str) -> Live {
        Live { name, state: AtomicU8::new(0) }
    }

    /// Whether the switch is on now.
    #[inline]
    pub fn on(&'static self) -> bool {
        match self.state.load(Relaxed) {
            0 => self.first(),
            state => state == ON,
        }
    }

    /// Whether the switch is on, or `LARP_AB` may turn it on later: what it
    /// needs placed before the title runs is placed then.
    pub fn asked(&'static self) -> bool {
        self.on() || tested().iter().any(|n| n == self.name)
    }

    #[cold]
    fn first(&'static self) -> bool {
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        if self.state.load(Relaxed) == 0 {
            let state = if tested().iter().any(|n| n == self.name) {
                known.push(self);
                OFF
            } else if crate::switch::on(self.name) {
                ON
            } else {
                OFF
            };
            self.state.store(state, Relaxed);
        }
        self.state.load(Relaxed) == ON
    }
}

/// The names in `LARP_AB`.
fn tested() -> &'static [String] {
    static TESTED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    TESTED.get_or_init(|| names(&std::env::var("LARP_AB").unwrap_or_default()))
}

fn names(value: &str) -> Vec<String> {
    value.split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned).collect()
}

/// Which of `count` switches is on in phase `number`: none, or one.
pub fn phase(number: u32, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let on = matches!(number % 4, 1 | 2);
    on.then_some((number / 4) as usize % count)
}

/// To be called where a frame line has just been logged, with its draws a
/// frame: ends the phase if it has lasted.
pub fn frame_line(draws: f64) {
    let tested = tested();
    if tested.is_empty() {
        return;
    }
    // Lines of the phase so far, and its number; none before the world.
    static AT: Mutex<Option<(u32, u32)>> = Mutex::new(None);
    let mut at = AT.lock().unwrap_or_else(|e| e.into_inner());
    if draws < WORLD {
        // The phase begins again when the world is back.
        if let Some((lines, _)) = &mut *at {
            *lines = 0;
        }
        return;
    }
    let number = match &mut *at {
        None => 0,
        Some((lines, number)) => {
            *lines += 1;
            if *lines < LINES {
                return;
            }
            *number + 1
        }
    };
    *at = Some((0, number));
    let on = phase(number, tested.len()).map(|i| tested[i].as_str());
    let known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    for switch in known.iter() {
        switch.state.store(if on == Some(switch.name) { ON } else { OFF }, Relaxed);
    }
    let of = tested[(number / 4) as usize % tested.len()].as_str();
    if !known.iter().any(|s| s.name == of) {
        tracing::warn!("live: {of} is named in LARP_AB and nothing has asked for it yet: its phases change nothing");
    }
    tracing::info!("live: phase {number} begins, of {of}: {}", if on.is_some() { "on" } else { "off" });
}

#[cfg(test)]
mod tests {
    use super::{Live, names, phase};

    #[test]
    fn each_switch_goes_off_on_on_off_in_turn() {
        let got: Vec<_> = (0..10).map(|n| phase(n, 2)).collect();
        assert_eq!(got, [None, Some(0), Some(0), None, None, Some(1), Some(1), None, None, Some(0)]);
    }

    #[test]
    fn no_switch_named_changes_nothing() {
        assert_eq!(phase(1, 0), None);
        assert!(names("").is_empty());
        assert_eq!(names(" LARP_A , ,LARP_B"), ["LARP_A", "LARP_B"]);
    }

    #[test]
    fn a_switch_not_named_and_not_set_is_off() {
        static S: Live = Live::new("LARP_TEST_LIVE_UNSET");
        assert!(!S.on());
        assert!(!S.on());
    }
}
