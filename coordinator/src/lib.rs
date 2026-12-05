//! The coordinator: shares friends between 5th Echelon servers, and lists
//! them in a server directory for launchers.
//!
//! Servers join with a join token (from whoever runs the coordinator) and get
//! a secret for everything after. Then:
//!
//! * `POST /v1/heartbeat`: a server's directory entry (name, region, address,
//!   ports, players online), every 30 seconds.
//! * `GET /v1/servers`: the directory, for launchers (no sign-in), with the rollout of a
//!   release while one is going out.
//! * `POST /v1/changes`: a server's friend changes, in order: links of
//!   accounts to identities (signed by the player, checked here), friendships
//!   and blocks between players linked on that server.
//! * `GET /v1/relations/<identity>`: a linked player's friends and blocks,
//!   for the server they're on.
//!
//! * `POST /v1/names/claim`, `GET /v1/names/<name>`: names are reserved
//!   across the group, one identity each, so "Kiwi" is the same player on
//!   every member server.
//!
//! A server may only act for players linked on it, and a link needs the
//! player's signature, so no server can speak for someone who never used it.
//!
//! * `POST /v1/pulse`: a server's live numbers, every ten seconds (for the
//!   admin UI, kept a day); the answer lists what admins asked it to do to
//!   players (see [`players`]),
//! * `POST /v1/metrics`: a server's metrics, every minute (see [`metrics`]),
//!   for the admin UI ([`admin`], on its own listener).
//! * `POST /v1/players`: a server's players and play sessions, and
//!   `POST /v1/actions/<id>`: what came of an admin's action (see [`players`]).
//! * `POST /v1/pings`: a launcher's pings to the servers (no sign-in).
//! * `POST /v1/stats`, `GET /v1/leaderboards`, `POST /v1/leaderboards/players` and
//!   `POST /v1/stats/players`: each person's stats across the network, and the global
//!   leaderboards (see [`stats`]).
//! * `POST /v1/reports`: a player's feedback or problem report, forwarded by the server they
//!   played on, with their logs and the server's (see [`reports`]).
//! * `POST /v1/events`: players' session events, for the admin UI's Sessions page (see
//!   [`sessions`]).
//! * Heartbeat answers carry the release a server should install (see
//!   [`updates`]); servers that don't keep up leave the directory.

pub mod admin;
pub mod alerts;
pub mod archive;
pub mod beta;
pub mod beta_health;
pub mod beta_playtests;
pub mod beta_tests;
pub mod chat;
pub mod clients;
pub mod content;
pub mod crashes;
pub mod fair_play;
pub mod game_names;
pub mod hardware;
mod host_check;
pub mod limits;
pub mod maintenance;
pub mod matches;
pub mod metrics;
pub mod notices;
pub mod players;
pub mod reboots;
pub mod recordings;
pub mod reports;
pub mod retention;
pub mod roadmap;
pub mod sessions;
pub mod standby;
pub mod stats;
pub mod support;
pub mod updates;

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::extract::DefaultBodyLimit;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::routing::get;
use axum::routing::post;
use axum::Json;
use axum::Router;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use sha2::Digest as _;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqlitePool;

/// How long a server stays in the directory after its last heartbeat.
pub const LISTED_FOR: Duration = Duration::from_secs(120);
/// The most changes one request may carry.
const MAX_CHANGES: usize = 200;
/// A name claimed for an account that's still being made isn't released for
/// this long, even though no link uses it yet.
const CLAIM_GRACE_SECS: i64 = 60 * 60;
/// Names one server may claim in an hour that no link uses (yet).
const MAX_UNLINKED_CLAIMS_PER_HOUR: i64 = 200;
/// The largest request body.
const MAX_BODY: usize = 256 * 1024;
/// The most players online a listing says (the load test ran 1,000 on one core).
const MAX_LISTED_PLAYERS: u32 = 5_000;
/// New links one server may make in an hour, and links it may have in all: a member can't
/// reserve names by the thousand with throwaway identities.
const MAX_NEW_LINKS_PER_HOUR: i64 = 120;
const MAX_LINKS_PER_SERVER: i64 = 50_000;
/// The network's matchmaking server's new links an hour: when a region moves to it, every
/// player there links within hours, and their friends are missing until their link lands.
const MAX_NEW_LINKS_PER_HOUR_MATCHMAKING: i64 = 1_200;
/// A link's signature is taken this long after it was made (a server queues links while the
/// coordinator is down, and sends them when it's back).
const LINK_SIGNED_FOR: i64 = 7 * 24 * 3600;
/// Host names (and addresses) one server may hold.
const MAX_SERVER_NAMES: i64 = 32;

/// The key an address's requests are counted under: IPv4 addresses one by
/// one, IPv6 by /64 (one subscriber's network, any address of which they can
/// use).
pub(crate) fn limit_key(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
    }
}

/// Whether `ip` is a public address: not this machine, a private or shared
/// network, link-local, documentation, multicast or reserved.
pub(crate) fn public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                // Benchmarking (198.18.0.0/15), often used inside networks.
                || (a == 198 && (b & 0xfe) == 18)
                || (a == 192 && b == 0 && c == 0))
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return public_ip(std::net::IpAddr::V4(v4));
            }
            let [first, second, ..] = v6.segments();
            // NAT64 (64:ff9b::/96) reaches IPv4 addresses, private ones too: as the one inside.
            if let [0x0064, 0xff9b, 0, 0, 0, 0, hi, lo] = v6.segments() {
                let [a, b] = hi.to_be_bytes();
                let [c, d] = lo.to_be_bytes();
                return public_ip(std::net::IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d)));
            }
            !(v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80 || (first == 0x2001 && second == 0x0db8))
        }
    }
}

/// A request's source address: the peer, or, from a proxy on this machine,
/// the last address in `X-Forwarded-For`.
/// The largest body a request to `path` may have, and whether only a member server may send
/// it (as `DefaultBodyLimit` on the routes).
fn body_rule(path: &str) -> (usize, bool) {
    match path {
        "/v1/reports" => (reports::MAX_BODY, true),
        "/v1/content" => (content::MAX_BODY, true),
        "/v1/players" => (players::MAX_BODY, true),
        "/v1/stats" => (stats::MAX_BODY, true),
        "/v1/events" => (sessions::MAX_BODY, true),
        "/v1/support" => (support::MAX_BODY, false),
        // A recording an admin asked a server for: up to 8 MB, so reserved as that much and
        // refused to strangers before their body is read.
        p if p.starts_with("/v1/recordings/") => (recordings::MAX_BODY, true),
        _ => (MAX_BODY, false),
    }
}

/// Every API request with a body: a member server's (its secret checked first, before the
/// body is read) within its budget; anyone else's within the support or public one, a few at
/// once per address, and refused for routes only members may use (see [`limits::Budgets`]).
/// Each within the deadline, so streams of half-sent bodies can't fill the memory.
async fn bounded(State(c): State<Shared>, request: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    use axum::response::IntoResponse;
    if matches!(*request.method(), axum::http::Method::GET | axum::http::Method::HEAD) {
        return next.run(request).await;
    }
    let (limit, members_only) = body_rule(request.uri().path());
    let member = if request.headers().contains_key(axum::http::header::AUTHORIZATION) {
        c.server(request.headers()).await
    } else {
        Err(fail(StatusCode::UNAUTHORIZED, "sign in with the server's secret"))
    };
    match member {
        Ok(_) => c.budgets.member.run(limit, next.run(request)).await,
        Err(refused) if members_only => refused.into_response(),
        Err(_) => {
            let peer = request.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|ci| ci.0);
            let ip = peer.map_or(std::net::IpAddr::from([0, 0, 0, 0]), |peer| client_ip(peer, request.headers()));
            let (in_flight, budget) = if request.uri().path() == "/v1/support" {
                (&c.budgets.support_in_flight, &c.budgets.support)
            } else {
                (&c.budgets.public_in_flight, &c.budgets.public)
            };
            let Some(_slot) = in_flight.take(ip) else {
                return limits::too_many();
            };
            budget.run(limit, next.run(request)).await
        }
    }
}

fn client_ip(peer: std::net::SocketAddr, headers: &HeaderMap) -> std::net::IpAddr {
    if peer.ip().to_canonical().is_loopback() {
        if let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .and_then(|v| v.trim().parse().ok())
        {
            return ip;
        }
    }
    peer.ip()
}

/// At most `max` requests per key in a minute (or another `window`).
struct Limit {
    max: usize,
    window: Duration,
    seen: std::sync::Mutex<std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>>,
}

impl Limit {
    fn new(max: usize) -> Self {
        Self::per(max, Duration::from_secs(60))
    }

    fn per(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            seen: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn check(&self, key: &str) -> bool {
        let now = std::time::Instant::now();
        let window = self.window;
        let mut seen = self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen.len() > 50_000 {
            seen.retain(|_, t| t.back().is_some_and(|t| now.duration_since(*t) < window));
        }
        let times = seen.entry(key.to_string()).or_default();
        while times.front().is_some_and(|t| now.duration_since(*t) >= window) {
            times.pop_front();
        }
        if times.len() >= self.max {
            return false;
        }
        times.push_back(now);
        true
    }
}

/// Whether a link signed at `time` may still be taken at `now`.
fn link_signed_lately(time: i64, now: i64) -> bool {
    time <= now + identity::MAX_CLOCK_SKEW && now - time <= LINK_SIGNED_FOR
}

/// Whether `name` may be a player's name (as servers accept new ones).
fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// The HTTP client for GitHub.
pub fn http() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(concat!("5th-echelon-coordinator/", env!("FE_RELEASE")))
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build()
                .expect("HTTP client")
        })
        .clone()
}

