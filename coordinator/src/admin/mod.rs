//! The coordinator's admin web UI: the network's metrics, its servers and
//! their updates, and the admins themselves.
//!
//! It has a listener of its own (`--admin-listen`, on this machine only),
//! meant to be reached through Cloudflare and Caddy at its own host name
//! (`--admin-origin`, e.g. https://scbl-metrics.jdevwebb.net); the public API
//! never serves it.
//!
//! Signing in takes a password and a second factor (a TOTP code, a passkey,
//! or a recovery code), or a passkey alone (it verifies the admin with a PIN
//! or biometric). New admins get a one-time setup link from
//! `coordinator admin add`; they choose a password and must add a second
//! factor before anything else. An admin is an owner or an admin: only
//! owners manage the admins (add, reset, disable, remove, change roles) and
//! the security settings (sign-in restrictions, which client builds servers
//! take); the console adds owners. Changes that matter (admins, sign-in
//! restrictions, rollbacks, removing servers, banning, renaming or deleting
//! a player, resetting their password, removing a person's stats, deleting a
//! player's report) want a second factor proved in the last ten minutes.
//!
//! Every request (the page too) must come from an allowed network and
//! country, when those are set. Behind Cloudflare, the address and country
//! are Cloudflare's (`CF-Connecting-IP` and `CF-IPCountry`, passed on by
//! Caddy); otherwise the connection's, located with DB-IP.

pub mod auth;
mod beta;
mod crashes;
mod home;
mod inbox;
mod leaderboards;
pub mod live;
mod matches;
mod moderation;
mod planning;
mod players;
mod recordings;
mod reports;
mod sessions;
mod support;
pub mod webauthn;

use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::Path;
use axum::extract::Query;
use axum::extract::Request;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::Method;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::delete;
use axum::routing::get;
use axum::routing::post;
use axum::Extension;
use axum::Json;
use axum::Router;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;

use crate::Coordinator;
use crate::Limit;

/// Sessions end after this long without a request, and this long in all.
const IDLE_FOR: i64 = 30 * 60;
const SESSION_FOR: i64 = 12 * 3600;
/// Sensitive changes want a second factor proved this recently.
const RECENT: i64 = 10 * 60;
/// A setup link works this long.
pub const SETUP_FOR: i64 = 24 * 3600;
const CHALLENGE_FOR: i64 = 5 * 60;
/// Passkey sign-in challenges for nobody signed in, open at once at most.
const OPEN_CHALLENGES: i64 = 1000;
/// Failed sign-ins from one address (an IPv6 /64) before that address is locked out of the
/// account for a while; others aren't held up by a stranger's guesses.
const FAILURES_BEFORE_LOCK: i64 = 5;
/// Failed sign-ins from everywhere together before the account itself waits: the backstop
/// against guesses spread over many addresses.
const FAILURES_BEFORE_ACCOUNT_LOCK: i64 = 50;
/// Wrong second-factor codes from everywhere together (within a day) before the account's
/// codes wait: low, as only someone with the password gets to try them.
const CODE_FAILURES_BEFORE_LOCK: i64 = 5;
const TOTP_TRIES: i64 = 5;

/// The admin UI's settings.
#[derive(Debug, Clone)]
pub struct Config {
    /// Where admins open it, e.g. "https://scbl-metrics.jdevwebb.net":
    /// passkeys are made for this site, and requests must come from it.
    pub origin: String,
    pub rp_id: String,
    /// Trust `X-Admin-Client-IP` and `X-Admin-Country` from the proxy on
    /// this machine (Caddy, passing on Cloudflare's).
    pub behind_proxy: bool,
}

impl Config {
    pub fn new(origin: &str, behind_proxy: bool) -> Result<Self, String> {
        let origin = origin.trim().trim_end_matches('/').to_string();
        let host = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://localhost").map(|_| "localhost"))
            .ok_or("the admin origin is https://<host name> (http only for localhost)")?;
        let rp_id = host.split(':').next().unwrap_or_default().to_string();
        if rp_id.is_empty() || !crate::valid_host(&rp_id) {
            return Err("the admin origin's host isn't a host name".into());
        }
        Ok(Self { origin, rp_id, behind_proxy })
    }

    fn secure(&self) -> bool {
        self.origin.starts_with("https://")
    }

    fn cookie_name(&self) -> &'static str {
        if self.secure() {
            "__Host-fes-admin"
        } else {
            "fes-admin"
        }
    }

    fn site(&self) -> webauthn::Site<'_> {
        webauthn::Site {
            rp_id: &self.rp_id,
            origin: &self.origin,
        }
    }
}

/// Who a request is from.
#[derive(Debug, Clone)]
pub struct Client {
    pub ip: IpAddr,
    pub country: String,
    pub user_agent: String,
}

/// A signed-in admin's session.
#[derive(Debug, Clone)]
struct Session {
    token_hash: String,
    admin_id: i64,
    username: String,
    stage: String,
    verified_at: i64,
    /// `owner` or `admin`.
    role: String,
}

/// The roles an admin may have. Owners manage the admins and the security settings.
pub const ROLES: [&str; 2] = ["owner", "admin"];

type Shared = Arc<Coordinator>;

fn limits() -> &'static (Limit, Limit) {
    static L: OnceLock<(Limit, Limit)> = OnceLock::new();
    // Sign-in attempts per address, and API requests per session.
    L.get_or_init(|| (Limit::new(20), Limit::new(600)))
}

/// Whether one more password check may run now from this address. There's no count for
/// everyone together: strangers could use it up and keep the admins out. The checks' own
/// few turns (auth::hashing) keep a crowd from taking the processor.
fn password_try(client: &Client) -> Result<(), Response> {
    if !limits().0.check(&crate::limit_key(client.ip)) {
        return Err(fail(StatusCode::TOO_MANY_REQUESTS, "too many attempts; wait a minute"));
    }
    Ok(())
}

/// A password check that waited too long for its turn: the same answer whatever the name.
fn busy() -> Response {
    fail(StatusCode::SERVICE_UNAVAILABLE, "the server is busy; try again in a minute")
}

fn answer(status: StatusCode, v: Value) -> Response {
    (status, Json(v)).into_response()
}

fn ok(v: Value) -> Response {
    answer(StatusCode::OK, v)
}

fn fail(status: StatusCode, msg: &str) -> Response {
    answer(status, json!({ "error": msg }))
}

fn internal(e: impl std::fmt::Display) -> Response {
    tracing::error!("admin: {e}");
    fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

fn cfg(c: &Coordinator) -> &Config {
    c.admin.get().expect("the admin UI is configured before it serves")
}

/// The largest request body.
const MAX_BODY: usize = 64 * 1024;

/// Every request's body is read within the admin UI's budget and the deadline, a few at
/// once per address (see [`crate::limits::Budgets`]), so streams of half-sent bodies can't
/// fill the memory, nor one client take the whole budget. After [`guard`], which says who
/// the client is.
async fn bounded(State(c): State<Shared>, request: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    if matches!(*request.method(), axum::http::Method::GET | axum::http::Method::HEAD) {
        return next.run(request).await;
    }
    let ip = request.extensions().get::<Client>().map_or(IpAddr::from([0, 0, 0, 0]), |c| c.ip);
    let Some(_slot) = c.budgets.admin_in_flight.take(ip) else {
        return crate::limits::too_many();
    };
    c.budgets.admin.run(MAX_BODY, next.run(request)).await
}

/// The admin UI.
pub fn router(c: Shared) -> Router {
    let api = Router::new()
        .route("/session", get(session_info))
        .route("/login", post(login))
        .route("/login/totp", post(login_totp))
        .route("/login/recovery", post(login_recovery))
        .route("/login/passkey/begin", post(passkey_login_begin))
        .route("/login/passkey/finish", post(passkey_login_finish))
        .route("/logout", post(logout))
        .route("/setup", post(setup))
        .route("/me", get(me))
        .route("/me/password", post(change_password))
        .route("/me/totp/begin", post(totp_begin))
        .route("/me/totp/confirm", post(totp_confirm))
        .route("/me/totp", delete(totp_remove))
        .route("/me/passkeys/begin", post(passkey_add_begin))
        .route("/me/passkeys/finish", post(passkey_add_finish))
        .route("/me/passkeys/{id}", delete(passkey_remove))
        .route("/me/recovery", post(new_recovery_codes))
        .route("/sessions/{id}", delete(end_session))
        .route("/admins", get(admins).post(add_admin))
        .route("/admins/{id}/{action}", post(admin_action))
        .route("/restrictions", get(restrictions).put(set_restrictions))
        .route("/clients", get(clients).put(set_client_mode))
        .route("/clients/allowed", axum::routing::post(allow_client))
        .route("/clients/allowed/{identity}", axum::routing::delete(disallow_client))
        .route("/audit", get(audit))
        .route("/overview", get(overview))
        .route("/series", get(series))
        .route("/places", get(places))
        .route("/activity", get(activity))
        .route("/pings", get(pings))
        .route("/online", get(online))
        .route("/games", get(games))
        .route("/labels", axum::routing::put(set_label))
        .route("/updates", get(updates))
        .route("/updates/{action}", post(update_action))
        .route("/servers/{id}", delete(remove_server))
        .route("/servers/{id}/purge-names", post(purge_names))
        .route("/servers/{id}/reboot", get(reboot_view).post(reboot_settings))
        .route("/bandwidth", get(bandwidth))
        .route("/players-report", get(players_report))
        .route("/allowances", axum::routing::put(set_allowance))
        .route("/alerts", get(alerts))
        .route("/alerts/webhook", axum::routing::put(set_webhook))
        .route("/alerts/test", post(test_webhook))
        .route("/alerts/reports", axum::routing::put(set_report_alerts))
        .route("/live", get(live::live))
        .merge(planning::routes())
        .merge(players::routes())
        .merge(beta::routes())
        .merge(reports::routes())
        .merge(support::routes())
        .merge(moderation::routes())
        .merge(sessions::routes())
        .merge(crashes::routes())
        .merge(matches::routes())
        .merge(inbox::routes())
        .merge(home::routes())
        .merge(recordings::routes())
        .merge(leaderboards::routes());
    Router::new()
        .route("/", get(page))
        .nest("/api", api)
        .fallback(asset)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
        .layer(axum::middleware::from_fn_with_state(Arc::clone(&c), bounded))
        .layer(axum::middleware::from_fn_with_state(Arc::clone(&c), guard))
        .with_state(c)
}

/// Every request: who it's from, whether they may be here at all, that a
/// change comes from this site, and the security headers.
async fn guard(State(c): State<Shared>, ConnectInfo(peer): ConnectInfo<SocketAddr>, mut req: Request, next: Next) -> Response {
    let config = cfg(&c);
    let headers = req.headers();
    let header_text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().trim().to_string();
    let from_proxy = config.behind_proxy && peer.ip().is_loopback();
    let ip = if from_proxy {
        header_text("x-admin-client-ip").parse().unwrap_or(peer.ip())
    } else {
        peer.ip()
    };
    let mut country = if from_proxy { header_text("x-admin-country").to_uppercase() } else { String::new() };
    // Cloudflare's "XX" (unknown) and "T1" (Tor) aren't countries, and stay what they are:
    // looked up again, an exit node's address could pass a country rule.
    if country.len() != 2 {
        country = c.geo.get().and_then(|g| g.lookup(ip)).map(|p| p.country).unwrap_or_default();
    }
    let client = Client {
        ip,
        country,
        user_agent: header_text("user-agent").chars().take(200).collect(),
    };
    let restrictions = c.restrictions().await.unwrap_or_default();
    if !restrictions.allows(client.ip, &client.country) {
        tracing::warn!("admin: refused {} ({}) by the sign-in restrictions", client.ip, client.country);
        return secure_headers(fail(StatusCode::FORBIDDEN, "The admin UI isn't available from here."));
    }
    // Changes only from this site's own pages: a custom header (other sites can't send it
    // without a preflight this never answers) and, when the browser says, the origin.
    if req.method() != Method::GET && req.method() != Method::HEAD {
        let origin_ok = headers.get(header::ORIGIN).is_none_or(|o| o.to_str().ok() == Some(config.origin.as_str()));
        if !origin_ok || headers.get("x-fes-admin").is_none() {
            return secure_headers(fail(StatusCode::FORBIDDEN, "requests come from the admin UI's own pages"));
        }
    }
    req.extensions_mut().insert(client);
    secure_headers(next.run(req).await)
}

fn secure_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    for (name, value) in [
        (
            "content-security-policy",
            // Style attributes in the pages' markup (a legend's colour, a row's spacing) are
            // allowed; style elements and scripts only from the UI's own files.
            "default-src 'none'; script-src 'self'; style-src 'self'; style-src-attr 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("permissions-policy", "camera=(), microphone=(), geolocation=(), publickey-credentials-get=(self), publickey-credentials-create=(self)"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        // Browsers ignore it over plain HTTP (only localhost may be), and keep to HTTPS after.
        ("strict-transport-security", "max-age=31536000"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    // no-transform: Cloudflare in front leaves the pages as they are. Otherwise it injects
    // scripts of its own (Web Analytics, bot detection), which the policy above blocks, with
    // errors in the console.
    if !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store, no-transform"));
    }
    resp
}

/// The admin UI's files: the Vue app built in `coordinator/admin-ui` (see build.rs).
mod ui {
    include!(concat!(env!("OUT_DIR"), "/admin_ui.rs"));
}

/// The paths of the embedded UI's files (for tests).
#[cfg(test)]
pub(crate) fn ui_asset_paths() -> Vec<&'static str> {
    ui::FILES.iter().map(|(p, _, _)| *p).collect()
}

fn ui_file(path: &str) -> Option<(&'static [u8], &'static str)> {
    ui::FILES.iter().find(|(p, _, _)| *p == path).map(|(_, body, kind)| (*body, *kind))
}

async fn page() -> Response {
    match ui_file("/index.html") {
        Some((body, kind)) => ([(header::CONTENT_TYPE, kind)], body).into_response(),
        None => fail(StatusCode::NOT_FOUND, "not found"),
    }
}

async fn asset(req: Request<Body>) -> Response {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return fail(StatusCode::NOT_FOUND, "not found");
    }
    let path = req.uri().path();
    let Some((body, kind)) = ui_file(path).filter(|_| path != "/index.html") else {
        return fail(StatusCode::NOT_FOUND, "not found");
    };
    let mut resp = ([(header::CONTENT_TYPE, kind)], body).into_response();
    // Built files carry their content's hash in the name: they never change.
    if path.starts_with("/assets/") {
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
    }
    resp
}

