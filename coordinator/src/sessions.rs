//! Players' session events from the member servers, for the admin UI's Sessions page: each
//! player's time on a server as a timeline (online, in a party, in a match and with whom),
//! and the problems found in it.
//!
//! * `POST /v1/events` (a member): `{events: [{id, at, last_at, player, name, kind, detail,
//!   count}]}`, up to [`MAX_EVENTS`] a request. The server sends each until it's taken; one
//!   it sends again (a repeat it counted since) replaces the one here.
//! * [`Coordinator::sessions_view`]: the timelines and problems of a time range, with the
//!   alerts of those servers and the times their API didn't answer the coordinator's pings.
//!
//! The server's `session_events.rs` says what each kind means.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

use serde::Deserialize;
use serde_json::json;
use serde_json::Value;

use crate::Coordinator;

/// The most events one request may carry, and its largest body.
pub const MAX_EVENTS: usize = 500;
pub const MAX_BODY: usize = 1024 * 1024;
/// Events are kept this long.
pub(crate) const KEEP_FOR: i64 = 30 * 86_400;
/// Events one server may have here live. A busy server sends 20-40 thousand a day, so with the
/// archive taking those past [`crate::archive::LIVE_FOR`] this is well above what's live; past it
/// anyway (no archive bucket, a flood), the oldest chatter is shed to keep the new events
/// ([`Coordinator::make_room`]). Before 0.5.8 the new ones were dropped instead: the main
/// server hit 500,000 on 2 Dec 2026 with no archive set up and lost a day's events unseen.
pub(crate) const EVENTS_PER_SERVER: i64 = 1_000_000;
/// Shed this many more than needed, so it isn't done on every request.
const SHED_SLACK: i64 = 5_000;
/// What's shed first when a server's events are at the limit: the add-on's log lines and room
/// updates are the bulk (over half of all events) and the least looked at later.
const SHED_FIRST: &[&str] = &["client_log", "room_update", "relay_pings"];
/// The most events the Sessions page reads for one range: past this it says to narrow it.
const MOST_SHOWN: i64 = 100_000;
/// The longest an event's detail may be, as stored.
const MAX_DETAIL: usize = 2048;
/// The longest range the page shows at once.
const LONGEST_RANGE: i64 = 7 * 86_400;
/// The kinds a server may send.
const KINDS: &[&str] = &[
    "server_start",
    "signin",
    "signin_refused",
    "signout",
    "room",
    "search",
    "join",
    "join_failed",
    "leave",
    "invite",
    "invite_delivered",
    "stats",
    "nat",
    "nat_missing",
    "nat_lost",
    "client_log",
    "relay_drop",
    "relay_gaps",
    "fair_play",
    "round_settings",
    "witness",
    "witnessed",
    "recording",
    "login_stalled",
    "request_error",
    "report_refused",
    "log_sent",
    "room_update",
    "match_state",
    "player_report",
    "relay_address_mismatch",
    "game_files",
    "crash",
    "crash_fixes",
    "tunnel",
    "queue",
    "unreachable",
    "relay_pings",
    "address_change",
    "oversized",
    "unjoinable",
    "round_result",
    "profile",
    "beta_switches",
    "beta_bug",
    "beta_rating",
];

/// How long after a relay drop a player leaving their match counts as dropping out, and
/// how close to that a stats write means the match had simply ended.
const DROPOUT_WITHIN: i64 = 180;
const STATS_NEAR: i64 = 180;
/// How soon after a player left their match it ending, or everyone else leaving it, makes
/// that the match's end rather than their dropout (see [`match_ended_around`]).
const MATCH_END_WITHIN: i64 = 120;
/// How long an invitation may take to reach its receiver.
const DELIVERY_WITHIN: i64 = 120;
/// Searches on different servers this close together could have found each other.
const NEAR_MISS_WITHIN: i64 = 300;
/// A public match its host waited in alone at least this long is worth a line.
const LONELY_WAIT: i64 = 60;

/// What the page asks for.
#[derive(Debug, Default, Deserialize)]
pub struct SessionsQuery {
    #[serde(default)]
    pub server: String,
    /// Unix seconds; the last day when left out.
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// One player's (with `server`): their profile's activity.
    pub player: Option<i64>,
}

/// One stored event.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub server: String,
    pub at: i64,
    pub last_at: i64,
    pub player: Option<i64>,
    pub name: String,
    pub kind: String,
    pub detail: Value,
    pub count: i64,
}

impl Event {
    /// Who it's about: the player's id on their server, or their name when the server
    /// didn't know it (a refused sign-in for a name with no account).
    fn who(&self) -> (String, String) {
        (
            self.server.clone(),
            self.player.map_or_else(|| format!("name:{}", self.name.to_lowercase()), |p| p.to_string()),
        )
    }

    /// The room it's about: its id, and when it was made (ids come again once old rooms are
    /// gone from the server, and after a restart).
    fn room(&self) -> Option<(i64, i64)> {
        Some((self.detail["room"].as_i64()?, self.detail["since"].as_i64().unwrap_or(0)))
    }

    fn str(&self, key: &str) -> &str {
        self.detail[key].as_str().unwrap_or_default()
    }
}

/// `text` without control characters or the ones that hide in text, cut to `max` characters.
fn clean(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !crate::hidden_char(*c))
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// A detail object as sent, its strings cleaned and kept short. An object in it is kept one
/// level deep (a failed join's `data`), with up to 8 values; a list (here or in that object) of
/// up to 32 plain values: a match's `rooms`, a witness's `over`, a round's setting changes
/// (`changes: {name: [before, after]}`, which came empty before, the gamebox, 2026-11-05).
fn clean_detail(v: &Value) -> Option<Value> {
    let Value::Object(map) = v else { return None };
    let plain = |v: &Value| match v {
        Value::String(s) => Some(Value::String(clean(s, 200))),
        Value::Number(_) | Value::Bool(_) | Value::Null => Some(v.clone()),
        _ => None,
    };
    let plain_or_list = |v: &Value| match v {
        // 32: a game's crash fixes are a list of names, 20 of them on DX11 since 0.5.8 (at 16,
        // umd-read-fix, the 17th, never showed installed or missing).
        Value::Array(items) => Some(Value::Array(items.iter().take(32).filter_map(plain).collect())),
        _ => plain(v),
    };
    let mut out = serde_json::Map::new();
    for (k, v) in map.iter().take(24) {
        let key = clean(k, 32);
        let value = match v {
            Value::Object(inner) => inner
                .iter()
                .take(8)
                .filter_map(|(k, v)| Some((clean(k, 32), plain_or_list(v)?)))
                .collect::<serde_json::Map<_, _>>()
                .into(),
            _ => match plain_or_list(v) {
                Some(v) => v,
                None => continue,
            },
        };
        out.insert(key, value);
    }
    Some(Value::Object(out))
}

/// A mode as people say it.
fn mode_name(mode: &str) -> &'static str {
    match mode {
        "svm" => "Spies vs Mercs",
        "coop" => "co-op",
        _ => "",
    }
}

/// What a search query looked for (as the game's queries were seen to be used).
fn query_name(query: i64) -> &'static str {
    match query {
        8 => "Spies vs Mercs (or an invited room)",
        11 => "co-op",
        _ => "a game",
    }
}

impl Coordinator {
    /// Adds to each witness report (`witnessed`) what tells its witness apart (`marks`): their
    /// PC's and network's ids as kept here (player_hardware, keyed with this coordinator's
    /// secret), each as a number standing for it in this answer only. The events keep no ids,
    /// and the numbers never leave the problems worked out from them.
    async fn mark_witnesses(&self, mut events: Vec<Event>) -> sqlx::Result<Vec<Event>> {
        let mut numbers: HashMap<String, usize> = HashMap::new();
        let mut looked: HashMap<(String, i64), Vec<String>> = HashMap::new();
        for e in events.iter_mut().filter(|e| e.kind == "witnessed") {
            let Some(by) = e.detail["by"].as_i64() else { continue };
            let key = (e.server.clone(), by);
            if !looked.contains_key(&key) {
                let ids: Vec<(String, String)> = sqlx::query_as("SELECT kind, hash FROM player_hardware WHERE server_id = ? AND player = ?")
                    .bind(&e.server)
                    .bind(by)
                    .fetch_all(&self.pool)
                    .await?;
                let marks = ids
                    .into_iter()
                    .map(|(kind, hash)| {
                        let next = numbers.len();
                        format!("{kind} {}", numbers.entry(hash).or_insert(next))
                    })
                    .collect();
                looked.insert(key.clone(), marks);
            }
            e.detail["marks"] = json!(looked[&key]);
        }
        Ok(events)
    }

    /// Takes a server's events. Answers how many were kept.
    pub(crate) async fn record_events(&self, server: &str, body: &Value) -> sqlx::Result<usize> {
        self.record_events_up_to(server, body, EVENTS_PER_SERVER).await
    }