/// Whether `host` may be a server's host name or address.
fn valid_host(host: &str) -> bool {
    (1..=253).contains(&host.len()) && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

/// Whether `c` turns the text after it around, or hides in it (so a name could read as
/// another).
pub(crate) fn hidden_char(c: char) -> bool {
    matches!(c, '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2060}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// Printable text of at most `max` characters, without [`hidden_char`]s.
fn valid_text(text: &str, max: usize) -> bool {
    text.chars().count() <= max && !text.chars().any(|c| c.is_control() || hidden_char(c))
}

/// Whether `s` is spelled like a global id (52 upper-case base32 characters).
/// Cheap: whether it's a valid key is checked when it's linked, and only
/// linked ones are used.
fn spelled_like_global_id(s: &str) -> bool {
    s.len() == 52 && s.bytes().all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Ports {
    api: u16,
    login: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secure: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nat: Option<u16>,
    /// The API over HTTPS, when the server has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_tls: Option<u16>,
}

/// A server's directory entry, as it sends it (and nothing else is stored).
#[derive(Debug, Clone, Deserialize, Serialize)]
struct Listing {
    /// The names players reach it by (for links; not listed).
    #[serde(default, skip_serializing)]
    names: Vec<String>,
    name: String,
    #[serde(default)]
    region: String,
    #[serde(default = "yes")]
    listed: bool,
    host: String,
    #[serde(default)]
    ports: Option<Ports>,
    #[serde(default)]
    version: String,
    #[serde(default)]
    players_online: u32,
    #[serde(default)]
    players_total: u32,
    #[serde(default)]
    friends_mode: String,
    /// Whether it installs the releases rolled out (see [`updates`]).
    #[serde(default)]
    auto_update: bool,
    /// The identities of its players online now (for friends on other servers; not listed).
    #[serde(default, skip_serializing)]
    online: Vec<String>,
    /// What's being played there (the launcher shows it on the server's row): its public
    /// matches by mode, map and players, private matches and lobbies counted, no names.
    /// Bounded by [`Playing::bound`] before it's kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    playing: Option<Playing>,
    /// "relay" for a NAT helper and relay alone (global matchmaking: never a place to play),
    /// "game" for a server players play on; anything else reads as "game".
    #[serde(default, deserialize_with = "role", skip_serializing_if = "String::is_empty")]
    role: String,
    /// Its NAT helper and relay, when it runs one ([`helper_entry`] checks it before listing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relay: Option<Relay>,
    /// The players its relay carries now (a relay alone updates when it carries nobody).
    #[serde(default, skip_serializing_if = "is_zero")]
    relayed: u32,
    /// A reboot the system's updates need, and how long it has been empty (reboots.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reboot: Option<reboots::State>,
}

/// A member's NAT helper and relay, as it sends it.
#[derive(Debug, Clone, Deserialize, Serialize)]
struct Relay {
    ip: std::net::Ipv4Addr,
    port: u16,
    ports: (u16, u16),
}

fn role<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let role = String::deserialize(d)?;
    Ok(if role == "relay" { role } else { "game".into() })
}

fn yes() -> bool {
    true
}

/// What a server says is being played there (as the server's `api::playing`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct Playing {
    #[serde(default)]
    matches: Vec<PlayedMatch>,
    #[serde(default)]
    more_matches: u32,
    #[serde(default)]
    more_players: u32,
    #[serde(default)]
    private_matches: u32,
    #[serde(default)]
    private_players: u32,
    #[serde(default)]
    lobby_players: u32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct PlayedMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    game_mode: Option<u32>,
    #[serde(default)]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    map: Option<u32>,
    #[serde(default)]
    players: u32,
    #[serde(default)]
    seats: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    mode_size: u32,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// The most matches a server's listing keeps, and the most players or seats one has.
const MAX_PLAYED_MATCHES: usize = 12;
const MAX_MATCH_SEATS: u32 = 16;

impl Playing {
    /// Cut to what a listing may say: a few matches, of known kinds, with the game's room
    /// sizes, and no count past the server's own players online.
    fn bound(&mut self, players_online: u32) {
        self.matches.truncate(MAX_PLAYED_MATCHES);
        for m in &mut self.matches {
            if m.kind != "svm" && m.kind != "coop" {
                m.kind.clear();
            }
            m.players = m.players.min(MAX_MATCH_SEATS);
            m.seats = m.seats.min(MAX_MATCH_SEATS);
            m.mode_size = m.mode_size.min(MAX_MATCH_SEATS);
        }
        for n in [
            &mut self.more_matches,
            &mut self.more_players,
            &mut self.private_matches,
            &mut self.private_players,
            &mut self.lobby_players,
        ] {
            *n = (*n).min(players_online);
        }
    }
}

impl Listing {
    fn check(&self) -> Result<(), &'static str> {
        if self.name.trim().is_empty() || !valid_text(&self.name, 48) {
            return Err("the name is 1-48 printable characters");
        }
        if !valid_text(&self.region, 32) || !valid_text(&self.version, 32) {
            return Err("region and version are at most 32 printable characters");
        }
        if !valid_host(&self.host) {
            return Err("the host isn't a host name or address");
        }
        if let Some(p) = &self.ports {
            if [Some(p.api), Some(p.login), p.secure, p.content, p.nat, p.api_tls]
                .into_iter()
                .flatten()
                .any(|port| port == 0)
            {
                return Err("port 0");
            }
        }
        if !matches!(self.friends_mode.as_str(), "" | "everyone" | "mutual") {
            return Err("friends_mode is everyone or mutual");
        }
        if self.names.len() > 16 || !self.names.iter().all(|n| valid_host(n)) {
            return Err("at most 16 names, each a host name or address");
        }
        if self.online.len() > MAX_ONLINE || !self.online.iter().all(|id| spelled_like_global_id(id)) {
            return Err("online is at most 20000 identities");
        }
        Ok(())
    }
}

/// Players one server may report online at once.
const MAX_ONLINE: usize = 20_000;
/// How long a player counts as online on a server after its last report (it reports every 30 s).
const ONLINE_FOR: i64 = 90;

/// A member's links as `save-links` wrote them (a file the operator keeps for the rollback of a
/// merge): (identity, name, linked at) each.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SavedLinks {
    pub server: String,
    pub saved_at: i64,
    pub links: Vec<(String, String, i64)>,
}

/// One server's word that a player is online there.
#[derive(Debug, Clone, Copy)]
struct Seen {
    /// Since when (without a break), and when it last said so.
    since: i64,
    at: i64,
}

pub struct Coordinator {
    pool: SqlitePool,
    /// Who is online where: identity -> server -> since when, and when that server last said
    /// so. Each server's word is kept apart, so one can't overwrite where a player really is.
    presence: std::sync::Mutex<HashMap<String, HashMap<String, Seen>>>,
    /// Each server's names that another server holds (or past the limit), from its last
    /// heartbeat.
    pub(crate) name_clashes: std::sync::Mutex<HashMap<String, Vec<String>>>,
    join_token: String,
    joins: Limit,
    reads: Limit,
    changes: Limit,
    pings: Limit,
    /// When each launcher address last reported a ping to each server.
    ping_reporters: std::sync::Mutex<HashMap<(std::net::IpAddr, String), std::time::Instant>>,
    /// The address each listed server's name last resolved to, with that name and port: the
    /// coordinator's API checks fall back on it when a lookup is slow or fails. One per
    /// listed server.
    ping_addresses: std::sync::Mutex<HashMap<String, (String, u16, std::net::SocketAddr)>>,
    heartbeats: Limit,
    metrics: Limit,
    /// The release this machine's updater was last asked for, and when.
    own_update_asked: std::sync::Mutex<Option<(String, i64)>>,
    /// The member servers on this machine (`--local-server`), when set: else worked out from
    /// their hosts ([`Self::local_members`]).
    pub local_servers: std::sync::OnceLock<Vec<String>>,
    /// The member servers worked out to be on this machine, and when (Unix seconds).
    local_members_seen: std::sync::Mutex<Option<(i64, Vec<String>)>>,
    /// Where player addresses are (for launchers' ping reports).
    pub geo: std::sync::OnceLock<Arc<geo::Geo>>,
    /// The coordinator's folder (for its own update requests).
    pub data_dir: std::sync::OnceLock<std::path::PathBuf>,
    /// The admin UI's settings, once it's on.
    pub admin: std::sync::OnceLock<admin::Config>,
    /// What the admin UI's live connections hear about (see `admin::live`).
    pub(crate) live: tokio::sync::broadcast::Sender<admin::live::Event>,
    /// The servers' live numbers (their pulses) of the last half hour, and the recent
    /// events made from them (see `admin::live`). Stored too, and loaded at start.
    pub(crate) pulses: std::sync::Mutex<HashMap<String, admin::live::Pulses>>,
    pub(crate) feed: std::sync::Mutex<std::collections::VecDeque<Value>>,
    pulse_limit: Limit,
    /// Per server: players reports (a roster comes in chunks) and action results.
    player_posts: Limit,
    action_posts: Limit,
    /// Per server: players' session events (see [`sessions`]).
    event_posts: Limit,
    /// Per server: stat writes and stats lookups; the leaderboards answer, kept a minute.
    stat_posts: Limit,
    stat_reads: Limit,
    pub(crate) stats_cache: tokio::sync::Mutex<stats::Cache>,
    /// Per server: new reports (see [`reports`]).
    report_posts: Limit,
    content_posts: Limit,
    /// Per address: players' suggestions for the roadmap (see [`roadmap`]).
    suggestion_posts: Limit,
    /// Players' support messages: per player and per address (see [`support`]).
    support_posts: Limit,
    /// Beta requests and actions a player may send an hour (beta.rs).
    beta_posts: Limit,
    support_address_posts: Limit,
    /// Support files each address sent today (the day, and bytes as sent), and when a refusal
    /// was last said in the log (once an hour each).
    support_address_bytes: std::sync::Mutex<HashMap<String, (i64, i64)>>,
    support_refusals_said: Limit,
    /// The roadmap and players' suggestions are kept here: on the community network's
    /// coordinator only, whose roadmap every launcher reads (`--roadmap`). Off, its routes
    /// and the admin UI's page aren't there.
    roadmap: std::sync::atomic::AtomicBool,
    /// Chat runs here (the community network's coordinator: `--chat`).
    chat_on: std::sync::atomic::AtomicBool,
    /// Servers not checked against the signed release may pass chat (a test network).
    chat_unverified: std::sync::atomic::AtomicBool,
    pub chat: chat::ChatState,
    /// The names launchers reach this coordinator by (`--name`): what players' signed
    /// requests must be made for. Unset, the request's own Host is taken, which anyone
    /// replaying a signature made for another coordinator can set to that one's name.
    pub names: std::sync::OnceLock<Vec<String>>,
    /// Whether a listing is in the directory only once the server at its host answered with
    /// its id ([`host_check`]); on in the coordinator program ([`Self::check_hosts`]).
    host_checks: std::sync::atomic::AtomicBool,
    /// Whether hosts on private addresses are checked too (a LAN or test network).
    host_checks_private: std::sync::atomic::AtomicBool,
    /// The member that is the network's matchmaking server (`--matchmaking-server`).
    matchmaking_server: std::sync::OnceLock<String>,
    /// Where servers' plain HTTP is asked (80; a test's own server's port in tests).
    host_check_http_port: std::sync::atomic::AtomicU16,
    /// The servers whose host is being checked now, and what's checked ([`host_check::target`]).
    host_checks_running: tokio::sync::Mutex<HashMap<String, String>>,
    /// Request bodies being read at once (see [`limits::Budgets`]).
    pub(crate) budgets: limits::Budgets,
    /// The folder the database is in: reports' files go under it.
    files_dir: std::path::PathBuf,
    /// The most the reports' files may take ([`reports::STORAGE_CAP`]; less in tests).
    pub(crate) report_storage_cap: std::sync::atomic::AtomicU64,
    /// Report alerts not posted yet, past a few a minute.
    pub(crate) report_batch: std::sync::Mutex<reports::Batcher>,
}

type Shared = Arc<Coordinator>;
type Answer = (StatusCode, Json<Value>);

/// How often a launcher's address adds a ping sample for a server.
const PING_SAMPLE_EVERY: Duration = Duration::from_secs(10 * 60);

fn ok(v: Value) -> Answer {
    (StatusCode::OK, Json(v))
}

fn fail(status: StatusCode, msg: &str) -> Answer {
    (status, Json(json!({ "error": msg })))
}

/// A request body as `T`. Handlers take the raw body and parse it only once the caller is
/// known (a server's secret checked first), and a body that doesn't parse gets one plain
/// answer: serde's errors would tell a stranger which fields each call takes.
fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Answer> {
    serde_json::from_slice(body).map_err(|_| fail(StatusCode::BAD_REQUEST, "not a valid request"))
}

fn internal(e: impl std::fmt::Display) -> Answer {
    tracing::error!("{e}");
    fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

impl Coordinator {
    /// Whether `ip`'s ping to `server` is the first in [`PING_SAMPLE_EVERY`] (and notes it).
    fn first_ping_in_a_while(&self, ip: std::net::IpAddr, server: &str) -> bool {
        let now = std::time::Instant::now();
        let mut seen = self.ping_reporters.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen.len() > 50_000 {
            seen.retain(|_, at| now.duration_since(*at) < PING_SAMPLE_EVERY);
        }
        if server.len() > 64 {
            return false;
        }
        match seen.get(&(ip, server.to_string())) {
            Some(at) if now.duration_since(*at) < PING_SAMPLE_EVERY => false,
            _ => {
                seen.insert((ip, server.to_string()), now);
                true
            }
        }
    }

    /// Opens (creating if needed) the database at `path`.
    pub async fn open(path: &str, join_token: String) -> eyre::Result<Self> {
        // WAL: readers (the backup's snapshots too) don't wait for a writer. The mode stays
        // with the file, so the release before still opens it.
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            // How long a write waits for another's to finish before "database is locked":
            // longer than sqlx's 5 s, so a burst of reports on a slow disk queues instead of failing.
            .busy_timeout(std::time::Duration::from_secs(30));
        let pool = SqlitePool::connect_with(options).await?;
        // A database a newer release migrated still opens: after a rollback, the
        // release before runs on it (migrations only add to the schema).
        let mut migrator = sqlx::migrate!("./migrations");
        migrator.set_ignore_missing(true);
        migrator.run(&pool).await?;
        let c = Self {
            pool,
            join_token,
            presence: std::sync::Mutex::new(HashMap::new()),
            name_clashes: std::sync::Mutex::new(HashMap::new()),
            // Per address: joins (the token is guessed at nowhere near this rate) and the
            // public reads; per server: changes.
            joins: Limit::new(10),
            reads: Limit::new(600),
            changes: Limit::new(2000),
            // Launchers report pings when they look at the directory: a few a minute at most.
            pings: Limit::new(6),
            ping_reporters: std::sync::Mutex::new(HashMap::new()),
            ping_addresses: std::sync::Mutex::new(HashMap::new()),
            // Per server: a heartbeat every 30 seconds and metrics every minute, with room
            // for a retry.
            heartbeats: Limit::new(6),
            metrics: Limit::new(2),
            own_update_asked: std::sync::Mutex::new(None),
            local_servers: std::sync::OnceLock::new(),
            local_members_seen: std::sync::Mutex::new(None),
            geo: std::sync::OnceLock::new(),
            data_dir: std::sync::OnceLock::new(),
            admin: std::sync::OnceLock::new(),
            live: tokio::sync::broadcast::channel(256).0,
            pulses: std::sync::Mutex::new(HashMap::new()),
            feed: std::sync::Mutex::new(std::collections::VecDeque::new()),
            // A pulse every ten seconds, with room for a retry.
            pulse_limit: Limit::new(9),
            // A roster of 50,000 players is 25 requests.
            player_posts: Limit::new(40),
            // A batch every five seconds, and a backlog after an outage in a few minutes.
            event_posts: Limit::new(60),
            action_posts: Limit::new(120),
            // A batch of writes every few seconds at most, on average; lookups as players
            // sign in and look at the leaderboards.
            stat_posts: Limit::per(600, Duration::from_secs(3600)),
            stat_reads: Limit::new(120),
            stats_cache: tokio::sync::Mutex::new(stats::Cache::default()),
            report_posts: Limit::per(reports::PER_HOUR, Duration::from_secs(3600)),
            content_posts: Limit::per(content::PER_HOUR, Duration::from_secs(3600)),
            suggestion_posts: Limit::per(roadmap::PER_ADDRESS_A_DAY, Duration::from_secs(86_400)),
            support_posts: Limit::per(support::PER_PLAYER_AN_HOUR, Duration::from_secs(3600)),
            beta_posts: Limit::per(beta::PER_PLAYER_AN_HOUR, Duration::from_secs(3600)),
            support_address_posts: Limit::per(support::PER_ADDRESS_AN_HOUR, Duration::from_secs(3600)),
            support_address_bytes: std::sync::Mutex::default(),
            support_refusals_said: Limit::per(1, Duration::from_secs(3600)),
            roadmap: std::sync::atomic::AtomicBool::new(false),
            chat_on: std::sync::atomic::AtomicBool::new(false),
            chat_unverified: std::sync::atomic::AtomicBool::new(false),
            chat: chat::ChatState::default(),
            names: std::sync::OnceLock::new(),
            host_checks: std::sync::atomic::AtomicBool::new(false),
            host_checks_private: std::sync::atomic::AtomicBool::new(false),
            matchmaking_server: std::sync::OnceLock::new(),
            host_check_http_port: std::sync::atomic::AtomicU16::new(80),
            host_checks_running: tokio::sync::Mutex::default(),
            budgets: limits::Budgets::default(),
            files_dir: std::path::Path::new(path)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map_or_else(|| std::path::PathBuf::from("."), std::path::Path::to_path_buf),
            report_storage_cap: std::sync::atomic::AtomicU64::new(reports::STORAGE_CAP),
            report_batch: std::sync::Mutex::new(reports::Batcher::default()),
        };
        c.claim_linked_names().await?;
        c.load_live().await?;
        Ok(c)
    }

    /// Releases names claimed for accounts that never linked (a registration
    /// that failed, or someone claiming names they don't use). Run now and then.
    pub async fn sweep(&self) -> sqlx::Result<u64> {
        let done = sqlx::query(
            "DELETE FROM names WHERE claimed_at < ?
               AND NOT EXISTS (SELECT 1 FROM links l WHERE l.global_id = names.global_id AND lower(l.username) = names.name_key)",
        )
        .bind(identity::now() - CLAIM_GRACE_SECS)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    /// Copies `from`'s links to `to`: the accounts of a server merged into another
    /// (`dedicated_server --merge-accounts`, the 0.5.0 cutover) are the other's now, and their
    /// players' links have to say so, or the server they moved to is told "that player isn't
    /// linked on this server" for each (no friends, no name of their own). A server only links
    /// an identity when the player first links it, signed: a link can't be made again from
    /// there, so the operator copies them. One `to` already has for the identity, or for the
    /// name with another identity, is left out and listed. `from`'s own stay. For the operator
    /// (`coordinator copy-links`). Answers how many were copied, and those left out.
    pub async fn copy_links(&self, from: &str, to: &str) -> sqlx::Result<(u64, Vec<(String, String)>)> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // Both members (a mistyped id copies nothing), and not the same one.
        let members: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM servers WHERE id IN (?, ?)")
            .bind(from)
            .bind(to)
            .fetch_one(&mut *tx)
            .await?;
        if from == to || members != 2 {
            return Err(sqlx::Error::RowNotFound);
        }
        let rows: Vec<(String, String, i64)> = sqlx::query_as("SELECT global_id, username, linked_at FROM links WHERE server_id = ? ORDER BY linked_at")
            .bind(from)
            .fetch_all(&mut *tx)
            .await?;
        let mut copied = 0;
        let mut left = Vec::new();
        for (global_id, username, linked_at) in rows {
            // The name in any case: names are one whatever their case.
            let taken: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM links WHERE server_id = ? AND (global_id = ? OR lower(username) = lower(?))")
                .bind(to)
                .bind(&global_id)
                .bind(&username)
                .fetch_one(&mut *tx)
                .await?;
            if taken > 0 {
                let same: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM links WHERE server_id = ? AND global_id = ? AND username = ?")
                    .bind(to)
                    .bind(&global_id)
                    .bind(&username)
                    .fetch_one(&mut *tx)
                    .await?;
                if same == 0 {
                    left.push((global_id, username));
                }
                continue;
            }
            sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES (?, ?, ?, ?)")
                .bind(&global_id)
                .bind(to)
                .bind(&username)
                .bind(linked_at)
                .execute(&mut *tx)
                .await?;
            copied += 1;
        }
        tx.commit().await?;
        Ok((copied, left))
    }

    /// A member's links as they are now, for [`Coordinator::restore_links`]: taken before a
    /// merge's `copy-links`, so a rollback can undo it. `None`: no such member.
    pub async fn save_links(&self, server: &str) -> sqlx::Result<Option<SavedLinks>> {
        let member: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM servers WHERE id = ?").bind(server).fetch_one(&self.pool).await?;
        if member == 0 {
            return Ok(None);
        }
        let links: Vec<(String, String, i64)> = sqlx::query_as("SELECT global_id, username, linked_at FROM links WHERE server_id = ? ORDER BY linked_at")
            .bind(server)
            .fetch_all(&self.pool)
            .await?;
        Ok(Some(SavedLinks {
            server: server.to_string(),
            saved_at: identity::now(),
            links,
        }))
    }

    /// Puts a member's links back as `saved` had them, undoing `copy-links` after a merge was
    /// rolled back: links it doesn't have that are older than it go (`copy-links` keeps each
    /// link's own time, from before the save), links made since are kept (players who signed
    /// up meanwhile keep theirs), and saved links missing are put back. Answers (removed, put
    /// back, kept as made since); `None`: no such member.
    pub async fn restore_links(&self, saved: &SavedLinks) -> sqlx::Result<Option<(u64, u64, u64)>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let member: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM servers WHERE id = ?")
            .bind(&saved.server)
            .fetch_one(&mut *tx)
            .await?;
        if member == 0 {
            return Ok(None);
        }
        let had: std::collections::HashSet<&str> = saved.links.iter().map(|(g, _, _)| g.as_str()).collect();
        let now: Vec<(String, i64)> = sqlx::query_as("SELECT global_id, linked_at FROM links WHERE server_id = ?")
            .bind(&saved.server)
            .fetch_all(&mut *tx)
            .await?;
        let (mut removed, mut kept) = (0, 0);
        for (global_id, linked_at) in &now {
            if had.contains(global_id.as_str()) {
                continue;
            }
            if *linked_at >= saved.saved_at {
                kept += 1;
                continue;
            }
            sqlx::query("DELETE FROM links WHERE server_id = ? AND global_id = ?")
                .bind(&saved.server)
                .bind(global_id)
                .execute(&mut *tx)
                .await?;
            removed += 1;
        }
        let mut put_back = 0;
        for (global_id, username, linked_at) in &saved.links {
            put_back += sqlx::query("INSERT OR IGNORE INTO links (global_id, server_id, username, linked_at) VALUES (?, ?, ?, ?)")
                .bind(global_id)
                .bind(&saved.server)
                .bind(username)
                .bind(linked_at)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        }
        tx.commit().await?;
        Ok(Some((removed, put_back, kept)))
    }

    /// Removes a member server: its links, and names only it used. For the
    /// operator (`coordinator remove-server`).
    pub async fn remove_server(&self, server_id: &str) -> sqlx::Result<bool> {
        let done = sqlx::query("DELETE FROM servers WHERE id = ?").bind(server_id).execute(&self.pool).await?;
        sqlx::query("DELETE FROM player_content WHERE server_id = ?").bind(server_id).execute(&self.pool).await?;
        self.sweep().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Releases the names `server` reserved that nobody uses: its links made over an hour
    /// ago for identities never seen online anywhere and linked on no other server (throwaway
    /// identities, made to squat names), and the names only those links held. For the
    /// operator (`coordinator purge-names`, or the admin UI). Answers how many links went.
    ///
    /// A real player is online as they link, so their server reports them within 30 seconds
    /// (links from before this was recorded count as seen). One that left sooner, and never
    /// came back, loses their link too. A server that also reports its throwaway identities
    /// online isn't caught by this: remove it instead.
    pub async fn purge_unused_names(&self, server_id: &str) -> sqlx::Result<u64> {
        let done = sqlx::query(
            "DELETE FROM links WHERE server_id = ? AND linked_at < ?
               AND NOT EXISTS (SELECT 1 FROM seen_online s WHERE s.global_id = links.global_id)
               AND NOT EXISTS (SELECT 1 FROM links o WHERE o.global_id = links.global_id AND o.server_id != links.server_id)",
        )
        .bind(server_id)
        .bind(identity::now() - CLAIM_GRACE_SECS)
        .execute(&self.pool)
        .await?;
        self.sweep().await?;
        Ok(done.rows_affected())
    }

    /// Whether `host` is one of `server`'s names.
    async fn owns_host(&self, server: &str, host: &str) -> sqlx::Result<bool> {
        let owner: Option<String> = sqlx::query_scalar("SELECT server_id FROM server_names WHERE name = ?")
            .bind(identity::host_key(host))
            .fetch_optional(&self.pool)
            .await?;
        Ok(owner.as_deref() == Some(server))
    }

    /// Reserves the names of accounts linked before names were reserved,
    /// oldest link first. Harmless to repeat.
    async fn claim_linked_names(&self) -> sqlx::Result<()> {
        let links: Vec<(String, String, i64)> = sqlx::query_as("SELECT global_id, username, linked_at FROM links ORDER BY linked_at")
            .fetch_all(&self.pool)
            .await?;
        for (global_id, username, at) in links {
            self.claim(&global_id, &username, at).await?;
        }
        Ok(())
    }

    /// Claims `name` for `global_id` unless someone else has it. Returns
    /// whether it's theirs now.
    async fn claim(&self, global_id: &str, name: &str, now: i64) -> sqlx::Result<bool> {
        self.claim_for(global_id, name, now, None).await
    }

    async fn claim_for(&self, global_id: &str, name: &str, now: i64, server: Option<&str>) -> sqlx::Result<bool> {
        let key = identity::name_key(name);
        sqlx::query("INSERT OR IGNORE INTO names (name_key, name, global_id, claimed_at, server_id) VALUES (?, ?, ?, ?, ?)")
            .bind(&key)
            .bind(name.trim())
            .bind(global_id)
            .bind(now)
            .bind(server)
            .execute(&self.pool)
            .await?;
        Ok(self.owner(&key).await?.as_deref() == Some(global_id))
    }

    async fn owner(&self, key: &str) -> sqlx::Result<Option<String>> {
        sqlx::query_scalar("SELECT global_id FROM names WHERE name_key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
    }

    /// Releases `global_id`'s names that none of its accounts use any more
    /// (after a rename or an unlink), past the grace for new accounts.
    async fn release_unused(&self, global_id: &str, now: i64) -> sqlx::Result<()> {
        let used: Vec<String> = sqlx::query_scalar("SELECT username FROM links WHERE global_id = ?")
            .bind(global_id)
            .fetch_all(&self.pool)
            .await?;
        let used: Vec<String> = used.iter().map(|u| identity::name_key(u)).collect();
        let owned: Vec<(String, i64)> = sqlx::query_as("SELECT name_key, claimed_at FROM names WHERE global_id = ?")
            .bind(global_id)
            .fetch_all(&self.pool)
            .await?;
        for (key, claimed_at) in owned {
            if !used.contains(&key) && now - claimed_at >= CLAIM_GRACE_SECS {
                sqlx::query("DELETE FROM names WHERE name_key = ? AND global_id = ?")
                    .bind(&key)
                    .bind(global_id)
                    .execute(&self.pool)
                    .await?;
            }
        }
        Ok(())
    }

    /// The HTTP API.
    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/v1/info", get(info))
            .route("/v1/join", post(join))
            .route("/v1/heartbeat", post(heartbeat))
            .route("/v1/servers", get(servers))
            .route("/v1/roadmap", get(roadmap_public))
            .route("/v1/suggestions", post(suggest))
            .route("/v1/suggestions/mine", get(my_suggestions))
            .route("/v1/reports/mine", get(my_reports))
            .route("/v1/support", post(support_send).layer(DefaultBodyLimit::max(support::MAX_BODY)))
            .route("/v1/support/mine", get(my_support))
            .route("/v1/beta", get(my_beta))
            .route("/v1/beta/{programme}/{action}", post(beta_post))
            .route("/v1/changes", post(changes))
            .route("/v1/relations/{global_id}", get(relations))
            .route("/v1/names/claim", post(claim_name))
            .route("/v1/names/{name}", get(name_owner))
            .route("/v1/metrics", post(metrics_report))
            .route("/v1/pulse", post(pulse))
            .route("/v1/players", post(players_report).layer(DefaultBodyLimit::max(players::MAX_BODY)))
            .route("/v1/actions/{id}", post(action_result))
            .route("/v1/recordings/{id}", post(recording_post).layer(DefaultBodyLimit::max(recordings::MAX_BODY)))
            .route("/v1/pings", post(pings))
            .route("/v1/stats", post(stats_report).layer(DefaultBodyLimit::max(stats::MAX_BODY)))
            .route("/v1/stats/players", post(stats_of_players))
            .route("/v1/leaderboards", get(leaderboards))
            .route("/v1/leaderboards/players", post(leaderboard_players))
            .route("/v1/reports", post(report).layer(DefaultBodyLimit::max(reports::MAX_BODY)))
            .route("/v1/content", post(player_content).layer(DefaultBodyLimit::max(content::MAX_BODY)))
            .route("/v1/events", post(events_report).layer(DefaultBodyLimit::max(sessions::MAX_BODY)))
            .route("/v1/chat/send", post(chat::send))
            .route("/v1/chat/wait", get(chat::wait))
            .route("/v1/chat/history", get(chat::history))
            .route("/v1/chat/conversations", get(chat::conversations))
            .route("/v1/chat/read", post(chat::read))
            .route("/v1/chat/delete", post(chat::delete))
            .route("/v1/chat/report", post(chat::report))
            .layer(DefaultBodyLimit::max(MAX_BODY))
            .layer(axum::middleware::from_fn_with_state(Arc::clone(&self), bounded))
            .with_state(self)
    }

    /// The server a request comes from, by its secret.
    async fn server(&self, headers: &HeaderMap) -> Result<String, Answer> {
        let secret = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "sign in with the server's secret"))?;
        sqlx::query_scalar::<_, String>("SELECT id FROM servers WHERE secret_hash = ?")
            .bind(hash(secret.trim()))
            .fetch_optional(&self.pool)
            .await
            .map_err(internal)?
            .ok_or_else(|| fail(StatusCode::UNAUTHORIZED, "unknown server; join again"))
    }

    /// Records who is online on `server` now: those of `online` linked there (a server only
    /// speaks for its own players). Whoever it no longer lists is offline there. Only a string
    /// lookup per id: linked ids were checked when they linked.
    async fn set_online(&self, server: &str, online: &[String]) -> sqlx::Result<()> {
        let linked: std::collections::HashSet<String> = if online.is_empty() {
            std::collections::HashSet::new()
        } else {
            sqlx::query_scalar("SELECT global_id FROM links WHERE server_id = ?")
                .bind(server)
                .fetch_all(&self.pool)
                .await?
                .into_iter()
                .collect()
        };
        let now = identity::now();
        let newly: Vec<String> = {
            let mut presence = self.presence.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // What this server said before (to keep "since"), and anything gone quiet anywhere.
            let mut before: HashMap<String, Seen> = HashMap::new();
            presence.retain(|id, on| {
                if let Some(seen) = on.remove(server) {
                    before.insert(id.clone(), seen);
                }
                on.retain(|_, seen| now - seen.at <= ONLINE_FOR);
                !on.is_empty()
            });
            let mut newly = Vec::new();
            for id in online.iter().filter(|id| linked.contains(*id)) {
                let since = match before.get(id) {
                    Some(seen) if now - seen.at <= ONLINE_FOR => seen.since,
                    _ => {
                        newly.push(id.clone());
                        now
                    }
                };
                presence.entry(id.clone()).or_default().insert(server.to_string(), Seen { since, at: now });
            }
            newly
        };
        // Where each player has been seen online, for vouching friendships (see `vouched`).
        if !newly.is_empty() {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for id in &newly {
                sqlx::query("INSERT OR IGNORE INTO seen_online (global_id, server_id, first_seen) VALUES (?, ?, ?)")
                    .bind(id)
                    .bind(server)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        }
        Ok(())
    }

    /// The servers other than `except` that say `global_id` is online on them now, each with
    /// since when.
    fn online_on(&self, global_id: &str, except: &str) -> Vec<(String, i64)> {
        let now = identity::now();
        let presence = self.presence.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        presence
            .get(global_id)
            .into_iter()
            .flatten()
            .filter(|(on, seen)| *on != except && now - seen.at <= ONLINE_FOR)
            .map(|(on, seen)| (on.clone(), seen.since))
            .collect()
    }

    /// Whether `server` says `global_id` is online on it now.
    fn online_here(&self, global_id: &str, server: &str) -> bool {
        let now = identity::now();
        let presence = self.presence.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        presence.get(global_id).and_then(|on| on.get(server)).is_some_and(|seen| now - seen.at <= ONLINE_FOR)
    }

    /// Whether a server that said `a` and `b` are friends has seen both of them online (a
    /// friendship from before servers were recorded: any server). A member can make up a
    /// friendship between any two players linked on it; this at least needs it to say both
    /// played there.
    async fn vouched(&self, a: &str, b: &str) -> sqlx::Result<bool> {
        let (a, b) = if a < b { (a, b) } else { (b, a) };
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM seen_online x JOIN seen_online y ON y.server_id = x.server_id
              WHERE x.global_id = ? AND y.global_id = ?
                AND EXISTS (SELECT 1 FROM friendship_servers f WHERE f.a = ? AND f.b = ? AND f.server_id IN (x.server_id, '*'))",
        )
        .bind(a)
        .bind(b)
        .bind(a)
        .bind(b)
        .fetch_one(&self.pool)
        .await?;
        Ok(n > 0)
    }

    /// Where `friend` is playing, for `me`'s friend list on the server `asking` (when it's
    /// another one): that server's name, region and host, and the friend's name there.
    ///
    /// A member server can say that anyone linked on it is online there. So each server's
    /// word is kept apart, and when several say so, the one where the friend linked most
    /// recently wins (a link needs the friend's own, recent signature), then the one they
    /// came on last. Unlisted servers aren't given out, and only for a vouched friendship.
    async fn elsewhere(&self, me: &str, friend: &str, asking: &str) -> sqlx::Result<Option<Value>> {
        let on = self.online_on(friend, asking);
        if on.is_empty() || !self.vouched(me, friend).await? {
            return Ok(None);
        }
        let links: Vec<(String, Option<String>, String, i64, Option<String>)> =
            sqlx::query_as("SELECT s.id, s.listing, l.username, l.linked_at, s.host_check FROM links l JOIN servers s ON s.id = l.server_id WHERE l.global_id = ?")
                .bind(friend)
                .fetch_all(&self.pool)
                .await?;
        let best = links
            .into_iter()
            .filter_map(|(id, listing, username, linked_at, checked)| {
                let since = on.iter().find(|(s, _)| *s == id)?.1;
                let listing = serde_json::from_str::<Listing>(&listing?).ok().filter(|l| l.listed)?;
                // A host its server didn't answer at isn't given out.
                if !self.host_passed(checked.as_deref(), &listing) {
                    return None;
                }
                Some(((linked_at, since), listing, username))
            })
            .max_by_key(|(order, ..)| *order);
        Ok(best.map(|(_, listing, username)| json!({ "username": username, "server": listing.name, "region": listing.region, "host": listing.host })))
    }

    /// Records the names `server` goes by (first come, first served, at most
    /// [`MAX_SERVER_NAMES`]). Answers why any of them isn't its, for its log and the admin UI.
    async fn claim_server_names(&self, server: &str, listing: &Listing) -> sqlx::Result<Vec<String>> {
        let mut keys: Vec<String> = listing.names.iter().chain([&listing.host]).map(|n| identity::host_key(n)).collect();
        keys.sort();
        keys.dedup();
        let mut held: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_names WHERE server_id = ?")
            .bind(server)
            .fetch_one(&self.pool)
            .await?;
        let mut clashes = Vec::new();
        for key in keys {
            let owner = |key: String| async move {
                sqlx::query_scalar::<_, String>("SELECT server_id FROM server_names WHERE name = ?")
                    .bind(key)
                    .fetch_optional(&self.pool)
                    .await
            };
            let mut found = owner(key.clone()).await?;
            if found.is_none() && held < MAX_SERVER_NAMES {
                sqlx::query("INSERT OR IGNORE INTO server_names (name, server_id) VALUES (?, ?)")
                    .bind(&key)
                    .bind(server)
                    .execute(&self.pool)
                    .await?;
                held += 1;
                found = owner(key.clone()).await?;
            }
            match found {
                Some(owner) if owner == server => {}
                // The matchmaking server's own name, which its relays list too (--mm-record, so
                // one could take it over in a failover): theirs to stand in for, not a clash to
                // warn about every heartbeat (2026-11-13, every relay said so in the admin UI).
                Some(owner) if self.matchmaking_server.get() == Some(&owner) && listing.role == "relay" => {}
                Some(_) => clashes.push(format!("{key} is another member server's name: players' signatures for it aren't taken from this server")),
                None => clashes.push(format!(
                    "{key} wasn't recorded: a server has at most {MAX_SERVER_NAMES} names (the operator can remove it and let it join again)"
                )),
            }
        }
        let mut all = self.name_clashes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if all.get(server) != Some(&clashes) {
            for clash in &clashes {
                tracing::warn!("server {server}: {clash}");
            }
            if clashes.is_empty() {
                all.remove(server);
            } else {
                all.insert(server.to_string(), clashes.clone());
            }
        }
        Ok(clashes)
    }

    async fn linked(&self, server: &str, global_id: &str) -> sqlx::Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM links WHERE server_id = ? AND global_id = ?")
            .bind(server)
            .bind(global_id)
            .fetch_one(&self.pool)
            .await?
            > 0)
    }

    /// Applies one change from `server`; the error is for that change alone.
    /// A link answers whether its name clashes with another player's.
    async fn apply(&self, server: &str, change: &Value) -> Result<Value, String> {
        let text = |k: &str| change[k].as_str().unwrap_or_default().to_string();
        let now = identity::now();
        let result: Result<Value, String> = match change["op"].as_str().unwrap_or_default() {
            "link" => {
                let (global_id, username, signature, host) = (text("global_id"), text("username"), text("signature"), text("host"));
                let time = change["time"].as_i64().unwrap_or_default();
                if !identity::is_global_id(&global_id) || !valid_name(&username) {
                    return Err("not an identity, or not a name".into());
                }
                // Signed for a host this server goes by: not for another server's.
                if !self.owns_host(server, &host).await.map_err(|e| e.to_string())? {
                    return Err(format!("{host} isn't one of this server's names"));
                }
                // The server checked the time when the player linked (within minutes); a change
                // may arrive days later, after an outage, so here it's only a bound: an old
                // signature can't be brought back.
                if !link_signed_lately(time, now) {
                    return Err("the player's signature is too old, or from the future".into());
                }
                if !identity::verify(&global_id, &identity::link_message(&host, &username, time), &signature) {
                    return Err("the player's signature doesn't match".into());
                }
                // The same link again (a retry) changes nothing: it isn't a new link, and keeps
                // its time.
                if !self.has_link(server, &global_id, &username).await.map_err(|e| e.to_string())? {
                    let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(|e| e.to_string())?;
                    // One identity per account and one account per identity, on each server.
                    sqlx::query("DELETE FROM links WHERE server_id = ? AND (username = ? OR global_id = ?)")
                        .bind(server)
                        .bind(&username)
                        .bind(&global_id)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| e.to_string())?;
                    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES (?, ?, ?, ?)")
                        .bind(&global_id)
                        .bind(server)
                        .bind(&username)
                        .bind(now)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| e.to_string())?;
                    tx.commit().await.map_err(|e| e.to_string())?;
                }
                // The name comes with the link: the player's own, or someone else's already.
                let ours = self.claim(&global_id, &username, now).await.map_err(|e| e.to_string())?;
                self.release_unused(&global_id, now).await.map_err(|e| e.to_string())?;
                Ok(json!({ "conflict": !ours }))
            }
            "unlink" => {
                let global_id = text("global_id");
                sqlx::query("DELETE FROM links WHERE server_id = ? AND global_id = ?")
                    .bind(server)
                    .bind(&global_id)
                    .execute(&self.pool)
                    .await
                    .map_err(|e| e.to_string())?;
                self.release_unused(&global_id, now).await.map_err(|e| e.to_string())?;
                Ok(json!({}))
            }
            "friends" => {
                let (a, b) = (text("a"), text("b"));
                self.require_linked(server, &[&a, &b]).await?;
                if a == b {
                    return Err("a player can't befriend themselves".into());
                }
                let friends = change["friends"].as_bool().unwrap_or(false);
                // A block anywhere wins: no friendship while either blocks the other.
                if friends && self.blocked_either_way(&a, &b).await.map_err(|e| e.to_string())? {
                    return Err("one of them blocked the other".into());
                }
                self.set_friends(&a, &b, friends, now, server).await.map(|()| json!({})).map_err(|e| e.to_string())
            }
            "block" => {
                let (from, to) = (text("from"), text("to"));
                self.require_linked(server, &[&from, &to]).await?;
                let blocked = change["blocked"].as_bool().unwrap_or(false);
                // A block is cleared only by the server that set it, or by one the blocking
                // player is playing on now: another member where both are linked can't lift
                // it to force a friendship. Setting it again keeps where it was set first.
                if !blocked {
                    let set: Option<(i64, Option<String>)> = sqlx::query_as("SELECT blocked, origin FROM blocks WHERE from_id = ? AND to_id = ?")
                        .bind(&from)
                        .bind(&to)
                        .fetch_optional(&self.pool)
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some((1, origin)) = set {
                        if origin.as_deref() != Some(server) && !self.online_here(&from, server) {
                            return Err("the block was set on another server: it's lifted there, or here while the player who set it is online".into());
                        }
                    }
                }
                sqlx::query(
                    "INSERT INTO blocks (from_id, to_id, blocked, updated, origin) VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT(from_id, to_id) DO UPDATE SET blocked = excluded.blocked, updated = excluded.updated,
                       origin = CASE WHEN excluded.blocked = 1 AND blocks.blocked = 1 THEN blocks.origin ELSE excluded.origin END",
                )
                .bind(&from)
                .bind(&to)
                .bind(i64::from(blocked))
                .bind(now)
                .bind(blocked.then_some(server))
                .execute(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
                if blocked {
                    self.set_friends(&from, &to, false, now, server).await.map_err(|e| e.to_string())?;
                }
                Ok(json!({}))
            }
            other => Err(format!("unknown change {other:?}")),
        };
        result
    }

    async fn require_linked(&self, server: &str, ids: &[&str]) -> Result<(), String> {
        for id in ids {
            if !self.linked(server, id).await.map_err(|e| e.to_string())? {
                return Err(format!("{} isn't linked on this server", identity::short(id)));
            }
        }
        Ok(())
    }

    async fn blocked_either_way(&self, a: &str, b: &str) -> sqlx::Result<bool> {
        Ok(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM blocks WHERE blocked = 1 AND ((from_id = ? AND to_id = ?) OR (from_id = ? AND to_id = ?))")
                .bind(a)
                .bind(b)
                .bind(b)
                .bind(a)
                .fetch_one(&self.pool)
                .await?
                > 0,
        )
    }

    /// Records a friendship change from `server`, and which servers said they're friends
    /// (see `vouched`).
    async fn set_friends(&self, a: &str, b: &str, friends: bool, now: i64, server: &str) -> sqlx::Result<()> {
        let (a, b) = if a < b { (a, b) } else { (b, a) };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO friendships (a, b, friends, updated) VALUES (?, ?, ?, ?)
             ON CONFLICT(a, b) DO UPDATE SET friends = excluded.friends, updated = excluded.updated",
        )
        .bind(a)
        .bind(b)
        .bind(i64::from(friends))
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let sources = if friends {
            sqlx::query("INSERT OR IGNORE INTO friendship_servers (a, b, server_id) VALUES (?, ?, ?)")
                .bind(a)
                .bind(b)
                .bind(server)
        } else {
            sqlx::query("DELETE FROM friendship_servers WHERE a = ? AND b = ?").bind(a).bind(b)
        };
        sources.execute(&mut *tx).await?;
        tx.commit().await
    }

    async fn has_link(&self, server: &str, global_id: &str, username: &str) -> sqlx::Result<bool> {
        Ok(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM links WHERE server_id = ? AND global_id = ? AND username = ?")
                .bind(server)
                .bind(global_id)
                .bind(username)
                .fetch_one(&self.pool)
                .await?
                > 0,
        )
    }

    /// Whether `server` may make the new links in `changes` now (within
    /// [`MAX_NEW_LINKS_PER_HOUR`] and [`MAX_LINKS_PER_SERVER`]). Repeats of links it has
    /// don't count.
    async fn links_allowed(&self, server: &str, changes: &[Value]) -> sqlx::Result<Result<(), &'static str>> {
        let mut new = 0;
        for change in changes.iter().filter(|c| c["op"] == "link") {
            let text = |k: &str| change[k].as_str().unwrap_or_default();
            if !self.has_link(server, text("global_id"), text("username")).await? {
                new += 1;
            }
        }
        if new == 0 {
            return Ok(Ok(()));
        }
        let (lately, all): (i64, i64) = sqlx::query_as("SELECT COALESCE(SUM(linked_at > ?), 0), COUNT(*) FROM links WHERE server_id = ?")
            .bind(identity::now() - 3600)
            .bind(server)
            .fetch_one(&self.pool)
            .await?;
        Ok(if all + new > MAX_LINKS_PER_SERVER {
            Err("this server has as many links as a server may have")
        } else if lately + new
            > if self.matchmaking_server.get().is_some_and(|m| m == server) {
                MAX_NEW_LINKS_PER_HOUR_MATCHMAKING
            } else {
                MAX_NEW_LINKS_PER_HOUR
            }
        {
            Err("too many new links this hour; send them again later")
        } else {
            Ok(())
        })
    }
}

