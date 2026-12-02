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
//! * `POST /v1/beta/<programme>/build` (signed as an action): the current build's manifest and
//!   signature, for an active member; `files` (its `value` the build): download links for its
//!   files, [`LINK_FOR`] seconds each, from the betas' private bucket, each one logged (BP4).
//! * Admins: the Beta page (`admin/beta.rs`), and publishing builds there (a manifest signed with
//!   the beta key, `scripts/sign-release.sh --beta`).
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
pub const MAX_BODY: usize = 16 * 1024;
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
    /// BP21: release candidates of 5th Echelon itself, played on the live servers (no test server).
    #[serde(default)]
    pub live: bool,
}

impl Programme {
    pub fn check(&self) -> Result<(), &'static str> {
        if !valid_id(&self.id) {
            return Err("An id is 1-32 lowercase letters, digits and hyphens.");
        }
        if self.live && self.server_id.as_deref().is_some_and(|s| !s.is_empty()) {
            return Err("A release candidates' programme plays the live servers: it has no test server.");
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

/// The most switches a programme has (BP18), and their names' and values' lengths.
pub const MAX_SWITCHES: usize = 32;

/// Checks switches as an admin sent them (BP18): an object of names (`a-z`, digits, `_`, at
/// most 32) to strings (at most 100 printable characters); numbers and true/false are taken as
/// their text. The checked object, or why not.
pub fn check_switches(v: &Value) -> Result<serde_json::Map<String, Value>, &'static str> {
    let Some(o) = v.as_object() else { return Err("Switches are names and values.") };
    if o.len() > MAX_SWITCHES {
        return Err("At most 32 switches.");
    }
    let mut out = serde_json::Map::new();
    for (k, v) in o {
        if !(1..=32).contains(&k.len()) || !k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
            return Err("A switch's name is up to 32 lowercase letters, digits and _.");
        }
        let text = match v {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => return Err("A switch's value is text, a number, or true or false."),
        };
        if !crate::reports::printable(&text, 100, false) {
            return Err("A switch's value is at most 100 printable characters.");
        }
        out.insert(k.clone(), json!(text));
    }
    Ok(out)
}

/// The longest feedback (BP7).
pub const MAX_FEEDBACK: usize = 2000;

/// How long a download link works (BP4).
pub const LINK_FOR: u32 = 600;
/// Download links handed out are kept this long (BP9).
pub const DOWNLOADS_KEPT: i64 = 90 * 86_400;

/// Public beta keys taken besides [`identity::BETA_KEYS`]: the tests' own.
static EXTRA_KEYS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Takes `key` as a beta key too (tests).
#[cfg(test)]
pub fn add_beta_key(key: String) {
    EXTRA_KEYS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(key);
}

/// Whether a beta key signed `manifest`: identity::BETA_KEYS', the tests', or (a lab or test
/// network's coordinator) `FE_LAB_BETA_KEYS`' (a comma list, set by its operator). A players'
/// launcher still installs a build only with a key it carries itself (or a lab build's).
fn beta_key_signed(manifest: &[u8], signature: &str) -> bool {
    let mut extra = EXTRA_KEYS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    extra.extend(
        std::env::var("FE_LAB_BETA_KEYS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|k| identity::is_global_id(k))
            .map(str::to_string),
    );
    let keys: Vec<&str> = identity::BETA_KEYS.iter().copied().chain(extra.iter().map(String::as_str)).collect();
    identity::beta_signed(&keys, manifest, signature)
}

/// The private bucket of the betas' files (`FE_BETA_R2_*`), if the coordinator has one: each
/// build's files at `<programme>/<build>/<path>`. Without one, no download links.
fn files_store() -> Option<&'static objstore::Store> {
    static STORE: std::sync::OnceLock<Option<objstore::Store>> = std::sync::OnceLock::new();
    STORE
        .get_or_init(|| match objstore::Store::from_env("FE_BETA_R2") {
            Some(Ok(s)) => Some(s),
            Some(Err(e)) => {
                tracing::warn!("FE_BETA_R2: {e}; no beta downloads");
                None
            }
            None => None,
        })
        .as_ref()
}

/// Where a build's file is in the betas' bucket.
pub fn file_key(programme: &str, build: u64, path: &str) -> String {
    format!("{programme}/{build}/{path}")
}

/// Where a member's marked copy of a build's file is in the betas' bucket (BP23).
pub fn marked_key(programme: &str, build: u64, nonce: &str, path: &str) -> String {
    format!("{programme}/{build}/m/{nonce}/{path}")
}

/// The watermark key (BP23): the coordinator's online key for members' manifests, from
/// `FE_BETA_WATERMARK_KEY` (a key file's text, as `release-sign keygen` writes it; its public half
/// goes in `identity::WATERMARK_KEYS`), and the mark secret derived from it (so it rotates with
/// it). Without one, no build with a slot is handed out.
pub struct Watermark {
    pub key: identity::Identity,
    pub mac_secret: [u8; 32],
}

