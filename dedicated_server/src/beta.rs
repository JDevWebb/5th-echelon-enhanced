//! A beta's test server (0.5.7's beta programme, BP6): the coordinator names this server as a
//! beta's test domain, and sends its active members (their identities) with each heartbeat
//! answer (`beta`). Then only they sign in here, to the game and to the API; anyone else is
//! refused with how to ask, and a member removed or paused is signed out.
//!
//! The last programme and members heard are kept in [`FILE`] in the server's directory, so a
//! restart while the coordinator can't be reached doesn't open the server to everyone. An
//! answer without `beta` (not a beta's server, or an older coordinator) opens it again.

use std::collections::HashSet;
use std::sync::Mutex;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// Where the last beta heard is kept, in the server's working directory.
pub const FILE: &str = "beta.json";
/// The most members kept.
const MAX_MEMBERS: usize = 10_000;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    /// The beta this server is the test server of; none: not one, open to all.
    programme: Option<String>,
    members: Vec<String>,
    /// The current build's original game files: (name, its hash's first 16 hex characters),
    /// any of a name's (BP11).
    #[serde(default)]
    game_files: Vec<(String, String)>,
    /// The beta's own files (relative to the game's SYSTEM folder).
    #[serde(default)]
    beta_files: Vec<String>,
    /// Switches for the host's behaviour (BP18), name -> value.
    #[serde(default)]
    switches: std::collections::BTreeMap<String, String>,
    /// The current build, its known issues (title, workaround) and what to test (BP16): the
    /// overlay's Beta tab.
    #[serde(default)]
    build: u64,
    #[serde(default)]
    issues: Vec<(String, String)>,
    #[serde(default)]
    checklist: Vec<String>,
    /// The playtest under way or next within a day (BP12): its switches go over the programme's
    /// while it runs (BP18); the bots it asks for (BP14).
    #[serde(default)]
    playtest: Option<Playtest>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playtest {
    pub id: i64,
    pub starts_at: i64,
    pub ends_at: i64,
    pub about: String,
    #[serde(default)]
    pub modes: String,
    #[serde(default)]
    pub maps: String,
    #[serde(default)]
    pub bots: u32,
    #[serde(default)]
    pub switches: std::collections::BTreeMap<String, String>,
}

impl Playtest {
    pub fn under_way(&self, now: i64) -> bool {
        (self.starts_at..self.ends_at).contains(&now)
    }
}

pub struct Gate {
    kept: Mutex<Kept>,
    path: std::path::PathBuf,
}

static GATE: std::sync::LazyLock<Gate> = std::sync::LazyLock::new(|| {
    if cfg!(test) {
        Gate::new(std::env::temp_dir().join(format!("fe-test-{}-{FILE}", std::process::id())))
    } else {
        Gate::new(FILE)
    }
});

