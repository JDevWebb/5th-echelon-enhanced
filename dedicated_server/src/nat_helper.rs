//! The NAT helper: lets players join each other over the internet without a
//! VPN (protocol in the `nat_proto` crate).
//!
//! Matches run peer to peer on the game's Storm socket (UDP 13000), and the
//! game advertises its local address, which only works on a LAN. The hook in
//! the game probes this helper from that socket, learns its public address,
//! and has the game advertise it instead; the game's own NAT probing
//! (forwarded by `nat_traversal.rs`) then punches through.
//!
//! Players whose NAT can't be punched through get a relay address on this
//! server instead: the hook wraps their packets for it, this helper forwards
//! them, and the other side's hook unwraps them, so each game sees every
//! player at the address that player advertised.
//!
//! If the game doesn't adopt the address (see `urls_with_public_address`),
//! the station URLs it registers are corrected here as a fallback.

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use dedicated_server_config::NatConfig;
use dedicated_server_config::RelayMode;
use nat_proto::probe_flags;
use nat_proto::reply_flags;
use nat_proto::Message;
use slog::Logger;

/// A player is forgotten after this long without a probe or relayed packet
/// (the hook probes every 20 s).
const EXPIRY: Duration = Duration::from_secs(90);
/// A registration heard from within this (a keepalive is every 20 s) is a live game: another
/// name probing from its address and port is another PC, not this one restarted (J7).
const LIVE_AT_ADDRESS: Duration = Duration::from_secs(25);
/// A reach check not back in this long fails: the player is relayed (J1). Short: the game waits
/// for its address meanwhile and stops asking between 2.25 and 3.5 s (the Surface, 16 Nov 2026),
/// and the check is one trip there and the nonce back with the next probe, sent at once.
const REACH_WAIT: Duration = Duration::from_millis(1200);
/// Copies of each reach check sent: a lost one would relay a reachable player.
const REACH_COPIES: usize = 3;
/// A check not back is sent again after this (and so at most this often per player).
const REACH_RESEND: Duration = Duration::from_secs(60);
/// A proven mapping is checked again after this (a router that drops its forward mid-evening).
const REACH_RECHECK: Duration = Duration::from_secs(30 * 60);
/// Other ports a player's relayed data may come from (see [`Peer::aliases`]); the oldest goes.
const MAX_ALIASES: usize = 4;
/// Packets for a player go back to where their data last came from, for this long after.
const DATA_FROM_FRESH: Duration = Duration::from_secs(30);
/// Players registered at once, and from one address (a LAN party shares one;
/// `FE_MAX_CONNECTIONS_PER_IP` lifts it, as for the load test's players).
const MAX_PEERS: usize = 20_000;
const MAX_PEERS_PER_IP: usize = 64;
/// Relay ports held from one address at most: a household or a LAN party; accounts made on one
/// address can't take every port, and with them everyone else's relay.
const MAX_RELAYED_PER_IP: usize = 8;
/// Relayed packets one player may send a second (a match is ~30 per peer).
const MAX_PACKETS_PER_SECOND: u32 = 600;
/// Two players the relay forwards between stay paired this long after their last packet
/// either way, or after the server put them together ([`introduce`]).
const PAIR_FRESH: Duration = Duration::from_secs(300);
/// A pair the server said no to isn't asked about again for this long: the game retries
/// a connection, and its join may reach the server a moment after its first packets.
const REFUSED_FOR: Duration = Duration::from_secs(1);
/// New pairs one player may have checked a second: a sweep of the relay's ports costs the
/// server no more than a few lookups. And from one address (many registrations there), and
/// in all: the lookups are the server's database's, made beside the relay
/// ([`pair_worker`]), and a flood of them must not crowd out the real ones for long.
const MAX_ASKS_PER_SECOND: u32 = 8;
const MAX_ASKS_PER_IP: u32 = 16;
const MAX_ASKS_ALL: u32 = 200;
/// A pair being looked up isn't asked about again for this long (an answer is lost when the
/// lookups fall behind).
const ASKING_FOR: Duration = Duration::from_secs(2);
/// Lookups waiting at most; more are dropped (and asked again when the game retries).
const ASKS_QUEUED: usize = 256;

/// Whether two players (by name) may reach each other through the relay: see
/// [`dedicated_server_config::NatConfig::relay_pairs`]. When not, which rule said no.
pub type MayRelay = Box<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

/// A refused pair is logged at most once in this long: a game keeps sending (the relay asks
/// again every [`REFUSED_FOR`]).
const REFUSAL_TOLD_EVERY: Duration = Duration::from_secs(60);

/// The helper's secrets: the ticket key (kept in [`KEY_FILE`], so tickets
/// survive a restart) and the cookie key (new at every start).
struct Keys {
    ticket: [u8; 32],
    cookie: [u8; 32],
}

/// Next to the database.
pub const KEY_FILE: &str = "nat.key";

static KEYS: OnceLock<Keys> = OnceLock::new();

