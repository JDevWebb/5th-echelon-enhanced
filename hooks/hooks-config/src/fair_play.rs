//! The add-on's fair-play rules that need no game, kept here so they're tested on any system
//! (the add-on's own tests run on Windows only).

/// W2: the cheat switches on the player's own weapons, with what each weapon had on when it was
/// first seen this match, so a switch turned on later says so.
///
/// Only the own character's weapons: 0.5.8 read every character's, and in the first two days
/// (4-5 Dec 2026, 145 reports) every report was `m_bUnlimitedAmmo` on one weapon that was not
/// the reporter's. In Spies vs Mercs it was a merc's gun (HoneyBadger, U100, HKMG4) that 7 of 8
/// or 10 of 11 players in one match reported within a minute; in co-op a sidearm, in the guest's
/// game. Never from the match's host. A cheat changes the cheater's own game, so another
/// character's switches say nothing about the player.
#[derive(Debug, Default)]
pub struct OwnWeaponSwitches {
    /// Each own weapon (its object) and the switches it had on when first seen.
    first: Vec<(usize, Vec<&'static str>)>,
}

/// The most own weapons remembered in a match (a respawn gives new objects).
const MOST_OWN_WEAPONS: usize = 32;

impl OwnWeaponSwitches {
    /// Nothing seen yet (for a static).
    pub const fn new() -> Self {
        Self { first: Vec::new() }
    }

    /// A new match: nothing seen.
    pub fn reset(&mut self) {
        self.first.clear();
    }

