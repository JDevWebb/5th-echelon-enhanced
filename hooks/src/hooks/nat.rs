//! Playing over the internet without a VPN.
//!
//! Matches run peer to peer on Storm's socket (UDP 13000), and the game
//! advertises its local address, which only works on a LAN. To learn its
//! public address, the game sends a Quazal NAT echo that the server never
//! answered, so it gave up and stayed local.
//!
//! This module:
//! - probes the NAT helper **from Storm's socket** (so the helper
//!   sees that socket's public mapping), keeps probing as a keepalive, and
//!   compares the mapping seen on a second port to spot symmetric NATs;
//! - answers the game's NAT echo itself, by handing the game's own reply
//!   parser the address to advertise, so the game advertises it everywhere
//!   (its station URLs, its peer ids and its NAT probes);
//! - wraps game packets for relay addresses (and all of them, for a relayed
//!   player) for the helper, and unwraps relayed packets so the game sees
//!   them coming from the sender's advertised address;
//! - asks the router to forward the port (`portmap`).
//!
//! The protocol is in the `nat_proto` crate; the server side is
//! `dedicated_server/src/nat_helper.rs`.

use std::cell::RefCell;
use std::ffi::c_void;
use std::net::Ipv4Addr;
use std::net::SocketAddrV4;
use std::net::ToSocketAddrs;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use nat_proto::probe_flags;
use nat_proto::reply_flags;
use nat_proto::Message;
use retour::static_detour;
use tracing::info;
use tracing::warn;
use windows::core::s;
use windows::Win32::System::LibraryLoader::GetProcAddress;
use windows::Win32::System::LibraryLoader::LoadLibraryA;

use crate::addresses::Addresses;
use crate::config::Config;
use crate::config::Hook;
use crate::config::NatMode;

static_detour! {
    static BindHook: unsafe extern "system" fn(usize, *const u8, i32) -> i32;
    static CloseSocketHook: unsafe extern "system" fn(usize) -> i32;
    static SendToHook: unsafe extern "system" fn(usize, *const u8, i32, i32, *const u8, i32) -> i32;
    static RecvFromHook: unsafe extern "system" fn(usize, *mut u8, i32, i32, *mut u8, *mut i32) -> i32;
    static EchoSendHook: unsafe extern "thiscall" fn(*mut c_void);
    // The game's sign-in (Quazal) uses an overlapped socket: WSASendTo, WSARecvFrom and
    // WSAGetOverlappedResult. Only the tunnel needs them (0.5.2's T).
    static WsaSendToHook: unsafe extern "system" fn(usize, *const c_void, u32, *mut u32, u32, *const u8, i32, *mut c_void, *const c_void) -> i32;
    static WsaRecvFromHook: unsafe extern "system" fn(usize, *mut c_void, u32, *mut u32, *mut u32, *mut u8, *mut i32, *mut c_void, *const c_void) -> i32;
    static WsaOverlappedResultHook: unsafe extern "system" fn(usize, *mut c_void, *mut u32, i32, *mut u32) -> i32;
}

/// The game's NAT reply parser: `this` = the NAT engine, the sender's
/// address object, the message, its length.
type ParseFn = unsafe extern "thiscall" fn(*mut c_void, *mut c_void, *const u8, u32);

const AF_INET: u16 = 2;
const PROBE_INTERVAL: Duration = Duration::from_millis(500);
const KEEPALIVE: Duration = Duration::from_secs(20);
/// How long to wait for the second port's answer before trusting the first.
const DETECT_WAIT: Duration = Duration::from_millis(1500);
/// How many of the game's questions for its public address are held for the helper's answer.
/// The game asks ten times, 250 ms apart, then gives up (the gamebox, 2026-11-06: a helper that
/// never answered was asked 10 times in 2.3 s, and nothing after). Passed to the game's own
/// echo at once, the game took that answer (its unrelayed public address), stopped asking, and
/// never heard the relay's: it advertised an address nobody could reach and every join failed
/// (2026-11-05). Held past its last ask (a 6 s hold), the game had no address at all. So the
/// first nine are held (2.25 s: a helper answers in 0.1-1.3 s) and the last goes to the game's
/// own echo, said in the log.
/// Nine since the tunnel fallback (2.25 s): a game the helper doesn't hear is registered
/// through the tunnel about 1.7 s after its first ask ([`TUNNEL_AFTER_ASKED`]), and the game
/// takes its address only as the answer to an ask (2026-11-15). A helper that answered without
/// registering it gets 3 s ([`TUNNEL_AFTER_ANSWERED`]), past the held asks: the game's own ask
/// to the server then has its answer held until the tunnel registers it.
const ECHO_ASKS_HELD: u32 = 9;

/// This game's session key (made for each run): its public half goes with the sign-in, so the
/// NAT ticket and relay pass name it, and the probes and pass presents are signed with it
/// (nat_proto's SessionKey): a ticket copied off the wire is no use without it.
pub fn session_key() -> &'static identity::Identity {
    static KEY: std::sync::LazyLock<identity::Identity> = std::sync::LazyLock::new(identity::Identity::generate);
    &KEY
}

/// No socket yet.
const NO_SOCKET: usize = usize::MAX;
static STORM_SOCKET: AtomicUsize = AtomicUsize::new(NO_SOCKET);
/// Other sockets the game bound on the Storm port before the latest. The game
/// binds two there, one right after the other, and its traffic to other
/// players can leave on either: both must be wrapped for the relay and
/// unwrapped from it, or a player joining a relayed host sends to the relay's
/// address unwrapped, and nothing there answers.
static OTHER_STORM_SOCKETS: [AtomicUsize; 4] = [const { AtomicUsize::new(NO_SOCKET) }; 4];
/// Said once: game traffic seen on a Storm socket other than the latest.
static OTHER_SOCKET_USED: AtomicBool = AtomicBool::new(false);

/// Whether `s` is one of the game's sockets on the Storm port.
fn is_storm_socket(s: usize) -> bool {
    s != NO_SOCKET && (s == STORM_SOCKET.load(Ordering::Relaxed) || OTHER_STORM_SOCKETS.iter().any(|o| o.load(Ordering::Relaxed) == s))
}

/// Notes that the game used a Storm socket other than the latest (once).
fn note_other_socket(s: usize) {
    if s != STORM_SOCKET.load(Ordering::Relaxed) && !OTHER_SOCKET_USED.swap(true, Ordering::Relaxed) {
        info!("NAT: game traffic on the earlier Storm socket too; it goes through the relay as well");
    }
}
static LOG_PACKETS: AtomicBool = AtomicBool::new(false);
static PARSE: OnceLock<usize> = OnceLock::new();

#[derive(Debug, Clone, Copy)]
struct Reply {
    observed: SocketAddrV4,
    advertise: SocketAddrV4,
    relayed: bool,
    /// The server still checks that the router's forward lets others in (J1): the address
    /// may turn into a relay address, so the game isn't given it yet.
    reach_pending: bool,
    relay_ip: Ipv4Addr,
    relay_ports: (u16, u16),
}

#[derive(Debug, Default)]
struct State {
    mode: Option<NatMode>,
    name: String,
    server: Option<SocketAddrV4>,
    second: Option<SocketAddrV4>,
    reply: Option<Reply>,
    first_reply_at: Option<Instant>,
    second_observed: Option<SocketAddrV4>,
    symmetric: bool,
    mapping: Option<SocketAddrV4>,
    last_probe: Option<Instant>,
    nonce: u32,
    told_game: Option<SocketAddrV4>,
    echo_requests: u32,
    /// The fall back to the game's own echo was said (once per registration).
    echo_fallback_said: bool,
    /// When the game first asked the server for its address itself ([`server_echo_held`]).
    echo_fallback_at: Option<Instant>,
    /// The server's answer to it was held back (said once).
    server_echo_held_said: bool,
    /// The last reach check that got through to the Storm socket (J1): its nonce goes back to
    /// the helper in each probe, proof the port mapping lets others in.
    reach_seen: Option<u32>,
    /// On Automatic, the launcher said this network needs the relay (J4): asked for from the
    /// first probe.
    start_relayed: bool,
    /// When the server first said it checks the router's forward (J1, [`Reply::reach_pending`]).
    reach_pending_since: Option<Instant>,
    /// The ticket for our name, from signing in (zeros: none yet).
    ticket: nat_proto::Ticket,
    /// The last cookie the server gave us, echoed in the next probe.
    cookie: nat_proto::Cookie,
    /// Our registration's tag: relayed data carries it both ways.
    tag: nat_proto::Tag,
    /// Nonces of recent probes: only replies to these are believed.
    sent: [u32; 4],
    /// The helper's last answer, and whether its silence since was said (the server's
    /// admins see these lines: a game the relay stops knowing can't be joined).
    last_answer: Option<Instant>,
    /// The helper's first answer since this game last registered from scratch: the game
    /// waiting for its address gives the helper [`TUNNEL_AFTER_ANSWERED`] from it.
    first_answer: Option<Instant>,
    silence_said: bool,
    /// When the first probe since the Storm socket was bound went (silence before any answer).
    probing_since: Option<Instant>,
    /// The helper's traffic was moved to the tunnel ([`TUNNEL_AFTER_FIRST`]); once a session.
    tunnel_fallback_tried: bool,
    /// Whether sending the probes failed (said once until they go again).
    send_failing: bool,
    /// The round trip to the server (see [`round_trip`]), and when it was last measured.
    rtt_ms: Option<u16>,
    rtt_at: Option<Instant>,
    /// The last [`LOSS_WINDOW`] measurements' pings: (sent, answered) each (0.5.7's R11).
    pings: std::collections::VecDeque<(u8, u8)>,
    /// When the game signed in (took its ticket), and when the helper last forgot this game:
    /// registering normally takes a second, so only after [`GRACE`] from either is not being
    /// registered a problem.
    signed_in_at: Option<Instant>,
    lost_at: Option<Instant>,
    /// The relay isn't the game server's own (`networking.nat_host`): its ticket comes from
    /// showing it the relay pass from signing in, not from the sign-in itself.
    use_pass: bool,
    /// The relay pass from signing in (day, signature), and the nonces of the last times it
    /// was shown, while the relay hasn't answered with a ticket: the answer to any of them is
    /// taken. Only the very last was, and the pass is shown every 500 ms: a relay further than
    /// that (a round trip of 511 ms from a Toronto VPN to Sydney, the gamebox, 2026-11-07)
    /// always answered a showing already replaced, so its ticket was thrown away until a round
    /// trip happened to be quicker (3 to 22 s): the game, asking for its address meanwhile,
    /// advertised one nobody reaches, and every join to its match failed.
    pass: Option<(u32, [u8; 64])>,
    pass_sent: [u32; PASS_NONCES],
}

/// How many showings of the relay pass an answer may be to: 4 s of them, every 500 ms.
const PASS_NONCES: usize = 8;

static STATE: Mutex<State> = Mutex::new(State {
    mode: None,
    name: String::new(),
    server: None,
    second: None,
    reply: None,
    first_reply_at: None,
    second_observed: None,
    symmetric: false,
    mapping: None,
    last_probe: None,
    nonce: 0,
    told_game: None,
    echo_requests: 0,
    echo_fallback_said: false,
    echo_fallback_at: None,
    server_echo_held_said: false,
    reach_seen: None,
    start_relayed: false,
    reach_pending_since: None,
    ticket: [0; 16],
    cookie: [0; 16],
    tag: [0; 8],
    sent: [0; 4],
    last_answer: None,
    first_answer: None,
    silence_said: false,
    probing_since: None,
    tunnel_fallback_tried: false,
    send_failing: false,
    rtt_ms: None,
    rtt_at: None,
    pings: std::collections::VecDeque::new(),
    signed_in_at: None,
    lost_at: None,
    use_pass: false,
    pass: None,
    pass_sent: [0; PASS_NONCES],
});

