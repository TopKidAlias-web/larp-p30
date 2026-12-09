//! `LARP_MOD_WINDOWS_QUIET=1` (default off): a mod's window thread that
//! sleeps between looks at its messages answers messages sent to its
//! windows while it sleeps, so the title's thread that sent them does not
//! wait out the sleep.
//!
//! Run L35's 315.7 ms frame: a click re-activated the title's window; the
//! activation's `SetWindowPos` sent the position messages to the windows
//! the title's window owns, among them ViceHook's overlay (`ViceHookOverlay`:
//! a layered, click-through, topmost, never-activated popup owned by the
//! title's window, drawn with `UpdateLayeredWindow` for Kerosene's menu, its
//! class's procedure `DefWindowProcW`). The thread that owns it loops
//! `WaitForSingleObject(event, 250)` then `PeekMessageW`/`DispatchMessageW`:
//! sent messages wait for the next look, and the title's render-phase thread
//! (in its own `PeekMessageA`) waited 285 ms, two sends one look apart.
//!
//! ViceHook.dll's one `WaitForSingleObject` (its import, called only by
//! that loop) is pointed at [`quiet_wait`]: the same wait, the same result
//! (the handle's or the timeout's), except that messages *sent* to the
//! thread's windows while it waits are answered then (`PeekMessageW` with
//! `PM_NOREMOVE | PM_QS_SENDMESSAGE`, which dispatches sent messages only:
//! posted messages and input stay queued for the loop's own `PeekMessageW`).
//! A sent message is answered at a wait in any message-waiting thread; here
//! by `DefWindowProcW`, as at the loop's next look, with no work of the
//! mod's in progress (its thread is in the wait). On a thread that is not
//! a GUI thread the wait is the system's, unchanged.
//!
//! The overlay cannot instead be made a message-only window
//! (`SetParent(HWND_MESSAGE)`): it is the menu's picture, shown over the
//! title's window, and a message-only window is never shown.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsGUIThread, MSG, MsgWaitForMultipleObjectsEx, PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW, QS_SENDMESSAGE,
};
use windows_sys::core::w;

/// The modules whose wait is replaced (file names, as loaded).
const MODULES: &[&str] = &["ViceHook.dll"];

/// Whether the switch is on (read once).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_core::switch::on("LARP_MOD_WINDOWS_QUIET"))
}

type Wait = unsafe extern "system" fn(HANDLE, u32) -> u32;

/// The import's value before ours (the system's `WaitForSingleObject`).
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static DONE: AtomicBool = AtomicBool::new(false);
/// When the last look for the module was, in ms since the first.
static LAST_TRY: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1
}

