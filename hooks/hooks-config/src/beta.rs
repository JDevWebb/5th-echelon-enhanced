//! A beta build's manifest (0.5.7's beta programme, BP4): what a beta's build puts in the game
//! folder, signed with the beta key (`identity::beta_signed`) exactly as published. The
//! coordinator checks one when an admin publishes it; the launcher checks it again, and every
//! file's SHA-256, before it swaps anything in (BP5).
//!
//! ```json
//! { "programme": "dedicated", "build": 3, "version": "ded-0.1.3", "min_launcher": "0.5.7",
//!   "domain": "beta.example.org", "issued": 1795600000, "notes": "...",
//!   "files": [{ "path": "src/SYSTEM/uplay_r1_loader.dll", "sha256": "…", "size": 13439488,
//!               "kind": "dll", "slot": { "offset": 13438976, "len": 64 } }],
//!   "game_files": [{ "name": "Blacklist_DX11_game.exe", "sha256": "…" }] }
//! ```
//!
//! **Where files may go:** inside the game folder's `src/SYSTEM` (`dll`, `data`), never one of
//! the game's own executables, and no path outside it. **The slot (BP23):** a file may reserve a
//! few bytes for each member's mark; its `sha256` is then of the file with that slot zeroed
//! ([`sha256_slot_zeroed`]), so the beta key's signature covers every byte but the mark.
//! **`game_files` (BP11):** the original game files' hashes, as facts; the files never ship.

use serde::Deserialize;
use serde::Serialize;
use sha2::Digest as _;

/// The largest manifest.
pub const MAX_MANIFEST: usize = 64 * 1024;
/// The most files a build may carry, and the largest one.
pub const MAX_FILES: usize = 64;
pub const MAX_FILE_SIZE: u64 = 256 * 1024 * 1024;
/// The largest mark slot.
pub const MAX_SLOT: u64 = 256;
/// The folder a build's files go in, under the game folder.
pub const SYSTEM: &str = "src/SYSTEM/";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub programme: String,
    /// Only goes up: a launcher never installs a lower one than it has (no downgrades).
    pub build: u64,
    pub version: String,
    /// The oldest launcher that can install it.
    #[serde(default)]
    pub min_launcher: String,
    /// The beta's test server (its address: given out here only).
    pub domain: String,
    #[serde(default)]
    pub issued: i64,
    #[serde(default)]
    pub notes: String,
    pub files: Vec<File>,
    #[serde(default)]
    pub game_files: Vec<GameFile>,
    /// Settings the build's DLL reads in beta mode (agreed with 5ee-dedicated, 27 Nov): the
    /// launcher writes them to [`SETTINGS_FILE`] beside the game's own settings while beta mode
    /// is on, and takes the file away after. Signed with the rest, so a tester is handed only
    /// these. Each a bool, number or string, or a list of up to 64 of them.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub settings: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Where the launcher writes a build's [`Manifest::settings`], in the game's SYSTEM folder.
pub const SETTINGS_FILE: &str = "beta-settings.toml";
/// The most settings a build carries.
pub const MAX_SETTINGS: usize = 32;

/// The marker before a DLL's mark slot (BP23, agreed with 5ee-dedicated): 16 bytes, then the
/// slot's 64 zero bytes. `release-sign beta-manifest` finds it.
pub const SLOT_MARKER: &[u8; 16] = b"5E-MARK-SLOT-v1\0";

/// The mark slots in `data`: the 64 bytes after each [`SLOT_MARKER`] (all zero in a base build).
pub fn find_slots(data: &[u8]) -> Vec<Slot> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(i) = data[from..].windows(SLOT_MARKER.len()).position(|w| w == SLOT_MARKER) {
        let at = from + i + SLOT_MARKER.len();
        if at + MARK_LEN <= data.len() {
            found.push(Slot {
                offset: at as u64,
                len: MARK_LEN as u64,
            });
        }
        from = at;
    }
    found
}

fn valid_setting_name(k: &str) -> bool {
    (1..=40).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn scalar(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Bool(_) | serde_json::Value::Number(_) => true,
        serde_json::Value::String(s) => s.len() <= 200 && !s.chars().any(char::is_control),
        _ => false,
    }
}

