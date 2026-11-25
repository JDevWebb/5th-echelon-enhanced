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
}