impl Gate {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            kept: Mutex::new(Kept::default()),
            path: path.into(),
        }
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reads its file: the gate holds before the first heartbeat answer.
    pub fn load(&self) {
        if let Some(k) = std::fs::read_to_string(&self.path).ok().and_then(|s| serde_json::from_str::<Kept>(&s).ok()) {
            *self.kept() = k;
        }
    }

    /// Keeps a heartbeat answer's beta (written to its file when it changed). Whether this
    /// server is a beta's test server now.
    pub fn note(&self, answer: &Value) -> bool {
        let beta = &answer["beta"];
        let new = Kept {
            programme: beta["programme"].as_str().filter(|p| !p.is_empty()).map(|p| p.chars().take(32).collect()),
            members: beta["members"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str().filter(|m| identity::is_global_id(m)).map(String::from))
                .take(MAX_MEMBERS)
                .collect(),
            game_files: beta["game_files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| {
                    let (name, sha) = (g["name"].as_str()?, g["sha256"].as_str()?);
                    (sha.len() == 64 && name.len() <= 120).then(|| (name.to_string(), sha[..16].to_ascii_lowercase()))
                })
                .take(200)
                .collect(),
            beta_files: beta["beta_files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| f.as_str().filter(|f| f.len() <= 200).map(String::from))
                .take(64)
                .collect(),
            switches: beta["switches"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.chars().take(32).collect(), v.as_str()?.chars().take(100).collect())))
                .take(32)
                .collect(),
            build: beta["build"].as_u64().unwrap_or(0),
            issues: beta["issues"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| {
                    Some((
                        i["title"].as_str()?.chars().take(120).collect(),
                        i["workaround"].as_str().unwrap_or_default().chars().take(500).collect(),
                    ))
                })
                .take(50)
                .collect(),
            checklist: beta["checklist"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["item"].as_str().map(|s| s.chars().take(200).collect()))
                .take(50)
                .collect(),
            playtest: beta["playtest"].as_object().map(|p| Playtest {
                id: p.get("id").and_then(serde_json::Value::as_i64).unwrap_or(0),
                starts_at: p.get("starts_at").and_then(serde_json::Value::as_i64).unwrap_or(0),
                ends_at: p.get("ends_at").and_then(serde_json::Value::as_i64).unwrap_or(0),
                about: p.get("about").and_then(serde_json::Value::as_str).unwrap_or_default().chars().take(200).collect(),
                modes: p.get("modes").and_then(serde_json::Value::as_str).unwrap_or_default().chars().take(200).collect(),
                maps: p.get("maps").and_then(serde_json::Value::as_str).unwrap_or_default().chars().take(300).collect(),
                bots: p.get("bots").and_then(serde_json::Value::as_u64).map_or(0, |b| b.min(16) as u32),
                switches: p
                    .get("switches")
                    .and_then(serde_json::Value::as_object)
                    .into_iter()
                    .flatten()
                    .filter_map(|(k, v)| Some((k.chars().take(32).collect(), v.as_str()?.chars().take(100).collect())))
                    .take(32)
                    .collect(),
            }),
        };
        let mut k = self.kept();
        if *k != new {
            if let Ok(s) = serde_json::to_string(&new) {
                let _ = std::fs::write(&self.path, s);
            }
            *k = new;
        }
        k.programme.is_some()
    }

    /// The beta this server is the test server of.
    pub fn programme(&self) -> Option<String> {
        self.kept().programme.clone()
    }

    /// What the overlay's Beta tab shows (BP16): the beta, its current build, the build's known
    /// issues and checklist, when this is a beta's test server.
    pub fn info(&self) -> Option<(String, u64, Vec<(String, String)>, Vec<String>)> {
        let k = self.kept();
        k.programme.clone().map(|p| (p, k.build, k.issues.clone(), k.checklist.clone()))
    }

    /// The beta and its switches (BP18), when this is a beta's test server: a playtest's under
    /// way go over the programme's (and say which playtest: `playtest` = its id).
    pub fn switches(&self) -> Option<(String, std::collections::BTreeMap<String, String>)> {
        self.switches_at(identity::now())
    }

    pub fn switches_at(&self, now: i64) -> Option<(String, std::collections::BTreeMap<String, String>)> {
        let k = self.kept();
        let mut s = k.switches.clone();
        if let Some(p) = k.playtest.as_ref().filter(|p| p.under_way(now)) {
            s.extend(p.switches.clone());
            s.insert("playtest".into(), p.id.to_string());
        }
        k.programme.clone().map(|programme| (programme, s))
    }

    /// The playtest under way or next within a day (BP12).
    pub fn playtest(&self) -> Option<Playtest> {
        self.kept().playtest.clone()
    }

    /// Whether the player with identity `id` (none: an account without one) may play here: an
    /// error with what to tell them when this is a beta's server and they aren't a member.
    pub fn admits(&self, id: Option<&str>) -> Result<(), String> {
        let k = self.kept();
        let Some(programme) = k.programme.as_deref() else { return Ok(()) };
        if id.is_some_and(|id| k.members.iter().any(|m| m == id)) {
            Ok(())
        } else {
            Err(message(programme))
        }
    }

    /// Whether a game's files (as its add-on said at sign-in: `files`, none if it said none) are
    /// the originals and the beta's own (BP11): an error with what to tell the player. Nothing to
    /// check when this isn't a beta's server or its build names no original files.
    pub fn files_ok(&self, files: Option<&(Vec<(String, String)>, Vec<String>)>) -> Result<(), String> {
        let k = self.kept();
        if k.programme.is_none() || k.game_files.is_empty() {
            return Ok(());
        }
        files_against(&k.game_files, &k.beta_files, files)
    }
}

