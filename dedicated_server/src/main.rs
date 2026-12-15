#![deny(clippy::pedantic)]
#![feature(iter_intersperse)]

#[macro_use]
extern crate quazal_macros;
#[macro_use]
extern crate slog;

use std::collections::HashMap;
use std::fs;
use std::io;
use std::io::Write;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use quazal::prudp::packet::QPacket;
use quazal::ClientInfo;
use quazal::Context;
use sc_bl_protocols as protocols;
use slog::Drain;
use slog::Logger;
use sloggers::Build;
use storage::Storage;

const DEFAULT_MP_DATA: &str = include_str!("../../data/mp_balancing.ini");
const DEFAULT_NEWS: &str = include_str!("../../data/news.json");
/// Upstream's news, which servers wrote as their default before 5th Echelon Enhanced had
/// its own: replaced by the new default when found unchanged.
const UPSTREAM_NEWS: &str = include_str!("news_upstream.json");
/// 5th Echelon Enhanced's first news (0.3.150): replaced like upstream's, unless edited.
const FIRST_NEWS: &str = include_str!("news_0.3.150.json");
const DEFAULT_CHALLENGES: &str = include_str!("../../data/challenges.json");

const SERVER_PID: u32 = 0x1000;

macro_rules! rmc_err {
    ($e:expr, $log:expr, $msg:literal) => (
        $e.map_err(|e| {
            slog::error!($log, $msg; "error" => ?e);
            quazal::rmc::Error::InternalError
        })
    )
}

/// Checks if a client is logged in and returns their user ID.
///
/// Returns an `AccessDenied` error if the client is not logged in.
/// The server's own accounts: `Server` (1) and `Tracking` (105), the game's
/// telemetry login, whose password is the game's and so public. They may
/// connect and send telemetry, nothing else.
const SERVICE_ACCOUNTS: [u32; 2] = [1, 105];

/// The signed-in player: refuses anonymous connections and the service
/// accounts.
fn login_required<T>(ci: &ClientInfo<T>) -> quazal::rmc::Result<u32> {
    match ci.user_id {
        Some(id) if !SERVICE_ACCOUNTS.contains(&id) => Ok(id),
        _ => Err(quazal::rmc::Error::AccessDenied),
    }
}

/// Any signed-in connection, service accounts included: for the connection
/// itself and telemetry.
fn login_or_service_required<T>(ci: &ClientInfo<T>) -> quazal::rmc::Result<u32> {
    ci.user_id.ok_or(quazal::rmc::Error::AccessDenied)
}

mod address_change;
mod api;
mod beta;
mod beta_bots;
mod challenge;
mod chat;
mod clan;
mod clients;
mod community_api;
mod config;
mod escorts;
mod fair_play_beats;
mod far_rooms;
mod federation;
mod fire_rates;
mod friends_policy;
mod full_logs;
mod game_session;
mod game_session_ex;
mod hardware;
mod join_fallback;
mod join_now;
mod join_targets;
mod keys;
mod ladder;
mod link;
mod link_rtt;
mod lobbies;
mod locale;
mod maintenance;
mod match_hours;
mod match_queue;
mod match_started;
mod metrics;
mod name_witness;
mod nat_helper;
mod nat_traversal;
mod overlord_challenge;
mod overlord_core;
mod overlord_news;
mod oversized;
mod peer_names;
mod pending_joins;
mod ping_estimate;
mod player_reports;
mod player_stats;
mod players;
mod playing;
mod privileges;
mod probe_wants;
mod profile_xp;
mod rate_limit;
mod reboot;
mod recent_log;
mod recordings;
mod refusals;
mod rejoin;
mod relay_moves;
mod relay_pass;
mod relays;
mod reports;
mod round_settings;
mod search_options;
mod search_status;
mod search_steer;
mod secure;
mod self_update;
mod session_events;
mod simple_http;
mod speed_witness;
mod storage;
mod support;
mod ticket;
mod tracking;
mod tracking_ext;
mod tunnel;
mod ubi_acc_mgmt;
mod unjoinable;
mod unreachable;
mod uplay_win;
mod uploads;
mod user_storage;
mod weapon_check;

use crate::config::Config;
use crate::config::DebugConfig;

/// A player's game connection closed: their play session ends.
fn end_play(logger: &slog::Logger, storage: &Storage, user_id: u32) {
    if let Ok(Some(name)) = storage.find_username_by_user_id(user_id) {
        nat_helper::game_signed_out(&name);
        relay_moves::signed_out(&name);
    }
    join_fallback::joins().signed_out(user_id);
    // Their rooms end with them; none stays hidden (unjoinable.rs).
    unjoinable::rooms().host_changed(user_id);
    fair_play_beats::beats().signed_out(user_id);
    if let Err(e) = storage.end_play(user_id) {
        error!(logger, "ending the play session of {user_id} failed: {e}");
    }
    players::changed(user_id);
}

