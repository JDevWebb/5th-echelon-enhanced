//! Four places in the game's code that read through a pointer that can be null, each guarded
//! onto a path the game already has (the hooks' `null_guards` has the story of each):
//! - [`hit`]: a character's hit handler, when the hit's actor didn't resolve;
//! - [`stimulus`]: a noise reaching a non-player character with no Controller;
//! - [`held_item`]: the getter of an item's `+0x310`, asked about no item;
//! - [`extraction_row`]: two unguarded calls of an extraction result row's getter.

use super::parse;
use super::Image;

/// A character's hit handler (DX11 fn `0xdee320`, DX9 `0x1083c60`), where it tests the hit
/// actor's flags: `jmp` (the branch before) / **`mov eax,[esi+4]` / `test byte [eax+0x60],1`** /
/// `je` / `or dword [ebx+0x860],1`. Both ways here come straight after the prologue.
const HIT: &str = "E9 ?? ?? ?? ?? 8B 46 04 F6 40 60 01 0F 84 ?? ?? ?? ?? 83 8B 60 08 00 00 01";
const HIT_AT: usize = 5;
/// The bytes replaced: the load and the test (the `je` after them uses the test's flags).
pub const HIT_LEN: usize = 7;
/// The function's exit (`pop edi` / `pop esi` / `pop ebx` / `mov esp,ebp` / `pop ebp` /
/// `ret 4`), this far after the replaced bytes' start, which the function's own branches take.
const HIT_EXIT_AFTER: usize = 0x5a1;
const HIT_EXIT: [u8; 9] = [0x5F, 0x5E, 0x5B, 0x8B, 0xE5, 0x5D, 0xC2, 0x04, 0x00];

/// In the noise stimulus's loop over characters (DX11 fn `0xeec410`, DX9 `0x11806d0`):
/// `cmp eax,edi` / `je <next character>` / **`mov ecx,[esi+0x854]` / `mov edx,[ebp-0x3c]`** /
/// `push 1` / ... / `mov ecx,[esi+0x910]` (the Controller) / ... / `mov edx,[ecx+0x580]` (the
/// crash, `+0xaec8a8`).
const STIMULUS: &str = "3B C7 0F 84 ?? ?? ?? ?? 8B 8E 54 08 00 00 8B 55 C4 6A 01 ?? ?? 8D 8E 9C 00 00 00 ?? 8B 8E 10 09 00 00 ?? ?? ?? ?? 8B 91 80 05 00 00";
const STIMULUS_AT: usize = 8;
pub const STIMULUS_LEN: usize = 9;
/// `xorps xmm0,xmm0`, where the loop goes on to its next character (the `je` before jumps there).
const NEXT_CHARACTER: [u8; 3] = [0x0F, 0x57, 0xC0];

/// A player state's tick (DX11 `0x15c5bf5`, DX9 `0x1857615`): `mov ecx,[edx+0x93c]` / `call`
/// (the held item, or 0) / `mov ecx,eax` / **`call <getter>`** / `mov [esi+0x330],eax`.
const HELD_ITEM_CALLER: &str = "8B 8A 3C 09 00 00 E8 ?? ?? ?? ?? 8B C8 E8 ?? ?? ?? ?? 89 86 30 03 00 00";
const HELD_ITEM_CALL: usize = 13;
/// The getter (DX11 `0xe5eb40`, DX9 `0x10f4360`): `mov eax,[ecx+0x310]` / `ret`. Five functions
/// are these bytes, so it's found through its caller.
const GETTER: [u8; 7] = [0x8B, 0x81, 0x10, 0x03, 0x00, 0x00, 0xC3];
/// The bytes the jump replaces (all of the `mov`'s bytes the jump covers).
pub const GETTER_LEN: usize = 5;

/// The extraction result row's update (DX11 `0xbe6090`, DX9 `0xe7ca20`): after a getter call,
/// **`cmp dword [eax+0x28],0` / `je`** reads the row's `+0x28` without checking that the getter
/// returned one (FinePleasure, 0.5.9, `+0x7e6198` / DX9 `+0xa7cb78`: `eax=0`).
const EXTRACTION_ROW_FIRST: &str = "8B CE 83 CF FF E8 ?? ?? ?? ?? 83 78 28 00 74 62";
const EXTRACTION_ROW_FIRST_AT: usize = 10;
/// The bytes replaced: the `cmp` and its `je` (the guard reproduces the test).
pub const EXTRACTION_ROW_FIRST_LEN: usize = 6;