impl Watermark {
    pub fn new(key: identity::Identity) -> Self {
        use sha2::Digest as _;
        let mut h = sha2::Sha256::new();
        h.update(b"5th-echelon/beta-mark-secret/v1\n");
        h.update(key.secret());
        Watermark {
            key,
            mac_secret: h.finalize().into(),
        }
    }

    fn mac(&self, programme: &str, build: u64, identity: &str, nonce: &[u8; 12]) -> [u8; 32] {
        use hmac::Mac as _;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&self.mac_secret).expect("any key length");
        mac.update(&hooks_config::beta::Mark::mac_input(programme, build, identity, nonce));
        mac.finalize().into_bytes().into()
    }

    /// The mark for `identity`'s copy of `programme`'s `build`.
    pub fn mark(&self, programme: &str, build: u64, identity: &str, nonce: [u8; 12]) -> hooks_config::beta::Mark {
        hooks_config::beta::Mark {
            build,
            tag: hooks_config::beta::Mark::tag_of(identity),
            nonce,
            mac: self.mac(programme, build, identity, &nonce),
        }
    }

    /// Whether this coordinator made `mark` for `identity` (its tag and MAC).
    pub fn made(&self, programme: &str, identity: &str, mark: &hooks_config::beta::Mark) -> bool {
        use hmac::Mac as _;
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&self.mac_secret).expect("any key length");
        mac.update(&hooks_config::beta::Mark::mac_input(programme, mark.build, identity, &mark.nonce));
        mark.tag == hooks_config::beta::Mark::tag_of(identity) && mac.verify_slice(&mark.mac).is_ok()
    }
}

/// The watermark key, if the coordinator has one (tests set theirs with [`set_watermark`]).
fn watermark() -> Option<std::sync::Arc<Watermark>> {
    #[cfg(test)]
    if let Some(w) = TEST_WATERMARK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() {
        return Some(w);
    }
    static KEY: std::sync::OnceLock<Option<std::sync::Arc<Watermark>>> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let text = std::env::var("FE_BETA_WATERMARK_KEY").ok()?;
        let secret: Option<[u8; 32]> = identity::base32_decode(text.trim()).and_then(|s| s.try_into().ok());
        match secret {
            Some(s) => Some(std::sync::Arc::new(Watermark::new(identity::Identity::from_secret(&s)))),
            None => {
                tracing::warn!("FE_BETA_WATERMARK_KEY isn't a key; no marked beta builds");
                None
            }
        }
    })
    .clone()
}

#[cfg(test)]
static TEST_WATERMARK: std::sync::Mutex<Option<std::sync::Arc<Watermark>>> = std::sync::Mutex::new(None);

/// Sets the tests' watermark key.
#[cfg(test)]
pub fn set_watermark(key: identity::Identity) {
    *TEST_WATERMARK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::sync::Arc::new(Watermark::new(key)));
}

/// A member's marked copy of `base` (the bucket's copy of file `f`, its slot blank): checked
/// against the beta key's manifest first, so only the build's own bytes are ever marked.
pub fn marked_copy(f: &hooks_config::beta::File, base: &[u8], mark: &hooks_config::beta::Mark) -> Result<Vec<u8>, &'static str> {
    let slot = f.slot.ok_or("no slot")?;
    if !hooks_config::beta::matches(f, base) {
        return Err("the bucket's copy isn't the file the build names");
    }
    if hooks_config::beta::slot_bytes(base, slot).is_none_or(|b| b.iter().any(|&x| x != 0)) {
        return Err("the bucket's copy has something in its slot");
    }
    hooks_config::beta::with_mark(base, slot, mark).ok_or("its slot is shorter than a mark")
}