/// Starts a Quazal server (either secure or authentication).
///
/// This function sets up the necessary protocols and handlers for the server
/// and then enters the server loop.
fn start_server(logger: &slog::Logger, ctx: &Context, storage: &Arc<Storage>, debug_config: &Arc<DebugConfig>, is_secure: bool) -> io::Result<()> {
    use quazal::prudp::packet::StreamHandlerRegistry;
    use quazal::prudp::packet::StreamType;
    use quazal::prudp::packet::VPort;
    use quazal::prudp::Server;
    use quazal::rmc::RVSecHandler;

    let mut handler = RVSecHandler::<()>::new(logger.clone());

    if is_secure {
        handler.register_protocol(challenge::new_protocol());
        handler.register_protocol(clan::new_protocol());
        handler.register_protocol(game_session_ex::new_protocol(Arc::clone(storage)));
        handler.register_protocol(game_session::new_protocol(Arc::clone(storage), Arc::clone(debug_config)));
        handler.register_protocol(ladder::new_protocol());
        handler.register_protocol(locale::new_protocol());
        handler.register_protocol(nat_traversal::new_protocol(Arc::clone(storage)));
        handler.register_protocol(overlord_challenge::new_protocol());
        handler.register_protocol(overlord_core::new_protocol());
        handler.register_protocol(overlord_news::new_protocol());
        handler.register_protocol(player_stats::new_protocol(Arc::clone(storage)));
        handler.register_protocol(privileges::new_protocol());
        handler.register_protocol(secure::new_protocol());
        handler.register_protocol(tracking_ext::new_protocol());
        handler.register_protocol(tracking::new_protocol());
        handler.register_protocol(ubi_acc_mgmt::new_protocol(Arc::clone(storage)));
        handler.register_protocol(uplay_win::new_protocol());
        handler.register_protocol(user_storage::new_protocol(Arc::clone(storage)));
    } else {
        handler.register_protocol(ticket::new_protocol(Arc::clone(storage)));
    }

    let mut registry = StreamHandlerRegistry::new(logger.clone());
    registry.register(
        VPort {
            stream_type: StreamType::RVSec,
            port: ctx.vport,
        },
        Box::new(handler),
    );

    let mut server = Server::new(logger.clone(), ctx, registry);
    // Per-user state (station URLs, lobbies, ticket session keys) belongs to
    // the secure connection. The auth connection ends or times out right after
    // login, and cleaning up then wiped what the player had just registered on
    // the secure server.
    if is_secure {
        let sweep_storage = Arc::clone(storage);
        server.sweep_handler = Some(Box::new(move |logger, ctx, socket, registry| {
            game_session::resolve_silent_hosts(logger, &sweep_storage, registry);
            game_session::deliver_migration_notes(logger, ctx, socket, registry);
        }));
        server.expired_client_handler = Some(|ci: ClientInfo| {
            if let Some(user_id) = ci.user_id {
                metrics::game_logout(user_id);
                end_play(logger, storage, user_id);
                // Quiet since it said it was closing: it quit, it didn't drop.
                let closed = session_events::closed_lately(&session_events::Who::Id(user_id));
                let how = if closed { "closed" } else { "timed_out" };
                // A member of a public match whose game went quiet keeps their seat a minute
                // (0.5.8's R12), as they'd come back.
                if !closed {
                    game_session::note_lost_seat(logger, storage, user_id);
                }
                session_events::note(session_events::Who::Id(user_id), "signout", serde_json::json!({ "how": how }));
                game_session::host_signed_out(logger, storage, user_id);
                game_session::forget_rooms(user_id);
                info!(logger, "Cleaning old session of user {user_id}");
                if let Err(e) = storage.delete_user_session(user_id) {
                    error!(logger, "session clean error: {e}");
                }
            }
        });
        server.disconnect_handler = Some(|ci: ClientInfo| {
            if let Some(user_id) = ci.user_id {
                metrics::game_logout(user_id);
                end_play(logger, storage, user_id);
                session_events::note(session_events::Who::Id(user_id), "signout", serde_json::json!({ "how": "closed" }));
                game_session::host_signed_out(logger, storage, user_id);
                game_session::forget_rooms(user_id);
                info!(logger, "Cleaning closed session of user {user_id}");
                if let Err(e) = storage.delete_user_session(user_id) {
                    error!(logger, "session clean error: {e}");
                }
            }
        });
    }
    let (seats_storage, seats_logger) = (Arc::clone(storage), logger.clone());
    quazal::prudp::set_signed_in_elsewhere(move |user_id, same_address| {
        // A newer sign-in from another address is "signed in elsewhere"; one from the same
        // address (a restarted game) is the same player coming back. Either way the old game's
        // seat in a public match is theirs for a minute (rejoin.rs, 0.5.8's R12): it's kept
        // before the old connection's rooms are cleaned up.
        if !same_address {
            refusals::note(user_id, refusals::Reason::SignedInElsewhere, "");
        }
        game_session::note_lost_seat(&seats_logger, &seats_storage, user_id);
    });
    // The service accounts are shared (Tracking's password is the game's own): signing in to
    // one must not close everyone else's connections to it.
    server.newest_sign_in_wins = |user_id| !SERVICE_ACCOUNTS.contains(&user_id);
    // Nor does signing in to one take a connection out of the limits on those that haven't
    // signed in (32 an address, 4096 in all): anyone can, as many times as they like. Each
    // game holds one Tracking connection, well within them.
    server.shared_account = |user_id| SERVICE_ACCOUNTS.contains(&user_id);
    // Every game connects to the secure service with its ticket; nothing else is handled.
    server.sign_in_required = is_secure;
    if is_secure {
        // An admin's kick or ban (players.rs).
        server.sign_outs = Some(players::sign_outs());
        server.user_handler = Some(handle_user_packet);
        // A game still sending whose acknowledgements of our packets never come: the server's
        // replies aren't reaching the player's PC, so it never gets fully online.
        server.unacked_handler = Some(Box::new(|ci: &ClientInfo, packets| {
            if let Some(user_id) = ci.user_id.filter(|u| !SERVICE_ACCOUNTS.contains(u)) {
                session_events::login_stalled(user_id, packets);
            }
        }));
        // A game that dropped and signed in again from the same address: when its old
        // connection goes, so do the rooms it made (nobody hosts them now). The player, still
        // connected, keeps the rest.
        let (rooms_storage, rooms_logger) = (Arc::clone(storage), logger.clone());
        server.stale_connection_handler = Some(Box::new(move |ci: ClientInfo| {
            let (Some(user_id), Some(conn)) = (ci.user_id, ci.connection_id) else { return };
            // A host whose rooms let nobody in is on a new connection: they're listed again
            // (unjoinable.rs).
            unjoinable::host_changed(user_id, "new_connection");
            let rooms = game_session::rooms_of(user_id, conn);
            if !rooms.is_empty() {
                // A takeover a member parked for this host goes through before its rooms end.
                game_session::host_left_rooms(&rooms_logger, &rooms_storage, user_id, &rooms);
                match rooms_storage.end_game_sessions(user_id, &rooms) {
                    Ok(0) => {}
                    Ok(n) => info!(rooms_logger, "User {user_id}'s earlier connection is gone; ending the {n} room(s) it made"),
                    Err(e) => error!(rooms_logger, "ending the rooms of {user_id}'s earlier connection failed: {e}"),
                }
            }
            // And the rooms an earlier game of theirs joined: it's no longer in them. Dropped,
            // unless it said it was closing (it quit, and the player started it again).
            let closed = session_events::closed_lately(&session_events::Who::Id(user_id));
            let how = if closed { "closed" } else { "dropped" };
            for room in game_session::joined_by_earlier_games(user_id).into_iter().filter(|r| !rooms.contains(r)) {
                match rooms_storage.leave_game_session(user_id, room) {
                    Ok(None) => {}
                    Ok(Some(ended)) => {
                        info!(
                            rooms_logger,
                            "User {user_id}'s earlier game leaves session {room}{}",
                            if ended { "; nobody left, it ends" } else { "" }
                        );
                        session_events::note(session_events::Who::Id(user_id), "leave", serde_json::json!({ "room": room, "how": how, "ended": ended }));
                        if ended {
                            session_events::room_ended(room);
                        }
                    }
                    Err(e) => error!(rooms_logger, "taking {user_id}'s earlier game out of session {room} failed: {e}"),
                }
            }
        }));
        // Online means a signed-in connection here, not just a ticket from the auth server.
        let (storage, logger) = (Arc::clone(storage), logger.clone());
        server.login_handler = Some(Box::new(move |user_id, from: std::net::SocketAddr| {
            // Each game also signs in as the shared tracking account: a player, not two.
            if SERVICE_ACCOUNTS.contains(&user_id) {
                return;
            }
            // A ticket from before a ban still connects: signed out again at once.
            if storage.banned(user_id).unwrap_or(false) {
                info!(logger, "{user_id} is banned; signing them out");
                players::sign_out(user_id);
                return;
            }
            // A new game: the rooms an earlier one joined are left once its connection goes.
            game_session::signed_in(user_id);
            session_events::forget_joins(user_id);
            // First: friends and searches see them online as soon as they're signed in.
            if let Err(e) = storage.set_online(user_id) {
                error!(logger, "marking user {user_id} online failed: {e}");
            }
            let new_session = storage.start_play(user_id).unwrap_or_else(|e| {
                error!(logger, "starting the play session of {user_id} failed: {e}");
                false
            });
            // The player's own address: a tunnel's (127.0.0.1) and a relay's sign-in for its player
            // (SR) are counted under the address they carry, as the connection limits count them.
            metrics::game_login(user_id, tunnel::source_ip(from), new_session);
            // It should register with the NAT helper next: noticed when it doesn't.
            if let Ok(Some(name)) = storage.find_username_by_user_id(user_id) {
                nat_helper::game_signed_in(&name, user_id);
                relay_moves::signed_in(&storage, &logger, user_id, &name);
            }
            players::changed(user_id);
            federation::stats_soon(user_id);
        }));
    }
    server.bind(ctx.listen)?;
    server.serve();
    Ok(())
}

