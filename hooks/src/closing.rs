//! The game's normal exit: telling the server and taking down the router's port mapping.
//!
//! Blacklist never calls `UPLAY_Quit`, the place this used to be done from. It does call
//! `kernel32!ExitProcess` on its way out, before the loader lock and before the rest of the
//! game is torn down, so hook that. `UPLAY_Quit` still calls [`notify`] if a game does call it;
//! the atomic makes the two one.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use retour::static_detour;
use windows::core::s;
use windows::Win32::System::LibraryLoader::GetProcAddress;
use windows::Win32::System::LibraryLoader::LoadLibraryA;

static_detour! {
    static ExitProcessHook: unsafe extern "system" fn(u32);
}

/// Whether the exit has been handled: its closing notification (when normal) and the port
/// mapping's removal are done once.
static NOTIFIED: AtomicBool = AtomicBool::new(false);

/// The code passed to the hooked `ExitProcess`, until one runs: `u64::MAX` is `None`.
static EXIT_CODE: AtomicU64 = AtomicU64::new(u64::MAX);

/// The code passed to the hooked `ExitProcess`, as [`log_closing`](crate::log_closing) wants it.
pub(crate) fn exit_code() -> Option<u32> {
    let code = EXIT_CODE.load(Ordering::SeqCst);
    (code != u64::MAX).then(|| u32::try_from(code).expect("stored from a u32"))
}

/// Tells the server the game is closing normally (once, and only for a normal exit) and
/// removes the router's port mapping (for any exit). Called from `UPLAY_Quit` (normal) and
/// from the hooked `ExitProcess`, where only code 0 is a normal exit.
pub(crate) fn notify(normal: bool) {
    if NOTIFIED.swap(true, Ordering::SeqCst) {
        return;
    }
    if normal {
        crate::api::closing(Duration::from_millis(1500));
    }
    crate::hooks::remove_port_mapping();
}

fn exit_process(code: u32) {
    EXIT_CODE.store(u64::from(code), Ordering::SeqCst);
    notify(is_normal_exit(code));
    unsafe { ExitProcessHook.call(code) };
}

/// Whether an `ExitProcess` code is a normal exit: only zero; anything else is an error.
fn is_normal_exit(code: u32) -> bool {
    code == 0
}

/// Hooks `kernel32!ExitProcess`. Called at start, from `hooks::init`.
pub(crate) unsafe fn install() {
    let kernel32 = LoadLibraryA(s!("kernel32.dll")).unwrap();
    let target = GetProcAddress(kernel32, s!("ExitProcess"));
    crate::hooks::hook!(ExitProcessHook, target, exit_process);
}

/// Unhooks `ExitProcess` when the DLL is unloaded from a running game.
pub(crate) fn deinit() {
    let _ = unsafe { ExitProcessHook.disable() };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exit_code_zero_is_a_normal_exit() {
        assert!(is_normal_exit(0));
        assert!(!is_normal_exit(1));
        assert!(!is_normal_exit(0xC000_0409));
    }

    #[test]
    fn there_is_no_exit_code_until_the_hook_has_run() {
        assert_eq!(exit_code(), None);
    }
}
