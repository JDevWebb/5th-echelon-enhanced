//! Weapon archetypes (0.5.2's W1, report only): every loaded `EWeaponArchetype`'s stats that the
//! 2022 cheat table edits, and the ones a cheat would edit next (Blacklist.umd's schema: clip and
//! spare clips, penetration, close-range boost and distance, falloff, shooting and precision
//! range, rate of fire, reload times, shots per burst, bullet speed), hashed per archetype by its
//! name. Every game in a match loads the same archetypes with the same stats, so the server
//! compares a guest's hashes with its host's (as rules, R4): a weapon whose hash differs was
//! edited in one of the two games. Sent with the match state (`api::match_state`).
//!
//! This build's archetypes aren't in the object table (2 Dec), so until 0.5.8 only the
//! attachments were compared; the archetypes are now reached through the weapons characters hold.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use crate::dataversion::read;
use crate::dataversion::read_u32;
use crate::round_state::name_text;
use crate::round_state::pack;

/// The stats read: integers (`m_n…`, `m_i…`) and floats (`m_f…`).
const STATS: [&str; 18] = [
    "m_nClipCapacity",
    "m_nMaxSpareClips",
    "m_iBulletPenetrationPower",
    "m_fMPCloseRangeDamageBoost",
    "m_fMPCloseRangeDistance",
    "m_fMaxFalloffMultiplier",
    "m_nMaxFalloffRange",
    "m_nShootingRange",
    "m_nPrecisionRange",
    "m_fRateOfFire",
    "m_fFullReloadTime",
    "m_fTacticalReloadTime",
    "m_nShotsPerBurst",
    "m_fBulletSpeed",
    "m_fLowClipAmmoThreshold",
    "m_fLowSpareAmmoThreshold",
    // Switches on the archetype (bits, round_state::BOOL_MASK_AT).
    "m_bUnlimitedAmmo",
    "m_bNoReloadNecessary",
];

/// W2: the live weapons' switches that no player's weapon has on in a match (the
/// WeaponFiringComponent's own; found on the gamebox, 2026-11-14: 0x40000, 0x80000, 0x100000 of
/// the word at 236). `m_bInfiniteBulletPenetration` and `m_bIsFullyAccurate` have no name in
/// this build's name table, so they aren't found this way.
const SWITCHES: [&str; 3] = ["m_bUnlimitedAmmo", "m_bNoReloadNecessary", "m_bDisableSpread"];

/// Two more in the same word, whose names this build lacks: placed by declaration order
/// (Blacklist.umd's package order: the word at 236 holds WeaponFiringComponent's bools 10-41,
/// bit = index - 10; on the gamebox, 14 Nov, the bits set at rest were exactly the flags that
/// should be on). Taken only when m_bDisableSpread's bit is where that order puts it.
const PLACED_SWITCHES: [(&str, u32); 2] = [("m_bInfiniteBulletPenetration", 1 << 3), ("m_bIsFullyAccurate", 1 << 21)];
const DISABLE_SPREAD_BIT: u32 = 1 << 20;
/// The most archetypes hashed.
const MOST: usize = 400;
/// How often they're read again in a match.
const EVERY: Duration = Duration::from_secs(60);