/// Handles user-specific RMC packets.
///
/// This function is a placeholder for handling user-specific RMC packets.
fn handle_user_packet(logger: &Logger, packet: QPacket, client: SocketAddr, socket: &UdpSocket) {
    if packet.source.port != 1 || packet.destination.port != 1 {
        warn!(logger, "ignoring user packet for ports {} -> {}", packet.source.port, packet.destination.port);
        return;
    }

    // The game takes its address for other players from this echo. What this socket saw is a
    // port its router opened for this server alone, which behind a NAT that gives every
    // destination its own (a VPN, a mobile network) nobody else reaches. The NAT helper knows
    // the address that works - the player's checked public one, or the relay's - for the game
    // whose socket this is (never a housemate's behind the same router).
    //
    // The game asks the moment its socket opens, a little before its hook has reached the
    // helper, and asks again every quarter second until answered: so it isn't answered until
    // the helper's address for it is final (see `advertised_for_echo`), for up to ECHO_WAIT,
    // and then with what was seen.
    let reply = match nat_helper::advertised_for_echo(client) {
        Some(advertise) => SocketAddr::V4(advertise),
        None if nat_helper::relay_ip().is_some() && (echo_waiting(client) || nat_helper::reach_pending_at(client)) => return,
        None => client,
    };
    let mut response = packet.payload;
    write!(&mut response, "udp:/address={};port={}\0", reply.ip(), reply.port()).expect("writing to a Vec can't fail");
    if let Err(e) = socket.send_to(&response, client) {
        warn!(logger, "user packet reply to {client} failed: {e}");
    }
}

/// How long the address echo waits for the NAT helper to know a player.
const ECHO_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// When each address and port (each game's socket: several behind one router) first asked
/// for its echo (forgotten after a minute), and when the table was last swept.
struct EchoWaits {
    first_asked: HashMap<SocketAddr, std::time::Instant>,
    swept: std::time::Instant,
}

impl EchoWaits {
    const FORGET: std::time::Duration = std::time::Duration::from_secs(60);
    const MAX: usize = 10_000;

