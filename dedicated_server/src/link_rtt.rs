//! The round trip on the links between members (0.5.9): each relay and the network's
//! matchmaking server time a link Ping to every member they hold a link to (link.rs, the same
//! signed messages as their reports), about every [`EVERY`], and report the median over the
//! last [`WINDOW`] with their metrics, for the admin UI's table of the links between relays.
//! The coordinator's own pings (`server_pings`) are from the coordinator's machine only; the
//! cross-relay estimate (docs/MATCHMAKING-PLAN.md, ping-ranked search) needs these.
//!
//! Off the relay's way: the pings go from a thread and socket of their own ([`start`]), and the
//! helper's packet loop only answers a Ping it can open with a Pong of the same size, at most
//! [`ANSWERS_PER_SECOND`] a second to each member. A member that stops answering for
//! [`STALE`] drops out of the table.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use serde::Serialize;

/// How often each link is timed, give or take [`JITTER`].
pub const EVERY: Duration = Duration::from_secs(15);
const JITTER: Duration = Duration::from_secs(5);
/// The pings a link's median is over: about the last ten minutes.
const WINDOW: Duration = Duration::from_secs(600);
/// A ping with no answer in this long is lost.
const ANSWER_WAIT: Duration = Duration::from_secs(5);
/// A member with no answer in this long is left out of the table.
const STALE: Duration = Duration::from_secs(120);
/// The most pings answered a second for one member (they send one every [`EVERY`]).
const ANSWERS_PER_SECOND: u32 = 2;
/// The most members timed, and pings kept for each.
const MAX_MEMBERS: usize = 64;
const MAX_KEPT: usize = 64;

/// One link's round trip, as reported (`link_rtt` in the server's metrics).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LinkRtt {
    /// The other member's server id.
    pub to: String,
    /// The median round trip over the window, in milliseconds (a tenth's precision).
    pub ms: f64,
    /// The quickest in the window.
    pub min_ms: f64,
    /// Pings answered and lost in the window.
    pub answered: u32,
    pub lost: u32,
}

#[derive(Default)]
struct Member {
    /// Pings sent: when, their nonce, and the round trip once answered.
    sent: VecDeque<(Instant, u32, Option<Duration>)>,
    last_answer: Option<Instant>,
}

/// Each member's pings ([`Table::sent`], [`Table::answered`]), and its answers' budget.
#[derive(Default)]
pub struct Table {
    members: HashMap<String, Member>,
    answers: HashMap<String, (Instant, u32)>,
}

impl Table {
    /// A ping with `nonce` went to member `to` at `now`.
    pub fn sent(&mut self, to: &str, nonce: u32, now: Instant) {
        if !self.members.contains_key(to) && self.members.len() >= MAX_MEMBERS {
            return;
        }
        let m = self.members.entry(to.to_string()).or_default();
        m.sent.push_back((now, nonce, None));
        while m.sent.len() > MAX_KEPT || m.sent.front().is_some_and(|(at, ..)| now.duration_since(*at) > WINDOW) {
            m.sent.pop_front();
        }
    }

    /// Member `from` answered `nonce` at `now`: only a ping sent to it, once, in time.
    pub fn answered(&mut self, from: &str, nonce: u32, now: Instant) -> bool {
        let Some(m) = self.members.get_mut(from) else { return false };
        let Some(ping) = m.sent.iter_mut().find(|(_, n, rtt)| *n == nonce && rtt.is_none()) else {
            return false;
        };
        let rtt = now.duration_since(ping.0);
        if rtt > ANSWER_WAIT {
            return false;
        }
        ping.2 = Some(rtt);
        m.last_answer = Some(now);
        true
    }

    /// Whether a Ping from member `from` is answered now ([`ANSWERS_PER_SECOND`]).
    pub fn may_answer(&mut self, from: &str, now: Instant) -> bool {
        if !self.answers.contains_key(from) && self.answers.len() >= MAX_MEMBERS {
            self.answers.retain(|_, (at, _)| now.duration_since(*at) < Duration::from_secs(1));
            if self.answers.len() >= MAX_MEMBERS {
                return false;
            }
        }
        let (at, n) = self.answers.entry(from.to_string()).or_insert((now, 0));
        if now.duration_since(*at) >= Duration::from_secs(1) {
            (*at, *n) = (now, 0);
        }
        *n += 1;
        *n <= ANSWERS_PER_SECOND
    }

