//! The beta programme (0.5.7, docs/0.5.7-plan.md BP1, BP19): players ask to join a beta from the
//! launcher, admins approve them, and approved members get the beta's builds and its test
//! server. The first beta is the dedicated host's live tests.
//!
//! * `GET /v1/beta?identity&time&signature` (the launcher): the programmes open to requests or
//!   that the player is in, with the player's request and membership. Signed over
//!   [`identity::beta_read_message`].
//! * `POST /v1/beta/<programme>/request` `{identity, time, answers, signature}`: the form
//!   ([`Answers`], sent as its JSON text and signed over [`identity::beta_request_message`]). One
//!   pending request a programme; after a decline, again after [`ASK_AGAIN_AFTER`].
//! * `POST /v1/beta/<programme>/<action>` `{identity, time, value, signature}`: `withdraw` (a
//!   pending or waiting request), `leave`, `accept` (a place offered), `away` (until `value`,
//!   Unix seconds; 0 clears it). Signed over [`identity::beta_action_message`].
//! * Admins: the Beta page (`admin/beta.rs`).
//! * A programme's server (its test domain) gets its active members' identities with each pulse
//!   answer ([`Coordinator::beta_pulse`]), and lets only them in.
//!
//! **Places (BP19):** a programme has at most `capacity` active members. A request approved past
//! it waits in line, in approval order; when a place frees (a member leaves, is paused or
//! removed, or the capacity rises) the first in line is offered it for [`OFFER_FOR`], then the
//! next. **Activity:** a member not seen on the programme's server for [`QUIET_FOR`] is warned,
//! and paused [`WARNED_FOR`] later; a member away until a date isn't.

use serde::Deserialize;
use serde_json::json;
use serde_json::Value;

use crate::reports::printable;
use crate::Coordinator;

/// After a decline, the player may ask again this long after it.
pub const ASK_AGAIN_AFTER: i64 = 30 * 86_400;
/// A place offered from the waiting list holds this long.
pub const OFFER_FOR: i64 = 7 * 86_400;
/// A member not seen on the programme's server this long is warned...
pub const QUIET_FOR: i64 = 30 * 86_400;
/// ...and paused this long after the warning.
pub const WARNED_FOR: i64 = 7 * 86_400;
/// A request's answers are cleared this long after it ended (declined, withdrawn, lapsed, or
/// the member left or was removed): BP9.
pub const ANSWERS_KEPT: i64 = 90 * 86_400;
/// The longest "why", and a contact.
pub const MAX_WHY: usize = 500;
pub const MAX_CONTACT: usize = 60;
/// The largest request body.
pub const MAX_BODY: usize = 8 * 1024;
/// Requests and actions a player may send an hour.
pub const PER_PLAYER_AN_HOUR: usize = 20;
/// The times of day a player may say they play.
pub const TIMES: [&str; 5] = ["morning", "afternoon", "evening", "night", "weekend"];
pub const STATES: [&str; 3] = ["open", "closed", "ended"];
pub const MEMBER_STATES: [&str; 4] = ["active", "paused", "left", "removed"];

/// The request form, as the launcher sends it (BP3).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answers {
    /// Why they'd like to test.
    pub why: String,
    /// `dx11` or `dx9`.
    pub dx: String,
    /// `windows` or `linux` (Linux/Steam Deck under Proton); the launcher fills it.
    pub os: String,
    /// Their region (the launcher fills it from the relays' pings).
    #[serde(default)]
    pub region: String,
    /// When they usually play ([`TIMES`]).
    #[serde(default)]
    pub times: Vec<String>,
    /// A contact, e.g. a Discord name (optional).
    #[serde(default)]
    pub contact: String,
    /// They agreed to the terms (BP9).
    pub terms: bool,
    /// They agree to be named in What's new's thanks (BP22).
    #[serde(default)]
    pub credit: bool,
}

