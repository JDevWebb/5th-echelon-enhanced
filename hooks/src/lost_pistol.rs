//! Brings back the 75-SP1 pistol (0.5.8): a black-market pistol the game has in full (its models,
//! stats, recoil, text, the spies' weapon list and a "75-SP1 kills" challenge) but that only the
//! demo's item catalogue lists. `dynamicwin.umd` holds two catalogues: `config\PurchaseConfig.xml`,
//! which the game loads, and `config\PurchaseConfigDemo.xml` (the demo build's; loaded only by a
//! demo), the one with the 75-SP1 in it, for Sam (`Pistol_CZ75`) and for spies
//! (`ADV_Spy_Pistol_CZ75`). Its package there (`e75Sp1PistolSPMPSpies`) is one the release game
//! never registers, so no server could unlock it either.
//!
//! The fix: as the game's XML parser is about to parse the item catalogue
//! (`hooks_addresses::catalogue`: the load has put the file's text at `[parser+0x10]`), the two
//! 75-SP1 entries are copied from the demo catalogue in the player's own `dynamicwin.umd` (read and
//! unpacked once; nothing of the game's is in the add-on) into the text, each after its USP45, and
//! with the USP45's package (`eUSP45HandgunSPMPSpies`, 2023): the 75-SP1 unlocks with the rest of
//! the lost content the server gives (`[content] unlock_lost`). The new text is allocated and the
//! old freed the way the load does it (the parser library's allocator and free), then the game's
//! own parse runs. Any other XML, a catalogue that already has the 75-SP1, or anything not found
//! leaves the text as it was.
//!
//! Matched by a signature unique in both executables, with the parse's start checked; the build is
//! left alone otherwise.

use std::sync::OnceLock;

use hooks_addresses::catalogue;
use hooks_addresses::catalogue::entries_from;
use hooks_addresses::catalogue::with_lost_pistol;
use hooks_addresses::catalogue::ROOT_WITHIN;
use retour::static_detour;
use tracing::info;
use tracing::warn;

static_detour! {
    /// `thiscall parse(parser) -> HRESULT`.
    static ParseHook: unsafe extern "thiscall" fn(*mut u8) -> u32;
}

static SITE: OnceLock<catalogue::Site> = OnceLock::new();
/// The two entries from the demo catalogue, read once.
static SOURCE: OnceLock<Result<Vec<Vec<u8>>, String>> = OnceLock::new();

/// The demo catalogue's entries, from `dynamicwin.umd` beside the game.
fn read_source() -> Result<Vec<Vec<u8>>, String> {
    let exe = std::env::current_exe().map_err(|e| format!("the game's folder: {e}"))?;
    let path = exe.with_file_name("dynamicwin.umd");
    let packed = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let unpacked = map_geometry::epck::unpack(&packed).map_err(|e| format!("{}: {e:?}", path.display()))?;
    entries_from(&unpacked)
}

/// Puts the 75-SP1 in the text the parser is about to parse, when it's the item catalogue.
unsafe fn add_to(parser: *mut u8, site: &catalogue::Site) {
    let text = *parser.add(catalogue::TEXT).cast::<*mut u8>();
    let len = *parser.add(catalogue::TEXT_LEN).cast::<u32>() as usize;
    if text.is_null() || len < 2 {
        return;
    }
    // The text, without the byte the load put after it.
    let live = std::slice::from_raw_parts(text, len - 1);
    if !live[..live.len().min(ROOT_WITHIN)].windows(16).any(|w| w == b"<PurchaseConfig ") {
        return;
    }
    let entries = match SOURCE.get_or_init(read_source) {
        Ok(entries) => entries,
        Err(what) => {
            warn!("lost-pistol: {what}; the catalogue is left as it is");
            return;
        }
    };
    let Some(new) = with_lost_pistol(live, entries) else {
        info!("lost-pistol: the catalogue ({} bytes) has the 75-SP1 or no USP45; left as it is", live.len());
        return;
    };
    type Alloc = unsafe extern "C" fn(usize, u32, u32, usize, u32) -> *mut u8;
    type Free = unsafe extern "C" fn(*mut u8);
    let alloc_fn = *(site.alloc_ptr as *const usize);
    let free_fn = *(site.free_ptr as *const usize);
    if alloc_fn == 0 || free_fn == 0 {
        warn!("lost-pistol: the parser's allocator isn't set; the catalogue is left as it is");
        return;
    }
    let alloc: Alloc = std::mem::transmute(alloc_fn);
    let free: Free = std::mem::transmute(free_fn);
    let block = alloc(new.len() + 1, catalogue::ALLOC_TAG, catalogue::ALLOC_KIND, site.source_file, catalogue::ALLOC_LINE);
    if block.is_null() {
        warn!("lost-pistol: no memory for the catalogue ({} bytes); left as it is", new.len());
        return;
    }
    std::ptr::copy_nonoverlapping(new.as_ptr(), block, new.len());
    *block.add(new.len()) = b'<';
    *parser.add(catalogue::TEXT).cast::<*mut u8>() = block;
    *parser.add(catalogue::TEXT_LEN).cast::<u32>() = (new.len() + 1) as u32;
    free(text);
    info!(
        "lost-pistol: the 75-SP1 is in the item catalogue ({} -> {} bytes), unlocked with the USP45's package",
        live.len(),
        new.len()
    );
}

fn parse(parser: *mut u8) -> u32 {
    if let Some(site) = SITE.get() {
        unsafe { add_to(parser, site) };
    }
    unsafe { ParseHook.call(parser) }
}

pub unsafe fn add_the_lost_pistol() {
    let Some(image) = crate::game_image() else {
        warn!("lost-pistol: the game's sections weren't found -> skipped");
        return;
    };
    let site = match catalogue::locate(&image) {
        Ok(site) => site,
        Err(what) => {
            warn!("lost-pistol: {what} -> skipped (unknown build?)");
            return;
        }
    };
    let _ = SITE.set(site);
    crate::hooks::hook_with_name(
        &ParseHook,
        Some(std::mem::transmute::<usize, unsafe extern "thiscall" fn(*mut u8) -> u32>(site.parse)),
        parse,
        "lost-pistol XML parse",
    );
}
