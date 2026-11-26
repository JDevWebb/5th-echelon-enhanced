//! Which launchers and game clients may play here.
//!
//! The launcher and the game's client DLL say their release when they sign in to the API
//! ("launcher/0.3.156", "game/0.3.156"). One older than `[clients] minimum_version` (by
//! default this server's own release) is refused with a message saying what to do, and so
//! is one that says nothing (every client from before this check). The game's own sign-in
//! (the ticket server's Login/LoginEx) carries no version, so it is let through only for an
//! account the current game client signed in to lately, with no outdated one trying since:
//! the client DLL signs in to the API as the game starts, well before the game signs in. A
//! launcher's sign-in doesn't vouch for the game ([`vouches_for_game`]).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use sha2::Digest as _;
use sha2::Sha256;

/// How long a current client's sign-in vouches for the game's (a ticket lasts as long).
pub const VOUCHES_FOR: i64 = 24 * 60 * 60;

static MINIMUM: OnceLock<Option<[u32; 3]>> = OnceLock::new();

/// How long an outdated client that proved its password is refused again without the
/// password being checked (an old client retrying every second costs a hash each time).
const REFUSED_FOR: Duration = Duration::from_secs(60);
/// How long the same outdated sign-in, refused within [`REFUSED_FOR`], waits for its answer.
pub const REFUSED_AGAIN_AFTER: Duration = Duration::from_secs(10);
/// Outdated sign-ins that proved their password lately, by a hash of the name, client and
/// password (only the same three match): when, and the account.
static REFUSED: Mutex<Option<HashMap<[u8; 32], (Instant, u32)>>> = Mutex::new(None);

/// Unix seconds now.
pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// major.minor.patch of a release ("0.3.156", "0.3.156-dev").
pub fn parse(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('-').next()?.split('.').map(|p| p.parse().ok());
    let v = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(v)
}

fn show([major, minor, patch]: [u32; 3]) -> String {
    format!("{major}.{minor}.{patch}")
}

/// Sets the oldest client allowed from `[clients] minimum_version`; returns it, or a
/// complaint about the setting (the server's own release is used then).
pub fn configure(cfg: &crate::config::ClientsConfig) -> Result<Option<String>, String> {
    let own = parse(crate::community_api::RELEASE);
    let (minimum, complaint) = match cfg.minimum_version.as_deref().map(str::trim) {
        None | Some("") => (own, None),
        Some(off) if off.eq_ignore_ascii_case("off") => (None, None),
        Some(v) => match parse(v) {
            Some(v) => (Some(v), None),
            None => (
                own,
                Some(format!(
                    "[clients] minimum_version {v:?} isn't major.minor.patch or \"off\"; using {}",
                    crate::community_api::RELEASE
                )),
            ),
        },
    };
    let _ = MINIMUM.set(minimum);
    complaint.map_or(Ok(minimum.map(show)), Err)
}

/// The oldest client allowed, if there's a limit.
pub fn minimum() -> Option<String> {
    MINIMUM.get().copied().flatten().map(show)
}

/// Whether `client` ("kind/version", as a client signs in with) may sign in; when not, what
/// to tell the player.
pub fn check(client: &str) -> Result<(), String> {
    let Some(minimum) = MINIMUM.get().copied().flatten() else {
        return Ok(());
    };
    let (kind, version) = client.split_once('/').unwrap_or(("", client));
    match parse(version) {
        Some(v) if v >= minimum => Ok(()),
        Some(v) => Err(refusal(kind, &format!("version {}", show(v)), minimum)),
        None => Err(refusal(kind, "an older version", minimum)),
    }
}

/// Whether the oldest client this server lets in is `version` or newer (so every client it
/// lets in does what that release does).
pub fn minimum_at_least(version: [u32; 3]) -> bool {
    MINIMUM.get().copied().flatten().is_some_and(|m| m >= version)
}