impl Answers {
    /// Whether the answers are complete and fit; why not if they aren't.
    pub fn check(&self) -> Result<(), &'static str> {
        if !self.terms {
            return Err("Agree to the terms to ask to join.");
        }
        if self.why.trim().is_empty() || !printable(&self.why, MAX_WHY, true) {
            return Err("Say why you'd like to test, in at most 500 characters.");
        }
        if !matches!(self.dx.as_str(), "dx11" | "dx9") || !matches!(self.os.as_str(), "windows" | "linux") {
            return Err("The form's DirectX or system answer isn't one it knows.");
        }
        if !printable(&self.region, 40, false) || !printable(&self.contact, MAX_CONTACT, false) {
            return Err("The region or contact is too long.");
        }
        if self.times.len() > TIMES.len() || self.times.iter().any(|t| !TIMES.contains(&t.as_str())) {
            return Err("The form's play times aren't ones it knows.");
        }
        Ok(())
    }
}

/// A programme's id: lowercase letters, digits and hyphens.
pub fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A programme as an admin sets it.
#[derive(Debug, Deserialize)]
pub struct Programme {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub state: String,
    pub capacity: i64,
    #[serde(default)]
    pub server_id: Option<String>,
}

impl Programme {
    pub fn check(&self) -> Result<(), &'static str> {
        if !valid_id(&self.id) {
            return Err("An id is 1-32 lowercase letters, digits and hyphens.");
        }
        if self.name.trim().is_empty() || !printable(&self.name, 60, false) || !printable(&self.description, 1000, true) {
            return Err("A name (at most 60 characters) and a description (at most 1000).");
        }
        if !STATES.contains(&self.state.as_str()) {
            return Err("The state is open, closed or ended.");
        }
        if !(0..=1000).contains(&self.capacity) {
            return Err("The capacity is 0 to 1000.");
        }
        Ok(())
    }
}

impl Coordinator {
    /// A player's view (`GET /v1/beta`): each programme open to requests or that they've asked
    /// to join, with their request and membership.
    pub(crate) async fn beta_for(&self, identity: &str, now: i64) -> sqlx::Result<Value> {
        let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(
            "SELECT p.id, p.name, p.description, p.state, p.capacity FROM beta_programmes p
             WHERE p.state = 'open'
                OR EXISTS (SELECT 1 FROM beta_requests r WHERE r.programme = p.id AND r.identity = ?)
                OR EXISTS (SELECT 1 FROM beta_members m WHERE m.programme = p.id AND m.identity = ?)
             ORDER BY p.created_at",
        )
        .bind(identity)
        .bind(identity)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::new();
        for (id, name, description, state, capacity) in rows {
            let request: Option<(i64, String, String, i64, Option<i64>, Option<i64>)> = sqlx::query_as(
                "SELECT id, state, reason, created_at, decided_at, offered_until FROM beta_requests
                 WHERE programme = ? AND identity = ? ORDER BY id DESC LIMIT 1",
            )
            .bind(&id)
            .bind(identity)
            .fetch_optional(&self.pool)
            .await?;
            let request = match request {
                Some((rid, rstate, reason, created_at, decided_at, offered_until)) => {
                    // Their place in line, while they wait.
                    let place: Option<i64> = if rstate == "waiting" {
                        Some(
                            sqlx::query_scalar(
                                "SELECT COUNT(*) + 1 FROM beta_requests WHERE programme = ? AND state = 'waiting'
                                 AND (decided_at < ? OR (decided_at = ? AND id < ?))",
                            )
                            .bind(&id)
                            .bind(decided_at)
                            .bind(decided_at)
                            .bind(rid)
                            .fetch_one(&self.pool)
                            .await?,
                        )
                    } else {
                        None
                    };
                    let ask_again = (rstate == "declined").then(|| decided_at.unwrap_or(created_at) + ASK_AGAIN_AFTER).filter(|t| *t > now);
                    json!({ "state": rstate, "reason": reason, "at": created_at, "place": place, "offered_until": offered_until, "ask_again_at": ask_again })
                }
                None => Value::Null,
            };
            let member: Option<(String, i64, String, Option<i64>, Option<i64>)> =
                sqlx::query_as("SELECT state, since, reason, warned_at, away_until FROM beta_members WHERE programme = ? AND identity = ?")
                    .bind(&id)
                    .bind(identity)
                    .fetch_optional(&self.pool)
                    .await?;
            let member = member.map_or(Value::Null, |(mstate, since, reason, warned_at, away_until)| {
                // Warned of inactivity: the place goes then, unless they play.
                let pause_at = warned_at.map(|w| w + WARNED_FOR);
                json!({ "state": mstate, "since": since, "reason": reason, "pause_at": pause_at, "away_until": away_until })
            });
            out.push(json!({
                "id": id, "name": name, "description": description, "state": state, "capacity": capacity,
                "request": request, "member": member,
            }));
        }
        Ok(json!({ "programmes": out }))
    }

