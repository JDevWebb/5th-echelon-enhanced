//! The TCP tunnel (0.5.2's T): for a player whose network blocks UDP (KazakhBro's mobile data,
//! 4 Nov), the game's datagrams come in one WebSocket over HTTPS. Caddy takes it on 443
//! (`/tunnel`) and proxies it here, on the machine only; each tunnel gets a UDP socket on
//! 127.0.0.1 and its datagrams go from there to the same services the game would reach over UDP
//! (the sign-in, the secure service, the NAT helper), and what comes back goes down the tunnel.
//!
//! - The first message proves the name ([`crate::nat_helper::tunnel_auth`]: a signed probe with
//!   its ticket, or at a relay the signed relay pass the relay would answer with one), the same
//!   proof a relayed player gives: a tunnel is no wider a door than the relay.
//! - One tunnel per name (a new one replaces it), [`MAX_PER_IP`] per address and [`MAX_TUNNELS`]
//!   in all, each at most [`BYTES_PER_SEC`] (a relayed player's traffic and some).
//! - A tunnelled player is always relayed: the helper sees them at a loopback address, which no
//!   other player can reach, and relays them (no mapping).
//! - Their real address (from Caddy's `X-Forwarded-For`, believed only from 127.0.0.1) is kept by
//!   loopback port ([`real_ip`]) for the places that key on an address ([`source_ip`]: the
//!   sign-in, the helper, the per-address limits).
//! - The caps (0.5.5): signing in through a relay (SR) puts every such player's game in a tunnel
//!   at their relay, players behind a carrier's NAT share an address, and the per-address limits
//!   read the real address now, so 24 in all and 3 an address (0.5.2's, set while every tunnel
//!   counted as 127.0.0.1) became 96 and 8.

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use futures_util::SinkExt;
use futures_util::StreamExt;
use nat_proto::carry;
use nat_proto::tunnel;
use slog::info;
use slog::warn;
use slog::Logger;
use tokio_tungstenite::tungstenite::Message as Ws;

/// The most tunnels at once, and from one address.
pub const MAX_TUNNELS: usize = 96;
pub const MAX_PER_IP: usize = 8;
/// Each tunnel's bytes a second, both ways together, averaged over a few seconds.
pub const BYTES_PER_SEC: f64 = 256.0 * 1024.0;
/// Keepalive: carriers drop idle TCP too.
const PING_EVERY: Duration = Duration::from_secs(20);
/// A tunnel that has sent nothing (its pongs to our pings too) for this long is dead on the
/// player's side though the server never saw it close (0.5.8: TamaPro's carrier cut a tunnel,
/// the server held it for 620 s until a newer one replaced it, and the new one got a new port).
/// Closing it parks its socket for the name's next tunnel, as a clean close does. Two missed
/// pings of 0.5.7's add-on (every 15 s; 0.5.8's pings every second). Looked at every
/// [`SILENCE_CHECK`], not with our own pings: by those it ended anywhere up to 55 s in (the
/// test network, 4 Dec 2026).
const SILENT_FOR: Duration = Duration::from_secs(35);
const SILENCE_CHECK: Duration = Duration::from_secs(5);
/// A send down a tunnel that doesn't finish in this is to a player whose end isn't taking it
/// (a dead path with a full buffer): the tunnel ends then, not when TCP gives up (minutes).
const SEND_WITHIN: Duration = Duration::from_secs(8);
/// The first message must come within this.
const AUTH_WITHIN: Duration = Duration::from_secs(10);
/// A closed tunnel's socket is kept this long for the name's next tunnel: a carrier dropping the
/// WebSocket for a moment leaves the game's connection and relay registration as they were
/// (the services know the player by that socket's port).
const RESUME_WITHIN: Duration = Duration::from_secs(30);

/// Closed tunnels' sockets, by name, kept for [`RESUME_WITHIN`].
fn parked() -> std::sync::MutexGuard<'static, HashMap<String, (Instant, std::sync::Arc<tokio::net::UdpSocket>)>> {
    static PARKED: std::sync::LazyLock<Mutex<HashMap<String, (Instant, std::sync::Arc<tokio::net::UdpSocket>)>>> = std::sync::LazyLock::new(Mutex::default);
    PARKED.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Where each tunnel's datagrams go: the services' ports, on this machine or (the sign-in and
/// the secure service, at a relay) the network's matchmaking server ([`Upstream`]).
#[derive(Debug, Clone, Copy)]
pub struct Services {
    pub login: u16,
    pub secure: u16,
    pub helper: u16,
    pub upstream: Upstream,
}

/// Where the sign-in and the secure service are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upstream {
    /// On this machine (a game server).
    Local,
    /// At the network's matchmaking server (a relay, 0.5.5's SR): a player whose own route to
    /// it loses the answers signs in through their relay. The relay tells it whose datagrams
    /// they are and the player's real address over the link ([`crate::relays::tunnelled`]).
    Matchmaking,
    /// At this address (tests).
    #[cfg(test)]
    At(std::net::IpAddr),
}

impl Services {
    /// Where the sign-in and the secure service are now: none at a relay before the coordinator
    /// named the network's matchmaking server.
    fn upstream_ip(self) -> Option<IpAddr> {
        match self.upstream {
            Upstream::Local => Some(IpAddr::from([127, 0, 0, 1])),
            Upstream::Matchmaking => crate::relays::matchmaking_ip().map(IpAddr::from),
            #[cfg(test)]
            Upstream::At(ip) => Some(ip),
        }
    }

    fn target(self, service: u8) -> Option<SocketAddr> {
        match service {
            tunnel::LOGIN => Some(SocketAddr::new(self.upstream_ip()?, self.login)),
            tunnel::SECURE => Some(SocketAddr::new(self.upstream_ip()?, self.secure)),
            tunnel::HELPER => Some(SocketAddr::new(IpAddr::from([127, 0, 0, 1]), self.helper)),
            _ => None,
        }
    }