fn refusal(kind: &str, what: &str, minimum: [u32; 3]) -> String {
    let fix = if kind == "game" {
        "Start the game with Play in the 5th Echelon launcher to update it: started from Steam or Ubisoft Connect, the game keeps its old add-on"
    } else {
        "Update the launcher (it updates itself when it starts, or download the latest release)"
    };
    format!("This server needs 5th Echelon {} or newer, and this is {what}. {fix}.", show(minimum))
}

/// The refusal of `user`'s outdated game when their launcher is current and running (it
/// made an API call with their token in the last [`LAUNCHER_RUNNING`]; an outdated launcher
/// gets no token): the game was started without it, from Steam or Ubisoft Connect (R16: 17 of
/// 64 players refused as outdated on eu1 never came back).
pub fn started_without_launcher(user: u32, why: String) -> String {
    if last_api_call(user).is_some_and(|at| at.elapsed() < LAUNCHER_RUNNING) {
        return String::from(
            "Your 5th Echelon launcher is up to date, but this game was started without it (from Steam or Ubisoft Connect), so its add-on is the old one. Close the game and press Play in the launcher once: that updates it. To keep starting from Steam, turn on Settings › Game › Start the game through Steam in the launcher.",
        );
    }
    why
}

/// How recent a launcher's API call shows it's running.
const LAUNCHER_RUNNING: Duration = Duration::from_secs(15 * 60);

fn refusal_key(username: &str, client: &str, password: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    for part in [username, client, password] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    h.finalize().into()
}

/// Whether this outdated client signed in with this name and password within the last
/// minute and was refused: if so, what to tell it, without checking the password again.
pub fn refused_lately(username: &str, client: &str, password: &str) -> Option<String> {
    let why = check(client).err()?;
    let key = refusal_key(username, client, password);
    let mut refused = REFUSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = refused.get_or_insert_with(HashMap::new);
    map.retain(|_, (at, _)| at.elapsed() < REFUSED_FOR);
    map.contains_key(&key).then_some(why)
}

/// An outdated client proved the account's password and was refused (and noted as such).
pub fn refused(user_id: u32, username: &str, client: &str, password: &str) {
    let mut refused = REFUSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = refused.get_or_insert_with(HashMap::new);
    // Bounded: one per account and client at most, gone after a minute.
    if map.len() < 10_000 {
        map.insert(refusal_key(username, client, password), (Instant::now(), user_id));
    }
}

/// Whether a current `client`'s sign-in vouches for the game's own (LoginEx): only the game
/// client's ("game/<version>", the hooks DLL signing in as the game starts). A launcher's
/// says nothing of the game the player runs: it let a refused 0.4.3 game in once the
/// player's 0.4.4 launcher signed in.
pub fn vouches_for_game(client: &str) -> bool {
    client.starts_with("game/")
}

/// A current client signed in to the account: an outdated one trying after it must be
/// checked (and noted) again, or the game's sign-in would go by the current one.
pub fn admitted(user_id: u32) {
    let mut refused = REFUSED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(map) = refused.as_mut() {
        map.retain(|_, (_, user)| *user != user_id);
    }
}

/// The game's renderer each account's add-on said at its last sign-in ("dx9", "dx11").
static GRAPHICS: Mutex<Option<HashMap<u32, &'static str>>> = Mutex::new(None);

/// Notes the renderer the game's add-on said it runs on; anything but "dx9" or "dx11" (an
/// older add-on says nothing) forgets the last one.
pub fn note_graphics(user_id: u32, said: &str) {
    let mut graphics = GRAPHICS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = graphics.get_or_insert_with(HashMap::new);
    match said.trim().to_ascii_lowercase().as_str() {
        "dx9" => map.insert(user_id, "dx9"),
        "dx11" => map.insert(user_id, "dx11"),
        _ => map.remove(&user_id),
    };
}

/// The renderer the account's game said at its last sign-in, if it said one.
pub fn graphics(user_id: u32) -> Option<&'static str> {
    GRAPHICS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref()?.get(&user_id).copied()
}

/// The game's files each account's add-on said at its last sign-in (D0, report only): its
/// hashed files as (name, the hash's first 16 hex characters), and the other files' names.
pub(crate) type GameFiles = (Vec<(String, String)>, Vec<String>);
static FILES: Mutex<Option<HashMap<u32, GameFiles>>> = Mutex::new(None);

