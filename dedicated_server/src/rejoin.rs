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
/// The most seats held in one match at once: a few accounts whose connections drop on purpose
/// can't keep a match unjoinable.
pub const MOST_PER_ROOM: usize = 2;
/// A connection quiet this long when the host removes the player is taken for a lost one (a
/// healthy game's pings keep it under this), so the seat is held from the removal.
pub const QUIET_AT_REMOVAL: Duration = Duration::from_secs(5);

/// A match a player was in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seat {
    pub room: u32,
    pub host: u32,
    pub session_type: u32,
}

/// Players the host's game removed from a match, who may be about to lose their connection: a
/// game whose connection goes is dropped by the host's own within seconds, a minute before the
/// server's gives up on it, so by then the player is no longer a member (found on the gamebox,
/// 3 Dec). Remembered this long, for [`lost_after_removal`].
pub const REMOVED_FOR: Duration = Duration::from_secs(120);

static REMOVED: LazyLock<Mutex<HashMap<u32, (Seat, Instant)>>> = LazyLock::new(Mutex::default);

static HELD: LazyLock<Mutex<HashMap<u32, (Seat, Instant)>>> = LazyLock::new(Mutex::default);

fn held() -> std::sync::MutexGuard<'static, HashMap<u32, (Seat, Instant)>> {
    HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `user`'s connection was lost while they were in `seat`'s match: the seat is theirs for
/// [`HELD_FOR`] from `now` (again, if it's held already). Not past [`MOST_PER_ROOM`] seats in
/// one match, nor past [`MOST`] in all. Whether it was held.
pub fn lost(user: u32, seat: Seat, now: Instant) -> bool {
    let mut all = held();
    all.retain(|_, (_, at)| now.saturating_duration_since(*at) < HELD_FOR);
    if !all.contains_key(&user) {
        if all.len() >= MOST || all.values().filter(|(s, _)| s.room == seat.room).count() >= MOST_PER_ROOM {
            return false;
        }
    }
    all.insert(user, (seat, now));
    true
}

/// The host's game removed `user` from the match `seat` while they were still signed in.
pub fn removed(user: u32, seat: Seat, now: Instant) {
    let mut all = REMOVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if all.len() >= MOST && !all.contains_key(&user) {
        all.retain(|_, (_, at)| now.saturating_duration_since(*at) < REMOVED_FOR);
        if all.len() >= MOST {
            return;
        }
    }
    all.insert(user, (seat, now));
}

/// The match the host removed `user` from lately, if any.
pub fn removed_from(user: u32, now: Instant) -> Option<Seat> {
    let mut all = REMOVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let &(seat, at) = all.get(&user)?;
    if now.saturating_duration_since(at) >= REMOVED_FOR {
        all.remove(&user);
        return None;
    }
    Some(seat)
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
    REMOVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&user);
}

/// `user` joined `room`: their seat there is taken back.
pub fn joined(user: u32, room: u32) {
    let mut all = held();
    if all.get(&user).is_some_and(|(seat, _)| seat.room == room) {
        all.remove(&user);
    }
    drop(all);
    let mut removed = REMOVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if removed.get(&user).is_some_and(|(seat, _)| seat.room == room) {
        removed.remove(&user);
    }
}

/// How many seats in `room` are held for players other than `user`, at `now`, who aren't in it
/// (`members`) as far as the server's rows go: a player whose row is still there has their seat
/// counted as taken already.
pub fn held_for_others(room: u32, user: u32, now: Instant, members: &[u32]) -> usize {
    held()
        .iter()
        .filter(|(u, (seat, at))| **u != user && seat.room == room && now.saturating_duration_since(*at) < HELD_FOR && !members.contains(u))
        .count()
}

/// Whether a search or join by `user` should leave `room` alone: its `free` seats are all held
/// for players who lost their connection in it.
pub fn holds_seats(room: u32, user: u32, free: usize, now: Instant, members: &[u32]) -> bool {
    free <= held_for_others(room, user, now, members)
}

/// A host migration moved room `from` on to `to`, hosted by `new_host`: seats and removals that
/// named `from` name `to`.
pub fn moved(from: u32, to: u32, new_host: u32) {
    for (seat, _) in held().values_mut().chain(REMOVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).values_mut()) {
        if seat.room == from {
            seat.room = to;
            seat.host = new_host;
        }
    }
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
        assert!(lost(user, seat(5_001), now));
        let (s, left) = of(user, now + Duration::from_secs(20)).unwrap();
        assert_eq!((s.room, left), (5_001, Duration::from_secs(40)));
        assert_eq!(of(user, now + HELD_FOR), None, "lapsed");
    }

    #[test]
    fn held_seats_keep_others_out_but_not_their_player() {
        let (a, b, now) = (8_200_002, 8_200_003, Instant::now());
        assert!(lost(a, seat(5_002), now));
        assert!(holds_seats(5_002, b, 1, now, &[]), "the one free seat is a's");
        assert!(!holds_seats(5_002, b, 2, now, &[]), "a second free seat is anyone's");
        assert!(!holds_seats(5_002, a, 1, now, &[]), "a's own seat is theirs");
        assert!(!holds_seats(5_003, b, 1, now, &[]), "another room");
        assert!(!holds_seats(5_002, b, 1, now + HELD_FOR, &[]), "lapsed");
        assert!(!holds_seats(5_002, b, 1, now, &[a]), "a's row is still in the room: their seat is counted as taken already");
        took(a);
        assert_eq!(held_for_others(5_002, b, now, &[]), 0);
    }

    #[test]
    fn a_player_the_host_removed_is_remembered_for_a_while() {
        let (user, now) = (8_200_005, Instant::now());
        assert_eq!(removed_from(user, now), None);
        removed(user, seat(5_005), now);
        assert_eq!(removed_from(user, now + Duration::from_secs(60)).map(|s| s.room), Some(5_005));
        assert_eq!(removed_from(user, now + REMOVED_FOR), None, "lapsed");
        removed(user, seat(5_006), now);
        joined(user, 5_006);
        assert_eq!(removed_from(user, now), None, "back in the room");
    }

    #[test]
    fn a_match_keeps_only_a_few_seats_for_players_who_lost_their_connection() {
        let now = Instant::now();
        let users = [8_200_010, 8_200_011, 8_200_012];
        assert!(lost(users[0], seat(5_010), now));
        assert!(lost(users[1], seat(5_010), now));
        assert!(!lost(users[2], seat(5_010), now), "a third in one match isn't held");
        assert!(lost(users[0], seat(5_010), now), "a player's own seat is held again");
        assert!(lost(users[2], seat(5_011), now), "another match");
        for u in users {
            took(u);
        }
    }

    #[test]
    fn a_migration_moves_seats_and_removals_to_the_new_room() {
        let (a, b, now) = (8_200_013, 8_200_014, Instant::now());
        assert!(lost(a, seat(5_020), now));
        removed(b, seat(5_020), now);
        moved(5_020, 5_021, 77);
        assert_eq!(of(a, now).map(|(s, _)| (s.room, s.host)), Some((5_021, 77)));
        assert_eq!(removed_from(b, now).map(|s| s.room), Some(5_021));
        took(a);
        took(b);
    }

    #[test]
    fn taking_the_seat_back_frees_it() {
        let (user, now) = (8_200_004, Instant::now());
        assert!(lost(user, seat(5_004), now));
        took(user);
        assert_eq!(of(user, now), None);
    }
}
