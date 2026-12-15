//! Game options that change the game's own config text: same-length edits of an `.ini` that
//! `Blacklist.umd` packs, made to the bytes as the game reads them (the hooks' `game_data`), so
//! no game file is changed and turning an option off puts the game back as it was.
//!
//! Each option is one edit of one file, worked out from community mods that edit an unpacked
//! `Blacklist.umd` in place (same length, so the UMD's offsets still hold). Only the edit is
//! taken from them, and it is checked before it's made: the lines it moves or replaces must be
//! where the game's own text has them, each once. A copy already edited that way (such a mod
//! installed) is left as it is ([`Outcome::AlreadyApplied`]); text that isn't what the edit
//! expects (another build, another mod) is left as it is too ([`Outcome::NotFound`]).
//!
//! The text is CRLF lines in `[Section]`s; a section runs from its header line to the next line
//! that starts with `[`. Lines are matched whole.

use std::ops::Range;

/// One option's edit, of one file in the UMD.
pub struct DataMod {
    /// For the log and the option's key.
    pub name: &'static str,
    /// The file the edit is for, as the UMD's header names it (compared without case).
    pub file: &'static str,
    pub edit: Edit,
}

/// Lines in a section, matched whole.
pub struct Part {
    /// The section's header line, brackets and all.
    pub section: &'static str,
    /// One or more whole lines (CRLF between them, none at the end).
    pub lines: &'static str,
}

pub enum Edit {
    /// `a`'s lines go where `b`'s were and `b`'s where `a`'s were. The two may differ in length:
    /// the text between them moves, and the whole stays the same length.
    Swap { a: Part, b: Part },
    /// In `section`, the line `old` becomes `new` (the same length), when `anchor` is in the
    /// section too (the line `new` goes with).
    Replace {
        section: &'static str,
        anchor: &'static str,
        old: &'static str,
        new: &'static str,
    },
}

/// What an edit found.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Made.
    Applied,
    /// The text already reads as the edit would make it: left alone.
    AlreadyApplied,
    /// The text isn't what the edit expects (why): left alone.
    NotFound(String),
}

/// Holographic sight fix (Spies vs Mercs mercs): the mercs' holographic sight
/// (`ADV_FP_Assault_Sight_Holo`, offered on their assault rifles, LMGs and shotguns) draws the
/// EOTech model, blurry and close to the face; the red dot (`ADV_FP_Assault_Sight_RedDot`) draws
/// the reflex sight. The two swap models (third and first person). Only the models change; each
/// sight keeps its own name and numbers.
pub static HOLO_SIGHT: DataMod = DataMod {
    name: "holo-sight-fix",
    file: "config\\weaponconfiguration.ini",
    edit: Edit::Swap {
        a: Part {
            section: "[Echelon.EWeaponAttachmentArchetype.ADV_FP_Assault_Sight_Holo]",
            lines: "m_StaticMesh=StaticMesh'LIBM-Weapon-ADV_Attachment.Assault_ScopeMount_EOTech_ADV';\r\n\
                    m_FirstPersonStaticMesh=StaticMesh'LIBM-Weapon-ADV_Attachment.Assault_ScopeMount_EOTech_ADVFP';",
        },
        b: Part {
            section: "[Echelon.EWeaponAttachmentArchetype.ADV_FP_Assault_Sight_RedDot]",
            lines: "m_StaticMesh=StaticMesh'LIBM-Weapon-ADV_Attachment.Assault_ScopeMount_ReflexSight_ADV';\r\n\
                    m_FirstPersonStaticMesh=StaticMesh'LIBM-Weapon-ADV_Attachment.Assault_ScopeMount_ReflexSight_ADVFP';",
        },
    },
};