    /// Whether an echo from `src` should go unanswered for now: it first asked less than
    /// [`ECHO_WAIT`] ago (asking again a minute later starts over).
    ///
    /// The source's own entry is looked at first. Old entries are swept at most once a
    /// second, not on every packet (a pass over up to [`Self::MAX`] for each forged
    /// source); a full table answers new addresses at once.
    fn waiting(&mut self, src: SocketAddr, now: std::time::Instant) -> bool {
        if let Some(first) = self.first_asked.get_mut(&src) {
            if now.duration_since(*first) >= Self::FORGET {
                *first = now;
            }
            return now.duration_since(*first) < ECHO_WAIT;
        }
        if self.first_asked.len() >= Self::MAX && now.duration_since(self.swept) >= std::time::Duration::from_secs(1) {
            self.first_asked.retain(|_, t| now.duration_since(*t) < Self::FORGET);
            self.swept = now;
        }
        if self.first_asked.len() >= Self::MAX {
            return false;
        }
        self.first_asked.insert(src, now);
        true
    }
}

/// [`EchoWaits::waiting`], for the service's one table.
fn echo_waiting(src: SocketAddr) -> bool {
    static WAITS: std::sync::Mutex<Option<EchoWaits>> = std::sync::Mutex::new(None);
    let now = std::time::Instant::now();
    let mut waits = WAITS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    waits
        .get_or_insert_with(|| EchoWaits {
            first_asked: HashMap::new(),
            swept: now,
        })
        .waiting(src, now)
}

/// Log level from the environment variable `var` (default: info).
fn severity_from_env(var: &str) -> sloggers::types::Severity {
    #[allow(clippy::match_same_arms)]
    match std::env::var(var).unwrap_or_else(|_| String::from("info")).as_str() {
        "debug" => sloggers::types::Severity::Debug,
        "trace" => sloggers::types::Severity::Trace,
        "info" => sloggers::types::Severity::Info,
        "error" => sloggers::types::Severity::Error,
        "critical" => sloggers::types::Severity::Critical,
        "warning" => sloggers::types::Severity::Warning,
        // Not trace: trace logs raw packets, logins included.
        _ => sloggers::types::Severity::Info,
    }
}

/// Builds a terminal logger with a configurable log level.
fn build_term_logger() -> Logger {
    sloggers::terminal::TerminalLoggerBuilder::new()
        .level(severity_from_env("RUST_LOG"))
        .format(sloggers::types::Format::Compact)
        .build()
        .unwrap()
}

/// Rotates log files, keeping a specified number of backups.
fn rotate_log_files<S: AsRef<Path>>(fname: S, i: i32) -> io::Result<PathBuf> {
    let fname = fname.as_ref();
    if fname.exists() {
        let maybe_iteration = fname.extension().and_then(|s| s.to_str()).and_then(|s| s.parse::<i32>().ok());
        let new_fname = match maybe_iteration {
            Some(j) if j == i - 1 => format!("{}.{}", fname.file_stem().and_then(|f| f.to_str()).unwrap(), i),
            _ => format!("{}.{}", fname.display(), i),
        };
        if i < 10 {
            rotate_log_files(&new_fname, i + 1)?;
        }
        fs::rename(fname, new_fname)?;
    }
    Ok(fname.to_path_buf())
}

/// Builds a file logger that writes to a JSON file.
fn build_file_logger() -> Logger {
    let fname = rotate_log_files("server.log.json", 1).unwrap();
    // Upstream logged every packet at trace level into one file per run with
    // no size limit. Level from RUST_LOG_FILE (default info), rotated by size.
    sloggers::file::FileLoggerBuilder::new(fname)
        .truncate()
        .level(severity_from_env("RUST_LOG_FILE"))
        .rotate_size(20 * 1024 * 1024)
        .rotate_keep(3)
        .format(sloggers::types::Format::Json)
        .build()
        .unwrap()
}

/// Writes the default data files the game asks for (multiplayer balancing,
/// news, challenges) where the services read them, when they're missing:
/// `data/` in the working folder, and the content service's own paths. A
/// server run from another folder than its program's (the Linux installer's
/// service runs in /var/lib/5th-echelon) used to have none there: "Could not
/// download latest multiplayer data". Files already there are never replaced.
fn ensure_data_dir(content_files: &[std::path::PathBuf]) -> io::Result<()> {
    let data = std::path::Path::new("data");
    let defaults = [("mp_balancing.ini", DEFAULT_MP_DATA), ("news.json", DEFAULT_NEWS), ("challenges.json", DEFAULT_CHALLENGES)];
    for (name, contents) in defaults {
        write_if_missing(&data.join(name), contents)?;
    }
    // Upstream's placeholder news, or an earlier release's default, never edited: this
    // release's news instead.
    let news = data.join("news.json");
    if fs::read_to_string(&news).is_ok_and(|n| n == UPSTREAM_NEWS || n == FIRST_NEWS) {
        fs::write(&news, DEFAULT_NEWS)?;
    }
    for path in content_files.iter().filter(|p| p.file_name().is_some_and(|n| n == "mp_balancing.ini")) {
        write_if_missing(path, DEFAULT_MP_DATA)?;
    }
    Ok(())
}

fn write_if_missing(path: &std::path::Path, contents: &str) -> io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, contents)
}

#[derive(argh::FromArgs)]
/// dedicated server
struct Args {
    /// path to config file (default: service.toml)
    #[argh(option, short = 'c', long = "config")]
    config_path: Option<PathBuf>,

    /// started through launcher
    #[argh(switch)]
    launcher: bool,

    /// the address players connect to (this server's public or VPN
    /// address); rewrites service.toml on every start. Also FE_PUBLIC_ADDRESS.
    #[argh(option)]
    public_address: Option<std::net::IpAddr>,

    /// the address to listen on (default: every address, 0.0.0.0). Also
    /// FE_LISTEN.
    #[argh(option)]
    listen: Option<std::net::IpAddr>,