/// The helper not answering this long (three keepalives) is worth a line: it forgets a game
/// after 90 s without a probe.
const SILENCE: Duration = Duration::from_secs(60);
/// The helper never heard this game this long after its first probe, or stopped hearing it this
/// long after an answer (two and a half keepalives): its traffic goes through the server's
/// tunnel over HTTPS from then on ([`crate::tunnel::start_helper`]), if the server has one. The
/// game signed in over UDP, so that works; what doesn't is the helper's port. A Windows PC
/// whose router forwarded 13000 to it while another PC behind the router already went out from
/// public 13000 got nothing through to the helper, with that forward, another, or none
/// (2026-11-15).
const TUNNEL_AFTER_FIRST: Duration = Duration::from_secs(20);
const TUNNEL_AFTER_LOST: Duration = Duration::from_secs(50);
/// Sooner while the game waits for its address: the game takes the first address it's given,
/// and only as an answer to its ask (about 2.5 s of asks, the server's answer held 10 s more),
/// so the helper has to register it through the tunnel by then. 1 s from the first ask while
/// the helper hasn't answered at all; once it has, 3 s from its first answer, as registering
/// takes a round trip or two more: a far relay (the matchmaking server in yto, ~200 ms from
/// NZ) took the relay pass and was 0.6 s from registering when the 1 s was up, and games
/// whose UDP worked went through the tunnel (2026-11-25).
const TUNNEL_AFTER_ASKED: Duration = Duration::from_millis(1000);
const TUNNEL_AFTER_ANSWERED: Duration = Duration::from_secs(3);

/// Whether the helper's silence moves its traffic to the tunnel now: `never_answered` for
/// `quiet` (since the first probe), or silent `quiet` since its last answer; `game_waiting`: the
/// game asked for its address, hasn't been given one, and the helper hasn't registered it
/// (`quiet` then since the first probe, or since the helper's first answer once it answered).
fn tunnel_due(quiet: Duration, never_answered: bool, game_waiting: bool) -> bool {
    let after = match (never_answered, game_waiting) {
        (true, true) => TUNNEL_AFTER_ASKED,
        (false, true) => TUNNEL_AFTER_ANSWERED,
        (true, false) => TUNNEL_AFTER_FIRST,
        (false, false) => TUNNEL_AFTER_LOST,
    };
    quiet >= after
}

/// How long a signed-in game may go unregistered before the player is told nobody can reach
/// them (it registers within a second or two when the helper's packets get through).
const GRACE: Duration = Duration::from_secs(30);

/// Why other players can't reach this game: their matches can't connect to it, nor its to
/// theirs through the relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unreachable {
    /// The server's name doesn't resolve.
    NoServer,
    /// Windows won't send the probes.
    CantSend,
    /// The helper never answered: something blocks UDP to it (a firewall).
    NoAnswer,
    /// The helper answered earlier and stopped: the relay (or this PC's connection) went away,
    /// not a firewall; the game registers again by itself when it's back (the gamebox stopped
    /// a relay mid-match, 2026-11-05: the warning blamed a firewall).
    StoppedAnswering,
    /// The helper answers but hasn't taken this game.
    NotRegistered,
}

/// Why other players can't reach this game, while they can't; None when they can, or when
/// it isn't online (no Storm socket, not signed in) or NAT traversal is off.
pub fn unreachable() -> Option<Unreachable> {
    unreachable_at(&state(), STORM_SOCKET.load(Ordering::Relaxed) != NO_SOCKET, Instant::now())
}

fn unreachable_at(st: &State, socket_open: bool, now: Instant) -> Option<Unreachable> {
    if st.mode.is_none_or(|m| m == NatMode::Off) || !socket_open || st.ticket == [0; 16] {
        return None;
    }
    let since = |t: Option<Instant>| t.map(|t| now.saturating_duration_since(t));
    let quiet = since(st.last_answer);
    if st.tag != [0; 8] {
        // Registered: until the helper stops answering (it forgets the game 30 s later).
        return quiet.is_some_and(|q| q >= SILENCE).then_some(Unreachable::StoppedAnswering);
    }
    let unregistered = since(st.signed_in_at.max(st.lost_at)).unwrap_or_default();
    if unregistered < GRACE {
        return None;
    }
    Some(if st.server.is_none() {
        Unreachable::NoServer
    } else if st.send_failing {
        Unreachable::CantSend
    } else if quiet.is_none() {
        Unreachable::NoAnswer
    } else if quiet.is_some_and(|q| q >= GRACE) {
        Unreachable::StoppedAnswering
    } else {
        Unreachable::NotRegistered
    })
}

/// Whether NAT traversal is off (LAN or VPN only): players elsewhere can't join this PC.
pub fn is_off() -> bool {
    state().mode == Some(NatMode::Off)
}

/// The NAT helper's port, for telling the player what to let through.
static HELPER_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(nat_proto::DEFAULT_PORT);

pub fn helper_port() -> u16 {
    HELPER_PORT.load(Ordering::Relaxed)
}

/// How long since the NAT helper last answered this game, if it ever did.
pub fn quiet_for() -> Option<Duration> {
    state().last_answer.map(|t| t.elapsed())
}

/// Takes the relay pass the network's matchmaking server gave at sign-in (4 bytes of day, 64
/// of signature): shown to a relay other than the server's own, for a ticket of its own.
pub fn set_pass(pass: &[u8]) {
    let (Some(day), Some(signature)) = (
        pass.get(..4).and_then(|d| <[u8; 4]>::try_from(d).ok()),
        pass.get(4..68).and_then(|s| <[u8; 64]>::try_from(s).ok()),
    ) else {
        return;
    };
    let pass = (u32::from_be_bytes(day), signature);
    let mut st = state();
    if st.use_pass && st.pass != Some(pass) {
        st.pass = Some(pass);
        // A ticket for the new pass: shown again at once.
        st.ticket = [0; 16];
        st.signed_in_at = Some(Instant::now());
        st.last_probe = None;
    }
}

/// Takes the ticket the server gave at sign-in (it names this account).
pub fn set_ticket(ticket: &[u8]) {
    if let Ok(ticket) = <nat_proto::Ticket>::try_from(ticket) {
        let mut st = state();
        // Another relay than the server's own takes the pass instead (see [`set_pass`]).
        if st.use_pass {
            return;
        }
        if st.ticket != ticket {
            st.ticket = ticket;
            st.signed_in_at = Some(Instant::now());
            // Register again with it.
            st.last_probe = None;
        }
    }
}

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The round trip to the relay (the NAT helper the game uses), last measured: the ping that
/// matters for play, since game traffic goes there (on a network with a matchmaking server,
/// the nearest relay, not the server players sign in to).
pub fn relay_ms() -> Option<u16> {
    state().rtt_ms
}

/// One line for the overlay: how other players reach this PC.
pub fn status() -> Option<String> {
    let st = state();
    let mode = st.mode?;
    if mode == NatMode::Off {
        return Some("Local address only (NAT traversal is off)".into());
    }
    let unreachable = unreachable_at(&st, STORM_SOCKET.load(Ordering::Relaxed) != NO_SOCKET, Instant::now());
    if let Some(why) = unreachable {
        return Some(
            match why {
                Unreachable::NoServer => "Nobody: the NAT helper (relay) can't be found",
                Unreachable::CantSend => "Nobody: this PC can't send to the NAT helper (relay)",
                Unreachable::NoAnswer => "Nobody: the NAT helper (relay) doesn't hear from this PC",
                Unreachable::StoppedAnswering => "Nobody: the NAT helper (relay) stopped answering",
                Unreachable::NotRegistered => "Nobody yet: the relay hasn't registered this game",
            }
            .into(),
        );
    }
    let Some(r) = st.reply else {
        return Some(
            if st.server.is_some() {
                "Asking the relay for this PC's public address..."
            } else {
                "The NAT helper (relay) isn't known"
            }
            .into(),
        );
    };
    let ping = st.rtt_ms.map(|ms| format!(" · {ms} ms to the relay")).unwrap_or_default();
    let line = if r.relayed && crate::tunnel::on() && hooks_config::get().is_some_and(|c| c.networking.api_via.is_some()) {
        // 0.5.5's SR: signed in through the relay, as the launcher said at start.
        format!("Through the relay ({}), signed in through it over HTTPS", r.advertise)
    } else if r.relayed && crate::tunnel::on() {
        // 0.5.2's T: said so (it's slower than usual), as the launcher does at start.
        // Blocked or chosen (Settings › Network): the hook can't tell, so neither is said.
        format!("Through the relay ({}), over HTTPS (slower than usual)", r.advertise)
    } else if r.relayed {
        format!("Through the relay ({})", r.advertise)
    } else if st.mapping.is_some_and(|m| m == r.advertise) {
        format!("Direct, router port opened ({})", r.advertise)
    } else if nat_proto::is_private(*r.advertise.ip()) {
        format!("Direct, local network ({})", r.advertise)
    } else {
        // No port opened on the router: other players may not get through to this PC,
        // which only shows when someone tries to join a match it hosts.
        format!(
            "Direct, no router port open ({}){}: others may not be able to join you",
            r.advertise,
            if st.symmetric { ", strict NAT" } else { "" }
        )
    };
    Some(line + &ping)
}

/// The router's port mapping for the Storm port, from `portmap`.
pub(crate) fn set_mapping(mapping: Option<SocketAddrV4>) {
    let mut st = state();
    if st.mapping != mapping {
        st.mapping = mapping;
        // Tell the helper straight away.
        st.last_probe = None;
    }
}

/// Writes `addr` as the SOCKADDR_IN at `sa` (its length at `len`, which says how much room).
fn write_addr(addr: SocketAddrV4, sa: *mut u8, len: *mut i32) {
    let bytes = sockaddr(addr);
    unsafe {
        let room = usize::try_from(*len).unwrap_or(0);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), sa, bytes.len().min(room));
        *len = bytes.len() as i32;
    }
}

/// The tunnel's first message (0.5.2's T): a probe naming this player, with the NAT ticket and
/// signed with the session key, as a registering probe is. None before the game has a ticket.
pub(crate) fn tunnel_proof() -> Option<Vec<u8>> {
    let st = state();
    if st.name.is_empty() {
        return None;
    }
    // At a relay that never heard this game, no ticket yet: the relay pass it would have shown
    // it, signed with the session key, as a present is.
    if st.ticket == [0; 16] {
        let (day, signature) = st.pass?;
        let nonce = rand::random::<u32>() | 1;
        let mut present = Message::TicketPresent {
            nonce,
            name: st.name.clone(),
            day,
            signature,
        }
        .encode();
        let key = session_key();
        nat_proto::add_key(&mut present, &key.public_key(), &key.sign_bytes(&nat_proto::present_message(nonce, &st.name, day)));
        return Some(present);
    }
    let nonce = rand::random::<u32>() | 1;
    let cookie = [0u8; 16];
    let mut data = Message::Probe {
        flags: 0,
        nonce,
        mapping: None,
        name: st.name.clone(),
        ticket: st.ticket,
        cookie,
        rtt_ms: None,
        reach: None,
        loss: None,
    }
    .encode();
    let key = session_key();
    nat_proto::add_key(&mut data, &key.public_key(), &key.sign_bytes(&nat_proto::probe_message(nonce, &cookie, &st.name)));
    Some(data)
}

