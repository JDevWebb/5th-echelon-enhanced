//! A beta's scheduled playtests (0.5.7's BP12), bots filling seats (BP14's coordinator side) and
//! the programme's Discord notices (BP20).
//!
//! * Admins schedule a playtest on the Beta page (start in NZ time, stored in UTC; length; modes and
//!   maps; what to test; the fewest players; bots to fill seats to; its own switches). Members see
//!   it in the launcher in their own time and answer Coming, Maybe or Can't (a signed `rsvp`).
//! * Notices: when it's scheduled, a day before and 15 minutes before (Discord, the launcher's
//!   list, the overlay's Beta tab through the test server's heartbeat answer); a call-off too.
//! * While it runs, the test server's answer carries it (`playtest`): its switches over the
//!   programme's, its modes and maps, and the bots to fill seats to, for the host and the bot
//!   manager on the beta's VPS (`dedicated_server --beta-bots`).
//! * After it ends, its summary: who played, matches, crashes, bug reports and the after-match
//!   answers in its time.
//!
//! Discord posts carry no player data beyond the in-game names of those who played a playtest
//! and agreed to be named (the request form's credit box).

use serde_json::json;
use serde_json::Value;

use crate::Coordinator;

/// A playtest as an admin schedules it.
#[derive(Debug, serde::Deserialize)]
pub struct PlaytestEdit {
    #[serde(default)]
    pub id: Option<i64>,
    /// Unix seconds (the page turns the NZ time entered into it).
    pub starts_at: i64,
    pub minutes: i64,
    #[serde(default)]
    pub modes: String,
    #[serde(default)]
    pub maps: String,
    #[serde(default)]
    pub what: String,
    #[serde(default)]
    pub min_players: i64,
    #[serde(default)]
    pub bots: i64,
    #[serde(default)]
    pub switches: Value,
}

impl PlaytestEdit {
    pub fn check(&self, now: i64) -> Result<serde_json::Map<String, Value>, &'static str> {
        if self.starts_at < now - 3600 || self.starts_at > now + 365 * 86_400 {
            return Err("A start within the next year.");
        }
        if !(15..=600).contains(&self.minutes) {
            return Err("It lasts 15 minutes to 10 hours.");
        }
        if !(0..=64).contains(&self.min_players) || !(0..=16).contains(&self.bots) {
            return Err("At most 64 players and 16 bots.");
        }
        for (t, max) in [(&self.modes, 200), (&self.maps, 300), (&self.what, 1000)] {
            if !crate::reports::printable(t, max, true) {
                return Err("Modes (200 characters), maps (300) and what to test (1000).");
            }
        }
        if self.switches.is_null() {
            return Ok(Default::default());
        }
        crate::beta::check_switches(&self.switches)
    }
}

/// When `at` is in New Zealand's time, for the Discord posts (NZDT, UTC+13, from the last Sunday
/// in September to the first Sunday in April; NZST, UTC+12, otherwise).
pub fn nz_time(at: i64) -> String {
    let in_nzdt = |t: i64| {
        let (y, m, d) = objstore::civil((t + 12 * 3600).div_euclid(86_400));
        let weekday = |y: i64, m: u32, d: u32| {
            let days = days_from_civil(y, m, d);
            (days + 4).rem_euclid(7) // 1970-01-01 was a Thursday: 0 = Sunday
        };
        let last_sunday_sept = (24..=30).rev().find(|&dd| weekday(y, 9, dd) == 0).unwrap_or(30);
        let first_sunday_april = (1..=7).find(|&dd| weekday(y, 4, dd) == 0).unwrap_or(1);
        (m > 9 || (m == 9 && d >= last_sunday_sept)) || (m < 4 || (m == 4 && d < first_sunday_april))
    };
    let offset = if in_nzdt(at) { 13 } else { 12 };
    let local = at + offset * 3600;
    let (y, m, d) = objstore::civil(local.div_euclid(86_400));
    let secs = local.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} {}",
        secs / 3600,
        secs % 3600 / 60,
        if offset == 13 { "NZDT" } else { "NZST" }
    )
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// What a playtest is about, in a line: "Blacklist on Abandoned Mill, Paris".
fn about(modes: &str, maps: &str) -> String {
    match (modes.trim(), maps.trim()) {
        ("", "") => "any mode and map".into(),
        (m, "") => m.to_string(),
        ("", p) => format!("on {p}"),
        (m, p) => format!("{m} on {p}"),
    }
}

