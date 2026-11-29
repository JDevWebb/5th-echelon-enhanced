//! The beta programme in the launcher (0.5.7): asking to join (BP3), beta mode (BP5) and the
//! original-files check (BP11). The requests are `setup::beta`'s; the coordinator's side is
//! `coordinator::beta`.
//!
//! **Beta mode** (toggle in place): the beta's build is checked (the beta key's signature over
//! its manifest, never a lower build than the one in place, every file's SHA-256 before anything
//! is touched), then each game file it replaces is kept in `5e-stable/` under the game's SYSTEM
//! folder, and the beta's files go in. [`STATE`] says what's in place; "Back to normal play" puts
//! the kept files back (each checked against its hash) and takes away the ones the beta added. A
//! switch cut short (a crash, the power) is found by [`STATE`] at the next start and undone
//! ([`recover`]).
//!
//! **Original files only (BP11):** in beta mode the game folder must hold the original game
//! files (the manifest's `game_files`), 5th Echelon's own, and the beta's, nothing else that
//! changes the game ([`check_files`]). Mods aren't deleted: they can be moved into
//! `5e-mods-aside/` and are put back when beta mode ends.

use std::path::Path;
use std::path::PathBuf;

use hooks_config::beta::Manifest;
use serde::Deserialize;
use serde::Serialize;

/// What's in place, beside the game's files.
pub const STATE: &str = "beta-state.json";
/// Where the files a beta replaced are kept.
pub const STABLE: &str = "5e-stable";
/// Where mods are moved while beta mode is on.
pub const ASIDE: &str = "5e-mods-aside";

/// Beta mode's state, as kept in [`STATE`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub programme: String,
    pub build: u64,
    /// The beta's test server (from the signed manifest).
    pub domain: String,
    /// `installing` while the switch is under way; `on` once it's done.
    pub phase: String,
    /// The beta's files in place (relative to the SYSTEM folder) and their hashes as manifested.
    pub files: Vec<Placed>,
    /// Mods moved aside (relative to the SYSTEM folder).
    #[serde(default)]
    pub aside: Vec<String>,
    /// The build's manifest, as signed: its original game files' hashes for the check before
    /// each Play (BP11).
    #[serde(default)]
    pub manifest: String,
    /// The server played on before beta mode: chosen again when it ends.
    #[serde(default)]
    pub previous_server: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    pub path: String,
    /// The game file it replaced: its hash, kept in [`STABLE`]; none when the beta added it.
    pub replaced: Option<String>,
}

/// The beta's state in `system` (the game's SYSTEM folder), if beta mode is on (or was being
/// switched).
pub fn state(system: &Path) -> Option<State> {
    std::fs::read(system.join(STATE)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

fn write_state(system: &Path, s: &State) -> Result<(), String> {
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    write_whole(&system.join(STATE), text.as_bytes())
}

/// Writes `data` at `path` whole or not at all (a temporary file, then a rename).
fn write_whole(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let part = path.with_extension("5e-part");
    std::fs::write(&part, data).map_err(|e| format!("{}: {e}", part.display()))?;
    std::fs::rename(&part, path).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        format!("{}: {e}", path.display())
    })
}

/// Whether beta mode `s` is a release candidate's (BP21: its build's version is a release's with
/// `-rc`, e.g. `0.5.7-rc.1`) that `own_release` (this launcher's) is or has passed.
pub fn rc_superseded(s: &State, own_release: &str) -> bool {
    let version = hooks_config::beta::parse(s.manifest.as_bytes()).map(|m| m.version).unwrap_or_default();
    let Some((base, _)) = version.split_once("-rc") else { return false };
    let parse = |v: &str| -> Option<[u32; 3]> {
        let mut p = v.split('-').next()?.split('.').map(|x| x.parse().ok());
        Some([p.next()??, p.next()??, p.next()??])
    };
    match (parse(base), parse(own_release)) {
        (Some(rc), Some(own)) => own >= rc && !own_release.contains("-rc") && !own_release.ends_with("-dev"),
        _ => false,
    }
}

/// A manifest path (`src/SYSTEM/...`) relative to the SYSTEM folder.
fn relative(path: &str) -> Option<&str> {
    path.strip_prefix(hooks_config::beta::SYSTEM)
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// A build checked and downloaded, ready to put in.
pub struct Ready {
    pub manifest: Manifest,
    /// Each file's path (relative to the SYSTEM folder) and bytes, every one checked.
    pub files: Vec<(String, Vec<u8>)>,
}

/// Checks a build the coordinator handed out: `keys` (normally `identity::BETA_KEYS`) signed its
/// manifest exactly; it's `programme`'s; it isn't lower than the build in place in `system`,
/// unless the one in place is among `pulled` (BP17: pulled or retired, so back to this one).
pub fn check_build(system: &Path, programme: &str, manifest: &str, signature: &str, keys: &[&str], pulled: &[i64]) -> Result<Manifest, String> {
    if !identity::beta_signed(keys, manifest.as_bytes(), signature) {
        return Err("The beta's build isn't signed with the beta key: not installed.".into());
    }
    let m = hooks_config::beta::parse(manifest.as_bytes()).map_err(|e| format!("The beta's build isn't one the launcher can use: {e}."))?;
    if m.programme != programme {
        return Err("The build is another beta's: not installed.".into());
    }
    if let Some(s) = state(system) {
        let in_place_pulled = i64::try_from(s.build).is_ok_and(|b| pulled.contains(&b));
        if s.programme == programme && s.phase == "on" && m.build < s.build && !in_place_pulled {
            return Err(format!("Build {} is older than build {} in place: not installed.", m.build, s.build));
        }
    }
    Ok(m)
}

/// A member's manifest as the coordinator handed it out (BP23): its text exactly as signed, the
/// watermark key's signature, the keys taken (normally `identity::WATERMARK_KEYS`) and the
/// player's own identity.
pub struct Member<'a> {
    pub manifest: Option<&'a str>,
    pub signature: Option<&'a str>,
    pub keys: &'a [&'a str],
    pub identity: &'a str,
}

