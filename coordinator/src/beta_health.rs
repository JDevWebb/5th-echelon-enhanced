//! A beta's builds' health and what follows from it (0.5.7's BP17):
//!
//! * **Health per build:** hours played, crashes and crashes per 10 hours, matches finished and
//!   abandoned, relay drops, bug reports and after-match answers, each beside the build before.
//!   A player's time and crashes count on the build their game was on: the build their beta log
//!   named (each game in beta mode sends one, BP7), else the build handed out then.
//! * **The pull rule** (per programme, e.g. more than 3 crashes per 10 hours after at least 5
//!   hours): the build is retired automatically, members go back to the build before at their
//!   launcher's next check (the launcher takes a lower build only when it's told the one in place
//!   was pulled), the admins get an alert and Discord is told.
//! * **Staged rollouts:** a build goes to a share of members first (by a hash of who they are and
//!   the build, so the same ones each time), and to everyone once the programme's rollout time
//!   passes without a pull.
//! * **Cohorts:** a build for some members only, by the form's DirectX or system answer, or named.

use std::collections::HashMap;

use serde_json::json;
use serde_json::Value;

use crate::Coordinator;

/// A pull rule.
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct PullRule {
    pub crashes_per_10h: f64,
    pub after_hours: f64,
}

impl PullRule {
    pub fn parse(text: &str) -> Option<Self> {
        serde_json::from_str::<Self>(text).ok().filter(|r| r.crashes_per_10h > 0.0 && r.after_hours > 0.0)
    }

    /// Whether a build with `crashes` in `hours` played breaks it.
    pub fn broken(&self, hours: f64, crashes: i64) -> bool {
        hours >= self.after_hours && crashes as f64 * 10.0 / hours > self.crashes_per_10h
    }
}

/// A build's cohort, as kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Cohort {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dx: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
}

impl Cohort {
    pub fn parse(text: &str) -> Option<Self> {
        serde_json::from_str::<Self>(text)
            .ok()
            .filter(|c| c.dx.is_some() || c.os.is_some() || !c.members.is_empty())
    }

    pub fn check(&self) -> Result<(), &'static str> {
        if self.dx.as_deref().is_some_and(|d| !matches!(d, "dx9" | "dx11")) || self.os.as_deref().is_some_and(|o| !matches!(o, "windows" | "linux")) {
            return Err("A cohort is by DirectX (dx9, dx11), system (windows, linux) or named members.");
        }
        if self.members.len() > 1000 || self.members.iter().any(|m| !identity::is_global_id(m)) {
            return Err("A cohort's members are their identities.");
        }
        Ok(())
    }

    /// Whether a member (their identity and form's answers) is in it.
    pub fn takes(&self, identity: &str, answers: &Value) -> bool {
        self.dx.as_deref().is_none_or(|d| answers["dx"].as_str() == Some(d))
            && self.os.as_deref().is_none_or(|o| answers["os"].as_str() == Some(o))
            && (self.members.is_empty() || self.members.iter().any(|m| m == identity))
    }
}

/// Whether a staged build at `share` percent goes to `identity` yet: the same members each time.
pub fn in_share(identity: &str, build: i64, share: i64) -> bool {
    use sha2::Digest as _;
    let d = sha2::Sha256::digest(format!("{identity}\n{build}").as_bytes());
    i64::from(u16::from_be_bytes([d[0], d[1]]) % 100) < share.clamp(0, 100)
}

impl Coordinator {
    /// The builds `identity` may have, highest first: not retired, in its share and cohort.
    pub(crate) async fn beta_builds_for_member(&self, programme: &str, identity: &str) -> sqlx::Result<Vec<i64>> {
        let rows: Vec<(i64, i64, String)> = sqlx::query_as("SELECT build, share, cohort FROM beta_builds WHERE programme = ? AND retired_at IS NULL ORDER BY build DESC")
            .bind(programme)
            .fetch_all(&self.pool)
            .await?;
        let answers: Option<String> = sqlx::query_scalar("SELECT answers FROM beta_requests WHERE programme = ? AND identity = ? ORDER BY id DESC LIMIT 1")
            .bind(programme)
            .bind(identity)
            .fetch_optional(&self.pool)
            .await?;
        let answers: Value = answers.and_then(|a| serde_json::from_str(&a).ok()).unwrap_or_default();
        Ok(rows
            .into_iter()
            .filter(|(build, share, cohort)| in_share(identity, *build, *share) && Cohort::parse(cohort).is_none_or(|c| c.takes(identity, &answers)))
            .map(|(build, ..)| build)
            .collect())
    }