struct Found {
    class: u32,
    /// Each stat's byte offset in an archetype, and a switch's bit.
    offsets: Vec<(&'static str, u16, Option<u32>)>,
    /// The archetypes' `m_Name` (an FName), when found: a name for an archetype reached through a
    /// held weapon whose own object name doesn't read.
    name_at: Option<u16>,
    /// The archetypes' `m_SkeletalMesh` (the weapon's model, `SK_…`, one per gun), when found.
    mesh_at: Option<u16>,
    /// The live weapons' class (WeaponFiringComponent) and its switches: (name, offset, bit).
    firing: Option<(u32, Vec<(&'static str, u16, u32)>)>,
}

fn found() -> Option<&'static Found> {
    static FOUND: std::sync::OnceLock<Option<Found>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| {
            let mut wanted = vec!["EWeaponArchetype", "WeaponFiringComponent", "Class", "m_Name", "m_SkeletalMesh"];
            wanted.extend(STATS);
            wanted.extend(SWITCHES);
            let names = crate::round_state::name_indices(&wanted);
            let classes = crate::round_state::classes_named(&names, "EWeaponArchetype");
            let class = *classes.first()?;
            let owners: Vec<u32> = classes.iter().map(|c| *c as u32).collect();
            let offsets = STATS
                .iter()
                .filter_map(|stat| {
                    let prop = crate::round_state::named(pack(*names.get(stat)?, 0))
                        .into_iter()
                        .find(|p| read_u32(p + 0x18).is_some_and(|outer| owners.contains(&outer)))?;
                    let mask = stat
                        .starts_with("m_b")
                        .then(|| read_u32(prop + crate::round_state::BOOL_MASK_AT))
                        .flatten()
                        .filter(|m| m.count_ones() == 1);
                    if stat.starts_with("m_b") && mask.is_none() {
                        return None;
                    }
                    Some((*stat, read::<u16>(prop + 0x3a)?, mask))
                })
                .collect::<Vec<_>>();
            let field_at = |name: &str| {
                names.get(name).and_then(|i| {
                    let prop = crate::round_state::named(pack(*i, 0))
                        .into_iter()
                        .find(|p| read_u32(p + 0x18).is_some_and(|outer| owners.contains(&outer)))?;
                    read::<u16>(prop + 0x3a)
                })
            };
            let (name_at, mesh_at) = (field_at("m_Name"), field_at("m_SkeletalMesh"));
            let firing_classes = crate::round_state::classes_named(&names, "WeaponFiringComponent");
            let firing = firing_classes.first().and_then(|class| {
                let owners: Vec<u32> = firing_classes.iter().map(|c| *c as u32).collect();
                let switches: Vec<(&'static str, u16, u32)> = SWITCHES
                    .iter()
                    .filter_map(|name| {
                        let prop = crate::round_state::named(pack(*names.get(name)?, 0))
                            .into_iter()
                            .find(|p| read_u32(p + 0x18).is_some_and(|outer| owners.contains(&outer)))?;
                        let mask = read_u32(prop + crate::round_state::BOOL_MASK_AT).filter(|m| m.count_ones() == 1)?;
                        Some((*name, read::<u16>(prop + 0x3a)?, mask))
                    })
                    .collect();
                let mut switches = switches;
                if let Some((_, offset, _)) = switches.iter().find(|(n, _, m)| *n == "m_bDisableSpread" && *m == DISABLE_SPREAD_BIT).copied() {
                    switches.extend(PLACED_SWITCHES.iter().map(|(n, m)| (*n, offset, *m)));
                }
                (!switches.is_empty()).then(|| Some((read_u32(class + 0x20)?, switches))).flatten()
            });
            tracing::info!("Weapons: {} live weapon switches found", firing.as_ref().map_or(0, |(_, s)| s.len()));
            if offsets.is_empty() {
                tracing::info!("Weapons: the archetypes' stats weren't found; not compared");
                return None;
            }
            tracing::info!("Weapons: {} of {} stats found on the archetypes", offsets.len(), STATS.len());
            Some(Found {
                class: read_u32(class + 0x20)?,
                offsets,
                name_at,
                mesh_at,
                firing,
            })
        })
        .as_ref()
}

/// FNV-1a over the stats' bytes.
fn hash(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(*b)).wrapping_mul(0x0100_0193))
}

/// W1, attachments: an attachment's stat changes (clip capacity and spare clips, penetration,
/// recoil, dispersion, damage, impulse, falloff, ranges, FOV, aim and reload times; modifiers and
/// biases) aren't on the weapon's archetype but on the attachment's own (`EWeaponAttachmentArchetype`,
/// 37 floats from 104 to 252 in the script's layout, blacklist-re `lead_layout.py`), so a scope is
/// never an edit of the weapon; the attachments are hashed the same way, by name, so an edited
/// one is. Taken only when the block reads as that layout says (finite; the FOV multiplier, at
/// 240, from 0, no change, to 5).
const ATTACHMENT_MODIFIERS: std::ops::Range<usize> = 104..252;
const ATTACHMENT_FOV_AT: usize = 240;

fn attachment_hash(o: usize) -> Option<u32> {
    let mut bytes = Vec::with_capacity(ATTACHMENT_MODIFIERS.len());
    for at in ATTACHMENT_MODIFIERS.step_by(4) {
        let v = read::<f32>(o + at)?;
        if !v.is_finite() {
            return None;
        }
        bytes.extend_from_slice(&v.to_bits().to_le_bytes());
    }
    // 0: no change to the view (the red dot and the muzzle brake, the Surface, 24 Nov).
    let fov = read::<f32>(o + ATTACHMENT_FOV_AT)?;
    (0.0..=5.0).contains(&fov).then(|| hash(&bytes))
}

