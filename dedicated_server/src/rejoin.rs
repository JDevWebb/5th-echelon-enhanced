//! A seat kept for a player whose connection was lost in a public match (0.5.8's R12,
//! `Misc.Rejoin`, for 5ee-dedicated's error card "Reconnect now"). When a member's game stops
//! answering (not a quit, not a second sign-in), the match's seat is theirs for [`HELD_FOR`]:
//! searches and the lobby browser leave it alone as they do a queued player's, and the player,
//! signed in again, can ask for the join back. The game takes it from there: a seat held does
//! not make a game rejoin a running match by itself.
//!
//! In memory only; a restart forgets the seats. At most [`MOST`] players.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// How long a seat is kept.
pub const HELD_FOR: Duration = Duration::from_secs(60);
/// The most seats kept; past it, the lapsed ones go, and then new ones aren't kept.
const MOST: usize = 10_000;

/// A match a player was in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seat {
    pub room: u32,
    pub host: u32,
    pub session_type: u32,
}

static HELD: LazyLock<Mutex<HashMap<u32, (Seat, Instant)>>> = LazyLock::new(Mutex::default);

fn held() -> std::sync::MutexGuard<'static, HashMap<u32, (Seat, Instant)>> {
    HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `user`'s connection was lost while they were in `seat`'s match.
pub fn lost(user: u32, seat: Seat, now: Instant) {
    let mut all = held();
    if all.len() >= MOST && !all.contains_key(&user) {
        all.retain(|_, (_, at)| now.saturating_duration_since(*at) < HELD_FOR);
        if all.len() >= MOST {
            return;
        }
    }
    all.insert(user, (seat, now));
}

/// `user`'s seat and how long it's still theirs, while it is.
pub fn of(user: u32, now: Instant) -> Option<(Seat, Duration)> {
    let mut all = held();
    let &(seat, at) = all.get(&user)?;
    let age = now.saturating_duration_since(at);
    if age >= HELD_FOR {
        all.remove(&user);
        return None;
    }
    Some((seat, HELD_FOR - age))
}

/// `user` is in a room again (or the room is gone): the seat is no longer held.
pub fn took(user: u32) {
    held().remove(&user);
}

/// `user` joined `room`: their seat there is taken back.
pub fn joined(user: u32, room: u32) {
    let mut all = held();
    if all.get(&user).is_some_and(|(seat, _)| seat.room == room) {
        all.remove(&user);
    }
}

/// `room` ended: its seats go.
pub fn room_ended(room: u32) {
    held().retain(|_, (seat, _)| seat.room != room);
}

/// How many seats in `room` are held for players other than `user`, at `now`.
pub fn held_for_others(room: u32, user: u32, now: Instant) -> usize {
    held()
        .iter()
        .filter(|(u, (seat, at))| **u != user && seat.room == room && now.saturating_duration_since(*at) < HELD_FOR)
        .count()
}

/// Whether a search or join by `user` should leave `room` alone: its `free` seats are all held
/// for players who lost their connection in it.
pub fn holds_seats(room: u32, user: u32, free: usize, now: Instant) -> bool {
    free <= held_for_others(room, user, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(room: u32) -> Seat {
        Seat { room, host: 1, session_type: 1 }
    }

    #[test]
    fn a_seat_is_held_for_a_minute() {
        let (user, now) = (8_200_001, Instant::now());
        assert_eq!(of(user, now), None);
        lost(user, seat(5_001), now);
        let (s, left) = of(user, now + Duration::from_secs(20)).unwrap();
        assert_eq!((s.room, left), (5_001, Duration::from_secs(40)));
        assert_eq!(of(user, now + HELD_FOR), None, "lapsed");
    }

    #[test]
    fn held_seats_keep_others_out_but_not_their_player() {
        let (a, b, now) = (8_200_002, 8_200_003, Instant::now());
        lost(a, seat(5_002), now);
        assert!(holds_seats(5_002, b, 1, now), "the one free seat is a's");
        assert!(!holds_seats(5_002, b, 2, now), "a second free seat is anyone's");
        assert!(!holds_seats(5_002, a, 1, now), "a's own seat is theirs");
        assert!(!holds_seats(5_003, b, 1, now), "another room");
        assert!(!holds_seats(5_002, b, 1, now + HELD_FOR), "lapsed");
        room_ended(5_002);
        assert_eq!(held_for_others(5_002, b, now), 0);
    }

    #[test]
    fn taking_the_seat_back_frees_it() {
        let (user, now) = (8_200_004, Instant::now());
        lost(user, seat(5_004), now);
        took(user);
        assert_eq!(of(user, now), None);
    }
}
