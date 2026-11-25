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
}
