//! A player's ping to another player in the same room, estimated for the overlay (0.5.9,
//! RoomConnections' `estimate_ms`): the game's traffic between two players goes through the
//! helpers they're registered with when either is relayed, so the round trip is the sum of the
//! legs the server knows: each game's own round trip to its helper (as the game measured it)
//! and, between two relays, the relays' own round trip (link_rtt.rs; each relay sends its
//! medians to the network's matchmaking server, link.rs's `Rtts`).
//!
//! Only where every leg is known: two direct players reach each other straight, and a direct
//! player at another relay than the relayed one's is reached by a path the server can't time,
//! so neither gets a number. Nothing about addresses: server ids and milliseconds only.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use crate::nat_helper::Connection;

/// How often a relay sends its medians to the matchmaking server.
pub const SEND_EVERY: Duration = Duration::from_secs(30);
/// A relay's medians count this long after it sent them (four sends missed).
const FRESH: Duration = Duration::from_secs(120);
/// The most relays whose medians are kept.
const MAX_RELAYS: usize = 64;

/// Each relay's last medians to the other members, by its id ([`Table::note`]).
#[derive(Default)]
pub struct Table {
    reported: HashMap<String, (Instant, Vec<(String, u16)>)>,
}

impl Table {
    /// Relay `from` timed its links at `now`: `rows` replaces what it said before.
    pub fn note(&mut self, from: &str, rows: Vec<(String, u16)>, now: Instant) {
        if !self.reported.contains_key(from) && self.reported.len() >= MAX_RELAYS {
            self.reported.retain(|_, (at, _)| now.duration_since(*at) < FRESH);
            if self.reported.len() >= MAX_RELAYS {
                return;
            }
        }
        self.reported.insert(from.to_string(), (now, rows));
    }

    /// What `from` said lately of its round trip to `to`.
    fn said(&self, from: &str, to: &str, now: Instant) -> Option<u16> {
        let (at, rows) = self.reported.get(from)?;
        if now.duration_since(*at) >= FRESH {
            return None;
        }
        rows.iter().find(|(id, _)| id == to).map(|(_, ms)| *ms)
    }

    /// The round trip between members `a` and `b` (server ids) at `now`: the mean of what
    /// either said of the other, and of `own` (this server's own median, when one of them is
    /// this server); None when nobody timed it.
    pub fn between(&self, a: &str, b: &str, own: Option<f64>, now: Instant) -> Option<u32> {
        let said = [self.said(a, b, now), self.said(b, a, now)].into_iter().flatten().map(f64::from);
        let all: Vec<f64> = said.chain(own).filter(|ms| *ms > 0.0).collect();
        if all.is_empty() {
            return None;
        }
        #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some((all.iter().sum::<f64>() / all.len() as f64).round() as u32)
    }
}

static TABLE: std::sync::LazyLock<Mutex<Table>> = std::sync::LazyLock::new(Mutex::default);

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A relay's medians, as its link sent them (relays::on_link, the matchmaking server's side).
pub fn note(from: &str, rows: Vec<(String, u16)>) {
    table().note(from, rows, Instant::now());
}

/// The round trip between the helpers of two players (None: this server's own), when timed.
pub fn between(a: Option<&str>, b: Option<&str>) -> Option<u32> {
    let own_id = crate::relays::own_id();
    let a_id = a.map(String::from).or_else(|| own_id.clone());
    let b_id = b.map(String::from).or_else(|| own_id.clone());
    let is_own = |side: Option<&str>| side.is_none() || side == own_id.as_deref();
    // This server's own median to the other side, when one side is this server.
    let own = match (is_own(a), is_own(b)) {
        (true, false) => b.and_then(crate::link_rtt::median_to),
        (false, true) => a.and_then(crate::link_rtt::median_to),
        _ => None,
    };
    match (a_id, b_id) {
        (Some(a), Some(b)) => table().between(&a, &b, own, Instant::now()),
        // This server has no id (no network): only its own median can say.
        _ => own.map(|ms| ms.round()).filter(|ms| *ms > 0.0).map(|ms| ms as u32),
    }
}

