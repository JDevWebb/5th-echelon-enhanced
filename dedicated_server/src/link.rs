//! The link between members' NAT helpers (global matchmaking, G1 items 7 and 8): UDP between
//! servers, never seen by a game. Every message names its sender (its server id), carries the
//! time it was sent, and ends with an HMAC under the key the coordinator gave the pair (its
//! heartbeat's `links`); a message is taken only from the address the coordinator lists for
//! that sender, only fresh ([`FRESH`]), and only with the right MAC.
//!
//! - [`Body::Report`]: a relay's registrations, for the matchmaking server (its whole table
//!   every 2 s, in as many messages as it takes; an entry not heard of again lapses).
//! - [`Body::Ask`] and [`Body::Answer`]: whether the matchmaking server put two players
//!   together, so the relay may carry their traffic.
//! - [`Body::Introduce`]: the matchmaking server put two players together (a search's results,
//!   a probe, a join), told to their relays as it does, so their first packets aren't held up
//!   asking (the game QoS-pings a search's hosts within 2 s, E3).
//! - [`Body::Relay`]: the matchmaking server moved a player to the relay (their joins kept
//!   failing, 0.5.2's J2): their relay relays them from their next probe.
//! - [`Body::Reach`]: send a reach check to a player's mapped address for another member (J1),
//!   at most one a second to any address from each member (relays.rs).
//! - [`Body::Locate`]: the matchmaking server put a relay's player together with a direct player
//!   at another member: that player's address is at that member, so the relay forwards its
//!   player's packets for it there (0.5.4). Before, the relay dropped them as "nobody's address"
//!   until the direct player happened to send first, and most joins into a direct host from
//!   another relay failed (72% on ca1, 13-16 Nov 2026).
//!
//! - [`Body::Tunnelled`]: a relay signs one of its tunnelled players in to the matchmaking server
//!   (0.5.5's SR): their sign-in and secure-service datagrams come from the relay's port, and this
//!   says whose they are and the player's real address, so the matchmaking server's per-address
//!   limits and checks see the player.
//!
//! - [`Body::Ping`] and [`Body::Pong`]: the round trip between two members, measured every 15 s
//!   or so by each (link_rtt.rs, 0.5.9), for the admins' table of the links between relays. A
//!   Pong is the Ping's size, so answering one never sends more than came. A member from before
//!   them drops both, as any message it doesn't know.
//!
//! - [`Body::Rtts`]: a relay's medians of those round trips, to each member it times, sent to
//!   the matchmaking server every 30 s (0.5.9), so it can estimate a player's ping to another
//!   relayed at another relay (RoomConnections). Server ids and milliseconds only.
//!
//! `MAGIC` and the version differ from the games' protocol (nat_proto), so neither side takes
//! the other's messages.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddrV4;

pub const MAGIC: [u8; 4] = [0x5e, 0xc4, b'L', b'K'];
pub const VERSION: u8 = 1;
/// How far a message's time may be from ours, in seconds.
pub const FRESH: i64 = 30;
/// The longest server id or player name carried.
pub const MAX_TEXT: usize = 32;
/// The most registrations in one report (each at most 48 bytes, and 2 for its loss after the
/// list: under 1300 in all).
pub const MAX_REGS: usize = 24;
/// The most round trips in one [`Body::Rtts`] (each at most 35 bytes: under 1300 in all).
pub const MAX_RTTS: usize = 32;
const MAC: usize = 16;

const OP_REPORT: u8 = 1;
const OP_ASK: u8 = 2;
const OP_ANSWER: u8 = 3;
const OP_EVENT: u8 = 4;
const OP_FORWARD: u8 = 5;
const OP_INTRODUCE: u8 = 6;
const OP_RELAY: u8 = 7;
const OP_REACH: u8 = 8;
const OP_LOCATE: u8 = 9;
const OP_TUNNELLED: u8 = 10;
const OP_PING: u8 = 11;
const OP_PONG: u8 = 12;
const OP_RTTS: u8 = 13;

