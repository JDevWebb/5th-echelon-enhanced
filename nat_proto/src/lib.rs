//! The NAT helper protocol, spoken between the server's NAT helper (UDP,
//! 21128 by default) and the hook inside the game.
//!
//! Matches run peer to peer on the game's Storm socket (UDP 13000). The
//! game advertises one address to the other players, and by itself that's
//! its local one, which nobody outside its network can reach. The hook sends
//! these messages **from the Storm socket**, so the server sees that
//! socket's public mapping:
//!
//! - [`Message::Probe`] asks for the public address. The reply says what to
//!   advertise: the public address, a port mapping the router made, or a
//!   relay address on the server.
//! - [`Message::DataTo`] and [`Message::DataFrom`] carry game packets through
//!   the relay, for players whose NAT can't be punched through (symmetric
//!   NAT, carrier-grade NAT). The hook wraps and unwraps them, so the game
//!   sees each relayed player at its advertised relay address.
//!
//! Every message starts with [`MAGIC`] and a version byte; everything is
//! big-endian. IPv4 only, like the game.
//!
//! Nothing here trusts a UDP source address alone:
//! - a probe carries the player's [`Ticket`] (from signing in), so no one can
//!   register under another player's name;
//! - a registration only takes effect once a probe echoes the [`Cookie`] from
//!   the server's reply, so an address that can't receive can't be registered
//!   (no spoofed registrations);
//! - relayed data carries the registration's [`Tag`], checked both ways, so
//!   nobody can inject packets posing as the server or as a player.

use std::net::Ipv4Addr;
use std::net::SocketAddrV4;

/// Starts every message. Never the start of a Storm or PRUDP packet.
pub const MAGIC: [u8; 4] = [0x5e, 0xc4, b'N', b'T'];
/// The protocol version.
pub const VERSION: u8 = 2;
/// The server's default port. The next port (21129) answers probes too, to
/// tell a NAT that changes ports per destination (symmetric) from one that
/// doesn't.
pub const DEFAULT_PORT: u16 = 21128;
/// Probes are padded to this size, so a reply is never bigger than the
/// request that caused it (the helper can't be used to amplify traffic).
pub const PROBE_SIZE: usize = 96;
/// The longest account name a probe carries.
pub const MAX_NAME: usize = 32;
/// The largest game packet the relay carries: the largest UDP payload on a
/// 1500-byte link, so every packet the game sends. Storm fills its packets up
/// to about 1460 bytes while a co-op mission loads; at 1400 the relay dropped
/// those, and the guest's game gave up waiting for them. Wrapped, the biggest
/// ones exceed the link and travel as two IP fragments.
pub const MAX_PAYLOAD: usize = 1472;
/// The port Storm, the game's peer-to-peer layer, binds.
pub const STORM_PORT: u16 = 13000;

const HEADER: usize = MAGIC.len() + 2;
const ADDR: usize = 6;
/// Where a probe's `rtt_ms` is: in the padding, after the longest name.
const PROBE_RTT: usize = HEADER + 1 + 4 + ADDR + 16 + 16 + 1 + MAX_NAME;
/// Where a probe's `reach` is: in the padding, after `rtt_ms` (0.5.2's J1).
const PROBE_REACH: usize = PROBE_RTT + 2;
/// Where a probe's `loss` is: in the padding, after `reach` (0.5.7's R11).
const PROBE_LOSS: usize = PROBE_REACH + 4;

/// Proves a probe's name: the server's MAC of it, handed to the player when
/// they sign in.
pub type Ticket = [u8; 16];
/// Proves a probe's source can receive: the server's reply carries it, the
/// next probe echoes it.
pub type Cookie = [u8; 16];
/// A registration's secret, carried by relayed data both ways.
pub type Tag = [u8; 8];
/// The game's session key (Ed25519, made for each run): the ticket and the relay pass name it,
/// and the probe that registers signs the server's cookie with it, so a ticket or pass someone
/// copied off the wire is no use without the key (the 0.5.0 plan's G6).
pub type SessionKey = [u8; 32];
pub type SessionSignature = [u8; 64];

/// The session key's extension: after a probe (its [`PROBE_SIZE`] bytes) or a ticket present
/// (after its name), `K1`, the public key and the signature ([`probe_message`],
/// [`present_message`]). A helper from before it reads the message without it.
const KEY_MARK: [u8; 2] = *b"K1";
pub const KEY_EXTENSION: usize = 2 + 32 + 64;

/// What a probe's signature covers: its nonce, the cookie it echoes and the name.
pub fn probe_message(nonce: u32, cookie: &Cookie, name: &str) -> Vec<u8> {
    let mut m = b"fes-nat-probe-v3\0".to_vec();
    m.extend_from_slice(&nonce.to_be_bytes());
    m.extend_from_slice(cookie);
    m.extend_from_slice(truncate(name, MAX_NAME).as_bytes());
    m
}

