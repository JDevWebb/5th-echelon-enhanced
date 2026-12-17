//! Settings › Game, off by default. The steering springs reset their
//! velocity every update, so using the ordinary simulation step twice makes
//! turning slow down as the frame rate rises. See `motion::spring_dt`.
//!
//! This is the character's movement, independent of the mouse camera fix.
//! Keep the engine's input curve and both spring functions. Only their time
//! argument and the speed sample used while preparing them change.

mod motion;
mod player;

use std::cell::Cell;
use std::cell::RefCell;
use std::sync::OnceLock;

use hooks_addresses::sprint_turn as site;
use motion::History;
use player::Owner;
use tracing::info;
use tracing::warn;

use crate::dataversion::read;

// Published before either call site can reach a wrapper. A process runs
// exactly one renderer, and both wrappers must use that same layout.
static LAYOUT: OnceLock<&'static site::Layout> = OnceLock::new();

/// Only the normal movement state participates. The caller has already
/// dereferenced movement, its vtable and its pawn before the virtual call.
unsafe fn active(layout: &site::Layout, movement: usize, frame: usize, dt: f32) -> Option<Owner> {
    if !(0.001..=0.05).contains(&dt) || *(movement as *const usize) != layout.movement || *(frame as *const u8) != 1 || !crate::overlay_input::game_in_front() {
        return None;
    }
    let [state, _, special] = read::<[u32; 3]>(movement + 0x880)?;
    if state != 0 || matches!(special, 1 | 2 | 5) {
        return None;
    }
    let owner = player::identify(*((movement + 0x48) as *const usize), layout)?;
    // The sprint timer can stop before the blend has finished fading.
    if owner.gait != player::Gait::Sprint && read::<f32>(movement + 0x710)? != 0.0 {
        return None;
    }
    Some(owner)
}

thread_local! {
    // Only the preparing virtual call can ask for this player's alternate
    // average. Never hold a RefCell borrow across a call into the game.
    static PREPARING: Cell<Option<(Owner, f32)>> = const { Cell::new(None) };
    static TRAIL: RefCell<(Option<Owner>, History)> = RefCell::default();
}

fn interrupt(pawn: usize) {
    TRAIL.with(|trail| {
        let mut trail = trail.borrow_mut();
        if trail.0.is_some_and(|last| last.pawn == pawn) {
            trail.0 = None;
            trail.1.clear();
        }
    });
}

// The game indexes 36 XYZ triples, followed by their timestamps and a
// backwards cursor. One coherent read of the caller's small input buffer.
#[derive(Clone, Copy)]
#[repr(C)]
struct Ring {
    vectors: [[f32; 3]; motion::SLOTS],
    timestamps: [f32; motion::SLOTS],
    cursor: usize,
}

fn sample(owner: Owner, dt: f32, native: [f32; 2]) -> Option<[f32; 2]> {
    let Some(ring) = read::<Ring>(owner.ring).filter(|r| r.cursor < motion::SLOTS) else {
        interrupt(owner.pawn);
        return None;
    };
    let slot = (ring.cursor + 1) % motion::SLOTS;
    let [x, y, _] = ring.vectors[slot];
    TRAIL.with(|trail| {
        let mut trail = trail.borrow_mut();
        if trail.0 != Some(owner) {
            trail.1.clear();
            trail.0 = Some(owner);
        }
        trail.1.update(dt, slot, ring.timestamps[slot], [x, y], native)
    })
}

type Average = unsafe extern "thiscall" fn(usize, *mut [f32; 3], f32) -> *mut [f32; 3];
type Prepare = unsafe extern "thiscall" fn(usize, f32, usize);
type Spring = unsafe extern "thiscall" fn(usize, f32, usize) -> f32;

/// The original fills a caller-local vector and returns its address in EAX.
/// Only this caller's X and Y go into the speed calculation. Its Z and the
/// game's history (also used by other movement code) remain untouched.
unsafe extern "thiscall" fn velocity(ring: usize, out: *mut [f32; 3], seconds: f32) -> *mut [f32; 3] {
    let layout = LAYOUT.get().expect("installed velocity hook");
    let average: Average = std::mem::transmute(layout.average);
    let result = average(ring, out, seconds);
    if result == out && seconds.to_bits() == 0.6_f32.to_bits() {
        if let Some((owner, dt)) = PREPARING.get().filter(|(s, _)| s.ring == ring) {
            let [x, y, _] = *out;
            if let Some([vx, vy]) = sample(owner, dt, [x, y]) {
                (*out)[0] = vx;
                (*out)[1] = vy;
            }
        }
    }
    result
}

// The game clamps the gain to 1/dt². Leave unusual or invalid springs alone
// if the short step and a 60 Hz simulation could use different clamps.
fn spring_gain(movement: usize, offset: usize) -> Option<f32> {
    let [angle, _, gain] = read::<[f32; 3]>(movement + offset)?;
    (angle.is_finite() && gain > 0.0 && gain <= 3600.0).then_some(gain)
}