    /// When events were last shed to make room, and when new ones were last dropped (Unix
    /// seconds, 0 for never): for the alerts. Kept in `settings`, so they outlive a restart.
    pub(crate) async fn events_full_at(&self) -> sqlx::Result<(i64, i64)> {
        let get = |key: &'static str| async move {
            let v: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?").bind(key).fetch_optional(&self.pool).await?;
            Ok::<i64, sqlx::Error>(v.and_then(|v| v.parse().ok()).unwrap_or(0))
        };
        Ok((get("events_shed_at").await?, get("events_dropped_at").await?))
    }

    async fn note_events_full(&self, key: &str, now: i64) -> sqlx::Result<()> {
        sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
            .bind(key)
            .bind(now.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Sheds `need` of a server's oldest events of the [`SHED_FIRST`] kinds. How many went.
    pub(crate) async fn make_room(&self, server: &str, need: i64) -> sqlx::Result<i64> {
        let marks = vec!["?"; SHED_FIRST.len()].join(", ");
        let sql = format!("DELETE FROM session_events WHERE rowid IN (SELECT rowid FROM session_events WHERE server_id = ? AND kind IN ({marks}) ORDER BY at LIMIT ?)");
        let mut q = sqlx::query(&sql).bind(server);
        for kind in SHED_FIRST {
            q = q.bind(*kind);
        }
        Ok(q.bind(need).execute(&self.pool).await?.rows_affected() as i64)
    }

    /// [`Self::record_events`] with `cap` events at most live for the server (the tests').
    pub(crate) async fn record_events_up_to(&self, server: &str, body: &Value, cap: i64) -> sqlx::Result<usize> {
        let Some(list) = body["events"].as_array() else { return Ok(0) };
        let now = identity::now();
        let mut stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_events WHERE server_id = ?")
            .bind(server)
            .fetch_one(&self.pool)
            .await?;
        // At the limit: the oldest chatter goes, not the new events.
        let coming = list.len().min(MAX_EVENTS) as i64;
        if stored + coming > cap {
            let shed = self.make_room(server, stored + coming - cap + SHED_SLACK).await?;
            stored -= shed;
            self.note_events_full("events_shed_at", now).await?;
            tracing::warn!("server {server}: {stored} session events live, at the limit of {cap}; shed {shed} of the oldest log lines and room updates");
            if stored + coming > cap {
                self.note_events_full("events_dropped_at", now).await?;
                tracing::error!("server {server}: session events at the limit with nothing left to shed; new ones are being dropped");
            }
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut kept = 0;
        for e in list.iter().take(MAX_EVENTS) {
            let (Some(id), Some(at)) = (e["id"].as_i64().filter(|n| *n > 0), e["at"].as_i64()) else {
                continue;
            };
            let last_at = e["last_at"].as_i64().unwrap_or(at).max(at);
            if at < now - KEEP_FOR || last_at > now + 300 {
                continue;
            }
            let Some(kind) = e["kind"].as_str().and_then(|k| KINDS.iter().find(|known| **known == k)) else {
                continue;
            };
            let Some(detail) = clean_detail(&e["detail"]).map(|d| d.to_string()).filter(|d| d.len() <= MAX_DETAIL) else {
                continue;
            };
            let player = e["player"].as_i64().filter(|n| (0..=i64::from(u32::MAX)).contains(n));
            let name = clean(e["name"].as_str().unwrap_or_default(), 40);
            let count = e["count"].as_i64().unwrap_or(1).clamp(1, 1_000_000);
            let sql = if stored >= cap {
                // Full: only events already here change.
                "UPDATE session_events SET last_at = ?3, count = ?8, detail = ?7 WHERE server_id = ?1 AND id = ?2"
            } else {
                "INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail, count) VALUES (?1, ?2, ?9, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (server_id, id) DO UPDATE SET last_at = excluded.last_at, count = excluded.count, detail = excluded.detail"
            };
            // How many more times it happened than this event said before (a repeat sent again
            // comes with its whole count): for the matches' table (RP4, RP5).
            let before: Option<i64> = sqlx::query_scalar("SELECT count FROM session_events WHERE server_id = ? AND id = ?")
                .bind(server)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
            let parsed: Value = serde_json::from_str(&detail).unwrap_or_default();
            let written = sqlx::query(sql)
                .bind(server)
                .bind(id)
                .bind(last_at)
                .bind(player)
                .bind(&name)
                .bind(*kind)
                .bind(detail)
                .bind(count)
                .bind(at)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            let more = count - before.unwrap_or(0);
            if more > 0 || before.is_none() {
                crate::matches::note(&mut tx, server, at, last_at, player, &name, kind, &parsed, more.max(0)).await?;
            }
            // A beta's bug reports and after-match answers (BP13, BP15): filed once each.
            if before.is_none() && matches!(*kind, "beta_bug" | "beta_rating") {
                crate::beta_tests::note_event(&mut tx, server, at, player, &name, kind, &parsed).await?;
            }
            // (A full table's update of an event that isn't there wrote nothing: not kept; the
            // match tables above still had it.)
            if written > 0 {
                kept += 1;
            }
        }
        tx.commit().await?;
        Ok(kept)
    }

    /// The Sessions page: the servers, each player's timeline, the problems found, and what
    /// went wrong with the servers themselves, in a range (the last day by default).
    pub(crate) async fn sessions_view(&self, q: &SessionsQuery) -> sqlx::Result<Value> {
        let now = identity::now();
        let to = q.to.unwrap_or(now).min(now);
        let from = q.from.unwrap_or(to - 86_400).max(to - LONGEST_RANGE).min(to);
        let server = q.server.trim();
        // One player only on their own server.
        let player = q.player.filter(|_| !server.is_empty());
        let servers: Vec<(String, Option<String>)> = sqlx::query_as("SELECT id, json_extract(listing, '$.name') FROM servers ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        // A little before the range too: what a player was doing when it starts.
        let rows: Vec<(String, i64, i64, Option<i64>, Option<String>, String, String, i64)> = sqlx::query_as(
            "SELECT server_id, at, last_at, player, name, kind, detail, count FROM session_events
             WHERE last_at >= ?1 AND at <= ?2 AND (?3 = '' OR server_id = ?3) AND (?5 IS NULL OR player = ?5) ORDER BY at, id LIMIT ?4",
        )
        .bind(from - 3600)
        .bind(to)
        .bind(server)
        .bind(MOST_SHOWN + 1)
        .bind(player)
        .fetch_all(&self.pool)
        .await?;
        // An older range than the live database holds: its archived events too (retention).
        let mut rows = rows;
        if self.oldest_live_event().await?.is_none_or(|oldest| from - 3600 < oldest) {
            let archived = self.archived_events(from - 3600, to, server, player).await?;
            if !archived.is_empty() {
                rows.extend(
                    archived
                        .into_iter()
                        .map(|(server, _, at, last_at, player, name, kind, detail, count)| (server, at, last_at, player, name, kind, detail, count)),
                );
                rows.sort_by_key(|r| r.1);
                rows.truncate(usize::try_from(MOST_SHOWN + 1).unwrap_or(usize::MAX));
            }
        }
        let cut = rows.len() as i64 > MOST_SHOWN;
        let sessions: Vec<(String, i64, i64, Option<i64>)> = sqlx::query_as(
            "SELECT server_id, player, started, ended FROM play_sessions
             WHERE started <= ?2 AND COALESCE(ended, ?2) >= ?1 AND (?3 = '' OR server_id = ?3) AND (?4 IS NULL OR player = ?4) ORDER BY started",
        )
        .bind(from)
        .bind(to)
        .bind(server)
        .bind(player)
        .fetch_all(&self.pool)
        .await?;
        let names: Vec<(String, i64, String)> = sqlx::query_as(
            "SELECT p.server_id, p.id, p.name FROM players p
             WHERE EXISTS (SELECT 1 FROM play_sessions s WHERE s.server_id = p.server_id AND s.player = p.id AND s.started <= ?2 AND COALESCE(s.ended, ?2) >= ?1)
               AND (?3 = '' OR p.server_id = ?3) AND (?4 IS NULL OR p.id = ?4)",
        )
        .bind(from)
        .bind(to)
        .bind(server)
        .bind(player)
        .fetch_all(&self.pool)
        .await?;
        let alerts: Vec<(String, String, String, String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT kind, server_id, level, detail, started_at, resolved_at FROM alerts
             WHERE started_at <= ?2 AND COALESCE(resolved_at, ?2) >= ?1 AND (?3 = '' OR server_id = '' OR server_id = ?3) ORDER BY started_at",
        )
        .bind(from)
        .bind(to)
        .bind(server)
        .fetch_all(&self.pool)
        .await?;
        let pings: Vec<(String, i64, Option<f64>)> =
            sqlx::query_as("SELECT server_id, at, ms FROM server_pings WHERE at BETWEEN ?1 AND ?2 AND (?3 = '' OR server_id = ?3) ORDER BY server_id, at")
                .bind(from)
                .bind(to)
                .bind(server)
                .fetch_all(&self.pool)
                .await?;

        let mut outages: Vec<Value> = alerts
            .into_iter()
            .map(|(kind, server, level, detail, started, resolved)| json!({ "server": server, "kind": kind, "level": level, "text": detail, "from": started, "to": resolved }))
            .collect();
        outages.extend(unanswered_pings(&pings));

        // Reading up to MOST_SHOWN events and working out the timelines and problems is
        // seconds of work on a busy week: off the runtime's threads, which servers' calls need
        // (R14: one Sessions page held them 2-4 s).
        let names: HashMap<(String, i64), String> = names.into_iter().map(|(s, id, name)| ((s, id), name)).collect();
        let (events, timelines, graphics, files) = tokio::task::spawn_blocking(move || {
            let events: Vec<Event> = rows
                .into_iter()
                .take(MOST_SHOWN as usize)
                .map(|(server, at, last_at, player, name, kind, detail, count)| Event {
                    server,
                    at,
                    last_at,
                    player,
                    name: name.unwrap_or_default(),
                    kind,
                    detail: serde_json::from_str(&detail).unwrap_or_else(|_| json!({})),
                    count,
                })
                .collect();
            let timelines = timelines(&events, &sessions, &names, from, to);
            let graphics = graphics_split(&events, from);
            let files = game_files(&events).0;
            (events, timelines, graphics, files)
        })
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        let events = self.mark_witnesses(events).await?;
        let mut problems = tokio::task::spawn_blocking(move || problems(&events))
            .await
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        problems.retain(|p| p["at"].as_i64().is_some_and(|at| (from..=to).contains(&at)));
        // A match the server reported finished with players in it wasn't waited in alone
        // (they may have joined in a way no event shows).
        let played: Vec<(String, i64)> = sqlx::query_as("SELECT server_id, started FROM matches WHERE players >= 2 AND started BETWEEN ?1 AND ?2")
            .bind(from - 3600)
            .bind(to)
            .fetch_all(&self.pool)
            .await?;
        problems.retain(|p| {
            let Some(since) = p["room_since"].as_i64() else { return true };
            !played.iter().any(|(sv, started)| p["server"] == json!(sv) && (started - since).abs() <= 5)
        });
        problems.sort_by_key(|p| std::cmp::Reverse(p["at"].as_i64()));
        let labels: Vec<(String, i64, String)> = sqlx::query_as("SELECT kind, id, name FROM labels").fetch_all(&self.pool).await?;
        Ok(json!({
            "labels": crate::game_names::labels(labels),
            "from": from,
            "to": to,
            "servers": servers.into_iter().map(|(id, name)| json!({ "id": id, "name": name })).collect::<Vec<_>>(),
            "players": timelines,
            "problems": problems,
            "outages": outages,
            "graphics": graphics,
            "files": files,
            "cut": cut,
        }))
    }
}

/// The players whose game signed in from `from` on, by the renderer it said (0.5.0 games
/// on): each player once, by the last one their game said, since a player can switch.
/// `unknown` are those whose game never said (an older add-on).
fn graphics_split(events: &[Event], from: i64) -> Value {
    let mut players: HashMap<(&str, i64), (i64, Option<&str>)> = HashMap::new();
    for e in events.iter().filter(|e| e.kind == "signin" && e.last_at >= from) {
        let Some(player) = e.player else { continue };
        let said = e.detail["graphics"].as_str().filter(|g| matches!(*g, "dx9" | "dx11"));
        let seen = players.entry((e.server.as_str(), player)).or_insert((i64::MIN, None));
        // The latest that said one; one that didn't never hides one that did.
        if said.is_some() && e.last_at >= seen.0 {
            *seen = (e.last_at, said);
        }
    }
    let count = |g: Option<&str>| players.values().filter(|(_, said)| *said == g).count();
    json!({ "dx9": count(Some("dx9")), "dx11": count(Some("dx11")), "unknown": count(None) })
}

/// A match its host ends this soon after it started, with others in it, ended early (F4).
const EARLY_END_SECS: i64 = 120;
/// How many such matches before the host is flagged.
const EARLY_ENDS_FLAGGED: usize = 3;

/// Hosts whose matches end soon after they start (F4): the host's game ending its match room
/// within [`EARLY_END_SECS`] of saying it was under way, with someone else in it (0.5.0 games'
/// `leave`: `under_way_for`, `members`). A host quitting when losing, or breaking matches up,
/// does it again and again: flagged on the [`EARLY_ENDS_FLAGGED`]th, once.
fn early_ends(events: &[Event]) -> Vec<Value> {
    let mut by_host: HashMap<(String, String), Vec<&Event>> = HashMap::new();
    for e in events.iter().filter(|e| {
        e.kind == "leave"
            && e.detail["ended"] == true
            && e.detail["under_way_for"].as_i64().is_some_and(|s| s < EARLY_END_SECS)
            && e.detail["members"].as_i64().is_some_and(|m| m >= 2)
    }) {
        by_host.entry(e.who()).or_default().push(e);
    }
    let mut out = Vec::new();
    for list in by_host.values_mut() {
        if list.len() < EARLY_ENDS_FLAGGED {
            continue;
        }
        list.sort_by_key(|e| e.at);
        let e = list[EARLY_ENDS_FLAGGED - 1];
        let times: Vec<String> = list.iter().map(|o| format!("{} s", o.detail["under_way_for"])).collect();
        out.push(json!({
            "at": e.at, "server": e.server, "level": "warn", "player": e.player, "name": e.name,
            "title": format!("{}'s matches end soon after they start", e.name),
            "text": format!(
                "They ended {} matches they hosted, with players in them, within {EARLY_END_SECS} s of the round starting ({}). A host quitting when losing, or breaking matches up: check their matches and reports",
                list.len(),
                times.join(", ")
            ),
        }));
    }
    out
}

/// How many players must have said a file before anyone's copy of it is judged, and how many
/// must share a hash (or a file the game doesn't ship) for it to be usual.
const FILES_JUDGED_FROM: usize = 10;
const FILES_USUAL_FROM: usize = 3;

/// The game's files (`game_files`, 0.5.0 on; report only): each player's latest, compared with
/// everyone's. A hash of a file few players share, when enough players said that file, is a
/// file that differs: an edited executable or package, a crack's DLL. Another file next to the
/// game's (a loose `.ini` override, a DLL) is noted when few players have it. Steam and Ubisoft
/// Connect copies, and language builds, each have hashes many players share, so they're usual.
/// Gives `{reporting, differ}` for the page, and the problems.
fn game_files(events: &[Event]) -> (Value, Vec<Value>) {
    let mut latest: HashMap<(String, String), &Event> = HashMap::new();
    for e in events.iter().filter(|e| e.kind == "game_files") {
        let seen = latest.entry(e.who()).or_insert(e);
        if e.last_at >= seen.last_at {
            *seen = e;
        }
    }
    let hashes = |e: &Event| -> Vec<(String, String)> {
        e.detail
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| k.as_str() != "others")
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
            .collect()
    };
    let others = |e: &Event| -> Vec<String> {
        e.detail["others"]
            .as_str()
            .unwrap_or_default()
            .split(", ")
            .filter(|n| !n.is_empty() && *n != "…")
            .map(str::to_string)
            .collect()
    };
    // How many players said each file, each hash of it, and each other file.
    let mut said: HashMap<String, usize> = HashMap::new();
    let mut shared: HashMap<(String, String), usize> = HashMap::new();
    let mut other_count: HashMap<String, usize> = HashMap::new();
    for e in latest.values() {
        for (name, hash) in hashes(e) {
            *said.entry(name.clone()).or_default() += 1;
            *shared.entry((name, hash)).or_default() += 1;
        }
        for name in others(e) {
            *other_count.entry(name.to_ascii_lowercase()).or_default() += 1;
        }
    }
    let reporting = latest.len();
    let mut differ = 0;
    let mut out = Vec::new();
    let mut players: Vec<&&Event> = latest.values().collect();
    players.sort_by_key(|e| (e.at, e.server.clone(), e.player));
    for e in players {
        let mut odd: Vec<String> = hashes(e)
            .into_iter()
            .filter(|(name, hash)| said[name] >= FILES_JUDGED_FROM && shared[&(name.clone(), hash.clone())] < FILES_USUAL_FROM)
            .map(|(name, _)| name)
            .collect();
        odd.sort();
        let rare: Vec<String> = if reporting >= FILES_JUDGED_FROM {
            others(e).into_iter().filter(|n| other_count[&n.to_ascii_lowercase()] < FILES_USUAL_FROM).collect()
        } else {
            Vec::new()
        };
        if !odd.is_empty() {
            differ += 1;
            out.push(json!({
                "at": e.at, "server": e.server, "level": "warn", "player": e.player, "name": e.name,
                "title": format!("{}'s game files differ from other players'", e.name),
                "text": format!(
                    "{}: a copy fewer than {FILES_USUAL_FROM} of the {reporting} players have (an edited file, or a crack's). Report only: the add-on says it, and a modified one can say anything{}",
                    odd.join(", "),
                    if rare.is_empty() { String::new() } else { format!(". Also next to the game: {}", rare.join(", ")) }
                ),
            }));
        } else if !rare.is_empty() {
            out.push(json!({
                "at": e.at, "server": e.server, "level": "info", "player": e.player, "name": e.name,
                "title": format!("{}'s game has files few others have", e.name),
                "text": format!("Next to the game's: {} (a loose .ini overrides the game's own; a DLL can be a mod or a tool)", rare.join(", ")),
            }));
        }
    }
    (json!({ "reporting": reporting, "differ": differ }), out)
}

/// Times a server's API didn't answer two pings or more in a row (pings come every minute).
fn unanswered_pings(pings: &[(String, i64, Option<f64>)]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut run: Option<(String, i64, i64, usize)> = None;
    let close = |run: Option<(String, i64, i64, usize)>, out: &mut Vec<Value>| {
        if let Some((server, start, end, n)) = run.filter(|r| r.3 >= 2) {
            out.push(json!({
                "server": server, "kind": "api_unanswered", "level": "warn",
                "text": format!("The server's API didn't answer the coordinator ({n} pings in a row)"),
                "from": start, "to": end,
            }));
        }
    };
    for (server, at, ms) in pings {
        let same = run.as_ref().is_some_and(|r| r.0 == *server);
        if ms.is_none() {
            match &mut run {
                Some(r) if same => {
                    r.2 = *at;
                    r.3 += 1;
                }
                _ => {
                    close(run.take(), &mut out);
                    run = Some((server.clone(), *at, *at, 1));
                }
            }
        } else {
            close(run.take(), &mut out);
        }
    }
    close(run, &mut out);
    out
}

/// A room a player was in, while they were.
#[derive(Debug, Clone)]
struct Stay {
    room: (i64, i64),
    from: i64,
    kind: String,
    mode: String,
    private: bool,
    host: bool,
    /// Whose room it is (empty when the event didn't say).
    host_name: String,
    /// The map and game mode the room said (session attributes 101 and 102), if any.
    map: Option<i64>,
    game_mode: Option<i64>,
    /// How the player's game reached the host's, when they joined: [`NET_KEYS`].
    net: Value,
}

/// What a join says of the network between the guest and the host (the server's
/// `nat_helper::Path::detail`): each one's ping to the server, whether the relay carried
/// their traffic, and if so their round trip through it next to the least a direct one could
/// take.
const NET_KEYS: &[&str] = &["ping_ms", "host_ping_ms", "relayed", "relay_ms", "direct_ms"];

/// A stay that ended (or the range did): who, and how it ended.
struct Closed {
    who: (String, String),
    name: String,
    epoch: i64,
    stay: Stay,
    to: i64,
    /// How it ended: `how` (`left`, `removed` with `by_name`, `abandoned`, `dropped`,
    /// `restarted`, `signed_out`, `server_restart`, `still`) and whether the room `ended`.
    end: Value,
}

/// Each player's timeline: when they were online, the rooms they were in (party or match,
/// whose, which map, with whom and for how long, how they left), and the events worth a mark
/// (searches, stats, refusals, a game that restarted...).
fn timelines(events: &[Event], sessions: &[(String, i64, i64, Option<i64>)], names: &HashMap<(String, i64), String>, from: i64, to: i64) -> Vec<Value> {
    let mut players: BTreeMap<(String, String), Value> = BTreeMap::new();
    // Only adds the player: no copy of what they have so far (it held every mark, and copying
    // it for each event was minutes of work for a player with tens of thousands a week).
    let entry = |players: &mut BTreeMap<(String, String), Value>, who: (String, String), name: &str| {
        players
            .entry(who.clone())
            .or_insert_with(|| json!({ "server": who.0, "player": who.1.parse::<i64>().ok(), "name": name, "online": [], "rooms": [], "marks": [] }));
    };
    for (server, player, started, ended) in sessions {
        let who = (server.clone(), player.to_string());
        let name = names.get(&(server.clone(), *player)).cloned().unwrap_or_else(|| format!("#{player}"));
        entry(&mut players, who.clone(), &name);
        let p = players.get_mut(&who).expect("just added");
        p["online"].as_array_mut().expect("an array").push(json!([started.max(&from), ended.map(|e| e.min(to))]));
    }

    let mut epoch: HashMap<&str, i64> = HashMap::new();
    let mut open: HashMap<(String, String), Vec<(Stay, String, i64)>> = HashMap::new();
    let mut closed: Vec<Closed> = Vec::new();
    // When each player's game was last heard from (any event), for a restart's time.
    let mut heard: HashMap<(String, String), i64> = HashMap::new();
    let close_all = |open: &mut HashMap<(String, String), Vec<(Stay, String, i64)>>, closed: &mut Vec<Closed>, who: &(String, String), at: i64, end: Value| {
        for (stay, name, ep) in open.remove(who).unwrap_or_default() {
            closed.push(Closed {
                who: who.clone(),
                name,
                epoch: ep,
                stay,
                to: at,
                end: end.clone(),
            });
        }
    };
    for e in events {
        let who = e.who();
        if e.kind == "server_start" {
            epoch.insert(&e.server, e.at);
            // Everyone on that server is out of every room.
            let on: Vec<_> = open.keys().filter(|w| w.0 == e.server).cloned().collect();
            for w in on {
                close_all(&mut open, &mut closed, &w, e.at, json!({ "how": "server_restart" }));
            }
            continue;
        }
        entry(&mut players, who.clone(), &e.name);
        if let Some(p) = players.get_mut(&who) {
            if !e.name.is_empty() {
                p["name"] = json!(e.name);
            }
        }
        let ep = epoch.get(e.server.as_str()).copied().unwrap_or(0);
        let mut mark: Option<Value> = None;
        match e.kind.as_str() {
            // Signed in with rooms still open: the game before stopped without a word (it
            // restarted, or crashed), and its rooms ended when it was last heard from.
            "signin" if open.get(&who).is_some_and(|o| !o.is_empty()) => {
                let last = heard.get(&who).copied().unwrap_or(e.at).min(e.at);
                let in_match = open.get(&who).is_some_and(|o| o.iter().any(|(s, _, _)| s.kind == "match"));
                // Ended by the sign-in: a game in a match sends next to nothing, so the last
                // thing heard is often its join, and ending there would make a 40-minute match
                // read "<1 s, alone". When it was last heard goes with it.
                close_all(&mut open, &mut closed, &who, e.at, json!({ "how": "restarted", "last_heard": last }));
                mark = Some(json!({
                    "at": e.at, "last_at": e.at, "kind": "restart", "count": 1, "last_heard": last, "in_match": in_match,
                    "text": format!(
                        "Signed in again: the game before stopped without signing out (restarted, or crashed) {}",
                        if e.at - last < 60 { format!("{} s earlier", e.at - last) } else { format!("{} min earlier", (e.at - last) / 60) }
                    ),
                }));
            }
            "room" | "join" => {
                if let Some(room) = e.room() {
                    let stays = open.entry(who.clone()).or_default();
                    if !stays.iter().any(|(s, _, _)| s.room == room) {
                        stays.push((
                            Stay {
                                room,
                                from: e.at,
                                kind: e.str("room_kind").to_string(),
                                mode: e.str("mode").to_string(),
                                private: e.detail["private"].as_bool().unwrap_or(false),
                                host: e.kind == "room",
                                host_name: e.str("host_name").to_string(),
                                map: e.detail["map"].as_i64(),
                                game_mode: e.detail["game_mode"].as_i64(),
                                net: NET_KEYS
                                    .iter()
                                    .filter_map(|k| e.detail.get(*k).filter(|v| v.is_number() || v.is_boolean()).map(|v| ((*k).to_string(), v.clone())))
                                    .collect::<serde_json::Map<_, _>>()
                                    .into(),
                            },
                            e.name.clone(),
                            ep,
                        ));
                    }
                }
            }
            "leave" => {
                if let (Some(room), Some(stays)) = (e.room(), open.get_mut(&who)) {
                    if let Some(i) = stays.iter().position(|(s, _, _)| s.room == room) {
                        let (stay, name, ep) = stays.remove(i);
                        let mut end = serde_json::Map::new();
                        end.insert("how".into(), json!(e.str("how")));
                        for k in ["by_name", "ended"] {
                            if let Some(v) = e.detail.get(k) {
                                end.insert(k.into(), v.clone());
                            }
                        }
                        closed.push(Closed {
                            who: who.clone(),
                            name,
                            epoch: ep,
                            stay,
                            to: e.at,
                            end: end.into(),
                        });
                    }
                }
            }
            "signout" => close_all(&mut open, &mut closed, &who, e.at, json!({ "how": "signed_out", "signout": e.str("how") })),
            _ => {}
        }
        heard.insert(who.clone(), heard.get(&who).copied().unwrap_or(0).max(e.last_at.max(e.at)));
        let mark = mark.or_else(|| {
            (e.last_at >= from && !matches!(e.kind.as_str(), "room" | "leave" | "join" | "signout")).then(|| {
                let mut m = json!({ "at": e.at.max(from), "last_at": e.last_at, "kind": e.kind, "count": e.count, "text": describe(e), "report": e.detail.get("report") });
                if let Some(level) = mark_level(e) {
                    m["level"] = json!(level);
                }
                // A recording's id, for the replay viewer.
                if e.kind == "recording" {
                    m["recording"] = e.detail["id"].clone();
                }
                // The start of a run of plain witness reports (fold_witness).
                if e.kind == "witness" && e.detail["over"].as_array().is_none_or(Vec::is_empty) {
                    let (p, n) = (e.detail["pawns"].as_i64().unwrap_or(0), e.detail["named"].as_i64().unwrap_or(0));
                    m["plain"] = json!(true);
                    m["pawns"] = json!([p, p]);
                    m["named"] = json!([n, n]);
                }
                m
            })
        });
        if let (Some(mark), Some(p)) = (mark, players.get_mut(&who)) {
            if mark["last_at"].as_i64().is_some_and(|t| t >= from) {
                let marks = p["marks"].as_array_mut().expect("an array");
                if !fold_witness(marks, &mark, e) {
                    marks.push(mark);
                }
            }
        }
    }
    // Still in a room at the end of the range.
    let still: Vec<_> = open.keys().cloned().collect();
    for who in still {
        close_all(&mut open, &mut closed, &who, to, json!({ "how": "still" }));
    }

    // With whom: who else was in the same room at the same time, and for how long together.
    let mut by_room: HashMap<(&str, i64, (i64, i64)), Vec<&Closed>> = HashMap::new();
    for c in &closed {
        by_room.entry((c.who.0.as_str(), c.epoch, c.stay.room)).or_default().push(c);
    }
    for c in &closed {
        if c.to < from {
            continue;
        }
        let mut with: Vec<(String, i64)> = by_room
            .get(&(c.who.0.as_str(), c.epoch, c.stay.room))
            .into_iter()
            .flatten()
            .filter(|o| o.who != c.who)
            .map(|o| (o.name.clone(), c.to.min(o.to) - c.stay.from.max(o.stay.from)))
            .filter(|(_, together)| *together > 0)
            .collect();
        with.sort();
        with.dedup_by(|a, b| {
            let same = a.0 == b.0;
            if same {
                b.1 += a.1;
            }
            same
        });
        let stayed = c.to - c.stay.from;
        // Only for someone there for part of it: the 1 s a removed player spent in a match.
        let together: serde_json::Map<String, Value> = with.iter().filter(|(_, t)| *t < stayed).map(|(n, t)| (n.clone(), json!(t))).collect();
        if let Some(p) = players.get_mut(&c.who) {
            p["rooms"].as_array_mut().expect("an array").push(json!({
                "room": c.stay.room.0, "since": c.stay.room.1, "from": c.stay.from.max(from), "to": c.to.min(to), "kind": c.stay.kind,
                "mode": c.stay.mode, "private": c.stay.private, "host": c.stay.host, "host_name": c.stay.host_name,
                "map": c.stay.map, "game_mode": c.stay.game_mode,
                "with": with.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(), "together": together, "net": c.stay.net, "end": c.end,
            }));
        }
    }
    players
        .into_values()
        .map(|mut p| {
            if let Some(rooms) = p["rooms"].as_array_mut() {
                rooms.sort_by_key(|r| r["from"].as_i64());
            }
            p
        })
        .filter(|p| ["online", "rooms", "marks"].iter().any(|k| p[*k].as_array().is_some_and(|a| !a.is_empty())))
        .collect()
}

/// An event, said in a few words.
/// A run of witness reports this close together is one line on a timeline.
const WITNESS_RUN_GAP: i64 = 300;

/// Folds a plain witness report (nobody too fast) into the player's last plain one, when it
/// came within [`WITNESS_RUN_GAP`] of it: a game in a match sends one a minute, and each its
/// own line buried the rest of the timeline. The line then says the run's range of characters
/// and named ones, how many reports, and from when to when. A report of someone too fast is
/// never folded. Answers whether it was folded (else it's a mark of its own).
fn fold_witness(marks: &mut [Value], mark: &Value, e: &Event) -> bool {
    let plain = |d: &Value| d["over"].as_array().is_none_or(Vec::is_empty);
    if e.kind != "witness" || !plain(&e.detail) {
        return false;
    }
    let pawns = e.detail["pawns"].as_i64().unwrap_or(0);
    let named = e.detail["named"].as_i64().unwrap_or(0);
    let Some(last) = marks.iter_mut().rev().find(|m| m["kind"] == "witness" && m["plain"] == true) else {
        return false;
    };
    if mark["at"].as_i64().unwrap_or(0) - last["last_at"].as_i64().unwrap_or(0) > WITNESS_RUN_GAP {
        return false;
    }
    let range = |v: &Value, x: i64| [v[0].as_i64().unwrap_or(x).min(x), v[1].as_i64().unwrap_or(x).max(x)];
    let (p, n) = (range(&last["pawns"], pawns), range(&last["named"], named));
    let count = last["count"].as_i64().unwrap_or(1) + e.count.max(1);
    last["pawns"] = json!(p);
    last["named"] = json!(n);
    last["count"] = json!(count);
    last["last_at"] = json!(mark["last_at"]);
    let span = |[a, b]: [i64; 2]| if a == b { a.to_string() } else { format!("{a}-{b}") };
    let minutes = (last["last_at"].as_i64().unwrap_or(0) - last["at"].as_i64().unwrap_or(0)) / 60;
    last["text"] = json!(format!(
        "Their game watched {} player characters ({} named): {count} reports over {minutes} min",
        span(p),
        span(n)
    ));
    true
}

fn describe(e: &Event) -> String {
    let times = if e.count > 1 { format!(" ({} times)", e.count) } else { String::new() };
    match e.kind.as_str() {
        "signin" => "Signed in".into(),
        "client_unverified" => format!(
            "Not one of the project's releases: {} ({}){}",
            e.str("client"),
            e.str("why"),
            if e.detail["refused"].as_bool() == Some(true) { "; refused" } else { "" }
        ),
        "signin_refused" => {
            let why = match e.str("reason") {
                "outdated" => format!("outdated client {}", e.str("client")),
                "no_current_client" => "its game client isn't current (or never signed in to the API)".into(),
                "name_not_allowed" => "its name breaks the rules, and it hasn't chosen another".into(),
                // Failures (password guessing); servers before 0.4.4 said it for both limits.
                "too_many" => "too many failed sign-ins (or sign-ins, from a server before 0.4.4)".into(),
                // Every sign-in counts: a game signing in again and again, each time fine.
                "too_many_signins" => "too many sign-ins from their address".into(),
                "wrong_password" => "wrong password".into(),
                "banned" => "banned".into(),
                "maintenance" => "a maintenance window closed the server (not a tester)".into(),
                other => other.to_string(),
            };
            format!("Sign-in refused: {}{times}", why.trim())
        }
        "search" => {
            let found = e.detail["found"].as_i64().unwrap_or(0);
            let hidden = other_data(e).map_or_else(String::new, |hidden| format!(" ({hidden})"));
            // What the server left out, and why (0.5.0 servers).
            let left_out: Vec<String> = [
                ("started", "with hosts turning joiners away"),
                ("avoided", "with someone they blocked"),
                ("far", "with far hosts"),
            ]
            .iter()
            .filter_map(|(key, why)| e.detail[*key].as_i64().filter(|n| *n > 0).map(|n| format!("{n} {why}")))
            .collect();
            let left_out = if e.detail["steered"] == "new" {
                "; they asked for a new match".to_string()
            } else if left_out.is_empty() {
                String::new()
            } else {
                format!("; left out {}", left_out.join(", "))
            };
            format!(
                "Searched for {}: {}{hidden}{left_out}",
                query_name(e.detail["query"].as_i64().unwrap_or(0)),
                if found == 0 { "nothing found".into() } else { format!("{found} found") }
            )
        }
        // The game's own party or a room already gone (0.4.4 servers say so): its churn.
        "join_failed" if e.detail["own"] == true => format!(
            "The game reported its own room, or one already gone, as a failed join ({}): its own churn, not a failed join",
            join_why(e)
        ),
        "join_failed" => {
            // The room the server had just given them, when the game named another (its own
            // split party, or none).
            let reported = match e.detail["reported_room"].as_i64() {
                Some(r) if Some(r) != e.detail["room"].as_i64() => format!("; the game named room {r}"),
                _ => String::new(),
            };
            match e.detail["host_name"].as_str() {
                Some(host) => format!("Couldn't join {host}'s room ({}{reported})", join_why(e)),
                None => format!("Couldn't join a room ({}{reported})", join_why(e)),
            }
        }
        "login_stalled" => {
            let since = e.at - e.detail["since"].as_i64().unwrap_or(e.at);
            format!(
                "The server's replies weren't reaching the game: {} of its packets given up on{}",
                e.detail["packets"].as_i64().unwrap_or(0),
                if since >= 60 { format!(" in {} min", since / 60) } else { String::new() }
            )
        }
        "invite" => match e.detail["to_name"].as_str() {
            Some(to) if e.room().is_some() => format!("Invited {to}"),
            Some(to) => format!("Invited {to}, but had no room to invite them into"),
            None => "Invited someone".into(),
        },
        "invite_delivered" => format!("Got {}'s invitation", e.detail["from_name"].as_str().unwrap_or("an")),
        "address_change" => format!(
            "Their address changed ({} to {}{}) at {}: {}",
            e.str("from"),
            e.str("to"),
            match e.str("net") {
                "cloudflare_warp" => ", Cloudflare WARP",
                "same_16" => ", the same provider's range",
                _ => "",
            },
            match e.str("where") {
                "secure" => "the game's sign-in ticket",
                "api" => "their launcher's or game's sign-in",
                other => other,
            },
            match e.str("outcome") {
                "refused" => "not signed in",
                "proven" => "signed in (their launcher had signed in from there)",
                _ => "signed in (a neighbouring address)",
            }
        ),
        "profile" => format!("Their game's profile: {} XP", e.detail["xp"].as_u64().unwrap_or(0)),
        "round_result" => format!(
            "Round {} ended{}{}",
            e.detail["round"].as_i64().map_or_else(|| "?".to_string(), |r| r.to_string()),
            e.detail["winner_team"].as_i64().map_or_else(String::new, |t| format!(", team {t} won")),
            if e.detail["host"] == true { " (the host's word)" } else { "" }
        ),
        "unjoinable" if e.detail["hidden"] == true => format!(
            "Their match (room {}) let nobody in: {} failed joins from {} networks over {} s, none got in; left out of searches for {} min",
            e.detail["room"].as_u64().unwrap_or(0),
            e.detail["failures"].as_u64().unwrap_or(0),
            e.detail["networks"].as_u64().unwrap_or(0),
            e.detail["secs"].as_u64().unwrap_or(0),
            e.detail["for"].as_u64().unwrap_or(600) / 60
        ),
        "unjoinable" => format!(
            "Their match (room {}) is back in searches: {}",
            e.detail["room"].as_u64().unwrap_or(0),
            match e.str("why") {
                "joined" => "a join into it worked",
                "tunnel" => "their tunnel to the server opened again",
                "new_connection" => "their game's connection to the server was replaced",
                "relayed" => "their games go through the relay now",
                _ => "their connection changed",
            }
        ),
        "oversized" => format!(
            "In a match past its mode's size: {} players in a mode made for {}",
            e.detail["players"].as_u64().unwrap_or(0),
            e.detail["size"].as_u64().unwrap_or(0)
        ),
        "relay_pings" => format!(
            "Pings to the relays: nearest {} at {} ms{}",
            e.detail["best"].as_str().unwrap_or("?"),
            e.detail["best_ms"].as_u64().unwrap_or(0),
            e.detail["second_ms"].as_u64().map_or_else(String::new, |ms| format!(", the next at {ms} ms"))
        ),
        "unreachable" => match e.detail["peer"].as_str() {
            Some(peer) if e.detail["house"] == true => format!("Their game couldn't reach {peer} on their home network; they meet at the relay from now on"),
            Some(peer) if e.detail["found"] == true => format!(
                "Their game couldn't reach {peer} ({}){}",
                if e.detail["relayed"] == true { "relayed" } else { "direct" },
                if e.detail["together"] == true {
                    ""
                } else {
                    "; not a player they were with, so nothing moved"
                }
            ),
            _ => "Their game couldn't reach a player the server doesn't know at that address".into(),
        },
        "queue" => {
            let place = e.detail["place"].as_u64().unwrap_or(0);
            let waiting = e.detail["waiting"].as_u64().unwrap_or(0);
            let room = &e.detail["room"];
            if e.detail["left"] == true {
                format!("Left the queue for match {room} (was {place} of {})", waiting + 1)
            } else if e.detail["refused"] == "full" {
                format!("Couldn't queue for match {room}: its queue is full ({waiting} waiting)")
            } else {
                match e.detail["told"].as_str() {
                    Some("let_in") => format!("Let in from the queue for match {room} (was {place} of {waiting})"),
                    Some("wait") => format!(
                        "Told to wait for match {room}: {} free seat(s), {waiting} waiting, place {place}",
                        e.detail["free"].as_u64().unwrap_or(0)
                    ),
                    Some("refusing") => format!("In the queue for match {room}, but its host's game is turning players away"),
                    _ => format!(
                        "Queued for match {room}: place {place} of {waiting}{}",
                        if e.detail["why"]["refusing"] == true {
                            " (its host's game is turning players away)"
                        } else {
                            " (full)"
                        }
                    ),
                }
            }
        }
        "stats" => format!("Stats written: a mission or match ended{times}"),
        "room_update" => {
            let changes: Vec<String> = e.detail["changes"]
                .as_object()
                .into_iter()
                .flatten()
                .take(12)
                .map(|(k, v)| format!("{k}: {} → {}", v[0].as_str().unwrap_or("none"), v[1].as_str().unwrap_or("none")))
                .collect();
            format!(
                "Room {} changed{} ({} in it): {}",
                e.detail["room"],
                if e.detail["under_way"] == true { " during the match" } else { "" },
                e.detail["members"].as_u64().map_or_else(|| "?".to_string(), |m| m.to_string()),
                changes.join(", ")
            )
        }
        "match_state" => format!(
            "The host's game says its match is {} ({})",
            if e.detail["under_way"] == true { "under way" } else { "joinable" },
            e.detail["state"].as_str().unwrap_or("?")
        ),
        "player_report" => format!(
            "Reported {} for {} (report {})",
            e.detail["reported_name"].as_str().unwrap_or("a player"),
            e.detail["reason"].as_str().unwrap_or("?"),
            e.detail["report"].as_str().unwrap_or("?")
        ),
        "relay_address_mismatch" => format!(
            "The relay {} sees this player on another network than this server does (carrier-grade NAT?): its address for them wasn't used",
            e.detail["relay"].as_str().unwrap_or("?")
        ),
        // Not "HTTPS": since 0.5.8 a tunnel may run over UDP on the helper's port as well as in a
        // WebSocket, and neither server says which in the event (0.5.9's F5).
        "tunnel" => {
            if e.detail["open"] == true && e.detail["relay"] == true {
                "Signing in through the relay, in its tunnel (their route to the matchmaking server loses its answers)".into()
            } else if e.detail["open"] == true {
                "Playing through the server's tunnel".into()
            } else {
                "The tunnel closed".into()
            }
        }
        "nat" => {
            // Why (0.5.2's J5), from servers that say.
            let why = match e.str("why") {
                "asked" => " (they chose Always through the server)",
                "symmetric" => " (their router gives each destination its own port)",
                "no_mapping" => " (no port forwarded by their router)",
                "double_nat" => " (their router is behind another router or the provider's NAT)",
                "failed_joins" => " (moved: their joins kept failing as direct)",
                "unreachable_mapping" => " (their forwarded port didn't let anything in)",
                "split_ports" => " (their router forwards another port than the game sends from, and that one didn't let anything in)",
                "unreachable_peer" => " (moved: other players' games couldn't reach them)",
                _ => "",
            };
            if e.detail["relayed"].as_bool().unwrap_or(false) {
                format!("Online play relayed by the server{why}")
            } else {
                "Online play direct".into()
            }
        }
        "client_log" => {
            let times = if e.count > 1 { format!(" ({} times)", e.count) } else { String::new() };
            format!("Game {}: {}{times}", e.str("level"), e.str("message"))
        }
        "nat_lost" => format!(
            "The game stopped registering for online play ({} s since its last check-in) while still signed in: nobody could reach it until it registered again",
            e.detail["probe_secs"]
        ),
        "nat_missing" => format!(
            "In a room, but the game hadn't registered for online play {} s later: nobody could reach it",
            e.detail["after_secs"]
        ),
        "round_settings" if e.detail["during"] == true => format!("The round's settings changed while it ran: {}", setting_changes(e)),
        "round_settings" => format!(
            "A round started: {}",
            e.detail["settings"]
                .as_object()
                .map(|m| m.iter().map(|(k, v)| format!("{} {}", setting_name(k), v)).collect::<Vec<_>>().join(", "))
                .unwrap_or_default()
        ),
        "witness" => format!(
            "Their game watched {} player characters ({} named){}",
            e.detail["pawns"].as_i64().unwrap_or(0),
            e.detail["named"].as_i64().unwrap_or(0),
            e.detail["over"].as_array().filter(|o| !o.is_empty()).map_or_else(String::new, |o| format!(
                ": too fast, {}",
                o.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")
            ))
        ),
        "witnessed" if e.str("check") == "teamkill" => format!(
            "Seen killing {} of their own team in a match by player {}",
            e.detail["teamkills"].as_u64().unwrap_or(0),
            e.detail["by"]
        ),
        "witnessed" if e.str("check") == "fire_rate" => format!(
            "Seen firing {} faster than other players do by player {} ({} ms between shots, others {} ms)",
            e.str("weapon"),
            e.detail["by"],
            e.detail["fastest_shot_ms"],
            e.detail["others_ms"]
        ),
        "witnessed" => format!(
            "Seen moving faster than the game allows by player {} ({} s over; fastest {} against a walk of {})",
            e.detail["by"],
            e.detail["over_seconds"].as_i64().unwrap_or(0),
            e.detail["max_speed"],
            e.detail["ground_speed"]
        ),
        "recording" => format!(
            "Sent a match recording{}: {} min, {} characters ({} named), {} shots, {} kills (open it to watch)",
            Some(e.str("map")).filter(|m| !m.is_empty()).map(|m| format!(" on {m}")).unwrap_or_default(),
            (e.detail["seconds"].as_f64().unwrap_or(0.0) / 60.0).round(),
            e.detail["characters"].as_i64().unwrap_or(0),
            e.detail["named"].as_i64().unwrap_or(0),
            e.detail["shots"].as_i64().unwrap_or(0),
            e.detail["kills"].as_i64().unwrap_or(0)
        ),
        "fair_play" => format!(
            "The add-on's {} check: {}{}",
            match e.detail["check"].as_str() {
                Some("speed") => "speed",
                Some("code") => "game code",
                Some("trainer") => "known trainer",
                Some("tools") => "cheat tools",
                Some("ammo") => "ammo held",
                Some("teleport") => "teleporting",
                Some("held") => "value held",
                Some("mods") => "mods",
                Some("self") => "own code",
                Some("heartbeat") => "heartbeat",
                Some("rules") => "rules",
                Some("weapon") => "weapons",
                Some("pawn") => "character",
                Some("name") => "name",
                _ => "fair play",
            },
            e.detail["detail"].as_str().unwrap_or("?"),
            match crate::fair_play::noise_at(&e.detail, e.at) {
                Some(why) => format!(" (not counted: {why})"),
                None if e.detail["wine"] == true => String::from(" (under Wine or Proton, whose clocks and code differ: weigh it so)"),
                None => String::new(),
            }
        ),
        // A silent end (0.5.9's F8): no crash or freeze line, no address; the Crashes page lists
        // these apart. Its `code` already reads "the log just stopped, exit code …", so the log is
        // named once: in the code when there is one, in brackets when there isn't.
        "crash" if e.str("kind") == "silent_end" => match e.str("code") {
            "" => String::from("Their game ended silently (its log just stopped)"),
            code => format!("Their game ended silently: {code}"),
        },
        "crash" => format!(
            "Their game {} at {}{}{} (sent at its next start; the Crashes page groups them)",
            if e.str("kind") == "freeze" { "froze" } else { "crashed" },
            e.str("place"),
            Some(e.str("code")).filter(|c| !c.is_empty()).map(|c| format!(": {c}")).unwrap_or_default(),
            if e.detail["fatal"] == true { ", and closed" } else { ", and carried on" }
        ),
        "crash_fixes" => {
            let names = |key: &str| {
                e.detail[key]
                    .as_array()
                    .map(|l| l.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
                    .unwrap_or_default()
            };
            let (saved, missing) = (names("saves"), names("missing"));
            let mut said = Vec::new();
            if !saved.is_empty() {
                said.push(format!("crash fixes kept the game going: {}", saved.join(", ").replace(':', " ")));
            }
            if !missing.is_empty() {
                said.push(format!("didn't go in on {}: {}", e.str("exe"), missing.join(", ")));
            }
            if said.is_empty() {
                said.push(format!("{} crash fixes in", names("installed").len()));
            }
            said.join("; ")
        }
        "relay_gaps" => format!(
            "Their traffic through the relay went silent {} times (longest {:.1} s), {} with a burst after: held packets let go at once, as a lag switch does",
            e.detail["gaps"].as_i64().unwrap_or(0),
            e.detail["longest_ms"].as_f64().unwrap_or(0.0) / 1000.0,
            e.detail["bursts"].as_i64().unwrap_or(0)
        ),
        "relay_drop" => {
            let pps = |k: &str| e.detail[k].as_f64().map_or_else(|| "?".into(), |v| format!("{v:.0}"));
            let which = if e.str("direction") == "sending" { "from them" } else { "to them" };
            let fell = if e.detail["after"].as_f64() == Some(0.0) {
                format!("Relayed traffic {which} stopped ({} packets/s before)", pps("before"))
            } else {
                format!("Relayed traffic {which} fell: {} → {} packets/s", pps("before"), pps("after"))
            };
            if e.detail["player_quiet"] == true {
                format!("{fell}, and their launcher and game went quiet to the server too: their connection stalled")
            } else {
                fell
            }
        }
        "request_error" => format!("A request failed: {} {}{times}", e.str("call"), e.str("error")),
        "log_sent" => format!(
            "Sent its game log, as asked after {} (in Reports, Game logs)",
            match e.str("problem") {
                "join_failed" => "a failed join",
                "nat_lost" => "its registration lapsed",
                "relay_stopped" => "its relayed traffic stopped",
                "restarted" => "it dropped and came back",
                other => other,
            }
        ),
        "report_refused" => format!(
            "A report from the launcher was refused: {} ({} files, {} KB){times}",
            e.str("why"),
            e.detail["files"].as_i64().unwrap_or(0),
            e.detail["bytes"].as_i64().unwrap_or(0) / 1024
        ),
        other => other.to_string(),
    }
}

/// The problems in a run of events (sorted by time), each `{at, server, level (bad, warn,
/// info), player, name, title, text}`.
/// A failed join's code with its name: the game's codes are the CRC-32 of the error's name.
fn join_error(code: &str) -> String {
    let name = match code {
        "0xb08a1a05" => "CONNECTION_FAILED: couldn't reach the host",
        "0xac2d801a" => "CONNECTION_TIMED_OUT: the host's game stopped answering",
        "0xe4aaebcd" => "SESSION_JOIN_TIMED_OUT: the host didn't let them in in time",
        "0xca473b80" => "TICKET_PENDING: the join was still waiting for the host",
        "0x97182b1b" => "LOCKED_SESSION: the session was locked (its own party, or a host turning joiners away)",
        "0xbb263fc5" => "PRIVATE_SESSION: invite only",
        "0xeea440ee" => "DATA_VERSION_MISMATCH: different game data (a mod)",
        "0x9bf4cf37" => "VERSION_MISMATCH: the host's answer couldn't be read (different game data)",
        "0xcf964066" => "REFUSED: the host refused (the lobby was full at its current size)",
        "0xe92fbc33" => "INVALID_SESSION_ID: the room had just closed",
        "0x33ae7adc" => "LEAVING: the host was leaving",
        "0x546d52c6" => "DISSOLVED: the session was dissolved",
        "0x59d6f9cc" => "HOST_GONE: the host was gone",
        "0x0cba75b9" => "MIGRATION_FAILED: no new host was found",
        "0xe5d81913" => "INVALID_TICKET: the host didn't recognise the join",
        "0x886fca0f" => "KICKED: kicked by the host",
        "0x6bb1ca30" => "BANNED: banned by the host",
        "0xae3577f4" => "MAXIMUM_ROUTED_PEERS_REACHED: too many players reached through others",
        "0x926359dd" => "UNKNOWN",
        _ => return code.to_string(),
    };
    format!("{name}, {code}")
}

/// What a failed join's code means, as the server's `outcome` says it (reports.rs JoinOutcome).
fn code_outcome(code: &str) -> &'static str {
    match code {
        "0xcf964066" => "full",
        "0x97182b1b" | "0xbb263fc5" => "locked",
        "0xe92fbc33" | "0x33ae7adc" | "0x546d52c6" | "0x59d6f9cc" => "closed",
        "0xeea440ee" | "0x9bf4cf37" => "data_mismatch",
        _ => "failed",
    }
}

/// What a failed join ran into: the server's `outcome` (0.4.4 servers), else its code's.
fn join_outcome(e: &Event) -> &str {
    match e.str("outcome") {
        "" => code_outcome(e.str("code")),
        outcome => outcome,
    }
}

/// Why a join failed, in words, with the code; for different game data, whose is which
/// when the server could tell (0.4.4 servers).
fn join_why(e: &Event) -> String {
    let code = e.str("code");
    let outcome = join_outcome(e);
    let why = if outcome == "failed" || code_outcome(code) == outcome {
        join_error(code)
    } else {
        let what = match outcome {
            "full" => "the lobby was full (at its current size)",
            "locked" => "the session was locked (its own party, or a host turning joiners away)",
            "closed" => "the room had just closed",
            "data_mismatch" => "different game data (a mod)",
            other => other,
        };
        if code.is_empty() {
            what.to_string()
        } else {
            format!("{what}, {code}")
        }
    };
    match (outcome, data_mismatch(e)) {
        ("data_mismatch", Some(whose)) => format!("{why}: {whose}"),
        _ => why,
    }
}

/// Whose game data differs, from a failed join's `data` (attribute 107 of the joiner's own
/// room, `mine`, and of the room they tried, `theirs`) and the names of known values:
/// "Theusma01's game is unmodified; PlaySkill's game has the balaclava mod".
fn data_mismatch(e: &Event) -> Option<String> {
    let side = |name: &str, data: &str| match e.detail[name].as_str() {
        Some("unmodified") => Some("is unmodified".to_string()),
        Some(known) => Some(format!("has the {known}")),
        None => e.detail["data"][data].as_str().map(|hex| format!("has other data ({hex})")),
    };
    let host = e.detail["host_name"].as_str().map_or_else(|| "the host's game".to_string(), |h| format!("{h}'s game"));
    let joiner = if e.name.is_empty() {
        "the joiner's game".to_string()
    } else {
        format!("{}'s game", e.name)
    };
    let said: Vec<String> = [(host, side("theirs_name", "theirs")), (joiner, side("mine_name", "mine"))]
        .into_iter()
        .filter_map(|(who, what)| Some(format!("{who} {}", what?)))
        .collect();
    (!said.is_empty()).then(|| said.join("; "))
}

/// The lobbies a search that found nothing would have found but for their game data (0.4.4
/// servers say so in `other_data`): "2 open lobbies have other game data: theirs are
/// unmodified, this game's is 0xc37ed697".
fn other_data(e: &Event) -> Option<String> {
    let hidden = &e.detail["other_data"];
    let lobbies = hidden["lobbies"].as_i64().filter(|n| *n > 0)?;
    let data = |name: &str, hex: &str| {
        hidden[name]
            .as_str()
            .map(str::to_string)
            .or_else(|| hidden[hex].as_str().map(str::to_string))
            .unwrap_or_else(|| "unknown".into())
    };
    Some(format!(
        "{lobbies} open {} other game data: theirs {}, this game's {}",
        if lobbies == 1 { "lobby has" } else { "lobbies have" },
        data("theirs_name", "theirs"),
        data("mine_name", "mine")
    ))
}

/// A timeline mark's level, where it isn't the kind's own (the admin UI colours the rest by
/// kind): failed joins that are the game's churn or a full lobby, a player's own connection
/// stalling, and a sign-in whose replies were lost.
/// A round setting's script name as the admins read it ("m_fRespawnTimeSpyTeam": "spies'
/// respawn time").
fn setting_name(name: &str) -> String {
    match name {
        "m_fRespawnTime" => "respawn time".into(),
        "m_fGenericRespawnTime" => "respawn time (generic)".into(),
        "m_fRespawnTimeSpyTeam" => "spies' respawn time".into(),
        "m_fRespawnTimeMercTeam" => "mercs' respawn time".into(),
        "m_fRespawnTimeDefendingTeam" => "defenders' respawn time".into(),
        "m_fRespawnTimeCourierTeam" => "couriers' respawn time".into(),
        "m_fRespawnDelayMin" => "least respawn delay".into(),
        "m_fRespawnDelayMax" => "most respawn delay".into(),
        "m_fAutoRespawnTime" => "auto respawn time".into(),
        "m_fCurrentRoundTimeLimit" => "round time limit".into(),
        "m_iScoreLimit" => "score limit".into(),
        "m_iSuddenDeathScoreLimit" => "sudden death score limit".into(),
        "m_nSecondRoundScoreLimit" => "second round score limit".into(),
        "m_iRespawnLimit" => "respawn limit".into(),
        other => other.to_string(),
    }
}

/// A round's settings changes, "spies' respawn time 5 → 500".
fn setting_changes(e: &Event) -> String {
    e.detail["changes"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let at = |i: usize| v[i].as_f64().map_or_else(|| "none".to_string(), |x| x.to_string());
                    format!("{} {} → {}", setting_name(k), at(0), at(1))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// The attributes of a room's change that are its settings, not who's in it (seats 3 and 4, and
/// 112, the free seats, move as players come and go).
fn settings_changed(e: &Event) -> Vec<String> {
    e.detail["changes"]
        .as_object()
        .map_or_else(Vec::new, |c| c.keys().filter(|k| !matches!(k.as_str(), "3" | "4" | "112")).cloned().collect())
}

/// Times a player's relayed traffic goes silent then floods (F6) before it's a problem, and
/// over at least this long (seconds): more than one match.
const LAG_SWITCH_TIMES: usize = 3;
const LAG_SWITCH_SPREAD: i64 = 600;

fn mark_level(e: &Event) -> Option<&'static str> {
    match e.kind.as_str() {
        "join_failed" if e.detail["own"] == true => Some("info"),
        "join_failed" => match join_outcome(e) {
            "full" | "locked" => Some("warn"),
            "closed" => Some("info"),
            _ => None,
        },
        "relay_drop" if e.detail["player_quiet"] == true => Some("warn"),
        "login_stalled" => Some("warn"),
        "address_change" if e.str("outcome") == "refused" => Some("warn"),
        "address_change" => Some("info"),
        "oversized" => Some("warn"),
        "unjoinable" if e.detail["hidden"] == true => Some("warn"),
        "unjoinable" => Some("info"),
        // A silent end is always `fatal` (the game went), but not a proven crash: a warning.
        "crash" if e.str("kind") == "silent_end" => Some("warn"),
        "crash" if e.detail["fatal"] == true => Some("bad"),
        "crash" => Some("warn"),
        "crash_fixes" if e.detail["missing"].as_array().is_some_and(|m| !m.is_empty()) => Some("warn"),
        "search" if other_data(e).is_some() => Some("warn"),
        "player_report" => Some("warn"),
        // F4: the host changed the match's settings, or removed someone, during the match.
        "room_update" if e.detail["under_way"] == true && !settings_changed(e).is_empty() => Some("warn"),
        "leave" if e.detail["under_way"] == true && e.str("how") == "removed" => Some("warn"),
        // Mods loaded with the game (0.5.7) are noted, not a warning: overlays, texture and
        // file mods, translations.
        "fair_play" if e.detail["check"] == "mods" => None,
        // 0.5.8's weapon and health reports that aren't evidence (0.5.9): noted, not a warning.
        "fair_play" if crate::fair_play::noise_at(&e.detail, e.at).is_some() => None,
        "fair_play" => Some("warn"),
        "witnessed" => Some("warn"),
        "round_settings" if e.detail["during"] == true => Some("warn"),
        "relay_gaps" if e.detail["bursts"].as_i64().unwrap_or(0) > 0 => Some("warn"),
        _ => None,
    }
}

/// Whether the match `left` was left from ended then: it ended (its host closed it, or its
/// last player left), or everyone else in it then left too, within [`MATCH_END_WITHIN`].
/// The game goes quiet on the results screen and few matches write stats, so traffic
/// falling and then a leave is a match's end as often as a dropout; a dropout leaves the
/// others playing.
fn match_ended_around(room: &[&Event], left: &Event) -> bool {
    let window = left.at..=left.at + MATCH_END_WITHIN;
    if room.iter().any(|o| o.kind == "leave" && o.detail["ended"] == true && window.contains(&o.at)) {
        return true;
    }
    // Everyone else in it when they left: came in by then, and hadn't gone yet.
    let mut others: Vec<(String, String)> = Vec::new();
    for o in room
        .iter()
        .filter(|o| matches!(o.kind.as_str(), "room" | "join") && o.at <= left.at && o.who() != left.who())
    {
        let gone_before = room.iter().any(|l| l.kind == "leave" && l.who() == o.who() && (o.at..left.at).contains(&l.at));
        if !gone_before && !others.contains(&o.who()) {
            others.push(o.who());
        }
    }
    !others.is_empty() && others.iter().all(|who| room.iter().any(|l| l.kind == "leave" && &l.who() == who && window.contains(&l.at)))
}

pub(crate) fn problems(events: &[Event]) -> Vec<Value> {
    let mut out = Vec::new();
    let problem = |e: &Event, level: &str, title: String, text: String| json!({ "at": e.at, "server": e.server, "level": level, "player": e.player, "name": e.name, "title": title, "text": text });
    let by_who = {
        let mut m: HashMap<(String, String), Vec<&Event>> = HashMap::new();
        for e in events {
            m.entry(e.who()).or_default().push(e);
        }
        m
    };
    // Each room's events, and the invitations each player picked up: what the checks below
    // look through, rather than every event for each (a busy week is many thousands).
    let mut by_room: HashMap<(&str, Option<(i64, i64)>), Vec<&Event>> = HashMap::new();
    let mut delivered_to: HashMap<(&str, Option<i64>), Vec<&Event>> = HashMap::new();
    for e in events {
        if e.room().is_some() {
            by_room.entry((e.server.as_str(), e.room())).or_default().push(e);
        }
        if e.kind == "invite_delivered" {
            delivered_to.entry((e.server.as_str(), e.player)).or_default().push(e);
        }
    }
    let in_room = |server: &str, room: Option<(i64, i64)>| by_room.get(&(server, room)).cloned().unwrap_or_default();

    for e in events {
        match e.kind.as_str() {
            // Refused sign-ins, one problem a player (from their first): worse when they never
            // got in after.
            "signin_refused" => {
                let Some(list) = by_who.get(&e.who()) else { continue };
                let refusals: Vec<&&Event> = list.iter().filter(|o| o.kind == "signin_refused").collect();
                if !refusals.first().is_some_and(|first| std::ptr::eq(**first, e)) {
                    continue;
                }
                let last = refusals.iter().map(|o| o.last_at).max().unwrap_or(e.last_at);
                let got_in = list.iter().any(|o| o.kind == "signin" && o.at >= last);
                let total: i64 = refusals.iter().map(|o| o.count).sum();
                let only_passwords = refusals.iter().all(|o| o.str("reason") == "wrong_password");
                let level = if got_in || only_passwords && total < 5 { "info" } else { "bad" };
                if level == "info" && total < 3 {
                    continue;
                }
                let title = if got_in {
                    format!("{} was refused, then got in", e.name)
                } else {
                    format!("{} couldn't sign in", e.name)
                };
                let mut reasons: Vec<(String, i64)> = Vec::new();
                for o in &refusals {
                    let reason = describe(&Event { count: 1, ..(**o).clone() }).trim_start_matches("Sign-in refused: ").to_string();
                    match reasons.iter_mut().find(|(r, _)| *r == reason) {
                        Some((_, n)) => *n += o.count,
                        None => reasons.push((reason, o.count)),
                    }
                }
                let reasons: Vec<String> = reasons.into_iter().map(|(r, n)| if n > 1 { format!("{r} ({n} times)") } else { r }).collect();
                let mut p = problem(e, level, title, format!("Refused {total} times: {}", reasons.join("; ")));
                p["until"] = json!(last);
                out.push(p);
            }
            // The game's own party, or a room already gone: on its timeline only.
            "join_failed" if e.detail["own"] == true => {}
            "join_failed" => {
                let (level, title) = match join_outcome(e) {
                    // The host can raise the lobby's size; a retry often works.
                    "full" => ("warn", format!("{} couldn't join a full lobby", e.name)),
                    "locked" => ("warn", format!("{} couldn't join a room", e.name)),
                    "closed" => ("info", format!("{} tried to join a room that had just closed", e.name)),
                    "data_mismatch" => (
                        "bad",
                        match e.detail["host_name"].as_str() {
                            Some(host) => format!("{}'s game data didn't match {host}'s", e.name),
                            None => format!("{} couldn't join a room", e.name),
                        },
                    ),
                    _ => ("bad", format!("{} couldn't join a room", e.name)),
                };
                out.push(problem(e, level, title, describe(e)));
            }
            // The game kept signing in but the server's replies were lost on the way (Ghost_Leader
            // on eu1, 2026-10-09): one problem a player, from their first.
            "login_stalled" => {
                let Some(list) = by_who.get(&e.who()) else { continue };
                let stalls: Vec<&&Event> = list.iter().filter(|o| o.kind == "login_stalled").collect();
                if !stalls.first().is_some_and(|first| std::ptr::eq(**first, e)) {
                    continue;
                }
                // Each note carries its run's total so far: a run counts its latest.
                let mut runs: BTreeMap<i64, i64> = BTreeMap::new();
                for o in &stalls {
                    let run = runs.entry(o.detail["since"].as_i64().unwrap_or(o.at)).or_default();
                    *run = (*run).max(o.detail["packets"].as_i64().unwrap_or(0));
                }
                let packets: i64 = runs.values().sum();
                let noted: i64 = stalls.iter().map(|o| o.count).sum();
                let mut p = problem(
                    e,
                    "warn",
                    format!("{}'s game couldn't finish signing in", e.name),
                    format!(
                        "The server's replies weren't reaching their PC ({packets} packets given up on{}): their network, or something on their PC",
                        if noted > 1 { format!(", noted {noted} times") } else { String::new() }
                    ),
                );
                p["until"] = json!(stalls.iter().map(|o| o.last_at).max().unwrap_or(e.last_at));
                out.push(p);
            }
            // Searches their game data kept lobbies from, one problem a player (from their
            // first): the game says nothing of it (ijsman on na1, 2026-10-10).
            "search" if other_data(e).is_some() => {
                let Some(list) = by_who.get(&e.who()) else { continue };
                let hidden: Vec<&&Event> = list.iter().filter(|o| o.kind == "search" && other_data(o).is_some()).collect();
                if !hidden.first().is_some_and(|first| std::ptr::eq(**first, e)) {
                    continue;
                }
                let searches: i64 = hidden.iter().map(|o| o.count).sum();
                let last = hidden.last().copied().unwrap_or(&e);
                let mut p = problem(
                    e,
                    "warn",
                    format!("{}'s game data hid the open lobbies", e.name),
                    format!(
                        "{} search{} found nothing; the last: {}. The game shows only lobbies with the same data as its own",
                        searches,
                        if searches == 1 { "" } else { "es" },
                        other_data(last).unwrap_or_default()
                    ),
                );
                p["until"] = json!(hidden.iter().map(|o| o.last_at).max().unwrap_or(e.last_at));
                out.push(p);
            }
            // What they wanted to tell the admins didn't arrive.
            "report_refused" => out.push(problem(e, "warn", format!("{}'s report was refused", e.name), describe(e))),
            // Joins with them fail (CONNECTION_FAILED) until a restart registers it.
            "nat_missing" => out.push(problem(e, "bad", format!("{}'s game couldn't be reached", e.name), describe(e))),
            // Joins with them fail (CONNECTION_FAILED) until it registers again.
            "nat_lost" => out.push(problem(e, "bad", format!("{}'s game dropped off the relay", e.name), describe(e))),
            // The game's own errors; its warnings and network events are on its timeline.
            "client_log" if e.str("level") == "error" => out.push(problem(e, "warn", format!("{}'s game reported an error", e.name), describe(e))),
            "request_error" => out.push(problem(
                e,
                "warn",
                format!("A request of {} failed", if e.name.is_empty() { "a player" } else { &e.name }),
                describe(e),
            )),
            "invite" => {
                let to = e.detail["to"].as_i64();
                if e.room().is_none() {
                    out.push(problem(e, "warn", format!("{}'s invitation had no room", e.name), describe(e)));
                    continue;
                }
                let delivered = delivered_to.get(&(e.server.as_str(), to)).is_some_and(|list| {
                    list.iter()
                        .any(|o| o.detail["from"].as_i64() == e.player && (e.at..=e.at + DELIVERY_WITHIN).contains(&o.at))
                });
                if !delivered {
                    let to = e.detail["to_name"].as_str().unwrap_or("someone");
                    out.push(problem(
                        e,
                        "warn",
                        format!("{}'s invitation to {to} never arrived", e.name),
                        format!("{to} didn't pick it up within two minutes (offline, or their game had left the online menus)"),
                    ));
                }
            }
            // Seen too fast by independent witnesses (F9): two or more players, in two or more
            // rooms, before it's a problem; once, on the event that makes it so.
            "witnessed" => {
                let Some(list) = by_who.get(&e.who()) else { continue };
                // Speed and fire rate (W3) each on their own.
                let check = e.str("check");
                let mut seen: Vec<&&Event> = list.iter().filter(|o| o.kind == "witnessed" && o.at <= e.at && o.str("check") == check).collect();
                seen.sort_by_key(|o| o.at);
                // A witness is new only if neither their account nor any of their PC's or
                // network's ids (marks: Coordinator::mark_witnesses) was seen already (many
                // accounts on one connection, or one PC on many, are one).
                let witnesses = |events: &[&&Event]| {
                    let mut known = HashSet::new();
                    let mut count = 0;
                    for o in events {
                        let mut marks = vec![format!("by {} {}", o.server, o.detail["by"])];
                        marks.extend(o.detail["marks"].as_array().into_iter().flatten().filter_map(|m| m.as_str()).map(str::to_string));
                        if !marks.iter().any(|m| known.contains(m)) {
                            count += 1;
                        }
                        known.extend(marks);
                    }
                    count
                };
                let rooms = |events: &[&&Event]| events.iter().map(|o| o.detail["room"].to_string()).collect::<HashSet<_>>().len();
                // Teamkills are counted per match: two witnesses in one are enough.
                let matches_needed = if check == "teamkill" { 1 } else { 2 };
                let now_enough = witnesses(&seen) >= 2 && rooms(&seen) >= matches_needed;
                let before = &seen[..seen.len().saturating_sub(1)];
                if !now_enough || (witnesses(before) >= 2 && rooms(before) >= matches_needed) {
                    continue;
                }
                let what = if check == "fire_rate" {
                    format!("fired {} faster than other players do", e.str("weapon"))
                } else if check == "teamkill" {
                    "killed their own team again and again".to_string()
                } else {
                    "moved faster than the game allows".to_string()
                };
                out.push(problem(
                    e,
                    "bad",
                    format!("{} {what}, seen by {} players", e.name, witnesses(&seen)),
                    format!(
                        "Independent witnesses in {} matches (witness reports, a research prototype: check before acting)",
                        rooms(&seen)
                    ),
                ));
            }
            // The host's game's round settings changed while the round ran (F4): each time.
            "round_settings" if e.detail["during"] == true => {
                out.push(problem(
                    e,
                    "bad",
                    format!("{}'s round settings changed while the round ran", e.name),
                    format!(
                        "{} (the host's 2013 trick: the other team's respawn pushed out). Watch the match and their reports",
                        setting_changes(e)
                    ),
                ));
            }
            // The host changed the match's settings during it (F4): once a room, on the first.
            "room_update" if e.detail["under_way"] == true && !settings_changed(e).is_empty() => {
                let Some(list) = by_who.get(&e.who()) else { continue };
                let earlier = list
                    .iter()
                    .any(|o| o.kind == "room_update" && o.room() == e.room() && o.detail["under_way"] == true && o.at < e.at && !settings_changed(o).is_empty());
                if earlier {
                    continue;
                }
                out.push(problem(
                    e,
                    "warn",
                    format!("{} changed their match's settings during it", e.name),
                    format!(
                        "Attributes {} of room {} changed while the host's game said the round was running (respawn times or round length, perhaps: the host's 2013 trick). Watch their matches",
                        settings_changed(e).join(", "),
                        e.detail["room"]
                    ),
                ));
            }
            // Silences then bursts in what they send through the relay (F6), again and again
            // and over more than one match's time: how a lag switch looks. Once, on the third.
            "relay_gaps" if e.detail["bursts"].as_i64().unwrap_or(0) > 0 => {
                let Some(list) = by_who.get(&e.who()) else { continue };
                let mut bursty: Vec<&&Event> = list.iter().filter(|o| o.kind == "relay_gaps" && o.detail["bursts"].as_i64().unwrap_or(0) > 0).collect();
                bursty.sort_by_key(|o| o.at);
                let at = bursty.iter().position(|o| std::ptr::eq(**o, e));
                if at != Some(LAG_SWITCH_TIMES - 1) || e.at - bursty[0].at < LAG_SWITCH_SPREAD {
                    continue;
                }
                let bursts: i64 = bursty.iter().map(|o| o.detail["bursts"].as_i64().unwrap_or(0)).sum();
                out.push(problem(
                    e,
                    "warn",
                    format!("{}'s traffic goes silent then floods, again and again", e.name),
                    format!(
                        "{bursts} bursts after silences through the relay in {} minutes: how a lag switch looks (or a very bad connection). Watch their matches before acting",
                        (e.at - bursty[0].at) / 60
                    ),
                ));
            }
            // Their launcher and game went quiet to the server too (0.4.4 servers): their own
            // connection stalled, whatever came after. One problem for each run of them.
            "relay_drop" if e.detail["player_quiet"] == true => {
                let Some(list) = by_who.get(&e.who()) else { continue };
                let earlier = list.iter().any(|o| {
                    o.kind == "relay_drop"
                        && o.detail["player_quiet"] == true
                        && ((o.at < e.at && e.at - o.at <= DROPOUT_WITHIN) || (o.at == e.at && o.str("direction") == "sending" && e.str("direction") != "sending"))
                });
                if earlier {
                    continue;
                }
                let left = list
                    .iter()
                    .find(|o| o.kind == "leave" && o.str("room_kind") == "match" && (e.at..=e.at + DROPOUT_WITHIN).contains(&o.at));
                out.push(problem(
                    e,
                    "warn",
                    format!("{}'s connection stalled", e.name),
                    format!(
                        "{}{}",
                        describe(e),
                        left.map_or_else(String::new, |l| format!("; they left the match {} s later", l.at - e.at))
                    ),
                ));
            }
            // Traffic stopped, then the player left their match without it ending (no stats).
            "relay_drop" => {
                let Some(list) = by_who.get(&e.who()) else { continue };
                let left = list
                    .iter()
                    .find(|o| o.kind == "leave" && o.str("room_kind") == "match" && (e.at..=e.at + DROPOUT_WITHIN).contains(&o.at));
                let Some(left) = left else { continue };
                let ended_normally = list.iter().any(|o| o.kind == "stats" && (left.at - STATS_NEAR..=left.at + STATS_NEAR).contains(&o.at));
                // One dropout, one problem: its first fall (both ways at once: the sending one).
                let earlier_drop = list.iter().any(|o| {
                    o.kind == "relay_drop"
                        && o.detail["player_quiet"] != true
                        && (o.at < e.at || (o.at == e.at && o.str("direction") == "sending" && e.str("direction") != "sending"))
                        && (o.at..=o.at + DROPOUT_WITHIN).contains(&left.at)
                });
                // Their own connection stalled about then: that problem says so.
                let stalled = list
                    .iter()
                    .any(|o| o.kind == "relay_drop" && o.detail["player_quiet"] == true && (o.at - e.at).abs() <= DROPOUT_WITHIN);
                if ended_normally || earlier_drop || stalled || match_ended_around(&in_room(&e.server, left.room()), left) {
                    continue;
                }
                let mut others: Vec<&str> = Vec::new();
                for o in in_room(&e.server, left.room()) {
                    if o.kind == "leave" && o.who() != e.who() && (left.at..=left.at + DROPOUT_WITHIN).contains(&o.at) && !others.contains(&o.name.as_str()) {
                        others.push(o.name.as_str());
                    }
                }
                let mode = mode_name(left.str("mode"));
                out.push(problem(
                    e,
                    "bad",
                    format!("{} dropped out of a {}match", e.name, if mode.is_empty() { String::new() } else { format!("{mode} ") }),
                    format!(
                        "{}; they left the match {} s later with no stats written (it didn't end normally){}",
                        describe(e),
                        left.at - e.at,
                        if others.is_empty() {
                            String::new()
                        } else {
                            format!(". Also left: {}", others.join(", "))
                        }
                    ),
                ));
            }
            // The game went quiet while the player was in a match.
            "signout" if e.str("how") == "timed_out" => {
                let Some(list) = by_who.get(&e.who()) else { continue };
                let mut rooms: HashMap<(i64, i64), &Event> = HashMap::new();
                for o in list.iter().filter(|o| o.at <= e.at) {
                    match (o.kind.as_str(), o.room()) {
                        ("room" | "join", Some(r)) => {
                            rooms.insert(r, o);
                        }
                        ("leave", Some(r)) => {
                            rooms.remove(&r);
                        }
                        ("signout" | "signin", _) if o.at < e.at => rooms.clear(),
                        _ => {}
                    }
                }
                // Only a match with someone else still in it: the game times out on every quit,
                // and a match room alone is just the mission menu.
                let with_others = |m: &Event| {
                    let room = m.room();
                    // Since the room was made (its id comes again after a restart).
                    let here = in_room(&e.server, room);
                    let made = here.iter().filter(|o| o.kind == "room" && o.at <= m.at).map(|o| o.at).max().unwrap_or(m.at);
                    here.iter().any(|o| {
                        o.who() != e.who()
                            && matches!(o.kind.as_str(), "room" | "join")
                            && (made..=e.at).contains(&o.at)
                            && !here.iter().any(|l| l.who() == o.who() && l.kind == "leave" && (o.at..e.at).contains(&l.at))
                    })
                };
                if let Some(m) = rooms.values().find(|o| o.str("room_kind") == "match" && with_others(o)) {
                    let mode = mode_name(m.str("mode"));
                    out.push(problem(
                        e,
                        "warn",
                        format!(
                            "{}'s game went quiet in a {}match",
                            e.name,
                            if mode.is_empty() { String::new() } else { format!("{mode} ") }
                        ),
                        "Their connection timed out without leaving the match first: a crash, or their connection was lost".into(),
                    ));
                }
            }
            _ => {}
        }
    }

    // Searches on different servers at about the same time, for the same thing, that both
    // found nothing: on one server, they'd have found each other.
    let empty: Vec<&Event> = events.iter().filter(|e| e.kind == "search" && e.detail["found"].as_i64() == Some(0)).collect();
    let mut paired: HashSet<(String, String)> = HashSet::new();
    for (i, a) in empty.iter().enumerate() {
        for b in &empty[i + 1..] {
            if b.at - a.at > NEAR_MISS_WITHIN {
                break;
            }
            if a.server == b.server || a.detail["query"] != b.detail["query"] || a.who() == b.who() {
                continue;
            }
            let key = if a.name < b.name {
                (a.name.clone(), b.name.clone())
            } else {
                (b.name.clone(), a.name.clone())
            };
            if !paired.insert(key) {
                continue;
            }
            let what = query_name(a.detail["query"].as_i64().unwrap_or(0));
            let mut p = problem(
                b,
                "info",
                format!("{} and {} missed each other", a.name, b.name),
                format!("Both searched for {what} within {} s of each other on different servers, and found nobody", b.at - a.at),
            );
            p["servers"] = json!([a.server, b.server]);
            out.push(p);
        }
    }

    // Public matches their host waited in alone, until they gave up.
    for e in events
        .iter()
        .filter(|e| e.kind == "room" && e.str("room_kind") == "match" && !e.detail["private"].as_bool().unwrap_or(false))
    {
        let Some(room) = e.room() else { continue };
        let Some(list) = by_who.get(&e.who()) else { continue };
        let Some(end) = list
            .iter()
            .find(|o| o.kind == "leave" && o.room() == Some(room) && o.at >= e.at && o.detail["ended"].as_bool() == Some(true))
        else {
            continue;
        };
        let joined = events
            .iter()
            .any(|o| o.server == e.server && o.kind == "join" && o.room() == Some(room) && (e.at..=end.at).contains(&o.at));
        // Gone on to another match meanwhile: the room was left behind, not waited in.
        let moved_on = list
            .iter()
            .any(|o| (e.at + 1..end.at).contains(&o.at) && (o.kind == "join" || o.kind == "room" && o.str("room_kind") == "match"));
        if !joined && !moved_on && end.at - e.at >= LONELY_WAIT {
            let mode = mode_name(e.str("mode"));
            let mut p = problem(
                e,
                "info",
                format!("{} waited for players", e.name),
                format!(
                    "Hosted a public {} match for {} min and nobody joined",
                    if mode.is_empty() { "" } else { mode },
                    (end.at - e.at + 30) / 60
                ),
            );
            // For [`Coordinator::sessions_view`] to check against the finished matches.
            p["room_since"] = e.detail["since"].clone();
            out.push(p);
        }
    }

    // A game that signed in again while still in a match: the one before stopped without a
    // word (restarted, or crashed), and the match went on without it (tacit_danger and
    // Ghost_Leader on eu1, 2026-10-06 17:36, when their host's game removed them).
    // A server restart takes everyone out of every room: signing in again after one is no
    // restart of the game.
    let restarts: Vec<(&str, i64)> = events.iter().filter(|e| e.kind == "server_start").map(|e| (e.server.as_str(), e.at)).collect();
    for list in by_who.values() {
        let mut in_match: Vec<(i64, i64)> = Vec::new();
        let mut since = 0;
        for e in list {
            match e.kind.as_str() {
                "room" | "join" if e.str("room_kind") == "match" => {
                    in_match.extend(e.room());
                    since = e.at;
                }
                "leave" => in_match.retain(|r| Some(*r) != e.room()),
                "signout" => in_match.clear(),
                "signin" if !in_match.is_empty() && restarts.iter().any(|(sv, at)| *sv == e.server && (since..=e.at).contains(at)) => in_match.clear(),
                "signin" if !in_match.is_empty() => {
                    let last = list.iter().filter(|o| o.at < e.at).map(|o| o.last_at.min(e.at)).max().unwrap_or(e.at);
                    out.push(problem(
                        e,
                        "warn",
                        format!("{}'s game restarted in a match", e.name),
                        format!(
                            "Signed in again {} s after the game was last heard, without leaving the match or signing out: it restarted or crashed",
                            e.at - last
                        ),
                    ));
                    in_match.clear();
                }
                _ => {}
            }
        }
    }
    out.extend(game_files(events).1);
    out.extend(early_ends(events));
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::describe;
    use super::graphics_split;
    use super::mark_level;
    use super::problems;
    use super::Event;
    use super::MATCH_END_WITHIN;

    /// The Sessions page's words for 0.5.5's events, from what a test network's servers sent
    /// (testnet rc, 18 Nov 2026: the queue, a tunnel at a relay, the relay reasons, a search
    /// answering a lobby before a match under way).
    #[test]
    fn the_0_5_5_events_read_right() {
        let d = |kind: &str, detail: serde_json::Value| describe(&ev("mm", 0, 1, "gbox4", kind, detail));
        let room = serde_json::json!({"game_mode":7,"host":1003,"host_name":"gbox1","mode":"svm","private":false,"room":5,"room_kind":"match"});
        let with = |extra: serde_json::Value| {
            let mut v = room.clone();
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            v
        };
        assert_eq!(
            d("queue", with(serde_json::json!({"place":1,"waiting":1,"why":{"free":0,"refusing":false}}))),
            "Queued for match 5: place 1 of 1 (full)"
        );
        assert_eq!(
            d("queue", with(serde_json::json!({"free":0,"place":1,"told":"wait","waiting":1}))),
            "Told to wait for match 5: 0 free seat(s), 1 waiting, place 1"
        );
        assert_eq!(
            d("queue", with(serde_json::json!({"free":1,"place":1,"told":"let_in","waiting":1}))),
            "Let in from the queue for match 5 (was 1 of 1)"
        );
        assert_eq!(
            d("tunnel", serde_json::json!({"at":"g2d2g5tbpz7465ol","open":true,"relay":true})),
            "Signing in through the relay, in its tunnel (their route to the matchmaking server loses its answers)"
        );
        assert_eq!(d("tunnel", serde_json::json!({"open":true,"relay":false})), "Playing through the server's tunnel");
        // Over UDP or HTTPS alike (0.5.9's F5): the event doesn't say which, so nor does the text.
        assert_eq!(
            d("tunnel", serde_json::json!({"open":false,"secs":40,"in":1200,"out":900,"why":"closed"})),
            "The tunnel closed"
        );
        assert_eq!(d("tunnel", serde_json::json!({"open":false,"relay":true,"at":"g2d2g5tbpz7465ol"})), "The tunnel closed");
        // A silent end (0.5.9's F8) is not "crashed at <exe>", and not marked bad though `fatal`.
        let silent = serde_json::json!({"kind":"silent_end","place":"Blacklist_DX11_game.exe","fatal":true,
            "code":"the log just stopped, exit code 0xC0000409 stack buffer overrun or fail-fast"});
        assert_eq!(
            d("crash", silent.clone()),
            "Their game ended silently: the log just stopped, exit code 0xC0000409 stack buffer overrun or fail-fast"
        );
        assert_eq!(
            d(
                "crash",
                serde_json::json!({"kind":"silent_end","place":"Blacklist_DX11_game.exe","fatal":true,
                "code":"the log just stopped, exit code not known"})
            ),
            "Their game ended silently: the log just stopped, exit code not known"
        );
        assert_eq!(
            d("crash", serde_json::json!({"kind":"silent_end","place":"","fatal":true})),
            "Their game ended silently (its log just stopped)"
        );
        assert_eq!(mark_level(&ev("mm", 0, 1, "gbox4", "crash", silent)), Some("warn"));
        assert_eq!(
            mark_level(&ev(
                "mm",
                0,
                1,
                "gbox4",
                "crash",
                serde_json::json!({"kind":"exception","place":"Blacklist_DX11_game.exe+0x1234","fatal":true})
            )),
            Some("bad")
        );
        assert_eq!(
            d("nat", serde_json::json!({"relayed":true,"why":"split_ports"})),
            "Online play relayed by the server (their router forwards another port than the game sends from, and that one didn't let anything in)"
        );
        assert_eq!(
            d("nat", serde_json::json!({"relayed":true,"why":"unreachable_peer"})),
            "Online play relayed by the server (moved: other players' games couldn't reach them)"
        );
        assert_eq!(
            d(
                "unreachable",
                serde_json::json!({"found":true,"peer":"gbox1","peer_id":1003,"at":"203.0.113.9:13000","relayed":false,"together":true})
            ),
            "Their game couldn't reach gbox1 (direct)"
        );
    }

    fn ev(server: &str, at: i64, player: i64, name: &str, kind: &str, detail: serde_json::Value) -> Event {
        Event {
            server: server.into(),
            at,
            last_at: at,
            player: Some(player),
            name: name.into(),
            kind: kind.into(),
            detail,
            count: 1,
        }
    }

    fn titles(events: &[Event]) -> Vec<String> {
        problems(events).iter().map(|p| p["title"].as_str().unwrap_or_default().to_string()).collect()
    }

    /// A host ending three matches with others in them within two minutes of starting is
    /// flagged once; longer matches, ones alone, and older games' leaves (no time) aren't.
    #[test]
    fn hosts_whose_matches_end_early_are_flagged_once() {
        use super::early_ends;
        let end = |at: i64, host: i64, secs: Option<i64>, members: i64| {
            let mut d = json!({ "room": at, "how": "left", "ended": true, "members": members });
            if let Some(s) = secs {
                d["under_way_for"] = json!(s);
            }
            ev("eu", at, host, &format!("h{host}"), "leave", d)
        };
        let events = vec![
            end(100, 1, Some(30), 4),
            end(200, 1, Some(600), 4),
            end(300, 1, Some(45), 1),
            end(400, 1, Some(50), 3),
            end(500, 1, None, 3),
            end(600, 1, Some(10), 2),
            end(700, 1, Some(20), 2),
            end(100, 2, Some(30), 4),
            end(200, 2, Some(30), 4),
        ];
        let found = early_ends(&events);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["title"], "h1's matches end soon after they start");
        assert_eq!(found[0]["at"], 600, "on the third");
        assert!(found[0]["text"].as_str().unwrap().contains("ended 4 matches") && found[0]["text"].as_str().unwrap().contains("(30 s, 50 s, 10 s, 20 s)"));
    }

    /// A player's file whose hash few others share is a file that differs, once enough players
    /// said that file; Steam and Ubisoft copies each shared by several are usual; a rare file
    /// next to the game is a note; too few players to compare judges nothing.
    #[test]
    fn game_files_that_differ_from_everyones() {
        use super::game_files;
        let files = |at: i64, player: i64, exe: &str, others: &str| {
            let mut d = json!({ "Blacklist_DX11_game.exe": exe, "UMDs/lobby.umd": "1111" });
            if !others.is_empty() {
                d["others"] = json!(others);
            }
            ev("eu", at, player, &format!("p{player}"), "game_files", d)
        };
        let mut events: Vec<Event> = (1..=8).map(|p| files(100, p, "steam", "")).collect();
        events.extend((9..=11).map(|p| files(100, p, "ubisoft", "dinput8.dll")));
        // Player 12: its executable shared with no one; its first sign-in's was stock.
        events.push(files(90, 12, "steam", ""));
        events.push(files(110, 12, "edited", "PEC.ini"));
        // Player 13: a stock copy, and a loose override few have.
        events.push(files(120, 13, "steam", "PEC.ini, dinput8.dll"));
        events.push(ev("eu", 130, 14, "p14", "signin", json!({ "graphics": "dx11" })));
        let (summary, problems) = game_files(&events);
        assert_eq!(summary, json!({ "reporting": 13, "differ": 1 }));
        let titles: Vec<(&str, &str)> = problems.iter().map(|p| (p["level"].as_str().unwrap(), p["title"].as_str().unwrap())).collect();
        assert_eq!(
            titles,
            vec![("warn", "p12's game files differ from other players'"), ("info", "p13's game has files few others have")]
        );
        assert!(problems[0]["text"].as_str().unwrap().starts_with("Blacklist_DX11_game.exe: "));
        assert!(problems[0]["text"].as_str().unwrap().ends_with("Also next to the game: PEC.ini"));
        assert_eq!(
            problems[1]["text"],
            "Next to the game's: PEC.ini (a loose .ini overrides the game's own; a DLL can be a mod or a tool)"
        );
        // Four players: too few to tell what's usual.
        let (summary, problems) = game_files(&events[8..13]);
        assert_eq!(summary["differ"], 0);
        assert!(problems.is_empty());
    }

    /// Each player counts once, by the renderer their game said last; a sign-in that said
    /// nothing (an older add-on) doesn't hide one that did, and one before the range is left out.
    #[test]
    fn players_are_counted_by_their_games_renderer() {
        let signin = |server: &str, at: i64, player: i64, graphics: Option<&str>| {
            let detail = graphics.map_or_else(|| json!({}), |g| json!({ "graphics": g }));
            ev(server, at, player, "p", "signin", detail)
        };
        let events = vec![
            signin("eu", 100, 1, Some("dx11")),
            signin("eu", 200, 1, Some("dx11")),
            signin("eu", 150, 2, Some("dx11")),
            signin("eu", 250, 2, Some("dx9")),
            signin("eu", 300, 2, None),
            signin("na", 100, 2, None),
            signin("eu", 120, 3, Some("dx9")),
            signin("eu", 10, 4, Some("dx9")),
            ev("eu", 130, 5, "p", "join", json!({ "graphics": "dx9" })),
        ];
        assert_eq!(graphics_split(&events, 50), json!({ "dx9": 2, "dx11": 1, "unknown": 1 }));
    }

    /// Ghost_Leader on eu1, 10-09: a game signing in again and again, every time fine, was
    /// refused as "too many attempts". From 0.4.4 servers say which limit it was.
    #[test]
    fn sign_in_limits_say_which() {
        let refused = |reason: &str| {
            let events: Vec<Event> = (0..3)
                .map(|i| ev("eu", 100 + i, 9, "Ghost_Leader", "signin_refused", json!({ "reason": reason, "via": "api" })))
                .collect();
            problems(&events)[0]["text"].as_str().unwrap_or_default().to_string()
        };
        assert!(
            refused("too_many_signins").contains("too many sign-ins from their address"),
            "{}",
            refused("too_many_signins")
        );
        assert!(refused("too_many").contains("too many failed sign-ins"));
    }

    /// Tonight's dropout on NA1, as it happened: traffic fell, the player left the match a
    /// minute later, nobody wrote stats.
    #[test]
    fn a_dropout_after_the_relay_went_quiet_is_a_problem() {
        let coop = json!({ "room": 16, "room_kind": "match", "mode": "coop", "private": true });
        let mut events = vec![
            ev("na", 100, 2, "Viper", "join", coop.clone()),
            ev("na", 1300, 2, "Viper", "relay_drop", json!({ "direction": "sending", "before": 65, "after": 8 })),
            ev(
                "na",
                1356,
                2,
                "Viper",
                "leave",
                json!({ "room": 16, "how": "left", "ended": false, "room_kind": "match", "mode": "coop" }),
            ),
        ];
        assert_eq!(titles(&events), ["Viper dropped out of a co-op match"]);
        // A match that ended (stats written) isn't.
        events.push(ev("na", 1350, 2, "Viper", "stats", json!({})));
        assert!(titles(&events).is_empty());
    }

    /// NA1's private SvM of 8 October: kelpie's traffic fell to the game's idle rate on the
    /// results screen, they left 18 s later, the others a few seconds after, and the host
    /// closed the match. No stats (private matches rarely write them): the match's end, not
    /// a dropout. With the others still playing, it is one.
    #[test]
    fn a_match_that_ended_around_the_player_isnt_a_dropout() {
        let svm = |how: &str| json!({ "room": 10, "since": 1000, "how": how, "ended": false, "room_kind": "match", "mode": "svm", "private": true });
        let room = json!({ "room": 10, "since": 1000, "room_kind": "match", "mode": "svm", "private": true });
        let start = vec![
            ev("na", 1000, 1, "Scorcho", "room", room.clone()),
            ev("na", 1001, 2, "kelpie", "join", room.clone()),
            ev("na", 1001, 3, "Green_and_Sneaky", "join", room.clone()),
            ev("na", 1001, 4, "ariawhitemage", "join", room.clone()),
            ev("na", 2860, 2, "kelpie", "relay_drop", json!({ "direction": "sending", "before": 31, "after": 7 })),
            ev("na", 2860, 2, "kelpie", "relay_drop", json!({ "direction": "receiving", "before": 28, "after": 7 })),
            ev("na", 2878, 2, "kelpie", "leave", svm("left")),
            // The host's game removes them too: not noted any more, but older events have it.
            ev("na", 2878, 2, "kelpie", "leave", svm("removed")),
            ev("na", 2888, 3, "Green_and_Sneaky", "leave", svm("left")),
            ev("na", 2888, 3, "Green_and_Sneaky", "leave", svm("removed")),
        ];
        // The others still in it (so far): a dropout, each who left named once.
        let problems = problems(&start);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0]["title"], "kelpie dropped out of a Spies vs Mercs match");
        assert!(problems[0]["text"].as_str().unwrap().ends_with("Also left: Green_and_Sneaky"), "{problems:?}");

        // The host closed it.
        let mut closed = start.clone();
        closed.push(ev(
            "na",
            2916,
            1,
            "Scorcho",
            "leave",
            json!({ "room": 10, "since": 1000, "how": "left", "ended": true, "room_kind": "match" }),
        ));
        assert!(titles(&closed).is_empty(), "{:?}", titles(&closed));

        // Everyone else left too.
        let mut emptied = start.clone();
        emptied.push(ev("na", 2916, 4, "ariawhitemage", "leave", svm("left")));
        emptied.push(ev("na", 2920, 1, "Scorcho", "leave", svm("left")));
        assert!(titles(&emptied).is_empty(), "{:?}", titles(&emptied));

        // But not when it ended long after (they dropped; the others played on).
        let mut later = start;
        later.push(ev(
            "na",
            2878 + MATCH_END_WITHIN + 60,
            1,
            "Scorcho",
            "leave",
            json!({ "room": 10, "since": 1000, "how": "left", "ended": true, "room_kind": "match" }),
        ));
        assert_eq!(titles(&later), ["kelpie dropped out of a Spies vs Mercs match"]);
    }

    /// Tonight's on NA1: a game that signed in and never registered for online play, and
    /// the joins with it that failed to connect, named.
    #[test]
    fn a_game_nobody_could_reach_is_a_problem_and_join_codes_are_named() {
        let events = vec![
            ev("na", 100, 13, "emeraldknight33", "nat_missing", json!({ "after_secs": 92 })),
            ev(
                "na",
                200,
                13,
                "emeraldknight33",
                "join_failed",
                json!({ "room": 8, "code": "0xb08a1a05", "host_name": "SirCooms" }),
            ),
        ];
        let found = problems(&events);
        let lost = problems(&[ev("na", 300, 4, "SirCooms", "nat_lost", json!({ "probe_secs": 95 }))]);
        let logged = problems(&[
            ev(
                "na",
                310,
                4,
                "SirCooms",
                "client_log",
                json!({ "level": "error", "target": "hooks::hooks::nat", "message": "NAT: can't resolve the helper" }),
            ),
            ev(
                "na",
                311,
                4,
                "SirCooms",
                "client_log",
                json!({ "level": "info", "target": "hooks::hooks::nat", "message": "NAT: Storm socket bound" }),
            ),
        ]);
        assert_eq!(logged.len(), 1, "only errors are problems");
        assert_eq!(logged[0]["text"], "Game error: NAT: can't resolve the helper");
        assert_eq!(lost[0]["title"], "SirCooms's game dropped off the relay");
        assert!(lost[0]["text"].as_str().unwrap().contains("95 s"), "{}", lost[0]);
        assert_eq!(found[0]["title"], "emeraldknight33's game couldn't be reached");
        assert!(found[0]["text"].as_str().unwrap().contains("92 s later"), "{}", found[0]);
        assert!(found[1]["text"].as_str().unwrap().contains("CONNECTION_FAILED"), "{}", found[1]);
        assert_eq!(super::join_error("0x12345678"), "0x12345678", "an unknown code as it is");
    }

    #[test]
    fn refusals_failed_joins_and_lost_invitations() {
        let mut refused = ev(
            "eu",
            100,
            7,
            "Renegade",
            "signin_refused",
            json!({ "reason": "outdated", "via": "api", "client": "game/0.4.0" }),
        );
        refused.count = 351;
        let events = vec![
            refused,
            ev(
                "eu",
                200,
                14,
                "Maiorenko",
                "join_failed",
                json!({ "room": 17, "code": "0x97182b1b", "host_name": "VlaBadger" }),
            ),
            ev("na", 100, 5, "Theusma", "invite", json!({ "to": 11, "to_name": "Viper", "room": 16 })),
            ev("na", 400, 5, "Theusma", "invite", json!({ "to": 11, "to_name": "Viper", "room": 16 })),
            ev("na", 410, 11, "Viper", "invite_delivered", json!({ "from": 5, "room": 16 })),
        ];
        assert_eq!(
            titles(&events),
            ["Renegade couldn't sign in", "Maiorenko couldn't join a room", "Theusma's invitation to Viper never arrived"]
        );
    }

    #[test]
    fn players_searching_on_different_servers_missed_each_other() {
        let events = vec![
            ev("eu", 1000, 16, "Gyro", "search", json!({ "query": 8, "found": 0 })),
            ev("na", 1056, 4, "SirCooms", "search", json!({ "query": 8, "found": 0 })),
            ev("na", 1057, 4, "SirCooms", "search", json!({ "query": 8, "found": 0 })),
            ev("na", 1100, 5, "Theusma", "search", json!({ "query": 11, "found": 0 })),
        ];
        assert_eq!(titles(&events), ["Gyro and SirCooms missed each other"]);
    }

    #[test]
    fn a_public_match_nobody_joined() {
        let svm = json!({ "room": 6, "room_kind": "match", "mode": "svm", "private": false });
        let events = vec![
            ev("na", 1000, 4, "SirCooms", "room", svm),
            ev("na", 1150, 4, "SirCooms", "leave", json!({ "room": 6, "how": "abandoned", "ended": true })),
        ];
        assert_eq!(titles(&events), ["SirCooms waited for players"]);
    }

    /// A game timing out is how every quit looks; it counts only in a match with others.
    #[test]
    fn going_quiet_counts_only_in_a_match_with_others() {
        let coop = |room| json!({ "room": room, "room_kind": "match", "mode": "coop", "private": true });
        let alone = vec![
            ev("na", 100, 5, "Theusma", "room", coop(15)),
            ev("na", 900, 5, "Theusma", "signout", json!({ "how": "timed_out" })),
        ];
        assert!(titles(&alone).is_empty());
        let together = vec![
            ev("na", 100, 5, "Theusma", "room", coop(16)),
            ev("na", 130, 11, "Viper", "join", coop(16)),
            ev("na", 900, 5, "Theusma", "signout", json!({ "how": "timed_out" })),
        ];
        assert_eq!(titles(&together), ["Theusma's game went quiet in a co-op match"]);
    }

    #[test]
    fn a_run_of_witness_reports_is_one_line() {
        let report = |at, pawns, named| ev("na", at, 5, "Gexiii", "witness", json!({ "pawns": pawns, "named": named, "over": [] }));
        let mut events: Vec<Event> = (0..30).map(|i| report(100 + i * 60, 2 + i % 2, 1 + i % 2)).collect();
        // Too fast: a line of its own, not folded, and not a break in the run.
        events.push(ev("na", 1000, 5, "Gexiii", "witness", json!({ "pawns": 3, "named": 2, "over": ["Gbane"] })));
        events.sort_by_key(|e| e.at);
        // After a break of more than five minutes, a new run.
        events.push(report(2400, 4, 4));
        events.push(report(2460, 4, 4));
        let sessions = vec![("na".to_string(), 5, 50, Some(3000))];
        let t = super::timelines(&events, &sessions, &std::collections::HashMap::new(), 0, 4000);
        let texts: Vec<&str> = t[0]["marks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["kind"] == "witness")
            .map(|m| m["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            texts,
            [
                "Their game watched 2-3 player characters (1-2 named): 30 reports over 29 min",
                "Their game watched 3 player characters (2 named): too fast, Gbane",
                "Their game watched 4 player characters (4 named): 2 reports over 1 min",
            ]
        );
    }

    #[test]
    fn timelines_show_rooms_with_whom() {
        let coop = |room| json!({ "room": room, "room_kind": "match", "mode": "coop", "private": true });
        let events = vec![
            ev("na", 100, 5, "Theusma", "room", coop(16)),
            ev("na", 130, 11, "Viper", "join", coop(16)),
            ev("na", 1356, 11, "Viper", "leave", json!({ "room": 16 })),
            ev("na", 1500, 5, "Theusma", "signout", json!({ "how": "timed_out" })),
        ];
        let sessions = vec![("na".to_string(), 5, 50, Some(1500)), ("na".to_string(), 11, 120, Some(1400))];
        let t = super::timelines(&events, &sessions, &std::collections::HashMap::new(), 0, 2000);
        assert_eq!(t.len(), 2);
        let theusma = t.iter().find(|p| p["name"] == "Theusma").unwrap();
        assert_eq!(theusma["rooms"][0]["with"], json!(["Viper"]));
        assert_eq!((theusma["rooms"][0]["from"].as_i64(), theusma["rooms"][0]["to"].as_i64()), (Some(100), Some(1500)));
        let viper = t.iter().find(|p| p["name"] == "Viper").unwrap();
        assert_eq!((viper["rooms"][0]["to"].as_i64(), viper["rooms"][0]["host"].as_bool()), (Some(1356), Some(false)));
        assert_eq!(viper["online"][0], json!([120, 1400]));
    }

    /// Oni's match on eu1 (2026-10-06): tacit_danger in it with Renegade for one second,
    /// removed by the host, a restart with rooms still open, and a room still open at the end.
    #[test]
    fn timelines_say_how_each_stay_ended_and_with_whom() {
        let m = |extra: serde_json::Value| {
            let mut v = json!({ "room": 102, "since": 90, "room_kind": "match", "mode": "coop", "host_name": "Oni", "map": 2573003522_u32, "game_mode": 4 });
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            v
        };
        let party = |room: i64| json!({ "room": room, "since": room, "room_kind": "party" });
        let events = vec![
            ev("eu", 90, 1032, "Oni", "room", m(json!({}))),
            ev("eu", 100, 1006, "tacit_danger", "join", m(json!({}))),
            ev("eu", 400, 1007, "Renegade", "join", m(json!({}))),
            ev("eu", 401, 1007, "Renegade", "leave", m(json!({ "how": "removed", "by_name": "Oni" }))),
            ev("eu", 500, 1006, "tacit_danger", "room", party(97)),
            ev(
                "eu",
                2900,
                1006,
                "tacit_danger",
                "relay_drop",
                json!({ "direction": "sending", "before": 30.0, "after": 0.0 }),
            ),
            ev("eu", 2940, 1006, "tacit_danger", "signin", json!({})),
            ev("eu", 2960, 1006, "tacit_danger", "join", m(json!({ "since": 90 }))),
            ev("eu", 2980, 1006, "tacit_danger", "leave", m(json!({ "how": "removed", "by_name": "Oni" }))),
        ];
        let t = super::timelines(&events, &[], &std::collections::HashMap::new(), 0, 3000);
        let tacit = t.iter().find(|p| p["name"] == "tacit_danger").unwrap();
        let rooms = tacit["rooms"].as_array().unwrap();
        // The first stay in the match: with Oni throughout, Renegade for 1 s; ended by the restart.
        let first = &rooms[0];
        assert_eq!((first["from"].as_i64(), first["to"].as_i64()), (Some(100), Some(2940)), "ends at the sign-in");
        assert_eq!(first["end"]["last_heard"].as_i64(), Some(2900), "with when it was last heard");
        assert_eq!(first["with"], json!(["Oni", "Renegade"]));
        assert_eq!(first["together"], json!({ "Renegade": 1 }));
        assert_eq!(first["end"]["how"], "restarted");
        assert_eq!(
            (first["map"].as_i64(), first["game_mode"].as_i64(), first["host_name"].as_str()),
            (Some(2573003522), Some(4), Some("Oni"))
        );
        // The party opened meanwhile went with the restart too.
        assert_eq!(rooms.iter().filter(|r| r["end"]["how"] == "restarted").count(), 2);
        // Back in, and removed 20 s later.
        let last = rooms.last().unwrap();
        assert_eq!(
            (last["to"].as_i64(), last["end"]["how"].as_str(), last["end"]["by_name"].as_str()),
            (Some(2980), Some("removed"), Some("Oni"))
        );
        let restart = tacit["marks"].as_array().unwrap().iter().find(|m| m["kind"] == "restart").unwrap();
        assert_eq!(
            (restart["at"].as_i64(), restart["last_heard"].as_i64(), restart["in_match"].as_bool()),
            (Some(2940), Some(2900), Some(true))
        );
        let drop = tacit["marks"].as_array().unwrap().iter().find(|m| m["kind"] == "relay_drop").unwrap();
        assert_eq!(drop["text"], "Relayed traffic from them stopped (30 packets/s before)");
        // Oni's match is still open at the end of the range.
        let oni = t.iter().find(|p| p["name"] == "Oni").unwrap();
        assert_eq!(oni["rooms"][0]["end"]["how"], "still");
        assert_eq!(oni["rooms"][0]["to"].as_i64(), Some(3000));
        assert!(titles(&events).contains(&"tacit_danger's game restarted in a match".to_string()), "{:?}", titles(&events));
        // A server restart in between: everyone signs in again, and no game restarted.
        let mut after_restart = events.clone();
        after_restart.insert(
            5,
            Event {
                server: "eu".into(),
                at: 2930,
                last_at: 2930,
                player: None,
                name: String::new(),
                kind: "server_start".into(),
                detail: json!({}),
                count: 1,
            },
        );
        assert!(!titles(&after_restart).iter().any(|t| t.contains("restarted in a match")), "{:?}", titles(&after_restart));
    }

    /// A refused report is a warning: what the player wanted to tell the admins didn't arrive.
    #[test]
    fn a_refused_report_is_a_warning_saying_why() {
        let mut refused = ev(
            "na",
            100,
            10,
            "NexusXDev25",
            "report_refused",
            json!({ "reason": "invalid", "why": "a file's name isn't one the launcher sends", "files": 5, "bytes": 2_100_000 }),
        );
        refused.count = 2;
        let found = problems(&[refused]);
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0]["level"].as_str(), found[0]["title"].as_str()),
            (Some("warn"), Some("NexusXDev25's report was refused"))
        );
        assert_eq!(
            found[0]["text"],
            "A report from the launcher was refused: a file's name isn't one the launcher sends (5 files, 2050 KB) (2 times)"
        );
    }

    /// A join says how the guest's game reached the host's; the room on the timeline keeps
    /// that, and nothing else of the detail.
    #[test]
    fn joined_rooms_keep_how_the_guest_reached_the_host() {
        let mut join = json!({ "room": 16, "room_kind": "match", "mode": "svm", "via": "search" });
        join.as_object_mut().unwrap().extend(
            json!({ "relayed": true, "ping_ms": 38, "host_ping_ms": 41, "relay_ms": 79, "direct_ms": 4, "ip": "198.51.100.7" })
                .as_object()
                .unwrap()
                .clone(),
        );
        let events = vec![
            ev("oc", 100, 5, "Kiwi", "room", json!({ "room": 16, "room_kind": "match", "mode": "svm" })),
            ev("oc", 130, 11, "Tui", "join", join),
            ev("oc", 900, 11, "Tui", "leave", json!({ "room": 16 })),
        ];
        let t = super::timelines(&events, &[], &std::collections::HashMap::new(), 0, 2000);
        let tui = t.iter().find(|p| p["name"] == "Tui").unwrap();
        assert_eq!(
            tui["rooms"][0]["net"],
            json!({ "relayed": true, "ping_ms": 38, "host_ping_ms": 41, "relay_ms": 79, "direct_ms": 4 })
        );
        let kiwi = t.iter().find(|p| p["name"] == "Kiwi").unwrap();
        assert_eq!(kiwi["rooms"][0]["net"], json!({}), "the host's own room says nothing of it");
    }

    fn levels(events: &[Event]) -> Vec<(String, String)> {
        problems(events)
            .iter()
            .map(|p| (p["level"].as_str().unwrap_or_default().to_string(), p["title"].as_str().unwrap_or_default().to_string()))
            .collect()
    }

    /// The 8–9 October failed joins: a lobby full at its size, a locked session, a room
    /// just closed, and the game's own churn, each said as what it was; old servers' events
    /// (a code alone) the same way.
    #[test]
    fn failed_joins_say_what_the_game_ran_into() {
        let failed = |at: i64, name: &str, detail: serde_json::Value| ev("eu", at, at, name, "join_failed", detail);
        // A 0.4.3 server: the code alone.
        let old = vec![
            failed(1, "d15_HB", json!({ "room": 87, "code": "0xcf964066", "host_name": "tacit_danger" })),
            failed(2, "Renegade", json!({ "room": 141, "code": "0x97182b1b" })),
            failed(3, "nano_machine", json!({ "room": 178, "code": "0xe92fbc33", "host_name": "Oni" })),
            failed(4, "emeraldknight33", json!({ "room": 8, "code": "0xb08a1a05", "host_name": "SirCooms" })),
        ];
        assert_eq!(
            levels(&old),
            [
                ("warn".into(), "d15_HB couldn't join a full lobby".into()),
                ("warn".into(), "Renegade couldn't join a room".into()),
                ("info".into(), "nano_machine tried to join a room that had just closed".into()),
                ("bad".into(), "emeraldknight33 couldn't join a room".into()),
            ]
        );
        let texts: Vec<String> = problems(&old).iter().map(|p| p["text"].as_str().unwrap().to_string()).collect();
        assert_eq!(
            texts[0],
            "Couldn't join tacit_danger's room (REFUSED: the host refused (the lobby was full at its current size), 0xcf964066)"
        );
        assert!(
            texts[1].contains("its own party, or a host turning joiners away") && !texts[1].contains("had started"),
            "{}",
            texts[1]
        );
        assert!(texts[2].contains("the room had just closed"), "{}", texts[2]);

        // A 0.4.4 server: its outcome; the game's own party isn't a problem, only a mark.
        let own = failed(5, "Renegade", json!({ "room": 141, "code": "0x97182b1b", "outcome": "locked", "own": true }));
        let full = failed(
            6,
            "Oni",
            json!({ "room": 177, "reported_room": 0, "code": "0xcf964066", "outcome": "full", "host_name": "Renegade" }),
        );
        let events = vec![own.clone(), full];
        let found = problems(&events);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["level"], "warn");
        assert_eq!(
            found[0]["text"],
            "Couldn't join Renegade's room (REFUSED: the host refused (the lobby was full at its current size), 0xcf964066; the game named room 0)"
        );
        let t = super::timelines(&events, &[], &std::collections::HashMap::new(), 0, 100);
        let renegade = t.iter().find(|p| p["name"] == "Renegade").unwrap();
        assert_eq!(renegade["marks"][0]["level"], "info");
        assert!(renegade["marks"][0]["text"].as_str().unwrap().contains("not a failed join"), "{}", renegade["marks"][0]);
        let oni = t.iter().find(|p| p["name"] == "Oni").unwrap();
        assert_eq!(oni["marks"][0]["level"], "warn");
        // An old failed join that was no fault of the game's keeps the kind's colour.
        let t = super::timelines(&old[3..], &[], &std::collections::HashMap::new(), 0, 100);
        assert!(t[0]["marks"][0].get("level").is_none());
    }

    /// F4: a host changing a running match's settings is a problem once a room; seats moving
    /// as players come and go, or a change in the lobby, isn't; a removal mid-match is marked.
    #[test]
    fn a_host_changing_settings_mid_match_is_a_problem_once() {
        let u = |at: i64, under_way: bool, changes: serde_json::Value| ev("eu", at, 9, "Oni", "room_update", json!({ "room": 77, "changes": changes, "under_way": under_way }));
        let seats = u(1000, true, json!({ "112": ["4", "3"] }));
        let lobby = u(1010, false, json!({ "105": ["0", "2"] }));
        let respawn = u(1100, true, json!({ "105": ["2", "9"], "112": ["3", "2"] }));
        let again = u(1200, true, json!({ "105": ["9", "12"] }));
        assert_eq!(mark_level(&seats), None);
        assert_eq!(mark_level(&lobby), None);
        assert_eq!(mark_level(&respawn), Some("warn"));
        assert!(describe(&respawn).starts_with("Room 77 changed during the match"));
        let found = problems(&[seats, lobby, respawn, again]);
        let titles: Vec<&str> = found.iter().filter_map(|p| p["title"].as_str()).collect();
        assert_eq!(titles, ["Oni changed their match's settings during it"]);
        let removed = ev("eu", 1300, 5, "Kiwi", "leave", json!({ "room": 77, "how": "removed", "by": 9, "under_way": true }));
        assert_eq!(mark_level(&removed), Some("warn"));
    }

    /// F9: one witness, or one room, isn't enough; two witnesses in two rooms is a problem, once.
    #[test]
    fn independent_witnesses_in_two_matches_are_a_problem_once() {
        let w = |at: i64, by: i64, room: i64| {
            ev(
                "eu",
                at,
                7,
                "Zoomer",
                "witnessed",
                json!({ "by": by, "room": room, "max_speed": 1400.0, "ground_speed": 450.0, "over_seconds": 6 }),
            )
        };
        assert!(problems(&[w(1000, 1, 10), w(1100, 1, 11)]).is_empty(), "one witness");
        assert!(problems(&[w(1000, 1, 10), w(1100, 2, 10)]).is_empty(), "one room");
        let found = problems(&[w(1000, 1, 10), w(1100, 2, 10), w(1200, 2, 11), w(1300, 3, 12)]);
        let titles: Vec<&str> = found.iter().filter_map(|p| p["title"].as_str()).collect();
        assert_eq!(titles, ["Zoomer moved faster than the game allows, seen by 2 players"]);
        // Two accounts on one network are one witness, and one PC on two networks.
        let marked = |at: i64, by: i64, room: i64, marks: &[&str]| {
            let mut e = w(at, by, room);
            e.detail["marks"] = json!(marks);
            e
        };
        assert!(
            problems(&[marked(1000, 1, 10, &["network 0"]), marked(1100, 2, 11, &["network 0"])]).is_empty(),
            "one connection"
        );
        assert!(
            problems(&[marked(1000, 1, 10, &["network 0", "machine-guid 1"]), marked(1100, 2, 11, &["network 2", "machine-guid 1"])]).is_empty(),
            "one PC"
        );
        assert_eq!(mark_level(&w(1000, 1, 10)), Some("warn"));
    }

    /// F4: a round's settings as it starts are described; a change while it runs is a problem.
    #[test]
    fn round_settings_changed_while_it_ran_are_a_problem() {
        let start = ev(
            "eu",
            1000,
            9,
            "Oni",
            "round_settings",
            json!({ "start": true, "settings": { "m_fRespawnTimeSpyTeam": 5.0, "m_iScoreLimit": 3 } }),
        );
        let during = ev(
            "eu",
            1100,
            9,
            "Oni",
            "round_settings",
            json!({ "during": true, "changes": { "m_fRespawnTimeMercTeam": [5.0, 500.0] } }),
        );
        assert_eq!(describe(&start), "A round started: spies' respawn time 5.0, score limit 3");
        assert_eq!(describe(&during), "The round's settings changed while it ran: mercs' respawn time 5 → 500");
        assert_eq!((mark_level(&start), mark_level(&during)), (None, Some("warn")));
        let found = problems(&[start, during]);
        let titles: Vec<&str> = found.iter().filter_map(|p| p["title"].as_str()).collect();
        assert_eq!(titles, ["Oni's round settings changed while the round ran"]);
    }

    /// Silences then bursts through the relay (F6): one problem on the third, over more than one
    /// match's time; two, or three within minutes, none.
    #[test]
    fn a_lag_switch_pattern_is_a_problem_once() {
        let g = |at: i64, bursts: i64| ev("na", at, 4, "Laggy", "relay_gaps", json!({ "gaps": 2, "bursts": bursts, "longest_ms": 2400 }));
        let two = vec![g(1000, 1), g(1400, 2)];
        assert!(problems(&two).is_empty());
        assert_eq!(mark_level(&two[0]), Some("warn"));
        let quick = vec![g(1000, 1), g(1100, 1), g(1200, 1)];
        assert!(problems(&quick).is_empty(), "within minutes: one bad stretch");
        let spread = vec![g(1000, 1), g(1300, 0), g(1400, 2), g(1900, 1), g(2500, 3)];
        let found = problems(&spread);
        let titles: Vec<&str> = found.iter().filter_map(|p| p["title"].as_str()).collect();
        assert_eq!(titles, ["Laggy's traffic goes silent then floods, again and again"]);
        assert!(describe(&spread[0]).starts_with("Their traffic through the relay went silent 2 times (longest 2.4 s)"));
    }

    /// What a 0.5.0 server left out of a search, and why.
    #[test]
    fn searches_say_what_was_left_out() {
        let e = ev("na", 1000, 7, "Gyro", "search", json!({ "query": 8, "found": 3, "started": 1, "far": 4 }));
        assert_eq!(
            describe(&e),
            "Searched for Spies vs Mercs (or an invited room): 3 found; left out 1 with hosts turning joiners away, 4 with far hosts"
        );
        let e = ev("na", 1000, 7, "Gyro", "search", json!({ "query": 8, "found": 0, "steered": "new", "avoided": 2 }));
        assert_eq!(describe(&e), "Searched for Spies vs Mercs (or an invited room): nothing found; they asked for a new match");
    }

    /// PlaySkill's balaclava mod against Theusma01's unmodified game: whose data is the odd
    /// one out, when the server could tell.
    #[test]
    fn lobbies_hidden_by_game_data_are_a_problem_once_a_player() {
        let hidden = json!({ "query": 8, "found": 0, "other_data": {
            "lobbies": 2, "mine": "0xc37ed697", "theirs": "0xe90c0d2d", "mine_name": null, "theirs_name": "unmodified" } });
        let events = vec![
            ev("na", 1000, 1022, "ijsman", "search", hidden.clone()),
            ev("na", 1012, 1022, "ijsman", "search", hidden),
            ev("na", 1020, 1043, "Poekie", "search", json!({ "query": 8, "found": 0 })),
        ];
        assert_eq!(
            describe(&events[0]),
            "Searched for Spies vs Mercs (or an invited room): nothing found (2 open lobbies have other game data: theirs unmodified, this game's 0xc37ed697)"
        );
        assert_eq!(mark_level(&events[0]), Some("warn"));
        assert_eq!(mark_level(&events[2]), None);
        let found = problems(&events);
        let titles: Vec<&str> = found.iter().filter_map(|p| p["title"].as_str()).collect();
        assert_eq!(titles, ["ijsman's game data hid the open lobbies"]);
        assert!(found[0]["text"].as_str().unwrap().starts_with("2 searches found nothing"), "{}", found[0]["text"]);
    }

    #[test]
    fn a_data_mismatch_says_whose_game_has_what() {
        let mismatch = |detail: serde_json::Value| ev("na", 10, 1, "PlaySkill", "join_failed", detail);
        let named = mismatch(json!({
            "room": 71, "reported_room": 74, "code": "0xeea440ee", "outcome": "data_mismatch", "host_name": "Theusma01",
            "data": { "mine": "0xdd55acd3", "theirs": "0xe90c0d2d" }, "mine_name": "balaclava mod", "theirs_name": "unmodified",
        }));
        let found = problems(&[named]);
        assert_eq!(found[0]["level"], "bad");
        assert_eq!(found[0]["title"], "PlaySkill's game data didn't match Theusma01's");
        assert_eq!(
            found[0]["text"],
            "Couldn't join Theusma01's room (DATA_VERSION_MISMATCH: different game data (a mod), 0xeea440ee: \
             Theusma01's game is unmodified; PlaySkill's game has the balaclava mod; the game named room 74)"
        );
        // A value nobody named, and a side unknown.
        let unknown = mismatch(json!({ "room": 71, "code": "0xeea440ee", "data": { "theirs": "0x12345678" }, "mine_name": null, "theirs_name": null }));
        assert!(problems(&[unknown])[0]["text"]
            .as_str()
            .unwrap()
            .ends_with("0xeea440ee: the host's game has other data (0x12345678))"));
        // A 0.4.3 server's: as before.
        let old = mismatch(json!({ "room": 71, "code": "0xeea440ee", "host_name": "Theusma01" }));
        assert_eq!(
            problems(&[old])[0]["text"],
            "Couldn't join Theusma01's room (DATA_VERSION_MISMATCH: different game data (a mod), 0xeea440ee)"
        );
        // The data object is kept as sent (one level deep); lists of plain values too.
        let kept = super::clean_detail(&json!({ "data": { "mine": "0xdd55acd3", "deep": { "no": 1 } }, "list": [1, [2], { "x": 3 }] })).unwrap();
        assert_eq!(kept, json!({ "data": { "mine": "0xdd55acd3" }, "list": [1] }));
        // A round's settings changed while it ran, as the matchmaking server sends it.
        let during = json!({ "during": true, "changes": { "m_fRespawnTimeSpyTeam": [20.0, 500.0] }, "rooms": [206] });
        assert_eq!(super::clean_detail(&during).unwrap(), during);
    }

    /// Theusma01 on eu1, 10-09 06:33: their relayed traffic stopped and so did their launcher
    /// and game connection: their own connection stalled, not a dropout, even when they left
    /// the match after.
    #[test]
    fn a_stalled_connection_is_not_a_dropout() {
        let room = json!({ "room": 117, "since": 100, "room_kind": "match", "mode": "coop" });
        let quiet = |at: i64, direction: &str| {
            ev(
                "eu",
                at,
                2,
                "theusma01",
                "relay_drop",
                json!({ "direction": direction, "before": 36, "after": 0, "player_quiet": true }),
            )
        };
        let events = vec![
            ev("eu", 100, 1, "tacit_danger", "room", room.clone()),
            ev("eu", 110, 2, "theusma01", "join", room.clone()),
            quiet(600, "sending"),
            quiet(600, "receiving"),
            ev(
                "eu",
                608,
                2,
                "theusma01",
                "leave",
                json!({ "room": 117, "since": 100, "how": "removed", "ended": false, "room_kind": "match", "mode": "coop" }),
            ),
            // The other way round at the same moment: the same stall.
            ev("eu", 601, 2, "theusma01", "relay_drop", json!({ "direction": "receiving", "before": 30, "after": 2 })),
        ];
        let found = problems(&events);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            (found[0]["level"].as_str(), found[0]["title"].as_str()),
            (Some("warn"), Some("theusma01's connection stalled"))
        );
        let text = found[0]["text"].as_str().unwrap();
        assert!(text.contains("their connection stalled") && text.ends_with("they left the match 8 s later"), "{text}");
        let t = super::timelines(&events, &[], &std::collections::HashMap::new(), 0, 1000);
        let p = t.iter().find(|p| p["name"] == "theusma01").unwrap();
        assert_eq!(p["marks"][0]["level"], "warn");
        // `player_quiet: false` (their connection was fine): a dropout as before.
        let mut fine = events[..2].to_vec();
        fine.push(ev(
            "eu",
            600,
            2,
            "theusma01",
            "relay_drop",
            json!({ "direction": "sending", "before": 36, "after": 0, "player_quiet": false }),
        ));
        fine.push(events[4].clone());
        assert_eq!(titles(&fine), ["theusma01 dropped out of a co-op match"]);
    }

    /// Ghost_Leader on eu1, 10-09 06:03–08:18: the server gave up on its replies to their
    /// game about 30 times. One problem, its packets added up run by run.
    #[test]
    fn a_stalled_login_is_one_problem_a_player() {
        let stalled = |at: i64, packets: i64, since: i64| ev("eu", at, 1009, "Ghost_Leader", "login_stalled", json!({ "packets": packets, "since": since }));
        let events = vec![
            stalled(1000, 1, 1000),
            stalled(1700, 3, 1000),
            // A new run after a quiet spell.
            stalled(5000, 2, 5000),
            ev("eu", 5100, 7, "Renegade", "signin", json!({})),
        ];
        let found = problems(&events);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["level"], "warn");
        assert_eq!(found[0]["title"], "Ghost_Leader's game couldn't finish signing in");
        assert_eq!(
            found[0]["text"],
            "The server's replies weren't reaching their PC (5 packets given up on, noted 3 times): their network, or something on their PC"
        );
        assert_eq!(found[0]["until"], 5000);
        let t = super::timelines(&events[1..2], &[], &std::collections::HashMap::new(), 0, 2000);
        assert_eq!(
            t[0]["marks"][0]["text"],
            "The server's replies weren't reaching the game: 3 of its packets given up on in 11 min"
        );
        assert_eq!(t[0]["marks"][0]["level"], "warn");
    }

    /// A match hidden as unjoinable, and its return; a fair-play report that isn't evidence is
    /// noted, not a warning.
    #[test]
    fn unjoinable_and_noisy_fair_play_events_read_right() {
        let hidden = ev(
            "eu",
            1000,
            7,
            "Host",
            "unjoinable",
            json!({ "room": 1783, "hidden": true, "failures": 4, "networks": 3, "secs": 161, "for": 600 }),
        );
        assert_eq!(
            describe(&hidden),
            "Their match (room 1783) let nobody in: 4 failed joins from 3 networks over 161 s, none got in; left out of searches for 10 min"
        );
        assert_eq!(mark_level(&hidden), Some("warn"));
        let back = ev("eu", 1100, 7, "Host", "unjoinable", json!({ "room": 1783, "hidden": false, "why": "joined" }));
        assert_eq!(describe(&back), "Their match (room 1783) is back in searches: a join into it worked");
        assert_eq!(mark_level(&back), Some("info"));
        let noisy = ev(
            "eu",
            1200,
            7,
            "Host",
            "fair_play",
            json!({
                "check": "weapon",
                "detail": "live weapons with a cheat switch on: m_bUnlimitedAmmo on 1 weapon (ADV_Merc_LMG_U100)",
                "value": 1.0,
                "wine": false,
            }),
        );
        assert!(describe(&noisy).contains("not counted:"), "{}", describe(&noisy));
        assert_eq!(mark_level(&noisy), None);
        let real = ev(
            "eu",
            1300,
            7,
            "Host",
            "fair_play",
            json!({
                "check": "weapon",
                "detail": "own weapon with a cheat switch on: m_bNoReloadNecessary (ADV_Spy_SMG_UMP45)",
                "value": 1.0,
                "wine": false,
            }),
        );
        assert_eq!(mark_level(&real), Some("warn"));
    }
}