/// A player registered with a relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reg {
    pub name: String,
    /// Their Storm socket's public address, as the relay sees it.
    pub real: SocketAddrV4,
    /// What their game advertises (a relay address when relayed).
    pub advertise: SocketAddrV4,
    pub relayed: bool,
    /// Their game's round trip to the relay, if it said.
    pub rtt_ms: Option<u16>,
    /// The share of their game's pings to the relay lost lately, in tenths of a percent (0.5.7's
    /// R11). After the list in a report, so a relay from before it reads the rest as before.
    pub loss: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Report(Vec<Reg>),
    Ask {
        nonce: u32,
        a: String,
        b: String,
    },
    Answer {
        nonce: u32,
        yes: bool,
    },
    /// A relay's session event about one of its players (its `nat`, `relay_drop`...), for the
    /// matchmaking server to keep with the player's sessions: a relay alone has no database.
    Event {
        name: String,
        kind: String,
        detail: String,
    },
    /// A game packet from a player of the sending relay (`from_name`, seen by the game at
    /// `from`) for an address on the receiving relay (`to`): delivered there as relayed data
    /// from `from`, once the matchmaking server says it put the two together (G1 item 8).
    Forward {
        from_name: String,
        from: SocketAddrV4,
        to: SocketAddrV4,
        payload: Vec<u8>,
    },
    /// From the matchmaking server: it put `a` and `b` together (either may reach the other).
    Introduce {
        a: String,
        b: String,
    },
    /// From the matchmaking server: relay `name` from their next probe, for the rest of their
    /// session (their joins kept failing as a direct player).
    Relay {
        name: String,
    },
    /// Another member: send a reach check (nat_proto's `Reach` with `nonce`) to `to`, a mapped
    /// address one of its players gave (0.5.2's J1), so it comes from an address the player's
    /// PC hasn't sent to.
    Reach {
        to: SocketAddrV4,
        nonce: u32,
    },
    /// From the matchmaking server: `name`, a direct player registered at member `relay`, is at
    /// `at` (what their game advertises).
    Locate {
        name: String,
        at: SocketAddrV4,
        relay: String,
    },
    /// From a relay: its tunnelled player `name` signs in to the matchmaking server through it,
    /// from the relay's port `port`; their real address is `ip`. `open` is false once the tunnel
    /// closed. Said again every 20 s while it's open.
    Tunnelled {
        name: String,
        port: u16,
        ip: IpAddr,
        open: bool,
    },
    /// Another member asks for a [`Body::Pong`] with `nonce`, to time the round trip.
    Ping {
        nonce: u32,
    },
    /// The answer to a [`Body::Ping`].
    Pong {
        nonce: u32,
    },
    /// From a relay: its median round trip to each member it times (link_rtt.rs), by the
    /// member's id, in whole milliseconds; at most [`MAX_RTTS`].
    Rtts(Vec<(String, u16)>),
}

/// The longest event detail carried (JSON).
pub const MAX_DETAIL: usize = 600;

/// Whether `data` is a link message (and not a game's).
pub fn is_link(data: &[u8]) -> bool {
    data.len() > 6 && data[..4] == MAGIC && data[4] == VERSION
}

