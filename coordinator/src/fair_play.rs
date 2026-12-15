//! Fair-play reports that aren't evidence (0.5.9; older add-ons' too, see [`noise`] and
//! [`noise_at`]): kept and shown, but not counted against the
//! player (the player's Fair play pill, the home page's meters, the Sessions page's warnings).
//! Read from what's stored, so reports already in the database are judged the same way as new
//! ones, and nothing is deleted.

use serde_json::Value;

/// 0.5.8's weapon check (W2) read every character's weapons, in this wording.
const OLD_WEAPON_NOTE: &str = "live weapons with a cheat switch on: ";

/// When 0.5.6 reached players (26 Nov 2026, 02:00 UTC; its first runs at 02:27): from then on the
/// add-on doesn't read co-op's own character states in co-op (FN). The last report of only those
/// states came at 01:42.
const COOP_STATES_READ_UNTIL: i64 = 1_795_658_400;

/// Co-op's own character states (a downed or reviving player, a cutscene), which add-ons before
/// 0.5.6 reported in co-op too.
const COOP_STATES: [&str; 4] = ["m_bStateInvisible", "m_bStateUnhittable", "m_bGodModeOverride", "m_bOverrideHealthTuning"];

/// The words of a code report from add-ons before 0.5.7 about the changes found at the first
/// look, against the file: mods and tools loaded with the game, told as `mods` since 0.5.7.
const START_SET_WORDS: &str = " to the game's code since the game started ";

/// The name check's self-report: the add-on taking another room member's character for its own
/// player's.
const OWN_NAME_WORDS: &str = "this game shows its player to the others as ";

/// Why a `fair_play` event's `detail` (check, detail, value, wine) isn't evidence, when it isn't,
/// whenever it was stored. [`noise_at`] adds the ones that depend on when.
pub fn noise(detail: &Value) -> Option<&'static str> {
    let text = detail["detail"].as_str().unwrap_or("");
    match detail["check"].as_str().unwrap_or("") {
        "weapon" if old_weapon_report_is_noise(text) => {
            Some("another character's gun: 0.5.8's weapon check read every character's, and the game marks a gun unlimited in other players' games (fixed in 0.5.9)")
        }
        "weapon" if names_no_weapon(text) => Some("no weapon named: add-ons before 0.5.8 read switches on objects that aren't weapons (Package, None, a property)"),
        "held" if old_health_report_is_noise(text) => Some("the game's own small rise after a hit, or the downed state (0.5.8's health check counted any rise; fixed in 0.5.9)"),
        "code" if text.contains(START_SET_WORDS) => Some("mods and tools loaded with the game, found at its start (told as mods since 0.5.7)"),
        "name" if text.starts_with(OWN_NAME_WORDS) => {
            Some("another player's name: the add-on can take another room member's character for its own (every such report since 0.5.7 named someone in the same room)")
        }
        _ => None,
    }
}

/// [`noise`], for a report stored at `at` (Unix seconds): also co-op's own character states
/// reported by add-ons before 0.5.6.
pub fn noise_at(detail: &Value, at: i64) -> Option<&'static str> {
    noise(detail).or_else(|| {
        (detail["check"] == "pawn" && at < COOP_STATES_READ_UNTIL && only_coop_states(detail["detail"].as_str().unwrap_or("")))
            .then_some("co-op's own states (downed, reviving, a cutscene): add-ons before 0.5.6 read them in co-op too")
    })
}

/// "own character: m_bStateInvisible, m_bStateUnhittable": only [`COOP_STATES`].
fn only_coop_states(text: &str) -> bool {
    let Some(list) = text.strip_prefix("own character: ") else { return false };
    let names: Vec<&str> = list.split(", ").map(str::trim).collect();
    !names.is_empty() && names.iter().all(|n| COOP_STATES.contains(n))
}