/// The most hashed files, and other files' names, kept for one account.
const MOST_FILES: usize = 32;
const MOST_OTHER_FILES: usize = 16;

/// Notes the game's files its add-on hashed (`files`) and named (`others`): only well-formed
/// entries, a few dozen at most. An add-on saying none (an older one, or one still hashing)
/// forgets the last.
pub fn note_files(user_id: u32, files: &[server_api::users::GameFile], others: &[String]) {
    let name_ok = |n: &str| !n.is_empty() && n.len() <= 32 && n.chars().all(|c| c.is_ascii_alphanumeric() || "._-/ ".contains(c)) && !n.contains("..");
    let sha_ok = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let hashed: Vec<(String, String)> = files
        .iter()
        .filter(|f| name_ok(&f.name) && sha_ok(&f.sha256))
        .take(MOST_FILES)
        .map(|f| (f.name.clone(), f.sha256[..16].to_ascii_lowercase()))
        .collect();
    let others: Vec<String> = others.iter().filter(|n| name_ok(n)).take(MOST_OTHER_FILES).cloned().collect();
    let mut kept = FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = kept.get_or_insert_with(HashMap::new);
    if hashed.is_empty() && others.is_empty() {
        map.remove(&user_id);
    } else {
        map.insert(user_id, (hashed, others));
    }
}

/// The game's files its add-on said at its last sign-in: (name, the hash's first 16 hex
/// characters) and the other files' names.
pub fn files(user_id: u32) -> Option<GameFiles> {
    FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref()?.get(&user_id).cloned()
}

/// The game's files as a `game_files` event's detail: each hashed file by name (its hash's
/// first 16 hex characters), and `others`, the other files' names joined. `None` when its
/// add-on said none.
pub fn files_detail(user_id: u32) -> Option<serde_json::Value> {
    let kept = FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (hashed, others) = kept.as_ref()?.get(&user_id)?;
    let mut detail = serde_json::Map::new();
    for (name, sha) in hashed {
        detail.insert(name.clone(), sha.clone().into());
    }
    if !others.is_empty() {
        let mut joined = others.join(", ");
        if joined.len() > 200 {
            joined.truncate(joined[..200].rfind(", ").unwrap_or(0));
            joined.push_str(", …");
        }
        detail.insert("others".into(), joined.into());
    }
    Some(detail.into())
}

/// Whether a refusal of `who` is worth a line in the log: once an hour each. A game or
/// launcher not yet updated retries every few seconds (Renegade's 0.4.1 game: 494 times in
/// half an hour, eu1, 2026-10-06), and each was a warning; the Sessions page still counts them.
pub fn worth_saying(who: &str) -> bool {
    static SAID: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = said.get_or_insert_with(HashMap::new);
    let key = who.to_lowercase();
    if map.get(&key).is_some_and(|at| at.elapsed() < SAY_REFUSALS_EVERY) {
        return false;
    }
    if map.len() >= 10_000 {
        map.retain(|_, at| at.elapsed() < SAY_REFUSALS_EVERY);
        // Still full (someone filling it with names): say it, rather than hide refusals.
        if map.len() >= 10_000 {
            return true;
        }
    }
    map.insert(key, Instant::now());
    true
}

const SAY_REFUSALS_EVERY: Duration = Duration::from_secs(3600);

/// How long an API sign-in vouches for its address (see [`address_proven`]).
const API_ADDRESS_FOR: Duration = Duration::from_secs(600);
/// Addresses kept per player (a VPN rotating through a few).
const API_ADDRESSES_KEPT: usize = 4;

fn api_addresses() -> std::sync::MutexGuard<'static, HashMap<u32, Vec<(std::net::IpAddr, Instant)>>> {
    static ADDRESSES: std::sync::LazyLock<Mutex<HashMap<u32, Vec<(std::net::IpAddr, Instant)>>>> = std::sync::LazyLock::new(Mutex::default);
    ADDRESSES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `user` signed in to the API (over TLS, with their password or identity key) from `ip`.
