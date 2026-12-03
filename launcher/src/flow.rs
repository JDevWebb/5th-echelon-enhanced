//! What the Play screen runs in the background: gathering the checklist's
//! facts, the automatic setup, and single fixes. Each works on its own copy
//! of the settings file; the UI reloads it afterwards.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use setup::account;
use setup::config::Config;
use setup::config::Profile;
use setup::diagnose::AccountFact;
use setup::diagnose::Facts;
use setup::game::GameVersion;
use setup::install;
use setup::net;
use setup::save;

use crate::services::Accounts;

/// Whether the hook knows the game executable (it needs the addresses of
/// the functions it patches, per game build).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Support {
    Supported,
    Unsupported(String),
    Unknown(String),
}

pub fn support(game_dir: &Path, version: GameVersion) -> Support {
    match hooks_addresses::get_from_path(&version.full_path(game_dir)) {
        Ok(_) => Support::Supported,
        Err(e @ hooks_addresses::Error::BinaryMismatch(..)) => Support::Unsupported(e.to_string()),
        Err(e) => Support::Unknown(e.to_string()),
    }
}

/// Looks for the addresses in an unsupported executable and saves them next
/// to the game (`5th-echelon-addresses.json`), keeping any found before.
pub fn identify(game_dir: &Path, version: GameVersion) -> anyhow::Result<()> {
    let exe = version.full_path(game_dir);
    let addresses = hooks_addresses::search_patterns(&exe)?;
    let hash = hooks_addresses::hash_file(&exe)?;
    let mut custom = hooks_addresses::load_custom_addresses(game_dir);
    let mut dx9 = custom.remove("blacklist_game.exe").unwrap_or_default();
    let mut dx11 = custom.remove("blacklist_dx11_game.exe").unwrap_or_default();
    match version {
        GameVersion::SplinterCellBlacklistDx9 => dx9.insert(hash, addresses),
        GameVersion::SplinterCellBlacklistDx11 => dx11.insert(hash, addresses),
    };
    hooks_addresses::save_addresses(game_dir, dx9, dx11)?;
    Ok(())
}

/// The longest server name the game takes: the length of the name it came with,
/// `onlineconfigservice.ubi.com`.
const MAX_SERVER_NAME: usize = 27;

/// Everything the checklist needs, gathered off the UI thread.
pub fn gather(game_dir: &Path, cfg: &Config, bundled: Option<&[u8]>) -> (Facts, Support) {
    let mut facts = Facts {
        game_dir: Some(game_dir.to_path_buf()),
        client: bundled.map(|dll| install::client_state(game_dir, dll)),
        ..Facts::default()
    };
    // The client is part of the launcher's release: another version (an older one, as servers
    // refuse those) is replaced at once. It stays as it is while the game has it open.
    // In beta mode the beta's own client is in place (beta.rs): left as it is.
    if crate::beta::client_in_place(game_dir) {
        facts.client = Some(install::ClientState::Installed);
    } else if let (Some(install::ClientState::Different), Some(dll)) = (facts.client, bundled) {
        if install::install(game_dir, dll).is_ok() {
            facts.client = Some(install::ClientState::Installed);
        }
    }
    if let Some(profile) = cfg.current_profile().filter(|p| !p.server.is_empty()) {
        let ip = net::resolve(&profile.server);
        facts.server = Some((profile.server.clone(), ip));
        if let Some(ip) = ip {
            let t = Duration::from_secs(2);
            facts.api_port = Some(profile.api_port());
            facts.unencrypted = profile.unencrypted() && !net::is_local_server(&profile.server, ip);
            // Signing in through the relay (SR): the server is reached there, so that's what's
            // checked (its Caddy answers on the same ports and passes the calls on).
            let reached = crate::network::relay_for(&profile.server).and_then(|relay| net::resolve(&relay)).unwrap_or(ip);
            facts.server_ports = Some((net::port_open(reached, profile.api_port(), t), net::port_open(reached, setup::CONFIG_PORT, t)));
            facts.account = Some(if !profile.has_account() {
                AccountFact::None
            } else {
                let url = profile.api_server_url().to_string();
                let secret = profile.user.secret().unwrap_or_default();
                checked_account(&url, &profile.user.username, &secret, || {
                    let accounts = Accounts::new(url.clone());
                    match account::AccountService::login(&accounts, &profile.user.username, &secret) {
                        Ok(()) => AccountFact::Ok(profile.user.username.clone()),
                        Err(e @ (account::AccountError::WrongPassword | account::AccountError::NotFound)) => AccountFact::Refused(e.to_string()),
                        Err(account::AccountError::Outdated(why)) => AccountFact::Outdated(why),
                        Err(account::AccountError::Banned(why)) => AccountFact::Banned(why),
                        Err(e) => AccountFact::Unknown(e.to_string()),
                    }
                })
            });
            let adapters = net::adapters();
            facts.route_adapter = net::adapter_for_server(ip, &adapters);
            facts.route_ip = net::local_ip_towards(ip);
            facts.pinned = cfg.hook_config.networking.adapter.clone();
            facts.pinned_ip = facts.pinned.as_deref().and_then(|p| net::adapter_ip(p, &adapters));
            facts.require_adapter = cfg.hook_config.networking.require_adapter;
        }
    }
    // The connection test: once per launch, and soon again while it fails. The server's API is
    // asked only where the game reaches it directly over HTTPS (through its relay it doesn't).
    let server_url = cfg
        .current_profile()
        .filter(|p| !p.server.is_empty() && !p.unencrypted() && crate::network::relay_for(&p.server).is_none())
        .map(|p| p.api_server_url().to_string());
    facts.link = crate::connection::test(crate::prefs::Prefs::directory().as_deref(), server_url.as_deref());
    facts.save = save::save_path(&cfg.hook_config.save, game_dir).map(|p| save::check(&p));
    facts.log = setup::diagnose::read_log(game_dir);
    facts.data = Some(setup::diagnose::read_data(game_dir));
    // A Steam copy started with -offline (its launch options in Steam) never goes online.
    facts.steam_offline = setup::launch::steam_copy(game_dir).then(setup::game::steam_offline_options).flatten();
    facts.wine = wine_facts(game_dir);
    let version = setup::game::pick_version(game_dir, cfg.default_game).unwrap_or(cfg.default_game);
    (facts, support(game_dir, version))
}

/// How long an account check holds. The checklist refreshes every 30 s, and
/// signing in each time cost the server a password hash per player per
/// refresh (and a refused one counts towards its lockout).
const ACCOUNT_CHECK_HOLDS: Duration = Duration::from_secs(10 * 60);

/// The last account check: the server, name and a hash of the password it
/// was made with, when, and what it found.
static LAST_ACCOUNT_CHECK: Mutex<Option<(String, Instant, AccountFact)>> = Mutex::new(None);

