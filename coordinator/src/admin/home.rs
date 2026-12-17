//! The admin UI's Home and its search (0.5.7's admin redesign).
//!
//! * `GET /api/home?days=N` (1 to 30, default 10): the network day by day (players, play time,
//!   new players, crashes and the players they hit, joins into matches that worked or failed),
//!   the last 24 hours' fair-play signals by check and crash places, and the launchers refused
//!   as outdated that haven't signed in since. Kept a minute: Home is opened often, and the
//!   coordinator shares its machine with a game server. The live numbers (who's online, the
//!   servers, what's waiting) come from `/api/live` as before.
//! * `GET /api/search?q=`: players (as the Players page finds them), reports, support
//!   conversations and crash places matching `q`, a few of each, for the search box (Ctrl+K).

use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use axum::extract::Query;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use axum::Extension;
use axum::Router;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;

use super::internal;
use super::ok;
use super::Client;
use super::Shared;
use crate::players;
use crate::Coordinator;

/// How long Home's numbers are kept before they're read again.
const KEPT_FOR: Duration = Duration::from_secs(60);
/// The most days Home shows.
const MOST_DAYS: i64 = 30;
/// Results of each kind the search gives.
const FOUND: usize = 5;
/// The most characters searched for.
const LONGEST_QUERY: usize = 64;

pub(super) fn routes() -> Router<Shared> {
    Router::new().route("/home", get(home)).route("/search", get(search))
}

#[derive(Deserialize)]
struct HomeQuery {
    #[serde(default)]
    days: Option<i64>,
}