// Sessions.

impl Coordinator {
    pub async fn restrictions(&self) -> sqlx::Result<auth::Restrictions> {
        let text: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'restrictions'")
            .fetch_optional(&self.pool)
            .await?;
        Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default())
    }

    pub async fn save_restrictions(&self, r: &auth::Restrictions) -> sqlx::Result<()> {
        sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES ('restrictions', ?)")
            .bind(serde_json::to_string(r).unwrap_or_default())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn setting(&self, key: &str) -> sqlx::Result<Option<String>> {
        sqlx::query_scalar("SELECT value FROM settings WHERE key = ?").bind(key).fetch_optional(&self.pool).await
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> sqlx::Result<()> {
        sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn audit(&self, admin: &str, client: Option<&Client>, event: &str, detail: &str) {
        let (ip, country) = client.map_or((String::from("console"), String::new()), |c| (c.ip.to_string(), c.country.clone()));
        let done = sqlx::query("INSERT INTO audit (at, admin, ip, country, event, detail) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(identity::now())
            .bind(admin)
            .bind(ip)
            .bind(country)
            .bind(event)
            .bind(detail)
            .execute(&self.pool)
            .await;
        match done {
            Ok(r) => self.publish(live::Event::Audit(json!({
                "id": r.last_insert_rowid(), "at": identity::now(), "admin": admin, "ip": client.map_or("console".to_string(), |c| c.ip.to_string()),
                "country": client.map(|c| c.country.clone()).unwrap_or_default(), "event": event, "detail": detail,
            }))),
            Err(e) => tracing::error!("admin: couldn't record {event}: {e}"),
        }
    }

    /// Clears an admin's password, second factors, sessions, setup links and failures: they
    /// can't sign in until they set up again with a new setup link.
    async fn clear_sign_in(&self, id: i64) -> sqlx::Result<()> {
        for sql in [
            "UPDATE admins SET password_hash = NULL, totp_secret = NULL, totp_pending = NULL, failures = 0, locked_until = 0, code_failures = 0, code_locked_until = 0, disabled = 0 WHERE id = ?",
            "DELETE FROM passkeys WHERE admin_id = ?",
            "DELETE FROM recovery_codes WHERE admin_id = ?",
            "DELETE FROM admin_sessions WHERE admin_id = ?",
            "DELETE FROM setup_tokens WHERE admin_id = ?",
            "DELETE FROM admin_sign_in_failures WHERE admin_id = ?",
        ] {
            sqlx::query(sql).bind(id).execute(&self.pool).await?;
        }
        Ok(())
    }

    /// Adds an owner (the console's `admin add`: the server's operator owns it) or, with
    /// `reset`, clears an existing admin's password, second factors and sessions, keeping
    /// their role; answers a one-time setup link.
    pub async fn admin_setup_link(&self, username: &str, reset: bool) -> Result<String, String> {
        self.setup_link(username, reset, "owner").await
    }

    /// [`Self::admin_setup_link`], adding a new admin with `role`.
    async fn setup_link(&self, username: &str, reset: bool, role: &str) -> Result<String, String> {
        if !ROLES.contains(&role) {
            return Err("the role is owner or admin".into());
        }
        let username = username.trim();
        if !(2..=32).contains(&username.len()) || !username.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) {
            return Err("admin names are 2 to 32 letters, digits, _ - and .".into());
        }
        let now = identity::now();
        let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM admins WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let id = match (existing, reset) {
            (Some(_), false) => return Err(format!("{username} is an admin already; reset them to send a new setup link")),
            (None, true) => return Err(format!("{username} isn't an admin")),
            (Some(id), true) => {
                self.clear_sign_in(id).await.map_err(|e| e.to_string())?;
                id
            }
            (None, false) => sqlx::query_scalar("INSERT INTO admins (username, created_at, role) VALUES (?, ?, ?) RETURNING id")
                .bind(username)
                .bind(now)
                .bind(role)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?,
        };
        let token = auth::random(20);
        sqlx::query("INSERT INTO setup_tokens (token_hash, admin_id, expires_at) VALUES (?, ?, ?)")
            .bind(auth::digest(&token))
            .bind(id)
            .bind(now + SETUP_FOR)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let origin = self.admin.get().map_or("https://<admin host>", |c| c.origin.as_str());
        Ok(format!("{origin}/#setup={token}"))
    }

    /// Admins, for `coordinator admin list`.
    pub async fn admin_list(&self) -> sqlx::Result<Vec<(String, String, bool, bool, i64)>> {
        sqlx::query_as("SELECT username, role, disabled, totp_secret IS NOT NULL, (SELECT COUNT(*) FROM passkeys p WHERE p.admin_id = admins.id) FROM admins ORDER BY username")
            .fetch_all(&self.pool)
            .await
    }

    /// Ends expired sessions, challenges and setup links. Run now and then.
    pub async fn sweep_admin(&self) -> sqlx::Result<()> {
        let now = identity::now();
        sqlx::query("DELETE FROM admin_sessions WHERE last_seen < ? OR created_at < ?")
            .bind(now - IDLE_FOR)
            .bind(now - SESSION_FOR)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM webauthn_challenges WHERE expires_at < ?").bind(now).execute(&self.pool).await?;
        sqlx::query("DELETE FROM setup_tokens WHERE expires_at < ?").bind(now).execute(&self.pool).await?;
        // An address's failures are forgotten a day after its last, once it no longer waits.
        sqlx::query("DELETE FROM admin_sign_in_failures WHERE locked_until < ?1 AND last_at < ?1 - 86400")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn new_session(&self, admin_id: i64, stage: &str, client: &Client, verified: bool, old: Option<&Session>) -> sqlx::Result<String> {
        if let Some(old) = old {
            sqlx::query("DELETE FROM admin_sessions WHERE token_hash = ?")
                .bind(&old.token_hash)
                .execute(&self.pool)
                .await?;
        }
        let token = auth::random(32);
        let now = identity::now();
        sqlx::query("INSERT INTO admin_sessions (token_hash, admin_id, stage, created_at, last_seen, verified_at, ip, country, user_agent) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(auth::digest(&token))
            .bind(admin_id)
            .bind(stage)
            .bind(now)
            .bind(now)
            .bind(if verified { now } else { 0 })
            .bind(client.ip.to_string())
            .bind(&client.country)
            .bind(&client.user_agent)
            .execute(&self.pool)
            .await?;
        if stage == "full" {
            sqlx::query("UPDATE admins SET last_login = ?, failures = 0, locked_until = 0 WHERE id = ?")
                .bind(now)
                .bind(admin_id)
                .execute(&self.pool)
                .await?;
            // This address's failures only: another's lock stays.
            sqlx::query("DELETE FROM admin_sign_in_failures WHERE admin_id = ? AND address = ?")
                .bind(admin_id)
                .bind(crate::limit_key(client.ip))
                .execute(&self.pool)
                .await?;
            // Wrong codes are forgotten only when the last came from here (the admin's own
            // slips); from elsewhere they stay, and fade a day after the last.
            sqlx::query("UPDATE admins SET code_failures = 0, code_locked_until = 0 WHERE id = ? AND code_failed_from = ?")
                .bind(admin_id)
                .bind(crate::limit_key(client.ip))
                .execute(&self.pool)
                .await?;
        }
        Ok(token)
    }

    /// The request's session, if it's still good; it was seen now (the idle time starts again).
    async fn session(&self, headers: &HeaderMap, client: &Client) -> sqlx::Result<Option<Session>> {
        self.session_seen(headers, client, true).await
    }

    /// The session as [`Self::session`] checks it, but not seen: the live connection checks
    /// its session now and then, and an open tab mustn't keep it from idling out.
    async fn session_unseen(&self, headers: &HeaderMap, client: &Client) -> sqlx::Result<Option<Session>> {
        self.session_seen(headers, client, false).await
    }

    async fn session_seen(&self, headers: &HeaderMap, client: &Client, seen: bool) -> sqlx::Result<Option<Session>> {
        let Some(token) = cookie(headers, cfg(self).cookie_name()) else { return Ok(None) };
        let row: Option<(String, i64, String, String, i64, i64, i64, String, i64, String)> = sqlx::query_as(
            "SELECT s.token_hash, s.admin_id, a.username, s.stage, s.verified_at, s.created_at, s.last_seen, s.country, a.disabled, a.role
               FROM admin_sessions s JOIN admins a ON a.id = s.admin_id WHERE s.token_hash = ?",
        )
        .bind(auth::digest(&token))
        .fetch_optional(&self.pool)
        .await?;
        let Some((token_hash, admin_id, username, stage, verified_at, created_at, last_seen, country, disabled, role)) = row else {
            return Ok(None);
        };
        let now = identity::now();
        // Expired, a disabled admin, or the session moved to another country: it's over.
        if now - last_seen > IDLE_FOR || now - created_at > SESSION_FOR || disabled != 0 || (!country.is_empty() && country != client.country) {
            sqlx::query("DELETE FROM admin_sessions WHERE token_hash = ?").bind(&token_hash).execute(&self.pool).await?;
            return Ok(None);
        }
        if seen {
            sqlx::query("UPDATE admin_sessions SET last_seen = ? WHERE token_hash = ?")
                .bind(now)
                .bind(&token_hash)
                .execute(&self.pool)
                .await?;
        }
        Ok(Some(Session {
            token_hash,
            admin_id,
            username,
            stage,
            verified_at,
            role,
        }))
    }

    /// A session fully signed in, else the answer to give.
    async fn full(&self, headers: &HeaderMap, client: &Client) -> Result<Session, Response> {
        match self.session(headers, client).await {
            Ok(Some(s)) if s.stage == "full" => {
                if !limits().1.check(&s.token_hash) {
                    return Err(fail(StatusCode::TOO_MANY_REQUESTS, "slow down"));
                }
                Ok(s)
            }
            Ok(_) => Err(fail(StatusCode::UNAUTHORIZED, "sign in first")),
            Err(e) => Err(internal(e)),
        }
    }

    /// A full session with a second factor proved lately.
    async fn recent(&self, headers: &HeaderMap, client: &Client) -> Result<Session, Response> {
        let s = self.full(headers, client).await?;
        if identity::now() - s.verified_at > RECENT {
            return Err(answer(StatusCode::FORBIDDEN, json!({ "error": "confirm it's you first", "reverify": true })));
        }
        Ok(s)
    }

    /// A full session of an owner, with a second factor proved lately: managing the admins
    /// and the security settings. An admin is told it's for owners before being asked to
    /// confirm it's them.
    async fn owner_session(&self, headers: &HeaderMap, client: &Client) -> Result<Session, Response> {
        let s = self.full(headers, client).await?;
        if s.role != "owner" {
            return Err(answer(StatusCode::FORBIDDEN, json!({ "error": "only an owner can do that", "owner_only": true })));
        }
        if identity::now() - s.verified_at > RECENT {
            return Err(answer(StatusCode::FORBIDDEN, json!({ "error": "confirm it's you first", "reverify": true })));
        }
        Ok(s)
    }

    /// The second factors an admin has: (TOTP, passkeys, recovery codes left).
    async fn factors(&self, admin_id: i64) -> sqlx::Result<(bool, i64, i64)> {
        sqlx::query_as(
            "SELECT totp_secret IS NOT NULL,
                    (SELECT COUNT(*) FROM passkeys WHERE admin_id = ?1),
                    (SELECT COUNT(*) FROM recovery_codes WHERE admin_id = ?1 AND used_at IS NULL)
               FROM admins WHERE id = ?1",
        )
        .bind(admin_id)
        .fetch_one(&self.pool)
        .await
    }

    /// One more try at a code (TOTP or recovery) on this session: refused past [`TOTP_TRIES`]
    /// (the session ends), and refused while the account's codes wait after wrong ones from
    /// anywhere (each new sign-in had its own few tries, so a password could open many); while
    /// signing in, refused too while the account waits after failed sign-ins (a correct code
    /// used to get through the lock, and clear it).
    async fn code_try(&self, s: &Session, client: &Client) -> Result<(), Response> {
        // Past the password, the account is known: the wait can be said.
        let codes_wait: i64 = sqlx::query_scalar("SELECT code_locked_until FROM admins WHERE id = ?")
            .bind(s.admin_id)
            .fetch_one(&self.pool)
            .await
            .map_err(internal)?;
        if identity::now() < codes_wait || (s.stage != "full" && self.sign_in_waits(s.admin_id, client).await.map_err(internal)?) {
            return Err(fail(StatusCode::TOO_MANY_REQUESTS, "too many failed sign-ins; this account waits a while"));
        }
        let tries: i64 = sqlx::query_scalar("UPDATE admin_sessions SET totp_tries = totp_tries + 1 WHERE token_hash = ? RETURNING totp_tries")
            .bind(&s.token_hash)
            .fetch_one(&self.pool)
            .await
            .unwrap_or(TOTP_TRIES + 1);
        if tries > TOTP_TRIES {
            let _ = sqlx::query("DELETE FROM admin_sessions WHERE token_hash = ?").bind(&s.token_hash).execute(&self.pool).await;
            return Err(without_cookie(self, fail(StatusCode::UNAUTHORIZED, "too many wrong codes; sign in again")));
        }
        Ok(())
    }

    /// Whether `admin_id` waits after failed sign-ins, for this client's address or for
    /// everyone (the backstop).
    async fn sign_in_waits(&self, admin_id: i64, client: &Client) -> sqlx::Result<bool> {
        let until: i64 = sqlx::query_scalar(
            "SELECT MAX(a.locked_until, COALESCE((SELECT f.locked_until FROM admin_sign_in_failures f WHERE f.admin_id = a.id AND f.address = ?), 0))
               FROM admins a WHERE a.id = ?",
        )
        .bind(crate::limit_key(client.ip))
        .bind(admin_id)
        .fetch_optional(&self.pool)
        .await?
        .unwrap_or(0);
        Ok(identity::now() < until)
    }

    /// A failed sign-in for `admin_id`: after a few from one address, that address waits (15
    /// minutes, doubling with each failure after, at most a day); after many from everywhere,
    /// the account does.
    async fn failed(&self, admin_id: i64, username: &str, client: &Client, what: &str) {
        let now = identity::now();
        let wait = |failures: i64, threshold: i64| ((15 * 60_i64) << (failures - threshold).min(6)).min(86_400);
        let address = crate::limit_key(client.ip);
        let here: i64 = sqlx::query_scalar(
            "INSERT INTO admin_sign_in_failures (admin_id, address, failures, last_at) VALUES (?1, ?2, 1, ?3)
             ON CONFLICT (admin_id, address) DO UPDATE SET failures = failures + 1, last_at = ?3 RETURNING failures",
        )
        .bind(admin_id)
        .bind(&address)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);
        if here >= FAILURES_BEFORE_LOCK {
            let wait = wait(here, FAILURES_BEFORE_LOCK);
            let _ = sqlx::query("UPDATE admin_sign_in_failures SET locked_until = ? WHERE admin_id = ? AND address = ?")
                .bind(now + wait)
                .bind(admin_id)
                .bind(&address)
                .execute(&self.pool)
                .await;
            self.audit(
                username,
                Some(client),
                "sign-in locked for an address",
                &format!("{here} failed sign-ins from {address}; it waits {} minutes", wait / 60),
            )
            .await;
        }
        let everywhere: i64 = sqlx::query_scalar("UPDATE admins SET failures = failures + 1 WHERE id = ? RETURNING failures")
            .bind(admin_id)
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);
        if everywhere >= FAILURES_BEFORE_ACCOUNT_LOCK {
            let wait = wait(everywhere, FAILURES_BEFORE_ACCOUNT_LOCK);
            let _ = sqlx::query("UPDATE admins SET locked_until = ? WHERE id = ?")
                .bind(now + wait)
                .bind(admin_id)
                .execute(&self.pool)
                .await;
            self.audit(
                username,
                Some(client),
                "account locked",
                &format!("{everywhere} failed sign-ins from everywhere; waits {} minutes", wait / 60),
            )
            .await;
        }
        self.audit(username, Some(client), "sign-in failed", what).await;
    }

    /// A wrong second-factor code (TOTP or recovery) for `admin_id`, from anywhere: after
    /// [`CODE_FAILURES_BEFORE_LOCK`] within a day, the account's codes wait (15 minutes,
    /// doubling with each after, at most a day). Only someone with the password (or a session)
    /// gets this far, so a stranger can't use it to lock an admin out.
    async fn failed_code(&self, admin_id: i64, username: &str, client: &Client, what: &str) {
        let now = identity::now();
        let failures: i64 = sqlx::query_scalar(
            "UPDATE admins SET code_failures = CASE WHEN code_failed_at < ?1 - 86400 THEN 1 ELSE code_failures + 1 END,
                    code_failed_at = ?1, code_failed_from = ?2
              WHERE id = ?3 RETURNING code_failures",
        )
        .bind(now)
        .bind(crate::limit_key(client.ip))
        .bind(admin_id)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);
        if failures >= CODE_FAILURES_BEFORE_LOCK {
            let wait = ((15 * 60_i64) << (failures - CODE_FAILURES_BEFORE_LOCK).min(6)).min(86_400);
            let _ = sqlx::query("UPDATE admins SET code_locked_until = ? WHERE id = ?")
                .bind(now + wait)
                .bind(admin_id)
                .execute(&self.pool)
                .await;
            self.audit(
                username,
                Some(client),
                "account locked",
                &format!("{failures} wrong codes; codes wait {} minutes", wait / 60),
            )
            .await;
        }
        self.audit(username, Some(client), "sign-in failed", what).await;
    }

    /// Issues recovery codes (replacing any), and answers them.
    async fn issue_recovery_codes(&self, admin_id: i64) -> sqlx::Result<Vec<String>> {
        sqlx::query("DELETE FROM recovery_codes WHERE admin_id = ?").bind(admin_id).execute(&self.pool).await?;
        let codes = auth::recovery_codes();
        for code in &codes {
            sqlx::query("INSERT INTO recovery_codes (admin_id, code_hash) VALUES (?, ?)")
                .bind(admin_id)
                .bind(auth::digest(code))
                .execute(&self.pool)
                .await?;
        }
        Ok(codes)
    }

    async fn new_challenge(&self, admin_id: Option<i64>, kind: &str) -> sqlx::Result<(String, String)> {
        let id = auth::random(10);
        let mut bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
        let challenge = webauthn::b64url(&bytes);
        sqlx::query("INSERT INTO webauthn_challenges (id, admin_id, kind, challenge, expires_at) VALUES (?, ?, ?, ?, ?)")
            .bind(&id)
            .bind(admin_id)
            .bind(kind)
            .bind(&challenge)
            .bind(identity::now() + CHALLENGE_FOR)
            .execute(&self.pool)
            .await?;
        Ok((id, challenge))
    }

    /// Takes a challenge (each works once): its admin and value.
    async fn take_challenge(&self, id: &str, kind: &str) -> sqlx::Result<Option<(Option<i64>, String)>> {
        sqlx::query_as("DELETE FROM webauthn_challenges WHERE id = ? AND kind = ? AND expires_at >= ? RETURNING admin_id, challenge")
            .bind(id)
            .bind(kind)
            .bind(identity::now())
            .fetch_optional(&self.pool)
            .await
    }
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

fn with_cookie(c: &Coordinator, token: &str, mut resp: Response) -> Response {
    let config = cfg(c);
    let secure = if config.secure() { "; Secure" } else { "" };
    let value = format!("{}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={SESSION_FOR}{secure}", config.cookie_name());
    if let Ok(v) = HeaderValue::from_str(&value) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

fn without_cookie(c: &Coordinator, mut resp: Response) -> Response {
    let config = cfg(c);
    let secure = if config.secure() { "; Secure" } else { "" };
    if let Ok(v) = HeaderValue::from_str(&format!("{}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{secure}", config.cookie_name())) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

// Signing in.

async fn session_info(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    match c.session(&headers, &client).await {
        Ok(Some(s)) => {
            let (totp, passkeys, recovery) = match c.factors(s.admin_id).await {
                Ok(f) => f,
                Err(e) => return internal(e),
            };
            ok(json!({
                "stage": s.stage, "username": s.username, "role": s.role, "totp": totp, "passkeys": passkeys, "recovery_left": recovery,
                "verified_recently": identity::now() - s.verified_at <= RECENT,
                "you": { "ip": client.ip.to_string(), "country": client.country },
            }))
        }
        Ok(None) => answer(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "not signed in", "you": { "ip": client.ip.to_string(), "country": client.country } }),
        ),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

async fn login(State(c): State<Shared>, Extension(client): Extension<Client>, Json(req): Json<LoginRequest>) -> Response {
    if let Err(r) = password_try(&client) {
        return r;
    }
    // Anyone can try a name, and failures are kept 400 days: only as much of it as a name can
    // be (admins' names are at most 32 characters).
    let username: String = req.username.trim().chars().filter(|c| !c.is_control()).take(40).collect();
    let row: Option<(i64, Option<String>, i64)> = match sqlx::query_as("SELECT id, password_hash, disabled FROM admins WHERE username = ?")
        .bind(&username)
        .fetch_optional(&c.pool)
        .await
    {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let refused = || fail(StatusCode::UNAUTHORIZED, "wrong name or password");
    let Some((id, hash, disabled)) = row else {
        // As slow as a real check, so names can't be told from timing, and busy as a real
        // one would be, so they can't be told from that either.
        if auth::check_password_off(&req.password, DUMMY_HASH).await.is_none() {
            return busy();
        }
        c.audit(&username, Some(&client), "sign-in failed", "no such admin").await;
        return refused();
    };
    let waits = match c.sign_in_waits(id, &client).await {
        Ok(w) => w,
        Err(e) => return internal(e),
    };
    // An admin still setting up has no password yet: checked against a hash all the same, or
    // their answer came back many times faster and told their name.
    let valid = match auth::check_password_off(&req.password, hash.as_deref().unwrap_or(DUMMY_HASH)).await {
        Some(valid) => valid && hash.is_some(),
        None => return busy(),
    };
    // Waiting after failed sign-ins: answered as a wrong password (a different answer told
    // that the name is an admin's, and the lock could be seen), the right one included. The
    // audit log says why.
    if waits {
        c.audit(&username, Some(&client), "sign-in refused", "waits after failed sign-ins").await;
        return refused();
    }
    if !valid || disabled != 0 {
        c.failed(id, &username, &client, "password").await;
        return refused();
    }
    let (totp, passkeys, _) = match c.factors(id).await {
        Ok(f) => f,
        Err(e) => return internal(e),
    };
    let stage = if totp || passkeys > 0 { "password" } else { "enroll" };
    // One sign-in under way at a time: each has its few tries at a code, and many at once
    // (all opened with the password) were many more.
    if let Err(e) = sqlx::query("DELETE FROM admin_sessions WHERE admin_id = ? AND stage IN ('password', 'enroll')")
        .bind(id)
        .execute(&c.pool)
        .await
    {
        return internal(e);
    }
    match c.new_session(id, stage, &client, false, None).await {
        Ok(token) => with_cookie(&c, &token, ok(json!({ "stage": stage, "totp": totp, "passkeys": passkeys }))),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct CodeRequest {
    code: String,
}

/// A TOTP code: finishes a sign-in, or confirms it's still the admin.
async fn login_totp(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<CodeRequest>) -> Response {
    if !limits().0.check(&crate::limit_key(client.ip)) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many attempts; wait a minute");
    }
    let s = match c.session(&headers, &client).await {
        Ok(Some(s)) if s.stage == "password" || s.stage == "full" => s,
        Ok(_) => return fail(StatusCode::UNAUTHORIZED, "sign in with your password first"),
        Err(e) => return internal(e),
    };
    if let Err(r) = c.code_try(&s, &client).await {
        return r;
    }
    let row: Option<(Option<String>, i64)> = sqlx::query_as("SELECT totp_secret, totp_last_step FROM admins WHERE id = ?")
        .bind(s.admin_id)
        .fetch_optional(&c.pool)
        .await
        .unwrap_or(None);
    let step = row
        .as_ref()
        .and_then(|(secret, last)| auth::totp_check(secret.as_deref()?, &req.code, identity::now(), *last));
    let Some(step) = step else {
        c.failed_code(s.admin_id, &s.username, &client, "TOTP code").await;
        return fail(StatusCode::UNAUTHORIZED, "that code isn't right");
    };
    // The code is taken only if no other request took it (or a later one) meanwhile: two
    // sent at once both read the last step before either wrote it, and both passed.
    let taken = sqlx::query("UPDATE admins SET totp_last_step = ?1 WHERE id = ?2 AND totp_last_step < ?1")
        .bind(step)
        .bind(s.admin_id)
        .execute(&c.pool)
        .await;
    match taken {
        Ok(r) if r.rows_affected() == 1 => second_factor_done(&c, &s, &client, "TOTP").await,
        Ok(_) => {
            c.failed_code(s.admin_id, &s.username, &client, "TOTP code used already").await;
            fail(StatusCode::UNAUTHORIZED, "that code isn't right")
        }
        Err(e) => internal(e),
    }
}

async fn login_recovery(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<CodeRequest>) -> Response {
    if !limits().0.check(&crate::limit_key(client.ip)) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many attempts; wait a minute");
    }
    let s = match c.session(&headers, &client).await {
        Ok(Some(s)) if s.stage == "password" => s,
        Ok(_) => return fail(StatusCode::UNAUTHORIZED, "sign in with your password first"),
        Err(e) => return internal(e),
    };
    if let Err(r) = c.code_try(&s, &client).await {
        return r;
    }
    let used = sqlx::query("UPDATE recovery_codes SET used_at = ? WHERE admin_id = ? AND code_hash = ? AND used_at IS NULL")
        .bind(identity::now())
        .bind(s.admin_id)
        .bind(auth::digest(&auth::normalise_code(&req.code)))
        .execute(&c.pool)
        .await;
    match used {
        Ok(r) if r.rows_affected() == 1 => second_factor_done(&c, &s, &client, "a recovery code").await,
        Ok(_) => {
            c.failed_code(s.admin_id, &s.username, &client, "recovery code").await;
            fail(StatusCode::UNAUTHORIZED, "that recovery code isn't right, or was used")
        }
        Err(e) => internal(e),
    }
}

/// A second factor proved: a full session (a new token), or a re-verified one.
async fn second_factor_done(c: &Coordinator, s: &Session, client: &Client, how: &str) -> Response {
    if s.stage == "full" {
        let _ = sqlx::query("UPDATE admin_sessions SET verified_at = ?, totp_tries = 0 WHERE token_hash = ?")
            .bind(identity::now())
            .bind(&s.token_hash)
            .execute(&c.pool)
            .await;
        return ok(json!({ "stage": "full" }));
    }
    match c.new_session(s.admin_id, "full", client, true, Some(s)).await {
        Ok(token) => {
            c.audit(&s.username, Some(client), "signed in", how).await;
            with_cookie(c, &token, ok(json!({ "stage": "full" })))
        }
        Err(e) => internal(e),
    }
}

async fn passkey_login_begin(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if !limits().0.check(&crate::limit_key(client.ip)) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many attempts; wait a minute");
    }
    // After a password (or to confirm it's them), the admin's own passkeys; else any (discoverable).
    let session = c.session(&headers, &client).await.ok().flatten();
    let admin_id = session.as_ref().map(|s| s.admin_id);
    let allow: Vec<Value> = match admin_id {
        Some(id) => sqlx::query_scalar::<_, String>("SELECT id FROM passkeys WHERE admin_id = ?")
            .bind(id)
            .fetch_all(&c.pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|id| json!({ "type": "public-key", "id": id }))
            .collect(),
        None => vec![],
    };
    // Anyone may ask for a challenge, and each is a row for five minutes: so many at once
    // from nobody signed in are refused (an admin part-way through signing in still gets one).
    if admin_id.is_none() {
        let open: i64 = match sqlx::query_scalar("SELECT COUNT(*) FROM webauthn_challenges WHERE admin_id IS NULL AND expires_at >= ?")
            .bind(identity::now())
            .fetch_one(&c.pool)
            .await
        {
            Ok(n) => n,
            Err(e) => return internal(e),
        };
        if open >= OPEN_CHALLENGES {
            return busy();
        }
    }
    match c.new_challenge(admin_id, "login").await {
        Ok((id, challenge)) => ok(json!({
            "challenge_id": id,
            "options": { "challenge": challenge, "rpId": cfg(&c).rp_id, "timeout": 120_000, "userVerification": "required", "allowCredentials": allow }
        })),
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct PasskeyFinish {
    challenge_id: String,
    credential: Value,
    #[serde(default)]
    name: String,
}

async fn passkey_login_finish(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<PasskeyFinish>) -> Response {
    if !limits().0.check(&crate::limit_key(client.ip)) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many attempts; wait a minute");
    }
    let Ok(Some((for_admin, challenge))) = c.take_challenge(&req.challenge_id, "login").await else {
        return fail(StatusCode::BAD_REQUEST, "that sign-in expired; try again");
    };
    let cred_id = req.credential["id"].as_str().unwrap_or_default().to_string();
    let row: Option<(i64, i64, Vec<u8>, i64, String, i64)> =
        sqlx::query_as("SELECT p.admin_id, p.alg, p.public_key, p.sign_count, a.username, a.disabled FROM passkeys p JOIN admins a ON a.id = p.admin_id WHERE p.id = ?")
            .bind(&cred_id)
            .fetch_optional(&c.pool)
            .await
            .unwrap_or(None);
    let Some((admin_id, alg, public_key, sign_count, username, disabled)) = row else {
        c.audit("", Some(&client), "sign-in failed", "unknown passkey").await;
        return fail(StatusCode::UNAUTHORIZED, "this passkey isn't registered here");
    };
    // The lock after wrong passwords doesn't stop a passkey: anyone who knows an admin's name
    // could keep it locked, and a passkey can't be guessed.
    if for_admin.is_some_and(|a| a != admin_id) || disabled != 0 {
        return fail(StatusCode::UNAUTHORIZED, "this passkey can't sign in now");
    }
    if webauthn::user_handle(&req.credential).is_some_and(|h| h != admin_id.to_string().into_bytes()) {
        return fail(StatusCode::UNAUTHORIZED, "this passkey belongs to someone else");
    }
    let stored = webauthn::Credential {
        id: cred_id.clone(),
        alg,
        public_key,
        sign_count: u32::try_from(sign_count).unwrap_or(0),
    };
    match webauthn::authenticate(&req.credential, &stored, &challenge, &cfg(&c).site()) {
        Ok(count) => {
            let _ = sqlx::query("UPDATE passkeys SET sign_count = ?, last_used = ? WHERE id = ?")
                .bind(i64::from(count))
                .bind(identity::now())
                .bind(&cred_id)
                .execute(&c.pool)
                .await;
            let session = c.session(&headers, &client).await.ok().flatten().filter(|s| s.admin_id == admin_id);
            match session {
                Some(s) => second_factor_done(&c, &s, &client, "a passkey").await,
                None => match c.new_session(admin_id, "full", &client, true, None).await {
                    Ok(token) => {
                        c.audit(&username, Some(&client), "signed in", "a passkey").await;
                        with_cookie(&c, &token, ok(json!({ "stage": "full" })))
                    }
                    Err(e) => internal(e),
                },
            }
        }
        Err(why) => {
            c.failed(admin_id, &username, &client, &format!("passkey: {why}")).await;
            fail(StatusCode::UNAUTHORIZED, &format!("the passkey didn't check out: {why}"))
        }
    }
}

async fn logout(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Ok(Some(s)) = c.session(&headers, &client).await {
        let _ = sqlx::query("DELETE FROM admin_sessions WHERE token_hash = ?").bind(&s.token_hash).execute(&c.pool).await;
        c.audit(&s.username, Some(&client), "signed out", "").await;
    }
    without_cookie(&c, ok(json!({})))
}

#[derive(Deserialize)]
struct SetupRequest {
    token: String,
    password: String,
}

/// A hash of nothing in particular: checked against where there's no password to check, so
/// the time taken doesn't tell.
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$k8xR2o1fpLwqgMB0ZDzR2X0Hr7nCMuq1H1IMpJzSo4o";

/// A setup link: the admin chooses a password, then must add a second factor.
async fn setup(State(c): State<Shared>, Extension(client): Extension<Client>, Json(req): Json<SetupRequest>) -> Response {
    if let Err(r) = password_try(&client) {
        return r;
    }
    let row: Option<(i64, String, i64)> =
        sqlx::query_as("DELETE FROM setup_tokens WHERE token_hash = ? AND expires_at >= ? RETURNING admin_id, (SELECT username FROM admins WHERE id = admin_id), expires_at")
            .bind(auth::digest(&req.token))
            .bind(identity::now())
            .fetch_optional(&c.pool)
            .await
            .unwrap_or(None);
    let Some((admin_id, username, expires_at)) = row else {
        return fail(StatusCode::UNAUTHORIZED, "this setup link expired or was used; ask for a new one");
    };
    if let Some(why) = auth::weak_password(&req.password, &username) {
        // The link stays usable for another try, until it expires as it would have (each
        // try used to give it another hour, so a link could be kept alive for good).
        let _ = sqlx::query("INSERT INTO setup_tokens (token_hash, admin_id, expires_at) VALUES (?, ?, ?)")
            .bind(auth::digest(&req.token))
            .bind(admin_id)
            .bind(expires_at)
            .execute(&c.pool)
            .await;
        return fail(StatusCode::BAD_REQUEST, why);
    }
    let hash = match auth::hash_password_off(&req.password).await {
        Ok(h) => h,
        Err(e) => {
            // The link stays usable for another try (as for a weak password).
            let _ = sqlx::query("INSERT INTO setup_tokens (token_hash, admin_id, expires_at) VALUES (?, ?, ?)")
                .bind(auth::digest(&req.token))
                .bind(admin_id)
                .bind(expires_at)
                .execute(&c.pool)
                .await;
            return if e == "busy" { busy() } else { internal(e) };
        }
    };
    if let Err(e) = sqlx::query("UPDATE admins SET password_hash = ? WHERE id = ?")
        .bind(hash)
        .bind(admin_id)
        .execute(&c.pool)
        .await
    {
        return internal(e);
    }
    c.audit(&username, Some(&client), "set up their account", "").await;
    match c.new_session(admin_id, "enroll", &client, false, None).await {
        Ok(token) => with_cookie(&c, &token, ok(json!({ "stage": "enroll", "username": username }))),
        Err(e) => internal(e),
    }
}

// The admin's own account.

/// A session that may change the admin's own second factors: one adding its
/// first (enrolling), or a full one.
async fn own(c: &Coordinator, headers: &HeaderMap, client: &Client) -> Result<Session, Response> {
    match c.session(headers, client).await {
        Ok(Some(s)) if s.stage == "full" || s.stage == "enroll" => Ok(s),
        Ok(_) => Err(fail(StatusCode::UNAUTHORIZED, "sign in first")),
        Err(e) => Err(internal(e)),
    }
}

async fn me(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let passkeys: Vec<(String, String, i64, Option<i64>)> = sqlx::query_as("SELECT id, name, created_at, last_used FROM passkeys WHERE admin_id = ? ORDER BY created_at")
        .bind(s.admin_id)
        .fetch_all(&c.pool)
        .await
        .unwrap_or_default();
    let sessions: Vec<(String, String, i64, i64, String, String, String)> =
        sqlx::query_as("SELECT token_hash, stage, created_at, last_seen, ip, country, user_agent FROM admin_sessions WHERE admin_id = ? ORDER BY last_seen DESC")
            .bind(s.admin_id)
            .fetch_all(&c.pool)
            .await
            .unwrap_or_default();
    let (totp, _, recovery) = c.factors(s.admin_id).await.unwrap_or_default();
    ok(json!({
        "username": s.username,
        // The Roadmap page is only for the coordinator that keeps it.
        "roadmap": c.has_roadmap(),
        "totp": totp,
        "recovery_left": recovery,
        "passkeys": passkeys.into_iter().map(|(id, name, created, used)| json!({ "id": id, "name": name, "created_at": created, "last_used": used })).collect::<Vec<_>>(),
        "sessions": sessions.into_iter().map(|(hash, stage, created, seen, ip, country, ua)| json!({
            "id": &hash[..16], "current": hash == s.token_hash, "stage": stage, "created_at": created, "last_seen": seen, "ip": ip, "country": country, "user_agent": ua
        })).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct PasswordChange {
    current: String,
    new: String,
}

async fn change_password(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<PasswordChange>) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let hash: Option<String> = sqlx::query_scalar("SELECT password_hash FROM admins WHERE id = ?")
        .bind(s.admin_id)
        .fetch_one(&c.pool)
        .await
        .unwrap_or(None);
    let valid = match hash {
        Some(h) => match auth::check_password_off(&req.current, &h).await {
            Some(valid) => valid,
            None => return busy(),
        },
        None => false,
    };
    if !valid {
        c.failed(s.admin_id, &s.username, &client, "password change").await;
        return fail(StatusCode::UNAUTHORIZED, "your current password isn't right");
    }
    if let Some(why) = auth::weak_password(&req.new, &s.username) {
        return fail(StatusCode::BAD_REQUEST, why);
    }
    let hash = match auth::hash_password_off(&req.new).await {
        Ok(h) => h,
        Err(e) if e == "busy" => return busy(),
        Err(e) => return internal(e),
    };
    let _ = sqlx::query("UPDATE admins SET password_hash = ? WHERE id = ?")
        .bind(hash)
        .bind(s.admin_id)
        .execute(&c.pool)
        .await;
    // Other sessions end.
    let _ = sqlx::query("DELETE FROM admin_sessions WHERE admin_id = ? AND token_hash != ?")
        .bind(s.admin_id)
        .bind(&s.token_hash)
        .execute(&c.pool)
        .await;
    c.audit(&s.username, Some(&client), "changed their password", "").await;
    ok(json!({}))
}

async fn totp_begin(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    let s = match own(&c, &headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if s.stage == "full" && identity::now() - s.verified_at > RECENT {
        return answer(StatusCode::FORBIDDEN, json!({ "error": "confirm it's you first", "reverify": true }));
    }
    let secret = auth::random(20);
    let _ = sqlx::query("UPDATE admins SET totp_pending = ? WHERE id = ?")
        .bind(&secret)
        .bind(s.admin_id)
        .execute(&c.pool)
        .await;
    let issuer = format!("5th Echelon ({})", cfg(&c).rp_id);
    let uri = auth::totp_uri(&secret, &s.username, &issuer);
    ok(json!({ "secret": secret, "uri": uri, "qr": auth::qr_svg(&uri) }))
}

async fn totp_confirm(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<CodeRequest>) -> Response {
    let s = match own(&c, &headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let pending: Option<String> = sqlx::query_scalar("SELECT totp_pending FROM admins WHERE id = ?")
        .bind(s.admin_id)
        .fetch_one(&c.pool)
        .await
        .unwrap_or(None);
    let Some(step) = pending.as_deref().and_then(|p| auth::totp_check(p, &req.code, identity::now(), 0)) else {
        return fail(StatusCode::BAD_REQUEST, "that code isn't right; check the time on your phone");
    };
    let _ = sqlx::query("UPDATE admins SET totp_secret = totp_pending, totp_pending = NULL, totp_last_step = ? WHERE id = ?")
        .bind(step)
        .bind(s.admin_id)
        .execute(&c.pool)
        .await;
    c.audit(&s.username, Some(&client), "added an authenticator app", "").await;
    enrolled(&c, &s, &client).await
}

/// A second factor added: a session that was enrolling becomes full, with
/// recovery codes the first time.
async fn enrolled(c: &Coordinator, s: &Session, client: &Client) -> Response {
    let (_, _, recovery_left) = c.factors(s.admin_id).await.unwrap_or_default();
    let codes = if recovery_left == 0 {
        c.issue_recovery_codes(s.admin_id).await.unwrap_or_default()
    } else {
        vec![]
    };
    if s.stage == "enroll" {
        return match c.new_session(s.admin_id, "full", client, true, Some(s)).await {
            Ok(token) => with_cookie(c, &token, ok(json!({ "stage": "full", "recovery_codes": codes }))),
            Err(e) => internal(e),
        };
    }
    ok(json!({ "stage": "full", "recovery_codes": codes }))
}

async fn totp_remove(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (_, passkeys, _) = c.factors(s.admin_id).await.unwrap_or_default();
    if passkeys == 0 {
        return fail(StatusCode::BAD_REQUEST, "add a passkey first: an account always keeps a second factor");
    }
    let _ = sqlx::query("UPDATE admins SET totp_secret = NULL WHERE id = ?").bind(s.admin_id).execute(&c.pool).await;
    c.audit(&s.username, Some(&client), "removed their authenticator app", "").await;
    ok(json!({}))
}

async fn passkey_add_begin(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    let s = match own(&c, &headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if s.stage == "full" && identity::now() - s.verified_at > RECENT {
        return answer(StatusCode::FORBIDDEN, json!({ "error": "confirm it's you first", "reverify": true }));
    }
    let existing: Vec<String> = sqlx::query_scalar("SELECT id FROM passkeys WHERE admin_id = ?")
        .bind(s.admin_id)
        .fetch_all(&c.pool)
        .await
        .unwrap_or_default();
    let config = cfg(&c);
    match c.new_challenge(Some(s.admin_id), "register").await {
        Ok((id, challenge)) => ok(json!({
            "challenge_id": id,
            "options": {
                "challenge": challenge,
                "rp": { "id": config.rp_id, "name": "5th Echelon network admin" },
                "user": { "id": webauthn::b64url(s.admin_id.to_string().as_bytes()), "name": s.username, "displayName": s.username },
                "pubKeyCredParams": [
                    { "type": "public-key", "alg": webauthn::ES256 },
                    { "type": "public-key", "alg": webauthn::EDDSA },
                    { "type": "public-key", "alg": webauthn::RS256 },
                ],
                "timeout": 120_000,
                "attestation": "none",
                "authenticatorSelection": { "residentKey": "required", "requireResidentKey": true, "userVerification": "required" },
                "excludeCredentials": existing.into_iter().map(|id| json!({ "type": "public-key", "id": id })).collect::<Vec<_>>(),
            }
        })),
        Err(e) => internal(e),
    }
}

async fn passkey_add_finish(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<PasskeyFinish>) -> Response {
    let s = match own(&c, &headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(Some((Some(for_admin), challenge))) = c.take_challenge(&req.challenge_id, "register").await else {
        return fail(StatusCode::BAD_REQUEST, "that took too long; try again");
    };
    if for_admin != s.admin_id {
        return fail(StatusCode::BAD_REQUEST, "that passkey request was someone else's");
    }
    let cred = match webauthn::register(&req.credential, &challenge, &cfg(&c).site()) {
        Ok(cred) => cred,
        Err(why) => return fail(StatusCode::BAD_REQUEST, &format!("the passkey couldn't be added: {why}")),
    };
    let name: String = req.name.trim().chars().filter(|ch| !ch.is_control()).take(40).collect();
    let name = if name.is_empty() { String::from("Passkey") } else { name };
    let done = sqlx::query("INSERT INTO passkeys (id, admin_id, name, alg, public_key, sign_count, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(&cred.id)
        .bind(s.admin_id)
        .bind(&name)
        .bind(cred.alg)
        .bind(&cred.public_key)
        .bind(i64::from(cred.sign_count))
        .bind(identity::now())
        .execute(&c.pool)
        .await;
    if let Err(e) = done {
        return if e.as_database_error().is_some_and(|d| d.is_unique_violation()) {
            fail(StatusCode::CONFLICT, "that passkey is registered already")
        } else {
            internal(e)
        };
    }
    c.audit(&s.username, Some(&client), "added a passkey", &name).await;
    enrolled(&c, &s, &client).await
}

async fn passkey_remove(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (totp, passkeys, _) = c.factors(s.admin_id).await.unwrap_or_default();
    if !totp && passkeys <= 1 {
        return fail(
            StatusCode::BAD_REQUEST,
            "add an authenticator app or another passkey first: an account always keeps a second factor",
        );
    }
    let name: Option<String> = sqlx::query_scalar("DELETE FROM passkeys WHERE id = ? AND admin_id = ? RETURNING name")
        .bind(&id)
        .bind(s.admin_id)
        .fetch_optional(&c.pool)
        .await
        .unwrap_or(None);
    match name {
        Some(name) => {
            c.audit(&s.username, Some(&client), "removed a passkey", &name).await;
            ok(json!({}))
        }
        None => fail(StatusCode::NOT_FOUND, "no such passkey"),
    }
}

async fn new_recovery_codes(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.issue_recovery_codes(s.admin_id).await {
        Ok(codes) => {
            c.audit(&s.username, Some(&client), "made new recovery codes", "").await;
            ok(json!({ "recovery_codes": codes }))
        }
        Err(e) => internal(e),
    }
}

async fn end_session(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if id.len() != 16 {
        return fail(StatusCode::BAD_REQUEST, "not a session");
    }
    let _ = sqlx::query("DELETE FROM admin_sessions WHERE admin_id = ? AND substr(token_hash, 1, 16) = ?")
        .bind(s.admin_id)
        .bind(&id)
        .execute(&c.pool)
        .await;
    c.audit(&s.username, Some(&client), "ended a session", &id).await;
    ok(json!({}))
}

// Admins and restrictions.

async fn admins(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let rows: Vec<(i64, String, i64, Option<i64>, i64, bool, i64, bool, String)> = sqlx::query_as(
        "SELECT id, username, created_at, last_login, disabled, totp_secret IS NOT NULL,
                (SELECT COUNT(*) FROM passkeys p WHERE p.admin_id = admins.id), password_hash IS NOT NULL, role
           FROM admins ORDER BY username",
    )
    .fetch_all(&c.pool)
    .await
    .unwrap_or_default();
    ok(
        json!({ "admins": rows.into_iter().map(|(id, name, created, last, disabled, totp, passkeys, set_up, role)| json!({
        "id": id, "username": name, "created_at": created, "last_login": last, "disabled": disabled != 0, "totp": totp, "passkeys": passkeys, "set_up": set_up, "role": role
    })).collect::<Vec<_>>() }),
    )
}

#[derive(Deserialize)]
struct NewAdmin {
    username: String,
    /// `admin` unless the owner adding them says `owner`.
    #[serde(default)]
    role: Option<String>,
}

async fn add_admin(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<NewAdmin>) -> Response {
    let s = match c.owner_session(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let role = req.role.as_deref().unwrap_or("admin");
    match c.setup_link(&req.username, false, role).await {
        Ok(link) => {
            c.audit(&s.username, Some(&client), "added an admin", &format!("{} ({role})", req.username.trim())).await;
            ok(json!({ "link": link, "expires_in": SETUP_FOR, "role": role }))
        }
        Err(e) => fail(StatusCode::BAD_REQUEST, &e),
    }
}

/// The last enabled owner isn't demoted, disabled or removed, or nobody could manage the
/// admins: a condition on `admins` rows, in the same statement as the change, so two owners
/// demoting each other at once can't both pass.
const NOT_LAST_OWNER: &str = "(role != 'owner' OR disabled != 0 OR EXISTS (SELECT 1 FROM admins o WHERE o.role = 'owner' AND o.disabled = 0 AND o.id != admins.id))";

/// Runs a change to admin `id` that mustn't leave no owner: false when it was the last.
async fn unless_last_owner(c: &Coordinator, sql: &str, bind: Option<&str>, id: i64) -> sqlx::Result<bool> {
    let sql = format!("{sql} AND {NOT_LAST_OWNER}");
    let mut q = sqlx::query(&sql);
    if let Some(b) = bind {
        q = q.bind(b);
    }
    Ok(q.bind(id).execute(&c.pool).await?.rows_affected() > 0)
}

fn last_owner() -> Response {
    fail(StatusCode::BAD_REQUEST, "that's the last owner; make another admin an owner first")
}

async fn admin_action(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path((id, action)): Path<(i64, String)>) -> Response {
    let s = match c.owner_session(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(Some((username, role))) = sqlx::query_as::<_, (String, String)>("SELECT username, role FROM admins WHERE id = ?")
        .bind(id)
        .fetch_optional(&c.pool)
        .await
    else {
        return fail(StatusCode::NOT_FOUND, "no such admin");
    };
    // An owner may step down to admin themselves (while another owner remains); nothing else
    // is done to yourself here.
    if id == s.admin_id && action != "reset" && action != "make-admin" {
        return fail(StatusCode::BAD_REQUEST, "you can't do that to yourself");
    }
    let result = match action.as_str() {
        "disable" => {
            let others: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM admins WHERE disabled = 0 AND id != ?")
                .bind(id)
                .fetch_one(&c.pool)
                .await
                .unwrap_or(0);
            if others == 0 {
                return fail(StatusCode::BAD_REQUEST, "that's the last admin");
            }
            match unless_last_owner(&c, "UPDATE admins SET disabled = 1 WHERE id = ?", None, id).await {
                Ok(true) => {}
                Ok(false) => return last_owner(),
                Err(e) => return internal(e),
            }
            let _ = sqlx::query("DELETE FROM admin_sessions WHERE admin_id = ?").bind(id).execute(&c.pool).await;
            json!({})
        }
        "enable" => {
            let _ = sqlx::query("UPDATE admins SET disabled = 0, failures = 0, locked_until = 0, code_failures = 0, code_locked_until = 0 WHERE id = ?")
                .bind(id)
                .execute(&c.pool)
                .await;
            let _ = sqlx::query("DELETE FROM admin_sign_in_failures WHERE admin_id = ?").bind(id).execute(&c.pool).await;
            json!({})
        }
        // Another admin's sign-in is cleared (they're signed out, and can't sign in), but the
        // new setup link comes only from the server's console: handed to the admin resetting
        // them, it let any admin take over any other's account.
        "reset" if id != s.admin_id => match c.clear_sign_in(id).await {
            Ok(()) => json!({
                "message": format!(
                    "{username}'s sign-in is cleared and they're signed out. Their new setup link is made on the server's console: sudo bash install-server.sh --reset-admin {username}"
                ),
            }),
            Err(e) => return internal(e),
        },
        "reset" => return fail(StatusCode::BAD_REQUEST, "change your own sign-in under Your account"),
        "remove" => match unless_last_owner(&c, "DELETE FROM admins WHERE id = ?", None, id).await {
            Ok(true) => json!({}),
            Ok(false) => return last_owner(),
            Err(e) => return internal(e),
        },
        "make-owner" | "make-admin" => {
            let new = if action == "make-owner" { "owner" } else { "admin" };
            if role == new {
                return fail(StatusCode::BAD_REQUEST, &format!("{username} is an {new} already"));
            }
            match unless_last_owner(&c, "UPDATE admins SET role = ? WHERE id = ?", Some(new), id).await {
                Ok(true) => {}
                Ok(false) => return last_owner(),
                Err(e) => return internal(e),
            }
            c.audit(&s.username, Some(&client), "changed an admin's role", &format!("{username}: {role} to {new}"))
                .await;
            return ok(json!({ "role": new }));
        }
        _ => return fail(StatusCode::NOT_FOUND, "no such action"),
    };
    c.audit(&s.username, Some(&client), &format!("{action} admin"), &username).await;
    ok(result)
}

/// Which client builds the network's servers take (clients.rs): the mode, the release builds
/// recorded, and the identities allowed others.
async fn clients(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let (mode, builds, allowed) = match (c.client_mode().await, c.genuine_builds().await, c.allowed_clients().await) {
        (Ok(m), Ok(b), Ok(a)) => (m, b, a),
        (Err(e), ..) | (_, Err(e), _) | (.., Err(e)) => return internal(e),
    };
    // The names each allowed identity has on the servers, for the list.
    let mut names: Vec<Value> = Vec::with_capacity(allowed.len());
    for (identity, ..) in &allowed {
        let found: Vec<String> = sqlx::query_scalar("SELECT DISTINCT name FROM players WHERE identity = ? LIMIT 5")
            .bind(identity)
            .fetch_all(&c.pool)
            .await
            .unwrap_or_default();
        names.push(json!(found));
    }
    ok(json!({
        "mode": mode,
        "modes": crate::clients::MODES,
        "builds": builds.into_iter().map(|(version, asset, sha256)| json!({ "version": version, "asset": asset, "sha256": sha256 })).collect::<Vec<_>>(),
        "allowed": allowed.into_iter().zip(names).map(|((identity, note, by, at), names)| json!({ "identity": identity, "note": note, "added_by": by, "added_at": at, "names": names })).collect::<Vec<_>>(),
    }))
}

#[derive(serde::Deserialize)]
struct ClientModeRequest {
    mode: String,
}

async fn set_client_mode(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<ClientModeRequest>) -> Response {
    let s = match c.owner_session(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !crate::clients::MODES.contains(&req.mode.as_str()) {
        return fail(StatusCode::BAD_REQUEST, "the mode is off, report or enforce");
    }
    if let Err(e) = c.set_client_mode(&req.mode).await {
        return internal(e);
    }
    c.audit(&s.username, Some(&client), "set which client builds servers take", &req.mode).await;
    ok(json!({ "mode": req.mode }))
}

#[derive(serde::Deserialize)]
struct AllowClientRequest {
    identity: String,
    #[serde(default)]
    note: String,
}

async fn allow_client(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<AllowClientRequest>) -> Response {
    let s = match c.owner_session(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let identity = req.identity.trim();
    if !identity::is_global_id(identity) {
        return fail(StatusCode::BAD_REQUEST, "that isn't a player's identity");
    }
    let note: String = req.note.chars().filter(|ch| !ch.is_control()).take(200).collect();
    if let Err(e) = c.allow_client(identity, note.trim(), &s.username).await {
        return internal(e);
    }
    c.audit(
        &s.username,
        Some(&client),
        "allowed an identity other client builds",
        &format!("{identity} ({})", note.trim()),
    )
    .await;
    ok(json!({ "identity": identity }))
}

async fn disallow_client(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    axum::extract::Path(identity): axum::extract::Path<String>,
) -> Response {
    let s = match c.owner_session(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.disallow_client(&identity).await {
        Ok(true) => {
            c.audit(&s.username, Some(&client), "took an identity off the other-builds list", &identity).await;
            ok(json!({ "identity": identity }))
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "that identity isn't on the list"),
        Err(e) => internal(e),
    }
}

async fn restrictions(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    match c.restrictions().await {
        Ok(r) => ok(json!({ "networks": r.networks, "countries": r.countries, "you": { "ip": client.ip.to_string(), "country": client.country } })),
        Err(e) => internal(e),
    }
}

async fn set_restrictions(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<auth::Restrictions>) -> Response {
    let s = match c.owner_session(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let r = match req.normalised() {
        Ok(r) => r,
        Err(e) => return fail(StatusCode::BAD_REQUEST, &e),
    };
    // Never lock out the admin making the change.
    if !r.allows(client.ip, &client.country) {
        return fail(
            StatusCode::BAD_REQUEST,
            &format!(
                "those rules would lock you out (you're at {} in {}); include yourself",
                client.ip,
                if client.country.is_empty() { "an unknown country" } else { &client.country }
            ),
        );
    }
    if let Err(e) = c.save_restrictions(&r).await {
        return internal(e);
    }
    c.audit(
        &s.username,
        Some(&client),
        "changed the sign-in restrictions",
        &format!("networks {:?}, countries {:?}", r.networks, r.countries),
    )
    .await;
    ok(json!({ "networks": r.networks, "countries": r.countries }))
}

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    before: Option<i64>,
}

async fn audit(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(page): Query<Page>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let rows: Vec<(i64, i64, String, String, String, String, String)> =
        sqlx::query_as("SELECT id, at, admin, ip, country, event, detail FROM audit WHERE id < ? ORDER BY id DESC LIMIT 200")
            .bind(page.before.unwrap_or(i64::MAX))
            .fetch_all(&c.pool)
            .await
            .unwrap_or_default();
    ok(json!({ "events": rows.into_iter().map(|(id, at, admin, ip, country, event, detail)| json!({
        "id": id, "at": at, "admin": admin, "ip": ip, "country": country, "event": event, "detail": detail
    })).collect::<Vec<_>>() }))
}

// The network.

#[derive(Deserialize)]
struct Range {
    #[serde(default)]
    range: i64,
}

fn range(r: i64) -> Option<i64> {
    [0, 3600, 6 * 3600, 86_400, 7 * 86_400, 30 * 86_400, 365 * 86_400].contains(&r).then_some(r)
}

/// Who's online now, with where (by city) and what they're doing: the map's players.
async fn online(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    ok(json!({ "players": c.online_now() }))
}

/// The rooms open now on every server, who's in them and who's online: the Live page.
async fn games(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let labels: Vec<(String, i64, String)> = match sqlx::query_as("SELECT kind, id, name FROM labels").fetch_all(&c.pool).await {
        Ok(l) => l,
        Err(e) => return internal(e),
    };
    ok(json!({ "games": c.games_now(), "players": c.online_now(), "labels": crate::game_names::labels(labels) }))
}

async fn overview(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.admin_overview().await.map_or_else(internal, ok)
}

impl Coordinator {
    /// The network at a glance: every server with its listing, latest metrics, update state
    /// and place; the rollout; the day's peak. What the Overview shows, and what live
    /// connections are sent as it changes.
    pub(crate) async fn admin_overview(&self) -> sqlx::Result<Value> {
        let now = identity::now();
        let rollout = self.rollout().await?;
        let latest: std::collections::HashMap<String, Value> = self.latest_metrics().await?.into_iter().collect();
        let rows: Vec<(String, Option<String>, Option<i64>, Option<String>, i64, Option<String>)> =
            sqlx::query_as("SELECT id, listing, last_seen, update_status, joined_at, host_check FROM servers ORDER BY id")
                .fetch_all(&self.pool)
                .await?;
        let pings: Vec<(String, Option<f64>)> = sqlx::query_as(
            "SELECT p.server_id, p.ms FROM server_pings p JOIN (SELECT server_id, MAX(at) AS at FROM server_pings GROUP BY server_id) l ON l.server_id = p.server_id AND l.at = p.at",
        )
        .fetch_all(&self.pool)
        .await?;
        let pings: std::collections::HashMap<String, Option<f64>> = pings.into_iter().collect();
        let clashes = self.name_clashes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let mut servers = Vec::new();
        for (id, listing, last_seen, status, joined_at, host_check) in rows {
            let l: Value = listing.and_then(|l| serde_json::from_str(&l).ok()).unwrap_or_default();
            let place = server_place(self, l["host"].as_str().unwrap_or_default()).await;
            let version = l["version"].as_str().unwrap_or_default();
            let auto_update = l["auto_update"].as_bool().unwrap_or(false);
            servers.push(json!({
                "id": id,
                "listing": l,
                "last_seen": last_seen,
                "online": last_seen.is_some_and(|t| now - t <= crate::LISTED_FOR.as_secs() as i64),
                "joined_at": joined_at,
                "update": status.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                "delisted": crate::updates::delisted(&rollout, version, auto_update, now),
                "metrics": latest.get(&id),
                "ping_ms": pings.get(&id).copied().flatten(),
                "place": place,
                "name_clashes": clashes.get(&id).cloned().unwrap_or_default(),
                // Whether the server at its listed host said it's this one (host_check.rs).
                "host_check": host_check.and_then(|h| serde_json::from_str::<Value>(&h).ok()),
            }));
        }
        let peak: Option<f64> = sqlx::query_scalar("SELECT MAX(json_extract(data, '$.max_players')) FROM hourly WHERE hour >= ?")
            .bind(now - 86_400)
            .fetch_one(&self.pool)
            .await?;
        Ok(json!({
            "now": now,
            "coordinator": { "version": env!("FE_RELEASE"), "geo": self.geo.get().is_some_and(|g| g.ready()) },
            "rollout": rollout,
            "servers": servers,
            "peak_24h": peak,
            "alerts": self.open_alerts().await?,
            "open_reports": self.open_reports().await?,
            // Support conversations with a player's message no admin has read (the rail's badge).
            "support_unread": if self.has_roadmap() { self.support_unread_threads().await? } else { 0 },
            // Support conversations waiting on the admins (the Inbox badge, with reports, chat reports and alerts).
            "support_open": if self.has_roadmap() { self.support_open_threads().await? } else { 0 },
            // Chat messages reported and not dealt with yet (the Moderation badge).
            "chat_reports": self.open_chat_reports().await?,
            "attribution": geo::ATTRIBUTION,
        }))
    }
}

/// Where a server is, for the map: its host's address (a public one), located.
async fn server_place(c: &Coordinator, host: &str) -> Option<Value> {
    if host.is_empty() {
        return None;
    }
    let ip = match host.parse::<IpAddr>() {
        Ok(ip) => ip,
        Err(_) => tokio::time::timeout(std::time::Duration::from_secs(2), tokio::net::lookup_host((host, 443)))
            .await
            .ok()?
            .ok()?
            .map(|a| a.ip())
            .find(|ip| crate::public_ip(*ip))?,
    };
    if !crate::public_ip(ip) {
        return None;
    }
    let p = c.geo.get()?.lookup(ip)?;
    Some(json!({ "lat": p.lat, "lon": p.lon, "city": p.city, "country": p.country }))
}

async fn series(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<Range>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let Some(r) = range(q.range).filter(|r| *r > 0) else {
        return fail(StatusCode::BAD_REQUEST, "not a range");
    };
    c.series(r).await.map_or_else(internal, ok)
}

async fn places(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<Range>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let Some(r) = range(q.range) else { return fail(StatusCode::BAD_REQUEST, "not a range") };
    c.places(r).await.map_or_else(internal, ok)
}

async fn activity(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<Range>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let Some(r) = range(q.range) else { return fail(StatusCode::BAD_REQUEST, "not a range") };
    c.activity(r).await.map_or_else(internal, ok)
}

async fn pings(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<Range>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let Some(r) = range(q.range).filter(|r| *r > 0) else {
        return fail(StatusCode::BAD_REQUEST, "not a range");
    };
    c.player_pings(r).await.map_or_else(internal, ok)
}

#[derive(Deserialize)]
struct Label {
    kind: String,
    id: i64,
    name: String,
}

async fn set_label(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(l): Json<Label>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !matches!(l.kind.as_str(), "map" | "game_mode") || l.name.chars().count() > 48 || l.name.chars().any(char::is_control) {
        return fail(StatusCode::BAD_REQUEST, "a map or game_mode, named in up to 48 characters");
    }
    match c.set_label(&l.kind, l.id, &l.name).await {
        Ok(()) => {
            c.audit(&s.username, Some(&client), "named a map or mode", &format!("{} {} = {}", l.kind, l.id, l.name.trim()))
                .await;
            ok(json!({}))
        }
        Err(e) => internal(e),
    }
}

/// A report's period: a day, a week, 30 days or a year.
fn report_range(r: i64) -> Option<i64> {
    [86_400, 7 * 86_400, 30 * 86_400, 365 * 86_400].contains(&r).then_some(r)
}

#[derive(Deserialize)]
struct ReportQuery {
    #[serde(default)]
    range: i64,
    #[serde(default)]
    server: Option<String>,
}

async fn bandwidth(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<ReportQuery>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let Some(range) = report_range(q.range) else {
        return fail(StatusCode::BAD_REQUEST, "not a range");
    };
    c.bandwidth(range, q.server.as_deref().filter(|s| !s.is_empty())).await.map_or_else(internal, ok)
}

async fn players_report(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Query(q): Query<ReportQuery>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let Some(range) = report_range(q.range) else {
        return fail(StatusCode::BAD_REQUEST, "not a range");
    };
    c.players_report(range).await.map_or_else(internal, ok)
}

#[derive(Deserialize)]
struct Allowance {
    server: String,
    /// Terabytes a month; 0 for none.
    tb: f64,
}

async fn set_allowance(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(a): Json<Allowance>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !(0.0..=10_000.0).contains(&a.tb) || !a.tb.is_finite() {
        return fail(StatusCode::BAD_REQUEST, "an allowance is 0 (none) to 10,000 TB");
    }
    let known: Option<String> = match sqlx::query_scalar("SELECT id FROM servers WHERE id = ?").bind(&a.server).fetch_optional(&c.pool).await {
        Ok(k) => k,
        Err(e) => return internal(e),
    };
    if known.is_none() {
        return fail(StatusCode::NOT_FOUND, "no such server");
    }
    let key = format!("allowance:{}", a.server);
    let done = if a.tb > 0.0 {
        c.set_setting(&key, &a.tb.to_string()).await
    } else {
        sqlx::query("DELETE FROM settings WHERE key = ?").bind(&key).execute(&c.pool).await.map(drop)
    };
    match done {
        Ok(()) => {
            let what = if a.tb > 0.0 { format!("{} TB a month", a.tb) } else { "none".into() };
            c.audit(&s.username, Some(&client), "set a traffic allowance", &format!("{}: {what}", a.server)).await;
            ok(json!({}))
        }
        Err(e) => internal(e),
    }
}

async fn alerts(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    c.alerts().await.map_or_else(internal, ok)
}

#[derive(Deserialize)]
struct Webhook {
    url: String,
}

/// Sets (or, empty, removes) the alert webhook. It carries the network's alerts out, so
/// it wants a second factor proved lately.
async fn set_webhook(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(w): Json<Webhook>) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let done = if w.url.trim().is_empty() {
        sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(crate::alerts::WEBHOOK_SETTING)
            .execute(&c.pool)
            .await
            .map(drop)
    } else {
        match crate::alerts::valid_webhook(&w.url) {
            Ok(u) => c.set_setting(crate::alerts::WEBHOOK_SETTING, u.as_str()).await,
            Err(why) => return fail(StatusCode::BAD_REQUEST, &why),
        }
    };
    match done {
        Ok(()) => {
            let host = reqwest::Url::parse(w.url.trim())
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| "none".into());
            c.audit(&s.username, Some(&client), "set the alert webhook", &host).await;
            ok(json!({}))
        }
        Err(e) => internal(e),
    }
}

#[derive(Deserialize)]
struct ReportAlerts {
    mode: String,
}

/// Which new player reports go to the webhook: off, problems (rated bad or with problems
/// ticked) or all. It decides what leaves the network, so it wants a second factor lately.
async fn set_report_alerts(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Json(req): Json<ReportAlerts>) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !crate::reports::ALERT_MODES.contains(&req.mode.as_str()) {
        return fail(StatusCode::BAD_REQUEST, "report alerts are off, problems or all");
    }
    match c.set_setting(crate::reports::ALERTS_SETTING, &req.mode).await {
        Ok(()) => {
            c.audit(&s.username, Some(&client), "set report alerts", &req.mode).await;
            ok(json!({ "report_alerts": req.mode }))
        }
        Err(e) => internal(e),
    }
}

async fn test_webhook(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let url = match c.setting(crate::alerts::WEBHOOK_SETTING).await {
        Ok(Some(u)) => u,
        Ok(None) => return fail(StatusCode::BAD_REQUEST, "no webhook set"),
        Err(e) => return internal(e),
    };
    match crate::alerts::post_webhook(&url, "✅ Test from the SCBL Network admin UI: alerts will arrive here.").await {
        Ok(()) => ok(json!({ "message": "Sent. Check the channel." })),
        Err(why) => fail(StatusCode::BAD_GATEWAY, &why),
    }
}

async fn updates(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let result: sqlx::Result<Value> = async {
        let releases = c.releases().await?;
        Ok(json!({
            "rollout": c.rollout().await?,
            // The next update window anywhere (under way, or the next to start): when the
            // rollout can go on.
            "next_window": c.next_update_window(None, identity::now()).await?.map(|(start, end)| json!({ "start": start, "end": end })),
            "releases": releases.into_iter().map(|(v, page, published, seen)| json!({ "version": v, "page": page, "published_at": published, "seen_at": seen })).collect::<Vec<_>>(),
            "repo": crate::updates::REPO,
            "verify": crate::updates::own_verify(),
        }))
    }
    .await;
    result.map_or_else(internal, ok)
}

#[derive(Deserialize, Default)]
struct UpdateAction {
    #[serde(default)]
    version: String,
}

async fn update_action(
    State(c): State<Shared>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Path(action): Path<String>,
    body: Option<Json<UpdateAction>>,
) -> Response {
    let sensitive = matches!(action.as_str(), "rollback" | "release" | "promote" | "now" | "halt" | "pin" | "pause");
    let s = match if sensitive {
        c.recent(&headers, &client).await
    } else {
        c.full(&headers, &client).await
    } {
        Ok(s) => s,
        Err(r) => return r,
    };
    let version = body.map(|b| b.0.version).unwrap_or_default();
    let result: Result<String, String> = match action.as_str() {
        "pause" => c.set_paused(true).await.map(|()| "paused".into()).map_err(|e| e.to_string()),
        "resume" => c.set_paused(false).await.map(|()| "resumed".into()).map_err(|e| e.to_string()),
        "pin" => c.set_pinned(true).await.map(|()| "pinned".into()).map_err(|e| e.to_string()),
        "unpin" => c.set_pinned(false).await.map(|()| "unpinned".into()).map_err(|e| e.to_string()),
        "promote" => c.promote().await.map(|()| "rolling out to every server".into()).map_err(|e| e.to_string()),
        "now" => c.go_now().await.map(|()| "going out now, without an update window".into()).map_err(|e| e.to_string()),
        "force" => c
            .force_now()
            .await
            .map(|()| "every server updates now, players on or not".into())
            .map_err(|e| e.to_string()),
        "halt" => c.halt("halted by an admin").await.map(|()| "halted".into()).map_err(|e| e.to_string()),
        "rollback" => c.roll_back().await.map(|v| format!("rolling back to {v}")),
        "release" => c.roll_out(version.trim()).await.map(|()| format!("rolling out {}", version.trim())),
        "check" => match crate::updates::latest_signed(&crate::http()).await {
            Ok((v, page, published, sums)) => match c.note_client_builds(&v, &sums).await {
                Err(e) => Err(e),
                Ok(()) => c.release_found(&v, &page, &published).await,
            }
            .map(|found| match found {
                crate::updates::Found::Started => format!("{v} is new: rolling it out"),
                crate::updates::Found::Kept => format!("{v} is the latest signed release"),
                crate::updates::Found::Held(why) => format!("{v} isn't rolled out on its own ({why})"),
            })
            .map_err(|e| e.to_string()),
            Err(e) => Err(e),
        },
        _ => return fail(StatusCode::NOT_FOUND, "no such action"),
    };
    match result {
        Ok(msg) => {
            c.audit(&s.username, Some(&client), &format!("updates: {action}"), &msg).await;
            ok(json!({ "message": msg }))
        }
        Err(e) => fail(StatusCode::BAD_REQUEST, &e),
    }
}

async fn remove_server(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.remove_server(&id).await {
        Ok(true) => {
            c.audit(&s.username, Some(&client), "removed a server", &id).await;
            ok(json!({ "message": format!("Removed {id}. Make a new join token if it shouldn't join again.") }))
        }
        Ok(false) => fail(StatusCode::NOT_FOUND, "no such server"),
        Err(e) => internal(e),
    }
}

/// Releases the names a server reserved for identities that never played (see
/// [`Coordinator::purge_unused_names`]).
/// A server's reboots for the system's updates (0.5.2): pending, empty since, its quiet hours.
async fn reboot_view(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = c.full(&headers, &client).await {
        return r;
    }
    let listing: Option<String> = match sqlx::query_scalar("SELECT listing FROM servers WHERE id = ?").bind(&id).fetch_optional(&c.pool).await {
        Ok(l) => l.flatten(),
        Err(e) => return internal(e),
    };
    let state: crate::reboots::State = listing
        .and_then(|l| serde_json::from_str::<Value>(&l).ok())
        .and_then(|v| serde_json::from_value(v["reboot"].clone()).ok())
        .unwrap_or_default();
    c.reboot_view(&id, &state, identity::now()).await.map_or_else(internal, ok)
}

#[derive(Deserialize)]
struct RebootSettings {
    /// "4-7" (UTC), or empty to learn them from play.
    #[serde(default)]
    quiet_hours: Option<String>,
    /// "Reboot when empty, any hour" for three days, or off.
    #[serde(default)]
    any_hour: Option<bool>,
}

async fn reboot_settings(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(id): Path<String>, Json(req): Json<RebootSettings>) -> Response {
    let s = match c.full(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let now = identity::now();
    if let Some(hours) = &req.quiet_hours {
        match c.set_quiet_hours(&id, Some(hours)).await {
            Ok(true) => {
                c.audit(
                    &s.username,
                    Some(&client),
                    "set a server's quiet hours",
                    &format!("{id}: {}", if hours.trim().is_empty() { "learned" } else { hours.trim() }),
                )
                .await
            }
            Ok(false) => return fail(StatusCode::BAD_REQUEST, "quiet hours are from-to in UTC hours, like 4-7 (or empty to learn them)"),
            Err(e) => return internal(e),
        }
    }
    if let Some(on) = req.any_hour {
        if let Err(e) = c.set_reboot_any_hour(&id, on, now).await {
            return internal(e);
        }
        c.audit(
            &s.username,
            Some(&client),
            if on { "reboot when empty, any hour" } else { "reboot only in quiet hours" },
            &id,
        )
        .await;
    }
    ok(json!({ "ok": true }))
}

async fn purge_names(State(c): State<Shared>, Extension(client): Extension<Client>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let s = match c.recent(&headers, &client).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match c.purge_unused_names(&id).await {
        Ok(n) => {
            c.audit(&s.username, Some(&client), "released a server's unused names", &format!("{id}: {n} links")).await;
            ok(json!({ "message": format!("Removed {n} unused links of {id}, and the names only they held.") }))
        }
        Err(e) => internal(e),
    }
}
