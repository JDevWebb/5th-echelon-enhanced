//! What an admin sees of players: play sessions (`play_sessions`), bans (`bans`) and the
//! matches each played (`match_players`), and the roster sent to the coordinator.

use serde::Serialize;

use super::run;
use super::Result;
use super::Storage;

/// SQL for the current time in Unix seconds.
const NOW: &str = "CAST(strftime('%s', 'now') AS INTEGER)";

/// SQL: an ended session that may go: not a match, or one the coordinator took (or that
/// waited for it two days).
pub(super) const DONE_WITH: &str = "(peak_players < 2 OR reported = 1 OR destroyed_at < datetime('now', '-2 days'))";

/// A sign-in this soon after the last sign-out carries on that session (a reconnect, a
/// restarted game).
pub const RESUME_WITHIN_SECS: i64 = 120;

/// A ban on a player.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Ban {
    pub reason: String,
    /// Unix seconds; `None` for good.
    pub until: Option<i64>,
    pub at: i64,
}

/// A player as the coordinator's admin UI lists them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlayerRecord {
    pub id: u32,
    pub name: String,
    /// Their identity's public key (the global id the heartbeat already lists for online
    /// players): the same person on every server.
    pub identity: Option<String>,
    pub created_at: i64,
    pub last_seen: Option<i64>,
    pub online: bool,
    pub play_seconds: i64,
    /// Time in matches of two players or more (R2), beside the signed-in time above.
    pub match_seconds: i64,
    pub sessions: u32,
    pub matches: u32,
    pub banned: Option<Ban>,
    /// Their PC's hardware ids, hashed, from a sign-in lately (memory only: `hardware.rs`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hardware: Vec<crate::hardware::Id>,
    /// Their PC is a virtual machine: its maker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm: Option<String>,
}

/// A play session as sent to the coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct PlaySession {
    pub id: i64,
    pub player: u32,
    pub start: i64,
    /// `None` while still playing.
    pub end: Option<i64>,
}

/// A finished match, as sent to the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedMatch {
    /// The game session's id here, to mark it reported once sent.
    pub id: u32,
    pub attributes: String,
    pub started: i64,
    pub ended: i64,
    pub players: u32,
}

/// Whose stints under way [`close_stints`] closes (R2's match time).
#[derive(Debug, Clone, Copy)]
pub(super) enum Stints {
    /// A player's, in any match (their game is gone).
    User(u32),
    /// A player's in one match (they left it).
    UserInGame(u32, u32),
    /// A player's in every match but one (they're in that one now: one match at a time).
    UserExceptGame(u32, u32),
    /// Everyone's in one match (it ended).
    Game(u32),
    /// Everyone's in every match that has ended.
    EndedGames,
    /// Everyone's (the server starting: nothing is under way).
    All,
}

/// Where a stint ends: now, but at most 90 s past its last minute's mark (an end said late, or
/// never, adds no more than that), or at that mark (the server was down since).
#[derive(Debug, Clone, Copy)]
pub(super) enum StintEnd {
    Now,
    LastSeen,
}

/// A player's time in matches (R2), for `u` (users): the closed stints kept on the account, and
/// the stints under way. Only matches that reached two players count.
pub(super) const MATCH_SECONDS: &str = "(u.match_seconds + COALESCE((SELECT SUM(MAX(0, COALESCE(mp.seen_at, mp.stint_start) - mp.stint_start))
    FROM match_players mp JOIN game_sessions g ON g.id = mp.game_id
    WHERE mp.user_id = u.id AND mp.stint_start IS NOT NULL AND g.peak_players >= 2), 0))";

/// Closes stints under way (R2): each one's length goes onto its player's account when its
/// match reached two players, and the stint is no longer under way. On `conn`, so it can be part
/// of a caller's transaction.
pub(super) async fn close_stints(conn: &mut sqlx::SqliteConnection, which: Stints, end: StintEnd) -> sqlx::Result<()> {
    let (filter, binds): (&str, Vec<u32>) = match which {
        Stints::User(u) => ("mp.user_id = ?", vec![u]),
        Stints::UserInGame(u, g) => ("mp.user_id = ? AND mp.game_id = ?", vec![u, g]),
        Stints::UserExceptGame(u, g) => ("mp.user_id = ? AND mp.game_id != ?", vec![u, g]),
        Stints::Game(g) => ("mp.game_id = ?", vec![g]),
        Stints::EndedGames => ("mp.game_id IN (SELECT id FROM game_sessions WHERE destroyed_at IS NOT NULL)", vec![]),
        Stints::All => ("1", vec![]),
    };
    let until = match end {
        StintEnd::Now => format!("MIN({NOW}, COALESCE(mp.seen_at, mp.stint_start) + 90)"),
        StintEnd::LastSeen => "COALESCE(mp.seen_at, mp.stint_start)".to_string(),
    };
    // The permanent history first (retention, 0.5.7): the match, then each closing stint's time
    // added to its player's row in it.
    let started = "CAST(strftime('%s', g.created_at) AS INTEGER)";
    let history = format!(
        "INSERT INTO match_history (game_id, started_at, ended_at, peak_players, private, attributes)
         SELECT g.id, {started}, MAX({until}), g.peak_players, COALESCE(g.is_private, 0), COALESCE(g.attributes, '')
         FROM match_players mp JOIN game_sessions g ON g.id = mp.game_id
         WHERE mp.stint_start IS NOT NULL AND g.peak_players >= 2 AND {filter}
         GROUP BY g.id
         ON CONFLICT (game_id, started_at) DO UPDATE SET ended_at = MAX(ended_at, excluded.ended_at), peak_players = MAX(peak_players, excluded.peak_players)"
    );
    let mut q = sqlx::query(&history);
    for b in &binds {
        q = q.bind(*b);
    }
    q.execute(&mut *conn).await?;
    let history_players = format!(
        "INSERT INTO match_history_players (match_id, user_id, seconds, stints)
         SELECT h.id, mp.user_id, MAX(0, {until} - mp.stint_start), 1
         FROM match_players mp JOIN game_sessions g ON g.id = mp.game_id JOIN match_history h ON h.game_id = g.id AND h.started_at = {started}
         WHERE mp.stint_start IS NOT NULL AND g.peak_players >= 2 AND {filter}
         ON CONFLICT (match_id, user_id) DO UPDATE SET seconds = seconds + excluded.seconds, stints = stints + 1"
    );
    let mut q = sqlx::query(&history_players);
    for b in &binds {
        q = q.bind(*b);
    }
    q.execute(&mut *conn).await?;
    let add = format!(
        "UPDATE users SET match_seconds = match_seconds + (
            SELECT COALESCE(SUM(MAX(0, {until} - mp.stint_start)), 0) FROM match_players mp JOIN game_sessions g ON g.id = mp.game_id
            WHERE mp.user_id = users.id AND mp.stint_start IS NOT NULL AND g.peak_players >= 2 AND {filter})
         WHERE id IN (SELECT mp.user_id FROM match_players mp WHERE mp.stint_start IS NOT NULL AND {filter})"
    );
    let mut q = sqlx::query(&add);
    for b in binds.iter().chain(&binds) {
        q = q.bind(*b);
    }
    q.execute(&mut *conn).await?;
    let clear = format!(
        "UPDATE match_players SET stint_start = NULL
         WHERE stint_start IS NOT NULL AND (game_id, user_id) IN (SELECT mp.game_id, mp.user_id FROM match_players mp WHERE mp.stint_start IS NOT NULL AND {filter})"
    );
    let mut q = sqlx::query(&clear);
    for b in &binds {
        q = q.bind(*b);
    }
    q.execute(&mut *conn).await?;
    Ok(())
}

