//! The game's XML loading, where the item catalogue (`config\PurchaseConfig.xml`, in
//! `dynamicwin.umd`) becomes text the parser reads (the hooks' `lost_pistol` has the story).
//!
//! The XML parser's load (DX11 `FUN_005c7380`, DX9 `0x4c9840`) asks the stream for its size,
//! allocates the size and one more byte through the allocator the parser library uses (a pointer
//! in `.data`, called with the size, a tag `'XMLP'`, 5, its source file and line 0x5f; the free is
//! the next pointer), puts the text there (`[this+0x10]`, its length and the extra byte in
//! `[this+0x20]`), and then parses it: `thiscall parse(this)`, no arguments, a plain `ret` (DX11
//! `0x5b6b80`, DX9 `0x4c9710`).

use std::ops::Range;

use super::crash_fixes::parse;
use super::crash_fixes::Image;

/// The load's allocation, read and parse: `push 0x5f` / `push <source file>` / `push 5` / `push
/// 'XMLP'` / `push eax` / `call [<allocator>]` / `mov ecx,[esi]` / `mov [edi+0x10],eax` / `mov
/// byte [eax+ecx-1],'<'` / `mov edx,[esi]` / `mov eax,[edi+0x10]` / `push 1` / `dec edx` / `push
/// edx` / `push eax` / `push ebx` / `call <read>` / `add esp,0x24` / `test eax,eax` / `js` / `mov
/// ecx,edi` / `call <parse>`. The same in both executables (DX11 VA `0x5c73b3`, DX9 `0x4c9873`).
const SIGNATURE: &str = "6A 5F 68 ?? ?? ?? ?? 6A 05 68 58 4D 4C 50 50 FF 15 ?? ?? ?? ?? 8B 0E 89 47 10 C6 44 08 FF 3C \
                         8B 16 8B 47 10 6A 01 4A 52 50 53 E8 ?? ?? ?? ?? 83 C4 24 85 C0 78 ?? 8B CF E8 ?? ?? ?? ??";

/// Where the allocator's pointer is in the signature (`call [<allocator>]`'s operand).
const ALLOCATOR_AT: usize = 17;
/// Where the parse's call is in the signature.
const PARSE_CALL_AT: usize = 56;

/// The parse's start (both executables): `push ebp` / `mov ebp,esp` / `sub esp,0x10` / `push ebx`
/// / `push esi` / `mov esi,ecx` / `mov eax,[esi+0x10]` (the text).
const PARSE_PROLOGUE: &str = "55 8B EC 83 EC 10 53 56 8B F1 8B 46 10";

/// The parser's fields: the text, and its length with the extra byte.
pub const TEXT: usize = 0x10;
pub const TEXT_LEN: usize = 0x20;
/// The allocator's tag and arguments, as the load passes them.
pub const ALLOC_TAG: u32 = 0x504C_4D58;
pub const ALLOC_KIND: u32 = 5;
pub const ALLOC_LINE: u32 = 0x5f;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    /// `thiscall parse(parser) -> HRESULT`.
    pub parse: usize,
    /// The allocator's pointer: `cdecl alloc(size, tag, kind, file, line)`; the free's pointer
    /// (`cdecl free(block)`) is the next one.
    pub alloc_ptr: usize,
    pub free_ptr: usize,
    /// The source file name the load passes the allocator.
    pub source_file: usize,
}