/// The stored form of a server secret.
fn hash(secret: &str) -> String {
    identity::base32_encode(&sha2::Sha256::digest(secret.as_bytes()))
}

/// Compares secrets in time that doesn't depend on where they differ.
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn info(State(c): State<Shared>) -> Answer {
    let servers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM servers").fetch_one(&c.pool).await.unwrap_or(0);
    // Its names (`--name`): a member server moving to one of them from another asks here first,
    // by the address it trusts, before taking its secret there.
    let names = c.names.get().cloned().unwrap_or_default();
    ok(json!({ "name": "5th Echelon coordinator", "version": env!("FE_RELEASE"), "servers": servers, "names": names }))
}

#[derive(Deserialize)]
struct JoinRequest {
    token: String,
    server_id: String,
}

async fn join(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    if !c.joins.check(&limit_key(client_ip(peer, &headers))) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many attempts; try again in a minute");
    }
    let req: JoinRequest = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if c.join_token.is_empty() || !same_secret(req.token.trim(), &c.join_token) {
        return fail(StatusCode::FORBIDDEN, "wrong join token");
    }
    let id = req.server_id.trim();
    if id.is_empty() || id.len() > 64 || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-') {
        return fail(StatusCode::BAD_REQUEST, "server ids are up to 64 letters, digits and -");
    }
    // An id that already joined is that server's: a new secret for it needs its current one
    // (the token alone would let any holder take over any member, whose ids are public).
    let exists: Option<String> = match sqlx::query_scalar("SELECT id FROM servers WHERE id = ?").bind(id).fetch_optional(&c.pool).await {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    if exists.is_some() && c.server(&headers).await.ok().as_deref() != Some(id) {
        tracing::warn!("refused a join as the existing server {id}");
        return fail(
            StatusCode::CONFLICT,
            "that server id has joined already; joining again needs its current secret (or the operator removes it)",
        );
    }
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    let secret = identity::base32_encode(&bytes);
    // Joining again (a lost credentials file) replaces the secret; holders of the token are
    // trusted with that.
    let done = sqlx::query(
        "INSERT INTO servers (id, secret_hash, joined_at) VALUES (?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET secret_hash = excluded.secret_hash",
    )
    .bind(id)
    .bind(hash(&secret))
    .bind(identity::now())
    .execute(&c.pool)
    .await;
    match done {
        Ok(_) => {
            tracing::info!("server {id} joined");
            ok(json!({ "secret": secret }))
        }
        Err(e) => internal(e),
    }
}