/// Forgets the last account check, so the next one signs in: after a setup,
/// which may have made or changed the account.
pub fn forget_account_check() {
    crate::connection::forget();
    *LAST_ACCOUNT_CHECK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// A closed maintenance window started at `start` (Unix seconds; `now` is now): an account check
/// made before it is dropped, so the next refresh signs in and, refused for the window, blocks
/// Play at once (0.5.5's M2), not up to [`ACCOUNT_CHECK_HOLDS`] later. A check made since stays.
pub fn recheck_account_after(start: i64, now: i64) {
    let mut last = LAST_ACCOUNT_CHECK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let made = last.as_ref().map(|(_, at, _)| now - i64::try_from(at.elapsed().as_secs()).unwrap_or(i64::MAX));
    if made.is_some_and(|made| made < start) {
        *last = None;
    }
}

/// `check`'s answer for this server, name and password, reusing one from the
/// last [`ACCOUNT_CHECK_HOLDS`]. A changed server, name or password checks
/// again at once; so does a check that couldn't reach the server.
///
/// A refusal that signing in again won't change (this launcher is outdated, the
/// account banned) holds until something does: an update (a new launcher starts
/// afresh), a new setup or account, or the player's **Check again**. Asking every
/// ten minutes only added to the server's log (Wingduck, Oceania, 2026-10-06:
/// refused 17 times in two and a half hours).
fn checked_account(url: &str, username: &str, secret: &str, check: impl FnOnce() -> AccountFact) -> AccountFact {
    let key = format!("{url}\n{username}\n{}", crate::network::secret_fingerprint(secret));
    let mut last = LAST_ACCOUNT_CHECK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((k, at, fact)) = last.as_ref() {
        let settled = matches!(fact, AccountFact::Outdated(_) | AccountFact::Banned(_));
        if *k == key && (settled || at.elapsed() < ACCOUNT_CHECK_HOLDS) {
            return fact.clone();
        }
    }
    let fact = check();
    *last = (!matches!(fact, AccountFact::Unknown(_))).then(|| (key, Instant::now(), fact.clone()));
    fact
}

/// The API token for the current server's account, kept with the server,
/// name and password hash it's for: the friends list below is fetched every
/// refresh, and signing in for each would cost the server a password hash.
static API_TOKEN: Mutex<Option<(String, String)>> = Mutex::new(None);

/// The current account's server (its API address) and a session token for it, kept as the
/// friends list keeps it; `fresh` signs in again (the server stopped taking the kept one).
pub fn api_session(cfg: &Config, fresh: bool) -> Result<(String, String), String> {
    let Some(profile) = cfg.current_profile().filter(|p| !p.server.is_empty() && p.has_account()) else {
        return Err("Set up an account on a server first.".into());
    };
    let url = profile.api_server_url().to_string();
    let username = profile.user.username.clone();
    let secret = profile.user.secret().unwrap_or_default();
    let key = format!("{url}\n{username}\n{}", crate::network::secret_fingerprint(&secret));
    if !fresh {
        let kept = API_TOKEN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, t)| t.clone());
        if let Some(token) = kept {
            return Ok((url, token));
        }
    }
    let token = crate::services::rt()
        .block_on(crate::network::sign_in(url.clone(), &username, &secret))
        .map_err(|e| e.to_string())?;
    *API_TOKEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((key, token.clone()));
    Ok((url, token))
}

/// A friend who's online on this server.
#[derive(Debug, Clone, Default)]
pub struct OnlineFriend {
    /// The friend's account id, to join them (`JoinNow`).
    pub id: String,
    pub name: String,
    /// What they're doing ("SvM Classic · Virus Vault · in a match"), if the server says.
    pub activity: Option<String>,
    /// They're in a party (its host or a member) or a public match: the room to join them in
    /// (`JoinNow`). Not in a private match, which needs an invitation.
    pub joinable: bool,
    /// This player is in it with them already: nothing to join ("You're in it").
    pub with_me: bool,
}

/// Someone else online on this server (not a friend), for "Online now".
#[derive(Debug, Clone, Default)]
pub struct OnlinePlayer {
    /// Their account id, what the friend calls take.
    pub id: String,
    pub name: String,
    pub activity: Option<String>,
    /// They asked to be friends, or the player asked them.
    pub asked: bool,
    pub asked_us: bool,
}

/// The current account's friends, as the home screen shows them.
#[derive(Debug, Clone, Default)]
pub struct Friends {
    /// Online here, online first by name.
    pub online: Vec<OnlineFriend>,
    /// Others online here: everyone the server shows (the "everyone" friends mode; none in
    /// "mutual", where only friends show), by name.
    pub others: Vec<OnlinePlayer>,
    pub offline: usize,
    /// Friend requests waiting for this player's answer.
    pub requests: usize,
    /// Friends playing on other servers sharing friends, with the server.
    pub elsewhere: Vec<server_api::friends::FriendElsewhere>,
    /// The account's name, when it breaks the network's rules: the server keeps the game out
    /// until the player chooses another (Settings › Servers and accounts › Rename).
    pub name_not_allowed: Option<String>,
    /// The server joins a friend's game without an invitation (`JoinNow`; "join-now" among
    /// its features): the Join buttons show. An older server would answer "unimplemented".
    pub join_offered: bool,
}

/// Asks the server to join `friend_name` (account id `friend_id`) — see `Friends.JoinNow`. On
/// success the caller's running game joins on its next event poll; otherwise the reason is given.
/// `Ok` is a line to show as a notice, `Err` one to show as an error.
pub fn join_friend(cfg: &Config, game_dir: &Path, friend_id: &str, friend_name: &str) -> Result<String, String> {
    use server_api::friends::join_now_response::Status as JoinStatus;
    if !cfg.current_profile().is_some_and(|p| !p.server.is_empty() && p.has_account()) {
        return Err("Set up an account on a server first.".into());
    }
    // The game takes the join only if it knows the player asked for it (`hooks_config::join_request`):
    // told here, first, so a game polling for events (or one just started) finds it in time.
    let request = game_dir.join(hooks_config::join_request::FILE);
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    if let Err(e) = hooks_config::join_request::write(game_dir, friend_id, at, false) {
        tracing::warn!("couldn't write the join request {}: {e}", request.display());
        return Err("The join request couldn't be written to the game folder.".into());
    }
    let friend_id = friend_id.to_string();
    let resp = with_api_token(cfg, |url, token| crate::services::rt().block_on(crate::network::join_now(url, &token, friend_id.clone())));
    let answer = match resp {
        Ok(resp) => match JoinStatus::try_from(resp.status).unwrap_or(JoinStatus::Offline) {
            // Into a public match, no invitation comes: the request says so, and the game starts
            // the join itself when it reads it.
            JoinStatus::Ok if resp.direct => match hooks_config::join_request::write(game_dir, &friend_id, at, true) {
                Ok(()) => Ok(format!("Joining {friend_name} — the game joins their match.")),
                Err(e) => {
                    tracing::warn!("couldn't write the join request {}: {e}", request.display());
                    Err("The join request couldn't be written to the game folder.".into())
                }
            },
            JoinStatus::Ok => Ok(format!("Joining {friend_name} — the game joins their party or match.")),
            _ if !resp.detail.is_empty() => Err(hooks_config::text::clip(&resp.detail, 200)),
            JoinStatus::NotFound => Err(format!("{friend_name} isn't on this server.")),
            JoinStatus::NotFriends => Err(format!("You can't join {friend_name}.")),
            JoinStatus::Offline => Err(format!("{friend_name} isn't in a game right now.")),
            JoinStatus::Private => Err(format!("{friend_name} is in a private match - you need an invitation.")),
            JoinStatus::NotFriendsWithHost => Err(format!("{friend_name} can't bring you in: the game's host doesn't have them as a friend.")),
            JoinStatus::Started => Err(format!("{friend_name}'s match isn't taking players now - try again in a moment.")),
            JoinStatus::Queued => Err(format!("Players are waiting for {friend_name}'s match: join its queue on Matches.")),
        },
        Err(e) => Err(e),
    };
    if answer.is_err() {
        // Nothing queued: the request isn't left for some later invitation.
        let _ = std::fs::remove_file(&request);
    }
    answer
}

/// Runs `call` (an API request taking the API's URL and a token) as the current account, with
/// the token kept from the last call ([`api_session`]), signing in for a new one when the kept
/// one is refused (a new password elsewhere, or expired).
pub(crate) fn with_api_token<T>(cfg: &Config, call: impl Fn(String, String) -> Result<T, crate::network::Error>) -> Result<T, String> {
    let (url, token) = api_session(cfg, false)?;
    match call(url, token) {
        Err(crate::network::Error::InvalidPassword) => {
            let (url, token) = api_session(cfg, true)?;
            call(url, token).map_err(|e| e.to_string())
        }
        other => other.map_err(|e| e.to_string()),
    }
}

/// Whether `server` joins a friend's game without an invitation ("join-now" among `/api/info`'s
/// features).
fn join_offered(server: &str) -> bool {
    offers(server, "join-now")
}

/// Whether `server` offers `feature` (among `/api/info`'s features). Asked again after 10
/// minutes, not on every refresh (each would wait on the server); a server that doesn't answer
/// keeps the last answer, and is asked again in a minute.
pub fn offers(server: &str, feature: &str) -> bool {
    type Known = std::collections::HashMap<(String, String), (Instant, Duration, bool)>;
    static KNOWN: std::sync::LazyLock<Mutex<Known>> = std::sync::LazyLock::new(Mutex::default);
    let lock = || KNOWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (server.to_string(), feature.to_string());
    let last = lock().get(&key).copied();
    if let Some((at, good_for, offered)) = last {
        if at.elapsed() < good_for {
            return offered;
        }
    }
    // Signing in through the relay (SR): the server is asked there, its route from here failing.
    let info = match crate::network::relay_for(server) {
        Some(relay) => setup::server_info::fetch_through(&relay, crate::network::INFO_TIMEOUT),
        None => setup::server_info::fetch(server, crate::network::INFO_TIMEOUT),
    };
    let (good_for, offered) = match info {
        Some(info) => (Duration::from_secs(600), info.features.iter().any(|f| f == feature)),
        None => (Duration::from_secs(60), last.is_some_and(|(.., offered)| offered)),
    };
    lock().insert(key, (Instant::now(), good_for, offered));
    offered
}

