//! Three crashes in the game's co-op AI and per-player bookkeeping, which fall out of step when
//! players join or leave a match (the crash review of 1 Dec 2026, November's crashes). Each is a
//! read through something that isn't there, guarded onto a path the game already takes:
//!
//! - **group-fix**, `Blacklist_DX11_game.exe+0xd83b92` reading `0x32c` (tyrchyus, 0.5.6): a loop
//!   over an AI group's members (DX11 `0x1183b60`) tests each member's flags, with a null entry
//!   in the list. That member is passed over as the loop does for one that fails the test.
//! - **slot-fix**, `+0xd4a8a6` reading `[array + index*0x420 + 0x20c]` (Leon, joining a co-op
//!   match under way): a game state's per-player update (DX11 `0x114a7c0`) indexes an array
//!   (`[this+0x1a0]`, its count at `+0x1a4`) with a player index past its end. The update's
//!   last step, for that player, is left out, and the function ends as it does after it.
//! - **zone-fix**, `+0xf15e90` reading `0xe8` (Leon): a pawn's zone test (DX11 `0x1315e10`)
//!   asks a lookup for the pawn's zone and reads its count, with the lookup answering 0. The
//!   function leaves by its own "no zone" exit (answering 0).
//!
//! Each is matched by a signature unique in both executables (`hooks-addresses`'
//! `crash_fixes::ai_guards`, in `check_crash_fixes`), with the place it goes to checked; the
//! build is left alone otherwise. Counted, and logged when a count changes.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hooks_addresses::crash_fixes::ai_guards;
use hooks_addresses::crash_fixes::ai_guards::Guard;
use hooks_addresses::crash_fixes::ai_guards::GROUP_LEN;
use hooks_addresses::crash_fixes::ai_guards::SLOT_COUNT_OFFSET;
use hooks_addresses::crash_fixes::ai_guards::SLOT_LEN;
use hooks_addresses::crash_fixes::ai_guards::SLOT_SIZE;
use hooks_addresses::crash_fixes::ai_guards::ZONE_LEN;
use tracing::info;
use tracing::warn;

static GROUPS: AtomicU32 = AtomicU32::new(0);
static SLOTS: AtomicU32 = AtomicU32::new(0);
static ZONES: AtomicU32 = AtomicU32::new(0);

#[allow(clippy::cast_possible_truncation)]
fn rel(stub: u32, code: &[u8], target: u32) -> [u8; 4] {
    target.wrapping_sub(stub + code.len() as u32 + 4).to_le_bytes()
}

fn count(code: &mut Vec<u8>, counter: u32) {
    code.extend_from_slice(&[0xF0, 0xFF, 0x05]); // lock inc dword [counter]
    code.extend_from_slice(&counter.to_le_bytes());
}

fn jmp(code: &mut Vec<u8>, stub: u32, target: u32) {
    code.push(0xE9);
    let r = rel(stub, code, target);
    code.extend_from_slice(&r);
}

/// A short conditional jump (`opcode`, then its displacement, filled in by [`land`]): where it is.
fn short_jump(code: &mut Vec<u8>, opcode: u8) -> usize {
    code.extend_from_slice(&[opcode, 0]);
    code.len() - 1
}

/// The short jump at `at` (from [`short_jump`]) lands here, at the code's end so far.
#[allow(clippy::cast_possible_truncation)]
fn land(code: &mut [u8], at: usize) {
    code[at] = u8::try_from(code.len() - (at + 1)).expect("a short jump");
}

/// The group loop's stub: a null member goes on to the next; else the replaced load and test,
/// and on to `cont` (its `je`, on the test's flags).
fn assemble_group(stub: u32, g: Guard, counter: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(40);
    code.extend_from_slice(&[0x8B, 0x10]); // mov edx,[eax]
    code.extend_from_slice(&[0x85, 0xD2]); // test edx,edx
    let none = short_jump(&mut code, 0x74); // jz none
    code.extend_from_slice(&[0xF6, 0x82, 0x2C, 0x03, 0x00, 0x00, 0x01]); // test byte [edx+0x32c],1
    jmp(&mut code, stub, g.cont as u32);
    land(&mut code, none);
    count(&mut code, counter);
    jmp(&mut code, stub, g.fail as u32);
    code
}