fn read_addr(sa: *const u8) -> Option<SocketAddrV4> {
    if sa.is_null() {
        return None;
    }
    // SOCKADDR_IN: family (u16, native), port (big-endian), address, zero.
    let bytes = unsafe { std::slice::from_raw_parts(sa, 8) };
    if u16::from_ne_bytes([bytes[0], bytes[1]]) != AF_INET {
        return None;
    }
    Some(SocketAddrV4::new(
        Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7]),
        u16::from_be_bytes([bytes[2], bytes[3]]),
    ))
}

fn sockaddr(addr: SocketAddrV4) -> [u8; 16] {
    let mut sa = [0u8; 16];
    sa[0..2].copy_from_slice(&AF_INET.to_ne_bytes());
    sa[2..4].copy_from_slice(&addr.port().to_be_bytes());
    sa[4..8].copy_from_slice(&addr.ip().octets());
    sa
}

/// Where socket `s` reaches the tunnel's forwarder for `dest` (0.5.2's T), if `dest` is one of
/// the server's services: the forwarder's port at the address `s` is bound to, or 127.0.0.1 for
/// a socket bound to any. A socket bound to the LAN address can't reach 127.0.0.1 everywhere
/// (Linux drops it as a martian; the gamebox, 2026-11-15), and the forwarder listens on all.
fn tunnel_target(s: usize, dest: SocketAddrV4) -> Option<SocketAddrV4> {
    let local = crate::tunnel::redirect(dest)?;
    let mut sa = [0u8; 16];
    let mut len = sa.len() as i32;
    // SAFETY: getsockname writes at most `len` bytes of the socket's address into `sa`.
    let bound = unsafe { windows::Win32::Networking::WinSock::getsockname(windows::Win32::Networking::WinSock::SOCKET(s), sa.as_mut_ptr().cast(), &mut len) } == 0;
    let bound = bound.then(|| read_addr(sa.as_ptr())).flatten();
    // The tunnel's own socket to the relay (the tunnel over UDP, 0.5.8): its datagrams are the
    // tunnel, and go as they are (redirected, its open went down the WebSocket tunnel instead).
    if bound.is_some_and(|a| crate::tunnel::own_socket(a.port())) {
        return None;
    }
    let ip = bound.map(|a| *a.ip()).filter(|ip| !ip.is_unspecified());
    Some(ip.map_or(local, |ip| SocketAddrV4::new(ip, local.port())))
}

fn send_raw(socket: usize, data: &[u8], to: SocketAddrV4) -> i32 {
    // Through the tunnel when it's on (0.5.2's T): to the helper's forwarder.
    let to = tunnel_target(socket, to).unwrap_or(to);
    let sa = sockaddr(to);
    unsafe { SendToHook.call(socket, data.as_ptr(), data.len() as i32, 0, sa.as_ptr(), sa.len() as i32) }
}

fn is_relay_address(r: &Reply, addr: SocketAddrV4) -> bool {
    (*addr.ip() == r.relay_ip && (r.relay_ports.0..=r.relay_ports.1).contains(&addr.port()))
        || NETWORK_RELAYS
            .get()
            .is_some_and(|relays| relays.iter().any(|(ip, first, last)| addr.ip() == ip && (*first..=*last).contains(&addr.port())))
}

/// The network's other relays' ranges (`networking.relays`): a player relayed at one is reached
/// through this game's own relay, which forwards to theirs (global matchmaking).
static NETWORK_RELAYS: OnceLock<Vec<(Ipv4Addr, u16, u16)>> = OnceLock::new();

/// The launcher's round trip to each relay at this start (`networking.relay_pings`).
static RELAY_PINGS: OnceLock<Vec<(String, u32)>> = OnceLock::new();

/// The launcher's pings to the network's relays, as (id, ms), for the sign-in.
pub fn relay_pings() -> &'static [(String, u32)] {
    RELAY_PINGS.get().map_or(&[], Vec::as_slice)
}

/// "id:ms" as the launcher writes it.
fn relay_ping(text: &str) -> Option<(String, u32)> {
    let (id, ms) = text.rsplit_once(':')?;
    Some((id.to_string(), ms.parse().ok()?)).filter(|(id, _)| !id.is_empty())
}

/// When the server's list of relays is asked for, from the game's start, until it answers.
const RELAYS_ASKED_AT: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(90),
    Duration::from_secs(300),
];

/// The network's relays from the server (its `/api/info`), when the launcher gave none: set once
/// it answers with JSON (an older server, or one that isn't a network's matchmaking server,
/// offers none: nothing changes; a captive portal's HTML or a cut-off body isn't an answer and
/// is tried again). A few tries, far apart: never a loop at the server.
fn relays_from_server() {
    let started = Instant::now();
    for at in RELAYS_ASKED_AT {
        std::thread::sleep(at.saturating_sub(started.elapsed()));
        let Some(relays) = crate::community::offered_relays() else {
            continue;
        };
        if !relays.is_empty() {
            info!("NAT: {} relays on the network (from the server); players at them are reached through ours", relays.len());
            let _ = NETWORK_RELAYS.set(relays);
        }
        return;
    }
    warn!("NAT: the server's list of relays never came; players relayed elsewhere may be out of reach");
}

/// "IP:first-last" as a relay's range.
fn relay_range(text: &str) -> Option<(Ipv4Addr, u16, u16)> {
    let (ip, ports) = text.split_once(':')?;
    let (first, last) = ports.split_once('-')?;
    let (first, last) = (first.parse().ok()?, last.parse().ok()?);
    (first > 0 && first <= last).then_some((ip.parse().ok()?, first, last))
}

fn to_hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

thread_local! {
    static WRAP: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(2048));
}

/// The port the game binds its connection to the servers on (Quazal: sign-in, the secure
/// service), the same on every PC.
const SERVER_SOCKET_PORT: u16 = 3074;

/// Said once: the server socket's port was left to the system.
static SERVER_PORT_FREED: AtomicBool = AtomicBool::new(false);

/// The game's server socket on a port the system picks, not 3074 (unless `FixedServerPort`):
/// two PCs behind one router, both from 3074 to the same server, and some routers drop the
/// second's packets rather than give it another port: its sign-in got through, its secure
/// connection never arrived ("the service is unavailable"; the gamebox beside a Windows PC,
/// 2026-11-07). The server answers whatever address and port its packets come from, so
/// nothing needs 3074. Bound as asked if the system's port can't be had.
fn bind_server_socket(s: usize, namelen: i32, addr: SocketAddrV4) -> Option<i32> {
    if addr.port() != SERVER_SOCKET_PORT || namelen < 16 || crate::config::get().is_some_and(|c| c.networking.fixed_server_port) {
        return None;
    }
    let any = sockaddr(SocketAddrV4::new(*addr.ip(), 0));
    let res = unsafe { BindHook.call(s, any.as_ptr(), 16) };
    if res != 0 {
        warn!("NAT: the server socket couldn't take a port of the system's; on {addr} as the game asked");
        return None;
    }
    if !SERVER_PORT_FREED.swap(true, Ordering::Relaxed) {
        info!("NAT: the game's server socket is on a port the system picks, not {SERVER_SOCKET_PORT} (another PC behind the same router may use it)");
    }
    Some(res)
}

fn bind(s: usize, name: *const u8, namelen: i32) -> i32 {
    // An address the game binds to is this PC's (the tunnel's forwarders take datagrams only
    // from those).
    if let Some(addr) = read_addr(name) {
        crate::tunnel::own_address(*addr.ip());
    }
    if let Some(res) = read_addr(name).and_then(|addr| bind_server_socket(s, namelen, addr)) {
        return res;
    }
    let res = unsafe { BindHook.call(s, name, namelen) };
    if res == 0 {
        if let Some(addr) = read_addr(name) {
            if addr.port() == nat_proto::STORM_PORT {
                let old = STORM_SOCKET.swap(s, Ordering::SeqCst);
                if old != s && old != NO_SOCKET {
                    // Kept, newest first: the oldest of five drops out.
                    let mut carry = old;
                    for slot in &OTHER_STORM_SOCKETS {
                        carry = slot.swap(carry, Ordering::SeqCst);
                        if carry == NO_SOCKET || carry == s {
                            break;
                        }
                    }
                }
                if old != s {
                    info!("NAT: Storm socket bound on {addr}");
                    {
                        let mut st = state();
                        st.reply = None;
                        st.first_reply_at = None;
                        st.second_observed = None;
                        st.symmetric = false;
                        st.last_probe = None;
                        // Online again: registering takes a moment, not a warning.
                        st.lost_at = Some(Instant::now());
                    }
                    storm_address_bound(*addr.ip());
                }
            }
        }
    }
    res
}

/// The address the game last bound its Storm socket to (this PC's address on its network).
static STORM_IP: Mutex<Option<Ipv4Addr>> = Mutex::new(None);

/// Whether binding the Storm socket on `now` after `before` means this PC changed networks
/// (Wi-Fi to a phone's hotspot, a VPN coming up). Binding on any address (0.0.0.0) says nothing
/// about the network, before or after.
fn storm_address_moved(before: Option<Ipv4Addr>, now: Ipv4Addr) -> bool {
    !now.is_unspecified() && before.is_some_and(|b| !b.is_unspecified() && b != now)
}

/// The game bound its Storm socket on `ip`: if that's another address than last time, the PC
/// changed networks mid-session, and every match it was in went with the old address (a player's
/// PC moved to another network twice in two days and their matches dropped, 2026-12-08 and 09;
/// the log only said the socket was bound again).
fn storm_address_bound(ip: Ipv4Addr) {
    let before = {
        let mut last = STORM_IP.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = *last;
        if !ip.is_unspecified() {
            *last = Some(ip);
        }
        before
    };
    if !storm_address_moved(before, ip) {
        return;
    }
    let before = before.unwrap_or(Ipv4Addr::UNSPECIFIED);
    warn!("NAT: the Storm socket moved from {before} to {ip}: this PC changed networks, and matches in progress on the old one are lost");
    crate::community::tell(
        "Your network changed",
        "This PC moved to another network (Wi-Fi, a hotspot or a VPN), so any match you were in was lost. Host or join again. If others can't reach you, restart the game so the launcher picks the new network.",
    );
}

/// The game closes its Storm socket when it goes offline (no party left: back to the main
/// menu) and when it quits, and binds a new one when it goes online again. Tell the helper
/// it's gone, so the server forgets the registration quietly (not as a game it lost), and
/// stop probing: nobody can join a game that's offline, and that's nothing to warn about.
fn closesocket(s: usize) -> i32 {
    if s != NO_SOCKET && is_storm_socket(s) {
        // Held until the socket is closed: the probing worker checks the socket and sends
        // under it, so it never sends on a closed one (whose handle Windows may already have
        // given to another socket), nor a probe after the Bye.
        let _sending = SEND_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        storm_socket_closing(s);
        return unsafe { CloseSocketHook.call(s) };
    }
    unsafe { CloseSocketHook.call(s) }
}

/// Taken to check the Storm socket and send on it (the worker), and to close it.
static SEND_LOCK: Mutex<()> = Mutex::new(());

fn storm_socket_closing(s: usize) {
    for slot in &OTHER_STORM_SOCKETS {
        let _ = slot.compare_exchange(s, NO_SOCKET, Ordering::SeqCst, Ordering::SeqCst);
    }
    if STORM_SOCKET.load(Ordering::SeqCst) != s {
        return;
    }
    // While it's still open: from the address the helper knows, with the tag it gave.
    let bye = {
        let st = state();
        st.server.filter(|_| st.tag != [0; 8]).map(|server| (server, Message::Bye { tag: st.tag }.encode()))
    };
    if let Some((server, data)) = bye {
        send_raw(s, &data, server);
    }
    drop_storm_socket(s);
}