/// Whether a game's files (as its add-on said) are only the originals in `game_files` and the
/// beta's own `beta_files` (BP11): an error with what to tell the player.
pub fn files_against(game_files: &[(String, String)], beta_files: &[String], files: Option<&(Vec<(String, String)>, Vec<String>)>) -> Result<(), String> {
    let Some((hashed, others)) = files else {
        return Err("Your game didn't say which files it has: start it from the 5th Echelon launcher, in beta mode.".into());
    };
    for (name, sha) in hashed {
        let known: Vec<&str> = game_files.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, s)| s.as_str()).collect();
        if !known.is_empty() && !known.iter().any(|s| s.eq_ignore_ascii_case(sha)) {
            return Err(format!(
                "{name} isn't the game's original file: beta testing needs the game's own files (repair the game in Steam or Ubisoft Connect)."
            ));
        }
    }
    if let Some(other) = others.iter().find(|o| !beta_files.iter().any(|b| b.eq_ignore_ascii_case(o))) {
        return Err(format!(
            "{other} changes the game: beta testing needs the original files. Move it aside in the launcher (Settings › Beta testing)."
        ));
    }
    Ok(())
}

impl Gate {
    /// Of `online` (each player's id and identity), the ones to sign out: not members of this
    /// server's beta. None when it isn't a beta's server.
    pub fn sign_outs(&self, online: &[(u32, Option<String>)]) -> Vec<u32> {
        let k = self.kept();
        if k.programme.is_none() {
            return vec![];
        }
        let members: HashSet<&str> = k.members.iter().map(String::as_str).collect();
        online
            .iter()
            .filter(|(_, id)| !id.as_deref().is_some_and(|id| members.contains(id)))
            .map(|(u, _)| *u)
            .collect()
    }
}

/// The identities wearing the TESTER tag (BP22), as the coordinator's last pulse answer named
/// them; none from an older coordinator.
static TESTERS: std::sync::LazyLock<std::sync::RwLock<HashSet<String>>> = std::sync::LazyLock::new(Default::default);

/// Takes a pulse's answer: who wears the TESTER tag.
pub fn testers_from_pulse(answer: &Value) {
    let testers: HashSet<String> = answer["testers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(MAX_MEMBERS)
        .map(str::to_string)
        .collect();
    *TESTERS.write().unwrap_or_else(std::sync::PoisonError::into_inner) = testers;
}

/// Whether the player with this identity wears the TESTER tag.
pub fn wears_tag(global_id: &str) -> bool {
    TESTERS.read().unwrap_or_else(std::sync::PoisonError::into_inner).contains(global_id)
}

/// What a player kept out is told.
pub fn message(programme: &str) -> String {
    // Also what a tester removed or paused mid-game reads (the overlay shows it, 0.5.7's gamebox
    // run): the launcher's page has the admins' reason, and takes the game back to normal play.
    format!(
        "This is a test server for the {programme} beta, for its testers only, and this account isn't one (or no longer is). The launcher's Settings › Beta testing says why, asks to join, or goes back to normal play."
    )
}

/// The server's gate (see [`Gate`]).
pub fn gate() -> &'static Gate {
    &GATE
}

/// The listed bot accounts' ids (the dedicated hosts among them), looked up at most once a
/// minute: a search that prefers dedicated hosts needs them for every room it found.
pub fn bot_account_ids(storage: &crate::storage::Storage) -> std::sync::Arc<std::collections::HashSet<u32>> {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;
    use std::time::Instant;
    const FRESH: Duration = Duration::from_secs(60);
    static KEPT: Mutex<Option<(Instant, Arc<std::collections::HashSet<u32>>)>> = Mutex::new(None);
    let mut kept = KEPT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((at, ids)) = kept.as_ref().filter(|(at, _)| at.elapsed() < FRESH) {
        let _ = at;
        return Arc::clone(ids);
    }
    let ids: std::collections::HashSet<u32> = std::fs::read_to_string(BOT_ACCOUNTS)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|name| storage.find_user_id_by_name(name).ok().flatten())
        .collect();
    let ids = Arc::new(ids);
    *kept = Some((Instant::now(), Arc::clone(&ids)));
    ids
}