/// Called from the title's window procedure for each message: looks for
/// the mod (at most once a second) until its import has been replaced.
#[inline]
pub fn poll() {
    if DONE.load(Ordering::Relaxed) || !enabled() {
        return;
    }
    let now = now_ms();
    let last = LAST_TRY.load(Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < 1000 {
        return;
    }
    LAST_TRY.store(now, Ordering::Relaxed);
    try_patch();
}

fn try_patch() {
    for name in MODULES {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: a module name; no reference is taken.
        let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
        if module.is_null() {
            continue;
        }
        // SAFETY: kernel32 is loaded in every process.
        let system = unsafe {
            GetProcAddress(GetModuleHandleW(w!("kernel32.dll")), c"WaitForSingleObject".as_ptr().cast())
        };
        let Some(system) = system else { continue };
        // SAFETY: `module` is a loaded image.
        let slot = unsafe { import_slot(module as usize, b"kernel32.dll", b"WaitForSingleObject") };
        let Some(slot) = slot else {
            tracing::info!(module = name, "mod windows: no WaitForSingleObject import; left as it is");
            DONE.store(true, Ordering::Relaxed);
            return;
        };
        // SAFETY: an aligned import-table entry of a loaded image.
        let entry = unsafe { AtomicUsize::from_ptr(slot) };
        let current = entry.load(Ordering::Acquire);
        if current != system as usize {
            tracing::info!(module = name, "mod windows: its WaitForSingleObject import is not the system's; left as it is");
            DONE.store(true, Ordering::Relaxed);
            return;
        }
        ORIGINAL.store(current, Ordering::Release);
        let mut old: PAGE_PROTECTION_FLAGS = 0;
        // SAFETY: the entry's page, made writable for the store and put back.
        unsafe {
            if VirtualProtect(slot.cast(), size_of::<usize>(), PAGE_READWRITE, &mut old) == 0 {
                tracing::warn!(module = name, "mod windows: VirtualProtect failed; left as it is");
                DONE.store(true, Ordering::Relaxed);
                return;
            }
            entry.store(quiet_wait as Wait as usize, Ordering::Release);
            let mut back: PAGE_PROTECTION_FLAGS = 0;
            VirtualProtect(slot.cast(), size_of::<usize>(), old, &mut back);
        }
        tracing::info!(
            module = name,
            "mod windows: its waits answer messages sent to its windows (LARP_MOD_WINDOWS_QUIET); the title's thread \
             no longer waits out its sleep"
        );
        DONE.store(true, Ordering::Relaxed);
        return;
    }
}

/// The import address table entry of `dll!function` in the image at
/// `base`, found by name through the import descriptors.
///
/// # Safety
/// `base` is a loaded PE image.
unsafe fn import_slot(base: usize, dll: &[u8], function: &[u8]) -> Option<*mut usize> {
    // SAFETY (all reads): within the loaded image's headers and import
    // directory, as its headers describe them.
    unsafe {
        let rd32 = |at: usize| std::ptr::read_unaligned(at as *const u32);
        let rd64 = |at: usize| std::ptr::read_unaligned(at as *const u64);
        let cstr = |at: usize| std::ffi::CStr::from_ptr(at as *const std::ffi::c_char).to_bytes();
        if std::ptr::read_unaligned(base as *const u16) != 0x5A4D {
            return None;
        }
        let nt = base + rd32(base + 0x3C) as usize;
        if rd32(nt) != 0x0000_4550 || std::ptr::read_unaligned((nt + 24) as *const u16) != 0x20B {
            return None;
        }
        // PE32+: the data directories start at optional header + 112; the
        // import directory is the second.
        let imports = rd32(nt + 24 + 112 + 8) as usize;
        if imports == 0 {
            return None;
        }
        let mut desc = base + imports;
        loop {
            let names = rd32(desc) as usize;
            let name = rd32(desc + 12) as usize;
            let thunks = rd32(desc + 16) as usize;
            if name == 0 && thunks == 0 {
                return None;
            }
            if cstr(base + name).eq_ignore_ascii_case(dll) {
                let lookup = if names != 0 { names } else { thunks };
                let mut i = 0usize;
                loop {
                    let entry = rd64(base + lookup + i * 8);
                    if entry == 0 {
                        break;
                    }
                    if entry & (1 << 63) == 0 && cstr(base + (entry as usize & 0x7FFF_FFFF) + 2) == function {
                        return Some((base + thunks + i * 8) as *mut usize);
                    }
                    i += 1;
                }
            }
            desc += 20;
        }
    }
}

/// `WaitForSingleObject` that answers sent messages while it waits (module
/// comment): the same results, at the same times, as the system's.
unsafe extern "system" fn quiet_wait(handle: HANDLE, ms: u32) -> u32 {
    // SAFETY: set before the entry pointed here.
    let original: Wait = unsafe { std::mem::transmute::<usize, Wait>(ORIGINAL.load(Ordering::Acquire)) };
    // SAFETY: asks without making the thread a GUI thread.
    if unsafe { IsGUIThread(0) } == 0 {
        // SAFETY: the caller's arguments.
        return unsafe { original(handle, ms) };
    }
    let start = std::time::Instant::now();
    let mut spins = 0u32;
    loop {
        let left = if ms == INFINITE {
            INFINITE
        } else {
            let gone = start.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
            ms.saturating_sub(gone)
        };
        if left == 0 {
            // The time is up: the handle's state now, as the system's
            // wait gives it at its timeout.
            // SAFETY: the caller's handle.
            return unsafe { original(handle, 0) };
        }
        // SAFETY: one handle, the caller's.
        let r = unsafe { MsgWaitForMultipleObjectsEx(1, &handle, left, QS_SENDMESSAGE, 0) };
        if r != WAIT_OBJECT_0 + 1 {
            debug_assert!(r == WAIT_OBJECT_0 || r == WAIT_TIMEOUT || r == WAIT_FAILED || r == 0x80);
            return r;
        }
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: answers sent messages only; nothing is removed.
        unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE) };
        spins += 1;
        if spins > 1000 {
            // Woken for sent messages over and over: the system's wait
            // for what is left.
            // SAFETY: the caller's handle.
            return unsafe { original(handle, left) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

    fn install_original() {
        ORIGINAL.store(WaitForSingleObject as Wait as usize, Ordering::Release);
    }

    #[test]
    fn finds_its_own_import_of_wait_for_single_object() {
        // The test binary imports it (through std): the slot holds the
        // system's function.
        // SAFETY: our own image.
        let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
        // SAFETY: as above.
        let slot = unsafe { import_slot(base, b"KERNEL32.dll", b"WaitForSingleObject") };
        if let Some(slot) = slot {
            let system = unsafe {
                GetProcAddress(GetModuleHandleW(w!("kernel32.dll")), c"WaitForSingleObject".as_ptr().cast())
            }
            .unwrap() as usize;
            assert_eq!(unsafe { *slot }, system);
        }
        // SAFETY: as above.
        assert!(unsafe { import_slot(base, b"no-such.dll", b"WaitForSingleObject") }.is_none());
    }

    /// ViceHook 0.3.2 as run L35 loaded it, if it is on this machine: its
    /// import is found where its own headers put it (dumpbin: IAT entry at
    /// RVA 0x47128).
    #[test]
    fn finds_vicehooks_import() {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW};
        let path = w!("D:\\GTAVI\\victory-fork-main\\development\\larp-run-124\\Larp\\mods\\ViceHook.dll");
        // SAFETY: mapped as an image only (no code runs), freed here.
        unsafe {
            let m = LoadLibraryExW(path, std::ptr::null_mut(), LOAD_LIBRARY_AS_IMAGE_RESOURCE);
            if m.is_null() {
                return;
            }
            let base = (m as usize) & !3;
            let slot = import_slot(base, b"KERNEL32.dll", b"WaitForSingleObject");
            FreeLibrary(m);
            assert_eq!(slot.map(|s| s as usize - base), Some(0x47128));
        }
    }

    #[test]
    fn same_results_as_the_system_wait() {
        install_original();
        // SAFETY: plain event handles, closed here.
        unsafe {
            let e = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            assert_eq!(quiet_wait(e, 0), WAIT_TIMEOUT);
            let t = std::time::Instant::now();
            assert_eq!(quiet_wait(e, 30), WAIT_TIMEOUT);
            assert!(t.elapsed() >= std::time::Duration::from_millis(25));
            SetEvent(e);
            assert_eq!(quiet_wait(e, 1000), WAIT_OBJECT_0);
            assert_eq!(quiet_wait(e, INFINITE), WAIT_OBJECT_0);
            CloseHandle(e);
        }
    }

    #[test]
    fn a_gui_thread_answers_a_sent_message_during_the_wait() {
        use windows_sys::Win32::UI::WindowsAndMessaging as wm;
        install_original();
        let (tx, rx) = std::sync::mpsc::channel::<usize>();
        let waiter = std::thread::spawn(move || unsafe {
            let hwnd = wm::CreateWindowExW(
                0,
                w!("STATIC"),
                w!("quiet"),
                0,
                0,
                0,
                0,
                0,
                wm::HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            assert!(!hwnd.is_null());
            tx.send(hwnd as usize).unwrap();
            let e = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            // As the mod's loop: a 600 ms sleep with nothing signalled.
            let r = quiet_wait(e, 600);
            CloseHandle(e);
            wm::DestroyWindow(hwnd);
            r
        });
        let hwnd = rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let t = std::time::Instant::now();
        let mut result = 0usize;
        // SAFETY: a window of the waiting thread, alive until it returns.
        let ok = unsafe {
            wm::SendMessageTimeoutW(hwnd as _, wm::WM_NULL, 0, 0, wm::SMTO_NORMAL, 5000, &mut result)
        };
        let took = t.elapsed();
        assert_ne!(ok, 0);
        assert!(took < std::time::Duration::from_millis(200), "the send waited {took:?}");
        assert_eq!(waiter.join().unwrap(), WAIT_TIMEOUT);
    }
}