    fn service(self, from: SocketAddr) -> Option<u8> {
        [tunnel::LOGIN, tunnel::SECURE, tunnel::HELPER].into_iter().find(|s| self.target(*s) == Some(from))
    }
}

/// A tunnel that's open: its socket, and what tells it a newer tunnel for the name took over.
struct Live {
    socket: std::sync::Arc<tokio::net::UdpSocket>,
    replaced: std::sync::Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct Open {
    /// By name: the tunnel's id (a newer one replaces it).
    by_name: HashMap<String, u64>,
    /// By id: the player's real address.
    by_id: HashMap<u64, IpAddr>,
    /// By loopback port: the player's real address.
    by_port: HashMap<u16, IpAddr>,
    /// By id: the open tunnel's socket and its replacement signal.
    live: HashMap<u64, Live>,
    next: u64,
}

impl Open {
    /// Whether an open tunnel holds the socket on loopback port `port`.
    fn port_held(&self, port: u16) -> bool {
        self.live.values().any(|l| l.socket.local_addr().is_ok_and(|a| a.port() == port))
    }
}

static OPEN: std::sync::LazyLock<Mutex<Open>> = std::sync::LazyLock::new(Mutex::default);

fn open() -> std::sync::MutexGuard<'static, Open> {
    OPEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The real address of the tunnelled player behind loopback port `port`, if it's a tunnel's.
pub fn real_ip(port: u16) -> Option<IpAddr> {
    open().by_port.get(&port).copied()
}

/// For tests elsewhere: loopback port `port` is a tunnel's, its player at `ip`.
#[cfg(test)]
pub(crate) fn test_tunnel_at(port: u16, ip: IpAddr) {
    open().by_port.insert(port, ip);
}

/// The address a datagram from `src` stands for: a tunnel's player's real address when `src` is
/// a tunnel's loopback socket, or a relay's port its tunnelled player signs in through (SR),
/// else `src`'s own.
pub fn source_ip(src: SocketAddr) -> IpAddr {
    if src.ip().is_loopback() {
        if let Some(ip) = real_ip(src.port()) {
            return ip;
        }
    }
    if let Some(ip) = crate::relays::forwarded_ip(src) {
        return ip;
    }
    src.ip()
}

/// Whether a new tunnel from `ip` may open now.
fn admits(o: &Open, ip: IpAddr) -> Result<(), &'static str> {
    if o.by_id.len() >= MAX_TUNNELS {
        return Err("the server's tunnels are all in use");
    }
    if o.by_id.values().filter(|i| **i == ip).count() >= MAX_PER_IP {
        return Err("too many tunnels from this address");
    }
    Ok(())
}

/// The player's address: Caddy's `X-Forwarded-For` (its last entry, the one Caddy added) when
/// the connection is from this machine, else the connection's own.
fn real_address(peer: SocketAddr, forwarded: Option<&str>) -> IpAddr {
    if peer.ip().is_loopback() {
        if let Some(ip) = forwarded.and_then(|f| f.rsplit(',').next()).and_then(|ip| ip.trim().parse().ok()) {
            return ip;
        }
    }
    peer.ip()
}

/// A connection's id as the add-on sends it ([`tunnel::ID_HEADER`]): `<8 hex>-<n>`, nothing else
/// (it goes into the log).
fn connection_id(header: &str) -> Option<String> {
    let (run, n) = header.split_once('-')?;
    (run.len() == 8 && run.bytes().all(|b| b.is_ascii_hexdigit()) && !n.is_empty() && n.len() <= 6 && n.bytes().all(|b| b.is_ascii_digit())).then(|| header.to_string())
}

/// A token bucket of bytes.
struct Rate {
    at: Instant,
    allowance: f64,
}

impl Rate {
    fn new() -> Self {
        Self {
            at: Instant::now(),
            allowance: BYTES_PER_SEC * 2.0,
        }
    }

    fn take(&mut self, bytes: usize) -> bool {
        let now = Instant::now();
        self.allowance = (self.allowance + now.duration_since(self.at).as_secs_f64() * BYTES_PER_SEC).min(BYTES_PER_SEC * 4.0);
        self.at = now;
        #[allow(clippy::cast_precision_loss)]
        let bytes = bytes as f64;
        if self.allowance < bytes {
            return false;
        }
        self.allowance -= bytes;
        true
    }
}

type WsStream = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// What carries a tunnel's messages to and from the player.
enum Link {
    /// The WebSocket (behind Caddy).
    Ws {
        down: futures_util::stream::SplitSink<WsStream, Ws>,
        up: futures_util::stream::SplitStream<WsStream>,
    },
    /// Datagrams on the helper's port ([`carry`], 0.5.8), handed over by [`carried`].
    Udp {
        rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
        to: std::sync::Arc<Carried>,
    },
}

/// What came from the player.
enum In {
    /// A tunnel message (a service and its datagram).
    Message(Vec<u8>),
    /// Anything else that shows the player is there.
    Alive,
    Closed(String),
    Error(String),
}