impl Coordinator {
    /// Posts `text` to `programme`'s Discord webhook, if it has one (in the background).
    pub(crate) async fn beta_discord(&self, programme: &str, text: String) {
        let url: Option<Option<String>> = sqlx::query_scalar("SELECT discord_webhook FROM beta_programmes WHERE id = ?")
            .bind(programme)
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten();
        let Some(url) = url.flatten().filter(|u| !u.is_empty()) else { return };
        // The tests keep the post; they never post.
        #[cfg(test)]
        {
            let _ = url;
            crate::beta_playtests::TEST_POSTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(text);
        }
        #[cfg(not(test))]
        tokio::spawn(async move {
            if let Err(e) = crate::alerts::post_webhook(&url, &text).await {
                tracing::warn!("beta Discord webhook: {e}");
            }
        });
    }

    /// Sets (or clears, with an empty one) a programme's Discord webhook. False: no such programme.
    pub(crate) async fn beta_set_discord(&self, programme: &str, url: &str) -> sqlx::Result<Result<bool, String>> {
        let url = url.trim();
        if !url.is_empty() {
            if let Err(e) = crate::alerts::valid_webhook(url) {
                return Ok(Err(e));
            }
        }
        let done = sqlx::query("UPDATE beta_programmes SET discord_webhook = ? WHERE id = ?")
            .bind((!url.is_empty()).then_some(url))
            .bind(programme)
            .execute(&self.pool)
            .await?;
        Ok(Ok(done.rows_affected() > 0))
    }