/// What a ticket present's signature covers: its nonce, the name and the pass's day.
pub fn present_message(nonce: u32, name: &str, day: u32) -> Vec<u8> {
    let mut m = b"fes-nat-present-v3\0".to_vec();
    m.extend_from_slice(&nonce.to_be_bytes());
    m.extend_from_slice(&day.to_be_bytes());
    m.extend_from_slice(truncate(name, MAX_NAME).as_bytes());
    m
}

/// Adds the session key and its signature to an encoded probe or ticket present.
pub fn add_key(encoded: &mut Vec<u8>, key: &SessionKey, signature: &SessionSignature) {
    encoded.extend_from_slice(&KEY_MARK);
    encoded.extend_from_slice(key);
    encoded.extend_from_slice(signature);
}

/// The session key and signature a probe or ticket present carries, if it does: right where
/// the message itself ends.
pub fn key_of(data: &[u8]) -> Option<(SessionKey, SessionSignature)> {
    if !is_nat_message(data) {
        return None;
    }
    let base = match data[5] {
        OP_PROBE => PROBE_SIZE,
        OP_TICKET_PRESENT => HEADER + 4 + 4 + 64 + 1 + usize::from(*data.get(HEADER + 72)?).min(MAX_NAME),
        _ => return None,
    };
    let ext = data.get(base..base + KEY_EXTENSION)?;
    if ext[..2] != KEY_MARK {
        return None;
    }
    Some((ext[2..34].try_into().ok()?, ext[34..98].try_into().ok()?))
}

/// [`Message::Probe`] flags.
pub mod probe_flags {
    /// The player asked to always go through the relay.
    pub const WANT_RELAY: u8 = 1;
    /// `mapping` holds a port mapping the router made (UPnP or NAT-PMP).
    pub const HAS_MAPPING: u8 = 2;
    /// Sent to the second port, only to compare mappings; changes nothing.
    pub const SECOND_PORT: u8 = 4;
    /// The hook found its NAT gives a new port per destination.
    pub const SYMMETRIC: u8 = 8;
}

/// [`Message::ProbeReply`] flags.
pub mod reply_flags {
    /// The player is relayed: `advertise` is a relay address.
    pub const RELAYED: u8 = 1;
    /// Not registered: another live player is registered from this address and port, and this
    /// probe says the router forwards that port to this PC (two PCs behind one router, the
    /// forward colliding with the other's traffic, 0.5.2's J7). Forward another port.
    pub const PORT_TAKEN: u8 = 2;
    /// Registered direct, but the router's forward of this PC's port is still being checked
    /// (0.5.2's J1): `advertise` may still turn into a relay address, so the game isn't given it
    /// yet. The game keeps the first address it's given; one moved to the relay later couldn't be
    /// joined (the Surface, 16 Nov 2026). Older clients ignore it.
    pub const REACH_PENDING: u8 = 4;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Hook → server: "what address should I advertise?" Also the keepalive
    /// that keeps the NAT mapping (and the relay registration) alive.
    Probe {
        flags: u8,
        nonce: u32,
        /// The router's port mapping for the Storm port, if any.
        mapping: Option<SocketAddrV4>,
        /// The account name, to tie this Storm socket to the player's
        /// matchmaking connection.
        name: String,
        /// The player's ticket for `name` (zeros: none, only asks for the address).
        ticket: Ticket,
        /// The cookie from the last reply (zeros: none yet).
        cookie: Cookie,
        /// The game's round trip to the server, as the hook last measured it. Carried in
        /// the padding, so a server from before it reads none, and a hook from before it
        /// sends none.
        rtt_ms: Option<u16>,
        /// The nonce of the last [`Message::Reach`] that got through to this socket (0.5.2's
        /// J1): proof that its port mapping lets other addresses in. In the padding too.
        reach: Option<u32>,
        /// Of the hook's recent round-trip pings to the server, the share that never came
        /// back, in tenths of a percent (0..=1000; 0.5.7's R11). In the padding too.
        loss: Option<u16>,
    },
    /// Server → hook.
    ProbeReply {
        nonce: u32,
        /// The Storm socket's public address, as the server saw it.
        observed: SocketAddrV4,
        /// What the game should advertise to other players.
        advertise: SocketAddrV4,
        flags: u8,
        /// Relay addresses are `relay_ip` with a port in `relay_ports`. Game
        /// packets to them must be wrapped in [`Message::DataTo`].
        relay_ip: Ipv4Addr,
        relay_ports: (u16, u16),
        /// To echo in the next probe.
        cookie: Cookie,
        /// The registration's tag; zeros until it's registered (the next
        /// probe, with the cookie, registers it).
        tag: Tag,
    },
    /// Hook → server: a game packet for `to`, through the relay.
    DataTo { tag: Tag, to: SocketAddrV4, payload: Vec<u8> },
    /// Server → hook: a game packet relayed from `from`, the sender's
    /// advertised address.
    DataFrom { tag: Tag, from: SocketAddrV4, payload: Vec<u8> },
    /// Hook → server, from the Storm socket as the game closes it (going offline, or
    /// quitting): forget this registration now rather than when its probes stop. Only from
    /// the address registered, with its tag. A server from before it ignores it, and the
    /// registration lapses as before.
    Bye { tag: Tag },
    /// Hook → a relay that isn't its game server's own (global matchmaking): the relay pass
    /// the matchmaking server signed at sign-in, for `name` on `day` (days since 1970). A
    /// relay that trusts that server's key answers with a [`Message::TicketGrant`]: its own
    /// ticket for `name`, which the probes then carry as usual. Larger than the answer, so
    /// the relay can't be used to amplify traffic.
    TicketPresent { nonce: u32, name: String, day: u32, signature: [u8; 64] },
    /// Relay → hook: the ticket for the name a [`Message::TicketPresent`] proved.
    TicketGrant { nonce: u32, ticket: Ticket },
    /// A relay → a player's mapped address, from an address the player's game hasn't sent to
    /// (another relay, or the helper's second port): whether the port mapping lets anything in
    /// (0.5.2's J1). The hook doesn't answer it; its next probe carries the nonce.
    Reach { nonce: u32 },
}