fn mac(key: &[u8; 32], data: &[u8]) -> [u8; MAC] {
    use hmac::Mac as _;
    let mut m = hmac::Hmac::<sha2::Sha256>::new_from_slice(key).expect("any key length");
    m.update(data);
    m.finalize().into_bytes()[..MAC].try_into().expect("16 of 32 bytes")
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    let mut end = text.len().min(MAX_TEXT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    out.push(end as u8);
    out.extend_from_slice(&text.as_bytes()[..end]);
}

fn put_addr(out: &mut Vec<u8>, a: SocketAddrV4) {
    out.extend_from_slice(&a.ip().octets());
    out.extend_from_slice(&a.port().to_be_bytes());
}

/// `body` from `from` at `time`, signed with `key`.
pub fn seal(key: &[u8; 32], from: &str, time: i64, body: &Body) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.push(VERSION);
    out.push(match body {
        Body::Report(_) => OP_REPORT,
        Body::Ask { .. } => OP_ASK,
        Body::Answer { .. } => OP_ANSWER,
        Body::Event { .. } => OP_EVENT,
        Body::Forward { .. } => OP_FORWARD,
        Body::Introduce { .. } => OP_INTRODUCE,
        Body::Relay { .. } => OP_RELAY,
        Body::Reach { .. } => OP_REACH,
        Body::Locate { .. } => OP_LOCATE,
        Body::Tunnelled { .. } => OP_TUNNELLED,
        Body::Ping { .. } => OP_PING,
        Body::Pong { .. } => OP_PONG,
        Body::Rtts(_) => OP_RTTS,
    });
    out.extend_from_slice(&time.to_be_bytes());
    put_text(&mut out, from);
    match body {
        Body::Report(regs) => {
            let regs = &regs[..regs.len().min(MAX_REGS)];
            out.push(regs.len() as u8);
            for r in regs {
                put_text(&mut out, &r.name);
                put_addr(&mut out, r.real);
                put_addr(&mut out, r.advertise);
                out.push(u8::from(r.relayed));
                out.extend_from_slice(&r.rtt_ms.unwrap_or(0).to_be_bytes());
            }
            // Each one's loss, one more than the tenths (0: not said), after the list.
            for r in regs {
                out.extend_from_slice(&r.loss.map_or(0, |l| l.min(1000) + 1).to_be_bytes());
            }
        }
        Body::Ask { nonce, a, b } => {
            out.extend_from_slice(&nonce.to_be_bytes());
            put_text(&mut out, a);
            put_text(&mut out, b);
        }
        Body::Answer { nonce, yes } => {
            out.extend_from_slice(&nonce.to_be_bytes());
            out.push(u8::from(*yes));
        }
        Body::Event { name, kind, detail } => {
            put_text(&mut out, name);
            put_text(&mut out, kind);
            let mut end = detail.len().min(MAX_DETAIL);
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            out.extend_from_slice(&(end as u16).to_be_bytes());
            out.extend_from_slice(&detail.as_bytes()[..end]);
        }
        Body::Forward { from_name, from, to, payload } => {
            put_text(&mut out, from_name);
            put_addr(&mut out, *from);
            put_addr(&mut out, *to);
            let payload = &payload[..payload.len().min(nat_proto::MAX_PAYLOAD)];
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            out.extend_from_slice(payload);
        }
        Body::Introduce { a, b } => {
            put_text(&mut out, a);
            put_text(&mut out, b);
        }
        Body::Relay { name } => put_text(&mut out, name),
        Body::Tunnelled { name, port, ip, open } => {
            put_text(&mut out, name);
            out.extend_from_slice(&port.to_be_bytes());
            match ip {
                IpAddr::V4(v4) => {
                    out.push(4);
                    out.extend_from_slice(&v4.octets());
                }
                IpAddr::V6(v6) => {
                    out.push(6);
                    out.extend_from_slice(&v6.octets());
                }
            }
            out.push(u8::from(*open));
        }
        Body::Locate { name, at, relay } => {
            put_text(&mut out, name);
            put_addr(&mut out, *at);
            put_text(&mut out, relay);
        }
        Body::Reach { to, nonce } => {
            put_addr(&mut out, *to);
            out.extend_from_slice(&nonce.to_be_bytes());
        }
        Body::Ping { nonce } | Body::Pong { nonce } => out.extend_from_slice(&nonce.to_be_bytes()),
        Body::Rtts(rows) => {
            let rows = &rows[..rows.len().min(MAX_RTTS)];
            out.push(rows.len() as u8);
            for (to, ms) in rows {
                put_text(&mut out, to);
                out.extend_from_slice(&ms.to_be_bytes());
            }
        }
    }
    let m = mac(key, &out);
    out.extend_from_slice(&m);
    out
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = (self.0.get(..n)?, self.0.get(n..)?);
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn text(&mut self) -> Option<String> {
        let len = usize::from(self.u8()?);
        if len > MAX_TEXT {
            return None;
        }
        Some(String::from_utf8_lossy(self.take(len)?).into_owned())
    }
    fn addr(&mut self) -> Option<SocketAddrV4> {
        let b = self.take(6)?;
        Some(SocketAddrV4::new(Ipv4Addr::new(b[0], b[1], b[2], b[3]), u16::from_be_bytes([b[4], b[5]])))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }
}

/// Who sent `data` (its server id): read without checking anything, to find the key.
pub fn sender(data: &[u8]) -> Option<String> {
    if !is_link(data) {
        return None;
    }
    Reader(data.get(14..)?).text()
}