/// Checks a build's settings: at most [`MAX_SETTINGS`], names of letters, digits and `_`, values
/// a scalar or a list of up to 64 of one kind.
pub fn check_settings(settings: &std::collections::BTreeMap<String, serde_json::Value>) -> Result<(), Refused> {
    if settings.len() > MAX_SETTINGS {
        return refused("more than 32 settings");
    }
    for (k, v) in settings {
        let ok = match v {
            serde_json::Value::Array(list) => list.len() <= 64 && list.iter().all(scalar),
            v => scalar(v),
        };
        if !valid_setting_name(k) || !ok {
            return refused(format!("the setting {k:?} isn't a name and a plain value"));
        }
    }
    Ok(())
}

/// A build's settings as the text of [`SETTINGS_FILE`] (TOML).
pub fn settings_toml(settings: &std::collections::BTreeMap<String, serde_json::Value>) -> String {
    let mut table = toml::Table::new();
    for (k, v) in settings {
        let to_toml = |v: &serde_json::Value| -> Option<toml::Value> {
            Some(match v {
                serde_json::Value::Bool(b) => toml::Value::Boolean(*b),
                serde_json::Value::Number(n) => n.as_i64().map(toml::Value::Integer).or_else(|| n.as_f64().map(toml::Value::Float))?,
                serde_json::Value::String(s) => toml::Value::String(s.clone()),
                _ => return None,
            })
        };
        let value = match v {
            serde_json::Value::Array(list) => toml::Value::Array(list.iter().filter_map(to_toml).collect()),
            v => match to_toml(v) {
                Some(t) => t,
                None => continue,
            },
        };
        table.insert(k.clone(), value);
    }
    format!(
        "# The beta build's own settings, signed with it: written by the 5th Echelon launcher in beta mode, removed after.\n{}",
        toml::to_string(&table).unwrap_or_default()
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    /// Relative to the game folder, `/`-separated.
    pub path: String,
    /// Lowercase hex; of the file with its slot zeroed when it has one.
    pub sha256: String,
    pub size: u64,
    /// `dll` or `data`.
    pub kind: String,
    #[serde(default)]
    pub slot: Option<Slot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub offset: u64,
    pub len: u64,
}

/// An original game file's hash (BP11): its name under `src/SYSTEM`, and its SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameFile {
    pub name: String,
    pub sha256: String,
}

/// Why a manifest isn't taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn refused<T>(why: impl Into<String>) -> Result<T, Refused> {
    Err(Refused(why.into()))
}

/// Reads and checks a manifest (its signature is checked apart, over the same bytes).
pub fn parse(bytes: &[u8]) -> Result<Manifest, Refused> {
    if bytes.len() > MAX_MANIFEST {
        return refused("the manifest is too large");
    }
    let m: Manifest = serde_json::from_slice(bytes).map_err(|e| Refused(format!("the manifest can't be read: {e}")))?;
    if !valid_programme(&m.programme) {
        return refused("its programme isn't a programme id");
    }
    if m.build == 0 || m.version.is_empty() || m.version.len() > 40 || !crate::text::is_plain_id(&m.version.replace('-', "_").replace('.', "_")) {
        return refused("its build or version isn't one");
    }
    if !valid_domain(&m.domain) {
        return refused("its domain isn't a host name");
    }
    if m.files.is_empty() || m.files.len() > MAX_FILES {
        return refused("it has no files, or too many");
    }
    let mut seen = std::collections::HashSet::new();
    for f in &m.files {
        allowed_path(&f.path, &f.kind)?;
        if !seen.insert(f.path.to_ascii_lowercase()) {
            return refused(format!("{} is in it twice", f.path));
        }
        if !valid_sha256(&f.sha256) || f.size == 0 || f.size > MAX_FILE_SIZE {
            return refused(format!("{}: its hash or size isn't one", f.path));
        }
        if let Some(s) = f.slot {
            if s.len == 0 || s.len > MAX_SLOT || s.offset.checked_add(s.len).is_none_or(|end| end > f.size) {
                return refused(format!("{}: its slot isn't inside it", f.path));
            }
        }
    }
    check_settings(&m.settings)?;
    for g in &m.game_files {
        if g.name.is_empty() || g.name.len() > 120 || g.name.contains("..") || g.name.starts_with('/') || g.name.contains('\\') || !valid_sha256(&g.sha256) {
            return refused("a game file's name or hash isn't one");
        }
    }
    Ok(m)
}