/// The estimated round trip from the game of `me` to that of `them` (their connections as
/// [`crate::nat_helper::connection_of`] gives them), with `between` the round trip between
/// two helpers (None: this server's own). None when any leg isn't known:
///
/// - both relayed at one helper: the two legs;
/// - both relayed at two relays: the two legs and the relays' round trip;
/// - one relayed, the other direct, both registered at one helper: the relayed player's
///   packets leave that helper for the direct one's address, so again the two legs;
/// - both direct (they reach each other straight, through no helper), or one direct at
///   another helper than the relayed one's (a path the server doesn't time): none.
pub fn estimate(me: &Connection, them: &Connection, between: impl Fn(Option<&str>, Option<&str>) -> Option<u32>) -> Option<u32> {
    let mine = u32::from(me.rtt_ms.filter(|ms| *ms > 0)?);
    let theirs = u32::from(them.rtt_ms.filter(|ms| *ms > 0)?);
    let same = me.relay == them.relay;
    match (me.relayed, them.relayed) {
        (false, false) => None,
        _ if same => Some(mine + theirs),
        (true, true) => Some(mine + between(me.relay.as_deref(), them.relay.as_deref())? + theirs),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(relay: Option<&str>, relayed: bool, rtt_ms: Option<u16>) -> Connection {
        Connection {
            relayed,
            relay: relay.map(String::from),
            rtt_ms,
            loss: None,
        }
    }

    /// The round trip between de1 and sg1 is 180 ms; nothing else is known.
    fn de1_sg1(a: Option<&str>, b: Option<&str>) -> Option<u32> {
        match (a, b) {
            (Some("de1"), Some("sg1")) | (Some("sg1"), Some("de1")) => Some(180),
            _ => None,
        }
    }

    /// Two players relayed at one helper: their two legs, the relays' table not needed.
    #[test]
    fn same_relay_is_the_two_legs() {
        let (me, them) = (at(Some("de1"), true, Some(20)), at(Some("de1"), true, Some(35)));
        assert_eq!(estimate(&me, &them, |_, _| None), Some(55));
        // The matchmaking server's own helper is a helper too.
        assert_eq!(estimate(&at(None, true, Some(20)), &at(None, true, Some(30)), |_, _| None), Some(50));
    }

    /// Relayed at two relays: both legs and the relays' round trip; none when that isn't known.
    #[test]
    fn two_relays_add_the_relays_round_trip() {
        let (me, them) = (at(Some("de1"), true, Some(20)), at(Some("sg1"), true, Some(35)));
        assert_eq!(estimate(&me, &them, de1_sg1), Some(235));
        assert_eq!(estimate(&them, &me, de1_sg1), Some(235), "either way");
        assert_eq!(estimate(&me, &at(Some("cl1"), true, Some(35)), de1_sg1), None, "a pair nobody timed");
        assert_eq!(estimate(&me, &them, |_, _| None), None, "an older server: no table");
    }

    /// A leg not measured, or a player whose game isn't registered: no estimate.
    #[test]
    fn an_unknown_leg_gives_none() {
        let me = at(Some("de1"), true, Some(20));
        assert_eq!(estimate(&me, &at(Some("de1"), true, None), de1_sg1), None);
        assert_eq!(estimate(&me, &at(Some("de1"), true, Some(0)), de1_sg1), None, "0 is not measured");
        assert_eq!(estimate(&at(Some("de1"), true, None), &me, de1_sg1), None);
    }

    /// A direct player: with a relayed one at the same helper, the two legs; at another helper,
    /// or with another direct player, the path isn't the helpers': none.
    #[test]
    fn direct_players_only_through_a_shared_helper() {
        let relayed = at(Some("de1"), true, Some(20));
        assert_eq!(estimate(&relayed, &at(Some("de1"), false, Some(15)), de1_sg1), Some(35));
        assert_eq!(estimate(&at(Some("de1"), false, Some(15)), &relayed, de1_sg1), Some(35));
        assert_eq!(estimate(&relayed, &at(Some("sg1"), false, Some(15)), de1_sg1), None);
        assert_eq!(estimate(&at(Some("de1"), false, Some(15)), &at(Some("de1"), false, Some(15)), de1_sg1), None);
    }

    /// A relay's medians count while fresh; what either side said is averaged, with this
    /// server's own; a new report replaces the last.
    #[test]
    fn the_table_takes_either_sides_word_while_fresh() {
        let t0 = Instant::now();
        let mut t = Table::default();
        t.note("de1", vec![("sg1".into(), 180), ("mm".into(), 90)], t0);
        assert_eq!(t.between("de1", "sg1", None, t0), Some(180));
        assert_eq!(t.between("sg1", "de1", None, t0), Some(180), "either way round");
        t.note("sg1", vec![("de1".into(), 190)], t0);
        assert_eq!(t.between("de1", "sg1", None, t0), Some(185), "both sides' word");
        assert_eq!(t.between("mm", "de1", Some(100.0), t0), Some(95), "with this server's own");
        assert_eq!(t.between("mm", "cl1", Some(150.4), t0), Some(150), "this server's own alone");
        assert_eq!(t.between("de1", "cl1", None, t0), None, "nobody timed it");
        t.note("de1", vec![], t0 + Duration::from_secs(30));
        assert_eq!(
            t.between("de1", "sg1", None, t0 + Duration::from_secs(30)),
            Some(190),
            "de1's new report says nothing of sg1"
        );
        assert_eq!(t.between("de1", "sg1", None, t0 + FRESH), None, "both stale");
    }

    /// A 0.5.9 relay's word about a 0.5.8 member (which sends none of its own) is enough,
    /// and the server's own link median joins a member's report when it's this server's side.
    #[test]
    fn a_single_sided_report_and_this_servers_own_median_count() {
        crate::relays::set_own_id("mm-est");
        super::note("new59-est", vec![("old58-est".into(), 180), ("mm-est".into(), 120)]);
        assert_eq!(
            super::between(Some("new59-est"), Some("old58-est")),
            Some(180),
            "a 0.5.8 relay reports nothing; the 0.5.9 one's word is used"
        );
        assert_eq!(super::between(Some("old58-est"), Some("new59-est")), Some(180), "either way round");
        assert_eq!(super::between(Some("new59-est"), Some("mm-est")), Some(120), "the other relay's word of this server");
        // This server's own median to the 0.5.9 relay (80 ms) averages with its report (120 ms).
        crate::link_rtt::test_answer("new59-est", 80, Instant::now());
        assert_eq!(super::between(Some("new59-est"), Some("mm-est")), Some(100));
        assert_eq!(super::between(Some("mm-est"), Some("new59-est")), Some(100), "own id either side");
        assert_eq!(super::between(None, Some("new59-est")), Some(100), "None is this server too");
    }
}