/// The downloaded files checked against the manifest: each one there, its size and hash right
/// (a file with a mark slot: with the slot zeroed). A file with a slot must also be the marked
/// copy `member`'s manifest names for this player (whole), with a mark in its slot: the beta
/// key's manifest vouches for every byte but the mark, the watermark key's for the mark.
pub fn check_downloads(m: &Manifest, downloaded: Vec<(String, Vec<u8>)>, member: &Member) -> Result<Ready, String> {
    let marked = if m.files.iter().any(|f| f.slot.is_some()) {
        let (Some(text), Some(sig)) = (member.manifest, member.signature) else {
            return Err("The build's marked files came without the coordinator's word for them: not installed.".into());
        };
        if !identity::beta_member_signed(member.keys, text.as_bytes(), sig) {
            return Err("The marked files aren't signed with the coordinator's watermark key: not installed.".into());
        }
        let mm = hooks_config::beta::parse_member(text.as_bytes()).map_err(|e| format!("{e}: not installed."))?;
        if mm.programme != m.programme || mm.build != m.build || mm.identity != member.identity {
            return Err("The marked files were handed out for another build or player: not installed.".into());
        }
        mm.files
    } else {
        Vec::new()
    };
    let mut files = Vec::new();
    for f in &m.files {
        let Some((_, data)) = downloaded.iter().find(|(p, _)| *p == f.path) else {
            return Err(format!("{} didn't download.", f.path));
        };
        if !hooks_config::beta::matches(f, data) {
            return Err(format!("{} isn't the file the build names (its size or hash differs): not installed.", f.path));
        }
        if let Some(slot) = f.slot {
            let named = marked.iter().find(|x| x.path == f.path).is_some_and(|x| x.sha256 == hooks_config::beta::sha256_hex(data));
            let has_mark = hooks_config::beta::slot_bytes(data, slot).and_then(hooks_config::beta::Mark::read).is_some();
            if !named || !has_mark {
                return Err(format!("{} isn't the copy handed out to you: not installed.", f.path));
            }
        }
        let rel = relative(&f.path).ok_or_else(|| format!("{}: not in src/SYSTEM", f.path))?;
        files.push((rel.to_string(), data.clone()));
    }
    Ok(Ready { manifest: m.clone(), files })
}

/// Puts a checked build in `system`: keeps each file it replaces in [`STABLE`] (once: a newer
/// build over an older one keeps the original game file, not the older build's), then writes
/// the beta's files. A build already in place is replaced.
pub fn install(system: &Path, ready: &Ready) -> Result<State, String> {
    let previous = state(system).filter(|s| s.phase == "on");
    let mut placed = Vec::new();
    for (rel, _) in &ready.files {
        // Replaced before by an earlier build: that game file stays the one kept.
        let earlier = previous.as_ref().and_then(|s| s.files.iter().find(|p| p.path == *rel).cloned());
        let replaced = match earlier {
            Some(p) => p.replaced,
            None => match std::fs::read(system.join(rel)) {
                Ok(bytes) => Some(sha256_hex(&bytes)),
                Err(_) => None,
            },
        };
        placed.push(Placed { path: rel.clone(), replaced });
    }
    // An earlier build's files the new one doesn't carry go back as they were.
    if let Some(prev) = &previous {
        for p in &prev.files {
            if !placed.iter().any(|n| n.path == p.path) {
                put_back(system, p)?;
            }
        }
    }
    let mut s = State {
        programme: ready.manifest.programme.clone(),
        build: ready.manifest.build,
        domain: ready.manifest.domain.clone(),
        phase: "installing".into(),
        files: placed.clone(),
        aside: previous.as_ref().map(|p| p.aside.clone()).unwrap_or_default(),
        manifest: serde_json::to_string(&ready.manifest).unwrap_or_default(),
        previous_server: previous.map(|p| p.previous_server).unwrap_or_default(),
    };
    write_state(system, &s)?;
    for (p, (rel, data)) in placed.iter().zip(&ready.files) {
        let target = system.join(rel);
        let kept = system.join(STABLE).join(rel);
        if p.replaced.is_some() && !kept.exists() {
            let bytes = std::fs::read(&target).map_err(|e| format!("{}: {e}", target.display()))?;
            write_whole(&kept, &bytes)?;
        }
        write_whole(&target, data)?;
    }
    // The build's own signed settings, for its DLL (none: no file).
    let settings = system.join(hooks_config::beta::SETTINGS_FILE);
    if ready.manifest.settings.is_empty() {
        let _ = std::fs::remove_file(&settings);
    } else {
        write_whole(&settings, hooks_config::beta::settings_toml(&ready.manifest.settings).as_bytes())?;
    }
    s.phase = "on".into();
    write_state(system, &s)?;
    Ok(s)
}