    /// Each member answered lately, with its median round trip over the window; members that
    /// left the coordinator's list (not in `members`, when given) go.
    pub fn report(&mut self, now: Instant, members: Option<&[String]>) -> Vec<LinkRtt> {
        if let Some(list) = members {
            self.members.retain(|id, _| list.contains(id));
        }
        let mut out: Vec<LinkRtt> = self
            .members
            .iter()
            .filter(|(_, m)| m.last_answer.is_some_and(|at| now.duration_since(at) <= STALE))
            .filter_map(|(id, m)| {
                let inside = m.sent.iter().filter(|(at, ..)| now.duration_since(*at) <= WINDOW);
                let mut ms: Vec<f64> = inside.clone().filter_map(|(.., rtt)| rtt.map(|d| d.as_secs_f64() * 1000.0)).collect();
                let lost = inside.filter(|(at, _, rtt)| rtt.is_none() && now.duration_since(*at) > ANSWER_WAIT).count();
                if ms.is_empty() {
                    return None;
                }
                ms.sort_by(f64::total_cmp);
                let mid = ms.len() / 2;
                let median = if ms.len() % 2 == 1 { ms[mid] } else { (ms[mid - 1] + ms[mid]) / 2.0 };
                let tenth = |v: f64| (v * 10.0).round() / 10.0;
                Some(LinkRtt {
                    to: id.clone(),
                    ms: tenth(median),
                    min_ms: tenth(ms[0]),
                    answered: u32::try_from(ms.len()).unwrap_or(u32::MAX),
                    lost: u32::try_from(lost).unwrap_or(u32::MAX),
                })
            })
            .collect();
        out.sort_by(|a, b| a.to.cmp(&b.to));
        out
    }
}

static TABLE: std::sync::LazyLock<Mutex<Table>> = std::sync::LazyLock::new(Mutex::default);

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A Pong from member `from` (relays::on_link).
pub fn answered(from: &str, nonce: u32) {
    table().answered(from, nonce, Instant::now());
}

/// Whether a Ping from member `from` is answered (relays::on_link, in the helper's loop).
pub fn may_answer(from: &str) -> bool {
    table().may_answer(from, Instant::now())
}

/// The links' round trips for the metrics (`link_rtt`); empty when this server times none.
pub fn report() -> Vec<LinkRtt> {
    let members = crate::relays::link_ids();
    table().report(Instant::now(), Some(&members))
}

/// This server's median round trip to member `to`, when it answered lately (ping_estimate.rs).
pub fn median_to(to: &str) -> Option<f64> {
    table().report(Instant::now(), None).into_iter().find(|r| r.to == to).map(|r| r.ms)
}

/// Records one answered ping to member `to` in the process-wide table, for a test of
/// [`median_to`] (ping_estimate.rs, `between` with this server's own median).
#[cfg(test)]
pub(crate) fn test_answer(to: &str, ms: u64, now: Instant) {
    let mut t = table();
    t.sent(to, 1, now);
    assert!(t.answered(to, 1, now + Duration::from_millis(ms)));
}

/// The next wait: [`EVERY`] give or take [`JITTER`], so members don't all ping at once.
fn next_wait() -> Duration {
    let spread = u64::try_from(JITTER.as_millis()).unwrap_or(0) * 2;
    EVERY - JITTER + Duration::from_millis(rand::random::<u64>() % spread.max(1))
}