/// Quick-drop EMP on the whistle key (Spies vs Mercs Classic spies): the spy's escape bomb's other drop
/// action (`DropEscBombAlternate`, a double tap of the right shoulder button on a pad) also on
/// the whistle input, so a keyboard drops it with one press of the whistle key. The line goes in
/// place of a commented-out one of the same length a few lines below (`ExitCover`, not a mapping
/// the game reads), so nothing else in the file moves.
pub static QUICK_DROP_EMP: DataMod = DataMod {
    name: "quick-drop-emp",
    file: "config\\actionmapping.ini",
    edit: Edit::Replace {
        section: "[Echelon.ActionMapping]",
        anchor: "m_RemapFromTo=(From=eActionType_DropEscBombAlternate,\t\tTo=eInputType_DoubleTapRightShoulder)",
        old: "//m_RemapFromTo=(From=eActionType_ExitCover,\t\t\t\t\tTo=eInputType_ReleaseLeftTrigger)",
        new: "m_RemapFromTo=(From=eActionType_DropEscBombAlternate,\t\tTo=eInputType_BeginWhistle)",
    },
};

/// The file `m` edits as `header` lists it: (id, size). The game's reader for it carries the id.
pub fn file_in(header: &crate::umd::Header, m: &DataMod) -> Option<(u32, u32)> {
    let mut found = header.files.iter().filter(|f| f.name.eq_ignore_ascii_case(m.file));
    match (found.next(), found.next()) {
        (Some(f), None) => Some((f.id, f.size)),
        _ => None,
    }
}

/// Where `needle` starts in `hay`.
fn positions(hay: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return Vec::new();
    }
    let first = needle[0];
    (0..=hay.len() - needle.len()).filter(|&i| hay[i] == first && hay[i..].starts_with(needle)).collect()
}

/// Where `lines` stands as whole lines within `range` of `text`.
fn whole_lines(text: &[u8], range: &Range<usize>, lines: &[u8]) -> Vec<usize> {
    let within = &text[range.clone()];
    positions(within, lines)
        .into_iter()
        .map(|i| range.start + i)
        .filter(|&at| {
            let end = at + lines.len();
            (at == 0 || text[at - 1] == b'\n') && (end == text.len() || text[end..].starts_with(b"\r\n"))
        })
        .collect()
}

/// Section `header`'s lines (after its header line, up to the next section's), when the header
/// is in `text` once.
fn section(text: &[u8], header: &str) -> Result<Range<usize>, String> {
    let all = 0..text.len();
    let found = whole_lines(text, &all, header.as_bytes());
    let [at] = found[..] else {
        return Err(format!("{header} {} times, not once", found.len()));
    };
    let start = (at + header.len() + 2).min(text.len());
    let end = positions(&text[start..], b"\n[").first().map_or(text.len(), |i| start + i + 1);
    Ok(start..end)
}

/// The one place `lines` stands in `range`, or how many times it does.
fn once(text: &[u8], range: &Range<usize>, lines: &str) -> Result<usize, usize> {
    match whole_lines(text, range, lines.as_bytes())[..] {
        [at] => Ok(at),
        ref found => Err(found.len()),
    }
}

/// Makes `m`'s edit in `text` (the whole file), or says why not; `text` is changed only for
/// [`Outcome::Applied`], and keeps its length.
pub fn apply(m: &DataMod, text: &mut [u8]) -> Outcome {
    match &m.edit {
        Edit::Swap { a, b } => swap(text, a, b),
        Edit::Replace { section: s, anchor, old, new } => replace(text, s, anchor, old, new),
    }
}

