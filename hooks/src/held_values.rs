//! Values held by a cheat from outside the game (0.5.8, report only): health, the execute meter
//! and gadgets. Trainers and Cheat Engine "freeze" a value by writing it back every few ms,
//! with no change to the game's code, so the code check can't see them; each value here has a
//! companion the game sets alongside it that the freeze leaves alone. Read from the DX11 and DX9
//! decompile and the script layout (blacklist-re `lead_layout.py`), not yet seen in a live game:
//! each reader checks the objects' classes by name first, and says nothing when they differ.
//!
//! * **Health** (`HealthSystem`, at the pawn's +0x4DC): every hit runs `ApplyDamage` (DX11
//!   `0xEA05A0`), which stores the new health (+0x6C, `m_currentHealth`), then `InterruptRegen`
//!   (`0xE5FF10`), which copies it to +0x74 (`m_healthAfterLastInterrupt`) and zeroes +0x70
//!   (`m_timeSinceInterrupted`). Regen raises +0x6C only seconds later and never writes +0x74.
//!   So for [`HIT_FRESH`] after a hit the two are equal; a freeze puts +0x6C back up at once.
//! * **Execute meter** (`EPLExecuteGauge.m_fLevel`, +0x2C, 0 to 1; ready at +0x30, reached by
//!   the pawn's +0x140C `EPLMarkManager`, its +0x170): an execute that consumes it (the manager's
//!   +0xB0 bit 0x800, cleared as it starts) empties it as the cycle starts (+0x34 bit 0x800 set;
//!   `0x1493620`). Still at or over the ready level [`CONSUME_WITHIN`] after one is held.
//! * **Gadgets** (`PlayerInventory` at the pawn's +0x1410 and +0x1414; groups at +0x38 with their
//!   count at +0x3C; each `PlayerInventoryGroupSpace`'s items at +0x2C, count +0x30): a count is
//!   how many item objects a group holds. A throw takes the item out; a refill cheat gives a new
//!   object of the same class at once (`0xAEEA70`). Taken out and a new one in within
//!   [`REFILL_WITHIN`], or the same item twice in a group (a count frozen over the list), is held.
//!   Only the doubled item is reported: the gamebox (2 Dec) showed the game itself replacing
//!   items with new ones of the same kind, so a refill is only logged.

use std::collections::HashSet;

use crate::dataversion::read;
use crate::dataversion::read_u32;
use crate::round_state as rs;

/// How long after a hit its health must still be the hit's (seconds): regen waits longer.
pub const HIT_FRESH: f32 = 0.5;
/// Hits with health put back up, in a match, before it's said.
pub const HEALTH_TOLD_AT: u32 = 3;
/// How soon a consuming execute empties the meter (seconds).
pub const CONSUME_WITHIN: f32 = 1.0;
/// Executes that didn't empty it, in a match, before it's said.
pub const EXECUTE_TOLD_AT: u32 = 2;
/// How soon after an item leaves a group a new one in its place is a refill (seconds).
pub const REFILL_WITHIN: f32 = 0.5;
/// Refills in a match before they're said.
pub const REFILL_TOLD_AT: u32 = 3;

fn is(object: usize, class: &'static str) -> bool {
    let Some(i) = rs::name_index(class) else { return false };
    read_u32(object + 0x24).is_some_and(|c| c != 0 && rs::made_from(c as usize, rs::pack(i, 0)))
}

fn pointer(at: usize) -> Option<usize> {
    read_u32(at).filter(|p| *p >= 0x10000).map(|p| p as usize)
}

// ---------------------------------------------------------------- health

/// The own health system's (current, after the last hit, time since it): when it's one.
pub fn health(pawn: usize) -> Option<(f32, f32, f32)> {
    let hs = pointer(pawn + 0x4DC).filter(|hs| is(*hs, "HealthSystem"))?;
    let f = |at: usize| read::<f32>(hs + at).filter(|v| v.is_finite());
    Some((f(0x6C)?, f(0x74)?, f(0x70)?))
}

/// How long health may stay above a hit's with the regen timer not yet run before that counts
/// as one more hit held (seconds, wall clock).
pub const STUCK_FOR: f32 = 2.0;

