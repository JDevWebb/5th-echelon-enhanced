//! Four crashes in the game's own code, each a read through a pointer that's null, guarded onto
//! a path the game already takes (the crash review of 1 Dec 2026, November's crashes):
//!
//! - **hit-fix**, `Blacklist_DX11_game.exe+0x9ee589` reading `0x60` (5 players, all fatal,
//!   through 0.5.6; co-op Hunter on Fish Market, Extraction, a lobby): a character's hit handler
//!   (DX11 `0xdee320`, a pawn's virtual `+0x764`) reads the hit actor's flags,
//!   `test byte [[hit+4]+0x60],1`, with the actor null (a network hit whose actor didn't resolve
//!   on this machine; two players in one match crashed 15 s apart). With no actor the handler
//!   leaves by its own exit (`ret 4`, the stack as at its start's branches): the hit is ignored.
//! - **stimulus-fix**, `+0xaec8a8` reading `0x580` (JAYZ 0.5.5, tyrchyus 0.5.6; co-op on
//!   Pakistani Embassy): a noise (DX11 `0xeec410`) goes to every character in range, and for a
//!   non-player character reads `[[pawn+0x910]+0x580]`, its Controller's, with no Controller
//!   (dead, despawning, not yet possessed). That character is passed over as the loop does for
//!   one out of range.
//! - **held-item-fix**, `+0xa5eb40` reading `0x310` (poison, 0.5.6, Spies vs Mercs on Silo): the
//!   getter `mov eax,[ecx+0x310]` (DX11 `0xe5eb40`) asked about the item a player holds when they
//!   hold none; the same cause as disruption-fix's `+0xa72c73`, from a caller that fix doesn't
//!   cover. The getter answers 0 for no item (its callers store it as "none"). It has ~60
//!   callers: every one that passed no item would have crashed, so nothing else changes.
//! - **extraction-row-fix**, `+0x7e6198` reading `0x28` (FinePleasure, 0.5.9, co-op Extraction):
//!   an extraction result row's getter is called three times. The first result is null-checked;
//!   the second (`+0x7e6193` -> `+0x7e6198`) and third (`+0x7e61de` -> `+0x7e61e3`) are read as
//!   `[eax+0x28]` with no check. When eax is null the second site takes the function's existing
//!   no-value branch; the third sets `edi = -1` and joins the same path. The same code is in
//!   the DX9 build (`+0xa7cb78`, `+0xa7cbc3`).
//!
//! Each is matched by a signature unique in both executables (`hooks-addresses`'
//! `crash_fixes::null_guards`, in `check_crash_fixes`), with the place it goes to checked;
//! the build is left alone otherwise. Counted, and logged when a count changes.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hooks_addresses::crash_fixes::null_guards;
use hooks_addresses::crash_fixes::null_guards::EXTRACTION_ROW_FIRST_LEN;
use hooks_addresses::crash_fixes::null_guards::EXTRACTION_ROW_SECOND_LEN;
use hooks_addresses::crash_fixes::null_guards::GETTER_LEN;
use hooks_addresses::crash_fixes::null_guards::HIT_LEN;
use hooks_addresses::crash_fixes::null_guards::STIMULUS_LEN;
use tracing::info;
use tracing::warn;

static HITS: AtomicU32 = AtomicU32::new(0);
static STIMULI: AtomicU32 = AtomicU32::new(0);
static HELD_ITEMS: AtomicU32 = AtomicU32::new(0);
static EXTRACTION_ROWS: AtomicU32 = AtomicU32::new(0);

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

/// The hit handler's stub: no actor leaves by `exit`; else the replaced load and test, and on to
/// `cont` (its `je`, on the test's flags).
fn assemble_hit(stub: u32, cont: u32, exit: u32, counter: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(32);
    code.extend_from_slice(&[0x8B, 0x46, 0x04]); // mov eax,[esi+4]
    code.extend_from_slice(&[0x85, 0xC0]); // test eax,eax
    code.extend_from_slice(&[0x74, 0x09]); // jz none
    code.extend_from_slice(&[0xF6, 0x40, 0x60, 0x01]); // test byte [eax+0x60],1
    jmp(&mut code, stub, cont);
    // none:
    count(&mut code, counter);
    jmp(&mut code, stub, exit);
    code
}

