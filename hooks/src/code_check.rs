//! Code integrity (the 0.5.0 plan's F8, report only): whether the game's code (its executable's
//! `.text`) is as the game shipped it, but for 5th Echelon's own changes. Once the game has
//! settled ([`SETTLE`]), the code in memory is compared with the executable on disk, then every
//! [`EVERY`] with how it was the time before. Each run of changed bytes is put down to
//!
//! * 5th Echelon: bytes it wrote ([`ours`], from `writemem`), or a hook's jump into this
//!   add-on (retour's detours);
//! * Fusion Fix or another ASI mod: a jump into its module;
//! * something else: told the server (`Misc.FairPlayCheck`, a session event for the admins),
//!   with where. Casual tools only: the add-on is open source.
//!
//! A change at a known cheat's site (`cheat_catalogue`: public tables' and trainers' patches) is
//! told again as its own check, `trainer`, saying what it does and whose it is, with the modules
//! loaded from outside Windows (name, size and SHA-256 of the file, those that came after the
//! add-on first): so the next injected DLL is named by its hash, which crash reports (names
//! only) couldn't (0.5.8).

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use tracing::info;
use tracing::warn;

/// Time for every fix, hook and mod to be in before the first look.
const SETTLE: Duration = Duration::from_secs(120);
const EVERY: Duration = Duration::from_secs(30);
/// Changed bytes this close together are one change.
const MERGE: usize = 16;
/// The most changes said in one report.
const MOST_SAID: usize = 5;

/// Bytes of the game's code this add-on wrote: (address, length).
fn written() -> std::sync::MutexGuard<'static, Vec<(usize, usize)>> {
    static WRITTEN: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    WRITTEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// This add-on wrote `len` bytes at `at` (`writemem`): its own change, never reported.
pub fn ours(at: usize, len: usize) {
    let mut w = written();
    if w.len() < 4096 {
        w.push((at, len));
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> usize;
    fn GetModuleHandleExW(flags: u32, address: usize, module: *mut usize) -> i32;
    fn GetModuleFileNameW(module: usize, name: *mut u16, size: u32) -> u32;
    fn K32EnumProcessModules(process: isize, modules: *mut usize, size: u32, needed: *mut u32) -> i32;
    fn GetWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
}

/// The modules loaded now: their file paths.
pub(crate) fn modules() -> Vec<String> {
    let mut handles = vec![0usize; 1024];
    let mut needed = 0u32;
    // SAFETY: the current process (the pseudo handle -1), into a buffer of its size.
    let ok = unsafe { K32EnumProcessModules(-1, handles.as_mut_ptr(), (handles.len() * 4) as u32, &mut needed) };
    if ok == 0 {
        return Vec::new();
    }
    handles.truncate((needed as usize / 4).min(handles.len()));
    handles
        .into_iter()
        .filter_map(|h| {
            let mut name = [0u16; 520];
            let n = unsafe { GetModuleFileNameW(h, name.as_mut_ptr(), 520) } as usize;
            (n > 0).then(|| String::from_utf16_lossy(&name[..n.min(520)]))
        })
        .collect()
}

fn windows_dir() -> String {
    let mut buf = [0u16; 260];
    let n = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), 260) } as usize;
    String::from_utf16_lossy(&buf[..n.min(260)]).to_lowercase()
}

/// The modules from outside Windows, those loaded after `first` first: "name size sha256" (the
/// file's, its first 16 hex digits), and whether it came later. Paths stay on the PC.
fn modules_said(first: &[String]) -> Vec<String> {
    use sha2::Digest as _;
    let windows = windows_dir();
    let mine = module_at(modules_said as usize).map(|(_, _, f)| f.to_lowercase());
    let mut out: Vec<(bool, String)> = modules()
        .into_iter()
        .filter(|path| !path.to_lowercase().starts_with(&windows))
        .filter_map(|path| {
            let name = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string();
            if mine.as_deref() == Some(&name.to_lowercase()) {
                return None;
            }
            let later = !first.iter().any(|f| f.eq_ignore_ascii_case(&path));
            let said = match std::fs::read(&path) {
                Ok(bytes) => {
                    let hash = sha2::Sha256::digest(&bytes);
                    format!(
                        "{name} {} KB {:x}{}",
                        bytes.len() / 1024,
                        hash.iter().take(8).fold(0u64, |a, b| a << 8 | u64::from(*b)),
                        if later { " (later)" } else { "" }
                    )
                }
                Err(_) => format!("{name} (unreadable){}", if later { " (later)" } else { "" }),
            };
            Some((later, said))
        })
        .collect();
    // Those that came later first: an injected DLL comes after the game's own.
    out.sort_by_key(|(later, _)| !*later);
    out.into_iter().map(|(_, s)| s).collect()
}