    /// Schedules (or changes) a playtest. Its id; `None`: no such playtest.
    pub(crate) async fn beta_playtest_save(&self, programme: &str, e: &PlaytestEdit, switches: &serde_json::Map<String, Value>, by: &str, now: i64) -> sqlx::Result<Option<i64>> {
        let switches = Value::Object(switches.clone()).to_string();
        let id = match e.id {
            Some(id) => {
                let done = sqlx::query(
                    "UPDATE beta_playtests SET starts_at = ?, minutes = ?, modes = ?, maps = ?, what = ?, min_players = ?, bots = ?, switches = ?,
                       told_24h = CASE WHEN starts_at != ? THEN 0 ELSE told_24h END, told_15m = CASE WHEN starts_at != ? THEN 0 ELSE told_15m END
                     WHERE id = ? AND programme = ? AND cancelled_at IS NULL",
                )
                .bind(e.starts_at)
                .bind(e.minutes)
                .bind(e.modes.trim())
                .bind(e.maps.trim())
                .bind(e.what.trim())
                .bind(e.min_players)
                .bind(e.bots)
                .bind(&switches)
                .bind(e.starts_at)
                .bind(e.starts_at)
                .bind(id)
                .bind(programme)
                .execute(&self.pool)
                .await?;
                if done.rows_affected() == 0 {
                    return Ok(None);
                }
                id
            }
            None => {
                sqlx::query_scalar(
                    "INSERT INTO beta_playtests (programme, starts_at, minutes, modes, maps, what, min_players, bots, switches, created_by, created_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                )
                .bind(programme)
                .bind(e.starts_at)
                .bind(e.minutes)
                .bind(e.modes.trim())
                .bind(e.maps.trim())
                .bind(e.what.trim())
                .bind(e.min_players)
                .bind(e.bots)
                .bind(&switches)
                .bind(by)
                .bind(now)
                .fetch_one(&self.pool)
                .await?
            }
        };
        let verb = if e.id.is_some() { "Playtest moved" } else { "Playtest scheduled" };
        self.beta_discord(programme, format!("{verb}: {} for {} min, {}.", nz_time(e.starts_at), e.minutes, about(&e.modes, &e.maps)))
            .await;
        Ok(Some(id))
    }

    /// Calls a playtest off, with why (members and Discord are told). False: no such playtest.
    pub(crate) async fn beta_playtest_cancel(&self, programme: &str, id: i64, reason: &str, now: i64) -> sqlx::Result<bool> {
        let done = sqlx::query("UPDATE beta_playtests SET cancelled_at = ?, cancel_reason = ? WHERE id = ? AND programme = ? AND cancelled_at IS NULL")
            .bind(now)
            .bind(reason.trim())
            .bind(id)
            .bind(programme)
            .execute(&self.pool)
            .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        let starts: i64 = sqlx::query_scalar("SELECT starts_at FROM beta_playtests WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        self.beta_discord(programme, format!("Playtest of {} called off: {}", nz_time(starts), reason.trim())).await;
        Ok(true)
    }

    /// A member's answer to a playtest: coming, maybe or cant.
    pub(crate) async fn beta_rsvp(&self, programme: &str, identity: &str, id: i64, answer: &str, now: i64) -> sqlx::Result<Result<Value, &'static str>> {
        let active: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM beta_members WHERE programme = ? AND identity = ? AND state = 'active'")
            .bind(programme)
            .bind(identity)
            .fetch_one(&self.pool)
            .await?;
        if active == 0 {
            return Ok(Err("Playtests are for the beta's active members."));
        }
        if !matches!(answer, "coming" | "maybe" | "cant") {
            return Ok(Err("Coming, maybe or can't."));
        }
        let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM beta_playtests WHERE id = ? AND programme = ? AND cancelled_at IS NULL AND starts_at + minutes * 60 > ?")
            .bind(id)
            .bind(programme)
            .bind(now)
            .fetch_one(&self.pool)
            .await?;
        if open == 0 {
            return Ok(Err("That playtest is over or called off."));
        }
        sqlx::query("INSERT INTO beta_playtest_answers (playtest_id, identity, answer, at) VALUES (?, ?, ?, ?) ON CONFLICT (playtest_id, identity) DO UPDATE SET answer = excluded.answer, at = excluded.at")
            .bind(id)
            .bind(identity)
            .bind(answer)
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(Ok(json!({ "playtest": id, "answer": answer })))
    }

    /// A member's playtests (`GET /v1/beta`): those not over within the next 30 days, with their
    /// answer.
    pub(crate) async fn beta_playtests_for(&self, programme: &str, identity: &str, now: i64) -> sqlx::Result<Vec<Value>> {
        let rows: Vec<(i64, i64, i64, String, String, String, Option<i64>, String, Option<String>)> = sqlx::query_as(
            "SELECT p.id, p.starts_at, p.minutes, p.modes, p.maps, p.what, p.cancelled_at, p.cancel_reason,
                    (SELECT a.answer FROM beta_playtest_answers a WHERE a.playtest_id = p.id AND a.identity = ?)
             FROM beta_playtests p WHERE p.programme = ? AND p.starts_at + p.minutes * 60 > ? AND p.starts_at < ? ORDER BY p.starts_at",
        )
        .bind(identity)
        .bind(programme)
        .bind(now)
        .bind(now + 30 * 86_400)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, starts_at, minutes, modes, maps, what, cancelled_at, reason, mine)| {
                json!({ "id": id, "starts_at": starts_at, "minutes": minutes, "about": about(&modes, &maps), "what": what,
                        "cancelled": cancelled_at.is_some(), "cancel_reason": reason, "now": starts_at <= now && cancelled_at.is_none(), "mine": mine })
            })
            .collect())
    }

    /// The playtest under way now on `programme`, and the next within a day: what the test
    /// server's answer carries (BP12, BP14, BP18).
    pub(crate) async fn beta_playtest_pulse(&self, programme: &str, now: i64) -> sqlx::Result<Value> {
        let rows: Vec<(i64, i64, i64, String, String, i64, String)> = sqlx::query_as(
            "SELECT id, starts_at, minutes, modes, maps, bots, switches FROM beta_playtests
             WHERE programme = ? AND cancelled_at IS NULL AND starts_at + minutes * 60 > ? AND starts_at < ? ORDER BY starts_at LIMIT 1",
        )
        .bind(programme)
        .bind(now)
        .bind(now + 86_400)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().next().map_or(Value::Null, |(id, starts_at, minutes, modes, maps, bots, switches)| {
            json!({ "id": id, "starts_at": starts_at, "ends_at": starts_at + minutes * 60, "now": starts_at <= now, "about": about(&modes, &maps),
                    "modes": modes, "maps": maps, "bots": bots, "switches": serde_json::from_str::<Value>(&switches).unwrap_or_else(|_| json!({})) })
        }))
    }

    /// The Beta page's playtests (the last 30 days and those to come), each with its answers,
    /// who's online on the test server now, and, once over, its summary.
    pub(crate) async fn beta_playtests_view(&self, programme: &str, now: i64) -> sqlx::Result<Value> {
        let server: Option<String> = sqlx::query_scalar("SELECT server_id FROM beta_programmes WHERE id = ?")
            .bind(programme)
            .fetch_optional(&self.pool)
            .await?
            .flatten();
        let rows: Vec<(i64, i64, i64, String, String, String, i64, i64, String, Option<i64>, String, String)> = sqlx::query_as(
            "SELECT id, starts_at, minutes, modes, maps, what, min_players, bots, switches, cancelled_at, cancel_reason, created_by FROM beta_playtests
             WHERE programme = ? AND starts_at > ? ORDER BY starts_at DESC LIMIT 100",
        )
        .bind(programme)
        .bind(now - 30 * 86_400)
        .fetch_all(&self.pool)
        .await?;
        let online: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM beta_members WHERE programme = ? AND state = 'active' AND last_seen > ?")
            .bind(programme)
            .bind(now - 180)
            .fetch_one(&self.pool)
            .await?;
        let mut out = Vec::new();
        for (id, starts_at, minutes, modes, maps, what, min_players, bots, switches, cancelled_at, reason, by) in rows {
            let answers: Vec<(String, String)> = sqlx::query_as(
                "SELECT COALESCE(m.name, a.identity), a.answer FROM beta_playtest_answers a LEFT JOIN beta_members m ON m.programme = ? AND m.identity = a.identity
                 WHERE a.playtest_id = ? ORDER BY a.answer, m.name",
            )
            .bind(programme)
            .bind(id)
            .fetch_all(&self.pool)
            .await?;
            let ends = starts_at + minutes * 60;
            let summary = match (&server, ends <= now && cancelled_at.is_none()) {
                (Some(server), true) => self.beta_playtest_summary(programme, server, starts_at, ends).await?,
                _ => Value::Null,
            };
            out.push(
                json!({ "id": id, "starts_at": starts_at, "minutes": minutes, "modes": modes, "maps": maps, "what": what, "min_players": min_players,
                "bots": bots, "switches": serde_json::from_str::<Value>(&switches).unwrap_or_else(|_| json!({})), "cancelled_at": cancelled_at,
                "cancel_reason": reason, "created_by": by, "answers": answers.into_iter().map(|(name, answer)| json!({ "name": name, "answer": answer })).collect::<Vec<_>>(),
                "summary": summary }),
            );
        }
        Ok(json!({ "playtests": out, "online": online }))
    }

    /// What happened in `from..to` on the test server: who played, matches, crashes, bug reports
    /// and the after-match answers.
    async fn beta_playtest_summary(&self, programme: &str, server: &str, from: i64, to: i64) -> sqlx::Result<Value> {
        let played: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT name FROM played_players WHERE server_id = ? AND last_at >= ? AND first_at <= ? AND name != '' ORDER BY name COLLATE NOCASE")
                .bind(server)
                .bind(from)
                .bind(to)
                .fetch_all(&self.pool)
                .await?;
        let count = |sql: String| {
            let pool = self.pool.clone();
            let server = server.to_string();
            async move { sqlx::query_scalar::<_, i64>(&sql).bind(server).bind(from).bind(to).fetch_one(&pool).await }
        };
        let matches = count("SELECT COUNT(*) FROM played_matches WHERE server_id = ? AND since BETWEEN ? AND ?".into()).await?;
        // Silent ends and Windows' teardown records are not crashes, as everywhere else.
        let crashes = count(format!(
            "SELECT COUNT(*) FROM session_events WHERE server_id = ? AND kind = 'crash' AND at BETWEEN ? AND ? AND {}",
            crate::crashes::NOT_TEARDOWN
        ))
        .await?;
        let bugs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM beta_feedback WHERE programme = ? AND kind = 'bug' AND at BETWEEN ? AND ?")
            .bind(programme)
            .bind(from)
            .bind(to + 3600)
            .fetch_one(&self.pool)
            .await?;
        let ratings: Vec<(String, i64)> = sqlx::query_as("SELECT lag, COUNT(*) FROM beta_ratings WHERE programme = ? AND at BETWEEN ? AND ? GROUP BY lag")
            .bind(programme)
            .bind(from)
            .bind(to + 3600)
            .fetch_all(&self.pool)
            .await?;
        Ok(json!({ "played": played, "matches": matches, "crashes": crashes, "bug_reports": bugs,
                   "lag": ratings.into_iter().filter(|(l, _)| !l.is_empty()).map(|(l, n)| (l, json!(n))).collect::<serde_json::Map<_, _>>() }))
    }

    /// The minute's round: a day and 15 minutes before each playtest, its notices (Discord), once.
    pub async fn beta_playtest_notices(&self, now: i64) -> sqlx::Result<()> {
        for (window, column, when) in [(86_400, "told_24h", "tomorrow"), (900, "told_15m", "in 15 minutes")] {
            let due: Vec<(i64, String, i64, i64, String, String, String)> = sqlx::query_as(&format!(
                "SELECT id, programme, starts_at, minutes, modes, maps, what FROM beta_playtests
                 WHERE cancelled_at IS NULL AND {column} = 0 AND starts_at > ? AND starts_at <= ?"
            ))
            .bind(now)
            .bind(now + window)
            .fetch_all(&self.pool)
            .await?;
            for (id, programme, starts_at, minutes, modes, maps, what) in due {
                sqlx::query(&format!("UPDATE beta_playtests SET {column} = 1 WHERE id = ?"))
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
                let what = if what.is_empty() { String::new() } else { format!(" What to test: {what}") };
                self.beta_discord(
                    &programme,
                    format!("Playtest {when}: {} for {minutes} min, {}.{what}", nz_time(starts_at), about(&modes, &maps)),
                )
                .await;
            }
        }
        Ok(())
    }
}