/// `s`, the Storm socket, is gone: the game's other one (should it keep it) carries on,
/// registering anew; else it's offline. Nothing if `s` isn't the Storm socket (any more).
fn drop_storm_socket(s: usize) {
    let mut st = state();
    if STORM_SOCKET.load(Ordering::SeqCst) != s {
        return;
    }
    let next = OTHER_STORM_SOCKETS.iter().map(|o| o.swap(NO_SOCKET, Ordering::SeqCst)).find(|o| *o != NO_SOCKET);
    STORM_SOCKET.store(next.unwrap_or(NO_SOCKET), Ordering::SeqCst);
    if next.is_none() && st.reply.is_some() {
        info!("NAT: the game closed its Storm socket (offline until it goes online again)");
    }
    forget_registration(&mut st);
}

/// Back to before the helper first answered: the next socket registers from scratch.
fn forget_registration(st: &mut State) {
    st.reply = None;
    st.reach_pending_since = None;
    st.first_reply_at = None;
    st.second_observed = None;
    st.symmetric = false;
    st.last_probe = None;
    st.tag = [0; 8];
    st.last_answer = None;
    st.first_answer = None;
    st.probing_since = None;
    st.silence_said = false;
    st.send_failing = false;
    st.told_game = None;
    st.echo_requests = 0;
    st.echo_fallback_said = false;
    st.echo_fallback_at = None;
    st.server_echo_held_said = false;
    st.lost_at = Some(Instant::now());
}

fn sendto(s: usize, buf: *const u8, len: i32, flags: i32, to: *const u8, tolen: i32) -> i32 {
    // The tunnel (0.5.2's T): what any of the game's sockets sends to one of the server's UDP
    // services goes to that service's forwarder on 127.0.0.1, which carries it over HTTPS.
    if let Some(local) = read_addr(to).and_then(|d| tunnel_target(s, d)) {
        let sa = sockaddr(local);
        return unsafe { SendToHook.call(s, buf, len, flags, sa.as_ptr(), sa.len() as i32) };
    }
    if is_storm_socket(s) && !buf.is_null() && len > 0 {
        let data = unsafe { std::slice::from_raw_parts(buf, len as usize) };
        let dest = read_addr(to);
        if LOG_PACKETS.load(Ordering::Relaxed) {
            info!("sendto {dest:?}: {}", to_hex(data));
        }
        if let Some(dest) = dest {
            crate::net_capture::packet(true, false, dest, data);
            // A private address is a player on this network (the game picks a peer's local
            // address when it shares our public one: two players in one house). Sent straight
            // there: the relay can't reach it ("nobody's address"), and that join failed with
            // "the host is using a different game version" (the gamebox, 2026-11-05).
            let relay = {
                let st = state();
                match (st.reply, st.server) {
                    (Some(r), Some(server)) if dest != server && !nat_proto::is_private(*dest.ip()) && (r.relayed || is_relay_address(&r, dest)) => Some((server, st.tag)),
                    _ => None,
                }
            };
            if let Some((server, tag)) = relay {
                note_other_socket(s);
                if data.len() > nat_proto::MAX_PAYLOAD {
                    // Dropped, not sent directly: that would give away the address the relay
                    // hides.
                    warn!("NAT: a {}-byte game packet is too big for the relay; dropped", data.len());
                    return len;
                }
                let res = WRAP.with(|w| {
                    let mut w = w.borrow_mut();
                    nat_proto::encode_data_to(&mut w, tag, dest, data);
                    send_raw(s, &w, server)
                });
                return if res < 0 { res } else { len };
            }
        }
    }
    unsafe { SendToHook.call(s, buf, len, flags, to, tolen) }
}

/// The longest relayed packet: the largest game packet and the relay's header.
const WRAPPED_MAX: usize = nat_proto::MAX_PAYLOAD + nat_proto::DATA_OVERHEAD;

/// Copies a received packet into the game's buffer of `len` bytes as Winsock
/// would: one that doesn't fit is cut short, and the receive fails with
/// WSAEMSGSIZE.
fn hand_over(packet: &[u8], buf: *mut u8, len: i32) -> i32 {
    const WSAEMSGSIZE: i32 = 10040;
    let room = usize::try_from(len).unwrap_or(0);
    unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), buf, packet.len().min(room)) };
    if packet.len() > room {
        unsafe { windows::Win32::Networking::WinSock::WSASetLastError(WSAEMSGSIZE) };
        return -1;
    }
    packet.len() as i32
}

fn recvfrom(s: usize, buf: *mut u8, len: i32, flags: i32, from: *mut u8, fromlen: *mut i32) -> i32 {
    // A peek leaves the packet queued; consuming NAT messages then would
    // loop on the same one.
    const MSG_PEEK: i32 = 2;
    if is_storm_socket(s) {
        retell_address();
    }
    if !is_storm_socket(s) || buf.is_null() || flags & MSG_PEEK != 0 {
        // The server's answer to the game's address ask, held back on this socket (not the
        // match socket: where it comes without the tunnel, the Surface, 16 Nov 2026).
        if !buf.is_null() && flags & MSG_PEEK == 0 {
            if let Some((answer, sender)) = held_echo_ready(s) {
                if !from.is_null() && !fromlen.is_null() {
                    write_addr(sender, from, fromlen);
                }
                return hand_over(&answer, buf, len);
            }
        }
        let n = unsafe { RecvFromHook.call(s, buf, len, flags, from, fromlen) };
        if n > 0 && !buf.is_null() && flags & MSG_PEEK == 0 {
            let data = unsafe { std::slice::from_raw_parts(buf, n as usize) };
            if is_address_answer(data) {
                note_answer_socket(s, "recvfrom");
                if server_echo_held(data) {
                    if let Some(sender) = (!from.is_null()).then(|| read_addr(from)).flatten() {
                        hold_echo(data, sender, s);
                        // Nothing for the game yet, as from a socket with nothing waiting.
                        unsafe { windows::Win32::Networking::WinSock::WSASetLastError(windows::Win32::Networking::WinSock::WSAEWOULDBLOCK.0) };
                        return -1;
                    }
                }
            }
        }
        // The tunnel: a reply from a forwarder is shown as from the server's service.
        if n > 0 && crate::tunnel::on() && !from.is_null() && !fromlen.is_null() {
            if let Some(server) = read_addr(from).and_then(crate::tunnel::from_forwarder) {
                write_addr(server, from, fromlen);
            }
        }
        return n;
    }
    // The sender is needed to trust NAT messages, even if the game doesn't
    // ask for it.
    let mut own_from = [0u8; 16];
    let mut own_len = own_from.len() as i32;
    let (from_ptr, len_ptr) = if from.is_null() || fromlen.is_null() {
        (own_from.as_mut_ptr(), &mut own_len as *mut i32)
    } else {
        (from, fromlen)
    };
    // The server's answer to the game's address ask, held back until the helper registered this
    // game: handed over now with the helper's address in it (or as it was, after a while).
    if let Some((answer, sender)) = held_echo_ready(s) {
        write_addr(sender, from_ptr, len_ptr);
        return hand_over(&answer, buf, len);
    }
    // A relayed packet is longer than the game packet inside it: into a buffer
    // only big enough for the game packet it wouldn't fit. Received here then,
    // and handed over as the game's own receive would.
    let small = usize::try_from(len).map_or(true, |l| l < WRAPPED_MAX);
    let mut scratch = [0u8; WRAPPED_MAX];
    let (into, into_len) = if small { (scratch.as_mut_ptr(), WRAPPED_MAX as i32) } else { (buf, len) };
    loop {
        let n = unsafe { RecvFromHook.call(s, into, into_len, flags, from_ptr, len_ptr) };
        if n <= 0 {
            return n;
        }
        let data = unsafe { std::slice::from_raw_parts_mut(into, n as usize) };
        let mut sender = read_addr(from_ptr);
        // The tunnel: a forwarder's datagram is the server's service's.
        if let Some(server) = sender.and_then(crate::tunnel::from_forwarder) {
            write_addr(server, from_ptr, len_ptr);
            sender = Some(server);
        }
        if is_address_answer(data) {
            note_answer_socket(s, "recvfrom (match socket)");
        }
        if server_echo_held(data) {
            if let Some(sender) = sender {
                hold_echo(data, sender, s);
            }
            continue;
        }
        if !nat_proto::is_nat_message(data) {
            if LOG_PACKETS.load(Ordering::Relaxed) {
                info!("recvfrom {sender:?}: {}", to_hex(data));
            }
            if let Some(sender) = sender {
                crate::net_capture::packet(false, false, sender, data);
            }
            return if small { hand_over(data, buf, len) } else { n };
        }
        // A reach check (J1), sent from another relay or the helper's second port to see whether
        // the port mapping lets others in: never to the game, never answered to its sender; its
        // nonce goes back to our own helper in the next probe (only the helper's own nonce counts).
        if let Some(Message::Reach { nonce }) = Message::decode(data) {
            let mut st = state();
            if st.reach_seen != Some(nonce) {
                st.reach_seen = Some(nonce);
                st.last_probe = None;
            }
            continue;
        }
        let (server, second) = {
            let st = state();
            (st.server, st.second)
        };
        if sender.is_none() || (sender != server && sender != second) {
            // Not from our server: never let it reach the game.
            continue;
        }
        if let Some((tag, relayed_from, offset)) = nat_proto::data_from(data) {
            // Only from the server, with our registration's tag: anyone can forge a source
            // address, not the tag.
            if sender != server || state().tag != tag || tag == [0; 8] {
                continue;
            }
            let payload = data.len() - offset;
            if LOG_PACKETS.load(Ordering::Relaxed) {
                info!("recvfrom {relayed_from} (relayed): {}", to_hex(&data[offset..]));
            }
            crate::net_capture::packet(false, true, relayed_from, &data[offset..]);
            let n = if small {
                hand_over(&data[offset..], buf, len)
            } else {
                data.copy_within(offset.., 0);
                payload as i32
            };
            if !from.is_null() && !fromlen.is_null() {
                let sa = sockaddr(relayed_from);
                unsafe {
                    std::ptr::copy_nonoverlapping(sa.as_ptr(), from, sa.len().min(*fromlen as usize));
                    *fromlen = sa.len() as i32;
                }
            }
            return n;
        }
        if let Some(Message::TicketGrant { nonce, ticket }) = Message::decode(data) {
            let mut st = state();
            // Only an answer to one of our own recent showings of the pass, from the helper.
            if st.use_pass && nonce != 0 && st.pass_sent.contains(&nonce) && sender.is_some() && sender == st.server {
                info!("NAT: the relay took the relay pass; registering");
                st.pass_sent = [0; PASS_NONCES];
                st.ticket = ticket;
                st.last_answer = Some(Instant::now());
                st.first_answer.get_or_insert(Instant::now());
                st.last_probe = None;
            }
            continue;
        }
        if let Some(Message::ProbeReply {
            nonce,
            observed,
            advertise,
            flags,
            relay_ip,
            relay_ports,
            cookie,
            tag,
        }) = Message::decode(data)
        {
            {
                let mut st = state();
                // Only answers to our own recent probes.
                if nonce == 0 || !st.sent.contains(&nonce) {
                    continue;
                }
                if st.silence_said {
                    let quiet = st.last_answer.map_or(0, |t| t.elapsed().as_secs());
                    info!("NAT: the NAT helper answers again (after {quiet} s)");
                    st.silence_said = false;
                }
                st.last_answer = Some(Instant::now());
                st.first_answer.get_or_insert(Instant::now());
                // Another PC behind this router is registered from this address and port: our
                // forward collides with it (J7). Not registered; the forward moves to another port.
                if flags & reply_flags::PORT_TAKEN != 0 {
                    drop(st);
                    super::portmap::port_taken();
                    continue;
                }
                if sender != second {
                    if tag == [0; 8] {
                        if st.tag != [0; 8] {
                            info!("NAT: the NAT helper no longer knows this game; registering again");
                            st.tag = [0; 8];
                            st.lost_at = Some(Instant::now());
                        }
                        // Not registered yet: come back at once with the cookie.
                        if cookie != [0; 16] && st.ticket != [0; 16] {
                            st.cookie = cookie;
                            st.last_probe = None;
                        }
                        continue;
                    }
                    st.cookie = cookie;
                    st.tag = tag;
                }
            }
            on_reply(sender == second, observed, advertise, flags, relay_ip, relay_ports);
        }
    }
}