fn mac(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    use hmac::Mac as _;
    let mut m = hmac::Hmac::<sha2::Sha256>::new_from_slice(key).expect("any key length");
    for p in parts {
        m.update(&(p.len() as u32).to_be_bytes());
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

/// The ticket that lets `name`'s game register with the helper: handed out at
/// sign-in (`Users.Login`), good for [`TICKET_DAYS`] days. None when the
/// helper isn't running.
/// With the game's session key (`key`, 0.5.0 on), the ticket names it, and only a probe signed
/// with that key may use it.
pub fn ticket_for(name: &str, key: Option<&nat_proto::SessionKey>) -> Option<nat_proto::Ticket> {
    Some(ticket_on(KEYS.get()?, name, today(), key))
}

/// A tunnel's first message (0.5.2's T, tunnel.rs): a probe naming the player, with a ticket
/// for that name and the session key it names, signed with that key, as a probe that registers
/// must be; or, at a relay, the player's relay pass for a session key, signed with that key, as
/// a pass this helper answers with a ticket must be (a game whose UDP to the relay got nowhere
/// has no ticket from it yet: the add-on's fallback to the tunnel, 2026-11-15). The name it
/// proves. `from`: the player's real address (the pass checks' limits are by address).
pub fn tunnel_auth(data: &[u8], from: IpAddr) -> Option<String> {
    let keys = KEYS.get()?;
    match Message::decode(data)? {
        Message::Probe { nonce, name, ticket, cookie, .. } => {
            let (key, signature) = nat_proto::key_of(data)?;
            (!name.is_empty()
                && ticket_valid(keys, &name, &ticket, today(), Some(&key))
                && identity::verify_bytes(&key, &nat_proto::probe_message(nonce, &cookie, &name), &signature))
            .then_some(name)
        }
        Message::TicketPresent { nonce, name, day, signature } => {
            let (key, session_signature) = nat_proto::key_of(data)?;
            (!name.is_empty()
                && crate::relay_pass::valid(&name, day, &signature, from, Some(&key), false)
                && identity::verify_bytes(&key, &nat_proto::present_message(nonce, &name, day), &session_signature))
            .then_some(name)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tunnel_advertise_tests {
    use super::*;

    /// A game registered through a tunnel (from loopback) whose sign-in comes from its real
    /// address over UDP is still given its relay address.
    #[test]
    fn a_tunnelled_registration_counts_for_its_players_real_address() {
        let real: IpAddr = "198.51.100.44".parse().unwrap();
        crate::tunnel::test_tunnel_at(52_999, real);
        let mut t = Table::new(NatConfig::default(), Ipv4Addr::new(203, 0, 113, 1));
        let src: SocketAddrV4 = "127.0.0.1:52999".parse().unwrap();
        t.probe(src, probe_flags::WANT_RELAY, 1, None, "Tunnelled", Instant::now());
        let advertised = t.advertised_for("Tunnelled", real);
        assert!(advertised.is_some(), "its real address");
        assert_eq!(t.advertised_for("Tunnelled", IpAddr::V4(*src.ip())), advertised, "and loopback, as before");
        assert_eq!(t.advertised_for("Tunnelled", "203.0.113.9".parse().unwrap()), None, "not anyone's");
    }
}

#[cfg(test)]
mod tunnel_auth_tests {
    /// A relay pass for the session key, signed with that key, opens a tunnel for its name (a
    /// game the relay never heard over UDP); the same pass signed with another key, or naming
    /// someone else, doesn't.
    #[test]
    fn a_relay_pass_proves_a_tunnel() {
        super::test_keys();
        let key = identity::Identity::generate();
        let name = "PassTester";
        let (day, signature) = crate::relay_pass::test_pass(name, Some(&key.public_key()));
        let present = |name: &str, signer: &identity::Identity| {
            let nonce = 9u32;
            let mut data = nat_proto::Message::TicketPresent {
                nonce,
                name: name.into(),
                day,
                signature,
            }
            .encode();
            nat_proto::add_key(&mut data, &key.public_key(), &signer.sign_bytes(&nat_proto::present_message(nonce, name, day)));
            data
        };
        let from: std::net::IpAddr = "198.51.100.9".parse().unwrap();
        assert_eq!(super::tunnel_auth(&present(name, &key), from).as_deref(), Some(name));
        assert_eq!(super::tunnel_auth(&present(name, &identity::Identity::generate()), from), None, "signed with another key");
        assert_eq!(super::tunnel_auth(&present("SomeoneElse", &key), from), None, "the pass names someone else");
    }
}

/// Sets the helper's keys for a test (as a test of its own does), the same in every test.
#[cfg(test)]
pub(crate) fn test_keys() {
    let _ = KEYS.set(Keys { ticket: [1; 32], cookie: [2; 32] });
}

/// Registers `name` with this helper for a test (`relayed` or direct, from a public address).
#[cfg(test)]
pub(crate) fn test_register(name: &str, addr: SocketAddrV4, relayed: bool) {
    let table = Arc::clone(TABLE.get_or_init(|| Arc::new(Mutex::new(Table::new(NatConfig::default(), Ipv4Addr::new(192, 0, 2, 1))))));
    let now = Instant::now();
    let (flags, mapping) = if relayed { (probe_flags::WANT_RELAY, None) } else { (0, Some(addr)) };
    table.lock().unwrap_or_else(std::sync::PoisonError::into_inner).probe(addr, flags, 1, mapping, name, now);
}

/// Days a ticket works: the day it was issued and the next six. The game
/// gets a new one each time it signs in to the API (at every start), so
/// only a game left running for a week loses its relay; a ticket someone
/// copies stops working within the week.
const TICKET_DAYS: u64 = 7;

fn today() -> u64 {
    minute() / (24 * 60)
}

/// The ticket for `name` issued on `day` (days since 1970): the day's low 16
/// bits, then a MAC of the name and the day (and the game's session key, when it has one).
fn ticket_on(keys: &Keys, name: &str, day: u64, key: Option<&nat_proto::SessionKey>) -> nat_proto::Ticket {
    let name = identity::name_key(name);
    let day_bytes = day.to_be_bytes();
    let full = match key {
        None => mac(&keys.ticket, &[b"fes-nat-ticket-v2", name.as_bytes(), &day_bytes]),
        Some(k) => mac(&keys.ticket, &[b"fes-nat-ticket-v3", name.as_bytes(), &day_bytes, k]),
    };
    let mut ticket = [0; 16];
    ticket[..2].copy_from_slice(&(day as u16).to_be_bytes());
    ticket[2..].copy_from_slice(&full[..14]);
    ticket
}

/// Whether `ticket` is `name`'s (for the session key `key`, when the probe carries one) and
/// still good on `today`.
fn ticket_valid(keys: &Keys, name: &str, ticket: &nat_proto::Ticket, today: u64, key: Option<&nat_proto::SessionKey>) -> bool {
    let issued = u16::from_be_bytes([ticket[0], ticket[1]]);
    let age = u64::from((today as u16).wrapping_sub(issued));
    age < TICKET_DAYS && same(&ticket_on(keys, name, today - age, key), ticket)
}

/// Whether probes and relay passes must carry the game's session key: once every client the
/// server lets in sends one (0.5.0 on). Until then a ticket without one works as before.
fn keyed_only() -> bool {
    crate::clients::minimum_at_least([0, 4, 8])
}

/// Whether `from` may have one more probe signature checked now (a check costs a little; a
/// game probes a few times a second while it finds its address, then every 20 s). Asked only
/// once a probe's cookie came back, so only for addresses that really receive (a forged
/// source can't fill it); when full, it starts again rather than refusing new addresses.
fn may_check_signature(from: IpAddr, now: Instant) -> bool {
    const PER_ADDRESS: u32 = 40;
    const WINDOW: Duration = Duration::from_secs(10);
    static SEEN: std::sync::LazyLock<Mutex<HashMap<IpAddr, (Instant, u32)>>> = std::sync::LazyLock::new(Default::default);
    let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if seen.len() >= 20_000 && !seen.contains_key(&from) {
        seen.retain(|_, (at, _)| now.duration_since(*at) < WINDOW);
        if seen.len() >= 20_000 {
            seen.clear();
        }
    }
    let entry = seen.entry(from).or_insert((now, 0));
    if now.duration_since(entry.0) >= WINDOW {
        *entry = (now, 0);
    }
    entry.1 += 1;
    entry.1 <= PER_ADDRESS
}

/// The cookie for a probe from `src` for `name`, in time bucket `bucket`
/// (minutes).
fn cookie_for(keys: &Keys, src: SocketAddrV4, name: &str, bucket: u64) -> nat_proto::Cookie {
    let full = mac(
        &keys.cookie,
        &[&src.ip().octets(), &src.port().to_be_bytes(), identity::name_key(name).as_bytes(), &bucket.to_be_bytes()],
    );
    full[..16].try_into().expect("16 of 32 bytes")
}

fn minute() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() / 60)
}

/// Compares secrets in time that doesn't depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Debug, Clone)]
struct Peer {
    name: String,
    /// Why it's relayed or direct (J5): `asked`, `symmetric`, `no_mapping`, `double_nat`,
    /// `failed_joins`, `unreachable_mapping`, `split_ports` (JC3), `unreachable_peer` (JC4), or
    /// `direct` (a public mapping), for the `nat` event and support.
    why: &'static str,
    /// The Storm socket's public address, as this helper sees it.
    real: SocketAddrV4,
    /// What the player's game advertises to the others.
    advertise: SocketAddrV4,
    relayed: bool,
    vport: Option<u16>,
    last_seen: Instant,
    window_start: Instant,
    window_bytes: usize,
    window_packets: u32,
    /// New pairs asked about in this window ([`MAX_ASKS_PER_SECOND`]).
    window_asks: u32,
    /// The registration's secret: relayed data must carry it, both ways.
    tag: nat_proto::Tag,
    /// Since when `advertise` has been what it is.
    settled_since: Instant,
    /// Packets relayed from this player and to them since [`Table::flows`] last looked.
    sent: u64,
    received: u64,
    /// The game's last probe (relayed traffic doesn't count: a registration lives on that).
    probed_at: Instant,
    /// The game's round trip to this server, as it last measured it.
    rtt_ms: Option<u16>,
    /// The share of the game's recent pings to this server that never came back, in tenths of
    /// a percent (0.5.7's R11); none from a game before it.
    loss: Option<u16>,
    /// Other ports on `real`'s address this player's relayed data came from, with its tag:
    /// the game's second Storm socket, or a NAT that gives each socket (or destination) its
    /// own port. Relayed data from them is theirs.
    aliases: Vec<SocketAddrV4>,
    /// Where this player's relayed data last came from, and when: packets for them go back
    /// there (the socket that sent), not to `real` (the one that probes).
    data_from: Option<(SocketAddrV4, Instant)>,
    /// Since when this player has been registered from `real` (a new socket starts over).
    since: Instant,
    /// The rhythm of what they send through the relay: gaps and bursts (F6).
    cadence: Cadence,
    /// The reach check of its port mapping (J1): the nonce sent and when, the mapping it was
    /// sent to, and when its nonce came back (proven reachable).
    reach: Option<(u32, Instant)>,
    reach_to: Option<SocketAddrV4>,
    reach_ok: Option<Instant>,
}

/// A silence in a player's relayed traffic this long, after steady sending, is a gap (F6).
const GAP: Duration = Duration::from_secs(1);
/// What comes in this long after a gap is its burst.
const BURST_WINDOW: Duration = Duration::from_millis(250);
/// A burst is this many times the packets steady sending brings in [`BURST_WINDOW`], and at
/// least [`BURST_LEAST`]: held packets let go at once, as a lag switch does.
const BURST_TIMES: f64 = 3.0;
const BURST_LEAST: u32 = 8;
/// Steady sending: at least this many packets a second before the gap (the game sends 30).
const STEADY: f64 = 10.0;

/// A player's relayed sending rhythm (the 0.5.0 plan's F6): gaps after steady sending, the
/// bursts after them, and the longest gap, since [`Cadence::take`] last looked.
#[derive(Debug, Clone, Default)]
struct Cadence {
    last: Option<Instant>,
    /// Packets since `window_start`, and the rate of the window before (packets a second).
    window_start: Option<Instant>,
    window_packets: u32,
    rate: f64,
    /// A gap just ended: when, the rate before it, and the packets since.
    burst: Option<(Instant, f64, u32)>,
    gaps: u32,
    bursts: u32,
    longest_ms: u32,
}

impl Cadence {
    fn packet(&mut self, now: Instant) {
        if let Some((at, rate, n)) = self.burst {
            if now.duration_since(at) <= BURST_WINDOW {
                self.burst = Some((at, rate, n + 1));
            } else {
                self.burst = None;
                #[allow(clippy::cast_precision_loss)]
                let expected = rate * BURST_WINDOW.as_secs_f64();
                if n >= BURST_LEAST && f64::from(n) >= expected * BURST_TIMES {
                    self.bursts += 1;
                }
            }
        }
        if let Some(last) = self.last {
            let gap = now.duration_since(last);
            if gap >= GAP && self.rate >= STEADY {
                self.gaps += 1;
                self.longest_ms = self.longest_ms.max(u32::try_from(gap.as_millis()).unwrap_or(u32::MAX));
                self.burst = Some((now, self.rate, 1));
                // The silence isn't steady sending: start the rate over.
                self.window_start = Some(now);
                self.window_packets = 0;
            }
        }
        self.last = Some(now);
        let start = *self.window_start.get_or_insert(now);
        self.window_packets += 1;
        let span = now.duration_since(start);
        if span >= Duration::from_secs(2) {
            self.rate = f64::from(self.window_packets) / span.as_secs_f64();
            self.window_start = Some(now);
            self.window_packets = 0;
        }
    }

    /// Gaps, bursts and the longest gap (ms) since the last call.
    fn take(&mut self) -> (u32, u32, u32) {
        let out = (self.gaps, self.bursts, self.longest_ms);
        (self.gaps, self.bursts, self.longest_ms) = (0, 0, 0);
        out
    }
}

/// How long a direct player's address must stand before the address echo gives it out: the
/// hook checks a second port first, and a NAT that gives every destination its own port
/// then moves to the relay (a fraction of a second later).
const SETTLE: Duration = Duration::from_secs(2);

/// An address echo's source is forgotten this long after it last asked.
const ECHO_FORGET: Duration = Duration::from_secs(60);
/// Echo sources kept: addresses, and ports at each (the oldest goes).
const MAX_ECHO_IPS: usize = 10_000;
const MAX_ECHOES_PER_IP: usize = 8;
/// Another game behind the same address asking for its echo this long before a lone
/// player there registered, or since, makes that player's address anyone's.
const ECHO_OVERLAP: Duration = Duration::from_secs(5);

/// A port at an address that asked for its address echo ([`Table::advertised_for_echo`]).
#[derive(Debug, Clone, Copy)]
struct EchoSource {
    port: u16,
    first_asked: Instant,
    last_asked: Instant,
}

/// A registered player, by number (so relaying a packet allocates nothing).
type Id = u64;

/// Who is registered, and how to reach them. No sockets, so it can be tested.
#[derive(Debug)]
pub struct Table {
    cfg: NatConfig,
    relay_ip: Ipv4Addr,
    next_id: Id,
    peers: HashMap<Id, Peer>,
    by_name: HashMap<String, Id>,
    by_real: HashMap<SocketAddrV4, Id>,
    /// [`Peer::aliases`], indexed.
    by_alias: HashMap<SocketAddrV4, Id>,
    /// Who registered from each address (at most [`MAX_PEERS_PER_IP`] each): what an unknown
    /// port's tag is checked against, without a scan of everyone.
    by_ip: HashMap<Ipv4Addr, Vec<Id>>,
    /// Relay ports given back by a Bye, and when: not handed out again for [`EXPIRY`], as
    /// the departed player's peers may still be sending to them.
    retired: HashMap<u16, Instant>,
    by_vport: HashMap<u16, Id>,
    by_advertise: HashMap<SocketAddrV4, Id>,
    /// Who may reach whom ([`NatConfig::relay_pairs`]), by [`pair`], and when last used.
    pairs: HashMap<(Id, Id), Instant>,
    /// Pairs the server said no to, and when ([`REFUSED_FOR`]).
    refused: HashMap<(Id, Id), Instant>,
    /// Pairs to ask the server about ([`Self::asks`]): (sender, receiver).
    asks: Vec<(Id, Id)>,
    /// Pairs being asked about, by [`pair`], since when ([`ASKING_FOR`]).
    asking: HashMap<(Id, Id), Instant>,
    /// Asks this second, per address ([`MAX_ASKS_PER_IP`]) and in all ([`MAX_ASKS_ALL`]).
    asks_by_ip: HashMap<Ipv4Addr, (Instant, u32)>,
    asks_all: (Instant, u32),
    /// Who asked for their address echo lately, by address ([`Self::advertised_for_echo`]),
    /// and when that was last swept.
    echoes: HashMap<Ipv4Addr, Vec<EchoSource>>,
    echoes_swept: Instant,
    /// Reach checks to send (J1): to a player's mapped address, with the nonce.
    reach_out: Vec<(SocketAddrV4, u32)>,
    /// Players of other relays who may reach ours (global matchmaking, G1 item 8): by their
    /// name's key and our player, when last used; the ones the matchmaking server refused, and
    /// those being asked about.
    remote_pairs: HashMap<(String, Id), Instant>,
    remote_refused: HashMap<(String, Id), Instant>,
    remote_asking: HashMap<(String, Id), Instant>,
    /// Addresses on other relays our players sent to (their packets forwarded there), when, and
    /// who first replied from there: what comes back from one to that player is a reply, as on a
    /// stateful firewall, from that same player only (an address can pass to someone else).
    outbound: HashMap<(Id, SocketAddrV4), (Instant, Option<String>)>,
    /// How many of [`Self::outbound`] each player has.
    outbound_per_player: HashMap<Id, usize>,
}

/// The most addresses kept for replies ([`Table::outbound`]), in all and per player.
const MAX_OUTBOUND: usize = 50_000;
const MAX_OUTBOUND_PER_PLAYER: usize = 64;

/// Where a packet another relay forwarded goes ([`Table::deliver`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    /// To this player's game (its address, and its registration's tag).
    Send(SocketAddrV4, nat_proto::Tag),
    /// The matchmaking server is to be asked about the pair first (our player, and their name).
    Ask(Id, String),
    Drop,
}

/// The key of two players' pair, the same either way round.
fn pair(a: Id, b: Id) -> (Id, Id) {
    (a.min(b), a.max(b))
}

impl Table {
    pub fn new(cfg: NatConfig, relay_ip: Ipv4Addr) -> Self {
        Self {
            cfg,
            relay_ip,
            next_id: 0,
            peers: HashMap::new(),
            by_name: HashMap::new(),
            by_real: HashMap::new(),
            by_alias: HashMap::new(),
            by_ip: HashMap::new(),
            retired: HashMap::new(),
            by_vport: HashMap::new(),
            by_advertise: HashMap::new(),
            pairs: HashMap::new(),
            refused: HashMap::new(),
            asks: Vec::new(),
            asking: HashMap::new(),
            asks_by_ip: HashMap::new(),
            asks_all: (Instant::now(), 0),
            echoes: HashMap::new(),
            remote_pairs: HashMap::new(),
            remote_refused: HashMap::new(),
            remote_asking: HashMap::new(),
            outbound: HashMap::new(),
            outbound_per_player: HashMap::new(),
            echoes_swept: Instant::now(),
            reach_out: Vec::new(),
        }
    }

    fn wants_relay(&self, observed: SocketAddrV4, flags: u8, mapping: Option<SocketAddrV4>) -> bool {
        let public_mapping = mapping.is_some_and(|m| !nat_proto::is_private(*m.ip()));
        match self.cfg.relay {
            RelayMode::Off => false,
            RelayMode::All => true,
            RelayMode::Auto => {
                // A router port mapping makes the player reachable as it is.
                //
                // Without one, nobody can start a connection to them: the game's own NAT
                // probes don't get a joiner through in practice (the first community night,
                // 2026-10-02: every host without a mapping - a router out of free ports, no
                // UPnP, carrier-grade NAT - could invite no one, and everyone could join the
                // hosts with one). So every player without a mapping goes through the relay,
                // whatever their NAT; players with one stay direct.
                //
                // A LAN party with the server on the same network relays nobody: the players
                // reach each other there as they are.
                // Asking for it, or a NAT that gives every destination its own port, still
                // always gets it.
                let lan_server = nat_proto::is_private(*observed.ip()) && nat_proto::is_private(self.relay_ip);
                flags & (probe_flags::WANT_RELAY | probe_flags::SYMMETRIC) != 0 || (!public_mapping && !lan_server)
            }
        }
    }

    fn free_vport(&self) -> Option<u16> {
        let (first, last) = self.cfg.relay_ports;
        (first..=last).find(|p| !self.by_vport.contains_key(p) && self.retired.get(p).is_none_or(|at| at.elapsed() > EXPIRY))
    }

    /// A relay port for a new registration from `src`: a free one, while that address holds
    /// fewer than [`MAX_RELAYED_PER_IP`] (registrations from `src` itself aside: they go).
    fn free_vport_for(&self, src: SocketAddrV4) -> Option<u16> {
        // A tunnel's player (tunnel.rs): every one is at 127.0.0.1, and the tunnels have their
        // own limit per real address.
        if src.ip().is_loopback() && crate::tunnel::real_ip(src.port()).is_some() {
            return self.free_vport();
        }
        let held = self.by_ip.get(src.ip()).map_or(0, |ids| {
            ids.iter().filter_map(|id| self.peers.get(id)).filter(|p| p.vport.is_some() && p.real != src).count()
        });
        if held >= quazal::prudp::many_per_ip().unwrap_or(MAX_RELAYED_PER_IP) {
            return None;
        }
        self.free_vport()
    }

    /// Takes a player out of the table, indexes and all.
    fn take(&mut self, id: Id) -> Option<Peer> {
        let p = self.peers.remove(&id)?;
        if let Some(ids) = self.by_ip.get_mut(p.real.ip()) {
            ids.retain(|i| *i != id);
            if ids.is_empty() {
                self.by_ip.remove(p.real.ip());
            }
        }
        self.by_name.remove(&p.name);
        if self.by_real.get(&p.real) == Some(&id) {
            self.by_real.remove(&p.real);
        }
        for a in &p.aliases {
            if self.by_alias.get(a) == Some(&id) {
                self.by_alias.remove(a);
            }
        }
        if self.by_advertise.get(&p.advertise) == Some(&id) {
            self.by_advertise.remove(&p.advertise);
        }
        if let Some(v) = p.vport {
            self.by_vport.remove(&v);
        }
        Some(p)
    }

    /// Whether a player is registered from `ip` (which proved, with a cookie, that it receives
    /// here).
    pub fn registered_from(&self, ip: Ipv4Addr) -> bool {
        self.by_ip.contains_key(&ip)
    }

    /// Whether a probe from `src` for `name` may register: the table and
    /// each address have a limit (a refresh of an existing one always may).
    pub fn admits(&self, src: SocketAddrV4, name: &str) -> bool {
        if self.by_name.contains_key(&identity::name_key(name)) {
            return true;
        }
        let here = self.peers.values().filter(|p| p.real.ip() == src.ip()).count();
        self.peers.len() < MAX_PEERS && here < quazal::prudp::many_per_ip().unwrap_or(MAX_PEERS_PER_IP)
    }

    /// [`Self::register`], for tests that always get a relay port.
    #[cfg(test)]
    pub fn probe(&mut self, src: SocketAddrV4, flags: u8, nonce: u32, mapping: Option<SocketAddrV4>, name: &str, now: Instant) -> Message {
        self.register(src, flags, nonce, mapping, name, now).expect("registered")
    }

    /// A probe carried `nonce`, the reach check that got through to `name`'s socket (J1): their
    /// mapping lets others in, if it's the one sent.
    pub fn note_reach(&mut self, name: &str, nonce: Option<u32>, now: Instant) {
        let Some(nonce) = nonce else { return };
        if let Some(p) = self.by_name.get(&identity::name_key(name)).and_then(|id| self.peers.get_mut(id)) {
            if p.reach.is_some_and(|(n, _)| n == nonce) && p.reach_ok.is_none() {
                p.reach_ok = Some(now);
            }
        }
    }

    /// The reach checks to send now (J1).
    pub fn take_reach_out(&mut self) -> Vec<(SocketAddrV4, u32)> {
        std::mem::take(&mut self.reach_out)
    }

    /// Registers (or refreshes) the player behind `src` and answers its probe. `None`, and
    /// nothing changed, for a player who wants or needs the relay when there's no relay port
    /// for them (all taken, or their address holds its share): registered direct instead,
    /// their own address went to everyone they play with.
    pub fn register(&mut self, src: SocketAddrV4, flags: u8, nonce: u32, mapping: Option<SocketAddrV4>, name: &str, now: Instant) -> Option<Message> {
        // What the client said, for the reason only (a private one is a router behind another).
        let claimed = mapping;
        // The router port mapping the client reports is only its word: a mapping on another
        // address than the one this probe came from would have this player advertised (and
        // relayed packets routed) at someone else's address.
        let mapping = mapping.filter(|m| m.ip() == src.ip());
        // JC3: a router forwarding another port than the one the game's packets leave from
        // (Gexiii's, ca1 Nov 2026: a new UPnP port each session, packets from 13000). Advertised
        // at that port, the game's own packets come from an address its peers don't know (as
        // hosts, such players lost 62% of joins against 42%). So the address it sends from is
        // the one checked (J1) and advertised; relayed when that doesn't let others in. Only
        // with the relay on: without it there's no check, and no fallback when it fails.
        let split = self.cfg.relay == RelayMode::Auto && mapping.is_some_and(|m| !nat_proto::is_private(*m.ip()) && m.port() != src.port());
        let checked = |m: SocketAddrV4| if split { src } else { m };
        let key = if name.is_empty() { format!("@{src}") } else { identity::name_key(name) };
        // Moved to the relay by the matchmaking server (their joins kept failing, J2), or here: a
        // mapping whose reach check didn't come back (J1).
        // Or lately, on this network, for a week (JC2).
        let forced = forced().get(&key).copied().or_else(|| crate::relay_moves::lasting(&key, *src.ip())).or_else(|| {
            let o = self.by_name.get(&key).and_then(|id| self.peers.get(id))?;
            let failed = !o.relayed
                && o.reach_ok.is_none()
                && o.reach_to.is_some()
                && o.reach_to == mapping.map(checked)
                && o.reach.is_some_and(|(_, sent)| now.saturating_duration_since(sent) > REACH_WAIT);
            failed.then_some(if split { "split_ports" } else { "unreachable_mapping" })
        });
        let known = self.by_name.get(&key).and_then(|id| self.peers.get(id));
        if (known.is_some_and(|o| o.relayed) || forced.is_some() || self.wants_relay(src, flags, mapping))
            && known.and_then(|o| o.vport).or_else(|| self.free_vport_for(src)).is_none()
        {
            return None;
        }
        // Another player live at this very address and port, and this one says the router
        // forwards that port to it: two PCs behind one router, the forward colliding with the
        // other's traffic (J7). The live one stays; this one is told to forward another port.
        if let Some(other) = self.by_real.get(&src).and_then(|id| self.peers.get(id)) {
            if other.name != key && mapping == Some(src) && now.saturating_duration_since(other.last_seen) < LIVE_AT_ADDRESS {
                return Some(Message::ProbeReply {
                    nonce,
                    observed: src,
                    advertise: src,
                    flags: reply_flags::PORT_TAKEN,
                    relay_ip: self.relay_ip,
                    relay_ports: self.cfg.relay_ports,
                    cookie: [0; 16],
                    tag: [0; 8],
                });
            }
        }
        let old = self.by_name.get(&key).copied().and_then(|id| self.take(id).map(|p| (id, p)));
        // Someone else registered from this address before (a restarted game
        // with another account): that registration is stale.
        if let Some(other) = self.by_real.get(&src).copied() {
            self.take(other);
        }
        // The game already told other players the address it got, so a
        // registration keeps it: a relayed player stays relayed (on the same
        // relay port), and a direct one keeps its address unless its NAT
        // gave it a new one. A direct player can still move to the relay
        // (the hook asks before it tells the game anything).
        let relayed = old.as_ref().is_some_and(|(_, o)| o.relayed) || forced.is_some() || self.wants_relay(src, flags, mapping);
        let vport = if relayed {
            old.as_ref().and_then(|(_, o)| o.vport).or_else(|| self.free_vport_for(src))
        } else {
            None
        };
        // Checked above, before anything was taken out.
        let relayed = relayed && vport.is_some();
        let id = old.as_ref().map_or_else(
            || {
                self.next_id += 1;
                self.next_id
            },
            |(id, _)| *id,
        );
        // Another player's advertised address is theirs: relayed packets for it go to them.
        let taken = |table: &Self, a: &SocketAddrV4| table.by_advertise.get(a).is_some_and(|other| *other != id);
        let advertise = match (vport, mapping, &old) {
            (Some(v), _, _) => SocketAddrV4::new(self.relay_ip, v),
            (None, _, Some((_, o))) if !o.relayed && o.real == src => o.advertise,
            (None, Some(m), _) if !nat_proto::is_private(*m.ip()) => checked(m),
            _ => src,
        };
        let advertise = if vport.is_none() && taken(self, &advertise) { src } else { advertise };
        let why = match (relayed, forced) {
            (true, Some(why)) => why,
            // Relayed before: the reason it was.
            (true, None) if old.as_ref().is_some_and(|(_, o)| o.relayed) => old.as_ref().map_or("asked", |(_, o)| o.why),
            (true, None) if flags & probe_flags::WANT_RELAY != 0 => "asked",
            (true, None) if flags & probe_flags::SYMMETRIC != 0 => "symmetric",
            (true, None) if claimed.is_some_and(|m| nat_proto::is_private(*m.ip())) => "double_nat",
            (true, None) => "no_mapping",
            (false, _) => "direct",
        };
        let peer = Peer {
            name: key.clone(),
            why,
            real: src,
            advertise,
            relayed,
            vport,
            last_seen: now,
            window_start: old.as_ref().map_or(now, |(_, o)| o.window_start),
            window_bytes: old.as_ref().map_or(0, |(_, o)| o.window_bytes),
            window_packets: old.as_ref().map_or(0, |(_, o)| o.window_packets),
            window_asks: old.as_ref().map_or(0, |(_, o)| o.window_asks),
            // Kept while the registration lives: the game already relays with it.
            tag: old.as_ref().map_or_else(rand::random, |(_, o)| o.tag),
            settled_since: old.as_ref().filter(|(_, o)| o.advertise == advertise).map_or(now, |(_, o)| o.settled_since),
            sent: old.as_ref().map_or(0, |(_, o)| o.sent),
            received: old.as_ref().map_or(0, |(_, o)| o.received),
            probed_at: now,
            rtt_ms: old.as_ref().and_then(|(_, o)| o.rtt_ms),
            loss: old.as_ref().and_then(|(_, o)| o.loss),
            // The other ports stay theirs while the address does.
            aliases: old
                .as_ref()
                .map(|(_, o)| o.aliases.iter().copied().filter(|a| a.ip() == src.ip() && *a != src).collect())
                .unwrap_or_default(),
            data_from: old.as_ref().and_then(|(_, o)| o.data_from).filter(|(a, _)| a.ip() == src.ip()),
            since: old.as_ref().filter(|(_, o)| o.real == src).map_or(now, |(_, o)| o.since),
            cadence: old.as_ref().map(|(_, o)| o.cadence.clone()).unwrap_or_default(),
            reach: None,
            reach_to: None,
            reach_ok: None,
        };
        let mut peer = peer;
        // A direct player with a mapping: check from another address that it lets others in
        // (J1); a new mapping is checked again, a proven one every RECHECK.
        if !relayed && self.cfg.relay == RelayMode::Auto {
            if let Some(m) = mapping.filter(|m| !nat_proto::is_private(*m.ip())).map(checked) {
                let carried = old.as_ref().filter(|(_, o)| o.reach_to == Some(m)).map(|(_, o)| (o.reach, o.reach_ok));
                let (reach, ok) = carried.unwrap_or((None, None));
                let proven = ok.is_some_and(|at| now.saturating_duration_since(at) < REACH_RECHECK);
                let pending = reach.is_some_and(|(_, sent)| now.saturating_duration_since(sent) < REACH_RESEND);
                peer.reach_to = Some(m);
                (peer.reach, peer.reach_ok) = (reach, ok.filter(|_| proven));
                if !proven && !pending {
                    let nonce = rand::random::<u32>() | 1;
                    peer.reach = Some((nonce, now));
                    if self.reach_out.len() < 1000 {
                        for _ in 0..REACH_COPIES {
                            self.reach_out.push((m, nonce));
                        }
                    }
                }
            }
        }
        // The check not back yet, and not given up on: the client holds the address from its
        // game until it is (J1).
        let reach_pending = !relayed && peer.reach_ok.is_none() && peer.reach.is_some_and(|(_, sent)| now.saturating_duration_since(sent) <= REACH_WAIT);
        let tag = peer.tag;
        for a in &peer.aliases {
            self.by_alias.insert(*a, id);
        }
        missed().remove(&key);
        self.by_name.insert(key, id);
        self.by_real.insert(src, id);
        self.by_ip.entry(*src.ip()).or_default().push(id);
        if !taken(self, &advertise) {
            self.by_advertise.insert(advertise, id);
        }
        if let Some(v) = vport {
            self.by_vport.insert(v, id);
        }
        self.peers.insert(id, peer);
        Some(Message::ProbeReply {
            nonce,
            observed: src,
            advertise,
            flags: if relayed {
                reply_flags::RELAYED
            } else if reach_pending {
                reply_flags::REACH_PENDING
            } else {
                0
            },
            relay_ip: self.relay_ip,
            relay_ports: self.cfg.relay_ports,
            cookie: [0; 16],
            tag,
        })
    }

    /// [`Self::route`], for a packet that must carry its sender's `tag`.
    ///
    /// From a port the player didn't register on, their tag proves it's theirs as long as it
    /// comes from their address: the game's other Storm socket, or a NAT that maps each socket
    /// (or destination) to its own port, as PlaySkill's mobile carrier did (eu1, 2026-10-06:
    /// registered from 47868, the match's traffic from 47861, dropped until the game happened
    /// to register again). That port is theirs from then on. Someone else at the address
    /// (carrier-grade NAT) doesn't have the tag.
    pub fn route_tagged(&mut self, src: SocketAddrV4, tag: nat_proto::Tag, to: SocketAddrV4, len: usize, now: Instant) -> Option<(SocketAddrV4, SocketAddrV4, nat_proto::Tag)> {
        let sender_id = match self.by_real.get(&src).or_else(|| self.by_alias.get(&src)) {
            Some(id) => *id,
            None => self.adopt_port(src, &tag)?,
        };
        if !same(&self.peers.get(&sender_id)?.tag, &tag) {
            return None;
        }
        let (target, from, target_id) = self.route_from(sender_id, to, len, now)?;
        if let Some(sender) = self.peers.get_mut(&sender_id) {
            sender.data_from = Some((src, now));
        }
        let target_tag = self.peers.get(&target_id)?.tag;
        Some((target, from, target_tag))
    }

    /// The player registered from `src`'s address with `tag`, taking `src` as theirs too.
    fn adopt_port(&mut self, src: SocketAddrV4, tag: &nat_proto::Tag) -> Option<Id> {
        let id = *self.by_ip.get(src.ip())?.iter().find(|id| self.peers.get(id).is_some_and(|p| same(&p.tag, tag)))?;
        let peer = self.peers.get_mut(&id)?;
        if peer.aliases.len() >= MAX_ALIASES {
            let old = peer.aliases.remove(0);
            self.by_alias.remove(&old);
        }
        peer.aliases.push(src);
        self.by_alias.insert(src, id);
        Some(id)
    }

    /// Where a relayed packet from `src` to `to` goes: the receiver's real
    /// address, and the sender address its game should see. `None` drops it
    /// (unknown sender or receiver, or the sender is over its rate).
    pub fn route(&mut self, src: SocketAddrV4, to: SocketAddrV4, len: usize, now: Instant) -> Option<(SocketAddrV4, SocketAddrV4)> {
        let sender_id = *self.by_real.get(&src)?;
        self.route_from(sender_id, to, len, now).map(|(target, from, _)| (target, from))
    }

    /// [`Self::route`] for the player `sender_id`; also the receiver's id.
    fn route_from(&mut self, sender_id: Id, to: SocketAddrV4, len: usize, now: Instant) -> Option<(SocketAddrV4, SocketAddrV4, Id)> {
        let (first, last) = self.cfg.relay_ports;
        // A relay port, or else a player's own address (one on the relay's address whose port
        // happens to be in the relay's range: a player on the server's own machine).
        let relayed = (*to.ip() == self.relay_ip && (first..=last).contains(&to.port()))
            .then(|| self.by_vport.get(&to.port()))
            .flatten();
        let target_id = *relayed.or_else(|| self.by_advertise.get(&to)).or_else(|| self.by_real.get(&to))?;
        if target_id == sender_id {
            return None;
        }
        if self.cfg.relay_pairs && !self.paired(sender_id, target_id, now) {
            return None;
        }
        // Back to the socket their data last came from, while it's recent; else the one that
        // probes (it keeps its own mapping alive).
        let target = self
            .peers
            .get(&target_id)
            .map(|p| p.data_from.filter(|(_, at)| now.duration_since(*at) < DATA_FROM_FRESH).map_or(p.real, |(a, _)| a))?;
        let from = self.charge(sender_id, len, now)?;
        if let Some(receiver) = self.peers.get_mut(&target_id) {
            receiver.received += 1;
        }
        Some((target, from, target_id))
    }

    /// Charges a relayed packet of `len` bytes to `sender_id`'s allowance: the address the
    /// others see them at, or None when they're over it (the packet is dropped).
    fn charge(&mut self, sender_id: Id, len: usize, now: Instant) -> Option<SocketAddrV4> {
        let limit = self.cfg.relay_kbps_per_player as usize * 1024;
        let sender = self.peers.get_mut(&sender_id)?;
        sender.last_seen = now;
        if now.duration_since(sender.window_start) >= Duration::from_secs(1) {
            sender.window_start = now;
            sender.window_bytes = 0;
            sender.window_packets = 0;
            sender.window_asks = 0;
        }
        // Headers count too, and packets: empty payloads must not slip past the byte limit.
        sender.window_bytes += len + nat_proto::DATA_OVERHEAD;
        sender.window_packets += 1;
        if sender.window_bytes > limit || sender.window_packets > MAX_PACKETS_PER_SECOND {
            return None;
        }
        sender.sent += 1;
        sender.cadence.packet(now);
        Some(sender.advertise)
    }

    /// The player sending from `src` with `tag`, whose packet for another relay's address goes
    /// there (G1 item 8): their name and the address the others see them at, charged to their
    /// allowance as relayed data is. None drops it.
    pub fn forwarder(&mut self, src: SocketAddrV4, tag: nat_proto::Tag, to: SocketAddrV4, len: usize, now: Instant) -> Option<(String, SocketAddrV4)> {
        let sender_id = match self.by_real.get(&src).or_else(|| self.by_alias.get(&src)) {
            Some(id) => *id,
            None => self.adopt_port(src, &tag)?,
        };
        if !same(&self.peers.get(&sender_id)?.tag, &tag) {
            return None;
        }
        let from = self.charge(sender_id, len, now)?;
        // What comes back from `to` to this player is a reply ([`Self::deliver`]).
        if let Some((at, _)) = self.outbound.get_mut(&(sender_id, to)) {
            *at = now;
        } else if self.outbound.len() < MAX_OUTBOUND && self.outbound_per_player.get(&sender_id).copied().unwrap_or(0) < MAX_OUTBOUND_PER_PLAYER {
            self.outbound.insert((sender_id, to), (now, None));
            *self.outbound_per_player.entry(sender_id).or_insert(0) += 1;
        }
        let sender = self.peers.get_mut(&sender_id)?;
        sender.data_from = Some((src, now));
        Some((sender.name.clone(), from))
    }

    /// Where a packet another relay forwarded from its player `from_name` for `to` (an address of
    /// one of ours) goes: to our player, once the matchmaking server said it put the two
    /// together ([`NatConfig::relay_pairs`]), asked about first when nobody knows yet.
    pub fn deliver(&mut self, from_name: &str, from: SocketAddrV4, to: SocketAddrV4, now: Instant) -> Delivery {
        let (first, last) = self.cfg.relay_ports;
        let relayed = (*to.ip() == self.relay_ip && (first..=last).contains(&to.port()))
            .then(|| self.by_vport.get(&to.port()))
            .flatten();
        let Some(target_id) = relayed.or_else(|| self.by_advertise.get(&to)).or_else(|| self.by_real.get(&to)).copied() else {
            return Delivery::Drop;
        };
        // A reply to what our player sent there; else the matchmaking server is asked, the way
        // the packet goes (sender to receiver), as for this helper's own pairs.
        let reply = match self.outbound.get_mut(&(target_id, from)) {
            Some((at, who)) if now.duration_since(*at) < PAIR_FRESH => {
                let key = identity::name_key(from_name);
                match who {
                    Some(k) => *k == key,
                    // The first to reply from there is who the address is.
                    None => {
                        *who = Some(key);
                        true
                    }
                }
            }
            _ => false,
        };
        if self.cfg.relay_pairs && !reply {
            let key = (identity::name_key(from_name), target_id);
            match self.remote_pairs.get_mut(&key) {
                Some(at) if now.duration_since(*at) < PAIR_FRESH => *at = now,
                _ => {
                    if self.remote_refused.get(&key).is_some_and(|at| now.duration_since(*at) < REFUSED_FOR)
                        || self.remote_asking.get(&key).is_some_and(|at| now.duration_since(*at) < ASKING_FOR)
                        || self.remote_asking.len() >= MAX_ASKS_ALL as usize
                    {
                        return Delivery::Drop;
                    }
                    self.remote_asking.insert(key, now);
                    let Some(name) = self.peers.get(&target_id).map(|p| p.name.clone()) else {
                        return Delivery::Drop;
                    };
                    return Delivery::Ask(target_id, name);
                }
            }
        }
        let Some(target) = self.peers.get_mut(&target_id) else { return Delivery::Drop };
        target.received += 1;
        let at = target.data_from.filter(|(_, at)| now.duration_since(*at) < DATA_FROM_FRESH).map_or(target.real, |(a, _)| a);
        Delivery::Send(at, target.tag)
    }

    /// What the matchmaking server said about another relay's player `from_name` reaching ours.
    pub fn remote_decided(&mut self, from_name: &str, target_id: Id, may: bool, now: Instant) {
        let key = (identity::name_key(from_name), target_id);
        self.remote_asking.remove(&key);
        if may {
            self.remote_refused.remove(&key);
            self.remote_pairs.insert(key, now);
        } else {
            self.remote_refused.insert(key, now);
        }
    }

    /// Whether `sender` may reach `receiver` now; when nobody knows yet, the pair is queued
    /// for the server to be asked ([`Self::asks`]), within the sender's allowance.
    fn paired(&mut self, sender: Id, receiver: Id, now: Instant) -> bool {
        let key = pair(sender, receiver);
        if let Some(at) = self.pairs.get_mut(&key) {
            if now.duration_since(*at) < PAIR_FRESH {
                *at = now;
                return true;
            }
            self.pairs.remove(&key);
        }
        if self.refused.get(&key).is_some_and(|at| now.duration_since(*at) < REFUSED_FOR) || self.asking.get(&key).is_some_and(|at| now.duration_since(*at) < ASKING_FOR) {
            return false;
        }
        let Some(p) = self.peers.get_mut(&sender) else { return false };
        if now.duration_since(p.window_start) >= Duration::from_secs(1) {
            p.window_start = now;
            p.window_bytes = 0;
            p.window_packets = 0;
            p.window_asks = 0;
        }
        let fresh = |w: &mut (Instant, u32)| {
            if now.duration_since(w.0) >= Duration::from_secs(1) {
                *w = (now, 0);
            }
        };
        let by_ip = self.asks_by_ip.entry(*p.real.ip()).or_insert((now, 0));
        fresh(by_ip);
        fresh(&mut self.asks_all);
        // Lifted where registrations per address are (a load test's players share one).
        let per_ip = if quazal::prudp::many_per_ip().is_some() { MAX_ASKS_ALL } else { MAX_ASKS_PER_IP };
        if p.window_asks < MAX_ASKS_PER_SECOND && by_ip.1 < per_ip && self.asks_all.1 < MAX_ASKS_ALL {
            p.window_asks += 1;
            by_ip.1 += 1;
            self.asks_all.1 += 1;
            self.asks.push((sender, receiver));
            self.asking.insert(key, now);
        }
        false
    }

    /// The pairs to ask the server about, by name: (sender's, receiver's, and the ids for
    /// [`Self::decided`]).
    pub fn asks(&mut self) -> Vec<(Id, Id, String, String)> {
        std::mem::take(&mut self.asks)
            .into_iter()
            .filter_map(|(a, b)| Some((a, b, self.peers.get(&a)?.name.clone(), self.peers.get(&b)?.name.clone())))
            .collect()
    }

    /// What the server said about a pair from [`Self::asks`].
    pub fn decided(&mut self, a: Id, b: Id, may: bool, now: Instant) {
        self.asking.remove(&pair(a, b));
        if may {
            self.refused.remove(&pair(a, b));
            self.pairs.insert(pair(a, b), now);
        } else {
            self.refused.insert(pair(a, b), now);
        }
    }

    /// Pairs two registered players: the server put them together (it had one probe the other).
    pub fn introduce(&mut self, a: &str, b: &str, now: Instant) {
        let (Some(a), Some(b)) = (self.by_name.get(&identity::name_key(a)).copied(), self.by_name.get(&identity::name_key(b)).copied()) else {
            return;
        };
        if a != b {
            self.decided(a, b, true, now);
        }
    }

    /// The matchmaking server put `a` and `b` together (a relay's link, [`crate::link::Body::Introduce`]):
    /// both here, they're paired; one here, the other's packets for them are let through as
    /// if the matchmaking server had been asked (either way round).
    pub fn introduced(&mut self, a: &str, b: &str, now: Instant) {
        let id = |name: &str| self.by_name.get(&identity::name_key(name)).copied();
        match (id(a), id(b)) {
            (Some(_), Some(_)) => self.introduce(a, b, now),
            (Some(here), None) => self.remote_decided(b, here, true, now),
            (None, Some(here)) => self.remote_decided(a, here, true, now),
            (None, None) => {}
        }
    }

    /// Notes `name`'s round trip to this server, and the share of its pings lost, as its game
    /// measured them.
    pub fn note_rtt(&mut self, name: &str, rtt_ms: Option<u16>, loss: Option<u16>) {
        if let Some(p) = self.by_name.get(&identity::name_key(name)).and_then(|id| self.peers.get_mut(id)) {
            if rtt_ms.is_some() {
                p.rtt_ms = rtt_ms;
            }
            if loss.is_some() {
                p.loss = loss;
            }
        }
    }

    /// How `guest`'s game and `host`'s reach each other, when the guest is registered.
    pub fn path(&self, guest: &str, host: &str) -> Option<Path> {
        let peer = |name: &str| self.by_name.get(&identity::name_key(name)).and_then(|id| self.peers.get(id));
        let g = peer(guest)?;
        let h = peer(host);
        Some(Path {
            ping_ms: g.rtt_ms,
            host_ping_ms: h.and_then(|h| h.rtt_ms),
            relayed: g.relayed || h.is_some_and(|h| h.relayed),
            ips: h.map(|h| (*g.real.ip(), *h.real.ip())),
        })
    }

    /// Each player's relayed packets (from them, to them) since the last call.
    pub fn flows(&mut self) -> Vec<(String, u64, u64)> {
        self.peers
            .values_mut()
            .filter(|p| p.sent + p.received > 0 || p.relayed)
            .map(|p| (p.name.clone(), std::mem::take(&mut p.sent), std::mem::take(&mut p.received)))
            .collect()
    }

    /// Each relayed player's gaps after steady sending, the bursts after them, and the longest
    /// gap (ms), when there were any, since the last call (F6).
    pub fn cadences(&mut self) -> Vec<(String, u32, u32, u32)> {
        self.peers
            .values_mut()
            .filter_map(|p| {
                let (gaps, bursts, longest) = p.cadence.take();
                (gaps > 0).then(|| (p.name.clone(), gaps, bursts, longest))
            })
            .collect()
    }

    /// Whether `name`'s game probed at or after `since`.
    pub fn probed_since(&self, name: &str, since: Instant) -> bool {
        self.by_name
            .get(&identity::name_key(name))
            .and_then(|id| self.peers.get(id))
            .is_some_and(|p| p.probed_at >= since)
    }

    /// Who an address the relay saw is: a registered player's game, an unregistered port on
    /// the address a player registered from (a game sending from a port it didn't register),
    /// or nobody known.
    fn who_sent(&self, src: SocketAddrV4) -> String {
        if let Some(p) = self.by_real.get(&src).or_else(|| self.by_alias.get(&src)).and_then(|id| self.peers.get(id)) {
            return p.name.clone();
        }
        let same_ip: Vec<String> = self
            .peers
            .values()
            .filter(|p| p.real.ip() == src.ip())
            .map(|p| format!("{} (registered from port {})", p.name, p.real.port()))
            .collect();
        if same_ip.is_empty() {
            "nobody registered".into()
        } else {
            format!("an unregistered port of {}", same_ip.join(", "))
        }
    }

    /// Whose address `to` is: a player's relay port, the address they advertise, or their
    /// real one (where the relay sends them their packets: a game told it directly).
    fn who_has(&self, to: SocketAddrV4) -> String {
        if let Some(p) = self.by_advertise.get(&to).and_then(|id| self.peers.get(id)) {
            return format!("{}'s {}", p.name, if p.relayed { "relay port" } else { "address" });
        }
        if let Some(p) = self.by_real.get(&to).or_else(|| self.by_alias.get(&to)).and_then(|id| self.peers.get(id)) {
            return format!("{}'s real address", p.name);
        }
        let (first, last) = self.cfg.relay_ports;
        if *to.ip() == self.relay_ip && (first..=last).contains(&to.port()) {
            "nobody's relay port".into()
        } else {
            "nobody's address".into()
        }
    }

    /// Forgets the player registered from `src` with `tag`, whose game says it's going
    /// offline (it closed its Storm socket); their name, if that was one. Anyone else's
    /// tag, or another address, changes nothing.
    pub fn bye(&mut self, src: SocketAddrV4, tag: nat_proto::Tag) -> Option<String> {
        let id = *self.by_real.get(&src)?;
        if !same(&self.peers.get(&id)?.tag, &tag) {
            return None;
        }
        let p = self.take(id)?;
        if let Some(v) = p.vport {
            if self.retired.len() > 4096 {
                self.retired.retain(|_, at| at.elapsed() <= EXPIRY);
            }
            self.retired.insert(v, Instant::now());
        }
        Some(p.name)
    }

    /// The players [`Self::expire`] would forget now, with their game's last probe.
    fn expiring(&self, now: Instant) -> Vec<(String, Instant)> {
        self.peers
            .values()
            .filter(|p| now.duration_since(p.last_seen) > EXPIRY)
            .map(|p| (p.name.clone(), p.probed_at))
            .collect()
    }

    /// Forgets players not heard from in [`EXPIRY`].
    pub fn expire(&mut self, now: Instant) -> Vec<String> {
        let stale: Vec<Id> = self.peers.iter().filter(|(_, p)| now.duration_since(p.last_seen) > EXPIRY).map(|(id, _)| *id).collect();
        let gone = stale.into_iter().filter_map(|id| self.take(id).map(|p| p.name)).collect();
        let peers = &self.peers;
        self.pairs
            .retain(|(a, b), at| now.duration_since(*at) < PAIR_FRESH && peers.contains_key(a) && peers.contains_key(b));
        self.refused.retain(|_, at| now.duration_since(*at) < REFUSED_FOR);
        self.remote_pairs.retain(|(_, b), at| now.duration_since(*at) < PAIR_FRESH && peers.contains_key(b));
        self.remote_refused.retain(|_, at| now.duration_since(*at) < REFUSED_FOR);
        self.remote_asking.retain(|_, at| now.duration_since(*at) < ASKING_FOR);
        self.outbound.retain(|(id, _), (at, _)| now.duration_since(*at) < PAIR_FRESH && peers.contains_key(id));
        self.outbound_per_player.clear();
        for (id, _) in self.outbound.keys() {
            *self.outbound_per_player.entry(*id).or_insert(0) += 1;
        }
        self.asking.retain(|_, at| now.duration_since(*at) < ASKING_FOR);
        self.asks_by_ip.retain(|_, (at, _)| now.duration_since(*at) < Duration::from_secs(1));
        self.sweep_echoes(now);
        gone
    }

    /// The address `name`'s game should advertise, if it probed from `ip`
    /// (the address its matchmaking connection comes from). A game registered through the
    /// tunnel probes from loopback: its player's real address counts (the add-on's fallback
    /// tunnels only the helper's traffic, and its sign-in still comes over UDP from the real
    /// address; without this its URL went untranslated, and players were sent another
    /// player's address for it, 2026-11-15).
    pub fn advertised_for(&self, name: &str, ip: IpAddr) -> Option<SocketAddrV4> {
        let p = self.peers.get(self.by_name.get(&identity::name_key(name))?)?;
        let from = crate::tunnel::source_ip(SocketAddr::V4(p.real));
        (from == ip || IpAddr::V4(*p.real.ip()) == ip).then_some(p.advertise)
    }

    /// The address the game whose Storm socket sent an address echo from `src` should be
    /// reached on, once that address is final: a relayed one at once, a direct one when it
    /// has stood for [`SETTLE`] (until then the player may still move to the relay).
    ///
    /// The echo comes from the same socket as the hook's probes, so behind most routers from
    /// the very address the player registered from: that player's, and nobody else's. Behind
    /// one router, another player at the address is a housemate (2026-10-16: a game asking
    /// before its hook had registered was given its housemate's relay address, and their joins
    /// into each other's rooms failed).
    ///
    /// A NAT that gives every destination its own port (a VPN, a mobile network) sends the
    /// echo from another port than the probes. The one player at the address is then taken as
    /// this game only if it registered after the echo first asked (the game asks the moment
    /// its socket opens, before its hook registers), and no other port there asked for an echo
    /// around then (another game). Else nothing: the echo is answered as for an unknown player.
    /// Whether the game at `src` waits for the check of its router's forward (J1): its address
    /// echo isn't answered meanwhile, however long the echo has waited.
    pub fn reach_pending_at(&self, src: SocketAddrV4, now: Instant) -> bool {
        self.by_real.get(&src).and_then(|id| self.peers.get(id)).is_some_and(|p| reach_pending(p, now))
    }

    pub fn advertised_for_echo(&mut self, src: SocketAddrV4, now: Instant) -> Option<SocketAddrV4> {
        let first_asked = self.echo_heard(src, now);
        // Not while the router's forward is still checked (J1): the address may yet be the
        // relay's, and the game keeps the first one it's given.
        let settled = |p: &Peer| p.relayed || (now.duration_since(p.settled_since) >= SETTLE && !reach_pending(p, now));
        if let Some(id) = self.by_real.get(&src).or_else(|| self.by_alias.get(&src)) {
            let p = self.peers.get(id)?;
            return settled(p).then_some(p.advertise);
        }
        let [id] = self.by_ip.get(src.ip())?.as_slice() else { return None };
        let p = self.peers.get(id)?;
        let others = self
            .echoes
            .get(src.ip())
            .is_some_and(|e| e.iter().any(|e| e.port != src.port() && e.last_asked + ECHO_OVERLAP >= p.since));
        (first_asked? <= p.since && !others && settled(p)).then_some(p.advertise)
    }

    /// Notes an address echo from `src`: when it first asked (`None` when there's no room to
    /// keep it).
    fn echo_heard(&mut self, src: SocketAddrV4, now: Instant) -> Option<Instant> {
        if !self.echoes.contains_key(src.ip()) && self.echoes.len() >= MAX_ECHO_IPS {
            if now.duration_since(self.echoes_swept) < Duration::from_secs(1) {
                return None;
            }
            self.sweep_echoes(now);
            if self.echoes.len() >= MAX_ECHO_IPS {
                return None;
            }
        }
        let here = self.echoes.entry(*src.ip()).or_default();
        here.retain(|e| now.duration_since(e.last_asked) < ECHO_FORGET);
        if let Some(e) = here.iter_mut().find(|e| e.port == src.port()) {
            e.last_asked = now;
            return Some(e.first_asked);
        }
        if here.len() >= MAX_ECHOES_PER_IP {
            here.remove(0);
        }
        here.push(EchoSource {
            port: src.port(),
            first_asked: now,
            last_asked: now,
        });
        Some(now)
    }

    fn sweep_echoes(&mut self, now: Instant) {
        self.echoes.retain(|_, e| {
            e.retain(|e| now.duration_since(e.last_asked) < ECHO_FORGET);
            !e.is_empty()
        });
        self.echoes_swept = now;
    }

    pub fn len(&self) -> usize {
        self.peers.len()
    }

    pub fn relayed(&self) -> usize {
        self.peers.values().filter(|p| p.relayed).count()
    }
}

/// How a guest's game and their host's reach each other ([`Table::path`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Path {
    /// Each one's round trip to this server, as their game measured it.
    pub ping_ms: Option<u16>,
    pub host_ping_ms: Option<u16>,
    /// Whether their traffic goes through the relay (either one relayed is enough).
    pub relayed: bool,
    /// Their public addresses (guest, host), to place them; never sent.
    ips: Option<(Ipv4Addr, Ipv4Addr)>,
}

/// Light in fibre covers about 200 km a millisecond: a round trip takes at least this long
/// per km between two players, whatever the route.
const KM_PER_RTT_MS: f64 = 100.0;

impl Path {
    /// As event detail: `ping_ms`, `host_ping_ms`, `relayed`, and for a relayed pair
    /// `relay_ms` (their round trip through this server: one's to it, plus the other's) and
    /// `direct_ms` (the least a direct one could take, over the distance between where they
    /// are, from `km`).
    pub fn detail(&self, km: impl Fn(Ipv4Addr, Ipv4Addr) -> Option<f64>) -> serde_json::Value {
        let mut d = serde_json::json!({ "relayed": self.relayed });
        if let Some(ms) = self.ping_ms {
            d["ping_ms"] = ms.into();
        }
        if let Some(ms) = self.host_ping_ms {
            d["host_ping_ms"] = ms.into();
        }
        if self.relayed {
            if let (Some(a), Some(b)) = (self.ping_ms, self.host_ping_ms) {
                d["relay_ms"] = (u32::from(a) + u32::from(b)).into();
            }
            if let Some(km) = self.ips.and_then(|(a, b)| if a == b { Some(0.0) } else { km(a, b) }) {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let ms = (km / KM_PER_RTT_MS).round() as u32;
                d["direct_ms"] = ms.into();
            }
        }
        d
    }
}

/// How `guest` and the `host` they joined reach each other, as event detail
/// ([`Path::detail`]), when the helper runs and the guest's game registered with it.
pub fn path_detail(guest: &str, host: &str) -> Option<serde_json::Value> {
    // Both here, or else the remote path: a guest here joining a host at a relay elsewhere lost
    // the host's half (ping, distance, which relay) when the local one was taken (the gamebox,
    // 2026-11-06: gbox3 at the matchmaking server's helper joining gbox2 at another relay).
    let local = TABLE.get().and_then(|t| t.lock().ok()?.path(guest, host)).filter(|p| p.ips.is_some());
    // On the network's matchmaking server, either of them may be with a relay elsewhere.
    let (path, relays) = match local {
        Some(p) => (p, Vec::new()),
        None => remote_path(guest, host)?,
    };
    // Looked up with the table let go: relaying waits on it.
    let mut detail = path.detail(|a, b| {
        let (a, b) = (crate::metrics::place(IpAddr::V4(a))?, crate::metrics::place(IpAddr::V4(b))?);
        (a.located() && b.located()).then(|| a.km_to(&b))
    });
    if relays.iter().any(Option::is_some) {
        detail["relays"] = relays.into();
    }
    Some(detail)
}

/// A guest's and host's path when either is registered with a relay elsewhere (relays.rs): each
/// one's address, relaying and ping, from this helper or the relay's report; and which relays
/// (None for this helper).
fn remote_path(guest: &str, host: &str) -> Option<(Path, Vec<Option<String>>)> {
    let local = |name: &str| -> Option<(SocketAddrV4, bool, Option<u16>)> {
        let t = TABLE.get()?.lock().ok()?;
        let p = t.peers.get(t.by_name.get(&identity::name_key(name))?)?;
        Some((p.real, p.relayed, p.rtt_ms))
    };
    let entry = |name: &str| {
        local(name)
            .map(|(real, relayed, rtt)| (real, relayed, rtt, None))
            .or_else(|| crate::relays::remote_entry(name).map(|(relay, real, relayed, rtt)| (real, relayed, rtt, Some(relay))))
    };
    let g = entry(guest)?;
    let h = entry(host);
    Some((
        Path {
            ping_ms: g.2,
            host_ping_ms: h.as_ref().and_then(|h| h.2),
            relayed: g.1 || h.as_ref().is_some_and(|h| h.1),
            ips: h.as_ref().map(|h| (*g.0.ip(), *h.0.ip())),
        },
        vec![g.3, h.and_then(|h| h.3)],
    ))
}

static TABLE: OnceLock<Arc<Mutex<Table>>> = OnceLock::new();

/// A direct player whose router's forward is being checked (J1): the check out, not back, and
/// not given up on (the verdict comes with their next probe after [`REACH_WAIT`]; a second more
/// for it).
fn reach_pending(p: &Peer, now: Instant) -> bool {
    !p.relayed && p.reach_ok.is_none() && p.reach.is_some_and(|(_, sent)| now.saturating_duration_since(sent) <= REACH_WAIT + Duration::from_secs(2))
}

/// The server's storage, for a player's station URLs when the helper moves them ([`readdress`]).
static STORAGE: OnceLock<Arc<crate::storage::Storage>> = OnceLock::new();

/// [`readdress`] for a player another relay moved (the network's matchmaking server), with the
/// helper's logger.
pub fn readdress_quietly(name: &str, advertise: SocketAddrV4, observed: std::net::IpAddr) {
    let quiet = Logger::root(slog::Discard, slog::o!());
    readdress(LOGGER.get().unwrap_or(&quiet), name, advertise, observed);
}

/// The helper's logger, for [`readdress_quietly`].
static LOGGER: OnceLock<Logger> = OnceLock::new();

/// Gives the helper the server's storage (before [`start`]).
pub fn set_storage(storage: Arc<crate::storage::Storage>) {
    let _ = STORAGE.set(storage);
}

/// A registered player moved to another address (to the relay: their forward let nothing in,
/// J1, or their joins kept failing, J2): the station URLs their game registered at sign-in,
/// with the address it had then, are rewritten to the new one. Other players reach a host by
/// those; left as they were, the host moved to the relay couldn't be joined (the Surface,
/// 16 Nov 2026).
fn readdress(logger: &Logger, name: &str, advertise: SocketAddrV4, observed: std::net::IpAddr) {
    let Some(storage) = STORAGE.get() else { return };
    let Ok(Some(user_id)) = storage.find_user_id_by_name(name) else { return };
    let Ok(urls) = crate::storage::run(storage.list_urls(user_id)).and_then(|r| r) else {
        return;
    };
    if urls.is_empty() {
        return;
    }
    let moved = without_local_when_relayed(urls_with_public_address(urls.clone(), advertise), advertise, observed);
    if moved != urls {
        match storage.replace_urls(user_id, &moved) {
            Ok(()) => info!(logger, "NAT helper: {name}'s station URLs now say {advertise}: {urls:?} -> {moved:?}"),
            Err(e) => warn!(logger, "NAT helper: couldn't rewrite {name}'s station URLs: {e}"),
        }
    }
}

/// Reach checks go from a socket of their own, on a port the system picks (J1). Not the helper's
/// ports: the game sends to both (its second probe is the NAT type check), and Windows Firewall,
/// like most routers, lets in what comes from an address and port the game sent to, block rule
/// or not; a check from the second port got in to a game blocked by one, and one from a fresh
/// port was dropped (the Surface, 16 Nov 2026).
static REACH_SOCKET: OnceLock<UdpSocket> = OnceLock::new();

/// Sends the reach check `nonce` to `to` (a player's mapped address, J1): from another relay of
/// the network when there is one, else from this server's reach socket.
fn send_reach(logger: &Logger, to: SocketAddrV4, nonce: u32) {
    if crate::relays::reach_via_another(to, nonce) {
        return;
    }
    if let Some(socket) = REACH_SOCKET.get() {
        if let Err(e) = socket.send_to(&Message::Reach { nonce }.encode(), to) {
            debug!(logger, "NAT helper: reach check to {to} failed: {e}");
        }
    }
}

/// Sends a reach check another relay asked for (its player's mapped address), from the reach
/// socket ([`REACH_SOCKET`]), or this helper's port without one (J1).
pub fn send_reach_for_another(socket: &UdpSocket, to: SocketAddrV4, nonce: u32) {
    let _ = REACH_SOCKET.get().unwrap_or(socket).send_to(&Message::Reach { nonce }.encode(), to);
}

/// Pairs `a` and `b` for the relay ([`Table::introduce`]): the server had one's game probe
/// the other's, which it does before a join reaches it.
pub fn introduce(a: &str, b: &str) {
    if let Some(mut t) = TABLE.get().and_then(|t| t.lock().ok()) {
        t.introduce(a, b, Instant::now());
    }
    // On the network's matchmaking server, the relays the two are at are told too.
    crate::relays::introduce_remote(a, b);
}

/// The matchmaking server put `a` and `b` together, as a relay's link said ([`Table::introduced`]).
pub fn introduced(a: &str, b: &str) {
    if let Some(mut t) = TABLE.get().and_then(|t| t.lock().ok()) {
        t.introduced(a, b, Instant::now());
    }
}

/// The address relayed players are given (this server's), once the helper runs.
pub fn relay_ip() -> Option<Ipv4Addr> {
    TABLE.get().map(|t| t.lock().unwrap_or_else(std::sync::PoisonError::into_inner).relay_ip)
}

/// Whether `name`'s game is registered with this helper or a relay elsewhere, and if so whether
/// it's relayed (`Some(Some(relayed))`); `Some(None)` when it went online and hasn't registered
/// in time (`nat_missing`) since; `None` when there's nothing to tell (the helper doesn't run
/// here, or the game may still be registering).
pub fn registration(name: &str) -> Option<Option<bool>> {
    let table = TABLE.get()?;
    let key = identity::name_key(name);
    let local = {
        let t = table.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        t.by_name.get(&key).and_then(|id| t.peers.get(id)).map(|p| p.relayed)
    };
    match local.or_else(|| crate::relays::remote_entry(name).map(|(_, _, relayed, _)| relayed)) {
        Some(relayed) => Some(Some(relayed)),
        // Missed, or online for a while and still not registered (a game registers in a second
        // or two): a join failing before the 90 s warning is the relay's doing too (the gamebox,
        // 2026-11-06: told "the host's game didn't let you in" 0.5 s before the warning).
        None => (missed().contains(&key) || awaiting().get(&key).is_some_and(|at| at.elapsed() >= UNREGISTERED_AFTER)).then_some(None),
    }
}

/// Where `name`'s game is registered (this helper, or a relay elsewhere) and whether it's relayed
/// there, if it's registered anywhere.
pub fn place(name: &str) -> Option<crate::join_fallback::Place> {
    use crate::join_fallback::Place;
    local_place(name)
        .map(|(_, relayed)| Place { relay: None, relayed })
        .or_else(|| crate::relays::remote_entry(name).map(|(relay, _, relayed, _)| Place { relay: Some(relay), relayed }))
}

/// Who advertises `address` (their game's public or relay address), here or at another relay of
/// the network: their account id, if their game is signed in here (JC4).
pub fn who_advertises(address: SocketAddrV4) -> Option<u32> {
    let local = TABLE.get().and_then(|table| {
        let t = table.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        t.by_advertise.get(&address).and_then(|id| t.peers.get(id)).map(|p| p.name.clone())
    });
    let key = local.or_else(|| crate::relays::remote_advertising(address))?;
    ids().get(&key).copied()
}

/// Where `name`'s Storm socket is, as this helper or another relay of the network sees it.
pub fn real_of(name: &str) -> Option<SocketAddrV4> {
    let local = TABLE.get().and_then(|table| {
        let t = table.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        t.by_name.get(&identity::name_key(name)).and_then(|id| t.peers.get(id)).map(|p| p.real)
    });
    local.or_else(|| crate::relays::remote_entry(name).map(|(_, real, ..)| real))
}

/// How many players this helper relays now (a relay updates when it relays nobody).
pub fn relayed_now() -> u32 {
    TABLE.get().map_or(0, |t| {
        u32::try_from(t.lock().unwrap_or_else(std::sync::PoisonError::into_inner).relayed()).unwrap_or(u32::MAX)
    })
}

/// What `name`'s game advertises and whether it's relayed, if they're registered at this helper.
pub fn local_place(name: &str) -> Option<(SocketAddrV4, bool)> {
    let t = TABLE.get()?.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    t.by_name.get(&identity::name_key(name)).and_then(|id| t.peers.get(id)).map(|p| (p.advertise, p.relayed))
}

/// Every game registered with this helper, for the network's matchmaking server (link.rs's
/// reports, from a relay elsewhere).
pub fn registrations() -> Vec<crate::link::Reg> {
    let Some(t) = TABLE.get() else { return Vec::new() };
    let t = t.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    t.peers
        .values()
        .map(|p| crate::link::Reg {
            name: p.name.clone(),
            real: p.real,
            advertise: p.advertise,
            relayed: p.relayed,
            rtt_ms: p.rtt_ms,
            loss: p.loss,
        })
        .collect()
}

/// The address and port range relayed players are given (this server's), once the helper runs.
pub fn relay_range() -> Option<(Ipv4Addr, (u16, u16))> {
    TABLE.get().map(|t| {
        let t = t.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (t.relay_ip, t.cfg.relay_ports)
    })
}

/// A player's connection, as a lobby list shows it (0.5.7's RoomConnections): relayed or not,
/// the relay they're registered with (None: this server's helper) and their game's round trip
/// to the server; from this helper, else from a relay elsewhere's report. Never their address.
pub fn connection_of(name: &str) -> Option<Connection> {
    let here = TABLE.get().and_then(|t| {
        let t = t.lock().ok()?;
        let p = t.peers.get(t.by_name.get(&identity::name_key(name))?)?;
        Some(Connection {
            relayed: p.relayed,
            relay: None,
            rtt_ms: p.rtt_ms,
            loss: p.loss,
        })
    });
    here.or_else(|| {
        crate::relays::remote_connection(name).map(|(relay, relayed, rtt_ms, loss)| Connection {
            relayed,
            relay: Some(relay),
            rtt_ms,
            loss,
        })
    })
}

/// A player's connection (see [`connection_of`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub relayed: bool,
    /// The relay elsewhere they're registered with, by id; None: this server.
    pub relay: Option<String>,
    pub rtt_ms: Option<u16>,
    /// The share of their game's pings to the server lost lately, in tenths of a percent.
    pub loss: Option<u16>,
}