fn swap(text: &mut [u8], a: &Part, b: &Part) -> Outcome {
    let (sa, sb) = match (section(text, a.section), section(text, b.section)) {
        (Ok(sa), Ok(sb)) => (sa, sb),
        (Err(e), _) | (_, Err(e)) => return Outcome::NotFound(e),
    };
    let found = (once(text, &sa, a.lines), once(text, &sb, b.lines), once(text, &sa, b.lines), once(text, &sb, a.lines));
    let (pa, pb) = match found {
        (Ok(pa), Ok(pb), Err(0), Err(0)) => (pa, pb),
        (Err(0), Err(0), Ok(_), Ok(_)) => return Outcome::AlreadyApplied,
        (fa, fb, _, _) => {
            let count = |r: Result<usize, usize>| r.map_or_else(|n| n, |_| 1);
            return Outcome::NotFound(format!(
                "{}: its lines {} times, {}: its lines {} times (not once each)",
                a.section,
                count(fa),
                b.section,
                count(fb)
            ));
        }
    };
    // The first and the second in the text, each with its lines.
    let ((p1, l1), (p2, l2)) = if pa < pb { ((pa, a.lines), (pb, b.lines)) } else { ((pb, b.lines), (pa, a.lines)) };
    let middle = text[p1 + l1.len()..p2].to_vec();
    let mut swapped = Vec::with_capacity(p2 + l2.len() - p1);
    swapped.extend_from_slice(l2.as_bytes());
    swapped.extend_from_slice(&middle);
    swapped.extend_from_slice(l1.as_bytes());
    text[p1..p2 + l2.len()].copy_from_slice(&swapped);
    Outcome::Applied
}

