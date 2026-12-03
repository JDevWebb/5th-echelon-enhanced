//! The server directory a coordinator keeps (`GET /v1/servers`): community
//! servers that share friends, with how many players are on each. The
//! launcher measures its ping to each and suggests the best.
//!
//! The last list each directory gave is kept (`directory-cache.json` in the
//! launcher's folder), and the community's servers are built in: when the
//! directory doesn't answer, players still get its servers to choose from.

use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

/// The community network's coordinator, the launcher's directory unless the
/// player chose another. Its own name from 0.5.0: `scbl.jdevwebb.net` is the network's
/// matchmaking server now, the one server every player signs in to.
pub const COMMUNITY: &str = "https://scbl-coord.jdevwebb.net";
/// Its name from 0.4.5 to 0.4.7, behind Cloudflare: the matchmaking server's from 0.5.0 (DNS only,
/// for the game's traffic). Launchers that saved it move to [`COMMUNITY`].
pub const COMMUNITY_PREVIOUS: &str = "https://scbl.jdevwebb.net";
/// Its name until 0.4.5, two levels deep, so Cloudflare couldn't stand in front of it (and fail
/// it over). Still the same network: launchers that saved it move to [`COMMUNITY`], and the
/// coordinator answers to both while older launchers update.
pub const COMMUNITY_OLD: &str = "https://play.scbl.jdevwebb.net";
/// The community network's address as players know it: its matchmaking server's. The launcher
/// shows the network by it, never by its coordinator's own name.
pub const COMMUNITY_ADDRESS: &str = "scbl.jdevwebb.net";
/// The file, in the launcher's folder, keeping each directory's last list.
pub const CACHE_FILE: &str = "directory-cache.json";
/// The most directories kept in the cache.
const MAX_CACHED: usize = 8;

/// One server in the directory.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Listing {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub region: String,
    /// What players type to join (a host name or address).
    pub host: String,
    /// The other names the coordinator recorded as this server's (coordinators from 0.5.0):
    /// the matchmaking server's record among them, which launchers of a server that moved
    /// follow to.
    #[serde(default, deserialize_with = "names", skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<String>,
    #[serde(default)]
    pub ports: Option<crate::server_info::Ports>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub players_online: u32,
    #[serde(default)]
    pub players_total: u32,
    /// "everyone" or "mutual".
    #[serde(default)]
    pub friends_mode: String,
    /// Maintenance booked on it: the next few windows, by start (older coordinators
    /// don't say).
    #[serde(default, deserialize_with = "windows", skip_serializing_if = "Vec::is_empty")]
    pub maintenance: Vec<Window>,
    /// What's being played there (servers from 0.4.4 say): public matches by mode, map and
    /// players, private matches and lobbies counted.
    #[serde(default, deserialize_with = "playing", skip_serializing_if = "Option::is_none")]
    pub playing: Option<server_api::playing::Playing>,
}

/// A server's other names, bounded (a server holds at most a few); anything else is let go
/// rather than losing the server.
fn names<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value::<Vec<String>>(v)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| n.len() <= 253)
        .take(32)
        .collect())
}

/// A server's `playing`, bounded; anything that doesn't read as one is let go rather than
/// losing the server.
fn playing<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<server_api::playing::Playing>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value::<server_api::playing::Playing>(v).ok().map(server_api::playing::Playing::checked))
}

/// A time a server (or the whole network) is booked to be down, from `start` to `end`
/// (Unix seconds), with a word for players. A notice only: nothing is stopped by it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Window {
    pub start: i64,
    pub end: i64,
    #[serde(default)]
    pub note: String,
    /// For installing a release: the server restarts with it, early in the window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub update: bool,
    /// Only testers may play while it's under way (0.5.2): the server refuses everyone else.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
}

/// The most windows read for a server.
const MAX_WINDOWS: usize = 3;
/// The longest window believed (admins book up to a day).
const MAX_WINDOW: i64 = 2 * DAY;

impl Window {
    /// The window as read, if it makes sense: its note on one line and cut.
    fn checked(self) -> Option<Self> {
        (self.start > 0 && self.end > self.start && self.end - self.start <= MAX_WINDOW).then(|| Self {
            note: hooks_config::text::clip(&self.note, 100),
            ..self
        })
    }
}