async fn heartbeat(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let mut listing: Listing = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !c.heartbeats.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "a heartbeat every 30 seconds is enough");
    }
    if let Err(why) = listing.check() {
        return fail(StatusCode::BAD_REQUEST, why);
    }
    // Its names, first come, first served: a name another server has stays theirs, and the
    // server hears about it (newer servers log it).
    let clashes = match c.claim_server_names(&server, &listing).await {
        Ok(clashes) => clashes,
        Err(e) => return internal(e),
    };
    // A count the directory can sort by, but not past the server's own players, nor more than
    // any server here holds (one said 4,294,967,295 to top the list).
    // (A server too old to say its total says 0.)
    if listing.players_total > 0 {
        listing.players_online = listing.players_online.min(listing.players_total);
    }
    listing.players_online = listing.players_online.min(MAX_LISTED_PLAYERS);
    let online = listing.players_online;
    if let Some(playing) = listing.playing.as_mut() {
        playing.bound(online);
    }
    let text = match serde_json::to_string(&listing) {
        Ok(t) => t,
        Err(e) => return internal(e),
    };
    if let Err(e) = sqlx::query("UPDATE servers SET listing = ?, last_seen = ? WHERE id = ?")
        .bind(text)
        .bind(identity::now())
        .bind(&server)
        .execute(&c.pool)
        .await
    {
        return internal(e);
    }
    if let Err(e) = c.set_online(&server, &listing.online).await {
        return internal(e);
    }
    c.publish(admin::live::Event::Network);
    let mut warnings = clashes;
    match c.host_check_after_heartbeat(&server, &listing).await {
        Ok(Some(why)) => warnings.push(why),
        Ok(None) => {}
        Err(e) => return internal(e),
    }
    let mut answer = json!({});
    if !warnings.is_empty() {
        answer["warnings"] = json!(warnings);
    }
    // The release this server should install now, if any.
    match c.update_for(&server, &listing.version, u64::from(listing.players_online)).await {
        Ok(Some(version)) => answer["update"] = json!({ "version": version }),
        Ok(None) => {}
        Err(e) => return internal(e),
    }
    // Its maintenance windows and the network's, for its games' overlay.
    match c.heartbeat_maintenance(&server, identity::now()).await {
        Ok(windows) => answer["maintenance"] = windows,
        Err(e) => return internal(e),
    }
    // Urgent notices to every player (0.5.2's U), for its games' overlay.
    match c.live_notices(identity::now()).await {
        Ok(n) => answer["notices"] = json!(n),
        Err(e) => return internal(e),
    }
    // Whether it may reboot now for the system's updates (0.5.2, reboots.rs).
    if let Some(state) = &listing.reboot {
        match c.reboot_answer(&server, state, identity::now()).await {
            Ok(Some(why)) => answer["reboot"] = json!({ "why": why }),
            Ok(None) => {}
            Err(e) => return internal(e),
        }
    }
    // A beta's test server: its active members, the only players it lets in (0.5.7, beta.rs).
    match c.beta_pulse(&server, &listing.online, identity::now()).await {
        Ok(Some(beta)) => answer["beta"] = beta,
        Ok(None) => {}
        Err(e) => return internal(e),
    }
    // Its accounts that may play while a window closes it (0.5.2).
    match c.maintenance_testers(&server).await {
        Ok(testers) => answer["maintenance_testers"] = json!(testers),
        Err(e) => return internal(e),
    }
    // Which client builds to take (clients.rs).
    match c.client_rules().await {
        Ok(rules) => answer["clients"] = rules,
        Err(e) => return internal(e),
    }
    // The network's relays, for a matchmaking server to work with (its players' games may use
    // any of them), and this member's links to the others: a key per pair of members, which
    // the two use to sign what they send each other (relays' reports to the matchmaking server,
    // its answers, forwarding between relays). Only a member running a helper gets them.
    match c.helpers().await {
        Ok(helpers) => {
            // Only a member among the helpers (its relay checked, offered, up to date).
            if helpers.iter().any(|h| h["id"].as_str() == Some(server.as_str())) {
                match c.links_for(&server, &helpers).await {
                    Ok(links) => answer["links"] = json!(links),
                    Err(e) => return internal(e),
                }
            }
            answer["relays"] = json!(helpers);
        }
        Err(e) => return internal(e),
    }
    ok(answer)
}

