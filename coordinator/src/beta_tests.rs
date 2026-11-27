//! A beta's testing (0.5.7): known issues and the test checklist per build (BP16), bug reports
//! from the overlay (BP13) and the quick answers after each beta match (BP15).
//!
//! * Admins edit known issues and checklists on the Beta page; so do **lead testers**, members an
//!   admin made leads, from the launcher (signed `issue` and `item` actions). Leads approve no one.
//! * Members see the current build's known issues and checklist in the launcher (and the overlay's
//!   Beta tab, through the test server's heartbeat answer) and answer each item: works, broken or
//!   untried (`check`). The Beta page shows each build's coverage.
//! * The overlay's bug reports and after-match answers come as the test server's session events
//!   (`beta_bug`, `beta_rating`) and are filed here as they arrive ([`note_event`]): bug reports in
//!   the feedback inbox, at most [`BUGS_A_DAY`] a member a day, one rating a match.

use serde_json::json;
use serde_json::Value;

use crate::Coordinator;

/// Bug reports a member may send a day (BP13).
pub const BUGS_A_DAY: i64 = 20;
pub const CATEGORIES: [&str; 6] = ["crash", "hits", "movement", "ui", "match_flow", "other"];
pub const SEVERITIES: [&str; 4] = ["low", "medium", "high", "blocker"];
pub const ISSUE_STATES: [&str; 3] = ["open", "fixed", "wontfix"];
pub const CHECK_RESULTS: [&str; 3] = ["works", "broken", "untried"];

/// A known issue as edited (admin or lead).
#[derive(Debug, serde::Deserialize)]
pub struct IssueEdit {
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub build: i64,
    pub title: String,
    #[serde(default)]
    pub workaround: String,
    #[serde(default = "open")]
    pub status: String,
}

fn open() -> String {
    "open".into()
}

impl IssueEdit {
    pub fn check(&self) -> Result<(), &'static str> {
        if self.title.trim().is_empty() || !crate::reports::printable(&self.title, 120, false) || !crate::reports::printable(&self.workaround, 500, true) {
            return Err("A title (at most 120 characters) and a workaround (at most 500).");
        }
        if !ISSUE_STATES.contains(&self.status.as_str()) || self.build < 0 {
            return Err("Its status is open, fixed or wontfix.");
        }
        Ok(())
    }
}

/// A checklist item as edited.
#[derive(Debug, serde::Deserialize)]
pub struct ItemEdit {
    #[serde(default)]
    pub id: Option<i64>,
    pub build: i64,
    #[serde(default)]
    pub item: String,
    /// Takes the item away.
    #[serde(default)]
    pub remove: bool,
}

impl ItemEdit {
    pub fn check(&self) -> Result<(), &'static str> {
        if self.build <= 0 || (!self.remove && (self.item.trim().is_empty() || !crate::reports::printable(&self.item, 200, false))) {
            return Err("A build and what to test (at most 200 characters).");
        }
        Ok(())
    }
}