const OP_PROBE: u8 = 1;
const OP_PROBE_REPLY: u8 = 2;
const OP_DATA_TO: u8 = 3;
const OP_DATA_FROM: u8 = 4;
const OP_BYE: u8 = 5;
const OP_TICKET_PRESENT: u8 = 6;
const OP_TICKET_GRANT: u8 = 7;
const OP_REACH: u8 = 8;

/// Whether `data` looks like one of these messages (and not a game packet).
pub fn is_nat_message(data: &[u8]) -> bool {
    data.len() >= HEADER && data[..4] == MAGIC && data[4] == VERSION
}

fn put_addr(out: &mut Vec<u8>, addr: SocketAddrV4) {
    out.extend_from_slice(&addr.ip().octets());
    out.extend_from_slice(&addr.port().to_be_bytes());
}

fn addr(data: &[u8]) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::new(data[0], data[1], data[2], data[3]), u16::from_be_bytes([data[4], data[5]]))
}

impl Message {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PROBE_SIZE);
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        match self {
            Message::Probe {
                flags,
                nonce,
                mapping,
                name,
                ticket,
                cookie,
                rtt_ms,
                reach,
                loss,
            } => {
                out.push(OP_PROBE);
                out.push(*flags);
                out.extend_from_slice(&nonce.to_be_bytes());
                put_addr(&mut out, mapping.unwrap_or(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)));
                out.extend_from_slice(ticket);
                out.extend_from_slice(cookie);
                let name = truncate(name, MAX_NAME);
                out.push(name.len() as u8);
                out.extend_from_slice(name.as_bytes());
                out.resize(PROBE_SIZE, 0);
                out[PROBE_RTT..PROBE_RTT + 2].copy_from_slice(&rtt_ms.unwrap_or(0).to_be_bytes());
                out[PROBE_REACH..PROBE_REACH + 4].copy_from_slice(&reach.unwrap_or(0).to_be_bytes());
                // One more than the tenths, so 0 stays "not said" (a hook from before it).
                let loss = loss.map_or(0, |l| l.min(1000) + 1);
                out[PROBE_LOSS..PROBE_LOSS + 2].copy_from_slice(&loss.to_be_bytes());
            }
            Message::ProbeReply {
                nonce,
                observed,
                advertise,
                flags,
                relay_ip,
                relay_ports,
                cookie,
                tag,
            } => {
                out.push(OP_PROBE_REPLY);
                out.extend_from_slice(&nonce.to_be_bytes());
                put_addr(&mut out, *observed);
                put_addr(&mut out, *advertise);
                out.push(*flags);
                out.extend_from_slice(&relay_ip.octets());
                out.extend_from_slice(&relay_ports.0.to_be_bytes());
                out.extend_from_slice(&relay_ports.1.to_be_bytes());
                out.extend_from_slice(cookie);
                out.extend_from_slice(tag);
            }
            Message::DataTo { tag, to, payload } => encode_data_to(&mut out, *tag, *to, payload),
            Message::DataFrom { tag, from, payload } => encode_data_from(&mut out, *tag, *from, payload),
            Message::Bye { tag } => {
                out.push(OP_BYE);
                out.extend_from_slice(tag);
            }
            Message::TicketPresent { nonce, name, day, signature } => {
                out.push(OP_TICKET_PRESENT);
                out.extend_from_slice(&nonce.to_be_bytes());
                out.extend_from_slice(&day.to_be_bytes());
                out.extend_from_slice(signature);
                let name = truncate(name, MAX_NAME);
                out.push(name.len() as u8);
                out.extend_from_slice(name.as_bytes());
            }
            Message::TicketGrant { nonce, ticket } => {
                out.push(OP_TICKET_GRANT);
                out.extend_from_slice(&nonce.to_be_bytes());
                out.extend_from_slice(ticket);
            }
            Message::Reach { nonce } => {
                out.push(OP_REACH);
                out.extend_from_slice(&nonce.to_be_bytes());
            }
        }
        out
    }

    pub fn decode(data: &[u8]) -> Option<Message> {
        if !is_nat_message(data) {
            return None;
        }
        let body = &data[HEADER..];
        match data[5] {
            OP_PROBE => {
                let fixed = 1 + 4 + ADDR + 16 + 16 + 1;
                if data.len() < PROBE_SIZE || body.len() < fixed {
                    return None;
                }
                let flags = body[0];
                let nonce = u32::from_be_bytes(body[1..5].try_into().ok()?);
                let mapping = Some(addr(&body[5..11])).filter(|a| !a.ip().is_unspecified() && a.port() != 0);
                let ticket: Ticket = body[11..27].try_into().ok()?;
                let cookie: Cookie = body[27..43].try_into().ok()?;
                let len = usize::from(body[43]).min(MAX_NAME);
                let name = body.get(fixed..fixed + len)?;
                let rtt_ms = Some(u16::from_be_bytes([data[PROBE_RTT], data[PROBE_RTT + 1]])).filter(|ms| *ms > 0);
                let reach = Some(u32::from_be_bytes(data[PROBE_REACH..PROBE_REACH + 4].try_into().ok()?)).filter(|n| *n != 0);
                let loss = u16::from_be_bytes([data[PROBE_LOSS], data[PROBE_LOSS + 1]]).checked_sub(1).map(|l| l.min(1000));
                Some(Message::Probe {
                    flags,
                    nonce,
                    mapping,
                    name: String::from_utf8_lossy(name).into_owned(),
                    ticket,
                    cookie,
                    rtt_ms,
                    reach,
                    loss,
                })
            }
            OP_PROBE_REPLY => {
                if body.len() < 4 + ADDR * 2 + 1 + 4 + 4 + 16 + 8 {
                    return None;
                }
                Some(Message::ProbeReply {
                    nonce: u32::from_be_bytes(body[0..4].try_into().ok()?),
                    observed: addr(&body[4..10]),
                    advertise: addr(&body[10..16]),
                    flags: body[16],
                    relay_ip: Ipv4Addr::new(body[17], body[18], body[19], body[20]),
                    relay_ports: (u16::from_be_bytes([body[21], body[22]]), u16::from_be_bytes([body[23], body[24]])),
                    cookie: body[25..41].try_into().ok()?,
                    tag: body[41..49].try_into().ok()?,
                })
            }
            OP_DATA_TO | OP_DATA_FROM => {
                let (tag, a, offset) = data_header(data)?;
                let payload = data[offset..].to_vec();
                Some(if data[5] == OP_DATA_TO {
                    Message::DataTo { tag, to: a, payload }
                } else {
                    Message::DataFrom { tag, from: a, payload }
                })
            }
            OP_BYE => Some(Message::Bye {
                tag: body.get(..8)?.try_into().ok()?,
            }),
            OP_TICKET_PRESENT => {
                let fixed = 4 + 4 + 64 + 1;
                let len = usize::from(*body.get(fixed - 1)?).min(MAX_NAME);
                let name = body.get(fixed..fixed + len)?;
                Some(Message::TicketPresent {
                    nonce: u32::from_be_bytes(body.get(0..4)?.try_into().ok()?),
                    day: u32::from_be_bytes(body.get(4..8)?.try_into().ok()?),
                    signature: body.get(8..72)?.try_into().ok()?,
                    name: String::from_utf8_lossy(name).into_owned(),
                })
            }
            OP_TICKET_GRANT => Some(Message::TicketGrant {
                nonce: u32::from_be_bytes(body.get(0..4)?.try_into().ok()?),
                ticket: body.get(4..20)?.try_into().ok()?,
            }),
            OP_REACH => Some(Message::Reach {
                nonce: u32::from_be_bytes(body.get(0..4)?.try_into().ok()?),
            }),
            _ => None,
        }
    }
}