/// The same function, after its first Scaleform call and one more getter call: **`mov
/// ecx,[eax+0x28]` / `push -1` / `push edi` / `call`** (`+0x7e61e3` / DX9 `+0xa7cbc3`), with no
/// null check. The guard replaces the load and the first push; `push edi` stays.
const EXTRACTION_ROW_SECOND: &str = "C7 45 FC 00 00 00 00 8B CE E8 ?? ?? ?? ?? 8B 48 28 6A FF 57 E8";
const EXTRACTION_ROW_SECOND_AT: usize = 14;
/// The bytes replaced: the `mov ecx,[eax+0x28]` and `push -1`.
pub const EXTRACTION_ROW_SECOND_LEN: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub site: usize,
    pub cont: usize,
    pub exit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stimulus {
    pub site: usize,
    pub cont: usize,
    pub next_character: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractionRow {
    /// The first null dereference (`cmp dword [eax+0x28],0`); `cont` is its `je`'s fall-through
    /// and `zero` is where the game goes when the row has no value.
    pub site: usize,
    pub cont: usize,
    pub zero: usize,
    /// The second dereference (`mov ecx,[eax+0x28]`): `cont` is the `push edi` the guard returns
    /// to; `skip` is after the Scaleform call, where it sets the result to -1 and cleans up.
    pub second: usize,
    pub second_cont: usize,
    pub skip: usize,
}

pub fn hit(img: &Image) -> Result<Hit, String> {
    let site = img.find(&parse(HIT)).map_err(|n| format!("the hit handler's actor test matched {n} times"))? + HIT_AT;
    let exit = site + HIT_EXIT_AFTER;
    if img.bytes(exit, HIT_EXIT.len()) != Some(&HIT_EXIT[..]) {
        return Err(format!("the hit handler doesn't end at {exit:#010x}"));
    }
    Ok(Hit { site, cont: site + HIT_LEN, exit })
}

pub fn stimulus(img: &Image) -> Result<Stimulus, String> {
    let at = img.find(&parse(STIMULUS)).map_err(|n| format!("the noise stimulus's loop matched {n} times"))?;
    let next_character = img.rel32_target(at + 4).ok_or("the noise stimulus's je")?;
    if img.bytes(next_character, NEXT_CHARACTER.len()) != Some(&NEXT_CHARACTER[..]) {
        return Err(format!("the noise stimulus's next character isn't at {next_character:#010x}"));
    }
    let site = at + STIMULUS_AT;
    Ok(Stimulus {
        site,
        cont: site + STIMULUS_LEN,
        next_character,
    })
}

/// The getter's address.
pub fn held_item(img: &Image) -> Result<usize, String> {
    let at = img.find(&parse(HELD_ITEM_CALLER)).map_err(|n| format!("the held item's caller matched {n} times"))?;
    let getter = img.rel32_target(at + HELD_ITEM_CALL + 1).ok_or("the held item's call")?;
    if img.bytes(getter, GETTER.len()) != Some(&GETTER[..]) {
        return Err(format!("the held item's getter at {getter:#010x} isn't `mov eax,[ecx+0x310]; ret`"));
    }
    Ok(getter)
}

/// Both unguarded dereferences of the extraction row's getter, with the places their guarded
/// branches go to.
pub fn extraction_row(img: &Image) -> Result<ExtractionRow, String> {
    let first_at = img
        .find(&parse(EXTRACTION_ROW_FIRST))
        .map_err(|n| format!("the extraction row's first getter test matched {n} times"))?;
    let site = first_at + EXTRACTION_ROW_FIRST_AT;
    let cont = site + EXTRACTION_ROW_FIRST_LEN;
    // The short `je` at site+4 has displacement +0x62 in both builds.
    let zero = cont + 0x62;
    if img.bytes(site + 4, 2) != Some(&[0x74, 0x62]) || img.bytes(zero, 1) != Some(&[0x57]) {
        return Err(format!("the extraction row's zero branch at {zero:#010x} is not `push edi`"));
    }

    let second_at = img
        .find(&parse(EXTRACTION_ROW_SECOND))
        .map_err(|n| format!("the extraction row's second getter test matched {n} times"))?;
    let second = second_at + EXTRACTION_ROW_SECOND_AT;
    let second_cont = second + EXTRACTION_ROW_SECOND_LEN;
    let skip = second + 0x0e;
    if img.bytes(second_cont, 1) != Some(&[0x57]) || img.bytes(skip, 7) != Some(&[0xC7, 0x45, 0xFC, 0xFF, 0xFF, 0xFF, 0xFF]) {
        return Err(format!("the extraction row's second site doesn't join at {second_cont:#010x} / {skip:#010x}"));
    }
    Ok(ExtractionRow {
        site,
        cont,
        zero,
        second,
        second_cont,
        skip,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(sig: &str) -> Vec<u8> {
        parse(sig).into_iter().map(|b| b.unwrap_or(0x90)).collect()
    }

    #[test]
    fn finds_the_hit_handlers_test_and_its_exit() {
        let mut text = vec![0xCC; 0x10];
        text.extend(fill(HIT));
        let site = 0x10 + HIT_AT;
        text.resize(site + HIT_EXIT_AFTER, 0x90);
        text.extend(HIT_EXIT);
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        let h = hit(&img).unwrap();
        assert_eq!(
            h,
            Hit {
                site: 0x40_1000 + site,
                cont: 0x40_1000 + site + 7,
                exit: 0x40_1000 + site + 0x5a1
            }
        );
        assert_eq!(&fill(HIT)[HIT_AT..HIT_AT + HIT_LEN], &[0x8B, 0x46, 0x04, 0xF6, 0x40, 0x60, 0x01]);
        let n = text.len();
        text[n - 1] = 0x01;
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        assert!(hit(&img).unwrap_err().contains("doesn't end"));
    }

    #[test]
    fn finds_the_stimulus_site_and_where_the_loop_goes_on() {
        let mut text = vec![0xCC; 0x10];
        text.extend(fill(STIMULUS));
        text.resize(0x200, 0x90);
        text.extend(NEXT_CHARACTER);
        // The je's rel32 (at +4) to 0x200.
        let rel = (0x200i64 - (0x10 + 4 + 4) as i64) as i32;
        text[0x14..0x18].copy_from_slice(&rel.to_le_bytes());
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        let s = stimulus(&img).unwrap();
        assert_eq!(
            s,
            Stimulus {
                site: 0x40_1018,
                cont: 0x40_1021,
                next_character: 0x40_1200
            }
        );
        assert_eq!(
            &fill(STIMULUS)[STIMULUS_AT..STIMULUS_AT + STIMULUS_LEN],
            &[0x8B, 0x8E, 0x54, 0x08, 0x00, 0x00, 0x8B, 0x55, 0xC4]
        );
        text[0x200] = 0x90;
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        assert!(stimulus(&img).unwrap_err().contains("next character"));
    }

    #[test]
    fn finds_the_getter_through_its_caller() {
        let mut text = vec![0xCC; 0x10];
        text.extend(GETTER);
        text.resize(0x40, 0xCC);
        text.extend(fill(HELD_ITEM_CALLER));
        let call = 0x40 + HELD_ITEM_CALL;
        let rel = (0x10i64 - (call as i64 + 5)) as i32;
        text[call + 1..call + 5].copy_from_slice(&rel.to_le_bytes());
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        assert_eq!(held_item(&img), Ok(0x40_1010));
        text[0x10] = 0x8A;
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        assert!(held_item(&img).unwrap_err().contains("isn't"));
    }

    #[test]
    fn finds_both_extraction_row_sites_and_their_guarded_destinations() {
        let mut text = vec![0xCC; 0x10];
        text.extend(fill(EXTRACTION_ROW_FIRST));
        // Its je at +4 goes +0x62 from after its six bytes (the signature carries the 0x62).
        let zero = 0x10 + EXTRACTION_ROW_FIRST_AT + EXTRACTION_ROW_FIRST_LEN + 0x62;
        text.resize(zero + 1, 0x90);
        text[zero] = 0x57;

        let second = 0x200;
        text.resize(second, 0x90);
        text.extend(fill(EXTRACTION_ROW_SECOND));
        let second_site = second + EXTRACTION_ROW_SECOND_AT;
        text[second_site + EXTRACTION_ROW_SECOND_LEN] = 0x57;
        let skip = second_site + 0x0e;
        text.resize(skip + 7, 0x90);
        text[skip..skip + 7].copy_from_slice(&[0xC7, 0x45, 0xFC, 0xFF, 0xFF, 0xFF, 0xFF]);
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);

        let row = extraction_row(&img).unwrap();
        assert_eq!(
            row,
            ExtractionRow {
                site: 0x40_1010 + EXTRACTION_ROW_FIRST_AT,
                cont: 0x40_1010 + EXTRACTION_ROW_FIRST_AT + EXTRACTION_ROW_FIRST_LEN,
                zero: 0x40_1000 + zero,
                second: 0x40_1000 + second_site,
                second_cont: 0x40_1000 + second_site + EXTRACTION_ROW_SECOND_LEN,
                skip: 0x40_1000 + skip,
            }
        );
        assert_eq!(
            &fill(EXTRACTION_ROW_FIRST)[EXTRACTION_ROW_FIRST_AT..EXTRACTION_ROW_FIRST_AT + EXTRACTION_ROW_FIRST_LEN],
            &[0x83, 0x78, 0x28, 0x00, 0x74, 0x62]
        );
        assert_eq!(
            &fill(EXTRACTION_ROW_SECOND)[EXTRACTION_ROW_SECOND_AT..EXTRACTION_ROW_SECOND_AT + EXTRACTION_ROW_SECOND_LEN],
            &[0x8B, 0x48, 0x28, 0x6A, 0xFF]
        );

        text[zero] = 0x90;
        let img = crate::crash_fixes::tests::image(&text, 0x40_1000, &[], 0x60_0000);
        assert!(extraction_row(&img).unwrap_err().contains("zero branch"));
    }
}
