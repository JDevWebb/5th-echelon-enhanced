//! F9's speed sightings, corroborated (0.5.7): a player is noted as seen moving too fast only
//! when it's well over the game's speed ([`OVER_TIMES`] its ground speed) and at least
//! [`WITNESSES`] different players' games in the same room saw it within [`WINDOW`].
//!
//! 0.5.6's notes (21 days): 237 of 279 sightings were 600-700 at a ground speed of 400, from 35
//! players: the game's own sprint, just over the 1.5 times the add-on counted from. And all but
//! one player's fast sightings came from a single witness: one game catching up on a lagging
//! character looks the same. In memory: a restart starts the counting again.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// How many times its ground speed a character must go to be over.
pub const OVER_TIMES: f32 = 1.75;
/// Different witnesses needed in one room.
pub const WITNESSES: usize = 2;
/// How long a sighting counts towards another witness's.
pub const WINDOW: Duration = Duration::from_secs(300);
/// The most (player, room) kept.
const MOST: usize = 20_000;

/// Whether a sighting is fast enough to count (its top speed over the ground speed).
pub fn fast_enough(max_speed: f32, ground_speed: f32) -> bool {
    ground_speed > 0.0 && max_speed.is_finite() && max_speed >= ground_speed * OVER_TIMES
}

type Sightings = HashMap<(u32, u32), Vec<(u32, Instant)>>;
static SEEN: LazyLock<Mutex<Sightings>> = LazyLock::new(Mutex::default);

/// `witness` saw `player` too fast in `room` at `now`: how many different witnesses have within
/// [`WINDOW`], when that's [`WITNESSES`] or more and this witness is new to it (so each
/// witness is noted once).
pub fn sighted(player: u32, room: u32, witness: u32, now: Instant) -> Option<usize> {
    let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if seen.len() >= MOST && !seen.contains_key(&(player, room)) {
        seen.retain(|_, v| v.iter().any(|(_, at)| now.saturating_duration_since(*at) < WINDOW));
        if seen.len() >= MOST {
            return None;
        }
    }
    let list = seen.entry((player, room)).or_default();
    list.retain(|(_, at)| now.saturating_duration_since(*at) < WINDOW);
    let new = !list.iter().any(|(w, _)| *w == witness);
    list.retain(|(w, _)| *w != witness);
    list.push((witness, now));
    (new && list.len() >= WITNESSES).then_some(list.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sprinting_isnt_fast_enough() {
        assert!(!fast_enough(640.0, 400.0), "the game's own sprint");
        assert!(fast_enough(700.0, 400.0));
        assert!(!fast_enough(f32::NAN, 400.0));
        assert!(!fast_enough(900.0, 0.0));
    }

    #[test]
    fn one_witness_isnt_enough() {
        let t = Instant::now();
        let (p, room) = (7_000_001, 5);
        assert_eq!(sighted(p, room, 1, t), None, "one witness");
        assert_eq!(sighted(p, room, 1, t + Duration::from_secs(60)), None, "the same one again");
        assert_eq!(sighted(p, room + 1, 2, t + Duration::from_secs(70)), None, "another room");
        assert_eq!(sighted(p, room, 2, t + Duration::from_secs(90)), Some(2), "a second witness");
        assert_eq!(sighted(p, room, 2, t + Duration::from_secs(120)), None, "noted once a witness");
        assert_eq!(sighted(p, room, 3, t + Duration::from_secs(130)), Some(3));
        let q = 7_000_002;
        assert_eq!(sighted(q, room, 1, t), None);
        assert_eq!(sighted(q, room, 2, t + Duration::from_secs(301)), None, "the first one's too old");
    }
}