/// The current account's friends: who's online here and what they're
/// playing, and who's on other servers sharing friends. Empty without an
/// account.
pub fn friends(cfg: &Config) -> Result<Friends, String> {
    let Some(profile) = cfg.current_profile().filter(|p| !p.server.is_empty() && p.has_account()) else {
        return Ok(Friends::default());
    };
    let username = profile.user.username.clone();
    let (lists, others) = with_api_token(cfg, |url, token| {
        let rt = crate::services::rt();
        let lists = rt.block_on(crate::network::relationships(url.clone(), &token))?;
        // Who else is online: a hint like the rest, so a server that won't say leaves it empty.
        let others = rt.block_on(crate::network::online_players(url, &token)).unwrap_or_default();
        Ok((lists, others))
    })?;
    // Shown on the Play screen: one line each, cut short, whatever the server sends.
    let clip = hooks_config::text::clip;
    let friend_ids: std::collections::HashSet<&str> = lists.friends.iter().map(|f| f.id.as_str()).collect();
    use server_api::friends::Relation;
    let mut others: Vec<OnlinePlayer> = others
        .iter()
        .filter(|p| p.is_online && !friend_ids.contains(p.id.as_str()) && p.relation() != Relation::Friend && !p.id.is_empty())
        .take(100)
        .map(|p| OnlinePlayer {
            id: p.id.clone(),
            name: clip(&p.username, 32),
            activity: p.activity.as_ref().map(describe),
            asked: p.relation() == Relation::RequestSent,
            asked_us: p.relation() == Relation::RequestReceived,
        })
        .collect();
    others.sort_by_key(|p| p.name.to_lowercase());
    let mut online: Vec<OnlineFriend> = lists
        .friends
        .iter()
        .filter(|f| f.is_online)
        .take(100)
        .map(|f| OnlineFriend {
            id: f.id.clone(),
            name: clip(&f.username, 32),
            activity: f.activity.as_ref().map(describe),
            joinable: f.activity.as_ref().is_some_and(|a| a.joinable),
            with_me: f.activity.as_ref().is_some_and(|a| a.with.iter().any(|w| w.eq_ignore_ascii_case(&username))),
        })
        .collect();
    online.sort_by_key(|f| f.name.to_lowercase());
    // Whether this server joins friends (`/api/info`): asked only with someone online to join.
    let join_offered = !online.is_empty() && join_offered(&profile.server);
    Ok(Friends {
        join_offered,
        name_not_allowed: (lists.my_name() == server_api::friends::NameStatus::NotAllowed).then(|| username.clone()),
        offline: lists.friends.iter().filter(|f| !f.is_online).count(),
        online,
        others,
        requests: lists.requests_received.len(),
        elsewhere: lists
            .elsewhere
            .into_iter()
            .take(100)
            .map(|f| server_api::friends::FriendElsewhere {
                username: clip(&f.username, 32),
                server: clip(&f.server, 64),
                region: clip(&f.region, 32),
                host: f.host.trim().to_string(),
            })
            .collect(),
    })
}

/// Does `action` to `name` (account id `id`, or empty: by `identity`, from chat) as the current
/// account, from "Online now" or chat: what to tell the player.
pub fn player_action(cfg: &Config, action: crate::network::PlayerAction, id: &str, identity: &str, name: &str) -> Result<String, String> {
    use crate::network::PlayerAction;
    let Some(profile) = cfg.current_profile().filter(|p| !p.server.is_empty() && p.has_account()) else {
        return Err("Set up an account on a server first.".into());
    };
    let url = profile.api_server_url().to_string();
    let (username, secret) = (profile.user.username.clone(), profile.user.secret().unwrap_or_default());
    let rt = crate::services::rt();
    let token = rt.block_on(crate::network::sign_in(url.clone(), &username, &secret)).map_err(|e| e.to_string())?;
    rt.block_on(crate::network::player_action(url, &token, action, id, identity)).map_err(|e| e.to_string())?;
    Ok(match action {
        PlayerAction::Request => format!("Asked {name} to be friends."),
        PlayerAction::Invite => format!("Invited {name} to your game."),
        PlayerAction::Block => format!("Blocked {name}: neither of you sees the other now."),
        PlayerAction::Accept => format!("You and {name} are friends now."),
        PlayerAction::Decline => format!("Declined {name}'s friend request."),
        PlayerAction::Cancel => format!("Took back your friend request to {name}."),
        PlayerAction::Remove => format!("Removed {name} from your friends."),
        PlayerAction::Unblock => format!("Unblocked {name}."),
    })
}

/// A player in the launcher's Friends screen (the 0.5.0 plan's P1).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Person {
    /// Their account id, what the friend calls take.
    pub id: String,
    pub name: String,
    /// Their identity in short ("K7QF-2M9D"), when linked.
    pub identity: Option<String>,
    pub online: bool,
    /// What they're doing, when online and the server says.
    pub activity: Option<String>,
    /// A friend in a party or public match: Join takes the player there.
    pub joinable: bool,
    /// This player is in that game with them already: nothing to join ("You're in it").
    pub with_me: bool,
    /// "friend", "sent", "received", "blocked" or "" (none).
    pub relation: &'static str,
}

/// A friend playing on another server sharing friends.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Elsewhere {
    pub name: String,
    pub server: String,
    pub region: String,
    pub host: String,
}

/// Everyone the player has something to do with: friends (online first), requests both ways,
/// who they blocked, and friends on other servers.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct People {
    pub friends: Vec<Person>,
    pub received: Vec<Person>,
    pub sent: Vec<Person>,
    pub blocked: Vec<Person>,
    pub elsewhere: Vec<Elsewhere>,
    /// The server lists everyone on the game's friend list ("everyone"), or only friends.
    pub everyone: bool,
}

/// `me`: this player's name, to tell a game they're in already ([`Person::with_me`]).
fn person(p: &server_api::friends::Player, me: &str) -> Person {
    use server_api::friends::Relation;
    let clip = hooks_config::text::clip;
    Person {
        id: p.id.clone(),
        name: clip(&p.username, 32),
        identity: Some(p.identity.clone()).filter(|i| !i.is_empty()),
        online: p.is_online,
        activity: p.activity.as_ref().filter(|_| p.is_online).map(describe),
        joinable: p.is_online && p.activity.as_ref().is_some_and(|a| a.joinable),
        with_me: !me.is_empty() && p.is_online && p.activity.as_ref().is_some_and(|a| a.with.iter().any(|w| w.eq_ignore_ascii_case(me))),
        relation: match p.relation() {
            Relation::Friend => "friend",
            Relation::RequestSent => "sent",
            Relation::RequestReceived => "received",
            Relation::Blocked => "blocked",
            Relation::None => "",
        },
    }
}

/// The lists the most kept of each, as the overlay does.
const MOST_PEOPLE: usize = 500;

/// The current account's people (Friends screen).
pub fn people(cfg: &Config) -> Result<People, String> {
    if !cfg.current_profile().is_some_and(|p| !p.server.is_empty() && p.has_account()) {
        return Ok(People::default());
    }
    let me = cfg.current_profile().map(|p| p.user.username.clone()).unwrap_or_default();
    let lists = with_api_token(cfg, |url, token| crate::services::rt().block_on(crate::network::relationships(url, &token)))?;
    let list = |players: &[server_api::friends::Player]| {
        let mut people: Vec<Person> = players.iter().take(MOST_PEOPLE).map(|p| person(p, &me)).collect();
        people.sort_by_key(|p| (!p.online, p.name.to_lowercase()));
        people
    };
    Ok(People {
        friends: list(&lists.friends),
        received: list(&lists.requests_received),
        sent: list(&lists.requests_sent),
        blocked: list(&lists.blocked),
        elsewhere: lists
            .elsewhere
            .iter()
            .take(100)
            .map(|e| Elsewhere {
                name: hooks_config::text::clip(&e.username, 32),
                server: hooks_config::text::clip(&e.server, 64),
                region: hooks_config::text::clip(&e.region, 64),
                host: e.host.clone(),
            })
            .collect(),
        everyone: lists.mode == "everyone",
    })
}