    /// The builds pulled automatically or retired: a member's launcher may go back from one.
    pub(crate) async fn beta_pulled(&self, programme: &str) -> sqlx::Result<Vec<i64>> {
        sqlx::query_scalar("SELECT build FROM beta_builds WHERE programme = ? AND retired_at IS NOT NULL ORDER BY build")
            .bind(programme)
            .fetch_all(&self.pool)
            .await
    }

    /// Each build's health (see the module's notes), newest first, each with the build before.
    pub(crate) async fn beta_health(&self, programme: &str, now: i64) -> sqlx::Result<Vec<Value>> {
        let server: Option<String> = sqlx::query_scalar("SELECT server_id FROM beta_programmes WHERE id = ?")
            .bind(programme)
            .fetch_optional(&self.pool)
            .await?
            .flatten();
        let builds: Vec<(i64, i64, Option<i64>, i64, String, Option<String>)> =
            sqlx::query_as("SELECT build, published_at, retired_at, share, cohort, pulled_reason FROM beta_builds WHERE programme = ? ORDER BY build")
                .bind(programme)
                .fetch_all(&self.pool)
                .await?;
        let Some(server) = server.filter(|_| !builds.is_empty()) else { return Ok(vec![]) };
        let first = builds[0].1;
        // The build handed out at a time: the highest published by then and not yet retired.
        let by_time = |t: i64| builds.iter().rev().find(|b| b.1 <= t && b.2.is_none_or(|r| r > t)).map(|b| b.0);
        // Each player's beta logs: (received, build).
        let logs: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT player_id, received_at, CAST(json_extract(client, '$.beta_build') AS INTEGER) FROM player_reports
             WHERE server_id = ? AND json_extract(client, '$.beta_programme') = ? AND json_extract(client, '$.beta_build') IS NOT NULL ORDER BY received_at",
        )
        .bind(&server)
        .bind(programme)
        .fetch_all(&self.pool)
        .await?;
        let mut by_player: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
        for (p, at, b) in logs {
            by_player.entry(p).or_default().push((at, b));
        }
        // A game's time: the log sent after it (within 6 hours); a crash (told at the next
        // start): the log before it.
        let after = |p: i64, t: i64| by_player.get(&p).and_then(|l| l.iter().find(|(at, _)| *at >= t - 60 && *at <= t + 6 * 3600)).map(|x| x.1);
        let before = |p: i64, t: i64| by_player.get(&p).and_then(|l| l.iter().rev().find(|(at, _)| *at <= t)).map(|x| x.1);
        #[derive(Default)]
        struct H {
            secs: i64,
            crashes: i64,
            finished: i64,
            abandoned: i64,
            drops: i64,
            bugs: i64,
        }
        let mut h: HashMap<i64, H> = HashMap::new();
        let sessions: Vec<(i64, i64, Option<i64>)> = sqlx::query_as("SELECT player, started, ended FROM play_sessions WHERE server_id = ? AND COALESCE(ended, ?) >= ?")
            .bind(&server)
            .bind(now)
            .bind(first)
            .fetch_all(&self.pool)
            .await?;
        for (p, started, ended) in sessions {
            let end = ended.unwrap_or(now);
            if let Some(b) = after(p, end).or_else(|| by_time(started)) {
                h.entry(b).or_default().secs += (end - started.max(first)).max(0);
            }
        }
        let events: Vec<(Option<i64>, i64, String)> = sqlx::query_as(&format!(
            "SELECT player, at, kind FROM session_events WHERE server_id = ? AND kind IN ('crash', 'relay_drop') AND at >= ? AND (kind != 'crash' OR {})",
            crate::crashes::NOT_TEARDOWN
        ))
        .bind(&server)
        .bind(first)
        .fetch_all(&self.pool)
        .await?;
        for (p, at, kind) in events {
            let b = p.and_then(|p| if kind == "crash" { before(p, at) } else { after(p, at) }).or_else(|| by_time(at));
            if let Some(b) = b {
                let e = h.entry(b).or_default();
                if kind == "crash" {
                    e.crashes += 1;
                } else {
                    e.drops += 1;
                }
            }
        }
        let matches: Vec<(i64, i64, String, Option<i64>)> = sqlx::query_as("SELECT since, under_way, rounds, ended_at FROM played_matches WHERE server_id = ? AND since >= ?")
            .bind(&server)
            .bind(first)
            .fetch_all(&self.pool)
            .await?;
        for (since, under_way, rounds, ended) in matches {
            let Some(b) = by_time(since) else { continue };
            let e = h.entry(b).or_default();
            if rounds != "[]" {
                e.finished += 1;
            } else if under_way != 0 && ended.is_some() {
                e.abandoned += 1;
            }
        }
        let bugs: Vec<(i64, i64)> = sqlx::query_as("SELECT build, COUNT(*) FROM beta_feedback WHERE programme = ? AND kind = 'bug' GROUP BY build")
            .bind(programme)
            .fetch_all(&self.pool)
            .await?;
        for (b, n) in bugs {
            h.entry(b).or_default().bugs = n;
        }
        let mut out: Vec<Value> = Vec::new();
        let mut previous: Option<Value> = None;
        for (build, published, retired, share, cohort, pulled) in builds {
            let x = h.remove(&build).unwrap_or_default();
            let hours = x.secs as f64 / 3600.0;
            let per_10h = (hours > 0.0).then(|| (x.crashes as f64 * 100.0 / hours).round() / 10.0);
            let row = json!({ "build": build, "published_at": published, "retired_at": retired, "share": share,
                "cohort": Cohort::parse(&cohort), "pulled_reason": pulled, "hours": (hours * 10.0).round() / 10.0, "crashes": x.crashes,
                "crashes_per_10h": per_10h, "finished": x.finished, "abandoned": x.abandoned, "drops": x.drops, "bug_reports": x.bugs,
                "previous": previous.as_ref().map(|p| json!({ "build": p["build"], "crashes_per_10h": p["crashes_per_10h"], "drops": p["drops"],
                    "finished": p["finished"], "abandoned": p["abandoned"], "bug_reports": p["bug_reports"] })) });
            previous = Some(row.clone());
            out.push(row);
        }
        out.reverse();
        Ok(out)
    }

    /// The minute's round for each programme: a build that breaks the pull rule is retired (with
    /// Discord told; the alert follows from [`Self::beta_pull_conditions`]); a staged build whose
    /// time has passed goes to everyone.
    pub async fn beta_rollouts(&self, now: i64) -> sqlx::Result<()> {
        let programmes: Vec<(String, String, i64)> = sqlx::query_as("SELECT id, pull_rule, rollout_hours FROM beta_programmes WHERE state != 'ended'")
            .fetch_all(&self.pool)
            .await?;
        for (programme, rule, rollout_hours) in programmes {
            if let Some(rule) = PullRule::parse(&rule) {
                for b in self.beta_health(&programme, now).await? {
                    let (build, hours, crashes) = (b["build"].as_i64().unwrap_or(0), b["hours"].as_f64().unwrap_or(0.0), b["crashes"].as_i64().unwrap_or(0));
                    if b["retired_at"].is_null() && rule.broken(hours, crashes) {
                        let why = format!(
                            "{crashes} crashes in {hours:.1} h played (the rule: more than {} per 10 h after {} h)",
                            rule.crashes_per_10h, rule.after_hours
                        );
                        sqlx::query("UPDATE beta_builds SET retired_at = ?, pulled_reason = ? WHERE programme = ? AND build = ? AND retired_at IS NULL")
                            .bind(now)
                            .bind(&why)
                            .bind(&programme)
                            .bind(build)
                            .execute(&self.pool)
                            .await?;
                        tracing::warn!("beta {programme}: build {build} pulled: {why}");
                        self.beta_discord(&programme, format!("Build {build} was pulled automatically: {why}. Testers go back to the build before."))
                            .await;
                    }
                }
            }
            let due: Vec<i64> = sqlx::query_scalar("SELECT build FROM beta_builds WHERE programme = ? AND retired_at IS NULL AND share < 100 AND published_at + ? <= ?")
                .bind(&programme)
                .bind(rollout_hours * 3600)
                .bind(now)
                .fetch_all(&self.pool)
                .await?;
            for build in due {
                sqlx::query("UPDATE beta_builds SET share = 100 WHERE programme = ? AND build = ?")
                    .bind(&programme)
                    .bind(build)
                    .execute(&self.pool)
                    .await?;
                self.beta_discord(&programme, format!("Build {build} goes to every tester now (no pull in {rollout_hours} h)."))
                    .await;
            }
        }
        Ok(())
    }

    /// Alerts (the admin UI's and the alert webhook's): builds pulled automatically in the last day.
    pub(crate) async fn beta_pull_conditions(&self, now: i64) -> sqlx::Result<Vec<(String, String, &'static str, String)>> {
        let rows: Vec<(String, i64, String)> = sqlx::query_as("SELECT programme, build, pulled_reason FROM beta_builds WHERE pulled_reason IS NOT NULL AND retired_at > ?")
            .bind(now - 86_400)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(programme, build, why)| {
                (
                    format!("beta_pull:{programme}:{build}"),
                    String::new(),
                    "bad",
                    format!("Beta {programme}: build {build} pulled automatically: {why}"),
                )
            })
            .collect())
    }

    /// Sets a programme's pull rule (none: empty) and rollout time. False: no such programme.
    pub(crate) async fn beta_set_rules(&self, programme: &str, rule: Option<PullRule>, rollout_hours: i64) -> sqlx::Result<bool> {
        let done = sqlx::query("UPDATE beta_programmes SET pull_rule = ?, rollout_hours = ? WHERE id = ?")
            .bind(rule.map(|r| json!(r).to_string()).unwrap_or_default())
            .bind(rollout_hours)
            .bind(programme)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Sets a build's share and cohort. False: no such build.
    pub(crate) async fn beta_set_rollout(&self, programme: &str, build: i64, share: i64, cohort: Option<&Cohort>) -> sqlx::Result<bool> {
        let done = sqlx::query("UPDATE beta_builds SET share = ?, cohort = ? WHERE programme = ? AND build = ?")
            .bind(share.clamp(1, 100))
            .bind(cohort.map(|c| json!(c).to_string()).unwrap_or_default())
            .bind(programme)
            .bind(build)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pull_rule_waits_for_enough_hours() {
        let rule = PullRule::parse(r#"{"crashes_per_10h": 3, "after_hours": 5}"#).unwrap();
        assert!(!rule.broken(4.0, 10), "not enough hours yet");
        assert!(rule.broken(5.0, 2), "4 per 10 h");
        assert!(!rule.broken(10.0, 3), "3 per 10 h: not more than 3");
        assert!(PullRule::parse("").is_none() && PullRule::parse(r#"{"crashes_per_10h": 0, "after_hours": 5}"#).is_none());
    }

    #[test]
    fn a_staged_share_takes_the_same_members_and_about_that_many() {
        let ids: Vec<String> = (0..1000).map(|_| identity::Identity::generate().global_id()).collect();
        let n = ids.iter().filter(|i| in_share(i, 7, 25)).count();
        assert!((150..350).contains(&n), "{n} of 1000 at 25%");
        assert!(ids.iter().all(|i| in_share(i, 7, 25) == in_share(i, 7, 25)));
        assert!(ids.iter().all(|i| in_share(i, 7, 100)) && ids.iter().all(|i| !in_share(i, 7, 0)));
    }

    #[test]
    fn a_cohort_takes_its_members_only() {
        let dx9 = Cohort {
            dx: Some("dx9".into()),
            ..Cohort::default()
        };
        assert!(dx9.takes("x", &json!({ "dx": "dx9" })) && !dx9.takes("x", &json!({ "dx": "dx11" })));
        let named = Cohort {
            members: vec!["A".into()],
            ..Cohort::default()
        };
        assert!(named.takes("A", &json!({})) && !named.takes("B", &json!({})));
        assert!(Cohort {
            dx: Some("dx12".into()),
            ..Cohort::default()
        }
        .check()
        .is_err());
    }
}
