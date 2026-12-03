//! What the game's "data version" is made of, written to `bl-dataversion.txt` beside the
//! log, to find out why two copies of the game refuse each other's joins (a "different
//! version of the game", the host's `DATA_VERSION_MISMATCH`).
//!
//! The host compares the version in a join request with its own (lib.rs,
//! `DATA_VERSION_CHECK`). The game works its own out once its startup packages are loaded
//! (`FUN_00829060` in the DirectX 11 build, `FUN_00ac43e0` in the DirectX 9 one):
//!
//! ```text
//! names    = Σ over the name table (GNames) entries, in two ranges, of
//!            entry[+4] + (entry[+4] ^ hash(the entry's index, as "%d"))
//!            · [0, native end): the names the engine registers for itself
//!            · [startup start, startup end): the names loading the startup packages
//!              added, without those containing ".ini" or starting with "..\..\"
//! version  = (low 32 bits of names) ^ engine[+0x64][+0x410] ^ crc(upper(engine[+0x68][+0x40c])) + 1
//! ```
//!
//! So the version is a checksum of everything the game loaded at startup: two installs that
//! load different packages (another language's, a mod, a missing or extra file) differ. The
//! file lists the inputs and fingerprints of the ranges of names, and of the startup range in
//! blocks, so two players' files show where their copies part (`bl-dataversion.full` in the
//! game's folder lists every name too, in `bl-dataversion-full.txt`).
//!
//! In both builds (Steam's and Ubisoft's are the same code): the engine global is the one the
//! data version check reads, and the name table is found by signature
//! (`hooks_addresses::engine_tables`, through `round_state::tables`).

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use tracing::info;
use tracing::warn;

/// The global holding the engine object the version hangs off (`[engine + 0x70] + 0x418` is
/// the version): the one the data version check reads (its `mov ecx,[global]`), DX11
/// `0x03383df8`, DX9 `0x032b5dc8`. Set once the check is found.
static ENGINE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// The engine global's place (the data version check's), once found.
pub(crate) fn engine_global() -> Option<usize> {
    ENGINE.get().copied()
}

fn engine() -> Option<usize> {
    read_u32(*ENGINE.get()?).map(|e| e as usize)
}
/// How long to wait for the game to work its version out.
const WAIT: Duration = Duration::from_secs(15 * 60);
/// The most names written (the table holds tens of thousands).
const MAX_NAMES: usize = 200_000;

/// Whether `len` bytes at `at` are committed, readable and not guarded, across as many regions
/// as they take: the crash handler's check (`VirtualQuery`). Not `region::query_range(..).all(..)`:
/// that is true of free memory (the iterator is empty), and `Region::is_readable` alone is true of
/// a guard page, whose first read raises STATUS_GUARD_PAGE_VIOLATION (0x80000001). Both took a
/// 0.5.8 test game down on Windows (3 Dec 2026): a guard page, then a pointer into free memory.
pub(crate) fn readable_range(at: usize, len: usize) -> bool {
    at >= 0x1_0000 && len > 0 && unsafe { crate::crash::readable(at, len) }
}

#[link(name = "kernel32")]
extern "system" {
    fn ReadProcessMemory(process: isize, base: *const std::ffi::c_void, buffer: *mut std::ffi::c_void, size: usize, read: *mut usize) -> i32;
    fn WriteProcessMemory(process: isize, base: *mut std::ffi::c_void, buffer: *const std::ffi::c_void, size: usize, written: *mut usize) -> i32;
    fn GetCurrentProcess() -> isize;
}

/// Whether `len` bytes at `at` are committed, writable and not guarded (`VirtualQuery`, as
/// [`readable_range`]; not `region::query_range(..).all(..)`, true of free memory).
pub(crate) fn writable_range(at: usize, len: usize) -> bool {
    at >= 0x1_0000 && unsafe { crate::crash::writable(at, len) }
}

