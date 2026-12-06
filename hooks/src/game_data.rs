//! Game options that edit the game's own config text as the game reads it (0.5.9): the
//! holographic sight fix and the quick-drop EMP on the whistle key (`hooks_addresses::game_data`
//! has the edits and why each is safe to make). No game file changes, and an option turned off
//! leaves the game as it was.
//!
//! The text is an `.ini` packed in `Blacklist.umd`; the game reads it once at startup, through
//! the linear package reader every UMD file goes through (`FArchiveFileReaderLoadLinear`), and
//! parses it then. So the edit is made to the bytes that reader hands over: its `Serialize`
//! (vtable slot 3) is followed by a look at the reader's file id, and a read of a whole file an
//! option edits gets that edit before the game parses it. Nothing in the game's code changes
//! (Fusion Fix's pattern scans never see a difference), only a pointer in the reader's vtable,
//! and only when an option is on.
//!
//! `umd_read_fix` already owns that slot when it's in; it then calls [`after_read`] itself, and
//! this puts in its own wrapper only when that fix is off or skipped. Each file's id and size come
//! from `Blacklist.umd`'s own header, by the file's name. A read that isn't the whole file at
//! once, a file whose text isn't what the edit expects (another build, another mod), or one
//! already edited that way (a mod that did the same installed) is left as the game has it, and
//! logged.

#![allow(clippy::cast_sign_loss, clippy::cast_possible_wrap)]

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;

use hooks_addresses::crash_fixes::umd_read;
use hooks_addresses::game_data;
use hooks_addresses::game_data::DataMod;
use hooks_addresses::game_data::Outcome;
use hooks_addresses::umd;
use tracing::info;
use tracing::warn;

type SerializeFn = unsafe extern "thiscall" fn(*mut u8, *mut u8, i32);

/// The reader's file id, size and position (as `umd_read_fix` reads them).
const R_ID: usize = 0x10;
const R_SIZE: usize = 0x18;
const R_POS: usize = 0x1c;

/// The UMD the files are in.
const UMD: &str = "Blacklist.umd";

struct Target {
    m: &'static DataMod,
    id: u32,
    size: u32,
    /// Reads of the file seen, for the log.
    reads: AtomicU32,
}

static TARGETS: OnceLock<Vec<Target>> = OnceLock::new();
/// The game's `Serialize` when this wrapper replaced it (`umd_read_fix` off).
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static ON: AtomicBool = AtomicBool::new(false);
/// Edits made, files left alone because they already read so, or because the text wasn't as
/// expected, and reads not of the whole file.
static APPLIED: AtomicU32 = AtomicU32::new(0);
static ALREADY: AtomicU32 = AtomicU32::new(0);
static NOT_FOUND: AtomicU32 = AtomicU32::new(0);
static PARTIAL: AtomicU32 = AtomicU32::new(0);
/// Reads of a file logged in full.
const LOGGED_READS: u32 = 4;

unsafe fn rd(at: usize) -> u32 {
    std::ptr::read_unaligned(at as *const u32)
}

/// After the reader `reader` read `n` bytes into `dst` from `pos`: the edit, if it's a whole
/// file an option edits. Cheap for every other read (one id compared per option on).
pub(crate) unsafe fn after_read(reader: *mut u8, pos: i32, dst: *mut u8, n: i32) {
    if !ON.load(Ordering::Relaxed) || n <= 0 || dst.is_null() {
        return;
    }
    let id = rd(reader as usize + R_ID);
    let Some(t) = TARGETS.get().and_then(|ts| ts.iter().find(|t| t.id == id)) else {
        return;
    };
    let size = rd(reader as usize + R_SIZE);
    let seen = t.reads.fetch_add(1, Ordering::Relaxed) + 1;
    if pos != 0 || n as u32 != size || size != t.size {
        PARTIAL.fetch_add(1, Ordering::Relaxed);
        if seen <= LOGGED_READS {
            warn!(
                "game-data: {}: {} read in part ({n} bytes at {pos} of {size}, the UMD lists {}) -> not edited",
                t.m.name, t.m.file, t.size
            );
        }
        return;
    }
    let text = std::slice::from_raw_parts_mut(dst, n as usize);
    match game_data::apply(t.m, text) {
        Outcome::Applied => {
            APPLIED.fetch_add(1, Ordering::Relaxed);
            if seen <= LOGGED_READS {
                info!("game-data: {}: {} edited as the game read it ({size} bytes, read {seen})", t.m.name, t.m.file);
                #[cfg(feature = "test-commands")]
                log_edited(t.m, text);
            }
        }
        Outcome::AlreadyApplied => {
            ALREADY.fetch_add(1, Ordering::Relaxed);
            if seen <= LOGGED_READS {
                info!("game-data: {}: {} already reads so (a mod that does the same?) -> left as it is", t.m.name, t.m.file);
            }
        }
        Outcome::NotFound(why) => {
            NOT_FOUND.fetch_add(1, Ordering::Relaxed);
            if seen <= LOGGED_READS {
                warn!("game-data: {}: {} isn't as expected ({why}) -> left as it is", t.m.name, t.m.file);
            }
        }
    }
}