/// Enter at the virtual call with ECX = movement and (dt, frame) on the stack.
/// Preserve virtual dispatch, order and the two f32 stores, including for every
/// ineligible player. The next calculation receives the original dt.
unsafe extern "thiscall" fn steering(movement: usize, dt: f32, frame: usize) {
    let layout = LAYOUT.get().expect("installed steering hook");
    let table = *(movement as *const usize);
    let prepare = *((table + site::PREPARE_SLOT) as *const Prepare);
    let first: Spring = std::mem::transmute(layout.first);
    let second: Spring = std::mem::transmute(layout.second);
    let pawn = *((movement + 0x48) as *const usize);
    let owner = active(layout, movement, frame, dt);
    let previous = PREPARING.replace(owner.map(|s| (s, dt)));
    prepare(movement, dt, frame);
    PREPARING.set(previous);

    let step = motion::spring_dt(dt);
    let ready = owner.is_some() && active(layout, movement, frame, dt) == owner;
    if !ready {
        // A focus or input change can pause the native ring too. An
        // unrelated pawn's update must never reset the local player's trail.
        interrupt(pawn);
    }
    let adjust = ready && step > dt && spring_gain(movement, 0x450).is_some() && (*((frame + 0x34) as *const f32)).is_finite();
    let primary = first(movement, if adjust { step } else { dt }, frame);
    *((frame + 0x38) as *mut f32) = primary;
    let cascade = owner.filter(|_| adjust && primary.is_finite() && (*((frame + 0x54) as *const f32)).is_finite() && (*((movement + 0x100) as *const u32)) & 0x20_0000 == 0);
    let timing = cascade.and_then(|owner| {
        let inner = spring_gain(movement, 0x464)?;
        let outer = spring_gain(movement, 0x474)?;
        // The secondary path still has two stages during a sprint. The game
        // blends its result with the primary heading, including during ramp-up.
        Some((owner.gait, motion::cascade_dt(dt, inner, outer)))
    });
    *((frame + 0x58) as *mut f32) = second(movement, timing.map_or(dt, |(_, seconds)| seconds), frame);
    if let Some((gait, _)) = timing {
        report_once(gait);
    }
}

// Distinguish installation from an actual adjustment in each movement state.
// Record no positions, inputs or player identifiers.
fn report_once(gait: player::Gait) {
    use std::sync::atomic::AtomicU8;
    use std::sync::atomic::Ordering::Relaxed;

    static SEEN: AtomicU8 = AtomicU8::new(0);
    let mask = 1 << (gait as u8);
    if SEEN.load(Relaxed) & mask == 0 && SEEN.fetch_or(mask, Relaxed) & mask == 0 {
        info!("sprint-turn-fix: applied 60 Hz steering for {gait:?} (two-stage secondary timing)");
    }
}

fn call(at: usize, to: usize) -> [u8; 5] {
    let mut bytes = [0xe8; 5];
    bytes[1..].copy_from_slice(&to.wrapping_sub(at + 5).to_le_bytes());
    bytes
}

fn group_call(group: usize) -> [u8; 7] {
    // Replace exactly two complete instructions (call eax, movss xmm0,[ebp+8]).
    // The wrapper performed both subsequent calls, so jump past their stores.
    let mut bytes = [0; 7];
    bytes[..5].copy_from_slice(&call(group, steering as *const () as usize));
    bytes[5] = 0xeb;
    bytes[6] = u8::try_from(site::GROUP_LEN - 7).expect("short forward jump");
    bytes
}

/// Once at startup, before the first movement update.
pub unsafe fn install() {
    let Some(layout) = std::env::current_exe().ok().and_then(|p| hooks_addresses::hash_file(p).ok()).and_then(site::for_hash) else {
        warn!("sprint-turn-fix: unverified executable, skipped");
        return;
    };
    if !crate::game_image().as_ref().is_some_and(|image| layout.matches(image)) {
        warn!("sprint-turn-fix: {} movement code changed, skipped", layout.renderer);
        return;
    }
    if LAYOUT.set(layout).is_err() {
        return;
    }
    // The average hook delegates unchanged until the steering hook arms it.
    let at = layout.velocity;
    if !crate::writemem(at as *mut u8, &call(at, velocity as *const () as usize)) {
        return;
    }
    if !crate::writemem(layout.group as *mut u8, &group_call(layout.group)) {
        let _ = crate::writemem(at as *mut u8, &call(at, layout.average));
        return;
    }
    info!("sprint-turn-fix: local Sam/Spy standing, crouched and sprint turns enabled ({})", layout.renderer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_calls_land_on_the_wrappers_and_resume_at_the_next_calculation() {
        let destination = |at: usize, bytes: &[u8]| {
            assert_eq!(bytes[0], 0xe8);
            (at + 5).wrapping_add(usize::from_le_bytes(bytes[1..5].try_into().unwrap()))
        };
        for layout in [&site::DX9, &site::DX11] {
            let group = group_call(layout.group);
            assert_eq!(destination(layout.group, &group), steering as *const () as usize);
            assert_eq!(group[5], 0xeb);
            assert!(group[6] < 128);
            assert_eq!(layout.group + group.len() + usize::from(group[6]), layout.group + site::GROUP_LEN);
            let target = velocity as *const () as usize;
            let at = layout.velocity;
            assert_eq!(destination(at, &call(at, target)), target);
            assert_eq!(destination(at, &call(at, layout.average)), layout.average);
        }
    }

    #[test]
    fn ring_matches_the_games_history_layout() {
        assert_eq!(std::mem::offset_of!(Ring, timestamps), 0x1b0);
        assert_eq!(std::mem::offset_of!(Ring, cursor), 0x240);
        assert_eq!(std::mem::size_of::<Ring>(), 0x244);
    }
}