#[derive(Default)]
pub struct HealthWatch {
    last_timer: f32,
    last_after: Option<f32>,
    /// Health at the last sample, and before this hit (the sample before it was seen).
    last_current: Option<f32>,
    before: Option<f32>,
    /// Since when health has been back above the last hit's with the timer not run.
    stuck_since: Option<f32>,
    /// This hit was already judged.
    judged: bool,
    held: u32,
    said: bool,
}

impl HealthWatch {
    /// A sample without the stuck-timer rule (the tests' hits).
    #[cfg(test)]
    pub fn sample(&mut self, current: f32, after_hit: f32, since_hit: f32) -> Option<u32> {
        self.sample_at(0.0, current, after_hit, since_hit, true)
    }

    /// A sample at `now` (seconds). A freeze that holds health at max keeps the regen timer
    /// from running (it runs only below max), so after the first hit it stays at 0 and a later
    /// hit doesn't set it back (the gamebox, 2 Dec): health above the hit's with the timer not
    /// run, for [`STUCK_FOR`], is one more hit held, again every [`STUCK_FOR`]. In play health
    /// only rises seconds after the timer starts, so that never lasts; not in co-op (`coop`),
    /// where a revive raises it.
    pub fn sample_at(&mut self, now: f32, current: f32, after_hit: f32, since_hit: f32, coop: bool) -> Option<u32> {
        // A new hit: the timer went back, or the hit left another value. The health before it is
        // the last sample's.
        if since_hit < self.last_timer || self.last_after.is_some_and(|a| (a - after_hit).abs() > 0.5) {
            self.judged = false;
            self.before = self.last_current;
        }
        self.last_timer = since_hit;
        self.last_after = Some(after_hit);
        self.last_current = Some(current);
        // The whole hit put back (hooks_config::fair_play::health_hit_undone): 0.5.8 counted any
        // rise of over a point, and the game's own small rises after hits were reported.
        let raised = self.before.is_some_and(|before| hooks_config::fair_play::health_hit_undone(before, after_hit, current));
        let fresh = (0.0..=HIT_FRESH).contains(&since_hit);
        if !coop && raised && fresh {
            let since = *self.stuck_since.get_or_insert(now);
            if now - since >= STUCK_FOR {
                self.stuck_since = Some(now);
                self.judged = false;
            }
        } else {
            self.stuck_since = None;
        }
        if self.judged || !fresh {
            return None;
        }
        self.judged = true;
        if raised {
            self.held += 1;
            if self.held >= HEALTH_TOLD_AT && !self.said {
                self.said = true;
                return Some(self.held);
            }
        }
        None
    }
}

// ---------------------------------------------------------------- execute meter

/// The own execute meter: (level, ready at, executing, consuming): when it's one.
pub fn execute(pawn: usize) -> Option<(f32, f32, bool, bool)> {
    let manager = pointer(pawn + 0x140C).filter(|m| is(*m, "EPLMarkManager"))?;
    let gauge = pointer(manager + 0x170).filter(|g| is(*g, "EPLExecuteGauge"))?;
    let level = read::<f32>(gauge + 0x2C).filter(|v| v.is_finite() && (-0.01..=1.01).contains(v))?;
    let ready = read::<f32>(gauge + 0x30).filter(|v| v.is_finite() && (0.0..=1.0).contains(v))?;
    let executing = read_u32(manager + 0x34)? & 0x800 != 0;
    let consuming = read_u32(manager + 0xB0)? & 0x800 != 0;
    Some((level, ready, executing, consuming))
}

#[derive(Default)]
pub struct ExecuteWatch {
    executing: bool,
    consuming_seen: bool,
    /// A consuming execute started at this time, with the meter not yet seen below ready.
    watching: Option<f32>,
    held: u32,
    said: bool,
}