/// A server's metrics report (see [`metrics`]).
async fn metrics_report(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let report: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !c.metrics.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "metrics every minute are enough");
    }
    if report.to_string().len() > metrics::MAX_REPORT || !report["metrics"].is_object() {
        return fail(StatusCode::BAD_REQUEST, "not a metrics report");
    }
    match c.record_metrics(&server, &report).await {
        Ok(()) => {
            c.publish(admin::live::Event::Metrics);
            ok(json!({}))
        }
        Err(e) => internal(e),
    }
}

/// A server's live numbers, every ten seconds, for the admin UI. The answer carries the
/// actions admins asked of it (see [`players`]).
async fn pulse(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let p: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !c.pulse_limit.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "a pulse every ten seconds is enough");
    }
    // The list of who's online (for the admin UI's map) makes up most of it: 300 players,
    // checked and capped when it's kept (admin::live).
    if p.to_string().len() > 128 * 1024 || !p["players"].is_object() {
        return fail(StatusCode::BAD_REQUEST, "not a pulse");
    }
    if let Err(e) = c.record_pulse(&server, &p).await {
        return internal(e);
    }
    let actions = match c.pending_actions(&server).await {
        Ok(actions) => actions,
        Err(e) => return internal(e),
    };
    // Its players online with answers from support they haven't read: the overlay says so.
    let online: Vec<i64> = p["online"].as_array().into_iter().flatten().filter_map(|o| o["id"].as_i64()).collect();
    let support = if c.has_roadmap() {
        c.support_unread_for(&server, &online).await.unwrap_or_default()
    } else {
        Vec::new()
    };
    // The network's rules, for its servers to check names (always) and messages (with chat) by,
    // the coordinator checking again: the words and names its admins allowed, its own extra words.
    let (allow, extra, discord_invites) = c.chat_settings().await;
    // Who wears the TESTER tag (BP22), by identity: the overlay shows it on friend lists and
    // in Find players too, not only in chat.
    let mut testers: Vec<String> = c.beta_testers().await.into_iter().collect();
    testers.sort();
    ok(json!({
        "actions": actions,
        "support": support,
        "rules": { "allow": allow, "extra": extra, "discord_invites": discord_invites },
        "chat": c.has_chat(),
        "testers": testers,
    }))
}

/// A server's players' session events (see [`sessions`]).
async fn events_report(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let events: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !c.event_posts.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many event reports; send the rest in a minute");
    }
    match events["events"].as_array() {
        None => return fail(StatusCode::BAD_REQUEST, "not an events report"),
        Some(list) if list.len() > sessions::MAX_EVENTS => return fail(StatusCode::PAYLOAD_TOO_LARGE, "at most 500 events a request"),
        Some(_) => {}
    }
    match c.record_events(&server, &events).await {
        Ok(kept) => ok(json!({ "kept": kept })),
        Err(e) => internal(e),
    }
}

/// A server's players and play sessions (see [`players`]).
async fn players_report(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let roster: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !c.player_posts.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many players reports; send the rest in a minute");
    }
    let count = |k: &str| roster[k].as_array().map_or(0, Vec::len);
    if !roster["players"].is_array() && !roster["sessions"].is_array() {
        return fail(StatusCode::BAD_REQUEST, "not a players report");
    }
    if count("players") > players::MAX_PLAYERS || count("sessions") > players::MAX_SESSIONS {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "at most 2000 players and 5000 sessions a request");
    }
    match c.record_players(&server, &roster).await {
        Ok(answer) => {
            // Players on a banned player's PC, banned too (F10); then its players of identities
            // banned across the network, banned here too.
            if let Err(e) = c.record_hardware(&server, roster["players"].as_array().map_or(&[][..], Vec::as_slice)).await {
                tracing::warn!("hardware bans for {server}: {e}");
            }
            if let Err(e) = c.enforce_identity_bans(&server).await {
                tracing::warn!("network bans for {server}: {e}");
            }
            ok(answer)
        }
        Err(e) => internal(e),
    }
}

/// What came of an action a server was asked to carry out (see [`players`]).
async fn action_result(State(c): State<Shared>, headers: HeaderMap, Path(id): Path<i64>, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let result: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !c.action_posts.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many results; slow down");
    }
    if !result["ok"].is_boolean() {
        return fail(StatusCode::BAD_REQUEST, "not an action result");
    }
    match c.action_result(&server, id, &result).await {
        Ok(true) => ok(json!({ "ok": true })),
        // Another server's, or none: nothing said about which.
        Ok(false) => fail(StatusCode::NOT_FOUND, "no such action for this server"),
        Err(e) => internal(e),
    }
}

/// A match recording an admin asked a server for (see [`recordings`]).
async fn recording_post(State(c): State<Shared>, headers: HeaderMap, Path(id): Path<String>, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    if !c.action_posts.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many results; slow down");
    }
    match c.take_recording(&server, &id, body.to_vec()).await {
        Ok(Ok(())) => ok(json!({ "ok": true })),
        Ok(Err(recordings::Refused::NotAsked)) => fail(StatusCode::NOT_FOUND, "no admin asked this server for that recording"),
        Ok(Err(recordings::Refused::NoFolder)) => fail(StatusCode::SERVICE_UNAVAILABLE, "this coordinator keeps no recordings"),
        Ok(Err(recordings::Refused::NotARecording(why))) => {
            tracing::warn!("server {server}: refused recording {id}: {why}");
            fail(StatusCode::BAD_REQUEST, "not a match recording")
        }
        Err(e) => internal(e),
    }
}