/// Whether a build's file may go at `path` (relative to the game folder) as `kind`.
pub fn allowed_path(path: &str, kind: &str) -> Result<(), Refused> {
    if !matches!(kind, "dll" | "data") {
        return refused(format!("{path}: its kind isn't dll or data"));
    }
    let Some(rest) = path.strip_prefix(SYSTEM) else {
        return refused(format!("{path}: only files in src/SYSTEM"));
    };
    let parts: Vec<&str> = rest.split('/').collect();
    if rest.is_empty()
        || path.len() > 200
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == ".." || !p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
    {
        return refused(format!("{path}: not a plain path"));
    }
    let name = parts.last().unwrap_or(&"").to_ascii_lowercase();
    if name.ends_with(".exe") || name.starts_with("blacklist") {
        return refused(format!("{path}: never one of the game's own files"));
    }
    if kind == "dll" && !name.ends_with(".dll") {
        return refused(format!("{path}: a dll that isn't one"));
    }
    Ok(())
}

fn valid_programme(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn valid_domain(host: &str) -> bool {
    (3..=253).contains(&host.len())
        && host.contains('.')
        && host
            .split('.')
            .all(|l| !l.is_empty() && l.len() <= 63 && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') && !l.starts_with('-'))
}

fn valid_sha256(h: &str) -> bool {
    h.len() == 64 && h.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// The SHA-256 of `data` (lowercase hex), with `slot`'s bytes taken as zeros.
pub fn sha256_slot_zeroed(data: &[u8], slot: Option<Slot>) -> String {
    let mut h = sha2::Sha256::new();
    match slot.and_then(|s| Some((usize::try_from(s.offset).ok()?, usize::try_from(s.len).ok()?))) {
        Some((offset, len)) if offset.checked_add(len).is_some_and(|end| end <= data.len()) => {
            h.update(&data[..offset]);
            h.update(vec![0u8; len]);
            h.update(&data[offset + len..]);
        }
        _ => h.update(data),
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether downloaded `data` is file `f` of a manifest: its size, and its hash with any slot
/// zeroed.
pub fn matches(f: &File, data: &[u8]) -> bool {
    data.len() as u64 == f.size && sha256_slot_zeroed(data, f.slot) == f.sha256
}

/// A member's mark (BP23), as the coordinator writes it into the slot of their copy: who it was
/// handed to, without the coordinator's secret to prove it.
///
/// `5EM1` · the build (8 bytes, big-endian) · the member's tag (the first 8 bytes of the SHA-256
/// of their identity) · a nonce (12 bytes) · a MAC (32 bytes, HMAC-SHA256 with the coordinator's
/// mark secret over [`Mark::mac_input`]). 64 bytes; the rest of a longer slot stays zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub build: u64,
    pub tag: [u8; 8],
    pub nonce: [u8; 12],
    pub mac: [u8; 32],
}

/// A mark's length: a slot holding marks is at least this long.
pub const MARK_LEN: usize = 64;
const MARK_MAGIC: &[u8; 4] = b"5EM1";

impl Mark {
    /// A member's tag: the first 8 bytes of the SHA-256 of their identity.
    pub fn tag_of(identity: &str) -> [u8; 8] {
        let d = sha2::Sha256::digest(identity.as_bytes());
        let mut t = [0u8; 8];
        t.copy_from_slice(&d[..8]);
        t
    }

    /// What the MAC covers: the programme, the build, the member's whole identity, the nonce.
    pub fn mac_input(programme: &str, build: u64, identity: &str, nonce: &[u8; 12]) -> Vec<u8> {
        let mut v = format!("5th-echelon/beta-mark/v1\n{programme}\n{build}\n{identity}\n").into_bytes();
        v.extend_from_slice(nonce);
        v
    }

    pub fn to_bytes(&self) -> [u8; MARK_LEN] {
        let mut b = [0u8; MARK_LEN];
        b[..4].copy_from_slice(MARK_MAGIC);
        b[4..12].copy_from_slice(&self.build.to_be_bytes());
        b[12..20].copy_from_slice(&self.tag);
        b[20..32].copy_from_slice(&self.nonce);
        b[32..64].copy_from_slice(&self.mac);
        b
    }

    /// Reads a mark from a slot's bytes. `None`: no mark there (blank, stripped or not one).
    pub fn read(slot: &[u8]) -> Option<Self> {
        if slot.len() < MARK_LEN || &slot[..4] != MARK_MAGIC {
            return None;
        }
        let mut m = Mark {
            build: u64::from_be_bytes(slot[4..12].try_into().ok()?),
            tag: [0; 8],
            nonce: [0; 12],
            mac: [0; 32],
        };
        m.tag.copy_from_slice(&slot[12..20]);
        m.nonce.copy_from_slice(&slot[20..32]);
        m.mac.copy_from_slice(&slot[32..64]);
        Some(m)
    }
}

/// The bytes of `slot` in `data`, if it's inside.
pub fn slot_bytes(data: &[u8], slot: Slot) -> Option<&[u8]> {
    let start = usize::try_from(slot.offset).ok()?;
    data.get(start..start.checked_add(usize::try_from(slot.len).ok()?)?)
}

/// `data` with `mark` written at the start of `slot` (the rest of the slot zeroed). `None`: the
/// slot isn't inside, or is shorter than a mark.
pub fn with_mark(data: &[u8], slot: Slot, mark: &Mark) -> Option<Vec<u8>> {
    let start = usize::try_from(slot.offset).ok()?;
    let len = usize::try_from(slot.len).ok()?;
    if len < MARK_LEN || start.checked_add(len)? > data.len() {
        return None;
    }
    let mut out = data.to_vec();
    out[start..start + len].fill(0);
    out[start..start + MARK_LEN].copy_from_slice(&mark.to_bytes());
    Some(out)
}

/// A member's manifest (BP23): the coordinator's word, signed with its online watermark key
/// (`identity::beta_member_signed`), that these marked copies of `build`'s files are the ones
/// handed to `identity`. The launcher takes a file with a slot only when it matches both the
/// beta key's manifest (slot zeroed) and this (whole).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberManifest {
    pub programme: String,
    pub build: u64,
    pub identity: String,
    pub files: Vec<MemberFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberFile {
    pub path: String,
    /// Of the whole marked copy.
    pub sha256: String,
}

/// Reads a member's manifest (its signature is checked apart, over the same bytes).
pub fn parse_member(bytes: &[u8]) -> Result<MemberManifest, Refused> {
    if bytes.len() > MAX_MANIFEST {
        return refused("the member manifest is too large");
    }
    let m: MemberManifest = serde_json::from_slice(bytes).map_err(|e| Refused(format!("the member manifest can't be read: {e}")))?;
    if !valid_programme(&m.programme) || m.build == 0 || m.files.len() > MAX_FILES || m.files.iter().any(|f| !valid_sha256(&f.sha256)) {
        return refused("the member manifest isn't one");
    }
    Ok(m)
}

/// The SHA-256 of `data`, lowercase hex.
pub fn sha256_hex(data: &[u8]) -> String {
    sha256_slot_zeroed(data, None)
}

/// Beta mode as the game sees it (BP13, BP15, BP16): the launcher's `beta-state.json` in the
/// game's SYSTEM folder (launcher/src/beta.rs `State`, of which only these few are read here).
pub const STATE_FILE: &str = "beta-state.json";

/// What the add-on reads of [`STATE_FILE`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Mode {
    #[serde(default)]
    pub programme: String,
    #[serde(default)]
    pub build: u64,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub domain: String,
}

/// Beta mode from [`STATE_FILE`]'s bytes: only when the switch is done (`phase` "on"); a switch
/// under way (`installing`), or a file that can't be read, is normal play.
pub fn mode_from(bytes: &[u8]) -> Option<Mode> {
    let mode: Mode = serde_json::from_slice(bytes).ok()?;
    (mode.phase == "on").then_some(mode)
}

/// How long until something `secs` away, to the minute: "in 1 h 5 min", "in 12 min", "in 2 h",
/// "now" (BP12's playtest line).
pub fn time_until(secs: i64) -> String {
    let mins = (secs.max(0) + 59) / 60;
    match (mins / 60, mins % 60) {
        (0, 0) => String::from("now"),
        (0, m) => format!("in {m} min"),
        (h, 0) => format!("in {h} h"),
        (h, m) => format!("in {h} h {m} min"),
    }
}

/// The match states (`hooks::round_state`'s words) a new round begins with.
const ROUND_STARTS: [&str; 2] = ["RoundState_Started", "CoopMissionState_InGame"];
/// The ones a match ends with: its last screen, or no match at all any more.
const MATCH_ENDS: [&str; 3] = ["RoundState_PostMatch", "CoopMissionState_Results", "none"];

/// The matches a beta tester plays, as the match state changes: the room (the game session's
/// id) and round now, for a bug report; and each match's end, once a room, for the quick
/// questions after it (BP15).
#[derive(Debug, Default)]
pub struct Matches {
    room: Option<u32>,
    round: u32,
    /// A round was under way since the last end: an end now is a match's.
    playing: bool,
    last: String,
    asked: std::collections::BTreeSet<u32>,
}

impl Matches {
    pub const fn new() -> Self {
        Self {
            room: None,
            round: 0,
            playing: false,
            last: String::new(),
            asked: std::collections::BTreeSet::new(),
        }
    }

    /// The match's state is `state` (`under_way` or not), in game session `room` (none: not in
    /// one, or not known). The room whose match just ended, the first time it does.
    pub fn state(&mut self, state: &str, under_way: bool, room: Option<u32>) -> Option<u32> {
        let changed = state != self.last;
        self.last = state.to_string();
        // A new match, in the same room or another: its rounds counted from one.
        if changed && state == "RoundState_PreMatch" {
            self.round = 0;
        }
        if under_way {
            if room.is_some() && room != self.room {
                self.room = room;
                self.round = 0;
            }
            if changed && ROUND_STARTS.contains(&state) {
                self.round += 1;
            }
            self.playing = true;
        }
        if !MATCH_ENDS.contains(&state) || !std::mem::take(&mut self.playing) {
            if state == "none" {
                self.room = None;
                self.round = 0;
            }
            return None;
        }
        let ended = self.room;
        if state == "none" {
            self.room = None;
            self.round = 0;
        }
        ended.filter(|r| self.asked.insert(*r))
    }

    /// The room (0: not known) and round (0: none yet) now.
    pub fn now(&self) -> (u32, u32) {
        (self.room.unwrap_or(0), self.round)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> serde_json::Value {
        serde_json::json!({
            "programme": "dedicated", "build": 3, "version": "ded-0.1.3", "min_launcher": "0.5.7", "domain": "beta.example.org",
            "files": [{ "path": "src/SYSTEM/uplay_r1_loader.dll", "sha256": "ab".repeat(32), "size": 1000, "kind": "dll", "slot": { "offset": 900, "len": 64 } }],
            "game_files": [{ "name": "Blacklist_DX11_game.exe", "sha256": "cd".repeat(32) }]
        })
    }

    fn with(f: impl FnOnce(&mut serde_json::Value)) -> Result<Manifest, Refused> {
        let mut m = manifest();
        f(&mut m);
        parse(m.to_string().as_bytes())
    }

    #[test]
    fn a_manifest_is_read_and_checked() {
        let m = with(|_| {}).unwrap();
        assert_eq!((m.programme.as_str(), m.build, m.files.len()), ("dedicated", 3, 1));
        assert!(with(|m| m["build"] = 0.into()).is_err());
        assert!(with(|m| m["domain"] = "not a host".into()).is_err());
        assert!(with(|m| m["extra"] = 1.into()).is_err(), "no fields it doesn't know");
        assert!(with(|m| m["files"][0]["slot"]["offset"] = 990.into()).is_err(), "a slot past the end");
        assert!(with(|m| m["files"][0]["sha256"] = "AB".repeat(32).into()).is_err(), "lowercase hex");
        assert!(with(|m| m["files"] = serde_json::json!([])).is_err(), "no files");
        assert!(with(|m| m["game_files"][0]["name"] = "../x".into()).is_err());
    }

    #[test]
    fn files_go_in_src_system_only_and_never_over_the_game() {
        assert!(allowed_path("src/SYSTEM/uplay_r1_loader.dll", "dll").is_ok());
        assert!(allowed_path("src/SYSTEM/dedicated/rooms.dat", "data").is_ok());
        for (path, kind) in [
            ("src/SYSTEM/Blacklist_DX11_game.exe", "data"),
            ("src/SYSTEM/blacklist_game.exe", "dll"),
            ("src/SYSTEM/../../evil.dll", "dll"),
            ("src/SYSTEM/./x.dll", "dll"),
            ("C:/Windows/x.dll", "dll"),
            ("src/x.dll", "dll"),
            ("src/SYSTEM/x.dat", "dll"),
            ("src/SYSTEM/x.dll", "tool"),
            ("src/SYSTEM/a b.dll", "dll"),
            ("src/SYSTEM/", "data"),
        ] {
            assert!(allowed_path(path, kind).is_err(), "{path} as {kind}");
        }
    }

    #[test]
    fn slots_are_found_by_their_marker_and_settings_are_checked() {
        let mut dll = vec![1u8; 100];
        dll.extend_from_slice(SLOT_MARKER);
        dll.extend_from_slice(&[0; 64]);
        dll.extend_from_slice(&[2; 30]);
        assert_eq!(find_slots(&dll), vec![Slot { offset: 116, len: 64 }], "the slot starts after the 16-byte marker at 100");
        // A member's mark goes at marker + 16, and the marker stays: the copy's slot is found again.
        let mark = Mark {
            build: 1,
            tag: Mark::tag_of("A"),
            nonce: [3; 12],
            mac: [4; 32],
        };
        let marked = with_mark(&dll, find_slots(&dll)[0], &mark).unwrap();
        assert_eq!(&marked[100..116], SLOT_MARKER);
        assert_eq!(Mark::read(&marked[116..180]), Some(mark));
        assert_eq!(find_slots(&marked), find_slots(&dll));
        assert!(find_slots(&[0u8; 50]).is_empty());
        let mut two = dll.clone();
        two.extend_from_slice(&dll);
        assert_eq!(find_slots(&two).len(), 2);
        let ok: std::collections::BTreeMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({ "DedicatedRooms": true, "PlayHours": true, "Limit": 3, "Ids": [1, 2] })).unwrap();
        assert!(check_settings(&ok).is_ok());
        let text = settings_toml(&ok);
        let back: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!((back["DedicatedRooms"].as_bool(), back["Ids"].as_array().map(Vec::len)), (Some(true), Some(2)), "{text}");
        let bad: std::collections::BTreeMap<String, serde_json::Value> = serde_json::from_value(serde_json::json!({ "x y": 1 })).unwrap();
        assert!(check_settings(&bad).is_err());
        let nested: std::collections::BTreeMap<String, serde_json::Value> = serde_json::from_value(serde_json::json!({ "a": { "b": 1 } })).unwrap();
        assert!(check_settings(&nested).is_err());
    }

    #[test]
    fn a_mark_goes_in_its_slot_and_reads_back() {
        let base = vec![7u8; 300];
        let mut base = base;
        base[200..264].fill(0);
        let slot = Slot { offset: 200, len: 64 };
        let mark = Mark {
            build: 3,
            tag: Mark::tag_of("ID-A"),
            nonce: [9; 12],
            mac: [5; 32],
        };
        let marked = with_mark(&base, slot, &mark).unwrap();
        assert_eq!(sha256_slot_zeroed(&marked, Some(slot)), sha256_slot_zeroed(&base, Some(slot)), "the code is the same");
        assert_ne!(sha256_hex(&marked), sha256_hex(&base));
        assert_eq!(Mark::read(slot_bytes(&marked, slot).unwrap()), Some(mark));
        assert_eq!(Mark::read(slot_bytes(&base, slot).unwrap()), None, "a blank slot holds no mark");
        assert!(with_mark(&base, Slot { offset: 200, len: 32 }, &mark).is_none(), "a slot too short");
        assert!(with_mark(&base, Slot { offset: 280, len: 64 }, &mark).is_none(), "a slot past the end");
        assert_ne!(Mark::tag_of("ID-A"), Mark::tag_of("ID-B"));
    }

    #[test]
    fn a_files_hash_leaves_its_slot_out() {
        let slot = Some(Slot { offset: 4, len: 3 });
        let mut data = b"0123456789".to_vec();
        let base = sha256_slot_zeroed(&data, slot);
        data[4..7].copy_from_slice(b"ABC");
        assert_eq!(sha256_slot_zeroed(&data, slot), base, "a mark in the slot: the same hash");
        data[8] = b'X';
        assert_ne!(sha256_slot_zeroed(&data, slot), base, "a change outside it: not");
        let f = File {
            path: "src/SYSTEM/x.dll".into(),
            sha256: base,
            size: 10,
            kind: "dll".into(),
            slot,
        };
        assert!(!matches(&f, &data));
        data[8] = b'8';
        assert!(matches(&f, &data));
        assert!(!matches(&f, &data[..9]), "its size");
    }

    #[test]
    fn time_until_is_said_to_the_minute() {
        assert_eq!(time_until(0), "now");
        assert_eq!(time_until(-30), "now");
        assert_eq!(time_until(30), "in 1 min");
        assert_eq!(time_until(12 * 60), "in 12 min");
        assert_eq!(time_until(2 * 3600), "in 2 h");
        assert_eq!(time_until(3600 + 5 * 60), "in 1 h 5 min");
    }

    #[test]
    fn beta_mode_is_on_only_once_the_switch_is_done() {
        let on = br#"{"programme":"dedicated","build":3,"domain":"beta.example.org","phase":"on","files":[],"aside":[]}"#;
        let mode = mode_from(on).expect("on");
        assert_eq!((mode.programme.as_str(), mode.build, mode.domain.as_str()), ("dedicated", 3, "beta.example.org"));
        assert!(mode_from(br#"{"programme":"dedicated","build":3,"phase":"installing"}"#).is_none(), "a switch under way");
        assert!(mode_from(b"not json").is_none());
        assert!(mode_from(b"{}").is_none());
    }

    #[test]
    fn a_match_is_asked_about_once_a_room_with_its_rounds_counted() {
        let mut m = Matches::new();
        assert_eq!(m.state("RoundState_PreMatch", false, Some(7)), None);
        assert_eq!(m.now(), (0, 0), "not under way yet");
        assert_eq!(m.state("RoundState_PreRound", false, Some(7)), None);
        assert_eq!(m.state("RoundState_Started", true, Some(7)), None);
        assert_eq!(m.now(), (7, 1));
        assert_eq!(m.state("RoundState_Ended", false, Some(7)), None);
        assert_eq!(m.state("RoundState_Started", true, Some(7)), None);
        assert_eq!(m.state("RoundState_SuddenDeath", true, Some(7)), None);
        assert_eq!(m.now(), (7, 2), "sudden death isn't a round");
        assert_eq!(m.state("RoundState_PostMatch", false, Some(7)), Some(7), "the match ended");
        assert_eq!(m.now(), (7, 2), "still in its room");
        assert_eq!(m.state("none", false, None), None, "asked once, not again as the room goes");
        assert_eq!(m.now(), (0, 0));
        // The same room again (a rematch) isn't asked about twice; another is.
        m.state("RoundState_Started", true, Some(7));
        assert_eq!(m.state("none", false, None), None);
        m.state("CoopMissionState_InGame", true, Some(9));
        assert_eq!(m.now(), (9, 1));
        assert_eq!(m.state("CoopMissionState_Results", false, Some(9)), Some(9));
        // A lobby left without playing isn't a match.
        assert_eq!(m.state("RoundState_PreMatch", false, Some(11)), None);
        assert_eq!(m.state("none", false, None), None);
    }
}