/// A data message's tag, address and payload offset, if it is one.
fn data_header(data: &[u8]) -> Option<(Tag, SocketAddrV4, usize)> {
    if !is_nat_message(data) || data.len() < DATA_OVERHEAD || data.len() - DATA_OVERHEAD > MAX_PAYLOAD {
        return None;
    }
    let tag: Tag = data[HEADER..HEADER + 8].try_into().ok()?;
    Some((tag, addr(&data[HEADER + 8..DATA_OVERHEAD]), DATA_OVERHEAD))
}

fn encode_data(out: &mut Vec<u8>, op: u8, tag: Tag, addr: SocketAddrV4, payload: &[u8]) {
    out.clear();
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.push(op);
    out.extend_from_slice(&tag);
    put_addr(out, addr);
    out.extend_from_slice(payload);
}

/// Writes a [`Message::DataTo`] into `out` without allocating per packet.
pub fn encode_data_to(out: &mut Vec<u8>, tag: Tag, to: SocketAddrV4, payload: &[u8]) {
    encode_data(out, OP_DATA_TO, tag, to, payload);
}

/// Writes a [`Message::DataFrom`] into `out`.
pub fn encode_data_from(out: &mut Vec<u8>, tag: Tag, from: SocketAddrV4, payload: &[u8]) {
    encode_data(out, OP_DATA_FROM, tag, from, payload);
}