/// One beta file taken away: the game file it replaced back from [`STABLE`] (checked), or the
/// file removed when the beta added it.
fn put_back(system: &Path, p: &Placed) -> Result<(), String> {
    let target = system.join(&p.path);
    match &p.replaced {
        Some(hash) => {
            let kept = system.join(STABLE).join(&p.path);
            let bytes = std::fs::read(&kept).map_err(|_| format!("The kept copy of {} is missing: repair it from the 5th Echelon release.", p.path))?;
            if sha256_hex(&bytes) != *hash {
                return Err(format!("The kept copy of {} changed: repair it from the 5th Echelon release.", p.path));
            }
            write_whole(&target, &bytes)?;
            let _ = std::fs::remove_file(&kept);
        }
        None => {
            let _ = std::fs::remove_file(&target);
        }
    }
    Ok(())
}

/// "Back to normal play": the game's own files back, the beta's taken away, mods put back, and
/// beta mode off. The files that couldn't be put back are said (the launcher repairs its own
/// from its release; a game file needs the game's own repair).
pub fn restore(system: &Path) -> Result<(), String> {
    let Some(s) = state(system) else { return Ok(()) };
    let mut failed = Vec::new();
    for p in &s.files {
        if let Err(e) = put_back(system, p) {
            failed.push(e);
        }
    }
    if let Err(e) = put_back_aside(system, &s.aside) {
        failed.push(e);
    }
    if !failed.is_empty() {
        // Kept: the next try knows what's still to put back.
        return Err(failed.join(" "));
    }
    let _ = std::fs::remove_file(system.join(STATE));
    let _ = std::fs::remove_dir_all(system.join(STABLE));
    let _ = std::fs::remove_file(system.join(hooks_config::beta::SETTINGS_FILE));
    Ok(())
}

/// At the launcher's start: a switch cut short is undone (the files it had written go back).
/// Whether there was one.
pub fn recover(system: &Path) -> Result<bool, String> {
    match state(system) {
        Some(s) if s.phase != "on" => restore(system).map(|()| true),
        _ => Ok(false),
    }
}

/// Something in the game folder that keeps beta mode from starting (BP11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Relative to the SYSTEM folder.
    pub name: String,
    /// What's wrong, in the player's words.
    pub why: String,
    /// A mod the launcher can move aside (rather than a changed game file).
    pub movable: bool,
}

/// The game folder against the build (BP11): every original game file the manifest names that's
/// here must have one of its hashes, and nothing else that changes the game may be here but
/// 5th Echelon's and the beta's own. `files` is `hooks_config::game_files::look`'s answer.
pub fn check_files(m: &Manifest, files: &hooks_config::game_files::Files) -> Vec<Problem> {
    let mut problems = Vec::new();
    for h in &files.hashed {
        let known: Vec<&str> = m.game_files.iter().filter(|g| g.name.eq_ignore_ascii_case(&h.name)).map(|g| g.sha256.as_str()).collect();
        if !known.is_empty() && !known.iter().any(|k| k.eq_ignore_ascii_case(&h.sha256)) {
            problems.push(Problem {
                name: h.name.clone(),
                why: format!(
                    "{} isn't the game's original file. Beta testing needs the game's own files: repair the game in Steam or Ubisoft Connect.",
                    h.name
                ),
                movable: false,
            });
        }
    }
    let beta: Vec<&str> = m.files.iter().filter_map(|f| relative(&f.path)).collect();
    for other in &files.others {
        if beta.iter().any(|b| b.eq_ignore_ascii_case(other)) {
            continue;
        }
        problems.push(Problem {
            name: other.clone(),
            why: format!("{other} changes the game (a mod, an overlay or a fix): beta testing needs the game's original files. Move it aside, or out of the game folder."),
            movable: true,
        });
    }
    problems
}

/// Moves mods (relative to `system`) into [`ASIDE`], noted in the state so they go back when
/// beta mode ends. The ones moved.
pub fn move_aside(system: &Path, names: &[String]) -> Result<Vec<String>, String> {
    let mut moved = Vec::new();
    for name in names {
        if name.contains("..") || Path::new(name).is_absolute() {
            continue;
        }
        let from = system.join(name);
        let to = system.join(ASIDE).join(name);
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&from, &to).map_err(|e| format!("{name} couldn't be moved aside: {e}"))?;
        moved.push(name.clone());
    }
    if let Some(mut s) = state(system) {
        s.aside.extend(moved.iter().cloned());
        write_state(system, &s)?;
    }
    Ok(moved)
}

fn put_back_aside(system: &Path, names: &[String]) -> Result<(), String> {
    let mut failed = Vec::new();
    for name in names {
        let from = system.join(ASIDE).join(name);
        if from.exists() && std::fs::rename(&from, system.join(name)).is_err() {
            failed.push(name.clone());
        }
    }
    if failed.is_empty() {
        let _ = std::fs::remove_dir_all(system.join(ASIDE));
        Ok(())
    } else {
        Err(format!("{} couldn't be put back from {ASIDE}.", failed.join(", ")))
    }
}