/// Players whose names hold `query` (Find players): online first.
pub fn find_players(cfg: &Config, query: &str) -> Result<Vec<Person>, String> {
    let query: String = query.trim().chars().take(32).collect();
    let found = with_api_token(cfg, |url, token| crate::services::rt().block_on(crate::network::search_players(url, &token, &query)))?;
    let mut people: Vec<Person> = found.iter().filter(|p| !p.id.is_empty()).take(50).map(|p| person(p, "")).collect();
    people.sort_by_key(|p| (!p.online, p.name.to_lowercase()));
    Ok(people)
}

/// "SvM Classic · Virus Vault · in a match with Tank", as the overlay says it; "In a lobby
/// with Tank" (a lobby is for either mode).
fn describe(a: &server_api::friends::Activity) -> String {
    let clip = hooks_config::text::clip;
    let with = a.with.iter().take(4).map(|n| clip(n, 32)).collect::<Vec<_>>().join(", ");
    let room = match (a.room.as_str(), with.is_empty()) {
        ("match", true) => String::from("in a match"),
        ("match", false) => format!("in a match with {with}"),
        (_, true) => String::from("in a lobby"),
        (_, false) => format!("in a lobby with {with}"),
    };
    let line = match server_api::playing::activity_what(a) {
        Some(what) => format!("{what} · {room}"),
        None => capitalised(&room),
    };
    clip(&line, 96)
}

/// `text` with its first letter capitalised.
fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// What the player asked the setup for.
#[derive(Debug, Clone)]
pub struct Plan {
    pub game_dir: PathBuf,
    /// The server, as typed.
    pub server: String,
    /// The name for a new account, used only when the player's identity has
    /// none on this server. None: the setup stops and asks (see
    /// [`Done::NeedsName`]).
    pub new_name: Option<String>,
    /// The server came from another server (a friend's, or the directory's),
    /// not from the player: it must be on the internet, never this PC or its
    /// network.
    pub public_only: bool,
    /// A community server (in the network's directory): an account is made there with the
    /// player's usual name, without asking (see [`account::new_account`]).
    pub automatic: bool,
}

/// How a setup ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Done {
    Ready,
    /// The player has no account on `server` (the one picked, for a
    /// network): they choose a name, and the setup runs again with it.
    NeedsName {
        server: String,
        suggested: String,
        /// The name was tried, and someone there has it.
        taken: bool,
    },
}

/// Where the setup reports: its steps in the activity bar.
pub type Log = crate::activity::Handle;

pub(crate) fn say(log: &Log, line: impl Into<String>) {
    log.step(line);
}

/// The setup's fixed stages, as the activity bar counts them ("step 2 of 4").
pub const STAGES: [&str; 4] = [
    "Reaching the server",
    "Signing in or creating your account",
    "Writing the game's settings",
    "Checking the connection",
];

/// The automatic setup: install the client, check the server, set up the
/// account, pin the adapter, make a save, and save it all as the player's
/// profile. Stops at the first step that fails, saying why.
/// When `address` is a network (a coordinator's https address, e.g. the
/// community's scbl.jdevwebb.net) rather than a game server: uses its
/// directory from now on, pings its servers, and returns the best one's host.
/// None for anything else (a server, an IP address, a LAN host).
pub fn pick_from_network(address: &str, log: &Log) -> Result<Option<String>, String> {
    let address = address.trim();
    if address.parse::<std::net::IpAddr>().is_ok() || !net::valid_host(address) || !address.contains('.') {
        return Ok(None);
    }
    let url = crate::network::network_url(&format!("https://{address}"));
    let rt = crate::services::rt();
    // A network known here (the community's, or one listed before) is still one when its
    // directory doesn't answer: its servers come from the last list.
    if !rt.block_on(crate::network::is_coordinator(&url)) && !setup::directory::known_network(setup::app_data_dir().as_deref(), &url) {
        return Ok(None);
    }
    say(log, format!("{address} is a network of servers: finding the best one for you…"));
    crate::prefs::Prefs::set_directory(Some(url.clone()));
    let crate::network::Browsed { servers, note, .. } = rt.block_on(crate::network::server_directory(&url))?;
    if let Some(note) = note {
        say(log, note);
    }
    let best = setup::directory::best(&servers).ok_or_else(|| format!("{address} lists no servers right now; try again in a minute."))?;
    let (listing, ping) = &servers[best];
    let region = if listing.region.is_empty() { String::new() } else { format!(" ({})", listing.region) };
    let ping = ping.map_or_else(|| "no ping".to_string(), |ms| format!("{ms} ms"));
    say(log, format!("Best for you: {}{region}, {ping}, at {}.", listing.name, listing.host));
    Ok(Some(listing.host.clone()))
}

/// What `server` says about itself (`/api/info`), and whether it said so over HTTPS.
///
/// HTTPS is asked first: on 443, then on the port the plain answer gives the HTTPS API.
/// The plain answer could come from anyone on the way, so it's only taken as it is from a
/// server that never had HTTPS here and isn't one of the network's (`had_https`). From
/// one that did, it's taken only when it still offers its API over HTTPS (whose certificate is checked when used);
/// otherwise this fails rather than switch the player to plain HTTP.
fn server_info(server: &str, had_https: bool) -> Result<(Option<setup::server_info::ServerInfo>, bool), String> {
    // Twice: one lost packet on a long way shouldn't fail the setup.
    match server_info_once(server, had_https)? {
        (None, _) => server_info_once(server, had_https),
        answered => Ok(answered),
    }
}

fn server_info_once(server: &str, had_https: bool) -> Result<(Option<setup::server_info::ServerInfo>, bool), String> {
    let rt = crate::services::rt();
    if let Some(info) = rt.block_on(crate::network::server_info_tls(server, 443)) {
        return Ok((Some(info), true));
    }
    let plain = setup::server_info::fetch(server, crate::network::INFO_TIMEOUT);
    let api_tls = plain.as_ref().and_then(|i| i.ports).and_then(|p| p.api_tls);
    if let Some(info) = api_tls.filter(|p| *p != 443).and_then(|port| rt.block_on(crate::network::server_info_tls(server, port))) {
        return Ok((Some(info), true));
    }
    // Nothing answered at all: not a server that turned HTTPS off, so the caller says what
    // happened (and asks again).
    if plain.is_none() {
        return Ok((None, false));
    }
    if had_https && api_tls.is_none() {
        return Err(format!(
            "{server} should answer over HTTPS but doesn't now, so your password isn't sent to it unencrypted. Try again later. If its operator turned HTTPS off, remove {server} under Settings › Servers and accounts, then connect again."
        ));
    }
    Ok((plain, false))
}

/// Why the setup stops when `server` said nothing about itself (`/api/info`, asked twice)
/// and nothing answers on the API's default port either.
fn no_answer(server: &str) -> String {
    format!("{server} didn't answer in time. It may be restarting or down, or this PC's connection is having trouble: check your internet connection and try again in a minute.")
}