async fn home(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<HomeQuery>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let days = q.days.unwrap_or(10).clamp(1, MOST_DAYS);
    static KEPT: Mutex<Option<(Instant, i64, Value)>> = Mutex::new(None);
    if let Some((_, _, v)) = KEPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|(at, d, _)| *d == days && at.elapsed() < KEPT_FOR)
    {
        return ok(v.clone());
    }
    match c.home(days, identity::now()).await {
        Ok(v) => {
            *KEPT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((Instant::now(), days, v.clone()));
            ok(v)
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

async fn search(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<SearchQuery>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let text: String = q.q.trim().chars().take(LONGEST_QUERY).collect();
    if text.is_empty() {
        return ok(json!({ "players": [], "reports": [], "support": [], "crashes": [] }));
    }
    c.admin_search(&text).await.map_or_else(internal, ok)
}

/// `%text%` for LIKE, its wildcards taken as themselves (with `ESCAPE '\'`).
fn like(text: &str) -> String {
    format!("%{}%", text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
}

/// The fair-play meters from the day's events (detail, count, player's name, at): reports and
/// players per check, most first, leaving out what isn't evidence ([`crate::fair_play::noise_at`]).
fn fair_play_meters(rows: Vec<(String, i64, Option<String>, i64)>) -> Vec<(String, i64, i64)> {
    let mut by_check: std::collections::BTreeMap<String, (i64, std::collections::HashSet<Option<String>>)> = std::collections::BTreeMap::new();
    for (detail, count, name, at) in rows {
        let d: Value = serde_json::from_str(&detail).unwrap_or_default();
        if crate::fair_play::noise_at(&d, at).is_some() {
            continue;
        }
        let check = d["check"].as_str().unwrap_or("?").to_string();
        let entry = by_check.entry(check).or_default();
        entry.0 += count;
        if name.is_some() {
            entry.1.insert(name);
        }
    }
    let mut out: Vec<(String, i64, i64)> = by_check
        .into_iter()
        .map(|(check, (n, players))| (check, n, i64::try_from(players.len()).unwrap_or(i64::MAX)))
        .collect();
    out.sort_by_key(|(_, n, _)| std::cmp::Reverse(*n));
    out
}

impl Coordinator {
    /// Home's numbers for the last `days` days to `now` (see the module's notes).
    pub(crate) async fn home(&self, days: i64, now: i64) -> sqlx::Result<Value> {
        let today = now - now.rem_euclid(86_400);
        let since = today - (days - 1) * 86_400;
        let day_of = |at: i64| at - at.rem_euclid(86_400);

        // Players and play time each day (all servers; one person on two servers counts twice,
        // as the Players page counts accounts), and new players.
        let played: Vec<(i64, i64, i64)> =
            sqlx::query_as("SELECT day, COUNT(DISTINCT player), COALESCE(SUM(minutes), 0) FROM daily_players WHERE day >= ? GROUP BY day ORDER BY day")
                .bind(since)
                .fetch_all(&self.pool)
                .await?;
        let new: Vec<(i64, i64)> = sqlx::query_as("SELECT day, COUNT(*) FROM first_seen WHERE day >= ? GROUP BY day")
            .bind(since)
            .fetch_all(&self.pool)
            .await?;
        // Crashes, and the players they hit, by day.
        let crash_rows: Vec<(i64, String, i64)> = sqlx::query_as(&format!(
            "SELECT at - (at % 86400) AS d, COALESCE(name, server_id || ':' || player), COALESCE(SUM(count), 0)
               FROM session_events WHERE kind = 'crash' AND at >= ? AND {} GROUP BY d, 2",
            crate::crashes::NOT_TEARDOWN
        ))
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let mut crash_days: std::collections::BTreeMap<i64, (i64, std::collections::HashSet<String>)> = std::collections::BTreeMap::new();
        for (day, who, count) in crash_rows {
            let e = crash_days.entry(day).or_default();
            e.0 += count;
            e.1.insert(who);
        }
        // Games that ended with a crash's exit code and left no crash record (crashes.rs,
        // 0.5.9): counted apart, as they have no place; their players still count as players
        // whose game crashed that day.
        let exit_crashes: Vec<(i64, String)> = self
            .exit_crashes(since)
            .await?
            .into_iter()
            .filter(|x| !x.after_closing)
            .map(|x| {
                let who = if x.report.name.is_empty() {
                    format!("{}:{}", x.report.server, x.report.player)
                } else {
                    x.report.name.clone()
                };
                (day_of(x.report.at), who)
            })
            .collect();
        for (day, who) in &exit_crashes {
            crash_days.entry(*day).or_default().1.insert(who.clone());
        }
        // Joins into matches: the ones that got in (not a host migration's) and the ones that
        // failed to connect (CONNECTION_FAILED, the add-on's "never got in"; not the game's own
        // room), as scripts/join-stats.sh counts them.
        let joins: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT at - (at % 86400) AS d,
                    SUM(kind = 'join'), SUM(kind = 'join_failed')
               FROM session_events
              WHERE at >= ? AND kind IN ('join', 'join_failed') AND json_extract(detail, '$.room_kind') = 'match'
                AND ((kind = 'join' AND COALESCE(json_extract(detail, '$.via'), '') <> 'migration')
                  OR (kind = 'join_failed' AND json_extract(detail, '$.code') IN ('0xb08a1a05', '0x00000000')
                      AND COALESCE(json_extract(detail, '$.own'), 0) = 0))
              GROUP BY d",
        )
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let series: Vec<Value> = (0..days)
            .map(|i| {
                let day = since + i * 86_400;
                let (players, minutes) = played.iter().find(|(d, ..)| *d == day).map_or((0, 0), |(_, p, m)| (*p, *m));
                let new_players = new.iter().find(|(d, _)| *d == day).map_or(0, |(_, n)| *n);
                let (crash_count, crash_players) = crash_days.get(&day).map_or((0, 0), |(c, p)| (*c, i64::try_from(p.len()).unwrap_or(i64::MAX)));
                let (joined, failed) = joins.iter().find(|(d, ..)| *d == day).map_or((0, 0), |(_, j, f)| (*j, *f));
                let exit_only = exit_crashes.iter().filter(|(d, _)| *d == day).count();
                json!({
                    "day": day, "players": players, "minutes": minutes, "new_players": new_players,
                    "crashes": crash_count, "crash_players": crash_players, "exit_crashes": exit_only,
                    "joined": joined, "join_failed": failed,
                })
            })
            .collect();

        // The last 24 hours (mods loaded with the game left out, and 0.5.8's weapon and health
        // noise: not evidence).
        let day_ago = now - 86_400;
        let fair_play_rows: Vec<(String, i64, Option<String>, i64)> = sqlx::query_as(
            "SELECT detail, count, name, at FROM session_events WHERE kind = 'fair_play' AND at >= ?
                 AND COALESCE(json_extract(detail, '$.check'), '') != 'mods'",
        )
        .bind(day_ago)
        .fetch_all(&self.pool)
        .await?;
        let fair_play = fair_play_meters(fair_play_rows);
        let crash_places: Vec<(String, i64, i64, String)> = sqlx::query_as(&format!(
            "SELECT COALESCE(json_extract(detail, '$.place'), '?') AS p, COALESCE(SUM(count), 0), COUNT(DISTINCT name),
                    COALESCE(group_concat(DISTINCT name), '')
               FROM session_events WHERE kind = 'crash' AND at >= ? AND {} GROUP BY p ORDER BY 2 DESC LIMIT 5",
            crate::crashes::NOT_TEARDOWN
        ))
        .bind(day_ago)
        .fetch_all(&self.pool)
        .await?;
        // Launchers and games refused as outdated, and of those, the ones not signed in since.
        let (outdated, still_out): (i64, i64) = sqlx::query_as(
            "WITH r AS (SELECT name, MAX(last_at) AS last FROM session_events
                         WHERE kind = 'signin_refused' AND json_extract(detail, '$.reason') = 'outdated' AND at >= ?1 AND name IS NOT NULL
                         GROUP BY name)
             SELECT COUNT(*), COALESCE(SUM(NOT EXISTS (SELECT 1 FROM session_events s
                                                        WHERE s.kind = 'signin' AND s.at > r.last AND s.at >= ?1 AND s.name = r.name)), 0)
               FROM r",
        )
        .bind(day_ago)
        .fetch_one(&self.pool)
        .await?;

        Ok(json!({
            "now": now,
            "today": day_of(now),
            "days": series,
            "fair_play": fair_play.into_iter().map(|(check, n, players)| json!({ "check": check, "count": n, "players": players })).collect::<Vec<_>>(),
            "crash_places": crash_places
                .into_iter()
                .map(|(place, n, players, names)| json!({
                    "place": place, "count": n, "players": players,
                    "names": names.split(',').filter(|n| !n.is_empty()).take(3).collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
            "outdated": { "refused": outdated, "not_back": still_out },
        }))
    }

    /// The search box's results for `text` (see the module's notes).
    pub(crate) async fn admin_search(&self, text: &str) -> sqlx::Result<Value> {
        let found = self
            .player_list(&players::ListQuery {
                q: text.to_string(),
                server: String::new(),
                online: String::new(),
                banned: String::new(),
                sort: String::new(),
                page: 0,
            })
            .await?;
        let players: Vec<Value> = found["players"].as_array().into_iter().flatten().take(FOUND).cloned().collect();
        let pattern = like(text);
        let reports: Vec<(String, i64, String, String, String, String)> = sqlx::query_as(
            "SELECT id, created_at, player_name, comment, status, problems FROM player_reports
              WHERE player_name LIKE ?1 ESCAPE '\\' OR comment LIKE ?1 ESCAPE '\\' OR id = ?2
              ORDER BY created_at DESC LIMIT ?3",
        )
        .bind(&pattern)
        .bind(text)
        .bind(i64::try_from(FOUND).unwrap_or(5))
        .fetch_all(&self.pool)
        .await?;
        let support: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT identity, name, status, updated_at FROM support_threads
              WHERE name LIKE ?1 ESCAPE '\\' OR identity = ?2
                 OR identity IN (SELECT identity FROM support_messages WHERE body LIKE ?1 ESCAPE '\\' ORDER BY id DESC LIMIT 50)
              ORDER BY updated_at DESC LIMIT ?3",
        )
        .bind(&pattern)
        .bind(text)
        .bind(i64::try_from(FOUND).unwrap_or(5))
        .fetch_all(&self.pool)
        .await?;
        // Crash places of the last 14 days whose place or player matches (silent ends left out:
        // not crashes, and their place is only the game's executable).
        let crashes: Vec<(String, i64, i64, i64)> = sqlx::query_as(
            "SELECT COALESCE(json_extract(detail, '$.place'), '?') AS p, COALESCE(SUM(count), 0), COUNT(DISTINCT name), MAX(at)
               FROM session_events
              WHERE kind = 'crash' AND at >= ?2
                AND COALESCE(json_extract(detail, '$.kind'), 'exception') != 'silent_end'
                AND (json_extract(detail, '$.place') LIKE ?1 ESCAPE '\\' OR name LIKE ?1 ESCAPE '\\')
              GROUP BY p ORDER BY 4 DESC LIMIT ?3",
        )
        .bind(&pattern)
        .bind(identity::now() - crate::archive::LIVE_FOR)
        .bind(i64::try_from(FOUND).unwrap_or(5))
        .fetch_all(&self.pool)
        .await?;
        Ok(json!({
            "players": players,
            "reports": reports
                .into_iter()
                .map(|(id, at, name, comment, status, problems)| json!({
                    "id": id, "at": at, "name": name, "status": status,
                    "comment": comment.chars().take(140).collect::<String>(),
                    "problems": serde_json::from_str::<Value>(&problems).unwrap_or(Value::Null),
                }))
                .collect::<Vec<_>>(),
            "support": support
                .into_iter()
                .map(|(identity, name, status, at)| json!({ "identity": identity, "name": name, "status": status, "at": at }))
                .collect::<Vec<_>>(),
            "crashes": crashes
                .into_iter()
                .map(|(place, n, players, last)| json!({ "place": place, "count": n, "players": players, "last": last }))
                .collect::<Vec<_>>(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fair_play_meters_leave_noise_out() {
        let at = 2_000_000_000;
        let row = |check: &str, detail: &str, name: &str| (json!({ "check": check, "detail": detail }).to_string(), 1, Some(name.to_string()), at);
        let old_pawn = (
            json!({ "check": "pawn", "detail": "own character: m_bStateInvisible" }).to_string(),
            1,
            Some("E".to_string()),
            1_795_658_399,
        );
        let gun = "live weapons with a cheat switch on: m_bUnlimitedAmmo on 1 weapon (ADV_Merc_LMG_U100)";
        let meters = fair_play_meters(vec![
            row("weapon", gun, "A"),
            row("weapon", gun, "B"),
            row("held", "health put back up right after a hit, 3 times this match (now 35, the hit left 34)", "A"),
            old_pawn,
            row("tools", "known cheat tools running with the game: Cheat Engine", "C"),
            row("tools", "known cheat tools running with the game: Cheat Engine", "C"),
            row("teleport", "own character jumped 2 times", "D"),
        ]);
        assert_eq!(meters, vec![("tools".to_string(), 2, 1), ("teleport".to_string(), 1, 1)]);
    }
}