/// The noise stimulus's stub: no Controller, or one without its `+0x580`, goes on to the next
/// character; else the replaced bytes and on to `cont`.
fn assemble_stimulus(stub: u32, cont: u32, next_character: u32, counter: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(48);
    code.extend_from_slice(&[0x8B, 0x8E, 0x10, 0x09, 0x00, 0x00]); // mov ecx,[esi+0x910]
    code.extend_from_slice(&[0x85, 0xC9]); // test ecx,ecx
    code.extend_from_slice(&[0x74, 0x17]); // jz none
    code.extend_from_slice(&[0x83, 0xB9, 0x80, 0x05, 0x00, 0x00, 0x00]); // cmp dword [ecx+0x580],0
    code.extend_from_slice(&[0x74, 0x0E]); // je none
    code.extend_from_slice(&[0x8B, 0x8E, 0x54, 0x08, 0x00, 0x00]); // mov ecx,[esi+0x854]
    code.extend_from_slice(&[0x8B, 0x55, 0xC4]); // mov edx,[ebp-0x3c]
    jmp(&mut code, stub, cont);
    // none:
    count(&mut code, counter);
    jmp(&mut code, stub, next_character);
    code
}

/// The getter's whole body: 0 for no item.
fn assemble_getter(counter: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(24);
    code.extend_from_slice(&[0x85, 0xC9]); // test ecx,ecx
    code.extend_from_slice(&[0x74, 0x07]); // jz none
    code.extend_from_slice(&[0x8B, 0x81, 0x10, 0x03, 0x00, 0x00]); // mov eax,[ecx+0x310]
    code.push(0xC3); // ret
                     // none:
    count(&mut code, counter);
    code.extend_from_slice(&[0x33, 0xC0]); // xor eax,eax
    code.push(0xC3); // ret
    code
}

/// The extraction row's first getter test: null goes to the function's existing zero-value
/// branch; otherwise the game's cmp/je and back to the instruction after the replaced bytes.
fn assemble_extraction_first(stub: u32, cont: u32, zero: u32, counter: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(32);
    code.extend_from_slice(&[0x85, 0xC0]); // test eax,eax
    code.extend_from_slice(&[0x74, 0x0B]); // jz null
    code.extend_from_slice(&[0x83, 0x78, 0x28, 0x00]); // cmp dword [eax+0x28],0
    code.extend_from_slice(&[0x74, 0x0C]); // je zero
    jmp(&mut code, stub, cont);
    // null:
    count(&mut code, counter);
    // zero:
    jmp(&mut code, stub, zero);
    code
}