fn text(d: &Value, key: &str, max: usize) -> String {
    d[key]
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

fn one_of(d: &Value, key: &str, of: &[&str]) -> String {
    let v = text(d, key, 20);
    if of.contains(&v.as_str()) {
        v
    } else {
        String::new()
    }
}

/// Files a beta's `beta_bug` or `beta_rating` event from `server` (in the events' transaction):
/// only from a member of the programme whose test server it is.
pub(crate) async fn note_event(tx: &mut sqlx::SqliteConnection, server: &str, at: i64, player: Option<i64>, name: &str, kind: &str, d: &Value) -> sqlx::Result<()> {
    let Some(player) = player else { return Ok(()) };
    let programme: Option<String> = sqlx::query_scalar("SELECT id FROM beta_programmes WHERE server_id = ? AND state != 'ended' LIMIT 1")
        .bind(server)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(programme) = programme else { return Ok(()) };
    let identity: Option<String> =
        sqlx::query_scalar("SELECT p.identity FROM players p JOIN beta_members m ON m.identity = p.identity AND m.programme = ? WHERE p.server_id = ? AND p.id = ?")
            .bind(&programme)
            .bind(server)
            .bind(player)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let Some(identity) = identity else { return Ok(()) };
    let build = d["build"].as_i64().filter(|b| (0..=1_000_000).contains(b)).unwrap_or(0);
    let room = d["room"].as_i64().filter(|r| (0..=i64::from(u32::MAX)).contains(r));
    if kind == "beta_rating" {
        let Some(room) = room else { return Ok(()) };
        sqlx::query("INSERT OR IGNORE INTO beta_ratings (programme, identity, build, server_id, room, at, lag, hits, broke) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(&programme)
            .bind(&identity)
            .bind(build)
            .bind(server)
            .bind(room)
            .bind(at)
            .bind(one_of(d, "lag", &["none", "some", "bad"]))
            .bind(one_of(d, "hits", &["yes", "mostly", "no"]))
            .bind(one_of(d, "broke", &["no", "yes"]))
            .execute(&mut *tx)
            .await?;
        return Ok(());
    }
    let today: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM beta_feedback WHERE programme = ? AND identity = ? AND kind = 'bug' AND at > ?")
        .bind(&programme)
        .bind(&identity)
        .bind(at - 86_400)
        .fetch_one(&mut *tx)
        .await?;
    let what = text(d, "text", 200);
    if today >= BUGS_A_DAY || what.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO beta_feedback (programme, identity, name, build, at, text, kind, category, severity, server_id, player, room, round, replay_at, dx, files_ok)
         VALUES (?, ?, ?, ?, ?, ?, 'bug', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&programme)
    .bind(&identity)
    .bind(name)
    .bind(build)
    .bind(at)
    .bind(&what)
    .bind(one_of(d, "category", &CATEGORIES))
    .bind(one_of(d, "severity", &SEVERITIES))
    .bind(server)
    .bind(player)
    .bind(room)
    .bind(d["round"].as_i64().filter(|r| (0..=1000).contains(r)))
    .bind(d["replay_at"].as_f64().filter(|t| t.is_finite() && (0.0..=86_400.0).contains(t)))
    .bind(one_of(d, "dx", &["dx9", "dx11"]))
    .bind(d["files_ok"].as_bool())
    .execute(&mut *tx)
    .await?;
    Ok(())
}

impl Coordinator {
    /// The programme's current build (the highest not retired), if it has one.
    pub(crate) async fn beta_current_build(&self, programme: &str) -> sqlx::Result<Option<i64>> {
        sqlx::query_scalar("SELECT MAX(build) FROM beta_builds WHERE programme = ? AND retired_at IS NULL")
            .bind(programme)
            .fetch_one(&self.pool)
            .await
    }

    /// The known issues that apply to `build` (from it or an earlier one on, not fixed before it).
    pub(crate) async fn beta_issues_for(&self, programme: &str, build: i64) -> sqlx::Result<Vec<Value>> {
        let rows: Vec<(i64, i64, String, String, String)> =
            sqlx::query_as("SELECT id, build, title, workaround, status FROM beta_issues WHERE programme = ? AND build <= ? AND status = 'open' ORDER BY id")
                .bind(programme)
                .bind(build)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, build, title, workaround, status)| json!({ "id": id, "build": build, "title": title, "workaround": workaround, "status": status }))
            .collect())
    }

    /// `build`'s checklist, with `identity`'s own answers (none: without).
    pub(crate) async fn beta_checklist_for(&self, programme: &str, build: i64, identity: Option<&str>) -> sqlx::Result<Vec<Value>> {
        let rows: Vec<(i64, String, Option<String>)> = sqlx::query_as(
            "SELECT c.id, c.item, (SELECT k.result FROM beta_checks k WHERE k.item_id = c.id AND k.identity = ?) FROM beta_checklist c
             WHERE c.programme = ? AND c.build = ? ORDER BY c.id",
        )
        .bind(identity.unwrap_or_default())
        .bind(programme)
        .bind(build)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id, item, mine)| json!({ "id": id, "item": item, "mine": mine })).collect())
    }

    /// What an active member sees of the beta's testing (`GET /v1/beta`): the current build's
    /// known issues and checklist with their answers, their bug reports linked to known issues,
    /// and whether they're a lead tester.
    pub(crate) async fn beta_testing_for(&self, programme: &str, identity: &str) -> sqlx::Result<Value> {
        let build = self.beta_current_build(programme).await?.unwrap_or(0);
        let (lead, badge): (i64, i64) = sqlx::query_as("SELECT COALESCE(MAX(lead), 0), COALESCE(MAX(badge), 0) FROM beta_members WHERE programme = ? AND identity = ?")
            .bind(programme)
            .bind(identity)
            .fetch_one(&self.pool)
            .await?;
        let linked: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT f.id, f.text, i.title, i.status FROM beta_feedback f JOIN beta_issues i ON i.id = f.issue_id
             WHERE f.programme = ? AND f.identity = ? ORDER BY f.at DESC LIMIT 20",
        )
        .bind(programme)
        .bind(identity)
        .fetch_all(&self.pool)
        .await?;
        Ok(json!({
            "build": build, "lead": lead != 0, "badge": badge != 0,
            "issues": self.beta_issues_for(programme, build).await?,
            "checklist": self.beta_checklist_for(programme, build, Some(identity)).await?,
            "linked": linked.into_iter().map(|(id, text, title, status)| json!({ "id": id, "text": text, "issue": title, "status": status })).collect::<Vec<_>>(),
        }))
    }

    async fn beta_member_state(&self, programme: &str, identity: &str) -> sqlx::Result<Option<(String, bool)>> {
        let row: Option<(String, i64)> = sqlx::query_as("SELECT state, lead FROM beta_members WHERE programme = ? AND identity = ?")
            .bind(programme)
            .bind(identity)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(s, l)| (s, l != 0)))
    }

    /// A member's answer to checklist item `item` (BP16).
    pub(crate) async fn beta_check(&self, programme: &str, identity: &str, item: i64, result: &str, now: i64) -> sqlx::Result<Result<Value, &'static str>> {
        if !self.beta_member_state(programme, identity).await?.is_some_and(|(s, _)| s == "active") {
            return Ok(Err("The checklist is for the beta's active members."));
        }
        if !CHECK_RESULTS.contains(&result) {
            return Ok(Err("An item works, is broken, or wasn't tried."));
        }
        let known: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM beta_checklist WHERE id = ? AND programme = ?")
            .bind(item)
            .bind(programme)
            .fetch_one(&self.pool)
            .await?;
        if known == 0 {
            return Ok(Err("No such item."));
        }
        sqlx::query(
            "INSERT INTO beta_checks (item_id, identity, result, at) VALUES (?, ?, ?, ?) ON CONFLICT (item_id, identity) DO UPDATE SET result = excluded.result, at = excluded.at",
        )
        .bind(item)
        .bind(identity)
        .bind(result)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(Ok(json!({ "item": item, "result": result })))
    }

    /// Saves a known issue (admins, or a lead tester `by`). Its id.
    pub(crate) async fn beta_issue_save(&self, programme: &str, e: &IssueEdit, by: &str, now: i64) -> sqlx::Result<Option<i64>> {
        match e.id {
            Some(id) => {
                let done = sqlx::query("UPDATE beta_issues SET build = ?, title = ?, workaround = ?, status = ?, by = ?, updated_at = ? WHERE id = ? AND programme = ?")
                    .bind(e.build)
                    .bind(e.title.trim())
                    .bind(e.workaround.trim())
                    .bind(&e.status)
                    .bind(by)
                    .bind(now)
                    .bind(id)
                    .bind(programme)
                    .execute(&self.pool)
                    .await?;
                Ok((done.rows_affected() > 0).then_some(id))
            }
            None => sqlx::query_scalar("INSERT INTO beta_issues (programme, build, title, workaround, status, by, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id")
                .bind(programme)
                .bind(e.build)
                .bind(e.title.trim())
                .bind(e.workaround.trim())
                .bind(&e.status)
                .bind(by)
                .bind(now)
                .fetch_one(&self.pool)
                .await
                .map(Some),
        }
    }

    /// Saves (or takes away) a checklist item. Its id.
    pub(crate) async fn beta_item_save(&self, programme: &str, e: &ItemEdit, by: &str, now: i64) -> sqlx::Result<Option<i64>> {
        match (e.id, e.remove) {
            (Some(id), true) => {
                let done = sqlx::query("DELETE FROM beta_checklist WHERE id = ? AND programme = ?")
                    .bind(id)
                    .bind(programme)
                    .execute(&self.pool)
                    .await?;
                Ok((done.rows_affected() > 0).then_some(id))
            }
            (Some(id), false) => {
                let done = sqlx::query("UPDATE beta_checklist SET item = ?, by = ?, at = ? WHERE id = ? AND programme = ?")
                    .bind(e.item.trim())
                    .bind(by)
                    .bind(now)
                    .bind(id)
                    .bind(programme)
                    .execute(&self.pool)
                    .await?;
                Ok((done.rows_affected() > 0).then_some(id))
            }
            (None, true) => Ok(None),
            (None, false) => sqlx::query_scalar("INSERT INTO beta_checklist (programme, build, item, by, at) VALUES (?, ?, ?, ?, ?) RETURNING id")
                .bind(programme)
                .bind(e.build)
                .bind(e.item.trim())
                .bind(by)
                .bind(now)
                .fetch_one(&self.pool)
                .await
                .map(Some),
        }
    }

    async fn lead_name(&self, programme: &str, identity: &str, name: &str) -> sqlx::Result<Option<String>> {
        Ok(self
            .beta_member_state(programme, identity)
            .await?
            .filter(|(s, lead)| s == "active" && *lead)
            .map(|_| format!("{name} (lead tester)")))
    }

    /// A lead tester's known issue (`issue`, its JSON as signed).
    pub(crate) async fn beta_lead_issue(&self, programme: &str, identity: &str, name: &str, text: &str, now: i64) -> sqlx::Result<Result<Value, &'static str>> {
        let Some(by) = self.lead_name(programme, identity, name).await? else {
            return Ok(Err("Known issues are edited by the beta's lead testers."));
        };
        let Ok(e) = serde_json::from_str::<IssueEdit>(text) else {
            return Ok(Err("The issue can't be read."));
        };
        if let Err(why) = e.check() {
            return Ok(Err(why));
        }
        Ok(self.beta_issue_save(programme, &e, &by, now).await?.map(|id| json!({ "id": id })).ok_or("No such issue."))
    }

    /// A lead tester's checklist item (`item`, its JSON as signed).
    pub(crate) async fn beta_lead_item(&self, programme: &str, identity: &str, name: &str, text: &str, now: i64) -> sqlx::Result<Result<Value, &'static str>> {
        let Some(by) = self.lead_name(programme, identity, name).await? else {
            return Ok(Err("Checklists are edited by the beta's lead testers."));
        };
        let Ok(e) = serde_json::from_str::<ItemEdit>(text) else {
            return Ok(Err("The item can't be read."));
        };
        if let Err(why) = e.check() {
            return Ok(Err(why));
        }
        Ok(self.beta_item_save(programme, &e, &by, now).await?.map(|id| json!({ "id": id })).ok_or("No such item."))
    }

    /// Makes a member a lead tester, or not. False: no such member.
    pub(crate) async fn beta_set_lead(&self, programme: &str, identity: &str, lead: bool) -> sqlx::Result<bool> {
        let done = sqlx::query("UPDATE beta_members SET lead = ? WHERE programme = ? AND identity = ?")
            .bind(i64::from(lead))
            .bind(programme)
            .bind(identity)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The Beta page's testing view: every known issue, each build's checklist with its coverage,
    /// and each build's after-match answers (BP15).
    pub(crate) async fn beta_testing_view(&self, programme: &str) -> sqlx::Result<Value> {
        let issues: Vec<(i64, i64, String, String, String, String, i64, i64)> = sqlx::query_as(
            "SELECT i.id, i.build, i.title, i.workaround, i.status, i.by, i.updated_at, (SELECT COUNT(*) FROM beta_feedback f WHERE f.issue_id = i.id)
             FROM beta_issues i WHERE i.programme = ? ORDER BY i.status = 'open' DESC, i.id DESC",
        )
        .bind(programme)
        .fetch_all(&self.pool)
        .await?;
        let items: Vec<(i64, i64, String, i64, i64, i64)> = sqlx::query_as(
            "SELECT c.id, c.build, c.item,
                (SELECT COUNT(*) FROM beta_checks k WHERE k.item_id = c.id AND k.result = 'works'),
                (SELECT COUNT(*) FROM beta_checks k WHERE k.item_id = c.id AND k.result = 'broken'),
                (SELECT COUNT(*) FROM beta_checks k WHERE k.item_id = c.id AND k.result = 'untried')
             FROM beta_checklist c WHERE c.programme = ? ORDER BY c.build DESC, c.id",
        )
        .bind(programme)
        .fetch_all(&self.pool)
        .await?;
        let ratings: Vec<(i64, String, String, String, i64)> =
            sqlx::query_as("SELECT build, lag, hits, broke, COUNT(*) FROM beta_ratings WHERE programme = ? GROUP BY build, lag, hits, broke")
                .bind(programme)
                .fetch_all(&self.pool)
                .await?;
        let mut by_build: std::collections::BTreeMap<i64, Value> = Default::default();
        for (build, lag, hits, broke, n) in ratings {
            let e = by_build
                .entry(build)
                .or_insert_with(|| json!({ "build": build, "answers": 0, "lag": {}, "hits": {}, "broke": {} }));
            e["answers"] = json!(e["answers"].as_i64().unwrap_or(0) + n);
            for (key, v) in [("lag", lag), ("hits", hits), ("broke", broke)] {
                if !v.is_empty() {
                    e[key][&v] = json!(e[key][&v].as_i64().unwrap_or(0) + n);
                }
            }
        }
        Ok(json!({
            "issues": issues.into_iter().map(|(id, build, title, workaround, status, by, at, reports)| json!({
                "id": id, "build": build, "title": title, "workaround": workaround, "status": status, "by": by, "updated_at": at, "reports": reports })).collect::<Vec<_>>(),
            "checklist": items.into_iter().map(|(id, build, item, works, broken, untried)| json!({
                "id": id, "build": build, "item": item, "works": works, "broken": broken, "untried": untried })).collect::<Vec<_>>(),
            "ratings": by_build.into_values().rev().collect::<Vec<_>>(),
        }))
    }

    /// Links feedback `id` to known issue `issue` (none: unlinks). False: no such feedback, or
    /// the issue is another programme's.
    pub(crate) async fn beta_link_issue(&self, id: i64, issue: Option<i64>) -> sqlx::Result<bool> {
        let done = sqlx::query(
            "UPDATE beta_feedback SET issue_id = ?1 WHERE id = ?2
               AND (?1 IS NULL OR EXISTS (SELECT 1 FROM beta_issues i WHERE i.id = ?1 AND i.programme = beta_feedback.programme))",
        )
        .bind(issue)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The recording to open a bug report at (BP13): the reporter's game's recording sent within
    /// four hours after it, from the same server, of a match that had started by then (so a
    /// report whose match's recording never came isn't given a later match's; the gamebox run).
    pub(crate) async fn beta_report_recording(&self, server: &str, player: i64, at: i64) -> sqlx::Result<Option<String>> {
        sqlx::query_scalar(
            "SELECT json_extract(detail, '$.id') FROM session_events WHERE server_id = ?1 AND player = ?2 AND kind = 'recording' AND at BETWEEN ?3 AND ?4
               AND COALESCE(json_extract(detail, '$.started'), 0) <= ?3 ORDER BY at LIMIT 1",
        )
        .bind(server)
        .bind(player)
        .bind(at)
        .bind(at + 4 * 3600)
        .fetch_optional(&self.pool)
        .await
    }
}
