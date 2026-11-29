//! Match data retention (0.5.7, the user's rule of 26 Nov 2026): match data, replays and play
//! time are kept only for fair play reviews and to improve the community network, and deleted when
//! no longer needed, not after a set time. So an admin deletes on purpose:
//!
//! * a match ([`Coordinator::delete_match`]): its rows here, its recordings (R2, their events and
//!   the copies fetched here), and the server's own history of it (a `delete_match` action);
//! * a replay ([`Coordinator::delete_recording`]);
//! * a player's data, with the existing **Delete** action ([`Coordinator::forget_player`]): their
//!   matches, results, play sessions, events, problem reports and the recordings their own game
//!   made of matches nobody else was in. A recording another player's game made that shows them is
//!   kept, with their name as it recorded it: it's needed to review the others (the user, 26 Nov).
//!
//! And every three months an admin reviews what's kept ([`Coordinator::retention_review`], the
//! user's choice of 26 Nov): matches older than a year, ticked off and deleted, the review noted
//! in the audit log.

use serde_json::json;
use serde_json::Value;

use crate::Coordinator;

/// How often the review is due (the user: quarterly).
pub const REVIEW_EVERY: i64 = 91 * 86_400;
/// Matches older than this are listed in the review.
pub const REVIEW_OLDER_THAN: i64 = 365 * 86_400;
/// The audit log's event for a review done.
pub const REVIEW_DONE: &str = "retention review done";

/// What a delete did, for the admin.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Deleted {
    pub rows: u64,
    pub recordings: u64,
    /// Recordings whose R2 copy couldn't be deleted (no key, or the key can't delete).
    pub left_in_r2: Vec<String>,
}

impl Deleted {
    pub fn json(&self) -> Value {
        json!({ "rows": self.rows, "recordings": self.recordings, "left_in_r2": self.left_in_r2 })
    }
}

impl Coordinator {
    /// Recordings (server, id, R2 key) of a match: the ones its players' games sent between its
    /// start and 15 minutes after its end that began in it, as the Match page counts them.
    async fn match_recordings(&self, server: &str, room: i64, since: i64) -> sqlx::Result<Vec<(String, Option<String>)>> {
        let span: Option<(i64, Option<i64>, i64)> = sqlx::query_as("SELECT first_at, ended_at, last_at FROM played_matches WHERE server_id = ? AND room = ? AND since = ?")
            .bind(server)
            .bind(room)
            .bind(since)
            .fetch_optional(&self.pool)
            .await?;
        let Some((first_at, ended_at, last_at)) = span else { return Ok(vec![]) };
        sqlx::query_as(&crate::matches::in_match(
            "SELECT DISTINCT json_extract(e.detail, '$.id'), json_extract(e.detail, '$.key') FROM session_events e
              WHERE e.server_id = ?1 AND e.kind = 'recording' AND e.at BETWEEN ?2 AND ?3
                AND e.player IN (SELECT player FROM played_players WHERE server_id = ?1 AND room = ?4 AND since = ?5)
                AND RECORDING_BEGAN BETWEEN ?2 - BEGAN_EARLY AND ?6",
        ))
        .bind(server)
        .bind(first_at)
        .bind(ended_at.unwrap_or(last_at) + 900)
        .bind(room)
        .bind(since)
        .bind(ended_at.unwrap_or(last_at))
        .fetch_all(&self.pool)
        .await
    }

    /// Deletes a recording: its R2 copy, its events, the copy fetched here.
    async fn drop_recording(&self, server: &str, id: &str, key: Option<&str>, done: &mut Deleted) -> sqlx::Result<()> {
        if let Some(key) = key.filter(|k| !k.is_empty()) {
            let gone = match crate::recordings::r2_store() {
                Some(store) => store
                    .delete(&crate::http(), key)
                    .await
                    .map_err(|e| tracing::warn!("deleting recording {id} from R2: {e}"))
                    .is_ok(),
                None => false,
            };
            if !gone {
                done.left_in_r2.push(key.to_string());
            }
        }
        if let Some(path) = self.recording_path(server, id) {
            let _ = tokio::fs::remove_file(path).await;
        }
        let r = sqlx::query("DELETE FROM session_events WHERE server_id = ? AND kind = 'recording' AND json_extract(detail, '$.id') = ?")
            .bind(server)
            .bind(id)
            .execute(&self.pool)
            .await?;
        done.rows += r.rows_affected();
        done.recordings += 1;
        Ok(())
    }

    /// Deletes a match (admins): its rows, its recordings, and (an action to its server) the
    /// server's history of it. `None`: no such match.
    pub(crate) async fn delete_match(&self, server: &str, room: i64, since: i64, by: &str) -> sqlx::Result<Option<Deleted>> {
        let host: Option<Option<i64>> = sqlx::query_scalar("SELECT host FROM played_matches WHERE server_id = ? AND room = ? AND since = ?")
            .bind(server)
            .bind(room)
            .bind(since)
            .fetch_optional(&self.pool)
            .await?;
        let Some(host) = host else { return Ok(None) };
        let mut done = Deleted::default();
        for (id, key) in self.match_recordings(server, room, since).await? {
            self.drop_recording(server, &id, key.as_deref(), &mut done).await?;
        }
        for table in ["match_results", "played_players", "played_matches"] {
            let r = sqlx::query(&format!("DELETE FROM {table} WHERE server_id = ? AND room = ? AND since = ?"))
                .bind(server)
                .bind(room)
                .bind(since)
                .execute(&self.pool)
                .await?;
            done.rows += r.rows_affected();
        }
        self.queue_action(server, host.unwrap_or(0), "delete_match", &json!({ "room": room, "since": since }), by)
            .await?;
        Ok(Some(done))
    }