/// `name`'s round trip to this server, as their game last measured it.
pub fn ping_of(name: &str) -> Option<u16> {
    let t = TABLE.get()?.lock().ok()?;
    t.peers.get(t.by_name.get(&identity::name_key(name))?)?.rtt_ms
}

/// The address `name` should advertise, when the NAT helper runs and that
/// player probed it from `ip`.
pub fn advertised_for(name: &str, ip: IpAddr) -> Option<SocketAddrV4> {
    TABLE.get()?.lock().ok()?.advertised_for(name, ip)
}

/// The address the NAT helper checked for the game whose address echo came from `src` (its
/// public one, or the relay's), when it runs and knows that game ([`Table::advertised_for_echo`]).
/// Whether the game at `src` waits for the check of its router's forward (J1).
pub fn reach_pending_at(src: SocketAddr) -> bool {
    let Some(src) = v4(src) else { return false };
    TABLE.get().and_then(|t| t.lock().ok()).is_some_and(|t| t.reach_pending_at(src, Instant::now()))
}

pub fn advertised_for_echo(src: SocketAddr) -> Option<SocketAddrV4> {
    let src = v4(src)?;
    TABLE.get()?.lock().ok()?.advertised_for_echo(src, Instant::now())
}

/// Station URLs with `advertise` in place of the address the game registered
/// for itself.
///
/// The game registers `prudp:/address=A;port=13000;RVCID=..;hdrType=0;type=2`
/// (plus, when it knows one, a second address without `type`). Other players
/// read the URL with `type` bit 2 as the address to reach it on, and the
/// other as its local one. A becomes `advertise` when they differ: when A is
/// private (it is then kept as the local URL, without `type`, so players on
/// the same network still use it), and when A is public too. The game may
/// have taken a public address from the server's view of its connection;
/// behind a NAT that gives every destination its own port (a VPN, a mobile
/// network) nobody else reaches it there, and `advertise` is the address this
/// helper checked: the player's own, or the relay's.
pub fn urls_with_public_address(urls: Vec<String>, advertise: SocketAddrV4) -> Vec<String> {
    let mut local = None;
    let has_local = urls.iter().any(|u| !u.split(';').any(|p| p.starts_with("type=")));
    let mut out: Vec<String> = urls
        .into_iter()
        .map(|url| {
            let parts: Vec<&str> = url.split(';').collect();
            let typ = parts.iter().find_map(|p| p.strip_prefix("type=")).and_then(|t| t.parse::<u32>().ok());
            let has_hdr = parts.iter().any(|p| p.starts_with("hdrType="));
            let addr = parts.iter().find_map(|p| p.split_once("address=").map(|(_, a)| a)).and_then(|a| a.parse::<Ipv4Addr>().ok());
            let (Some(typ), true, Some(addr)) = (typ, has_hdr, addr) else {
                return url;
            };
            let port = parts.iter().find_map(|p| p.strip_prefix("port=")).and_then(|p| p.parse::<u16>().ok());
            if typ & 2 == 0 || local.is_some() || (addr == *advertise.ip() && port == Some(advertise.port())) {
                return url;
            }
            let private = nat_proto::is_private(addr);
            local = Some(if private {
                parts.iter().filter(|p| !p.starts_with("type=")).copied().collect::<Vec<_>>().join(";")
            } else {
                String::new()
            });
            parts
                .iter()
                .map(|p| {
                    if let Some((scheme, _)) = p.split_once("address=") {
                        format!("{scheme}address={}", advertise.ip())
                    } else if p.starts_with("port=") {
                        format!("port={}", advertise.port())
                    } else {
                        (*p).to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(";")
        })
        .collect();
    if let (Some(local), false) = (local.filter(|l| !l.is_empty()), has_local) {
        out.push(local);
    }
    out
}

/// A relayed player's URLs without their local one (no `type`): when `advertise` (the address
/// the helper checked) is a relay's, not the address the player connects from (`observed`).
/// Every player at a relay advertises the relay's IP, and the game takes another player with
/// its own public IP for one behind the same router and uses their local address: two strangers
/// at one relay then sent each other's games to private addresses at home, and the join failed
/// with "the host is using a different game version" (the gamebox, 2026-11-05; the relay logged
/// "nobody's address"). With the relay's address alone they reach each other through it (two
/// players of one house too). A player reached directly keeps theirs, for LAN play.
pub fn without_local_when_relayed(urls: Vec<String>, advertise: SocketAddrV4, observed: std::net::IpAddr) -> Vec<String> {
    if std::net::IpAddr::V4(*advertise.ip()) == observed {
        return urls;
    }
    urls.into_iter().filter(|u| u.split(';').any(|p| p.starts_with("type="))).collect()
}

fn v4(addr: SocketAddr) -> Option<SocketAddrV4> {
    match addr {
        SocketAddr::V4(a) => Some(a),
        SocketAddr::V6(a) => a.ip().to_ipv4_mapped().map(|ip| SocketAddrV4::new(ip, a.port())),
    }
}

/// How much a relay socket may queue: game traffic comes in bursts (every
/// player sends at once, 30 times a second), and a burst that doesn't fit is
/// lost before the relay sees it.
const SOCKET_BUFFER: usize = 4 * 1024 * 1024;

/// A UDP socket with large buffers. Linux caps them at `net.core.rmem_max`
/// and `wmem_max` (about 208 KB by default; the installer raises them), so
/// what it got is logged.
fn bind_with_buffers(logger: &Logger, addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let socket = socket2::Socket::new(socket2::Domain::for_address(addr), socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    let _ = socket.set_recv_buffer_size(SOCKET_BUFFER);
    let _ = socket.set_send_buffer_size(SOCKET_BUFFER);
    socket.bind(&addr.into())?;
    let (recv, send) = (socket.recv_buffer_size().unwrap_or(0), socket.send_buffer_size().unwrap_or(0));
    if recv < SOCKET_BUFFER {
        warn!(
            logger,
            "NAT relay: the receive buffer is {} KB, not {} KB, so bursts of relayed traffic may be lost. Raise it with: sysctl -w net.core.rmem_max={SOCKET_BUFFER} net.core.wmem_max={SOCKET_BUFFER}",
            recv / 1024,
            SOCKET_BUFFER / 1024
        );
    } else {
        info!(logger, "NAT relay: buffers {} KB in, {} KB out", recv / 1024, send / 1024);
    }
    Ok(socket.into())
}

/// Starts the helper's threads: the main port (probes and relay) and the
/// port after it (probes only, to spot NATs that change ports per
/// destination).
pub fn start(logger: &Logger, cfg: NatConfig, relay_ip: Ipv4Addr, may_relay: MayRelay) -> std::io::Result<Vec<std::thread::JoinHandle<()>>> {
    let _ = LOGGER.set(logger.clone());
    let ticket = crate::keys::load_or_create(std::path::Path::new(KEY_FILE)).map_err(|e| std::io::Error::other(e.to_string()))?;
    let _ = KEYS.set(Keys {
        ticket: ticket.0,
        cookie: rand::random(),
    });
    let socket = bind_with_buffers(logger, cfg.listen)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let table = Arc::clone(TABLE.get_or_init(|| Arc::new(Mutex::new(Table::new(cfg, relay_ip)))));
    info!(
        logger,
        "NAT helper on UDP {} (relay {:?}, relay addresses {}:{}-{}{})",
        cfg.listen,
        cfg.relay,
        relay_ip,
        cfg.relay_ports.0,
        cfg.relay_ports.1,
        if cfg.relay_pairs { "" } else { ", between any players" }
    );
    let mut threads = Vec::new();

    match UdpSocket::bind(std::net::SocketAddr::new(cfg.listen.ip(), 0)) {
        Ok(reach) => {
            let _ = REACH_SOCKET.set(reach);
        }
        Err(e) => warn!(logger, "NAT helper: no socket for reach checks ({e}); forwarded ports aren't checked"),
    }
    let mut second = cfg.listen;
    second.set_port(cfg.listen.port().wrapping_add(1));
    match UdpSocket::bind(second) {
        Ok(detect) => {
            let logger = logger.clone();
            threads.push(std::thread::Builder::new().name("nat-detect".into()).spawn(move || detect_loop(&logger, &detect))?);
        }
        Err(e) => warn!(
            logger,
            "NAT helper: can't listen on UDP {second} ({e}); symmetric NATs won't be spotted, so those players aren't relayed automatically"
        ),
    }

    // New pairs are looked up beside the relay, so a slow (or flooded) database never holds
    // up the packets of pairs already known.
    let (asks, asked) = std::sync::mpsc::sync_channel(ASKS_QUEUED);
    let may_relay = Arc::new(may_relay);
    {
        let (logger, socket, table, may_relay) = (logger.clone(), socket.try_clone()?, Arc::clone(&table), Arc::clone(&may_relay));
        threads.push(
            std::thread::Builder::new()
                .name("nat-pairs".into())
                .spawn(move || pair_worker(&logger, &socket, &table, &may_relay, &asked))?,
        );
    }
    // Pairs with another relay's player (G1 item 8), asked about the same way.
    let (remote_asks, remote_asked) = std::sync::mpsc::sync_channel(ASKS_QUEUED);
    {
        let (socket, table) = (socket.try_clone()?, Arc::clone(&table));
        threads.push(
            std::thread::Builder::new()
                .name("nat-remote-pairs".into())
                .spawn(move || remote_pair_worker(&socket, &table, &may_relay, &remote_asked))?,
        );
    }
    let logger = logger.clone();
    threads.push(
        std::thread::Builder::new()
            .name("nat".into())
            .spawn(move || main_loop(&logger, &socket, &table, &asks, &remote_asks))?,
    );
    Ok(threads)
}

/// A packet another relay forwarded, waiting on the question whether its sender and our player
/// may reach each other.
struct RemoteAsk {
    from_name: String,
    target_id: Id,
    target_name: String,
    from: SocketAddrV4,
    to: SocketAddrV4,
    payload: Vec<u8>,
}

/// Asks (as [`pair_worker`] does) about another relay's player reaching ours, and delivers the
/// packet that brought it when allowed.
fn remote_pair_worker(socket: &UdpSocket, table: &Mutex<Table>, may_relay: &MayRelay, asked: &std::sync::mpsc::Receiver<RemoteAsk>) {
    let mut out = Vec::with_capacity(2048);
    while let Ok(ask) = asked.recv() {
        // The way the packet goes: sender to receiver.
        let may = may_relay(&ask.from_name, &ask.target_name).is_ok();
        let now = Instant::now();
        let delivery = table.lock().map_or(Delivery::Drop, |mut t| {
            t.remote_decided(&ask.from_name, ask.target_id, may, now);
            if may {
                t.deliver(&ask.from_name, ask.from, ask.to, now)
            } else {
                Delivery::Drop
            }
        });
        if let Delivery::Send(target, tag) = delivery {
            nat_proto::encode_data_from(&mut out, tag, ask.from, &ask.payload);
            if let Ok(n) = socket.send_to(&out, target) {
                crate::metrics::relayed(n);
            }
        }
    }
}

fn detect_loop(logger: &Logger, socket: &UdpSocket) {
    let mut buf = [0u8; 256];
    loop {
        let (len, src) = match socket.recv_from(&mut buf) {
            Ok(r) => r,
            // An ICMP error for an earlier send, or the read timeout: nothing wrong here.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                continue
            }
            // Anything else may come again at once: not round and round at full speed.
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let (Some(src), Some(Message::Probe { nonce, .. })) = (v4(src), Message::decode(&buf[..len])) else {
            continue;
        };
        if let Err(e) = socket.send_to(&address_only(nonce, src, [0; 16]).encode(), src) {
            debug!(logger, "NAT detect reply to {src} failed: {e}");
        }
    }
}

/// A reply that only tells the sender its address (and a cookie to come back
/// with), registering nothing: no bigger than the probe, so it amplifies
/// nothing.
fn address_only(nonce: u32, src: SocketAddrV4, cookie: nat_proto::Cookie) -> Message {
    Message::ProbeReply {
        nonce,
        observed: src,
        advertise: src,
        flags: 0,
        relay_ip: Ipv4Addr::UNSPECIFIED,
        relay_ports: (0, 0),
        cookie,
        tag: [0; 8],
    }
}

/// A game that went online (opened or joined a room) should probe the helper within this (it
/// does in a second or two): one that hasn't can't be reached by anyone, relayed or direct.
/// Not from signing in: a game in the menus has no Storm socket, so nothing to register.
const PROBE_WITHIN: Duration = Duration::from_secs(90);
/// Online this long and not registered, a game counts as unregistered for its failed joins'
/// reason ([`registration`]), before the warning ([`PROBE_WITHIN`]).
const UNREGISTERED_AFTER: Duration = Duration::from_secs(15);

/// Games online and not yet probed since: when they went online, by name.
fn awaiting() -> std::sync::MutexGuard<'static, HashMap<String, Instant>> {
    static AWAITING: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    AWAITING.get_or_init(Mutex::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Games that went online and didn't register with the helper in time (`nat_missing`), by name,
/// until they register or sign out: those the relay can't carry ([`registration`]).
/// Players the matchmaking server moved to the relay for the rest of their session (their
/// joins kept failing as a direct player, J2), by name, with the reason: from their next probe.
fn forced() -> std::sync::MutexGuard<'static, std::collections::HashMap<String, &'static str>> {
    static FORCED: OnceLock<Mutex<std::collections::HashMap<String, &'static str>>> = OnceLock::new();
    FORCED.get_or_init(Mutex::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Relays `name` from their next probe until they sign out (J2: `failed_joins`). A relayed player
/// stays relayed; a direct one's next probe gets the relay, as asking for it does.
pub fn force_relay(name: &str, why: &'static str) {
    let mut all = forced();
    if all.len() < 100_000 {
        all.insert(identity::name_key(name), why);
    }
}

/// Why `name` is relayed or direct here (J5), if they're registered with this helper.
pub fn why_of(name: &str) -> Option<&'static str> {
    let t = TABLE.get()?.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    t.by_name.get(&identity::name_key(name)).and_then(|id| t.peers.get(id)).map(|p| p.why)
}

fn missed() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    static MISSED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    MISSED.get_or_init(Mutex::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Games signed in to the server now, by name, with when they signed in: a registration
/// that lapses while its game is still signed in leaves it unreachable.
fn signed_in() -> std::sync::MutexGuard<'static, HashMap<String, Instant>> {
    static SIGNED_IN: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    SIGNED_IN.get_or_init(Mutex::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The account ids of the games in [`signed_in`], by name: what the server last heard from
/// them is kept by id ([`player_quiet`]).
fn ids() -> std::sync::MutexGuard<'static, HashMap<String, u32>> {
    static IDS: OnceLock<Mutex<HashMap<String, u32>>> = OnceLock::new();
    IDS.get_or_init(Mutex::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `name`'s game (account `user_id`) signed in.
pub fn game_signed_in(name: &str, user_id: u32) {
    if TABLE.get().is_some() {
        signed_in().insert(identity::name_key(name), Instant::now());
        ids().insert(identity::name_key(name), user_id);
    }
}

/// Games whose NAT traversal is off (they said so signing in), by name: they never register,
/// so they aren't waited on (a false 'can't reach the relay' and nat_missing, the gamebox
/// 2026-11-06).
fn nat_off() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    static NAT_OFF: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    NAT_OFF.get_or_init(Mutex::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `name`'s game signed in to the API with its NAT traversal off, or not.
pub fn game_nat_off(name: &str, off: bool) {
    let key = identity::name_key(name);
    let mut all = nat_off();
    if off {
        if all.len() < 100_000 {
            all.insert(key);
        }
    } else {
        all.remove(&key);
    }
}

/// `name`'s game went online (opened or joined a room): it should be registered with the
/// helper soon (see [`PROBE_WITHIN`]), unless its NAT traversal is off.
pub fn game_went_online(name: &str) {
    let key = identity::name_key(name);
    if TABLE.get().is_some() && signed_in().contains_key(&key) && !nat_off().contains(&key) {
        awaiting().entry(key).or_insert_with(Instant::now);
    }
}

/// `name`'s game signed out (or its connection timed out): nothing to wait for.
pub fn game_signed_out(name: &str) {
    awaiting().remove(&identity::name_key(name));
    forced().remove(&identity::name_key(name));
    missed().remove(&identity::name_key(name));
    signed_in().remove(&identity::name_key(name));
    ids().remove(&identity::name_key(name));
}

/// Whether nothing came from either of a player's connections to the server (`heard`: their
/// game's last packet, their launcher's last API call) after `since`.
fn went_quiet(heard: [Option<Instant>; 2], since: Instant) -> bool {
    heard.iter().all(|at| at.is_none_or(|at| at <= since))
}

/// Whether signed-in `name`'s game and launcher both said nothing to the server after `since`:
/// their own connection stalled, not just the relayed traffic. False when the server can't
/// tell (their game isn't signed in here).
fn player_quiet(name: &str, since: Instant) -> bool {
    let Some(id) = ids().get(&identity::name_key(name)).copied() else { return false };
    went_quiet([quazal::last_heard(id), crate::clients::last_api_call(id)], since)
}

/// Of the players whose registration just lapsed (with their last probe), those whose game
/// is still signed in, with how long since it last probed. Their game stopped probing (the
/// hook every 20 s) though it still talks to the server: nobody can reach it, relayed or
/// direct, until it registers again (a restart of the game did, on NA1 on 2026-10-04).
///
/// Not when the game signed in again since its last probe: that's the game before a restart,
/// whose registration lapsing says nothing about the new one.
fn lapsed_while_signed_in(gone: &[(String, Instant)], now: Instant) -> Vec<(String, u64)> {
    let signed_in = signed_in();
    gone.iter()
        .filter(|(name, probed)| signed_in.get(&identity::name_key(name)).is_some_and(|since| since <= probed))
        .map(|(name, probed)| (name.clone(), now.duration_since(*probed).as_secs()))
        .collect()
}

/// Games that signed in [`PROBE_WITHIN`] ago or more and haven't probed since (each said
/// once), with how long ago they signed in; those that probed are let go.
fn unregistered(table: &Table, now: Instant) -> Vec<(String, u64)> {
    let mut late = Vec::new();
    awaiting().retain(|name, at| {
        // Registered with this helper, or (on the network's matchmaking server) a relay elsewhere.
        if table.probed_since(name, *at) || crate::relays::remote_entry(name).is_some() {
            return false;
        }
        let waited = now.duration_since(*at);
        if waited >= PROBE_WITHIN {
            late.push((name.clone(), waited.as_secs()));
            return false;
        }
        true
    });
    late
}

/// Dropped relayed packets whose senders are told, at most this many a report (the busiest).
const DROPS_TOLD: usize = 3;

/// A player's relayed traffic in one direction counts as having fallen when it was at least
/// this many packets a second (a match is 30 or more) and is now under a quarter of that.
const DROP_FROM_PPS: f64 = 20.0;
const DROP_TO_SHARE: f64 = 0.25;

/// Watches each player's relayed traffic from one look to the next (every ten seconds), for
/// a match whose traffic stops while the players are still connected: the relay can't tell
/// why, but the admin UI can show which side went quiet. A fall counts once it has lasted two
/// looks: co-op's traffic dips for a few seconds as it plays (eu1, 0.4.4's first 40 h: 169 of
/// 268 drops in co-op, and most of those players carried on).
#[derive(Default)]
struct RelayWatch {
    last: HashMap<String, (f64, f64)>,
    /// Falls seen at the last look, waiting for the next: the rate before them, each way.
    falling: HashMap<(String, &'static str), f64>,
}

impl RelayWatch {
    /// Takes the packets each player sent and received over `secs`; returns who fell, which
    /// way (`sending`: from them, `receiving`: to them), and from what to what (a second).
    fn tick(&mut self, flows: &[(String, u64, u64)], secs: f64) -> Vec<(String, &'static str, f64, f64)> {
        let mut fell = Vec::new();
        let mut now = HashMap::with_capacity(flows.len());
        let mut falling = HashMap::new();
        #[allow(clippy::cast_precision_loss)]
        for (name, sent, received) in flows {
            let rates = (*sent as f64 / secs.max(1.0), *received as f64 / secs.max(1.0));
            if let Some(&(sent_before, received_before)) = self.last.get(name) {
                for (direction, before, after) in [("sending", sent_before, rates.0), ("receiving", received_before, rates.1)] {
                    let key = (name.clone(), direction);
                    if let Some(from) = self.falling.get(&key) {
                        // Still low a look later: it fell. Back up: a dip.
                        if after < from * DROP_TO_SHARE {
                            fell.push((name.clone(), direction, *from, after));
                        }
                    } else if before >= DROP_FROM_PPS && after < before * DROP_TO_SHARE {
                        falling.insert(key, before);
                    }
                }
            }
            now.insert(name.clone(), rates);
        }
        self.last = now;
        self.falling = falling;
        fell
    }
}

/// A packet between players the relay hasn't seen together, waiting on the server's word.
struct Ask {
    sender: Id,
    receiver: Id,
    sender_name: String,
    receiver_name: String,
    src: SocketAddrV4,
    tag: nat_proto::Tag,
    to: SocketAddrV4,
    payload: Vec<u8>,
}

/// Asks the server about new pairs ([`MayRelay`]), one at a time, and sends on the packet
/// that brought each one it allows.
fn pair_worker(logger: &Logger, socket: &UdpSocket, table: &Mutex<Table>, may_relay: &MayRelay, asked: &std::sync::mpsc::Receiver<Ask>) {
    let mut out = Vec::with_capacity(2048);
    // Refused pairs logged lately, by [`pair`].
    let mut told: HashMap<(Id, Id), Instant> = HashMap::new();
    while let Ok(ask) = asked.recv() {
        let verdict = may_relay(&ask.sender_name, &ask.receiver_name);
        let now = Instant::now();
        match &verdict {
            Ok(()) => debug!(logger, "NAT relay: {} may reach {}", ask.sender_name, ask.receiver_name),
            Err(rule) => {
                if told.len() >= 1024 {
                    told.retain(|_, at| now.duration_since(*at) < REFUSAL_TOLD_EVERY);
                }
                let key = pair(ask.sender, ask.receiver);
                if told.get(&key).is_none_or(|at| now.duration_since(*at) >= REFUSAL_TOLD_EVERY) {
                    told.insert(key, now);
                    info!(
                        logger,
                        "NAT relay: {}'s game sent to {}'s, refused: {rule}; not relayed (said once a minute per pair)", ask.sender_name, ask.receiver_name
                    );
                }
            }
        }
        let may = verdict.is_ok();
        let route = table.lock().ok().and_then(|mut t| {
            t.decided(ask.sender, ask.receiver, may, now);
            if may {
                t.route_tagged(ask.src, ask.tag, ask.to, ask.payload.len(), now)
            } else {
                None
            }
        });
        if let Some((target, from, target_tag)) = route {
            nat_proto::encode_data_from(&mut out, target_tag, from, &ask.payload);
            match socket.send_to(&out, target) {
                Ok(n) => crate::metrics::relayed(n),
                Err(e) => debug!(logger, "NAT relay to {target} failed: {e}"),
            }
        }
    }
}

fn main_loop(logger: &Logger, socket: &UdpSocket, table: &Mutex<Table>, asks: &std::sync::mpsc::SyncSender<Ask>, remote_asks: &std::sync::mpsc::SyncSender<RemoteAsk>) {
    let mut buf = vec![0u8; 2048];
    let mut out = Vec::with_capacity(2048);
    let mut last_expiry = Instant::now();
    let mut watch = RelayWatch::default();
    // Relayed packets since the last report: forwarded, and dropped.
    let (mut forwarded, mut dropped, mut failed) = (0u64, 0u64, 0u64);
    // Where the dropped ones came from and went to (a few hundred at most a report).
    let mut drops: HashMap<(SocketAddrV4, SocketAddrV4), u64> = HashMap::new();
    loop {
        let now = Instant::now();
        if now.duration_since(last_expiry) > Duration::from_secs(10) {
            let secs = now.duration_since(last_expiry).as_secs_f64();
            let since = last_expiry;
            last_expiry = now;
            let (gone, players, relayed, flows, late, dropped_from, lapsed, cadences) = table
                .lock()
                .map(|mut t| {
                    // Who sent the packets the relay dropped, and whose port they were for: a
                    // game sending from a port it never registered shows here.
                    let mut busiest: Vec<_> = drops.drain().collect();
                    busiest.sort_by(|a, b| b.1.cmp(&a.1));
                    let told: Vec<String> = if dropped >= 3 {
                        busiest
                            .iter()
                            .take(DROPS_TOLD)
                            .map(|((src, to), n)| format!("{n} from {src} ({}) to {to} ({})", t.who_sent(*src), t.who_has(*to)))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let lapsed = lapsed_while_signed_in(&t.expiring(now), now);
                    (t.expire(now), t.len(), t.relayed(), t.flows(), unregistered(&t, now), told, lapsed, t.cadences())
                })
                .unwrap_or_default();
            if !dropped_from.is_empty() {
                info!(logger, "NAT relay: dropped {}", dropped_from.join("; "));
            }
            for (name, secs) in late {
                warn!(
                    logger,
                    "NAT helper: {name}'s game went online {secs} s ago (opened or joined a room) and hasn't registered with the helper: nobody can reach it until it does"
                );
                // Told once a sign-in, in the game's overlay: players who play through the relay
                // can't reach this game, nor it them, and its joins to them fail.
                if missed().insert(identity::name_key(&name)) {
                    if let Some(&user) = ids().get(&identity::name_key(&name)) {
                        let (title, text) = server_api::notices::unregistered_notice();
                        crate::reports::tell(user, title, text, None);
                    }
                }
                crate::session_events::note(crate::session_events::Who::Name(name), "nat_missing", serde_json::json!({ "after_secs": secs }));
            }
            for (name, direction, before, after) in watch.tick(&flows, secs) {
                // Their game and launcher silent too: their own connection stalled.
                let quiet = player_quiet(&name, since);
                // Their game said it was closing: the quit, not a drop (no event).
                let closed = crate::session_events::closed_lately(&crate::session_events::Who::Name(name.clone()));
                info!(
                    logger,
                    "NAT relay: {name}'s traffic {direction} fell from {before:.0} to {after:.0} packets/s{}",
                    if closed {
                        " (their game had said it was closing)"
                    } else if quiet {
                        " (and their game and launcher went quiet too)"
                    } else {
                        ""
                    }
                );
                if closed {
                    continue;
                }
                crate::session_events::note(
                    crate::session_events::Who::Name(name),
                    "relay_drop",
                    serde_json::json!({ "direction": direction, "before": before.round(), "after": after.round(), "player_quiet": quiet }),
                );
            }
            // Silences in what a player sends through the relay, each with what came after it:
            // a burst after a gap is how a lag switch looks (F6). Bursts only: plain gaps are
            // a bad connection.
            for (name, gaps, bursts, longest_ms) in cadences.into_iter().filter(|c| c.2 > 0) {
                info!(logger, "NAT relay: {name} went silent {gaps} times (longest {longest_ms} ms), {bursts} with a burst after");
                crate::session_events::note(
                    crate::session_events::Who::Name(name),
                    "relay_gaps",
                    serde_json::json!({ "gaps": gaps, "bursts": bursts, "longest_ms": longest_ms }),
                );
            }
            for name in gone.iter().filter(|n| !lapsed.iter().any(|(l, _)| l == *n)) {
                info!(logger, "NAT helper: {name} is gone");
            }
            for (name, secs) in lapsed {
                warn!(
                    logger,
                    "NAT helper: {name}'s registration lapsed (last probe {secs} s ago) while the game is still signed in: nobody can reach it until it registers again"
                );
                crate::session_events::note(crate::session_events::Who::Name(name), "nat_lost", serde_json::json!({ "probe_secs": secs }));
            }
            if forwarded + dropped + failed > 0 {
                info!(
                    logger,
                    "NAT relay: {:.0} packets/s forwarded, {dropped} dropped (unknown player, over the rate, or players the server didn't put together), {failed} failed to send; {players} players, {relayed} relayed",
                    forwarded as f64 / secs
                );
            }
            (forwarded, dropped, failed) = (0, 0, 0);
        }
        let (len, src) = match socket.recv_from(&mut buf) {
            Ok(r) => r,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            // Windows reports an ICMP "port unreachable" for an earlier
            // send as an error on the next receive.
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
            Err(e) => {
                warn!(logger, "NAT helper: receive failed: {e}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let Some(src) = v4(src) else { continue };
        let data = &buf[..len];
        // When it came, not when the wait for it began (up to the read timeout before).
        let now = Instant::now();

        // A tunnel over UDP (0.5.8): its open, or a tunnel's datagram.
        if crate::tunnel::carried(socket, src, data) {
            continue;
        }

        if let Some((tag, to, offset)) = nat_proto::data_to(data) {
            let (route, new_pairs) = table.lock().map(|mut t| (t.route_tagged(src, tag, to, len - offset, now), t.asks())).unwrap_or_default();
            // Players the relay hasn't seen together: the server is asked beside the relay
            // ([`pair_worker`]), which sends this packet on if it allows them.
            for (sender, receiver, sender_name, receiver_name) in new_pairs {
                let _ = asks.try_send(Ask {
                    sender,
                    receiver,
                    sender_name,
                    receiver_name,
                    src,
                    tag,
                    to,
                    payload: data[offset..].to_vec(),
                });
            }
            // For an address on another relay (a player relayed there, or reached through it):
            // forwarded there (G1 item 8), charged to the sender as relayed data is.
            if route.is_none() {
                if let Some(link) = crate::relays::forward_link(to) {
                    if let Some((name, from)) = table.lock().ok().and_then(|mut t| t.forwarder(src, tag, to, len - offset, now)) {
                        if crate::relays::send_forward(socket, &link, &name, from, to, &data[offset..]) {
                            forwarded += 1;
                        } else {
                            failed += 1;
                        }
                        continue;
                    }
                }
            }
            if let Some((target, from, target_tag)) = route {
                nat_proto::encode_data_from(&mut out, target_tag, from, &data[offset..]);
                match socket.send_to(&out, target) {
                    Ok(n) => {
                        forwarded += 1;
                        crate::metrics::relayed(n);
                    }
                    Err(e) => {
                        failed += 1;
                        debug!(logger, "NAT relay to {target} failed: {e}");
                    }
                }
            } else {
                dropped += 1;
                if drops.len() < 256 {
                    *drops.entry((src, to)).or_default() += 1;
                }
            }
            continue;
        }

        // Another member's helper (relays.rs: a relay's report or question, the matchmaking
        // server's answer).
        if crate::link::is_link(data) {
            // Another relay's player's packet for one of ours (G1 item 8).
            if let Some(f) = crate::relays::on_link(data, src, socket) {
                match table.lock().map_or(Delivery::Drop, |mut t| t.deliver(&f.from_name, f.from, f.to, now)) {
                    Delivery::Send(target, tag) => {
                        nat_proto::encode_data_from(&mut out, tag, f.from, &f.payload);
                        match socket.send_to(&out, target) {
                            Ok(n) => {
                                forwarded += 1;
                                crate::metrics::relayed(n);
                            }
                            Err(_) => failed += 1,
                        }
                    }
                    Delivery::Ask(target_id, target_name) => {
                        let _ = remote_asks.try_send(RemoteAsk {
                            from_name: f.from_name,
                            target_id,
                            target_name,
                            from: f.from,
                            to: f.to,
                            payload: f.payload,
                        });
                    }
                    Delivery::Drop => dropped += 1,
                }
            }
            continue;
        }

        // A game with a relay pass from the network's matchmaking server (relay_pass.rs): this
        // helper's own ticket for its name, which its probes then carry.
        if let Some(Message::TicketPresent { nonce, name, day, signature }) = Message::decode(data) {
            if let Some(keys) = KEYS.get() {
                // A pass for a session key: the pass naming it (checked first, under the pass
                // checks' own limits, so a forged source never gets further), then the present
                // signed with it.
                let session = nat_proto::key_of(data);
                let key = session.as_ref().map(|(k, _)| k);
                let allowed = key.is_some() || !keyed_only();
                let signed = |session: &Option<(nat_proto::SessionKey, nat_proto::SessionSignature)>| match session {
                    Some((k, sig)) => identity::verify_bytes(k, &nat_proto::present_message(nonce, &name, day), sig),
                    None => true,
                };
                // An address a player registered from proved it receives here (its probes took a
                // cookie); a forged source is any other.
                let proven = table.lock().is_ok_and(|t| t.registered_from(*src.ip()));
                if allowed && crate::relay_pass::valid(&name, day, &signature, IpAddr::V4(*src.ip()), key, proven) && signed(&session) {
                    let grant = Message::TicketGrant {
                        nonce,
                        ticket: ticket_on(keys, &name, today(), key),
                    };
                    let _ = socket.send_to(&grant.encode(), src);
                } else {
                    debug!(logger, "NAT helper: a relay pass from {src} for {name:?} didn't hold");
                }
            }
            continue;
        }

        if let Some(Message::Bye { tag }) = Message::decode(data) {
            // The game went offline (or quit): nobody can join it now, and that's no fault.
            if let Some(name) = table.lock().ok().and_then(|mut t| t.bye(src, tag)) {
                info!(logger, "NAT helper: {name}'s game went offline");
            }
            continue;
        }

        if let Some(Message::Probe {
            flags,
            nonce,
            mapping,
            name,
            ticket,
            cookie,
            rtt_ms,
            reach,
            loss,
        }) = Message::decode(data)
        {
            if flags & probe_flags::SECOND_PORT != 0 {
                continue;
            }
            let Some(keys) = KEYS.get() else { continue };
            // The game's session key (0.5.0 on): its ticket names it. Without one, a ticket
            // works as before until the server takes only clients that send one.
            let session = nat_proto::key_of(data);
            let key = session.as_ref().map(|(k, _)| k);
            // No ticket for this name: it only learns its address (the launcher's test).
            if name.is_empty() || (key.is_none() && keyed_only()) || !ticket_valid(keys, &name, &ticket, today(), key) {
                let _ = socket.send_to(&address_only(nonce, src, [0; 16]).encode(), src);
                continue;
            }
            // Not yet proved it receives at this address: a cookie to come back with.
            let bucket = minute();
            let proved = [bucket, bucket.saturating_sub(1)].iter().any(|b| same(&cookie_for(keys, src, &name, *b), &cookie));
            if !proved {
                let _ = socket.send_to(&address_only(nonce, src, cookie_for(keys, src, &name, bucket)).encode(), src);
                continue;
            }
            // And holds the key: the probe that echoes the cookie signs it (a ticket copied off
            // the wire, with its key's public half, isn't enough).
            if let Some((k, sig)) = &session {
                if !may_check_signature(IpAddr::V4(*src.ip()), now) || !identity::verify_bytes(k, &nat_proto::probe_message(nonce, &cookie, &name), sig) {
                    debug!(logger, "NAT helper: a probe from {src} for {name:?} wasn't signed with its session key");
                    continue;
                }
            }
            let (reply, count, relayed, new, why, checks, moved_now) = {
                let Ok(mut t) = table.lock() else { continue };
                if !t.admits(src, &name) {
                    debug!(logger, "NAT helper: table full (or too many from {}); {name} not registered", src.ip());
                    continue;
                }
                let new = t.advertised_for(&name, IpAddr::V4(*src.ip())).is_none();
                let was_relayed = t.by_name.get(&identity::name_key(&name)).and_then(|id| t.peers.get(id)).map(|p| p.relayed);
                t.note_reach(&name, reach, now);
                let Some(mut reply) = t.register(src, flags, nonce, mapping, &name, now) else {
                    // Not direct instead: their address would go to everyone they play with.
                    if crate::clients::worth_saying(&format!("nat-full/{}", src.ip())) {
                        warn!(
                            logger,
                            "NAT helper: no relay port for {name} at {src} (all taken, or its address holds its share); not registered (said once an hour)"
                        );
                    }
                    continue;
                };
                t.note_rtt(&name, rtt_ms, loss);
                if let Message::ProbeReply { cookie: c, .. } = &mut reply {
                    *c = cookie_for(keys, src, &name, bucket);
                }
                // A direct player moved to the relay (J2) is said again, with why.
                let moved = matches!(&reply, Message::ProbeReply { flags: rf, .. } if was_relayed.is_some_and(|w| w != (rf & reply_flags::RELAYED != 0)));
                let why = t.by_name.get(&identity::name_key(&name)).and_then(|id| t.peers.get(id)).map_or("", |p| p.why);
                let checks = t.take_reach_out();
                (reply, t.len(), t.relayed(), new || moved, why, checks, moved)
            };
            for (to, check) in checks {
                send_reach(logger, to, check);
            }
            if let Message::ProbeReply { flags: rf, .. } = &reply {
                if rf & reply_flags::PORT_TAKEN != 0 {
                    if crate::clients::worth_saying(&format!("port-taken/{src}")) {
                        info!(
                            logger,
                            "NAT helper: {name} at {src} says its router forwards that port to it, but another player is live there: told to forward another (said once an hour)"
                        );
                    }
                    let _ = socket.send_to(&reply.encode(), src);
                    continue;
                }
            }
            if new {
                if let Message::ProbeReply { advertise, flags: rf, .. } = &reply {
                    crate::reports::nat_registered(&name, rf & reply_flags::RELAYED != 0);
                    crate::session_events::note(
                        crate::session_events::Who::Name(name.clone()),
                        "nat",
                        serde_json::json!({ "relayed": rf & reply_flags::RELAYED != 0, "why": why }),
                    );
                    info!(
                        logger,
                        "NAT helper: {name} at {src} advertises {advertise}{} (mapping {mapping:?}, flags {flags:#x}); {count} players, {relayed} relayed",
                        if rf & reply_flags::RELAYED != 0 { " (relayed)" } else { "" }
                    );
                }
            }
            if let Err(e) = socket.send_to(&reply.encode(), src) {
                debug!(logger, "NAT probe reply to {src} failed: {e}");
            }
            // Moved after the game registered its URLs: they're rewritten, off this thread.
            if moved_now {
                if let Message::ProbeReply { advertise, .. } = reply {
                    let (logger, name) = (logger.clone(), name.clone());
                    let _ = std::thread::Builder::new()
                        .name("nat-readdress".into())
                        .spawn(move || readdress(&logger, &name, advertise, std::net::IpAddr::V4(*src.ip())));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> SocketAddrV4 {
        s.parse().unwrap()
    }

    /// A table relaying between any players (pairing has tests of its own).
    fn table(relay: RelayMode) -> Table {
        Table::new(
            NatConfig {
                relay,
                relay_pairs: false,
                ..NatConfig::default()
            },
            Ipv4Addr::new(192, 0, 2, 1),
        )
    }

    fn advertise(m: &Message) -> (SocketAddrV4, bool) {
        match m {
            Message::ProbeReply { advertise, flags, .. } => (*advertise, flags & reply_flags::RELAYED != 0),
            _ => panic!("{m:?}"),
        }
    }

    /// A game that signed in and never probed is told once, after a while; one that probed
    /// since, or is still within its time, isn't.
    #[test]
    fn a_game_that_signs_in_and_never_registers_is_noticed() {
        let mut t = table(RelayMode::Auto);
        let now = Instant::now();
        let ago = |s| now.checked_sub(Duration::from_secs(s)).unwrap();
        awaiting().insert("nat-test-silent".into(), ago(100));
        awaiting().insert("nat-test-registered".into(), ago(100));
        awaiting().insert("nat-test-starting".into(), ago(10));
        t.probe(a("198.51.100.20:13000"), 0, 1, None, "NAT-Test-Registered", ago(5));
        let late = unregistered(&t, now);
        assert_eq!(late.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["nat-test-silent"]);
        assert!(late[0].1 >= 100);
        assert!(unregistered(&t, now).is_empty(), "told once");
        assert!(awaiting().contains_key("nat-test-starting"), "still has time");
        // A probe from before the sign-in (the game before a restart) doesn't count.
        awaiting().insert("nat-test-registered".into(), ago(1));
        assert!(!t.probed_since("nat-test-registered", ago(1)));
        game_signed_out("NAT-Test-Starting");
        assert!(!awaiting().contains_key("nat-test-starting"));
    }

    /// A registration that lapses while its game is still signed in is told; one whose game
    /// signed out (or never signed in here) isn't.
    #[test]
    fn a_registration_lapsing_while_the_game_is_signed_in_is_noticed() {
        let mut t = table(RelayMode::All);
        let now = Instant::now();
        let ago = |s| now.checked_sub(Duration::from_secs(s)).unwrap();
        t.probe(a("198.51.100.30:13000"), 0, 1, None, "NAT-Lapse-On", ago(120));
        t.probe(a("198.51.100.31:13000"), 0, 1, None, "NAT-Lapse-Off", ago(120));
        signed_in().insert("nat-lapse-on".into(), ago(600));
        let lapsed = lapsed_while_signed_in(&t.expiring(now), now);
        assert_eq!(lapsed.len(), 1, "{lapsed:?}");
        assert_eq!(lapsed[0].0, "nat-lapse-on");
        assert!(lapsed[0].1 >= 120);
        assert_eq!(t.expire(now).len(), 2);
        // The game restarted (signed in again) after its last probe: the old game's lapse.
        signed_in().insert("nat-lapse-on".into(), ago(60));
        assert!(lapsed_while_signed_in(&[("nat-lapse-on".into(), ago(100))], now).is_empty());
        game_signed_out("NAT-Lapse-On");
        assert!(lapsed_while_signed_in(&[("nat-lapse-on".into(), ago(100))], now).is_empty());
    }

    /// The relay's dropped packets are put down to who sent them: a registered game, an
    /// unregistered port of a player's address, or nobody.
    #[test]
    fn dropped_packets_say_who_sent_them() {
        let mut t = table(RelayMode::All);
        let now = Instant::now();
        let (sam, relayed) = advertise(&t.probe(a("198.51.100.7:13000"), 0, 1, None, "Sam", now));
        assert!(relayed);
        assert_eq!(t.who_sent(a("198.51.100.7:13000")), "sam");
        assert_eq!(t.who_sent(a("198.51.100.7:3074")), "an unregistered port of sam (registered from port 13000)");
        assert_eq!(t.who_sent(a("203.0.113.9:13000")), "nobody registered");
        assert_eq!(t.who_has(sam), "sam's relay port");
        assert_eq!(t.who_has(a("198.51.100.7:13000")), "sam's real address", "a game told Sam's own address");
        assert_eq!(t.who_has(a("192.0.2.1:40999")), "nobody's relay port");
        assert_eq!(t.who_has(a("192.0.2.1:49999")), "nobody's address");
        let mut direct = table(RelayMode::Off);
        let (dee, relayed) = advertise(&direct.probe(a("198.51.100.8:13000"), 0, 1, None, "Dee", now));
        assert!(!relayed);
        assert_eq!(direct.who_has(dee), "dee's address");
    }

    /// A relay drop says whether the player's game and launcher went quiet too: nothing from
    /// either since the look before. A game not signed in here can't be told.
    #[test]
    fn a_gap_then_a_burst_is_counted_as_a_lag_switch_looks() {
        let t0 = Instant::now();
        let mut c = Cadence::default();
        let mut at = |c: &mut Cadence, ms: u64| c.packet(t0 + Duration::from_millis(ms));
        // Steady at 30 a second for 3 s.
        for i in 0..90 {
            at(&mut c, i * 33);
        }
        // Silent for 2 s, then the 60 packets held meanwhile let go at once, then steady again.
        for i in 0..60 {
            at(&mut c, 5_000 + i * 2);
        }
        for i in 0..30 {
            at(&mut c, 5_300 + i * 33);
        }
        assert_eq!(c.take(), (1, 1, 2_063));
        // A gap that ends in steady sending: a bad connection, not a burst.
        for i in 0..90 {
            at(&mut c, 6_290 + i * 33);
        }
        for i in 0..30 {
            at(&mut c, 15_000 + i * 33);
        }
        let (gaps, bursts, _) = c.take();
        assert_eq!((gaps, bursts), (1, 0));
    }

    #[test]
    fn a_relay_drop_says_whether_the_player_went_quiet_too() {
        let now = Instant::now();
        let ago = |s| now.checked_sub(Duration::from_secs(s)).unwrap();
        assert!(went_quiet([None, None], ago(10)));
        assert!(went_quiet([Some(ago(12)), Some(ago(40))], ago(10)), "both last heard before the fall");
        assert!(!went_quiet([Some(ago(3)), None], ago(10)), "the game still talks to the server");
        assert!(!went_quiet([Some(ago(30)), Some(ago(2))], ago(10)), "the launcher still does");
        assert!(!player_quiet("NAT-Quiet-Unknown", ago(10)));
        ids().insert("nat-quiet".into(), 4_100_001);
        let since = Instant::now();
        assert!(player_quiet("NAT-Quiet", since), "nothing heard from them");
        crate::clients::note_api_call(4_100_001);
        assert!(!player_quiet("NAT-Quiet", since));
        game_signed_out("NAT-Quiet");
        assert!(!player_quiet("NAT-Quiet", since), "signed out: can't tell");
    }

    #[test]
    fn a_player_advertises_the_address_the_helper_sees() {
        let mut t = table(RelayMode::Off);
        let now = Instant::now();
        let reply = t.probe(a("198.51.100.7:61000"), 0, 42, None, "Sam", now);
        assert_eq!(advertise(&reply), (a("198.51.100.7:61000"), false));
        assert_eq!(t.advertised_for("sam", "198.51.100.7".parse().unwrap()), Some(a("198.51.100.7:61000")));
        // Only for the address the player probed from.
        assert_eq!(t.advertised_for("sam", "203.0.113.1".parse().unwrap()), None);
    }

    /// A join's network detail: each one's ping as their game reported it (kept when a later
    /// probe has none), whether either is relayed, and for a relayed pair the round trip
    /// through the relay next to the least a direct one could take.
    #[test]
    fn a_guest_and_host_path_says_what_the_relay_costs() {
        let mut t = table(RelayMode::Auto);
        let now = Instant::now();
        let (guest, host) = (a("203.0.113.4:61000"), a("198.51.100.7:13000"));
        t.probe(guest, 0, 1, None, "Tui", now);
        t.note_rtt("Tui", Some(38), None);
        t.probe(host, probe_flags::HAS_MAPPING, 1, Some(host), "Kiwi", now);
        t.note_rtt("kiwi", Some(41), None);
        // A probe without one (a hook from before) keeps what was measured.
        t.probe(guest, 0, 2, None, "Tui", now);
        t.note_rtt("Tui", None, None);

        let path = t.path("tui", "Kiwi").unwrap();
        assert_eq!((path.ping_ms, path.host_ping_ms, path.relayed), (Some(38), Some(41), true));
        // Auckland to Wellington, about 490 km: a direct round trip takes 5 ms at least.
        let km = |a: Ipv4Addr, b: Ipv4Addr| {
            assert_eq!((a, b), (*guest.ip(), *host.ip()));
            Some(490.0)
        };
        assert_eq!(
            path.detail(km),
            serde_json::json!({ "relayed": true, "ping_ms": 38, "host_ping_ms": 41, "relay_ms": 79, "direct_ms": 5 })
        );
        // Not placed: no direct estimate. Under one roof: none needed to say it's 0.
        assert!(path.detail(|_, _| None).get("direct_ms").is_none());
        t.probe(a("203.0.113.4:61001"), 0, 1, None, "Flatmate", now);
        assert_eq!(t.path("Flatmate", "Tui").unwrap().detail(|_, _| None)["direct_ms"], 0);

        // Both direct: only the pings.
        let mut d = table(RelayMode::Off);
        d.probe(guest, 0, 1, None, "Tui", now);
        d.note_rtt("Tui", Some(38), None);
        d.probe(host, 0, 1, None, "Kiwi", now);
        assert_eq!(d.path("Tui", "Kiwi").unwrap().detail(km), serde_json::json!({ "relayed": false, "ping_ms": 38 }));
        // A guest the helper doesn't know: nothing to say.
        assert!(d.path("Nobody", "Kiwi").is_none());
    }

    #[test]
    fn a_router_port_mapping_is_advertised_as_it_is() {
        let mut t = table(RelayMode::Off);
        let reply = t.probe(a("198.51.100.7:61000"), probe_flags::HAS_MAPPING, 1, Some(a("198.51.100.7:13000")), "sam", Instant::now());
        assert_eq!(advertise(&reply), (a("198.51.100.7:13000"), false));
        // A mapping that is itself private (double NAT) is useless.
        let reply = t.probe(a("198.51.100.8:61000"), probe_flags::HAS_MAPPING, 1, Some(a("10.0.0.2:13000")), "fisher", Instant::now());
        assert_eq!(advertise(&reply), (a("198.51.100.8:61000"), false));
    }

    #[test]
    fn a_mapping_counts_only_on_the_probes_own_address() {
        let mut t = table(RelayMode::Off);
        let now = Instant::now();
        let (victim, _) = advertise(&t.probe(a("198.51.100.7:61000"), 0, 1, None, "victim", now));
        // A mapping on someone else's address is ignored.
        let reply = t.probe(a("203.0.113.4:5000"), probe_flags::HAS_MAPPING, 1, Some(victim), "thief", now);
        assert_eq!(advertise(&reply), (a("203.0.113.4:5000"), false));
        // Behind the same router, another player's advertised address stays theirs.
        let reply = t.probe(a("198.51.100.7:5001"), probe_flags::HAS_MAPPING, 1, Some(victim), "flatmate", now);
        assert_eq!(advertise(&reply), (a("198.51.100.7:5001"), false));
        // Packets for the victim's address still reach the victim.
        assert_eq!(t.route(a("203.0.113.4:5000"), victim, 10, now).map(|(to, _)| to), Some(a("198.51.100.7:61000")));
    }

    /// A player whose relayed traffic one way falls from a match's rate to almost nothing, and
    /// stays there a look later, is noticed, once; a quiet player, a slow fall or a dip isn't.
    #[test]
    fn falling_relay_traffic_is_noticed() {
        let mut watch = super::RelayWatch::default();
        let flows = |a: (u64, u64), b: (u64, u64)| vec![("a".to_string(), a.0, a.1), ("b".to_string(), b.0, b.1)];
        assert!(watch.tick(&flows((650, 640), (5, 5)), 10.0).is_empty(), "nothing to compare with yet");
        assert!(watch.tick(&flows((600, 400), (3, 0)), 10.0).is_empty(), "lower, not fallen");
        assert!(watch.tick(&flows((610, 40), (0, 0)), 10.0).is_empty(), "fell: wait a look");
        let fell = watch.tick(&flows((610, 30), (0, 0)), 10.0);
        assert_eq!(fell.len(), 1, "{fell:?}");
        assert_eq!((fell[0].0.as_str(), fell[0].1, fell[0].2), ("a", "receiving", 40.0), "from the rate before the fall");
        assert!(watch.tick(&flows((610, 30), (0, 0)), 10.0).is_empty(), "already low");
        // A dip that's back by the next look isn't a drop.
        assert!(watch.tick(&flows((610, 400), (0, 0)), 10.0).is_empty());
        assert!(watch.tick(&flows((610, 400), (0, 0)), 10.0).is_empty());
        assert!(watch.tick(&flows((20, 400), (0, 0)), 10.0).is_empty(), "sending dipped");
        assert!(watch.tick(&flows((500, 400), (0, 0)), 10.0).is_empty(), "and came back");
    }

    /// Each registration keeps why it's relayed or direct (J5), and a direct player the
    /// matchmaking server moves (J2) is relayed from their next probe, with the reason.
    #[test]
    fn why_a_player_is_relayed_and_a_forced_move() {
        let now = Instant::now();
        let mut t = table(RelayMode::Auto);
        let why = |t: &Table, name: &str| t.by_name.get(&identity::name_key(name)).and_then(|id| t.peers.get(id)).map(|p| p.why);
        t.probe(a("198.51.100.7:1"), probe_flags::SYMMETRIC, 1, None, "WhySym", now);
        t.probe(a("198.51.100.8:1"), probe_flags::WANT_RELAY, 1, None, "WhyAsked", now);
        t.probe(a("198.51.100.9:1"), 0, 1, None, "WhyCone", now);
        t.probe(a("198.51.100.11:1"), probe_flags::HAS_MAPPING, 1, Some(a("192.168.1.2:13000")), "WhyDouble", now);
        t.probe(a("198.51.100.10:13000"), probe_flags::HAS_MAPPING, 1, Some(a("198.51.100.10:13000")), "WhyMapped", now);
        assert_eq!(
            ["WhySym", "WhyAsked", "WhyCone", "WhyDouble", "WhyMapped"].map(|n| why(&t, n)),
            [Some("symmetric"), Some("asked"), Some("no_mapping"), Some("double_nat"), Some("direct")]
        );
        force_relay("WhyMapped", "failed_joins");
        let reply = t.probe(a("198.51.100.10:13000"), probe_flags::HAS_MAPPING, 2, Some(a("198.51.100.10:13000")), "WhyMapped", now);
        assert!(advertise(&reply).1, "relayed from the next probe");
        assert_eq!(why(&t, "WhyMapped"), Some("failed_joins"));
        game_signed_out("WhyMapped");
        assert!(!forced().contains_key(&identity::name_key("WhyMapped")), "for the session only");
    }

    /// Two PCs behind one router (J7): a second player probing from the address and port a live
    /// one is registered at, saying its router forwards that port to it, is told the port is
    /// taken; the live one stays. A game restarted with another account (the old one gone quiet)
    /// takes the address as before.
    #[test]
    fn a_second_pc_forwarded_the_same_port_is_told_it_is_taken() {
        let now = Instant::now();
        let mut t = table(RelayMode::Auto);
        let at = a("198.51.100.20:13000");
        t.probe(at, 0, 1, None, "HomeOne", now);
        let reply = t.probe(at, probe_flags::HAS_MAPPING, 2, Some(at), "HomeTwo", now + Duration::from_secs(5));
        assert!(matches!(reply, Message::ProbeReply { flags, .. } if flags & reply_flags::PORT_TAKEN != 0));
        assert!(t.advertised_for("HomeOne", (*at.ip()).into()).is_some(), "the live one stays");
        assert!(t.advertised_for("HomeTwo", (*at.ip()).into()).is_none());
        let later = now + Duration::from_secs(60);
        let reply = t.probe(at, probe_flags::HAS_MAPPING, 3, Some(at), "HomeTwo", later);
        assert!(
            matches!(reply, Message::ProbeReply { flags, .. } if flags & reply_flags::PORT_TAKEN == 0),
            "the first went quiet: a restart"
        );
    }

    /// J1: a direct player's mapping is checked from another address; one whose check comes back
    /// stays direct, one whose doesn't is relayed from the probe after the wait.
    #[test]
    fn a_mapping_that_lets_nothing_in_is_relayed() {
        let now = Instant::now();
        let mut t = table(RelayMode::Auto);
        let (good, bad) = (a("198.51.100.30:13000"), a("198.51.100.31:13000"));
        let pending = |m: &Message| matches!(m, Message::ProbeReply { flags, .. } if flags & reply_flags::REACH_PENDING != 0);
        let first = t.probe(good, probe_flags::HAS_MAPPING, 1, Some(good), "Reachable", now);
        assert!(!advertise(&first).1);
        assert!(pending(&first), "the game's address waits for the check");
        let first = t.probe(bad, probe_flags::HAS_MAPPING, 1, Some(bad), "Unreachable", now);
        assert!(!advertise(&first).1, "direct until the check fails");
        assert!(pending(&first));
        let checks = t.take_reach_out();
        let mut to: Vec<_> = checks.iter().map(|(to, _)| *to).collect();
        to.dedup();
        assert_eq!(to, vec![good, bad], "to the mapped address");
        assert_eq!(checks.len(), 2 * REACH_COPIES, "each sent a few times, for a lost one");
        let checks = [checks[0], checks[REACH_COPIES]];
        assert!(t.take_reach_out().is_empty());
        // The good one's game got the check and sends its nonce back.
        t.note_reach("Reachable", Some(checks[0].1), now + Duration::from_secs(1));
        t.note_reach("Unreachable", Some(12345), now + Duration::from_secs(1));
        let later = now + REACH_WAIT + Duration::from_secs(1);
        let soon = t.probe(good, probe_flags::HAS_MAPPING, 5, Some(good), "Reachable", now + Duration::from_secs(1));
        assert!(!advertise(&soon).1 && !pending(&soon), "proven at once: direct, and the game may have it");
        let waiting = t.probe(bad, probe_flags::HAS_MAPPING, 5, Some(bad), "Unreachable", now + Duration::from_millis(1100));
        assert!(!advertise(&waiting).1 && pending(&waiting), "not back yet: still waiting");
        // The game's own address echo isn't answered meanwhile, past the usual settling too.
        assert_eq!(t.advertised_for_echo(bad, now + SETTLE + Duration::from_secs(1)), None, "the check isn't back");
        assert!(t.reach_pending_at(bad, now + SETTLE + Duration::from_secs(1)));
        assert_eq!(t.advertised_for_echo(good, now + SETTLE + Duration::from_secs(1)), Some(good), "proven: its own address");
        assert!(!advertise(&t.probe(good, probe_flags::HAS_MAPPING, 2, Some(good), "Reachable", later)).1, "proven: direct");
        assert!(
            advertise(&t.probe(bad, probe_flags::HAS_MAPPING, 2, Some(bad), "Unreachable", later)).1,
            "nothing came back: relayed"
        );
        let why = |t: &Table, name: &str| t.by_name.get(&identity::name_key(name)).and_then(|id| t.peers.get(id)).map(|p| p.why);
        assert_eq!(why(&t, "Unreachable"), Some("unreachable_mapping"));
        assert!(!t.reach_pending_at(bad, later));
        assert!(t.advertised_for_echo(bad, later).is_some_and(|a| a != bad), "relayed: the echo says the relay's address");
        assert!(t.take_reach_out().is_empty(), "no new check while one is out or proven");
    }

    /// JC3: a router forwarding another port than the one the game's packets leave from: the
    /// address it sends from is checked and advertised, and it's relayed when that doesn't let
    /// others in.
    #[test]
    fn a_mapping_on_another_port_is_checked_where_the_game_sends_from() {
        let now = Instant::now();
        let mut t = table(RelayMode::Auto);
        let (open, closed) = (a("198.51.100.40:13000"), a("198.51.100.41:13000"));
        let (open_map, closed_map) = (a("198.51.100.40:35633"), a("198.51.100.41:38255"));
        let first = t.probe(open, probe_flags::HAS_MAPPING, 1, Some(open_map), "Open", now);
        assert_eq!(advertise(&first), (open, false), "where its packets come from, not the forward");
        t.probe(closed, probe_flags::HAS_MAPPING, 1, Some(closed_map), "Closed", now);
        let checks = t.take_reach_out();
        let mut to: Vec<_> = checks.iter().map(|(to, _)| *to).collect();
        to.dedup();
        assert_eq!(to, vec![open, closed], "checked where it sends from");
        t.note_reach("Open", Some(checks[0].1), now + Duration::from_secs(1));
        let later = now + REACH_WAIT + Duration::from_secs(1);
        assert_eq!(
            advertise(&t.probe(open, probe_flags::HAS_MAPPING, 2, Some(open_map), "Open", later)),
            (open, false),
            "proven: direct"
        );
        assert!(
            advertise(&t.probe(closed, probe_flags::HAS_MAPPING, 2, Some(closed_map), "Closed", later)).1,
            "nothing came back: relayed"
        );
        let why = |t: &Table, name: &str| t.by_name.get(&identity::name_key(name)).and_then(|id| t.peers.get(id)).map(|p| p.why);
        assert_eq!(why(&t, "Closed"), Some("split_ports"));
        assert_eq!(why(&t, "Open"), Some("direct"));
    }

    #[test]
    fn who_gets_relayed() {
        let now = Instant::now();
        let mut t = table(RelayMode::Auto);
        assert!(advertise(&t.probe(a("198.51.100.7:1"), probe_flags::SYMMETRIC, 1, None, "sym", now)).1);
        assert!(advertise(&t.probe(a("198.51.100.8:1"), probe_flags::WANT_RELAY, 1, None, "asked", now)).1);
        // On the server's own network, with no port mapping.
        assert!(advertise(&t.probe(a("192.168.1.20:13000"), 0, 1, None, "lan", now)).1);
        // No port mapping at all: nobody could start a connection to them.
        assert!(advertise(&t.probe(a("198.51.100.9:1"), 0, 1, None, "cone", now)).1);
        // A router port mapping: reachable as it is, so direct.
        assert!(!advertise(&t.probe(a("198.51.100.10:13000"), probe_flags::HAS_MAPPING, 1, Some(a("198.51.100.10:13000")), "mapped", now)).1);

        let mut t = table(RelayMode::All);
        assert!(advertise(&t.probe(a("198.51.100.9:1"), 0, 1, None, "cone", now)).1);
        let mut t = table(RelayMode::Off);
        assert!(!advertise(&t.probe(a("198.51.100.7:1"), probe_flags::SYMMETRIC | probe_flags::WANT_RELAY, 1, None, "sym", now)).1);

        // A LAN party with the server on the same LAN: nobody is relayed.
        let mut t = Table::new(NatConfig::default(), Ipv4Addr::new(192, 168, 1, 5));
        assert!(!advertise(&t.probe(a("192.168.1.20:13000"), 0, 1, None, "lan", now)).1);
    }

    #[test]
    fn relayed_packets_reach_the_right_player_from_the_right_address() {
        let now = Instant::now();
        let mut t = table(RelayMode::Auto);
        let (sym_adv, _) = advertise(&t.probe(a("198.51.100.7:50001"), probe_flags::SYMMETRIC, 1, None, "sym", now));
        let (cone_adv, _) = advertise(&t.probe(a("203.0.113.4:13000"), 0, 1, None, "cone", now));
        assert_eq!(sym_adv, a("192.0.2.1:40000"));

        // The relayed player sends to the direct one's advertised address...
        assert_eq!(t.route(a("198.51.100.7:50001"), cone_adv, 100, now), Some((a("203.0.113.4:13000"), sym_adv)));
        // ...and the direct one to the relay address.
        assert_eq!(t.route(a("203.0.113.4:13000"), sym_adv, 100, now), Some((a("198.51.100.7:50001"), cone_adv)));
        // Strangers, unknown receivers and oneself are dropped.
        assert_eq!(t.route(a("203.0.113.99:1"), sym_adv, 100, now), None);
        assert_eq!(t.route(a("203.0.113.4:13000"), a("192.0.2.1:40500"), 100, now), None);
        assert_eq!(t.route(a("198.51.100.7:50001"), sym_adv, 100, now), None);
    }

    #[test]
    fn keepalives_never_move_an_address_the_game_already_advertises() {
        let now = Instant::now();
        let mut t = table(RelayMode::Auto);
        // Relayed, then a keepalive without the relay flag: still relayed.
        let (relay, _) = advertise(&t.probe(a("198.51.100.7:1"), probe_flags::WANT_RELAY, 1, None, "r", now));
        assert_eq!(advertise(&t.probe(a("198.51.100.7:1"), 0, 2, None, "r", now)), (relay, true));
        // Direct (a router mapping), then the router maps another port: the advertised
        // address stays.
        let (direct, _) = advertise(&t.probe(a("203.0.113.4:61000"), probe_flags::HAS_MAPPING, 1, Some(a("203.0.113.4:61000")), "d", now));
        let later = t.probe(a("203.0.113.4:61000"), probe_flags::HAS_MAPPING, 2, Some(a("203.0.113.4:13000")), "d", now);
        assert_eq!(advertise(&later), (direct, false));
        // Its NAT gave it a new mapping: that's where it's reachable now.
        let moved = t.probe(a("203.0.113.4:61555"), probe_flags::HAS_MAPPING, 3, Some(a("203.0.113.4:61555")), "d", now);
        assert_eq!(advertise(&moved), (a("203.0.113.4:61555"), false));
        // Direct can still become relayed (before the game is told).
        assert!(advertise(&t.probe(a("203.0.113.4:61555"), probe_flags::SYMMETRIC, 4, None, "d", now)).1);
        // Packets keep flowing to the relayed player through all of this.
        assert!(t.route(a("203.0.113.4:61555"), relay, 10, now).is_some());
    }

    #[test]
    fn the_relay_rate_is_limited_per_player() {
        let now = Instant::now();
        let mut t = Table::new(
            NatConfig {
                relay_kbps_per_player: 1,
                relay_pairs: false,
                ..NatConfig::default()
            },
            Ipv4Addr::new(192, 0, 2, 1),
        );
        let (x, _) = advertise(&t.probe(a("198.51.100.7:1"), probe_flags::WANT_RELAY, 1, None, "x", now));
        t.probe(a("198.51.100.8:1"), 0, 1, None, "y", now);
        assert!(t.route(a("198.51.100.8:1"), x, 1000, now).is_some());
        assert!(t.route(a("198.51.100.8:1"), x, 1000, now).is_none(), "over 1 KB in a second");
        assert!(t.route(a("198.51.100.8:1"), x, 1000, now + Duration::from_secs(1)).is_some(), "a new second");
    }

    fn tag(m: &Message) -> nat_proto::Tag {
        match m {
            Message::ProbeReply { tag, .. } => *tag,
            _ => panic!("{m:?}"),
        }
    }

    #[test]
    fn relayed_data_needs_the_senders_tag() {
        let now = Instant::now();
        let mut t = table(RelayMode::All);
        let a_reply = t.probe(a("198.51.100.7:1"), 0, 1, None, "a", now);
        let b_reply = t.probe(a("198.51.100.8:1"), 0, 1, None, "b", now);
        let (b_adv, _) = advertise(&b_reply);
        assert_eq!(t.route_tagged(a("198.51.100.7:1"), [0; 8], b_adv, 10, now), None, "no tag");
        assert_eq!(t.route_tagged(a("198.51.100.7:1"), tag(&b_reply), b_adv, 10, now), None, "someone else's tag");
        let (target, _, target_tag) = t.route_tagged(a("198.51.100.7:1"), tag(&a_reply), b_adv, 10, now).unwrap();
        assert_eq!((target, target_tag), (a("198.51.100.8:1"), tag(&b_reply)), "delivered with the receiver's tag");
        // A refresh keeps the tag (the game relays with it).
        assert_eq!(tag(&t.probe(a("198.51.100.7:1"), 0, 2, None, "a", now)), tag(&a_reply));
    }

    #[test]
    fn the_relay_forwards_only_between_players_the_server_put_together() {
        let now = Instant::now();
        let mut t = Table::new(
            NatConfig {
                relay: RelayMode::All,
                ..NatConfig::default()
            },
            Ipv4Addr::new(192, 0, 2, 1),
        );
        let a_reply = t.probe(a("198.51.100.7:1"), 0, 1, None, "Ann", now);
        let b_reply = t.probe(a("198.51.100.8:1"), 0, 1, None, "bob", now);
        let c_reply = t.probe(a("198.51.100.9:1"), 0, 1, None, "cat", now);
        let (a_adv, b_adv, c_adv) = (advertise(&a_reply).0, advertise(&b_reply).0, advertise(&c_reply).0);

        // Not yet known: dropped, and the server asked once (not again while it's asked).
        assert_eq!(t.route_tagged(a("198.51.100.7:1"), tag(&a_reply), b_adv, 10, now), None);
        assert_eq!(t.route_tagged(a("198.51.100.7:1"), tag(&a_reply), b_adv, 10, now), None);
        let asks = t.asks();
        assert_eq!(asks.iter().map(|(_, _, x, y)| (x.as_str(), y.as_str())).collect::<Vec<_>>(), [("ann", "bob")]);
        let (ann, bob) = (asks[0].0, asks[0].1);
        t.decided(ann, bob, true, now);
        assert!(t.route_tagged(a("198.51.100.7:1"), tag(&a_reply), b_adv, 10, now).is_some());
        assert!(t.route_tagged(a("198.51.100.8:1"), tag(&b_reply), a_adv, 10, now).is_some(), "and back");

        // Refused: not asked again for a moment.
        assert_eq!(t.route_tagged(a("198.51.100.9:1"), tag(&c_reply), a_adv, 10, now), None);
        let (cat, _, _, _) = t.asks().pop().unwrap();
        t.decided(cat, ann, false, now);
        assert_eq!(t.route_tagged(a("198.51.100.9:1"), tag(&c_reply), a_adv, 10, now), None);
        assert!(t.asks().is_empty());
        let later = now + REFUSED_FOR;
        assert_eq!(t.route_tagged(a("198.51.100.9:1"), tag(&c_reply), a_adv, 10, later), None);
        assert_eq!(t.asks().len(), 1, "asked again once it may have joined");

        // A probe the server had sent pairs them at once.
        t.introduce("CAT", "bob", now);
        assert!(t.route_tagged(a("198.51.100.8:1"), tag(&b_reply), c_adv, 10, now).is_some());

        // A pair goes quiet and is forgotten.
        let quiet = now + PAIR_FRESH;
        assert_eq!(t.route_tagged(a("198.51.100.7:1"), tag(&a_reply), b_adv, 10, quiet), None);
    }

    /// Another relay's player's packet for ours waits on asking the matchmaking server, unless
    /// it introduced the two already (as it answers a search, G3): then it goes straight on.
    #[test]
    fn an_introduced_pair_from_another_relay_goes_straight_through() {
        let now = Instant::now();
        let mut t = Table::new(
            NatConfig {
                relay: RelayMode::All,
                ..NatConfig::default()
            },
            Ipv4Addr::new(192, 0, 2, 1),
        );
        let bob = t.probe(a("198.51.100.8:1"), 0, 1, None, "bob", now);
        let bob_adv = advertise(&bob).0;
        let from = a("203.0.113.50:40001");
        assert!(matches!(t.deliver("Kiwi", from, bob_adv, now), Delivery::Ask(..)), "not known yet: asked");
        assert!(matches!(t.deliver("Zed", from, bob_adv, now), Delivery::Ask(..)));
        t.introduced("kiwi", "BOB", now);
        assert!(matches!(t.deliver("Kiwi", from, bob_adv, now), Delivery::Send(..)), "introduced: through");
        // Only the pair it named.
        assert!(matches!(t.deliver("Zed", from, bob_adv, now), Delivery::Drop), "still being asked about");
        // Neither here: nothing to note.
        t.introduced("Kiwi", "Zed", now);
    }

    #[test]
    fn a_sweep_of_the_relay_ports_costs_a_few_lookups() {
        let now = Instant::now();
        let mut t = Table::new(
            NatConfig {
                relay: RelayMode::Auto,
                ..NatConfig::default()
            },
            Ipv4Addr::new(192, 0, 2, 1),
        );
        let me = t.probe(a("198.51.100.7:1"), 0, 1, None, "sweeper", now);
        let others: Vec<SocketAddrV4> = (0..40u8)
            .map(|i| advertise(&t.probe(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, i), 1), 0, 1, None, &format!("p{i}"), now)).0)
            .collect();
        for to in &others {
            assert_eq!(t.route_tagged(a("198.51.100.7:1"), tag(&me), *to, 10, now), None);
        }
        assert_eq!(t.asks().len(), MAX_ASKS_PER_SECOND as usize);
        for to in &others {
            t.route_tagged(a("198.51.100.7:1"), tag(&me), *to, 10, now + Duration::from_secs(1));
        }
        assert_eq!(t.asks().len(), MAX_ASKS_PER_SECOND as usize, "a few more the next second");

        // Many players at one address, each asking about one: a few from there a second.
        // (Direct, with their router's mappings: one address holds only a few relay ports.)
        let later = now + Duration::from_secs(5);
        let at = |i: usize| SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 9), 1000 + u16::try_from(i).unwrap());
        let many: Vec<Message> = (0..40).map(|i| t.probe(at(i), probe_flags::HAS_MAPPING, 1, Some(at(i)), &format!("m{i}"), later)).collect();
        for (i, m) in many.iter().enumerate() {
            t.route_tagged(at(i), tag(m), others[i], 10, later);
        }
        assert_eq!(t.asks().len(), MAX_ASKS_PER_IP as usize);
        // A pair being asked about isn't asked about again until it's answered (or lost).
        t.route_tagged(at(0), tag(&many[0]), others[0], 10, later + Duration::from_secs(1));
        assert!(t.asks().is_empty());
        t.route_tagged(at(0), tag(&many[0]), others[0], 10, later + ASKING_FOR);
        assert_eq!(t.asks().len(), 1, "lost: asked again");
    }

    /// PlaySkill's case (eu1, 2026-10-06): registered from one port, the match's traffic from
    /// another (the game's other Storm socket, or a NAT giving each its own port).
    #[test]
    fn relayed_data_from_another_port_of_the_player_is_theirs() {
        let now = Instant::now();
        let mut t = table(RelayMode::All);
        let ps = t.probe(a("176.0.198.61:47868"), 0, 1, None, "PlaySkill", now);
        let th = t.probe(a("177.23.180.245:42401"), 0, 1, None, "Theusma01", now);
        let ((ps_adv, _), (th_adv, _)) = (advertise(&ps), advertise(&th));
        // Someone else behind the same carrier address, without the tag: nothing.
        assert_eq!(t.route_tagged(a("176.0.198.61:5555"), [0; 8], th_adv, 10, now), None);
        assert_eq!(t.route_tagged(a("176.0.198.61:5555"), tag(&th), th_adv, 10, now), None, "another player's tag");
        // Their tag from another port of their address: theirs, and delivered as from them.
        let (target, from, _) = t.route_tagged(a("176.0.198.61:47861"), tag(&ps), th_adv, 10, now).unwrap();
        assert_eq!((target, from), (a("177.23.180.245:42401"), ps_adv));
        assert_eq!(t.who_sent(a("176.0.198.61:47861")), "playskill");
        // The answer goes back to the socket that sent, not the one that probes.
        let (back, _, _) = t.route_tagged(a("177.23.180.245:42401"), tag(&th), ps_adv, 10, now).unwrap();
        assert_eq!(back, a("176.0.198.61:47861"));
        // A keepalive from the probing socket keeps that port theirs.
        t.probe(a("176.0.198.61:47868"), 0, 2, None, "PlaySkill", now);
        assert!(t.route_tagged(a("176.0.198.61:47861"), tag(&ps), th_adv, 10, now).is_some());
        // Quiet a while: back to the probing socket.
        let later = now + DATA_FROM_FRESH + Duration::from_secs(1);
        let (back, _, _) = t.route_tagged(a("177.23.180.245:42401"), tag(&th), ps_adv, 10, later).unwrap();
        assert_eq!(back, a("176.0.198.61:47868"));
        // At most a few ports each; the oldest goes.
        for port in 1..=MAX_ALIASES as u16 {
            assert!(t.route_tagged(a(&format!("176.0.198.61:{port}")), tag(&ps), th_adv, 10, later).is_some());
        }
        assert_eq!(t.who_sent(a("176.0.198.61:47861")), "an unregistered port of playskill (registered from port 47868)");
    }

    /// A player the relay is for gets a relay port or nothing: never registered direct, their
    /// address handed out, when the ports are all taken or their address holds its share.
    #[test]
    fn without_a_relay_port_a_player_who_needs_one_isnt_registered_direct() {
        let now = Instant::now();
        let mut t = Table::new(
            NatConfig {
                relay: RelayMode::Auto,
                relay_pairs: false,
                relay_ports: (40000, 40001),
                ..NatConfig::default()
            },
            Ipv4Addr::new(192, 0, 2, 1),
        );
        assert!(advertise(&t.register(a("198.51.100.1:1"), 0, 1, None, "one", now).unwrap()).1);
        assert!(advertise(&t.register(a("198.51.100.2:1"), 0, 1, None, "two", now).unwrap()).1);
        assert!(
            t.register(a("198.51.100.3:1"), probe_flags::WANT_RELAY, 1, None, "three", now).is_none(),
            "asked for the relay"
        );
        assert!(t.register(a("198.51.100.3:1"), 0, 1, None, "three", now).is_none(), "no mapping: needs it");
        assert!(t.advertised_for("three", IpAddr::from([198, 51, 100, 3])).is_none(), "not registered");
        // A player with a mapping is direct as ever, and a relayed one keeps its port.
        let mapped = a("198.51.100.4:3074");
        assert!(!advertise(&t.register(mapped, probe_flags::HAS_MAPPING, 1, Some(mapped), "four", now).unwrap()).1);
        assert!(advertise(&t.register(a("198.51.100.1:1"), 0, 2, None, "one", now).unwrap()).1);

        // One address holds a few at most.
        let mut t = table(RelayMode::All);
        for i in 0..MAX_RELAYED_PER_IP {
            let port = u16::try_from(i + 1).unwrap();
            assert!(t
                .register(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), port), 0, 1, None, &format!("p{i}"), now)
                .is_some());
        }
        assert!(t.register(a("198.51.100.7:999"), 0, 1, None, "one-more", now).is_none(), "the address holds its share");
        assert!(t.register(a("198.51.100.7:1"), 0, 2, None, "p0", now).is_some(), "a refresh keeps its port");
        assert!(t.register(a("198.51.100.8:1"), 0, 1, None, "elsewhere", now).is_some());
    }

    /// A name is one registration however it's written: the ticket and cookie checks read it
    /// trimmed, and so does the table.
    #[test]
    fn a_name_with_spaces_round_it_is_the_same_registration() {
        let now = Instant::now();
        let mut t = table(RelayMode::All);
        let first = advertise(&t.probe(a("198.51.100.7:1"), 0, 1, None, "Kiwi", now)).0;
        let again = advertise(&t.probe(a("198.51.100.7:2"), 0, 1, None, " kiwi ", now)).0;
        assert_eq!(first, again, "the same relay port");
        assert_eq!(t.len(), 1);
        assert!(t.advertised_for("KIWI ", IpAddr::from([198, 51, 100, 7])).is_some());
    }

    #[test]
    fn registrations_are_capped_per_address() {
        let now = Instant::now();
        let mut t = table(RelayMode::Off);
        for i in 0..MAX_PEERS_PER_IP {
            let port = u16::try_from(i + 1).unwrap();
            assert!(t.admits(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), port), &format!("p{i}")));
            t.probe(SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 7), port), 0, 1, None, &format!("p{i}"), now);
        }
        assert!(!t.admits(a("198.51.100.7:9999"), "one-more"), "the address is full");
        assert!(t.admits(a("198.51.100.7:9999"), "p0"), "a refresh always may");
        assert!(t.admits(a("198.51.100.8:1"), "elsewhere"));
    }

    #[test]
    fn packets_count_against_the_rate_even_when_empty() {
        let now = Instant::now();
        let mut t = table(RelayMode::All);
        t.probe(a("198.51.100.7:1"), 0, 1, None, "a", now);
        let (b_adv, _) = advertise(&t.probe(a("198.51.100.8:1"), 0, 1, None, "b", now));
        let sent = (0..2000).filter(|_| t.route(a("198.51.100.7:1"), b_adv, 0, now).is_some()).count();
        assert!(sent <= MAX_PACKETS_PER_SECOND as usize, "{sent} empty packets in a second");
    }

    #[test]
    fn tickets_name_one_account_and_cookies_one_address() {
        let _ = KEYS.set(Keys { ticket: [1; 32], cookie: [2; 32] });
        assert_eq!(ticket_for("Kiwi", None), ticket_for("kiwi", None), "any case");
        assert_ne!(ticket_for("Kiwi", None), ticket_for("Tank", None));
        let keys = KEYS.get().unwrap();
        // Good for a week from the day it's issued, then not.
        let day = 20_000;
        let t = ticket_on(keys, "Kiwi", day, None);
        assert!(ticket_valid(keys, "kiwi", &t, day, None) && ticket_valid(keys, "Kiwi", &t, day + TICKET_DAYS - 1, None));
        assert!(!ticket_valid(keys, "Kiwi", &t, day + TICKET_DAYS, None), "expired");
        assert!(!ticket_valid(keys, "Kiwi", &t, day - 1, None), "not issued yet");
        assert!(!ticket_valid(keys, "Tank", &t, day, None), "another name");
        let mut later = t;
        later[..2].copy_from_slice(&((day + 3) as u16).to_be_bytes());
        assert!(!ticket_valid(keys, "Kiwi", &later, day + 3, None), "the day can't be changed");
        // Across the 16-bit wrap of the day number.
        let wrap = 65_535 + 65_536;
        assert!(ticket_valid(keys, "Kiwi", &ticket_on(keys, "Kiwi", wrap, None), wrap + 2, None));
        // A ticket for a session key is good with that key only, and never as a keyless one.
        let (k1, k2) = ([7u8; 32], [8u8; 32]);
        let keyed = ticket_on(keys, "Kiwi", day, Some(&k1));
        assert!(ticket_valid(keys, "Kiwi", &keyed, day, Some(&k1)));
        assert!(!ticket_valid(keys, "Kiwi", &keyed, day, Some(&k2)), "another key");
        assert!(!ticket_valid(keys, "Kiwi", &keyed, day, None), "copied without its key");
        assert!(!ticket_valid(keys, "Kiwi", &t, day, Some(&k1)), "a keyless ticket with a key");
        let c = cookie_for(keys, a("198.51.100.7:1"), "kiwi", 5);
        assert_ne!(c, cookie_for(keys, a("198.51.100.7:2"), "kiwi", 5), "another address");
        assert_ne!(c, cookie_for(keys, a("198.51.100.7:1"), "tank", 5), "another name");
        assert_ne!(c, cookie_for(keys, a("198.51.100.7:1"), "kiwi", 6), "another minute");
    }

    #[test]
    fn players_keep_their_relay_port_and_expire() {
        let now = Instant::now();
        let mut t = table(RelayMode::All);
        let (first, _) = advertise(&t.probe(a("198.51.100.7:1"), 0, 1, None, "x", now));
        // The NAT gave the socket a new mapping: same player, same address.
        let (again, _) = advertise(&t.probe(a("198.51.100.7:2"), 0, 2, None, "X", now));
        assert_eq!(first, again);
        assert_eq!(t.len(), 1);
        assert!(t.route(a("198.51.100.7:1"), again, 1, now).is_none(), "the old mapping is gone");

        assert!(t.expire(now + Duration::from_secs(30)).is_empty());
        assert_eq!(t.expire(now + EXPIRY + Duration::from_secs(1)), ["x"]);
        assert_eq!(t.len(), 0);
    }

    #[test]
    fn a_game_going_offline_is_forgotten_at_once() {
        let now = Instant::now();
        let mut t = table(RelayMode::All);
        let Message::ProbeReply { tag, .. } = t.probe(a("198.51.100.7:1"), 0, 1, None, "x", now) else {
            panic!()
        };
        assert_ne!(tag, [0; 8]);
        assert_eq!(t.bye(a("198.51.100.7:1"), [9; 8]), None, "someone else's tag");
        assert_eq!(t.bye(a("198.51.100.7:2"), tag), None, "another address");
        assert_eq!(t.len(), 1);
        let (gone, _) = advertise(&t.probe(a("198.51.100.8:1"), 0, 1, None, "y", now));
        assert_eq!(t.bye(a("198.51.100.7:1"), tag).as_deref(), Some("x"));
        assert_eq!(t.len(), 1);
        assert!(t.expiring(now + EXPIRY + Duration::from_secs(1)).iter().all(|(n, _)| n != "x"), "so it never lapses");
        // Its relay port isn't handed to the next player at once: its peers may still send.
        let Message::ProbeReply { tag: y_tag, .. } = t.probe(a("198.51.100.8:1"), 0, 2, None, "y", now) else {
            panic!()
        };
        let x_port = {
            let mut t2 = table(RelayMode::All);
            advertise(&t2.probe(a("198.51.100.7:1"), 0, 1, None, "x", now)).0
        };
        let (next, _) = advertise(&t.probe(a("198.51.100.9:1"), 0, 1, None, "z", now));
        assert_ne!(next, x_port, "the departed player's relay port waits");
        assert_ne!(next, gone);
        let _ = y_tag;
    }

    #[test]
    fn the_one_player_at_an_address_is_found_by_it() {
        let mut t = table(RelayMode::Auto);
        let now = Instant::now();
        let src = a("198.51.100.7:25676");
        assert_eq!(t.advertised_for_echo(src, now), None);
        // First a direct registration (a router mapping): not final until it has stood a while.
        let (direct, _) = advertise(&t.probe(src, probe_flags::HAS_MAPPING, 1, Some(src), "Solo", now));
        assert_eq!(t.advertised_for_echo(src, now), None, "the player may still move to the relay");
        assert_eq!(t.advertised_for_echo(src, now + SETTLE), None, "its forward's check isn't back (J1)");
        let (_, nonce) = t.take_reach_out()[0];
        t.note_reach("Solo", Some(nonce), now + Duration::from_millis(500));
        assert_eq!(t.advertised_for_echo(src, now + SETTLE), Some(direct), "the check came back, and it stood a while");
        // Then its hook asks for the relay: final at once.
        let (relay, relayed) = advertise(&t.probe(src, nat_proto::probe_flags::WANT_RELAY, 2, None, "Solo", now));
        assert!(relayed);
        assert_eq!(t.advertised_for_echo(src, now), Some(relay), "a relayed player is reached on the relay");
        // A flatmate registering doesn't change whose echo is whose.
        let (flatmate, _) = advertise(&t.probe(a("198.51.100.7:51000"), 0, 3, None, "Flatmate", now));
        assert_eq!(t.advertised_for_echo(src, now + SETTLE), Some(relay));
        assert_eq!(t.advertised_for_echo(a("198.51.100.7:51000"), now + SETTLE), Some(flatmate));
    }

    /// Two games behind one router, both relayed: each echo gets its own game's address.
    #[test]
    fn two_players_behind_one_router_each_get_their_own_address() {
        let mut t = table(RelayMode::Auto);
        let now = Instant::now();
        let (marius, subgi) = (a("2.28.137.33:13000"), a("2.28.137.33:61712"));
        let (relay_m, _) = advertise(&t.probe(marius, 0, 1, None, "Marius", now));
        let (relay_s, _) = advertise(&t.probe(subgi, 0, 2, None, "Subgi", now));
        assert_ne!(relay_m, relay_s);
        assert_eq!(t.advertised_for_echo(marius, now), Some(relay_m));
        assert_eq!(t.advertised_for_echo(subgi, now), Some(relay_s));
        assert_eq!(t.advertised_for_echo(marius, now), Some(relay_m), "asked again, still their own");
    }

    /// The reports of 2026-10-16: the second game behind a router asks for its echo before its
    /// hook registers. Its housemate's relay address isn't its own: it waits for its own.
    #[test]
    fn a_newcomer_behind_a_known_address_isnt_given_its_housemates() {
        let mut t = table(RelayMode::Auto);
        let now = Instant::now();
        let marius = a("2.28.137.33:13000");
        let (relay_m, _) = advertise(&t.probe(marius, 0, 1, None, "Marius", now));
        // Marius's game keeps its registration up meanwhile.
        let later = now + Duration::from_secs(600);
        t.probe(marius, 0, 3, None, "Marius", later);
        let subgi = a("2.28.137.33:61712");
        assert_eq!(t.advertised_for_echo(subgi, later), None, "not Marius's {relay_m}");
        assert_eq!(t.advertised_for_echo(subgi, later + Duration::from_millis(250)), None);
        let (relay_s, _) = advertise(&t.probe(subgi, 0, 2, None, "Subgi", later + Duration::from_secs(1)));
        assert_eq!(t.advertised_for_echo(subgi, later + Duration::from_secs(1)), Some(relay_s));
        // Behind a NAT giving the echo a port of its own, a housemate's isn't taken either.
        let mut t = table(RelayMode::Auto);
        t.probe(marius, 0, 1, None, "Marius", now);
        assert_eq!(t.advertised_for_echo(a("2.28.137.33:61713"), later), None);
    }

    /// Behind a NAT that gives every destination its own port, the echo comes from another
    /// port than the probes: the lone player who registered after it first asked is this game,
    /// unless another game there asked too.
    #[test]
    fn the_lone_player_behind_a_port_per_destination_nat_still_gets_the_relay() {
        let mut t = table(RelayMode::Auto);
        let now = Instant::now();
        let echo = a("203.0.113.5:40001");
        assert_eq!(t.advertised_for_echo(echo, now), None, "not registered yet");
        let (relay, relayed) = advertise(&t.probe(a("203.0.113.5:40002"), probe_flags::SYMMETRIC, 1, None, "Solo", now + Duration::from_millis(300)));
        assert!(relayed);
        assert_eq!(t.advertised_for_echo(echo, now + Duration::from_millis(500)), Some(relay));

        // Two such games starting together: whose is whose can't be told, so neither is told.
        let mut t = table(RelayMode::Auto);
        let (echo_a, echo_b) = (a("203.0.113.6:40001"), a("203.0.113.6:40003"));
        assert_eq!(t.advertised_for_echo(echo_a, now), None);
        assert_eq!(t.advertised_for_echo(echo_b, now), None);
        t.probe(a("203.0.113.6:40002"), probe_flags::SYMMETRIC, 1, None, "A", now + Duration::from_millis(300));
        assert_eq!(t.advertised_for_echo(echo_a, now + Duration::from_millis(500)), None);
        assert_eq!(t.advertised_for_echo(echo_b, now + Duration::from_millis(500)), None);
    }

    /// Echo sources are forgotten a while after they stop asking, and there's a limit.
    #[test]
    fn echo_sources_are_kept_within_limits() {
        let mut t = table(RelayMode::Auto);
        let now = Instant::now();
        let first = Ipv4Addr::from(0x0a00_0000);
        for n in 0..MAX_ECHO_IPS as u32 {
            t.echo_heard(SocketAddrV4::new(Ipv4Addr::from(0x0a00_0000 + n), 1), now);
        }
        assert_eq!(t.echo_heard(a("198.51.100.1:1"), now), None, "full");
        for port in 0..20 {
            t.echo_heard(SocketAddrV4::new(first, port), now);
        }
        assert!(t.echoes[&first].len() <= MAX_ECHOES_PER_IP);
        let later = now + ECHO_FORGET + Duration::from_secs(1);
        assert_eq!(t.echo_heard(a("198.51.100.1:1"), later), Some(later), "room after a sweep");
        t.expire(later);
        assert_eq!(t.echoes.len(), 1);
    }

    #[test]
    fn a_relayed_players_local_address_is_left_out() {
        let urls = vec![
            "prudp:/address=139.99.73.120;port=40000;RVCID=1;hdrType=0;type=2".to_string(),
            "prudp:/address=192.168.160.5;port=13000;hdrType=0;RVCID=1".to_string(),
        ];
        let relay: SocketAddrV4 = "139.99.73.120:40000".parse().unwrap();
        let home: std::net::IpAddr = "203.0.113.140".parse().unwrap();
        assert_eq!(
            without_local_when_relayed(urls.clone(), relay, home),
            urls[..1].to_vec(),
            "relayed: the relay's address alone"
        );
        let direct: SocketAddrV4 = "203.0.113.140:13000".parse().unwrap();
        assert_eq!(
            without_local_when_relayed(urls.clone(), direct, home),
            urls,
            "reached directly: the local one kept, for LAN play"
        );
    }

    #[test]
    fn registered_urls_get_the_public_address() {
        let public = a("198.51.100.7:61000");
        let sent = vec!["prudp:/address=192.168.1.20;port=13000;RVCID=5;hdrType=0;type=2".to_string()];
        assert_eq!(
            urls_with_public_address(sent, public),
            [
                "prudp:/address=198.51.100.7;port=61000;RVCID=5;hdrType=0;type=2",
                "prudp:/address=192.168.1.20;port=13000;RVCID=5;hdrType=0"
            ]
        );
        // The game already advertises that address, or also sent a local one.
        let ok = vec!["prudp:/address=198.51.100.7;port=61000;RVCID=5;hdrType=0;type=2".to_string()];
        assert_eq!(urls_with_public_address(ok.clone(), public), ok);
        // A public address the helper didn't check (a port only the server can reach, behind
        // a VPN's NAT) gives way to the checked one - here the relay's - with no local URL
        // made of it.
        let relay = a("139.99.171.113:40000");
        let vpn = vec![
            "prudp:/address=187.15.120.80;port=29462;RVCID=5;hdrType=0;type=2".to_string(),
            "prudp:/address=10.5.0.2;port=13000;RVCID=5;hdrType=0".to_string(),
        ];
        assert_eq!(
            urls_with_public_address(vpn, relay),
            [
                "prudp:/address=139.99.171.113;port=40000;RVCID=5;hdrType=0;type=2",
                "prudp:/address=10.5.0.2;port=13000;RVCID=5;hdrType=0"
            ]
        );
        let alone = vec!["prudp:/address=187.15.120.80;port=29462;RVCID=5;hdrType=0;type=2".to_string()];
        assert_eq!(
            urls_with_public_address(alone, relay),
            ["prudp:/address=139.99.171.113;port=40000;RVCID=5;hdrType=0;type=2"]
        );
        let both = vec![
            "prudp:/address=192.168.1.20;port=13000;RVCID=5;hdrType=0;type=2".to_string(),
            "prudp:/address=10.0.0.3;port=13000;RVCID=5;hdrType=0".to_string(),
        ];
        assert_eq!(
            urls_with_public_address(both, public),
            [
                "prudp:/address=198.51.100.7;port=61000;RVCID=5;hdrType=0;type=2",
                "prudp:/address=10.0.0.3;port=13000;RVCID=5;hdrType=0"
            ]
        );
        // URLs the game didn't write this way are left alone.
        let other = vec!["prudp:/address=192.168.1.20;port=3074;sid=15;type=3".to_string()];
        assert_eq!(urls_with_public_address(other.clone(), public), other);
    }
}