/// Whether `name` is on this server's [`BOT_ACCOUNTS`] list.
pub fn listed_bot(name: &str) -> bool {
    std::fs::read_to_string(BOT_ACCOUNTS).is_ok_and(|list| is_bot_account(&list, name))
}

/// Whether `user_id`'s game files may play here (BP11, at the game's sign-in). `name` is the
/// account's: a listed bot account (BP14, a playtest's bots or the dedicated host) has no game
/// folder to say, so no files are asked of it.
pub fn files_ok(user_id: u32, name: &str) -> Result<(), String> {
    if GATE.programme().is_some() && listed_bot(name) {
        return Ok(());
    }
    GATE.files_ok(crate::clients::files(user_id).as_ref())?;
    // A release candidate's game on a live server (BP21): the original files and the rc's only.
    if crate::clients::plays_rc(user_id) {
        if let Some((game_files, rc_files)) = crate::clients::rc_files().filter(|(g, _)| !g.is_empty()) {
            return files_against(&game_files, &rc_files, crate::clients::files(user_id).as_ref());
        }
    }
    Ok(())
}

/// The playtests' bot accounts (BP14): the operator lists them, a name a line, in this file in the
/// server's directory on the beta's VPS. They play on the test server without being members; a
/// name merely starting with `Bot-` doesn't.
pub const BOT_ACCOUNTS: &str = "beta-bot-accounts.txt";

/// Whether `name` is one of the listed bot accounts.
pub fn is_bot_account(list: &str, name: &str) -> bool {
    list.lines().map(str::trim).any(|l| !l.is_empty() && !l.starts_with('#') && l.eq_ignore_ascii_case(name))
}