/// The loaded image at `base`: (`.text`'s address, its size in memory, its offset and size in
/// the file), the image's size, and its preferred base.
pub(crate) unsafe fn text_of(base: usize) -> Option<((usize, usize, usize, usize), usize, usize)> {
    let read = |at: usize| (at as *const u32).read_unaligned() as usize;
    let nt = base + read(base + 0x3C);
    let sections = (nt as *const u16).add(3).read_unaligned() as usize;
    let optional_size = (nt as *const u16).add(10).read_unaligned() as usize;
    let optional = nt + 24;
    let (image_base, image_size) = (read(optional + 28), read(optional + 56));
    for i in 0..sections.min(96) {
        let s = optional + optional_size + i * 40;
        let name = std::slice::from_raw_parts(s as *const u8, 8);
        if name.starts_with(b".text") {
            let (vsize, rva, raw_size, raw_at) = (read(s + 8), read(s + 12), read(s + 16), read(s + 20));
            return Some(((base + rva, vsize, raw_at, raw_size), image_size, image_base));
        }
    }
    None
}

/// The module holding `address`: its range and file name.
pub(crate) fn module_at(address: usize) -> Option<(usize, usize, String)> {
    let mut module = 0usize;
    // FROM_ADDRESS | UNCHANGED_REFCOUNT.
    if unsafe { GetModuleHandleExW(0x4 | 0x2, address, &mut module) } == 0 || module == 0 {
        return None;
    }
    let size = unsafe { text_of(module) }.map_or(0, |(_, size, _)| size);
    let mut name = [0u16; 260];
    let n = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), 260) } as usize;
    let file = String::from_utf16_lossy(&name[..n.min(260)]);
    Some((module, size, file.rsplit(['\\', '/']).next().unwrap_or(&file).to_string()))
}

/// Who changed the run of bytes at `at..at + len`, now `now`: this add-on, a mod, or None.
fn who_changed(at: usize, now: &[u8], mine: (usize, usize)) -> Option<String> {
    if written().iter().any(|(w, n)| at < w + n && *w < at + now.len()) {
        return Some(String::from("5th Echelon"));
    }
    // A jump or call (E9/E8 rel32) in it: where to.
    for i in 0..now.len() {
        if !matches!(now[i], 0xE9 | 0xE8) || i + 5 > now.len() {
            continue;
        }
        let rel = i32::from_le_bytes([now[i + 1], now[i + 2], now[i + 3], now[i + 4]]);
        let to = (at + i + 5).wrapping_add_signed(rel as isize);
        if (mine.0..mine.0 + mine.1).contains(&to) {
            return Some(String::from("5th Echelon"));
        }
        if let Some((_, _, file)) = module_at(to) {
            let lower = file.to_lowercase();
            if lower.contains("fusionfix") || lower.contains("fusion") {
                return Some(String::from("Fusion Fix"));
            }
            if lower.ends_with(".asi") {
                return Some(format!("the ASI mod {file}"));
            }
            // A content unlocker (SCB Unlocker's DLLs): nothing to do with online play.
            if lower.starts_with("blacklist_unlock") || lower.starts_with("blacklist_tool") {
                return Some(format!("the ASI mod {file}"));
            }
            return Some(format!("unknown ({file})"));
        }
        // Into memory no module owns: code a tool put there as the game ran (a runtime patcher
        // such as a widescreen fix, a trainer, a Cheat Engine script), not a mod loaded as a DLL.
        // Only for a run that starts with the jump (an inline hook's shape) into readable memory:
        // an E8/E9 byte elsewhere in changed bytes is as likely data.
        if i == 0 && crate::dataversion::read_u32(to).is_some() {
            return Some(String::from("a jump to memory no module owns"));
        }
    }
    None
}