fn on_reply(from_second: bool, observed: SocketAddrV4, advertise: SocketAddrV4, flags: u8, relay_ip: Ipv4Addr, relay_ports: (u16, u16)) {
    let mut st = state();
    if from_second {
        if st.second_observed.is_none() {
            st.second_observed = Some(observed);
            if let Some(r) = st.reply {
                if r.observed.port() != observed.port() && !st.symmetric {
                    info!("NAT: the router gives each destination its own port ({} vs {observed}): asking for the relay", r.observed);
                    st.symmetric = true;
                    st.last_probe = None;
                }
            }
        }
        return;
    }
    let reply = Reply {
        observed,
        advertise,
        relayed: flags & reply_flags::RELAYED != 0,
        reach_pending: flags & reply_flags::REACH_PENDING != 0,
        relay_ip,
        relay_ports,
    };
    if reply.reach_pending && st.reach_pending_since.is_none() {
        info!("NAT: the server checks that the router's forward lets others in; the game's address waits for it");
        st.reach_pending_since = Some(Instant::now());
    }
    let changed = st
        .reply
        .is_none_or(|r| r.advertise != reply.advertise || r.relayed != reply.relayed || r.reach_pending != reply.reach_pending);
    if st.first_reply_at.is_none() {
        st.first_reply_at = Some(Instant::now());
    }
    if let (Some(second), false) = (st.second_observed, st.symmetric) {
        if second.port() != observed.port() {
            st.symmetric = true;
            st.last_probe = None;
        }
    }
    st.reply = Some(reply);
    if changed {
        info!(
            "NAT: this PC is {observed} to the server; advertising {advertise}{}",
            if reply.relayed { " (through the relay)" } else { "" }
        );
        // Told another address before, or the game took the server's own answer: told again.
        if st.told_game.is_some_and(|t| t != advertise) || (st.told_game.is_none() && st.echo_fallback_said) {
            info!("NAT: the game's address was {:?} until now; it's told {advertise} on its next read", st.told_game);
            RETELL.store(true, Ordering::SeqCst);
        }
    }
    // Settled: what it found goes to the launcher, for this network (J4).
    let found = (!reply.reach_pending).then(|| reach_found(&st, reply)).flatten();
    drop(st);
    if let Some(found) = found {
        write_reach_found(found);
    }
}

/// What the game found about reaching this PC (J4), from a settled answer: None when it says
/// nothing new (the relay was asked for: by the player, or by the launcher from before).
fn reach_found(st: &State, reply: Reply) -> Option<hooks_config::ReachFound> {
    if st.mode != Some(NatMode::Auto) || (reply.relayed && st.start_relayed) {
        return None;
    }
    let why = if !reply.relayed {
        "reached directly"
    } else if st.symmetric {
        "the router gives each destination its own port (strict NAT)"
    } else if st.mapping.is_some() {
        "the router's forward lets nothing in (a firewall on this PC, or a second router)"
    } else {
        "the router doesn't forward the game's port (UPnP and NAT-PMP off, or none)"
    };
    Some(hooks_config::ReachFound {
        at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or_default()),
        public: reply.observed.ip().to_string(),
        relayed: reply.relayed,
        why: why.into(),
    })
}

/// Writes `found` beside the game's settings, once per change (the launcher reads it).
fn write_reach_found(found: hooks_config::ReachFound) {
    static LAST: Mutex<Option<(bool, String, String)>> = Mutex::new(None);
    let key = (found.relayed, found.why.clone(), found.public.clone());
    {
        let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.as_ref() == Some(&key) {
            return;
        }
        *last = Some(key);
    }
    let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf)) else {
        return;
    };
    match serde_json::to_string(&found) {
        Ok(text) => match std::fs::write(dir.join(hooks_config::REACH_FILE), text) {
            Ok(()) => info!("NAT: for the launcher: {}", found.why),
            Err(e) => warn!("NAT: couldn't keep what this network allows for the launcher: {e}"),
        },
        Err(e) => warn!("NAT: couldn't keep what this network allows for the launcher: {e}"),
    }
}

/// The address to give the game, once the helper answered and the check
/// for a symmetric NAT is done (or took too long).
fn ready_address(st: &State) -> Option<SocketAddrV4> {
    let r = st.reply?;
    // No second port to hear from (through the tunnel, which carries the helper's own port
    // only): nothing to wait for.
    let detect_done = st.second.is_none() || st.second_observed.is_some() || st.symmetric || st.first_reply_at.is_some_and(|t| t.elapsed() > DETECT_WAIT);
    // The forward still being checked (J1): the address may yet be the relay's. The game keeps
    // the first address it's given, so it waits (the server gives up on the check after 1.2 s).
    if r.reach_pending && !r.relayed && st.reach_pending_since.is_none_or(|t| t.elapsed() < REACH_HOLD) {
        return None;
    }
    // A symmetric NAT waits for the relay address.
    if st.symmetric && !r.relayed && st.mode != Some(NatMode::Off) && st.last_probe.is_none_or(|t| t.elapsed() < Duration::from_secs(3)) {
        return None;
    }
    detect_done.then_some(r.advertise)
}

/// The game's NAT engine, as its last address ask gave it ([`echo_send`]): where a later
/// address is told ([`retell_address`]).
static ENGINE: AtomicUsize = AtomicUsize::new(0);
/// The game's address changed after it was told one, or after it asked the server itself: it's
/// told again on the game's next read of its match socket ([`retell_address`]).
static RETELL: AtomicBool = AtomicBool::new(false);

/// Tells the game `address` through its own NAT reply parser, as an answer to its address ask.
fn tell_game(engine: *mut c_void, parse: usize, address: SocketAddrV4) {
    // The reply the game's NAT echo expects: type 2, then the station URL.
    let mut msg = vec![2u8];
    msg.extend_from_slice(nat_proto::station_url(address).as_bytes());
    msg.push(0);
    // The sender's address object; only read for other message types.
    let mut sender = [0u8; 0x100];
    unsafe {
        let parse: ParseFn = std::mem::transmute(parse);
        parse(engine, sender.as_mut_ptr().cast(), msg.as_ptr(), msg.len() as u32);
    }
}

/// How long the server's own answer to the game's address ask is held back while the helper
/// hasn't registered the game; one held that long is handed over as it was.
const SERVER_ECHO_HOLD: Duration = Duration::from_secs(15);
/// How long the game's address waits for the server's check of the router's forward (J1): the
/// server gives up on it after 1.2 s and relays the player; past this the address goes as it is.
const REACH_HOLD: Duration = Duration::from_secs(6);

/// The server's last answer to the game's address ask held back ([`server_echo_held`]): the
/// packet, its sender, and when.
static HELD_ECHO: Mutex<Option<(Vec<u8>, SocketAddrV4, Instant, usize)>> = Mutex::new(None);

/// Keeps the server's answer `data` from `sender`, read on socket `s`, from the game for now:
/// the latest one, held from the first (the game asks again while it waits, and a hold started
/// anew by each answer ran 28 s, not 10: the desktop, 2026-11-15).
fn hold_echo(data: &[u8], sender: SocketAddrV4, s: usize) {
    let mut held = HELD_ECHO.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let since = held.as_ref().map_or_else(Instant::now, |(_, _, at, _)| *at);
    *held = Some((data.to_vec(), sender, since, s));
}

/// Whether `data` is the server's answer to the game's address ask.
fn is_address_answer(data: &[u8]) -> bool {
    const ANSWER: &[u8] = b"udp:/address=";
    data.len() < 512 && data.windows(ANSWER.len()).any(|w| w == ANSWER)
}

/// Says once which socket and call the server's address answer came on (it's held there).
fn note_answer_socket(s: usize, how: &str) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Ordering::SeqCst) {
        info!("NAT: the server's answer to the game's address ask comes on socket {s:#x} ({how})");
    }
}

/// The held answer to hand the game now: once the helper registered this game, with its address
/// written in (the game takes the first address it's given, and only as the answer to its ask:
/// told later, it kept its own; the gamebox, 2026-11-15); after [`SERVER_ECHO_HOLD`] as it was.
fn held_echo_ready(s: usize) -> Option<(Vec<u8>, SocketAddrV4)> {
    let mut held = HELD_ECHO.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_, _, at, on) = held.as_ref()?;
    if *on != s {
        return None;
    }
    let advertise = ready_address(&state());
    if advertise.is_none() && at.elapsed() < SERVER_ECHO_HOLD {
        return None;
    }
    let (answer, sender, _, _) = held.take()?;
    drop(held);
    let answer = match advertise {
        Some(address) => {
            info!("NAT: the server's answer to the game's address ask is handed over with {address}, the helper's");
            state().told_game = Some(address);
            echo_answer_with(&answer, address)
        }
        None => {
            info!("NAT: the helper didn't register this game in time: the server's own answer to its address ask is handed over");
            answer
        }
    };
    Some((answer, sender))
}

/// `answer` (the game's ask, then `udp:/address=...;port=...` and a 0) with `address` in it.
fn echo_answer_with(answer: &[u8], address: SocketAddrV4) -> Vec<u8> {
    const ANSWER: &[u8] = b"udp:/address=";
    let at = answer.windows(ANSWER.len()).position(|w| w == ANSWER).unwrap_or(answer.len());
    let mut out = answer[..at].to_vec();
    out.extend_from_slice(format!("udp:/address={};port={}\0", address.ip(), address.port()).as_bytes());
    out
}

/// Whether `data` is the server's own answer to the game's address ask (the ask, then
/// `udp:/address=...;port=...`), to be kept from the game: the helper hasn't registered this
/// game yet, the game asked the server itself less than [`SERVER_ECHO_HOLD`] ago, and NAT is on.
/// The game keeps the first address it's given, and the server answers from the address the
/// ask came from: behind a router that put this PC's packets on another PC's public port, that
/// was the other PC's relay address; the game took it for its own, telling it again later
/// didn't change it, and that player couldn't join it (2026-11-15). Held back, the game's
/// first address is the helper's, told once it registers ([`retell_address`]).
fn server_echo_held(data: &[u8]) -> bool {
    const ANSWER: &[u8] = b"udp:/address=";
    if !data.windows(ANSWER.len()).any(|w| w == ANSWER) {
        return false;
    }
    let mut st = state();
    let hold = ready_address(&st).is_none() && matches!(st.mode, Some(NatMode::Auto | NatMode::Relay)) && st.echo_fallback_at.is_some_and(|t| t.elapsed() < SERVER_ECHO_HOLD);
    if hold && !st.server_echo_held_said {
        st.server_echo_held_said = true;
        info!("NAT: the server's own answer to the game's address ask is kept from it until the helper registers this game");
    }
    hold
}

