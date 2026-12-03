//! The tunnel (0.5.2's T2): when the launcher found this PC's UDP blocked (a carrier that lets
//! HTTPS through and nothing else), the game's datagrams to the server go in one WebSocket over
//! HTTPS instead (`wss://<server>/tunnel`, dedicated_server's tunnel.rs).
//!
//! The game keeps its real sockets. For each of the server's UDP services it uses (the sign-in,
//! the secure service, the NAT helper) a forwarder socket waits on 127.0.0.1, and the `sendto`
//! hook (nat.rs) sends what the game sends to that service to its forwarder instead
//! ([`redirect`]); the forwarder puts it on the WebSocket. What comes back is sent from the
//! forwarder to the game's socket, and the `recvfrom` hook shows it as from the server
//! ([`from_forwarder`]). Everything else (the relay's wrapping, Storm) is as for a relayed
//! player: the helper relays a tunnelled player.
//!
//! The first message proves the name (a signed probe with the NAT ticket, [`crate::hooks::nat::tunnel_proof`]).
//! A dropped WebSocket is opened again, a little later each time.

use std::net::SocketAddrV4;
use std::net::ToSocketAddrs;
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::time::Duration;

use futures_util::SinkExt;
use futures_util::StreamExt;
use nat_proto::carry;
use nat_proto::tunnel;
use tokio_tungstenite::tungstenite::Message as Ws;
use tracing::info;
use tracing::warn;

/// How long the server keeps a dropped tunnel's place (dedicated_server's tunnel.rs).
const RESUME_WINDOW: Duration = Duration::from_secs(30);

/// The server's services and their forwarders: (the server's address, the forwarder's).
static MAP: RwLock<Vec<(u8, SocketAddrV4, SocketAddrV4)>> = RwLock::new(Vec::new());

/// Where a datagram the game sends to `dest` goes instead: its service's forwarder, when the
/// tunnel is on and `dest` is one of the server's services.
pub fn redirect(dest: SocketAddrV4) -> Option<SocketAddrV4> {
    MAP.read().ok()?.iter().find(|(_, server, _)| *server == dest).map(|(_, _, local)| *local)
}

/// The server's address a datagram from forwarder `src` stands for, if `src` is one: its port,
/// from one of this PC's own addresses. A forwarder listens on every address, and its replies
/// to a game socket bound to the PC's LAN address come from that address, not 127.0.0.1
/// (Linux drops a datagram from 127.0.0.1 to another address as a martian; the gamebox,
/// 2026-11-15).
pub fn from_forwarder(src: SocketAddrV4) -> Option<SocketAddrV4> {
    if !own(*src.ip()) {
        return None;
    }
    MAP.read().ok()?.iter().find(|(_, _, local)| local.port() == src.port()).map(|(_, server, _)| *server)
}

/// The addresses the game's sockets were bound to (the PC's own), besides loopback.
static OWN: RwLock<Vec<std::net::Ipv4Addr>> = RwLock::new(Vec::new());

/// The game bound a socket to `ip`: one of this PC's addresses.
pub fn own_address(ip: std::net::Ipv4Addr) {
    if ip.is_unspecified() || ip.is_loopback() {
        return;
    }
    if let Ok(mut own) = OWN.write() {
        if !own.contains(&ip) {
            own.push(ip);
        }
    }
}

/// Whether `ip` is this PC's: loopback, or an address the game bound a socket to.
fn own(ip: std::net::Ipv4Addr) -> bool {
    ip.is_loopback() || OWN.read().is_ok_and(|o| o.contains(&ip))
}

/// The tunnel's last round trip, in ms (a WebSocket ping to where it ends: the server, or the
/// relay it opens at), with when it was measured. A tunnelled player's UDP probes to the NAT
/// helper are what the tunnel is there for: they never come back, and the relay's ping went
/// unshown (0.5.5's T).
static RTT: Mutex<Option<(u16, std::time::Instant)>> = Mutex::new(None);

/// How often the tunnel is pinged while open: the server's pong is what says the path still
/// carries, both ways (0.5.8: every second; it was 15).
const PING_EVERY: Duration = Duration::from_secs(1);
/// A tunnel that has heard nothing from the server (not even a pong) for this long is dead on
/// the path though nothing reset it: opened again. The game gives up on a silent player in
/// about 10 s, so on a server that takes a new tunnel over at once (0.5.8's, which
/// acknowledges tunnels) it's three missed pongs; on an older one, where a new tunnel while the
/// old one looks open costs the player's place at the relay, it stays long.
const SILENT_FOR: Duration = Duration::from_secs(9);
const SILENT_FOR_OLD_SERVER: Duration = Duration::from_secs(40);
/// Well before that, on a server that takes tunnels over: with no pong for this long a new
/// connection is opened beside the open one, and the tunnel moves to it when the server has
/// taken it, as it's replaced ahead of a cut. A relayed player's match goes through the tunnel,
/// and waiting [`SILENT_FOR`] and then connecting was more than the game allows (the test
/// network, 4 Dec 2026: the other players had left a host's match 12 s into a silent cut, which
/// was noticed after 18, the server's own traffic still arriving). If the old connection was
/// alive after all, nothing is lost by the move.
const RESCUE_AFTER: Duration = Duration::from_millis(2500);
/// A send down the tunnel that takes longer than this ends it.
const SEND_WITHIN: Duration = Duration::from_secs(6);
/// A connection that's up gets no further than this in opening the WebSocket (TCP's own wait
/// for a lost SYN is 21 s on Windows, and the game gives up on a silent player in about 10).
const CONNECT_WITHIN: Duration = Duration::from_secs(6);
/// A server that acknowledges tunnels (0.5.8's) has taken this one within this of its proof,
/// or the connection is taken for a bad path and a new one is tried. A precaution only: no
/// player's logs show a held first message (the "12 s" in TamaPro's were their PC's clock,
/// 11.9 s behind the server's), so it's long enough for a slow path's retransmissions.
const TAKEN_WITHIN: Duration = Duration::from_secs(8);
/// Whether this run's server has acknowledged a tunnel: before it has, none is expected.
static SERVER_ACKS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Replacing the connection ahead of a cut (0.5.8). Some networks end a connection at an age
/// (TamaPro's, at about 610-660 s, nine times), with a reset only the player's PC sees. Once
/// this run has had [`ROTATE_AFTER_CUTS`] cuts of connections that had lasted, a new connection
/// is opened beside the open one at 0.6 of the shortest such life (no sooner than
/// [`ROTATE_MIN`], no later than [`ROTATE_MAX`]) and the game's traffic moves to it when the
/// server has taken it: the server gives it the old one's socket, so nothing is lost. Only with
/// a server that takes tunnels over (one that acknowledges them).
const ROTATE_AFTER_CUTS: usize = 2;
const ROTATE_MIN: Duration = Duration::from_secs(120);
const ROTATE_MAX: Duration = Duration::from_secs(600);
/// After a replacement that couldn't be opened, the next try.
const ROTATE_RETRY: Duration = Duration::from_secs(30);
/// What was on its way down the old connection is still taken for this long after the move.
const OLD_FOR: Duration = Duration::from_secs(2);

/// How old a connection gets before it's replaced, from the lives of this run's cut ones.
fn rotate_after(cuts: &[Duration]) -> Option<Duration> {
    if cuts.len() < ROTATE_AFTER_CUTS {
        return None;
    }
    let shortest = cuts.iter().min()?;
    Some(shortest.mul_f32(0.6).clamp(ROTATE_MIN, ROTATE_MAX))
}

