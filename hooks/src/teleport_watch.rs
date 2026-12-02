//! The player's own character teleporting (0.5.8, report only). Trainers and tables store a
//! position and jump back to it (FLiNG's, LinGon's, ALI213's "teleport", Paul44's table), by
//! writing the character's location: no code change, so the code check can't see it. Other
//! players' games already report movement faster than the game allows (`witness`); this is
//! the game watching its own player.
//!
//! A jump is more than [`JUMP`] (the witnesses' teleport, in game units) across the ground,
//! beyond what running ([`RUN`]) covers in the time, between two samples of
//! the same, living character, that stays where it landed ([`SETTLE`] later it's still there: a
//! correction snaps back). A new character (a respawn) or one just spawned isn't one. A mission
//! can move the player once (a cutscene, a scripted transition), so it's told from the
//! [`TOLD_AT`]th jump in a match, with every jump's distance, once a match.

/// A jump between two samples (game units): the witnesses' `TELEPORT`.
pub const JUMP: f32 = 1500.0;
/// The most time between the two samples (seconds): a longer gap (a hitch, a load) says nothing.
/// Samples come every 0.1 s, slower on a loaded PC (the gamebox, 2 Dec: up to 2 s apart while
/// the sampler was slowed), so what running could cover in the gap ([`RUN`]) is taken off first.
const GAP: f32 = 2.0;
/// The most a character covers across the ground in a second, running (game units): one and a
/// half times a sprint (650).
const RUN: f32 = 1000.0;
/// How long after a jump the character must still be near where it landed (seconds).
const SETTLE: f32 = 1.0;
/// How near counts as still there: a second's sprint (about 650) away is still there; a snap
/// back covers the whole jump (over [`JUMP`]).
const NEAR: f32 = 1000.0;
/// How long a new character is left alone (seconds): spawning moves it.
const NEW_FOR: f32 = 5.0;
/// Jumps in a match before it's said.
pub const TOLD_AT: usize = 2;

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Across the ground only (z is up): a long fall is never a jump.
fn across(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// The watch over a match.
#[derive(Default)]
pub struct TeleportWatch {
    character: usize,
    since: f32,
    last: Option<(f32, [f32; 3])>,
    /// A jump waiting to be confirmed: when it landed and where.
    pending: Option<(f32, [f32; 3], f32)>,
    /// The confirmed jumps' distances.
    jumps: Vec<f32>,
    said: bool,
}

impl TeleportWatch {
    /// A sample of the own character at `now` (seconds, any clock): `alive` when its health is
    /// above 0. Some(distances) when the jumps are to be told.
    pub fn sample(&mut self, now: f32, character: usize, at: [f32; 3], alive: bool) -> Option<Vec<f32>> {
        if character != self.character {
            self.character = character;
            self.since = now;
            self.last = Some((now, at));
            self.pending = None;
            return None;
        }
        if !alive {
            self.pending = None;
            self.last = Some((now, at));
            return None;
        }
        // A pending jump: still near where it landed SETTLE later? Then it was one. Gone from
        // there (snapped back: a correction), it wasn't, and the move back isn't one either.
        let mut snapped_back = false;
        if let Some((landed_at, place, length)) = self.pending {
            if distance(at, place) > NEAR {
                self.pending = None;
                snapped_back = true;
            } else if now - landed_at >= SETTLE {
                self.pending = None;
                self.jumps.push(length);
            }
        }
        if let Some((then, before)) = self.last {
            let length = across(at, before);
            #[cfg(feature = "test-commands")]
            if length > JUMP {
                tracing::info!(
                    "Teleport watch: test: a move of {length:.0} in {:.2} s, {:.1} s after the character was new, pending {:?}, snapped back {snapped_back}",
                    now - then,
                    now - self.since,
                    self.pending.map(|p| p.2)
                );
            }
            let gap = now - then;
            let beyond_running = length - gap.max(0.0) * RUN;
            if !snapped_back && gap <= GAP && beyond_running > JUMP && now - self.since >= NEW_FOR && self.pending.is_none() {
                self.pending = Some((now, at, length));
            }
        }
        self.last = Some((now, at));
        if self.jumps.len() >= TOLD_AT && !self.said {
            self.said = true;
            return Some(self.jumps.clone());
        }
        None
    }

    /// A new match.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Walks the character from `from` along x at sprint speed for `secs`, sampling every 0.1 s.
    fn walk(w: &mut TeleportWatch, t: &mut f32, x: &mut f32, secs: f32) -> Option<Vec<f32>> {
        let mut out = None;
        let steps = (secs / 0.1) as usize;
        for _ in 0..steps {
            *t += 0.1;
            *x += 65.0;
            if let Some(j) = w.sample(*t, 1, [*x, 0.0, 0.0], true) {
                out = Some(j);
            }
        }
        out
    }

    #[test]
    fn a_jump_between_slow_samples_is_still_one_and_a_fall_is_not() {
        let (mut w, mut t) = (TeleportWatch::default(), 0.0f32);
        let mut x = 0.0f32;
        let mut told = None;
        for step in 0..40 {
            t += 1.5;
            x += 900.0; // a sprint, sampled every 1.5 s
            if step == 10 || step == 20 {
                x += 3000.0;
            }
            if let Some(j) = w.sample(t, 1, [x, 0.0, 0.0], true) {
                told = Some(j);
            }
        }
        assert_eq!(told.map(|j| j.len()), Some(2));
        let (mut w, mut t) = (TeleportWatch::default(), 0.0f32);
        let mut z = 0.0f32;
        for _ in 0..100 {
            t += 0.1;
            z -= 600.0; // falling far, fast
            assert!(w.sample(t, 1, [0.0, 0.0, z], true).is_none());
        }
        assert!(w.jumps.is_empty());
    }

    #[test]
    fn running_is_not_teleporting() {
        let (mut w, mut t, mut x) = (TeleportWatch::default(), 0.0, 0.0);
        assert!(walk(&mut w, &mut t, &mut x, 60.0).is_none());
    }

    #[test]
    fn two_jumps_that_stick_are_told_once() {
        let (mut w, mut t, mut x) = (TeleportWatch::default(), 0.0, 0.0);
        walk(&mut w, &mut t, &mut x, 10.0);
        x += 5000.0;
        assert!(walk(&mut w, &mut t, &mut x, 3.0).is_none(), "one jump: a mission may move you once");
        x -= 8000.0;
        let told = walk(&mut w, &mut t, &mut x, 3.0).expect("the second is told");
        assert_eq!(told.len(), 2);
        assert!(told[0] > 4900.0 && told[1] > 7900.0, "{told:?}");
        x += 9000.0;
        assert!(walk(&mut w, &mut t, &mut x, 3.0).is_none(), "once a match");
    }

    #[test]
    fn a_snap_back_a_respawn_or_a_new_character_is_not_a_jump() {
        let (mut w, mut t, mut x) = (TeleportWatch::default(), 0.0, 0.0);
        walk(&mut w, &mut t, &mut x, 10.0);
        // A correction: away and back within a second.
        for _ in 0..2 {
            t += 0.1;
            assert!(w.sample(t, 1, [x + 4000.0, 0.0, 0.0], true).is_none());
            t += 0.1;
            assert!(w.sample(t, 1, [x, 0.0, 0.0], true).is_none());
            walk(&mut w, &mut t, &mut x, 2.0);
        }
        // Dead, then moved (a respawn on the same character).
        t += 0.1;
        w.sample(t, 1, [x, 0.0, 0.0], false);
        t += 0.1;
        w.sample(t, 1, [x + 9000.0, 0.0, 0.0], false);
        x += 9000.0;
        walk(&mut w, &mut t, &mut x, 2.0);
        // A new character spawned far away, moved again at once.
        t += 0.1;
        w.sample(t, 2, [x + 20_000.0, 0.0, 0.0], true);
        t += 0.1;
        assert!(w.sample(t, 2, [x + 40_000.0, 0.0, 0.0], true).is_none());
        assert!(w.jumps.is_empty(), "{:?}", w.jumps);
    }
}
