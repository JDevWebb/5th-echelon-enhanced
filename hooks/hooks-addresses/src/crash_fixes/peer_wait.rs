//! The game's wait for every peer (the hooks' `peer_wait` has the story): a loop at co-op
//! checkpoints and Spies vs Mercs round starts that sleeps 9 ms at a time, up to 60 s, without
//! reading its window's messages, so Windows marks the game as not responding.

use super::parse;
use super::Image;

/// DX11 fn `0x88d6d0`, DX9 `0xb28220`: `mov [ebp-0xf],0` / `mov [ebp-0xd],1` / `mov edi,edi` /
/// `push 9` / **`call [Sleep]`** (the operand is the import's address).
const WAIT: &str = "C6 45 F1 00 C6 45 F3 01 8B FF 6A 09 FF 15 ?? ?? ?? ??";
/// The `call`'s operand, in the signature.
const OPERAND_AT: usize = 14;

/// Where the `call [Sleep]` operand is, and the import address it holds. The import must lie in
/// the image's own data (not a pointer into code).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
    pub operand: usize,
    pub sleep_import: usize,
}

pub fn locate(img: &Image) -> Result<Wait, String> {
    let at = img.find(&parse(WAIT)).map_err(|n| format!("the peer wait's sleep matched {n} times"))?;
    let operand = at + OPERAND_AT;
    let sleep_import = img.u32(operand).ok_or("the peer wait's call operand")?;
    if !img.image.contains(&sleep_import) || img.text_range().contains(&sleep_import) {
        return Err(format!("the peer wait's Sleep import {sleep_import:#010x} isn't in the image's data"));
    }
    Ok(Wait { operand, sleep_import })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_sleep_call_and_its_import() {
        let mut text = vec![0xCC; 0x10];
        let mut sig: Vec<u8> = parse(WAIT).into_iter().map(|b| b.unwrap_or(0)).collect();
        sig[OPERAND_AT..OPERAND_AT + 4].copy_from_slice(&0x0297_3248u32.to_le_bytes());
        text.extend(sig);
        let mut img = crate::crash_fixes::tests::image(&text, 0x88_0000, &[], 0x60_0000);
        img.image = 0x40_0000..0x300_0000;
        let w = locate(&img).unwrap();
        assert_eq!((w.operand, w.sleep_import), (0x88_0000 + 0x10 + OPERAND_AT, 0x0297_3248));
        // An import inside the code isn't one.
        let mut bad = text.clone();
        bad[0x10 + OPERAND_AT..0x10 + OPERAND_AT + 4].copy_from_slice(&0x0088_0010u32.to_le_bytes());
        let mut img = crate::crash_fixes::tests::image(&bad, 0x88_0000, &[], 0x60_0000);
        img.image = 0x40_0000..0x300_0000;
        assert!(locate(&img).unwrap_err().contains("isn't in the image's data"));
    }
}