impl Coordinator {
    /// Publishes a beta build (admins): its manifest exactly as signed, which must read, be this
    /// programme's, carry a beta key's signature, and be a higher build than any before.
    pub(crate) async fn beta_publish(&self, programme: &str, manifest: &str, signature: &str, by: &str, now: i64) -> sqlx::Result<Result<u64, String>> {
        let m = match hooks_config::beta::parse(manifest.as_bytes()) {
            Ok(m) => m,
            Err(e) => return Ok(Err(format!("The manifest isn't one: {e}."))),
        };
        if m.programme != programme {
            return Ok(Err(format!("The manifest is for {}, not {programme}.", m.programme)));
        }
        if !beta_key_signed(manifest.as_bytes(), signature) {
            return Ok(Err("The manifest doesn't carry a beta key's signature (scripts/sign-release.sh --beta).".into()));
        }
        let highest: Option<i64> = sqlx::query_scalar("SELECT MAX(build) FROM beta_builds WHERE programme = ?")
            .bind(programme)
            .fetch_one(&self.pool)
            .await?;
        let build = i64::try_from(m.build).unwrap_or(i64::MAX);
        if highest.is_some_and(|h| build <= h) {
            return Ok(Err(format!("Build {build} isn't higher than build {} before it.", highest.unwrap_or(0))));
        }
        sqlx::query("INSERT INTO beta_builds (programme, build, version, manifest, signature, published_by, published_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
            .bind(programme)
            .bind(build)
            .bind(&m.version)
            .bind(manifest)
            .bind(signature.trim())
            .bind(by)
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(Ok(m.build))
    }

    /// Retires a build, or brings it back. `Ok(false)`: no such build.
    pub(crate) async fn beta_retire(&self, programme: &str, build: i64, retired: bool, now: i64) -> sqlx::Result<bool> {
        let done = sqlx::query("UPDATE beta_builds SET retired_at = ? WHERE programme = ? AND build = ?")
            .bind(retired.then_some(now))
            .bind(programme)
            .bind(build)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// A programme's builds, newest first, with how many links each was downloaded through.
    pub(crate) async fn beta_builds(&self, programme: &str) -> sqlx::Result<Value> {
        let rows: Vec<(i64, String, String, i64, Option<i64>, String, i64, i64)> = sqlx::query_as(
            "SELECT b.build, b.version, b.published_by, b.published_at, b.retired_at, b.manifest,
                (SELECT COUNT(*) FROM beta_downloads d WHERE d.programme = b.programme AND d.build = b.build),
                (SELECT COUNT(DISTINCT identity) FROM beta_downloads d WHERE d.programme = b.programme AND d.build = b.build)
             FROM beta_builds b WHERE b.programme = ? ORDER BY b.build DESC",
        )
        .bind(programme)
        .fetch_all(&self.pool)
        .await?;
        let health = self.beta_build_health(programme).await?;
        let builds: Vec<Value> = rows
            .into_iter()
            .map(|(build, version, by, at, retired_at, manifest, links, members)| {
                let (logs, crashes) = health.get(&build).copied().unwrap_or_default();
                let m = hooks_config::beta::parse(manifest.as_bytes()).ok();
                json!({ "build": build, "version": version, "published_by": by, "published_at": at, "retired_at": retired_at,
                        "files": m.as_ref().map_or(0, |m| m.files.len()),
                        "slots": m.as_ref().map(|m| m.files.iter().filter_map(|f| f.slot.map(|s| json!({ "path": f.path, "size": f.size, "offset": s.offset, "len": s.len }))).collect::<Vec<_>>()).unwrap_or_default(),
                        "notes": m.map(|m| m.notes).unwrap_or_default(),
                        "links": links, "members": members, "logs": logs, "crashes": crashes })
            })
            .collect();
        Ok(json!({ "builds": builds }))
    }

    /// Whether `identity` is an active member of `programme`.
    async fn beta_active(&self, programme: &str, identity: &str) -> sqlx::Result<bool> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM beta_members WHERE programme = ? AND identity = ? AND state = 'active'")
            .bind(programme)
            .bind(identity)
            .fetch_one(&self.pool)
            .await?;
        Ok(n > 0)
    }

    /// The current build for an active member (`POST /v1/beta/<programme>/build`): its manifest
    /// and signature, for the launcher to check and install. `Err` with why there's none.
    pub(crate) async fn beta_build_for(&self, programme: &str, identity: &str) -> sqlx::Result<Result<Value, &'static str>> {
        if !self.beta_active(programme, identity).await? {
            return Ok(Err("You aren't an active member of this beta."));
        }
        // The highest build this member may have (BP17: its share and cohort).
        let Some(build) = self.beta_builds_for_member(programme, identity).await?.first().copied() else {
            return Ok(Err("This beta has no build for you yet."));
        };
        let current: Option<(i64, String, String)> = sqlx::query_as("SELECT build, manifest, signature FROM beta_builds WHERE programme = ? AND build = ?")
            .bind(programme)
            .bind(build)
            .fetch_optional(&self.pool)
            .await?;
        // Builds pulled or retired: the launcher goes back from one of them (BP17).
        let pulled = self.beta_pulled(programme).await?;
        Ok(current
            .map(|(build, manifest, signature)| json!({ "build": build, "manifest": manifest, "signature": signature, "pulled": pulled }))
            .ok_or("This beta has no build yet."))
    }