/// The tests' Discord posts.
#[cfg(test)]
pub static TEST_POSTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
mod tests {
    #[test]
    fn nz_time_follows_daylight_saving() {
        // 2026-11-26 00:00 UTC: NZDT (UTC+13).
        assert_eq!(super::nz_time(1_795_651_200), "2026-11-26 13:00 NZDT");
        // 2026-07-01 00:00 UTC: NZST (UTC+12).
        assert_eq!(super::nz_time(1_782_864_000), "2026-07-01 12:00 NZST");
    }

    #[tokio::test]
    async fn not_teardown_excludes_silent_ends_and_windows_teardown() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE t (detail TEXT)").execute(&pool).await.unwrap();
        for detail in [
            serde_json::json!({ "place": "Blacklist_DX11_game.exe+0x1234", "kind": "exception" }),
            serde_json::json!({ "place": "Blacklist_DX11_game.exe", "kind": "silent_end" }),
            serde_json::json!({ "place": "Blacklist_DX11_game.exe+0x125077d", "kind": "exception" }),
            serde_json::json!({ "place": "ntdll.dll+0x38fec", "kind": "exception" }),
            serde_json::json!({ "place": "ntdll.dll+0x4df7f", "kind": "exception" }),
        ] {
            sqlx::query("INSERT INTO t (detail) VALUES (?)").bind(detail.to_string()).execute(&pool).await.unwrap();
        }
        let kept: Vec<String> = sqlx::query_scalar(&format!("SELECT json_extract(detail, '$.place') FROM t WHERE {}", crate::crashes::NOT_TEARDOWN))
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(kept, vec!["Blacklist_DX11_game.exe+0x1234"]);
    }
}