/// The extraction row's second getter test: null sets `edi = -1` and goes on to the cleanup at
/// `skip`; otherwise the game's load and push, then its `push edi` at `cont`.
fn assemble_extraction_second(stub: u32, cont: u32, skip: u32, counter: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(32);
    code.extend_from_slice(&[0x85, 0xC0]); // test eax,eax
    code.extend_from_slice(&[0x74, 0x0A]); // jz null
    code.extend_from_slice(&[0x8B, 0x48, 0x28]); // mov ecx,[eax+0x28]
    code.extend_from_slice(&[0x6A, 0xFF]); // push -1
    jmp(&mut code, stub, cont);
    // null:
    count(&mut code, counter);
    code.extend_from_slice(&[0x83, 0xCF, 0xFF]); // or edi,-1
    jmp(&mut code, stub, skip);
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
#[allow(clippy::cast_possible_truncation)]
pub unsafe fn guard_nulls() {
    let Some(image) = crate::game_image() else {
        warn!("hit-fix, stimulus-fix, held-item-fix, extraction-row-fix: the game's sections weren't found -> skipped");
        return;
    };
    match null_guards::hit(&image) {
        Ok(h) => match install_stub(h.site as u32, HIT_LEN, |stub| {
            assemble_hit(stub, h.cont as u32, h.exit as u32, std::ptr::addr_of!(HITS) as u32)
        }) {
            Some(stub) => {
                crate::fix_stats::installed("hit-fix", &[&HITS]);
                info!("hit-fix: the hit handler's actor test @ {:#010x} lets a hit with no actor go (stub {stub:#010x})", h.site);
            }
            None => warn!("hit-fix: its jump didn't go in"),
        },
        Err(what) => warn!("hit-fix: {what} -> skipped (unknown build?)"),
    }
    match null_guards::stimulus(&image) {
        Ok(s) => match install_stub(s.site as u32, STIMULUS_LEN, |stub| {
            assemble_stimulus(stub, s.cont as u32, s.next_character as u32, std::ptr::addr_of!(STIMULI) as u32)
        }) {
            Some(stub) => {
                crate::fix_stats::installed("stimulus-fix", &[&STIMULI]);
                info!("stimulus-fix: a noise @ {:#010x} passes over a character with no Controller (stub {stub:#010x})", s.site);
            }
            None => warn!("stimulus-fix: its jump didn't go in"),
        },
        Err(what) => warn!("stimulus-fix: {what} -> skipped (unknown build?)"),
    }
    match null_guards::held_item(&image) {
        Ok(getter) => match install_stub(getter as u32, GETTER_LEN, |_| assemble_getter(std::ptr::addr_of!(HELD_ITEMS) as u32)) {
            Some(stub) => {
                crate::fix_stats::installed("held-item-fix", &[&HELD_ITEMS]);
                info!("held-item-fix: the item getter @ {getter:#010x} answers 0 for no item (stub {stub:#010x})");
            }
            None => warn!("held-item-fix: its jump didn't go in"),
        },
        Err(what) => warn!("held-item-fix: {what} -> skipped (unknown build?)"),
    }
    match null_guards::extraction_row(&image) {
        Ok(row) => {
            let mut installed = false;
            match install_stub(row.site as u32, EXTRACTION_ROW_FIRST_LEN, |stub| {
                assemble_extraction_first(stub, row.cont as u32, row.zero as u32, std::ptr::addr_of!(EXTRACTION_ROWS) as u32)
            }) {
                Some(stub) => {
                    installed = true;
                    info!("extraction-row-fix: the first getter test @ {:#010x} skips a null row (stub {stub:#010x})", row.site);
                }
                None => warn!("extraction-row-fix: the first site's jump didn't go in"),
            }
            match install_stub(row.second as u32, EXTRACTION_ROW_SECOND_LEN, |stub| {
                assemble_extraction_second(stub, row.second_cont as u32, row.skip as u32, std::ptr::addr_of!(EXTRACTION_ROWS) as u32)
            }) {
                Some(stub) => {
                    installed = true;
                    info!("extraction-row-fix: the second getter use @ {:#010x} skips a null row (stub {stub:#010x})", row.second);
                }
                None => warn!("extraction-row-fix: the second site's jump didn't go in"),
            }
            if installed {
                crate::fix_stats::installed("extraction-row-fix", &[&EXTRACTION_ROWS]);
            }
        }
        Err(what) => warn!("extraction-row-fix: {what} -> skipped (unknown build?)"),
    }

    let spawned = std::thread::Builder::new().name("fe-null-guards".into()).spawn(|| {
        let mut logged = (0, 0, 0, 0);
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let now = (
                HITS.load(Ordering::Relaxed),
                STIMULI.load(Ordering::Relaxed),
                HELD_ITEMS.load(Ordering::Relaxed),
                EXTRACTION_ROWS.load(Ordering::Relaxed),
            );
            if now != logged {
                info!(
                    "null guards: a hit with no actor {} times, a noise to a character with no Controller {} times, asked about no item {} times, asked an extraction row for no row {} times: the game would have crashed",
                    now.0, now.1, now.2, now.3
                );
                logged = now;
            }
        }
    });
    if let Err(e) = spawned {
        warn!("null guards: their log thread couldn't start ({e})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(code: &[u8], stub: u32, at: usize) -> u32 {
        (stub + at as u32 + 4).wrapping_add(u32::from_le_bytes(code[at..at + 4].try_into().unwrap()))
    }

    #[test]
    fn a_hit_with_no_actor_leaves_by_the_exit() {
        let (stub, cont, exit, counter) = (0x1000_0000, 0xdee58d, 0xdeeb27, 0x2000_0000);
        let code = assemble_hit(stub, cont, exit, counter);
        assert_eq!(&code[..7], &[0x8B, 0x46, 0x04, 0x85, 0xC0, 0x74, 0x09]);
        assert_eq!(&code[7..11], &[0xF6, 0x40, 0x60, 0x01], "the game's own test");
        assert_eq!(code[11], 0xE9);
        assert_eq!(target(&code, stub, 12), cont);
        assert_eq!(7 + 9, 16, "jz lands right after the jmp");
        assert_eq!(&code[16..19], &[0xF0, 0xFF, 0x05]);
        assert_eq!(code[23], 0xE9);
        assert_eq!(target(&code, stub, 24), exit);
        assert_eq!(code.len(), 28);
    }

    #[test]
    fn a_noise_passes_over_a_character_with_no_controller() {
        let (stub, cont, next, counter) = (0x1000_0000, 0xeec893, 0xeecacb, 0x2000_0000);
        let code = assemble_stimulus(stub, cont, next, counter);
        let none = 10 + 0x17;
        assert_eq!(&code[8..10], &[0x74, 0x17]);
        assert_eq!(&code[17..19], &[0x74, 0x0E]);
        assert_eq!(19 + 0x0E, none, "both land on none");
        assert_eq!(&code[19..28], &[0x8B, 0x8E, 0x54, 0x08, 0x00, 0x00, 0x8B, 0x55, 0xC4], "the replaced bytes");
        assert_eq!(code[28], 0xE9);
        assert_eq!(target(&code, stub, 29), cont);
        assert_eq!(&code[none..none + 3], &[0xF0, 0xFF, 0x05]);
        assert_eq!(code[none + 7], 0xE9);
        assert_eq!(target(&code, stub, none + 8), next);
        assert_eq!(code.len(), none + 12);
    }

    #[test]
    fn the_getter_answers_nothing_for_no_item() {
        let code = assemble_getter(0x2000_0000);
        assert_eq!(&code[..4], &[0x85, 0xC9, 0x74, 0x07]);
        assert_eq!(&code[4..11], &[0x8B, 0x81, 0x10, 0x03, 0x00, 0x00, 0xC3], "the game's getter");
        assert_eq!(&code[11..14], &[0xF0, 0xFF, 0x05]);
        assert_eq!(&code[18..], &[0x33, 0xC0, 0xC3]);
    }

    #[test]
    fn an_extraction_row_with_no_getter_result_goes_to_its_zero_branch() {
        let (stub, cont, zero, counter) = (0x1000_0000, 0xbe619e, 0xbe6200, 0x2000_0000);
        let code = assemble_extraction_first(stub, cont, zero, counter);
        assert_eq!(&code[..2], &[0x85, 0xC0], "test eax,eax");
        assert_eq!(&code[2..4], &[0x74, 0x0B], "jz to the null count");
        assert_eq!(&code[4..10], &[0x83, 0x78, 0x28, 0x00, 0x74, 0x0C], "the game's cmp / je");
        assert_eq!(code[10], 0xE9);
        assert_eq!(target(&code, stub, 11), cont);
        assert_eq!(&code[15..18], &[0xF0, 0xFF, 0x05]);
        assert_eq!(2 + 2 + 0x0B, 15, "jz lands on the count");
        assert_eq!(10 + 0x0C, 22, "je lands on the jump to zero");
        assert_eq!(code[22], 0xE9);
        assert_eq!(target(&code, stub, 23), zero);
        assert_eq!(code.len(), 27);
    }

    #[test]
    fn an_extraction_row_with_no_second_getter_result_uses_minus_one() {
        let (stub, cont, skip, counter) = (0x1000_0000, 0xbe61e8, 0xbe61f1, 0x2000_0000);
        let code = assemble_extraction_second(stub, cont, skip, counter);
        assert_eq!(&code[..2], &[0x85, 0xC0], "test eax,eax");
        assert_eq!(&code[2..4], &[0x74, 0x0A], "jz to the null count");
        assert_eq!(&code[4..9], &[0x8B, 0x48, 0x28, 0x6A, 0xFF], "the game's load and push");
        assert_eq!(code[9], 0xE9);
        assert_eq!(target(&code, stub, 10), cont);
        assert_eq!(&code[14..17], &[0xF0, 0xFF, 0x05]);
        assert_eq!(&code[21..24], &[0x83, 0xCF, 0xFF], "or edi,-1");
        assert_eq!(code[24], 0xE9);
        assert_eq!(target(&code, stub, 25), skip);
        assert_eq!(code.len(), 29);
    }
}