    /// merge another server's player accounts (its 5th-echelon.db) into this
    /// one's database, by identity, then exit: global matchmaking's move
    /// (docs/cutover.md). Run with the server stopped; give it once per
    /// other server.
    #[argh(option)]
    merge_accounts: Vec<PathBuf>,
    /// add match time from a file of `<account id or name> <seconds>` lines to the accounts
    /// (R2: hours from before this release), once per file, then exit
    #[argh(option)]
    add_match_hours: Option<PathBuf>,
    /// print the spread of every account's match hours (for setting the stone bands), then exit
    #[argh(switch)]
    match_hours_spread: bool,
    /// a beta's test server only: keep the bots its playtest asks for running with this command
    /// (BP14: `<command> --name Bot-N`), beside the server, until stopped
    #[argh(option)]
    beta_bots: Option<String>,
}

/// An address from a command-line option or else an environment variable.
fn address_setting(arg: Option<std::net::IpAddr>, env: &str) -> eyre::Result<Option<std::net::IpAddr>> {
    if arg.is_some() {
        return Ok(arg);
    }
    match std::env::var(env) {
        Ok(s) if !s.trim().is_empty() => Ok(Some(s.trim().parse().map_err(|e| eyre::eyre!("{env}={s:?}: {e}"))?)),
        _ => Ok(None),
    }
}

/// glibc keeps memory it has served big blocks from: after the first 19 MiB
/// password hash is freed it raises its mmap threshold, and every later hash
/// comes from (and stays in) one of up to 8 arenas per core. A few logins
/// then leave hundreds of MB resident on a server that needs about 10. A
/// fixed threshold returns big blocks to the system when freed, and fewer
/// arenas keep the rest small.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_allocator() {
    // SAFETY: mallopt only changes allocator settings; called before any
    // other thread starts.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1024 * 1024);
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn tune_allocator() {}