/// If `data` is a [`Message::DataFrom`]: its tag, sender and the offset of
/// the game packet in `data`.
pub fn data_from(data: &[u8]) -> Option<(Tag, SocketAddrV4, usize)> {
    data_header(data).filter(|_| data[5] == OP_DATA_FROM)
}

/// If `data` is a [`Message::DataTo`]: its tag, destination and the offset
/// of the game packet in `data`.
pub fn data_to(data: &[u8]) -> Option<(Tag, SocketAddrV4, usize)> {
    data_header(data).filter(|_| data[5] == OP_DATA_TO)
}

/// The overhead [`Message::DataTo`] and [`Message::DataFrom`] add to a game
/// packet.
pub const DATA_OVERHEAD: usize = HEADER + 8 + ADDR;

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Addresses nobody outside their own network can reach: private ranges,
/// carrier-grade NAT (100.64/10), loopback and link-local.
pub fn is_private(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || (a == 100 && (64..128).contains(&b))
}

/// The TCP tunnel (0.5.2's T): for a player whose network blocks UDP, the hook carries the
/// game's datagrams in one WebSocket over HTTPS (port 443) to the server, which hands them to the
/// same UDP services on the machine. Each binary message is one datagram: a byte saying which
/// service it's for (or from), then the datagram. The first message is [`TUNNEL_AUTH`]: a probe
/// (with its session key extension) proving the name, as a relayed player's probe does.
pub mod tunnel {
    /// The first message: an encoded probe, signed.
    pub const AUTH: u8 = 0;
    /// The game's sign-in (Quazal's login port).
    pub const LOGIN: u8 = 1;
    /// The game's secure service.
    pub const SECURE: u8 = 2;
    /// The NAT helper and relay (Storm's traffic, wrapped as for a relayed player).
    pub const HELPER: u8 = 3;
    /// The path the server takes tunnels on (Caddy proxies it to the server).
    pub const PATH: &str = "/tunnel";
    /// The request header naming the game's run and the connection's number in it
    /// (`<8 hex>-<n>`), for the logs: which connections are one game's (0.5.8).
    pub const ID_HEADER: &str = "x-fe-tunnel";

    /// One datagram for (or from) `service`.
    pub fn frame(service: u8, datagram: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(datagram.len() + 1);
        out.push(service);
        out.extend_from_slice(datagram);
        out
    }

    /// A message's service and datagram: none for an empty one, an unknown service, or one
    /// larger than a datagram the relay carries (with its wrapping).
    pub fn parse(message: &[u8]) -> Option<(u8, &[u8])> {
        let (&service, datagram) = message.split_first()?;
        (service <= HELPER && datagram.len() <= super::MAX_PAYLOAD + 64).then_some((service, datagram))
    }
}

/// The tunnel over UDP (0.5.8): the same tunnel as the WebSocket's (a session at the server
/// with a socket of its own, [`tunnel`]'s messages), carried in datagrams to the helper's port.
/// For a player who signs in through their relay because their own route to the matchmaking
/// server fails (0.5.5's SR): their UDP to the relay works, and a carrier that cuts their HTTPS
/// connection every few minutes has nothing to cut here. The WebSocket stays the fallback.
///
/// - `OPEN` (player → server): a nonce and the proof of the name (the tunnel's first message).
/// - `TAKEN` (server → the address the open came from): the nonce and a token, which every
///   later datagram carries. Only that address learns it; a datagram with the token from
///   another address moves the session there (a NAT that changed the player's port).
/// - `DATA` (both ways): the token and a tunnel message (a service and its datagram). An
///   empty [`tunnel::AUTH`] one is the player's "still here", which the server sends back.
///
/// A server that doesn't know these drops them (they decode as no [`Message`]).
pub mod carry {
    use super::HEADER;
    use super::MAGIC;
    use super::VERSION;