/// A server's windows: those that read as one, by start, at most [`MAX_WINDOWS`]. Anything
/// else in the field is let go rather than losing the server.
fn windows<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Window>, D::Error> {
    let list = match serde_json::Value::deserialize(d)? {
        serde_json::Value::Array(list) => list,
        _ => return Ok(Vec::new()),
    };
    let mut windows: Vec<Window> = list.into_iter().filter_map(|v| serde_json::from_value::<Window>(v).ok()?.checked()).collect();
    windows.sort_by_key(|w| (w.start, w.end));
    windows.truncate(MAX_WINDOWS);
    Ok(windows)
}

/// The network's own window (its coordinator: friends across servers, the directory, new
/// names), from the directory's answer.
pub fn parse_network_maintenance(json: &str) -> Option<Window> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    serde_json::from_value::<Window>(v.get("network_maintenance")?.clone()).ok()?.checked()
}

/// How long after a window's end it's kept, for a server that isn't back.
pub const ENDED_KEPT: i64 = 12 * 3600;

/// Keeps the windows `previous` listed that have ended since (within [`ENDED_KEPT`]) on
/// the same servers in `servers`: the directory stops listing a window when it ends, but
/// a server that isn't back by then is overrunning it. A window gone before its end was
/// cancelled, and stays gone.
pub fn carry_ended(previous: &[Listing], servers: &mut [Listing], now: i64) {
    for server in servers.iter_mut() {
        let Some(before) = previous.iter().find(|p| p.host.eq_ignore_ascii_case(&server.host)) else {
            continue;
        };
        for w in before.maintenance.iter().rev() {
            if w.end <= now && now - w.end < ENDED_KEPT && !server.maintenance.contains(w) {
                server.maintenance.insert(0, w.clone());
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct Directory {
    servers: Vec<serde_json::Value>,
}

/// The most servers read from a directory.
pub const MAX_SERVERS: usize = 200;
/// The largest directory answer read, in bytes.
pub const MAX_BYTES: usize = 1024 * 1024;
/// Names and regions longer than this are cut.
const MAX_TEXT: usize = 64;

/// The directory from the coordinator's answer: at most [`MAX_SERVERS`],
/// skipping entries that don't parse or whose host isn't a public server
/// address (a directory must not point launchers at their own network).
pub fn parse(json: &str) -> anyhow::Result<Vec<Listing>> {
    let servers = serde_json::from_str::<Directory>(json)?.servers;
    Ok(servers
        .into_iter()
        .filter_map(|v| serde_json::from_value::<Listing>(v).ok())
        .filter(|l| listable_host(&l.host))
        .map(|mut l| {
            l.name = clean(&l.name);
            l.region = clean(&l.region);
            l
        })
        .take(MAX_SERVERS)
        .collect())
}

/// A NAT helper and relay on the network (global matchmaking): a member's own, or a relay-only
/// one. The launcher pings them and has the game use the nearest (`nat_host`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Helper {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub region: String,
    /// The member's host name, when it has one: what the game is told to use.
    #[serde(default)]
    pub host: String,
    /// "game" (a server players play on, with its own helper) or "relay" (a helper alone).
    #[serde(default)]
    pub role: String,
    /// The helper's address, and relayed players' addresses (with a port from `ports`).
    pub ip: std::net::Ipv4Addr,
    pub port: u16,
    pub ports: (u16, u16),
}

/// The most helpers read from a directory.
pub const MAX_HELPERS: usize = 64;

#[derive(Debug, Deserialize)]
struct Helpers {
    #[serde(default)]
    helpers: Vec<serde_json::Value>,
}

/// The network's helpers from the coordinator's answer (coordinators from 0.5.0 list them): at
/// most [`MAX_HELPERS`], skipping any that don't parse or aren't on a public address.
pub fn parse_helpers(json: &str) -> Vec<Helper> {
    let helpers = match serde_json::from_str::<Helpers>(json) {
        Ok(Helpers { helpers }) => helpers,
        Err(_) => return Vec::new(),
    };
    helpers
        .into_iter()
        .filter_map(|v| serde_json::from_value::<Helper>(v).ok())
        .filter(|h| crate::net::is_public(std::net::IpAddr::V4(h.ip)) && h.port > 0 && h.ports.0 > 0 && h.ports.0 <= h.ports.1)
        .filter(|h| h.host.is_empty() || listable_host(&h.host))
        .map(|mut h| {
            h.name = clean(&h.name);
            h.region = clean(&h.region);
            h
        })
        .take(MAX_HELPERS)
        .collect()
}

/// Where the game reaches `helper`: its host name when it has one, else its address.
pub fn helper_host(helper: &Helper) -> String {
    if helper.host.is_empty() {
        helper.ip.to_string()
    } else {
        helper.host.clone()
    }
}

/// An urgent notice to every player (0.5.2's U): what the network's admins know of now ("we're
/// looking into connection problems", "a hotfix is coming"), shown above Play while it's live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrgentNotice {
    pub id: i64,
    pub text: String,
    /// "info", "issue" or "fixed".
    pub kind: &'static str,
    pub posted: i64,
    /// Changes with each edit: a notice the player closed shows again when it's changed.
    pub version: i64,
}

impl UrgentNotice {
    /// What the player's closing it is kept as.
    pub fn key(&self) -> String {
        format!("{}:{}", self.id, self.version)
    }
}

/// The most notices shown, and the longest text taken.
const MAX_NOTICES: usize = 3;
const MAX_NOTICE_TEXT: usize = 200;

/// The urgent notices in a directory's answer (none from a coordinator before 0.5.2).
pub fn parse_notices(json: &str) -> Vec<UrgentNotice> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return Vec::new() };
    v.get("notices")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|n| {
            let text: String = n["text"].as_str()?.chars().filter(|c| !c.is_control()).take(MAX_NOTICE_TEXT).collect();
            let kind = match n["kind"].as_str()? {
                "issue" => "issue",
                "fixed" => "fixed",
                _ => "info",
            };
            let posted = n["posted"].as_i64()?;
            let id = n["id"].as_i64()?;
            (!text.trim().is_empty()).then(|| UrgentNotice {
                id,
                text: text.trim().to_string(),
                kind,
                posted,
                version: n["version"].as_i64().unwrap_or(posted),
            })
        })
        .take(MAX_NOTICES)
        .collect()
}

