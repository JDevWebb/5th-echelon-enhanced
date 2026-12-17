//! Known cheats' changes to the game's code (0.5.8): where public cheat tables and trainers
//! patch it, what each change does, and who's known to use it, so the code check
//! (`code_check`) can say "no recoil (FLiNG)" in place of an offset.
//!
//! Read from the tools themselves (1 Dec 2026, from copies the admins downloaded; none of them
//! in this repository):
//!
//! * Cheat Engine tables: STN's (fearlessrevolution, 2016/2019), Paul44's v2.2 (2022-2024) and
//!   killerkrok555's gadgets table (30 Oct 2026): their `aobscan` patterns, verbatim;
//! * FLiNG's +10 trainer (2013, rebuilt 2021): the patterns it carries as text;
//! * LinGon's +11 (VB6, VCrypt-packed): its code caves, read after emulating its unpacker;
//! * MrAntiFun's +7 and Abolfazl.k's trainers (Cheat Engine standalone trainers): their tables,
//!   unscrambled (`.CETRAINER`: the xor steps, then zlib);
//! * SCB Unlocker v1.3 (an installer for `Blacklist_unlock.dll`, which unlocks maps, weapons and
//!   DLC): two of its sites, seen in players' reports, marked harmless: content unlockers have
//!   nothing to do with online play, so their changes are excused like a mod's;
//! * one site no table or trainer we have explains, seen in players' code-check reports in
//!   November 2026 alongside a `Trainer.dll` injected into the running game, as its own bytes.
//!
//! Each pattern is unique in both executables' `.text` (DX9 and DX11 as shipped), and is matched
//! in the file on disk as the game starts, so it holds wherever a build puts it. A change found
//! within [`NEAR`] bytes of one is put down to it. A few exist in DX11's code only (the tables
//! that patch them are DX11-only). WeMod has no trainer for this game; Cheat Happens' and
//! XMODhub's weren't to hand.

use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;

/// How much of the executable's `.text` the file scan reads at once, besides the widest pattern.
const SCAN_PIECE: usize = 1 << 20;

/// A known cheat's patch site.
pub struct Known {
    /// What it does, in the admins' words.
    pub what: &'static str,
    /// Who's known to patch it.
    pub tools: &'static str,
    /// Its bytes, `??` for any.
    pub pattern: &'static str,
    /// Not a cheat for online play (a content unlocker): its changes are excused like a mod's,
    /// not reported (the user, 1 Dec 2026).
    pub harmless: bool,
}

/// How far from a known site a change still counts as its (a hook's jump just before it, a
/// write just after).
pub const NEAR: usize = 16;