    const OP_OPEN: u8 = 9;
    const OP_TAKEN: u8 = 10;
    const OP_DATA: u8 = 11;

    /// A session's token.
    pub type Token = [u8; 8];
    /// What `DATA` adds to a tunnel message.
    pub const OVERHEAD: usize = HEADER + 8;

    fn start(op: u8, room: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + room);
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.push(op);
        out
    }

    fn body(data: &[u8], op: u8) -> Option<&[u8]> {
        (super::is_nat_message(data) && data[5] == op).then(|| &data[HEADER..])
    }

    pub fn open(nonce: u32, proof: &[u8]) -> Vec<u8> {
        let mut out = start(OP_OPEN, 4 + proof.len());
        out.extend_from_slice(&nonce.to_be_bytes());
        out.extend_from_slice(proof);
        out
    }

    /// An open's nonce and proof.
    pub fn parse_open(data: &[u8]) -> Option<(u32, &[u8])> {
        let body = body(data, OP_OPEN)?;
        Some((u32::from_be_bytes(body.get(..4)?.try_into().ok()?), &body[4..]))
    }

    pub fn taken(nonce: u32, token: Token) -> Vec<u8> {
        let mut out = start(OP_TAKEN, 12);
        out.extend_from_slice(&nonce.to_be_bytes());
        out.extend_from_slice(&token);
        out
    }

    pub fn parse_taken(data: &[u8]) -> Option<(u32, Token)> {
        let body = body(data, OP_TAKEN)?;
        Some((u32::from_be_bytes(body.get(..4)?.try_into().ok()?), body.get(4..12)?.try_into().ok()?))
    }

    /// `message`: a tunnel message ([`super::tunnel::frame`]).
    pub fn data(token: Token, message: &[u8]) -> Vec<u8> {
        let mut out = start(OP_DATA, 8 + message.len());
        out.extend_from_slice(&token);
        out.extend_from_slice(message);
        out
    }

    /// A data datagram's token and tunnel message.
    pub fn parse_data(data: &[u8]) -> Option<(Token, &[u8])> {
        let body = body(data, OP_DATA)?;
        Some((body.get(..8)?.try_into().ok()?, &body[8..]))
    }

    /// Whether `data` is one of these (for the helper's receive loop).
    pub fn is(data: &[u8]) -> bool {
        super::is_nat_message(data) && matches!(data[5], OP_OPEN | OP_TAKEN | OP_DATA)
    }
}

/// The station URL the game advertises for `addr` (the reply the game's own
/// NAT echo would have carried).
pub fn station_url(addr: SocketAddrV4) -> String {
    format!("prudp:/address={};port={}", addr.ip(), addr.port())
}

#[cfg(test)]
mod tests {
    /// The tunnel's datagrams read back as sent, each only as what it is, and none of them is a
    /// message an older server acts on.
    #[test]
    fn carry_messages_round_trip() {
        use super::carry;
        let open = carry::open(7, b"proof");
        assert_eq!(carry::parse_open(&open), Some((7, &b"proof"[..])));
        let taken = carry::taken(7, [9; 8]);
        assert_eq!(carry::parse_taken(&taken), Some((7, [9; 8])));
        let message = super::tunnel::frame(super::tunnel::LOGIN, b"hello");
        let data = carry::data([9; 8], &message);
        assert_eq!(carry::parse_data(&data), Some(([9; 8], &message[..])));
        assert_eq!(data.len(), message.len() + carry::OVERHEAD);
        for d in [&open, &taken, &data] {
            assert!(carry::is(d));
            assert!(super::Message::decode(d).is_none());
            assert!(super::data_to(d).is_none() && super::data_from(d).is_none());
        }
        assert!(carry::parse_open(&taken).is_none() && carry::parse_data(&open).is_none() && carry::parse_taken(&data).is_none());
        assert!(carry::parse_taken(&carry::taken(7, [9; 8])[..12]).is_none(), "cut short");
        assert!(!carry::is(b"game packet"));
    }

    /// A relay pass and the ticket it's answered with read back as sent, and the answer is
    /// never bigger than the question (no amplification).
    #[test]
    fn a_relay_pass_and_its_ticket_round_trip() {
        let present = Message::TicketPresent {
            nonce: 7,
            name: "Kiwi".into(),
            day: 20_400,
            signature: [9; 64],
        };
        let grant = Message::TicketGrant { nonce: 7, ticket: [3; 16] };
        assert_eq!(Message::decode(&present.encode()), Some(present.clone()));
        assert_eq!(Message::decode(&grant.encode()), Some(grant.clone()));
        let shortest = Message::TicketPresent {
            nonce: 1,
            name: String::new(),
            day: 0,
            signature: [0; 64],
        };
        assert!(grant.encode().len() < shortest.encode().len());
        assert_eq!(Message::decode(&present.encode()[..40]), None, "cut short");
    }