/// A release going out to the network's servers, as the directory says while it lasts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rollout {
    pub release: String,
    pub stage: Stage,
    /// When the stage began (Unix seconds).
    pub stage_started: i64,
    /// The server it's tried on first (its id).
    pub canary: Option<String>,
    /// How long the first server must run it fine before the rest update (seconds).
    pub healthy_for: i64,
    /// How long into the last stage a server with players on is updated anyway (seconds);
    /// 0 in update windows.
    pub quiet_wait: i64,
    /// Going out in update windows booked ahead (coordinators from 0.4.4): each server
    /// updates at the start of its window, players on or not.
    pub windows: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// The first server is installing it.
    Canary,
    /// The first server runs it, and must keep running fine for `healthy_for`.
    Verifying,
    /// Every other server updates, as soon as nobody is playing on it.
    Rolling,
}

/// The rollout in a directory's answer, if one is going out (and it reads as one).
pub fn parse_rollout(json: &str) -> Option<Rollout> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let r = v.get("rollout")?;
    let release = r["release"]
        .as_str()
        .filter(|t| !t.is_empty() && t.len() <= 32 && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')))?;
    let stage = match r["stage"].as_str()? {
        "canary" => Stage::Canary,
        "verifying" => Stage::Verifying,
        "rolling" => Stage::Rolling,
        _ => return None,
    };
    let within = |key: &str, max: i64| r[key].as_i64().filter(|n| (0..=max).contains(n));
    Some(Rollout {
        release: release.to_string(),
        stage,
        stage_started: within("stage_started", i64::MAX).filter(|t| *t > 0)?,
        canary: r["canary"].as_str().map(|c| clean(c)).filter(|c| !c.is_empty()),
        healthy_for: within("healthy_for", DAY)?,
        quiet_wait: within("quiet_wait", 7 * DAY)?,
        windows: r["windows"].as_bool().unwrap_or(false),
    })
}

const DAY: i64 = 86_400;

/// Whether `host` may be offered to players by a server or a directory: a
/// host name, or an address on the internet (never this PC or its network).
/// A name that resolves into a private network is caught when it's used
/// (the launcher checks the address it resolved to).
pub fn listable_host(host: &str) -> bool {
    crate::net::valid_host(host)
        && host
            .parse::<std::net::IpAddr>()
            .map_or(host != "localhost" && !host.ends_with(".localhost"), crate::net::is_public)
}

/// One line, no characters that turn the text around it (see `hooks_config::text`).
fn clean(text: &str) -> String {
    hooks_config::text::clip(text, MAX_TEXT)
}

/// Whether `coordinator` can be used as a directory: an `https://` address
/// with a host, so nobody on the way can change the list.
pub fn valid_coordinator(coordinator: &str) -> bool {
    url::Url::parse(coordinator.trim()).is_ok_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| !h.is_empty()) && u.username().is_empty() && u.password().is_none())
}

/// The directory's address on a coordinator.
pub fn url(coordinator: &str) -> String {
    format!("{}/v1/servers", coordinator.trim().trim_end_matches('/'))
}