/// A short fingerprint of a whole set of changes (their offsets, in order): the same tool makes
/// the same set, so players running it show the same one even when their lists are cut short
/// (the server keeps a few hundred characters of a report).
fn fingerprint(offsets: impl Iterator<Item = usize>) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for off in offsets {
        for b in (off as u32).to_le_bytes() {
            hash = (hash ^ u32::from(b)).wrapping_mul(0x0100_0193);
        }
    }
    hash
}

/// Runs of differing bytes between `before` and `now` (offsets, merged when close).
fn changed_runs(before: &[u8], now: &[u8]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    let n = before.len().min(now.len());
    while i < n {
        // Whole equal chunks skipped fast.
        if i + 64 <= n && before[i..i + 64] == now[i..i + 64] {
            i += 64;
            continue;
        }
        if before[i] != now[i] {
            match runs.last_mut() {
                Some((start, len)) if i <= *start + *len + MERGE => *len = i + 1 - *start,
                _ => runs.push((i, 1)),
            }
        }
        i += 1;
    }
    runs
}

/// The changes between `before` and `now` (the code at `text`) no one known made: offset
/// (from the code's start) and whose they look to be. Bytes put back as the game shipped them
/// (`original`, from the file) are no one's change.
fn foreign(text: usize, before: &[u8], now: &[u8], original: Option<&[u8]>, mine: (usize, usize)) -> Vec<(usize, String)> {
    changed_runs(before, now)
        .into_iter()
        .filter_map(|(off, len)| {
            if original.and_then(|o| o.get(off..off + len)) == Some(&now[off..off + len]) {
                return None;
            }
            let who = who_changed(text + off, &now[off..off + len], mine);
            match who.as_deref() {
                Some("5th Echelon" | "Fusion Fix") => None,
                Some(w) if w.starts_with("the ASI mod") => None,
                Some(w) => Some((off, w.to_string())),
                None => Some((off, String::from("bytes changed"))),
            }
        })
        .collect()
}

/// A look fingerprints the game's code in pieces this size instead of copying all of it.
/// 4 KiB matches a page: a changed piece alone is kept for next time's comparison.
const BLOCK: usize = 4096;

fn block_hash(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    let hash = sha2::Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&hash);
    out
}

fn block_hashes(bytes: &[u8]) -> Vec<[u8; 32]> {
    bytes.chunks(BLOCK).map(block_hash).collect()
}

fn block_range(block: usize, size: usize) -> (usize, usize) {
    let at = block * BLOCK;
    (at, (at + BLOCK).min(size))
}

/// The loaded game's `.text` mapping.
///
/// SAFETY: `text` is its start and `size` its length, from [`text_of`].
unsafe fn text_bytes<'a>(text: usize, size: usize) -> &'a [u8] {
    std::slice::from_raw_parts(text as *const u8, size)
}

/// The game's executable as it is on disk: its `.text` fingerprints and, when a block's
/// fingerprint says it changed, the bytes of that block. Nothing here is another copy of the
/// whole section in memory (a 32-bit game can be too close to its address-space limit for one).
struct OriginalCode {
    file: File,
    raw_at: usize,
    len: usize,
    hashes: Vec<[u8; 32]>,
}

impl OriginalCode {
    fn open(path: &Path, raw_at: usize, len: usize) -> Option<Self> {
        let mut file = File::open(path).ok()?;
        file.seek(SeekFrom::Start(raw_at as u64)).ok()?;
        let mut hashes = Vec::with_capacity((len + BLOCK - 1) / BLOCK);
        let mut buf = vec![0u8; BLOCK];
        let mut left = len;
        while left > 0 {
            let n = left.min(BLOCK);
            file.read_exact(&mut buf[..n]).ok()?;
            hashes.push(block_hash(&buf[..n]));
            left -= n;
        }
        Some(Self { file, raw_at, len, hashes })
    }

    /// The file bytes of block `block` of `.text`, if the file has that block.
    fn block(&mut self, block: usize) -> Option<Vec<u8>> {
        let start = block.checked_mul(BLOCK)?;
        let left = self.len.checked_sub(start)?;
        if left == 0 {
            return None;
        }
        let n = left.min(BLOCK);
        self.file.seek(SeekFrom::Start((self.raw_at + start) as u64)).ok()?;
        let mut bytes = vec![0u8; n];
        self.file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }
}