/// Whether `user_id` may play here (the beta gate, by their identity; or a listed bot account).
pub async fn may_play(storage: &crate::storage::Storage, user_id: u32) -> Result<(), String> {
    if GATE.programme().is_none() {
        return Ok(());
    }
    let id = storage.global_id_of(user_id).await.ok().flatten();
    let admitted = GATE.admits(id.as_deref());
    if admitted.is_err() {
        if let (Ok(list), Ok(Some(name))) = (std::fs::read_to_string(BOT_ACCOUNTS), storage.find_username_by_user_id_async(user_id).await) {
            if is_bot_account(&list, &name) {
                return Ok(());
            }
        }
    }
    admitted
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_tester_tag_is_worn_as_the_last_pulse_says() {
        testers_from_pulse(&json!({ "testers": ["AAAA", "BBBB", 7] }));
        assert!(wears_tag("AAAA") && wears_tag("BBBB") && !wears_tag("CCCC"));
        // An older coordinator says nobody.
        testers_from_pulse(&json!({ "actions": [] }));
        assert!(!wears_tag("AAAA"));
    }

    #[test]
    fn only_listed_bot_accounts_are_bots() {
        let list = "# the playtest bots\nBot-1\n bot-2 \n";
        assert!(is_bot_account(list, "Bot-1") && is_bot_account(list, "BOT-2"));
        assert!(!is_bot_account(list, "Bot-3"), "named like one, not listed");
        assert!(!is_bot_account(list, "# the playtest bots"));
    }

    #[test]
    fn a_playtests_switches_go_over_the_programmes_while_it_runs() {
        let gate = Gate::new(std::env::temp_dir().join(format!("fe-playtest-{}.json", std::process::id())));
        gate.note(&json!({ "beta": { "programme": "ded", "members": [], "switches": { "referee": "on", "timeout_s": "30" },
            "playtest": { "id": 4, "starts_at": 1000, "ends_at": 4600, "about": "Blacklist", "bots": 6, "switches": { "referee": "off" } } } }));
        let (_, before) = gate.switches_at(900).unwrap();
        assert_eq!(before.get("referee").map(String::as_str), Some("on"), "not yet: the programme's");
        let (_, during) = gate.switches_at(2000).unwrap();
        assert_eq!(
            (
                during.get("referee").map(String::as_str),
                during.get("timeout_s").map(String::as_str),
                during.get("playtest").map(String::as_str)
            ),
            (Some("off"), Some("30"), Some("4"))
        );
        assert_eq!(gate.playtest().map(|p| p.bots), Some(6));
    }

    #[test]
    fn a_betas_server_keeps_its_switches() {
        let gate = Gate::new(std::env::temp_dir().join(format!("fe-switches-{}.json", std::process::id())));
        assert_eq!(gate.switches(), None, "not a beta's server: none");
        gate.note(&json!({ "beta": { "programme": "ded", "members": [], "switches": { "referee": "on", "timeout_s": "30", "bad": 5 } } }));
        let (programme, s) = gate.switches().unwrap();
        assert_eq!(programme, "ded");
        assert_eq!(
            (s.get("referee").map(String::as_str), s.get("timeout_s").map(String::as_str), s.get("bad")),
            (Some("on"), Some("30"), None)
        );
        gate.note(&json!({}));
        assert_eq!(gate.switches(), None, "no longer a beta's server: none");
    }

    #[test]
    fn a_betas_server_lets_in_its_members_only() {
        let dir = std::env::temp_dir().join(format!("fe-beta-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        let (a, b) = (identity::Identity::generate().global_id(), identity::Identity::generate().global_id());
        let gate = Gate::new(&path);
        assert!(gate.admits(None).is_ok(), "not a beta's server: open");
        assert!(gate.note(&json!({ "beta": { "programme": "dedicated", "members": [a, "not an identity"] } })));
        assert!(gate.admits(Some(&a)).is_ok());
        let refused = gate.admits(Some(&b)).unwrap_err();
        assert!(refused.contains("dedicated beta") && refused.contains("Settings › Beta testing"), "{refused}");
        assert!(gate.admits(None).is_err(), "an account without an identity");
        assert_eq!(gate.sign_outs(&[(1, Some(a.clone())), (2, Some(b.clone())), (3, None)]), vec![2, 3]);

        // Kept across a restart: the gate holds before the coordinator answers.
        let again = Gate::new(&path);
        again.load();
        assert!(again.admits(Some(&b)).is_err() && again.admits(Some(&a)).is_ok());

        // No longer a beta's server: open, nobody signed out.
        assert!(!again.note(&json!({ "maintenance_testers": [] })));
        assert!(again.admits(Some(&b)).is_ok());
        assert!(again.sign_outs(&[(2, Some(b))]).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_betas_server_takes_the_original_files_and_the_betas_own_only() {
        let dir = std::env::temp_dir().join(format!("fe-beta-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gate = Gate::new(dir.join(FILE));
        let exe = "ab".repeat(32);
        let files = |sha: &str, others: &[&str]| {
            (
                vec![("Blacklist_DX11_game.exe".to_string(), sha[..16].to_string())],
                others.iter().map(|o| o.to_string()).collect::<Vec<_>>(),
            )
        };
        // No build's files known yet: nothing to check.
        gate.note(&json!({ "beta": { "programme": "ded", "members": [] } }));
        assert!(gate.files_ok(Some(&files(&"cd".repeat(32), &["dxgi.dll"]))).is_ok());
        gate.note(&json!({ "beta": { "programme": "ded", "members": [],
            "game_files": [{ "name": "Blacklist_DX11_game.exe", "sha256": exe }], "beta_files": ["dedicated/rooms.umd"] } }));
        assert!(gate.files_ok(Some(&files(&exe, &["dedicated/rooms.umd"]))).is_ok(), "the originals and the beta's own");
        assert!(gate
            .files_ok(Some(&files(&"cd".repeat(32), &[])))
            .unwrap_err()
            .contains("Blacklist_DX11_game.exe isn't the game's original"));
        assert!(gate.files_ok(Some(&files(&exe, &["dxgi.dll"]))).unwrap_err().contains("dxgi.dll changes the game"));
        assert!(gate.files_ok(None).is_err(), "a game that said nothing");
        let _ = std::fs::remove_dir_all(dir);
    }
}