/// The attachment archetypes' own class name isn't in this build's name table (the gamebox,
/// 23 Nov), so they're reached through the live weapons characters hold (pawns.rs):
/// BasicWeapon.m_WeaponUpgrades (an array at 1892) of WeaponUpgrades, each with its
/// m_AttachmentArchetypeName (1788) and m_AttachmentArchetypeInfo (1792). The array has a slot
/// per attachment place, null when none is fitted (the gamebox's rank 5 loadouts: 10 empty slots
/// on the UMP45, 13 on the AK-47).
const WEAPON_UPGRADES_AT: usize = 1892;
const UPGRADE_ATTACHMENT_NAME_AT: usize = 1788;
const UPGRADE_ATTACHMENT_AT: usize = 1792;
/// The most upgrade places read on one weapon (the 416 has 17: the Surface, 24 Nov, with its red
/// dot in place 1 and muzzle brake in place 4; 16 left it out altogether).
const MOST_UPGRADES: u32 = 32;

/// The attachments on live weapons: (attachment archetype's name, its object).
fn attachments() -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    for o in crate::pawns::live_weapons() {
        let (Some(data), Some(count)) = (read_u32(o + WEAPON_UPGRADES_AT), read_u32(o + WEAPON_UPGRADES_AT + 4)) else {
            continue;
        };
        if data == 0 || count > MOST_UPGRADES {
            continue;
        }
        for k in 0..count as usize {
            let Some(upgrade) = read_u32(data as usize + k * 4).filter(|u| *u != 0).map(|u| u as usize) else {
                continue;
            };
            let Some(archetype) = read_u32(upgrade + UPGRADE_ATTACHMENT_AT).filter(|a| *a != 0).map(|a| a as usize) else {
                continue;
            };
            let name = read_u32(upgrade + UPGRADE_ATTACHMENT_NAME_AT)
                .and_then(name_text)
                .or_else(|| read_u32(archetype + 0x20).and_then(name_text))
                .filter(|n| !n.is_empty() && !n.contains(' '));
            if let Some(name) = name {
                if !out.iter().any(|(n, a)| *n == name || *a == archetype) {
                    out.push((name, archetype));
                }
            }
        }
    }
    out
}