pub const KNOWN: &[Known] = &[
    Known {
        what: "infinite health or one-hit kills",
        tools: "STN table",
        pattern: "D9 41 6C C3 CC CC CC CC CC CC CC CC CC CC CC CC D9 E8",
        harmless: false,
    },
    Known {
        what: "infinite health or two-hit kills",
        tools: "FLiNG",
        pattern: "0F 57 C0 0F 2F 41 6C 72 06 B8 01 00 00 00 C3",
        harmless: false,
    },
    Known {
        what: "god mode",
        tools: "Paul44 table; FLiNG",
        pattern: "8B BE DC 04 00 00 85 FF 74",
        harmless: false,
    },
    Known {
        what: "unlimited ammo or no reload",
        tools: "STN table",
        pattern: "8B 70 08 03 70 04",
        harmless: false,
    },
    Known {
        what: "unlimited ammo or no reload",
        tools: "FLiNG; Paul44 table; LinGon; Abolfazl.k",
        pattern: "3B CA 7C F0 33 C0 5E C3 8B 40 08 5E C3",
        harmless: false,
    },
    Known {
        what: "unlimited ammo or no reload",
        tools: "MrAntiFun +7; Abolfazl.k",
        pattern: "FF FF 8B 55 08 89 57 04 5F 85",
        harmless: false,
    },
    Known {
        what: "execute always ready",
        tools: "STN table; FLiNG; LinGon",
        pattern: "F3 0F 10 4E 2C 0F 5A C9 F2 0F 58 C1 0F",
        harmless: false,
    },
    Known {
        what: "execute always ready",
        tools: "Paul44 table",
        pattern: "09 86 FF F3 0F 10 46 2C",
        harmless: false,
    },
    Known {
        what: "money",
        tools: "STN table; Paul44 table; FLiNG; LinGon",
        pattern: "3B C7 74 0B 8B 40 28 50 8B CE E8",
        harmless: false,
    },
    Known {
        what: "no recoil",
        tools: "FLiNG; LinGon",
        pattern: "F3 0F 11 86 6C 15 00 00 5E 8B E5 5D C2",
        harmless: false,
    },
    Known {
        what: "max accuracy",
        tools: "FLiNG; LinGon",
        pattern: "F3 0F 10 8E C0 01 00 00 0F 5A DA F3 0F 5A C0 F2",
        harmless: false,
    },
    Known {
        what: "frozen enemies",
        tools: "FLiNG",
        pattern: "F3 0F 11 80 9C 01 00 00 F3 0F 11 88 A0 01 00 00",
        harmless: false,
    },
    Known {
        what: "teleport",
        tools: "FLiNG; Paul44 table",
        pattern: "F3 0F 10 86 9C 00 00 00 F3 0F 10 8E 50 02 00 00",
        harmless: false,
    },
    Known {
        what: "free roam (flying)",
        tools: "Paul44 table",
        pattern: "66 0F D6 83 9C 00 00 00 8B 46",
        harmless: false,
    },
    Known {
        what: "invisibility",
        tools: "Paul44 table",
        pattern: "00 8B 82 74 03 00 00 C1",
        harmless: false,
    },
    Known {
        what: "one-hit kills",
        tools: "Paul44 table",
        pattern: "D9 46 6C DD 5D F0",
        harmless: false,
    },
    Known {
        what: "field of view",
        tools: "Paul44 table",
        pattern: "F3 0F 11 6E 34 F3 0F 11",
        harmless: false,
    },
    Known {
        what: "infinite gadgets",
        tools: "killerkrok555 table",
        pattern: "55 8B EC 83 EC 0C 53 8B 5D 0C 56 8B 75 08 8B 86 B0 00 00 00",
        harmless: false,
    },
    Known {
        what: "infinite drone",
        tools: "killerkrok555 table",
        pattern: "81 8E C4 07 00 00 00 00 08 00 56 51 E8 ?? ?? ?? ?? 83 C4 08 5E 8B E5 5D C2 04 00",
        harmless: false,
    },
    Known {
        what: "infinite drone",
        tools: "killerkrok555 table",
        pattern: "55 8B EC 80 7D 08 00 57 8B F9 8B 07 0F 84 DD 00 00 00",
        harmless: false,
    },
    Known {
        what: "infinite sticky cameras",
        tools: "killerkrok555 table",
        pattern: "8B 8E D4 08 00 00 85 C9 74 06 56 E8 ?? ?? ?? ?? 5E C3",
        harmless: false,
    },
    Known {
        what: "infinite drone range",
        tools: "killerkrok555 table",
        pattern: "66 0F 2F C1 0F 86 D8 00 00 00 84 C9 78 0E",
        harmless: false,
    },
    Known {
        what: "sonar boost",
        tools: "killerkrok555 table",
        pattern: "0F 5A C4 0F 5A D2 F2 0F 59 C2",
        harmless: false,
    },
    Known {
        what: "sonar boost",
        tools: "killerkrok555 table",
        pattern: "F3 0F 11 46 04 EB 04 84 C9 74 12",
        harmless: false,
    },
    Known {
        what: "sonar boost",
        tools: "killerkrok555 table",
        pattern: "55 8B EC 83 EC 08 56 8B F1 8B 8E 94 00 00 00 B0 01",
        harmless: false,
    },
    Known {
        what: "sonar boost",
        tools: "killerkrok555 table",
        pattern: "F3 0F 11 4F 38 C6 47 34 00 0F 2F 4E 04",
        harmless: false,
    },
    Known {
        what: "sonar boost",
        tools: "killerkrok555 table",
        pattern: "66 0F 5A C8 84 DB 75 14",
        harmless: false,
    },
    Known {
        what: "sonar boost",
        tools: "killerkrok555 table",
        pattern: "55 8B EC 51 8B 45 08 85 C0 75 06 D9 EE 8B E5 5D C3 8B 80 38 05 00 00",
        harmless: false,
    },
    Known {
        what: "sonar without static",
        tools: "killerkrok555 table",
        pattern: "8B 9D 50 FD FF FF 83 C4 0C 8B 85 6C FD FF FF",
        harmless: false,
    },
    Known {
        what: "goggles that can't be jammed",
        tools: "killerkrok555 table",
        pattern: "8A 5D 08 88 55 FF 75 0D 84 DB",
        harmless: false,
    },
    Known {
        what: "unknown (a list's flag test)",
        tools: "an injected Trainer.dll; not yet identified",
        pattern: "8C 00 00 00 01 0F 84 E5 00 00",
        harmless: false,
    },
    Known {
        what: "ghost mode (not detected)",
        tools: "MrAntiFun +7; Abolfazl.k",
        pattern: "74 07 8B 11 8B 42 74 FF D0 85",
        harmless: false,
    },
    Known {
        what: "execute always ready",
        tools: "MrAntiFun +7",
        pattern: "75 ?? 56 8B B1 70 01 00 00",
        harmless: false,
    },
    Known {
        what: "infinite health or more damage to enemies",
        tools: "MrAntiFun +7; Abolfazl.k",
        pattern: "F2 0F 5C C1 66 0F 5A C0 F3 0F 11 46 6C 0F 57 C0 0F 2F 46 6C",
        harmless: false,
    },
    Known {
        what: "money",
        tools: "MrAntiFun +7",
        pattern: "2B C7 EB 02 33 C0 6A 00 50 B9",
        harmless: false,
    },
    Known {
        what: "content unlock (maps, weapons, DLC)",
        tools: "SCB Unlocker (Blacklist_unlock.dll)",
        pattern: "EC 83 EC 28 8B 45 0C F3",
        harmless: true,
    },
    Known {
        what: "content unlock (maps, weapons, DLC)",
        tools: "SCB Unlocker (Blacklist_unlock.dll)",
        pattern: "C8 F2 0F 2C C1 3D 00 80 FF FF 7D 07",
        harmless: true,
    },
];