impl Link {
    /// For the log's line.
    fn how(&self) -> &'static str {
        match self {
            Link::Ws { .. } => "",
            Link::Udp { .. } => ", over UDP",
        }
    }

    /// Tells the player's side the tunnel is taken (the WebSocket's; over UDP the token said so).
    async fn taken(&mut self) {
        if let Link::Ws { down, .. } = self {
            let _ = down.send(Ws::Binary(tunnel::frame(tunnel::AUTH, &[]).into())).await;
        }
    }

    async fn next(&mut self) -> In {
        match self {
            Link::Ws { up, .. } => match up.next().await {
                Some(Ok(Ws::Binary(data))) => In::Message(data.into()),
                Some(Ok(Ws::Close(Some(f)))) => In::Closed(format!("the player's side closed it ({})", u16::from(f.code))),
                Some(Ok(Ws::Close(None))) => In::Closed("the player's side closed it".into()),
                None => In::Closed("the connection ended without a close".into()),
                Some(Ok(_)) => In::Alive,
                Some(Err(e)) => In::Error(e.to_string()),
            },
            Link::Udp { rx, to } => match rx.recv().await {
                // The player's "still here": sent back, so their side knows the way is open.
                Some(message) if message == [tunnel::AUTH] => {
                    to.send(&message);
                    In::Alive
                }
                Some(message) => In::Message(message),
                None => In::Closed("its token was dropped".into()),
            },
        }
    }

    /// Sends a tunnel message down. `Err(None)`: the player's side took nothing in time.
    async fn send(&mut self, message: Vec<u8>) -> Result<(), Option<String>> {
        match self {
            Link::Ws { down, .. } => match tokio::time::timeout(SEND_WITHIN, down.send(Ws::Binary(message.into()))).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(Some(e.to_string())),
                Err(_) => Err(None),
            },
            Link::Udp { to, .. } => {
                to.send(&message);
                Ok(())
            }
        }
    }

    /// The server's own check of the WebSocket (over UDP the player's side asks).
    async fn ping(&mut self) -> Result<(), Option<String>> {
        match self {
            Link::Ws { down, .. } => match tokio::time::timeout(SEND_WITHIN, down.send(Ws::Ping(Vec::new().into()))).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(Some(e.to_string())),
                Err(_) => Err(None),
            },
            Link::Udp { .. } => Ok(()),
        }
    }
}

/// A tunnel over UDP's way to its player: the helper's socket, the token, and where the
/// player's datagrams last came from.
struct Carried {
    socket: std::net::UdpSocket,
    token: carry::Token,
    at: Mutex<std::net::SocketAddrV4>,
}

impl Carried {
    fn send(&self, message: &[u8]) {
        let at = *self.at.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = self.socket.send_to(&carry::data(self.token, message), at);
    }
}

/// An open tunnel over UDP, by token: where its datagrams go, and the open that made it (the
/// player's side sends it again until it hears; the same open gets the same token).
struct Carry {
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    to: std::sync::Arc<Carried>,
    opened: (std::net::SocketAddrV4, u32),
}

fn carries() -> std::sync::MutexGuard<'static, HashMap<carry::Token, Carry>> {
    static CARRIES: std::sync::LazyLock<Mutex<HashMap<carry::Token, Carry>>> = std::sync::LazyLock::new(Mutex::default);
    CARRIES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What [`carried`] needs of the tunnel's runtime (from [`serve`]).
static CARRIER: std::sync::OnceLock<(tokio::runtime::Handle, Services, Logger)> = std::sync::OnceLock::new();

/// The helper's receive loop hands every datagram here first: whether it was the tunnel's
/// ([`carry`]: an open, or a tunnel's data), and so dealt with. `socket`: the helper's, which
/// the answers go out of (the player's NAT lets in what comes from where they sent).
pub fn carried(socket: &std::net::UdpSocket, src: std::net::SocketAddrV4, data: &[u8]) -> bool {
    if !carry::is(data) {
        return false;
    }
    // Never from this machine: a tunnel's own socket is a loopback one, and a tunnel inside a
    // tunnel would feed itself.
    if src.ip().is_loopback() {
        return true;
    }
    let Some((handle, services, logger)) = CARRIER.get() else { return true };
    carried_by(handle, *services, logger, socket, src, data);
    true
}

fn carried_by(handle: &tokio::runtime::Handle, services: Services, logger: &Logger, socket: &std::net::UdpSocket, src: std::net::SocketAddrV4, data: &[u8]) -> bool {
    if let Some((token, message)) = carry::parse_data(data) {
        if let Some(c) = carries().get(&token) {
            // From another address or port: the player's NAT moved them. The token is theirs.
            let mut at = c.to.at.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if *at != src {
                *at = src;
            }
            drop(at);
            // A full queue drops it, as a full socket buffer would.
            let _ = c.tx.try_send(message.to_vec());
        }
        return true;
    }
    let Some((nonce, proof)) = carry::parse_open(data) else { return true };
    let mut all = carries();
    if let Some((token, _)) = all.iter().find(|(_, c)| c.opened == (src, nonce)) {
        let _ = socket.send_to(&carry::taken(nonce, *token), src);
        return true;
    }
    if all.len() >= MAX_TUNNELS * 2 {
        return true;
    }
    let ip = IpAddr::V4(*src.ip());
    let Some(name) = crate::nat_helper::tunnel_auth(proof, ip) else {
        info!(logger, "Tunnel over UDP from {src}: the proof didn't hold");
        return true;
    };
    let Ok(own) = socket.try_clone() else { return true };
    let token: carry::Token = rand::random();
    let (tx, rx) = tokio::sync::mpsc::channel(512);
    let to = std::sync::Arc::new(Carried {
        socket: own,
        token,
        at: Mutex::new(src),
    });
    all.insert(
        token,
        Carry {
            tx,
            to: std::sync::Arc::clone(&to),
            opened: (src, nonce),
        },
    );
    drop(all);
    let _ = socket.send_to(&carry::taken(nonce, token), src);
    let logger = logger.clone();
    handle.spawn(async move {
        let ended = session(&logger, name, ip, Link::Udp { rx, to }, services, None).await;
        carries().remove(&token);
        if let Err(e) = ended {
            info!(logger, "Tunnel over UDP from {src}: {e}");
        }
    });
    true
}

