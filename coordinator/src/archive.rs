//! Match data retention (0.5.7, the user's rule of 26 Nov 2026): session events (witness reports,
//! fair-play notes, joins, sign-ins...) aren't deleted after 30 days any more. Each day the ones
//! older than [`LIVE_FOR`] move out of the live database into gzip'd JSON lines in the archive
//! bucket (`FE_ARCHIVE_R2_*`, at `archive/session-events/YYYY/MM/<made>-<n>.jsonl.gz`), indexed in
//! `session_event_archives`, and the Sessions page reads them back for an older range
//! ([`Coordinator::archived_events`]). Without an archive bucket they stay in the live database.
//!
//! Recording events stay live: a recording's R2 key is looked up from them.

use std::io::Read as _;
use std::io::Write as _;

use serde_json::json;
use serde_json::Value;

use crate::Coordinator;

/// Session events stay in the live database this long (0.5.8: 14 days, not 30: a busy server's
/// 30 days passed the live limit, and the Sessions page shows 7 days at most).
pub const LIVE_FOR: i64 = 14 * 86_400;
/// Events moved per archive file.
const PER_FILE: i64 = 50_000;

/// One archived event: as `session_events` keeps it.
pub type Row = (String, i64, i64, i64, Option<i64>, Option<String>, String, String, i64);

fn store() -> Option<&'static objstore::Store> {
    static STORE: std::sync::OnceLock<Option<objstore::Store>> = std::sync::OnceLock::new();
    STORE
        .get_or_init(|| match objstore::Store::from_env("FE_ARCHIVE_R2") {
            Some(Ok(s)) => Some(s),
            Some(Err(e)) => {
                tracing::warn!("FE_ARCHIVE_R2: {e}; session events stay in the database");
                None
            }
            None => None,
        })
        .as_ref()
}

/// The tests' archive bucket, in memory.
#[cfg(test)]
pub static TEST_BUCKET: std::sync::Mutex<Option<std::collections::HashMap<String, Vec<u8>>>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn test_bucket<T>(f: impl FnOnce(&mut std::collections::HashMap<String, Vec<u8>>) -> T) -> Option<T> {
    TEST_BUCKET.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut().map(f)
}

/// Whether there's an archive bucket.
fn have_store() -> bool {
    #[cfg(test)]
    if test_bucket(|_| ()).is_some() {
        return true;
    }
    store().is_some()
}

async fn put(key: &str, body: Vec<u8>) -> Result<(), String> {
    #[cfg(test)]
    if let Some(()) = test_bucket(|b| {
        b.insert(key.to_string(), body.clone());
    }) {
        return Ok(());
    }
    store().ok_or("no archive bucket")?.put(&crate::http(), key, body, "application/gzip").await
}

async fn get(key: &str) -> Result<Option<Vec<u8>>, String> {
    #[cfg(test)]
    if let Some(found) = test_bucket(|b| b.get(key).cloned()) {
        return Ok(found);
    }
    store().ok_or("no archive bucket")?.get(&crate::http(), key).await
}

fn gzip(text: &str) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = e.write_all(text.as_bytes());
    e.finish().unwrap_or_default()
}

/// At most this much text from one archive file (it's ours, but a bound all the same).
const MOST_TEXT: u64 = 512 * 1024 * 1024;

fn gunzip(data: &[u8]) -> Option<String> {
    let mut text = String::new();
    flate2::read::GzDecoder::new(data).take(MOST_TEXT).read_to_string(&mut text).ok()?;
    Some(text)
}