pub fn run_setup(plan: &Plan, bundled: Option<&[u8]>, log: &Log) -> Result<Done, String> {
    let dir = &plan.game_dir;
    log.stages(&STAGES);
    log.stage(1);

    if let Some(dll) = bundled.filter(|_| !crate::beta::client_in_place(dir)) {
        if install::client_state(dir, dll) != install::ClientState::Installed {
            say(log, "Installing the 5th Echelon client…");
            if setup::game::game_running() {
                return Err("Close Splinter Cell: Blacklist first; the client can't be installed while it runs.".into());
            }
            install::install(dir, dll).map_err(|e| e.to_string())?;
        }
    }

    if !net::valid_host(&plan.server) {
        return Err(format!("\"{}\" isn't a server address. Type a host name or IP address, without a port.", plan.server));
    }
    // The game keeps the server's name where `onlineconfigservice.ubi.com` was, so it can't
    // start with a longer one (see `hooks::patch_url`).
    if plan.server.len() > MAX_SERVER_NAME {
        return Err(format!(
            "\"{}\" is {} characters, and the game takes at most {MAX_SERVER_NAME}. Use the server's IP address, or ask its operator for a shorter name.",
            plan.server,
            plan.server.len()
        ));
    }
    say(log, format!("Looking up {}…", plan.server));
    let ip = net::resolve(&plan.server).ok_or_else(|| format!("\"{}\" isn't an address this PC can find.", plan.server))?;
    if plan.public_only && !net::is_public(ip) {
        return Err(format!(
            "{} is at {ip}, which isn't an address on the internet. Servers can only send you to public servers; type it yourself if you meant it.",
            plan.server
        ));
    }

    let mut profile = Config::load(dir).profiles.iter().find(|p| p.server == plan.server).cloned().unwrap_or_else(|| Profile {
        name: plan.server.clone(),
        server: plan.server.clone(),
        ..Default::default()
    });
    // A server behind a proxy, or with remapped ports, says which it uses; over HTTPS when it can.
    // The network's own servers all have HTTPS (the directory lists them so), so one that
    // doesn't answer over it isn't taken over plain HTTP either, even the first time.
    let must_https = profile.https || plan.automatic;
    let (info, over_tls) = server_info(&plan.server, must_https)?;
    if let Some(ports) = info.as_ref().and_then(|i| i.ports) {
        profile.use_ports(&ports);
        if profile.api_server_url.is_some() || profile.login_port.is_some() || profile.nat_port.is_some() {
            say(log, format!("The server uses API port {}, game port {}.", ports.api, ports.login));
        }
    }
    // The server's id salts this PC's hardware hashes there, in the launcher and the game (the
    // profile takes it to uplay.toml); one that said nothing keeps the one it gave before.
    if let Some(info) = &info {
        profile.server_id = info.id.clone();
    }
    crate::network::note_server_id(&profile.api_server_url(), profile.server_id.as_deref());
    // An HTTPS API that doesn't answer (the port closed on a firewall in front): the plain
    // one, but only on a server that never had HTTPS here, and never quietly (the checklist
    // keeps warning).
    if let Some(ports) = info.as_ref().and_then(|i| i.ports).filter(|p| p.api_tls.is_some()) {
        if !net::port_open(ip, profile.api_port(), Duration::from_secs(4)) {
            if must_https {
                return Err(format!(
                    "{}'s HTTPS API doesn't answer, and it had one before, so your password isn't sent to it unencrypted. Try again later.",
                    plan.server
                ));
            }
            profile.use_ports(&setup::server_info::Ports { api_tls: None, ..ports });
            say(log, "The server's HTTPS port doesn't answer; using its unencrypted API, so your password travels readable.");
        }
    }
    if profile.https && profile.unencrypted() {
        // Said over HTTPS (see `server_info`), so it's the server's own word.
        say(log, "The server no longer offers its API over HTTPS.");
    }
    let api_port = profile.api_port();
    if info.is_none() && !net::port_open(ip, api_port, Duration::from_secs(4)) {
        // No answer about itself, so its ports are unknown: not "port 50051" (the API's
        // default, which servers behind HTTPS keep closed), but what actually went wrong.
        return Err(no_answer(&plan.server));
    }
    if !net::port_open(ip, api_port, Duration::from_secs(4)) {
        return Err(format!(
            "{ip} doesn't answer on port {api_port}. Check the server is running and you're connected to its network."
        ));
    }

    // A server that shares friends through a coordinator also has its server directory:
    // used from now on, unless the player already chose one. Only when the server said so
    // over HTTPS: a plain answer could name any directory.
    if let Some(coordinator) = info.as_ref().and_then(|i| i.coordinator.clone()).filter(|c| setup::directory::valid_coordinator(c)) {
        let shown = hooks_config::text::clip(&coordinator, 120);
        if !over_tls {
            say(
                log,
                format!("The server names the server directory {shown}, but not over HTTPS, so it isn't used. If you trust it, set it in Settings."),
            );
        } else if crate::prefs::Prefs::adopt_directory(&coordinator) {
            say(log, format!("Using the server directory at {shown}."));
        } else if crate::prefs::Prefs::directory().is_none_or(|d| !setup::directory::same_directory(&d, &coordinator)) {
            say(
                log,
                format!("The server names the server directory {shown}. Yours stays as it is; if you trust it, set it in Settings."),
            );
        }
    }

    log.stage(2);
    say(log, "Looking for your account…");
    // Every account is linked to the player's identity: it finds their account here, from any
    // PC, and carries friends between servers.
    // Signatures name the server as the player typed it, never what the server says it is:
    // a server claiming to be another can't reuse them there.
    if !info.as_ref().is_some_and(|i| i.features.iter().any(|f| f == "identity-login")) {
        return Err(format!(
            "{} can't find accounts by player identity, which this launcher needs. Ask its operator to update the server.",
            plan.server
        ));
    }
    let host = identity::host_key(&plan.server);
    let identity = Arc::new(setup::player_identity::load_or_create().map_err(|e| format!("Your identity couldn't be loaded: {e}."))?);
    let accounts = Accounts {
        api: profile.api_server_url().to_string(),
        identity: Some((Arc::clone(&identity), host.clone())),
    };
    // Only this server's own password is ever sent to it.
    let saved_secret = profile.user.secret();
    let saved = saved_secret.as_deref().filter(|_| profile.has_account()).map(|p| (profile.user.username.as_str(), p));
    let found = account::find_account(&accounts, saved).map_err(|e| format!("Couldn't look for your account: {e}."))?;
    let (username, password, how) = match found {
        Some(found) => found,
        None => {
            let usual = usual_name(dir);
            match (&plan.new_name, &usual) {
                (Some(name), _) => say(log, format!("Creating your account {}…", account::account_name(name))),
                (None, Some(name)) if plan.automatic => say(
                    log,
                    format!(
                        "Creating your account {}: your name is held for you on every community server…",
                        account::account_name(name)
                    ),
                ),
                _ => {}
            }
            match account::new_account(&accounts, plan.new_name.as_deref(), usual.as_deref(), plan.automatic) {
                Ok(account::NewAccount::Created { username, password }) => (username, password, account::Outcome::Created),
                Ok(account::NewAccount::NeedsName { suggested, taken }) => {
                    say(
                        log,
                        if taken {
                            format!("Someone on {} already has the name {suggested}.", plan.server)
                        } else {
                            format!("You don't have an account on {} yet.", plan.server)
                        },
                    );
                    return Ok(Done::NeedsName {
                        server: plan.server.clone(),
                        suggested: if suggested.is_empty() { windows_user() } else { suggested },
                        taken,
                    });
                }
                Err(e) => return Err(sentence(format!("Couldn't create your account: {e}"))),
            }
        }
    };
    say(
        log,
        match how {
            account::Outcome::Existing => format!("Signed in as {username}."),
            account::Outcome::Recovered => format!("Found your account {username} with your identity."),
            account::Outcome::Created => format!("Created your account {username}."),
        },
    );
    // An account from before identities were required: linked now (a no-op when it is).
    if how == account::Outcome::Existing {
        let linked = crate::services::rt().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(8),
                crate::network::link_identity(profile.api_server_url().to_string(), &identity, &host, &username, &password),
            )
            .await
        });
        match linked {
            Ok(Ok(())) => {}
            Ok(Err(crate::network::Error::Rpc(status))) if status.code() == tonic::Code::AlreadyExists => {
                return Err(format!(
                    "{username} is linked to another identity. Import that identity in Settings to use this account here."
                ))
            }
            Ok(Err(e)) => return Err(format!("Couldn't link {username} to your identity: {e}.")),
            Err(_) => return Err("Couldn't link your account to your identity: the server didn't answer in time.".into()),
        }
    }
    // The account id the server gave the account (the name, unless a renamed account still
    // had it); the game uses it until it has signed in.
    let account_id = crate::services::rt()
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(6),
                crate::network::account_id(profile.api_server_url().to_string(), &username, &password),
            )
            .await
        })
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| username.clone());
    let mut user = hooks_config::User {
        username: username.clone(),
        password: String::new(),
        protected_password: String::new(),
        cd_keys: profile.user.cd_keys.clone(),
        account_id,
    };
    user.set_secret(&password);
    profile.user = user;

    // Nothing is pinned: the game uses the adapter that reaches the server each time it
    // starts. A pin chosen in Settings stays.
    match (&profile.adapter, net::adapter_for_server(ip, &net::adapters())) {
        (Some(pinned), _) => say(log, format!("Playing over \"{pinned}\" (pinned in Settings).")),
        (None, Some(route)) => say(log, format!("Playing over \"{route}\".")),
        (None, None) => {}
    }

    log.stage(3);
    say(log, "Writing the game's settings…");
    let cfg = Config::load(dir);
    if let Some(path) = save::save_path(&cfg.hook_config.save, dir) {
        let prepared = save::prepare(&path, Some(dir)).map_err(|e| format!("Couldn't get your save ready: {e}"))?;
        if let save::Prepared::Imported { from, .. } = &prepared {
            say(log, format!("Found your Ubisoft Connect save ({}).", from.display()));
        }
        if let Some(done) = prepared.describe() {
            say(log, done);
        }
    }

    // HTTPS from now on, once the API answered there.
    profile.https = !profile.unencrypted();
    let mut cfg = cfg;
    cfg.update(|c| {
        c.upsert_profile(profile.clone());
        c.apply_profile(&profile);
    })
    .map_err(|e| format!("Couldn't save the settings: {e}"))?;
    log.stage(4);
    say(log, format!("Checking the connection to {}…", plan.server));
    if !net::port_open(ip, setup::CONFIG_PORT, Duration::from_secs(4)) {
        say(log, format!("{ip} doesn't answer on port {} yet; the Status card says more.", setup::CONFIG_PORT));
    }
    say(
        log,
        format!(
            "Ready. You're {} on {}, linked to your identity ({}).",
            profile.user.username,
            plan.server,
            identity::short(&identity.global_id())
        ),
    );
    Ok(Done::Ready)
}