    /// Download links for an active member's files of `build` (`POST /v1/beta/<programme>/files`),
    /// each logged. `Err` with why not.
    pub(crate) async fn beta_files_for(&self, programme: &str, identity: &str, build: i64, now: i64) -> sqlx::Result<Result<Value, &'static str>> {
        if !self.beta_active(programme, identity).await? {
            return Ok(Err("You aren't an active member of this beta."));
        }
        if !self.beta_builds_for_member(programme, identity).await?.contains(&build) {
            return Ok(Err("That build isn't handed out to you."));
        }
        let manifest: Option<String> = sqlx::query_scalar("SELECT manifest FROM beta_builds WHERE programme = ? AND build = ? AND retired_at IS NULL")
            .bind(programme)
            .bind(build)
            .fetch_optional(&self.pool)
            .await?;
        let Some(m) = manifest.and_then(|m| hooks_config::beta::parse(m.as_bytes()).ok()) else {
            return Ok(Err("That build isn't handed out."));
        };
        let Some(store) = files_store() else {
            return Ok(Err("Beta downloads aren't set up on this network yet."));
        };
        let mut links = Vec::new();
        let mut marked = Vec::new();
        for f in &m.files {
            let key = if f.slot.is_some() {
                match self.beta_marked(store, programme, &m, f, identity, now).await? {
                    Ok((key, sha256)) => {
                        marked.push(hooks_config::beta::MemberFile { path: f.path.clone(), sha256 });
                        key
                    }
                    Err(why) => return Ok(Err(why)),
                }
            } else {
                file_key(programme, m.build, &f.path)
            };
            links.push(json!({ "path": f.path, "url": store.presigned_get(&key, LINK_FOR, now), "sha256": f.sha256, "size": f.size }));
            sqlx::query("INSERT INTO beta_downloads (programme, build, identity, path, at) VALUES (?, ?, ?, ?, ?)")
                .bind(programme)
                .bind(build)
                .bind(identity)
                .bind(&f.path)
                .bind(now)
                .execute(&self.pool)
                .await?;
        }
        let mut answer = json!({ "build": build, "expires_in": LINK_FOR, "files": links });
        if !marked.is_empty() {
            let Some(w) = watermark() else {
                return Ok(Err("Beta downloads aren't set up on this network yet."));
            };
            let member = hooks_config::beta::MemberManifest {
                programme: programme.to_string(),
                build: m.build,
                identity: identity.to_string(),
                files: marked,
            };
            let text = serde_json::to_string(&member).unwrap_or_default();
            answer["member_signature"] = json!(w.key.sign(&identity::beta_member_message(text.as_bytes())));
            answer["member_manifest"] = json!(text);
        }
        Ok(Ok(answer))
    }

    /// The bucket key and SHA-256 of `identity`'s marked copy of file `f` of build `m` (BP23):
    /// made the first time (the base copy fetched, checked, marked, put back under the member's
    /// nonce) and the same copy after that.
    async fn beta_marked(
        &self,
        store: &objstore::Store,
        programme: &str,
        m: &hooks_config::beta::Manifest,
        f: &hooks_config::beta::File,
        identity: &str,
        now: i64,
    ) -> sqlx::Result<Result<(String, String), &'static str>> {
        let build = i64::try_from(m.build).unwrap_or(i64::MAX);
        let made: Option<(String, String)> = sqlx::query_as("SELECT object, sha256 FROM beta_marks WHERE programme = ? AND build = ? AND identity = ? AND path = ?")
            .bind(programme)
            .bind(build)
            .bind(identity)
            .bind(&f.path)
            .fetch_optional(&self.pool)
            .await?;
        if let Some(made) = made {
            return Ok(Ok(made));
        }
        let Some(w) = watermark() else {
            return Ok(Err("Beta downloads aren't set up on this network yet."));
        };
        const NOT_READY: &str = "The beta's files couldn't be got ready: try again in a while.";
        let base = match store.get(&crate::http(), &file_key(programme, m.build, &f.path)).await {
            Ok(Some(b)) => b,
            Ok(None) => {
                tracing::warn!("beta {programme} build {}: {} isn't in the bucket", m.build, f.path);
                return Ok(Err(NOT_READY));
            }
            Err(e) => {
                tracing::warn!("beta {programme} build {}: {}: {e}", m.build, f.path);
                return Ok(Err(NOT_READY));
            }
        };
        let nonce: [u8; 12] = rand::random();
        let copy = match marked_copy(f, &base, &w.mark(programme, m.build, identity, nonce)) {
            Ok(c) => c,
            Err(why) => {
                tracing::warn!("beta {programme} build {}: {}: {why}", m.build, f.path);
                return Ok(Err(NOT_READY));
            }
        };
        let nonce_hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        let key = marked_key(programme, m.build, &nonce_hex, &f.path);
        let sha256 = hooks_config::beta::sha256_hex(&copy);
        if let Err(e) = store.put(&crate::http(), &key, copy, "application/octet-stream").await {
            tracing::warn!("beta {programme} build {}: {}: {e}", m.build, f.path);
            return Ok(Err(NOT_READY));
        }
        sqlx::query("INSERT INTO beta_marks (programme, build, identity, path, nonce, sha256, object, made_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(programme)
            .bind(build)
            .bind(identity)
            .bind(&f.path)
            .bind(&nonce_hex)
            .bind(&sha256)
            .bind(&key)
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(Ok((key, sha256)))
    }

    /// Who a leaked file's mark names (BP23, admins): `mark` is its slot's bytes, hex. The mark
    /// is looked up by its nonce, and its tag and MAC checked: a mark this coordinator didn't make
    /// (forged, or from another network) or none (a blank or stripped slot) says so.
    pub(crate) async fn beta_trace(&self, programme: &str, mark_hex: &str) -> sqlx::Result<Value> {
        let bytes: Option<Vec<u8>> = (mark_hex.len() % 2 == 0 && mark_hex.len() <= 2 * hooks_config::beta::MAX_SLOT as usize)
            .then(|| (0..mark_hex.len()).step_by(2).map(|i| u8::from_str_radix(mark_hex.get(i..i + 2)?, 16).ok()).collect())
            .flatten();
        let Some(mark) = bytes.as_deref().and_then(hooks_config::beta::Mark::read) else {
            return Ok(json!({ "found": false, "why": "No mark in it: its slot is blank or was changed (stripped)." }));
        };
        let nonce: String = mark.nonce.iter().map(|b| format!("{b:02x}")).collect();
        let row: Option<(String, i64, String, i64, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT k.identity, k.build, k.path, k.made_at, m.name, m.state FROM beta_marks k
             LEFT JOIN beta_members m ON m.programme = k.programme AND m.identity = k.identity
             WHERE k.programme = ? AND k.nonce = ?",
        )
        .bind(programme)
        .bind(&nonce)
        .fetch_optional(&self.pool)
        .await?;
        let Some((identity, build, path, made_at, name, state)) = row else {
            return Ok(json!({ "found": false, "why": "A mark this beta never handed out: forged, or another network's." }));
        };
        let genuine = i64::try_from(mark.build).ok() == Some(build) && watermark().is_some_and(|w| w.made(programme, &identity, &mark));
        if !genuine {
            return Ok(json!({ "found": false, "why": "The mark's proof doesn't hold: it was forged or changed." }));
        }
        Ok(
            json!({ "found": true, "identity": identity, "name": name.unwrap_or_default(), "state": state.unwrap_or_default(),
                   "build": build, "path": path, "handed_out": made_at }),
        )
    }

    /// What every server's build rules carry of the release candidates' programmes (BP21): their
    /// builds' DLLs (by SHA-256: rc builds carry no mark slot), active members, and the original
    /// and own files for the file check. None when there's no live programme with a build.
    pub(crate) async fn beta_rc_rules(&self) -> sqlx::Result<Option<Value>> {
        let programmes: Vec<String> = sqlx::query_scalar("SELECT id FROM beta_programmes WHERE live = 1 AND state != 'ended'")
            .fetch_all(&self.pool)
            .await?;
        let (mut builds, mut members, mut game_files, mut beta_files) = (Vec::<String>::new(), Vec::<String>::new(), Vec::<Value>::new(), Vec::<String>::new());
        for programme in &programmes {
            let manifests: Vec<String> = sqlx::query_scalar("SELECT manifest FROM beta_builds WHERE programme = ? AND retired_at IS NULL")
                .bind(programme)
                .fetch_all(&self.pool)
                .await?;
            for m in manifests.iter().filter_map(|m| hooks_config::beta::parse(m.as_bytes()).ok()) {
                for f in &m.files {
                    if f.kind == "dll" && f.slot.is_none() && !builds.contains(&f.sha256) {
                        builds.push(f.sha256.clone());
                    }
                    if let Some(rel) = f.path.strip_prefix(hooks_config::beta::SYSTEM) {
                        if !beta_files.iter().any(|b| b == rel) {
                            beta_files.push(rel.to_string());
                        }
                    }
                }
                for g in &m.game_files {
                    let g = json!({ "name": g.name, "sha256": g.sha256 });
                    if !game_files.contains(&g) {
                        game_files.push(g);
                    }
                }
            }
            let active: Vec<String> = sqlx::query_scalar("SELECT identity FROM beta_members WHERE programme = ? AND state = 'active'")
                .bind(programme)
                .fetch_all(&self.pool)
                .await?;
            members.extend(active);
        }
        if builds.is_empty() {
            return Ok(None);
        }
        Ok(Some(json!({ "builds": builds, "members": members, "game_files": game_files, "beta_files": beta_files })))
    }

    /// The identities wearing the tester badge (BP22): active members of any beta who chose it.
    pub(crate) async fn beta_testers(&self) -> std::collections::HashSet<String> {
        sqlx::query_scalar::<_, String>("SELECT DISTINCT identity FROM beta_members WHERE state = 'active' AND badge = 1")
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    /// The testers to thank in a release's What's new (BP22): members who played on a build
    /// published from `since` on and agreed to be named (the form's credit box), by name.
    pub(crate) async fn beta_credits(&self, programme: &str, since: i64) -> sqlx::Result<Vec<String>> {
        sqlx::query_scalar(
            "SELECT DISTINCT m.name FROM beta_members m JOIN beta_requests r ON r.programme = m.programme AND r.identity = m.identity
             WHERE m.programme = ? AND m.state != 'removed' AND m.last_seen >= ? AND json_extract(r.answers, '$.credit') = 1
             ORDER BY m.name COLLATE NOCASE",
        )
        .bind(programme)
        .bind(since)
        .fetch_all(&self.pool)
        .await
    }

    /// Sets a programme's switches (BP18). False: no such programme.
    pub(crate) async fn beta_set_switches(&self, programme: &str, switches: &serde_json::Map<String, Value>) -> sqlx::Result<bool> {
        let done = sqlx::query("UPDATE beta_programmes SET switches = ? WHERE id = ?")
            .bind(Value::Object(switches.clone()).to_string())
            .bind(programme)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// A member's feedback on `build` (BP7). `Err` with why it isn't taken.
    pub(crate) async fn beta_feedback(&self, programme: &str, identity: &str, name: &str, build: i64, text: &str, now: i64) -> sqlx::Result<Result<i64, &'static str>> {
        if !self.beta_active(programme, identity).await? {
            return Ok(Err("Feedback is for the beta's active members."));
        }
        let text = text.trim();
        if text.is_empty() || !crate::reports::printable(text, MAX_FEEDBACK, true) {
            return Ok(Err("Say what you found, in at most 2000 characters."));
        }
        let known: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM beta_builds WHERE programme = ? AND build = ?")
            .bind(programme)
            .bind(build)
            .fetch_one(&self.pool)
            .await?;
        // Feedback from a player whose launcher has no build yet is about none in particular.
        let build = if known > 0 { build } else { 0 };
        sqlx::query_scalar("INSERT INTO beta_feedback (programme, identity, name, build, at, text) VALUES (?, ?, ?, ?, ?, ?) RETURNING id")
            .bind(programme)
            .bind(identity)
            .bind(name)
            .bind(build)
            .bind(now)
            .bind(text)
            .fetch_one(&self.pool)
            .await
            .map(Ok)
    }

    /// A programme's feedback in `state` (or all), newest first.
    pub(crate) async fn beta_feedback_list(&self, programme: &str, state: Option<&str>) -> sqlx::Result<Value> {
        use sqlx::Row as _;
        let rows = sqlx::query(
            "SELECT id, identity, name, build, at, text, state, handled_by, handled_at, kind, category, severity, server_id, player, room, round, replay_at, dx, files_ok, issue_id
             FROM beta_feedback WHERE programme = ? AND (? IS NULL OR state = ?) ORDER BY at DESC, id DESC LIMIT 500",
        )
        .bind(programme)
        .bind(state)
        .bind(state)
        .fetch_all(&self.pool)
        .await?;
        let mut feedback = Vec::new();
        for r in rows {
            let (kind, server, player, at): (String, Option<String>, Option<i64>, i64) = (r.try_get("kind")?, r.try_get("server_id")?, r.try_get("player")?, r.try_get("at")?);
            // A bug report opens at its moment in the reporter's recording (BP13), once it's here.
            let recording = match (&server, player) {
                (Some(s), Some(p)) if kind == "bug" => self.beta_report_recording(s, p, at).await?,
                _ => None,
            };
            feedback.push(json!({
                "id": r.try_get::<i64, _>("id")?, "identity": r.try_get::<String, _>("identity")?, "name": r.try_get::<String, _>("name")?,
                "build": r.try_get::<i64, _>("build")?, "at": at, "text": r.try_get::<String, _>("text")?, "state": r.try_get::<String, _>("state")?,
                "handled_by": r.try_get::<Option<String>, _>("handled_by")?, "handled_at": r.try_get::<Option<i64>, _>("handled_at")?, "kind": kind,
                "category": r.try_get::<String, _>("category")?, "severity": r.try_get::<String, _>("severity")?, "server": server, "player": player,
                "room": r.try_get::<Option<i64>, _>("room")?, "round": r.try_get::<Option<i64>, _>("round")?, "replay_at": r.try_get::<Option<f64>, _>("replay_at")?,
                "dx": r.try_get::<String, _>("dx")?, "files_ok": r.try_get::<Option<bool>, _>("files_ok")?, "issue": r.try_get::<Option<i64>, _>("issue_id")?,
                "recording": recording,
            }));
        }
        Ok(json!({ "feedback": feedback }))
    }

    /// An admin handles feedback `id`: `answer` (sent to the player's Support conversation, the
    /// feedback then `answered`), or a new `state` (`open` or `resolved`). `None`: no such
    /// feedback. Gives (programme, the player's name, the new state).
    pub(crate) async fn beta_feedback_handle(&self, id: i64, state: &str, answer: &str, by: &str, now: i64) -> sqlx::Result<Option<(String, String, String)>> {
        let row: Option<(String, String, String, i64)> = sqlx::query_as("SELECT programme, identity, name, build FROM beta_feedback WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        let Some((programme, identity, name, build)) = row else { return Ok(None) };
        let state = if answer.trim().is_empty() {
            state.to_string()
        } else {
            let about = if build > 0 {
                format!("About your beta feedback (build {build}): ")
            } else {
                "About your beta feedback: ".to_string()
            };
            if self.answer_support(&identity, by, &format!("{about}{}", answer.trim()), now).await?.is_none() {
                // No account of theirs on a member server any more: nowhere to answer.
                return Ok(Some((programme, name, "unanswerable".to_string())));
            }
            "answered".to_string()
        };
        sqlx::query("UPDATE beta_feedback SET state = ?, handled_by = ?, handled_at = ? WHERE id = ?")
            .bind(&state)
            .bind(by)
            .bind(now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(Some((programme, name, state)))
    }

    /// Logs and crashes per build of `programme` (BP7): logs by the build the launcher named in
    /// them; a crash by the build of that player's latest log before it (each game in beta mode
    /// sends one), else the build handed out at the time.
    async fn beta_build_health(&self, programme: &str) -> sqlx::Result<std::collections::HashMap<i64, (i64, i64)>> {
        let server: Option<Option<String>> = sqlx::query_scalar("SELECT server_id FROM beta_programmes WHERE id = ?")
            .bind(programme)
            .fetch_optional(&self.pool)
            .await?;
        let Some(server) = server.flatten() else { return Ok(Default::default()) };
        let logs: Vec<(i64, i64, i64)> = sqlx::query_as(
            "SELECT player_id, received_at, CAST(json_extract(client, '$.beta_build') AS INTEGER) FROM player_reports
             WHERE server_id = ? AND json_extract(client, '$.beta_programme') = ? AND json_extract(client, '$.beta_build') IS NOT NULL ORDER BY received_at",
        )
        .bind(&server)
        .bind(programme)
        .fetch_all(&self.pool)
        .await?;
        let builds: Vec<(i64, i64)> = sqlx::query_as("SELECT build, published_at FROM beta_builds WHERE programme = ? ORDER BY published_at")
            .bind(programme)
            .fetch_all(&self.pool)
            .await?;
        let first = builds.first().map_or(i64::MAX, |b| b.1);
        let crashes: Vec<(Option<i64>, i64)> = sqlx::query_as(&format!(
            "SELECT player, at FROM session_events WHERE server_id = ? AND kind = 'crash' AND at >= ? AND {}",
            crate::crashes::NOT_TEARDOWN
        ))
        .bind(&server)
        .bind(first)
        .fetch_all(&self.pool)
        .await?;
        let mut health: std::collections::HashMap<i64, (i64, i64)> = Default::default();
        for (_, _, build) in &logs {
            health.entry(*build).or_default().0 += 1;
        }
        for (player, at) in crashes {
            let by_log = logs.iter().rev().find(|(p, received, _)| Some(*p) == player && *received <= at).map(|l| l.2);
            let by_time = builds.iter().rev().find(|(_, published)| *published <= at).map(|b| b.0);
            if let Some(build) = by_log.or(by_time) {
                health.entry(build).or_default().1 += 1;
            }
        }
        Ok(health)
    }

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
            let active = member.as_ref().is_some_and(|m| m.0 == "active");
            let member = member.map_or(Value::Null, |(mstate, since, reason, warned_at, away_until)| {
                // Warned of inactivity: the place goes then, unless they play.
                let pause_at = warned_at.map(|w| w + WARNED_FOR);
                json!({ "state": mstate, "since": since, "reason": reason, "pause_at": pause_at, "away_until": away_until })
            });
            // An active member's testing (BP16): the current build's known issues and checklist.
            let testing = if active { self.beta_testing_for(&id, identity).await? } else { Value::Null };
            // BP12: its playtests to come, with their answer.
            let playtests = if active { json!(self.beta_playtests_for(&id, identity, now).await?) } else { json!([]) };
            out.push(json!({
                "id": id, "name": name, "description": description, "state": state, "capacity": capacity,
                "request": request, "member": member, "testing": testing, "playtests": playtests,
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
            // BP22: wear the tester badge (value 1) or not (0), as an active member.
            "badge" => {
                let done = sqlx::query("UPDATE beta_members SET badge = ? WHERE programme = ? AND identity = ? AND state = 'active'")
                    .bind(i64::from(value != 0))
                    .bind(programme)
                    .bind(identity)
                    .execute(&self.pool)
                    .await?;
                if done.rows_affected() == 0 {
                    return Ok(Err("The tester badge is for the beta's active members."));
                }
            }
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
            "INSERT INTO beta_programmes (id, name, description, state, capacity, server_id, live, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET name = excluded.name, description = excluded.description, state = excluded.state,
                 capacity = excluded.capacity, server_id = excluded.server_id, live = excluded.live",
        )
        .bind(&p.id)
        .bind(p.name.trim())
        .bind(p.description.trim())
        .bind(&p.state)
        .bind(p.capacity)
        .bind(p.server_id.as_deref().filter(|s| !s.is_empty()))
        .bind(p.live)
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
        let programme: Option<(String, String, String)> = sqlx::query_as("SELECT id, state, switches FROM beta_programmes WHERE server_id = ? AND state != 'ended' LIMIT 1")
            .bind(server)
            .fetch_optional(&self.pool)
            .await?;
        let Some((programme, _, switches)) = programme else { return Ok(None) };
        let switches: Value = serde_json::from_str(&switches).unwrap_or_else(|_| json!({}));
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
        // The current build's original game files and the beta's own (BP11): the server checks
        // each sign-in's files against them.
        // Every build handed out (a staged rollout has two at once, BP17): the newest first.
        let manifests: Vec<String> = sqlx::query_scalar("SELECT manifest FROM beta_builds WHERE programme = ? AND retired_at IS NULL ORDER BY build DESC")
            .bind(&programme)
            .fetch_all(&self.pool)
            .await?;
        let all: Vec<hooks_config::beta::Manifest> = manifests.iter().filter_map(|m| hooks_config::beta::parse(m.as_bytes()).ok()).collect();
        let m = all.first().cloned();
        // The overlay's Beta tab (BP16): the current build's known issues and what to test.
        let build = m.as_ref().map_or(0, |m| i64::try_from(m.build).unwrap_or(0));
        let issues = self.beta_issues_for(&programme, build).await?;
        let checklist: Vec<Value> = self
            .beta_checklist_for(&programme, build, None)
            .await?
            .into_iter()
            .map(|mut c| {
                c.as_object_mut().map(|o| o.remove("mine"));
                c
            })
            .collect();
        let mut game_files: Vec<Value> = Vec::new();
        let mut beta_files: Vec<&str> = Vec::new();
        for m in &all {
            for g in &m.game_files {
                let g = json!({ "name": g.name, "sha256": g.sha256 });
                if !game_files.contains(&g) {
                    game_files.push(g);
                }
            }
            for f in m.files.iter().filter_map(|f| f.path.strip_prefix(hooks_config::beta::SYSTEM)) {
                if !beta_files.contains(&f) {
                    beta_files.push(f);
                }
            }
        }
        Ok(Some(
            json!({ "programme": programme, "members": members, "game_files": game_files, "beta_files": beta_files, "switches": switches,
                    "build": m.as_ref().map(|m| m.build), "issues": issues, "checklist": checklist,
                    "playtest": self.beta_playtest_pulse(&programme, now).await? }),
        ))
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
        sqlx::query("DELETE FROM beta_downloads WHERE at + ? <= ?")
            .bind(DOWNLOADS_KEPT)
            .bind(now)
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
        let rows: Vec<(String, String, String, String, i64, Option<String>, String, bool, String, i64, bool, i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT p.id, p.name, p.description, p.state, p.capacity, p.server_id, p.switches, p.discord_webhook IS NOT NULL, p.pull_rule, p.rollout_hours, p.live,
                (SELECT COUNT(*) FROM beta_members m WHERE m.programme = p.id AND m.state = 'active'),
                (SELECT COUNT(*) FROM beta_requests r WHERE r.programme = p.id AND r.state = 'pending'),
                (SELECT COUNT(*) FROM beta_requests r WHERE r.programme = p.id AND r.state = 'waiting'),
                (SELECT COUNT(*) FROM beta_requests r WHERE r.programme = p.id AND r.state = 'offered')
             FROM beta_programmes p ORDER BY p.created_at",
        )
        .fetch_all(&self.pool)
        .await?;
        let feedback: Vec<(String, i64)> = sqlx::query_as("SELECT programme, COUNT(*) FROM beta_feedback WHERE state = 'open' GROUP BY programme")
            .fetch_all(&self.pool)
            .await?;
        let programmes: Vec<Value> = rows
            .into_iter()
            .map(
                |(id, name, description, state, capacity, server_id, switches, discord, pull_rule, rollout_hours, live, active, pending, waiting, offered)| {
                    json!({ "id": id, "name": name, "description": description, "state": state, "capacity": capacity, "server_id": server_id,
                        "switches": serde_json::from_str::<Value>(&switches).unwrap_or_else(|_| json!({})), "discord": discord,
                        "pull_rule": crate::beta_health::PullRule::parse(&pull_rule), "rollout_hours": rollout_hours, "live": live,
                        "active": active, "pending": pending, "waiting": waiting, "offered": offered,
                        "feedback": feedback.iter().find(|(p, _)| *p == id).map_or(0, |f| f.1) })
                },
            )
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
        let rows: Vec<(String, String, String, i64, i64, String, Option<i64>, Option<i64>, Option<i64>, i64)> = sqlx::query_as(
            "SELECT identity, name, state, since, changed_at, reason, last_seen, warned_at, away_until, lead FROM beta_members
             WHERE programme = ? ORDER BY state != 'active', name COLLATE NOCASE",
        )
        .bind(programme)
        .fetch_all(&self.pool)
        .await?;
        let members: Vec<Value> = rows
            .into_iter()
            .map(|(identity, name, state, since, changed_at, reason, last_seen, warned_at, away_until, lead)| {
                json!({ "identity": identity, "name": name, "state": state, "since": since, "changed_at": changed_at, "reason": reason,
                        "last_seen": last_seen, "warned_at": warned_at, "away_until": away_until, "lead": lead != 0 })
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