pub fn locate(img: &Image) -> Result<Site, String> {
    let at = img.find(&parse(SIGNATURE)).map_err(|n| format!("the XML load matched {n} times"))?;
    let u32_at = |va: usize| img.bytes(va, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let call = at + PARSE_CALL_AT;
    let rel = u32_at(call + 1).ok_or("the XML load is past the code")? as u32 as i32;
    let parse_va = (call as i64 + 5 + i64::from(rel)) as usize;
    let prologue = super::crash_fixes::parse(PARSE_PROLOGUE);
    let found = img.bytes(parse_va, prologue.len()).ok_or("the XML parse is outside the code")?;
    if !prologue.iter().zip(found).all(|(want, got)| want.is_none_or(|w| w == *got)) {
        return Err(format!("the code at {parse_va:#010x} isn't the XML parse"));
    }
    let alloc_ptr = u32_at(at + ALLOCATOR_AT).ok_or("the XML load is past the code")?;
    if !img.image.contains(&alloc_ptr) || !img.image.contains(&(alloc_ptr + 4)) {
        return Err(format!("the XML allocator's pointer {alloc_ptr:#010x} is outside the game"));
    }
    let source_file = u32_at(at + 3).ok_or("the XML load is past the code")?;
    Ok(Site {
        parse: parse_va,
        alloc_ptr,
        free_ptr: alloc_ptr + 4,
        source_file,
    })
}

// The item catalogue's text: the 75-SP1's two entries from the demo catalogue into the release
// one (the hooks' `lost_pistol`). Pure, so the tests run anywhere.

/// The 75-SP1's entries and the entry each goes after.
const ENTRIES: [(&str, &str); 2] = [("Pistol_CZ75", "Pistol_USP45"), ("ADV_Spy_Pistol_CZ75", "ADV_Spy_Pistol_USP45")];
/// The demo's package for it, and the one it gets.
const DEMO_PACKAGE: &str = "DlcID=\"e75Sp1PistolSPMPSpies\"";
const PACKAGE: &str = "DlcID=\"eUSP45HandgunSPMPSpies\"";
/// The spy 75-SP1's menu bars (`Damage`, `Range`, `Accuracy`, `Handling`): the demo catalogue
/// gives it the campaign 75-SP1's (0.25, 0.3, 0.5, 0.5), below every other spy pistol, while its
/// weapon archetype (`ADV_Spy_Pistol_CZ75`'s `m_fDisplay…`) says these. The bars only; what the
/// weapon does comes from the archetype either way.
const SPY_BARS: (&str, [(&str, &str); 4]) = ("ADV_Spy_Pistol_CZ75", [("Damage", "0.4"), ("Range", "0.75"), ("Accuracy", "0.85"), ("Handling", "0.85")]);
/// The spy 75-SP1's rate of fire (seconds between shots). Of the game's 91 weapon archetypes
/// (`[Echelon.EWeaponArchetype.…]` in Blacklist.umd) it's the only one that sets none, so it
/// fired as fast as the clicks came: on the gamebox (1 Dec) 8 rounds from 10 clicks in half a
/// second where the F40 (0.1 s) fired 4. It gets the F40's and USP45's.
pub const SPY_RATE_OF_FIRE: f32 = 0.1;

/// A weapon archetype's fields from `m_nPrecisionRange` to `m_fRateOfFire` (the cheat tables'
/// offsets, from the archetype the game reads as it fires): 0x8C precision range, 0x90 shooting
/// range, 0x94 falloff range (integers), 0x98 falloff multiplier, 0x9C close-range distance,
/// 0xA0 close-range boost, 0xA4 rate of fire (floats).
pub const ARCHETYPE_RANGES_AT: usize = 0x8C;
pub const ARCHETYPE_RATE_OF_FIRE_AT: usize = 0xA4;

/// Whether the fields at [`ARCHETYPE_RANGES_AT`] read as a weapon archetype's: ranges in game
/// units, a falloff multiplier, a close range and its boost as every weapon in the game has them
/// (ranges 500 to 8000, multipliers 0.5 to 1, close ranges 100 to 500, boosts 2 to 5).
pub fn looks_like_archetype(precision: i32, shooting: i32, falloff: i32, multiplier: f32, close: f32, boost: f32) -> bool {
    let range = |r: i32| (100..=20_000).contains(&r);
    range(precision) && range(shooting) && range(falloff) && (0.05..=1.0).contains(&multiplier) && (50.0..=1000.0).contains(&close) && (1.0..=6.0).contains(&boost)
}

/// The rate of fire to put on an archetype whose `m_fRateOfFire` is `now`: only none at all (the
/// spy 75-SP1's), never a weapon's own, however fast.
pub fn rate_of_fire_for(now: f32) -> Option<f32> {
    (now == 0.0).then_some(SPY_RATE_OF_FIRE)
}

/// How far into a text the catalogue's root must start (its BOM and `<?xml ...?>` first).
pub const ROOT_WITHIN: usize = 256;

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

fn rfind(hay: &[u8], needle: &[u8], before: usize) -> Option<usize> {
    hay.get(..before)?.windows(needle.len()).rposition(|w| w == needle)
}

/// The `<Weapon ...>...</Weapon>` element whose start tag says `NetName="name"`: the first one.
pub fn weapon_element(xml: &[u8], name: &str) -> Option<Range<usize>> {
    let attribute = format!("NetName=\"{name}\"");
    let mut from = 0;
    while let Some(at) = find(xml, attribute.as_bytes(), from) {
        from = at + 1;
        let Some(start) = rfind(xml, b"<Weapon ", at) else { continue };
        // In the start tag itself: no tag closed between.
        if xml[start..at].contains(&b'>') {
            continue;
        }
        let Some(close) = find(xml, b"</Weapon>", at) else { continue };
        // Weapons don't nest: another one starting first means this wasn't the element.
        if find(&xml[..close], b"<Weapon ", at).is_some() {
            continue;
        }
        return Some(start..close + b"</Weapon>".len());
    }
    None
}

/// The 75-SP1's two entries from a text holding the demo catalogue, with the USP45's package.
pub fn entries_from(source: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    ENTRIES
        .iter()
        .map(|(name, _)| {
            let range = weapon_element(source, name).ok_or_else(|| format!("no {name} in the demo catalogue"))?;
            let element = &source[range];
            let at = find(element, DEMO_PACKAGE.as_bytes(), 0).ok_or_else(|| format!("{name}'s package isn't the demo's"))?;
            let mut out = element[..at].to_vec();
            out.extend_from_slice(PACKAGE.as_bytes());
            out.extend_from_slice(&element[at + DEMO_PACKAGE.len()..]);
            if *name == SPY_BARS.0 {
                for (attribute, value) in SPY_BARS.1 {
                    out = with_attribute(&out, attribute, value);
                }
            }
            Ok(out)
        })
        .collect()
}

/// `element` with its start tag's `attribute` set to `value`; as it was when the tag hasn't it.
fn with_attribute(element: &[u8], attribute: &str, value: &str) -> Vec<u8> {
    let tag_end = find(element, b">", 0).unwrap_or(element.len());
    let key = format!(" {attribute}=\"");
    let Some(at) = find(&element[..tag_end], key.as_bytes(), 0) else {
        return element.to_vec();
    };
    let start = at + key.len();
    let Some(len) = find(&element[start..tag_end], b"\"", 0) else { return element.to_vec() };
    let mut out = element[..start].to_vec();
    out.extend_from_slice(value.as_bytes());
    out.extend_from_slice(&element[start + len..]);
    out
}

/// `live` (the catalogue the game loads) with the entries, each after its USP45; `None` when it
/// isn't the catalogue, already has the 75-SP1, or hasn't both USP45s.
pub fn with_lost_pistol(live: &[u8], entries: &[Vec<u8>]) -> Option<Vec<u8>> {
    find(&live[..live.len().min(ROOT_WITHIN)], b"<PurchaseConfig ", 0)?;
    if find(live, b"NetName=\"Pistol_CZ75\"", 0).is_some() {
        return None;
    }
    let mut inserts: Vec<(usize, &[u8])> = ENTRIES
        .iter()
        .zip(entries)
        .map(|((_, after), entry)| weapon_element(live, after).map(|r| (r.end, entry.as_slice())))
        .collect::<Option<_>>()?;
    inserts.sort_by_key(|(at, _)| *at);
    let mut out = Vec::with_capacity(live.len() + inserts.iter().map(|(_, e)| e.len() + 1).sum::<usize>());
    let mut done = 0;
    for (at, entry) in inserts {
        out.extend_from_slice(&live[done..at]);
        out.push(b'\n');
        out.extend_from_slice(entry);
        done = at;
    }
    out.extend_from_slice(&live[done..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_at(code: &mut Vec<u8>, base: usize, parse_va: usize) -> usize {
        let at = base + code.len();
        let mut sig: Vec<u8> = parse(SIGNATURE).into_iter().map(|b| b.unwrap_or(0)).collect();
        sig[3..7].copy_from_slice(&0x0060_0010u32.to_le_bytes());
        sig[ALLOCATOR_AT..ALLOCATOR_AT + 4].copy_from_slice(&0x0060_0000u32.to_le_bytes());
        let rel = (parse_va as i64 - (at + PARSE_CALL_AT + 5) as i64) as i32;
        sig[PARSE_CALL_AT + 1..PARSE_CALL_AT + 5].copy_from_slice(&rel.to_le_bytes());
        code.extend(sig);
        at
    }

    #[test]
    fn finds_the_parse_and_the_allocator() {
        let base = 0x40_1000;
        let mut code: Vec<u8> = parse(PARSE_PROLOGUE).into_iter().map(|b| b.unwrap_or(0)).collect();
        code.resize(0x40, 0xCC);
        load_at(&mut code, base, base);
        code.resize(code.len() + 0x10, 0xCC);
        let img = crate::crash_fixes::tests::image(&code, base, &[], 0x60_1000);
        assert_eq!(
            locate(&img),
            Ok(Site {
                parse: base,
                alloc_ptr: 0x60_0000,
                free_ptr: 0x60_0004,
                source_file: 0x60_0010
            })
        );
        let sig = parse(SIGNATURE);
        assert_eq!(&sig[ALLOCATOR_AT - 2..ALLOCATOR_AT], &[Some(0xFF), Some(0x15)], "call [allocator]");
        assert_eq!(&sig[PARSE_CALL_AT - 2..=PARSE_CALL_AT], &[Some(0x8B), Some(0xCF), Some(0xE8)], "mov ecx,edi / call parse");
    }

    #[test]
    fn leaves_another_function_alone() {
        let base = 0x40_1000;
        let mut code = vec![0xCC; 0x40];
        load_at(&mut code, base, base);
        let img = crate::crash_fixes::tests::image(&code, base, &[], 0x60_1000);
        assert!(locate(&img).unwrap_err().contains("isn't"));
    }
}

#[cfg(test)]
mod text_tests {
    use super::*;

    fn weapon(name: &str, package: &str, body: &str) -> String {
        format!("<Weapon Cost=\"0\" {package} NetName=\"{name}\" Type=\"x\">{body}</Weapon>")
    }

    fn demo() -> String {
        let p = DEMO_PACKAGE;
        format!(
            "<PurchaseConfig x=\"1\"> {} {} {} </PurchaseConfig>",
            weapon("Pistol_USP45", "", "<Attachment NetName=\"Pistol_USP45.A\" />"),
            weapon("Pistol_CZ75", p, "<Attachment NetName=\"Pistol_CZ75.Optic\" />"),
            format!(
                "<Weapon Cost=\"0\" {p} NetName=\"ADV_Spy_Pistol_CZ75\" Damage=\"0.25\" Range=\"0.3\" Accuracy=\"0.5\" Handling=\"0.5\" \
                 CartridgeCapacity=\"16\"><Attachment NetName=\"x\" Damage=\"9\" /></Weapon>"
            )
        )
    }

    fn live() -> String {
        format!(
            "\u{feff}<?xml version=\"1.0\"?>\n<PurchaseConfig x=\"1\"> {} {} {} {} </PurchaseConfig>",
            weapon("Pistol_USP45", "DlcID=\"eUSP45HandgunSPMPSpies\"", "<Attachment NetName=\"Pistol_USP45.A\" />"),
            weapon("Rifle_AK47", "", ""),
            weapon("ADV_Spy_Pistol_USP45", "", ""),
            weapon("ADV_Spy_CrossBow", "", "")
        )
    }

    #[test]
    fn takes_the_whole_element_by_its_own_name() {
        let d = demo();
        let r = weapon_element(d.as_bytes(), "Pistol_CZ75").unwrap();
        let e = &d[r];
        assert!(e.starts_with("<Weapon ") && e.ends_with("</Weapon>"));
        assert!(e.contains("Pistol_CZ75.Optic"));
        // An attachment's NetName starting with the name isn't the weapon's.
        assert!(weapon_element(b"<Weapon NetName=\"X\"><Attachment NetName=\"Pistol_CZ75\" /></Weapon>", "Pistol_CZ75").is_none());
        assert!(weapon_element(d.as_bytes(), "Pistol_Nope").is_none());
    }

    #[test]
    fn the_entries_get_the_usp45s_package() {
        let entries = entries_from(demo().as_bytes()).unwrap();
        assert_eq!(entries.len(), 2);
        for e in &entries {
            let e = String::from_utf8(e.clone()).unwrap();
            assert!(e.contains(PACKAGE) && !e.contains(DEMO_PACKAGE), "{e}");
        }
        assert!(entries_from(b"<Weapon NetName=\"Pistol_CZ75\"></Weapon>").is_err(), "not the demo's package");
    }

    #[test]
    fn only_a_missing_rate_of_fire_is_set() {
        assert_eq!(rate_of_fire_for(0.0), Some(0.1));
        assert_eq!(rate_of_fire_for(0.07), None, "an SMG's own");
        assert_eq!(rate_of_fire_for(0.1), None);
        assert_eq!(rate_of_fire_for(1.0), None, "a crossbow's");
    }

    #[test]
    fn archetypes_by_their_fields() {
        // The F40 and the 75-SP1 for spies, the F40 for Sam, the crossbow (Blacklist.umd).
        assert!(looks_like_archetype(1500, 1500, 2000, 0.5, 250.0, 3.0));
        assert!(looks_like_archetype(2500, 2500, 3500, 0.7, 250.0, 3.0));
        assert!(looks_like_archetype(1050, 800, 2000, 0.65, 500.0, 2.0));
        assert!(looks_like_archetype(4000, 4000, 4000, 1.0, 100.0, 3.0));
        // Anything else.
        assert!(!looks_like_archetype(0, 0, 0, 0.0, 0.0, 0.0));
        assert!(!looks_like_archetype(1500, 1500, 2000, f32::NAN, 250.0, 3.0));
        assert!(!looks_like_archetype(0x0710_0000, 1500, 2000, 0.5, 250.0, 3.0), "a pointer");
    }

    #[test]
    fn the_spy_one_gets_its_archetypes_bars() {
        let entries = entries_from(demo().as_bytes()).unwrap();
        let spy = String::from_utf8(entries[1].clone()).unwrap();
        assert!(
            spy.contains(" Damage=\"0.4\" Range=\"0.75\" Accuracy=\"0.85\" Handling=\"0.85\" CartridgeCapacity=\"16\""),
            "{spy}"
        );
        assert!(spy.contains("<Attachment NetName=\"x\" Damage=\"9\" />"), "only the weapon's own tag: {spy}");
        // Sam's keeps the demo's.
        assert!(!String::from_utf8(entries[0].clone()).unwrap().contains("0.85"));
        assert_eq!(with_attribute(b"<Weapon A=\"1\">", "Damage", "2"), b"<Weapon A=\"1\">", "no such attribute");
    }

    #[test]
    fn each_goes_after_its_usp45() {
        let entries = entries_from(demo().as_bytes()).unwrap();
        let out = String::from_utf8(with_lost_pistol(live().as_bytes(), &entries).unwrap()).unwrap();
        let at = |s: &str| out.find(&format!("NetName=\"{s}\"")).unwrap();
        assert!(at("Pistol_USP45") < at("Pistol_CZ75") && at("Pistol_CZ75") < at("Rifle_AK47"));
        assert!(at("ADV_Spy_Pistol_USP45") < at("ADV_Spy_Pistol_CZ75") && at("ADV_Spy_Pistol_CZ75") < at("ADV_Spy_CrossBow"));
        assert!(out.starts_with('\u{feff}') && out.ends_with("</PurchaseConfig>"));
        // Everything that was there still is, in order.
        let mut stripped = out.clone();
        for e in &entries {
            stripped = stripped.replacen(&format!("\n{}", String::from_utf8_lossy(e)), "", 1);
        }
        assert_eq!(stripped, live());
    }

    #[test]
    fn leaves_other_texts_alone() {
        let entries = entries_from(demo().as_bytes()).unwrap();
        assert!(with_lost_pistol(b"<?xml?><Challenges />", &entries).is_none(), "another file");
        assert!(with_lost_pistol(demo().as_bytes(), &entries).is_none(), "has the 75-SP1 already");
        let no_spy = live().replace("ADV_Spy_Pistol_USP45", "ADV_Spy_Pistol_Other");
        assert!(with_lost_pistol(no_spy.as_bytes(), &entries).is_none(), "a USP45 missing");
        let late = format!("{}<PurchaseConfig x=\"1\">", " ".repeat(ROOT_WITHIN));
        assert!(with_lost_pistol(late.as_bytes(), &entries).is_none(), "the root must start the file");
    }
}