/// This run of the game, and its tunnel connections so far: sent with each one
/// ([`tunnel::ID_HEADER`]), so the server's log shows which connections are one game's.
static RUN: std::sync::LazyLock<u32> = std::sync::LazyLock::new(rand::random);
static CONNECTIONS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A tunnel that closes sooner than this after opening is a short one (0.5.6's TL:
/// CoolPeaceMaker's lived 18-20 s each, 531 times in two hours, closed by something on their
/// path, and the game signed in again after most of them).
const SHORT_LIFE: Duration = Duration::from_secs(60);
/// After this many short tunnels in a row, the player is told and reopening slows down.
const SHORT_RUNS: u32 = 3;

/// How long to wait before reopening after `short` short tunnels in a row: None while there
/// have been fewer than [`SHORT_RUNS`] (the usual quick reopen), then 30 s, then a minute, so a
/// link that keeps being cut doesn't have the game signing in every 20 s.
fn slowed_reopen(short: u32) -> Option<Duration> {
    match short {
        s if s < SHORT_RUNS => None,
        s if s == SHORT_RUNS => Some(Duration::from_secs(30)),
        _ => Some(Duration::from_secs(60)),
    }
}

/// Whether the player has been told their tunnel keeps being cut, this run.
static TOLD_SHORT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The round trip to `server` (a NAT helper's address) if it goes through the tunnel: Some(the
/// tunnel's ping in ms, measured in the last minute, if any); None when it doesn't go through.
pub fn round_trip_for(server: SocketAddrV4) -> Option<Option<u16>> {
    redirect(server)?;
    Some(RTT.lock().ok().and_then(|r| *r).filter(|(_, at)| at.elapsed() < Duration::from_secs(60)).map(|(ms, _)| ms))
}

/// Notes a pong whose payload is `data`, against the ping sent with it at `sent`.
fn note_pong(sent: &mut Option<([u8; 8], std::time::Instant)>, data: &[u8]) {
    if let Some((_, at)) = sent.take_if(|(nonce, _)| nonce[..] == *data) {
        let ms = u16::try_from(at.elapsed().as_millis()).unwrap_or(u16::MAX).max(1);
        if let Ok(mut rtt) = RTT.lock() {
            *rtt = Some((ms, std::time::Instant::now()));
        }
    }
}

/// Whether the game's traffic goes through the tunnel this run.
pub fn on() -> bool {
    MAP.read().is_ok_and(|m| !m.is_empty())
}

fn resolve_v4(host: &str) -> Option<std::net::Ipv4Addr> {
    (host, 443).to_socket_addrs().ok().and_then(|mut a| {
        a.find_map(|a| match a {
            std::net::SocketAddr::V4(v4) => Some(*v4.ip()),
            std::net::SocketAddr::V6(_) => None,
        })
    })
}

/// Starts the tunnel to `target` (the launcher's `networking.tunnel`). Through a relay
/// (`target.via`, 0.5.5's SR), the tunnel ends there: the game's sign-in and secure service still
/// go to the server's addresses (the relay passes them on), and its helper is the relay's.
pub fn start(target: hooks_config::Tunnel) {
    let Some(server) = resolve_v4(&target.host) else {
        warn!("Tunnel: {} didn't resolve; the game's traffic goes as usual", target.host);
        return;
    };
    let (end, helper_ip) = match target.via.as_deref() {
        Some(via) => match resolve_v4(via) {
            Some(ip) => (via.to_string(), ip),
            None => {
                warn!("Tunnel: the relay {via} didn't resolve; the game's traffic goes as usual");
                return;
            }
        },
        None => (target.host.clone(), server),
    };
    let services = [
        (tunnel::LOGIN, SocketAddrV4::new(server, target.login)),
        (tunnel::SECURE, SocketAddrV4::new(server, target.secure)),
        (tunnel::HELPER, SocketAddrV4::new(helper_ip, target.helper)),
    ];
    // Through a relay the game's UDP to it works (it's the route to the matchmaking server that
    // fails): the tunnel goes over UDP to the relay's helper where the relay takes that (0.5.8).
    let udp = target.via.is_some().then(|| SocketAddrV4::new(helper_ip, target.helper));
    if start_with(&end, &services, udp) {
        match &target.via {
            Some(via) => info!("Tunnel: the game signs in to {} through the relay {via} (https://{via}{})", target.host, tunnel::PATH),
            None => info!("Tunnel: the game's UDP to {server} goes through https://{}{}", target.host, tunnel::PATH),
        }
    }
}

/// Starts a tunnel for the NAT helper's traffic only (its probes and the relayed game traffic)
/// to `host`, whose helper is `helper`: the add-on's fallback when the helper never hears this
/// PC over UDP although the game signed in (nat.rs's `TUNNEL_AFTER`). The sign-in and the secure
/// service, which work, keep their UDP. False when it couldn't start.
pub fn start_helper(host: &str, helper: SocketAddrV4) -> bool {
    let started = start_with(host, &[(tunnel::HELPER, helper)], None);
    if started {
        info!(
            "Tunnel: the relay's traffic (the NAT helper {helper}) goes through https://{host}{} from now on",
            tunnel::PATH
        );
    }
    started
}

/// Starts a tunnel to `host` carrying `services` (each with the server's address the game sends
/// it to): a forwarder for each, the redirects, and the WebSocket. False when no forwarder
/// could be made. `udp`: the relay's helper, when the tunnel is first tried over UDP to it.
fn start_with(host: &str, services: &[(u8, SocketAddrV4)], udp: Option<SocketAddrV4>) -> bool {
    let mut forwarders = Vec::new();
    for &(service, server) in services {
        // On every address, so it can answer a game socket bound to the LAN address from that
        // address ([`from_forwarder`]); only datagrams from this PC's own addresses are taken.
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            warn!("Tunnel: no local socket; the game's traffic goes as usual");
            return false;
        };
        let Ok(bound) = socket.local_addr() else { return false };
        let local = SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, bound.port());
        forwarders.push((service, server, local, Arc::new(socket)));
    }
    if let Ok(mut map) = MAP.write() {
        *map = forwarders.iter().map(|(service, server, local, _)| (*service, *server, *local)).collect();
    }
    let url = format!("wss://{host}{}", tunnel::PATH);
    let _ = std::thread::Builder::new().name("fe-tunnel".into()).spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() else {
            warn!("Tunnel: couldn't start");
            return;
        };
        rt.block_on(run(url, forwarders, udp));
    });
    true
}

type Forwarder = (u8, SocketAddrV4, SocketAddrV4, Arc<UdpSocket>);
type Wss = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type Down = futures_util::stream::SplitSink<Wss, Ws>;
type Up = futures_util::stream::SplitStream<Wss>;

/// Which of the game's sockets each service's replies go to. The game talks to one service from
/// more than one socket at a time (two connections to the secure server as it goes online, and
/// the match socket's address ask), and the tunnel gives them one address at the server: a reply
/// sent to whichever socket spoke last went to the wrong connection when the other one had just
/// sent, the game never got its answer and gave up going online after a minute (2 starts in 5
/// through a relay far from the server, 2026-12-03). A reply goes by its connection instead.
static GAME: Mutex<[Route; 4]> = Mutex::new([const { Route::new() }; 4]);

/// One service's sockets of the game's ([`GAME`]). The game's two connections have the same
/// signature of their own (the server tells them apart by the one it gave each); what differs
/// in the server's packets is the session number it chose for each (the fourth byte), first
/// seen in its answer to the connect.
struct Route {
    /// The socket that sent last.
    last: Option<std::net::SocketAddr>,
    /// The socket that last sent something outside a connection it has made: a connection's
    /// first packet, or what isn't a connection's (the address ask, the helper's messages).
    open: Option<std::net::SocketAddr>,
    /// The socket whose connect waits for its answer.
    connecting: Option<std::net::SocketAddr>,
    /// The connections made: the server's session number, and the socket.
    made: Vec<(u8, std::net::SocketAddr)>,
}