/// An archetype's stats hashed. A rate of fire of 0 is hashed as the one the add-on gives it
/// (only the spy 75-SP1 has none: `lost_pistol`), so a game that hasn't set it yet when read
/// hashes the same as one that has.
fn archetype_hash(f: &Found, o: usize) -> u32 {
    let mut bytes = Vec::with_capacity(f.offsets.len() * 4);
    for (stat, offset, mask) in &f.offsets {
        let word = read::<u32>(o + usize::from(*offset)).unwrap_or(0);
        let mut value = mask.map_or(word, |m| u32::from(word & m != 0));
        if *stat == "m_fRateOfFire" {
            if let Some(rate) = hooks_addresses::catalogue::rate_of_fire_for(f32::from_bits(value)) {
                value = rate.to_bits();
            }
        }
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    hash(&bytes)
}

/// How far into a held weapon its archetype's pointer is looked for (`lost_pistol` looks as far).
const WEAPON_SCAN: usize = 0x800;

/// A held weapon's archetype: the pointer in it to an object made from `EWeaponArchetype` whose
/// fields read as one (+0x744 in this build's DX11; found by looking, as `lost_pistol` does, so
/// another layout is found too). This build's archetypes aren't in the object table (5ee Dev on
/// the gamebox, 2 Dec: none of the class, none made from it, none by name), so the held weapons
/// are the way to them.
fn archetype_of(f: &Found, weapon: usize) -> Option<usize> {
    use hooks_addresses::catalogue::looks_like_archetype;
    use hooks_addresses::catalogue::ARCHETYPE_RANGES_AT as R;
    (0..WEAPON_SCAN).step_by(4).find_map(|at| {
        let p = read_u32(weapon + at).filter(|p| *p >= 0x10000)? as usize;
        let looks = looks_like_archetype(
            read::<i32>(p + R)?,
            read::<i32>(p + R + 4)?,
            read::<i32>(p + R + 8)?,
            read::<f32>(p + R + 12)?,
            read::<f32>(p + R + 16)?,
            read::<f32>(p + R + 20)?,
        );
        let of_class = read_u32(p + 0x24).filter(|c| *c != 0).is_some_and(|c| crate::round_state::made_from(c as usize, f.class));
        (looks && of_class).then_some(p)
    })
}

/// A name that can key a hash: one word, printable, not `None`.
fn usable_name(n: String) -> Option<String> {
    (!n.is_empty() && n != "None" && n.len() <= 96 && n.bytes().all(|b| b.is_ascii_graphic())).then_some(n)
}

/// What an archetype reached through a held weapon could be called, in the order tried. Its
/// object name is no use in this build: it reads as its class's, `EWeaponArchetype`, for every
/// gun (gamebox, 2 Dec: a merc's and a spy's weapon under one key, reported as an edit), so a
/// name equal to the class's is never taken.
fn name_candidates(f: &Found, a: usize) -> [Option<String>; 4] {
    let class_name = read_u32(a + 0x24).and_then(|c| read_u32(c as usize + 0x20)).and_then(name_text);
    let not_class = |n: String| usable_name(n).filter(|n| class_name.as_deref() != Some(n.as_str()) && n != "EWeaponArchetype");
    [
        read_u32(a + 0x20).and_then(name_text).and_then(not_class),
        f.name_at.and_then(|at| read_u32(a + usize::from(at))).and_then(name_text).and_then(not_class),
        f.name_at.and_then(|at| crate::pawns::fstring(a + usize::from(at))).and_then(not_class),
        f.mesh_at
            .and_then(|at| read_u32(a + usize::from(at)))
            .filter(|m| *m >= 0x10000)
            .and_then(|m| read_u32(m as usize + 0x20))
            .and_then(name_text)
            .and_then(usable_name)
            .filter(|n| n.starts_with("SK_"))
            .map(|n| format!("mesh:{n}")),
    ]
}

/// The archetypes of the weapons characters hold, by name: (name, object). One whose name
/// doesn't read is left out, and so is a name two different archetypes share (never keyed by
/// something two weapons could share, which would read as an edit).
fn held_archetypes(f: &Found) -> (Vec<(String, usize)>, usize) {
    let mut out: Vec<(String, usize)> = Vec::new();
    let mut shared: Vec<String> = Vec::new();
    let mut unnamed = 0;
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    for weapon in crate::pawns::live_weapons() {
        let Some(a) = archetype_of(f, weapon) else { continue };
        if out.iter().any(|(_, o)| *o == a) {
            continue;
        }
        let candidates = name_candidates(f, a);
        if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                "Weapons: a held weapon's archetype (at +{:#x} of it) could be called: object {:?}, m_Name {:?} / {:?}, mesh {:?}",
                (0..WEAPON_SCAN).step_by(4).find(|at| read_u32(weapon + at) == Some(a as u32)).unwrap_or(0),
                candidates[0],
                candidates[1],
                candidates[2],
                candidates[3]
            );
        }
        match candidates.into_iter().flatten().next() {
            Some(n) if out.iter().any(|(m, _)| *m == n) => shared.push(n),
            Some(n) => out.push((n, a)),
            None => unnamed += 1,
        }
    }
    out.retain(|(n, _)| !shared.contains(n));
    (out, unnamed)
}

/// A held weapon's firing components: where the game keeps its ammo (`ammo_watch`). The weapon
/// itself holds none (its +0x154 and +0x158 are 0); the game's out-of-ammo check and the shot's
/// spending (DX11 `0xe00560`, `0xe0abe0`) run on its WeaponFiringComponent, which the weapon
/// points to (+0x748 in DX11, after the archetype at +0x744) and which points back to it at
/// +0x28 (its outer, +0x18, is something else: the gamebox, 2 Dec, clip 4 and reserve 48 there
/// as the HUD showed). Found by looking through the weapon's first [`WEAPON_SCAN`] bytes for a
/// pointer to an object of that class pointing back.
pub fn firing_components(weapon: usize) -> Vec<usize> {
    let Some((class, _)) = found().and_then(|f| f.firing.as_ref()) else { return Vec::new() };
    let mut out = Vec::new();
    for at in (0..WEAPON_SCAN).step_by(4) {
        let Some(p) = read_u32(weapon + at).filter(|p| *p >= 0x10000).map(|p| p as usize) else {
            continue;
        };
        if out.contains(&p) || read_u32(p + 0x28) != Some(weapon as u32) {
            continue;
        }
        if read_u32(p + 0x24).filter(|c| *c != 0).is_some_and(|c| crate::round_state::made_from(c as usize, *class)) {
            out.push(p);
        }
    }
    out
}

