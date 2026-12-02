//! Why a player's sign-in was refused or their session ended, kept a few minutes for the game's
//! error cards (0.5.8's R17, `Misc.LastRefusal`). Today a second sign-in and an old client both
//! reach the game as "service is not available"; this keeps the real reason, per account, and the
//! add-on asks for it after the fact.
//!
//! In memory only, for at most [`MOST`] accounts; a restart forgets them. One entry an account:
//! a newer reason replaces the older.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// How long a reason is kept.
pub const KEPT: Duration = Duration::from_secs(600);
/// The most accounts kept; past it, the lapsed ones go, and then the new ones are dropped.
const MOST: usize = 20_000;
/// The longest detail.
const DETAIL: usize = 80;

/// What ended or refused it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The account signed in from another place, which closed this connection.
    SignedInElsewhere,
    /// The client (launcher or game) is older than the server takes.
    ClientTooOld,
    /// A match they tried to join was full.
    MatchFull,
    /// Anything else (maintenance, a beta's gate, a name that breaks the rules, a ban).
    Other,
}

/// A reason with its detail and when it came.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub reason: Reason,
    pub detail: String,
    /// Unix seconds.
    pub at: i64,
    pub seconds_ago: u32,
}

#[derive(Debug, Clone)]
struct Kept {
    reason: Reason,
    detail: String,
    at: i64,
    when: Instant,
}

static KEPT_BY_USER: LazyLock<Mutex<HashMap<u32, Kept>>> = LazyLock::new(Mutex::default);

/// Notes that `user`'s sign-in or session was ended for `reason`.
pub fn note(user: u32, reason: Reason, detail: &str) {
    note_at(user, reason, detail, Instant::now(), crate::clients::now());
}

fn note_at(user: u32, reason: Reason, detail: &str, now: Instant, unix: i64) {
    let mut all = KEPT_BY_USER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if all.len() >= MOST && !all.contains_key(&user) {
        all.retain(|_, k| now.saturating_duration_since(k.when) < KEPT);
        if all.len() >= MOST {
            return;
        }
    }
    let detail: String = detail.chars().filter(|c| !c.is_control()).take(DETAIL).collect();
    all.insert(
        user,
        Kept {
            reason,
            detail,
            at: unix,
            when: now,
        },
    );
}

/// The reason `user`'s last sign-in or session was ended, if it was in the last [`KEPT`].
pub fn last(user: u32) -> Option<Refusal> {
    last_at(user, Instant::now())
}

fn last_at(user: u32, now: Instant) -> Option<Refusal> {
    let mut all = KEPT_BY_USER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let k = all.get(&user)?;
    let age = now.saturating_duration_since(k.when);
    if age >= KEPT {
        all.remove(&user);
        return None;
    }
    Some(Refusal {
        reason: k.reason,
        detail: k.detail.clone(),
        at: k.at,
        seconds_ago: u32::try_from(age.as_secs()).unwrap_or(u32::MAX),
    })
}

/// `user`'s game was let in: whatever it was refused or ended for before is over.
pub fn clear(user: u32) {
    KEPT_BY_USER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&user);
}

/// A refused sign-in's reason as `session_events::refused` names it, as a [`Reason`]; none for
/// a reason the account's owner isn't owed (a wrong password, too many attempts).
pub fn of_sign_in(reason: &str) -> Option<Reason> {
    match reason {
        "outdated" | "no_current_client" => Some(Reason::ClientTooOld),
        "wrong_password" | "too_many" | "too_many_signins" => None,
        _ => Some(Reason::Other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_kept_a_while_and_the_newest_wins() {
        let (user, now) = (8_100_001, Instant::now());
        assert_eq!(last_at(user, now), None);
        note_at(user, Reason::SignedInElsewhere, "", now, 1_000);
        note_at(user, Reason::ClientTooOld, "game/0.5.6", now + Duration::from_secs(5), 1_005);
        let r = last_at(user, now + Duration::from_secs(65)).unwrap();
        assert_eq!((r.reason, r.detail.as_str(), r.at, r.seconds_ago), (Reason::ClientTooOld, "game/0.5.6", 1_005, 60));
        assert_eq!(last_at(user, now + KEPT + Duration::from_secs(6)), None, "gone after a while");
    }

    #[test]
    fn a_game_let_in_clears_what_it_was_refused() {
        let user = 8_100_003;
        note(user, Reason::ClientTooOld, "game/0.5.6");
        clear(user);
        assert_eq!(last(user), None);
    }

    #[test]
    fn sign_in_reasons_say_what_the_owner_is_owed() {
        assert_eq!(of_sign_in("outdated"), Some(Reason::ClientTooOld));
        assert_eq!(of_sign_in("no_current_client"), Some(Reason::ClientTooOld));
        assert_eq!(of_sign_in("maintenance"), Some(Reason::Other));
        assert_eq!(of_sign_in("wrong_password"), None, "not told to whoever guessed");
        assert_eq!(of_sign_in("too_many"), None);
    }

    #[test]
    fn a_detail_is_one_short_line() {
        let user = 8_100_002;
        note_at(user, Reason::Other, &format!("a\nb{}", "x".repeat(200)), Instant::now(), 5);
        let r = last(user).unwrap();
        assert!(!r.detail.contains('\n') && r.detail.chars().count() == DETAIL);
    }
}