/// The per-player update's stub: an index past the array's end goes on to `fail`; else the
/// replaced load and on to `cont`. `ebx` is the index times the element size.
fn assemble_slot(stub: u32, g: Guard, counter: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(48);
    code.push(0x52); // push edx
    code.extend_from_slice(&[0x8B, 0x96]); // mov edx,[esi+count]
    code.extend_from_slice(&SLOT_COUNT_OFFSET.to_le_bytes());
    code.extend_from_slice(&[0x69, 0xD2]); // imul edx,edx,size
    code.extend_from_slice(&SLOT_SIZE.to_le_bytes());
    code.extend_from_slice(&[0x3B, 0xDA]); // cmp ebx,edx
    code.push(0x5A); // pop edx (flags kept)
    let none = short_jump(&mut code, 0x73); // jae none
    code.extend_from_slice(&[0x8B, 0x94, 0x19, 0x0C, 0x02, 0x00, 0x00]); // mov edx,[ecx+ebx+0x20c]
    jmp(&mut code, stub, g.cont as u32);
    land(&mut code, none);
    count(&mut code, counter);
    jmp(&mut code, stub, g.fail as u32);
    code
}

/// The zone test's stub: no zone (the lookup answered 0) leaves by the "no zone" exit; else the
/// replaced bytes and on to `cont`.
fn assemble_zone(stub: u32, g: Guard, counter: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(40);
    code.extend_from_slice(&[0x85, 0xC0]); // test eax,eax
    let none = short_jump(&mut code, 0x74); // jz none
    code.extend_from_slice(&[0x0F, 0x57, 0xC0]); // xorps xmm0,xmm0
    code.extend_from_slice(&[0x8B, 0xC8]); // mov ecx,eax
    code.extend_from_slice(&[0x8B, 0x81, 0xE8, 0x00, 0x00, 0x00]); // mov eax,[ecx+0xe8]
    jmp(&mut code, stub, g.cont as u32);
    land(&mut code, none);
    count(&mut code, counter);
    jmp(&mut code, stub, g.fail as u32);
    code
}

/// Writes `body` to newly allocated code memory kept for the game's life, and the jump to it over
/// `len` bytes at `site`. The stub's address, if the jump went in.
unsafe fn install_stub(site: u32, len: usize, body: impl FnOnce(u32) -> Vec<u8>) -> Option<u32> {
    let alloc = region::alloc(64, region::Protection::READ_WRITE_EXECUTE).ok()?;
    let stub = alloc.as_ptr::<u8>().cast_mut();
    let code = body(stub as u32);
    std::ptr::copy_nonoverlapping(code.as_ptr(), stub, code.len());
    std::mem::forget(alloc);
    let mut patch = vec![0x90u8; len];
    patch[0] = 0xE9;
    patch[1..5].copy_from_slice(&(stub as u32).wrapping_sub(site + 5).to_le_bytes());
    crate::writemem(site as *mut u8, &patch).then_some(stub as u32)
}