/// Before Play in beta mode (BP5, BP11): only on the beta's test server, and only with the
/// original game files and the beta's own. `None`: beta mode is off, or all is well; else what
/// keeps the game from starting, and the mods that can be moved aside.
pub fn before_play(system: &Path, server: &str) -> Option<(String, Vec<String>)> {
    let s = state(system).filter(|s| s.phase == "on")?;
    if !server.eq_ignore_ascii_case(&s.domain) {
        return Some((
            format!("Beta mode is on: it plays on the beta's test server only. Choose it as your server, or Back to normal play (Settings › Beta testing) to play on {server}."),
            vec![],
        ));
    }
    let m = hooks_config::beta::parse(s.manifest.as_bytes()).ok()?;
    let problems = check_files(&m, &hooks_config::game_files::look(system));
    if problems.is_empty() {
        return None;
    }
    let movable = problems.iter().filter(|p| p.movable).map(|p| p.name.clone()).collect();
    Some((problems.into_iter().map(|p| p.why).collect::<Vec<_>>().join(" "), movable))
}

/// Notes the server played on before beta mode (chosen again when it ends); an earlier one
/// stays (a newer build doesn't forget where the player came from).
pub fn remember_server(system: &Path, server: &str) -> Result<(), String> {
    let Some(mut s) = state(system) else { return Ok(()) };
    if s.previous_server.is_empty() && !server.eq_ignore_ascii_case(&s.domain) {
        s.previous_server = server.to_string();
        write_state(system, &s)?;
    }
    Ok(())
}

/// Whether beta mode has put its own client in `system`: the launcher's own isn't installed
/// over it then (at each start's checks, in setup, or by a repair).
pub fn client_in_place(system: &Path) -> bool {
    state(system).is_some_and(|s| s.phase == "on" && s.files.iter().any(|p| p.path.eq_ignore_ascii_case(setup::install::DLL_NAME)))
}

/// The game's SYSTEM folder's path to a manifest file.
pub fn target(system: &Path, manifest_path: &str) -> Option<PathBuf> {
    relative(manifest_path).map(|r| system.join(r))
}

// --- Finding the betas (0.5.7: the Play screen's invitation, Settings' dot) -----------------

/// The beta the Play screen invites the player to: one taking requests that they've never asked
/// to join nor been in, and haven't put off with Not now (`put_off`, by its `invite_key`).
pub fn invitation(status: &setup::beta::Status, now: i64, put_off: impl Fn(&str) -> bool) -> Option<&setup::beta::Programme> {
    status
        .programmes
        .iter()
        .find(|p| p.may_ask(now) && p.request.is_none() && p.member.is_none() && !put_off(&invite_key(&p.id)))
}

/// What Not now on a beta's invitation is kept as (Prefs' closed notices).
pub fn invite_key(programme: &str) -> String {
    format!("beta-invite:{programme}")
}

/// Where the player stands in the betas, as far as it's news to them: an answer to a request
/// (in line, a place offered, declined, lapsed) or their place (in, paused, removed). A request
/// still waiting for its answer, or one they withdrew, is their own doing and not news.
pub fn standing_key(status: &setup::beta::Status) -> String {
    let mut parts = Vec::new();
    for p in &status.programmes {
        let request = p
            .request
            .as_ref()
            .map(|r| r.state.as_str())
            .filter(|s| matches!(*s, "waiting" | "offered" | "declined" | "lapsed"));
        let member = p.member.as_ref().map(|m| m.state.as_str()).filter(|s| matches!(*s, "active" | "paused" | "removed"));
        if request.is_some() || member.is_some() {
            parts.push(format!("{}:{}:{}", p.id, request.unwrap_or(""), member.unwrap_or("")));
        }
    }
    parts.join(";")
}

/// Settings' dot: a place is offered (taken within days, or it goes to the next in line), or
/// something changed since the player last saw Settings › Beta testing (`seen`, a standing_key).
pub fn news(status: &setup::beta::Status, seen: Option<&str>) -> bool {
    let offered = status.programmes.iter().any(|p| p.request.as_ref().is_some_and(|r| r.state == "offered"));
    let key = standing_key(status);
    offered || (!key.is_empty() && seen != Some(key.as_str()))
}

// --- Requests to the coordinator (BP3) ------------------------------------------------------

/// The player's betas on the community network.
pub fn status() -> Result<setup::beta::Status, String> {
    let identity = crate::roadmap::load_identity()?;
    let url = setup::beta::status_url(setup::directory::community(), &identity, identity::now());
    crate::services::rt().block_on(async {
        let resp = crate::roadmap::client()?
            .get(url)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(crate::roadmap::unreachable)?;
        let body = crate::roadmap::body(resp).await?;
        serde_json::from_str(&body).map_err(|_| "The project's server sent an answer the launcher can't read.".to_string())
    })
}

async fn post(path: String, body: serde_json::Value) -> Result<String, String> {
    let resp = crate::roadmap::client()?
        .post(path)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(crate::roadmap::unreachable)?;
    crate::roadmap::body(resp).await
}

