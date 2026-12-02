//! **peer-wait-fix** (the crash review of 1 Dec 2026, November's freezes): the game's wait for
//! every peer, at co-op checkpoints and at Spies vs Mercs round starts, is a loop (DX11 fn
//! `0x88d6d0`, DX9 `0xb28220`) that sleeps 9 ms at a time for up to 60 s without reading its
//! window's messages. After 5 s of that Windows marks the game "not responding" (the window
//! goes white and ghosts, and the player closes it): 11 freezes from 11 players in November,
//! 4 of which ended the game, the largest group of freezes once they're grouped by what the
//! main thread was doing.
//!
//! The loop's `call [Sleep]` goes to [`peer_sleep`] instead: it sleeps as asked, and every 250 ms
//! it also looks at the thread's message queue (`PeekMessageW`, no message removed), which is
//! all Windows asks of a responsive window. While it does, a window message sent from another
//! thread is handled as it would be in the game's own message loop; a posted one (the close
//! button, Alt+F4) waits in the queue until the wait is over. The wait itself, how
//! long it lasts and what it waits for, is the game's, unchanged. A long wait is logged.
//!
//! Done by pointing the call's operand at a pointer to the function: the game's code isn't
//! otherwise touched, and nothing is added to the loop but the look at the messages.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use hooks_addresses::crash_fixes::peer_wait;
use tracing::info;
use tracing::warn;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Threading::Sleep;
use windows::Win32::UI::WindowsAndMessaging::PeekMessageW;
use windows::Win32::UI::WindowsAndMessaging::MSG;
use windows::Win32::UI::WindowsAndMessaging::PM_NOREMOVE;

/// What the call's operand points at: [`peer_sleep`]'s address.
static SLEEP_THUNK: AtomicUsize = AtomicUsize::new(0);
/// Waits that went past [`LONG_AFTER`] (each counted once): freezes the game would have shown.
static LONG_WAITS: AtomicU32 = AtomicU32::new(0);

/// Sleeps this close together are one wait (a pass of the game's loop can take a good while
/// when the other games are slow to answer).
const SAME_WAIT: Duration = Duration::from_secs(3);
/// A wait is said to be long from this on.
const LONG_AFTER: Duration = Duration::from_secs(2);
/// How often the thread's messages are looked at, in any wait: Windows asks a window to answer
/// within 5 s, and a look costs nothing.
const LOOK_EVERY: Duration = Duration::from_millis(250);
/// How often a long wait is logged.
const LOG_EVERY: Duration = Duration::from_secs(10);

struct Wait {
    started: Instant,
    last_sleep: Instant,
    last_look: Instant,
    last_log: Instant,
    counted: bool,
}

static WAIT: Mutex<Option<Wait>> = Mutex::new(None);

/// Whether a wait that last slept at `last_sleep` is over by `now`.
fn is_over(last_sleep: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_sleep) > SAME_WAIT
}

/// Whether the thread's messages are due a look at `now`, the last having been at `last_look`.
fn look_due(last_look: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_look) >= LOOK_EVERY
}

/// Whether the first sleep of the run was said (once, so a run's log shows the fix is reached).
static SAID_FIRST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The game's `Sleep(ms)` in the peer wait.
unsafe extern "system" fn peer_sleep(ms: u32) {
    Sleep(ms);
    if !SAID_FIRST.swap(true, Ordering::Relaxed) {
        info!("peer wait: the game's first wait for the other players' games (the fix is in the loop)");
    }
    let now = Instant::now();
    // What's to be done is worked out under the lock; the look at the messages (which can run
    // the game's own window code) and the logging are not.
    let (look, said) = {
        let mut guard = WAIT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ended = None;
        if guard.as_ref().is_some_and(|w| is_over(w.last_sleep, now)) {
            ended = guard.take().filter(|w| w.counted).map(|w| w.last_sleep.saturating_duration_since(w.started));
        }
        let w = guard.get_or_insert(Wait {
            started: now,
            last_sleep: now,
            last_look: now,
            last_log: now,
            counted: false,
        });
        w.last_sleep = now;
        let waited = now.saturating_duration_since(w.started);
        let look = look_due(w.last_look, now);
        if look {
            w.last_look = now;
        }
        let mut said = Vec::new();
        if let Some(took) = ended {
            said.push(format!("peer wait: ended after {} s", took.as_secs()));
        }
        if waited >= LONG_AFTER && !w.counted {
            w.counted = true;
            w.last_log = now;
            LONG_WAITS.fetch_add(1, Ordering::Relaxed);
            said.push(format!(
                "peer wait: the game has waited for the other players' games {} s: keeping its window answering",
                waited.as_secs()
            ));
        } else if w.counted && now.saturating_duration_since(w.last_log) >= LOG_EVERY {
            w.last_log = now;
            said.push(format!("peer wait: still waiting for the other players' games, {} s", waited.as_secs()));
        }
        (look, said)
    };
    if look {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
    }
    for line in said {
        info!("{line}");
    }
}

/// Points the peer wait's `call [Sleep]` at [`peer_sleep`]. Once, at startup, before the game
/// reaches a wait.
pub unsafe fn guard_peer_wait() {
    let Some(image) = crate::game_image() else {
        warn!("peer-wait-fix: the game's sections weren't found -> skipped");
        return;
    };
    let wait = match peer_wait::locate(&image) {
        Ok(w) => w,
        Err(what) => {
            warn!("peer-wait-fix: {what} -> skipped (unknown build?)");
            return;
        }
    };
    SLEEP_THUNK.store(peer_sleep as usize, Ordering::Relaxed);
    let thunk = std::ptr::addr_of!(SLEEP_THUNK) as u32;
    if crate::writemem(wait.operand as *mut u8, &thunk.to_le_bytes()) {
        crate::fix_stats::installed("peer-wait-fix", &[&LONG_WAITS]);
        info!("peer-wait-fix: the peer wait's sleep @ {:#010x} keeps the window answering in a wait", wait.operand - 2);
    } else {
        warn!("peer-wait-fix: its operand didn't go in");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleeps_close_together_are_one_wait() {
        let t = Instant::now();
        assert!(!is_over(t, t + Duration::from_millis(40)));
        assert!(!is_over(t, t + SAME_WAIT));
        assert!(is_over(t, t + SAME_WAIT + Duration::from_millis(1)));
    }

    #[test]
    fn the_messages_are_looked_at_every_quarter_second() {
        let t = Instant::now();
        assert!(!look_due(t, t + Duration::from_millis(100)));
        assert!(look_due(t, t + LOOK_EVERY));
    }
}