impl Route {
    /// Connections remembered for a service (the game has two at once).
    const KEPT: usize = 8;
    /// The packet types (the low 3 bits of the third byte) that open a connection, and the
    /// flag (above them) of an answer.
    const SYN: u8 = 0;
    const CONNECT: u8 = 1;
    const ACK: u8 = 1 << 3;

    const fn new() -> Self {
        Self {
            last: None,
            open: None,
            connecting: None,
            made: Vec::new(),
        }
    }

    /// Notes a datagram `from` the game.
    fn from_game(&mut self, from: std::net::SocketAddr, datagram: &[u8]) {
        self.last = Some(from);
        let kind = datagram.get(2).map(|b| b & 7);
        if kind == Some(Self::CONNECT) && datagram.len() >= 14 {
            self.connecting = Some(from);
        }
        if kind == Some(Self::SYN) || !self.made.iter().any(|(_, socket)| *socket == from) {
            self.open = Some(from);
        }
    }

    /// The socket a datagram from the server goes to: its connection's, else the one that last
    /// sent outside a connection, else the last. Two connections with one session number (1 in
    /// 256): the one that sent last, as before.
    fn to_game(&mut self, datagram: &[u8]) -> Option<std::net::SocketAddr> {
        const ANSWER: &[u8] = b"udp:/address=";
        let other = self.open.or(self.last);
        let (Some(&kind), Some(&session)) = (datagram.get(2), datagram.get(3)) else {
            return other;
        };
        // The answer to the match socket's address ask isn't a connection's.
        if datagram.len() < 10 || datagram.windows(ANSWER.len()).any(|w| w == ANSWER) {
            return other;
        }
        match (kind & 7, kind & Self::ACK != 0) {
            (Self::SYN, _) => other,
            (Self::CONNECT, true) => {
                let Some(socket) = self.connecting.take() else {
                    return self.made.iter().rev().find(|(s, _)| *s == session).map(|(_, socket)| *socket).or(other);
                };
                // A socket has one connection: its earlier one is over.
                self.made.retain(|(_, s)| *s != socket);
                if self.made.len() == Self::KEPT {
                    self.made.remove(0);
                }
                self.made.push((session, socket));
                Some(socket)
            }
            _ => {
                let mut theirs = self.made.iter().rev().filter(|(s, _)| *s == session).map(|(_, socket)| *socket);
                match (theirs.next(), theirs.next()) {
                    (Some(socket), None) => Some(socket),
                    (Some(newest), Some(_)) => self
                        .last
                        .filter(|last| self.made.iter().any(|(s, socket)| *s == session && socket == last))
                        .or(Some(newest)),
                    (None, _) => other,
                }
            }
        }
    }
}

/// Hands a datagram from the server's `service` to the game, from that service's forwarder.
fn deliver(forwarders: &[Forwarder], service: u8, datagram: &[u8]) {
    let to = GAME.lock().ok().and_then(|mut g| g.get_mut(usize::from(service)).and_then(|route| route.to_game(datagram)));
    if let (Some(to), Some((.., socket))) = (to, forwarders.iter().find(|f| f.0 == service)) {
        let sent = socket.send_to(datagram, to);
        counted::down(service, sent.is_ok());
    } else {
        counted::down(service, false);
    }
}

/// Test builds: each service's datagrams through the tunnel, said every few seconds while they
/// change, and which of the game's sockets each service's replies go to. For telling a game that
/// stopped sending from a tunnel that stopped carrying.
mod counted {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering::Relaxed;

    static UP: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    static DOWN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    static UNDELIVERED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

    pub fn up(service: u8) {
        if let Some(n) = UP.get(usize::from(service)) {
            n.fetch_add(1, Relaxed);
        }
    }

    pub fn down(service: u8, delivered: bool) {
        if let Some(n) = if delivered { &DOWN } else { &UNDELIVERED }.get(usize::from(service)) {
            n.fetch_add(1, Relaxed);
        }
    }

    /// Says the counts every 3 s while any changed (auth, sign-in, secure, helper).
    #[cfg(feature = "test-commands")]
    pub fn say() {
        std::thread::spawn(|| {
            let read = |a: &[AtomicU64; 4]| [a[0].load(Relaxed), a[1].load(Relaxed), a[2].load(Relaxed), a[3].load(Relaxed)];
            let mut last = ([0u64; 4], [0u64; 4], [0u64; 4]);
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3));
                let now = (read(&UP), read(&DOWN), read(&UNDELIVERED));
                if now != last {
                    tracing::info!(
                        "Tunnel: test: datagrams from the game {:?}, to the game {:?}, with nowhere to go {:?} (auth, sign-in, secure, helper)",
                        now.0,
                        now.1,
                        now.2
                    );
                    last = now;
                }
            }
        });
    }
}

/// Opens the WebSocket (no Nagle: the game's small datagrams go at once, not after the previous
/// one's ack), within [`CONNECT_WITHIN`].
async fn connect(url: &str) -> Result<Wss, String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let tls = connector().ok_or("no TLS set-up")?;
    let mut request = url.into_client_request().map_err(|e| e.to_string())?;
    let n = CONNECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if let Ok(id) = format!("{:08x}-{n}", *RUN).parse() {
        request.headers_mut().insert(tunnel::ID_HEADER, id);
    }
    match tokio::time::timeout(CONNECT_WITHIN, tokio_tungstenite::connect_async_tls_with_config(request, None, true, Some(tls))).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("no answer within {} s", CONNECT_WITHIN.as_secs())),
    }
}

/// Sends `message` down, within [`SEND_WITHIN`]: a send that never finishes is a dead path with
/// a full buffer, not waited on until TCP gives up (minutes; the game gives up in 10 s).
async fn send(down: &mut Down, message: Ws) -> Result<(), String> {
    match tokio::time::timeout(SEND_WITHIN, down.send(message)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("an error sending: {e}")),
        Err(_) => Err(format!("the server took nothing for {} s", SEND_WITHIN.as_secs())),
    }
}

/// A connection to replace the open one with: opened, proven, and taken by the server (its
/// acknowledgement read), which from then sends the game's traffic down this one.
async fn open_taken(url: String, proof: Vec<u8>) -> Result<(Down, Up), String> {
    let (mut down, mut up) = connect(&url).await?.split();
    send(&mut down, Ws::Binary(tunnel::frame(tunnel::AUTH, &proof).into())).await?;
    let taken = async {
        loop {
            match up.next().await {
                Some(Ok(Ws::Binary(data))) if tunnel::parse(&data).is_some_and(|(service, _)| service == tunnel::AUTH) => return Ok(()),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.to_string()),
                None => return Err("it ended".to_string()),
            }
        }
    };
    match tokio::time::timeout(TAKEN_WITHIN, taken).await {
        Ok(Ok(())) => Ok((down, up)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!("the server didn't take it within {} s", TAKEN_WITHIN.as_secs())),
    }
}

/// The connection the tunnel moved away from: what the server had already sent down it still
/// goes to the game, until it ends (the server ends it when it takes the new one) or
/// [`OLD_FOR`].
async fn finish_old(down: Down, mut up: Up, forwarders: Arc<Vec<Forwarder>>) {
    let _ = tokio::time::timeout(OLD_FOR, async {
        while let Some(Ok(message)) = up.next().await {
            if let Ws::Binary(data) = message {
                if let Some((service, datagram)) = tunnel::parse(&data).filter(|(service, _)| *service != tunnel::AUTH) {
                    deliver(&forwarders, service, datagram);
                }
            }
        }
    })
    .await;
    drop(down);
}

