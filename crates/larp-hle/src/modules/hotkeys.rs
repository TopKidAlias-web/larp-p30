//! `LARP_NO_HOTKEYS=1` (default off): while the title's window is active,
//! the desktop's and other applications' hot keys (`RegisterHotKey`: the
//! shell's Win+key combinations, a launcher's keys) are not handled; the
//! system's (Alt+Tab, Ctrl+Alt+Del) still are. Run L35: a hot key pressed
//! in play took the foreground for 11 s (frames shown at the refresh's
//! steps, more latency) and the click that took it back stalled the
//! title's message pump 285 ms.
//!
//! How: keyboard Raw Input (usage page 1, usage 6) registered with
//! `RIDEV_NOHOTKEYS` and nothing else, so `WM_KEYDOWN`/`WM_SYSKEYDOWN` and
//! every other keyboard path arrive exactly as before. Raw Input is
//! registered per usage, so the mouse's registration (`gameinput::mouse`)
//! is not touched. It is registered when the title's window is activated
//! and taken away when the application is deactivated, so hot keys work
//! again whenever another application is in front (this does not rest on
//! how Windows applies `RIDEV_NOHOTKEYS` to a window in the background,
//! which its documentation does not say). The process's registrations end
//! with it.
//!
//! If something in the process (a mod) had registered the keyboard first,
//! its registration is kept as it was (target and flags) with
//! `RIDEV_NOHOTKEYS` added, and put back as it was on deactivation; its
//! `WM_INPUT` goes where it went. When the registration is ours, the
//! keyboard `WM_INPUT` it brings to the title's window goes straight to
//! `DefWindowProcW` (nothing asked for it), see [`own_keyboard_input`].

use std::sync::Mutex;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, GetRegisteredRawInputDevices, HRAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_HEADER, RIDEV_NOHOTKEYS, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};

const PAGE_GENERIC: u16 = 0x01;
const USAGE_KEYBOARD: u16 = 0x06;

/// Whether the switch is on (read once; said when it first takes effect).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_NO_HOTKEYS"))
}

/// A keyboard registration: its flags and target window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reg {
    flags: u32,
    target: usize,
}

/// What engaging registers, and what disengaging puts back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Engaged {
    /// The registration made.
    made: Reg,
    /// The registration there was before (a mod's), put back as it was;
    /// none: ours, removed.
    before: Option<Reg>,
}

/// The registration to make for `hwnd`, given the keyboard's current one.
/// None: nothing to do (already without hot keys).
fn plan_engage(current: Option<Reg>, hwnd: usize) -> Option<Engaged> {
    match current {
        Some(r) if r.flags & RIDEV_NOHOTKEYS != 0 => None,
        Some(r) => Some(Engaged { made: Reg { flags: r.flags | RIDEV_NOHOTKEYS, target: r.target }, before: Some(r) }),
        None => Some(Engaged { made: Reg { flags: RIDEV_NOHOTKEYS, target: hwnd }, before: None }),
    }
}

/// What disengaging does, given the keyboard's current registration: put
/// `before` back, remove ours, or nothing (someone registered the keyboard
/// since; theirs stays).
#[derive(Debug, PartialEq, Eq)]
enum Undo {
    Restore(Reg),
    Remove,
    Leave,
}

fn plan_release(engaged: Engaged, current: Option<Reg>) -> Undo {
    if current != Some(engaged.made) {
        return Undo::Leave;
    }
    match engaged.before {
        Some(r) => Undo::Restore(r),
        None => Undo::Remove,
    }
}

static STATE: Mutex<Option<Engaged>> = Mutex::new(None);
/// The window our own registration targets (0: none): read for each
/// `WM_INPUT` without the lock.
static OURS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn set(state: &mut Option<Engaged>, to: Option<Engaged>) {
    *state = to;
    let ours = to.filter(|e| e.before.is_none()).map_or(0, |e| e.made.target);
    OURS.store(ours, std::sync::atomic::Ordering::Release);
}

fn current_keyboard() -> Option<Reg> {
    let mut devices = [RAWINPUTDEVICE { usUsagePage: 0, usUsage: 0, dwFlags: 0, hwndTarget: std::ptr::null_mut() }; 64];
    let mut count = devices.len() as u32;
    // SAFETY: `devices` holds `count` entries.
    let got = unsafe {
        GetRegisteredRawInputDevices(devices.as_mut_ptr(), &mut count, size_of::<RAWINPUTDEVICE>() as u32)
    };
    if got == u32::MAX {
        return None;
    }
    devices[..got as usize]
        .iter()
        .find(|d| d.usUsagePage == PAGE_GENERIC && d.usUsage == USAGE_KEYBOARD)
        .map(|d| Reg { flags: d.dwFlags, target: d.hwndTarget as usize })
}