/// Tells the game its address again when it changed since ([`RETELL`]): on the thread that reads
/// the match socket, as the game's own answers are read. The helper registered this game later
/// than the game asked (through the tunnel, after the helper didn't hear it), and the server's
/// own answer to its ask had been another player's address: behind a router that put this PC's
/// packets on the other PC's public port, the game took that player's relay address for its
/// own, and that player couldn't join it (2026-11-15).
fn retell_address() {
    if !RETELL.swap(false, Ordering::SeqCst) {
        return;
    }
    let engine = ENGINE.load(Ordering::SeqCst);
    let (Some(&parse), true) = (PARSE.get(), engine != 0) else { return };
    let Some(address) = state().reply.map(|r| r.advertise) else { return };
    tell_game(engine as *mut c_void, parse, address);
    let mut st = state();
    info!("NAT: told the game to advertise {address} (its address changed since {:?})", st.told_game);
    st.told_game = Some(address);
}

fn echo_send(engine: *mut c_void) {
    ENGINE.store(engine as usize, Ordering::SeqCst);
    let (address, first, hold) = {
        let mut st = state();
        st.echo_requests += 1;
        // Held while the helper may still answer: NAT set up and on (Auto or Relay; not Off, nor
        // a game whose server has no helper), and not the game's last asks.
        // And while the server checks the router's forward (J1): the game takes its address only
        // as an answer to an ask, and stops asking after a few seconds (the Surface, 16 Nov 2026).
        let checking = st.reply.is_some_and(|r| r.reach_pending && !r.relayed) && st.reach_pending_since.is_some_and(|t| t.elapsed() < REACH_HOLD);
        let hold = matches!(st.mode, Some(NatMode::Auto | NatMode::Relay)) && (st.echo_requests <= ECHO_ASKS_HELD || checking);
        (ready_address(&st), st.echo_requests == 1, hold)
    };
    if first {
        info!("NAT: the game asks for its public address");
    }
    let (Some(address), Some(&parse)) = (address, PARSE.get()) else {
        if hold {
            // Not known yet: the game asks again in 250 ms, and gets it then.
            #[cfg(feature = "test-commands")]
            info!("NAT: test: the game's ask held ({} so far)", state().echo_requests);
            return;
        }
        // The helper hasn't answered in the game's first ECHO_ASKS_HELD asks: the game's own echo.
        let mut st = state();
        if !st.echo_fallback_said {
            st.echo_fallback_said = true;
            st.echo_fallback_at = Some(Instant::now());
            drop(st);
            warn!("NAT: no address from the helper in the game's first {ECHO_ASKS_HELD} asks; the game asks the server itself");
        } else {
            drop(st);
        }
        unsafe { EchoSendHook.call(engine) };
        return;
    };
    tell_game(engine, parse, address);
    let mut st = state();
    if st.told_game != Some(address) {
        info!("NAT: told the game to advertise {address}");
        st.told_game = Some(address);
    }
}

/// The round trip to the NAT helper, in ms: the best of three probes that only
/// ask for an address, from a socket of its own. Answers on the Storm socket wait until the
/// game reads them, which would add up to a frame.
/// How many measurements the loss is over: ten, about 3½ minutes of keepalives (30 pings).
const LOSS_WINDOW: usize = 10;

/// The share of the window's pings that never came back, in tenths of a percent; none
/// before a ping was sent.
fn loss_of(pings: &std::collections::VecDeque<(u8, u8)>) -> Option<u16> {
    let (sent, answered) = pings.iter().fold((0u32, 0u32), |(s, a), (ps, pa)| (s + u32::from(*ps), a + u32::from(*pa)));
    (sent > 0).then(|| u16::try_from(sent.saturating_sub(answered) * 1000 / sent).unwrap_or(1000))
}

fn round_trip(server: SocketAddrV4) -> (Option<u16>, u8, u8) {
    let Ok(socket) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return (None, 0, 0);
    };
    if socket.set_read_timeout(Some(Duration::from_secs(1))).is_err() {
        return (None, 0, 0);
    }
    let (mut sent, mut answered) = (0u8, 0u8);
    let mut buf = [0u8; 256];
    let mut best: Option<Duration> = None;
    for _ in 0..3 {
        let nonce = rand::random::<u32>() | 1;
        let probe = Message::Probe {
            flags: 0,
            nonce,
            mapping: None,
            name: String::new(),
            ticket: [0; 16],
            cookie: [0; 16],
            rtt_ms: None,
            reach: None,
            loss: None,
        }
        .encode();
        let started = Instant::now();
        if socket.send_to(&probe, server).is_err() {
            continue;
        }
        sent += 1;
        while let Ok((n, from)) = socket.recv_from(&mut buf) {
            if from == std::net::SocketAddr::V4(server) && matches!(Message::decode(&buf[..n]), Some(Message::ProbeReply { nonce: got, .. }) if got == nonce) {
                let took = started.elapsed();
                best = Some(best.map_or(took, |b| b.min(took)));
                answered += 1;
                break;
            }
            if started.elapsed() > Duration::from_secs(1) {
                break;
            }
        }
    }
    (best.map(|b| u16::try_from(b.as_millis()).unwrap_or(u16::MAX).max(1)), sent, answered)
}

fn resolve(host: &str, port: u16) -> Option<SocketAddrV4> {
    (host, port).to_socket_addrs().ok()?.find_map(|a| match a {
        std::net::SocketAddr::V4(v4) => Some(v4),
        std::net::SocketAddr::V6(_) => None,
    })
}

/// Probes the helper while Storm's socket is open: every 500 ms until it
/// answers, then every 20 s to keep the router's mapping (and the relay)
/// alive.
fn worker(host: String, port: u16) {
    let mut last_resolve: Option<Instant> = None;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let socket = STORM_SOCKET.load(Ordering::Relaxed);
        if socket == NO_SOCKET {
            continue;
        }
        let needs_resolve = state().server.is_none();
        if needs_resolve {
            if last_resolve.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
                continue;
            }
            last_resolve = Some(Instant::now());
            match resolve(&host, port) {
                Some(server) => {
                    info!("NAT: the NAT helper is {server}");
                    let mut st = state();
                    st.server = Some(server);
                    // Not through the tunnel (it carries the helper's own port only), nor
                    // needed: a tunnelled player is relayed whatever their NAT.
                    if !crate::tunnel::on() {
                        st.second = Some(SocketAddrV4::new(*server.ip(), port.wrapping_add(1)));
                    }
                }
                None => {
                    warn!("NAT: can't resolve {host}");
                    continue;
                }
            }
        }
        // The helper doesn't hear this game: its traffic through the tunnel instead.
        let fallback = {
            let mut st = state();
            let never_answered = st.last_answer.is_none();
            // Not registered: the helper may have answered on its second port only (the NAT
            // type), which doesn't register this game; the desktop behind the gamebox's router
            // waited 50 s for the tunnel that way (2026-11-15).
            let game_waiting = st.echo_requests > 0 && st.told_game.is_none() && st.reply.is_none();
            // Waiting: from the first probe, or from the helper's first answer (later answers
            // that don't register it don't count).
            let since = if game_waiting {
                if never_answered {
                    st.probing_since
                } else {
                    st.first_answer.or(st.probing_since)
                }
            } else {
                st.last_answer.or(st.probing_since)
            };
            let quiet = since.map(|t| t.elapsed());
            match (quiet, st.server) {
                (Some(quiet), Some(helper))
                    if tunnel_due(quiet, never_answered, game_waiting)
                        && !st.tunnel_fallback_tried
                        && !crate::tunnel::on()
                        && st.mode != Some(NatMode::Off)
                        && !nat_proto::is_private(*helper.ip()) =>
                {
                    st.tunnel_fallback_tried = true;
                    info!(
                        "NAT: the NAT helper hasn't heard this game for {} s{}: its traffic goes through the server's tunnel over HTTPS",
                        quiet.as_secs(),
                        if never_answered { " since it first tried" } else { "" }
                    );
                    Some(helper)
                }
                _ => None,
            }
        };
        if let Some(helper) = fallback {
            if crate::tunnel::start_helper(&host, helper) {
                let mut st = state();
                // The second port isn't carried; probe at once through the tunnel.
                st.second = None;
                st.last_probe = None;
            }
        }
        let probes = {
            let mut st = state();
            // Quickly while the server checks the forward (J1): its verdict comes with an answer.
            let interval = match st.reply {
                Some(r) if !r.reach_pending => KEEPALIVE,
                Some(_) => Duration::from_millis(250),
                None => PROBE_INTERVAL,
            };
            if st.last_probe.is_some_and(|t| t.elapsed() < interval) {
                continue;
            }
            let quiet = st.last_answer.map(|t| t.elapsed());
            if let (Some(quiet), false) = (quiet, st.silence_said) {
                if quiet >= SILENCE {
                    warn!(
                        "NAT: no answer from the NAT helper for {} s (probing every {}); it forgets this game after 90 s, and nobody can join it then",
                        quiet.as_secs(),
                        if interval < Duration::from_secs(1) {
                            format!("{} ms", interval.as_millis())
                        } else {
                            format!("{} s", interval.as_secs())
                        }
                    );
                    st.silence_said = true;
                }
            }
            st.last_probe = Some(Instant::now());
            if st.probing_since.is_none() {
                st.probing_since = st.last_probe;
            }
            // At another relay than the server's own, with no ticket from it yet: the pass
            // first (or nothing, until signing in gives one).
            if st.use_pass && st.ticket == [0; 16] {
                let Some((day, signature)) = st.pass else { continue };
                let nonce = rand::random::<u32>() | 1;
                st.pass_sent.rotate_right(1);
                st.pass_sent[0] = nonce;
                let mut present = Message::TicketPresent {
                    nonce,
                    name: st.name.clone(),
                    day,
                    signature,
                }
                .encode();
                let key = session_key();
                nat_proto::add_key(&mut present, &key.public_key(), &key.sign_bytes(&nat_proto::present_message(nonce, &st.name, day)));
                vec![(present, st.server)]
            } else {
                // Random and never 0: whoever can send as the helper (e.g. on the LAN) can't
                // guess the next one, so can't answer for it.
                st.nonce = rand::random::<u32>() | 1;
                let nonce = st.nonce;
                st.sent.rotate_right(1);
                st.sent[0] = nonce;
                let mut flags = 0;
                if st.mode == Some(NatMode::Relay) || st.start_relayed {
                    flags |= probe_flags::WANT_RELAY;
                }
                if st.symmetric {
                    flags |= probe_flags::SYMMETRIC;
                }
                if st.mapping.is_some() {
                    flags |= probe_flags::HAS_MAPPING;
                }
                let probe = |flags| {
                    let mut data = Message::Probe {
                        flags,
                        nonce: st.nonce,
                        mapping: st.mapping,
                        name: st.name.clone(),
                        ticket: st.ticket,
                        cookie: st.cookie,
                        rtt_ms: st.rtt_ms,
                        reach: st.reach_seen,
                        loss: loss_of(&st.pings),
                    }
                    .encode();
                    // With a ticket: signed with the session key it names.
                    if st.ticket != [0; 16] {
                        let key = session_key();
                        nat_proto::add_key(&mut data, &key.public_key(), &key.sign_bytes(&nat_proto::probe_message(st.nonce, &st.cookie, &st.name)));
                    }
                    data
                };
                let mut probes = vec![(probe(flags), st.server)];
                if st.second_observed.is_none() {
                    probes.push((probe(flags | probe_flags::SECOND_PORT), st.second));
                }
                probes
            }
        };
        // Measured once registered, as often as the keepalive: the next probe tells the
        // server.
        let measure = {
            let st = state();
            st.server.filter(|_| st.reply.is_some() && st.rtt_at.is_none_or(|t| t.elapsed() >= KEEPALIVE))
        };
        if let Some(server) = measure {
            // Tunnelled, the helper is reached through the WebSocket: its ping is the round
            // trip (0.5.5's T); UDP probes to it never come back.
            let (rtt, pings) = match crate::tunnel::round_trip_for(server) {
                Some(ms) => (ms, None),
                None => {
                    let (ms, sent, answered) = round_trip(server);
                    (ms, Some((sent, answered)))
                }
            };
            let mut st = state();
            st.rtt_at = Some(Instant::now());
            if rtt.is_some() {
                st.rtt_ms = rtt;
            }
            // Tunnelled, the pings aren't UDP: no loss to count.
            match pings {
                Some(p) if p.0 > 0 => {
                    st.pings.push_back(p);
                    while st.pings.len() > LOSS_WINDOW {
                        st.pings.pop_front();
                    }
                }
                Some(_) => {}
                None => st.pings.clear(),
            }
        }
        for (data, to) in probes {
            if let Some(to) = to {
                // Only on the Storm socket as it is now (see `SEND_LOCK`).
                let (sent, error) = {
                    let _sending = SEND_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if STORM_SOCKET.load(Ordering::SeqCst) != socket {
                        break;
                    }
                    let sent = send_raw(socket, &data, to);
                    // Read at once, on this thread: the next socket call replaces it.
                    (sent, if sent < 0 { last_socket_error() } else { 0 })
                };
                // Closed meanwhile (the game went offline, or is quitting): not a failure.
                if sent < 0 && socket_gone(error) {
                    drop_storm_socket(socket);
                    break;
                }
                let mut st = state();
                if sent < 0 && !st.send_failing {
                    // The Windows code, not sendto's -1, which says only that it failed.
                    let meaning = socket_error_meaning(error).map(|m| format!(": {m}")).unwrap_or_default();
                    warn!("NAT: sending a probe to the NAT helper {to} failed (Windows socket error {error}{meaning})");
                    st.send_failing = true;
                } else if sent >= 0 && st.send_failing {
                    info!("NAT: probes to the NAT helper go again");
                    st.send_failing = false;
                }
            }
        }
    }
}