pub fn start() {
    let wine = hooks_config::running_under_wine();
    // What was loaded as the add-on started: a module after it came later (an injected one).
    let first = modules();
    let spawned = std::thread::Builder::new().name("fe-code-check".into()).spawn(move || {
        std::thread::sleep(SETTLE);
        let game = unsafe { GetModuleHandleW(std::ptr::null()) };
        let Some(((text, size, raw_at, raw_size), _, preferred)) = (unsafe { text_of(game) }) else {
            warn!("Code check: the game's code wasn't found");
            return;
        };
        let mine = module_at(start as usize).map_or((0, 0), |(base, size, _)| (base, size));
        let exe = std::env::current_exe().ok();
        let original_len = raw_size.min(size);
        // Known cheats' sites, found in the executable as shipped (on disk: a tool may already
        // have patched the code in memory), wherever it was loaded. Read it in pieces: a whole
        // executable is another allocation this 32-bit process may not have the address space for.
        let sites = exe
            .as_ref()
            .and_then(|p| crate::cheat_catalogue::sites_in_file(p, raw_at, original_len).ok())
            .unwrap_or_default();
        info!("Code check: {} known cheats' sites found in the game's code", sites.len());
        // First against the file, where it was loaded at its own base (no relocations moved it).
        let mut original = if game == preferred {
            exe.as_ref().and_then(|p| OriginalCode::open(p, raw_at, original_len))
        } else {
            info!("Code check: the game was loaded away from its base; comparing as it runs only");
            None
        };
        let mut before = block_hashes(unsafe { text_bytes(text, size) });
        // Blocks whose bytes differ from the file (usually this add-on's own hooks): their current
        // bytes, because the file is not their "before" for the next comparison.
        let mut modified: HashMap<usize, Vec<u8>> = HashMap::new();
        if let Some(orig) = original.as_mut() {
            let bytes = unsafe { text_bytes(text, size) };
            let mut found = Vec::new();
            for block in 0..before.len() {
                if orig.hashes.get(block) == Some(&before[block]) {
                    continue;
                }
                let (start, end) = block_range(block, size);
                let now = &bytes[start..end];
                match orig.block(block) {
                    Some(file) => {
                        if file != now {
                            for (off, who) in foreign(text + start, &file, now, None, mine) {
                                found.push((start + off, who));
                            }
                            modified.insert(block, now.to_vec());
                        }
                    }
                    // The file's `.text` can be a byte shorter than its memory size; or the file
                    // couldn't be read. Keep this look's bytes as the block's "before".
                    None => {
                        modified.insert(block, now.to_vec());
                    }
                }
            }
            let found = crate::cheat_catalogue::without_harmless(found, &sites);
            tell(&found, When::Start, wine);
            tell_trainer(&found, &sites, &first, wine);
        } else {
            // No file comparison: keep this look's bytes for the blocks, to compare later looks.
            let bytes = unsafe { text_bytes(text, size) };
            for block in 0..before.len() {
                let (start, end) = block_range(block, size);
                modified.insert(block, bytes[start..end].to_vec());
            }
        }
        info!("Code check: watching {} KB of the game's code", size / 1024);
        let mut in_match = crate::round_state::current().1;
        loop {
            // Every EVERY, and at once when a match gets under way (0.5.8): a change found then is
            // told "in a match under way", so it's tied to the match, not just to the game.
            let since = std::time::Instant::now();
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let now_in = crate::round_state::current().1;
                let started = now_in && !in_match;
                in_match = now_in;
                if started || since.elapsed() >= EVERY {
                    break;
                }
            }
            let bytes = unsafe { text_bytes(text, size) };
            #[cfg(feature = "test-commands")]
            test_poke(text, bytes, &sites);
            let now_hashes = block_hashes(bytes);
            let mut found = Vec::new();
            for block in 0..before.len() {
                if before[block] == now_hashes[block] {
                    continue;
                }
                let (start, end) = block_range(block, size);
                let now = &bytes[start..end];
                // The bytes of the block as it was last looked at: our saved copy if the block
                // differed from the file then, otherwise the file's own bytes.
                let original_block = original.as_mut().and_then(|o| o.block(block));
                let previous = modified.get(&block).cloned().or_else(|| original_block.clone());
                let Some(previous) = previous else {
                    // No earlier bytes to compare with (an I/O failure): remember this look.
                    modified.insert(block, now.to_vec());
                    before[block] = now_hashes[block];
                    continue;
                };
                for (off, who) in foreign(text + start, &previous, now, original_block.as_deref(), mine) {
                    found.push((start + off, who));
                }
                if original_block.as_deref() == Some(now) {
                    modified.remove(&block);
                } else {
                    modified.insert(block, now.to_vec());
                }
                before[block] = now_hashes[block];
            }
            let found = crate::cheat_catalogue::without_harmless(found, &sites);
            tell(&found, When::Running, wine);
            tell_trainer(&found, &sites, &first, wine);
        }
    });
    if let Err(e) = spawned {
        warn!("Code check: couldn't start ({e})");
    }
}