/// The server to suggest: the lowest ping, then the most players online.
/// Servers that didn't answer (`None`) only if none did. Pings within 15 ms
/// count as the same, so a busier server nearby wins over an empty one a
/// hair closer.
pub fn best(servers: &[(Listing, Option<u32>)]) -> Option<usize> {
    let fastest = servers.iter().filter_map(|(_, ping)| *ping).min();
    let pick = |(i, (listing, ping)): (usize, &(Listing, Option<u32>))| -> Option<(u32, std::cmp::Reverse<u32>, usize)> {
        match (fastest, ping) {
            (Some(f), Some(p)) if *p <= f + 15 => Some((0, std::cmp::Reverse(listing.players_online), i)),
            (Some(_), _) => None,
            (None, _) => Some((1, std::cmp::Reverse(listing.players_online), i)),
        }
    };
    servers.iter().enumerate().filter_map(pick).min().map(|(_, _, i)| i)
}

/// The community's servers, built in for when its directory doesn't answer
/// (none for any other directory).
pub fn built_in(coordinator: &str) -> Vec<Listing> {
    if !same_directory(coordinator, COMMUNITY) {
        return Vec::new();
    }
    let ports = crate::server_info::Ports {
        api: 80,
        login: 21126,
        nat: Some(21128),
        api_tls: Some(443),
        secure: None,
        tunnel: false,
    };
    // One server since 0.5.0 (global matchmaking): every player signs in to the matchmaking
    // server, by its record, and plays through the relay nearest them.
    [("gbkmhlwthml6pggn", "5th Echelon Community", "Beauharnois, Canada", COMMUNITY_ADDRESS)]
        .into_iter()
        .map(|(id, name, region, host)| Listing {
            id: id.into(),
            name: name.into(),
            region: region.into(),
            host: host.into(),
            also: Vec::new(),
            ports: Some(ports),
            version: String::new(),
            players_online: 0,
            players_total: 0,
            friends_mode: "mutual".into(),
            maintenance: Vec::new(),
            playing: None,
        })
        .collect()
}

/// A directory's address as compared: trimmed, without a trailing `/`, lower case, and the
/// community network's old name taken for its new one.
fn directory_key(url: &str) -> String {
    let key = |u: &str| u.trim().trim_end_matches('/').to_ascii_lowercase();
    let k = key(url);
    if k == key(COMMUNITY_OLD) || k == key(COMMUNITY_PREVIOUS) {
        key(COMMUNITY)
    } else {
        k
    }
}

/// Whether two directory addresses are the same directory (the community network's old and new
/// names included).
pub fn same_directory(a: &str, b: &str) -> bool {
    directory_key(a) == directory_key(b)
}

/// The coordinator standing in for the community network's in a test build (feature
/// `test-community`: FE_TEST_COMMUNITY when built, e.g. the rehearsal's); none in a release.
#[cfg(feature = "test-community")]
const TEST_COMMUNITY: Option<&str> = option_env!("FE_TEST_COMMUNITY");
#[cfg(not(feature = "test-community"))]
const TEST_COMMUNITY: Option<&str> = None;

/// The community network's coordinator: [`COMMUNITY`], or in a test build the one standing in
/// for it. Support and the roadmap are its.
pub fn community() -> &'static str {
    TEST_COMMUNITY.filter(|t| !t.trim().is_empty()).unwrap_or(COMMUNITY)
}

/// Whether `url` is the community network's directory, by either of its names (or, in a test
/// build, the coordinator standing in for it).
pub fn is_community(url: &str) -> bool {
    same_directory(url, COMMUNITY) || TEST_COMMUNITY.is_some_and(|t| !t.trim().is_empty() && same_directory(url, t))
}

/// One directory's last list, as kept in [`CACHE_FILE`].
#[derive(Debug, Clone, Deserialize, Serialize)]
struct Cached {
    directory: String,
    /// Unix seconds.
    saved_at: i64,
    servers: Vec<Listing>,
    /// The network's own window then, so it's still known while the coordinator is down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network_maintenance: Option<Window>,
}

