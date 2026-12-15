//! Public matches that let nobody in (0.5.9): left out of searches and the Matches tab for a
//! while.
//!
//! A host's game can stay signed in, its room listed and its host answering the server, while
//! no joiner's connection to it comes up: a half-dead path the server doesn't see (6 Dec 2026:
//! one host's match, six failed joins by three players over six minutes and nobody in, until
//! the host's tunnel to the server was reset). Each search kept offering it, first as the
//! nearest, and each player who took it lost a minute or two and tried again.
//!
//! A room is hidden for [`HIDDEN_FOR`] when, within [`WITHIN`]:
//! - joins into it failed to connect (the game's `CONNECTION_FAILED`, or the add-on seeing the
//!   join give up; the caller passes only those, for a public match's room the server gave the
//!   joiner, never the joiner's own room, nor one going away or handed on);
//! - from at least [`NETWORKS`] different networks (players behind one address are one: two
//!   housemates, or one player with two accounts);
//! - [`SPREAD`] or more apart between two of those networks. A host whose game is going away
//!   fails every join in its last minute, and the server then removes it (eu1, 25 Nov - 7 Dec:
//!   the two such rooms had their failures 3 s and 22 s apart; the one that let nobody in, 161 s
//!   and more);
//! - with no join into it working since the first of them.
//!
//! A joiner's failure doesn't count when they also failed to join another host in that time
//! (their network is the likelier cause), nor when their game can't reach that host at all
//! (`join_fallback::cut_off`, the caller's), nor past [`PER_JOINER`] rooms hidden with their
//! failures within [`JOINER_MARKS_KEPT`] (a player making reports up mustn't hide matches).
//!
//! The room comes back when a join into it works (an invitation, a friend's JoinNow), when its
//! host's connection to the server is replaced (a new tunnel, a new game connection, a move to
//! the relay), when it ends, or after [`HIDDEN_FOR`]. A full or private room isn't counted: a
//! full one's refusal isn't a connection failure, and a private one is never searched.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// How far back failures count.
pub const WITHIN: Duration = Duration::from_secs(10 * 60);
/// How far apart the failures of two networks must be.
pub const SPREAD: Duration = Duration::from_secs(120);
/// How many different networks' joins must have failed.
pub const NETWORKS: usize = 2;
/// How long a room stays hidden (about a match: [`crate::match_started`]'s refusal marks last
/// as long).
pub const HIDDEN_FOR: Duration = Duration::from_secs(10 * 60);
/// How many rooms one joiner's failures may help hide within [`JOINER_MARKS_KEPT`].
const PER_JOINER: usize = 3;
const JOINER_MARKS_KEPT: Duration = Duration::from_secs(60 * 60);
/// The most failures and rooms kept.
const MAX_KEPT: usize = 20_000;
const MAX_ROOMS: usize = 4096;

/// One failed join, as the caller counts it (see the module's comment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub joiner: u32,
    /// The joiner's public address, when known: one network however many accounts.
    pub network: Option<IpAddr>,
    pub room: u32,
    pub host: u32,
}

impl Failure {
    /// Who the failure counts as: the joiner's network, else the joiner.
    fn key(&self) -> Key {
        self.network.map_or(Key::Player(self.joiner), Key::Network)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Network(IpAddr),
    Player(u32),
}

/// A room hidden just now: for the event and the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hidden {
    pub room: u32,
    pub host: u32,
    /// The networks whose joins failed, the failures counted, and the time between the first
    /// and the last.
    pub networks: usize,
    pub failures: usize,
    pub secs: u64,
}

#[derive(Debug, Clone)]
struct Mark {
    host: u32,
    /// The host's name key (`identity::name_key`), for a tunnel noticed by name.
    host_name: String,
    until: Instant,
}

#[derive(Default)]
pub struct Rooms {
    failed: Vec<(Instant, Failure, String)>,
    /// When a join into each room last worked.
    worked: HashMap<u32, Instant>,
    marks: HashMap<u32, Mark>,
    /// The rooms each joiner's failures helped hide, and when.
    helped: HashMap<u32, Vec<(u32, Instant)>>,
}

impl Rooms {
    fn prune(&mut self, now: Instant) {
        let fresh = |at: &Instant| now.saturating_duration_since(*at) < WITHIN;
        self.failed.retain(|(at, _, _)| fresh(at));
        if self.failed.len() > MAX_KEPT {
            self.failed.drain(..self.failed.len() - MAX_KEPT);
        }
        if self.worked.len() > MAX_ROOMS {
            self.worked.retain(|_, at| fresh(at));
        }
        self.marks.retain(|_, m| now < m.until);
        self.helped.retain(|_, rooms| {
            rooms.retain(|(_, at)| now.saturating_duration_since(*at) < JOINER_MARKS_KEPT);
            !rooms.is_empty()
        });
    }