/// Test builds: the edited lines as the game got them, for the gamebox's proof.
#[cfg(feature = "test-commands")]
fn log_edited(m: &DataMod, text: &[u8]) {
    let probes: &[&str] = match &m.edit {
        game_data::Edit::Swap { a, b } => &[a.section, b.section],
        game_data::Edit::Replace { new, .. } => &[new],
    };
    for probe in probes {
        let Some(at) = text.windows(probe.len()).position(|w| w == probe.as_bytes()) else {
            continue;
        };
        let end = text[at..]
            .windows(4)
            .take(600)
            .position(|w| w == b"\r\n\r\n")
            .map_or((at + 600).min(text.len()), |e| at + e);
        let start = text[..at].iter().rposition(|c| *c == b'\n').map_or(0, |s| s + 1);
        info!("game-data (test): {} as read: {:?}", m.name, String::from_utf8_lossy(&text[start..end]));
    }
}

/// `Serialize(dst, n)` in place of the game's, when `umd_read_fix` isn't in.
unsafe extern "thiscall" fn serialize(this: *mut u8, dst: *mut u8, n: i32) {
    let original: SerializeFn = std::mem::transmute(ORIGINAL.load(Ordering::Relaxed));
    let pos = rd(this as usize + R_POS) as i32;
    original(this, dst, n);
    after_read(this, pos, dst, n);
}

/// The options turned on, in the order they're listed.
fn chosen(holo_sight_fix: bool, quick_drop_emp: bool) -> Vec<&'static DataMod> {
    [(holo_sight_fix, &game_data::HOLO_SIGHT), (quick_drop_emp, &game_data::QUICK_DROP_EMP)]
        .into_iter()
        .filter_map(|(on, m)| on.then_some(m))
        .collect()
}

/// Installs the options turned on (from `hooks::init`, before the game's code runs, after the
/// crash fixes: `umd_read_fix` first). `umd_read_fix_in`: that fix owns the reader's `Serialize`
/// and calls [`after_read`]. Leaves the game alone when none is on, or anything isn't found.
pub unsafe fn install(holo_sight_fix: bool, quick_drop_emp: bool, umd_read_fix_in: bool) {
    let mods = chosen(holo_sight_fix, quick_drop_emp);
    if mods.is_empty() {
        return;
    }
    let names: Vec<&str> = mods.iter().map(|m| m.name).collect();
    let Some(path) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join("UMDs").join(UMD))) else {
        warn!("game-data: the game's folder is unknown -> {} off", names.join(", "));
        return;
    };
    let header = match umd::UmdFile::open(&path).and_then(|mut f| f.header()) {
        Ok(h) => h,
        Err(e) => {
            warn!("game-data: {UMD}: {e} -> {} off", names.join(", "));
            return;
        }
    };
    let mut targets = Vec::new();
    for m in mods {
        match game_data::file_in(&header, m) {
            Some((id, size)) => targets.push(Target {
                m,
                id,
                size,
                reads: AtomicU32::new(0),
            }),
            None => warn!("game-data: {}: {UMD} doesn't list {} once -> off", m.name, m.file),
        }
    }
    if targets.is_empty() {
        return;
    }
    let on: Vec<String> = targets.iter().map(|t| format!("{} ({}, {:#010x})", t.m.name, t.m.file, t.id)).collect();
    let _ = TARGETS.set(targets);

    if umd_read_fix_in {
        ON.store(true, Ordering::Relaxed);
        info!("game-data: {} edited as umd-read-fix's reads hand the text over", on.join(", "));
    } else {
        let Some(image) = crate::game_image() else {
            warn!("game-data: the game's sections weren't found -> off");
            return;
        };
        // The reader alone: load_order_fix may have patched the sync already.
        let (vtable, game_serialize) = match umd_read::locate_reader(&image) {
            Ok(found) => found,
            Err(what) => {
                warn!("game-data: {what} -> off (unknown build?)");
                return;
            }
        };
        ORIGINAL.store(game_serialize, Ordering::Relaxed);
        ON.store(true, Ordering::Relaxed);
        let slot = vtable + 4 * umd_read::SLOT_SERIALIZE;
        if !crate::writemem(slot as *mut u8, &(serialize as SerializeFn as usize as u32).to_le_bytes()) {
            ON.store(false, Ordering::Relaxed);
            warn!("game-data: the reader's vtable couldn't be written -> off");
            return;
        }
        info!("game-data: {} edited as the linear reader (vtable {:#010x}) hands the text over", on.join(", "), vtable);
    }

    // What happened, once the game has read its startup files.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(60));
        let reads: u32 = TARGETS.get().map_or(0, |ts| ts.iter().map(|t| t.reads.load(Ordering::Relaxed)).sum());
        let (applied, already, not_found, partial) = (
            APPLIED.load(Ordering::Relaxed),
            ALREADY.load(Ordering::Relaxed),
            NOT_FOUND.load(Ordering::Relaxed),
            PARTIAL.load(Ordering::Relaxed),
        );
        if applied == 0 && reads > 0 {
            warn!("game-data: after a minute: {reads} reads, none edited ({already} already so, {not_found} not as expected, {partial} in part)");
        } else if reads == 0 {
            warn!("game-data: after a minute: the files weren't read through the linear reader -> nothing edited");
        } else {
            info!("game-data: after a minute: {applied} edits made, {already} already so, {not_found} not as expected, {partial} reads in part");
        }
    });
}