/// The local port of the tunnel over UDP's socket (0: none).
static UDP_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// Whether the socket bound to `port` is the tunnel's own to the relay: what it sends isn't
/// the game's, and isn't redirected into the tunnel.
pub fn own_socket(port: u16) -> bool {
    port != 0 && UDP_PORT.load(std::sync::atomic::Ordering::Relaxed) == port
}

/// How a tunnel over UDP went.
enum OverUdp {
    /// It was open for this long and ended; the WebSocket connection opened beside it, if any.
    Ended(Duration, Option<Wss>),
    /// The game's side is gone.
    Gone,
}

/// How long the relay has to answer each open, and how many opens are sent.
const UDP_OPEN_WAIT: Duration = Duration::from_millis(600);
const UDP_OPENS: u32 = 3;
/// A run stops trying UDP after this many opens unanswered or tunnels over it that didn't last.
const UDP_GIVE_UP: u32 = 3;
/// Over UDP "still here" goes every second and the relay sends each back. A relayed player's
/// match goes through this tunnel too (its packets go to the relay's helper), and the game gives
/// up on a silent player after about 10 s, so a dead path has to be left well inside that. With
/// nothing sent back for [`UDP_STANDBY_AFTER`] the WebSocket connection is opened beside (not
/// proven: the relay keeps the tunnel over UDP until it is); with nothing for [`UDP_SILENT_FOR`]
/// the tunnel moves to it. Judged by what the relay sends back, not by anything received: a path
/// that still brings the relay's datagrams but takes none there is as dead (the test network,
/// 4 Dec 2026: 25 s to notice by the 9 s rule, and the match was lost at 11).
const UDP_PING_EVERY: Duration = Duration::from_secs(1);
const UDP_STANDBY_AFTER: Duration = Duration::from_secs(2);
const UDP_SILENT_FOR: Duration = Duration::from_secs(4);
/// How long the standby connection may still take to open once the tunnel over UDP has ended.
const UDP_STANDBY_WAIT: Duration = Duration::from_secs(3);
/// While the tunnel is over HTTPS though it ends at a relay, UDP is tried again this long after
/// it opened, and after each try that got no answer twice as long (to [`UDP_AGAIN_MAX`]): one
/// bad spell doesn't leave the rest of the session on TCP.
const UDP_AGAIN: Duration = Duration::from_secs(60);
const UDP_AGAIN_MAX: Duration = Duration::from_secs(600);

/// The tunnel over UDP's socket: while it's there the add-on's own redirect leaves it alone
/// ([`own_socket`]); forgotten with it (the system may give its port to a socket of the game's).
struct OwnUdp(tokio::net::UdpSocket, u16);

impl OwnUdp {
    async fn bind() -> Option<Self> {
        let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
        let port = socket.local_addr().map_or(0, |a| a.port());
        // Before its first datagram.
        UDP_PORT.store(port, std::sync::atomic::Ordering::Relaxed);
        Some(Self(socket, port))
    }
}