    /// A join into `failure.room` failed: the room, if it's hidden from now on. `host_name` is
    /// its host's name key.
    pub fn failed(&mut self, failure: Failure, host_name: &str, now: Instant) -> Option<Hidden> {
        self.prune(now);
        if failure.joiner == failure.host {
            return None;
        }
        let (room, host) = (failure.room, failure.host);
        self.failed.push((now, failure, host_name.to_string()));
        if self.marks.contains_key(&room) || self.marks.len() >= MAX_ROOMS {
            return None;
        }
        let since_worked = self.worked.get(&room).copied();
        // Joiners who failed with another host too: their network, likelier than this host.
        let elsewhere: BTreeSet<u32> = self.failed.iter().filter(|(_, f, _)| f.host != host).map(|(_, f, _)| f.joiner).collect();
        let spent = |joiner: u32| self.helped.get(&joiner).is_some_and(|rooms| rooms.len() >= PER_JOINER);
        let counted: Vec<(Instant, &Failure)> = self
            .failed
            .iter()
            .filter(|(at, f, _)| f.room == room && since_worked.is_none_or(|w| *at > w))
            .filter(|(_, f, _)| !elsewhere.contains(&f.joiner) && !spent(f.joiner))
            .map(|(at, f, _)| (*at, f))
            .collect();
        // Each network's first and last failure.
        let mut by_key: HashMap<Key, (Instant, Instant)> = HashMap::new();
        for (at, f) in &counted {
            let e = by_key.entry(f.key()).or_insert((*at, *at));
            e.0 = e.0.min(*at);
            e.1 = e.1.max(*at);
        }
        if by_key.len() < NETWORKS {
            return None;
        }
        // The longest time between two networks' failures.
        let spread = by_key
            .iter()
            .flat_map(|(a, (first, _))| {
                by_key
                    .iter()
                    .filter(move |(b, _)| *b != a)
                    .map(move |(_, (_, last))| last.saturating_duration_since(*first))
            })
            .max()
            .unwrap_or_default();
        if spread < SPREAD {
            return None;
        }
        self.marks.insert(
            room,
            Mark {
                host,
                host_name: host_name.to_string(),
                until: now + HIDDEN_FOR,
            },
        );
        let joiners: BTreeSet<u32> = counted.iter().map(|(_, f)| f.joiner).collect();
        for joiner in joiners {
            self.helped.entry(joiner).or_default().push((room, now));
        }
        Some(Hidden {
            room,
            host,
            networks: by_key.len(),
            failures: counted.len(),
            secs: spread.as_secs(),
        })
    }

    /// A join into `room` worked: its host, if the room was hidden until now.
    pub fn worked(&mut self, room: u32, now: Instant) -> Option<u32> {
        self.prune(now);
        if self.worked.len() < MAX_ROOMS || self.worked.contains_key(&room) {
            self.worked.insert(room, now);
        }
        self.marks.remove(&room).map(|m| m.host)
    }

    /// Whether `room` is hidden now.
    pub fn hidden(&self, room: u32, now: Instant) -> bool {
        self.marks.get(&room).is_some_and(|m| now < m.until)
    }

    /// `room` ended.
    pub fn ended(&mut self, room: u32) {
        self.marks.remove(&room);
        self.worked.remove(&room);
    }

    /// `host`'s connection was replaced, or they went: the rooms of theirs that were hidden.
    /// The failures into their rooms are forgotten too: they were on the old path.
    pub fn host_changed(&mut self, host: u32) -> Vec<u32> {
        self.failed.retain(|(_, f, _)| f.host != host);
        let rooms: Vec<u32> = self.marks.iter().filter(|(_, m)| m.host == host).map(|(r, _)| *r).collect();
        for room in &rooms {
            self.marks.remove(room);
        }
        rooms
    }

    /// The same by the host's name key (a tunnel, noticed by name): (room, host) of each.
    pub fn host_changed_by_name(&mut self, name_key: &str) -> Vec<(u32, u32)> {
        let mut hosts: BTreeSet<u32> = self.marks.values().filter(|m| m.host_name == name_key).map(|m| m.host).collect();
        // Failures into their rooms count too, before any room is hidden: they were on the old
        // path as well.
        hosts.extend(self.failed.iter().filter(|(_, _, n)| n == name_key).map(|(_, f, _)| f.host));
        hosts
            .into_iter()
            .flat_map(|host| self.host_changed(host).into_iter().map(move |room| (room, host)))
            .collect()
    }
}

static ROOMS: std::sync::LazyLock<Mutex<Rooms>> = std::sync::LazyLock::new(Mutex::default);

