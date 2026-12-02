//! A player's search options (0.5.8's R10, `Misc.SearchOptions`, for 5ee-dedicated's finding-a-
//! match screen), kept an hour for the matchmaking of their next searches ([`crate::game_session_ex`]):
//!
//! - **Widen after:** searches stay near the player (rooms past [`NEAR_MS`], or the server's own
//!   `far_ms`, left out) until their run of searches is this old, then look everywhere.
//! - **Prefer dedicated hosts:** matches a dedicated host runs come first.
//! - **Start a lobby:** whether the game may host one when nothing is found. The game does it by
//!   itself after two empty searches, which the server can't stop; with this off, a search is
//!   never narrowed to nothing, so it finds a far match rather than leaving the player to host.
//!
//! In memory only, at most [`MOST`] players.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// How long the options are kept.
pub const KEPT: Duration = Duration::from_secs(3600);
/// What "near" is, a round trip in ms, when the server sets no `far_ms`.
pub const NEAR_MS: u32 = 150;
/// The longest a widening wait may be asked for, in seconds.
pub const MAX_WIDEN: u32 = 600;
const MOST: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub widen_after_secs: u32,
    pub prefer_dedicated: bool,
    pub start_lobby: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            widen_after_secs: 0,
            prefer_dedicated: false,
            start_lobby: true,
        }
    }
}

static ALL: LazyLock<Mutex<HashMap<u32, (Options, Instant)>>> = LazyLock::new(Mutex::default);

/// Sets `user`'s options (the widening wait is cut to [`MAX_WIDEN`]). False when too many players
/// have some set.
pub fn set(user: u32, mut options: Options, now: Instant) -> bool {
    options.widen_after_secs = options.widen_after_secs.min(MAX_WIDEN);
    let mut all = ALL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if all.len() >= MOST && !all.contains_key(&user) {
        all.retain(|_, (_, at)| now.saturating_duration_since(*at) < KEPT);
        if all.len() >= MOST {
            return false;
        }
    }
    if options == Options::default() {
        all.remove(&user);
    } else {
        all.insert(user, (options, now));
    }
    true
}

/// `user`'s options and the seconds they're still kept; the defaults (0 left) when none are set.
pub fn of(user: u32, now: Instant) -> (Options, u32) {
    let mut all = ALL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(&(options, at)) = all.get(&user) else {
        return (Options::default(), 0);
    };
    let age = now.saturating_duration_since(at);
    if age >= KEPT {
        all.remove(&user);
        return (Options::default(), 0);
    }
    (options, u32::try_from((KEPT - age).as_secs()).unwrap_or(u32::MAX))
}

/// How a search by a player with `options`, whose run of searches is `run_secs` old, is limited:
/// the round trip past which rooms are left out (0: no limit of the player's own, the server's
/// `far_ms` as set) and whether they're left out even when nothing nearer matches.
pub fn limit(options: Options, run_secs: u64, server_far_ms: u32) -> (u32, bool) {
    if options.widen_after_secs == 0 || !options.start_lobby || run_secs >= u64::from(options.widen_after_secs) {
        return (0, false);
    }
    (if server_far_ms > 0 { server_far_ms } else { NEAR_MS }, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_kept_an_hour_and_defaults_are_not_kept() {
        let (user, now) = (8_300_001, Instant::now());
        assert_eq!(of(user, now), (Options::default(), 0));
        let o = Options {
            widen_after_secs: 9_999,
            prefer_dedicated: true,
            start_lobby: true,
        };
        assert!(set(user, o, now));
        let (got, left) = of(user, now + Duration::from_secs(60));
        assert_eq!((got.widen_after_secs, got.prefer_dedicated, left), (MAX_WIDEN, true, 3_540));
        assert_eq!(of(user, now + KEPT).1, 0, "lapsed");
        set(user, o, now);
        set(user, Options::default(), now);
        assert_eq!(of(user, now), (Options::default(), 0), "back to the defaults");
    }

    #[test]
    fn a_search_is_narrow_until_it_widens() {
        let o = Options {
            widen_after_secs: 120,
            prefer_dedicated: false,
            start_lobby: true,
        };
        assert_eq!(limit(o, 30, 0), (NEAR_MS, true));
        assert_eq!(limit(o, 30, 90), (90, true), "the server's own near");
        assert_eq!(limit(o, 120, 0), (0, false), "widened");
        assert_eq!(limit(Options::default(), 0, 0), (0, false), "no options: the server's own");
        let no_lobby = Options { start_lobby: false, ..o };
        assert_eq!(limit(no_lobby, 30, 0), (0, false), "never narrowed to nothing when the game may not host");
    }
}