    /// Deletes one recording (admins). `None`: no such recording.
    pub(crate) async fn delete_recording(&self, server: &str, id: &str) -> sqlx::Result<Option<Deleted>> {
        let key: Option<Option<String>> = sqlx::query_scalar(
            "SELECT json_extract(detail, '$.key') FROM session_events WHERE server_id = ? AND kind = 'recording' AND json_extract(detail, '$.id') = ? ORDER BY at DESC LIMIT 1",
        )
        .bind(server)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(key) = key else { return Ok(None) };
        let mut done = Deleted::default();
        self.drop_recording(server, id, key.as_deref(), &mut done).await?;
        Ok(Some(done))
    }

    /// A deleted player's data here (with the Delete action): see the module's notes.
    pub(crate) async fn forget_player(&self, server: &str, player: i64) -> sqlx::Result<Deleted> {
        let mut done = Deleted::default();
        // Their own game's recordings of matches nobody else was in.
        let own: Vec<(String, Option<String>, i64)> = sqlx::query_as(&crate::matches::in_match(
            "SELECT DISTINCT json_extract(e.detail, '$.id'), json_extract(e.detail, '$.key'), RECORDING_BEGAN FROM session_events e
              WHERE e.server_id = ? AND e.player = ? AND e.kind = 'recording'",
        ))
        .bind(server)
        .bind(player)
        .fetch_all(&self.pool)
        .await?;
        for (id, key, began) in own {
            let others: i64 = sqlx::query_scalar(&crate::matches::in_match(
                "SELECT COUNT(*) FROM played_players o JOIN played_players me ON me.server_id = o.server_id AND me.room = o.room AND me.since = o.since
                  JOIN played_matches m ON m.server_id = me.server_id AND m.room = me.room AND m.since = me.since
                 WHERE me.server_id = ?1 AND me.player = ?2 AND o.player != ?2 AND ?3 BETWEEN m.first_at - BEGAN_EARLY AND COALESCE(m.ended_at, m.last_at)",
            ))
            .bind(server)
            .bind(player)
            .bind(began)
            .fetch_one(&self.pool)
            .await?;
            if others == 0 {
                self.drop_recording(server, &id, key.as_deref(), &mut done).await?;
            }
        }
        for sql in [
            "DELETE FROM match_results WHERE server_id = ? AND player = ?",
            "DELETE FROM played_players WHERE server_id = ? AND player = ?",
            "DELETE FROM play_sessions WHERE server_id = ? AND player = ?",
            "DELETE FROM session_events WHERE server_id = ? AND player = ? AND kind != 'recording'",
        ] {
            done.rows += sqlx::query(sql).bind(server).bind(player).execute(&self.pool).await?.rows_affected();
        }
        let reports: Vec<String> = sqlx::query_scalar("DELETE FROM player_reports WHERE server_id = ? AND player_id = ? RETURNING id")
            .bind(server)
            .bind(player)
            .fetch_all(&self.pool)
            .await?;
        for id in &reports {
            let _ = tokio::fs::remove_dir_all(self.report_dir(id)).await;
        }
        done.rows += reports.len() as u64;
        Ok(done)
    }

    /// The quarterly review (admins): when the last one was done and whether one is due, and the
    /// matches older than a year to look through (oldest first, with their players and
    /// recordings), up to `limit`.
    pub(crate) async fn retention_review(&self, now: i64, limit: i64) -> sqlx::Result<Value> {
        let last: Option<(i64, String)> = sqlx::query_as("SELECT at, admin FROM audit WHERE event = ? ORDER BY at DESC LIMIT 1")
            .bind(REVIEW_DONE)
            .fetch_optional(&self.pool)
            .await?;
        let rows: Vec<(String, i64, i64, Option<i64>, String, String, i64)> = sqlx::query_as(
            "SELECT m.server_id, m.room, m.since, m.ended_at, m.mode, m.host_name,
                    (SELECT COUNT(*) FROM played_players p WHERE p.server_id = m.server_id AND p.room = m.room AND p.since = m.since)
             FROM played_matches m WHERE COALESCE(m.ended_at, m.last_at) < ? ORDER BY m.since LIMIT ?",
        )
        .bind(now - REVIEW_OLDER_THAN)
        .bind(limit.clamp(1, 1000))
        .fetch_all(&self.pool)
        .await?;
        let older: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM played_matches WHERE COALESCE(ended_at, last_at) < ?")
            .bind(now - REVIEW_OLDER_THAN)
            .fetch_one(&self.pool)
            .await?;
        let mut matches = Vec::new();
        for (server, room, since, ended_at, mode, host_name, players) in rows {
            let recordings = self.match_recordings(&server, room, since).await?.len();
            matches.push(json!({ "server": server, "room": room, "since": since, "ended_at": ended_at, "mode": mode,
                                 "host_name": host_name, "players": players, "recordings": recordings }));
        }
        Ok(json!({
            "last_review": last.as_ref().map(|(at, _)| at), "last_by": last.as_ref().map(|(_, by)| by),
            "due": last.as_ref().is_none_or(|(at, _)| now - at >= REVIEW_EVERY), "every_days": REVIEW_EVERY / 86_400,
            "older_than_days": REVIEW_OLDER_THAN / 86_400, "older": older, "matches": matches,
        }))
    }
}