/// The gamebox's `poke` command (a test build only), in place of Cheat Engine changing a byte of
/// the game's code: one byte of padding between functions (a run of int3, never run) made a
/// nop, written as a tool would (not through this add-on's own writes, which the check knows).
#[cfg(feature = "test-commands")]
fn test_poke(text: usize, code: &[u8], sites: &[crate::cheat_catalogue::Site]) {
    let Some(file) = crate::LOG_PATH.get().and_then(|p| p.parent()).map(|d| d.join("gamebox-command")) else {
        return;
    };
    let Ok(command) = std::fs::read_to_string(&file) else { return };
    // `poke known`: a padding byte within a known cheat's site (the STN table's health getter is
    // followed by int3s), so the change is put down to that cheat.
    let known = match command.trim() {
        "poke" => false,
        "poke known" => true,
        _ => return,
    };
    let _ = std::fs::remove_file(&file);
    let off = if known {
        sites
            .iter()
            .filter(|s| !s.known.harmless)
            .find_map(|s| (s.at..s.at + s.len).find(|i| code.get(*i..*i + 2).is_some_and(|w| w == [0xcc, 0xcc])))
    } else {
        code.windows(16).position(|w| w.iter().all(|b| *b == 0xcc)).map(|o| o + 8)
    };
    let Some(off) = off else {
        warn!("Code check: test: no padding found to poke");
        return;
    };
    let at = (text + off) as *mut u8;
    // SAFETY: a padding byte of the game's code (an int3 between functions, never run), its
    // page made writable for the write and put back.
    let done = unsafe { region::protect_with_handle(at, 1, region::Protection::READ_WRITE_EXECUTE) }.map(|_guard| unsafe { at.write_volatile(0x90) });
    match done {
        Ok(()) => info!("Code check: test: poked the game's code at +{off:#x} (int3 -> nop)"),
        Err(e) => warn!("Code check: test: couldn't poke +{off:#x} ({e})"),
    }
}

/// When the changes were found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum When {
    /// At the first look, against the file: mods and tools loaded with the game (texture and
    /// file mods, translations, controller wrappers, overlays). 0.5.6's notes: 89 players' were
    /// only these, the same few sets shared by up to 60 players; told as `mods`, not evidence.
    Start,
    /// Since the look before, while the game ran: what a trainer does (0.5.6: 8 players, every
    /// one a change in gameplay code). Told as `code`, saying whether a match was under way.
    Running,
}

impl When {
    fn check(self) -> &'static str {
        match self {
            When::Start => "mods",
            When::Running => "code",
        }
    }

    fn words(self, in_match: bool) -> &'static str {
        match (self, in_match) {
            (When::Start, _) => "since the game started",
            (When::Running, true) => "while it ran, in a match under way",
            (When::Running, false) => "while it ran, outside a match",
        }
    }
}

/// Tells the server of changes to the game's code no one known made, if any.
fn tell(found: &[(usize, String)], when: When, wine: bool) {
    if found.is_empty() {
        return;
    }
    let when_said = when.words(crate::round_state::current().1);
    let said: Vec<String> = found.iter().take(MOST_SAID).map(|(off, who)| format!("+{off:#x} ({who})")).collect();
    let detail = format!(
        "{} change{} (set {:08x}) to the game's code {when_said} not made by 5th Echelon or Fusion Fix: {}{}",
        found.len(),
        if found.len() == 1 { "" } else { "s" },
        fingerprint(found.iter().map(|(off, _)| *off)),
        said.join(", "),
        if found.len() > MOST_SAID { ", ..." } else { "" }
    );
    warn!("Code check: {detail}");
    #[allow(clippy::cast_precision_loss)]
    crate::api::fair_play_check(when.check(), &detail, found.len() as f64, wine);
}