fn replace(text: &mut [u8], header: &str, anchor: &str, old: &str, new: &str) -> Outcome {
    if old.len() != new.len() {
        return Outcome::NotFound(String::from("the lines differ in length"));
    }
    let s = match section(text, header) {
        Ok(s) => s,
        Err(e) => return Outcome::NotFound(e),
    };
    if !whole_lines(text, &s, new.as_bytes()).is_empty() {
        return Outcome::AlreadyApplied;
    }
    if let Err(n) = once(text, &s, anchor) {
        return Outcome::NotFound(format!("{header}: the line it goes with {n} times, not once"));
    }
    match once(text, &s, old) {
        Ok(at) => {
            text[at..at + new.len()].copy_from_slice(new.as_bytes());
            Outcome::Applied
        }
        Err(n) => Outcome::NotFound(format!("{header}: the line it replaces {n} times, not once")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic text in the shape of the game's (CRLF, sections, `key=value;` lines); none of it
    // is the game's own but the lines the edits name.

    const HOLO: &str = "[Echelon.EWeaponAttachmentArchetype.ADV_FP_Assault_Sight_Holo]";
    const RED: &str = "[Echelon.EWeaponAttachmentArchetype.ADV_FP_Assault_Sight_RedDot]";
    fn parts() -> (&'static Part, &'static Part) {
        let Edit::Swap { a, b } = &HOLO_SIGHT.edit else { unreachable!() };
        (a, b)
    }

    fn section_text(header: &str, lines: &str) -> String {
        format!("{header}\r\nm_Name=\"x\";\r\nm_Flag=True;\r\n{lines}\r\nm_Bone=\"y\";\r\n\r\n")
    }

    fn weapons(first: (&str, &str), second: (&str, &str)) -> Vec<u8> {
        let mut t = String::from("; made up\r\n[Echelon.Something]\r\nm_A=1;\r\n\r\n");
        t += &section_text(first.0, first.1);
        t += &section_text("[Echelon.EWeaponAttachmentArchetype.Other]", "m_StaticMesh=StaticMesh'Pkg.Other';");
        t += &section_text(second.0, second.1);
        t += "[Echelon.Last]\r\nm_B=2;";
        t.into_bytes()
    }

    #[test]
    fn the_holo_and_red_dot_swap_models() {
        let (h, r) = (parts().0.lines, parts().1.lines);
        let stock = weapons((HOLO, h), (RED, r));
        let mut text = stock.clone();
        assert_eq!(apply(&HOLO_SIGHT, &mut text), Outcome::Applied);
        assert_eq!(text.len(), stock.len());
        assert_eq!(text, weapons((HOLO, r), (RED, h)));
        // Done twice: the text reads as the edit makes it, and is left alone.
        let done = text.clone();
        assert_eq!(apply(&HOLO_SIGHT, &mut text), Outcome::AlreadyApplied);
        assert_eq!(text, done);
    }

    #[test]
    fn the_swap_works_with_the_sections_either_way_round() {
        let (h, r) = (parts().0.lines, parts().1.lines);
        let mut text = weapons((RED, r), (HOLO, h));
        assert_eq!(apply(&HOLO_SIGHT, &mut text), Outcome::Applied);
        assert_eq!(text, weapons((RED, h), (HOLO, r)));
    }

    #[test]
    fn a_copy_a_mod_already_swapped_is_left_alone() {
        let (h, r) = (parts().0.lines, parts().1.lines);
        let modded = weapons((HOLO, r), (RED, h));
        let mut text = modded.clone();
        assert_eq!(apply(&HOLO_SIGHT, &mut text), Outcome::AlreadyApplied);
        assert_eq!(text, modded);
    }

    #[test]
    fn unknown_text_is_left_alone() {
        let (h, r) = (parts().0.lines, parts().1.lines);
        let cases = [
            // Another model on the holo sight (another build or mod).
            weapons((HOLO, "m_StaticMesh=StaticMesh'Pkg.Else';"), (RED, r)),
            // A section missing, or twice.
            weapons((HOLO, h), ("[Echelon.Else]", r)),
            weapons((HOLO, h), (HOLO, r)),
            // Both sections with the same lines.
            weapons((HOLO, h), (RED, h)),
            // The lines outside their section.
            weapons(("[Echelon.Else]", h), (RED, r)),
            b"nothing like it".to_vec(),
            Vec::new(),
        ];
        for case in cases {
            let mut text = case.clone();
            assert!(matches!(apply(&HOLO_SIGHT, &mut text), Outcome::NotFound(_)), "{}", String::from_utf8_lossy(&case));
            assert_eq!(text, case);
        }
    }

    #[test]
    fn lines_match_whole() {
        let (h, r) = (parts().0.lines, parts().1.lines);
        // The holo's lines with more after the first: not the line the edit names.
        let longer = h.replacen("';\r\n", "'; // x\r\n", 1);
        let mut text = weapons((HOLO, &longer), (RED, r));
        let before = text.clone();
        assert!(matches!(apply(&HOLO_SIGHT, &mut text), Outcome::NotFound(_)));
        assert_eq!(text, before);
    }

    fn lines() -> (&'static str, &'static str, &'static str, &'static str) {
        let Edit::Replace { section, anchor, old, new } = &QUICK_DROP_EMP.edit else {
            unreachable!()
        };
        (*section, *anchor, *old, *new)
    }

    fn mapping(rows: &[&str]) -> Vec<u8> {
        let mut t = String::from("// A comment that mentions [Brackets] mid-line.\r\n\r\n");
        t += lines().0;
        t += "\r\n";
        for l in rows {
            t += l;
            t += "\r\n";
        }
        t += "\r\n[Echelon.NextSection]\r\nm_C=3;\r\n";
        t.into_bytes()
    }

    const MAP_X: &str = "m_RemapFromTo=(From=eActionType_X,\t\tTo=eInputType_Y)";

    #[test]
    fn the_quick_drop_line_takes_the_unused_ones_place() {
        let (_, anchor, old, new) = lines();
        assert_eq!(old.len(), new.len(), "same length, nothing else moves");
        let stock = mapping(&[MAP_X, anchor, MAP_X, old, MAP_X]);
        let mut text = stock.clone();
        assert_eq!(apply(&QUICK_DROP_EMP, &mut text), Outcome::Applied);
        assert_eq!(text, mapping(&[MAP_X, anchor, MAP_X, new, MAP_X]));
        let done = text.clone();
        assert_eq!(apply(&QUICK_DROP_EMP, &mut text), Outcome::AlreadyApplied);
        assert_eq!(text, done);
    }

    #[test]
    fn a_mapping_a_mod_already_added_is_left_alone() {
        let (_, anchor, old, new) = lines();
        // The mod's way: the line added after the anchor, the unused line kept.
        let modded = mapping(&[anchor, new, MAP_X, old]);
        let mut text = modded.clone();
        assert_eq!(apply(&QUICK_DROP_EMP, &mut text), Outcome::AlreadyApplied);
        assert_eq!(text, modded);
    }

    #[test]
    fn a_mapping_text_not_as_expected_is_left_alone() {
        let (_, anchor, old, _) = lines();
        let commented_anchor = format!("//{anchor}");
        let cases = [
            mapping(&[anchor, MAP_X]),                       // no unused line to take
            mapping(&[MAP_X, old]),                          // no anchor
            mapping(&[&commented_anchor, old]),              // the anchor commented out
            mapping(&[anchor, old, old]),                    // the unused line twice
            mapping(&[anchor, anchor, old]),                 // the anchor twice
            b"[Echelon.NextSection]\r\nm_C=3;\r\n".to_vec(), // no section
        ];
        for case in cases {
            let mut text = case.clone();
            assert!(matches!(apply(&QUICK_DROP_EMP, &mut text), Outcome::NotFound(_)), "{}", String::from_utf8_lossy(&case));
            assert_eq!(text, case);
        }
        // Lines of the section only: the unused line in the next one doesn't count.
        let mut t = String::from_utf8(mapping(&[anchor])).unwrap();
        t += old;
        t += "\r\n";
        let case = t.into_bytes();
        let mut text = case.clone();
        assert!(matches!(apply(&QUICK_DROP_EMP, &mut text), Outcome::NotFound(_)));
        assert_eq!(text, case);
    }

    /// Against a real game's `Blacklist.umd` (never in the repo): `FE_GAME_UMD=<path> cargo test
    /// -p hooks-addresses game_data -- --ignored`. Each edit applies to the stock text, once.
    #[test]
    #[ignore = "needs the game's Blacklist.umd (FE_GAME_UMD)"]
    fn edits_the_game_s_own_text() {
        let path = std::env::var("FE_GAME_UMD").expect("FE_GAME_UMD");
        let mut umd = crate::umd::UmdFile::open(std::path::Path::new(&path)).unwrap();
        let header = umd.header().unwrap();
        let blocks = header.blocks_by_file();
        for m in [&HOLO_SIGHT, &QUICK_DROP_EMP] {
            let (id, size) = file_in(&header, m).expect(m.file);
            let mut text = vec![0u8; size as usize];
            for b in &blocks[&id] {
                let at = b.file as usize;
                umd.read_at(header.data_start + u64::from(b.umd), &mut text[at..at + b.len as usize]).unwrap();
            }
            let stock = text.clone();
            assert_eq!(apply(m, &mut text), Outcome::Applied, "{}", m.name);
            assert_eq!(text.len(), stock.len());
            let changed = stock.iter().zip(&text).filter(|(a, b)| a != b).count();
            println!("{}: {} ({id:#010x}, {size} bytes), {changed} bytes changed", m.name, m.file);
            assert_eq!(apply(m, &mut text), Outcome::AlreadyApplied, "{}", m.name);
            if let Ok(modded) = std::env::var(format!("FE_MODDED_{}", m.name.replace('-', "_").to_uppercase())) {
                // An unpacked copy a community mod edited the same way: left alone.
                let raw = std::fs::read(modded).unwrap();
                let mut theirs = vec![0u8; size as usize];
                for b in &blocks[&id] {
                    let (at, from) = (b.file as usize, (header.data_start + u64::from(b.umd)) as usize);
                    theirs[at..at + b.len as usize].copy_from_slice(&raw[from..from + b.len as usize]);
                }
                let before = theirs.clone();
                assert_eq!(apply(m, &mut theirs), Outcome::AlreadyApplied, "{} on the mod's copy", m.name);
                assert_eq!(theirs, before);
            }
        }
    }

    #[test]
    fn a_section_ends_at_the_next_header() {
        let text = b"[A]\r\nx=1;\r\n[B]\r\ny=2;".to_vec();
        let a = section(&text, "[A]").unwrap();
        assert_eq!(&text[a], b"x=1;\r\n");
        let b = section(&text, "[B]").unwrap();
        assert_eq!(&text[b], b"y=2;");
        assert!(section(&text, "[C]").is_err());
        // A header must be its whole line.
        assert!(section(b"x[A]\r\n", "[A]").is_err());
    }
}