/// Each loaded archetype's hash, by its name (attachments' too).
fn read_all(f: &Found) -> BTreeMap<String, u32> {
    let mut out = BTreeMap::new();
    {
        let mut skipped = 0;
        let mut hashed = 0;
        for (name, archetype) in attachments() {
            match attachment_hash(archetype) {
                Some(h) => {
                    out.insert(format!("attachment:{name}"), h);
                    hashed += 1;
                }
                None => skipped += 1,
            }
        }
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if hashed + skipped > 0 && !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!("Weapons: {hashed} attachment archetypes hashed, {skipped} left out (not as their layout says)");
        }
    }
    // The held weapons' archetypes (this build's way to them), then any in the object table (a
    // build that lists them there).
    {
        let (held, unnamed) = held_archetypes(f);
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !held.is_empty() || unnamed > 0 {
            if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::info!(
                    "Weapons: {} held weapons' archetypes hashed (e.g. {:?}), {unnamed} left out (no name)",
                    held.len(),
                    held.first().map(|(n, _)| n.as_str())
                );
            }
        }
        for (name, a) in held {
            if out.len() < MOST {
                out.insert(name, archetype_hash(f, a));
            }
        }
    }
    crate::round_state::each_object(|o| {
        if out.len() >= MOST || !crate::round_state::of_class(o, f.class) {
            return;
        }
        if let Some(name) = read_u32(o + 0x20).and_then(name_text) {
            out.insert(name, archetype_hash(f, o));
        }
    });
    out
}

/// The own character's weapons seen this match (newest last), from `pawn_switches`, which knows
/// which character is the player's.
static OWN_WEAPONS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// The own character was seen holding `weapon`.
pub fn own_weapon_seen(weapon: usize) {
    let mut own = OWN_WEAPONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !own.contains(&weapon) {
        if own.len() >= 16 {
            own.remove(0);
        }
        own.push(weapon);
    }
}

/// The own character's session number changed (from unknown, or a wrong one): weapons remembered
/// for the old character may be another player's, so forget them. The once-a-match report flag
/// stays, so a wrong number that already reported can't send another.
pub fn own_peer_changed() {
    OWN_WEAPONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    SWITCHES_SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0.reset();
}

/// The own character's weapons seen this match, still alive.
fn own_weapons() -> Vec<usize> {
    let mut own = OWN_WEAPONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    own.retain(|w| crate::round_state::alive(*w));
    own.clone()
}

/// Whether the game itself gives a weapon called `name` unlimited ammo: in Spies vs Mercs both
/// factions have unlimited sidearm ammunition, and Rookie's `PlayerWeaponSettings` has
/// unlimited pistol magazines. Some weapon archetypes also set their own `m_bUnlimitedAmmo`
/// (the `ADV_Merc_*` LMGs and Honey Badger in `weaponconfiguration.ini`); `archetype` says that.
/// Such a switch isn't evidence of a cheat; the weapon's other switches still are.
fn unlimited_ammo_is_game_rule(name: &str, archetype: bool) -> bool {
    if archetype {
        return true;
    }
    let name = name.to_ascii_lowercase();
    name.contains("pistol") || name.contains("crossbow")
}

/// Whether `weapon`'s own `EWeaponArchetype.m_bUnlimitedAmmo` is set: the game's weapon data
/// can give the weapon unlimited ammo itself, independently of the active game mode.
fn archetype_says_unlimited(f: &Found, weapon: usize) -> bool {
    let Some(archetype) = archetype_of(f, weapon) else { return false };
    let Some((_, offset, mask)) = f.offsets.iter().find(|(name, _, _)| *name == "m_bUnlimitedAmmo") else {
        return false;
    };
    let Some(word) = read::<u32>(archetype + usize::from(*offset)) else { return false };
    match *mask {
        Some(mask) => word & mask != 0,
        None => word != 0,
    }
}

