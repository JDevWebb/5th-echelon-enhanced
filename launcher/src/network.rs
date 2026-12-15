//! The central module for network-related functionality.
//!
//! This file aggregates functions from its submodules (`discover`, `quazal`, `rpc`)
//! and defines a common `Error` enum for all network operations.

mod discover;
mod nat;
mod quazal;
mod rpc;
pub mod sign_in_gate;

/// The game's Quazal port on the server, and the local port the game uses.
pub const QUAZAL_DEFAULT_LOCAL_PORT: u16 = 3074;

// Re-export public functions from submodules.
pub use discover::try_locate_server;
/// A stand-in for an account's password in this launcher's own caches (which account and
/// password a token or a refusal was for), so they tell a changed password without holding
/// it: keyed by a random value made once per run, so it's no use outside this process and
/// can't be looked up against a list of common passwords.
pub fn secret_fingerprint(secret: &str) -> String {
    use sha2::Digest as _;
    static KEY: std::sync::LazyLock<[u8; 32]> = std::sync::LazyLock::new(rand::random);
    let mut h = sha2::Sha256::new();
    h.update(*KEY);
    h.update(secret.as_bytes());
    format!("{:x}", h.finalize())
}

/// What this launcher signs in to servers as: they refuse launchers older than they allow.
pub const CLIENT: &str = concat!("launcher/", env!("FE_RELEASE"));

/// This PC's hardware ids, as found once (the hwid crate; F10): hashed for each server when
/// signing in there ([`hardware`]).
fn found_hardware() -> &'static hwid::Hardware {
    static FOUND: std::sync::OnceLock<hwid::Hardware> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| hwid::collect(hooks_config::running_under_wine()))
}

/// The servers' ids (`/api/info`) by their API's host name, as last heard: the salt of the
/// hardware hashes there ([`hardware`]).
static SERVER_IDS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Option<String>>>> = std::sync::LazyLock::new(Default::default);

/// The host name a server's id is kept by: the salt's own ([`hooks_config::hardware_salt`]).
fn id_key(api_url: &url::Url) -> String {
    api_url.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase()
}

/// Notes the id the server whose API is `api_url` gives (`/api/info`; None when it gives none),
/// for the hardware hashes sent to it from now on. The setup does this whenever it asks a server,
/// and stores it in the server's profile, which the game's settings then take
/// (`Config::apply_profile`): the game salts as the launcher does.
pub fn note_server_id(api_url: &url::Url, id: Option<&str>) {
    SERVER_IDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id_key(api_url), id.map(str::to_string));
}

/// Notes the ids the settings' profiles keep, those the setup asked of their servers before;
/// one heard since this launcher started stays.
pub fn note_server_ids(cfg: &setup::config::Config) {
    let mut ids = SERVER_IDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for p in &cfg.profiles {
        ids.entry(id_key(&p.api_server_url())).or_insert_with(|| p.server_id.clone());
    }
}

/// The salt for the hardware hashes sent to the server at `api_url`: its id if it gave one,
/// else its host name; the game's for the same server.
fn hardware_salt(api_url: &str) -> String {
    let url: url::Url = api_url.parse().unwrap_or_else(|_| hooks_config::default().api_server);
    let id = SERVER_IDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&id_key(&url)).cloned().flatten();
    hooks_config::hardware_salt(id.as_deref(), &url)
}

/// The hardware ids for a sign-in to the server at `api_url`, salted for it: one server's hashes
/// mean nothing to another.
pub fn hardware(api_url: &str) -> Vec<server_api::users::HardwareId> {
    found_hardware()
        .ids(&hardware_salt(api_url))
        .into_iter()
        .map(|i| server_api::users::HardwareId {
            kind: i.kind.to_string(),
            hash: i.hash,
        })
        .collect()
}

/// The virtual machine's maker, for a sign-in (empty on a real PC).
pub fn vm() -> String {
    found_hardware().vm.clone().unwrap_or_default()
}

