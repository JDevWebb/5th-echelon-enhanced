//! Fair-play reports that aren't evidence (0.5.9): kept and shown, but not counted against the
//! player (the player's Fair play pill, the home page's meters, the Sessions page's warnings).
//! Read from what's stored, so reports already in the database are judged the same way as new
//! ones, and nothing is deleted.

use serde_json::Value;

/// 0.5.8's weapon check (W2) read every character's weapons, in this wording.
const OLD_WEAPON_NOTE: &str = "live weapons with a cheat switch on: ";

/// Why a `fair_play` event's `detail` (check, detail, value, wine) isn't evidence, when it isn't.
pub fn noise(detail: &Value) -> Option<&'static str> {
    let text = detail["detail"].as_str().unwrap_or("");
    match detail["check"].as_str().unwrap_or("") {
        "weapon" if old_weapon_report_is_noise(text) => {
            Some("another character's gun: 0.5.8's weapon check read every character's, and the game marks a gun unlimited in other players' games (fixed in 0.5.9)")
        }
        "held" if old_health_report_is_noise(text) => Some("the game's own small rise after a hit, or the downed state (0.5.8's health check counted any rise; fixed in 0.5.9)"),
        _ => None,
    }
}

/// 0.5.8's weapon report naming only `m_bUnlimitedAmmo`: "live weapons with a cheat switch on:
/// m_bUnlimitedAmmo on 1 weapon (ADV_Merc_Assault_HoneyBadger)". Its first two days (4-5 Dec 2026,
/// 145 reports) were all of these, the same gun from most players of a match: someone else's. A
/// report naming another switch still counts.
fn old_weapon_report_is_noise(text: &str) -> bool {
    let Some(parts) = text.strip_prefix(OLD_WEAPON_NOTE) else { return false };
    // "SWITCH on N weapon(s) (A, B), SWITCH on …": each part starts with its switch.
    let switches: Vec<&str> = parts.split("), ").filter_map(|p| p.split_whitespace().next()).collect();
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
        assert_eq!(
            noise(&fp(
                "weapon",
                "own weapon with a cheat switch on: m_bUnlimitedAmmo (ADV_Merc_Assault_HoneyBadger, turned on during the match)"
            )),
            None
        );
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