    /// The switches `on` now on own weapon `weapon`, each with whether it was off when the
    /// weapon was first seen (turned on during the match).
    pub fn judge(&mut self, weapon: usize, on: &[&'static str]) -> Vec<(&'static str, bool)> {
        let first = match self.first.iter().position(|(w, _)| *w == weapon) {
            Some(i) => &self.first[i].1,
            None => {
                if self.first.len() >= MOST_OWN_WEAPONS {
                    self.first.remove(0);
                }
                self.first.push((weapon, on.to_vec()));
                &self.first[self.first.len() - 1].1
            }
        };
        on.iter().map(|s| (*s, !first.contains(s))).collect()
    }
}

/// How W2's finding reads: "own weapon with a cheat switch on: m_bUnlimitedAmmo (ADV_Spy_SMG_UMP45,
/// turned on during the match)". `found` is (switch, the weapon's name, turned on during the
/// match). Not the 0.5.8 wording ("live weapons with a cheat switch on: …"), so the server can
/// tell the two apart.
pub fn own_switches_note(found: &[(&str, String, bool)]) -> String {
    let parts: Vec<String> = found
        .iter()
        .map(|(switch, weapon, turned)| format!("{switch} ({weapon}{})", if *turned { ", turned on during the match" } else { "" }))
        .collect();
    format!("own weapon with a cheat switch on: {}", parts.join(", "))
}

/// Held health (0.5.8's `held` check): the smallest hit judged, as a share of the health before
/// it, and in points.
pub const HELD_HIT_SHARE: f32 = 0.1;
pub const HELD_HIT_POINTS: f32 = 5.0;
/// How much of the hit must be back, right after it, for it to have been undone.
pub const HELD_BACK_SHARE: f32 = 0.9;

/// Whether a hit from `before` that left `after_hit` was undone, with health at `current` right
/// after it (within the add-on's `HIT_FRESH`): a tool holding health puts the whole hit back at
/// once, while the game's own small rises don't.
///
/// 0.5.8 counted any rise of more than a point. Its first two days (4-5 Dec 2026) had 24 reports
/// from 14 players, all in co-op, every one a rise of 1 to 8 points (31 from far below 0), e.g.
/// "now 35, the hit left 34", "now 994, the hit left 992", "now -800, the hit left -822": the
/// game's own, not a hit undone. So: the character still standing after the hit (health below 0
/// is co-op's downed state, which revives raise), a hit of at least [`HELD_HIT_SHARE`] of the
/// health before it (and [`HELD_HIT_POINTS`]), and at least [`HELD_BACK_SHARE`] of it back.
pub fn health_hit_undone(before: f32, after_hit: f32, current: f32) -> bool {
    let hit = before - after_hit;
    after_hit > 0.0 && hit >= HELD_HIT_POINTS.max(HELD_HIT_SHARE * before) && current - after_hit >= HELD_BACK_SHARE * hit
}

/// Whether a rise from `after_hit` to `current` right after a hit could be a hit undone under
/// [`health_hit_undone`], whatever the health before it: for 0.5.8's reports, which don't say it.
pub fn health_rise_could_be_undone(after_hit: f32, current: f32) -> bool {
    // The smallest hit judged from just above `after_hit`, and the least of it back.
    after_hit > 0.0 && current - after_hit >= HELD_BACK_SHARE * HELD_HIT_POINTS.max(HELD_HIT_SHARE * after_hit)
}

/// Web browsers' process file names, lowercased: a window of theirs is a page or a tab, so its
/// title naming a trainer is a search or a download page, not one running (the tool scan; 0.5.8:
/// "splinter cell trainer - Recherche Google — Mozilla Firefox").
const BROWSERS: [&str; 16] = [
    "firefox.exe",
    "chrome.exe",
    "msedge.exe",
    "msedgewebview2.exe",
    "steamwebhelper.exe",
    "chromium.exe",
    "arc.exe",
    "zen.exe",
    "iexplore.exe",
    "opera.exe",
    "opera_gx.exe",
    "brave.exe",
    "vivaldi.exe",
    "waterfox.exe",
    "librewolf.exe",
    "floorp.exe",
];

/// Whether a process's file name (any case, a path's last part) is a web browser's.
pub fn browser_process(file: &str) -> bool {
    let file = file.rsplit(['\\', '/']).next().unwrap_or(file).trim().to_lowercase();
    BROWSERS.contains(&file.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsers_are_known_by_their_file_names() {
        for b in [
            "firefox.exe",
            "Chrome.exe",
            "C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe",
            "opera_gx.exe",
            "brave.exe",
            "steamwebhelper.exe",
            "chromium.exe",
            "arc.exe",
            "zen.exe",
        ] {
            assert!(browser_process(b), "{b}");
        }
        for p in [
            "WeMod.exe",
            "cheatengine-x86_64.exe",
            "Splinter Cell Blacklist Trainer.exe",
            "explorer.exe",
            "Discord.exe",
            "",
        ] {
            assert!(!browser_process(p), "{p}");
        }
    }

    #[test]
    fn a_switch_on_an_own_weapon_says_whether_it_was_on_from_the_start() {
        let mut w = OwnWeaponSwitches::default();
        // On from the first sight.
        assert_eq!(w.judge(0x1000, &["m_bUnlimitedAmmo"]), vec![("m_bUnlimitedAmmo", false)]);
        // Another weapon, clean at first; a switch turned on later is said so.
        assert_eq!(w.judge(0x2000, &[]), vec![]);
        assert_eq!(w.judge(0x2000, &["m_bNoReloadNecessary"]), vec![("m_bNoReloadNecessary", true)]);
        // The first weapon's own switch stays "from the start"; a second one is new.
        assert_eq!(
            w.judge(0x1000, &["m_bUnlimitedAmmo", "m_bDisableSpread"]),
            vec![("m_bUnlimitedAmmo", false), ("m_bDisableSpread", true)]
        );
        // A new match forgets them.
        w.reset();
        assert_eq!(w.judge(0x2000, &["m_bNoReloadNecessary"]), vec![("m_bNoReloadNecessary", false)]);
    }

    #[test]
    fn the_note_is_not_the_old_wording() {
        let note = own_switches_note(&[
            ("m_bUnlimitedAmmo", "ADV_Spy_SMG_UMP45".into(), true),
            ("m_bDisableSpread", "ADV_Spy_SMG_UMP45".into(), false),
        ]);
        assert_eq!(
            note,
            "own weapon with a cheat switch on: m_bUnlimitedAmmo (ADV_Spy_SMG_UMP45, turned on during the match), m_bDisableSpread (ADV_Spy_SMG_UMP45)"
        );
        assert!(!note.starts_with("live weapons"));
    }

    #[test]
    fn health_the_game_raises_a_little_after_a_hit_is_not_held() {
        // 0.5.8's reports (4-5 Dec), "now X, the hit left Y", with any health before the hit
        // that makes it a real hit: a rise of a few points never undoes it.
        let seen: [(f32, f32); 14] = [
            (35.0, 34.0),
            (994.0, 992.0),
            (977.0, 969.0),
            (356.0, 349.0),
            (8.0, 6.0),
            (18.0, 15.0),
            (11.0, 9.0),
            (2.0, 1.0),
            (210.0, 207.0),
            (1139.0, 1136.0),
            (-800.0, -822.0),
            (-622.0, -645.0),
            (-2125.0, -2156.0),
            (26.0, 24.0),
        ];
        for (now, left) in seen {
            for before in [left + 5.0, left * 1.2, left * 2.0, left + 100.0, 1000.0, 2000.0] {
                assert!(!health_hit_undone(before, left, now), "{before} -> {left}, now {now}");
            }
        }
    }

    #[test]
    fn a_hit_put_straight_back_is_held() {
        // A freeze at full health: hit to 60, back to 90 at once.
        assert!(health_hit_undone(90.0, 60.0, 90.0));
        // Co-op's larger scale.
        assert!(health_hit_undone(1000.0, 700.0, 1000.0));
        assert!(health_hit_undone(1000.0, 700.0, 980.0));
        // Half of it back is not a freeze.
        assert!(!health_hit_undone(1000.0, 700.0, 850.0));
        // A scratch (under a tenth of the health) isn't judged.
        assert!(!health_hit_undone(1000.0, 950.0, 1000.0));
        // Downed (below 0) isn't judged: a revive raises it.
        assert!(!health_hit_undone(100.0, -20.0, 100.0));
    }

    #[test]
    fn a_rise_0_5_8_reported_could_be_undone_only_when_large_enough() {
        // Every one of 0.5.8's first reports: no.
        for (now, left) in [(35.0, 34.0), (994.0, 992.0), (977.0, 969.0), (356.0, 349.0), (8.0, 6.0), (18.0, 15.0), (-800.0, -822.0)] {
            assert!(!health_rise_could_be_undone(left, now), "{left} -> {now}");
        }
        // A freeze: yes.
        assert!(health_rise_could_be_undone(60.0, 90.0));
        assert!(health_rise_could_be_undone(700.0, 1000.0));
        // Anything the new rule counts, the old wording's check lets through.
        for before in [20.0f32, 90.0, 400.0, 1000.0, 3000.0] {
            for share in [0.1f32, 0.3, 0.9] {
                let left = before * (1.0 - share);
                for back in [0.9f32, 1.0] {
                    let now = left + back * (before - left);
                    if health_hit_undone(before, left, now) {
                        assert!(health_rise_could_be_undone(left, now), "{before} {left} {now}");
                    }
                }
            }
        }
    }
}