/// A server's stat writes (see [`stats`]).
async fn stats_report(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let batch: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !c.stat_posts.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many stats requests this hour; send the rest later");
    }
    let (Some(epoch), Some(writes)) = (batch["epoch"].as_str().filter(|e| stats::valid_epoch(e)), batch["writes"].as_array()) else {
        return fail(StatusCode::BAD_REQUEST, "not a stats report");
    };
    if writes.len() > stats::MAX_WRITES {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "at most 1000 writes a request");
    }
    match c.apply_stats(&server, &epoch.to_ascii_lowercase(), writes).await {
        Ok(last_id) => ok(json!({ "ok": true, "last_id": last_id })),
        Err(e) => internal(e),
    }
}

/// A player's report, forwarded by their server (see [`reports`]).
/// What a player's game uploaded (content.rs): kept, the latest each, for the admins.
async fn player_content(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let v: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !c.content_posts.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too much content this hour; send the rest later");
    }
    let checked = match tokio::task::spawn_blocking(move || content::check(&v, identity::now())).await {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let content = match checked {
        Ok(c) => c,
        Err(why) => {
            tracing::warn!("server {server}: refused content: {why}");
            return fail(StatusCode::BAD_REQUEST, &why);
        }
    };
    match c.store_content(&server, &content).await {
        Ok(content::Stored::Kept) => ok(json!({ "ok": true })),
        // Both sent again later (a 5xx), not dropped: the player list catches up, or room is made.
        Ok(content::Stored::UnknownPlayer) => fail(StatusCode::SERVICE_UNAVAILABLE, "that player isn't known here yet; send it later"),
        Ok(content::Stored::Full) => fail(StatusCode::INSUFFICIENT_STORAGE, "this server's snapshots take all the room they may"),
        Err(e) => internal(e),
    }
}

async fn report(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let v: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let Some(id) = v["id"].as_str().filter(|id| reports::valid_id(id)) else {
        return fail(StatusCode::BAD_REQUEST, "id is 32 hex digits");
    };
    // The same report again (a retry): taken already.
    match c.report_exists(id).await {
        Ok(true) => return ok(json!({ "ok": true })),
        Ok(false) => {}
        Err(e) => return internal(e),
    }
    if !c.report_posts.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many reports this hour; send the rest later");
    }
    // Decompressing the files to check them is work for a blocking thread.
    let checked = match tokio::task::spawn_blocking(move || reports::check(&v, identity::now())).await {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let r = match checked {
        Ok(r) => r,
        Err(why) => {
            tracing::warn!("server {server}: refused a report: {why}");
            return fail(StatusCode::BAD_REQUEST, &why);
        }
    };
    match c.store_report(&server, &r).await {
        Ok(true) => {
            tracing::info!("server {server}: a report from {} ({} files)", r.player_name, r.files.len());
            c.publish(admin::live::Event::Report);
            c.alert_report(&server, &r).await;
            ok(json!({ "ok": true }))
        }
        Ok(false) => ok(json!({ "ok": true })),
        Err(e) => internal(e),
    }
}

/// The ids a stats lookup asks about, or the answer to give.
async fn stats_lookup(c: &Coordinator, headers: &HeaderMap, body: &[u8]) -> Result<Vec<Value>, Answer> {
    let server = c.server(headers).await?;
    let req: Value = parse(body)?;
    if !c.stat_reads.check(&server) {
        return Err(fail(StatusCode::TOO_MANY_REQUESTS, "too many stats lookups; slow down"));
    }
    let Some(ids) = req["ids"].as_array() else {
        return Err(fail(StatusCode::BAD_REQUEST, "not a stats lookup"));
    };
    if ids.len() > stats::MAX_IDS {
        return Err(fail(StatusCode::PAYLOAD_TOO_LARGE, "at most 200 ids a request"));
    }
    Ok(ids.clone())
}

/// Everything kept for some people (see [`stats`]).
async fn stats_of_players(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    match stats_lookup(&c, &headers, &body).await {
        Ok(ids) => c.player_stats(&ids).await.map_or_else(internal, ok),
        Err(e) => e,
    }
}

/// Where some people are on the leaderboards (see [`stats`]).
async fn leaderboard_players(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    match stats_lookup(&c, &headers, &body).await {
        Ok(ids) => c.player_ranks(&ids).await.map_or_else(internal, ok),
        Err(e) => e,
    }
}

/// The top of every leaderboard (see [`stats`]).
async fn leaderboards(State(c): State<Shared>, headers: HeaderMap, axum::extract::RawQuery(query): axum::extract::RawQuery) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    if !c.stat_reads.check(&server) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "the leaderboards change once a minute; slow down");
    }
    let count = query
        .unwrap_or_default()
        .split('&')
        .find_map(|kv| kv.strip_prefix("count="))
        .map_or(Some(stats::MAX_COUNT), |n| n.parse::<usize>().ok().filter(|n| (1..=stats::MAX_COUNT).contains(n)));
    let Some(count) = count else {
        return fail(StatusCode::BAD_REQUEST, "count is 1 to 100");
    };
    c.leaderboards(count).await.map_or_else(internal, ok)
}

/// A launcher's pings to the servers in the directory.
async fn pings(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let ip = client_ip(peer, &headers);
    if !c.pings.check(&limit_key(ip)) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many reports");
    }
    let body: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // One sample per address and server in a while: however often an address reports, it
    // can't outweigh the players in its city.
    let list: Vec<Value> = body["pings"]
        .as_array()
        .map(|l| {
            l.iter()
                .take(32)
                .filter(|p| p["server"].as_str().is_some_and(|s| c.first_ping_in_a_while(ip, s)))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    match c.record_player_pings(ip, &list, body["batch"].as_str().unwrap_or_default()).await {
        Ok(n) => ok(json!({ "recorded": n })),
        Err(e) => internal(e),
    }
}

/// A name fit to publish as a server's: a domain name on the internet, not an address or a
/// local network's name.
fn public_name(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name.parse::<std::net::IpAddr>().is_err()
        && name.contains('.')
        && name.len() <= 253
        && name
            .split('.')
            .all(|l| !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        && !name.rsplit('.').next().is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_digit()))
        && ![".local", ".lan", ".home", ".internal", ".localhost", ".localdomain", ".home.arpa", ".test", ".invalid"]
            .iter()
            .any(|s| name.ends_with(s))
}

/// The directory: servers that are listed and have sent a heartbeat lately,
/// most players online first.
async fn servers(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap) -> Answer {
    if !c.reads.check(&limit_key(client_ip(peer, &headers))) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    }
    let since = identity::now() - i64::try_from(LISTED_FOR.as_secs()).unwrap_or(120);
    let rows: Vec<(String, Option<String>, Option<i64>, Option<String>)> = match sqlx::query_as("SELECT id, listing, last_seen, host_check FROM servers WHERE last_seen >= ?")
        .bind(since)
        .fetch_all(&c.pool)
        .await
    {
        Ok(rows) => rows,
        Err(e) => return internal(e),
    };
    let now = identity::now();
    let rollout = match c.rollout().await {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    // Maintenance booked: launchers warn the players of a server on the day.
    let maintenance = match c.directory_maintenance(now).await {
        Ok(m) => m,
        Err(e) => return internal(e),
    };
    let network_maintenance = maintenance.network.clone();
    // The matchmaking server's other names (global matchmaking): a launcher follows a server
    // that moved only to one listed here, and the matchmaking server's record is one of its
    // names, not its host. Only for the server this coordinator's operator named the
    // matchmaking server: names are recorded first come, unchecked, so another member's
    // aren't vouched for (a member could otherwise claim a name it controls and send its
    // players there). Only public domain names: no addresses, no local names.
    let mm_names: Vec<String> = match c.matchmaking_server.get() {
        Some(mm) => match sqlx::query_scalar::<_, String>("SELECT name FROM server_names WHERE server_id = ?")
            .bind(mm)
            .fetch_all(&c.pool)
            .await
        {
            Ok(names) => names.into_iter().filter(|n| public_name(n)).collect(),
            Err(e) => return internal(e),
        },
        None => Vec::new(),
    };
    let mut list: Vec<Value> = rows
        .into_iter()
        .filter_map(|(id, listing, last_seen, checked)| {
            let listing = listing?;
            let mut v: Value = serde_json::from_str(&listing).ok()?;
            if !v.is_object() {
                return None;
            }
            // A relay is never a place to play (it's among the helpers).
            if v["role"].as_str() == Some("relay") || !v["listed"].as_bool().unwrap_or(true) {
                return None;
            }
            // Only once the server at its host said it's this one.
            if !c.host_passed(checked.as_deref(), &serde_json::from_str::<Listing>(&listing).ok()?) {
                return None;
            }
            // Members keep up with the network's releases, or leave the directory.
            let (version, auto_update) = (v["version"].as_str().unwrap_or_default(), v["auto_update"].as_bool().unwrap_or(false));
            if updates::delisted(&rollout, version, auto_update, now).is_some() {
                return None;
            }
            let windows = maintenance.of(&id);
            if !windows.is_empty() {
                v["maintenance"] = json!(windows);
            }
            if c.matchmaking_server.get() == Some(&id) {
                let host = identity::host_key(v["host"].as_str().unwrap_or_default());
                let mut also: Vec<&String> = mm_names.iter().filter(|n| **n != host).collect();
                also.sort();
                if !also.is_empty() {
                    v["also"] = json!(also);
                }
            }
            v["id"] = json!(id);
            v["seen_secs_ago"] = json!(now - last_seen.unwrap_or(now));
            Some(v)
        })
        .collect();
    list.sort_by_key(|v| std::cmp::Reverse(v["players_online"].as_u64().unwrap_or(0)));
    // A release going out: launchers tell their players when their server updates.
    let mut answer = json!({ "servers": list });
    let helpers = match c.helpers().await {
        Ok(h) => h,
        Err(e) => return internal(e),
    };
    if !helpers.is_empty() {
        answer["helpers"] = json!(helpers);
    }
    let window_open = match c.update_windows_open(now).await {
        Ok((any, _)) => any,
        Err(e) => return internal(e),
    };
    if let Some(rollout) = updates::public_rollout(&rollout, window_open) {
        answer["rollout"] = rollout;
    }
    if let Some(window) = network_maintenance {
        answer["network_maintenance"] = json!(window);
    }
    // Urgent notices to every player (0.5.2's U).
    match c.live_notices(now).await {
        Ok(n) if !n.is_empty() => answer["notices"] = json!(n),
        Ok(_) => {}
        Err(e) => return internal(e),
    }
    ok(answer)
}

/// The key members `a` and `b` share for their link (either way round): an HMAC of the pair, each
/// with its current credential (the hash of its secret, so a member that joins again, or is
/// removed, no longer matches keys made before), under the coordinator's link secret, in base32.
/// Given only to the two of them, in their heartbeats.
fn link_key(secret: &[u8; 32], a: (&str, &str), b: (&str, &str)) -> String {
    use hmac::Mac as _;
    let (first, second) = if a.0 <= b.0 { (a, b) } else { (b, a) };
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret).expect("any key length");
    for part in [b"fes-link-v2".as_slice(), first.0.as_bytes(), first.1.as_bytes(), second.0.as_bytes(), second.1.as_bytes()] {
        mac.update(&(part.len() as u32).to_be_bytes());
        mac.update(part);
    }
    identity::base32_encode(&mac.finalize().into_bytes())
}

/// A member's NAT helper and relay as the directory lists it, from its listing's `relay` (a
/// public IPv4 address, or with `private` (a LAN or test network) a private one too; its helper
/// port; a sane port range); None when that doesn't read.
fn helper_entry(id: &str, v: &Value, private: bool) -> Option<Value> {
    let relay = &v["relay"];
    let ip: std::net::Ipv4Addr = relay["ip"].as_str()?.parse().ok()?;
    if (ip.is_private() && !private) || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || ip.is_documentation() {
        return None;
    }
    let port = u16::try_from(relay["port"].as_u64()?).ok().filter(|p| *p > 0)?;
    let ports = relay["ports"].as_array()?;
    let (first, last) = (u16::try_from(ports.first()?.as_u64()?).ok()?, u16::try_from(ports.get(1)?.as_u64()?).ok()?);
    if first == 0 || first > last {
        return None;
    }
    let text = |key: &str| v[key].as_str().unwrap_or_default().chars().take(64).collect::<String>();
    Some(json!({
        "id": id,
        "name": text("name"),
        "region": text("region"),
        "host": text("host"),
        "role": if v["role"].as_str() == Some("relay") { "relay" } else { "game" },
        "ip": ip.to_string(),
        "port": port,
        "ports": [first, last],
    }))
}

impl Coordinator {
    /// Sets the member that is the network's matchmaking server.
    pub fn set_matchmaking_server(&self, id: &str) {
        let _ = self.matchmaking_server.set(id.to_string());
    }

    /// `server`'s links to the other `helpers`, each with the key the two share and whether it's
    /// the network's matchmaking server (as the coordinator's operator set it).
    async fn links_for(&self, server: &str, helpers: &[Value]) -> sqlx::Result<Vec<Value>> {
        let secret = self.link_secret().await?;
        let credentials: HashMap<String, String> = sqlx::query_as::<_, (String, String)>("SELECT id, secret_hash FROM servers")
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .collect();
        let Some(own) = credentials.get(server) else { return Ok(Vec::new()) };
        let matchmaking = self.matchmaking_server.get();
        Ok(helpers
            .iter()
            .filter_map(|h| {
                let id = h["id"].as_str().filter(|id| *id != server)?;
                let theirs = credentials.get(id)?;
                let mut link = h.clone();
                link["key"] = json!(link_key(&secret, (server, own), (id, theirs)));
                link["matchmaking"] = json!(matchmaking.is_some_and(|m| m == id));
                Some(link)
            })
            .collect())
    }