/// Takes tunnels on `listen` (127.0.0.1: Caddy proxies `/tunnel` to it).
pub async fn serve(logger: Logger, listen: SocketAddr, services: Services) {
    // Tunnels over UDP come by the helper's port ([`carried`]) and run here.
    let _ = CARRIER.set((tokio::runtime::Handle::current(), services, logger.clone()));
    let listener = match tokio::net::TcpListener::bind(listen).await {
        Ok(l) => l,
        Err(e) => {
            warn!(logger, "Tunnel: can't listen on {listen} ({e}); players whose UDP is blocked can't play here");
            return;
        }
    };
    info!(logger, "Tunnel for players whose UDP is blocked on {listen} (behind {})", tunnel::PATH);
    loop {
        let Ok((stream, peer)) = listener.accept().await else { continue };
        let logger = logger.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(&logger, stream, peer, services).await {
                info!(logger, "Tunnel from {peer}: {e}");
            }
        });
    }
}

async fn handle(logger: &Logger, stream: tokio::net::TcpStream, peer: SocketAddr, services: Services) -> Result<(), String> {
    // Small datagrams in a stream: no waiting for more to fill a segment (Nagle) on the way to Caddy.
    let _ = stream.set_nodelay(true);
    let mut forwarded: Option<String> = None;
    // The game's run and this connection's number in it (0.5.8's add-on), for the log.
    let mut connection: Option<String> = None;
    let ws = tokio_tungstenite::accept_hdr_async(stream, |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
        forwarded = req.headers().get("x-forwarded-for").and_then(|v| v.to_str().ok()).map(str::to_string);
        connection = req.headers().get(tunnel::ID_HEADER).and_then(|v| v.to_str().ok()).and_then(connection_id);
        Ok(resp)
    })
    .await
    .map_err(|e| format!("not a WebSocket ({e})"))?;
    let ip = real_address(peer, forwarded.as_deref());
    let (down, mut up) = ws.split();
    // The proof of the name, first.
    let first = tokio::time::timeout(AUTH_WITHIN, up.next()).await.map_err(|_| "no proof in time".to_string())?;
    let Some(Ok(Ws::Binary(first))) = first else { return Err("no proof".into()) };
    let name = match tunnel::parse(&first) {
        Some((tunnel::AUTH, probe)) => crate::nat_helper::tunnel_auth(probe, ip).ok_or("the proof didn't hold")?,
        _ => return Err("no proof".into()),
    };
    session(logger, name, ip, Link::Ws { down, up }, services, connection).await
}