fn read_cache(dir: &Path) -> Vec<Cached> {
    std::fs::read(dir.join(CACHE_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<Cached>>(&b).ok())
        .unwrap_or_default()
}

/// Keeps `servers` as `coordinator`'s last list (players online and all, as they were
/// then), with the network's own maintenance window.
pub fn save_cache(dir: &Path, coordinator: &str, servers: &[Listing], network: Option<&Window>, now: i64) {
    let mut cache = read_cache(dir);
    cache.retain(|c| !same_directory(&c.directory, coordinator));
    cache.insert(
        0,
        Cached {
            directory: coordinator.trim().trim_end_matches('/').to_string(),
            saved_at: now,
            servers: servers.iter().take(MAX_SERVERS).cloned().collect(),
            network_maintenance: network.cloned(),
        },
    );
    cache.truncate(MAX_CACHED);
    if let Ok(json) = serde_json::to_vec(&cache) {
        let _ = std::fs::create_dir_all(dir);
        let _ = crate::write_atomic(&dir.join(CACHE_FILE), &json);
    }
}

/// `coordinator`'s last list as kept, for its windows: the servers then, and the network's
/// own window.
pub fn cached(dir: &Path, coordinator: &str) -> Option<(Vec<Listing>, Option<Window>)> {
    read_cache(dir)
        .into_iter()
        .find(|c| same_directory(&c.directory, coordinator))
        .map(|c| (c.servers, c.network_maintenance))
}

/// The servers to offer when `coordinator` doesn't answer: its last list, else the
/// built-in one, with a note to show the player. None when there's neither.
pub fn fallback(dir: Option<&Path>, coordinator: &str, now: i64) -> Option<(Vec<Listing>, String)> {
    let cached = dir.and_then(|d| read_cache(d).into_iter().find(|c| same_directory(&c.directory, coordinator)));
    // The community network's list from before global matchmaking (several game servers, no
    // matchmaking server) is never offered again: its locations aren't what a player picks now.
    let community = same_directory(coordinator, COMMUNITY);
    let cached = cached.filter(|c| !community || c.servers.iter().any(|l| l.host.eq_ignore_ascii_case(COMMUNITY_ADDRESS)));
    if let Some(c) = cached.filter(|c| !c.servers.is_empty()) {
        // Players online then isn't players online now, nor what they played.
        let servers = c
            .servers
            .into_iter()
            .filter(|l| listable_host(&l.host))
            .map(|l| Listing {
                players_online: 0,
                playing: None,
                ..l
            })
            .collect();
        return Some((
            servers,
            format!("The server directory didn't answer, so these are the servers it listed {}.", ago(now - c.saved_at)),
        ));
    }
    let built_in = built_in(coordinator);
    (!built_in.is_empty()).then(|| {
        (
            built_in,
            "The server directory didn't answer, so these are the community servers the launcher knows.".to_string(),
        )
    })
}

/// Whether `coordinator` is a directory known here (built in, or listed before), so an
/// address that doesn't answer as one is still taken for a network.
pub fn known_network(dir: Option<&Path>, coordinator: &str) -> bool {
    !built_in(coordinator).is_empty() || dir.is_some_and(|d| read_cache(d).iter().any(|c| same_directory(&c.directory, coordinator)))
}

/// How long ago, `secs` seconds back: "within the last hour", "5 hours ago", "3 days ago".
pub fn ago(secs: i64) -> String {
    match secs.max(0) {
        s if s < 3600 => "within the last hour".into(),
        s if s < 2 * 86_400 => format!("{} hours ago", s / 3600),
        s => format!("{} days ago", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    /// The network's helpers as a coordinator lists them: kept when on a public address with a
    /// sane port range, the game told the member's host name (else its address).
    #[test]
    fn helpers_are_read_from_the_directory() {
        let json = r#"{"servers": [], "helpers": [
            {"id": "na1", "name": "North America", "region": "Canada", "host": "na1.example.net", "role": "game", "ip": "1.2.3.4", "port": 21128, "ports": [40000, 40999]},
            {"id": "syd", "name": "Sydney relay", "role": "relay", "ip": "5.6.7.8", "port": 21128, "ports": [40000, 40999]},
            {"id": "lan", "role": "relay", "ip": "192.168.1.20", "port": 21128, "ports": [40000, 40999]},
            {"id": "upside-down", "role": "relay", "ip": "9.9.9.9", "port": 21128, "ports": [40999, 40000]},
            {"id": "local-name", "host": "localhost", "role": "relay", "ip": "9.9.9.10", "port": 21128, "ports": [40000, 40999]},
            {"id": "no-ip", "role": "relay", "port": 21128, "ports": [40000, 40999]}
        ]}"#;
        let helpers = parse_helpers(json);
        let ids: Vec<&str> = helpers.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, ["na1", "syd"]);
        assert_eq!(helper_host(&helpers[0]), "na1.example.net");
        assert_eq!(helper_host(&helpers[1]), "5.6.7.8");
        assert!(parse_helpers(r#"{"servers": []}"#).is_empty(), "a coordinator before 0.5.0 lists none");
    }

    use super::*;

    #[test]
    fn rollouts_read_from_the_directory() {
        let json = r#"{"servers":[],"rollout":{"release":"0.4.2","stage":"verifying","stage_started":1791189000,"canary":"eu","healthy_for":600,"quiet_wait":7200}}"#;
        assert_eq!(
            parse_rollout(json),
            Some(Rollout {
                release: "0.4.2".into(),
                stage: Stage::Verifying,
                stage_started: 1_791_189_000,
                canary: Some("eu".into()),
                healthy_for: 600,
                quiet_wait: 7200,
                windows: false,
            })
        );
        assert_eq!(parse_rollout(r#"{"servers":[]}"#), None, "nothing going out");
        for bad in [
            r#"{"rollout":{"release":"0.4.2","stage":"done","stage_started":1,"healthy_for":600,"quiet_wait":7200}}"#,
            r#"{"rollout":{"release":"<b>","stage":"rolling","stage_started":1,"healthy_for":600,"quiet_wait":7200}}"#,
            r#"{"rollout":{"release":"0.4.2","stage":"rolling","stage_started":1,"healthy_for":-1,"quiet_wait":7200}}"#,
            r#"{"rollout":{"release":"0.4.2","stage":"rolling","stage_started":"soon","healthy_for":600,"quiet_wait":7200}}"#,
        ] {
            assert_eq!(parse_rollout(bad), None, "{bad}");
        }
    }

    fn listing(name: &str, players: u32) -> Listing {
        Listing {
            id: name.into(),
            name: name.into(),
            region: String::new(),
            host: format!("{name}.example.com"),
            also: Vec::new(),
            ports: None,
            version: String::new(),
            players_online: players,
            players_total: 0,
            friends_mode: String::new(),
            maintenance: Vec::new(),
            playing: None,
        }
    }

    #[test]
    fn maintenance_read_from_the_directory() {
        let json = r#"{"servers":[
            {"id":"a","name":"A","host":"a.example.com","maintenance":[
                {"start":1791273600,"end":1791277200,"note":"Moving\nto a faster machine"},
                {"start":1791270000,"end":1791273600},
                {"start":1791280000,"end":1791270000,"note":"ends before it starts"},
                {"start":"soon","end":1791277200}]},
            {"id":"b","name":"B","host":"b.example.com","maintenance":"tonight"},
            {"id":"c","name":"C","host":"c.example.com"}],
            "network_maintenance":{"start":1791270000,"end":1791273600,"note":"New coordinator"}}"#;
        let list = parse(json).unwrap();
        assert_eq!(list.len(), 3, "a field that doesn't read loses only the field");
        let windows = &list[0].maintenance;
        assert_eq!(windows.len(), 2);
        assert_eq!((windows[0].start, windows[0].note.as_str()), (1_791_270_000, ""), "by start");
        assert_eq!(windows[1].note, "Movingto a faster machine", "one line");
        assert!(list[1].maintenance.is_empty() && list[2].maintenance.is_empty());
        assert_eq!(parse_network_maintenance(json).map(|w| w.note), Some("New coordinator".into()));
        assert_eq!(parse_network_maintenance(r#"{"servers":[]}"#), None);
        let n = parse_notices(
            r#"{"servers":[],"notices":[{"id":4,"text":"We're on it\n","kind":"issue","posted":10,"version":12},{"id":5,"text":" ","kind":"info","posted":1},{"id":6,"text":"Hotfix tonight","kind":"odd","posted":2}]}"#,
        );
        assert_eq!(n.len(), 2, "an empty one is left out: {n:?}");
        assert_eq!((n[0].text.as_str(), n[0].kind, n[0].key().as_str()), ("We're on it", "issue", "4:12"));
        assert_eq!((n[1].kind, n[1].version), ("info", 2), "an unknown kind is news; no version: its post time");
        assert!(parse_notices(r#"{"servers":[]}"#).is_empty());
        // Kept in the cache with the list, and the network's window beside it.
        let dir = std::env::temp_dir().join(format!("fe-dir-windows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let network = parse_network_maintenance(json);
        save_cache(&dir, COMMUNITY, &list, network.as_ref(), 1000);
        let (servers, kept) = cached(&dir, COMMUNITY).unwrap();
        assert_eq!((servers[0].maintenance.len(), kept), (2, network));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ended_windows_stay_for_a_server_not_back() {
        let window = |start: i64, end: i64| Window {
            start,
            end,
            note: String::new(),
            update: false,
            closed: false,
        };
        let mut before = listing("a", 0);
        before.maintenance = vec![window(1000, 2000), window(5000, 6000), window(9000, 9500)];
        let mut now_listed = vec![listing("a", 0), listing("b", 0)];
        now_listed[0].maintenance = vec![window(9000, 9500)];
        // At 7000: the first two ended (the directory no longer lists them); the third is
        // listed still.
        carry_ended(std::slice::from_ref(&before), &mut now_listed, 7000);
        assert_eq!(now_listed[0].maintenance, [window(1000, 2000), window(5000, 6000), window(9000, 9500)]);
        assert!(now_listed[1].maintenance.is_empty());
        // Not long after it ended: kept. Cancelled before its end: gone.
        let mut later = vec![listing("a", 0)];
        carry_ended(std::slice::from_ref(&before), &mut later, 2000 + ENDED_KEPT);
        assert_eq!(later[0].maintenance, [window(5000, 6000), window(9000, 9500)]);
        let mut cancelled = vec![listing("a", 0)];
        carry_ended(std::slice::from_ref(&before), &mut cancelled, 9200);
        assert_eq!(cancelled[0].maintenance, [window(1000, 2000), window(5000, 6000)]);
    }

    #[test]
    fn the_community_networks_old_name_is_the_same_directory() {
        assert!(is_community(COMMUNITY) && is_community(COMMUNITY_OLD) && is_community(COMMUNITY_PREVIOUS));
        assert!(same_directory("https://scbl.jdevwebb.net/", COMMUNITY), "its name until 0.5.0");
        assert!(is_community("HTTPS://play.scbl.jdevwebb.net/ "));
        assert!(same_directory(COMMUNITY_OLD, COMMUNITY));
        assert!(!is_community("https://scbl.example.net") && !same_directory("https://a.example", COMMUNITY));
        // A release has no stand-in: the community's own coordinator only.
        #[cfg(not(feature = "test-community"))]
        assert_eq!(community(), COMMUNITY);
        assert!(built_in("https://test.scbl.jdevwebb.net").is_empty(), "never the community's servers for another directory");
        assert!(!built_in(COMMUNITY_OLD).is_empty());
        // A list kept under the old name is the community's under the new one, and replaced
        // by the new name's, not kept beside it.
        let dir = std::env::temp_dir().join(format!("fe-dir-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        save_cache(&dir, COMMUNITY_OLD, &[listing("old", 3)], None, 1000);
        assert_eq!(cached(&dir, COMMUNITY).map(|(s, _)| s[0].id.clone()), Some("old".to_string()));
        assert!(known_network(Some(&dir), COMMUNITY));
        save_cache(&dir, COMMUNITY, &[listing("new", 3)], None, 2000);
        assert_eq!(read_cache(&dir).len(), 1);
        assert_eq!(cached(&dir, COMMUNITY_OLD).map(|(s, _)| s[0].id.clone()), Some("new".to_string()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_that_doesnt_answer_falls_back_to_its_last_list_then_the_built_in_one() {
        let dir = std::env::temp_dir().join(format!("fe-dir-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // The community's servers are built in; another directory's aren't.
        let (servers, note) = fallback(Some(&dir), "https://play.scbl.jdevwebb.net/", 1000).unwrap();
        assert_eq!(
            servers.iter().map(|l| l.host.as_str()).collect::<Vec<_>>(),
            ["scbl.jdevwebb.net"],
            "the matchmaking server alone"
        );
        assert!(servers.iter().all(|l| listable_host(&l.host) && l.ports.is_some()));
        assert!(note.contains("launcher knows"), "{note}");
        assert!(fallback(Some(&dir), "https://other.example.com", 1000).is_none());
        assert!(known_network(None, COMMUNITY) && !known_network(Some(&dir), "https://other.example.com"));
        // A list it gave is kept, and comes back (without the players online then).
        save_cache(&dir, "https://other.example.com", &[listing("kiwi", 7)], None, 1000);
        let (servers, note) = fallback(Some(&dir), "https://OTHER.example.com/", 1000 + 3 * 3600).unwrap();
        assert_eq!((servers[0].host.as_str(), servers[0].players_online), ("kiwi.example.com", 0));
        assert!(note.contains("3 hours ago"), "{note}");
        assert!(known_network(Some(&dir), "https://other.example.com"));
        // The community's own last list wins over the built-in one when it has the matchmaking
        // server; one from before global matchmaking (game servers only) is never offered again.
        save_cache(&dir, COMMUNITY, &[listing("eu9", 1)], None, 1000);
        assert_eq!(fallback(Some(&dir), COMMUNITY, 1000).unwrap().0[0].host, COMMUNITY_ADDRESS, "the old list is skipped");
        let mut mm = listing("mm", 1);
        mm.host = COMMUNITY_ADDRESS.into();
        save_cache(&dir, COMMUNITY, &[mm, listing("eu9", 1)], None, 1000);
        assert_eq!(fallback(Some(&dir), COMMUNITY, 1000).unwrap().0.len(), 2, "a list with the matchmaking server is kept");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_the_coordinators_answer() {
        let json = r#"{"servers":[{"id":"a1","name":"Kiwi Ops","region":"Sydney","host":"bl.example.com",
            "ports":{"api":80,"login":21126,"nat":21128},"version":"0.3.0","players_online":12,"players_total":80,
            "friends_mode":"mutual","listed":true,"seen_secs_ago":4}]}"#;
        let list = parse(json).unwrap();
        assert_eq!(list[0].name, "Kiwi Ops");
        assert_eq!(list[0].ports.unwrap().api, 80);
        assert_eq!(url("https://c.example.com/"), "https://c.example.com/v1/servers");
    }

    #[test]
    fn reads_what_is_being_played() {
        let json = r#"{"servers":[
            {"id":"a","name":"A","host":"a.example.com","players_online":4,
             "playing":{"matches":[{"game_mode":8,"kind":"svm","map":100044816,"players":4,"seats":8}],"lobby_players":2}},
            {"id":"b","name":"B","host":"b.example.com","playing":"lots"},
            {"id":"c","name":"C","host":"c.example.com"}]}"#;
        let list = parse(json).unwrap();
        assert_eq!(list.len(), 3, "a server saying something odd is still listed");
        assert_eq!(list[0].playing.as_ref().unwrap().summary(), "SvM Classic 4/8 · 2 in lobbies");
        assert_eq!(list[1].playing, None);
        assert_eq!(list[2].playing, None, "an older server");
    }

    #[test]
    fn skips_bad_and_private_entries() {
        let json = r#"{"servers":[
            {"id":"a","name":"Good","host":"bl.example.com"},
            {"id":"b","name":"LAN","host":"192.168.1.10"},
            {"id":"c","name":"Here","host":"localhost"},
            {"id":"d","name":"Port","host":"bl.example.com:80"},
            {"id":"e","name":42,"host":"x.example.com"},
            {"id":"f","name":"Public IP\u0007\u202e","host":"203.0.114.9"}]}"#;
        let list = parse(json).unwrap();
        let names: Vec<_> = list.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["Good", "Public IP"]);
        let many = format!(r#"{{"servers":[{}]}}"#, vec![r#"{"id":"a","name":"n","host":"a.example.com"}"#; 500].join(","));
        assert_eq!(parse(&many).unwrap().len(), MAX_SERVERS);
    }

    #[test]
    fn directories_need_https() {
        assert!(valid_coordinator("https://c.example.com"));
        assert!(!valid_coordinator("http://c.example.com"));
        assert!(!valid_coordinator("https://user:pw@c.example.com"));
        assert!(!valid_coordinator("c.example.com"));
    }

    #[test]
    fn picks_near_then_busy() {
        let servers = vec![
            (listing("far", 50), Some(180)),
            (listing("near-empty", 0), Some(20)),
            (listing("near-busy", 30), Some(30)),
            (listing("down", 99), None),
        ];
        assert_eq!(best(&servers), Some(2), "within 15 ms, the busier one");
        let servers = vec![(listing("near", 0), Some(20)), (listing("farther", 30), Some(60))];
        assert_eq!(best(&servers), Some(0));
        let servers = vec![(listing("a", 1), None), (listing("b", 5), None)];
        assert_eq!(best(&servers), Some(1), "nobody answered: the busiest");
        assert_eq!(best(&[]), None);
    }

    /// A server's other names (coordinators from 0.5.0), and an answer without them.
    #[test]
    fn reads_a_servers_other_names() {
        let entry = |also: &str| format!(r#"{{"id":"mm","name":"MM","host":"mm.example.net"{also}}}"#);
        let with: Listing = serde_json::from_str(&entry(r#","also":["match.example.net"]"#)).unwrap();
        assert_eq!(with.also, ["match.example.net"]);
        let without: Listing = serde_json::from_str(&entry("")).unwrap();
        assert!(without.also.is_empty());
        let odd: Listing = serde_json::from_str(&entry(r#","also":"match.example.net""#)).unwrap();
        assert!(odd.also.is_empty(), "anything else is let go, not the server");
    }
}