/// Whether `name` looks like a weapon's archetype, as the reports have them (ADV_Merc_LMG_U100,
/// Pistol_USP45, Crossbow_1H_DLC).
fn weapon_like(name: &str) -> bool {
    const PREFIXES: [&str; 9] = ["ADV_", "Pistol_", "Crossbow", "Shotgun", "SMG_", "Rifle", "Sniper", "LMG_", "Assault"];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

/// A report in the wording before 0.5.9 ("live weapons with a cheat switch on: ...") that names
/// no weapon: no names at all ("on 1 weapon", 0.5.5's), or only objects that aren't weapons
/// ("(Package)", "(None)", "(ByteProperty)", "(SK_ADV_Spy_AGS_l3d_31)", 0.5.6's).
fn names_no_weapon(text: &str) -> bool {
    let Some(parts) = text.strip_prefix(OLD_WEAPON_NOTE) else { return false };
    let named: Vec<&str> = parts
        .split('(')
        .skip(1)
        .filter_map(|p| p.split_once(')').map(|(inside, _)| inside))
        .flat_map(|inside| inside.split(", "))
        .map(str::trim)
        .collect();
    !named.iter().any(|n| weapon_like(n))
}

/// 0.5.8's weapon report naming only `m_bUnlimitedAmmo`: "live weapons with a cheat switch on:
/// m_bUnlimitedAmmo on 1 weapon (ADV_Merc_Assault_HoneyBadger)". Its first two days (4-5 Dec 2026,
/// 145 reports) were all of these, the same gun from most players of a match: someone else's. A
/// report naming another switch still counts.
fn old_weapon_report_is_noise(text: &str) -> bool {
    let Some(parts) = text.strip_prefix(OLD_WEAPON_NOTE) else { return false };
    // "SWITCH on N weapon(s) (A, B), SWITCH on …": each part starts with its switch. Split only
    // on commas outside the weapon list's parentheses, so "(A, B)" doesn't split a clause and a
    // clause without a weapon list still ends at the next switch (0.5.9).
    let mut switches: Vec<&str> = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (i, c) in parts.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                if let Some(switch) = parts[start..i].split_whitespace().next() {
                    switches.push(switch);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    if let Some(switch) = parts[start..].split_whitespace().next() {
        switches.push(switch);
    }
    !switches.is_empty() && switches.iter().all(|s| *s == "m_bUnlimitedAmmo")
}

/// 0.5.8's held-health report, "health put back up right after a hit, 3 times this match (now 35,
/// the hit left 34)", whose rise couldn't be a hit undone whatever the health before it
/// (hooks_config::fair_play::health_rise_could_be_undone). 0.5.9's say where health was before
/// the hit ("… left 60 from 90") and are sent only for a hit undone.
fn old_health_report_is_noise(text: &str) -> bool {
    if !text.starts_with("health put back up") {
        return false;
    }
    let Some((_, numbers)) = text.rsplit_once("(now ") else { return false };
    let Some((now, rest)) = numbers.split_once(", the hit left ") else { return false };
    let Some(left) = rest.strip_suffix(')') else { return false };
    if left.contains(" from ") {
        return false;
    }
    match (now.trim().parse::<f32>(), left.trim().parse::<f32>()) {
        (Ok(now), Ok(left)) => !hooks_config::fair_play::health_rise_could_be_undone(left, now),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fp(check: &str, detail: &str) -> Value {
        json!({ "check": check, "detail": detail, "value": 1.0, "wine": false })
    }

    #[test]
    fn the_weapon_reports_0_5_8_sent_are_noise() {
        // Every kind seen on 4-5 Dec 2026.
        for gun in [
            "1 weapon (ADV_Merc_Assault_HoneyBadger)",
            "2 weapons (ADV_Merc_Assault_HoneyBadger)",
            "1 weapon (Pistol_Proto)",
            "1 weapon (ADV_Merc_LMG_U100)",
            "1 weapon (ADV_Merc_LMG_HKMG4)",
            "1 weapon (Pistol_USP45)",
            "1 weapon (Pistol_PX4)",
            "1 weapon (Pistol_F40)",
            "1 weapon (Pistol_CZ75)",
            "1 weapon (Crossbow_1H_DLC)",
            "1 weapon (Pistol_5-7)",
        ] {
            let d = fp("weapon", &format!("live weapons with a cheat switch on: m_bUnlimitedAmmo on {gun}"));
            assert!(noise(&d).is_some(), "{gun}");
        }
        // Another switch beside it still counts, and so does 0.5.9's own-weapon report.
        assert_eq!(
            noise(&fp(
                "weapon",
                "live weapons with a cheat switch on: m_bNoReloadNecessary on 1 weapon (ADV_Spy_SMG_UMP45), m_bUnlimitedAmmo on 1 weapon (ADV_Merc_LMG_U100)"
            )),
            None
        );
        // A clause without a weapon list still ends at the next switch, not at the final `)`.
        assert_eq!(
            noise(&fp(
                "weapon",
                "live weapons with a cheat switch on: m_bUnlimitedAmmo on 1 weapon, m_bNoReloadNecessary on 1 weapon (ADV_Spy_SMG_UMP45)"
            )),
            None
        );
        // A weapon list with several names (a comma inside its parentheses) is still one clause.
        assert!(noise(&fp(
            "weapon",
            "live weapons with a cheat switch on: m_bUnlimitedAmmo on 2 weapons (ADV_Merc_LMG_U100, Pistol_USP45)"
        ))
        .is_some());
        assert_eq!(
            noise(&fp(
                "weapon",
                "own weapon with a cheat switch on: m_bUnlimitedAmmo (ADV_Merc_Assault_HoneyBadger, turned on during the match)"
            )),
            None
        );
    }

    #[test]
    fn weapon_reports_naming_no_weapon_are_noise() {
        for text in [
            "m_bUnlimitedAmmo on 2 weapons",
            "m_bNoReloadNecessary on 1 weapon, m_bUnlimitedAmmo on 1 weapon",
            "m_bNoReloadNecessary on 1 weapon",
            "m_bNoReloadNecessary on 2 weapons (Package), m_bUnlimitedAmmo on 2 weapons (Package)",
            "m_bNoReloadNecessary on 2 weapons (None), m_bUnlimitedAmmo on 2 weapons (None)",
            "m_bUnlimitedAmmo on 1 weapon (ByteProperty)",
            "m_bUnlimitedAmmo on 1 weapon (LocID_CITEM_SPGlovesSuitE_2697)",
            "m_bUnlimitedAmmo on 1 weapon (SK_ADV_Spy_AGS_l3d_31)",
            "m_bNoReloadNecessary on 1 weapon (HUB_Floor)",
        ] {
            assert!(noise(&fp("weapon", &format!("live weapons with a cheat switch on: {text}"))).is_some(), "{text}");
        }
        // A weapon named beside another switch still counts, as does 0.5.9's wording.
        for text in [
            "live weapons with a cheat switch on: m_bNoReloadNecessary on 1 weapon (ADV_Spy_SMG_UMP45)",
            "live weapons with a cheat switch on: m_bNoReloadNecessary on 2 weapons (Package, Pistol_USP45)",
            "own weapon with a cheat switch on: m_bNoReloadNecessary (Package)",
        ] {
            assert_eq!(noise(&fp("weapon", text)), None, "{text}");
        }
    }

    #[test]
    fn code_found_at_the_start_by_old_add_ons_is_noise_and_changes_while_running_are_not() {
        let start = "48 changes (set a3ded44b) to the game's code since the game started not made by 5th Echelon or Fusion Fix: +0x1234 (unknown)";
        assert!(noise(&fp("code", start)).is_some());
        for running in [
            "3 changes (set 1234abcd) to the game's code while it ran, in a match under way not made by 5th Echelon or Fusion Fix: +0x1234 (unknown)",
            "2 changes (set 1234abcd) to the game's code while it ran, outside a match not made by 5th Echelon or Fusion Fix: +0x1234 (unknown)",
            "2 changes (set 1234abcd) to the game's code while it ran not made by 5th Echelon or Fusion Fix: +0x1234 (unknown)",
        ] {
            assert_eq!(noise(&fp("code", running)), None, "{running}");
        }
    }

    #[test]
    fn the_add_ons_own_name_reports_are_noise_and_a_witness_is_not() {
        assert!(noise(&fp("name", "this game shows its player to the others as \"Someone\", not their account's name")).is_some());
        assert_eq!(
            noise(&fp(
                "name",
                "shown to the other players as \"Someone\", not their name (another player's game saw it, in the chat or the session's player list)"
            )),
            None
        );
    }

    #[test]
    fn co_op_states_from_add_ons_before_0_5_6_are_noise() {
        let before = COOP_STATES_READ_UNTIL - 1;
        for text in [
            "own character: m_bStateInvisible",
            "own character: m_bStateUnhittable",
            "own character: m_bGodModeOverride",
            "own character: m_bStateInvisible, m_bOverrideHealthTuning",
        ] {
            assert!(noise_at(&fp("pawn", text), before).is_some(), "{text}");
            assert_eq!(noise_at(&fp("pawn", text), COOP_STATES_READ_UNTIL), None, "0.5.6 on: not read in co-op, so it counts");
        }
        // Other switches, and absurd health, count whenever.
        for text in [
            "own character: m_bGhostMode",
            "own character: m_bInvincible, m_bOverrideHealthTuning, m_bGhostMode, bDamageInsensitive",
            "own character: health system 1000000000 of max 100",
        ] {
            assert_eq!(noise_at(&fp("pawn", text), before), None, "{text}");
        }
        // And noise()'s own.
        assert!(noise_at(&fp("name", "this game shows its player to the others as \"X\", not their account's name"), before).is_some());
    }

    #[test]
    fn the_health_reports_0_5_8_sent_are_noise_and_a_freeze_is_not() {
        for (now, left) in [
            ("35", "34"),
            ("994", "992"),
            ("977", "969"),
            ("-800", "-822"),
            ("-622", "-645"),
            ("372", "371"),
            ("356", "349"),
            ("2", "1"),
            ("26", "24"),
            ("-2125", "-2156"),
            ("18", "15"),
            ("1139", "1136"),
            ("8", "6"),
        ] {
            let d = fp(
                "held",
                &format!("health put back up right after a hit, 3 times this match (now {now}, the hit left {left})"),
            );
            assert!(noise(&d).is_some(), "{now} {left}");
        }
        // A freeze in 0.5.8's wording, and any 0.5.9 report, count.
        assert_eq!(
            noise(&fp("held", "health put back up right after a hit, 3 times this match (now 90, the hit left 60)")),
            None
        );
        assert_eq!(
            noise(&fp("held", "health put back up right after a hit, 3 times this match (now 35, the hit left 34 from 35)")),
            None
        );
        // The other held values, and the other checks, always count.
        assert_eq!(
            noise(&fp("held", "execute meter still full after 2 executes that use it up this match (at 1.00, ready at 1.00)")),
            None
        );
        assert_eq!(
            noise(&fp("pawn", "own character: m_bInvincible, m_bOverrideHealthTuning, m_bGhostMode, bDamageInsensitive")),
            None
        );
        assert_eq!(
            noise(&fp(
                "teleport",
                "own character jumped 2 times in this match, by 14957, 9221 game units (running covers about 65 between samples)"
            )),
            None
        );
        assert_eq!(noise(&fp("tools", "known cheat tools running with the game: Cheat Engine")), None);
        assert_eq!(noise(&fp("ammo", "own weapon's ammo stayed at 90 across 15 shots, nothing refilling it")), None);
    }
}