/// Asks to join `programme`.
pub fn ask(programme: &str, answers: &setup::beta::Answers) -> Result<(), String> {
    answers.check()?;
    let identity = crate::roadmap::load_identity()?;
    let (path, body) = setup::beta::request_body(setup::directory::community(), &identity, programme, answers, identity::now());
    crate::services::rt().block_on(post(path, body)).map(|_| ())
}

/// One of the player's own actions: `withdraw`, `leave`, `accept`, `away` (until `value`).
pub fn act(programme: &str, action: &str, value: i64) -> Result<(), String> {
    let identity = crate::roadmap::load_identity()?;
    let (path, body) = setup::beta::action_body(setup::directory::community(), &identity, programme, action, value, identity::now());
    crate::services::rt().block_on(post(path, body)).map(|_| ())
}

/// Sends the player's feedback on `programme` (BP7), about the build in place in `system` (none:
/// build 0).
pub fn send_feedback(system: &Path, programme: &str, text: &str) -> Result<(), String> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > setup::beta::MAX_FEEDBACK {
        return Err("Say what you found, in at most 2000 characters.".into());
    }
    let build = state(system).filter(|s| s.programme == programme).map_or(0, |s| i64::try_from(s.build).unwrap_or(0));
    let identity = crate::roadmap::load_identity()?;
    let (path, body) = setup::beta::feedback_body(setup::directory::community(), &identity, programme, build, text, identity::now());
    crate::services::rt().block_on(post(path, body)).map(|_| ())
}

/// One of a member's actions carrying text (BP16): `check` (item `value`, `text` works, broken or
/// untried), or a lead tester's `issue` / `item` (`text` its JSON).
pub fn send_payload(programme: &str, action: &str, value: i64, text: &str) -> Result<(), String> {
    let identity = crate::roadmap::load_identity()?;
    let (path, body) = setup::beta::payload_body(setup::directory::community(), &identity, programme, action, value, text, identity::now());
    crate::services::rt().block_on(post(path, body)).map(|_| ())
}

/// The beta keys this launcher takes: [`identity::BETA_KEYS`], and in a lab build (the lab-keys
/// feature, never released) also `FE_LAB_BETA_KEYS`'s (a comma list), read as it runs.
pub fn beta_keys() -> Vec<String> {
    keys(identity::BETA_KEYS, "FE_LAB_BETA_KEYS")
}

/// The watermark keys this launcher takes: [`identity::WATERMARK_KEYS`], and in a lab build
/// `FE_LAB_WATERMARK_KEYS`'s.
pub fn watermark_keys() -> Vec<String> {
    keys(identity::WATERMARK_KEYS, "FE_LAB_WATERMARK_KEYS")
}

fn keys(built_in: &[&str], lab_env: &str) -> Vec<String> {
    let mut out: Vec<String> = built_in.iter().map(|k| (*k).to_string()).collect();
    if cfg!(feature = "lab-keys") {
        out.extend(
            std::env::var(lab_env)
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|k| identity::is_global_id(k))
                .map(str::to_string),
        );
    }
    #[cfg(not(feature = "lab-keys"))]
    let _ = lab_env;
    out
}

/// Fetches, checks and downloads `programme`'s current build, ready to put in `system`.
pub fn fetch(system: &Path, programme: &str) -> Result<Ready, String> {
    let identity = crate::roadmap::load_identity()?;
    let community = setup::directory::community();
    crate::services::rt().block_on(async {
        let (path, body) = setup::beta::action_body(community, &identity, programme, "build", 0, identity::now());
        let build: setup::beta::Build = serde_json::from_str(&post(path, body).await?).map_err(|_| "The build's answer can't be read.".to_string())?;
        let beta_keys = beta_keys();
        let beta_keys: Vec<&str> = beta_keys.iter().map(String::as_str).collect();
        let m = check_build(system, programme, &build.manifest, &build.signature, &beta_keys, &build.pulled)?;
        let (path, body) = setup::beta::action_body(community, &identity, programme, "files", build.build, identity::now());
        let links: setup::beta::Files = serde_json::from_str(&post(path, body).await?).map_err(|_| "The download links can't be read.".to_string())?;
        // Straight from the bucket: no redirects, a size cap per file.
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        let mut downloaded = Vec::new();
        for link in links.files {
            let Some(f) = m.files.iter().find(|f| f.path == link.path) else { continue };
            let resp = client.get(&link.url).send().await.map_err(crate::roadmap::unreachable)?;
            if !resp.status().is_success() {
                return Err(format!("{} didn't download ({}).", link.path, resp.status()));
            }
            let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
            if bytes.len() as u64 != f.size {
                return Err(format!("{} didn't download whole.", link.path));
            }
            downloaded.push((link.path, bytes.to_vec()));
        }
        let me = identity.global_id();
        let watermark_keys = watermark_keys();
        let watermark_keys: Vec<&str> = watermark_keys.iter().map(String::as_str).collect();
        let member = Member {
            manifest: links.member_manifest.as_deref(),
            signature: links.member_signature.as_deref(),
            keys: &watermark_keys,
            identity: &me,
        };
        check_downloads(&m, downloaded, &member)
    })
}

