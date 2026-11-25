//! The admin UI's Matches page (see [`crate::matches`]).
//!
//! * `GET /api/matches?from=&to=&server=&mode=&map=&player=&recordings=&results=&before=`:
//!   matches newest first (a page; `next` is the `before` of the next), each with its players,
//!   how many recordings and results it has.
//! * `GET /api/match-results/<server>/<room>/<since>`: a match's results, each player's line and
//!   where they don't add up.

use axum::extract::Path;
use axum::extract::Query;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse as _;
use axum::response::Response;
use axum::routing::get;
use axum::Extension;
use axum::Router;

use super::internal;
use super::ok;
use super::Client;
use super::Shared;

pub(super) fn routes() -> Router<Shared> {
    Router::new()
        .route("/matches", get(list))
        .route("/match-results/{server}/{room}/{since}", get(results))
        .route("/match-hours", get(match_hours))
        .route("/matches/{server}/{room}/{since}", axum::routing::delete(delete_match))
        .route("/retention/review", get(review).post(review_done))
}

/// Deletes a match (retention, 0.5.7): see `crate::retention`. Wants a second factor proved
/// lately; audited.
async fn delete_match(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path((server, room, since)): Path<(String, i64, i64)>) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.delete_match(&server, room, since, &s.username).await {
        Ok(Some(done)) => {
            c.audit(
                &s.username,
                Some(&client),
                "match deleted",
                &format!("{server} room {room} since {since} ({} recordings)", done.recordings),
            )
            .await;
            ok(done.json())
        }
        Ok(None) => super::fail(axum::http::StatusCode::NOT_FOUND, "No such match."),
        Err(e) => internal(e),
    }
}

#[derive(serde::Deserialize)]
struct ReviewQuery {
    #[serde(default)]
    limit: Option<i64>,
}

/// The quarterly review's list (retention, 0.5.7).
async fn review(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<ReviewQuery>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.retention_review(identity::now(), q.limit.unwrap_or(200)).await.map_or_else(internal, ok)
}

#[derive(serde::Deserialize)]
struct ReviewDone {
    /// What was decided, for the audit log (e.g. "12 matches deleted, the rest kept: reports open").
    #[serde(default)]
    note: String,
}

/// Notes a review as done (the audit log keeps who and when).
async fn review_done(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, axum::Json(d): axum::Json<ReviewDone>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let note: String = d.note.chars().filter(|ch| !ch.is_control() && !crate::hidden_char(*ch)).take(500).collect();
    c.audit(&s.username, Some(&client), crate::retention::REVIEW_DONE, note.trim()).await;
    ok(serde_json::json!({ "done": true }))
}

#[derive(serde::Deserialize)]
struct MatchHoursQuery {
    server: String,
    /// Only matches that ended before this (Unix seconds): when the server started counting
    /// stints itself (its update to the release with R2), so no match counts twice.
    before: i64,
}

/// R2's backfill (5ee-dedicated's spec, the user's choice B): each player's seconds in one server's
/// matches the coordinator kept, as `<account id> <seconds>` lines for that server's
/// `--add-match-hours`. Each match that ended before `before` with two players or more counts at
/// its whole length for everyone in it (generous to anyone who left early). Read only, and
/// audited.
async fn match_hours(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<MatchHoursQuery>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.match_hours_export(&q.server, q.before).await {
        Ok(rows) => {
            c.audit(
                &s.username,
                Some(&client),
                "match hours exported",
                &format!("{} ({} players, before {})", q.server, rows.len(), q.before),
            )
            .await;
            let mut text = format!(
                "# Match seconds per account on {}, from the coordinator's matches that ended before {} (R2's backfill: --add-match-hours)\n",
                q.server, q.before
            );
            for (player, seconds) in rows {
                text.push_str(&format!("{player} {seconds}\n"));
            }
            ([(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
        }
        Err(e) => internal(e),
    }
}

async fn list(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<crate::matches::MatchesQuery>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.matches_view(&q).await.map_or_else(internal, ok)
}

async fn results(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path((server, room, since)): Path<(String, i64, i64)>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.match_results(&server, room, since).await.map_or_else(internal, ok)
}