/// The Winsock error of the socket call that just failed on this thread (WSAGetLastError).
fn last_socket_error() -> i32 {
    unsafe { windows::Win32::Networking::WinSock::WSAGetLastError() }.0
}

/// Whether a send that failed with `error` was on a socket that's no longer there (closed, or
/// Winsock shut down as the game quits) rather than one Windows wouldn't send on.
fn socket_gone(error: i32) -> bool {
    error == WSAENOTSOCK || error == WSANOTINITIALISED
}

// Winsock's codes, as numbers (the same on every Windows), so they read the same in tests.
const WSAEACCES: i32 = 10013;
const WSAENOTSOCK: i32 = 10038;
const WSAEADDRNOTAVAIL: i32 = 10049;
const WSAENETDOWN: i32 = 10050;
const WSAENETUNREACH: i32 = 10051;
const WSAENOBUFS: i32 = 10055;
const WSAEHOSTUNREACH: i32 = 10065;
const WSANOTINITIALISED: i32 = 10093;

/// What a Winsock error a probe's send failed with means, for the log; None for the rest (the
/// number is logged either way).
fn socket_error_meaning(error: i32) -> Option<&'static str> {
    Some(match error {
        WSAEACCES => "not allowed (a firewall or security program)",
        WSAENOTSOCK => "the socket is closed",
        WSAEADDRNOTAVAIL => "this PC no longer has the address the socket is on (it changed networks)",
        WSAENETDOWN => "the network is down",
        WSAENETUNREACH => "no route to that network (disconnected, or the network changed)",
        WSAENOBUFS => "Windows is out of socket buffers",
        WSAEHOSTUNREACH => "no route to the NAT helper",
        WSANOTINITIALISED => "Winsock is shut down (the game is quitting)",
        _ => return None,
    })
}

/// The tunnel and the game's overlapped socket (its sign-in, Quazal): what it sends to one of the
/// server's services goes to that service's forwarder, as `sendto`'s hook does for Storm.
#[allow(clippy::too_many_arguments)]
fn wsa_send_to(s: usize, bufs: *const c_void, count: u32, sent: *mut u32, flags: u32, to: *const u8, tolen: i32, ov: *mut c_void, done: *const c_void) -> i32 {
    if let Some(local) = read_addr(to).and_then(|d| tunnel_target(s, d)) {
        let sa = sockaddr(local);
        return unsafe { WsaSendToHook.call(s, bufs, count, sent, flags, sa.as_ptr(), sa.len() as i32, ov, done) };
    }
    unsafe { WsaSendToHook.call(s, bufs, count, sent, flags, to, tolen, ov, done) }
}

/// Where each overlapped receive writes its sender (OVERLAPPED -> the sender and its length), so
/// a reply from a forwarder can be shown as from the server's service when the receive ends.
static PENDING_FROM: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

