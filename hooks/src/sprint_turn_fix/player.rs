//! Read-only movement and ownership checks for the verified DX9 and DX11 executables.
//! A host can simulate several player pawns. Require the pawn actually possessed by
//! the controller attached to this PC's viewport, even when all the roles look local.

use hooks_addresses::sprint_turn::Layout;

use crate::dataversion::copy;

// Startup registers ESam and EMPSpy consecutively in both executables.
// Compare the class's packed name, not its address. A match can load a second
// EMPSpy class. The instance's tag at +0x104 is set to ESam even in shared code.
// 0x004c4db3 packs the table index into 18 bits with the suffix at bit 19.
const NAME_INDEX: u32 = 0x3_ffff;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gait {
    Standing,
    Crouched,
    Sprint,
}

/// A change of stance, sprint state or player starts a new velocity history.
/// Include the instance name and level so a respawn reusing an address starts fresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Owner {
    pub(super) pawn: usize,
    pub(super) ring: usize,
    controller: usize,
    instance: u32,
    level: usize,
    mode: u8,
    memory: usize,
    pub(super) gait: Gait,
}

pub(super) fn identify(pawn: usize, layout: &Layout) -> Option<Owner> {
    resolve(pawn, layout, copy)
}

fn word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?))
}

fn float(bytes: &[u8], offset: usize) -> Option<f32> {
    Some(f32::from_bits(word(bytes, offset)?))
}

fn address(at: usize) -> bool {
    at >= 0x1_0000 && at.is_multiple_of(4)
}

// Use the same pending-kill and unreachable tests as round_state::alive.
fn live(bytes: &[u8]) -> bool {
    word(bytes, 0x1c).is_some_and(|flags| flags & 0x0080_0400 == 0) && word(bytes, 4).is_some_and(|internal| internal & 0x0040_0000 == 0)
}