/// W2: the switches on the firing components of the own character's weapons: (weapon, its
/// archetype's name, the switches on).
///
/// Only the own character's (0.5.9): 0.5.8 read every character's, and every report it sent was
/// `m_bUnlimitedAmmo` on someone else's gun, the same one from most players of a match
/// ([`hooks_config::fair_play::OwnWeaponSwitches`]). Before 0.5.8 the components' weapon was
/// looked for at their outer (+0x18), which is something else; it's at +0x28 (the gamebox, 2
/// Dec), and 0.5.6's notes named templates in packages (`Package`, `None`, `ByteProperty`).
fn switches_on(f: &Found) -> Vec<(usize, String, Vec<&'static str>)> {
    let mut out = Vec::new();
    let Some((_, switches)) = &f.firing else { return out };
    for weapon in own_weapons() {
        let mut on: Vec<&'static str> = Vec::new();
        for component in firing_components(weapon) {
            for (switch, offset, mask) in switches {
                if read_u32(component + usize::from(*offset)).is_some_and(|w| w & mask != 0) && !on.contains(switch) {
                    on.push(*switch);
                }
            }
        }
        let name = crate::round_state::kind_name(weapon).unwrap_or_else(|| String::from("?"));
        let mut on = on;
        if unlimited_ammo_is_game_rule(&name, archetype_says_unlimited(f, weapon)) {
            on.retain(|switch| *switch != "m_bUnlimitedAmmo");
        }
        out.push((weapon, name, on));
    }
    out
}

/// W2's own weapons' switches as first seen, and whether this match's report was sent.
static SWITCHES_SEEN: Mutex<(hooks_config::fair_play::OwnWeaponSwitches, bool)> = Mutex::new((hooks_config::fair_play::OwnWeaponSwitches::new(), false));

/// W2, each minute in a match: the own character's weapon with a cheat switch on is told the
/// server once a match (`fair_play`, check `weapon`), saying whether the switch was on when the
/// weapon was first seen or turned on later. Report only.
pub fn check_switches(under_way: bool) {
    let (detail, count) = {
        let mut seen = SWITCHES_SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !under_way {
            seen.0.reset();
            seen.1 = false;
            OWN_WEAPONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            return;
        }
        let Some(f) = found() else { return };
        let mut found: Vec<(&str, String, bool)> = Vec::new();
        for (weapon, name, on) in switches_on(f) {
            for (switch, turned) in seen.0.judge(weapon, &on) {
                found.push((switch, name.clone(), turned));
            }
        }
        if found.is_empty() || seen.1 {
            return;
        }
        seen.1 = true;
        (hooks_config::fair_play::own_switches_note(&found), found.len())
    };
    tracing::warn!("Weapons: {detail}");
    #[allow(clippy::cast_precision_loss)]
    crate::api::fair_play_check("weapon", &detail, count as f64, hooks_config::running_under_wine());
}

static LAST: Mutex<Option<(Instant, BTreeMap<String, u32>, bool)>> = Mutex::new(None);

/// The archetypes' hashes to send with this match state: read again every [`EVERY`] in a match,
/// and sent when they changed or the last were sent a while ago; none outside a match.
pub fn for_match_state(under_way: bool) -> HashMap<String, u32> {
    if !under_way {
        check_switches(false);
        return HashMap::new();
    }
    let Some(f) = found() else { return HashMap::new() };
    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let stale = last.as_ref().is_none_or(|(at, ..)| at.elapsed() >= EVERY);
    if stale {
        check_switches(under_way);
        let now = read_all(f);
        let changed = last.as_ref().is_none_or(|(_, before, _)| *before != now);
        *last = Some((Instant::now(), now, changed || last.as_ref().is_some_and(|(at, ..)| at.elapsed() >= EVERY * 4)));
    }
    match last.as_mut() {
        Some((_, all, send)) if *send => {
            *send = false;
            all.iter().map(|(k, v)| (k.clone(), *v)).collect()
        }
        _ => HashMap::new(),
    }
}