    use super::*;

    #[test]
    fn a_session_key_rides_after_a_probe_or_a_present() {
        let probe = Message::Probe {
            flags: 0,
            nonce: 7,
            mapping: None,
            name: "Kiwi".into(),
            ticket: [1; 16],
            cookie: [2; 16],
            rtt_ms: Some(40),
            reach: None,
            loss: None,
        };
        let mut data = probe.encode();
        assert_eq!(key_of(&data), None, "none yet");
        add_key(&mut data, &[3; 32], &[4; 64]);
        assert_eq!(data.len(), PROBE_SIZE + KEY_EXTENSION);
        assert_eq!(key_of(&data), Some(([3; 32], [4; 64])));
        assert_eq!(Message::decode(&data), Some(probe), "read as before by any helper");
        let present = Message::TicketPresent {
            nonce: 9,
            name: "Kiwi".into(),
            day: 20_000,
            signature: [5; 64],
        };
        let mut data = present.encode();
        add_key(&mut data, &[6; 32], &[7; 64]);
        assert_eq!(key_of(&data), Some(([6; 32], [7; 64])));
        assert_eq!(Message::decode(&data), Some(present));
        // The messages signed name what they're about.
        assert_ne!(probe_message(7, &[2; 16], "Kiwi"), probe_message(8, &[2; 16], "Kiwi"));
        assert_ne!(present_message(9, "Kiwi", 1), probe_message(9, &[0; 16], "Kiwi"));
    }

    fn a(s: &str) -> SocketAddrV4 {
        s.parse().unwrap()
    }

    fn reply(nonce: u32) -> Message {
        Message::ProbeReply {
            nonce,
            observed: a("198.51.100.2:61001"),
            advertise: a("192.0.2.1:40001"),
            flags: reply_flags::RELAYED,
            relay_ip: Ipv4Addr::new(192, 0, 2, 1),
            relay_ports: (40000, 40999),
            cookie: [7; 16],
            tag: [9; 8],
        }
    }

    #[test]
    fn messages_round_trip() {
        let messages = [
            Message::Probe {
                flags: probe_flags::HAS_MAPPING | probe_flags::WANT_RELAY,
                nonce: 0xdead_beef,
                mapping: Some(a("203.0.113.7:13000")),
                name: "sam".into(),
                ticket: [1; 16],
                cookie: [2; 16],
                rtt_ms: Some(187),
                reach: None,
                loss: None,
            },
            Message::Probe {
                flags: 0,
                nonce: 1,
                mapping: None,
                name: String::new(),
                ticket: [0; 16],
                cookie: [0; 16],
                rtt_ms: None,
                reach: None,
                loss: None,
            },
            reply(7),
            Message::DataTo {
                tag: [3; 8],
                to: a("192.0.2.1:40002"),
                payload: vec![1, 5, 0x33, 0],
            },
            Message::DataFrom {
                tag: [4; 8],
                from: a("198.51.100.9:13000"),
                payload: vec![],
            },
            Message::Bye { tag: [5; 8] },
        ];
        for m in messages {
            assert_eq!(Message::decode(&m.encode()), Some(m));
        }
    }

    #[test]
    fn probes_are_never_smaller_than_replies() {
        let probe = Message::Probe {
            flags: 0,
            nonce: 0,
            mapping: None,
            name: "x".repeat(200),
            ticket: [0; 16],
            cookie: [0; 16],
            rtt_ms: Some(u16::MAX),
            reach: None,
            loss: None,
        }
        .encode();
        assert_eq!(probe.len(), PROBE_SIZE);
        assert!(reply(0).encode().len() <= probe.len());
        // A short probe (someone trying to get a bigger reply) is refused.
        assert_eq!(Message::decode(&probe[..40]), None);
    }

    /// The round trip rides in the padding: a full-length name leaves it alone, and a probe
    /// from a hook before it (zeros there) carries none.
    #[test]
    fn the_round_trip_is_in_the_padding() {
        let probe = |name: &str, rtt_ms| Message::Probe {
            flags: 0,
            nonce: 1,
            mapping: None,
            name: name.into(),
            ticket: [0; 16],
            cookie: [0; 16],
            rtt_ms,
            reach: None,
            loss: None,
        };
        let long = "n".repeat(MAX_NAME);
        assert_eq!(Message::decode(&probe(&long, Some(42)).encode()), Some(probe(&long, Some(42))));
        let mut old = probe("sam", Some(42)).encode();
        old[PROBE_RTT..PROBE_RTT + 2].fill(0);
        assert_eq!(Message::decode(&old), Some(probe("sam", None)));
        assert!(PROBE_RTT + 2 <= PROBE_SIZE);
    }