impl ExecuteWatch {
    /// A sample at `now` (seconds); Some(executes) when the meter held through them is to be told.
    pub fn sample(&mut self, now: f32, level: f32, ready: f32, executing: bool, consuming: bool) -> Option<u32> {
        let started = executing && !self.executing;
        self.executing = executing;
        if started {
            // The consume flag is cleared as the cycle starts: the one seen before it counts.
            if self.consuming_seen || consuming {
                self.watching = Some(now);
            }
            self.consuming_seen = false;
        } else if consuming {
            self.consuming_seen = true;
        }
        if let Some(at) = self.watching {
            if level < ready {
                self.watching = None;
            } else if now - at >= CONSUME_WITHIN {
                self.watching = None;
                self.held += 1;
                if self.held >= EXECUTE_TOLD_AT && !self.said {
                    self.said = true;
                    return Some(self.held);
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------- gadgets

/// The own inventories' groups: for each, its items (object addresses), in a list per group.
pub fn gadgets(pawn: usize) -> Option<Vec<Vec<usize>>> {
    let mut groups = Vec::new();
    let mut any = false;
    for at in [0x1410, 0x1414] {
        let Some(inventory) = pointer(pawn + at) else { continue };
        if !is(inventory, "PlayerInventory") {
            continue;
        }
        any = true;
        let list = pointer(inventory + 0x38)?;
        let count = read_u32(inventory + 0x3C).filter(|c| *c <= 32)?;
        for g in 0..count as usize {
            let group = pointer(list + g * 4)?;
            if !is(group, "PlayerInventoryGroupSpace") {
                return None;
            }
            let n = read_u32(group + 0x30).filter(|n| *n <= 64)?;
            let items = if n == 0 {
                Vec::new()
            } else {
                (0..n as usize).map(|i| pointer(pointer(group + 0x2C)? + i * 4)).collect::<Option<Vec<_>>>()?
            };
            groups.push(items);
        }
    }
    any.then_some(groups)
}

/// What the gadget watch saw.
#[derive(Debug, PartialEq, Eq)]
pub enum GadgetsSeen {
    Nothing,
    /// Refills (an item out, a new one in at once), this many in the match.
    Refilled(u32),
    /// The same item twice in a group.
    Doubled,
}

#[derive(Default)]
pub struct GadgetWatch {
    /// The items held last time.
    held: HashSet<usize>,
    /// Every item seen held this match.
    seen: HashSet<usize>,
    /// Items gone, and when: (item, class, time).
    gone: Vec<(usize, u32, f32)>,
    refills: u32,
    said_refills: bool,
    said_doubled: bool,
}

impl GadgetWatch {
    /// A sample at `now`: the groups' items and each item's class (`class_of`).
    pub fn sample(&mut self, now: f32, groups: &[Vec<usize>], class_of: &dyn Fn(usize) -> u32) -> GadgetsSeen {
        let doubled = groups.iter().any(|g| g.iter().collect::<HashSet<_>>().len() != g.len());
        let now_held: HashSet<usize> = groups.iter().flatten().copied().collect();
        let first = self.held.is_empty() && self.seen.is_empty();
        // Gone since last time.
        for item in self.held.difference(&now_held) {
            self.gone.push((*item, class_of(*item), now));
        }
        self.gone.retain(|(_, _, at)| now - at <= REFILL_WITHIN);
        // New, never seen this match: one of a class that just went is a refill.
        if !first {
            let new: Vec<usize> = now_held.iter().filter(|i| !self.seen.contains(*i)).copied().collect();
            for item in new {
                let class = class_of(item);
                if let Some(k) = self.gone.iter().position(|(_, c, _)| *c == class && class != 0) {
                    self.gone.remove(k);
                    self.refills += 1;
                }
            }
        }
        self.seen.extend(now_held.iter().copied());
        self.held = now_held;
        if doubled && !self.said_doubled {
            self.said_doubled = true;
            return GadgetsSeen::Doubled;
        }
        if self.refills >= REFILL_TOLD_AT && !self.said_refills {
            self.said_refills = true;
            return GadgetsSeen::Refilled(self.refills);
        }
        GadgetsSeen::Nothing
    }
}

/// An item's class (its UObject class pointer), for the gadget watch.
pub fn class_of(item: usize) -> u32 {
    read_u32(item + 0x24).unwrap_or(0)
}

/// Every watch, reset each match.
#[derive(Default)]
pub struct HeldValues {
    pub health: HealthWatch,
    pub execute: ExecuteWatch,
    pub gadgets: GadgetWatch,
}

impl HeldValues {
    /// A sample of the own character `pawn` at `now`: what's to be told, as (check detail) lines.
    pub fn sample(&mut self, now: f32, pawn: usize, coop: bool) -> Vec<String> {
        let mut out = Vec::new();
        if let Some((current, after_hit, since_hit)) = health(pawn) {
            if let Some(n) = self.health.sample_at(now, current, after_hit, since_hit, coop) {
                // "from": the server tells these from 0.5.8's, which counted any rise.
                let before = self.health.before.unwrap_or(current);
                out.push(format!(
                    "health put back up right after a hit, {n} times this match (now {current:.0}, the hit left {after_hit:.0} from {before:.0})"
                ));
            }
        }
        if let Some((level, ready, executing, consuming)) = execute(pawn) {
            if let Some(n) = self.execute.sample(now, level, ready, executing, consuming) {
                out.push(format!(
                    "execute meter still full after {n} executes that use it up this match (at {level:.2}, ready at {ready:.2})"
                ));
            }
        }
        if let Some(groups) = gadgets(pawn) {
            match self.gadgets.sample(now, &groups, &class_of) {
                // Not reported: on the gamebox (2 Dec) an honest merc who threw nothing was seen
                // "refilled" 4 times, so the game replaces its items' objects itself. Logged only.
                GadgetsSeen::Refilled(n) => {
                    tracing::info!("Character switches: gadget items replaced by new ones of the same kind {n} times this match (not reported: the game does it too)")
                }
                GadgetsSeen::Doubled => out.push(String::from("a gadget group lists the same item twice (its count written over)")),
                GadgetsSeen::Nothing => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_that_follows_hits_is_fine_and_held_health_is_said() {
        let mut w = HealthWatch::default();
        // Hits: the timer resets, health stays the hit's; regen later raises it.
        for hit in 0..10 {
            let after = 100.0 - hit as f32 * 5.0;
            assert_eq!(w.sample(after, after, 0.05), None);
            assert_eq!(w.sample(after, after, 0.3), None);
            assert_eq!(w.sample(after + 20.0, after, 4.0), None, "regen seconds later");
        }
        // Held: each hit puts it straight back to 100.
        let mut w = HealthWatch::default();
        let mut told = None;
        for hit in 0..5 {
            let after = 100.0 - (hit + 1) as f32 * 10.0;
            w.sample(100.0, after, 3.0);
            if let Some(n) = w.sample(100.0, after, 0.1) {
                told = Some(n);
            }
        }
        assert_eq!(told, Some(HEALTH_TOLD_AT));
    }

    #[test]
    fn health_frozen_at_max_with_the_timer_stuck_is_said_and_regen_is_not() {
        // A freeze: one hit, health straight back to max, the timer never runs.
        let mut w = HealthWatch::default();
        let mut told = None;
        w.sample_at(0.0, 90.0, 90.0, 0.0, false);
        for k in 1..100 {
            let t = k as f32 * 0.1;
            if let Some(n) = w.sample_at(t, 90.0, 60.0, 0.0, false) {
                told = Some((n, t));
            }
        }
        let (n, t) = told.expect("told");
        assert_eq!(n, HEALTH_TOLD_AT);
        assert!(t >= 2.0 * STUCK_FOR, "{t}");
        // Play: hit, the timer runs, regen raises health seconds later.
        let mut w = HealthWatch::default();
        let mut timer = 10.0;
        let mut current = 90.0f32;
        let mut after = 90.0f32;
        for k in 0..600 {
            let t = k as f32 * 0.1;
            if k % 100 == 0 {
                current -= 30.0;
                after = current;
                timer = 0.0;
            }
            timer += 0.1;
            if timer > 3.0 {
                current = (current + 1.0).min(90.0);
            }
            assert_eq!(w.sample_at(t, current, after, timer, false), None, "at {t}");
        }
        // Co-op: not counted while stuck.
        let mut w = HealthWatch::default();
        for k in 0..100 {
            assert_eq!(w.sample_at(k as f32 * 0.1, 90.0, 60.0, 0.0, true), None);
        }
    }

    #[test]
    fn one_hit_is_judged_once() {
        let mut w = HealthWatch::default();
        w.sample(100.0, 100.0, 2.0);
        // Put back right after one hit: counted once however often it's sampled.
        for t in [0.05, 0.1, 0.2, 0.3, 0.4] {
            w.sample(100.0, 50.0, t);
        }
        assert_eq!(w.held, 1);
    }

    #[test]
    fn small_rises_right_after_hits_are_not_held() {
        // 0.5.8's reports (co-op, 4-5 Dec): a hit, then a point or a few back within half a
        // second, again and again ("now 35, the hit left 34"; "now 994, the hit left 992").
        for (before, left, now) in [(40.0, 34.0, 35.0), (1000.0, 992.0, 994.0), (400.0, 349.0, 356.0), (20.0, 6.0, 8.0)] {
            let mut w = HealthWatch::default();
            for k in 0..10 {
                let t = k as f32 * 10.0;
                assert_eq!(w.sample_at(t, before, before, 5.0, true), None);
                assert_eq!(w.sample_at(t + 0.1, now, left, 0.05, true), None, "{before} -> {left}, now {now}");
                assert_eq!(w.sample_at(t + 0.2, now, left, 0.15, true), None);
            }
            assert_eq!(w.held, 0);
        }
        // Downed in co-op (below 0), then a revive: not held.
        let mut w = HealthWatch::default();
        for k in 0..10 {
            let t = k as f32 * 10.0;
            w.sample_at(t, 100.0, 100.0, 5.0, true);
            w.sample_at(t + 0.1, -800.0, -822.0, 0.1, true);
        }
        assert_eq!(w.held, 0);
    }

    #[test]
    fn an_execute_that_empties_the_meter_is_fine() {
        let mut w = ExecuteWatch::default();
        for round in 0..5 {
            let t = round as f32 * 10.0;
            assert_eq!(w.sample(t, 1.0, 1.0, false, true), None);
            assert_eq!(w.sample(t + 0.1, 0.0, 1.0, true, false), None);
            assert_eq!(w.sample(t + 2.0, 0.0, 1.0, false, false), None);
        }
        assert_eq!(w.held, 0);
    }

    #[test]
    fn a_meter_held_through_executes_is_said_and_a_free_one_isnt() {
        let mut w = ExecuteWatch::default();
        let mut told = None;
        for round in 0..3 {
            let t = round as f32 * 10.0;
            w.sample(t, 1.0, 1.0, false, true);
            for k in 1..15 {
                if let Some(n) = w.sample(t + k as f32 * 0.1, 1.0, 1.0, k < 10, false) {
                    told = Some(n);
                }
            }
        }
        assert_eq!(told, Some(EXECUTE_TOLD_AT));
        // A scripted execute (no consume flag) that leaves it full isn't counted.
        let mut w = ExecuteWatch::default();
        for round in 0..3 {
            let t = round as f32 * 10.0;
            w.sample(t, 1.0, 1.0, false, false);
            for k in 1..15 {
                w.sample(t + k as f32 * 0.1, 1.0, 1.0, k < 10, false);
            }
        }
        assert_eq!(w.held, 0);
    }

    #[test]
    fn throwing_gadgets_is_fine_and_refills_are_said() {
        let class = |i: usize| if i >= 100 { 7 } else { 0 };
        // Three cameras, thrown one by one.
        let mut w = GadgetWatch::default();
        let mut cams = vec![101, 102, 103];
        assert_eq!(w.sample(0.0, &[cams.clone()], &class), GadgetsSeen::Nothing);
        for t in 1..=3 {
            cams.pop();
            assert_eq!(w.sample(t as f32, &[cams.clone()], &class), GadgetsSeen::Nothing);
        }
        assert_eq!(w.refills, 0);
        // Refilled at once each time.
        let mut w = GadgetWatch::default();
        let mut cams = vec![101, 102];
        w.sample(0.0, &[cams.clone()], &class);
        let mut told = None;
        for k in 0..4 {
            let t = 1.0 + k as f32;
            cams.pop();
            w.sample(t, &[cams.clone()], &class);
            cams.push(200 + k);
            if let GadgetsSeen::Refilled(n) = w.sample(t + 0.1, &[cams.clone()], &class) {
                told = Some(n);
            }
        }
        assert_eq!(told, Some(REFILL_TOLD_AT));
    }

    #[test]
    fn a_resupply_later_or_a_doubled_item() {
        let class = |_| 7u32;
        let mut w = GadgetWatch::default();
        w.sample(0.0, &[vec![1, 2]], &class);
        w.sample(1.0, &[vec![1]], &class);
        // Restocked 30 s later (an ammo crate): not a refill.
        assert_eq!(w.sample(31.0, &[vec![1, 3]], &class), GadgetsSeen::Nothing);
        assert_eq!(w.refills, 0);
        assert_eq!(w.sample(32.0, &[vec![1, 1]], &class), GadgetsSeen::Doubled);
    }
}