/// Renames the account on the profile named `profile_name`: signed with the
/// player's identity when the server has one, reserved across servers
/// sharing friends. Updates the profile (and the game's settings, if it's
/// the current one).
pub fn rename(game_dir: &Path, profile_name: &str, new_name: &str) -> Result<String, String> {
    let mut cfg = Config::load(game_dir);
    let profile = cfg.profile(profile_name).cloned().ok_or("That server isn't set up any more.")?;
    let password = profile.user.secret().ok_or("The saved password can't be read here; press Connect on the server again.")?;
    let new_name = new_name.trim().to_string();
    let (info, _) = server_info(&profile.server, profile.https)?;
    let info = info.ok_or_else(|| no_answer(&profile.server))?;
    if !info.features.iter().any(|f| f == "rename") {
        return Err("This server can't rename accounts.".into());
    }
    let host = identity::host_key(&profile.server);
    let identity = setup::player_identity::load().ok().flatten();
    let renamed = crate::services::rt()
        .block_on(async {
            tokio::time::timeout(
                Duration::from_secs(10),
                crate::network::rename(
                    profile.api_server_url().to_string(),
                    &profile.user.username,
                    &password,
                    &new_name,
                    identity.as_ref().map(|i| (i, host.as_str())),
                ),
            )
            .await
        })
        .map_err(|_| "The server didn't answer in time.".to_string())?
        .map_err(|e| match e {
            crate::network::Error::Rpc(status) => status.message().to_string(),
            e => e.to_string(),
        })?;
    let current = cfg.current_profile().is_some_and(|p| p.name == profile.name);
    cfg.update(|c| {
        let mut p = profile.clone();
        // The account id stays: only the name changes.
        p.user.username = renamed.clone();
        c.upsert_profile(p.clone());
        if current {
            c.apply_profile(&p);
        }
    })
    .map_err(|e| format!("Renamed to {renamed}, but the settings couldn't be saved: {e}"))?;
    Ok(format!("You're {renamed} now. Restart the game if it's running."))
}

/// Unpins the adapter: the game uses whichever reaches the server, each time it starts.
pub fn auto_adapter(game_dir: &Path) -> Result<String, String> {
    let mut cfg = Config::load(game_dir);
    cfg.update(|c| {
        if let Some(mut p) = c.current_profile().cloned() {
            p.adapter = None;
            c.upsert_profile(p.clone());
            c.apply_profile(&p);
        }
        c.hook_config.networking.adapter = None;
        c.hook_config.networking.require_adapter = false;
    })
    .map_err(|e| e.to_string())?;
    Ok("The game now uses the adapter that reaches the server.".into())
}

/// Creates or raises the save to rank 5.
pub fn fix_save(game_dir: &Path) -> Result<String, String> {
    let cfg = Config::load(game_dir);
    let path = save::save_path(&cfg.hook_config.save, game_dir).ok_or_else(|| setup::wine::no_save_folder(game_dir))?;
    save::prepare(&path, Some(game_dir))
        .map(|p| p.describe().unwrap_or("Your save is ready.").to_string())
        .map_err(|e| e.to_string())
}

/// Installs (or updates) the client.
pub fn install_client(game_dir: &Path, bundled: Option<&[u8]>) -> Result<String, String> {
    let dll = bundled.ok_or("This build doesn't carry the client.")?;
    if crate::beta::client_in_place(game_dir) {
        return Err("Beta mode is on, with the beta's own client: choose Back to normal play first.".into());
    }
    install::install(game_dir, dll).map_err(|e| e.to_string())?;
    Ok("5th Echelon is installed.".into())
}

/// The name the player goes by on the servers set up on this PC, if any (see [`most_used`]).
pub fn usual_name(game_dir: &Path) -> Option<String> {
    most_used(Config::load(game_dir).profiles.iter().map(|p| p.user.username.as_str()))
}

/// The name on the most servers; on a tie the shortest, so a server's stand-in ("Kiwi2", made
/// where "Kiwi" was taken) never wins over the name itself.
fn most_used<'a>(names: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for name in names.map(str::trim).filter(|n| !n.is_empty()) {
        match counts.iter_mut().find(|(n, _)| *n == name) {
            Some((_, count)) => *count += 1,
            None => counts.push((name, 1)),
        }
    }
    counts
        .into_iter()
        .min_by_key(|(name, count)| (std::cmp::Reverse(*count), name.len()))
        .map(|(name, _)| name.to_string())
}

/// What the account dialog needs to know about a server before making an account there.
#[derive(Debug, Clone)]
pub struct Probe {
    /// Its API, for checking names.
    pub api: String,
    /// The 5th Echelon release it runs.
    pub version: String,
    /// The time to open its API port.
    pub ping: Option<u32>,
    /// It answers name checks (`NameAvailable`).
    pub name_check: bool,
    /// It moved its players to this server of the player's network (a relay now): the setup
    /// goes there ([`moved_server`]).
    pub moved_to: Option<String>,
}

/// Looks at `server` for the account dialog: its API (over HTTPS when it has it), its
/// release, and how far it is.
pub fn probe(game_dir: &Path, server: &str) -> Result<Probe, String> {
    if !net::valid_host(server) {
        return Err(format!("\"{server}\" isn't a server address."));
    }
    let mut profile = Config::load(game_dir).profiles.iter().find(|p| p.server == server).cloned().unwrap_or_else(|| Profile {
        name: server.to_string(),
        server: server.to_string(),
        ..Default::default()
    });
    let (info, _) = server_info(server, profile.https)?;
    let info = info.ok_or_else(|| format!("{server} doesn't answer as a 5th Echelon server."))?;
    if let Some(ports) = info.ports {
        profile.use_ports(&ports);
    }
    // For the hardware hashes sent there (the setup that follows stores it).
    crate::network::note_server_id(&profile.api_server_url(), info.id.as_deref());
    let ip = net::resolve(server).ok_or_else(|| format!("\"{server}\" isn't an address this PC can find."))?;
    let started = Instant::now();
    let ping = net::port_open(ip, profile.api_port(), Duration::from_secs(3)).then(|| u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX));
    Ok(Probe {
        api: profile.api_server_url().to_string(),
        version: info.version.clone(),
        ping,
        name_check: info.features.iter().any(|f| f == "name-check"),
        moved_to: moved_server(server),
    })
}

/// What a server says of a name for a new account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameCheck {
    Free,
    Taken(String),
    NotAllowed(String),
}