fn main() -> color_eyre::Result<()> {
    tune_allocator();
    color_eyre::install()?;
    let args = argh::from_env::<Args>();
    // BP14's bot manager runs on its own, beside the server, in its directory.
    if let Some(command) = &args.beta_bots {
        return beta_bots::run(command);
    }

    // Every line is also kept in memory for a while, for players' problem reports
    // (recent_log.rs).
    let logger = if args.launcher {
        Logger::root(slog::Duplicate(build_file_logger(), recent_log::Recent).fuse(), o!())
    } else {
        let logger = build_term_logger();
        Logger::root(slog::Duplicate(slog::Duplicate(logger, build_file_logger()), recent_log::Recent).fuse(), o!())
    };

    {
        let logger = logger.clone();
        let old_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            error!(logger, "Panic occurred: {panic_info}");
            old_hook(panic_info);
        }));
    }

    // A game's ticket is good from an address its player signed in to the API from over TLS
    // (a VPN's other exit), as well as its own and its neighbours (quazal's prudp.rs).
    quazal::prudp::set_ticket_address_proven(clients::address_proven);
    quazal::prudp::set_ticket_address_moved(address_change::ticket_moved);

    let storage = Arc::new(Storage::init(logger.clone())?);
    // Global matchmaking's move: other servers' accounts into this one's database, then done.
    // R2's admin tools: hours from before this release, and their spread.
    if let Some(file) = &args.add_match_hours {
        let text = std::fs::read_to_string(file)?;
        let done = storage::run(match_hours::import(&storage, &text))??;
        println!("{}: {} accounts given {} hours in all", file.display(), done.added, done.seconds / 3600);
        for who in &done.unknown {
            println!("  no account here: {who}");
        }
        for line in &done.bad {
            println!("  not read: {line}");
        }
        return Ok(());
    }
    if args.match_hours_spread {
        println!("{}", storage::run(match_hours::spread(&storage))??);
        return Ok(());
    }
    if !args.merge_accounts.is_empty() {
        for from in &args.merge_accounts {
            let done = storage::run(storage.merge_accounts(from))??;
            println!(
                "{}: {} accounts added, {} joined with the same person's here; {} relationships, {} bans, {} uploads, {} stats",
                from.display(),
                done.added,
                done.joined,
                done.relationships,
                done.bans,
                done.content,
                done.stats
            );
            for (was, now) in &done.renamed {
                println!("  {was} is {now} here (another person has {was})");
            }
        }
        return Ok(());
    }
    // Names from before the rules that break them: the player is asked to choose another (the
    // game is kept out until they do), as an admin's "Ask to rename" does. Nobody is renamed:
    // their launcher signs in by name.
    match storage::run(storage.player_names()) {
        Ok(Ok(names)) => {
            let rules = api::rules();
            let mut asked = Vec::new();
            for (id, name, already) in names {
                if !already && rules.check_name(&name).is_err() {
                    match storage::run(storage.set_name_not_allowed(id)) {
                        Ok(Ok(())) => asked.push(name),
                        Ok(Err(e)) | Err(e) => warn!(logger, "Couldn't ask {name} to rename: {e}"),
                    }
                }
            }
            if !asked.is_empty() {
                warn!(logger, "{} player name(s) break the rules; asked to choose another: {}", asked.len(), asked.join(", "));
            }
        }
        Ok(Err(e)) | Err(e) => warn!(logger, "Couldn't check players' names against the rules: {e}"),
    }
    {
        let storage = Arc::clone(&storage);
        quazal::prudp::set_ticket_accepted(move |user, valid_until| {
            // Unreadable (the database busy): let it in, as before; a ban still signs it out.
            storage.ticket_accepted(user, valid_until, ticket::TICKET_LIFETIME.as_secs()).unwrap_or(true)
        });
    }

    let config_filename = args.config_path.unwrap_or_else(|| PathBuf::from("service.toml"));

    let mut config = Config::load_from_file_or_default(&logger, &config_filename)?;
    let listen = address_setting(args.listen, "FE_LISTEN")?;
    if let Some(public) = address_setting(args.public_address, "FE_PUBLIC_ADDRESS")? {
        let listen = listen.unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));
        info!(logger, "Listening on {listen}; players connect to {public}");
        config.set_addresses(listen, public);
        config.save_to_file(&config_filename)?;
    }

    // Behind a proxy or remapped ports: hand out the ports players use.
    let public_ports = config.public_ports();
    let tunnel_ports = config.tunnel_services();
    if !config.public.is_default() {
        info!(logger, "Players connect to {:?} on {public_ports:?}", config.public.host);
    }
    config.apply_public();
    community_api::publish(public_ports, config.public.host.clone());

    let content_files: Vec<std::path::PathBuf> = config
        .quazal
        .service
        .values()
        .filter_map(|s| match s {
            quazal::Service::Content(c) => Some(c.files.values().cloned().collect::<Vec<_>>()),
            _ => None,
        })
        .flatten()
        .collect();
    ensure_data_dir(&content_files)?;

    session_events::watch_request_failures();
    session_events::note(session_events::Who::Server, "server_start", serde_json::json!({ "version": env!("FE_RELEASE") }));
    warn!(logger, "Clearing stale sessions");
    storage.invalidate_sessions()?;
    // Play sessions the server didn't see end (it stopped) end when last seen.
    storage.close_stale_play()?;

    let debug_config = Arc::new(config.debug);
    let admin_api = args.launcher || config.admin.enabled;
    rate_limit::configure(config.limits);
    match clients::configure(&config.clients) {
        Ok(Some(minimum)) => info!(logger, "Clients older than {minimum} are refused"),
        Ok(None) => warn!(logger, "Clients of any version may sign in ([clients] minimum_version = \"off\")"),
        Err(complaint) => warn!(logger, "{complaint}"),
    }
    for bad in rate_limit::trust_proxies(&config.public.proxies) {
        warn!(logger, "Ignoring [public] proxies entry {bad:?} (expected an address or a subnet like 172.17.0.0/16)");
    }
    let community_api = config.community_api;
    let friends_mode = config.friends.mode;
    friends_policy::set_mode(friends_mode);
    privileges::set_unlock_lost(config.content.unlock_lost);
    if !config.content.unlock_lost {
        info!(logger, "Lost content packages are not given out ([content] unlock_lost = false)");
    }
    let federation_config = config.federation.clone();
    let server_id = federation::load_or_create_server_id(Path::new(federation::SERVER_ID_FILE))?;
    federation::init(server_id.clone(), federation_config.enabled());
    // The last maintenance windows heard: a closed one holds before the first heartbeat (0.5.2).
    maintenance::gate().load();
    // The last beta heard: a beta's test server stays its testers' only (0.5.7).
    beta::gate().load();
    // The tunnel's players are counted under their own addresses by the connection limits,
    // not all under 127.0.0.1 (0.5.2's T).
    quazal::prudp::set_source_ip(tunnel::source_ip);
    relays::set_own_id(&server_id);
    community_api::publish_friends(
        server_id,
        friends_mode,
        federation_config.enabled().then(|| federation_config.coordinator.trim().to_string()),
    );
    let nat = config.nat;
    relays::init(config.matchmaking.network_relays);
    far_rooms::init(config.matchmaking.far_ms, config.matchmaking.far_strict);
    match_hours::init(config.stones);
    // Relay passes: signed here on the network's matchmaking server, for relays elsewhere to
    // take (relay_pass.rs); taken here from the key the operator set.
    if config.matchmaking.network_relays {
        match relay_pass::start_issuing() {
            Ok(key) => info!(
                logger,
                "Relay passes are signed with the key {key}: set [role] ticket_key = \"{key}\" on the network's relays"
            ),
            Err(e) => crit!(
                logger,
                "Couldn't load or make the relay-pass key ({}): players can't use the network's other relays: {e}",
                relay_pass::KEY_FILE
            ),
        }
    }
    if let Some(key) = config.role.ticket_key.as_deref().filter(|k| !identity::is_global_id(k.trim())) {
        crit!(
            logger,
            "[role] ticket_key {key:?} isn't a key (the global-id form the matchmaking server logs): no passes are taken"
        );
    }
    relay_pass::accept(config.role.ticket_key.as_deref());
    if let Some(why) = relay_pass::takes_none(config.role.is_relay(), config.matchmaking.network_relays, config.role.ticket_key.as_deref()) {
        crit!(
            logger,
            "{why}: this relay takes no relay passes, so the network's players can't use it (set it to the key the matchmaking server logs at start: install-server.sh --ticket-key)"
        );
    }
    // Relay addresses use the address players reach this server on.
    let relay_ip = nat
        .public_address
        .or_else(|| {
            config.quazal.service.values().find_map(|svc| match svc {
                quazal::Service::Authentication(ctx) => ctx.secure_server_addr.map(|a| a.ip()),
                _ => None,
            })
        })
        .and_then(|ip| match ip {
            std::net::IpAddr::V4(v4) => Some(v4),
            std::net::IpAddr::V6(_) => None,
        })
        .unwrap_or(std::net::Ipv4Addr::LOCALHOST);

    let mut threads = vec![];
    // A NAT helper and relay alone (`[role] kind = "relay"`): no game services or API here.
    let relay_only = config.role.is_relay();
    if relay_only {
        community_api::publish_relay_only();
        if config.role.sign_in {
            community_api::publish_relay_sign_in();
        }
        relays::set_relay_only();
        if let Some(host) = &config.role.moved_to {
            community_api::publish_moved_to(host);
        }
        info!(logger, "Role: a NAT helper and relay only (no game services, no API)");
        if !nat.enabled {
            crit!(logger, "A relay-only server with its NAT helper off does nothing: turn [nat] on");
        }
        // Its registrations to the matchmaking server, and its questions about pairs.
        threads.push(relays::start_link(logger.new(o!("service" => "relay-link")))?);
    }
    // The network's matchmaking server answers relays' questions about pairs.
    if config.matchmaking.network_relays {
        threads.push(relays::serve(Arc::clone(&storage))?);
    }
    // A network's members time the links between them (the admins' table), beside the packets.
    if (relay_only || config.matchmaking.network_relays) && nat.enabled {
        threads.push(link_rtt::start(logger.new(o!("service" => "link-rtt")))?);
    }
    // For a moved player's station URLs (J1, J2).
    nat_helper::set_storage(Arc::clone(&storage));
    if nat.enabled {
        let pairs = Arc::clone(&storage);
        // A relay alone doesn't see the games: it asks the network's matchmaking server who it
        // put together ([nat] relay_pairs, on by default, asks this for every new pair), unless
        // its operator chose to relay between any registered players (relay_pairs = false,
        // which never asks).
        let may_relay: nat_helper::MayRelay = if relay_only {
            if nat.relay_pairs {
                info!(logger, "Role relay: relaying the pairs the network's matchmaking server put together (it's asked)");
            } else {
                warn!(logger, "Role relay: relaying between any registered players ([nat] relay_pairs = false)");
            }
            // It asks the matchmaking server (relays.rs), on the helper's pair thread.
            Box::new(|a, b| relays::ask_matchmaking(a, b))
        } else {
            Box::new(
                move |a, b| match pairs.may_relay(a, b).and_then(|ok| if ok { Ok(true) } else { pairs.follows_into_private(a, b) }) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err("the server didn't put them together (no room together, no public room the receiver hosts, no invitation, not joining one)".into()),
                    Err(e) => Err(format!("the lookup failed ({e})")),
                },
            )
        };
        match nat_helper::start(&logger.new(o!("service" => "nat")), nat, relay_ip, may_relay) {
            Ok(t) => threads.extend(t),
            Err(e) => crit!(logger, "Couldn't start the NAT helper on UDP {}: {e}", nat.listen),
        }
        // The tunnel for players whose UDP is blocked (0.5.2's T), when it's set up.
        if let Some(listen) = nat.tunnel {
            let (login, secure, helper) = tunnel_ports;
            // A relay's tunnel signs its players in to the network's matchmaking server (SR).
            let upstream = if relay_only { tunnel::Upstream::Matchmaking } else { tunnel::Upstream::Local };
            let services = tunnel::Services { login, secure, helper, upstream };
            let tunnel_logger = logger.new(o!("service" => "tunnel"));
            let spawned = std::thread::Builder::new().name("tunnel".into()).spawn(move || {
                let logger = tunnel_logger;
                match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
                    Ok(rt) => rt.block_on(tunnel::serve(logger, listen, services)),
                    Err(e) => crit!(logger, "Couldn't start the tunnel: {e}"),
                }
            });
            match spawned {
                Ok(t) => threads.push(t),
                Err(e) => crit!(logger, "Couldn't start the tunnel: {e}"),
            }
        }
    }
    for (name, svc) in config.quazal.into_services()? {
        // A relay alone keeps the config server (port 80: /api/info), nothing the game signs in to.
        if relay_only && !matches!(svc, quazal::Service::Config(_)) {
            continue;
        }
        let logger = logger.new(o!("service" => name.clone()));
        info!(logger, "Loaded service {:#?}", svc);
        let storage = Arc::clone(&storage);
        let debug_config = Arc::clone(&debug_config);
        let handle = match svc {
            quazal::Service::Authentication(ctx) => std::thread::Builder::new().name(name).spawn(move || {
                if let Err(e) = start_server(&logger, &ctx, &storage, &debug_config, false) {
                    crit!(logger, "Error running authentication server: {e:?}");
                }
            }),
            quazal::Service::Secure(ctx) => std::thread::Builder::new().name(name).spawn(move || {
                if let Err(e) = start_server(&logger, &ctx, &storage, &debug_config, true) {
                    crit!(logger, "Error running secure server: {e:?}");
                }
            }),
            quazal::Service::Config(cfg) => std::thread::Builder::new().name(name).spawn(move || {
                // Behind a reverse proxy (listening on loopback) the proxy has port 80.
                if cfg.listen.port() != 80 && !cfg.listen.ip().is_loopback() {
                    warn!(
                        logger,
                        "Unexpected port {} used for the config server. Clients are expecting port 80. Adjust in the service config or make sure to redirect traffic accordingly",
                        cfg.listen.port()
                    );
                }
                if let Err(e) = simple_http::serve(
                    &logger,
                    cfg.listen,
                    &cfg.content(),
                    Some(community_api::routes(Arc::clone(&storage), community_api)),
                    community_api::takes_body,
                ) {
                    crit!(logger, "Error running config server: {e:?}");
                }
            }),
            quazal::Service::Content(srv) => std::thread::Builder::new().name(name).spawn(move || {
                if let Err(e) = simple_http::serve_many(&logger, srv.listen, &srv.files) {
                    crit!(logger, "Error running content server: {e:?}");
                }
            }),
        };
        threads.push(handle.unwrap());
    }

    // The names players reach this server by: what their identity signatures must name.
    federation::set_own_names(
        config
            .public
            .host
            .iter()
            .cloned()
            .chain([relay_ip.to_string(), String::from("127.0.0.1"), String::from("localhost")])
            .chain(config.public.aliases.iter().cloned()),
    );
    // What the coordinator's server directory shows about this server.
    let listing = {
        // Listed by its record, when it's a network's matchmaking server (and the record is
        // one of its names, so the directory's check of it finds this server).
        let own = config.public.host.clone().unwrap_or_else(|| relay_ip.to_string());
        let listed_as = federation_config.listed_as.trim().to_ascii_lowercase();
        let host = if !listed_as.is_empty() && federation::own_names().iter().any(|n| n.eq_ignore_ascii_case(&listed_as)) {
            listed_as
        } else {
            if !listed_as.is_empty() {
                warn!(
                    logger,
                    "[federation] listed_as = {listed_as:?} isn't one of this server's names ([public] host or aliases): listed by {own}"
                );
            }
            own
        };
        let federation_config = federation_config.clone();
        move || federation::Listing {
            names: federation::own_names().into_iter().filter(|n| n != "127.0.0.1" && n != "localhost").collect(),
            name: if federation_config.name.is_empty() {
                host.clone()
            } else {
                federation_config.name.clone()
            },
            region: federation_config.region.clone(),
            listed: federation_config.listed,
            host: host.clone(),
            ports: public_ports,
            version: community_api::RELEASE.to_string(),
            players_online: 0,
            players_total: 0,
            friends_mode,
            auto_update: federation_config.auto_update && self_update::updater_installed(),
            online: Vec::new(),
            playing: Default::default(),
            role: if relay_only { "relay" } else { "game" },
            relay: (nat.enabled && !relay_ip.is_loopback()).then_some(federation::RelayListing {
                ip: relay_ip,
                port: nat.listen.port(),
                ports: nat.relay_ports,
            }),
            relayed: 0,
            reboot: reboot::State::default(),
        }
    };

    threads.push(
        std::thread::Builder::new()
            .name(String::from("api"))
            .spawn(move || {
                let logger = logger.new(o!("service" => "api"));
                let rt = tokio::runtime::Runtime::new().unwrap();
                // A relay alone: the federation heartbeat (its listing, the network's relays)
                // and metrics, nothing of the games.
                if relay_only {
                    metrics::start(Arc::new(geo::Geo::new("geoip")));
                    if federation_config.enabled() {
                        rt.spawn(federation::run(logger.new(o!("service" => "federation")), Arc::clone(&storage), federation_config, listing));
                    } else {
                        warn!(logger, "A relay-only server outside a network ([federation] off) is found by no launcher");
                    }
                    rt.block_on(std::future::pending::<()>());
                    return;
                }
                // Ended sessions and old invitations go every few minutes, not only at a restart.
                {
                    let storage = Arc::clone(&storage);
                    let logger = logger.clone();
                    rt.spawn(async move {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                            if let Err(e) = storage.purge_stale_async().await {
                                warn!(logger, "Purging old sessions failed: {e}");
                            }
                        }
                    });
                }
                // Players' session events, saved for the admin UI (sent by the federation).
                rt.spawn(session_events::run(logger.new(o!("service" => "session_events")), Arc::clone(&storage)));
                // Recordings up to R2, kept there 30 days (0.5.6's RP3), when this server has a key.
                if let Some(store) = recordings::r2_store() {
                    rt.spawn(recordings::keep_uploading(store.clone(), logger.new(o!("service" => "recordings"))));
                }
                // Play sessions still going, every minute: where one ends if the server stops.
                {
                    let storage = Arc::clone(&storage);
                    let logger = logger.clone();
                    rt.spawn(async move {
                        loop {
                            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                            let storage = Arc::clone(&storage);
                            if let Ok(Err(e)) = tokio::task::spawn_blocking(move || storage.touch_play()).await {
                                warn!(logger, "Noting play sessions failed: {e}");
                            }
                        }
                    });
                }
                // Where players are, by city, for the coordinator's metrics: looked up here, in
                // DB-IP's database (kept in geoip/), never sent as addresses.
                let geo = Arc::new(geo::Geo::new("geoip"));
                metrics::start(Arc::clone(&geo));
                if federation_config.enabled() {
                    rt.spawn(async move { geo.keep_current(concat!("5th-echelon-server/", env!("FE_RELEASE"))).await });
                    rt.spawn(federation::run(logger.new(o!("service" => "federation")), Arc::clone(&storage), federation_config, listing));
                }
                if let Err(e) = rt.block_on(api::start_server(
                    logger.clone(),
                    storage,
                    config.api_server,
                    debug_config,
                    admin_api,
                    config.debug.grpc_reflection,
                    friends_mode,
                    args.launcher,
                )) {
                    crit!(logger, "Error running api server: {e:?}");
                }
            })
            .unwrap(),
    );

    // Every service runs until the process ends. If one stops (an error or a
    // panic outside packet handling), exit so the supervisor (Docker's restart
    // policy, the launcher) restarts the whole server, instead of staying up
    // with that service dead, e.g. logins working but matchmaking gone.
    loop {
        if let Some(t) = threads.iter().find(|t| t.is_finished()) {
            let name = t.thread().name().unwrap_or("unnamed").to_owned();
            eprintln!("service {name} stopped; exiting so the server is restarted");
            std::process::exit(1);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_echo_waits_once_per_address_and_never_sweeps_per_packet() {
        let start = std::time::Instant::now();
        let mut waits = EchoWaits {
            first_asked: HashMap::new(),
            swept: start,
        };
        let ip = |n: u32| SocketAddr::from((std::net::Ipv4Addr::from(0x0a00_0000 + n), 13000));
        assert!(waits.waiting(ip(0), start));
        assert!(waits.waiting(ip(0), start + std::time::Duration::from_secs(1)), "still within ECHO_WAIT");
        assert!(!waits.waiting(ip(0), start + ECHO_WAIT), "then answered");
        assert!(waits.waiting(ip(0), start + EchoWaits::FORGET + ECHO_WAIT), "a minute later it starts over");
        let housemate = SocketAddr::from((std::net::Ipv4Addr::from(0x0a00_0000), 61712));
        assert!(waits.waiting(housemate, start + ECHO_WAIT), "another game behind the same router waits its own");
        for n in 1..EchoWaits::MAX as u32 {
            waits.waiting(ip(n), start);
        }
        assert!(!waits.waiting(ip(u32::MAX >> 8), start), "a full table answers new addresses at once");
        let later = start + EchoWaits::FORGET + std::time::Duration::from_secs(1);
        assert!(waits.waiting(ip(u32::MAX >> 8), later), "after a sweep there is room");
        assert!(waits.first_asked.len() < 10, "the old entries were swept");
    }
}
