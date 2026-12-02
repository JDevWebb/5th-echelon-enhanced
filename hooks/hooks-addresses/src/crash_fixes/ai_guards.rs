//! Three places in the game's co-op AI and per-player bookkeeping that fall out of step when
//! players join or leave a match, each guarded onto a path the game already has (the hooks'
//! `ai_guards` has the story of each):
//! - [`group_member`]: a list of an AI group's members with a null entry;
//! - [`player_slot`]: an index past the end of the per-player array;
//! - [`zone`]: a pawn's zone lookup that answers nothing.

use super::parse;
use super::Image;

/// A loop over an AI group's members (DX11 fn `0x1183b60`, DX9 `0x1415920`): **`mov edx,[eax]` /
/// `test byte [edx+0x32c],1`** (the crash, `+0xd83b92`, with the member null) / `je <next
/// member>` / `mov edi,[esi+0xbc]` ...
const GROUP: &str = "8B 10 F6 82 2C 03 00 00 01 74 ?? 8B BE BC 00 00 00 33 D2 85 FF";
/// The bytes the jump replaces (the load and the test; the `je` after them uses its flags).
pub const GROUP_LEN: usize = 9;

/// A game state's per-player update (DX11 fn `0x114a7c0`, DX9 `0x13dc5e0`): `fstp [esi+0x664]` /
/// **`mov edx,[ecx+ebx+0x20c]`** (the crash, `+0xd4a8a6`: `ebx` is the player's index times
/// `0x420`, past the array `[esi+0x1a0]` when a player joined a match under way) / `push edx` /
/// `mov ecx,esi` / `call` / the function's exit.
const SLOT: &str = "D9 9E 64 06 00 00 8B 94 19 0C 02 00 00 52 8B CE E8 ?? ?? ?? ?? 8B 4D F4 64 89 0D";
const SLOT_AT: usize = 6;
pub const SLOT_LEN: usize = 7;
/// Where the function goes on: after the `call`, this far into the signature.
const SLOT_SKIP_AT: usize = 21;
/// The array's element count, beside its pointer (`[esi+0x1a0]`, `+0x1a4`) and an element's size.
pub const SLOT_COUNT_OFFSET: u32 = 0x1a4;
pub const SLOT_SIZE: u32 = 0x420;

/// A pawn's zone test (DX11 fn `0x1315e10`, DX9 `0x15a7b90`): `call <lookup>` / **`xorps xmm0,xmm0`
/// / `mov ecx,eax` / `mov eax,[ecx+0xe8]`** (the crash, `+0xf15e90`, with the lookup answering
/// 0) / `mov [ebp-0x14],ecx` / ... / `cmp eax,esi` / `jle <the loop's end>`.
const ZONE: &str = "E8 ?? ?? ?? ?? 0F 57 C0 8B C8 8B 81 E8 00 00 00 89 4D EC 89 75 F0 F3 0F 11 45 F8 3B C6 0F 8E ?? ?? ?? ??";
const ZONE_AT: usize = 5;
pub const ZONE_LEN: usize = 11;
/// The `jle`'s rel32, in the signature.
const ZONE_JLE: usize = 31;
/// The function's "no zone" exit: `pop esi` / `xor eax,eax` / `pop ebx` / `mov esp,ebp` / `pop ebp`
/// / `ret 8`, found within this far after the loop's end.
const ZONE_EXIT: [u8; 10] = [0x5E, 0x33, 0xC0, 0x5B, 0x8B, 0xE5, 0x5D, 0xC2, 0x08, 0x00];
const ZONE_EXIT_WITHIN: usize = 0x60;

/// A guard's place: where its bytes are, where it goes on, and where a null goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guard {
    pub site: usize,
    pub cont: usize,
    pub fail: usize,
}

pub fn group_member(img: &Image) -> Result<Guard, String> {
    let site = img.find(&parse(GROUP)).map_err(|n| format!("the group members' loop matched {n} times"))?;
    // The `je` (rel8, after the test) goes to the next member.
    let rel = *img.bytes(site + GROUP_LEN + 1, 1).ok_or("the group's je")?.first().ok_or("the group's je")?;
    let fail = (site + GROUP_LEN + 2).wrapping_add(usize::from(rel));
    // The next member: `inc ebx` / `add eax,0xc` / `cmp ebx,ecx`.
    if img.bytes(fail, 6) != Some(&[0x43, 0x83, 0xC0, 0x0C, 0x3B, 0xD9][..]) {
        return Err(format!("the group's next member isn't at {fail:#010x}"));
    }
    Ok(Guard {
        site,
        cont: site + GROUP_LEN,
        fail,
    })
}