/// Asks the server at `api` whether `name` is free.
pub fn check_name(api: &str, name: &str) -> Result<NameCheck, String> {
    use server_api::users::name_available_response::Answer;
    let (answer, reason) = crate::services::rt()
        .block_on(async { tokio::time::timeout(Duration::from_secs(5), crate::network::name_available(api.to_string(), name)).await })
        .map_err(|_| "the server didn't answer in time".to_string())?
        .map_err(|e| e.to_string())?;
    Ok(match answer {
        Answer::Free => NameCheck::Free,
        Answer::Taken => NameCheck::Taken(reason),
        Answer::NotAllowed => NameCheck::NotAllowed(reason),
        Answer::Unknown => return Err("the server didn't say".into()),
    })
}

/// Up to three names to offer when `name` is taken on the server at `api`: with the
/// player's country, then numbered, each checked free there.
pub fn free_suggestions(api: &str, name: &str) -> Vec<String> {
    account::name_suggestions(name, country().as_deref())
        .into_iter()
        .filter(|n| check_name(api, n) == Ok(NameCheck::Free))
        .take(3)
        .collect()
}

/// The player's country, from their PC's region ("NZ" from en-NZ), if it says.
pub fn country() -> Option<String> {
    #[cfg(target_os = "windows")]
    let locale = {
        let mut buffer = [0u16; 85];
        // SAFETY: the buffer is LOCALE_NAME_MAX_LENGTH long, as the call wants.
        let n = unsafe { windows::Win32::Globalization::GetUserDefaultLocaleName(&mut buffer) };
        (n > 1).then(|| String::from_utf16_lossy(&buffer[..n as usize - 1]))
    };
    #[cfg(not(target_os = "windows"))]
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"].iter().find_map(|v| std::env::var(v).ok().filter(|l| !l.is_empty()));
    country_of(&locale?)
}

/// The country in a locale name: "en-NZ", "en_NZ.UTF-8", "mi-Latn-NZ".
fn country_of(locale: &str) -> Option<String> {
    let locale = locale.split(['.', '@']).next()?;
    locale
        .split(['-', '_'])
        .skip(1)
        .find(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()))
        .map(str::to_ascii_uppercase)
}

/// The player's user name, as a default account name.
pub fn windows_user() -> String {
    std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default()
}

/// The Wine or Proton side of the checklist, when there is one.
pub fn wine_facts(game_dir: &Path) -> Option<setup::diagnose::WineFacts> {
    if cfg!(target_os = "windows") {
        // A Windows launcher under Wine starts the game itself, in its own
        // prefix, and sets the CPU topology when needed.
        return hooks_config::running_under_wine().then_some(setup::diagnose::WineFacts {
            steam: false,
            prefix_ready: true,
            launch_options: None,
            no_umu: false,
            radv_sonar: None,
        });
    }
    setup::wine::prefix_for(game_dir).map(|p| {
        let cpu = if p.steam { setup::wine::steam_launch_options() } else { None };
        let radv_sonar = if p.steam { radv_sonar(game_dir, cpu.as_deref()) } else { None };
        setup::diagnose::WineFacts {
            steam: p.steam,
            prefix_ready: p.ready(),
            // One line for both when both are needed: pasting either keeps the other.
            launch_options: cpu.map(|c| radv_sonar.clone().unwrap_or(c)),
            no_umu: setup::launch::proton_without_umu(game_dir),
            radv_sonar,
        }
    })
}

/// The Steam launch options that fix sonar on AMD graphics, when this PC needs them: AMD's
/// card, the game's last run on DirectX 11 (or none yet; Steam picks the renderer for its
/// copies), and Steam's launch options without the fix. With the CPU's options (`cpu`) not
/// set yet, they go in too.
fn radv_sonar(game_dir: &Path, cpu: Option<&str>) -> Option<String> {
    if !setup::wine::amd_graphics() || hooks_config::last_run::read(game_dir).is_some_and(|l| l.dx9()) {
        return None;
    }
    let current = setup::game::steam_game_options();
    let base = match (cpu, current.as_deref()) {
        (Some(cpu), current) if !current.is_some_and(|c| c.contains("WINE_CPU_TOPOLOGY")) => Some(cpu),
        (_, current) => current,
    };
    setup::wine::radv_sonar_options(base)
}