    #[test]
    fn game_packets_are_not_messages() {
        // A Storm packet, a PRUDP packet, and garbage.
        for data in [&b"\x01\x05\x33\x00\x00\x00\x00\xdc"[..], b"\x3f\x31\x00\x00", b"", b"\x5e\xc4NT\x02\x01"] {
            assert!(Message::decode(data).is_none(), "{data:x?}");
        }
    }

    #[test]
    fn data_is_wrapped_and_unwrapped_in_place() {
        let mut buf = Vec::new();
        encode_data_to(&mut buf, [5; 8], a("192.0.2.1:40003"), b"game");
        assert_eq!(data_to(&buf), Some(([5; 8], a("192.0.2.1:40003"), DATA_OVERHEAD)));
        assert!(data_from(&buf).is_none());
        let from = Message::DataFrom {
            tag: [6; 8],
            from: a("198.51.100.9:13000"),
            payload: b"game".to_vec(),
        }
        .encode();
        let (tag, sender, offset) = data_from(&from).unwrap();
        assert_eq!((tag, sender, &from[offset..]), ([6; 8], a("198.51.100.9:13000"), &b"game"[..]));
        assert_eq!(from.len() - b"game".len(), DATA_OVERHEAD);
    }

    #[test]
    fn the_largest_game_packets_are_relayed() {
        // Storm's packets while a co-op mission loads, and the largest a 1500-byte link carries.
        let mut buf = Vec::new();
        for size in [1460, 1472] {
            let packet = vec![0x33; size];
            encode_data_to(&mut buf, [5; 8], a("192.0.2.1:40003"), &packet);
            let (_, _, offset) = data_to(&buf).unwrap_or_else(|| panic!("a {size}-byte packet isn't relayed"));
            assert_eq!(&buf[offset..], &packet[..]);
        }
        encode_data_to(&mut buf, [5; 8], a("192.0.2.1:40003"), &[0; MAX_PAYLOAD + 1]);
        assert_eq!(data_to(&buf), None);
    }

    #[test]
    fn private_addresses() {
        for ip in [
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.20",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
        ] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["203.0.113.7", "100.128.0.1", "8.8.8.8", "26.1.2.3"] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    /// J1: the reach check, and a probe carrying its nonce in the padding (a probe from before
    /// it reads none).
    #[test]
    fn reach_checks_round_trip() {
        let reach = Message::Reach { nonce: 0xdead_beef };
        assert_eq!(Message::decode(&reach.encode()), Some(reach));
        let probe = Message::Probe {
            flags: probe_flags::HAS_MAPPING,
            nonce: 7,
            mapping: Some("203.0.113.7:13000".parse().unwrap()),
            name: "Kiwi".into(),
            ticket: [1; 16],
            cookie: [2; 16],
            rtt_ms: Some(40),
            reach: Some(99),
            loss: None,
        };
        let encoded = probe.encode();
        assert_eq!(encoded.len(), PROBE_SIZE);
        assert_eq!(Message::decode(&encoded), Some(probe));
        let mut old = encoded.clone();
        old[PROBE_REACH..PROBE_REACH + 4].fill(0);
        assert!(matches!(Message::decode(&old), Some(Message::Probe { reach: None, .. })));
    }

    /// R11: a probe's loss in the padding, 0% told apart from not said (a hook from before it).
    #[test]
    fn a_probes_loss_round_trips() {
        let probe = |loss| Message::Probe {
            flags: 0,
            nonce: 7,
            mapping: None,
            name: "Kiwi".into(),
            ticket: [1; 16],
            cookie: [2; 16],
            rtt_ms: Some(40),
            reach: None,
            loss,
        };
        for loss in [None, Some(0), Some(333), Some(1000)] {
            assert_eq!(Message::decode(&probe(loss).encode()), Some(probe(loss)));
        }
        assert!(
            matches!(Message::decode(&probe(Some(5000)).encode()), Some(Message::Probe { loss: Some(1000), .. })),
            "at most 100%"
        );
        let mut old = probe(Some(0)).encode();
        old[PROBE_LOSS..PROBE_LOSS + 2].fill(0);
        assert!(matches!(Message::decode(&old), Some(Message::Probe { loss: None, .. })));
    }

    /// T: a tunnel message is a service byte and the datagram.
    #[test]
    fn tunnel_frames_round_trip() {
        let f = tunnel::frame(tunnel::SECURE, b"datagram");
        assert_eq!(tunnel::parse(&f), Some((tunnel::SECURE, &b"datagram"[..])));
        assert_eq!(tunnel::parse(&[]), None);
        assert_eq!(tunnel::parse(&[9, 1, 2]), None, "no such service");
        assert!(tunnel::parse(&tunnel::frame(tunnel::HELPER, &vec![0; MAX_PAYLOAD + 64])).is_some());
        assert!(tunnel::parse(&tunnel::frame(tunnel::HELPER, &vec![0; MAX_PAYLOAD + 65])).is_none(), "too big");
    }
}
