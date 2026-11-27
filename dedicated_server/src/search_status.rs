//! The player's Quick match search as their game runs it (0.5.7's R9, for 5ee-dedicated's
//! matchmaking board, `misc.SearchStatus`): each search's counts from `game_session_ex.rs`, a
//! run being searches less than [`RUN_GAP`] apart. In memory only, for at most [`MOST`]
//! players; a restart forgets them, and the next search starts a new run.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// Searches further apart than this are two runs (the game searches every few seconds while it
/// looks for a match).
pub const RUN_GAP: Duration = Duration::from_secs(60);
/// A run is still searching while its last search is this recent.
pub const SEARCHING_FOR: Duration = Duration::from_secs(30);
/// The most players kept; past it, the stalest go.
const MOST: usize = 20_000;

/// What one search answered with and left out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub found: u32,
    pub turned_away: u32,
    pub held_for_queue: u32,
    pub blocked: u32,
    pub too_far: u32,
    pub new_match: bool,
}

/// A player's run of searches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub first: Instant,
    pub last: Instant,
    pub searches: u32,
    pub counts: Counts,
}

impl Run {
    pub fn searching(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last) < SEARCHING_FOR
    }
}

static RUNS: LazyLock<Mutex<HashMap<u32, Run>>> = LazyLock::new(Mutex::default);

/// Notes a search by `user` at `now`.
pub fn searched(user: u32, counts: Counts, now: Instant) {
    let mut runs = RUNS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if runs.len() >= MOST && !runs.contains_key(&user) {
        runs.retain(|_, r| now.saturating_duration_since(r.last) < RUN_GAP);
        if runs.len() >= MOST {
            return;
        }
    }
    let run = runs.entry(user).or_insert(Run {
        first: now,
        last: now,
        searches: 0,
        counts,
    });
    if now.saturating_duration_since(run.last) >= RUN_GAP {
        run.first = now;
        run.searches = 0;
    }
    run.last = now;
    run.searches = run.searches.saturating_add(1);
    run.counts = counts;
}

/// `user`'s run of searches, if they've searched within [`RUN_GAP`] of `now`.
pub fn of(user: u32, now: Instant) -> Option<Run> {
    let runs = RUNS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    runs.get(&user).copied().filter(|r| now.saturating_duration_since(r.last) < RUN_GAP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_a_minute_apart_are_two_runs() {
        let t0 = Instant::now();
        let user = 4_000_001;
        let c = |found| Counts { found, ..Counts::default() };
        searched(user, c(0), t0);
        searched(user, c(2), t0 + Duration::from_secs(5));
        let r = of(user, t0 + Duration::from_secs(10)).unwrap();
        assert_eq!((r.searches, r.counts.found, r.first), (2, 2, t0));
        assert!(r.searching(t0 + Duration::from_secs(10)));
        assert!(!r.searching(t0 + Duration::from_secs(40)), "the last search 35 s ago");
        assert!(of(user, t0 + Duration::from_secs(70)).is_none(), "a run over");
        searched(user, c(1), t0 + Duration::from_secs(70));
        let r = of(user, t0 + Duration::from_secs(70)).unwrap();
        assert_eq!((r.searches, r.first), (1, t0 + Duration::from_secs(70)), "a new run");
    }
}