/// What the known cheats among `found` are: each one's words and tools, once, with where.
fn known_said(found: &[(usize, String)], sites: &[crate::cheat_catalogue::Site]) -> Vec<String> {
    let mut said: Vec<(&str, &str, Vec<String>)> = Vec::new();
    for (off, _) in found {
        let Some(site) = crate::cheat_catalogue::site_of(sites, *off) else { continue };
        let (what, tools) = (site.known.what, site.known.tools);
        match said.iter_mut().find(|(w, t, _)| *w == what && *t == tools) {
            Some((_, _, at)) => at.push(format!("+{off:#x}")),
            None => said.push((what, tools, vec![format!("+{off:#x}")])),
        }
    }
    said.into_iter().map(|(what, tools, at)| format!("{what} ({tools}; {})", at.join(" "))).collect()
}

/// Tells the server of known cheats' changes among `found`, once a game each time new ones show,
/// with the modules.
fn tell_trainer(found: &[(usize, String)], sites: &[crate::cheat_catalogue::Site], first: &[String], wine: bool) {
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let known = known_said(found, sites);
    if known.is_empty() {
        return;
    }
    {
        let mut said = SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if known.iter().all(|k| said.contains(k)) {
            return;
        }
        said.extend(known.iter().cloned());
    }
    let modules = modules_said(first);
    // The server keeps 600 characters of these: the cheats first, then the modules, later ones first.
    let detail = format!("known cheats' changes: {}; modules: {}", known.join(", "), modules.join("; "));
    warn!("Code check: {detail}");
    #[allow(clippy::cast_precision_loss)]
    crate::api::fair_play_check("trainer", &detail, known.len() as f64, wine);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_cheats_are_named_once_with_where() {
        let mut text = vec![0xccu8; 0x400];
        let recoil = [0xF3, 0x0F, 0x11, 0x86, 0x6C, 0x15, 0x00, 0x00, 0x5E, 0x8B, 0xE5, 0x5D, 0xC2];
        text[0x200..0x200 + recoil.len()].copy_from_slice(&recoil);
        let sites = crate::cheat_catalogue::sites(&text);
        let found = vec![
            (0x200, String::from("a jump to memory no module owns")),
            (0x205, String::from("bytes changed")),
            (0x50, String::from("bytes changed")),
        ];
        assert_eq!(known_said(&found, &sites), ["no recoil (FLiNG; LinGon; +0x200 +0x205)"]);
        assert!(known_said(&found[2..], &sites).is_empty());
    }

    #[test]
    fn the_same_set_of_changes_has_the_same_fingerprint() {
        let a = fingerprint([0x2bcbe, 0x59b20, 0x5a3a0].into_iter());
        assert_eq!(a, fingerprint([0x2bcbe, 0x59b20, 0x5a3a0].into_iter()));
        assert_ne!(a, fingerprint([0x2bcbe, 0x59b20].into_iter()));
        assert_ne!(a, fingerprint([0x59b20, 0x2bcbe, 0x5a3a0].into_iter()));
    }

    #[test]
    fn changed_bytes_are_runs_merged_when_close() {
        let before = vec![0u8; 1000];
        let mut now = before.clone();
        now[10] = 1;
        now[20] = 1;
        now[500] = 2;
        assert_eq!(changed_runs(&before, &now), vec![(10, 11), (500, 1)]);
        assert!(changed_runs(&before, &before).is_empty());
    }

    #[test]
    fn a_look_fingerprints_the_code_in_blocks() {
        let mut bytes = vec![0u8; BLOCK * 2 + 17];
        bytes[BLOCK] = 1;
        let hashes = block_hashes(&bytes);
        assert_eq!(hashes.len(), 3);
        assert_eq!(hashes[0], block_hash(&bytes[..BLOCK]));
        assert_eq!(hashes[1], block_hash(&bytes[BLOCK..BLOCK * 2]));
        assert_eq!(hashes[2], block_hash(&bytes[BLOCK * 2..]));
        assert_ne!(hashes[0], hashes[1]);
        assert_eq!(block_range(0, bytes.len()), (0, BLOCK));
        assert_eq!(block_range(2, bytes.len()), (BLOCK * 2, bytes.len()));
    }
}