pub fn player_slot(img: &Image) -> Result<Guard, String> {
    let at = img.find(&parse(SLOT)).map_err(|n| format!("the per-player update matched {n} times"))?;
    let skip = at + SLOT_SKIP_AT;
    // Past the call: `mov ecx,[ebp-0xc]` / `mov fs:[0],ecx` (the function's exit path), as the signature has it.
    let site = at + SLOT_AT;
    Ok(Guard {
        site,
        cont: site + SLOT_LEN,
        fail: skip,
    })
}

pub fn zone(img: &Image) -> Result<Guard, String> {
    let at = img.find(&parse(ZONE)).map_err(|n| format!("the zone test matched {n} times"))?;
    let loop_end = img.rel32_target(at + ZONE_JLE).ok_or("the zone test's jle")?;
    let near = img.bytes(loop_end, ZONE_EXIT_WITHIN + ZONE_EXIT.len()).ok_or("the zone test's end")?;
    let exits: Vec<usize> = near.windows(ZONE_EXIT.len()).enumerate().filter(|(_, w)| *w == ZONE_EXIT).map(|(i, _)| i).collect();
    let [exit] = exits[..] else {
        return Err(format!("the zone test's \"no zone\" exit was found {} times after {loop_end:#010x}", exits.len()));
    };
    let site = at + ZONE_AT;
    Ok(Guard {
        site,
        cont: site + ZONE_LEN,
        fail: loop_end + exit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(sig: &str) -> Vec<u8> {
        parse(sig).into_iter().map(|b| b.unwrap_or(0x90)).collect()
    }

    #[test]
    fn finds_the_group_loop_and_its_next_member() {
        let mut text = vec![0xCC; 0x10];
        let mut sig = fill(GROUP);
        sig[GROUP_LEN + 1] = 0x2D; // je rel8
        text.extend(sig);
        text.resize(0x10 + GROUP_LEN + 2 + 0x2D, 0x90);
        text.extend([0x43, 0x83, 0xC0, 0x0C, 0x3B, 0xD9]);
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        let g = group_member(&img).unwrap();
        assert_eq!((g.site, g.cont, g.fail), (0x40_1010, 0x40_1019, 0x40_1010 + 11 + 0x2D));
        let n = text.len();
        text[n - 1] = 0;
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        assert!(group_member(&img).unwrap_err().contains("next member"));
    }

    #[test]
    fn finds_the_per_player_update_and_where_it_goes_on() {
        let mut text = vec![0xCC; 0x10];
        text.extend(fill(SLOT));
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        let g = player_slot(&img).unwrap();
        assert_eq!((g.site, g.cont, g.fail), (0x40_1016, 0x40_101d, 0x40_1025));
        assert_eq!(&fill(SLOT)[SLOT_AT..SLOT_AT + SLOT_LEN], &[0x8B, 0x94, 0x19, 0x0C, 0x02, 0x00, 0x00]);
    }

    #[test]
    fn finds_the_zone_test_and_its_no_zone_exit() {
        let mut text = vec![0xCC; 0x10];
        let mut sig = fill(ZONE);
        // The jle's rel32: to 0x100 into text.
        let rel = (0x100i64 - (0x10 + ZONE_JLE + 4) as i64) as i32;
        sig[ZONE_JLE..ZONE_JLE + 4].copy_from_slice(&rel.to_le_bytes());
        text.extend(sig);
        text.resize(0x100 + 0x1d, 0x90);
        text.extend(ZONE_EXIT);
        text.resize(0x100 + 0x80, 0x90);
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        let g = zone(&img).unwrap();
        assert_eq!((g.site, g.cont, g.fail), (0x40_1015, 0x40_1020, 0x40_1000 + 0x100 + 0x1d));
        assert_eq!(
            &fill(ZONE)[ZONE_AT..ZONE_AT + ZONE_LEN],
            &[0x0F, 0x57, 0xC0, 0x8B, 0xC8, 0x8B, 0x81, 0xE8, 0x00, 0x00, 0x00]
        );
    }
}