pub fn note_api_address(user: u32, ip: std::net::IpAddr) {
    let ip = ip.to_canonical();
    let mut all = api_addresses();
    if all.len() >= 100_000 {
        all.retain(|_, list| list.iter().any(|(_, at)| at.elapsed() < API_ADDRESS_FOR));
    }
    let list = all.entry(user).or_default();
    // An API sign-in from another address than the last within the window (0.5.6's IP): the
    // player's address moved during their session.
    let moved_from = list.iter().rev().find(|(_, at)| at.elapsed() < API_ADDRESS_FOR).map(|(a, _)| *a).filter(|a| *a != ip);
    list.retain(|(a, at)| *a != ip && at.elapsed() < API_ADDRESS_FOR);
    if list.len() >= API_ADDRESSES_KEPT {
        list.remove(0);
    }
    list.push((ip, Instant::now()));
    drop(all);
    if let Some(from) = moved_from {
        crate::address_change::api_moved(user, from, ip);
    }
}

/// Whether `ip` is `user`'s by their API sign-in from there in the last ten minutes: the game's
/// ticket is good from there, wherever it was issued. A sign-in over TLS can't be replayed by
/// someone who saw the game's readable one (quazal's `TICKET_ADDRESS_PROVEN`).
pub fn address_proven(user: u32, ip: std::net::IpAddr) -> bool {
    let ip = ip.to_canonical();
    api_addresses()
        .get(&user)
        .is_some_and(|list| list.iter().any(|(a, at)| *a == ip && at.elapsed() < API_ADDRESS_FOR))
}

fn api_calls() -> std::sync::MutexGuard<'static, HashMap<u32, Instant>> {
    static CALLS: std::sync::LazyLock<Mutex<HashMap<u32, Instant>>> = std::sync::LazyLock::new(Mutex::default);
    CALLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `user`'s launcher (or overlay) made an API call with their token.
pub fn note_api_call(user: u32) {
    let now = Instant::now();
    let mut calls = api_calls();
    if calls.len() >= 4096 {
        calls.retain(|_, at| now.duration_since(*at) < API_ADDRESS_FOR);
    }
    calls.insert(user, now);
}

/// When `user`'s launcher last made an API call with their token (lately, when many have).
pub fn last_api_call(user: u32) -> Option<Instant> {
    api_calls().get(&user).copied()
}

/// What the network's coordinator says of client builds (its heartbeat answer's `clients`):
/// the mode, the SHA-256 of its signed releases' client files, and the identities allowed
/// others. Nothing judged until it has said.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BuildRules {
    pub mode: BuildMode,
    pub builds: std::collections::HashSet<String>,
    pub allowed: std::collections::HashSet<String>,
    /// Release candidates (0.5.7's BP21): their DLLs' SHA-256, played only by their testers.
    pub rc: Option<Rc>,
}

/// A release candidates' programme as the coordinator says it (BP21).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Rc {
    pub builds: std::collections::HashSet<String>,
    pub members: std::collections::HashSet<String>,
    /// The original game files (name, its hash's first 16 hex characters) and the rc's own files,
    /// for the file check at the game's sign-in (BP11, on live servers for rc players).
    pub game_files: Vec<(String, String)>,
    pub beta_files: Vec<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BuildMode {
    #[default]
    Off,
    Report,
    Enforce,
}

static BUILD_RULES: std::sync::RwLock<Option<BuildRules>> = std::sync::RwLock::new(None);

/// At most this many builds and allowed identities are taken from an answer.
const MAX_BUILDS: usize = 64;
const MAX_ALLOWED: usize = 2000;