/// A proven tunnel, over the WebSocket or over UDP ([`Link`]): its socket, the datagrams both
/// ways, and its end.
async fn session(logger: &Logger, name: String, ip: IpAddr, mut link: Link, services: Services, connection: Option<String>) -> Result<(), String> {
    // The name's socket from a tunnel that closed a moment ago, or from one still open that has
    // gone quiet (the player's carrier cut it and the server never saw): the same port, so the
    // relay's and the services' knowledge of the player holds. Else a new one.
    let key = identity::name_key(&name);
    let resumed = {
        let mut p = parked();
        p.retain(|_, (at, _)| at.elapsed() < RESUME_WITHIN);
        p.remove(&key).map(|(_, s)| s)
    };
    let taken_over = if resumed.is_none() {
        let o = open();
        o.by_name.get(&key).and_then(|id| o.live.get(id)).map(|l| std::sync::Arc::clone(&l.socket))
    } else {
        None
    };
    let how_resumed = match (&resumed, &taken_over) {
        (Some(_), _) => ", resumed",
        (None, Some(_)) => ", taking over the one that went quiet",
        (None, None) => "",
    };
    // On every address at a relay: its sign-in goes to the matchmaking server elsewhere.
    let bind = if services.upstream == Upstream::Local { "127.0.0.1" } else { "0.0.0.0" };
    let socket = match resumed.or(taken_over) {
        Some(s) => s,
        None => std::sync::Arc::new(tokio::net::UdpSocket::bind((bind, 0)).await.map_err(|e| e.to_string())?),
    };
    let port = socket.local_addr().map_err(|e| e.to_string())?.port();
    let replaced = std::sync::Arc::new(tokio::sync::Notify::new());
    let id = {
        let mut o = open();
        // A tunnel for this name already: the new one replaces it (a reconnect), and the old one
        // is told to go now (it shares the socket when this one took it over).
        if let Some(old) = o.by_name.get(&key).copied() {
            o.by_id.remove(&old);
            if let Some(l) = o.live.remove(&old) {
                l.replaced.notify_one();
            }
        }
        admits(&o, ip).map_err(str::to_string)?;
        o.next += 1;
        let id = o.next;
        o.by_name.insert(key.clone(), id);
        o.by_id.insert(id, ip);
        o.by_port.insert(port, ip);
        o.live.insert(
            id,
            Live {
                socket: std::sync::Arc::clone(&socket),
                replaced: std::sync::Arc::clone(&replaced),
            },
        );
        id
    };
    // At a relay: signing in through it (0.5.5's SR), the sign-in passed on to the matchmaking
    // server; elsewhere a player whose UDP is blocked.
    let forwards = services.upstream == Upstream::Matchmaking;
    info!(
        logger,
        "Tunnel: {name} from {ip} ({}{}); on 127.0.0.1:{port}{}{}",
        if forwards { "signing in through this relay" } else { "their UDP is blocked" },
        link.how(),
        how_resumed,
        connection.as_deref().map(|c| format!(" (connection {c})")).unwrap_or_default()
    );
    // The player's side waits for this to know the tunnel is taken (a proof that went astray on
    // a bad path is then tried again at once, not after the carrier's retries).
    link.taken().await;
    // At a relay the matchmaking server notes it from the link's Tunnelled (relays.rs).
    if !forwards {
        crate::session_events::note(
            crate::session_events::Who::Name(name.clone()),
            "tunnel",
            serde_json::json!({ "open": true, "relay": false }),
        );
        // A host whose room let nobody in has a new path to the server (unjoinable.rs).
        crate::unjoinable::tunnel_opened(&name);
    }
    // At a relay: the matchmaking server is told whose sign-in comes from this port.
    if forwards {
        crate::relays::tunnelled(&name, port, ip, true);
    }
    let mut rate = Rate::new();
    let mut ping = tokio::time::interval(PING_EVERY);
    let mut silence = tokio::time::interval(SILENCE_CHECK);
    let mut buf = vec![0u8; 2048];
    // Its life and bytes, logged at the close (0.5.6's TL: a tunnel cut after a little data).
    let opened = Instant::now();
    let (mut bytes_in, mut bytes_out) = (0u64, 0u64);
    let mut why = String::from("replaced by a newer tunnel");
    // When anything last came from the player (a pong to our ping counts).
    let mut last_rx = Instant::now();
    let result: Result<(), String> = loop {
        // Replaced by a newer tunnel for the name.
        if !open().by_id.contains_key(&id) {
            break Ok(());
        }
        tokio::select! {
            () = replaced.notified() => break Ok(()),
            message = link.next() => match message {
                In::Message(data) => {
                    last_rx = Instant::now();
                    bytes_in += data.len() as u64;
                    let Some((service, datagram)) = tunnel::parse(&data) else { continue };
                    let Some(to) = services.target(service) else { continue };
                    // A tunnel's datagrams aren't carried inside a tunnel.
                    if carry::is(datagram) {
                        continue;
                    }
                    if rate.take(datagram.len()) {
                        let _ = socket.send_to(datagram, to).await;
                    }
                }
                In::Alive => last_rx = Instant::now(),
                In::Closed(reason) => {
                    why = reason;
                    break Ok(());
                }
                In::Error(e) => {
                    why = "an error".into();
                    break Err(e);
                }
            },
            got = socket.recv_from(&mut buf) => {
                let Ok((n, from)) = got else { continue };
                let Some(service) = services.service(from) else { continue };
                if rate.take(n) {
                    let frame = tunnel::frame(service, &buf[..n]);
                    bytes_out += frame.len() as u64;
                    match link.send(frame).await {
                        Ok(()) => {}
                        Err(Some(e)) => {
                            why = "an error sending".into();
                            break Err(e);
                        }
                        Err(None) => {
                            why = format!("the player's side took nothing for {} s", SEND_WITHIN.as_secs());
                            break Ok(());
                        }
                    }
                }
            }
            _ = silence.tick() => {
                if last_rx.elapsed() > SILENT_FOR {
                    why = format!("nothing from the player for {} s", last_rx.elapsed().as_secs());
                    break Ok(());
                }
            }
            _ = ping.tick() => {
                if forwards {
                    crate::relays::tunnelled(&name, port, ip, true);
                }
                match link.ping().await {
                    Ok(()) => {}
                    Err(Some(e)) => {
                        why = "an error sending a ping".into();
                        break Err(e);
                    }
                    Err(None) => {
                        why = format!("the player's side took nothing for {} s", SEND_WITHIN.as_secs());
                        break Ok(());
                    }
                }
            }
        }
    };
    let handed_over;
    {
        let mut o = open();
        let replaced = !o.by_id.contains_key(&id);
        o.live.remove(&id);
        // A newer tunnel that took this one's socket over keeps its port.
        handed_over = o.port_held(port);
        if !handed_over {
            o.by_port.remove(&port);
        }
        if o.by_id.remove(&id).is_some() && o.by_name.get(&identity::name_key(&name)) == Some(&id) {
            o.by_name.remove(&identity::name_key(&name));
        }
        // Kept a while for the name's next tunnel, unless a newer one already took over.
        if !replaced {
            let mut p = parked();
            if p.len() < MAX_TUNNELS * 4 {
                p.insert(identity::name_key(&name), (Instant::now(), std::sync::Arc::clone(&socket)));
            }
        }
    }
    if forwards && !handed_over {
        crate::relays::tunnelled(&name, port, ip, false);
    }
    let secs = opened.elapsed().as_secs();
    let error = result.as_ref().err().map(|e| format!(": {e}")).unwrap_or_default();
    info!(logger, "Tunnel: {name}'s closed after {secs} s ({bytes_in} bytes in, {bytes_out} out; {why}{error})");
    // At a relay the matchmaking server notes it from the link's Tunnelled (relays.rs).
    if !forwards {
        crate::session_events::note(
            crate::session_events::Who::Name(name),
            "tunnel",
            serde_json::json!({ "open": false, "secs": secs, "in": bytes_in, "out": bytes_out, "why": why }),
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_address_is_caddys_only_from_this_machine() {
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let outside: SocketAddr = "198.51.100.4:5000".parse().unwrap();
        assert_eq!(real_address(local, Some("203.0.113.9")), "203.0.113.9".parse::<IpAddr>().unwrap());
        assert_eq!(
            real_address(local, Some("10.0.0.1, 203.0.113.9")),
            "203.0.113.9".parse::<IpAddr>().unwrap(),
            "Caddy's, the last"
        );
        assert_eq!(real_address(outside, Some("203.0.113.9")), outside.ip(), "never believed from outside");
        assert_eq!(real_address(local, None), local.ip());
    }

    #[test]
    fn a_connections_id_is_a_run_and_a_number() {
        assert_eq!(connection_id("1a2b3c4d-12").as_deref(), Some("1a2b3c4d-12"));
        for bad in ["", "1a2b3c4d", "1a2b3c4d-", "1a2b3c4-1", "1a2b3c4d-1 x", "1a2b3c4d-1234567", "zzzzzzzz-1", "1a2b3c4d-1\n"] {
            assert_eq!(connection_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn tunnels_are_capped_per_address_and_in_all() {
        let mut o = Open::default();
        let ip: IpAddr = "203.0.113.9".parse().unwrap();
        for id in 0..MAX_PER_IP as u64 {
            assert!(admits(&o, ip).is_ok());
            o.by_id.insert(id, ip);
        }
        assert!(admits(&o, ip).is_err());
        for id in 100..(100 + MAX_TUNNELS as u64) {
            o.by_id.insert(id, IpAddr::from([198, 51, 100, (id % 250) as u8]));
        }
        assert!(admits(&o, "192.0.2.1".parse().unwrap()).is_err());
    }

    #[test]
    fn each_service_has_its_port_and_back() {
        let s = Services {
            login: 21126,
            secure: 21127,
            helper: 21128,
            upstream: Upstream::Local,
        };
        let local = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        assert_eq!(s.target(tunnel::SECURE), Some(local(21127)));
        assert_eq!(s.target(tunnel::AUTH), None);
        assert_eq!(s.service(local(21128)), Some(tunnel::HELPER));
        assert_eq!(s.service(local(9999)), None);
        // At a relay: the sign-in and the secure service are the matchmaking server's, the
        // helper its own.
        let mm: IpAddr = "198.51.100.7".parse().unwrap();
        let relay = Services { upstream: Upstream::At(mm), ..s };
        assert_eq!(relay.target(tunnel::LOGIN), Some(SocketAddr::new(mm, 21126)));
        assert_eq!(relay.target(tunnel::HELPER), Some(local(21128)));
        assert_eq!(relay.service(SocketAddr::new(mm, 21127)), Some(tunnel::SECURE));
        assert_eq!(relay.service(local(21126)), None, "not this machine's sign-in");
    }

    #[test]
    fn a_tunnels_rate_is_capped() {
        let mut r = Rate::new();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let burst = (BYTES_PER_SEC * 2.0) as usize;
        assert!(r.take(burst));
        assert!(!r.take(10_000), "the burst is spent");
    }

    /// A tunnel end to end: the proof is refused without a valid ticket, and the socket closes.
    #[tokio::test]
    async fn a_tunnel_without_proof_is_closed() {
        let logger = slog::Logger::root(slog::Discard, slog::o!());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let services = Services {
            login: 1,
            secure: 2,
            helper: 3,
            upstream: Upstream::Local,
        };
        tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            let r = handle(&logger, stream, peer, services).await;
            assert!(r.is_err());
        });
        let (mut ws, _) = tokio_tungstenite::client_async(format!("ws://{at}/tunnel"), tokio::net::TcpStream::connect(at).await.unwrap())
            .await
            .unwrap();
        ws.send(Ws::Binary(tunnel::frame(tunnel::AUTH, b"not a probe").into())).await.unwrap();
        // The server ends it.
        let next = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap();
        assert!(!matches!(next, Some(Ok(Ws::Binary(_)))));
    }

    /// A tunnel over UDP end to end (0.5.8): opened with the same proof on the helper's port, the
    /// open's answer names a token (the same for the open sent again), a datagram for the sign-in
    /// goes out of the tunnel's own socket and its answer comes back from the helper's port, the
    /// player's "still here" is sent back, datagrams from a new port move the tunnel there, and
    /// a WebSocket tunnel for the name takes it over on the same loopback port.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tunnel_over_udp_carries_datagrams_and_is_taken_over() {
        crate::nat_helper::test_keys();
        let logger = slog::Logger::root(slog::Discard, slog::o!());
        let service = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let login = service.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = service.recv_from(&mut buf).await {
                let mut answer = b"re:".to_vec();
                answer.extend_from_slice(&buf[..n]);
                let _ = service.send_to(&answer, from).await;
            }
        });
        let services = Services {
            login,
            secure: 1,
            helper: 2,
            upstream: Upstream::Local,
        };
        // The helper's socket and its loop, handing everything to the tunnel.
        let helper = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let helper_at = helper.local_addr().unwrap();
        helper.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime, stopped, l) = (tokio::runtime::Handle::current(), std::sync::Arc::clone(&stop), logger.clone());
        let helper_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok((n, SocketAddr::V4(src))) = helper.recv_from(&mut buf) {
                    assert!(carried_by(&runtime, services, &l, &helper, src, &buf[..n]));
                }
            }
        });
        let key = identity::Identity::generate();
        let name = "CarryTester";
        let ticket = crate::nat_helper::ticket_for(name, Some(&key.public_key())).unwrap();
        let (nonce, cookie) = (9u32, [0u8; 16]);
        let mut probe = nat_proto::Message::Probe {
            flags: 0,
            nonce,
            mapping: None,
            name: name.into(),
            ticket,
            cookie,
            rtt_ms: None,
            reach: None,
            loss: None,
        }
        .encode();
        nat_proto::add_key(&mut probe, &key.public_key(), &key.sign_bytes(&nat_proto::probe_message(nonce, &cookie, name)));
        let player = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        async fn answer_at(s: &tokio::net::UdpSocket, helper_at: SocketAddr) -> Vec<u8> {
            let mut buf = vec![0u8; 2048];
            let (n, from) = tokio::time::timeout(Duration::from_secs(5), s.recv_from(&mut buf)).await.expect("an answer").unwrap();
            assert_eq!(from, helper_at, "from the helper's port");
            buf.truncate(n);
            buf
        }
        let recv = |s| answer_at(s, helper_at);
        // A bad proof gets no answer; the open does, and the same open again the same token.
        player.send_to(&carry::open(5, b"not a probe"), helper_at).await.unwrap();
        player.send_to(&carry::open(77, &probe), helper_at).await.unwrap();
        let (n, token) = carry::parse_taken(&recv(&player).await).expect("taken");
        assert_eq!(n, 77);
        player.send_to(&carry::open(77, &probe), helper_at).await.unwrap();
        assert_eq!(carry::parse_taken(&recv(&player).await), Some((77, token)));
        assert_eq!(carries().len(), 1);
        // A datagram for the sign-in, and its answer.
        player.send_to(&carry::data(token, &tunnel::frame(tunnel::LOGIN, b"hello")), helper_at).await.unwrap();
        let answer = recv(&player).await;
        let (t, message) = carry::parse_data(&answer).unwrap();
        assert_eq!((t, tunnel::parse(message)), (token, Some((tunnel::LOGIN, &b"re:hello"[..]))));
        let real: IpAddr = "127.0.0.1".parse().unwrap();
        let key_of = identity::name_key(name);
        let port_of = || {
            let o = open();
            o.by_name
                .get(&key_of)
                .and_then(|id| o.live.get(id))
                .and_then(|l| l.socket.local_addr().ok())
                .map(|a| a.port())
        };
        let port = port_of().expect("the tunnel is open");
        assert_eq!(real_ip(port), Some(real));
        // "Still here" comes back; another token's datagrams go nowhere.
        player.send_to(&carry::data([0; 8], &tunnel::frame(tunnel::LOGIN, b"stray")), helper_at).await.unwrap();
        player.send_to(&carry::data(token, &[tunnel::AUTH]), helper_at).await.unwrap();
        assert_eq!(carry::parse_data(&recv(&player).await), Some((token, &[tunnel::AUTH][..])));
        // The player's NAT gives them another port: the tunnel follows the token.
        let moved = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        moved.send_to(&carry::data(token, &tunnel::frame(tunnel::LOGIN, b"again")), helper_at).await.unwrap();
        let answer = recv(&moved).await;
        assert_eq!(tunnel::parse(carry::parse_data(&answer).unwrap().1), Some((tunnel::LOGIN, &b"re:again"[..])));
        // A WebSocket tunnel for the name takes it over: the same loopback port, the token gone.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let l = logger.clone();
        tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            let _ = handle(&l, stream, peer, services).await;
        });
        let (mut ws, _) = tokio_tungstenite::client_async(format!("ws://{at}/tunnel"), tokio::net::TcpStream::connect(at).await.unwrap())
            .await
            .unwrap();
        ws.send(Ws::Binary(tunnel::frame(tunnel::AUTH, &probe).into())).await.unwrap();
        let taken = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap();
        assert!(matches!(taken, Some(Ok(Ws::Binary(d))) if d.first() == Some(&tunnel::AUTH)));
        assert_eq!(port_of(), Some(port), "the WebSocket tunnel has the UDP one's socket");
        for _ in 0..100 {
            if carries().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(carries().is_empty(), "the tunnel over UDP ended when it was taken over");
        drop(ws);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        helper_thread.join().unwrap();
    }

    /// T5: a tunnel end to end. Proven with a signed probe and its ticket, a datagram for the
    /// sign-in goes to the service's port from the tunnel's own socket, and the service's answer
    /// comes back down the tunnel marked as the sign-in's; the tunnel is registered by its loopback
    /// port with the player's real address (Caddy's), and gone when it closes.
    #[tokio::test]
    async fn a_proven_tunnel_carries_datagrams_both_ways() {
        crate::nat_helper::test_keys();
        let logger = slog::Logger::root(slog::Discard, slog::o!());
        // The sign-in service: answers each datagram with "re:" and it.
        let service = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let login = service.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = service.recv_from(&mut buf).await {
                let mut answer = b"re:".to_vec();
                answer.extend_from_slice(&buf[..n]);
                let _ = service.send_to(&answer, from).await;
            }
        });
        let services = Services {
            login,
            secure: 1,
            helper: 2,
            upstream: Upstream::Local,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            let _ = done_tx.send(handle(&logger, stream, peer, services).await);
        });
        // The proof: a probe for the name with its ticket for this session key, signed with it.
        let key = identity::Identity::generate();
        let name = "TunnelTester";
        let ticket = crate::nat_helper::ticket_for(name, Some(&key.public_key())).unwrap();
        let (nonce, cookie) = (7u32, [0u8; 16]);
        let mut probe = nat_proto::Message::Probe {
            flags: 0,
            nonce,
            mapping: None,
            name: name.into(),
            ticket,
            cookie,
            rtt_ms: None,
            reach: None,
            loss: None,
        }
        .encode();
        nat_proto::add_key(&mut probe, &key.public_key(), &key.sign_bytes(&nat_proto::probe_message(nonce, &cookie, name)));
        let request = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(format!("ws://{at}/tunnel")).unwrap();
        let mut request = request;
        request.headers_mut().insert("x-forwarded-for", "203.0.113.77".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::client_async(request, tokio::net::TcpStream::connect(at).await.unwrap()).await.unwrap();
        ws.send(Ws::Binary(tunnel::frame(tunnel::AUTH, &probe).into())).await.unwrap();
        ws.send(Ws::Binary(tunnel::frame(tunnel::LOGIN, b"hello").into())).await.unwrap();
        let answer = loop {
            match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap() {
                // The first message is the server's "taken": no datagram.
                Some(Ok(Ws::Binary(data))) if data.first() == Some(&tunnel::AUTH) => {}
                Some(Ok(Ws::Binary(data))) => break data,
                Some(Ok(_)) => {}
                other => panic!("no answer: {other:?}"),
            }
        };
        assert_eq!(tunnel::parse(&answer), Some((tunnel::LOGIN, &b"re:hello"[..])));
        let real: IpAddr = "203.0.113.77".parse().unwrap();
        let port_of = || open().by_port.iter().find(|(_, ip)| **ip == real).map(|(p, _)| *p);
        let first_port = port_of().expect("kept by its loopback port, with the real address");
        ws.close(None).await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), done_rx).await.unwrap().unwrap();
        assert!(ended.is_ok(), "{ended:?}");
        assert_eq!(port_of(), None, "gone when it closed");

        // Back within 30 s (a carrier dropped it): the same socket, so the same port.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let logger = slog::Logger::root(slog::Discard, slog::o!());
        tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            let _ = handle(&logger, stream, peer, services).await;
        });
        let mut request = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(format!("ws://{at}/tunnel")).unwrap();
        request.headers_mut().insert("x-forwarded-for", "203.0.113.77".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::client_async(request, tokio::net::TcpStream::connect(at).await.unwrap()).await.unwrap();
        ws.send(Ws::Binary(tunnel::frame(tunnel::AUTH, &probe).into())).await.unwrap();
        ws.send(Ws::Binary(tunnel::frame(tunnel::LOGIN, b"again").into())).await.unwrap();
        let answer = loop {
            match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap() {
                // The first message is the server's "taken": no datagram.
                Some(Ok(Ws::Binary(data))) if data.first() == Some(&tunnel::AUTH) => {}
                Some(Ok(Ws::Binary(data))) => break data,
                Some(Ok(_)) => {}
                other => panic!("no answer: {other:?}"),
            }
        };
        assert_eq!(tunnel::parse(&answer), Some((tunnel::LOGIN, &b"re:again"[..])));
        assert_eq!(port_of(), Some(first_port), "resumed on the same port");
        ws.close(None).await.unwrap();
    }

    /// Sends the sign-in service `text` down `ws` and returns what comes back.
    async fn answer_on(ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>, text: &'static [u8]) -> Vec<u8> {
        ws.send(Ws::Binary(tunnel::frame(tunnel::LOGIN, text).into())).await.unwrap();
        loop {
            match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap() {
                Some(Ok(Ws::Binary(data))) => break data.to_vec(),
                Some(Ok(_)) => {}
                other => panic!("no answer: {other:?}"),
            }
        }
    }

    /// 0.5.8: a carrier cut the player's tunnel and the server never saw it close. The player's
    /// new tunnel takes over the old one's socket (the same port, so the relay's and the
    /// services' knowledge of the player holds), the old one is told to go at once, and its going
    /// doesn't take the port's registration away from the new one.
    #[tokio::test]
    async fn a_newer_tunnel_takes_over_one_that_went_quiet() {
        crate::nat_helper::test_keys();
        let service = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let login = service.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = service.recv_from(&mut buf).await {
                let mut answer = b"re:".to_vec();
                answer.extend_from_slice(&buf[..n]);
                let _ = service.send_to(&answer, from).await;
            }
        });
        let services = Services {
            login,
            secure: 1,
            helper: 2,
            upstream: Upstream::Local,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, peer)) = listener.accept().await {
                let logger = slog::Logger::root(slog::Discard, slog::o!());
                tokio::spawn(async move {
                    let _ = handle(&logger, stream, peer, services).await;
                });
            }
        });
        let key = identity::Identity::generate();
        let name = "QuietOne";
        let ticket = crate::nat_helper::ticket_for(name, Some(&key.public_key())).unwrap();
        let (nonce, cookie) = (9u32, [0u8; 16]);
        let mut probe = nat_proto::Message::Probe {
            flags: 0,
            nonce,
            mapping: None,
            name: name.into(),
            ticket,
            cookie,
            rtt_ms: None,
            reach: None,
            loss: None,
        }
        .encode();
        nat_proto::add_key(&mut probe, &key.public_key(), &key.sign_bytes(&nat_proto::probe_message(nonce, &cookie, name)));
        let real: IpAddr = "203.0.113.78".parse().unwrap();
        let connect = || async {
            let mut request = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(format!("ws://{at}/tunnel")).unwrap();
            request.headers_mut().insert("x-forwarded-for", "203.0.113.78".parse().unwrap());
            let (mut ws, _) = tokio_tungstenite::client_async(request, tokio::net::TcpStream::connect(at).await.unwrap()).await.unwrap();
            ws.send(Ws::Binary(tunnel::frame(tunnel::AUTH, &probe).into())).await.unwrap();
            // Taken: the server says so first.
            match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap() {
                Some(Ok(Ws::Binary(data))) => assert_eq!(tunnel::parse(&data), Some((tunnel::AUTH, &[][..])), "the server's acknowledgement"),
                other => panic!("not taken: {other:?}"),
            }
            ws
        };
        let port_of = || open().by_port.iter().find(|(_, ip)| **ip == real).map(|(p, _)| *p);
        let mut old = connect().await;
        assert_eq!(tunnel::parse(&answer_on(&mut old, b"one").await), Some((tunnel::LOGIN, &b"re:one"[..])));
        let first_port = port_of().expect("registered");
        // The old one is still open (the carrier's cut made no sound); the player's new one comes.
        let mut new = connect().await;
        assert_eq!(tunnel::parse(&answer_on(&mut new, b"two").await), Some((tunnel::LOGIN, &b"re:two"[..])));
        assert_eq!(port_of(), Some(first_port), "the same port: the old tunnel's socket");
        // The old one is told to go at once.
        let gone = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match old.next().await {
                    None | Some(Err(_) | Ok(Ws::Close(_))) => break,
                    Some(Ok(_)) => {}
                }
            }
        })
        .await;
        assert!(gone.is_ok(), "the old tunnel was closed");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(port_of(), Some(first_port), "its going left the new tunnel's registration");
        assert_eq!(
            tunnel::parse(&answer_on(&mut new, b"three").await),
            Some((tunnel::LOGIN, &b"re:three"[..])),
            "and the new tunnel still carries"
        );
        new.close(None).await.unwrap();
    }
}