impl Coordinator {
    /// Moves session events older than [`LIVE_FOR`] (all but recordings') to the archive bucket,
    /// a file at a time, each deleted from the database only once its file is in. Hourly (with the rollup).
    pub(crate) async fn archive_session_events(&self, now: i64) -> sqlx::Result<()> {
        if !have_store() {
            return Ok(());
        }
        for n in 0.. {
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT server_id, id, at, last_at, player, name, kind, detail, count FROM session_events
                 WHERE last_at < ? AND kind != 'recording' ORDER BY at, server_id, id LIMIT ?",
            )
            .bind(now - LIVE_FOR)
            .bind(PER_FILE)
            .fetch_all(&self.pool)
            .await?;
            if rows.is_empty() {
                break;
            }
            let first = rows.iter().map(|r| r.2).min().unwrap_or(now);
            let last = rows.iter().map(|r| r.3).max().unwrap_or(now);
            let text: String = rows
                .iter()
                .map(|(server, id, at, last_at, player, name, kind, detail, count)| {
                    json!({ "server_id": server, "id": id, "at": at, "last_at": last_at, "player": player, "name": name, "kind": kind, "detail": detail, "count": count })
                        .to_string()
                        + "\n"
                })
                .collect();
            let (y, m, _) = objstore::civil(first.div_euclid(86_400));
            let key = format!("archive/session-events/{y:04}/{m:02}/{now}-{n}.jsonl.gz");
            if let Err(e) = put(&key, gzip(&text)).await {
                tracing::warn!("archiving session events: {e}; they stay in the database for now");
                return Ok(());
            }
            let mut tx = self.pool.begin().await?;
            sqlx::query("INSERT OR REPLACE INTO session_event_archives (key, first_at, last_at, rows, made_at) VALUES (?, ?, ?, ?, ?)")
                .bind(&key)
                .bind(first)
                .bind(last)
                .bind(rows.len() as i64)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            for (server, id, ..) in &rows {
                sqlx::query("DELETE FROM session_events WHERE server_id = ? AND id = ?")
                    .bind(server)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            if (rows.len() as i64) < PER_FILE {
                break;
            }
        }
        Ok(())
    }

    /// Archived events in `from..=to` (an event overlapping it counts), on `server` (all when
    /// empty) and for `player` if given: what the Sessions page adds for an older range.
    pub(crate) async fn archived_events(&self, from: i64, to: i64, server: &str, player: Option<i64>) -> sqlx::Result<Vec<Row>> {
        let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM session_event_archives WHERE last_at >= ? AND first_at <= ? ORDER BY first_at")
            .bind(from)
            .bind(to)
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::new();
        for key in keys {
            let text = match get(&key).await {
                Ok(Some(data)) => gunzip(&data).unwrap_or_default(),
                Ok(None) => {
                    tracing::warn!("archive {key} is gone from the bucket");
                    continue;
                }
                Err(e) => {
                    tracing::warn!("archive {key}: {e}");
                    continue;
                }
            };
            for line in text.lines() {
                let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
                let (at, last_at) = (v["at"].as_i64().unwrap_or(0), v["last_at"].as_i64().unwrap_or(0));
                let on = v["server_id"].as_str().unwrap_or_default();
                if last_at < from || at > to || (!server.is_empty() && on != server) || player.is_some_and(|p| v["player"].as_i64() != Some(p)) {
                    continue;
                }
                out.push((
                    on.to_string(),
                    v["id"].as_i64().unwrap_or(0),
                    at,
                    last_at,
                    v["player"].as_i64(),
                    v["name"].as_str().map(str::to_string),
                    v["kind"].as_str().unwrap_or_default().to_string(),
                    v["detail"].as_str().unwrap_or_default().to_string(),
                    v["count"].as_i64().unwrap_or(1),
                ));
            }
        }
        Ok(out)
    }

    /// Whether events past their live time (and a couple of days' grace) are still in the
    /// database: the archive isn't set up, or isn't taking them.
    pub(crate) async fn archive_behind(&self, now: i64) -> sqlx::Result<bool> {
        let old: Option<i64> = sqlx::query_scalar("SELECT 1 FROM session_events WHERE last_at < ? AND kind != 'recording' LIMIT 1")
            .bind(now - LIVE_FOR - 2 * 86_400)
            .fetch_optional(&self.pool)
            .await?;
        Ok(old.is_some())
    }

    /// The oldest event still in the live database (archived ones are older).
    pub(crate) async fn oldest_live_event(&self) -> sqlx::Result<Option<i64>> {
        sqlx::query_scalar("SELECT MIN(at) FROM session_events WHERE kind != 'recording'")
            .fetch_one(&self.pool)
            .await
    }
}