/// Times this server's links from a thread and socket of their own (a relay, or the network's
/// matchmaking server): a Ping to each member about every [`EVERY`], their Pongs read here.
pub fn start(logger: slog::Logger) -> std::io::Result<std::thread::JoinHandle<()>> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0")?;
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;
    std::thread::Builder::new().name("link-rtt".into()).spawn(move || {
        let mut buf = [0u8; 1500];
        let mut next = Instant::now() + next_wait();
        slog::info!(logger, "Timing the links to the network's other members every {} s or so", EVERY.as_secs());
        loop {
            if Instant::now() >= next {
                next = Instant::now() + next_wait();
                for (id, to, key) in crate::relays::link_targets() {
                    let Some(own) = crate::relays::own_id() else { break };
                    let nonce = rand::random::<u32>();
                    let ping = crate::link::seal(&key, &own, identity::now(), &crate::link::Body::Ping { nonce });
                    table().sent(&id, nonce, Instant::now());
                    let _ = socket.send_to(&ping, to);
                }
            }
            if let Ok((len, std::net::SocketAddr::V4(src))) = socket.recv_from(&mut buf) {
                // Only Pongs are taken here (never through relays::on_link, so nothing else the
                // matchmaking server sends goes out from this socket).
                if let Some((from, nonce)) = crate::relays::pong(&buf[..len], src) {
                    answered(&from, nonce);
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The median of the answered pings in the window; a lost ping counts as lost once its
    /// answer is overdue; a late, repeated or unasked-for Pong counts for nothing.
    #[test]
    fn a_links_round_trip_is_the_median_of_its_answers() {
        let t0 = Instant::now();
        let mut t = Table::default();
        for (i, ms) in [(1u32, 40u64), (2, 42), (3, 300), (4, 41)] {
            let at = t0 + Duration::from_secs(15 * u64::from(i));
            t.sent("sg1", i, at);
            assert!(t.answered("sg1", i, at + Duration::from_millis(ms)));
        }
        assert!(!t.answered("sg1", 4, t0 + Duration::from_secs(70)), "answered twice");
        assert!(!t.answered("sg1", 99, t0 + Duration::from_secs(70)), "never asked");
        assert!(!t.answered("cl1", 1, t0 + Duration::from_secs(70)), "not asked of it");
        t.sent("sg1", 5, t0 + Duration::from_secs(75));
        assert!(!t.answered("sg1", 5, t0 + Duration::from_secs(75) + ANSWER_WAIT + Duration::from_millis(1)), "too late");
        t.sent("sg1", 6, t0 + Duration::from_secs(89));
        let now = t0 + Duration::from_secs(90);
        let r = t.report(now, None);
        assert_eq!(r.len(), 1);
        assert_eq!(
            (r[0].to.as_str(), r[0].ms, r[0].min_ms, r[0].answered, r[0].lost),
            ("sg1", 41.5, 40.0, 4, 1),
            "the one still waiting isn't lost yet"
        );
    }

    /// A member that stopped answering leaves the table, as does one the coordinator no longer
    /// lists; old pings leave the window.
    #[test]
    fn stale_members_and_old_pings_go() {
        let t0 = Instant::now();
        let mut t = Table::default();
        t.sent("cl1", 1, t0);
        assert!(t.answered("cl1", 1, t0 + Duration::from_millis(150)));
        t.sent("de1", 2, t0);
        assert!(t.answered("de1", 2, t0 + Duration::from_millis(20)));
        assert_eq!(t.report(t0 + Duration::from_secs(1), None).len(), 2);
        assert_eq!(t.report(t0 + Duration::from_secs(1), Some(&["cl1".to_string()])).len(), 1, "de1 left the list");
        for i in 0..10 {
            t.sent("cl1", 10 + i, t0 + Duration::from_secs(15 * u64::from(i)));
        }
        assert!(t.report(t0 + STALE + Duration::from_secs(1), None).is_empty(), "no answer for two minutes");
        // Answered again much later: only the pings in the window count.
        let later = t0 + WINDOW + Duration::from_secs(200);
        t.sent("cl1", 50, later);
        assert!(t.answered("cl1", 50, later + Duration::from_millis(160)));
        let r = t.report(later + Duration::from_secs(1), None);
        assert_eq!((r[0].answered, r[0].ms, r[0].lost), (1, 160.0, 0), "the old unanswered ones left the window");
    }

    /// A member's Pings are answered a couple a second at most, another's aren't held up.
    #[test]
    fn answers_are_rate_limited_per_member() {
        let t0 = Instant::now();
        let mut t = Table::default();
        assert!(t.may_answer("sg1", t0));
        assert!(t.may_answer("sg1", t0));
        assert!(!t.may_answer("sg1", t0), "a third in one second");
        assert!(t.may_answer("cl1", t0));
        assert!(t.may_answer("sg1", t0 + Duration::from_secs(1)), "the next second");
    }

    /// The table holds at most [`MAX_MEMBERS`] members: new ones aren't timed, and new
    /// senders' Pings aren't answered until the old ones' second is up.
    #[test]
    fn the_most_members_timed_and_answered_are_capped() {
        let t0 = Instant::now();
        let mut t = Table::default();
        for i in 0..MAX_MEMBERS {
            t.sent(&format!("m{i}"), 1, t0);
        }
        t.sent("extra", 1, t0);
        assert!(!t.answered("extra", 1, t0 + Duration::from_millis(5)), "not timed: the table is full");

        let mut a = Table::default();
        for i in 0..MAX_MEMBERS {
            assert!(a.may_answer(&format!("m{i}"), t0), "m{i}");
        }
        assert!(!a.may_answer("extra", t0 + Duration::from_millis(10)), "full at the cap");
        assert!(a.may_answer("extra", t0 + Duration::from_secs(2)), "the old entries' second is over");
    }
}
