//! Ammo held while firing (0.5.8, report only). Some trainers keep a weapon's ammo by writing it
//! from outside the game (sILeNt heLLsCrEAm's "unlimited ammo" and "no reload", Cheat Engine's
//! frozen values): no code changes, so the code check can't see them. In play, though, each shot
//! spends a round: over enough shots from the same weapon its total (clip and reserve) has to
//! drop. Held level across [`SHOTS`] shots, with nothing refilling it, is told the server
//! (`fair_play`, check `ammo`), once a match.
//!
//! The ammo is the weapon's firing component's list (`+0x154`, its count at `+0x158`, entries of 12 bytes: an
//! id, the clip at `+4`, the reserve at `+8`): where the game's out-of-ammo check and the shot's
//! ammo spending read it (DX11 `0xe00560`, `0xe0abe0`, called from the weapon's fire at
//! `0xe557c0`), and where the public tables and trainers write it. Read only when it looks like
//! that (1 to 8 entries, each a plausible count), so a weapon laid out otherwise is skipped,
//! never reported. Shots are the weapon's bullet history (`pawns::shots`), by the game's time.

use crate::dataversion::read;
use crate::dataversion::read_u32;

/// Shots it takes to say the ammo is held.
pub const SHOTS: u32 = 15;
const LIST_AT: usize = 0x154;
const COUNT_AT: usize = 0x158;
const ENTRY: usize = 12;
/// The most rounds a stock weapon carries in one entry (clip or reserve).
const MOST: i32 = 2000;

/// A weapon's total ammo: its firing components' ([`crate::weapons::firing_components`]), each
/// whose list reads as one; none when none does.
pub fn total(weapon: usize) -> Option<i64> {
    let totals: Vec<i64> = crate::weapons::firing_components(weapon).into_iter().filter_map(component_total).collect();
    (!totals.is_empty()).then(|| totals.iter().sum())
}

/// A firing component's ammo entries' addresses (the cheat stand-ins hold them).
#[cfg(feature = "test-commands")]
pub fn entries(component: usize) -> Option<(usize, usize)> {
    component_total(component)?;
    Some((read_u32(component + LIST_AT)? as usize, read_u32(component + COUNT_AT)? as usize))
}

/// A firing component's total ammo (clips and reserves of every entry), when its list reads as one.
fn component_total(weapon: usize) -> Option<i64> {
    let count = read_u32(weapon + COUNT_AT)?;
    if !(1..=8).contains(&count) {
        return None;
    }
    let list = read_u32(weapon + LIST_AT).filter(|l| *l >= 0x10000)? as usize;
    let mut sum = 0i64;
    for i in 0..count as usize {
        let e = list + i * ENTRY;
        let clip = read::<i32>(e + 4)?;
        let reserve = read::<i32>(e + 8)?;
        if !(0..=MOST).contains(&clip) || !(0..=MOST).contains(&reserve) {
            return None;
        }
        sum += i64::from(clip) + i64::from(reserve);
    }
    Some(sum)
}

/// One weapon's run: shots since its total was last seen to drop (or the weapon was taken up),
/// and that total.
#[derive(Default)]
pub struct AmmoWatch {
    weapon: usize,
    level: i64,
    shots: u32,
    newest_shot: f32,
    said: bool,
}

/// What a sample means for the run.
#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    Nothing,
    /// The ammo held across this many shots, at this total.
    Held(u32, i64),
}

impl AmmoWatch {
    /// A sample of the own character's weapon: its total now and its shots' times.
    pub fn sample(&mut self, weapon: usize, total: i64, shot_times: &[f32]) -> Seen {
        let newest = shot_times.iter().copied().fold(0.0f32, f32::max);
        if weapon != self.weapon {
            *self = Self {
                weapon,
                level: total,
                shots: 0,
                newest_shot: newest,
                said: self.said,
            };
            return Seen::Nothing;
        }
        #[allow(clippy::cast_possible_truncation)]
        let fired = shot_times.iter().filter(|t| **t > self.newest_shot).count() as u32;
        self.newest_shot = self.newest_shot.max(newest);
        if total != self.level {
            // Spent (as it should be) or refilled (a pickup, a crate, a respawn): a new run.
            self.level = total;
            self.shots = 0;
            return Seen::Nothing;
        }
        self.shots += fired;
        if self.shots >= SHOTS && !self.said {
            self.said = true;
            return Seen::Held(self.shots, total);
        }
        Seen::Nothing
    }

    /// A new match: may be said again.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ammo_that_drops_with_shots_is_fine() {
        let mut w = AmmoWatch::default();
        let mut total = 120;
        let mut times = Vec::new();
        assert_eq!(w.sample(1, total, &times), Seen::Nothing);
        for i in 0..40 {
            #[allow(clippy::cast_precision_loss)]
            times.push(1.0 + i as f32);
            total -= 1;
            assert_eq!(w.sample(1, total, &times), Seen::Nothing);
        }
    }

    #[test]
    fn ammo_held_across_shots_is_said_once() {
        let mut w = AmmoWatch::default();
        let mut times = Vec::new();
        w.sample(1, 30, &times);
        let mut said = Vec::new();
        for i in 0..40 {
            #[allow(clippy::cast_precision_loss)]
            times.push(1.0 + i as f32);
            if let Seen::Held(n, t) = w.sample(1, 30, &times) {
                said.push((n, t));
            }
        }
        assert_eq!(said, [(SHOTS, 30)]);
    }

    #[test]
    fn a_refill_or_another_weapon_starts_again() {
        let mut w = AmmoWatch::default();
        let mut times = Vec::new();
        w.sample(1, 30, &times);
        for i in 0..10 {
            #[allow(clippy::cast_precision_loss)]
            times.push(1.0 + i as f32);
            w.sample(1, 30, &times);
        }
        // A pickup: the level changes, the run starts again.
        assert_eq!(w.sample(1, 60, &times), Seen::Nothing);
        for i in 10..20 {
            #[allow(clippy::cast_precision_loss)]
            times.push(1.0 + i as f32);
            assert_eq!(w.sample(1, 60, &times), Seen::Nothing, "only 10 shots since the refill");
        }
        // Another weapon: again.
        assert_eq!(w.sample(2, 60, &times), Seen::Nothing);
    }

    #[test]
    fn the_same_shots_seen_twice_count_once() {
        let mut w = AmmoWatch::default();
        let times: Vec<f32> = (1..=20).map(|i| i as f32).collect();
        w.sample(1, 30, &[]);
        assert_eq!(w.sample(1, 30, &times[..10]), Seen::Nothing);
        for _ in 0..10 {
            assert_eq!(w.sample(1, 30, &times[..10]), Seen::Nothing, "no new shots");
        }
    }
}