/// The SHA-256 (hex) of this launcher's own executable, sent when it signs in: servers tell
/// the project's signed releases from other builds by it. Empty if it can't be read.
pub fn build() -> String {
    static BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BUILD
        .get_or_init(|| {
            use sha2::Digest as _;
            std::env::current_exe()
                .and_then(std::fs::read)
                .map(|bytes| format!("{:x}", sha2::Sha256::digest(bytes)))
                .unwrap_or_default()
        })
        .clone()
}

pub use nat::test_nat_helper;
pub use quazal::test_p2p;
pub use quazal::test_quazal_login;
pub use rpc::account_id;
pub use rpc::identity_login;
pub use rpc::join_now;

/// One probe to the NAT helper at `ip`:`port` (a relay's), answered or not.
pub async fn probe_helper(ip: &str, port: u16) -> Result<std::net::SocketAddr, Error> {
    nat::probe_once(ip, port).await
}
pub use rpc::join_room;
pub use rpc::link_identity;
pub use rpc::lobbies;
pub use rpc::name_available;
pub use rpc::new_match;
pub use rpc::online_players;
pub use rpc::player_action;
pub use rpc::queue_room;
pub use rpc::register;
pub use rpc::relationships;
pub use rpc::rename;
pub use rpc::report_size;
pub use rpc::search_players;
pub use rpc::send_crash;
pub use rpc::send_report;
pub use rpc::session_summary;
pub use rpc::sign_in;
pub use rpc::test_login;
pub use rpc::ChatApi;
pub use rpc::PlayerAction;

/// The relays the launcher's own calls to a server's API go through (0.5.5's SR): by the server's
/// host name, the relay's (sign_in_route.rs). Set when the game signs in that way.
static API_VIA: std::sync::RwLock<Vec<(String, String)>> = std::sync::RwLock::new(Vec::new());

/// The launcher's calls to `server`'s API go through `relay` from now on (or straight, none).
pub fn set_api_via(server: &str, relay: Option<&str>) {
    let Ok(mut via) = API_VIA.write() else { return };
    let server = server.to_ascii_lowercase();
    via.retain(|(s, _)| *s != server);
    if let Some(relay) = relay {
        via.push((server, relay.to_ascii_lowercase()));
    }
}

/// The relay the launcher's calls to `server` (a host name) go through, if any: its checks of the
/// server reach it there.
pub fn relay_for(server: &str) -> Option<String> {
    let server = server.to_ascii_lowercase();
    API_VIA.read().ok()?.iter().find(|(s, _)| *s == server).map(|(_, r)| r.clone())
}

/// The relay `url`'s API calls go through, if any.
fn api_via(url: &str) -> Option<String> {
    let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    API_VIA.read().ok()?.iter().find(|(s, _)| *s == host).map(|(_, r)| r.clone())
}

/// A gRPC endpoint for `url`: HTTPS (with the usual root certificates) when
/// the URL says so. Through the server's relay when its sign-in goes that way (SR): over HTTPS,
/// its Caddy passing the calls on.
pub fn endpoint(url: &str) -> Result<tonic::transport::Endpoint, Error> {
    let via = api_via(url).map(|relay| format!("https://{relay}/"));
    let url = via.as_deref().unwrap_or(url);
    let endpoint = tonic::transport::Endpoint::from_shared(url.to_string()).map_err(|_| Error::ConnectionFailed)?;
    if url.starts_with("https://") {
        return endpoint
            .tls_config(tonic::transport::ClientTlsConfig::new().with_webpki_roots())
            .map_err(|_| Error::ConnectionFailed);
    }
    Ok(endpoint)
}

/// A connection to the API at `url` ([`endpoint`]: through the relay when its sign-in goes that
/// way). A failure is logged with its whole cause and the addresses the name resolves to here
/// (`setup::net_log`): "Connection failed" alone can't tell a refused connection from a
/// certificate the launcher doesn't trust or a DNS that answers with another machine.
pub async fn connect(url: &str) -> Result<tonic::transport::Channel, Error> {
    let via = api_via(url).map(|relay| format!("https://{relay}/"));
    let host = setup::net_log::host_of(via.as_deref().unwrap_or(url)).to_string();
    match endpoint(url)?.connect().await {
        Ok(channel) => {
            setup::net_log::answered("API connection", &host);
            Ok(channel)
        }
        Err(e) => {
            setup::net_log::failed("API connection", &host, &setup::net_log::chain(&e));
            Err(Error::ConnectionFailed)
        }
    }
}