/// Takes the rules from a heartbeat answer (absent: an older coordinator, nothing judged).
pub fn note_build_rules(answer: &serde_json::Value) {
    let rules = &answer["clients"];
    let mode = match rules["mode"].as_str() {
        Some("report") => BuildMode::Report,
        Some("enforce") => BuildMode::Enforce,
        _ => BuildMode::Off,
    };
    let strings = |v: &serde_json::Value, max: usize, ok: fn(&str) -> bool| -> std::collections::HashSet<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str())
            .filter(|s| ok(s))
            .take(max)
            .map(str::to_string)
            .collect()
    };
    let sha = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    let builds = strings(&rules["builds"], MAX_BUILDS, sha);
    let allowed = strings(&rules["allowed"], MAX_ALLOWED, identity::is_global_id);
    // No release builds to go by: nothing can be judged.
    let mode = if builds.is_empty() { BuildMode::Off } else { mode };
    let rc = rules["rc"].is_object().then(|| Rc {
        builds: strings(&rules["rc"]["builds"], MAX_BUILDS, sha),
        members: strings(&rules["rc"]["members"], MAX_ALLOWED, identity::is_global_id),
        game_files: rules["rc"]["game_files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| {
                let (name, sha) = (g["name"].as_str()?, g["sha256"].as_str()?);
                (sha.len() == 64 && name.len() <= 120).then(|| (name.to_string(), sha[..16].to_ascii_lowercase()))
            })
            .take(200)
            .collect(),
        beta_files: rules["rc"]["beta_files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f.as_str().filter(|f| f.len() <= 200).map(String::from))
            .take(64)
            .collect(),
    });
    *BUILD_RULES.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(BuildRules { mode, builds, allowed, rc });
}

/// What a sign-in's build is to the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// A signed release's, an allowed identity, or nothing to judge by.
    Fine,
    /// Not a release's: `why` ("no fingerprint", a client before 0.4.5; "not a release"),
    /// and whether the network refuses it.
    Unverified { why: &'static str, enforced: bool },
}

/// Judges a sign-in by its build's SHA-256 (`build`) and the player's identity. A release
/// candidate's build (BP21) is its testers' only, whatever the mode.
pub fn judge(build: &str, identity: Option<&str>) -> Verdict {
    let rules = BUILD_RULES.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    rules.as_ref().map_or(Verdict::Fine, |r| judge_with(r, build, identity))
}

/// [`judge`] by `rules`.
pub fn judge_with(rules: &BuildRules, build: &str, identity: Option<&str>) -> Verdict {
    if let Some(rc) = rules.rc.as_ref().filter(|rc| rc.builds.contains(&build.to_ascii_lowercase())) {
        return if identity.is_some_and(|i| rc.members.contains(i)) {
            Verdict::Fine
        } else {
            Verdict::Unverified {
                why: "a release candidate's build, for its testers only",
                enforced: true,
            }
        };
    }
    if rules.mode == BuildMode::Off || rules.builds.contains(&build.to_ascii_lowercase()) || identity.is_some_and(|i| rules.allowed.contains(i)) {
        return Verdict::Fine;
    }
    Verdict::Unverified {
        why: if build.is_empty() { "no fingerprint: a client before 0.4.5" } else { "not a release" },
        enforced: rules.mode == BuildMode::Enforce,
    }
}

/// Whether `build` is a release candidate's (BP21).
pub fn is_rc_build(build: &str) -> bool {
    BUILD_RULES
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|r| r.rc.as_ref())
        .is_some_and(|rc| rc.builds.contains(&build.to_ascii_lowercase()))
}

/// The release candidates' file lists (BP21), if there are any.
pub fn rc_files() -> Option<(Vec<(String, String)>, Vec<String>)> {
    BUILD_RULES
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|r| r.rc.as_ref())
        .map(|rc| (rc.game_files.clone(), rc.beta_files.clone()))
}