fn resolve(pawn: usize, layout: &Layout, read: impl Fn(usize, &mut [u8]) -> bool) -> Option<Owner> {
    // One bounded copy per object. No name scans, allocations, locks or calls
    // into the engine from the movement hook. Never retain a borrowed game object.
    let block = |at: usize, bytes: &mut [u8]| address(at) && at.checked_add(bytes.len()).is_some() && read(at, bytes);
    let object = |at: usize, bytes: &mut [u8]| block(at, bytes) && live(bytes);
    let mut buffer = [0u8; 0x17a4];
    if !object(pawn, &mut buffer) || buffer[0x4d] > 1 || word(&buffer, 0x5c)? & 0x0080_0000 == 0 {
        return None;
    }
    let instance = word(&buffer, 0x20)?;
    let class = word(&buffer, 0x24)? as usize;
    let level = word(&buffer, 0x144)? as usize;
    let controller = word(&buffer, 0x938)? as usize;
    let memory = word(&buffer, 0x93c)? as usize;
    let store = word(&buffer, 0x12a4)? as usize;
    // An instance can have an explicit name (the game tests "ESam0" at
    // 0x005f5f19), with no packed suffix. Only the class selects the character.
    if !address(level) || instance & NAME_INDEX == 0 || word(&buffer, 0x358)? as usize != controller {
        return None;
    }
    let speed = float(&buffer, 0x6b4)?;
    let posture = word(&buffer, 0xb24)?;
    let elapsed = float(&buffer, 0x1744)?;
    if !(speed > 0.0 && speed < 3000.0 && elapsed.is_finite() && elapsed >= 0.0) {
        return None;
    }
    // The speed threshold and cooldown belong to the sprint path. Even
    // slight analog movement can steer a walking or crouching Spy.
    let sprint_ready = speed > 200.0 && elapsed > 0.0 && float(&buffer, 0x1740)? == 0.0 && float(&buffer, 0x17a0)? <= 0.0;

    // 0x008c4ed0 checks the player-controller bit and rejects role 2. Allow
    // only the known offline and locally controlled roles on both objects.
    // Possession sets the +0x520/+0x938 pair at 0x00ef1e47 and clears it at
    // 0x00ef257d. Also require the base Controller.Pawn and Pawn.Controller.
    if !object(controller, &mut buffer[..0x588])
        || buffer[0x4d] > 1
        || word(&buffer, 0x60)? & 0x0004_0000 == 0
        || word(&buffer, 0x144)? as usize != level
        || word(&buffer, 0x310)? as usize != pawn
        || word(&buffer, 0x520)? as usize != pawn
    {
        return None;
    }
    // Both input devices feed these axes.
    let x = float(&buffer, 0x578)?;
    let y = float(&buffer, 0x57c)?;
    let amount = float(&buffer, 0x584)?;
    let magnitude = x * x + y * y;
    if !(amount > 0.0 && amount <= 1.05 && magnitude > 0.0001 && magnitude < 4.0) {
        return None;
    }
    // 0x009317d0 binds Controller.Player and Player.Actor in both directions.
    // A spectator's view target does not transfer possession of that player.
    let viewport = word(&buffer, 0x354)? as usize;
    if !object(viewport, &mut buffer[..0x34]) || word(&buffer, 0)? != layout.windows_viewport || word(&buffer, 0x30)? as usize != controller {
        return None;
    }
    if !object(class, &mut buffer[..0x24]) {
        return None;
    }
    let name = word(&buffer, 0x20)?;
    if !read(layout.class_names, &mut buffer[..8]) {
        return None;
    }
    let sam = word(&buffer, 0)?;
    let spy = word(&buffer, 4)?;
    if !(1..=NAME_INDEX).contains(&sam) || !(1..=NAME_INDEX).contains(&spy) || sam == spy || (name != sam && name != spy) {
        return None;
    }

    // Neither the sprint memory nor the history may still belong to an old pawn.
    if !block(memory, &mut buffer[..0x4c]) || word(&buffer, 0x28)? as usize != pawn {
        return None;
    }
    let sprinting = word(&buffer, 0x48)? >> 31 != 0;
    if !block(store, &mut buffer[..0x2c]) || word(&buffer, 0x28)? as usize != pawn {
        return None;
    }
    // All three gaits share the same local Sam/Spy checks in every known
    // EGameMode (campaign, Paladin, co-op and SvM). Solo play has no session.
    if !block(level.checked_add(0x6d0)?, &mut buffer[..4]) {
        return None;
    }
    let info = word(&buffer, 0)? as usize;
    if !address(info) || !block(info.checked_add(0x37c)?, &mut buffer[..1]) || buffer[0] > 10 {
        return None;
    }
    let mode = buffer[0];
    let gait = if sprinting && sprint_ready {
        Gait::Sprint
    } else if !sprinting && elapsed == 0.0 {
        // The game's PlayerIsInCrouch predicate tests this word against 1.
        // Keep other movement states (including stance transitions) native.
        match posture {
            0 => Gait::Standing,
            1 => Gait::Crouched,
            _ => return None,
        }
    } else {
        return None;
    };
    Some(Owner {
        pawn,
        ring: store.checked_add(0x4b8)?,
        controller,
        instance,
        level,
        mode,
        memory,
        gait,
    })
}

#[cfg(test)]
mod tests {
    use hooks_addresses::sprint_turn::DX11;
    use hooks_addresses::sprint_turn::DX9;

    use super::*;

    const PAWN: u32 = 0x1_0000;
    const CONTROLLER: u32 = 0x2_0000;
    const VIEWPORT: u32 = 0x3_0000;
    const CLASS: u32 = 0x4_0000;
    const LEVEL: u32 = 0x5_0000;
    const INFO: u32 = 0x6_0000;
    const MEMORY: u32 = 0x7_0000;
    const STORE: u32 = 0x8_0000;
    const INFO_LINK: u32 = LEVEL + 0x6d0;
    const MODE: u32 = INFO + 0x37c;
    const SAM: u32 = 42;
    const SPY: u32 = 43;

    // A single overridden field models ambiguous inputs and mid-transition objects.
    fn fixture(name: u32, role: u8, change: Option<(usize, usize, u32)>) -> Option<Owner> {
        let dx9 = fixture_for(&DX9, &DX9, name, role, change);
        let dx11 = fixture_for(&DX11, &DX11, name, role, change);
        assert_eq!(dx9, dx11);
        dx9
    }

    fn fixture_for(game: &Layout, layout: &Layout, name: u32, role: u8, change: Option<(usize, usize, u32)>) -> Option<Owner> {
        fixture_with(game, layout, name, role, change.as_slice())
    }