/// The message in `data` from `from`, when its MAC holds under `key` and it's fresh at `now`.
pub fn open(data: &[u8], key: &[u8; 32], now: i64) -> Option<(String, Body)> {
    if !is_link(data) || data.len() < 15 + MAC {
        return None;
    }
    let (signed, tag) = data.split_at(data.len() - MAC);
    // In constant time: a MAC compared byte by byte tells an attacker how far it got.
    let expected = mac(key, signed);
    if expected.iter().zip(tag).fold(0u8, |acc, (a, b)| acc | (a ^ b)) != 0 {
        return None;
    }
    let mut r = Reader(&signed[5..]);
    let op = r.u8()?;
    let time = i64::from_be_bytes(r.take(8)?.try_into().ok()?);
    if now.abs_diff(time) > FRESH.unsigned_abs() {
        return None;
    }
    let from = r.text()?;
    let body = match op {
        OP_REPORT => {
            let n = usize::from(r.u8()?).min(MAX_REGS);
            let mut regs = Vec::with_capacity(n);
            for _ in 0..n {
                let name = r.text()?;
                let real = r.addr()?;
                let advertise = r.addr()?;
                let relayed = r.u8()? != 0;
                let rtt = u16::from_be_bytes(r.take(2)?.try_into().ok()?);
                regs.push(Reg {
                    name,
                    real,
                    advertise,
                    relayed,
                    rtt_ms: (rtt > 0).then_some(rtt),
                    loss: None,
                });
            }
            // A relay from before 0.5.7 sends no loss: the list ends the report.
            for reg in &mut regs {
                let Some(b) = r.take(2) else { break };
                reg.loss = u16::from_be_bytes([b[0], b[1]]).checked_sub(1).map(|l| l.min(1000));
            }
            Body::Report(regs)
        }
        OP_ASK => Body::Ask {
            nonce: r.u32()?,
            a: r.text()?,
            b: r.text()?,
        },
        OP_ANSWER => Body::Answer {
            nonce: r.u32()?,
            yes: r.u8()? != 0,
        },
        OP_EVENT => {
            let name = r.text()?;
            let kind = r.text()?;
            let len = usize::from(u16::from_be_bytes(r.take(2)?.try_into().ok()?)).min(MAX_DETAIL);
            Body::Event {
                name,
                kind,
                detail: String::from_utf8_lossy(r.take(len)?).into_owned(),
            }
        }
        OP_FORWARD => {
            let from_name = r.text()?;
            let from = r.addr()?;
            let to = r.addr()?;
            let len = usize::from(u16::from_be_bytes(r.take(2)?.try_into().ok()?));
            if len > nat_proto::MAX_PAYLOAD {
                return None;
            }
            Body::Forward {
                from_name,
                from,
                to,
                payload: r.take(len)?.to_vec(),
            }
        }
        OP_INTRODUCE => Body::Introduce { a: r.text()?, b: r.text()? },
        OP_RELAY => Body::Relay { name: r.text()? },
        OP_REACH => Body::Reach {
            to: r.addr()?,
            nonce: u32::from_be_bytes(r.take(4)?.try_into().ok()?),
        },
        OP_TUNNELLED => {
            let name = r.text()?;
            let port = u16::from_be_bytes(r.take(2)?.try_into().ok()?);
            let ip = match r.u8()? {
                4 => IpAddr::from(<[u8; 4]>::try_from(r.take(4)?).ok()?),
                6 => IpAddr::from(<[u8; 16]>::try_from(r.take(16)?).ok()?),
                _ => return None,
            };
            Body::Tunnelled {
                name,
                port,
                ip,
                open: r.u8()? != 0,
            }
        }
        OP_LOCATE => Body::Locate {
            name: r.text()?,
            at: r.addr()?,
            relay: r.text()?,
        },
        OP_PING => Body::Ping { nonce: r.u32()? },
        OP_PONG => Body::Pong { nonce: r.u32()? },
        OP_RTTS => {
            let n = usize::from(r.u8()?).min(MAX_RTTS);
            let mut rows = Vec::with_capacity(n);
            for _ in 0..n {
                let to = r.text()?;
                rows.push((to, u16::from_be_bytes(r.take(2)?.try_into().ok()?)));
            }
            Body::Rtts(rows)
        }
        _ => return None,
    };
    Some((from, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_opens_only_with_its_key_while_fresh_and_whole() {
        let key = [7; 32];
        let report = Body::Report(vec![Reg {
            name: "Kiwi".into(),
            real: "203.0.113.9:13000".parse().unwrap(),
            advertise: "5.6.7.8:40012".parse().unwrap(),
            relayed: true,
            rtt_ms: Some(31),
            loss: Some(25),
        }]);
        let sealed = seal(&key, "syd", 1_000, &report);
        assert_eq!(sender(&sealed).as_deref(), Some("syd"));
        assert_eq!(open(&sealed, &key, 1_010), Some(("syd".to_string(), report)));
        assert_eq!(open(&sealed, &[8; 32], 1_010), None, "another key");
        assert_eq!(open(&sealed, &key, 1_000 + FRESH + 1), None, "stale");
        let mut changed = sealed.clone();
        changed[20] ^= 1;
        assert_eq!(open(&changed, &key, 1_000), None, "changed on the way");
        assert_eq!(open(&sealed[..sealed.len() - 1], &key, 1_000), None, "cut short");
        for body in [
            Body::Ask {
                nonce: 9,
                a: "Kiwi".into(),
                b: "Tank".into(),
            },
            Body::Answer { nonce: 9, yes: true },
            Body::Event {
                name: "Kiwi".into(),
                kind: "relay_drop".into(),
                detail: r#"{"direction":"to"}"#.into(),
            },
            Body::Forward {
                from_name: "Kiwi".into(),
                from: "5.6.7.8:40012".parse().unwrap(),
                to: "9.9.9.9:40003".parse().unwrap(),
                payload: vec![1; nat_proto::MAX_PAYLOAD],
            },
            Body::Introduce {
                a: "Kiwi".into(),
                b: "Tank".into(),
            },
            Body::Relay { name: "Kiwi".into() },
            Body::Reach {
                to: "203.0.113.9:13000".parse().unwrap(),
                nonce: 77,
            },
            Body::Locate {
                name: "Kiwi".into(),
                at: "203.0.113.9:60063".parse().unwrap(),
                relay: "us1".into(),
            },
            Body::Tunnelled {
                name: "Kiwi".into(),
                port: 51234,
                ip: "203.0.113.9".parse().unwrap(),
                open: true,
            },
            Body::Tunnelled {
                name: "Tank".into(),
                port: 1,
                ip: "2001:db8::7".parse().unwrap(),
                open: false,
            },
            Body::Ping { nonce: 0xdead_beef },
            Body::Pong { nonce: 0xdead_beef },
            Body::Rtts(vec![("sg1".into(), 182), ("mm".into(), 41)]),
            Body::Rtts(Vec::new()),
        ] {
            assert_eq!(open(&seal(&key, "mm", 5, &body), &key, 5), Some(("mm".to_string(), body)));
        }
        // Not a game's message, and a game's isn't one.
        assert!(!nat_proto::is_nat_message(&sealed));
        assert!(!is_link(&nat_proto::Message::Bye { tag: [0; 8] }.encode()));
    }

    #[test]
    fn a_full_report_fits_a_datagram() {
        let reg = Reg {
            name: "x".repeat(MAX_TEXT),
            real: "1.2.3.4:1".parse().unwrap(),
            advertise: "1.2.3.4:1".parse().unwrap(),
            relayed: false,
            rtt_ms: None,
            loss: None,
        };
        assert!(seal(&[0; 32], &"y".repeat(MAX_TEXT), 0, &Body::Report(vec![reg; MAX_REGS])).len() <= 1300);
        let rtts = Body::Rtts(vec![("x".repeat(MAX_TEXT), u16::MAX); MAX_RTTS + 5]);
        let sealed = seal(&[0; 32], &"y".repeat(MAX_TEXT), 0, &rtts);
        assert!(sealed.len() <= 1300);
        let Some((_, Body::Rtts(rows))) = open(&sealed, &[0; 32], 0) else { panic!("opens") };
        assert_eq!(rows.len(), MAX_RTTS, "the rest left out");
    }

    /// Answering a ping sends no more than came: a Pong is a Ping's size.
    #[test]
    fn a_pong_is_no_bigger_than_its_ping() {
        let (ping, pong) = (seal(&[1; 32], "sg1", 9, &Body::Ping { nonce: 5 }), seal(&[1; 32], "sg1", 9, &Body::Pong { nonce: 5 }));
        assert_eq!(ping.len(), pong.len());
    }
}