/// A known site found in the game's code: its offset in `.text`, its length, and what it is.
#[derive(Clone, Copy)]
pub struct Site {
    pub at: usize,
    pub len: usize,
    pub known: &'static Known,
}

fn parse(pattern: &str) -> Vec<Option<u8>> {
    pattern.split_whitespace().map(|b| u8::from_str_radix(b, 16).ok()).collect()
}

/// Every known site in `text` (the executable's `.text`, from the file).
pub fn sites(text: &[u8]) -> Vec<Site> {
    let mut out = Vec::new();
    for known in KNOWN {
        let pat = parse(known.pattern);
        let Some(Some(first)) = pat.first().copied() else { continue };
        if pat.len() > text.len() {
            continue;
        }
        for at in 0..=text.len() - pat.len() {
            if text[at] == first && pat.iter().zip(&text[at..]).all(|(p, b)| p.is_none_or(|p| p == *b)) {
                out.push(Site { at, len: pat.len(), known });
            }
        }
    }
    out
}

/// Every known site in the file's `.text` at `raw_at`, `len` bytes long, read in 1 MiB pieces:
/// the caller needn't hold the executable (or its 39 MB `.text`) in a buffer of its own.
pub fn sites_in_file(path: &Path, raw_at: usize, len: usize) -> std::io::Result<Vec<Site>> {
    let mut file = std::fs::File::open(path)?;
    let widest = KNOWN.iter().map(|k| k.pattern.split_whitespace().count()).max().unwrap_or(0);
    if widest == 0 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0u8; SCAN_PIECE + widest - 1];
    let mut out = Vec::new();
    let mut at = 0;
    while at < len {
        let take = (len - at).min(SCAN_PIECE);
        let read = (len - at).min(SCAN_PIECE + widest - 1);
        file.seek(SeekFrom::Start((raw_at + at) as u64))?;
        file.read_exact(&mut buf[..read])?;
        // A match beginning within `take` belongs here; one beginning in the lookahead is found
        // by the next piece, whose own start it is.
        for mut site in sites(&buf[..read]) {
            if site.at < take {
                site.at += at;
                out.push(site);
            }
        }
        at += take;
    }
    Ok(out)
}