/// Writes `value` into the game's memory at `addr`, if it can be written: the page check, then
/// `WriteProcessMemory` on this process, which fails where a plain write to memory the game
/// freed in between would be an access violation (as [`copy`] for reads). False when it wasn't
/// written.
pub(crate) fn write<T: Copy>(addr: usize, value: T) -> bool {
    let len = std::mem::size_of::<T>();
    if !writable_range(addr, len) {
        return false;
    }
    let mut done = 0usize;
    // SAFETY: `value` is `len` bytes of ours; the call fails rather than faults.
    unsafe { WriteProcessMemory(GetCurrentProcess(), addr as *mut _, std::ptr::from_ref(&value).cast(), len, &mut done) != 0 && done == len }
}

/// Copies `out.len()` bytes of the game's memory at `at` into `out`, if all of them can be read.
/// The page check first ([`readable_range`]: a guard page must not be touched at all, it is some
/// thread's stack limit), then the copy by `ReadProcessMemory` on this process: memory the game
/// frees or protects between the check and the copy (these readers mostly run on the add-on's
/// own threads, beside the game's) fails the copy, where a plain read would be an access
/// violation in the add-on and the end of the game (0.5.8).
pub(crate) fn copy(at: usize, out: &mut [u8]) -> bool {
    if !readable_range(at, out.len()) {
        return false;
    }
    let mut done = 0usize;
    // SAFETY: `out` is ours and `out.len()` long; the call fails rather than faults on memory
    // that can't be read.
    unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const _, out.as_mut_ptr().cast(), out.len(), &mut done) != 0 && done == out.len() }
}

/// Reads a `T` at `addr`, if the memory there is readable ([`copy`]).
pub(crate) fn read<T: Copy>(addr: usize) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    // SAFETY: the bytes of `value`, all written by `copy` before it is taken as a `T` (the
    // readers' `T`s are plain numbers and arrays of them).
    let bytes = unsafe { std::slice::from_raw_parts_mut(value.as_mut_ptr().cast::<u8>(), std::mem::size_of::<T>()) };
    copy(addr, bytes).then(|| unsafe { value.assume_init() })
}

pub(crate) fn read_u32(addr: usize) -> Option<u32> {
    read::<u32>(addr)
}