/// The gamebox's `firing`: the live weapons' switch word (WeaponFiringComponent's at 236), each
/// value seen and how often, and how many weapons have each bit on: for checking which bit is
/// which before reading more of them.
#[cfg(feature = "test-commands")]
pub fn test_firing_words() {
    {
        let mut seen = Vec::new();
        crate::pawns::live_weapons().into_iter().for_each(|o| {
            {
                let arr = |at: usize| (read_u32(o + at), read_u32(o + at + 4));
                // Both lists in full: the upgrades (1892) and the one before it (1880).
                for (list, at) in [("upgrade", WEAPON_UPGRADES_AT), ("starting", WEAPON_UPGRADES_AT - 12)] {
                    let (Some(data), Some(n)) = arr(at) else { continue };
                    for k in 0..n.min(32) as usize {
                        let u = read_u32(data as usize + k * 4).unwrap_or(0) as usize;
                        if u == 0 {
                            seen.push(format!("  {list} {k}: none"));
                            continue;
                        }
                        let class = read_u32(u + 0x24).and_then(|c| read_u32(c as usize + 0x20)).and_then(name_text);
                        let named = read_u32(u + UPGRADE_ATTACHMENT_NAME_AT).and_then(name_text);
                        let archetype = read_u32(u + UPGRADE_ATTACHMENT_AT)
                            .filter(|a| *a != 0)
                            .and_then(|a| read_u32(a as usize + 0x20))
                            .and_then(name_text);
                        let words: Vec<String> = (1776..1808).step_by(4).map(|at| format!("{at}:{:x}", read_u32(u + at).unwrap_or(0))).collect();
                        seen.push(format!(
                            "  {list} {k}: {:?} class {class:?} named {named:?} archetype {archetype:?} {}",
                            read_u32(u + 0x20).and_then(name_text),
                            words.join(" ")
                        ));
                    }
                }
                seen.push(format!(
                    "{:?} upgrades {:?} starting {:?}",
                    crate::round_state::kind_name(o),
                    arr(WEAPON_UPGRADES_AT),
                    arr(WEAPON_UPGRADES_AT - 12)
                ));
            }
        });
        tracing::info!("Weapons: test: live weapons {seen:?}; attachments {:?}", attachments());
        // Each attachment archetype's block around its modifiers, as floats (W1's layout check).
        for (name, a) in attachments() {
            let floats: Vec<String> = (96..264).step_by(4).map(|at| format!("{at}:{:?}", read::<f32>(a + at).unwrap_or(f32::NAN))).collect();
            tracing::info!(
                "Weapons: test: attachment {name} class {:?} {}",
                read_u32(a + 0x24).and_then(|c| read_u32(c as usize + 0x20)).and_then(name_text),
                floats.join(" ")
            );
        }
    }
    let Some(f) = found() else { return };
    let Some((class, switches)) = &f.firing else { return };
    let Some(offset) = switches.first().map(|(_, o, _)| *o) else { return };
    let mut values: BTreeMap<u32, u32> = BTreeMap::new();
    let mut bits = [0u32; 32];
    crate::round_state::each_object(|o| {
        if !crate::round_state::of_class(o, *class) {
            return;
        }
        if let Some(w) = read_u32(o + usize::from(offset)) {
            *values.entry(w).or_insert(0) += 1;
            for (b, n) in bits.iter_mut().enumerate() {
                if w & (1 << b) != 0 {
                    *n += 1;
                }
            }
        }
    });
    let total: u32 = values.values().sum();
    let on: Vec<String> = bits.iter().enumerate().filter(|(_, n)| **n > 0).map(|(b, n)| format!("{b}:{n}")).collect();
    tracing::info!(
        "Weapons: test: {total} live weapons at {offset}; bits on (bit:weapons) {}; values {values:x?}",
        on.join(" ")
    );
}

#[cfg(test)]
mod tests {
    use super::unlimited_ammo_is_game_rule;
    use super::OWN_WEAPONS;

    #[test]
    fn the_games_unlimited_ammo_rule_covers_sidearms() {
        assert!(unlimited_ammo_is_game_rule("Pistol_Proto", false));
        assert!(unlimited_ammo_is_game_rule("Crossbow_1H", false));
        // The game's own EWeaponArchetype says unlimited for these three in weaponconfiguration.ini.
        assert!(unlimited_ammo_is_game_rule("ADV_Merc_LMG_HKMG4", true));
        assert!(unlimited_ammo_is_game_rule("ADV_Merc_Assault_HoneyBadger", true));
        assert!(unlimited_ammo_is_game_rule("ADV_Merc_LMG_U100", true));
        assert!(!unlimited_ammo_is_game_rule("ADV_Merc_LMG_HKMG4", false));
        assert!(!unlimited_ammo_is_game_rule("ADV_Merc_Assault_HoneyBadger", false));
    }

    #[test]
    fn a_changed_own_peer_forgets_its_weapons() {
        super::own_weapon_seen(0x1234);
        assert!(OWN_WEAPONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&0x1234));
        super::own_peer_changed();
        assert!(OWN_WEAPONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty());
    }
}
