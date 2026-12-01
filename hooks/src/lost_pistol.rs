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

/// How far into a held weapon its archetype's pointer is looked for.
const WEAPON_SCAN: usize = 0x800;

/// The spy 75-SP1's rate of fire (`hooks_addresses::catalogue::SPY_RATE_OF_FIRE`): every two
/// seconds, each weapon a character holds that wasn't looked at yet ([`crate::pawns::live_weapons`])
/// is searched for its archetype (a pointer to an `EWeaponArchetype` whose fields read as one);
/// an archetype with no rate of fire (only the spy 75-SP1's sets none) gets the F40's. The game
/// reads the archetype's rate as it fires (the cheat tables edit it there), so a weapon already in
/// hand takes it at once. Written only on an object of that class, and only over a 0.
fn rate_of_fire_watch() {
    use hooks_addresses::catalogue::looks_like_archetype;
    use hooks_addresses::catalogue::rate_of_fire_for;
    use hooks_addresses::catalogue::ARCHETYPE_RANGES_AT as R;
    use hooks_addresses::catalogue::ARCHETYPE_RATE_OF_FIRE_AT;

    use crate::dataversion::read;
    use crate::dataversion::read_u32;
    let mut archetype_class: Option<u32> = None;
    let mut looked: Vec<usize> = Vec::new();
    let mut said_none = false;
    let mut said_found = false;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let held = crate::pawns::live_weapons();
        looked.retain(|w| held.contains(w));
        for weapon in held {
            if looked.contains(&weapon) {
                continue;
            }
            looked.push(weapon);
            let class = *archetype_class.get_or_insert_with(|| {
                crate::round_state::name_indices(&["EWeaponArchetype"])
                    .get("EWeaponArchetype")
                    .map_or(0, |i| crate::round_state::pack(*i, 0))
            });
            if class == 0 {
                archetype_class = None;
                continue;
            }
            let mut found = false;
            for at in (0..WEAPON_SCAN).step_by(4) {
                let Some(p) = read_u32(weapon + at).filter(|p| *p >= 0x10000).map(|p| p as usize) else {
                    continue;
                };
                let fields = (
                    read::<i32>(p + R),
                    read::<i32>(p + R + 4),
                    read::<i32>(p + R + 8),
                    read::<f32>(p + R + 12),
                    read::<f32>(p + R + 16),
                    read::<f32>(p + R + 20),
                );
                let (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)) = fields else { continue };
                if !looks_like_archetype(a, b, c, d, e, f) {
                    continue;
                }
                let of_class = read_u32(p + 0x24).filter(|c| *c != 0).is_some_and(|c| crate::round_state::made_from(c as usize, class));
                if !of_class {
                    if !said_found {
                        said_found = true;
                        let named = read_u32(p + 0x24).and_then(|c| read_u32(c as usize + 0x20)).and_then(crate::round_state::name_text);
                        info!("lost-pistol: a held weapon's +{at:#x} reads as an archetype but its class is {named:?}; not written");
                    }
                    continue;
                }
                found = true;
                let rate_at = p + ARCHETYPE_RATE_OF_FIRE_AT;
                let Some(now) = read::<f32>(rate_at) else { break };
                if !said_found {
                    said_found = true;
                    info!("lost-pistol: weapons' archetypes found at their +{at:#x} (this one's rate of fire {now})");
                }
                if let Some(rate) = rate_of_fire_for(now) {
                    let writable = region::query(rate_at as *const u8).is_ok_and(|r| r.is_writable() && rate_at + 4 <= r.as_ptr::<u8>() as usize + r.len());
                    if writable {
                        unsafe { std::ptr::write_unaligned(rate_at as *mut f32, rate) };
                        info!("lost-pistol: a held weapon's archetype had no rate of fire (the spy 75-SP1's): {rate} s now");
                    } else {
                        warn!("lost-pistol: the archetype with no rate of fire isn't writable");
                    }
                }
                break;
            }
            if !found && !said_none {
                said_none = true;
                info!("lost-pistol: no archetype found in a held weapon's first {WEAPON_SCAN:#x} bytes");
            }
        }
    }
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
    let _ = std::thread::Builder::new().name("lost-pistol".into()).spawn(rate_of_fire_watch);
    crate::hooks::hook_with_name(
        &ParseHook,
        Some(std::mem::transmute::<usize, unsafe extern "thiscall" fn(*mut u8) -> u32>(site.parse)),
        parse,
        "lost-pistol XML parse",
    );
}