impl Drop for OwnUdp {
    fn drop(&mut self) {
        let _ = UDP_PORT.compare_exchange(self.1, 0, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Opens the tunnel over UDP at the relay's `helper`: the socket and the relay's token for it,
/// or nothing when the relay didn't answer any of `opens` (an older relay, or UDP that doesn't
/// get there).
/// From the relay's answer on, the tunnel is this one (the relay ends the one it had).
async fn udp_open(helper: SocketAddrV4, proof: Vec<u8>, opens: u32) -> Option<(OwnUdp, carry::Token)> {
    let own = OwnUdp::bind().await?;
    let nonce = rand::random::<u32>();
    let open = carry::open(nonce, &proof);
    let mut buf = vec![0u8; 2048];
    for _ in 0..opens {
        let _ = own.0.send_to(&open, helper).await;
        let until = tokio::time::Instant::now() + UDP_OPEN_WAIT;
        while let Ok(got) = tokio::time::timeout_at(until, own.0.recv_from(&mut buf)).await {
            // An error is an ICMP answer to the open (Windows reports it on the receive).
            let Ok((n, from)) = got else { break };
            if from == std::net::SocketAddr::V4(helper) {
                if let Some((_, token)) = carry::parse_taken(&buf[..n]).filter(|(n, _)| *n == nonce) {
                    return Some((own, token));
                }
            }
        }
    }
    None
}

/// The tunnel over UDP to the relay's `helper` ([`carry`], 0.5.8), opened by [`udp_open`]: the
/// same tunnel as the WebSocket's at the relay, in datagrams. Nothing of a carrier's to cut, and
/// no waiting behind a lost segment. It ends when the relay sends nothing back for
/// [`UDP_SILENT_FOR`]; the WebSocket tunnel takes its place at the relay (the same port there),
/// so the game's sign-in and its match hold. That connection is opened ahead (`url`), and
/// returned if it's there.
async fn over_udp(
    (own, token): (OwnUdp, carry::Token),
    helper: SocketAddrV4,
    url: &str,
    forwarders: &[Forwarder],
    from_game: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    drain: bool,
) -> OverUdp {
    let socket = &own.0;
    let mut buf = vec![0u8; 2048];
    info!("Tunnel: open, over UDP to the relay ({helper})");
    if drain {
        while from_game.try_recv().is_ok() {}
    }
    let opened = std::time::Instant::now();
    // When the relay last sent a "still here" back.
    let mut last_back = std::time::Instant::now();
    let mut ping = tokio::time::interval(UDP_PING_EVERY);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The "still here" not yet sent back: when it went (the round trip is the first's).
    let mut asked: Option<std::time::Instant> = None;
    // The WebSocket connection opened beside, while nothing comes back.
    let mut standby: Option<tokio::task::JoinHandle<Result<Wss, String>>> = None;
    let (mut bytes_up, mut bytes_down) = (0u64, 0u64);
    let why = loop {
        tokio::select! {
            _ = ping.tick() => {
                let silent = last_back.elapsed();
                if silent > UDP_SILENT_FOR {
                    break format!("the relay sent nothing back for {} s", silent.as_secs());
                }
                if silent > UDP_STANDBY_AFTER && standby.is_none() {
                    let url = url.to_string();
                    standby = Some(tokio::spawn(async move { connect(&url).await }));
                }
                asked.get_or_insert_with(std::time::Instant::now);
                let _ = socket.send_to(&carry::data(token, &[tunnel::AUTH]), helper).await;
            }
            out = from_game.recv() => {
                let Some(out) = out else { return OverUdp::Gone };
                bytes_up += out.len() as u64;
                let _ = socket.send_to(&carry::data(token, &out), helper).await;
            }
            got = socket.recv_from(&mut buf) => {
                let Ok((n, from)) = got else { continue };
                if from != std::net::SocketAddr::V4(helper) {
                    continue;
                }
                let Some((_, message)) = carry::parse_data(&buf[..n]).filter(|(t, _)| *t == token) else { continue };
                bytes_down += message.len() as u64;
                match tunnel::parse(message) {
                    // The relay's answer to "still here".
                    Some((tunnel::AUTH, _)) => {
                        last_back = std::time::Instant::now();
                        // The path is there after all: the connection beside isn't needed (never
                        // proven, it took nothing over at the relay).
                        if let Some(beside) = standby.take() {
                            beside.abort();
                        }
                        if let Some(at) = asked.take() {
                            let ms = u16::try_from(at.elapsed().as_millis()).unwrap_or(u16::MAX).max(1);
                            if let Ok(mut rtt) = RTT.lock() {
                                *rtt = Some((ms, std::time::Instant::now()));
                            }
                        }
                    }
                    Some((service, datagram)) => deliver(forwarders, service, datagram),
                    None => {}
                }
            }
        }
    };
    warn!(
        "Tunnel: over UDP closed after {} s ({bytes_up} bytes up, {bytes_down} down; {why}); opening it over HTTPS",
        opened.elapsed().as_secs()
    );
    let beside = match standby {
        Some(opening) => tokio::time::timeout(UDP_STANDBY_WAIT, opening).await.ok().and_then(Result::ok).and_then(Result::ok),
        None => None,
    };
    OverUdp::Ended(opened.elapsed(), beside)
}

async fn run(url: String, forwarders: Vec<Forwarder>, udp: Option<SocketAddrV4>) {
    let forwarders = Arc::new(forwarders);
    let (to_ws, mut from_game) = tokio::sync::mpsc::channel::<Vec<u8>>(1024);
    // Each forwarder's datagrams from the game, onto the tunnel.
    for (service, _, _, socket) in forwarders.iter() {
        let (service, socket, to_ws) = (*service, Arc::clone(socket), to_ws.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while let Ok((n, from)) = socket.recv_from(&mut buf) {
                // Only the game on this PC: never another machine that found the port.
                if !matches!(from, std::net::SocketAddr::V4(v4) if own(*v4.ip())) {
                    continue;
                }
                if let Ok(mut g) = GAME.lock() {
                    let route = &mut g[usize::from(service)];
                    #[cfg(feature = "test-commands")]
                    let before = (route.open, route.made.clone());
                    route.from_game(from, &buf[..n]);
                    #[cfg(feature = "test-commands")]
                    if before != (route.open, route.made.clone()) {
                        info!("Tunnel: test: service {service}: connections made {:?}; other replies go to {:?}", route.made, route.open);
                    }
                }
                counted::up(service);
                let _ = to_ws.blocking_send(tunnel::frame(service, &buf[..n]));
            }
        });
    }
    if connector().is_none() {
        warn!("Tunnel: no TLS set-up; the game's traffic can't go through it");
        return;
    }
    #[cfg(feature = "test-commands")]
    counted::say();
    let acks = || SERVER_ACKS.load(std::sync::atomic::Ordering::Relaxed);
    let mut wait = Duration::from_secs(1);
    // When an open tunnel last dropped: within the server's 30 s to resume it, every second.
    let mut dropped_at: Option<std::time::Instant> = None;
    // Short tunnels in a row ([`SHORT_LIFE`]).
    let mut short = 0u32;
    // How old this run's cut connections were, those that had lasted ([`rotate_after`]).
    let mut cuts: Vec<Duration> = Vec::new();
    // Opens over UDP unanswered, and tunnels over it that didn't last ([`UDP_GIVE_UP`]).
    let mut udp_failed = 0u32;
    // The tunnel over UDP opened beside a WebSocket tunnel, which it has replaced at the relay.
    let mut back_over_udp: Option<(OwnUdp, carry::Token)> = None;
    loop {
        // The proof needs the NAT ticket, from signing in.
        let proof = loop {
            if let Some(p) = crate::hooks::nat::tunnel_proof() {
                break p;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        // Over UDP first, where the tunnel ends at a relay; the WebSocket when that isn't taken
        // or has ended (the relay gives the WebSocket tunnel the UDP one's place).
        let mut beside: Option<Wss> = None;
        if let Some(helper) = udp.filter(|_| udp_failed < UDP_GIVE_UP) {
            // Opened already, beside the WebSocket tunnel it replaces (below), or opened now.
            let over = match back_over_udp.take() {
                Some(open) => Some(open),
                // After a tunnel that was cut, one open only: the game is waiting, and the
                // WebSocket is next.
                None => udp_open(helper, proof.clone(), if dropped_at.is_some() { 1 } else { UDP_OPENS }).await,
            };
            match over {
                None => {
                    udp_failed += 1;
                    if udp_failed == 1 {
                        info!("Tunnel: the relay didn't take it over UDP; over HTTPS");
                    }
                }
                Some(open) => match over_udp(open, helper, &url, &forwarders, &mut from_game, dropped_at.is_some()).await {
                    OverUdp::Ended(lived, standby) => {
                        dropped_at = Some(std::time::Instant::now());
                        udp_failed = if lived < SHORT_LIFE { udp_failed + 1 } else { 0 };
                        beside = standby;
                    }
                    OverUdp::Gone => return,
                },
            }
        }
        let connected = match beside {
            Some(ws) => Ok(ws),
            None => connect(&url).await,
        };
        match connected {
            Ok(ws) => {
                info!("Tunnel: open");
                wait = Duration::from_secs(1);
                let opened = std::time::Instant::now();
                let (mut bytes_up, mut bytes_down) = (0u64, 0u64);
                let (mut down, mut up) = ws.split();
                // What the game sent while an open tunnel was down is stale (its own resends are
                // what count): not flushed down the new one in a burst. (The first tunnel's
                // queue is the game's sign-in, waiting for it.)
                if dropped_at.is_some() {
                    while from_game.try_recv().is_ok() {}
                }
                if send(&mut down, Ws::Binary(tunnel::frame(tunnel::AUTH, &proof).into())).await.is_err() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                let proof_sent = std::time::Instant::now();
                let mut taken = false;
                let mut last_rx = std::time::Instant::now();
                let mut ping = tokio::time::interval(PING_EVERY);
                ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut sent: Option<([u8; 8], std::time::Instant)> = None;
                // This connection's age (the tunnel's own is `opened`: it outlives its
                // connections when they're replaced ahead of a cut), and its replacement.
                let mut connection_opened = std::time::Instant::now();
                let mut rotate_at = rotate_after(&cuts).map(|after| tokio::time::Instant::now() + after);
                let mut rotation: Option<tokio::task::JoinHandle<Result<(Down, Up), String>>> = None;
                // UDP tried again beside this tunnel, where it ends at a relay ([`UDP_AGAIN`]).
                // When the server last answered a ping, and whether the connection being opened
                // beside is for its silence ([`RESCUE_AFTER`]) rather than ahead of a cut.
                let mut last_pong = std::time::Instant::now();
                let mut rescue = false;
                let mut udp_again_in = UDP_AGAIN;
                let mut udp_again_at = udp.filter(|_| udp_failed < UDP_GIVE_UP).map(|_| tokio::time::Instant::now() + udp_again_in);
                let mut udp_opening: Option<tokio::task::JoinHandle<Option<(OwnUdp, carry::Token)>>> = None;
                let mut replaced = 0u32;
                // The tunnel moves to the connection `$new`, opened beside this one.
                macro_rules! move_to {
                    ($new:expr) => {{
                        let (new_down, new_up) = $new;
                        let old = (std::mem::replace(&mut down, new_down), std::mem::replace(&mut up, new_up));
                        if rescue {
                            info!(
                                "Tunnel: moved to a new connection (the old one, {} s old, had answered nothing for {} ms)",
                                connection_opened.elapsed().as_secs(),
                                last_pong.elapsed().as_millis()
                            );
                            // A cut, for replacing the next ones ahead of it.
                            if connection_opened.elapsed() >= SHORT_LIFE {
                                cuts.push(connection_opened.elapsed());
                                if cuts.len() > 8 {
                                    cuts.remove(0);
                                }
                            }
                            rescue = false;
                        } else {
                            info!(
                                "Tunnel: moved to a new connection ahead of a cut (the old one was {} s old)",
                                connection_opened.elapsed().as_secs()
                            );
                        }
                        tokio::spawn(finish_old(old.0, old.1, Arc::clone(&forwarders)));
                        connection_opened = std::time::Instant::now();
                        last_rx = std::time::Instant::now();
                        last_pong = std::time::Instant::now();
                        sent = None;
                        replaced += 1;
                        rotate_at = rotate_after(&cuts).map(|after| tokio::time::Instant::now() + after);
                    }};
                }
                let why: String = 'tunnel: loop {
                    let why: String = loop {
                        // A server that acknowledges tunnels is waited on for it, a little.
                        let taken_by = tokio::time::sleep_until((proof_sent + TAKEN_WITHIN).into());
                        tokio::select! {
                            () = taken_by, if !taken && acks() => {
                                break format!("the server didn't take it within {} s", TAKEN_WITHIN.as_secs());
                            }
                            // Time to replace this connection: a new one beside it.
                            () = async { tokio::time::sleep_until(rotate_at.unwrap_or_else(tokio::time::Instant::now)).await },
                                if rotate_at.is_some() && rotation.is_none() && taken && acks() =>
                            {
                                rotate_at = None;
                                if let Some(proof) = crate::hooks::nat::tunnel_proof() {
                                    rotation = Some(tokio::spawn(open_taken(url.clone(), proof)));
                                }
                            }
                            // Time to try UDP again: an open beside this tunnel. The relay's answer
                            // makes the tunnel that one (it ends this connection).
                            () = async { tokio::time::sleep_until(udp_again_at.unwrap_or_else(tokio::time::Instant::now)).await },
                                if udp_again_at.is_some() && udp_opening.is_none() && rotation.is_none() && taken =>
                            {
                                udp_again_at = None;
                                if let (Some(helper), Some(proof)) = (udp, crate::hooks::nat::tunnel_proof()) {
                                    udp_opening = Some(tokio::spawn(udp_open(helper, proof, UDP_OPENS)));
                                }
                            }
                            over_udp_again = async { udp_opening.as_mut().expect("checked").await }, if udp_opening.is_some() => {
                                udp_opening = None;
                                match over_udp_again {
                                    Ok(Some(open)) => {
                                        back_over_udp = Some(open);
                                        break String::new();
                                    }
                                    _ => {
                                        udp_failed += 1;
                                        udp_again_in = (udp_again_in * 2).min(UDP_AGAIN_MAX);
                                        udp_again_at = (udp_failed < UDP_GIVE_UP).then(|| tokio::time::Instant::now() + udp_again_in);
                                    }
                                }
                            }
                            opened_beside = async { rotation.as_mut().expect("checked").await }, if rotation.is_some() => {
                                rotation = None;
                                match opened_beside {
                                    Ok(Ok(new)) => move_to!(new),
                                    // Its silence is the whole path's, it seems: ended below.
                                    Ok(Err(e)) if rescue => {
                                        rescue = false;
                                        info!("Tunnel: no new connection beside the silent one ({e})");
                                        rotate_at = rotate_after(&cuts).map(|after| tokio::time::Instant::now() + after);
                                    }
                                    Ok(Err(e)) => {
                                        info!("Tunnel: no new connection ahead of a cut ({e}); trying again in {} s", ROTATE_RETRY.as_secs());
                                        rotate_at = Some(tokio::time::Instant::now() + ROTATE_RETRY);
                                    }
                                    Err(_) => rotate_at = Some(tokio::time::Instant::now() + ROTATE_RETRY),
                                }
                            }
                            _ = ping.tick() => {
                                // By its pongs on a server that takes tunnels over: what it sends
                                // still arrives for a while on a path that takes nothing there.
                                let (silent, silent_for) = if acks() { (last_pong.elapsed(), SILENT_FOR) } else { (last_rx.elapsed(), SILENT_FOR_OLD_SERVER) };
                                if silent > silent_for {
                                    break format!("nothing from the server for {} s", silent.as_secs());
                                }
                                if taken && acks() && rotation.is_none() && udp_opening.is_none() && last_pong.elapsed() > RESCUE_AFTER {
                                    if let Some(proof) = crate::hooks::nat::tunnel_proof() {
                                        rescue = true;
                                        rotate_at = None;
                                        rotation = Some(tokio::spawn(open_taken(url.clone(), proof)));
                                    }
                                }
                                let nonce = rand::random::<[u8; 8]>();
                                // The round trip is the first unanswered ping's.
                                if sent.is_none() {
                                    sent = Some((nonce, std::time::Instant::now()));
                                }
                                let nonce = sent.map_or(nonce, |(n, _)| n);
                                if let Err(e) = send(&mut down, Ws::Ping(nonce.to_vec().into())).await {
                                    break e;
                                }
                            }
                            out = from_game.recv() => {
                                let Some(out) = out else { return };
                                bytes_up += out.len() as u64;
                                if let Err(e) = send(&mut down, Ws::Binary(out.into())).await {
                                    break e;
                                }
                            }
                            message = up.next() => match message {
                                Some(Ok(Ws::Binary(data))) => {
                                    last_rx = std::time::Instant::now();
                                    bytes_down += data.len() as u64;
                                    let Some((service, datagram)) = tunnel::parse(&data) else { continue };
                                    // The server's "taken": it knows this tunnel's name now.
                                    if service == tunnel::AUTH {
                                        if !taken {
                                            taken = true;
                                            SERVER_ACKS.store(true, std::sync::atomic::Ordering::Relaxed);
                                            let after = proof_sent.elapsed();
                                            if after >= Duration::from_secs(2) {
                                                warn!("Tunnel: the server took it {} s after the proof (a slow path)", after.as_secs());
                                            }
                                        }
                                        continue;
                                    }
                                    deliver(&forwarders, service, datagram);
                                }
                                Some(Ok(Ws::Pong(data))) => {
                                    last_rx = std::time::Instant::now();
                                    last_pong = std::time::Instant::now();
                                    note_pong(&mut sent, &data);
                                }
                                Some(Ok(Ws::Close(frame))) => break match frame {
                                    Some(f) => format!("the server's side closed it ({})", u16::from(f.code)),
                                    None => "the server's side closed it".into(),
                                },
                                None => break "the connection ended without a close".into(),
                                Some(Err(e)) => break format!("an error: {e}"),
                                Some(Ok(_)) => last_rx = std::time::Instant::now(),
                            }
                        }
                    };
                    // Ended while UDP was being tried again: the relay ends this connection the
                    // moment it takes the tunnel over UDP, which can come before its answer here.
                    if let Some(mut opening) = udp_opening.take() {
                        if back_over_udp.is_none() {
                            match tokio::time::timeout(UDP_OPEN_WAIT * UDP_OPENS, &mut opening).await {
                                Ok(Ok(Some(open))) => back_over_udp = Some(open),
                                Ok(_) => {}
                                Err(_) => opening.abort(),
                            }
                        }
                    }
                    if back_over_udp.is_some() {
                        break 'tunnel String::new();
                    }
                    // Ended while its replacement was opening: the server ends the old one the
                    // moment it takes the new, which can come before the new one's word here.
                    if let Some(mut opening) = rotation.take() {
                        if let Ok(Ok(Ok(new))) = tokio::time::timeout(TAKEN_WITHIN, &mut opening).await {
                            move_to!(new);
                            continue 'tunnel;
                        }
                        opening.abort();
                    }
                    break 'tunnel why;
                };
                // Moved back over UDP: not a cut. What the relay had sent down this connection
                // still goes to the game.
                if back_over_udp.is_some() {
                    info!(
                        "Tunnel: back over UDP after {} s over HTTPS ({bytes_up} bytes up, {bytes_down} down)",
                        opened.elapsed().as_secs()
                    );
                    tokio::spawn(finish_old(down, up, Arc::clone(&forwarders)));
                    continue;
                }
                // A connection the server never took isn't a short tunnel in TL's sense.
                let never_taken = !taken && acks();
                let lived = opened.elapsed();
                let moved = if replaced > 0 {
                    format!(", moved to a new connection {replaced} times")
                } else {
                    String::new()
                };
                warn!(
                    "Tunnel: closed after {} s ({bytes_up} bytes up, {bytes_down} down{moved}; {why}); opening it again",
                    lived.as_secs()
                );
                dropped_at = Some(std::time::Instant::now());
                // A connection that had lasted and was cut: how old it was (the oldest forgotten).
                if !never_taken && connection_opened.elapsed() >= SHORT_LIFE {
                    cuts.push(connection_opened.elapsed());
                    if cuts.len() > 8 {
                        cuts.remove(0);
                    }
                    if let (ROTATE_AFTER_CUTS, Some(after)) = (cuts.len(), rotate_after(&cuts)) {
                        info!(
                            "Tunnel: {} connections cut in this run; from now each is replaced by a new one after {} s, ahead of the cut",
                            cuts.len(),
                            after.as_secs()
                        );
                    }
                }
                short = if never_taken {
                    short
                } else if lived < SHORT_LIFE {
                    short + 1
                } else {
                    0
                };
                if short >= SHORT_RUNS && !TOLD_SHORT.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    crate::community::tell(
                        "Your connection keeps being cut",
                        "Your connection to the server keeps being cut, most likely by your network or internet provider. A VPN or another network may help.",
                    );
                }
                if let Some(slow) = slowed_reopen(short) {
                    warn!(
                        "Tunnel: {short} closed within {} s of opening in a row; waiting {} s before opening it again",
                        SHORT_LIFE.as_secs(),
                        slow.as_secs()
                    );
                    tokio::time::sleep(slow).await;
                    continue;
                }
                // A tunnel that had lasted is opened again at once (0.5.8: the second it used
                // to wait was most of the gap the game saw); a failed try waits, below.
                if lived >= SHORT_LIFE {
                    continue;
                }
            }
            Err(e) => warn!("Tunnel: couldn't open ({e}); trying again in {} s", wait.as_secs()),
        }
        // The game gives up on a silent player after about 10 s (the gamebox, 2026-11-15: an 8 s
        // drop with the doubling wait reopened after 15 s, and the match was lost). While the
        // server keeps the player's place, try every second; then wait longer each time.
        if dropped_at.is_some_and(|t| t.elapsed() < RESUME_WINDOW) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

/// TLS with the usual web roots (the server's certificate is a public one, Caddy's), on ring as
/// the rest of the add-on's TLS is.
fn connector() -> Option<tokio_tungstenite::Connector> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .ok()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Some(tokio_tungstenite::Connector::Rustls(Arc::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tunnel over UDP against a stand-in relay: a relay that says nothing isn't waited on
    /// long; one that takes the open gets the game's datagrams with its token, its datagrams
    /// reach the game's socket, its answer to "still here" gives the round trip, and when it
    /// sends nothing back the tunnel ends in about [`UDP_SILENT_FOR`], though its other
    /// datagrams still come (the WebSocket is next).
    #[test]
    fn a_tunnel_over_udp_opens_carries_and_ends_when_the_relay_goes_silent() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async {
            let v4 = |s: &tokio::net::UdpSocket| match s.local_addr().unwrap() {
                std::net::SocketAddr::V4(a) => a,
                std::net::SocketAddr::V6(_) => unreachable!(),
            };
            // Nobody answers.
            let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let began = std::time::Instant::now();
            assert!(udp_open(v4(&silent), b"proof".to_vec(), UDP_OPENS).await.is_none());
            assert!(began.elapsed() < UDP_OPEN_WAIT * (UDP_OPENS + 1));
            assert!(
                !own_socket(0) && UDP_PORT.load(std::sync::atomic::Ordering::Relaxed) == 0,
                "the socket is forgotten with it"
            );
            // A relay: takes the open, answers "still here" and each datagram, until told to stop.
            let relay = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let relay_at = v4(&relay);
            let (seen_tx, mut seen) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
            let quiet = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = Arc::clone(&quiet);
            tokio::spawn(async move {
                let token = [7u8; 8];
                let mut buf = [0u8; 2048];
                while let Ok((n, from)) = relay.recv_from(&mut buf).await {
                    let quiet = stop.load(std::sync::atomic::Ordering::Relaxed);
                    if let Some((nonce, proof)) = carry::parse_open(&buf[..n]) {
                        assert_eq!(proof, b"proof");
                        let _ = relay.send_to(&carry::taken(nonce, token), from).await;
                    } else if let Some((t, message)) = carry::parse_data(&buf[..n]) {
                        assert_eq!(t, token);
                        if message == [tunnel::AUTH] {
                            // Quiet: nothing sent back, though the relay's own datagrams still go.
                            if quiet {
                                let _ = relay.send_to(&carry::data(token, &tunnel::frame(tunnel::LOGIN, b"more")), from).await;
                            } else {
                                let _ = relay.send_to(&carry::data(token, message), from).await;
                            }
                        } else {
                            let _ = seen_tx.send(message.to_vec()).await;
                            let _ = relay.send_to(&carry::data(token, &tunnel::frame(tunnel::LOGIN, b"answer")), from).await;
                        }
                    }
                }
            });
            // The game's side of the sign-in's forwarder.
            let game = UdpSocket::bind("127.0.0.1:0").unwrap();
            game.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let forwarder = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            GAME.lock().unwrap()[usize::from(tunnel::LOGIN)].from_game(game.local_addr().unwrap(), b"");
            let forwarders: Vec<Forwarder> = vec![(tunnel::LOGIN, relay_at, relay_at, forwarder)];
            let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
            *RTT.lock().unwrap() = None;
            let open = udp_open(relay_at, b"proof".to_vec(), UDP_OPENS).await.expect("the relay takes the open");
            assert!(own_socket(open.0 .1), "its socket is the tunnel's own while it's open");
            // No server at the standby connection's address: none comes back with the end.
            let carried = tokio::spawn(async move { over_udp(open, relay_at, "wss://127.0.0.1:9/tunnel", &forwarders, &mut rx, false).await });
            tx.send(tunnel::frame(tunnel::LOGIN, b"sign in")).await.unwrap();
            let got = tokio::time::timeout(Duration::from_secs(5), seen.recv()).await.unwrap().unwrap();
            assert_eq!(tunnel::parse(&got), Some((tunnel::LOGIN, &b"sign in"[..])));
            let mut buf = [0u8; 64];
            let (n, _) = tokio::task::spawn_blocking(move || game.recv_from(&mut buf).map(|(n, a)| (buf[..n].to_vec(), a)))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(n, b"answer");
            tokio::time::sleep(UDP_PING_EVERY + Duration::from_millis(500)).await;
            assert!(RTT.lock().unwrap().is_some(), "the round trip from the relay's answer");
            quiet.store(true, std::sync::atomic::Ordering::Relaxed);
            let went_quiet = std::time::Instant::now();
            let ended = tokio::time::timeout(UDP_SILENT_FOR + UDP_STANDBY_WAIT + UDP_PING_EVERY * 3, carried)
                .await
                .expect("ends when the relay sends nothing back")
                .unwrap();
            assert!(matches!(ended, OverUdp::Ended(lived, None) if lived >= UDP_SILENT_FOR));
            assert!(went_quiet.elapsed() >= UDP_SILENT_FOR - UDP_PING_EVERY);
            assert_eq!(UDP_PORT.load(std::sync::atomic::Ordering::Relaxed), 0, "the socket is forgotten with the tunnel");
        });
    }

    /// TL: a tunnel that keeps being cut reopens as usual twice, then after 30 s, then a minute.
    #[test]
    fn a_tunnel_that_keeps_being_cut_reopens_more_slowly() {
        assert_eq!(slowed_reopen(0), None);
        assert_eq!(slowed_reopen(SHORT_RUNS - 1), None, "the usual quick reopen, for the server's resume window");
        assert_eq!(slowed_reopen(SHORT_RUNS), Some(Duration::from_secs(30)));
        assert_eq!(slowed_reopen(SHORT_RUNS + 5), Some(Duration::from_secs(60)));
    }

    /// 0.5.8: connections are replaced ahead of a cut only once two that had lasted were cut,
    /// at 0.6 of the shortest one's age, between two and ten minutes.
    #[test]
    fn a_connection_is_replaced_ahead_of_the_cut_once_two_were_cut() {
        let s = Duration::from_secs;
        assert_eq!(rotate_after(&[]), None);
        assert_eq!(rotate_after(&[s(613)]), None, "one cut is no pattern");
        assert_eq!(rotate_after(&[s(613), s(620)]), Some(s(613).mul_f32(0.6)), "TamaPro's ten minutes: at about six");
        assert_eq!(rotate_after(&[s(613), s(140)]), Some(ROTATE_MIN), "never more often than every two minutes");
        assert_eq!(rotate_after(&[s(5142), s(1905)]), Some(ROTATE_MAX), "nor later than ten");
    }

    /// T: a pong for the ping in flight gives the round trip; another is ignored.
    #[test]
    fn a_pong_for_the_ping_sent_is_the_round_trip() {
        let mut sent = Some(([1u8; 8], std::time::Instant::now() - Duration::from_millis(40)));
        note_pong(&mut sent, &[2u8; 8]);
        assert!(sent.is_some(), "not ours: still waiting");
        note_pong(&mut sent, &[1u8; 8]);
        assert!(sent.is_none());
        let (ms, _) = RTT.lock().unwrap().unwrap();
        assert!((40..1000).contains(&ms), "{ms}");
    }

    #[test]
    fn a_forwarders_reply_is_known_by_its_port_from_this_pcs_own_addresses() {
        let server = SocketAddrV4::new(std::net::Ipv4Addr::new(45, 77, 50, 224), 21128);
        *MAP.write().unwrap() = vec![(tunnel::HELPER, server, SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 50000))];
        let lan = std::net::Ipv4Addr::new(192, 168, 1, 20);
        assert_eq!(redirect(server), Some(SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 50000)));
        assert_eq!(from_forwarder(SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 50000)), Some(server));
        assert_eq!(from_forwarder(SocketAddrV4::new(lan, 50000)), None, "not one of this PC's addresses yet");
        own_address(lan);
        assert_eq!(from_forwarder(SocketAddrV4::new(lan, 50000)), Some(server), "the game bound a socket to it");
        assert_eq!(from_forwarder(SocketAddrV4::new(lan, 50001)), None, "another port");
        assert_eq!(from_forwarder(SocketAddrV4::new(std::net::Ipv4Addr::new(192, 168, 1, 30), 50000)), None, "another machine");
        own_address(std::net::Ipv4Addr::UNSPECIFIED);
        assert!(!own(std::net::Ipv4Addr::UNSPECIFIED));
        MAP.write().unwrap().clear();
    }
    /// A packet of the game's sign-in protocol: its kind and flags, the session number, and for
    /// a handshake packet the signature it carries.
    fn packet(kind: u8, session: u8, handshake: Option<u32>) -> Vec<u8> {
        let mut p = vec![0x3f, 0x31, kind, session];
        p.extend_from_slice(&0x6815_6800u32.to_le_bytes());
        p.extend_from_slice(&[1, 0]);
        if let Some(signature) = handshake {
            p.extend_from_slice(&signature.to_le_bytes());
        }
        p.extend_from_slice(b"payload");
        p
    }

    #[test]
    fn a_reply_goes_to_its_connections_socket_not_to_the_one_that_sent_last() {
        const SYN: u8 = 0;
        const CONNECT: u8 = 1;
        const DATA: u8 = 2;
        const ACK: u8 = 1 << 3;
        let at = |port: u16| std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let (first, second, match_socket) = (at(54704), at(54706), at(13000));
        let mut route = Route::new();
        assert_eq!(route.to_game(&packet(DATA, 5, None)), None);
        // The first connection: the server's session number for it is 91.
        route.from_game(first, &packet(SYN, 10, Some(0)));
        assert_eq!(route.to_game(&packet(SYN | ACK, 0, Some(0x1111))), Some(first));
        route.from_game(first, &packet(CONNECT, 10, Some(0x6815_6800)));
        assert_eq!(route.to_game(&packet(CONNECT | ACK, 91, Some(0))), Some(first));
        // The second opens while the first is in use: 189.
        route.from_game(second, &packet(SYN, 11, Some(0)));
        route.from_game(first, &packet(DATA, 10, None));
        assert_eq!(
            route.to_game(&packet(SYN | ACK, 0, Some(0x2222))),
            Some(second),
            "a handshake's answer after the other connection sent"
        );
        route.from_game(second, &packet(CONNECT, 11, Some(0x6815_6800)));
        route.from_game(first, &packet(DATA, 10, None));
        assert_eq!(route.to_game(&packet(CONNECT | ACK, 189, Some(0))), Some(second));
        // The first asks; the second sends before the answer comes.
        route.from_game(first, &packet(DATA, 10, None));
        route.from_game(second, &packet(3, 11, None));
        assert_eq!(route.to_game(&packet(DATA, 91, None)), Some(first));
        assert_eq!(route.to_game(&packet(DATA | ACK, 91, None)), Some(first));
        assert_eq!(route.to_game(&packet(3 | ACK, 189, None)), Some(second));
        // The match socket's address ask isn't a connection's: its answer goes back to it,
        // whichever connection sent since, and whatever its fourth byte.
        route.from_game(match_socket, b"\x00\x00\x05\x5bask");
        route.from_game(first, &packet(DATA, 10, None));
        assert_eq!(route.to_game(b"\x00\x00\x05\x5bask udp:/address=1.2.3.4;port=5\0"), Some(match_socket));
        // The first socket connects again: the new handshake's answers go to it, and its
        // earlier connection is forgotten.
        route.from_game(first, &packet(SYN, 12, Some(0)));
        assert_eq!(route.to_game(&packet(SYN | ACK, 0, Some(0x3333))), Some(first));
        route.from_game(first, &packet(CONNECT, 12, Some(0x6815_6800)));
        route.from_game(second, &packet(DATA, 11, None));
        assert_eq!(route.to_game(&packet(CONNECT | ACK, 189, Some(0))), Some(first));
        assert!(!route.made.contains(&(91, first)));
        // Two connections with one session number: the one that sent last.
        assert_eq!(route.to_game(&packet(DATA, 189, None)), Some(second));
        route.from_game(first, &packet(DATA, 12, None));
        assert_eq!(route.to_game(&packet(DATA, 189, None)), Some(first));
        // A connect answered twice (the game sent it again): still that socket's.
        assert_eq!(route.to_game(&packet(CONNECT | ACK, 189, Some(0))), Some(first));
    }
}
