//! The gamebox's stand-ins for the trainers the 0.5.8 checks look for (a test build only): each
//! does to the own character what a trainer's "freeze" does, writing a value back from outside
//! the game's code, so the checks can be seen to fire in a real match (and to stay quiet in the
//! same match without them). `cheat <what>` in `gamebox-command`:
//!
//! * `ammo`: the own weapon's ammo entries written back to what they were, every 20 ms;
//! * `health`: the own health system's current written back to its max, every 20 ms;
//! * `hit`: a hit as the game makes one (current and after-hit lowered by 30, the timer at 0),
//!   for when no one is shooting the own character;
//! * `execute`: the own execute meter written back to 1, every 20 ms;
//! * `teleport`: the own character moved 3000 units along x, once;
//! * `stop`: every hold stopped.
//!
//! It also logs, every 15 s in a match, what the checks read on the own character (health
//! system, execute meter, gadget groups, ammo total), so a run shows the readers find them.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use tracing::info;
use tracing::warn;

use crate::dataversion::read;
use crate::dataversion::read_u32;

static PAWN: AtomicUsize = AtomicUsize::new(0);
static LOCATION: AtomicUsize = AtomicUsize::new(0);
static WEAPON: AtomicUsize = AtomicUsize::new(0);
static AMMO: AtomicBool = AtomicBool::new(false);
static HEALTH: AtomicBool = AtomicBool::new(false);
static EXECUTE: AtomicBool = AtomicBool::new(false);

/// The sampler's own character: its object, its Location's address and its weapon.
pub fn own_seen(pawn: usize, location: usize, weapon: Option<usize>) {
    PAWN.store(pawn, Ordering::Relaxed);
    LOCATION.store(location, Ordering::Relaxed);
    WEAPON.store(weapon.unwrap_or(0), Ordering::Relaxed);
}

fn write<T: Copy>(at: usize, v: T) {
    let writable = region::query(at as *const u8).is_ok_and(|r| r.is_writable() && at + std::mem::size_of::<T>() <= r.as_ptr::<u8>() as usize + r.len());
    if writable {
        // SAFETY: a field of the own character's objects, read and found writable just before.
        unsafe { std::ptr::write_unaligned(at as *mut T, v) };
    }
}

fn health_system(pawn: usize) -> Option<usize> {
    crate::held_values::health(pawn)?;
    read_u32(pawn + 0x4DC).map(|h| h as usize)
}

fn gauge(pawn: usize) -> Option<usize> {
    crate::held_values::execute(pawn)?;
    let manager = read_u32(pawn + 0x140C)? as usize;
    read_u32(manager + 0x170).map(|g| g as usize)
}

/// The own weapon's ammo entries: (clip, reserve) addresses and values.
fn ammo_entries(weapon: usize) -> Option<Vec<(usize, i32, i32)>> {
    let mut out = Vec::new();
    for c in crate::weapons::firing_components(weapon) {
        let Some((list, count)) = crate::ammo_watch::entries(c) else { continue };
        for e in (0..count).map(|i| list + i * 12) {
            out.push((e, read::<i32>(e + 4)?, read::<i32>(e + 8)?));
        }
    }
    (!out.is_empty()).then_some(out)
}

fn command() -> Option<String> {
    let file = crate::LOG_PATH.get().and_then(|p| p.parent()).map(|d| d.join("gamebox-command"))?;
    let text = std::fs::read_to_string(&file).ok()?;
    let what = text.trim().strip_prefix("cheat ")?.to_string();
    let _ = std::fs::remove_file(&file);
    Some(what)
}

pub fn start() {
    let spawned = std::thread::Builder::new().name("fe-cheat-test".into()).spawn(|| {
        let mut held_ammo: Option<(usize, Vec<(usize, i32, i32)>)> = None;
        let mut logged = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(20));
            let (pawn, weapon) = (PAWN.load(Ordering::Relaxed), WEAPON.load(Ordering::Relaxed));
            if let Some(what) = command() {
                match what.as_str() {
                    "ammo" => {
                        held_ammo = ammo_entries(weapon).map(|e| (weapon, e));
                        AMMO.store(held_ammo.is_some(), Ordering::Relaxed);
                        info!(
                            "Cheat test: ammo held: {:?}",
                            held_ammo.as_ref().map(|(_, e)| e.iter().map(|(_, c, r)| (*c, *r)).collect::<Vec<_>>())
                        );
                    }
                    "health" => {
                        HEALTH.store(true, Ordering::Relaxed);
                        info!("Cheat test: health held at max ({:?})", crate::held_values::health(pawn));
                    }
                    "execute" => {
                        EXECUTE.store(true, Ordering::Relaxed);
                        info!("Cheat test: execute meter held at 1 ({:?})", crate::held_values::execute(pawn));
                    }
                    "hit" => match health_system(pawn) {
                        Some(hs) => {
                            let current = read::<f32>(hs + 0x6C).unwrap_or(0.0);
                            let after = (current - 30.0).max(1.0);
                            write(hs + 0x6C, after);
                            write(hs + 0x74, after);
                            write(hs + 0x70, 0.0f32);
                            info!("Cheat test: a hit, {current} -> {after}");
                        }
                        None => warn!("Cheat test: no health system on the own character"),
                    },
                    "teleport" => {
                        let at = LOCATION.load(Ordering::Relaxed);
                        match read::<f32>(at) {
                            Some(x) if at != 0 => {
                                write(at, x + 3000.0);
                                info!("Cheat test: moved the own character from x {x} to {}", x + 3000.0);
                            }
                            _ => warn!("Cheat test: no own character to move"),
                        }
                    }
                    "stop" => {
                        held_ammo = None;
                        AMMO.store(false, Ordering::Relaxed);
                        HEALTH.store(false, Ordering::Relaxed);
                        EXECUTE.store(false, Ordering::Relaxed);
                        info!("Cheat test: every hold stopped");
                    }
                    other => warn!("Cheat test: unknown cheat {other:?}"),
                }
            }
            if pawn == 0 || !crate::round_state::current().1 {
                continue;
            }
            if AMMO.load(Ordering::Relaxed) {
                if let Some((w, entries)) = &held_ammo {
                    if *w == weapon {
                        for (e, clip, reserve) in entries {
                            write(e + 4, *clip);
                            write(e + 8, *reserve);
                        }
                    }
                }
            }
            if HEALTH.load(Ordering::Relaxed) {
                if let Some(hs) = health_system(pawn) {
                    if let (Some(current), Some(max)) = (read::<f32>(hs + 0x6C), read::<f32>(hs + 0x68)) {
                        if current > 0.0 && current < max {
                            write(hs + 0x6C, max);
                        }
                    }
                }
            }
            if EXECUTE.load(Ordering::Relaxed) {
                if let Some(g) = gauge(pawn) {
                    write(g + 0x2C, 1.0f32);
                }
            }
            if logged.elapsed() >= Duration::from_secs(15) {
                logged = Instant::now();
                let gadgets = crate::held_values::gadgets(pawn).map(|g| g.iter().map(Vec::len).collect::<Vec<_>>());
                info!(
                    "Cheat test: reads: health {:?}, execute {:?}, gadget groups {:?}, ammo total {:?} (weapon {weapon:#x})",
                    crate::held_values::health(pawn),
                    crate::held_values::execute(pawn),
                    gadgets,
                    (weapon != 0).then(|| crate::ammo_watch::total(weapon)).flatten()
                );
            }
        }
    });
    if let Err(e) = spawned {
        warn!("Cheat test: couldn't start ({e})");
    }
}