    /// A player's request to join (already signed and checked). `Err` with why it's refused.
    pub(crate) async fn beta_request(&self, programme: &str, identity: &str, name: &str, answers: &str, now: i64) -> sqlx::Result<Result<i64, &'static str>> {
        let state: Option<String> = sqlx::query_scalar("SELECT state FROM beta_programmes WHERE id = ?")
            .bind(programme)
            .fetch_optional(&self.pool)
            .await?;
        match state.as_deref() {
            Some("open") => {}
            Some(_) => return Ok(Err("This beta isn't taking requests now.")),
            None => return Ok(Err("There's no such beta.")),
        }
        let member: Option<String> = sqlx::query_scalar("SELECT state FROM beta_members WHERE programme = ? AND identity = ?")
            .bind(programme)
            .bind(identity)
            .fetch_optional(&self.pool)
            .await?;
        match member.as_deref() {
            Some("active") => return Ok(Err("You're in this beta already.")),
            Some("removed") => return Ok(Err("You were removed from this beta.")),
            _ => {}
        }
        let last: Option<(String, i64, Option<i64>)> =
            sqlx::query_as("SELECT state, created_at, decided_at FROM beta_requests WHERE programme = ? AND identity = ? ORDER BY id DESC LIMIT 1")
                .bind(programme)
                .bind(identity)
                .fetch_optional(&self.pool)
                .await?;
        match last {
            Some((s, ..)) if matches!(s.as_str(), "pending" | "waiting" | "offered") => return Ok(Err("You've asked already: your request is in.")),
            Some((s, created, decided)) if s == "declined" && decided.unwrap_or(created) + ASK_AGAIN_AFTER > now => {
                return Ok(Err("Your last request was declined: you can ask again 30 days after it."));
            }
            _ => {}
        }
        let id: i64 = sqlx::query_scalar("INSERT INTO beta_requests (programme, identity, name, answers, state, created_at) VALUES (?, ?, ?, ?, 'pending', ?) RETURNING id")
            .bind(programme)
            .bind(identity)
            .bind(name)
            .bind(answers)
            .bind(now)
            .fetch_one(&self.pool)
            .await?;
        Ok(Ok(id))
    }

    /// A player's own action on a programme. `Err` with why it can't be done.
    pub(crate) async fn beta_action(&self, programme: &str, identity: &str, action: &str, value: i64, now: i64) -> sqlx::Result<Result<(), &'static str>> {
        match action {
            "withdraw" => {
                let done =
                    sqlx::query("UPDATE beta_requests SET state = 'withdrawn', decided_at = ? WHERE programme = ? AND identity = ? AND state IN ('pending', 'waiting', 'offered')")
                        .bind(now)
                        .bind(programme)
                        .bind(identity)
                        .execute(&self.pool)
                        .await?;
                if done.rows_affected() == 0 {
                    return Ok(Err("You have no request waiting."));
                }
                // An offered place goes to the next in line.
                self.fill_beta_places(programme, now).await?;
            }
            "leave" => {
                let done =
                    sqlx::query("UPDATE beta_members SET state = 'left', changed_at = ?, reason = '' WHERE programme = ? AND identity = ? AND state IN ('active', 'paused')")
                        .bind(now)
                        .bind(programme)
                        .bind(identity)
                        .execute(&self.pool)
                        .await?;
                if done.rows_affected() == 0 {
                    return Ok(Err("You aren't in this beta."));
                }
                self.fill_beta_places(programme, now).await?;
            }
            "accept" => {
                let offered: Option<(i64, String)> =
                    sqlx::query_as("SELECT id, name FROM beta_requests WHERE programme = ? AND identity = ? AND state = 'offered' AND offered_until > ?")
                        .bind(programme)
                        .bind(identity)
                        .bind(now)
                        .fetch_optional(&self.pool)
                        .await?;
                let Some((rid, name)) = offered else {
                    return Ok(Err("There's no place offered to you now."));
                };
                sqlx::query("UPDATE beta_requests SET state = 'approved' WHERE id = ?")
                    .bind(rid)
                    .execute(&self.pool)
                    .await?;
                self.make_beta_member(programme, identity, &name, now).await?;
            }
            "away" => {
                let until = (value > now).then_some(value);
                if until.is_some_and(|u| u > now + 365 * 86_400) {
                    return Ok(Err("Away for at most a year."));
                }
                let done = sqlx::query("UPDATE beta_members SET away_until = ?, warned_at = NULL WHERE programme = ? AND identity = ? AND state = 'active'")
                    .bind(until)
                    .bind(programme)
                    .bind(identity)
                    .execute(&self.pool)
                    .await?;
                if done.rows_affected() == 0 {
                    return Ok(Err("You aren't an active member of this beta."));
                }
            }
            _ => return Ok(Err("That isn't something you can do here.")),
        }
        Ok(Ok(()))
    }

    /// Makes `identity` an active member (a new one, or one coming back).
    async fn make_beta_member(&self, programme: &str, identity: &str, name: &str, now: i64) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO beta_members (programme, identity, name, state, since, changed_at, last_seen) VALUES (?, ?, ?, 'active', ?, ?, ?)
             ON CONFLICT (programme, identity) DO UPDATE SET state = 'active', name = excluded.name, changed_at = excluded.changed_at,
                 reason = '', warned_at = NULL, away_until = NULL, last_seen = excluded.last_seen",
        )
        .bind(programme)
        .bind(identity)
        .bind(name)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Active members now, and places held by offers.
    async fn beta_places_taken(&self, programme: &str, now: i64) -> sqlx::Result<i64> {
        sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM beta_members WHERE programme = ?1 AND state = 'active')
                  + (SELECT COUNT(*) FROM beta_requests WHERE programme = ?1 AND state = 'offered' AND offered_until > ?2)",
        )
        .bind(programme)
        .bind(now)
        .fetch_one(&self.pool)
        .await
    }

    /// An admin's decision on a pending request: approved (a member now, or in line when the
    /// programme is full) or declined with a reason. `Ok(None)`: no such pending request.
    pub(crate) async fn beta_decide(&self, request: i64, approve: bool, reason: &str, by: &str, now: i64) -> sqlx::Result<Option<(String, String, String)>> {
        let pending: Option<(String, String, String)> = sqlx::query_as("SELECT programme, identity, name FROM beta_requests WHERE id = ? AND state = 'pending'")
            .bind(request)
            .fetch_optional(&self.pool)
            .await?;
        let Some((programme, identity, name)) = pending else { return Ok(None) };
        let state = if !approve {
            "declined"
        } else {
            let capacity: i64 = sqlx::query_scalar("SELECT capacity FROM beta_programmes WHERE id = ?")
                .bind(&programme)
                .fetch_one(&self.pool)
                .await?;
            // Someone already in line goes first: a newly approved request waits behind them.
            let waiting: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM beta_requests WHERE programme = ? AND state = 'waiting'")
                .bind(&programme)
                .fetch_one(&self.pool)
                .await?;
            if waiting == 0 && self.beta_places_taken(&programme, now).await? < capacity {
                "approved"
            } else {
                "waiting"
            }
        };
        sqlx::query("UPDATE beta_requests SET state = ?, decided_by = ?, decided_at = ?, reason = ? WHERE id = ?")
            .bind(state)
            .bind(by)
            .bind(now)
            .bind(reason.trim())
            .bind(request)
            .execute(&self.pool)
            .await?;
        if state == "approved" {
            self.make_beta_member(&programme, &identity, &name, now).await?;
        }
        Ok(Some((programme, name, state.to_string())))
    }

    /// An admin's change to a member: `active` (back), `paused` or `removed`, with a reason.
    /// `Ok(false)`: no such member.
    pub(crate) async fn beta_set_member(&self, programme: &str, identity: &str, state: &str, reason: &str, now: i64) -> sqlx::Result<bool> {
        let done = sqlx::query("UPDATE beta_members SET state = ?, reason = ?, changed_at = ?, warned_at = NULL WHERE programme = ? AND identity = ?")
            .bind(state)
            .bind(reason.trim())
            .bind(now)
            .bind(programme)
            .bind(identity)
            .execute(&self.pool)
            .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        if state == "active" {
            sqlx::query("UPDATE beta_members SET last_seen = ? WHERE programme = ? AND identity = ?")
                .bind(now)
                .bind(programme)
                .bind(identity)
                .execute(&self.pool)
                .await?;
        }
        self.fill_beta_places(programme, now).await?;
        Ok(true)
    }

    /// Offers free places to those in line, in approval order, for [`OFFER_FOR`] (BP19).
    pub(crate) async fn fill_beta_places(&self, programme: &str, now: i64) -> sqlx::Result<()> {
        let capacity: Option<(i64, String)> = sqlx::query_as("SELECT capacity, state FROM beta_programmes WHERE id = ?")
            .bind(programme)
            .fetch_optional(&self.pool)
            .await?;
        let Some((capacity, state)) = capacity else { return Ok(()) };
        if state == "ended" {
            return Ok(());
        }
        let free = capacity - self.beta_places_taken(programme, now).await?;
        if free <= 0 {
            return Ok(());
        }
        sqlx::query(
            "UPDATE beta_requests SET state = 'offered', offered_until = ? WHERE id IN (
                SELECT id FROM beta_requests WHERE programme = ? AND state = 'waiting' ORDER BY decided_at, id LIMIT ?)",
        )
        .bind(now + OFFER_FOR)
        .bind(programme)
        .bind(free)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Creates or changes a programme (admins). After a capacity rise, places go to those in
    /// line; an ended programme's members are let go (their launchers leave beta mode).
    pub(crate) async fn beta_save_programme(&self, p: &Programme, by: &str, now: i64) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO beta_programmes (id, name, description, state, capacity, server_id, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET name = excluded.name, description = excluded.description, state = excluded.state,
                 capacity = excluded.capacity, server_id = excluded.server_id",
        )
        .bind(&p.id)
        .bind(p.name.trim())
        .bind(p.description.trim())
        .bind(&p.state)
        .bind(p.capacity)
        .bind(p.server_id.as_deref().filter(|s| !s.is_empty()))
        .bind(by)
        .bind(now)
        .execute(&self.pool)
        .await?;
        self.fill_beta_places(&p.id, now).await
    }

    /// For a programme's server, with each pulse: its active members' identities (only they
    /// may sign in there), and the members online on it are noted as seen (BP19's activity).
    /// `None` for any other server.
    pub(crate) async fn beta_pulse(&self, server: &str, online: &[String], now: i64) -> sqlx::Result<Option<Value>> {
        let programme: Option<(String, String)> = sqlx::query_as("SELECT id, state FROM beta_programmes WHERE server_id = ? AND state != 'ended' LIMIT 1")
            .bind(server)
            .fetch_optional(&self.pool)
            .await?;
        let Some((programme, _)) = programme else { return Ok(None) };
        for identity in online.iter().take(10_000) {
            sqlx::query("UPDATE beta_members SET last_seen = ?, warned_at = NULL WHERE programme = ? AND identity = ? AND state = 'active'")
                .bind(now)
                .bind(&programme)
                .bind(identity)
                .execute(&self.pool)
                .await?;
        }
        let members: Vec<String> = sqlx::query_scalar("SELECT identity FROM beta_members WHERE programme = ? AND state = 'active' ORDER BY identity")
            .bind(&programme)
            .fetch_all(&self.pool)
            .await?;
        Ok(Some(json!({ "programme": programme, "members": members })))
    }

    /// The daily round: offers not taken lapse and go to the next in line; quiet members are
    /// warned, then paused; old answers are cleared (BP9).
    pub(crate) async fn beta_daily(&self, now: i64) -> sqlx::Result<()> {
        sqlx::query("UPDATE beta_requests SET state = 'lapsed', decided_at = ? WHERE state = 'offered' AND offered_until <= ?")
            .bind(now)
            .bind(now)
            .execute(&self.pool)
            .await?;
        // Warned and still quiet: paused, its place for the next in line.
        sqlx::query(
            "UPDATE beta_members SET state = 'paused', changed_at = ?1, reason = 'not seen for a while'
             WHERE state = 'active' AND warned_at IS NOT NULL AND warned_at + ?2 <= ?1 AND (away_until IS NULL OR away_until <= ?1)",
        )
        .bind(now)
        .bind(WARNED_FOR)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "UPDATE beta_members SET warned_at = ?1
             WHERE state = 'active' AND warned_at IS NULL AND COALESCE(last_seen, since) + ?2 <= ?1 AND (away_until IS NULL OR away_until <= ?1)",
        )
        .bind(now)
        .bind(QUIET_FOR)
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "UPDATE beta_requests SET answers = '{}' WHERE answers != '{}' AND (
                (state IN ('declined', 'withdrawn', 'lapsed') AND decided_at + ?2 <= ?1)
                OR (state = 'approved' AND EXISTS (SELECT 1 FROM beta_members m WHERE m.programme = beta_requests.programme
                    AND m.identity = beta_requests.identity AND m.state IN ('left', 'removed') AND m.changed_at + ?2 <= ?1)))",
        )
        .bind(now)
        .bind(ANSWERS_KEPT)
        .execute(&self.pool)
        .await?;
        let programmes: Vec<String> = sqlx::query_scalar("SELECT id FROM beta_programmes").fetch_all(&self.pool).await?;
        for p in programmes {
            self.fill_beta_places(&p, now).await?;
        }
        Ok(())
    }

    /// Whether a member server has id `server` (a programme's test server).
    pub(crate) async fn server_known(&self, server: &str) -> sqlx::Result<bool> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM servers WHERE id = ?").bind(server).fetch_one(&self.pool).await?;
        Ok(n > 0)
    }

    /// The admin's overview: each programme with its counts.
    pub(crate) async fn beta_overview(&self) -> sqlx::Result<Value> {
        let rows: Vec<(String, String, String, String, i64, Option<String>, i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT p.id, p.name, p.description, p.state, p.capacity, p.server_id,
                (SELECT COUNT(*) FROM beta_members m WHERE m.programme = p.id AND m.state = 'active'),
                (SELECT COUNT(*) FROM beta_requests r WHERE r.programme = p.id AND r.state = 'pending'),
                (SELECT COUNT(*) FROM beta_requests r WHERE r.programme = p.id AND r.state = 'waiting'),
                (SELECT COUNT(*) FROM beta_requests r WHERE r.programme = p.id AND r.state = 'offered')
             FROM beta_programmes p ORDER BY p.created_at",
        )
        .fetch_all(&self.pool)
        .await?;
        let programmes: Vec<Value> = rows
            .into_iter()
            .map(|(id, name, description, state, capacity, server_id, active, pending, waiting, offered)| {
                json!({ "id": id, "name": name, "description": description, "state": state, "capacity": capacity, "server_id": server_id,
                        "active": active, "pending": pending, "waiting": waiting, "offered": offered })
            })
            .collect();
        Ok(json!({ "programmes": programmes }))
    }

    /// A programme's requests in `state` (or all), oldest first, with the form's answers.
    pub(crate) async fn beta_requests(&self, programme: &str, state: Option<&str>) -> sqlx::Result<Value> {
        let rows: Vec<(i64, String, String, String, String, i64, Option<String>, Option<i64>, String, Option<i64>)> = sqlx::query_as(
            "SELECT id, identity, name, answers, state, created_at, decided_by, decided_at, reason, offered_until FROM beta_requests
             WHERE programme = ? AND (? IS NULL OR state = ?) ORDER BY created_at, id LIMIT 1000",
        )
        .bind(programme)
        .bind(state)
        .bind(state)
        .fetch_all(&self.pool)
        .await?;
        let requests: Vec<Value> = rows
            .into_iter()
            .map(|(id, identity, name, answers, state, created_at, decided_by, decided_at, reason, offered_until)| {
                json!({ "id": id, "identity": identity, "name": name, "answers": serde_json::from_str::<Value>(&answers).unwrap_or(Value::Null),
                        "state": state, "at": created_at, "decided_by": decided_by, "decided_at": decided_at, "reason": reason, "offered_until": offered_until })
            })
            .collect();
        Ok(json!({ "requests": requests }))
    }

    /// A programme's members, active first.
    pub(crate) async fn beta_members(&self, programme: &str) -> sqlx::Result<Value> {
        let rows: Vec<(String, String, String, i64, i64, String, Option<i64>, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT identity, name, state, since, changed_at, reason, last_seen, warned_at, away_until FROM beta_members
             WHERE programme = ? ORDER BY state != 'active', name COLLATE NOCASE",
        )
        .bind(programme)
        .fetch_all(&self.pool)
        .await?;
        let members: Vec<Value> = rows
            .into_iter()
            .map(|(identity, name, state, since, changed_at, reason, last_seen, warned_at, away_until)| {
                json!({ "identity": identity, "name": name, "state": state, "since": since, "changed_at": changed_at, "reason": reason,
                        "last_seen": last_seen, "warned_at": warned_at, "away_until": away_until })
            })
            .collect();
        Ok(json!({ "members": members }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers(why: &str) -> Answers {
        Answers {
            why: why.into(),
            dx: "dx11".into(),
            os: "windows".into(),
            region: "Oceania".into(),
            times: vec!["evening".into(), "weekend".into()],
            contact: String::new(),
            terms: true,
            credit: false,
        }
    }

    #[test]
    fn the_form_is_complete_and_fits() {
        assert_eq!(answers("I play every night and want the dedicated host").check(), Ok(()));
        assert!(answers("").check().is_err(), "no why");
        assert!(answers(&"x".repeat(MAX_WHY + 1)).check().is_err(), "too long");
        let mut a = answers("ok");
        a.terms = false;
        assert!(a.check().is_err(), "the terms");
        let mut a = answers("ok");
        a.dx = "dx12".into();
        assert!(a.check().is_err());
        let mut a = answers("ok");
        a.times = vec!["lunch".into()];
        assert!(a.check().is_err());
        assert!(
            serde_json::from_str::<Answers>(r#"{"why":"x","dx":"dx9","os":"linux","terms":true,"extra":1}"#).is_err(),
            "no fields it doesn't know"
        );
    }

    #[test]
    fn a_programme_id_is_plain() {
        assert!(valid_id("dedicated") && valid_id("rc-0-5-7"));
        assert!(!valid_id("") && !valid_id("Dedicated") && !valid_id("a b") && !valid_id(&"a".repeat(33)));
    }
}