/// Installs the three guards, each on its own (one not found leaves the others in). Once, at
/// startup, before the game runs any of these.
pub unsafe fn guard_ai() {
    let Some(image) = crate::game_image() else {
        warn!("group-fix, slot-fix, zone-fix: the game's sections weren't found -> skipped");
        return;
    };
    match ai_guards::group_member(&image) {
        Ok(g) => match install_stub(g.site as u32, GROUP_LEN, |stub| assemble_group(stub, g, std::ptr::addr_of!(GROUPS) as u32)) {
            Some(stub) => {
                crate::fix_stats::installed("group-fix", &[&GROUPS]);
                info!("group-fix: an AI group's member test @ {:#010x} passes over a null member (stub {stub:#010x})", g.site);
            }
            None => warn!("group-fix: its jump didn't go in"),
        },
        Err(what) => warn!("group-fix: {what} -> skipped (unknown build?)"),
    }
    match ai_guards::player_slot(&image) {
        Ok(g) => match install_stub(g.site as u32, SLOT_LEN, |stub| assemble_slot(stub, g, std::ptr::addr_of!(SLOTS) as u32)) {
            Some(stub) => {
                crate::fix_stats::installed("slot-fix", &[&SLOTS]);
                info!(
                    "slot-fix: the per-player update's array read @ {:#010x} leaves out a player past the array (stub {stub:#010x})",
                    g.site
                );
            }
            None => warn!("slot-fix: its jump didn't go in"),
        },
        Err(what) => warn!("slot-fix: {what} -> skipped (unknown build?)"),
    }
    match ai_guards::zone(&image) {
        Ok(g) => match install_stub(g.site as u32, ZONE_LEN, |stub| assemble_zone(stub, g, std::ptr::addr_of!(ZONES) as u32)) {
            Some(stub) => {
                crate::fix_stats::installed("zone-fix", &[&ZONES]);
                info!(
                    "zone-fix: the pawn zone test @ {:#010x} leaves by its no-zone exit when there's none (stub {stub:#010x})",
                    g.site
                );
            }
            None => warn!("zone-fix: its jump didn't go in"),
        },
        Err(what) => warn!("zone-fix: {what} -> skipped (unknown build?)"),
    }

    let spawned = std::thread::Builder::new().name("fe-ai-guards".into()).spawn(|| {
        let mut logged = (0, 0, 0);
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let now = (GROUPS.load(Ordering::Relaxed), SLOTS.load(Ordering::Relaxed), ZONES.load(Ordering::Relaxed));
            if now != logged {
                info!(
                    "ai guards: a null AI group member {} times, a player past the per-player array {} times, a pawn with no zone {} times: the game would have crashed",
                    now.0, now.1, now.2
                );
                logged = now;
            }
        }
    });
    if let Err(e) = spawned {
        warn!("ai guards: their log thread couldn't start ({e})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(code: &[u8], stub: u32, at: usize) -> u32 {
        (stub + at as u32 + 4).wrapping_add(u32::from_le_bytes(code[at..at + 4].try_into().unwrap()))
    }

    /// The short jump whose displacement is at `at` lands on the start of the stub's counter
    /// increment (`lock inc dword [counter]`), not in the middle of an instruction.
    fn assert_lands_on_the_counter(code: &[u8], at: usize) {
        let lands = at + 1 + usize::from(code[at]);
        assert_eq!(&code[lands..lands + 3], &[0xF0, 0xFF, 0x05], "the jump at {at} lands at {lands}");
    }

    fn guard() -> Guard {
        Guard {
            site: 0x1183b90,
            cont: 0x1183b99,
            fail: 0x1183bc8,
        }
    }

    #[test]
    fn a_null_group_member_goes_on_to_the_next() {
        let (stub, counter) = (0x1000_0000, 0x2000_0000);
        let code = assemble_group(stub, guard(), counter);
        assert_eq!(&code[..5], &[0x8B, 0x10, 0x85, 0xD2, 0x74]);
        assert_lands_on_the_counter(&code, 5);
        assert_eq!(&code[6..13], &[0xF6, 0x82, 0x2C, 0x03, 0x00, 0x00, 0x01], "the game's own test");
        assert_eq!(code[13], 0xE9);
        assert_eq!(target(&code, stub, 14), 0x1183b99);
        assert_eq!(&code[18..21], &[0xF0, 0xFF, 0x05]);
        assert_eq!(code[25], 0xE9);
        assert_eq!(target(&code, stub, 26), 0x1183bc8);
        assert_eq!(code.len(), 30);
    }

    #[test]
    fn a_player_past_the_array_is_left_out() {
        let (stub, counter) = (0x1000_0000, 0x2000_0000);
        let g = Guard {
            site: 0x114a8a6,
            cont: 0x114a8ad,
            fail: 0x114a8b5,
        };
        let code = assemble_slot(stub, g, counter);
        assert_eq!(code[0], 0x52);
        assert_eq!(&code[1..3], &[0x8B, 0x96]);
        assert_eq!(&code[3..7], &0x1a4u32.to_le_bytes());
        assert_eq!(&code[7..9], &[0x69, 0xD2]);
        assert_eq!(&code[9..13], &0x420u32.to_le_bytes());
        assert_eq!(&code[13..16], &[0x3B, 0xDA, 0x5A]);
        assert_eq!(code[16], 0x73);
        assert_lands_on_the_counter(&code, 17);
        assert_eq!(&code[18..25], &[0x8B, 0x94, 0x19, 0x0C, 0x02, 0x00, 0x00], "the game's own read");
        assert_eq!(code[25], 0xE9);
        assert_eq!(target(&code, stub, 26), g.cont as u32);
    }

    #[test]
    fn a_pawn_with_no_zone_leaves_by_its_exit() {
        let (stub, counter) = (0x1000_0000, 0x2000_0000);
        let g = Guard {
            site: 0x1315e8b,
            cont: 0x1315e96,
            fail: 0x1316119,
        };
        let code = assemble_zone(stub, g, counter);
        assert_eq!(&code[..3], &[0x85, 0xC0, 0x74]);
        assert_lands_on_the_counter(&code, 3);
        assert_eq!(
            &code[4..16],
            &[0x0F, 0x57, 0xC0, 0x8B, 0xC8, 0x8B, 0x81, 0xE8, 0x00, 0x00, 0x00, 0xE9][..12],
            "the game's own bytes"
        );
        assert_eq!(target(&code, stub, 16), g.cont as u32);
        assert_eq!(&code[20..23], &[0xF0, 0xFF, 0x05]);
        assert_eq!(code[27], 0xE9);
        assert_eq!(target(&code, stub, 28), g.fail as u32);
    }
}