    /// The secret members' link keys are made from ([`link_key`]), made on first use and kept.
    async fn link_secret(&self) -> sqlx::Result<[u8; 32]> {
        let fresh: [u8; 32] = rand::random();
        sqlx::query("INSERT OR IGNORE INTO settings (key, value) VALUES ('link_secret', ?)")
            .bind(identity::base32_encode(&fresh))
            .execute(&self.pool)
            .await?;
        let kept: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'link_secret'").fetch_one(&self.pool).await?;
        Ok(identity::base32_decode(&kept).and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok()).unwrap_or(fresh))
    }

    /// The network's NAT helpers and relays (global matchmaking): every member running one that
    /// has sent a heartbeat lately and passed its host check: listed game servers and
    /// relay-only members ([`helper_entry`]), most players first.
    async fn helpers(&self) -> sqlx::Result<Vec<Value>> {
        let now = identity::now();
        let since = now - i64::try_from(LISTED_FOR.as_secs()).unwrap_or(120);
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as("SELECT id, listing, host_check FROM servers WHERE last_seen >= ?")
            .bind(since)
            .fetch_all(&self.pool)
            .await?;
        let rollout = self.rollout().await?;
        let mut helpers: Vec<(u64, Value)> = Vec::new();
        for (id, listing, verified) in rows.into_iter().filter_map(|(id, listing, checked)| {
            let listing = listing?;
            // Only once the server at its host said it's this one.
            let parsed = serde_json::from_str::<Listing>(&listing).ok()?;
            let verified = host_check::verified_addresses(checked.as_deref(), &parsed);
            self.host_passed(checked.as_deref(), &parsed).then_some((id, listing, verified))
        }) {
            let Ok(v) = serde_json::from_str::<Value>(&listing) else { continue };
            // An unlisted game server keeps its relay to itself; a relay-only member is unlisted
            // for play but there to be used.
            let offered = v["role"].as_str() == Some("relay") || v["listed"].as_bool().unwrap_or(true);
            // Members keep up with the network's releases, or leave the directory.
            let (version, auto_update) = (v["version"].as_str().unwrap_or_default(), v["auto_update"].as_bool().unwrap_or(false));
            if !offered || !v["relay"].is_object() || updates::delisted(&rollout, version, auto_update, now).is_some() {
                continue;
            }
            // Draining for a reboot (reboots.rs): no new matches on it.
            if v["reboot"]["draining"].as_bool() == Some(true) {
                continue;
            }
            let private = self.host_checks_private.load(std::sync::atomic::Ordering::Relaxed);
            let Some(helper) = helper_entry(&id, &v, private) else { continue };
            // The relay is at an address the host check found answering as this member: a
            // member can't send launchers' probes and players' traffic to an address that
            // isn't its own (nor one its name resolves to later). Without host checks (tests,
            // or a coordinator that doesn't check), any.
            let at: Option<std::net::IpAddr> = helper["ip"].as_str().and_then(|ip| ip.parse().ok());
            if self.checks_hosts() && !at.is_some_and(|ip| verified.contains(&ip)) {
                continue;
            }
            helpers.push((v["players_online"].as_u64().unwrap_or(0), helper));
        }
        helpers.sort_by_key(|(players, _)| std::cmp::Reverse(*players));
        Ok(helpers.into_iter().map(|(_, h)| h).collect())
    }

    /// Lists a server only once the server at its listed host answers with its id
    /// ([`host_check`]).
    pub fn check_hosts(&self) {
        self.host_checks.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Checks hosts on private addresses too: for a LAN or test network.
    pub fn check_private_hosts(&self) {
        self.host_checks_private.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn checks_hosts(&self) -> bool {
        self.host_checks.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether `listing` may be given out, by the kept result of its host's check.
    fn host_passed(&self, checked: Option<&str>, listing: &Listing) -> bool {
        !self.checks_hosts() || host_check::passed(checked, listing)
    }

    /// Checks `server`'s host when it's due (in the background), and says why its last check
    /// failed, if it did.
    async fn host_check_after_heartbeat(self: &Arc<Self>, server: &str, listing: &Listing) -> sqlx::Result<Option<String>> {
        if !self.checks_hosts() {
            return Ok(None);
        }
        let kept: Option<String> = sqlx::query_scalar("SELECT host_check FROM servers WHERE id = ?")
            .bind(server)
            .fetch_optional(&self.pool)
            .await?
            .flatten();
        let now = identity::now();
        let failed = kept
            .as_deref()
            .and_then(|k| serde_json::from_str::<host_check::Checked>(k).ok())
            .is_some_and(|k| !k.ok && k.target == host_check::target(listing));
        let target = host_check::target(listing);
        // One check at a time per address: a slow one (a name that doesn't resolve) doesn't
        // hold up the check of a new address.
        let start = host_check::due(kept.as_deref(), listing, now) && {
            let mut running = self.host_checks_running.lock().await;
            running.insert(server.to_string(), target.clone()).as_ref() != Some(&target)
        };
        if start {
            let (c, server, listing) = (Arc::clone(self), server.to_string(), listing.clone());
            tokio::spawn(async move {
                let private = c.host_checks_private.load(std::sync::atomic::Ordering::Relaxed);
                let http_port = c.host_check_http_port.load(std::sync::atomic::Ordering::Relaxed);
                let checked = host_check::check(&server, &listing, now, private, http_port).await;
                if checked.ok {
                    tracing::info!("server {server}: {} answers as it", listing.host);
                } else {
                    tracing::warn!("server {server} lists {}, but isn't there: {}; not in the directory", listing.host, checked.why);
                }
                // Kept only if it's still the latest check of the server: one of an address it
                // moved from since says nothing about where it is now. Decided and written under
                // the one lock: decided first and written after, a slow check of the old address
                // overwrote the new one's result, written in between.
                {
                    let mut running = c.host_checks_running.lock().await;
                    if running.get(&server) == Some(&checked.target) {
                        running.remove(&server);
                        if let Ok(text) = serde_json::to_string(&checked) {
                            if let Err(e) = sqlx::query("UPDATE servers SET host_check = ? WHERE id = ?")
                                .bind(text)
                                .bind(&server)
                                .execute(&c.pool)
                                .await
                            {
                                tracing::warn!("server {server}: keeping its host check: {e}");
                            }
                        }
                    }
                }
                c.publish(admin::live::Event::Network);
            });
        }
        // Only that it failed: what answered where is for the coordinator's admins.
        Ok(failed.then(|| {
            format!(
                "not in the directory: the server at {} (its /api/info, on the API ports listed) didn't answer as this one; its admins see why",
                listing.host
            )
        }))
    }
}

/// The project's roadmap, as launchers show it (see [`roadmap`]).
impl Coordinator {
    /// Keeps the roadmap and players' suggestions here (see [`Coordinator::roadmap`]).
    pub fn enable_roadmap(&self) {
        self.roadmap.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether `address` may send `bytes` more of support files today
    /// ([`support::ADDRESS_FILES_A_DAY`]); if so, they're counted.
    fn support_bytes_allowed(&self, address: &str, bytes: i64, now: i64) -> bool {
        if bytes == 0 {
            return true;
        }
        let day = now / 86_400;
        let mut sent = self.support_address_bytes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if sent.len() > 50_000 {
            sent.retain(|_, (d, _)| *d == day);
        }
        let today = sent.entry(address.to_string()).or_insert((day, 0));
        if today.0 != day {
            *today = (day, 0);
        }
        if today.1 + bytes > support::ADDRESS_FILES_A_DAY {
            return false;
        }
        today.1 += bytes;
        true
    }

    /// Whether this coordinator keeps the roadmap.
    pub fn has_roadmap(&self) -> bool {
        self.roadmap.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The name a player's signed request was made for: the request's Host, if it's one of
    /// this coordinator's [`names`](Self::names) (or there are none set); else none, and the
    /// signature is for another coordinator.
    fn signed_for(&self, headers: &HeaderMap) -> Option<String> {
        let host = headers.get(axum::http::header::HOST).and_then(|h| h.to_str().ok()).unwrap_or_default();
        match self.names.get() {
            Some(names) if !names.is_empty() => names.contains(&identity::host_key(host)).then(|| host.to_string()),
            _ => Some(host.to_string()),
        }
    }
}

/// What a coordinator without the roadmap answers its routes.
fn no_roadmap() -> Answer {
    fail(StatusCode::NOT_FOUND, "no roadmap here")
}

async fn roadmap_public(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap) -> Answer {
    if !c.has_roadmap() {
        return no_roadmap();
    }
    if !c.reads.check(&limit_key(client_ip(peer, &headers))) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    }
    c.public_roadmap().await.map_or_else(internal, ok)
}

/// A player's suggestion for the roadmap, from their launcher, signed with their identity.
async fn suggest(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    if !c.has_roadmap() {
        return no_roadmap();
    }
    if body.len() > 8 * 1024 {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "too long");
    }
    let mut s: roadmap::Suggestion = match parse(&body) {
        Ok(s) => s,
        Err(a) => return a,
    };
    let now = identity::now();
    if let Err(why) = s.check(now) {
        return fail(StatusCode::BAD_REQUEST, why);
    }
    // The name isn't signed: a linked player's is the one they linked by, anyone else is "a
    // player", so nobody can suggest as somebody else.
    s.name = match c.linked_name(&s.identity).await {
        Ok(Some(name)) => name,
        Ok(None) => "a player".into(),
        Err(e) => return internal(e),
    };
    if !c.suggestion_posts.check(&limit_key(client_ip(peer, &headers))) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "Too many suggestions from this address today; try again tomorrow.");
    }
    match c.add_suggestion(&s, now).await {
        Ok(Ok(id)) => {
            c.publish(admin::live::Event::Roadmap);
            ok(json!({ "id": id }))
        }
        Ok(Err(why)) => fail(StatusCode::TOO_MANY_REQUESTS, &why),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct Signed {
    identity: String,
    time: i64,
    signature: String,
}

/// A player's own suggestions, with the admins' replies (signed: only they read them).
async fn my_suggestions(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, Query(q): Query<Signed>) -> Answer {
    if !c.has_roadmap() {
        return no_roadmap();
    }
    if !c.reads.check(&limit_key(client_ip(peer, &headers))) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    }
    // Signed for this coordinator, by the name it was reached at; or, from launchers before
    // 0.5.0, for none in particular (taken for one release: drop it after 0.5.0).
    let signed = |message: &str| identity::verify(&q.identity, message, &q.signature);
    let for_here = c.signed_for(&headers).is_some_and(|host| signed(&identity::suggestions_message_for(&host, q.time)));
    if !identity::is_global_id(&q.identity) || !identity::fresh(q.time, identity::now()) || !(for_here || signed(&identity::suggestions_message(q.time))) {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    }
    c.suggestions_of(&q.identity).await.map_or_else(internal, ok)
}

/// A player's message to the admins (see [`support`]), from their launcher, signed with
/// their identity for this coordinator.
async fn support_send(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    if !c.has_roadmap() {
        return no_roadmap();
    }
    let address = limit_key(client_ip(peer, &headers));
    if !c.support_address_posts.check(&address) {
        if c.support_refusals_said.check(&format!("address/{address}")) {
            tracing::warn!("support: refused messages from {address}: too many this hour (said once an hour)");
        }
        return fail(StatusCode::TOO_MANY_REQUESTS, "Too many messages from this address; try again in an hour.");
    }
    let sent: support::Sent = match parse(&body) {
        Ok(s) => s,
        Err(a) => return a,
    };
    let Some(host) = c.signed_for(&headers) else {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    };
    let now = identity::now();
    // Unpacking the files to check them: off the async workers.
    let checked = tokio::task::spawn_blocking(move || sent.check(&host, now).map(|files| (sent, files))).await;
    let (mut sent, files) = match checked {
        Ok(Ok(v)) => v,
        Ok(Err(why)) => return fail(StatusCode::BAD_REQUEST, why),
        Err(e) => return internal(e),
    };
    // The name isn't signed: the one they linked by, not what the launcher says.
    match c.linked_name(&sent.identity).await {
        Ok(Some(name)) => sent.name = name,
        Ok(None) => {
            return fail(
                StatusCode::FORBIDDEN,
                "Support is for players of the community network: connect to one of its servers first.",
            )
        }
        Err(e) => return internal(e),
    }
    if !c.support_posts.check(&sent.identity) {
        if c.support_refusals_said.check(&format!("player/{}", sent.identity)) {
            tracing::warn!("support: refused messages from {}: too many this hour (said once an hour)", identity::short(&sent.identity));
        }
        return fail(
            StatusCode::TOO_MANY_REQUESTS,
            "That's a lot of messages in an hour; the admins will answer what you sent. Try again later.",
        );
    }
    // Past its address's files for the day, a message keeps its text only.
    let size: i64 = files.iter().map(|f| f.gzip.len() as i64).sum();
    let address_allows = c.support_bytes_allowed(&address, size, now);
    if !address_allows && c.support_refusals_said.check(&format!("bytes/{address}")) {
        tracing::warn!("support: {address} sent its files for the day; messages from it keep their text only (said once an hour)");
    }
    let files = if address_allows { files } else { vec![] };
    let dropped = !address_allows && size > 0;
    match c.add_support_message(&sent, &files, now).await {
        Ok((id, files_kept)) => {
            let files_kept = files_kept && !dropped;
            c.publish(admin::live::Event::Support);
            let first = sent.text.lines().next().unwrap_or_default();
            c.notify_support(&sent.name, first).await;
            ok(json!({ "id": id, "files_kept": files_kept }))
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct SupportRead {
    identity: String,
    time: i64,
    signature: String,
    /// "1": the player's Support page shows it, so the answers are read.
    #[serde(default)]
    read: String,
}

/// A player's conversation with the admins (signed for this coordinator: only they read it).
async fn my_support(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, Query(q): Query<SupportRead>) -> Answer {
    if !c.has_roadmap() {
        return no_roadmap();
    }
    if !c.reads.check(&limit_key(client_ip(peer, &headers))) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    }
    let Some(host) = c.signed_for(&headers) else {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    };
    let host = host.as_str();
    if !identity::is_global_id(&q.identity)
        || !identity::fresh(q.time, identity::now())
        || !identity::verify(&q.identity, &identity::support_read_message(host, q.time), &q.signature)
    {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    }
    c.support_of(&q.identity, q.read == "1").await.map_or_else(internal, ok)
}

/// A player's betas (0.5.7, beta.rs): the programmes open to requests or that they're in, with
/// their request and membership. Signed, as their reports are.
async fn my_beta(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, Query(q): Query<Signed>) -> Answer {
    if !c.reads.check(&limit_key(client_ip(peer, &headers))) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    }
    let Some(host) = c.signed_for(&headers) else {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    };
    let now = identity::now();
    if !identity::is_global_id(&q.identity) || !identity::fresh(q.time, now) || !identity::verify(&q.identity, &identity::beta_read_message(host.as_str(), q.time), &q.signature) {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    }
    c.beta_for(&q.identity, now).await.map_or_else(internal, ok)
}

/// A player's request to join a beta, or one of their own actions on it (beta.rs).
#[derive(Deserialize)]
struct BetaPost {
    identity: String,
    time: i64,
    /// `request`: the form's answers, as JSON text (signed as sent).
    #[serde(default)]
    answers: String,
    /// `away`: until when (Unix seconds; 0 clears it); `files` and `feedback`: the build.
    #[serde(default)]
    value: i64,
    /// `feedback`: the member's text (BP7).
    #[serde(default)]
    text: String,
    signature: String,
}

async fn beta_post(State(c): State<Shared>, headers: HeaderMap, Path((programme, action)): Path<(String, String)>, body: axum::body::Bytes) -> Answer {
    if body.len() > beta::MAX_BODY {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "too large");
    }
    let sent: BetaPost = match parse(&body) {
        Ok(s) => s,
        Err(a) => return a,
    };
    let Some(host) = c.signed_for(&headers) else {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    };
    let now = identity::now();
    let message = if action == "request" {
        identity::beta_request_message(host.as_str(), sent.time, &programme, &sent.answers)
    } else if action == "feedback" {
        identity::beta_feedback_message(host.as_str(), sent.time, &programme, sent.value, &sent.text)
    } else if matches!(action.as_str(), "check" | "issue" | "item" | "rsvp") {
        identity::beta_payload_message(host.as_str(), sent.time, &programme, &action, sent.value, &sent.text)
    } else {
        let value = if matches!(action.as_str(), "away" | "files" | "badge") {
            sent.value.to_string()
        } else {
            String::new()
        };
        identity::beta_action_message(host.as_str(), sent.time, &programme, &action, &value)
    };
    if !beta::valid_id(&programme) || !identity::is_global_id(&sent.identity) || !identity::fresh(sent.time, now) || !identity::verify(&sent.identity, &message, &sent.signature) {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    }
    if !c.beta_posts.check(&sent.identity) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "That's a lot in an hour; try again later.");
    }
    // A player of the network: an identity linked to an account on a member server, by the
    // name they linked by.
    let name = match c.linked_name(&sent.identity).await {
        Ok(Some(name)) => name,
        Ok(None) => return fail(StatusCode::FORBIDDEN, "Betas are for players of the network: connect to one of its servers first."),
        Err(e) => return internal(e),
    };
    if action == "request" {
        let answers: beta::Answers = match serde_json::from_str(&sent.answers) {
            Ok(a) => a,
            Err(_) => return fail(StatusCode::BAD_REQUEST, "The form's answers can't be read."),
        };
        if let Err(why) = answers.check() {
            return fail(StatusCode::BAD_REQUEST, why);
        }
        return match c.beta_request(&programme, &sent.identity, &name, &sent.answers, now).await {
            Ok(Ok(id)) => {
                c.publish(admin::live::Event::Beta);
                ok(json!({ "id": id }))
            }
            Ok(Err(why)) => fail(StatusCode::CONFLICT, why),
            Err(e) => internal(e),
        };
    }
    // A member's feedback (BP7): to the Beta page's inbox, with the build they're on.
    if action == "feedback" {
        return match c.beta_feedback(&programme, &sent.identity, &name, sent.value, &sent.text, now).await {
            Ok(Ok(id)) => {
                c.publish(admin::live::Event::Beta);
                ok(json!({ "id": id }))
            }
            Ok(Err(why)) => fail(StatusCode::BAD_REQUEST, why),
            Err(e) => internal(e),
        };
    }
    // BP16: a member's answer to a checklist item; a lead tester's known issue or item.
    if matches!(action.as_str(), "check" | "issue" | "item" | "rsvp") {
        let done = match action.as_str() {
            "check" => c.beta_check(&programme, &sent.identity, sent.value, &sent.text, now).await,
            "rsvp" => c.beta_rsvp(&programme, &sent.identity, sent.value, &sent.text, now).await,
            "issue" => c.beta_lead_issue(&programme, &sent.identity, &name, &sent.text, now).await,
            _ => c.beta_lead_item(&programme, &sent.identity, &name, &sent.text, now).await,
        };
        return match done {
            Ok(Ok(v)) => {
                c.publish(admin::live::Event::Beta);
                ok(v)
            }
            Ok(Err(why)) => fail(StatusCode::BAD_REQUEST, why),
            Err(e) => internal(e),
        };
    }
    // A member's builds (BP4): the current one's manifest, and download links for a build.
    if action == "build" || action == "files" {
        let answer = if action == "build" {
            c.beta_build_for(&programme, &sent.identity).await
        } else {
            c.beta_files_for(&programme, &sent.identity, sent.value, now).await
        };
        return match answer {
            Ok(Ok(v)) => ok(v),
            Ok(Err(why)) => fail(StatusCode::NOT_FOUND, why),
            Err(e) => internal(e),
        };
    }
    match c.beta_action(&programme, &sent.identity, &action, sent.value, now).await {
        Ok(Ok(())) => {
            c.publish(admin::live::Event::Beta);
            ok(json!({ "done": action }))
        }
        Ok(Err(why)) => fail(StatusCode::CONFLICT, why),
        Err(e) => internal(e),
    }
}