fn rc_players() -> std::sync::MutexGuard<'static, std::collections::HashSet<u32>> {
    static PLAYERS: std::sync::LazyLock<Mutex<std::collections::HashSet<u32>>> = std::sync::LazyLock::new(Mutex::default);
    PLAYERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Notes whether `user`'s game signed in with a release candidate's build (its files are checked
/// at the game's sign-in then).
pub fn note_rc(user: u32, rc: bool) {
    let mut p = rc_players();
    if rc {
        p.insert(user);
    } else {
        p.remove(&user);
    }
}

/// Whether `user`'s game is a release candidate's build.
pub fn plays_rc(user: u32) -> bool {
    rc_players().contains(&user)
}

#[cfg(test)]
mod tests {
    /// BP21: a release candidate's build plays for its testers only, whatever the mode; a
    /// release's and an allowed identity's as before.
    #[test]
    fn a_release_candidate_is_its_testers_only() {
        use super::*;
        let (rc_build, tester, other) = ("c".repeat(64), identity::Identity::generate().global_id(), identity::Identity::generate().global_id());
        let rules = BuildRules {
            mode: BuildMode::Off,
            builds: ["a".repeat(64)].into_iter().collect(),
            allowed: Default::default(),
            rc: Some(Rc {
                builds: [rc_build.clone()].into_iter().collect(),
                members: [tester.clone()].into_iter().collect(),
                ..Rc::default()
            }),
        };
        assert_eq!(judge_with(&rules, &rc_build, Some(&tester)), Verdict::Fine);
        assert!(
            matches!(judge_with(&rules, &rc_build, Some(&other)), Verdict::Unverified { enforced: true, .. }),
            "even with the mode off"
        );
        assert!(matches!(judge_with(&rules, &rc_build, None), Verdict::Unverified { enforced: true, .. }));
        assert_eq!(judge_with(&rules, &"b".repeat(64), Some(&other)), Verdict::Fine, "mode off: other builds aren't judged");
    }

    /// The coordinator's rules: a release's build, an allowed identity or no rules at all pass;
    /// anything else is reported, and refused only when enforced. (Report mode here: other
    /// tests sign in meanwhile, and report never refuses.)
    #[test]
    fn builds_are_judged_by_the_coordinators_rules() {
        use super::judge;
        use super::note_build_rules;
        use super::Verdict;
        let release = "a".repeat(64);
        let dev = identity::Identity::generate().global_id();
        assert_eq!(judge("", None), Verdict::Fine, "nothing said yet: nothing judged");
        note_build_rules(&serde_json::json!({ "clients": { "mode": "report", "builds": [release, "nothex"], "allowed": [dev, "x"] } }));
        assert_eq!(judge(&release, None), Verdict::Fine);
        assert_eq!(judge(&release.to_ascii_uppercase(), None), Verdict::Fine, "as hex, either case");
        assert_eq!(judge(&"b".repeat(64), Some(&dev)), Verdict::Fine, "an allowed developer");
        assert_eq!(
            judge(&"b".repeat(64), None),
            Verdict::Unverified {
                why: "not a release",
                enforced: false
            }
        );
        assert_eq!(
            judge("", None),
            Verdict::Unverified {
                why: "no fingerprint: a client before 0.4.5",
                enforced: false
            }
        );
        // No release builds to go by: off, whatever the mode says.
        note_build_rules(&serde_json::json!({ "clients": { "mode": "enforce", "builds": [] } }));
        assert_eq!(judge("", None), Verdict::Fine);
        note_build_rules(&serde_json::json!({}));
        assert_eq!(judge("", None), Verdict::Fine, "an older coordinator says nothing");
    }
    use super::*;

    #[test]
    fn api_calls_are_noted_per_player() {
        let (me, other) = (930_101, 930_102);
        let before = Instant::now();
        note_api_call(me);
        assert!(last_api_call(me).is_some_and(|t| t >= before));
        assert_eq!(last_api_call(other), None);
    }

    #[test]
    fn an_api_sign_in_vouches_for_its_address() {
        let (me, other) = (930_001, 930_002);
        let here: std::net::IpAddr = "198.51.100.20".parse().unwrap();
        assert!(!address_proven(me, here));
        note_api_address(me, "::ffff:198.51.100.20".parse().unwrap());
        assert!(address_proven(me, here), "either way of writing it");
        assert!(!address_proven(other, here), "only for the account that signed in");
        assert!(!address_proven(me, "198.51.100.21".parse().unwrap()));
        for i in 0..5u8 {
            note_api_address(me, std::net::IpAddr::from([203, 0, 113, i]));
        }
        assert!(!address_proven(me, here), "a few addresses kept, the oldest go");
    }

    #[test]
    fn a_refusal_is_said_once_an_hour() {
        assert!(worth_saying("Clients-Test-Renegade"));
        assert!(!worth_saying("clients-test-renegade"), "the same player, any case");
        assert!(worth_saying("Clients-Test-Other"));
    }

    #[test]
    fn versions_parse() {
        assert_eq!(parse("0.3.156"), Some([0, 3, 156]));
        assert_eq!(parse("0.3.156-dev"), Some([0, 3, 156]));
        assert_eq!(parse("0.3"), None);
        assert_eq!(parse("0.3.1.2"), None);
        assert_eq!(parse(""), None);
        assert!([0, 3, 99] < [0, 3, 156] && [0, 4, 0] > [0, 3, 156]);
    }

    #[test]
    fn outdated_refusals_are_remembered_for_the_same_credentials() {
        let _ = MINIMUM.set(Some([0, 4, 1]));
        assert_eq!(refused_lately("ana", "launcher/0.4.0", "secret1"), None);
        refused(7, "ana", "launcher/0.4.0", "secret1");
        assert!(refused_lately("ana", "launcher/0.4.0", "secret1").is_some());
        // Another password, client or name goes through the full check.
        assert_eq!(refused_lately("ana", "launcher/0.4.0", "secret2"), None);
        assert_eq!(refused_lately("ana", "game/0.4.0", "secret1"), None);
        assert_eq!(refused_lately("bob", "launcher/0.4.0", "secret1"), None);
        // A current client: never refused from memory.
        assert_eq!(refused_lately("ana", "launcher/0.4.1", "secret1"), None);
        // A current client signing in to the account clears it.
        admitted(7);
        assert_eq!(refused_lately("ana", "launcher/0.4.0", "secret1"), None);
    }

    /// The game's files are kept as the add-on said them, short: bad names and hashes are
    /// left out, and an add-on saying none forgets the last.
    #[test]
    fn the_games_files_are_kept_short() {
        use super::files_detail;
        use super::note_files;
        let file = |name: &str, sha: &str| server_api::users::GameFile {
            name: name.into(),
            size: 1,
            sha256: sha.into(),
        };
        let a = "A".repeat(64);
        note_files(
            900_101,
            &[
                file("Blacklist_game.exe", &a),
                file("../evil.dll", &a),
                file("UMDs/lobby.umd", "short"),
                file("UMDs/menu.umd", &"b".repeat(64)),
            ],
            &["PEC.ini".into(), "bad\\name".into()],
        );
        assert_eq!(
            files_detail(900_101),
            Some(serde_json::json!({ "Blacklist_game.exe": "aaaaaaaaaaaaaaaa", "UMDs/menu.umd": "bbbbbbbbbbbbbbbb", "others": "PEC.ini" }))
        );
        note_files(900_101, &[], &[]);
        assert_eq!(files_detail(900_101), None, "an older add-on says nothing");
        let many: Vec<String> = (0..16).map(|i| format!("some-long-mod-name-{i:02}.dll")).collect();
        note_files(900_102, &[], &many);
        let others = files_detail(900_102).unwrap()["others"].as_str().unwrap().to_string();
        assert!(others.len() <= 205 && others.ends_with(", …"), "{others}");
    }

    /// The renderer the game said is kept for its sign-in event, only as "dx9" or "dx11"; an
    /// older add-on, saying nothing, forgets the last one.
    #[test]
    fn the_games_renderer_is_kept_as_said() {
        use super::graphics;
        use super::note_graphics;
        assert_eq!(graphics(900_001), None);
        note_graphics(900_001, "DX11");
        assert_eq!(graphics(900_001), Some("dx11"));
        note_graphics(900_002, "dx9");
        assert_eq!(graphics(900_002), Some("dx9"));
        note_graphics(900_001, "vulkan");
        assert_eq!(graphics(900_001), None, "only the two the game has");
        note_graphics(900_002, "");
        assert_eq!(graphics(900_002), None, "an older add-on says nothing");
    }
}