#[cfg(test)]
mod tests {

    fn programme(id: &str, state: &str, request: Option<&str>, member: Option<&str>) -> setup::beta::Programme {
        setup::beta::Programme {
            id: id.into(),
            name: id.into(),
            state: state.into(),
            request: request.map(|r| setup::beta::Request {
                state: r.into(),
                ..Default::default()
            }),
            member: member.map(|m| setup::beta::Member {
                state: m.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_play_screen_invites_to_an_open_beta_the_player_never_asked_to_join() {
        let status = setup::beta::Status {
            programmes: vec![
                programme("closed", "closed", None, None),
                programme("asked", "open", Some("pending"), None),
                programme("declined", "open", Some("declined"), None),
                programme("left", "open", None, Some("left")),
                programme("dedicated", "open", None, None),
            ],
        };
        assert_eq!(invitation(&status, 0, |_| false).map(|p| p.id.as_str()), Some("dedicated"));
        assert_eq!(invitation(&status, 0, |k| k == invite_key("dedicated")), None, "Not now: not again");
        assert_eq!(invite_key("dedicated"), "beta-invite:dedicated");
    }

    #[test]
    fn settings_dot_for_an_answer_or_an_offer_not_the_players_own_request() {
        let mut status = setup::beta::Status {
            programmes: vec![programme("dedicated", "open", Some("pending"), None)],
        };
        assert!(!news(&status, None), "waiting for an answer: nothing new");
        status.programmes[0].request = Some(setup::beta::Request {
            state: "waiting".into(),
            ..Default::default()
        });
        let key = standing_key(&status);
        assert_eq!(key, "dedicated:waiting:");
        assert!(news(&status, None), "approved, in line");
        assert!(!news(&status, Some(&key)), "seen");
        status.programmes[0].request = Some(setup::beta::Request {
            state: "offered".into(),
            ..Default::default()
        });
        assert!(news(&status, Some("dedicated:offered:")), "a place offered stays news until it's taken");
        status.programmes[0].request = None;
        status.programmes[0].member = Some(setup::beta::Member {
            state: "active".into(),
            ..Default::default()
        });
        assert!(news(&status, Some(&key)), "in");
        assert!(!news(&status, Some("dedicated::active")));
    }
    use super::*;

    const NO_MEMBER: Member<'static> = Member {
        manifest: None,
        signature: None,
        keys: &[],
        identity: "",
    };

    /// BP23: a marked file needs the beta key's manifest (slot zeroed) and the watermark key's
    /// member manifest (whole, for this player), and a mark in its slot.
    #[test]
    fn a_marked_file_needs_both_keys_and_its_mark() {
        use hooks_config::beta::Mark;
        use hooks_config::beta::Slot;
        let (beta_key, watermark, me) = (identity::Identity::generate(), identity::Identity::generate(), identity::Identity::generate().global_id());
        let slot = Slot { offset: 100, len: 64 };
        let base = vec![0u8; 200];
        let path = "src/SYSTEM/uplay_r1_loader.dll";
        let m = serde_json::json!({ "programme": "ded", "build": 2, "version": "ded-0.1.2", "domain": "beta.example.org",
            "files": [{ "path": path, "sha256": hooks_config::beta::sha256_slot_zeroed(&base, Some(slot)), "size": 200, "kind": "dll", "slot": { "offset": 100, "len": 64 } }] })
        .to_string();
        let system = dir("marked");
        let checked = check_build(
            &system,
            "ded",
            &m,
            &beta_key.sign(&identity::beta_manifest_message(m.as_bytes())),
            &[&beta_key.global_id()],
            &[],
        )
        .unwrap();
        let mark = Mark {
            build: 2,
            tag: Mark::tag_of(&me),
            nonce: [3; 12],
            mac: [4; 32],
        };
        let copy = hooks_config::beta::with_mark(&base, slot, &mark).unwrap();
        let member_text = |data: &[u8], who: &str| {
            serde_json::json!({ "programme": "ded", "build": 2, "identity": who, "files": [{ "path": path, "sha256": hooks_config::beta::sha256_hex(data) }] }).to_string()
        };
        let keys = [watermark.global_id()];
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let try_with = |data: &[u8], text: &str, signer: &identity::Identity| {
            let sig = signer.sign(&identity::beta_member_message(text.as_bytes()));
            let member = Member {
                manifest: Some(text),
                signature: Some(&sig),
                keys: &keys,
                identity: &me,
            };
            check_downloads(&checked, vec![(path.into(), data.to_vec())], &member)
        };
        assert!(try_with(&copy, &member_text(&copy, &me), &watermark).is_ok(), "the marked copy handed to me");
        assert!(check_downloads(&checked, vec![(path.into(), copy.clone())], &NO_MEMBER).is_err(), "no member manifest");
        assert!(try_with(&copy, &member_text(&copy, &me), &beta_key).is_err(), "the beta key doesn't sign member manifests");
        assert!(try_with(&copy, &member_text(&copy, "someone else"), &watermark).is_err(), "another player's copy");
        assert!(try_with(&base, &member_text(&base, &me), &watermark).is_err(), "a blank (stripped) slot");
        // A stolen watermark key: it can vouch for a changed file, but the beta key's hash fails.
        let mut evil = copy.clone();
        evil[10] = 0xcc;
        assert!(try_with(&evil, &member_text(&evil, &me), &watermark).is_err(), "a byte changed outside the slot");
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fe-beta-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn manifest(build: u64, files: &[(&str, &[u8])]) -> String {
        serde_json::json!({
            "programme": "ded", "build": build, "version": format!("ded-0.1.{build}"), "domain": "beta.example.org",
            "files": files.iter().map(|(p, d)| serde_json::json!({ "path": format!("src/SYSTEM/{p}"), "sha256": sha256_hex(d), "size": d.len(), "kind": if p.ends_with(".dll") { "dll" } else { "data" } })).collect::<Vec<_>>(),
            "game_files": [{ "name": "Blacklist_DX11_game.exe", "sha256": sha256_hex(b"the original exe") }]
        })
        .to_string()
    }

    fn ready(system: &Path, key: &identity::Identity, build: u64, files: &[(&str, &[u8])]) -> Result<Ready, String> {
        let m = manifest(build, files);
        let sig = key.sign(&identity::beta_manifest_message(m.as_bytes()));
        let checked = check_build(system, "ded", &m, &sig, &[&key.global_id()], &[])?;
        check_downloads(&checked, files.iter().map(|(p, d)| (format!("src/SYSTEM/{p}"), d.to_vec())).collect(), &NO_MEMBER)
    }

    /// BP21: an rc's beta mode ends once the launcher is its release, or a later one.
    #[test]
    fn a_release_candidate_ends_with_its_release() {
        let state = |version: &str| State {
            manifest: serde_json::json!({ "programme": "rc", "build": 1, "version": version, "domain": "scbl.example.org",
                "files": [{ "path": "src/SYSTEM/uplay_r1_loader.dll", "sha256": "ab".repeat(32), "size": 10, "kind": "dll" }] })
            .to_string(),
            ..State::default()
        };
        assert!(rc_superseded(&state("0.5.7-rc.1"), "0.5.7"));
        assert!(rc_superseded(&state("0.5.7-rc.1"), "0.5.8"));
        assert!(!rc_superseded(&state("0.5.7-rc.1"), "0.5.6"), "an older launcher");
        assert!(!rc_superseded(&state("0.5.7-rc.1"), "0.5.7-dev"), "a dev build isn't the release");
        assert!(!rc_superseded(&state("ded-0.1.3"), "9.9.9"), "a beta's, not a release candidate's");
    }

    #[test]
    fn a_build_must_be_signed_whole_and_not_older() {
        let system = dir("check");
        let key = identity::Identity::generate();
        let m = manifest(2, &[("uplay_r1_loader.dll", b"beta dll")]);
        let sig = key.sign(&identity::beta_manifest_message(m.as_bytes()));
        assert!(check_build(&system, "ded", &m, &sig, &[], &[]).is_err(), "no beta key: nothing installs");
        assert!(check_build(&system, "ded", &m, &sig, &[&identity::Identity::generate().global_id()], &[]).is_err());
        assert!(check_build(&system, "other", &m, &sig, &[&key.global_id()], &[]).is_err(), "another beta's");
        let checked = check_build(&system, "ded", &m, &sig, &[&key.global_id()], &[]).unwrap();
        assert!(
            check_downloads(&checked, vec![("src/SYSTEM/uplay_r1_loader.dll".into(), b"tampered".to_vec())], &NO_MEMBER).is_err(),
            "a file that isn't the one named"
        );
        assert!(check_downloads(&checked, vec![], &NO_MEMBER).is_err(), "a file missing");
        let r = ready(&system, &key, 2, &[("uplay_r1_loader.dll", b"beta dll")]).unwrap();
        install(&system, &r).unwrap();
        assert!(ready(&system, &key, 1, &[("uplay_r1_loader.dll", b"older")]).is_err(), "no downgrades");
        // Unless build 2 in place was pulled (BP17): back to build 1.
        let older = manifest(1, &[("uplay_r1_loader.dll", b"older")]);
        let older_sig = key.sign(&identity::beta_manifest_message(older.as_bytes()));
        assert!(
            check_build(&system, "ded", &older, &older_sig, &[&key.global_id()], &[2]).is_ok(),
            "the one in place was pulled"
        );
        assert!(check_build(&system, "ded", &older, &older_sig, &[&key.global_id()], &[3]).is_err(), "another was");
        let _ = std::fs::remove_dir_all(system);
    }

    #[test]
    fn a_builds_settings_are_written_in_beta_mode_and_taken_away_after() {
        let system = dir("settings");
        let key = identity::Identity::generate();
        let mut m: serde_json::Value = serde_json::from_str(&manifest(1, &[("uplay_r1_loader.dll", b"beta dll")])).unwrap();
        m["settings"] = serde_json::json!({ "DedicatedRooms": true, "PlayHours": true });
        let m = m.to_string();
        let sig = key.sign(&identity::beta_manifest_message(m.as_bytes()));
        let checked = check_build(&system, "ded", &m, &sig, &[&key.global_id()], &[]).unwrap();
        let r = check_downloads(&checked, vec![("src/SYSTEM/uplay_r1_loader.dll".into(), b"beta dll".to_vec())], &NO_MEMBER).unwrap();
        install(&system, &r).unwrap();
        let text = std::fs::read_to_string(system.join(hooks_config::beta::SETTINGS_FILE)).unwrap();
        assert!(text.contains("DedicatedRooms = true") && text.contains("PlayHours = true"), "{text}");
        restore(&system).unwrap();
        assert!(!system.join(hooks_config::beta::SETTINGS_FILE).exists());
        let _ = std::fs::remove_dir_all(system);
    }

    #[test]
    fn beta_mode_goes_on_and_back_to_normal_play() {
        let system = dir("mode");
        let key = identity::Identity::generate();
        std::fs::write(system.join("uplay_r1_loader.dll"), b"the release dll").unwrap();
        let r = ready(&system, &key, 1, &[("uplay_r1_loader.dll", b"beta dll"), ("dedicated/rooms.dat", b"rooms")]).unwrap();
        let s = install(&system, &r).unwrap();
        assert_eq!((s.phase.as_str(), s.build, s.domain.as_str()), ("on", 1, "beta.example.org"));
        assert_eq!(std::fs::read(system.join("uplay_r1_loader.dll")).unwrap(), b"beta dll");
        assert_eq!(std::fs::read(system.join(STABLE).join("uplay_r1_loader.dll")).unwrap(), b"the release dll");

        // A newer build over it: the kept file is still the release's, and a file the newer
        // build doesn't carry is taken away.
        let r2 = ready(&system, &key, 2, &[("uplay_r1_loader.dll", b"beta dll 2")]).unwrap();
        install(&system, &r2).unwrap();
        assert!(!system.join("dedicated/rooms.dat").exists());
        assert_eq!(std::fs::read(system.join(STABLE).join("uplay_r1_loader.dll")).unwrap(), b"the release dll");

        restore(&system).unwrap();
        assert_eq!(std::fs::read(system.join("uplay_r1_loader.dll")).unwrap(), b"the release dll");
        assert!(state(&system).is_none() && !system.join(STABLE).exists());
        let _ = std::fs::remove_dir_all(system);
    }

    #[test]
    fn a_switch_cut_short_is_undone_and_a_changed_copy_is_said() {
        let system = dir("recover");
        let key = identity::Identity::generate();
        std::fs::write(system.join("uplay_r1_loader.dll"), b"the release dll").unwrap();
        let r = ready(&system, &key, 1, &[("uplay_r1_loader.dll", b"beta dll")]).unwrap();
        let mut s = install(&system, &r).unwrap();
        // As if the power went halfway through the switch.
        s.phase = "installing".into();
        write_state(&system, &s).unwrap();
        assert_eq!(recover(&system), Ok(true));
        assert_eq!(std::fs::read(system.join("uplay_r1_loader.dll")).unwrap(), b"the release dll");
        assert_eq!(recover(&system), Ok(false), "nothing left to undo");

        install(&system, &r).unwrap();
        std::fs::write(system.join(STABLE).join("uplay_r1_loader.dll"), b"something else").unwrap();
        let e = restore(&system).unwrap_err();
        assert!(e.contains("changed"), "{e}");
        assert!(state(&system).is_some(), "kept, to try again");
        let _ = std::fs::remove_dir_all(system);
    }

    #[test]
    fn only_the_original_files_and_the_betas_own() {
        let m = hooks_config::beta::parse(manifest(1, &[("uplay_r1_loader.dll", b"beta dll")]).as_bytes()).unwrap();
        let hashed = |sha: &str| hooks_config::game_files::Hashed {
            name: "Blacklist_DX11_game.exe".into(),
            size: 1,
            sha256: sha.into(),
        };
        let clean = hooks_config::game_files::Files {
            hashed: vec![hashed(&sha256_hex(b"the original exe"))],
            others: vec!["uplay_r1_loader.dll".into()],
        };
        assert!(check_files(&m, &clean).is_empty(), "{:?}", check_files(&m, &clean));
        let modded = hooks_config::game_files::Files {
            hashed: vec![hashed(&sha256_hex(b"a patched exe"))],
            others: vec!["dxgi.dll".into(), "scripts/mod.asi".into()],
        };
        let problems = check_files(&m, &modded);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(!problems[0].movable && problems[0].why.contains("repair the game"));
        assert!(problems[1].movable && problems[1].name == "dxgi.dll");

        // Moved aside while beta mode is on, and back with it.
        let system = dir("aside");
        let key = identity::Identity::generate();
        std::fs::write(system.join("dxgi.dll"), b"reshade").unwrap();
        install(&system, &ready(&system, &key, 1, &[("uplay_r1_loader.dll", b"beta dll")]).unwrap()).unwrap();
        assert_eq!(move_aside(&system, &["dxgi.dll".into()]).unwrap(), vec!["dxgi.dll".to_string()]);
        assert!(!system.join("dxgi.dll").exists() && system.join(ASIDE).join("dxgi.dll").exists());
        restore(&system).unwrap();
        assert_eq!(std::fs::read(system.join("dxgi.dll")).unwrap(), b"reshade");
        let _ = std::fs::remove_dir_all(system);
    }
}