/// `found` (changes: offset, whose) without those at harmless sites (content unlockers).
pub fn without_harmless(found: Vec<(usize, String)>, sites: &[Site]) -> Vec<(usize, String)> {
    found.into_iter().filter(|(off, _)| !site_of(sites, *off).is_some_and(|s| s.known.harmless)).collect()
}

/// The known site a change at `off` (from `.text`'s start) is put down to, if any.
pub fn site_of(sites: &[Site], off: usize) -> Option<&Site> {
    sites.iter().find(|s| off + NEAR >= s.at && off < s.at + s.len + NEAR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_are_well_formed() {
        for k in KNOWN {
            let p = parse(k.pattern);
            assert!(p.len() >= 6, "{}: too short to be unique", k.what);
            assert!(p.first().is_some_and(Option::is_some), "{}: starts with a wildcard", k.what);
            assert_eq!(k.pattern.split_whitespace().count(), p.len());
            assert!(
                k.pattern.split_whitespace().all(|b| b == "??" || (b.len() == 2 && u8::from_str_radix(b, 16).is_ok())),
                "{}",
                k.what
            );
        }
    }

    #[test]
    fn a_site_is_found_and_changes_near_it_are_its() {
        // FLiNG's recoil site, as it is at DX11 .text+0x94cbd5, in made-up code around it.
        let mut text = vec![0xccu8; 0x400];
        let recoil = [0xF3, 0x0F, 0x11, 0x86, 0x6C, 0x15, 0x00, 0x00, 0x5E, 0x8B, 0xE5, 0x5D, 0xC2];
        text[0x200..0x200 + recoil.len()].copy_from_slice(&recoil);
        let found = sites(&text);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].at, found[0].known.what), (0x200, "no recoil"));
        assert!(site_of(&found, 0x200).is_some() && site_of(&found, 0x1f5).is_some());
        assert!(site_of(&found, 0x100).is_none() && site_of(&found, 0x200 + 13 + NEAR).is_none());
        // Wildcards match anything.
        let sticky = "8B 8E D4 08 00 00 85 C9 74 06 56 E8 ?? ?? ?? ?? 5E C3";
        let mut t2 = vec![0u8; 64];
        let bytes: Vec<u8> = sticky.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap_or(0x42)).collect();
        t2[8..8 + bytes.len()].copy_from_slice(&bytes);
        assert!(sites(&t2).iter().any(|s| s.known.what == "infinite sticky cameras"));
    }

    #[test]
    fn content_unlockers_are_excused() {
        let unlock = [0xEC, 0x83, 0xEC, 0x28, 0x8B, 0x45, 0x0C, 0xF3];
        let mut text = vec![0xccu8; 0x100];
        text[0x40..0x48].copy_from_slice(&unlock);
        let found = sites(&text);
        assert!(found.iter().all(|s| s.known.harmless));
        let changes = vec![(0x40, String::from("bytes changed")), (0xa0, String::from("bytes changed"))];
        assert_eq!(without_harmless(changes, &found), [(0xa0, String::from("bytes changed"))]);
    }

    #[test]
    fn a_site_spanning_two_file_pieces_is_found_once() {
        let recoil = [0xF3, 0x0F, 0x11, 0x86, 0x6C, 0x15, 0x00, 0x00, 0x5E, 0x8B, 0xE5, 0x5D, 0xC2];
        let at = SCAN_PIECE - 5;
        let mut text = vec![0xccu8; SCAN_PIECE + 0x100];
        text[at..at + recoil.len()].copy_from_slice(&recoil);
        let prefix = vec![0xaa; 37];
        let path = std::env::temp_dir().join(format!("fes-cheat-catalogue-{}.bin", std::process::id()));
        let mut file = prefix.clone();
        file.extend_from_slice(&text);
        std::fs::write(&path, &file).unwrap();
        let found = sites_in_file(&path, prefix.len(), text.len()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].at, found[0].known.what), (at, "no recoil"));
    }
}