fn register(flags: u32, target: usize) -> bool {
    let rid = RAWINPUTDEVICE {
        usUsagePage: PAGE_GENERIC,
        usUsage: USAGE_KEYBOARD,
        dwFlags: flags,
        hwndTarget: target as HWND,
    };
    // SAFETY: one device entry.
    unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0 }
}

/// The title's window `hwnd` was activated (`WM_ACTIVATE`, not
/// `WA_INACTIVE`), or the mouse's Raw Input moved to it: hot keys are
/// blocked, the registration (ours) following `hwnd`.
pub fn activated(hwnd: HWND) {
    if !enabled() || hwnd.is_null() {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let current = current_keyboard();
    // Ours, on another of the title's windows: moved to this one.
    if let Some(e) = *state {
        if e.before.is_none() && current == Some(e.made) {
            if e.made.target == hwnd as usize {
                return;
            }
            let made = Reg { flags: RIDEV_NOHOTKEYS, target: hwnd as usize };
            if register(made.flags, made.target) {
                set(&mut state, Some(Engaged { made, before: None }));
            }
            return;
        }
    }
    let Some(plan) = plan_engage(current, hwnd as usize) else { return };
    if register(plan.made.flags, plan.made.target) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::info!(
                mod_registration = plan.before.is_some(),
                "input: LARP_NO_HOTKEYS: other applications' hot keys are not handled while the title's window is \
                 active (Alt+Tab and Ctrl+Alt+Del still are)"
            );
        });
        set(&mut state, Some(plan));
    } else {
        tracing::warn!("input: LARP_NO_HOTKEYS: RegisterRawInputDevices failed; hot keys stay on");
    }
}

/// The mouse's Raw Input moved to `hwnd` (`gameinput::mouse`): the
/// keyboard's registration, if engaged, goes with it.
pub fn follow(hwnd: HWND) {
    if !enabled() || STATE.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
        return;
    }
    activated(hwnd);
}

/// The application was deactivated (`WM_ACTIVATEAPP` 0): hot keys work
/// again.
pub fn deactivated() {
    if !enabled() {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(engaged) = *state else { return };
    set(&mut state, None);
    match plan_release(engaged, current_keyboard()) {
        Undo::Restore(r) => {
            let _ = register(r.flags, r.target);
        }
        // RIDEV_REMOVE takes no window.
        Undo::Remove => {
            let _ = register(RIDEV_REMOVE, 0);
        }
        Undo::Leave => {}
    }
}

/// Whether `WM_INPUT` (`lparam`) at `hwnd` is keyboard input that only our
/// registration brought there: it is given to `DefWindowProcW` and to no
/// one else (nothing in the process asked for it).
pub fn own_keyboard_input(hwnd: HWND, lparam: isize) -> bool {
    if !enabled() {
        return false;
    }
    let ours = OURS.load(std::sync::atomic::Ordering::Acquire);
    if ours == 0 || ours != hwnd as usize {
        return false;
    }
    let mut header = RAWINPUTHEADER { dwType: 0, dwSize: 0, hDevice: std::ptr::null_mut(), wParam: 0 };
    let mut size = size_of::<RAWINPUTHEADER>() as u32;
    // SAFETY: reads the input's header into `header`.
    let got = unsafe {
        GetRawInputData(
            lparam as HRAWINPUT,
            RID_HEADER,
            (&raw mut header).cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    got != u32::MAX && header.dwType == RIM_TYPEKEYBOARD
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 0x1234;

    #[test]
    fn engaging_with_nothing_registered_registers_ours() {
        let e = plan_engage(None, W).unwrap();
        assert_eq!(e.made, Reg { flags: RIDEV_NOHOTKEYS, target: W });
        assert_eq!(e.before, None);
        // Never RIDEV_NOLEGACY: legacy keyboard messages keep arriving.
        assert_eq!(e.made.flags & windows_sys::Win32::UI::Input::RIDEV_NOLEGACY, 0);
    }

    #[test]
    fn a_mods_registration_keeps_its_target_and_flags() {
        let theirs = Reg { flags: windows_sys::Win32::UI::Input::RIDEV_INPUTSINK, target: 0x99 };
        let e = plan_engage(Some(theirs), W).unwrap();
        assert_eq!(e.made, Reg { flags: theirs.flags | RIDEV_NOHOTKEYS, target: 0x99 });
        assert_eq!(e.before, Some(theirs));
        assert_eq!(plan_release(e, Some(e.made)), Undo::Restore(theirs));
    }

    #[test]
    fn already_without_hot_keys_is_left_alone() {
        assert_eq!(plan_engage(Some(Reg { flags: RIDEV_NOHOTKEYS, target: 7 }), W), None);
    }

    #[test]
    fn release_removes_ours_and_leaves_a_newer_one() {
        let e = plan_engage(None, W).unwrap();
        assert_eq!(plan_release(e, Some(e.made)), Undo::Remove);
        assert_eq!(plan_release(e, Some(Reg { flags: 0, target: 5 })), Undo::Leave);
        assert_eq!(plan_release(e, None), Undo::Leave);
    }
}
