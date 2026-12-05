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

#[cfg(test)]
mod tests {
    use super::*;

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
}