    fn fixture_with(game: &Layout, layout: &Layout, name: u32, role: u8, changes: &[(usize, usize, u32)]) -> Option<Owner> {
        resolve(PAWN as usize, layout, |at, bytes| {
            bytes.fill(0);
            let fields: &[(usize, u32)] = match u32::try_from(at).ok() {
                Some(PAWN) => &[
                    (0x20, name | (1 << 19)),
                    (0x24, CLASS),
                    (0x5c, 0x0080_0000),
                    (0x144, LEVEL),
                    (0x358, CONTROLLER),
                    (0x6b4, 400_f32.to_bits()),
                    (0x938, CONTROLLER),
                    (0x93c, MEMORY),
                    (0x12a4, STORE),
                    (0x1744, 0.25_f32.to_bits()),
                ],
                Some(CONTROLLER) => &[
                    (0x60, 0x0004_0000),
                    (0x144, LEVEL),
                    (0x310, PAWN),
                    (0x354, VIEWPORT),
                    (0x520, PAWN),
                    (0x578, 1_f32.to_bits()),
                    (0x584, 1_f32.to_bits()),
                ],
                Some(VIEWPORT) => &[(0, game.windows_viewport), (0x30, CONTROLLER)],
                Some(CLASS) => &[(0x20, name)],
                Some(INFO_LINK) => &[(0, INFO)],
                Some(MODE) => &[],
                Some(MEMORY) => &[(0x28, PAWN), (0x48, 1 << 31)],
                Some(STORE) => &[(0x28, PAWN)],
                _ if at == game.class_names => &[(0, SAM), (4, SPY)],
                _ => return false,
            };
            if at == PAWN as usize || at == CONTROLLER as usize {
                bytes[0x4d] = role;
            }
            for &(offset, value) in fields {
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            for &(_, offset, value) in changes.iter().filter(|&&(target, ..)| at == target) {
                let size = (bytes.len() - offset).min(4);
                bytes[offset..offset + size].copy_from_slice(&value.to_le_bytes()[..size]);
            }
            true
        })
    }

    fn walking(mode: u32, posture: u32) -> [(usize, usize, u32); 5] {
        [
            (MEMORY as usize, 0x48, 0),
            (PAWN as usize, 0x1744, 0),
            (MODE as usize, 0, mode),
            (PAWN as usize, 0xb24, posture),
            (PAWN as usize, 0x6b4, 32_f32.to_bits()),
        ]
    }

    #[test]
    fn all_gaits_share_the_same_local_player_and_mode_checks() {
        for game in [&DX9, &DX11] {
            for mode in 0..=10 {
                for name in [SAM, SPY] {
                    for role in [0, 1] {
                        let stand = fixture_with(game, game, name, role, &walking(mode, 0)).unwrap();
                        let crouch = fixture_with(game, game, name, role, &walking(mode, 1)).unwrap();
                        let sprint = fixture_for(game, game, name, role, Some((MODE as usize, 0, mode))).unwrap();
                        assert_eq!(stand.gait, Gait::Standing);
                        assert_eq!(crouch.gait, Gait::Crouched);
                        assert_eq!(sprint.gait, Gait::Sprint);
                        assert_eq!(u32::from(stand.mode), mode);
                        assert_ne!(stand, crouch);
                        assert_ne!(stand, sprint);
                    }
                }
            }
        }
    }

    #[test]
    fn walking_rejects_other_classes_remote_players_and_unknown_modes() {
        for game in [&DX9, &DX11] {
            for posture in [0, 1] {
                for mode in 0..=10 {
                    let fields = walking(mode, posture);
                    for (class, role) in [(44, 0), (44, 1), (SAM, 2), (SPY, 2)] {
                        assert_eq!(fixture_with(game, game, class, role, &fields), None);
                    }
                }
                for mode in [11, 255] {
                    for name in [SAM, SPY] {
                        assert_eq!(fixture_with(game, game, name, 1, &walking(mode, posture)), None);
                    }
                }
            }
        }
    }

    #[test]
    fn walking_rejects_transitions_idle_input_and_stale_possession() {
        for (object, offset, value) in [
            (PAWN, 0xb24, 2),
            (PAWN, 0xb24, 7),
            (PAWN, 0x1744, 0.1_f32.to_bits()),
            (MEMORY, 0x48, 1 << 31),
            (PAWN, 0x6b4, 0),
            (PAWN, 0x6b4, f32::NAN.to_bits()),
            (CONTROLLER, 0x578, 0),
            (CONTROLLER, 0x584, 0),
            (VIEWPORT, 0x30, CONTROLLER + 4),
            (STORE, 0x28, PAWN + 4),
        ] {
            for game in [&DX9, &DX11] {
                let mut fields = walking(7, 1).to_vec();
                fields.push((object as usize, offset, value));
                assert_eq!(fixture_with(game, game, SPY, 1, &fields), None);
            }
        }
    }

    #[test]
    fn known_modes_use_the_pawns_own_ring() {
        for mode in 0..=10_u8 {
            let owner = fixture(SAM, 0, Some((MODE as usize, 0, u32::from(mode)))).unwrap();
            assert_eq!(owner.mode, mode);
            assert_eq!(owner.ring, STORE as usize + 0x4b8);
        }
        assert_eq!(fixture(SPY, 1, Some((MODE as usize, 0, 11))), None);
        assert_eq!(fixture(SPY, 1, Some((INFO_LINK as usize, 0, 0))), None);
    }

    #[test]
    fn rejects_inactive_sprints_stale_history_and_invalid_input() {
        for (object, offset, value) in [
            (MEMORY, 0x28, PAWN + 4),
            (MEMORY, 0x48, 0x7fff_ffff),
            (STORE, 0x28, PAWN + 4),
            (PAWN, 0x6b4, 200_f32.to_bits()),
            (PAWN, 0x6b4, 3000_f32.to_bits()),
            (PAWN, 0x1740, 1_f32.to_bits()),
            (PAWN, 0x1744, 0),
            (PAWN, 0x1744, f32::INFINITY.to_bits()),
            (PAWN, 0x17a0, 0.1_f32.to_bits()),
            (CONTROLLER, 0x578, 0),
            (CONTROLLER, 0x578, 2_f32.to_bits()),
            (CONTROLLER, 0x57c, f32::NAN.to_bits()),
            (CONTROLLER, 0x584, 0),
            (CONTROLLER, 0x584, 1.06_f32.to_bits()),
        ] {
            assert_eq!(fixture(SPY, 1, Some((object as usize, offset, value))), None);
        }
    }

    #[test]
    fn local_campaign_coop_and_spy_are_eligible() {
        assert!(fixture(SAM, 0, None).is_some());
        assert!(fixture(SAM, 0, Some((PAWN as usize, 0x20, 123))).is_some());
        assert!(fixture(SAM, 1, None).is_some());
        assert!(fixture(SPY, 1, None).is_some());
        assert_eq!(fixture(44, 1, None), None, "merc or any other class");
        assert_eq!(fixture(SPY, 2, None), None, "remote role");
        assert_eq!(fixture(SPY, 3, None), None, "unknown role");
    }

    #[test]
    fn rejects_remote_hosted_unpossessed_and_stale_objects() {
        for (object, offset, value) in [
            (VIEWPORT, 0, 1), // network connection instead of a viewport
            (VIEWPORT, 0x30, CONTROLLER + 4),
            (CONTROLLER, 0x354, 0),
            (CONTROLLER, 0x520, PAWN + 4),
            (CONTROLLER, 0x310, PAWN + 4),
            (CONTROLLER, 0x144, LEVEL + 4),
            (CONTROLLER, 0x60, 0),
            (CONTROLLER, 0x4d, 2),
            (PAWN, 0x4d, 2),
            (PAWN, 0x938, 0),
            (PAWN, 0x358, 0),
            (PAWN, 0x5c, 0),
            (PAWN, 0x1c, 0x400),
            (PAWN, 0x20, 0),
            (PAWN, 4, 0x0040_0000),
            (PAWN, 0x24, 0xffff_fffc),
            (CLASS, 0x20, 44),
        ] {
            assert_eq!(fixture(SPY, 1, Some((object as usize, offset, value))), None);
        }
        for game in [&DX9, &DX11] {
            for id in [SPY, 0] {
                assert_eq!(fixture_for(game, game, SPY, 1, Some((game.class_names, 0, id))), None);
            }
        }
    }

    #[test]
    fn rejects_the_other_builds_viewport_and_class_table() {
        for (game, other) in [(&DX9, &DX11), (&DX11, &DX9)] {
            assert_eq!(fixture_for(game, other, SPY, 1, None), None);
            let wrong_viewport = Some((VIEWPORT as usize, 0, other.windows_viewport));
            assert_eq!(fixture_for(game, other, SPY, 1, wrong_viewport), None);
        }
    }

    #[test]
    fn reusing_a_pawn_address_does_not_reuse_its_identity() {
        let first = fixture(SAM, 0, None).unwrap();
        let second = fixture(SAM, 0, Some((PAWN as usize, 0x20, SAM | (2 << 19)))).unwrap();
        assert_eq!(first.pawn, second.pawn);
        assert_ne!(first, second);
    }
}
