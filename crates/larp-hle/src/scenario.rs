//! Scenario marks in play.log (`LARP_SCENARIO_MARKS=1`; off otherwise):
//! one INFO line when the pad the title reads starts or stops aiming (left
//! trigger past half), when D-pad Up (the phone) is pressed, and when the
//! direct mouse camera turns fast (a flick: about 60 degrees of yaw within
//! a quarter second). Logging only: nothing the title reads changes. The
//! lines carry the log's own timestamps, so frame times (PresentMon) and
//! trace captures can be cut at the moments the operator aims, snaps behind
//! or opens the phone.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

static ON: LazyLock<bool> = LazyLock::new(|| {
    let on = parse_on(std::env::var("LARP_SCENARIO_MARKS").ok().as_deref());
    if on {
        tracing::info!("scenario marks: on (LARP_SCENARIO_MARKS): aim, phone (D-pad Up) and camera flicks are logged");
    }
    on
});

/// `1`, `on`, `true` or `yes` turn the marks on; anything else leaves them off.
fn parse_on(v: Option<&str>) -> bool {
    matches!(v.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("1" | "on" | "true" | "yes"))
}

/// Whether the marks are on.
pub fn on() -> bool {
    *ON
}

static AIMING: AtomicBool = AtomicBool::new(false);
static UP_HELD: AtomicBool = AtomicBool::new(false);
static PHONE_PRESSES: AtomicU32 = AtomicU32::new(0);
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// D-pad Up in the title's pad bits (`modules::gameinput`).
pub const PAD_UP: u32 = 0x40;

/// What a change of the pad state marks, if anything.
#[derive(Debug, PartialEq, Eq)]
enum PadMark {
    AimStart,
    AimEnd,
    Phone,
}

/// The marks one reading makes against the last one: the left trigger past
/// half starts an aim, below a quarter ends it (no flutter at the edge);
/// D-pad Up going down is one press.
fn pad_marks(aiming: bool, up_held: bool, buttons: u32, left_trigger: f32) -> (bool, bool, Vec<PadMark>) {
    let mut marks = Vec::new();
    let now_aiming = if aiming { left_trigger >= 0.25 } else { left_trigger > 0.5 };
    if now_aiming && !aiming {
        marks.push(PadMark::AimStart);
    } else if !now_aiming && aiming {
        marks.push(PadMark::AimEnd);
    }
    let up = buttons & PAD_UP != 0;
    if up && !up_held {
        marks.push(PadMark::Phone);
    }
    (now_aiming, up, marks)
}

/// A pad reading the title was given: marks aim and phone changes.
pub fn pad(buttons: u32, left_trigger: f32) {
    if !on() {
        return;
    }
    let (aiming, up, marks) =
        pad_marks(AIMING.load(Ordering::Relaxed), UP_HELD.load(Ordering::Relaxed), buttons, left_trigger);
    AIMING.store(aiming, Ordering::Relaxed);
    UP_HELD.store(up, Ordering::Relaxed);
    for m in marks {
        match m {
            PadMark::AimStart => tracing::info!("scenario: aim start (left trigger held)"),
            PadMark::AimEnd => tracing::info!("scenario: aim end"),
            PadMark::Phone => {
                let n = PHONE_PRESSES.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::info!(presses = n, "scenario: D-pad Up (phone) pressed");
            }
        }
    }
}

/// Yaw gathered within the flick window, and the window's start.
struct Flick {
    since_us: u64,
    yaw: f32,
    last_mark_us: u64,
}

static FLICK: Mutex<Flick> = Mutex::new(Flick { since_us: 0, yaw: 0.0, last_mark_us: 0 });
static FLICKS: AtomicU64 = AtomicU64::new(0);

/// The window a flick's turn is gathered over, and the turn that makes one.
const FLICK_WINDOW_US: u64 = 250_000;
const FLICK_RADIANS: f32 = 1.05;
/// No second mark within this of the last one (one fast turn, one line).
const FLICK_QUIET_US: u64 = 400_000;

/// Gathers `yaw` radians at `now_us`; returns the turn when it makes a flick.
fn flick_step(f: &mut Flick, now_us: u64, yaw: f32) -> Option<f32> {
    if now_us.saturating_sub(f.since_us) > FLICK_WINDOW_US {
        f.since_us = now_us;
        f.yaw = 0.0;
    }
    f.yaw += yaw.abs();
    if f.yaw >= FLICK_RADIANS && now_us.saturating_sub(f.last_mark_us) > FLICK_QUIET_US {
        let turned = f.yaw;
        f.last_mark_us = now_us;
        f.since_us = now_us;
        f.yaw = 0.0;
        return Some(turned);
    }
    None
}

/// Mouse motion for the direct camera: `yaw` radians (about; at the base
/// sensitivity). Marks a fast turn.
pub fn camera_yaw(yaw: f32) {
    if !on() || yaw == 0.0 {
        return;
    }
    let now = START.elapsed().as_micros() as u64 + 1;
    let turned = {
        let mut f = FLICK.lock().unwrap_or_else(|e| e.into_inner());
        flick_step(&mut f, now, yaw)
    };
    if let Some(r) = turned {
        let n = FLICKS.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::info!(degrees = (r.to_degrees()).round(), flicks = n, "scenario: camera flick");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_off_unless_asked() {
        assert!(!parse_on(None));
        assert!(!parse_on(Some("0")));
        assert!(!parse_on(Some("")));
        assert!(parse_on(Some("1")));
        assert!(parse_on(Some(" ON ")));
    }

    #[test]
    fn aim_starts_past_half_and_ends_below_a_quarter() {
        let (a, _, m) = pad_marks(false, false, 0, 0.4);
        assert!(!a && m.is_empty());
        let (a, _, m) = pad_marks(false, false, 0, 0.9);
        assert!(a && m == vec![PadMark::AimStart]);
        let (a, _, m) = pad_marks(true, false, 0, 0.3);
        assert!(a && m.is_empty(), "no flutter between a quarter and a half");
        let (a, _, m) = pad_marks(true, false, 0, 0.1);
        assert!(!a && m == vec![PadMark::AimEnd]);
    }

    #[test]
    fn the_phone_is_one_mark_per_press() {
        let (_, up, m) = pad_marks(false, false, PAD_UP, 0.0);
        assert!(up && m == vec![PadMark::Phone]);
        let (_, up, m) = pad_marks(false, true, PAD_UP, 0.0);
        assert!(up && m.is_empty(), "held is not a new press");
        let (_, up, m) = pad_marks(false, true, 0, 0.0);
        assert!(!up && m.is_empty());
    }

    #[test]
    fn a_fast_turn_is_one_flick_and_a_slow_one_none() {
        let mut f = Flick { since_us: 0, yaw: 0.0, last_mark_us: 0 };
        // Slow: 0.1 rad every 100 ms never gathers 1.05 within 250 ms.
        for i in 1..=30 {
            assert_eq!(flick_step(&mut f, 1_000_000 + i * 100_000, 0.1), None);
        }
        // Fast: 0.3 rad every 20 ms.
        let mut f = Flick { since_us: 0, yaw: 0.0, last_mark_us: 0 };
        let marks: Vec<_> =
            (1..=20).filter_map(|i| flick_step(&mut f, 10_000_000 + i * 20_000, -0.3)).collect();
        assert_eq!(marks.len(), 1, "one line per fast turn: {marks:?}");
        assert!(marks[0] >= FLICK_RADIANS);
    }
}