impl Storage {
    /// Closes stints under way (R2, [`close_stints`]) on its own connection.
    pub(super) async fn close_stints(&self, which: Stints, end: StintEnd) -> sqlx::Result<()> {
        let mut conn = self.pool.acquire().await?;
        close_stints(&mut conn, which, end).await
    }

    /// Deletes a match from the history (an admin's `delete_match`): the server's room `game_id`
    /// made at `started_at` (Unix seconds), as the coordinator names a match. Whether there was one.
    /// The hours it gave stay on the accounts (a deleted match's review is over, not its play).
    pub async fn delete_match_history(&self, game_id: u32, started_at: i64) -> Result<bool> {
        let done = sqlx::query("DELETE FROM match_history WHERE game_id = ? AND started_at = ?")
            .bind(game_id)
            .bind(started_at)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// A player's match history, newest first: (game id, started, ended, seconds, stints).
    pub async fn match_history_of(&self, user_id: u32) -> Result<Vec<(i64, i64, i64, i64, i64)>> {
        Ok(sqlx::query_as(
            "SELECT h.game_id, h.started_at, h.ended_at, p.seconds, p.stints FROM match_history_players p JOIN match_history h ON h.id = p.match_id
             WHERE p.user_id = ? ORDER BY h.started_at DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Each named account's time in matches (R2's PlayerHours): names matched ignoring case,
    /// unknown ones left out; (the account's own spelling, seconds).
    pub async fn match_seconds_of(&self, names: &[String]) -> Result<Vec<(String, i64)>> {
        if names.is_empty() {
            return Ok(vec![]);
        }
        let sql = format!(
            "SELECT u.username, {MATCH_SECONDS} FROM users u
             WHERE u.ubi_id IS NOT NULL AND u.ubi_id != '' AND u.username COLLATE NOCASE IN ({})",
            vec!["?"; names.len()].join(",")
        );
        let mut q = sqlx::query_as::<_, (String, i64)>(&sql);
        for n in names {
            q = q.bind(n);
        }
        Ok(q.fetch_all(&self.pool).await?)
    }

    /// Adds `seconds` of match time to the account named `who` (or with that id), for
    /// `--add-match-hours`. Whether there was one.
    pub async fn add_match_seconds(&self, who: &str, seconds: i64) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE users SET match_seconds = match_seconds + ?1
             WHERE ubi_id IS NOT NULL AND ubi_id != '' AND (username = ?2 COLLATE NOCASE OR CAST(id AS TEXT) = ?2)",
        )
        .bind(seconds.max(0))
        .bind(who)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Whether an import file (its hash) was applied before; notes it as applied when not.
    pub async fn note_match_hours_import(&self, digest: &str, lines: i64) -> Result<bool> {
        let done = sqlx::query(&format!("INSERT OR IGNORE INTO match_hours_imports (digest, applied_at, lines) VALUES (?, {NOW}, ?)"))
            .bind(digest)
            .bind(lines)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() == 0)
    }

    /// Every player account's time in matches, sorted, for the spread (`--match-hours-spread`).
    pub async fn all_match_seconds(&self) -> Result<Vec<i64>> {
        let sql = format!("SELECT {MATCH_SECONDS} AS s FROM users u WHERE u.ubi_id IS NOT NULL AND u.ubi_id != '' ORDER BY s");
        Ok(sqlx::query_scalar(&sql).fetch_all(&self.pool).await?)
    }

    /// `user_id` signed in to the game: a new play session, or the last one carried on
    /// when it ended moments ago. True for a new one.
    pub fn start_play(&self, user_id: u32) -> Result<bool> {
        run(async {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            let open: Option<i64> = sqlx::query_scalar("SELECT id FROM play_sessions WHERE user_id = ? AND ended_at IS NULL ORDER BY id DESC LIMIT 1")
                .bind(user_id)
                .fetch_optional(&mut *tx)
                .await?;
            if open.is_some() {
                // Still open: another connection of the same game.
                tx.commit().await?;
                return Ok(false);
            }
            let resumed = sqlx::query(&format!(
                "UPDATE play_sessions SET ended_at = NULL, seen_at = {NOW}, changed_at = {NOW}
                 WHERE id = (SELECT id FROM play_sessions WHERE user_id = ? ORDER BY id DESC LIMIT 1) AND ended_at >= {NOW} - ?"
            ))
            .bind(user_id)
            .bind(RESUME_WITHIN_SECS)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                > 0;
            if !resumed {
                sqlx::query(&format!(
                    "INSERT INTO play_sessions (user_id, started_at, seen_at, changed_at) VALUES (?, {NOW}, {NOW}, {NOW})"
                ))
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok::<_, sqlx::Error>(!resumed)
        })?
        .map_err(Into::into)
    }

    /// `user_id`'s game connection closed: their play session ends now.
    pub fn end_play(&self, user_id: u32) -> Result<()> {
        run(sqlx::query(&format!(
            "UPDATE play_sessions SET ended_at = {NOW}, seen_at = {NOW}, changed_at = {NOW} WHERE user_id = ? AND ended_at IS NULL"
        ))
        .bind(user_id)
        .execute(&self.pool))??;
        Ok(())
    }

    /// `user_id`'s last play session: when it started, and ended (0 while still going).
    pub fn last_play_session(&self, user_id: u32) -> Result<Option<(i64, i64)>> {
        let row: Option<(i64, Option<i64>)> = run(sqlx::query_as("SELECT started_at, ended_at FROM play_sessions WHERE user_id = ? ORDER BY id DESC LIMIT 1")
            .bind(user_id)
            .fetch_optional(&self.pool))??;
        Ok(row.map(|(start, end)| (start, end.unwrap_or(0))))
    }

    /// How many reports `user_id` sent in the last day.
    pub async fn reports_today(&self, user_id: u32) -> Result<i64> {
        Ok(sqlx::query_scalar(&format!("SELECT COUNT(*) FROM report_log WHERE user_id = ? AND at > {NOW} - 86400"))
            .bind(user_id)
            .fetch_one(&self.pool)
            .await?)
    }

    /// How much the reports waiting for the coordinator take.
    pub async fn report_outbox_bytes(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT COALESCE(SUM(length(body)), 0) FROM report_outbox").fetch_one(&self.pool).await?)
    }

    /// Keeps what `user_id`'s game uploaded of `type_id` (gzip), replacing the last, for the
    /// coordinator.
    pub async fn save_content(&self, user_id: u32, type_id: u32, gzip: &[u8], size: usize) -> Result<()> {
        sqlx::query(&format!(
            "INSERT INTO player_content (user_id, type_id, size, gzip, updated_at, sent) VALUES (?, ?, ?, ?, {NOW}, 0)
             ON CONFLICT (user_id, type_id) DO UPDATE SET size = excluded.size, gzip = excluded.gzip, updated_at = excluded.updated_at, sent = 0"
        ))
        .bind(user_id)
        .bind(type_id)
        .bind(i64::try_from(size).unwrap_or(i64::MAX))
        .bind(gzip)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Whether `user_id` has content of `type_id` here.
    pub async fn has_content(&self, user_id: u32, type_id: u32) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM player_content WHERE user_id = ? AND type_id = ?")
            .bind(user_id)
            .bind(type_id)
            .fetch_one(&self.pool)
            .await?
            > 0)
    }

    /// The oldest content the coordinator hasn't got: (user, type, size, gzip, updated_at).
    pub async fn next_unsent_content(&self) -> Result<Option<(u32, u32, i64, Vec<u8>, i64)>> {
        Ok(
            sqlx::query_as("SELECT user_id, type_id, size, gzip, updated_at FROM player_content WHERE sent = 0 ORDER BY updated_at LIMIT 1")
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// The coordinator has `user_id`'s content of `type_id` as of `updated_at` (a newer one
    /// since still goes).
    pub async fn content_sent(&self, user_id: u32, type_id: u32, updated_at: i64) -> Result<()> {
        sqlx::query("UPDATE player_content SET sent = 1 WHERE user_id = ? AND type_id = ? AND updated_at = ?")
            .bind(user_id)
            .bind(type_id)
            .bind(updated_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Queues `user_id`'s report for the coordinator, and notes they sent one (not for the
    /// game's log the server asked for, `counted` false: that's limited apart). Answers false,
    /// queuing nothing, when they've sent `per_day` today (if counted) or the outbox would pass
    /// `max_outbox` bytes, or `max_player` of theirs: checked in the same transaction as the
    /// insert, so reports sent at once can't all pass the check before any is counted.
    #[allow(clippy::too_many_arguments)]
    pub async fn queue_report(&self, user_id: u32, id: &str, body: &str, counted: bool, per_day: i64, max_outbox: i64, max_player: i64) -> Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let today: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM report_log WHERE user_id = ? AND at > {NOW} - 86400"))
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        let waiting: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(length(body)), 0) FROM report_outbox").fetch_one(&mut *tx).await?;
        let theirs: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(length(body)), 0) FROM report_outbox WHERE user_id = ?")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        let size = body.len() as i64;
        if (counted && today >= per_day) || waiting + size > max_outbox || theirs + size > max_player {
            return Ok(false);
        }
        sqlx::query(&format!("INSERT INTO report_outbox (id, body, created_at, user_id) VALUES (?, ?, {NOW}, ?)"))
            .bind(id)
            .bind(body)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        if counted {
            sqlx::query(&format!("INSERT INTO report_log (user_id, at) VALUES (?, {NOW})"))
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(&format!("DELETE FROM report_log WHERE at < {NOW} - 86400")).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The oldest report waiting for the coordinator; ones waiting over a week are dropped.
    pub async fn next_report(&self) -> Result<Option<(String, String)>> {
        sqlx::query(&format!("DELETE FROM report_outbox WHERE created_at < {NOW} - 7 * 86400"))
            .execute(&self.pool)
            .await?;
        Ok(sqlx::query_as("SELECT id, body FROM report_outbox ORDER BY created_at, id LIMIT 1")
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Puts a waiting report behind the others (the coordinator wouldn't take it just now), so
    /// it holds none of them up.
    pub async fn defer_report(&self, id: &str) -> Result<()> {
        sqlx::query(&format!(
            "UPDATE report_outbox SET created_at = MAX((SELECT MAX(created_at) FROM report_outbox) + 1, {NOW}) WHERE id = ?"
        ))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The coordinator has the report.
    pub async fn report_sent(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM report_outbox WHERE id = ?").bind(id).execute(&self.pool).await?;
        Ok(())
    }

    /// Every minute: the open play sessions are still going.
    pub fn touch_play(&self) -> Result<()> {
        run(sqlx::query(&format!("UPDATE play_sessions SET seen_at = {NOW} WHERE ended_at IS NULL")).execute(&self.pool))??;
        // The stints in matches still under way (R2).
        run(sqlx::query(&format!(
            "UPDATE match_players SET seen_at = {NOW} WHERE stint_start IS NOT NULL AND game_id IN (SELECT id FROM game_sessions WHERE destroyed_at IS NULL)"
        ))
        .execute(&self.pool))??;
        Ok(())
    }

    /// At start: sessions the server never saw end (it stopped) ended when last seen.
    pub fn close_stale_play(&self) -> Result<()> {
        run(sqlx::query(&format!("UPDATE play_sessions SET ended_at = seen_at, changed_at = {NOW} WHERE ended_at IS NULL")).execute(&self.pool))??;
        Ok(())
    }

    /// Play sessions changed at or after `since` (Unix seconds), oldest change first: up
    /// to `limit` of them, after the first `skip`.
    pub fn play_sessions_changed_since(&self, since: i64, limit: u32, skip: u32) -> Result<Vec<PlaySession>> {
        Ok(run(sqlx::query_as(
            "SELECT id, user_id AS player, started_at AS start, ended_at AS end FROM play_sessions WHERE changed_at >= ? ORDER BY changed_at, id LIMIT ? OFFSET ?",
        )
        .bind(since)
        .bind(limit)
        .bind(skip)
        .fetch_all(&self.pool))??)
    }

    /// The server's clock, in Unix seconds, as SQLite has it.
    pub fn now(&self) -> Result<i64> {
        Ok(run(sqlx::query_scalar(&format!("SELECT {NOW}")).fetch_one(&self.pool))??)
    }

    /// Players for the coordinator: all of them (`only` None), or those listed. The
    /// server's own accounts are left out.
    pub fn player_records(&self, only: Option<&[u32]>) -> Result<Vec<PlayerRecord>> {
        if only.is_some_and(<[u32]>::is_empty) {
            return Ok(vec![]);
        }
        let filter = only.map_or_else(String::new, |ids| format!("AND u.id IN ({})", vec!["?"; ids.len()].join(",")));
        let sql = format!(
            "SELECT u.id, u.username, u.global_id,
                    COALESCE(CAST(strftime('%s', u.created_at) AS INTEGER), 0),
                    COALESCE((SELECT MAX(COALESCE(p.ended_at, p.seen_at)) FROM play_sessions p WHERE p.user_id = u.id),
                             CAST(strftime('%s', u.last_login) AS INTEGER)),
                    COALESCE(u.is_online, 0),
                    COALESCE((SELECT SUM(COALESCE(p.ended_at, p.seen_at) - p.started_at) FROM play_sessions p WHERE p.user_id = u.id), 0),
                    {MATCH_SECONDS},
                    (SELECT COUNT(*) FROM play_sessions p WHERE p.user_id = u.id),
                    u.matches_played,
                    b.reason, b.until, b.created_at
             FROM users u LEFT JOIN bans b ON b.user_id = u.id
             WHERE u.ubi_id IS NOT NULL AND u.ubi_id != '' {filter}
             ORDER BY u.id"
        );
        type Row = (
            u32,
            String,
            Option<String>,
            i64,
            Option<i64>,
            bool,
            i64,
            i64,
            u32,
            u32,
            Option<String>,
            Option<i64>,
            Option<i64>,
        );
        let mut query = sqlx::query_as::<_, Row>(&sql);
        for id in only.unwrap_or_default() {
            query = query.bind(id);
        }
        let rows = run(query.fetch_all(&self.pool))??;
        Ok(rows
            .into_iter()
            .map(
                |(id, name, global_id, created_at, last_seen, online, play_seconds, match_seconds, sessions, matches, reason, until, at)| {
                    let (hardware, vm) = crate::hardware::of(id);
                    PlayerRecord {
                        id,
                        name,
                        identity: global_id,
                        created_at,
                        last_seen,
                        online,
                        play_seconds: play_seconds.max(0),
                        match_seconds: match_seconds.max(0),
                        sessions,
                        matches,
                        banned: at.map(|at| Ban {
                            reason: reason.unwrap_or_default(),
                            until,
                            at,
                        }),
                        hardware,
                        vm,
                    }
                },
            )
            .collect())
    }

    /// Bans `user_id` until `until` (Unix seconds; for good when `None`), replacing any ban.
    pub async fn ban(&self, user_id: u32, reason: &str, until: Option<i64>) -> Result<()> {
        sqlx::query(&format!(
            "INSERT INTO bans (user_id, reason, until, created_at) VALUES (?, ?, ?, {NOW})
             ON CONFLICT (user_id) DO UPDATE SET reason = excluded.reason, until = excluded.until, created_at = excluded.created_at"
        ))
        .bind(user_id)
        .bind(reason)
        .bind(until)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Lifts a ban. True when there was one.
    pub async fn unban(&self, user_id: u32) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM bans WHERE user_id = ?").bind(user_id).execute(&self.pool).await?.rows_affected() > 0)
    }

    /// The ban keeping `user_id` out now, if any; one that ran out is lifted.
    pub async fn active_ban(&self, user_id: u32) -> Result<Option<Ban>> {
        sqlx::query(&format!("DELETE FROM bans WHERE user_id = ? AND until IS NOT NULL AND until <= {NOW}"))
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(sqlx::query_as("SELECT reason, until, created_at AS at FROM bans WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// [`Self::active_ban`], for the game service's thread.
    pub fn banned(&self, user_id: u32) -> Result<bool> {
        run(async { Ok::<_, eyre::Error>(self.active_ban(user_id).await?.is_some()) })?
    }

    /// `user_id` is in match `game_id` (a session of room kind 0). Counts the match for
    /// each player once a second one is in it. True when that made it a match.
    pub fn note_match_player(&self, game_id: u32, user_id: u32) -> Result<bool> {
        run(async {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            let is_match: Option<String> = sqlx::query_scalar("SELECT attributes FROM game_sessions WHERE id = ? AND destroyed_at IS NULL")
                .bind(game_id)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
            if !is_match.as_deref().is_some_and(|a| crate::game_session::match_mode(a).is_some()) {
                return Ok(false);
            }
            let added = sqlx::query("INSERT OR IGNORE INTO match_players (game_id, user_id) VALUES (?, ?)")
                .bind(game_id)
                .bind(user_id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                > 0;
            // Their time in it starts (R2): a new player's, or a rejoin's (a stint closed when
            // they left). A player is in one match at a time: one they were in before is left.
            close_stints(&mut tx, Stints::UserExceptGame(user_id, game_id), StintEnd::Now).await?;
            sqlx::query(&format!(
                "UPDATE match_players SET stint_start = {NOW}, seen_at = {NOW} WHERE game_id = ? AND user_id = ? AND stint_start IS NULL"
            ))
            .bind(game_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
            if !added {
                tx.commit().await?;
                return Ok(false);
            }
            let players: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM match_players WHERE game_id = ?")
                .bind(game_id)
                .fetch_one(&mut *tx)
                .await?;
            sqlx::query("UPDATE game_sessions SET peak_players = ? WHERE id = ?")
                .bind(players)
                .bind(game_id)
                .execute(&mut *tx)
                .await?;
            let counted = match players {
                2 => "UPDATE users SET matches_played = matches_played + 1 WHERE id IN (SELECT user_id FROM match_players WHERE game_id = ?)",
                n if n > 2 => "UPDATE users SET matches_played = matches_played + 1 WHERE id = ?",
                _ => "",
            };
            if !counted.is_empty() {
                let id = if players == 2 { game_id } else { user_id };
                sqlx::query(counted).bind(id).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            Ok::<_, sqlx::Error>(players == 2)
        })?
        .map_err(Into::into)
    }

    /// Matches that ended with at least two players and haven't been reported (the oldest,
    /// at most 200). They stay unreported until [`Self::mark_matches_reported_async`], so a
    /// coordinator out of reach loses none.
    pub async fn finished_matches_async(&self) -> Result<Vec<FinishedMatch>> {
        let rows: Vec<(u32, Option<String>, Option<i64>, Option<i64>, u32)> = sqlx::query_as(
            "SELECT id, attributes, CAST(strftime('%s', created_at) AS INTEGER), CAST(strftime('%s', destroyed_at) AS INTEGER), peak_players
             FROM game_sessions WHERE destroyed_at IS NOT NULL AND reported = 0 AND peak_players >= 2 ORDER BY id LIMIT 200",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, attributes, started, ended, players)| FinishedMatch {
                id,
                attributes: attributes.unwrap_or_default(),
                started: started.unwrap_or_default(),
                ended: ended.unwrap_or_default(),
                players,
            })
            .collect())
    }

    /// The players online now (at most `limit`, by name): account id, name, and when their
    /// play session started.
    pub async fn online_players_async(&self, limit: u32) -> Result<Vec<(u32, String, Option<i64>)>> {
        Ok(sqlx::query_as(
            "SELECT u.id, u.username,
                    (SELECT started_at FROM play_sessions s WHERE s.user_id = u.id AND s.ended_at IS NULL ORDER BY s.id DESC LIMIT 1)
             FROM users u WHERE u.is_online = 1 AND u.ubi_id IS NOT NULL AND u.ubi_id != ''
             ORDER BY u.username COLLATE NOCASE LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The coordinator took these matches.
    pub async fn mark_matches_reported_async(&self, ids: &[u32]) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for id in ids {
            sqlx::query("UPDATE game_sessions SET reported = 1 WHERE id = ?").bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::NOW;
    use crate::storage::tests::temp_storage;

    fn player(storage: &crate::storage::Storage, name: &str) -> u32 {
        storage.register_user(name, "pw", Some(&format!("{name}-UBI"))).unwrap();
        storage.find_user_id_by_name(name).unwrap().unwrap()
    }

    // --- R2: match time ---------------------------------------------------------------------

    const MATCH: &str = "113 => 0;3 => 8;4 => 0;102 => 7;103 => 0";

    /// A match room with `players` in it (participants, each noted as in the match).
    fn match_with(storage: &crate::storage::Storage, players: &[u32]) -> u32 {
        let game = storage.create_game_session(players[0], 1, MATCH.into()).unwrap();
        storage.add_participants(1, game, vec![], players.to_vec()).unwrap();
        for &p in players {
            storage.note_match_player(game, p).unwrap();
        }
        game
    }

    /// Moves a player's stint under way back: started `start` s ago, last marked `seen` s ago.
    fn back(storage: &crate::storage::Storage, game: u32, user: u32, start: i64, seen: i64) {
        crate::storage::run(
            sqlx::query(&format!(
                "UPDATE match_players SET stint_start = {NOW} - ?, seen_at = {NOW} - ? WHERE game_id = ? AND user_id = ?"
            ))
            .bind(start)
            .bind(seen)
            .bind(game)
            .bind(user)
            .execute(&storage.pool),
        )
        .unwrap()
        .unwrap();
    }

    fn seconds(storage: &crate::storage::Storage, name: &str) -> i64 {
        crate::storage::run(storage.match_seconds_of(&[name.to_string()]))
            .unwrap()
            .unwrap()
            .first()
            .map_or(-1, |(_, s)| *s)
    }

    /// Within a couple of seconds (the clock moves while a test runs).
    fn about(got: i64, want: i64) -> bool {
        (want - 2..=want + 2).contains(&got)
    }

    #[test]
    fn a_stint_counts_from_join_to_leave() {
        let (storage, dir) = temp_storage("r2-stint");
        let (a, b) = (player(&storage, "Ada"), player(&storage, "Bo"));
        let game = match_with(&storage, &[a, b]);
        back(&storage, game, a, 600, 0);
        assert!(about(seconds(&storage, "Ada"), 600), "under way: {}", seconds(&storage, "Ada"));
        storage.leave_game_session(a, game).unwrap();
        assert!(about(seconds(&storage, "Ada"), 600), "{}", seconds(&storage, "Ada"));
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_history_keeps_each_match_and_goes_with_the_account() {
        let (storage, dir) = temp_storage("r2-history");
        let (a, b) = (player(&storage, "Ada"), player(&storage, "Bo"));
        let game = match_with(&storage, &[a, b]);
        back(&storage, game, a, 300, 0);
        storage.leave_game_session(a, game).unwrap();
        storage.add_participants(1, game, vec![], vec![a]).unwrap();
        storage.note_match_player(game, a).unwrap();
        back(&storage, game, a, 200, 0);
        back(&storage, game, b, 900, 0);
        storage.leave_game_session(a, game).unwrap();
        storage.leave_game_session(b, game).unwrap();
        // The live rows go; the history stays.
        crate::storage::run(sqlx::query("DELETE FROM game_sessions WHERE id = ?").bind(game).execute(&storage.pool))
            .unwrap()
            .unwrap();
        let ada = crate::storage::run(storage.match_history_of(a)).unwrap().unwrap();
        assert_eq!(ada.len(), 1);
        assert!(about(ada[0].3, 500) && ada[0].4 == 2, "{ada:?}");
        let bo = crate::storage::run(storage.match_history_of(b)).unwrap().unwrap();
        assert!(about(bo[0].3, 900), "{bo:?}");
        // A deleted account takes its rows; an admin's delete_match takes the match.
        crate::storage::run(storage.delete_user_async(a)).unwrap().unwrap();
        let left: i64 = crate::storage::run(sqlx::query_scalar("SELECT COUNT(*) FROM match_history_players").fetch_one(&storage.pool))
            .unwrap()
            .unwrap();
        assert_eq!(left, 1, "only Bo's row");
        let (game_id, started) = (bo[0].0, bo[0].1);
        assert!(crate::storage::run(storage.delete_match_history(u32::try_from(game_id).unwrap(), started))
            .unwrap()
            .unwrap());
        assert!(crate::storage::run(storage.match_history_of(b)).unwrap().unwrap().is_empty());
        assert!(about(seconds(&storage, "Bo"), 900), "the hours stay");
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rejoin_counts_both_stints_and_not_the_gap() {
        let (storage, dir) = temp_storage("r2-rejoin");
        let (a, b) = (player(&storage, "Ada"), player(&storage, "Bo"));
        let game = match_with(&storage, &[a, b]);
        back(&storage, game, a, 300, 0);
        storage.leave_game_session(a, game).unwrap();
        // Back in a while later, for 200 s.
        storage.add_participants(1, game, vec![], vec![a]).unwrap();
        storage.note_match_player(game, a).unwrap();
        back(&storage, game, a, 200, 0);
        storage.leave_game_session(a, game).unwrap();
        assert!(about(seconds(&storage, "Ada"), 500), "{}", seconds(&storage, "Ada"));
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_match_ending_with_players_in_it_closes_their_stints() {
        let (storage, dir) = temp_storage("r2-end");
        let (a, b, c) = (player(&storage, "Ada"), player(&storage, "Bo"), player(&storage, "Cy"));
        let game = match_with(&storage, &[a, b, c]);
        for p in [a, b, c] {
            back(&storage, game, p, 400, 0);
        }
        // Its host's game goes: the match ends with the other two still in it.
        storage.delete_user_session(a).unwrap();
        storage.leave_game_session(b, game).unwrap();
        storage.leave_game_session(c, game).unwrap();
        for name in ["Ada", "Bo", "Cy"] {
            assert!(about(seconds(&storage, name), 400), "{name}: {}", seconds(&storage, name));
        }
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_restart_ends_stints_when_last_marked_and_a_late_end_adds_no_more_than_90_s() {
        let (storage, dir) = temp_storage("r2-restart");
        let (a, b) = (player(&storage, "Ada"), player(&storage, "Bo"));
        let game = match_with(&storage, &[a, b]);
        // Started 1000 s ago, last marked 400 s ago: the server stopped then.
        back(&storage, game, a, 1000, 400);
        // Bo's end is said late: marked 600 s ago, so at most 90 s past that.
        back(&storage, game, b, 1000, 600);
        storage.leave_game_session(b, game).unwrap();
        assert!(about(seconds(&storage, "Bo"), 490), "{}", seconds(&storage, "Bo"));
        storage.invalidate_sessions().unwrap();
        assert!(about(seconds(&storage, "Ada"), 600), "{}", seconds(&storage, "Ada"));
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_room_that_never_had_two_players_counts_nothing() {
        let (storage, dir) = temp_storage("r2-alone");
        let a = player(&storage, "Ada");
        let game = match_with(&storage, &[a]);
        back(&storage, game, a, 900, 0);
        assert_eq!(seconds(&storage, "Ada"), 0, "under way, alone");
        storage.leave_game_session(a, game).unwrap();
        assert_eq!(seconds(&storage, "Ada"), 0);
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hours_stay_when_the_match_is_purged_and_after_a_rename() {
        let (storage, dir) = temp_storage("r2-purge");
        let (a, b) = (player(&storage, "Ada"), player(&storage, "Bo"));
        let game = match_with(&storage, &[a, b]);
        back(&storage, game, a, 700, 0);
        back(&storage, game, b, 700, 0);
        storage.leave_game_session(a, game).unwrap();
        storage.leave_game_session(b, game).unwrap();
        // The coordinator took it: the session goes, and its match_players rows with it.
        crate::storage::run(sqlx::query("DELETE FROM game_sessions WHERE id = ?").bind(game).execute(&storage.pool))
            .unwrap()
            .unwrap();
        assert!(about(seconds(&storage, "Ada"), 700), "{}", seconds(&storage, "Ada"));
        crate::storage::run(storage.rename_user(a, "Adeline")).unwrap().unwrap().unwrap();
        assert!(about(seconds(&storage, "Adeline"), 700), "{}", seconds(&storage, "Adeline"));
        assert_eq!(seconds(&storage, "Ada"), -1, "the old name is nobody's");
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_backfill_gives_a_finished_matchs_players_its_length_and_an_open_one_nothing() {
        let (storage, dir) = temp_storage("r2-backfill");
        let (a, b, c) = (player(&storage, "Ada"), player(&storage, "Bo"), player(&storage, "Cy"));
        let done = match_with(&storage, &[a, b]);
        let open = match_with(&storage, &[a, c]);
        crate::storage::run(
            sqlx::query("UPDATE game_sessions SET created_at = datetime('now', '-1 hour'), destroyed_at = datetime('now', '-30 minutes') WHERE id = ?")
                .bind(done)
                .execute(&storage.pool),
        )
        .unwrap()
        .unwrap();
        let _ = open;
        // The migration's own backfill, run again over this data.
        let migration = include_str!("migrations/20261126000001_match_time.sql");
        let backfill = &migration[migration.find("UPDATE users SET match_seconds").unwrap()..];
        let backfill = &backfill[..=backfill.find(';').unwrap()];
        crate::storage::run(sqlx::query("UPDATE match_players SET stint_start = NULL").execute(&storage.pool))
            .unwrap()
            .unwrap();
        crate::storage::run(sqlx::query(backfill).execute(&storage.pool)).unwrap().unwrap();
        assert_eq!((seconds(&storage, "Ada"), seconds(&storage, "Bo"), seconds(&storage, "Cy")), (1800, 1800, 0));
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_import_adds_once_says_who_it_doesnt_know_and_adds_to_new_stints() {
        let (storage, dir) = temp_storage("r2-import");
        let (a, b) = (player(&storage, "Ada"), player(&storage, "Bo"));
        let file = format!("# from the coordinator\nada 7200\n{b} 3600\nNobody 100\nnot a line\n");
        let done = crate::storage::run(crate::match_hours::import(&storage, &file)).unwrap().unwrap();
        assert_eq!(
            (done.added, done.seconds, done.unknown.clone(), done.bad.clone()),
            (2, 10_800, vec!["Nobody".to_string()], vec!["not a line".to_string()])
        );
        assert!(crate::storage::run(crate::match_hours::import(&storage, &file)).unwrap().is_err(), "a second run refuses");
        assert_eq!((seconds(&storage, "Ada"), seconds(&storage, "Bo")), (7200, 3600));
        // New stints on top.
        let game = match_with(&storage, &[a, b]);
        back(&storage, game, a, 600, 0);
        storage.leave_game_session(a, game).unwrap();
        assert!(about(seconds(&storage, "Ada"), 7800), "{}", seconds(&storage, "Ada"));
        assert_eq!(crate::match_hours::hours(seconds(&storage, "Ada")), 2);
        let spread = crate::storage::run(crate::match_hours::spread(&storage)).unwrap().unwrap();
        assert!(spread.contains("accounts' match hours") && spread.ends_with("most 2 h"), "{spread}");
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A player's reports a day, and the outbox's size, hold when many are sent at once:
    /// checked with the insert, not before it.
    #[test]
    fn reports_sent_at_once_keep_to_the_limits() {
        let (storage, dir) = temp_storage("report-limits");
        let a = player(&storage, "Racer");
        let queued = std::thread::scope(|scope| {
            let sends: Vec<_> = (0..20)
                .map(|i| {
                    let storage = &storage;
                    scope.spawn(move || {
                        crate::storage::run(storage.queue_report(a, &format!("{i:032x}"), "{}", true, 5, 1 << 20, 1 << 20))
                            .unwrap()
                            .unwrap()
                    })
                })
                .collect();
            sends.into_iter().map(|s| s.join().unwrap()).filter(|queued| *queued).count()
        });
        assert_eq!(queued, 5);
        // The game's own logs don't count a day, but the outbox's size holds them too.
        let big = "x".repeat(600 * 1024);
        assert!(crate::storage::run(storage.queue_report(a, &format!("{:032x}", 100), &big, false, 5, 1 << 20, 1 << 20))
            .unwrap()
            .unwrap());
        assert!(!crate::storage::run(storage.queue_report(a, &format!("{:032x}", 101), &big, false, 5, 1 << 20, 1 << 20))
            .unwrap()
            .unwrap());
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One player's waiting reports hold no more than their share of the outbox, and one the
    /// coordinator won't take goes behind the others.
    #[test]
    fn a_players_reports_keep_to_their_share_and_a_stuck_one_waits_its_turn() {
        let (storage, dir) = temp_storage("report-share");
        let (a, b) = (player(&storage, "Tester"), player(&storage, "Other"));
        let big = "x".repeat(600 * 1024);
        let queue = |user: u32, id: u32| {
            crate::storage::run(storage.queue_report(user, &format!("{id:032x}"), &big, false, 5, 4 << 20, 1 << 20))
                .unwrap()
                .unwrap()
        };
        assert!(queue(a, 1));
        assert!(!queue(a, 2), "past their share");
        assert!(queue(b, 3), "someone else's are their own");
        let next = || crate::storage::run(storage.next_report()).unwrap().unwrap().map(|(id, _)| id);
        assert_eq!(next(), Some(format!("{:032x}", 1)));
        crate::storage::run(storage.defer_report(&format!("{:032x}", 1))).unwrap().unwrap();
        assert_eq!(next(), Some(format!("{:032x}", 3)), "the deferred one goes behind");
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn play_sessions_and_bans() {
        let (storage, dir) = temp_storage("players");
        let a = player(&storage, "PlayA");

        assert!(storage.start_play(a).unwrap(), "a new session");
        assert!(!storage.start_play(a).unwrap(), "another connection of the same game");
        storage.end_play(a).unwrap();
        assert!(!storage.start_play(a).unwrap(), "back within two minutes: the same session");
        let sessions = storage.play_sessions_changed_since(0, 10, 0).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].end, None);

        // A restart ends it where it was last seen.
        storage.close_stale_play().unwrap();
        assert!(storage.play_sessions_changed_since(0, 10, 0).unwrap()[0].end.is_some());

        let record = storage.player_records(Some(&[a])).unwrap().pop().unwrap();
        assert_eq!((record.name.as_str(), record.sessions, record.banned.clone()), ("PlayA", 1, None));
        assert!(record.last_seen.is_some());
        assert!(
            storage.player_records(None).unwrap().iter().all(|p| p.id != 1 && p.id != 105),
            "not the server's own accounts"
        );

        use crate::storage::run;
        run(storage.ban(a, "cheating", None)).unwrap().unwrap();
        let ban = run(storage.active_ban(a)).unwrap().unwrap().unwrap();
        assert_eq!(ban.reason, "cheating");
        assert!(storage.player_records(Some(&[a])).unwrap()[0].banned.is_some());
        assert!(matches!(storage.login_user("PlayA", "pw").unwrap(), Err(crate::storage::LoginError::Banned(_))));
        assert!(run(storage.unban(a)).unwrap().unwrap());
        assert!(storage.login_user("PlayA", "pw").unwrap().is_ok());
        // A ban that ran out is lifted.
        run(storage.ban(a, "a day", Some(1))).unwrap().unwrap();
        assert_eq!(run(storage.active_ban(a)).unwrap().unwrap(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_public_sessions_open_their_host_to_probes() {
        let (storage, dir) = temp_storage("public-host");
        let (host, other) = (player(&storage, "HostP"), player(&storage, "OtherP"));
        let coop = "113 => 0;109 => 0;110 => 0;106 => 3564829;107 => 3909881133;108 => 0;3 => 2;4 => 0;101 => 3578398534;102 => 3;103 => 0;105 => 2;112 => 2";
        let private = "113 => 0;109 => 0;110 => 0;106 => 3564829;107 => 3909881133;108 => 0;3 => 0;4 => 2;101 => 3578398534;102 => 3;103 => 0;105 => 2;112 => 2";

        let private_room = storage.create_game_session(host, 1, private.into()).unwrap();
        storage.add_participants(1, private_room, vec![], vec![host]).unwrap();
        assert!(!storage.hosts_public_session(host).unwrap(), "private seats only");
        assert!(!storage.is_public_room(private_room).unwrap(), "private seats only");

        let public = storage.create_game_session(host, 1, coop.into()).unwrap();
        assert!(!storage.hosts_public_session(host).unwrap(), "not in it yet");
        storage.add_participants(1, public, vec![], vec![host]).unwrap();
        assert!(storage.hosts_public_session(host).unwrap());
        assert!(!storage.hosts_public_session(other).unwrap());
        assert!(storage.is_public_room(public).unwrap());

        // Announced invite-only: not public, whatever its seats.
        crate::storage::run(storage.set_advertised_session_async(host, Some(public), true, &[])).unwrap().unwrap();
        assert!(!storage.hosts_public_session(host).unwrap());
        assert!(!storage.is_public_room(public).unwrap(), "invite-only");
        crate::storage::run(storage.set_advertised_session_async(host, Some(public), false, &[])).unwrap().unwrap();
        assert!(storage.hosts_public_session(host).unwrap());
        storage.delete_game_session(host, 1, public).unwrap();
        assert!(!storage.hosts_public_session(host).unwrap(), "ended");
        assert!(!storage.is_public_room(public).unwrap(), "ended");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn matches_count_once_a_second_player_is_in() {
        let (storage, dir) = temp_storage("matches");
        let (a, b, c) = (player(&storage, "MatchA"), player(&storage, "MatchB"), player(&storage, "MatchC"));
        let svm = "113 => 0;109 => 0;110 => 0;106 => 3564829;107 => 3909881133;108 => 0;3 => 4;4 => 0;101 => 72621668;102 => 8;103 => 2165463540;105 => 0;112 => 2";
        let game = storage.create_game_session(a, 1, svm.into()).unwrap();
        let lobby = storage.create_game_session(a, 1, "113 => 1;3 => 8;4 => 0".into()).unwrap();

        assert!(!storage.note_match_player(lobby, b).unwrap(), "a lobby isn't a match");
        assert!(!storage.note_match_player(game, a).unwrap());
        assert!(storage.note_match_player(game, b).unwrap(), "two players: a match");
        assert!(!storage.note_match_player(game, b).unwrap(), "once");
        storage.note_match_player(game, c).unwrap();
        let matches = |id| storage.player_records(Some(&[id])).unwrap()[0].matches;
        assert_eq!((matches(a), matches(b), matches(c)), (1, 1, 1));

        use crate::storage::run;
        assert!(run(storage.finished_matches_async()).unwrap().unwrap().is_empty(), "still going");
        storage.delete_game_session(a, 1, game).unwrap();
        let finished = run(storage.finished_matches_async()).unwrap().unwrap();
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].players, 3);
        // Not sent (the coordinator was out of reach): still there, through a restart and a
        // purge too.
        storage.invalidate_sessions().unwrap();
        run(storage.purge_stale_async()).unwrap().unwrap();
        assert_eq!(run(storage.finished_matches_async()).unwrap().unwrap(), finished);
        run(storage.mark_matches_reported_async(&[finished[0].id])).unwrap().unwrap();
        assert!(run(storage.finished_matches_async()).unwrap().unwrap().is_empty(), "reported once");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