/// A player's own reports, with the admins' replies (signed: only they read them). On any
/// network, unlike suggestions: every coordinator takes reports.
async fn my_reports(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, Query(q): Query<Signed>) -> Answer {
    if !c.reads.check(&limit_key(client_ip(peer, &headers))) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    }
    // Signed for this coordinator, by the name it was reached at.
    let Some(host) = c.signed_for(&headers) else {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    };
    let host = host.as_str();
    if !identity::is_global_id(&q.identity) || !identity::fresh(q.time, identity::now()) || !identity::verify(&q.identity, &identity::reports_message(host, q.time), &q.signature) {
        return fail(StatusCode::FORBIDDEN, "the signature doesn't match");
    }
    c.reports_of(&q.identity).await.map_or_else(internal, ok)
}

async fn changes(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let body: Value = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let list = body["changes"].as_array().cloned().unwrap_or_default();
    if list.len() > MAX_CHANGES {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "too many changes at once");
    }
    if !(0..list.len()).all(|_| c.changes.check(&server)) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many changes; slow down");
    }
    // Refused whole, so the server keeps them and tries again (a refused change is dropped).
    match c.links_allowed(&server, &list).await {
        Ok(Ok(())) => {}
        Ok(Err(why)) => {
            tracing::warn!("server {server}: {why}");
            return fail(StatusCode::TOO_MANY_REQUESTS, why);
        }
        Err(e) => return internal(e),
    }
    let mut results = Vec::with_capacity(list.len());
    for change in &list {
        results.push(match c.apply(&server, change).await {
            Ok(result) => result,
            Err(e) => {
                tracing::warn!("server {server}: refused {change}: {e}");
                json!({ "error": e })
            }
        });
    }
    ok(json!({ "results": results }))
}

/// A linked player's friends and blocks, from their side.
async fn relations(State(c): State<Shared>, headers: HeaderMap, Path(global_id): Path<String>) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    match c.linked(&server, &global_id).await {
        Ok(true) => {}
        Ok(false) => return fail(StatusCode::FORBIDDEN, "that player isn't linked on this server"),
        Err(e) => return internal(e),
    }
    let friendships: Vec<(String, String, i64)> = match sqlx::query_as("SELECT a, b, friends FROM friendships WHERE a = ? OR b = ?")
        .bind(&global_id)
        .bind(&global_id)
        .fetch_all(&c.pool)
        .await
    {
        Ok(rows) => rows,
        Err(e) => return internal(e),
    };
    let blocks: Vec<(String, String, i64)> = match sqlx::query_as("SELECT from_id, to_id, blocked FROM blocks WHERE from_id = ? OR to_id = ?")
        .bind(&global_id)
        .bind(&global_id)
        .fetch_all(&c.pool)
        .await
    {
        Ok(rows) => rows,
        Err(e) => return internal(e),
    };
    let mut others: BTreeMap<String, Value> = BTreeMap::new();
    for (a, b, friends) in friendships {
        let other = if a == global_id { b } else { a };
        relation(&mut others, &other)["friends"] = json!(friends != 0);
    }
    for (from, to, blocked) in blocks {
        let (other, key) = if from == global_id { (to, "blocked") } else { (from, "blocked_by") };
        relation(&mut others, &other)[key] = json!(blocked != 0);
    }
    // Friends playing on another server of the group, and where: only friends, never
    // across a block.
    for (other, r) in &mut others {
        if r["friends"] != json!(true) || r["blocked"] == json!(true) || r["blocked_by"] == json!(true) {
            continue;
        }
        match c.elsewhere(&global_id, other, &server).await {
            Ok(Some(w)) => r["elsewhere"] = w,
            Ok(None) => {}
            Err(e) => return internal(e),
        }
    }
    ok(json!({ "relations": others.into_values().collect::<Vec<_>>() }))
}

#[derive(Deserialize)]
struct ClaimRequest {
    name: String,
    global_id: String,
    /// The host the player signed (one of the calling server's names).
    #[serde(default)]
    host: String,
    time: i64,
    /// The player's link signature for this name on the calling server.
    signature: String,
}

/// Reserves a name for a player about to make (or rename) an account on the
/// calling server. 409 when it's another player's.
async fn claim_name(State(c): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Answer {
    let server = match c.server(&headers).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let req: ClaimRequest = match parse(&body) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !valid_name(&req.name) {
        return fail(StatusCode::BAD_REQUEST, "not a name");
    }
    // A name being taken now, so the rules apply (names players already have aren't refused
    // here: the admins see those on the moderation page).
    if let Err(why) = c.chat_rules().await.check_name(&req.name) {
        return fail(StatusCode::UNPROCESSABLE_ENTITY, why.says());
    }
    match c.owns_host(&server, &req.host).await {
        Ok(true) => {}
        Ok(false) => return fail(StatusCode::FORBIDDEN, "that host isn't one of this server's names"),
        Err(e) => return internal(e),
    }
    // Claimed while the player waits, so the signature is minutes old at most.
    if !identity::fresh(req.time, identity::now()) {
        return fail(StatusCode::FORBIDDEN, "the player's signature is too old, or from the future");
    }
    if !identity::is_global_id(&req.global_id) || !identity::verify(&req.global_id, &identity::link_message(&req.host, &req.name, req.time), &req.signature) {
        return fail(StatusCode::FORBIDDEN, "the player's signature doesn't match");
    }
    // A server can't reserve names by the thousand for identities that never link.
    let unlinked: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM names n WHERE n.server_id = ? AND n.claimed_at > ?
           AND NOT EXISTS (SELECT 1 FROM links l WHERE l.global_id = n.global_id AND lower(l.username) = n.name_key)",
    )
    .bind(&server)
    .bind(identity::now() - 3600)
    .fetch_one(&c.pool)
    .await
    {
        Ok(n) => n,
        Err(e) => return internal(e),
    };
    if unlinked >= MAX_UNLINKED_CLAIMS_PER_HOUR {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many names claimed and not used; try later");
    }
    match c.claim_for(&req.global_id, &req.name, identity::now(), Some(&server)).await {
        Ok(true) => ok(json!({})),
        Ok(false) => fail(StatusCode::CONFLICT, "that name belongs to another player on the servers sharing friends"),
        Err(e) => internal(e),
    }
}

/// Whether a name is reserved, and by whom (for an account made without an identity).
async fn name_owner(State(c): State<Shared>, headers: HeaderMap, Path(name): Path<String>) -> Answer {
    if let Err(e) = c.server(&headers).await {
        return e;
    }
    match c.owner(&identity::name_key(&name)).await {
        // Whether it's taken; whose, no member needs to know.
        Ok(owner) => ok(json!({ "claimed": owner.is_some() })),
        Err(e) => internal(e),
    }
}

/// The entry for `other` in a relations answer, made on first use.
fn relation<'a>(others: &'a mut BTreeMap<String, Value>, other: &str) -> &'a mut Value {
    others
        .entry(other.to_string())
        .or_insert_with(|| json!({ "other": other, "friends": false, "blocked": false, "blocked_by": false }))
}

#[cfg(test)]
mod tests;