/// A C string at `addr`, up to `max` bytes.
pub(crate) fn read_string(addr: usize, max: usize) -> Option<String> {
    let mut bytes = Vec::new();
    for i in 0..max {
        let b = read::<u8>(addr + i)?;
        if b == 0 {
            break;
        }
        bytes.push(b);
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The game's own text string object (`Gear::GearBasicString`): its text, if it has any.
fn gear_string(object: usize) -> Option<String> {
    let data = read_u32(object + 8)? as usize;
    if data == 0 {
        return Some(String::new());
    }
    read_string(data + 0xc, 512)
}

/// The data version the game worked out, once it has.
fn version() -> Option<u32> {
    let engine = engine()?;
    let online = read_u32(engine.checked_add(0x70)?)? as usize;
    read_u32(online.checked_add(0x418)?).filter(|v| *v != 0)
}

/// The engine's other two inputs: the number at `[+0x64][+0x410]` and the string at
/// `[+0x68][+0x40c]`.
fn inputs() -> (Option<u32>, Option<String>) {
    let Some(engine) = engine() else { return (None, None) };
    let number = read_u32(engine + 0x64).and_then(|o| read_u32(o as usize + 0x410));
    let string = read_u32(engine + 0x68).and_then(|o| gear_string(o as usize + 0x40c));
    (number, string)
}

/// Whether a name in the startup range counts: not an ini file, not a path out of the game.
fn counted_in_startup(name: &str) -> bool {
    !name.contains(".ini") && !name.starts_with("..\\..\\")
}

/// Names per block fingerprinted in the startup range.
const BLOCK: usize = 1000;
/// In the game's folder, asks for every name to be listed too (`bl-dataversion-full.txt`).
const FULL_FLAG: &str = "bl-dataversion.full";

/// A fingerprint of names, so two players' files show at a glance whether a range differs.
#[derive(Default)]
struct Fingerprint {
    hash: u64,
    count: usize,
}

impl Fingerprint {
    fn add(&mut self, index: usize, value: u32, name: &str) {
        if self.count == 0 {
            self.hash = 0xcbf2_9ce4_8422_2325;
        }
        for b in (index as u32).to_le_bytes().into_iter().chain(value.to_le_bytes()).chain(name.bytes()).chain([0]) {
            self.hash = (self.hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        self.count += 1;
    }

    fn show(&self) -> String {
        format!("{} names, fingerprint {:016x}", self.count, self.hash)
    }
}

/// The file's text: the version and its inputs, a fingerprint of each range of names and of
/// each block of [`BLOCK`] in the startup range (where two copies usually differ: the first
/// block whose fingerprints differ is where to look). With `full`, every name too, as the
/// second text.
fn report(version: u32, full: bool) -> (String, Option<String>) {
    let mut out = String::new();
    let _ = writeln!(out, "data version: {version:#010x}");
    let (number, string) = inputs();
    let _ = writeln!(out, "engine[+0x64][+0x410]: {}", number.map_or("unreadable".into(), |n| format!("{n:#010x}")));
    let _ = writeln!(out, "engine[+0x68][+0x40c]: {:?}", string.as_deref().unwrap_or("(unreadable)"));
    let Some(t) = crate::round_state::tables() else {
        let _ = writeln!(out, "(the name table isn't found in this game)");
        return (out, None);
    };
    let field = |a| read_u32(a).map_or("unreadable".into(), |v| v.to_string());
    let (count, native_end, start, end) = (read_u32(t.names_count), read_u32(t.native_end), read_u32(t.startup_start), read_u32(t.startup_end));
    let _ = writeln!(
        out,
        "names: {} in all; counted: [0, {}) and [{}, {})",
        field(t.names_count),
        field(t.native_end),
        field(t.startup_start),
        field(t.startup_end)
    );
    let _ = writeln!(out, "game version count: {}", field(t.game_version_count));
    let (Some(table), Some(count), Some(native_end), Some(start), Some(end)) = (read_u32(t.names), count, native_end, start, end) else {
        let _ = writeln!(out, "(the name table couldn't be read)");
        return (out, None);
    };
    let (mut native, mut startup, mut skipped, mut later) = (Fingerprint::default(), Fingerprint::default(), Fingerprint::default(), Fingerprint::default());
    let mut blocks: Vec<Fingerprint> = Vec::new();
    let mut listed = full.then(|| String::from("index\tvalue\tcounted\tname\n"));
    for i in 0..(count as usize).min(MAX_NAMES) {
        let Some(entry) = read_u32(table as usize + i * 4).filter(|e| *e != 0).map(|e| e as usize) else {
            continue;
        };
        let value = read_u32(entry + 4).unwrap_or_default();
        let name = read_string(entry + 8, 1024).unwrap_or_default();
        let index = i as u32;
        let counted = index < native_end || (start..end).contains(&index) && counted_in_startup(&name);
        if index < native_end {
            native.add(i, value, &name);
        } else if (start..end).contains(&index) {
            if counted {
                startup.add(i, value, &name);
            } else {
                skipped.add(i, value, &name);
            }
            let block = (index - start) as usize / BLOCK;
            if blocks.len() <= block {
                blocks.resize_with(block + 1, Fingerprint::default);
            }
            blocks[block].add(i, value, &name);
        } else {
            later.add(i, value, &name);
        }
        if let Some(listed) = &mut listed {
            let _ = writeln!(listed, "{i}\t{value:#010x}\t{}\t{name}", if counted { "yes" } else { "no" });
        }
    }
    let _ = writeln!(out, "\nengine's own (counted): {}", native.show());
    let _ = writeln!(out, "startup packages (counted): {}", startup.show());
    let _ = writeln!(out, "startup packages (.ini and outside paths, not counted): {}", skipped.show());
    let _ = writeln!(out, "loaded later (not counted): {}", later.show());
    let _ = writeln!(
        out,
        "\nThe startup range by blocks of {BLOCK} (compare two files: the first that differs is where they part):"
    );
    for (n, block) in blocks.iter().enumerate() {
        let from = start as usize + n * BLOCK;
        let _ = writeln!(out, "{from}..{}\t{}", from + BLOCK, block.show());
    }
    let _ = writeln!(
        out,
        "\nEvery name: put an empty {FULL_FLAG} in the game's folder, and the next start writes bl-dataversion-full.txt."
    );
    (out, listed)
}

/// Waits (on a thread of its own) for the game to work its data version out, then writes
/// what it's made of to `bl-dataversion.txt` in `dir`. `check` is where the data version check
/// is (lib.rs `DATA_VERSION_CHECK`, found by signature), whose first instruction reads the engine
/// global; only when the engine's tables are found too, in either build.
pub fn write_when_ready(check: usize, dir: PathBuf) {
    let Some(global) = read_u32(check + 2).map(|g| g as usize) else {
        info!("Data version: the check at {check:#x} couldn't be read; what the version is made of isn't written");
        return;
    };
    if crate::round_state::tables().is_none() {
        info!("Data version: the engine's tables aren't found in this game; what the version is made of isn't written");
        return;
    }
    let _ = ENGINE.set(global);
    let _ = std::thread::Builder::new().name("fe-dataversion".into()).spawn(move || {
        let started = Instant::now();
        while started.elapsed() < WAIT {
            if let Some(version) = version() {
                let (summary, full) = report(version, dir.join(FULL_FLAG).exists());
                let path = dir.join("bl-dataversion.txt");
                match std::fs::write(&path, summary) {
                    Ok(()) => info!("Data version {version:#010x}; what it's made of is in {}", path.display()),
                    Err(e) => warn!("Data version {version:#010x}; couldn't write {}: {e}", path.display()),
                }
                let full_path = dir.join("bl-dataversion-full.txt");
                match full {
                    Some(full) => {
                        if let Err(e) = std::fs::write(&full_path, full) {
                            warn!("Data version: couldn't write {}: {e}", full_path.display());
                        }
                    }
                    // An old full listing would be mistaken for this start's.
                    None => {
                        let _ = std::fs::remove_file(&full_path);
                    }
                }
                return;
            }
            std::thread::sleep(Duration::from_secs(5));
        }
        warn!("Data version: the game didn't work it out within {} minutes", WAIT.as_secs() / 60);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_names_skip_ini_files_and_outside_paths() {
        assert!(counted_in_startup("Loc_Messages"));
        assert!(!counted_in_startup("DefaultEngine.ini"));
        assert!(!counted_in_startup("..\\..\\Config\\X"));
    }

    #[test]
    fn fingerprints_tell_ranges_apart() {
        let mut a = Fingerprint::default();
        let mut b = Fingerprint::default();
        a.add(1, 7, "Loc_Messages");
        b.add(1, 7, "Loc_Messages");
        assert_eq!(a.show(), b.show());
        b.add(2, 9, "Loc_Messages_POR");
        assert_ne!(a.show(), b.show());
        assert!(b.show().starts_with("2 names, fingerprint "));
    }

    #[test]
    fn unreadable_memory_reads_as_nothing() {
        assert_eq!(read_u32(0), None);
        let x: u32 = 0x1234_5678;
        assert_eq!(read_u32(std::ptr::addr_of!(x) as usize), Some(0x1234_5678));
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    #[link(name = "kernel32")]
    extern "system" {
        fn VirtualProtect(address: *mut std::ffi::c_void, size: usize, new: u32, old: *mut u32) -> i32;
    }

    /// 0.5.8: a guard page reads as readable to `Region::is_readable`, and reading it raised
    /// 0x80000001 and took a test game down. Not readable here, and the read is left undone.
    #[test]
    fn a_guard_page_is_not_readable() {
        let page = region::alloc(0x2000, region::Protection::READ_WRITE).unwrap();
        let at = page.as_ptr::<u8>() as usize;
        assert!(readable_range(at, 0x2000), "plain read-write memory");
        assert_eq!(read::<u32>(at + 0x1000), Some(0));
        let mut old = 0u32;
        // PAGE_READWRITE | PAGE_GUARD on the second page.
        assert_ne!(unsafe { VirtualProtect((at + 0x1000) as *mut _, 0x1000, 0x04 | 0x100, &mut old) }, 0);
        assert!(readable_range(at, 0x1000), "the first page is still fine");
        assert!(!readable_range(at + 0x1000, 4), "the guard page");
        assert!(!readable_range(at + 0xffe, 8), "a read that runs onto it");
        assert_eq!(read::<u32>(at + 0x1000), None);
        assert!(!readable_range(0, 4), "null");
    }

    /// A read is a copy that fails, not a fault: the values come back as they are, and memory
    /// made unreadable is "nothing".
    #[test]
    fn a_read_copies_what_is_there_and_fails_on_what_is_not() {
        let page = region::alloc(0x1000, region::Protection::READ_WRITE).unwrap();
        let at = page.as_ptr::<u8>() as usize;
        unsafe { (at as *mut u32).add(3).write(0xdead_beef) };
        assert_eq!(read::<u32>(at + 12), Some(0xdead_beef));
        assert_eq!(read::<[u8; 2]>(at + 13), Some([0xbe, 0xad]), "unaligned");
        let mut out = [0u8; 8];
        assert!(copy(at + 8, &mut out));
        assert_eq!(out, [0, 0, 0, 0, 0xef, 0xbe, 0xad, 0xde]);
        assert!(!copy(at + 0xffc, &mut out), "runs past the allocation");
        unsafe { region::protect(at as *const u8, 0x1000, region::Protection::NONE).unwrap() };
        assert_eq!(read::<u32>(at + 12), None, "no access");
        assert!(!copy(at, &mut out));
        assert!(!write(at + 12, 1u32), "nor written");
    }

    /// A write goes in where memory is writable, and nowhere else: not read-only memory, not
    /// freed memory.
    #[test]
    fn a_write_goes_in_only_where_memory_is_writable() {
        let page = region::alloc(0x2000, region::Protection::READ_WRITE).unwrap();
        let at = page.as_ptr::<u8>() as usize;
        assert!(write(at + 5, 0x1234_5678u32));
        assert_eq!(read::<u32>(at + 5), Some(0x1234_5678));
        assert!(write(at + 0xffe, 0xaabb_ccddu32), "over two pages");
        unsafe { region::protect((at + 0x1000) as *const u8, 0x1000, region::Protection::READ).unwrap() };
        assert!(!write(at + 0x1000, 7u8), "read-only");
        assert!(!write(at + 0xffe, 0u32), "a write that runs onto read-only memory: none of it");
        assert_eq!(read::<u32>(at + 0xffe), Some(0xaabb_ccdd));
        assert!(!writable_range(0, 4) && !writable_range(at, 0));
        let freed = {
            let page = region::alloc(0x1000, region::Protection::READ_WRITE).unwrap();
            page.as_ptr::<u8>() as usize
        };
        assert!(!write(freed, 1u32), "freed memory");
    }

    /// Free memory isn't readable (`region::query_range(..).all(..)` said it was: it yields
    /// nothing for it, and "all of nothing" is true).
    #[test]
    fn free_memory_is_not_readable() {
        let at = {
            let page = region::alloc(0x1000, region::Protection::READ_WRITE).unwrap();
            let at = page.as_ptr::<u8>() as usize;
            assert!(readable_range(at, 4));
            at
        };
        // The allocation is released: nothing is mapped there (nothing can have taken it yet).
        assert!(!readable_range(at, 4), "freed memory");
        assert_eq!(read::<u32>(at), None);
        assert!(!readable_range(0x8000_0cb7, 4), "the address that crashed the test game");
    }
}