/// A forwarder's address at `from` made the server's service's, if it's one.
fn from_forwarder_in_place(from: *mut u8, fromlen: *mut i32) {
    if !from.is_null() && !fromlen.is_null() {
        if let Some(server) = read_addr(from).and_then(crate::tunnel::from_forwarder) {
            write_addr(server, from, fromlen);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn wsa_recv_from(s: usize, bufs: *mut c_void, count: u32, got: *mut u32, flags: *mut u32, from: *mut u8, fromlen: *mut i32, ov: *mut c_void, done: *const c_void) -> i32 {
    let tunnel = crate::tunnel::on() && !from.is_null() && !fromlen.is_null();
    if crate::tunnel::on() && !ov.is_null() {
        // The OVERLAPPED's earlier receive is over, whatever this one is: its sender buffer
        // isn't kept (a receive with no sender buffer left the old one's here, 0.5.8).
        PENDING_FROM.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|(o, _, _)| *o != ov as usize);
    }
    if tunnel && !ov.is_null() {
        let mut p = PENDING_FROM.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        p.push((ov as usize, from as usize, fromlen as usize));
        if p.len() > 64 {
            p.remove(0);
        }
    }
    let r = unsafe { WsaRecvFromHook.call(s, bufs, count, got, flags, from, fromlen, ov, done) };
    // Where the server's address answer comes, said once (done at once: the data is there).
    if r == 0 && !bufs.is_null() && count > 0 && !got.is_null() {
        let wsabuf = unsafe { &*(bufs as *const windows::Win32::Networking::WinSock::WSABUF) };
        let n = (unsafe { *got } as usize).min(wsabuf.len as usize);
        if n > 0 && !wsabuf.buf.is_null() && is_address_answer(unsafe { std::slice::from_raw_parts(wsabuf.buf.0, n) }) {
            note_answer_socket(s, "WSARecvFrom");
        }
    }
    // Done at once: the sender is there now.
    if tunnel && r == 0 {
        from_forwarder_in_place(from, fromlen);
    }
    r
}

fn wsa_overlapped_result(s: usize, ov: *mut c_void, bytes: *mut u32, wait: i32, flags: *mut u32) -> i32 {
    let r = unsafe { WsaOverlappedResultHook.call(s, ov, bytes, wait, flags) };
    if r != 0 && !ov.is_null() && crate::tunnel::on() {
        // Taken out: the receive is done, and a later result for an OVERLAPPED at the same
        // address must not write through this one's sender buffer (0.5.8).
        let found = {
            let mut p = PENDING_FROM.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            p.iter().position(|(o, _, _)| *o == ov as usize).map(|i| p.remove(i))
        };
        if let Some((_, from, fromlen)) = found {
            if crate::dataversion::writable_range(from, 16) && crate::dataversion::writable_range(fromlen, 4) {
                from_forwarder_in_place(from as *mut u8, fromlen as *mut i32);
            }
        }
    }
    r
}

pub unsafe fn init_hooks(config: &Config, addr: &Addresses) {
    LOG_PACKETS.store(config.enable_all_hooks || config.enable_hooks.contains(&Hook::StormPackets), Ordering::Relaxed);
    let mode = config.networking.nat;
    {
        let mut st = state();
        st.mode = Some(mode);
        st.name = config.user.username.clone();
        // J4: the launcher knows this network needs the relay; asked for from the first probe.
        if let (NatMode::Auto, Some(why)) = (mode, &config.networking.start_relayed) {
            info!("NAT: the launcher knows this network isn't reachable directly ({why}): asking for the relay at once");
            st.start_relayed = true;
        }
    }

    if let Ok(lib) = LoadLibraryA(s!("ws2_32.dll")) {
        super::hook!(BindHook, GetProcAddress(lib, s!("bind")), bind);
        super::hook!(CloseSocketHook, GetProcAddress(lib, s!("closesocket")), closesocket);
        super::hook!(SendToHook, GetProcAddress(lib, s!("sendto")), sendto);
        super::hook!(RecvFromHook, GetProcAddress(lib, s!("recvfrom")), recvfrom);
        // Only the tunnel needs the overlapped calls (the game's sign-in socket); without it
        // they're left alone.
        if crate::tunnel::on() {
            super::hook!(WsaSendToHook, GetProcAddress(lib, s!("WSASendTo")), wsa_send_to);
            super::hook!(WsaRecvFromHook, GetProcAddress(lib, s!("WSARecvFrom")), wsa_recv_from);
            super::hook!(WsaOverlappedResultHook, GetProcAddress(lib, s!("WSAGetOverlappedResult")), wsa_overlapped_result);
        }
    }

    if mode == NatMode::Off {
        info!("NAT: off; the game advertises its local address");
        return;
    }
    // The relay the launcher picked, else the game server's own helper.
    let Some(host) = config.networking.nat_host.clone().filter(|h| !h.is_empty()).or_else(|| config.config_server.clone()) else {
        warn!("NAT: no server configured");
        return;
    };
    if config.networking.nat_host.as_deref().is_some_and(|h| !h.is_empty()) {
        info!("NAT: using the relay {host}, not the game server's own helper");
        // Its ticket comes from showing it the relay pass (set_pass), not from signing in.
        state().use_pass = true;
    }
    // The launcher's pings to the relays, for the sign-in (G3: how far apart two players are).
    let pings: Vec<(String, u32)> = config.networking.relay_pings.iter().filter_map(|p| relay_ping(p)).take(64).collect();
    let _ = RELAY_PINGS.set(pings);
    let relays: Vec<_> = config.networking.relays.iter().filter_map(|r| relay_range(r)).take(64).collect();
    if relays.is_empty() {
        // None from the launcher (it picked no relay: none answered its pings, it couldn't get
        // the list, or the game started without it): the server's own list, else a player
        // relayed at another relay than this game's helper gets this game's packets unwrapped,
        // and that relay drops them (a direct player failing every join into such hosts, 4 Dec).
        let _ = std::thread::Builder::new().name("fe-relays".into()).spawn(relays_from_server);
    } else {
        info!("NAT: {} relays on the network; players at them are reached through ours", relays.len());
        let _ = NETWORK_RELAYS.set(relays);
    }
    match (addr.func_nat_echo_send, addr.func_nat_packet_parse) {
        (Some(send), Some(parse)) => {
            let _ = PARSE.set(parse);
            super::hook!(EchoSendHook, Some(send), echo_send);
        }
        _ => warn!("NAT: this game version's NAT functions weren't found; the server corrects the address where it can"),
    }
    let port = config.networking.nat_port.unwrap_or(nat_proto::DEFAULT_PORT);
    HELPER_PORT.store(port, Ordering::Relaxed);
    let _ = std::thread::Builder::new().name("fe-nat".into()).spawn(move || worker(host, port));
    if config.networking.port_mapping {
        // A pinned address is the one to map; otherwise this PC's address towards the
        // router, which the automatic one (towards the server) may not be, behind a VPN.
        super::portmap::start(config.networking.ip_address.filter(|_| !config.networking.ip_address_automatic));
    }
}

pub unsafe fn deinit_hooks() {
    let _ = EchoSendHook.disable();
    let _ = WsaOverlappedResultHook.disable();
    let _ = WsaRecvFromHook.disable();
    let _ = WsaSendToHook.disable();
    let _ = RecvFromHook.disable();
    let _ = SendToHook.disable();
    let _ = CloseSocketHook.disable();
    let _ = BindHook.disable();
    super::portmap::stop();
}

#[cfg(test)]
mod tests {
    /// R11: the window's lost pings as tenths of a percent; none before any was sent.
    #[test]
    fn loss_is_the_windows_unanswered_share() {
        let w = |v: &[(u8, u8)]| v.iter().copied().collect::<std::collections::VecDeque<_>>();
        assert_eq!(super::loss_of(&w(&[])), None);
        assert_eq!(super::loss_of(&w(&[(3, 3), (3, 3)])), Some(0));
        assert_eq!(super::loss_of(&w(&[(3, 2), (3, 3), (3, 3)])), Some(111));
        assert_eq!(super::loss_of(&w(&[(3, 0)])), Some(1000));
    }

    #[test]
    fn a_relays_range_reads_as_written() {
        assert_eq!(relay_range("5.6.7.8:40000-40999"), Some((Ipv4Addr::new(5, 6, 7, 8), 40000, 40999)));
        assert_eq!(relay_range("5.6.7.8:40999-40000"), None, "upside down");
        assert_eq!(relay_range("5.6.7.8:0-10"), None);
        assert_eq!(relay_range("relay.example:40000-40999"), None, "an address, not a name");
        assert_eq!(relay_range("5.6.7.8"), None);
    }

    use super::*;

    /// F2: another address than last time is another network; the first bind, the same address
    /// again (the game binds two sockets in a row) and any address (0.0.0.0) are not.
    #[test]
    fn the_storm_socket_on_another_address_is_another_network() {
        let home = Ipv4Addr::new(192, 168, 1, 3);
        let other = Ipv4Addr::new(10, 240, 116, 102);
        assert!(storm_address_moved(Some(home), other));
        assert!(!storm_address_moved(None, home), "the first bind");
        assert!(!storm_address_moved(Some(home), home), "bound again on the same network");
        assert!(!storm_address_moved(Some(home), Ipv4Addr::UNSPECIFIED), "any address now");
        assert!(!storm_address_moved(Some(Ipv4Addr::UNSPECIFIED), other), "any address before");
    }

    /// F3: a failed probe's send says Windows' code and, for the usual ones, what it means; only
    /// a closed socket or Winsock shut down count as the socket gone.
    #[test]
    fn a_failed_probe_says_the_windows_socket_error() {
        assert!(socket_gone(10038));
        assert!(socket_gone(10093));
        assert!(!socket_gone(10049));
        assert!(!socket_gone(0));
        assert!(socket_error_meaning(10049).is_some_and(|m| m.contains("changed networks")));
        assert!(socket_error_meaning(10065).is_some());
        assert_eq!(socket_error_meaning(10035), None);
    }

    fn online(now: Instant) -> State {
        State {
            mode: Some(NatMode::Auto),
            server: Some(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), nat_proto::DEFAULT_PORT)),
            ticket: [1; 16],
            signed_in_at: Some(now),
            ..State::default()
        }
    }

    #[test]
    fn the_helpers_silence_moves_its_traffic_to_the_tunnel() {
        assert!(!tunnel_due(Duration::from_secs(19), true, false), "never heard: 20 s");
        assert!(tunnel_due(Duration::from_secs(20), true, false));
        assert!(!tunnel_due(Duration::from_millis(900), true, true), "the game waiting for its address: 1 s");
        assert!(tunnel_due(Duration::from_millis(1000), true, true));
        assert!(!tunnel_due(Duration::from_millis(2900), false, true), "answered, not registered, the game waiting: 3 s");
        assert!(tunnel_due(Duration::from_secs(3), false, true));
        assert!(!tunnel_due(Duration::from_secs(25), false, false), "a missed keepalive or so: not yet");
        assert!(tunnel_due(Duration::from_secs(50), false, false), "heard before, silent 50 s");
    }

    #[test]
    fn the_servers_answer_carries_the_helpers_address() {
        let ask = b"qq\x05ask";
        let mut answer = ask.to_vec();
        answer.extend_from_slice(b"udp:/address=203.0.113.140;port=13000\0");
        let out = super::echo_answer_with(&answer, "198.51.100.203:40003".parse().unwrap());
        let mut want = ask.to_vec();
        want.extend_from_slice(b"udp:/address=198.51.100.203;port=40003\0");
        assert_eq!(out, want);
    }

    /// J1: while the server checks the router's forward, the game isn't given the address (it
    /// keeps the first one, and a move to the relay after it couldn't be joined).
    #[test]
    fn the_address_waits_for_the_check_of_the_forward() {
        let t0 = Instant::now();
        let mut st = online(t0);
        st.second = None;
        let direct = Reply {
            observed: "203.0.113.5:13000".parse().unwrap(),
            advertise: "203.0.113.5:13000".parse().unwrap(),
            relayed: false,
            reach_pending: true,
            relay_ip: Ipv4Addr::new(192, 0, 2, 1),
            relay_ports: (40000, 40999),
        };
        st.reply = Some(direct);
        st.reach_pending_since = Some(Instant::now());
        assert_eq!(ready_address(&st), None, "the check isn't back");
        st.reply = Some(Reply { reach_pending: false, ..direct });
        assert_eq!(ready_address(&st), Some(direct.advertise), "it came back: direct");
        let relay = "192.0.2.1:40007".parse().unwrap();
        st.reply = Some(Reply {
            advertise: relay,
            relayed: true,
            reach_pending: false,
            ..direct
        });
        assert_eq!(ready_address(&st), Some(relay), "it didn't: the relay's");
        st.reply = Some(direct);
        st.reach_pending_since = Instant::now().checked_sub(REACH_HOLD);
        assert_eq!(ready_address(&st), Some(direct.advertise), "no verdict in time: as it is");
    }

    /// J4: what the game found goes to the launcher, why in a few words; nothing when the relay
    /// was asked for.
    #[test]
    fn the_game_says_what_this_network_allows() {
        let mut st = online(Instant::now());
        let direct = Reply {
            observed: "203.0.113.5:13000".parse().unwrap(),
            advertise: "203.0.113.5:13000".parse().unwrap(),
            relayed: false,
            reach_pending: false,
            relay_ip: Ipv4Addr::new(192, 0, 2, 1),
            relay_ports: (40000, 40999),
        };
        let found = reach_found(&st, direct).unwrap();
        assert!(!found.relayed && found.public == "203.0.113.5");
        let relayed = Reply {
            relayed: true,
            advertise: "192.0.2.1:40002".parse().unwrap(),
            ..direct
        };
        st.mapping = Some(direct.observed);
        assert!(reach_found(&st, relayed).unwrap().why.contains("forward lets nothing in"));
        st.symmetric = true;
        assert!(reach_found(&st, relayed).unwrap().why.contains("strict NAT"));
        st.start_relayed = true;
        assert_eq!(reach_found(&st, relayed), None, "the launcher asked for it: nothing new");
        st.start_relayed = false;
        st.mode = Some(NatMode::Relay);
        assert_eq!(reach_found(&st, relayed), None, "the player asked for it");
    }

    #[test]
    fn a_game_that_registers_is_reachable() {
        let t0 = Instant::now();
        let mut st = online(t0);
        // Signing in: a moment to register.
        assert_eq!(unreachable_at(&st, true, t0 + Duration::from_secs(5)), None);
        st.tag = [7; 8];
        st.last_answer = Some(t0 + Duration::from_secs(1));
        assert_eq!(unreachable_at(&st, true, t0 + Duration::from_secs(50)), None);
        // Not online, or NAT traversal off: nothing to say.
        assert_eq!(unreachable_at(&State::default(), true, t0), None);
        st.mode = Some(NatMode::Off);
        assert_eq!(unreachable_at(&st, true, t0 + Duration::from_secs(600)), None);
    }

    #[test]
    fn a_game_the_helper_never_hears_from_is_unreachable_and_says_why() {
        let t0 = Instant::now();
        let later = t0 + GRACE + Duration::from_secs(1);
        let mut st = online(t0);
        // Not signed in or no Storm socket: not online yet.
        assert_eq!(unreachable_at(&st, false, later), None);
        assert_eq!(unreachable_at(&State { ticket: [0; 16], ..online(t0) }, true, later), None);
        // Probes go out, nothing comes back (a firewall).
        assert_eq!(unreachable_at(&st, true, later), Some(Unreachable::NoAnswer));
        // The helper answers but doesn't take the game.
        st.last_answer = Some(later - Duration::from_secs(1));
        assert_eq!(unreachable_at(&st, true, later), Some(Unreachable::NotRegistered));
        st.send_failing = true;
        assert_eq!(unreachable_at(&st, true, later), Some(Unreachable::CantSend));
        st.server = None;
        assert_eq!(unreachable_at(&st, true, later), Some(Unreachable::NoServer));
    }

    #[test]
    fn a_game_that_goes_offline_and_back_is_never_unreachable_for_it() {
        let t0 = Instant::now();
        let mut st = online(t0);
        st.tag = [7; 8];
        st.last_answer = Some(t0);
        // Leaving its last party, the game closes its socket: offline, nothing to say,
        // however long it stays in the menus.
        forget_registration(&mut st);
        assert_eq!(st.tag, [0; 8]);
        assert_eq!(unreachable_at(&st, false, t0 + Duration::from_secs(600)), None);
        // Online again (a new socket): a moment to register, as at signing in.
        let back = t0 + Duration::from_secs(100);
        st.lost_at = Some(back);
        assert_eq!(unreachable_at(&st, true, back + Duration::from_secs(5)), None);
        // Its new socket was never answered (forgetting the registration forgets the answers).
        assert_eq!(unreachable_at(&st, true, back + GRACE + Duration::from_secs(1)), Some(Unreachable::NoAnswer));
    }

    #[test]
    fn a_registration_that_lapses_is_unreachable() {
        let t0 = Instant::now();
        let mut st = online(t0);
        st.tag = [7; 8];
        st.last_answer = Some(t0);
        // The helper stops answering: three keepalives missed (the relay, not a firewall).
        assert_eq!(unreachable_at(&st, true, t0 + SILENCE), Some(Unreachable::StoppedAnswering));
        // It answers but forgot the game: registering again takes a moment.
        let lost = t0 + Duration::from_secs(100);
        st.tag = [0; 8];
        st.lost_at = Some(lost);
        st.last_answer = Some(lost);
        assert_eq!(unreachable_at(&st, true, lost + Duration::from_secs(2)), None);
        st.last_answer = Some(lost + GRACE);
        assert_eq!(unreachable_at(&st, true, lost + GRACE + Duration::from_secs(1)), Some(Unreachable::NotRegistered));
    }
}