/// Opens a folder in the file manager.
pub fn open_folder(dir: &Path) {
    if cfg!(target_os = "windows") {
        let _ = std::process::Command::new("explorer").arg(explorer_path(&dir.to_string_lossy())).spawn();
    } else {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

/// A folder as Explorer takes it: it opens Documents instead for a path with forward
/// slashes (as Steam records its own folder) or the `\\?\` prefix.
fn explorer_path(dir: &str) -> String {
    let dir = dir.replace('/', "\\");
    match dir.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => dir.strip_prefix(r"\\?\").unwrap_or(&dir).to_string(),
    }
}

/// `text` ending with a full stop, unless it ends with one already (the server's messages may).
fn sentence(text: String) -> String {
    if text.ends_with(['.', '!', '?']) {
        text
    } else {
        text + "."
    }
}

#[cfg(test)]
mod tests {
    /// M2: a check made before a closed window started is dropped; one made since is kept.
    #[test]
    fn an_account_check_from_before_a_closed_window_is_dropped() {
        let set = || {
            *super::LAST_ACCOUNT_CHECK.lock().unwrap() = Some(("k".into(), std::time::Instant::now(), super::AccountFact::Ok("me".into())));
        };
        let now = 1_000_000;
        set();
        super::recheck_account_after(now - 60, now);
        assert!(super::LAST_ACCOUNT_CHECK.lock().unwrap().is_some(), "made after the window started: kept");
        super::recheck_account_after(now + 60, now);
        assert!(super::LAST_ACCOUNT_CHECK.lock().unwrap().is_none(), "made before it: dropped");
    }

    use super::explorer_path;

    /// A player still set up on an old community name that doesn't answer (eu1 after the
    /// cutover) moves to the network's one server; elsewhere, or a listed name, stays.
    #[test]
    fn an_old_community_name_that_doesnt_answer_moves_to_the_one_server() {
        let listing = |host: &str, also: &[&str]| {
            let mut l: setup::directory::Listing = serde_json::from_str(&format!(r#"{{"id":"x","name":"x","host":"{host}"}}"#)).unwrap();
            l.also = also.iter().map(|s| s.to_string()).collect();
            (l, None)
        };
        let community = setup::directory::COMMUNITY;
        let one = [listing("scbl.jdevwebb.net", &["ca1.scbl.jdevwebb.net", "na1.scbl.jdevwebb.net"])];
        assert_eq!(super::community_move("eu1.scbl.jdevwebb.net", community, &one).as_deref(), Some("scbl.jdevwebb.net"));
        assert_eq!(
            super::community_move("EU1.scbl.jdevwebb.net ", "https://scbl.jdevwebb.net", &one).as_deref(),
            Some("scbl.jdevwebb.net"),
            "the network's old name"
        );
        assert_eq!(super::community_move("play.scbl.jdevwebb.net", community, &one).as_deref(), Some("scbl.jdevwebb.net"));
        assert_eq!(super::community_move("na1.scbl.jdevwebb.net", community, &one), None, "listed: listed_elsewhere's");
        assert_eq!(super::community_move("eu1.example.net", community, &one), None, "not the community's");
        assert_eq!(super::community_move("eu1.scbl.jdevwebb.net", "https://coord.example.net", &one), None, "another network");
        let two = [listing("scbl.jdevwebb.net", &[]), listing("other.scbl.jdevwebb.net", &[])];
        assert_eq!(super::community_move("eu1.scbl.jdevwebb.net", community, &two), None, "more than one to choose from");
    }

    /// A player set up on the matchmaking server's machine name moves to its record, the host
    /// it's listed by; one set up on the record, or on a server the directory doesn't name
    /// otherwise, stays.
    #[test]
    fn the_matchmaking_servers_other_name_moves_to_its_listed_host() {
        let listing = |host: &str, also: &[&str]| {
            let mut l: setup::directory::Listing = serde_json::from_str(&format!(r#"{{"id":"x","name":"x","host":"{host}"}}"#)).unwrap();
            l.also = also.iter().map(|s| s.to_string()).collect();
            (l, None)
        };
        let servers = [listing("scbl.example.net", &["na1.example.net"]), listing("other.example.net", &[])];
        assert_eq!(super::listed_elsewhere(&servers, "NA1.example.net").as_deref(), Some("scbl.example.net"));
        assert_eq!(super::listed_elsewhere(&servers, "scbl.example.net"), None);
        assert_eq!(super::listed_elsewhere(&servers, "other.example.net"), None);
        assert_eq!(super::listed_elsewhere(&servers, "my-own.example.org"), None);
    }

    #[test]
    fn friends_read_with_their_mode_and_map() {
        let a = |mode: &str, room: &str, game_mode: u32, map: u32| server_api::friends::Activity {
            mode: mode.into(),
            room: room.into(),
            with: vec!["Tank".into()],
            map,
            game_mode,
            joinable: false,
        };
        assert_eq!(super::describe(&a("svm", "match", 8, 0x05F6_9010)), "SvM Classic · Virus Vault · in a match with Tank");
        assert_eq!(super::describe(&a("coop", "match", 3, 0)), "Grim (Ghost) · in a match with Tank");
        assert_eq!(super::describe(&a("svm", "match", 0, 0)), "Spies vs Mercs · in a match with Tank", "an older server");
        assert_eq!(super::describe(&a("coop", "lobby", 0, 4)), "In a lobby with Tank");
    }

    #[test]
    fn a_refusal_that_wont_change_holds_until_checked_again() {
        use super::*;
        let ok = || AccountFact::Ok("n".into());
        let outdated = || AccountFact::Outdated("update the launcher".into());
        forget_account_check();
        assert!(matches!(checked_account("u", "n", "p", outdated), AccountFact::Outdated(_)));
        // Long after the usual hold: still the refusal, no sign-in.
        {
            let mut last = LAST_ACCOUNT_CHECK.lock().unwrap();
            let (_, at, _) = last.as_mut().unwrap();
            *at = Instant::now().checked_sub(ACCOUNT_CHECK_HOLDS * 3).unwrap();
        }
        assert!(matches!(checked_account("u", "n", "p", || panic!("signed in again")), AccountFact::Outdated(_)));
        // Check again (or a setup) asks the server again.
        forget_account_check();
        assert!(matches!(checked_account("u", "n", "p", ok), AccountFact::Ok(_)));
        forget_account_check();
    }

    #[test]
    fn the_usual_name_is_the_most_used() {
        use super::most_used;
        assert_eq!(most_used(["Kiwi2", "Kiwi"].into_iter()).as_deref(), Some("Kiwi"));
        assert_eq!(most_used(["Kiwi2", "Kiwi2", "Kiwi", ""].into_iter()).as_deref(), Some("Kiwi2"));
        assert_eq!(most_used(["", " "].into_iter()), None);
    }

    #[test]
    fn countries_from_locales() {
        use super::country_of;
        assert_eq!(country_of("en-NZ").as_deref(), Some("NZ"));
        assert_eq!(country_of("en_NZ.UTF-8").as_deref(), Some("NZ"));
        assert_eq!(country_of("mi-Latn-NZ").as_deref(), Some("NZ"));
        assert_eq!(country_of("C.UTF-8"), None);
        assert_eq!(country_of("de"), None);
    }

    #[test]
    fn a_server_that_doesnt_answer_is_said_so_not_its_port() {
        // Nothing listens on this machine's 443 or 80 in the tests: no answer, whether or not
        // the server had HTTPS before (not "answered over HTTPS before"), asked twice.
        for had_https in [false, true] {
            assert!(matches!(super::server_info("localhost", had_https), Ok((None, false))));
        }
        // The message names the server and what to do, never the API's default port.
        let message = super::no_answer("eu1.example.net");
        assert!(message.starts_with("eu1.example.net didn't answer in time."), "{message}");
        assert!(!message.contains("50051"), "{message}");
    }

    #[test]
    fn explorer_gets_backslashes() {
        assert_eq!(
            explorer_path(r"c:/program files (x86)/steam\steamapps\common\Blacklist\src\SYSTEM"),
            r"c:\program files (x86)\steam\steamapps\common\Blacklist\src\SYSTEM"
        );
        assert_eq!(explorer_path(r"\\?\D:\Games\Blacklist"), r"D:\Games\Blacklist");
        assert_eq!(explorer_path(r"\\?\UNC\nas\games"), r"\\nas\games");
    }
}

/// The player's server moved its players to another (global matchmaking: it's a relay now, and
/// its `/api/info` says `moved_to`): (from, to), only when both are servers of the player's own
/// network: the old one's coordinator is the launcher's directory, and the new one is listed in
/// that directory, read from the coordinator over HTTPS. What either server says of itself
/// (plain HTTP, its own word) never decides where a player goes. None otherwise.
pub fn moved(cfg: &Config) -> Option<(String, String)> {
    let profile = cfg.current_profile().filter(|p| !p.server.is_empty())?;
    let from = profile.server.clone();
    let to = moved_server(&from)?;
    tracing::info!("{from} moved its players to {to}: the player follows");
    Some((from, to))
}

/// Where the players of the server `from` play now, under the same rules as [`moved`]: a
/// server of the player's own network that moved them (or another of a listed server's names).
pub fn moved_server(from: &str) -> Option<String> {
    let from = from.trim().to_string();
    let directory = crate::prefs::Prefs::directory().filter(|d| setup::directory::valid_coordinator(d))?;
    // Set up on another of a listed server's names (the network's matchmaking server by its
    // machine's own name, e.g. na1's): it's listed by its record, which follows it in a
    // failover, so the player moves to that. The coordinator lists other names only for the
    // matchmaking server its operator named.
    let listed_now = crate::services::rt().block_on(crate::network::server_directory(&directory)).ok();
    if let Some(listed) = &listed_now {
        if let Some(to) = listed_elsewhere(&listed.servers, &from) {
            return Some(to);
        }
    }
    let Some(info) = setup::server_info::fetch(&from, std::time::Duration::from_secs(4)) else {
        // An old name of the community network's that doesn't answer (eu1 after 13 Nov, its
        // name gone from its machine): its players play on the network's one server now.
        return listed_now.and_then(|l| community_move(&from, &directory, &l.servers));
    };
    let to = info
        .moved_to
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty() && *t != from.to_ascii_lowercase())?;
    if !setup::directory::listable_host(&to) || !info.coordinator.as_deref().is_some_and(|c| setup::directory::same_directory(c, &directory)) {
        return None;
    }
    let listed = crate::services::rt().block_on(crate::network::server_directory(&directory)).ok()?;
    // By its host, or another name the coordinator recorded as its: the matchmaking server's
    // record, which moves in a failover, isn't its host.
    listed
        .servers
        .iter()
        .any(|(l, _)| l.host.eq_ignore_ascii_case(&to) || l.also.iter().any(|n| n.eq_ignore_ascii_case(&to)))
        .then_some(to)
}

/// The community network's own servers' names end so; the network has one server to play on
/// since 13 Nov 2026 (global matchmaking), its others are relays.
const COMMUNITY_SUFFIX: &str = ".scbl.jdevwebb.net";

/// Where a player set up on `from` goes when `from` doesn't answer: on the community network
/// (`directory`), from one of its old names that the directory doesn't list as a place to play,
/// to the one server it lists. None anywhere else, or with more or fewer than one listed.
fn community_move(from: &str, directory: &str, servers: &[(setup::directory::Listing, Option<u32>)]) -> Option<String> {
    let from = from.trim().to_ascii_lowercase();
    if !setup::directory::same_directory(directory, setup::directory::COMMUNITY) || !(from.ends_with(COMMUNITY_SUFFIX) || from == "play.scbl.jdevwebb.net") {
        return None;
    }
    let listed = |l: &setup::directory::Listing| l.host.eq_ignore_ascii_case(&from) || l.also.iter().any(|n| n.eq_ignore_ascii_case(&from));
    if servers.iter().any(|(l, _)| listed(l)) {
        return None;
    }
    match servers {
        [(only, _)] => Some(only.host.trim().to_ascii_lowercase()).filter(|h| setup::directory::listable_host(h) && *h != from),
        _ => None,
    }
}

/// The host a server set up as `from` is listed by, when `from` is another of its names.
fn listed_elsewhere(servers: &[(setup::directory::Listing, Option<u32>)], from: &str) -> Option<String> {
    servers
        .iter()
        .find(|(l, _)| !l.host.eq_ignore_ascii_case(from) && l.also.iter().any(|n| n.eq_ignore_ascii_case(from)))
        .map(|(l, _)| l.host.trim().to_ascii_lowercase())
        .filter(|h| setup::directory::listable_host(h))
}