pub fn rooms() -> std::sync::MutexGuard<'static, Rooms> {
    ROOMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether `room` is hidden from searches and the Matches tab now.
pub fn hidden(room: u32) -> bool {
    rooms().hidden(room, Instant::now())
}

/// A join into `room` worked: it's back, if it was hidden (noted on its host).
pub fn joined(room: u32) {
    let host = rooms().worked(room, Instant::now());
    if let Some(host) = host {
        back(host, room, "joined");
    }
}

/// `host`'s connection to the server was replaced (`why`): their hidden rooms are back.
pub fn host_changed(host: u32, why: &'static str) {
    let rooms = rooms().host_changed(host);
    for room in rooms {
        back(host, room, why);
    }
}

/// The host with `name` opened a new tunnel: their hidden rooms are back.
pub fn tunnel_opened(name: &str) {
    let rooms = rooms().host_changed_by_name(&identity::name_key(name));
    for (room, host) in rooms {
        back(host, room, "tunnel");
    }
}

fn back(host: u32, room: u32, why: &'static str) {
    crate::session_events::note(
        crate::session_events::Who::Id(host),
        "unjoinable",
        serde_json::json!({ "room": room, "hidden": false, "why": why }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: u32 = 1;
    const ROOM: u32 = 100;

    fn ip(last: u8) -> Option<IpAddr> {
        Some(IpAddr::from([198, 51, 100, last]))
    }

    fn fail(joiner: u32, network: Option<IpAddr>) -> Failure {
        Failure {
            joiner,
            network,
            room: ROOM,
            host: HOST,
        }
    }

    fn secs(t: Instant, s: u64) -> Instant {
        t + Duration::from_secs(s)
    }

    /// 6 Dec 2026's room: three players' joins failing over six minutes, nobody in.
    #[test]
    fn a_room_three_networks_couldnt_join_for_minutes_is_hidden() {
        let mut r = Rooms::default();
        let t = Instant::now();
        assert!(r.failed(fail(7, ip(7)), "host", t).is_none(), "one player");
        assert!(r.failed(fail(8, ip(8)), "host", secs(t, 3)).is_none(), "two, 3 s apart: maybe the host going away");
        assert!(r.failed(fail(7, ip(7)), "host", secs(t, 51)).is_none());
        let hidden = r.failed(fail(9, ip(9)), "host", secs(t, 161)).expect("a third, minutes later");
        assert_eq!((hidden.room, hidden.host, hidden.networks, hidden.failures, hidden.secs), (ROOM, HOST, 3, 4, 161));
        assert!(r.hidden(ROOM, secs(t, 162)));
        assert!(r.failed(fail(10, ip(10)), "host", secs(t, 200)).is_none(), "hidden once");
        assert!(!r.hidden(ROOM, secs(t, 161) + HIDDEN_FOR), "back after a while");
    }

    #[test]
    fn one_flaky_joiner_doesnt_hide_a_room() {
        let mut r = Rooms::default();
        let t = Instant::now();
        for s in [0, 60, 180, 300, 500] {
            assert!(r.failed(fail(7, ip(7)), "host", secs(t, s)).is_none());
        }
        assert!(!r.hidden(ROOM, secs(t, 500)));
    }

    #[test]
    fn players_behind_one_address_are_one_network() {
        // Two housemates, or one player with two accounts.
        let mut r = Rooms::default();
        let t = Instant::now();
        assert!(r.failed(fail(7, ip(5)), "host", t).is_none());
        assert!(r.failed(fail(8, ip(5)), "host", secs(t, 300)).is_none());
        // Without an address known, each player is their own.
        assert!(r.failed(fail(9, None), "host", secs(t, 400)).is_some());
    }

    #[test]
    fn a_host_going_away_fails_its_joins_close_together() {
        // A host about to time out: every join in its last minute fails, then it's removed.
        let mut r = Rooms::default();
        let t = Instant::now();
        assert!(r.failed(fail(7, ip(7)), "host", t).is_none());
        assert!(r.failed(fail(8, ip(8)), "host", secs(t, 22)).is_none());
        assert!(r.failed(fail(9, ip(9)), "host", secs(t, 50)).is_none());
        r.ended(ROOM);
        assert!(!r.hidden(ROOM, secs(t, 60)));
    }

    #[test]
    fn a_join_that_worked_keeps_it_listed_and_brings_it_back() {
        let mut r = Rooms::default();
        let t = Instant::now();
        assert!(r.failed(fail(7, ip(7)), "host", t).is_none());
        assert_eq!(r.worked(ROOM, secs(t, 60)), None, "someone got in, nothing was hidden");
        assert!(
            r.failed(fail(8, ip(8)), "host", secs(t, 200)).is_none(),
            "the earlier failure came before a join that worked"
        );
        assert!(r.failed(fail(9, ip(9)), "host", secs(t, 400)).is_some(), "two networks since, minutes apart");
        assert_eq!(r.worked(ROOM, secs(t, 410)), Some(HOST), "an invitation got in: back");
        assert!(!r.hidden(ROOM, secs(t, 411)));
    }

    #[test]
    fn a_joiner_failing_with_other_hosts_too_doesnt_count() {
        let mut r = Rooms::default();
        let t = Instant::now();
        let other = Failure {
            joiner: 7,
            network: ip(7),
            room: 200,
            host: 2,
        };
        assert!(r.failed(other, "other", t).is_none());
        assert!(r.failed(fail(7, ip(7)), "host", secs(t, 10)).is_none());
        assert!(
            r.failed(fail(8, ip(8)), "host", secs(t, 300)).is_none(),
            "player 7's network fails everywhere: one network left"
        );
        assert!(r.failed(fail(9, ip(9)), "host", secs(t, 450)).is_some(), "two others, minutes apart");
    }

    #[test]
    fn failures_lapse() {
        let mut r = Rooms::default();
        let t = Instant::now();
        assert!(r.failed(fail(7, ip(7)), "host", t).is_none());
        assert!(r.failed(fail(8, ip(8)), "host", t + WITHIN + Duration::from_secs(1)).is_none(), "the first lapsed");
    }

    #[test]
    fn a_hosts_new_connection_brings_its_rooms_back() {
        let mut r = Rooms::default();
        let t = Instant::now();
        r.failed(fail(7, ip(7)), "host", t);
        assert!(r.failed(fail(8, ip(8)), "host", secs(t, 130)).is_some());
        assert_eq!(r.host_changed(2), Vec::<u32>::new(), "another host");
        assert_eq!(r.host_changed(HOST), vec![ROOM]);
        assert!(!r.hidden(ROOM, secs(t, 131)));
        assert!(r.failed(fail(7, ip(7)), "host", secs(t, 140)).is_none(), "the failures before it are forgotten");
        assert!(r.failed(fail(8, ip(8)), "host", secs(t, 300)).is_some(), "fresh failures hide it again");
        assert_eq!(r.host_changed_by_name("someone"), vec![]);
        assert_eq!(r.host_changed_by_name("host"), vec![(ROOM, HOST)], "a new tunnel");
        assert!(!r.hidden(ROOM, secs(t, 301)));
    }

    #[test]
    fn a_host_failing_into_its_own_room_isnt_counted() {
        let mut r = Rooms::default();
        let t = Instant::now();
        assert!(r.failed(fail(HOST, ip(1)), "host", t).is_none());
        assert!(r.failed(fail(8, ip(8)), "host", secs(t, 300)).is_none());
    }

    /// A tunnel reset before any room was hidden forgets the failures on the old path too: the
    /// next network's failure, minutes later, is one network, not two.
    #[test]
    fn a_hosts_tunnel_reset_forgets_failures_before_a_room_is_hidden() {
        let mut r = Rooms::default();
        let t = Instant::now();
        assert!(r.failed(fail(7, ip(7)), "host", t).is_none());
        assert_eq!(r.host_changed_by_name("host"), vec![], "nothing was hidden yet");
        assert!(r.failed(fail(8, ip(8)), "host", secs(t, 130)).is_none(), "the first failure was on the old path");
        assert!(!r.hidden(ROOM, secs(t, 131)));
    }

    #[test]
    fn one_joiner_helps_hide_only_a_few_rooms() {
        let mut r = Rooms::default();
        let t = Instant::now();
        // Player 7 with another player each time, each room of another host, far enough
        // apart that 7 doesn't count as failing everywhere.
        let mut at = 0;
        for n in 0..PER_JOINER as u32 {
            let (room, host) = (300 + n, 30 + n);
            let f = |joiner, net| Failure { joiner, network: net, room, host };
            assert!(r.failed(f(7, ip(7)), "h", secs(t, at)).is_none());
            assert!(r.failed(f(50 + n, ip(50 + n as u8)), "h", secs(t, at + 130)).is_some(), "room {room}");
            at += 700;
        }
        let f = |joiner, net| Failure {
            joiner,
            network: net,
            room: 399,
            host: 39,
        };
        assert!(r.failed(f(7, ip(7)), "h", secs(t, at)).is_none());
        assert!(r.failed(f(60, ip(60)), "h", secs(t, at + 130)).is_none(), "player 7 has helped hide enough");
        assert!(r.failed(f(61, ip(61)), "h", secs(t, at + 300)).is_some(), "two others do");
    }
}