/// Tests the connection to the configuration server.
///
/// This function sends a GET request to the `GetOnlineConfig` endpoint of the
/// specified server to verify that it is reachable and responding correctly.
pub async fn test_cfg_server(hostname: &str) -> Result<(), Error> {
    let url = format!("http://{hostname}/OnlineConfigService.svc/GetOnlineConfig");
    let resp = reqwest::Client::new().get(url).send().await.map_err(Error::ConfigServer)?;
    resp.error_for_status().map_err(Error::ConfigServer)?;
    Ok(())
}

/// A unified error type for all network operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid password")]
    InvalidPassword,
    /// Not tried: a past refusal holds it (sign_in_gate.rs), and why.
    #[error("{0}")]
    Held(String),
    #[error("Username not found")]
    UserNotFound,
    #[error("Connection failed")]
    ConnectionFailed,
    #[error("Error when sending request")]
    SendingRequestFailed,
    #[error("{0}")]
    ServerFailure(String),
    #[error("Username already taken or Ubisoft ID already registered")]
    UsernameAlreadyTaken,
    #[error("I/O error: {0}")]
    IO(#[from] std::io::Error),
    #[error("RMC error: {0}")]
    Rmc(#[from] ::quazal::rmc::Error),
    #[error("Quazal error: {0}")]
    Quazal(#[from] ::quazal::Error),
    #[error("Quazal error: {0}")]
    Prudp(#[from] ::quazal::prudp::packet::Error),
    #[error("Connection attempt timed out")]
    TimedOut,
    #[error("RPC error: {0}")]
    Rpc(#[from] tonic::Status),
    #[error("Challenge mismatch")]
    ChallengeMismatch,
    #[error("P2P error: {0}")]
    P2P(#[from] Box<Error>),
    #[error("Config server: {0}")]
    ConfigServer(#[from] reqwest::Error),
}

/// How long a server's `/api/info` may take. A secure connection to a server on the other
/// side of the world takes several round trips before the answer, and more on a connection
/// that drops packets: 3 s wasn't enough for some players.
pub const INFO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What a server says about itself, asked over HTTPS on `port` (443, or the
/// port it gives its HTTPS API): None when it has no certificate for `host`
/// or doesn't answer there. Unlike the plain answer, nobody on the way can
/// change this one.
pub async fn server_info_tls(host: &str, port: u16) -> Option<setup::server_info::ServerInfo> {
    if !setup::net::valid_host(host) || host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    let url = if port == 443 {
        format!("https://{host}/api/info")
    } else {
        format!("https://{host}:{port}/api/info")
    };
    let client = reqwest::Client::builder().timeout(INFO_TIMEOUT).redirect(reqwest::redirect::Policy::none()).build().ok()?;
    let sent = client
        .get(url)
        .header("accept", "application/json")
        .send()
        .await
        .and_then(reqwest::Response::error_for_status);
    let what = format!("GET /api/info (HTTPS, port {port})");
    let mut resp = match sent {
        Ok(resp) => {
            setup::net_log::answered(&what, host);
            resp
        }
        Err(e) => {
            setup::net_log::failed(&what, host, &setup::net_log::chain(&e));
            return None;
        }
    };
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if body.len() + chunk.len() > 64 * 1024 {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    // Another site's JSON on the same name isn't a game server's answer.
    setup::server_info::parse_json(std::str::from_utf8(&body).ok()?).filter(|i| !i.version.is_empty())
}

/// The news of the server `profile` plays on: over HTTPS, on its API's name and port, when the
/// profile has its API there (nobody on the way can change it, the link in it above all), else
/// on port 80 as before. Empty when it has none or doesn't answer.
pub fn news(profile: &setup::config::Profile, timeout: std::time::Duration) -> Vec<setup::server_info::NewsItem> {
    let api = profile.api_server_url();
    if api.scheme() != "https" {
        return setup::server_info::news(&profile.server, timeout);
    }
    let Ok(url) = api.join("/api/news") else { return Vec::new() };
    let fetch = async move {
        let client = reqwest::Client::builder().timeout(timeout).redirect(reqwest::redirect::Policy::none()).build().ok()?;
        let host = url.host_str().unwrap_or_default().to_string();
        let mut resp = match client
            .get(url)
            .header("accept", "application/json")
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
        {
            Ok(resp) => {
                setup::net_log::answered("GET /api/news (HTTPS)", &host);
                resp
            }
            Err(e) => {
                setup::net_log::failed("GET /api/news (HTTPS)", &host, &setup::net_log::chain(&e));
                return None;
            }
        };
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.ok()? {
            if body.len() + chunk.len() > 64 * 1024 {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        Some(setup::server_info::parse_news(std::str::from_utf8(&body).ok()?))
    };
    crate::services::rt().block_on(fetch).unwrap_or_default()
}

/// Whether `url` (https://host) is a network's coordinator: its `/v1/info`
/// answers with the coordinator's name and how many servers it has.
pub async fn is_coordinator(url: &str) -> bool {
    check_coordinator(url).await.is_ok()
}

/// [`is_coordinator`], with what's wrong in plain English when it isn't (a DNS filter or
/// antivirus answering in its place, a wrong clock, a provider cutting the connection).
pub async fn check_coordinator(url: &str) -> Result<(), setup::net_diag::Problem> {
    use setup::net_diag::explain;
    use setup::net_diag::not_ours;
    use setup::net_diag::resolve;
    let host = setup::net_log::host_of(url).to_string();
    let local = |cause: String| explain(&host, &cause, &resolve(&host));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(4))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| local(setup::net_log::chain(&e)))?;
    let resp = match client.get(format!("{}/v1/info", url.trim_end_matches('/'))).send().await {
        Ok(resp) => resp,
        Err(e) => {
            let problem = crate::connection::problem_of(url, &e);
            setup::net_log::failed("Network check (GET /v1/info)", &host, &format!("{:?}: {}", problem.kind, problem.cause));
            return Err(problem);
        }
    };
    let status = resp.status();
    if status.is_redirection() {
        return Err(not_ours(&host, "a redirect"));
    }
    if !status.is_success() {
        return Err(local(format!("the server answered HTTP {}", status.as_u16())));
    }
    if resp.content_length().is_some_and(|n| n > 64 * 1024) {
        return Err(not_ours(&host, "a page that is far too large"));
    }
    let body = resp.text().await.map_err(|e| local(setup::net_log::chain(&e)))?;
    let info = serde_json::from_str::<serde_json::Value>(&body).map_err(|_| not_ours(&host, "a page that isn't a network's"))?;
    if info["servers"].is_u64() && info["name"].as_str().is_some_and(|n| n.to_ascii_lowercase().contains("coordinator")) {
        Ok(())
    } else {
        Err(not_ours(&host, "something that isn't a network's coordinator"))
    }
}

/// A network's address as typed (`https://host`), as its coordinator: the community network as
/// players know it (`scbl.jdevwebb.net`, its matchmaking server's name, or its coordinator's
/// old names) is its coordinator's own, which is what answers `/v1/info` and `/v1/servers`.
pub fn network_url(url: &str) -> String {
    if setup::directory::same_directory(url, setup::directory::COMMUNITY) {
        setup::directory::COMMUNITY.to_string()
    } else {
        url.to_string()
    }
}

/// A network's coordinator, from what the player typed (`play.example.org`, or its
/// `https://` address): it must answer `/v1/info` as one and list its servers
/// (`/v1/servers`). Answers its address and how many servers it lists.
pub async fn check_network(typed: &str) -> Result<(String, usize), String> {
    let typed = typed.trim().trim_end_matches('/');
    if typed.starts_with("http://") {
        return Err("A network's address starts with https://, so nobody on the way can change its list.".into());
    }
    let url = if typed.starts_with("https://") { typed.to_string() } else { format!("https://{typed}") };
    let url = network_url(&url);
    if !setup::directory::valid_coordinator(&url) || url.trim_start_matches("https://").contains('/') {
        return Err(format!("\"{typed}\" isn't a network's address: type its host, like play.example.org."));
    }
    let host = url.trim_start_matches("https://").to_string();
    if let Err(problem) = check_coordinator(&url).await {
        return Err(format!("{} (It has to answer as a network of servers, its /v1/info.)", problem.say()));
    }
    let Listed { servers, .. } = fetch_directory(&url).await.map_err(|e| format!("{host}'s list of servers didn't work: {e}."))?;
    Ok((url, servers.len()))
}

/// A directory's servers, each with this PC's ping to it (None: no answer), and a
/// note when they're its last list or the built-in one because it didn't answer.
#[derive(Debug, Clone)]
pub struct Browsed {
    pub servers: Vec<(setup::directory::Listing, Option<u32>)>,
    pub note: Option<String>,
    /// A release going out to the network's servers, while it lasts.
    pub rollout: Option<setup::directory::Rollout>,
    /// The network's own maintenance window (its coordinator), when one is booked.
    pub network_maintenance: Option<setup::directory::Window>,
}

/// The network's urgent notices (0.5.2's U), read from its directory without pinging its
/// servers: launchers ask every minute.
pub async fn urgent_notices(coordinator: &str) -> Result<Vec<setup::directory::UrgentNotice>, String> {
    if !setup::directory::valid_coordinator(coordinator) {
        return Err("the server directory must be an https:// address".into());
    }
    fetch_directory(coordinator).await.map(|l| l.notices)
}

/// The servers in a coordinator's directory, each with this PC's ping to it, measured in
/// parallel. When the directory doesn't answer: the list it gave last, else the community's
/// built-in servers (see `setup::directory::fallback`), pinged the same way.
pub async fn server_directory(coordinator: &str) -> Result<Browsed, String> {
    if !setup::directory::valid_coordinator(coordinator) {
        return Err("the server directory must be an https:// address".into());
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let dir = setup::app_data_dir();
    let fetched = fetch_directory(coordinator).await;
    let host = setup::net_log::host_of(coordinator).to_string();
    match &fetched {
        Ok(_) => setup::net_log::answered("Server directory", &host),
        Err(e) => setup::net_log::failed("Server directory", &host, e),
    }
    let (servers, note, rollout, network_maintenance) = match fetched {
        Ok(Listed {
            mut servers,
            rollout,
            network_maintenance,
            ..
        }) => {
            if let Some(dir) = &dir {
                // Windows that just ended aren't listed any more, but a server not back from
                // one is overrunning it.
                if let Some((previous, _)) = setup::directory::cached(dir, coordinator) {
                    setup::directory::carry_ended(&previous, &mut servers, now);
                }
                setup::directory::save_cache(dir, coordinator, &servers, network_maintenance.as_ref(), now);
            }
            (servers, None, rollout, network_maintenance)
        }
        Err(e) => match setup::directory::fallback(dir.as_deref(), coordinator, now) {
            Some((servers, note)) => {
                tracing::info!("Server directory {coordinator}: using the {} servers it listed before ({e})", servers.len());
                // The network's window as last listed: likely why it doesn't answer.
                let network = dir.as_deref().and_then(|d| setup::directory::cached(d, coordinator)).and_then(|(_, w)| w);
                // Why, in plain English, before the old list: the player's DNS or antivirus
                // answering in the directory's place is the usual reason.
                (servers, Some(format!("{e} {note}")), None, network)
            }
            None => return Err(e),
        },
    };
    // All at once: a server that doesn't answer costs two seconds, not two each.
    let handles: Vec<_> = servers.iter().map(|s| tokio::spawn(ping(s.host.clone(), s.ports.and_then(|p| p.nat)))).collect();
    let mut pings = Vec::with_capacity(handles.len());
    for handle in handles {
        pings.push(handle.await.unwrap_or(Ping::NoAnswer));
    }
    // A name that resolves into this PC's network isn't listed: a directory can't point
    // players at their own machines.
    let (servers, pings): (Vec<_>, Vec<_>) = servers
        .into_iter()
        .zip(pings)
        .filter_map(|(s, ping)| match ping {
            Ping::Private => None,
            Ping::NoAnswer => Some((s, None)),
            Ping::Ms(ms) => Some((s, Some(ms))),
        })
        .unzip();
    // Pings to a directory that didn't answer would go nowhere. The servers' own round trips:
    // its operators' metrics are per server.
    if note.is_none() {
        report_pings(coordinator, &servers, &pings);
    }
    // A server that offers relays (a network's matchmaking server) shows the nearest relay's
    // ping: the game's traffic goes there, not to the server (players in Sydney play through
    // the Sydney relay, not Canada). The relays it offers, all at once and kept for the start.
    // The game's finding that this network signs in through the relay (SR), first: the relay's
    // pick below then routes the launcher's own calls through it too.
    if let Some(game) = crate::prefs::Game::chosen_or_found() {
        let _ = tokio::task::spawn_blocking(move || crate::sign_in_route::take_finding(&game)).await;
    }
    let picks: Vec<_> = servers.iter().map(|s| tokio::spawn(crate::relays::pick(s.host.clone()))).collect();
    let mut pings = pings;
    for ((ping, pick), server) in pings.iter_mut().zip(picks).zip(&servers) {
        let answered = ping.is_some();
        if let Some(relay) = pick.await.ok().flatten().filter(|p| p.ms > 0) {
            *ping = Some(relay.ms);
            // Every relay's ping, for how well the relays cover where players are (0.5.6's RL).
            if note.is_none() {
                report_relay_pings(coordinator, &relay);
            }
            // The server doesn't answer from here, its relay does: through the relay (SR), for
            // this run of the launcher.
            crate::sign_in_route::server_answered(&server.host, answered);
            // Signing in through the relay on this network (SR): the launcher's own calls too.
            if crate::sign_in_route::kept_or_chosen() || !answered {
                let (host, relay_host) = (server.host.clone(), relay.host.clone());
                if tokio::task::spawn_blocking(move || crate::sign_in_route::relay_can(&relay_host)).await.unwrap_or(false) {
                    set_api_via(&host, Some(&relay.host));
                }
            } else if relay_for(&server.host).is_some() {
                // It answers again: straight to it.
                set_api_via(&server.host, None);
            }
        }
    }
    Ok(Browsed {
        servers: servers.into_iter().zip(pings).collect(),
        note,
        rollout,
        network_maintenance,
    })
}

/// What a directory's answer says: its servers, the rollout of a release if one is going
/// out, and the network's own maintenance window if one is booked.
struct Listed {
    servers: Vec<setup::directory::Listing>,
    rollout: Option<setup::directory::Rollout>,
    network_maintenance: Option<setup::directory::Window>,
    notices: Vec<setup::directory::UrgentNotice>,
}

fn listed(body: &str) -> Result<Listed, String> {
    Ok(Listed {
        servers: setup::directory::parse(body).map_err(|e| format!("the directory's answer isn't one: {e}"))?,
        rollout: setup::directory::parse_rollout(body),
        network_maintenance: setup::directory::parse_network_maintenance(body),
        notices: setup::directory::parse_notices(body),
    })
}

/// The directory's list (`GET /v1/servers`), read and checked.
async fn fetch_directory(coordinator: &str) -> Result<Listed, String> {
    // Debug builds can read it from a file instead, for screenshots of a made-up network.
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("FE_DIRECTORY_FILE") {
        return listed(&std::fs::read_to_string(path).map_err(|e| e.to_string())?);
    }
    let mut resp = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| setup::net_log::chain(&e))?
        .get(setup::directory::url(coordinator))
        .send()
        .await
        .map_err(|e| crate::connection::problem_of(coordinator, &e).say())?
        .error_for_status()
        .map_err(|e| setup::net_log::chain(&e))?;
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| setup::net_log::chain(&e))? {
        if body.len() + chunk.len() > setup::directory::MAX_BYTES {
            return Err("the directory's answer is too large".into());
        }
        body.extend_from_slice(&chunk);
    }
    let body = String::from_utf8(body).map_err(|_| "the directory's answer isn't text".to_string())?;
    listed(&body)
}

/// How a directory's server answered [`ping`].
enum Ping {
    /// Its name resolves to an address that isn't on the internet.
    Private,
    NoAnswer,
    Ms(u32),
}

/// Tells the directory's coordinator how long the round trip to each server
/// was from here, for its operators' metrics (it notes the city this comes
/// from, not the address). In the background; it doesn't matter if it fails.
fn report_pings(coordinator: &str, servers: &[setup::directory::Listing], pings: &[Option<u32>]) {
    let list: Vec<serde_json::Value> = servers
        .iter()
        .zip(pings)
        .filter_map(|(s, ms)| ms.map(|ms| serde_json::json!({ "server": s.id, "ms": ms })))
        .collect();
    if list.is_empty() {
        return;
    }
    let url = format!("{}/v1/pings", coordinator.trim_end_matches('/'));
    tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build();
        if let Ok(client) = client {
            let body = serde_json::json!({ "pings": list }).to_string();
            let _ = client.post(url).header("content-type", "application/json").body(body).send().await;
        }
    });
}

/// When this launcher last sent its relays' pings: once a start, and at most once an hour for a
/// launcher left open.
static RELAY_PINGS_SENT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
const RELAY_PINGS_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

/// The pings to every relay that answered, as `/v1/pings` takes them: the relay's id and ms,
/// the one picked marked, all under one batch id (random) so a start's pings read together.
fn relay_pings_body(relay: &crate::relays::Picked, batch: &str) -> Option<serde_json::Value> {
    let list: Vec<serde_json::Value> = relay
        .pings
        .iter()
        .filter_map(|p| {
            let (id, ms) = p.rsplit_once(':')?;
            let ms: u32 = ms.parse().ok()?;
            Some(serde_json::json!({ "server": id, "ms": ms, "picked": id == relay.id }))
        })
        .collect();
    (!list.is_empty()).then(|| serde_json::json!({ "pings": list, "batch": batch }))
}

fn report_relay_pings(coordinator: &str, relay: &crate::relays::Picked) {
    {
        let mut sent = RELAY_PINGS_SENT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if sent.is_some_and(|at| at.elapsed() < RELAY_PINGS_EVERY) {
            return;
        }
        *sent = Some(std::time::Instant::now());
    }
    let batch = format!("{:016x}", rand::random::<u64>());
    let Some(body) = relay_pings_body(relay, &batch) else { return };
    let url = format!("{}/v1/pings", coordinator.trim_end_matches('/'));
    tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build();
        if let Ok(client) = client {
            let _ = client.post(url).header("content-type", "application/json").body(body.to_string()).send().await;
        }
    });
}

/// The round trip to a server: its NAT helper's answer (the path game
/// traffic takes), or else the time to open its port 80. Only public
/// addresses, and the NAT helper only on its usual port: a directory can't
/// aim every launcher's packets at something else.
async fn ping(host: String, nat_port: Option<u16>) -> Ping {
    let ms = |t: std::time::Instant| u32::try_from(t.elapsed().as_millis()).unwrap_or(u32::MAX);
    let Some(ip) = tokio::net::lookup_host((host.as_str(), setup::CONFIG_PORT))
        .await
        .ok()
        .and_then(|addrs| addrs.map(|a| a.ip()).find(std::net::IpAddr::is_ipv4))
    else {
        return Ping::NoAnswer;
    };
    if !setup::net::is_public(ip) {
        return Ping::Private;
    }
    if nat_port == Some(setup::NAT_PORT) {
        let started = std::time::Instant::now();
        if tokio::time::timeout(std::time::Duration::from_secs(2), nat::probe_once(&ip.to_string(), setup::NAT_PORT))
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return Ping::Ms(ms(started));
        }
    }
    let started = std::time::Instant::now();
    match tokio::time::timeout(std::time::Duration::from_secs(2), tokio::net::TcpStream::connect((ip, setup::CONFIG_PORT))).await {
        Ok(Ok(_)) => Ping::Ms(ms(started)),
        _ => Ping::NoAnswer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RL: every relay that answered goes in one batch, the one picked marked.
    #[test]
    fn the_relay_report_has_every_relay_that_answered_with_one_picked() {
        let relay = crate::relays::Picked {
            id: "tqzfwr7a4dhc67lp".into(),
            host: "de1.example".into(),
            port: 13000,
            name: "de1".into(),
            ms: 21,
            ranges: vec![],
            pings: vec!["tqzfwr7a4dhc67lp:21".into(), "qzydgaemomioqsyb:290".into(), "bad".into()],
        };
        let body = relay_pings_body(&relay, "0123456789abcdef").unwrap();
        assert_eq!(body["batch"], "0123456789abcdef");
        let list = body["pings"].as_array().unwrap();
        assert_eq!(list.len(), 2, "{body}");
        assert_eq!(list[0], serde_json::json!({ "server": "tqzfwr7a4dhc67lp", "ms": 21, "picked": true }));
        assert_eq!(list[1]["picked"], false);
        assert!(
            relay_pings_body(&crate::relays::Picked { pings: vec![], ..relay }, "x").is_none(),
            "none answered: nothing sent"
        );
    }

    /// The community network typed by the name players know (its matchmaking server's) or its
    /// coordinator's old ones is its coordinator: that's what answers as a network.
    #[test]
    fn the_community_network_typed_is_its_coordinator() {
        for typed in [
            "https://scbl.jdevwebb.net",
            "https://SCBL.jdevwebb.net/",
            "https://play.scbl.jdevwebb.net",
            "https://scbl-coord.jdevwebb.net",
        ] {
            assert_eq!(network_url(typed), setup::directory::COMMUNITY, "{typed}");
        }
        assert_eq!(network_url("https://play.example.org"), "https://play.example.org", "another network stays as typed");
    }

    /// The launcher salts the hardware hashes for a server as the game does from uplay.toml:
    /// by the id the server gave, else by its host name.
    #[test]
    fn hardware_is_salted_for_each_server_as_the_game_salts_it() {
        let eu: url::Url = "https://eu.salt-test.example/".parse().unwrap();
        assert_eq!(hardware_salt(eu.as_str()), "host:eu.salt-test.example", "nothing heard yet: the host");
        let mut cfg = setup::config::Config::default();
        cfg.profiles.push(setup::config::Profile {
            name: "EU".into(),
            server: "eu.salt-test.example".into(),
            api_server_url: Some(eu.clone()),
            server_id: Some("6jjuqf7i6cbxxcss".into()),
            ..Default::default()
        });
        note_server_ids(&cfg);
        assert_eq!(hardware_salt("https://EU.salt-test.example:443/"), "id:6jjuqf7i6cbxxcss@eu.salt-test.example");
        let profile = cfg.profiles[0].clone();
        cfg.apply_profile(&profile);
        assert_eq!(hardware_salt(eu.as_str()), cfg.hook_config.hardware_salt(), "the game's salt");
        note_server_id(&"http://na.salt-test.example:50051".parse().unwrap(), Some("q2m4x8c1v9b7n3zz"));
        if !found_hardware().kinds().is_empty() {
            assert_ne!(hardware(eu.as_str()), hardware("http://na.salt-test.example:50051/"));
        }
        // A server that gives no id now: its host again.
        note_server_id(&eu, None);
        assert_eq!(hardware_salt(eu.as_str()), "host:eu.salt-test.example");
    }
}
