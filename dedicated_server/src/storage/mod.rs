use std::collections::HashMap;

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::SaltString;
use argon2::Argon2;
use argon2::PasswordHash;
use argon2::PasswordHasher;
use argon2::PasswordVerifier;
use eyre::eyre;
use slog::Logger;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqliteJournalMode;
use sqlx::sqlite::SqlitePool;
use sqlx::Execute;
use sqlx::Executor;
use sqlx::Statement;

mod global_stats;
mod merge;
mod players;
mod relationships;
mod relay_moves;
mod session_events;
mod stats;

pub use global_stats::GlobalList;
pub use global_stats::GlobalPlace;
pub use global_stats::GlobalRank;
pub use global_stats::GlobalStat;
pub use merge::Merged;
pub use players::Ban;
pub use players::FinishedMatch;
pub use relationships::FriendError;
pub use relationships::FriendEventKind;
pub use relationships::Person;
pub use relationships::Relation;
pub use relationships::RenameError;
pub use session_events::NewSessionEvent;
pub use stats::Ranked;
pub use stats::StatWrite;
pub use stats::StoredStats;

type Result<T> = eyre::Result<T>;

/// Invitations one player can have waiting at once (one per sender).
const MAX_PENDING_INVITES: i64 = 5;

/// Station URLs kept per player: the newest.
pub const MAX_STATION_URLS: u32 = 8;

/// Which participants' station URLs a search answer needs.
#[derive(Debug, Clone, Copy)]
pub enum UrlsFor {
    /// Each session's host only (what a joiner connects to).
    Hosts,
    /// Everyone's but this player's (who has no use for their own).
    AllBut(u32),
}

/// The key that makes names unique whatever their case ("Kiwi" and "kiwi"
/// are one name).
pub fn name_key(username: &str) -> String {
    identity::name_key(username)
}

/// Password checks are queued for too long: the server is busy, and the
/// sign-in should be tried again in a moment (not counted as failed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the server is busy checking passwords; try again in a moment")]
pub struct Busy;

/// Runs password hashing (Argon2: about 19 MiB of memory and tens of
/// milliseconds of CPU each) on the blocking pool, a few at a time. A burst
/// of logins (a server restart, everyone joining at once) then neither
/// stalls the async API workers nor needs 19 MiB for every login waiting.
///
/// The queue is bounded: at most [`MAX_HASHING_QUEUE`] wait, each for at
/// most [`HASHING_WAIT`]; past that it's [`Busy`], so a flood of sign-ins
/// can't hold up everyone's for minutes, nor pile up without end.
async fn hashing<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    hashing_or_busy(true, f).await
}

/// [`hashing`], or with `wait` false the game's own sign-in, which holds its service's only
/// thread: it has a turn of its own, so API sign-ins taking every other turn (anyone can
/// send them, from many addresses) can't make the game's fail. That service checks one
/// password at a time, so its turn is free whenever it asks; [`Busy`] if it ever isn't.
async fn hashing_or_busy<T: Send + 'static>(wait: bool, f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    static LIMIT: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    static GAME: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    static WAITING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let limit = LIMIT.get_or_init(|| tokio::sync::Semaphore::new(std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 4)));
    let _permit = match if wait { limit.try_acquire() } else { GAME.try_acquire() } {
        Ok(permit) => permit,
        Err(_) if !wait => return Err(Busy.into()),
        Err(_) => {
            use std::sync::atomic::Ordering;
            if WAITING.fetch_add(1, Ordering::SeqCst) >= MAX_HASHING_QUEUE {
                WAITING.fetch_sub(1, Ordering::SeqCst);
                return Err(Busy.into());
            }
            let permit = tokio::time::timeout(HASHING_WAIT, limit.acquire()).await;
            WAITING.fetch_sub(1, Ordering::SeqCst);
            permit.map_err(|_| Busy)?.map_err(|e| eyre!("{e}"))?
        }
    };
    tokio::task::spawn_blocking(f).await.map_err(|e| eyre!("password hashing failed: {e}"))
}

/// Password checks that may wait for a turn, and how long each may wait.
const MAX_HASHING_QUEUE: usize = 64;
const HASHING_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Runs a query from the (synchronous) game services. One runtime for all
/// of them, so the connection pool's background work has a runtime that
/// lives as long as the pool (upstream built a runtime per query).
pub(crate) fn run<F>(future: F) -> Result<F::Output>
where
    F: std::future::Future,
{
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    let rt = RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("storage")
            .enable_all()
            .build()
            .expect("storage runtime")
    });
    Ok(rt.block_on(future))
}

/// SQL: the date in `column` (SQLite's `YYYY-MM-DD HH:MM:SS`) packed the way Quazal puts
/// dates on the wire: seconds, minutes, hours, day, month and year in one integer at bit
/// offsets 0/6/12/17/22/26. Done in the query, which keeps the crate free of a date
/// dependency. `column` is never user input.
fn packed_date(column: &str) -> String {
    format!(
        "((CAST(strftime('%Y', {column}) AS INTEGER) << 26) \
         | (CAST(strftime('%m', {column}) AS INTEGER) << 22) \
         | (CAST(strftime('%d', {column}) AS INTEGER) << 17) \
         | (CAST(strftime('%H', {column}) AS INTEGER) << 12) \
         | (CAST(strftime('%M', {column}) AS INTEGER) << 6) \
         | CAST(strftime('%S', {column}) AS INTEGER))"
    )
}

/// SQL: whether game session `g` has private seats only, as a private match
/// has (`3 => 0;4 => 8`, co-op `3 => 0;4 => 2`). Attribute 3 counts public
/// seats, 4 private ones; a public room or lobby has public seats (`3 => 2`,
/// `3 => 8`). Attributes are stored as `id => value` joined by `;`.
pub(crate) const PRIVATE_SEATS_ONLY: &str = "(';' || COALESCE(g.attributes, '') || ';' LIKE '%;3 => 0;%' \
     AND ';' || COALESCE(g.attributes, '') || ';' LIKE '%;4 => %' \
     AND ';' || COALESCE(g.attributes, '') || ';' NOT LIKE '%;4 => 0;%')";

/// SQL: attribute `id` of game session `g` as a number, 0 when absent. SQLite's cast reads
/// the digits after `;id => ` and stops at the next `;`.
fn attribute_sql(id: u32) -> String {
    let key = format!(";{id} => ");
    let len = key.len();
    format!("COALESCE(CAST(substr(';' || g.attributes || ';', NULLIF(instr(';' || g.attributes || ';', '{key}'), 0) + {len}) AS INTEGER), 0)")
}

/// SQL: whether invitation `i` (an `invites` row) still leads into its room: one its host
/// sent, or one a member sent to a party (room kind 1). A member's invitation holds only while
/// all of it is still so, checked each time it's used, not only when it was sent: the room is
/// a party (its participants may change its attributes: never into a private match), the
/// member is in it, the host has them as a friend with no block either way, and the host and
/// the invitee haven't blocked each other.
///
/// Or one a member (a participant, or a guest who joined from matchmaking) sent to a public
/// match (room kind 0, neither announced invite-only nor with private seats only), as a join
/// request through them makes (`JoinNow`): anyone may join a public match, so the host's trust
/// in the member isn't needed - only that the member is still in it, it's still public, and the
/// host and the invitee haven't blocked each other.
///
/// A join request's invitation (`join_request`: the joiner asked, nobody invited them) holds,
/// even from the host, only while its room is an open party (not announced invite-only) or
/// still a public match: a host who closes the party or makes the match private after the
/// request keeps the joiner out, a friend too, as a search would.
fn invite_holds_sql(i: &str) -> String {
    let announced_invite_only = "EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1)";
    let public_match = format!(
        "({kind} = 0
          AND NOT {announced_invite_only}
          AND NOT {PRIVATE_SEATS_ONLY})",
        kind = attribute_sql(113),
    );
    // A party a join request may lead into: one its host's game didn't announce invite-only.
    let open_party = format!("({kind} = 1 AND NOT {announced_invite_only})", kind = attribute_sql(113));
    format!(
        "EXISTS (SELECT 1 FROM game_sessions g WHERE g.id = {i}.session_id AND g.type_id = {i}.session_type
           AND ((g.creator_id = {i}.sender AND ({i}.join_request = 0 OR {open_party} OR {public_match}))
                OR ({kind} = 1
                    AND EXISTS (SELECT 1 FROM participants s WHERE s.game_id = g.id AND s.user_id = {i}.sender)
                    AND EXISTS (SELECT 1 FROM relationships f WHERE f.user_id = g.creator_id AND f.other_id = {i}.sender AND f.kind = 'friend')
                    AND NOT {member_blocked}
                    AND NOT {invitee_blocked}
                    AND ({i}.join_request = 0 OR {open_party}))
                OR ({public_match}
                    AND (EXISTS (SELECT 1 FROM participants s WHERE s.game_id = g.id AND s.user_id = {i}.sender)
                         OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = {i}.sender))
                    AND NOT {invitee_blocked})))",
        kind = attribute_sql(113),
        member_blocked = block_between_sql("g.creator_id", &format!("{i}.sender")),
        invitee_blocked = block_between_sql("g.creator_id", &format!("{i}.receiver")),
    )
}

/// SQL: whether either `a` or `b` has blocked the other.
fn block_between_sql(a: &str, b: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM relationships b WHERE b.kind = 'block'
           AND ((b.user_id = {a} AND b.other_id = {b}) OR (b.user_id = {b} AND b.other_id = {a})))"
    )
}

/// SQL: whether game-session invitation `i` (a `game_session_invites` row) still holds: its
/// session is live and its sender is still the host or a participant; the sender and receiver
/// haven't blocked each other, and the session's host hasn't blocked either of them (nor been
/// blocked by them); and in "mutual" mode the sender and receiver are still friends.
/// Unfriending does not delete the row: if they become friends again before it is answered
/// or purged, the invitation holds again.
fn game_session_invite_holds_sql(mode: crate::config::FriendsMode, i: &str) -> String {
    let friends = match mode {
        crate::config::FriendsMode::Mutual => format!(
            " AND ({i}.sender = {i}.receiver
                  OR EXISTS (SELECT 1 FROM relationships f
                              WHERE f.user_id = {i}.sender AND f.other_id = {i}.receiver AND f.kind = 'friend'))"
        ),
        crate::config::FriendsMode::Everyone => String::new(),
    };
    format!(
        "EXISTS (SELECT 1 FROM game_sessions g
           WHERE g.id = {i}.session_id AND g.type_id = {i}.session_type AND g.destroyed_at IS NULL
             AND (g.creator_id = {i}.sender
                  OR EXISTS (SELECT 1 FROM participants s WHERE s.game_id = g.id AND s.user_id = {i}.sender))
             AND NOT {sender_blocked}
             AND NOT {member_blocked}
             AND NOT {host_blocked}{friends})",
        sender_blocked = block_between_sql(&format!("{i}.sender"), &format!("{i}.receiver")),
        member_blocked = block_between_sql("g.creator_id", &format!("{i}.sender")),
        host_blocked = block_between_sql("g.creator_id", &format!("{i}.receiver")),
    )
}

/// SQL: the seats of game session `g`, its public (attribute 3) plus private (4) ones as its
/// host last sent them (CreateSession, UpdateSession). They're the room's size, not its free
/// seats, and the host's choice: co-op starts at 2 and hosts raise it to 4-6, which the game
/// then accepts, so no size per mode is assumed. 0 when the host sent neither.
fn seats_sql() -> String {
    format!("({} + {})", attribute_sql(3), attribute_sql(4))
}

/// SQL: who is in game session `g`: its participants and its guests (who joined it from a
/// search; see the `guests` table).
const MEMBERS_SQL: &str = "((SELECT COUNT(*) FROM participants p WHERE p.game_id = g.id) + (SELECT COUNT(*) FROM guests gu WHERE gu.game_id = g.id))";

/// SQL: whether game session `g` is full at its current size ([`seats_sql`]): a join is
/// refused (0xcf964066) until someone leaves or the host raises the size. A room without
/// seats is never full: nothing to compare with.
fn room_full_sql() -> String {
    let seats = seats_sql();
    format!("({seats} > 0 AND {MEMBERS_SQL} >= {seats})")
}

pub struct Storage {
    logger: Logger,
    pool: SqlitePool,
}

pub enum LoginError {
    NotFound,
    InvalidPassword,
    /// The right password, but an admin banned the account.
    Banned(players::Ban),
}

/// A live room a player is in ([`Storage::live_rooms_of`]).
#[derive(Debug, Clone)]
pub struct LiveRoom {
    pub id: u32,
    pub creator: u32,
    pub attributes: String,
    /// Everyone else in it, participants and guests.
    pub others: Vec<u32>,
}

impl Storage {
    pub fn init(logger: Logger) -> Result<Self> {
        Self::open(logger, "5th-echelon.db")
    }

    /// Opens (creating if needed) and migrates the database at `path`.
    pub fn open(logger: Logger, path: &str) -> Result<Self> {
        let pool = run(async {
            // WAL: readers (the backup's snapshots too) don't wait for a writer. The mode
            // stays with the file, so the release before still opens it.
            let options = SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .foreign_keys(true)
                .journal_mode(SqliteJournalMode::Wal);
            let pool = SqlitePool::connect_with(options).await?;
            // A database a newer release migrated still opens: after a rollback, the
            // release before runs on it (migrations only add to the schema).
            let mut migrator = sqlx::migrate!("src/storage/migrations");
            migrator.set_ignore_missing(true);
            migrator.run(&pool).await?;
            Ok::<_, eyre::Error>(pool)
        })??;
        let storage = Self { logger, pool };
        run(storage.refresh_name_keys())??;
        run(storage.fill_token_epochs())??;
        Ok(storage)
    }

    /// Gives every account without one its random token epoch.
    async fn fill_token_epochs(&self) -> Result<()> {
        let ids: Vec<u32> = sqlx::query_scalar("SELECT id FROM users WHERE token_epoch = 0").fetch_all(&self.pool).await?;
        for id in ids {
            self.new_token_epoch(id).await?;
        }
        Ok(())
    }

    /// The account's current token epoch (0: no such account).
    pub async fn token_epoch(&self, user_id: u32) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT token_epoch FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .unwrap_or(0))
    }

    /// Notes that `client` signed in to the account through the API: a current one, or an
    /// outdated one (refused, after the right password). The latest one counts: each clears
    /// the other's time, since two in the same second can't be told apart by time. Only the
    /// game's own sign-in vouches for its LoginEx ([`crate::clients::vouches_for_game`]): a
    /// current launcher's is left out, so it neither lets a game in nor clears a refused one
    /// (a refused 0.4.3 game got in once the player's 0.4.4 launcher signed in).
    pub async fn note_client_sign_in(&self, user_id: u32, client: &str, current: bool) -> Result<()> {
        if current && !crate::clients::vouches_for_game(client) {
            return Ok(());
        }
        let (column, other) = if current { ("current_at", "outdated_at") } else { ("outdated_at", "current_at") };
        sqlx::query(&format!(
            "INSERT INTO client_sign_ins (user_id, client, {column}) VALUES (?1, ?2, ?3)
             ON CONFLICT(user_id) DO UPDATE SET client = ?2, {column} = ?3, {other} = NULL"
        ))
        .bind(user_id)
        .bind(client)
        .bind(crate::clients::now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The client that last signed in to the account through the API (`game/0.5.0`), if any.
    pub async fn last_client(&self, user_id: u32) -> Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT client FROM client_sign_ins WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Whether a current client signed in to the account since `since` (Unix seconds), with no
    /// outdated one trying after it.
    pub async fn has_current_client(&self, user_id: u32, since: i64) -> Result<bool> {
        let row: Option<(Option<i64>, Option<i64>)> = sqlx::query_as("SELECT current_at, outdated_at FROM client_sign_ins WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(matches!(row, Some((Some(current), outdated)) if current >= since && outdated.is_none_or(|o| o <= current)))
    }

    /// Replaces the account's token epoch: every token issued before stops working.
    pub async fn new_token_epoch(&self, user_id: u32) -> Result<()> {
        let epoch = (rand::random::<i64>() & i64::MAX).max(1);
        // The game's tickets go with the launcher's tokens.
        sqlx::query("UPDATE users SET token_epoch = ?, tickets_after = unixepoch() WHERE id = ?")
            .bind(epoch)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Recomputes every `name_key` with full Unicode case folding (the
    /// migration could only lower-case ASCII). A name that now clashes with
    /// another keeps its old key, and is logged.
    async fn refresh_name_keys(&self) -> Result<()> {
        let rows: Vec<(u32, String, Option<String>)> = sqlx::query_as("SELECT id, username, name_key FROM users").fetch_all(&self.pool).await?;
        for (id, username, key) in rows {
            let wanted = name_key(&username);
            if key.as_deref() == Some(wanted.as_str()) {
                continue;
            }
            if let Err(e) = sqlx::query("UPDATE users SET name_key = ? WHERE id = ?").bind(&wanted).bind(id).execute(&self.pool).await {
                warn!(self.logger, "Account {username} ({id}) differs only in case from another; rename one of them"; "error" => %e);
            }
        }
        Ok(())
    }

    pub async fn login_user_async(&self, username: &str, password: &str) -> Result<std::result::Result<u32, LoginError>> {
        self.login_user_waiting(true, username, password).await
    }

    async fn login_user_waiting(&self, wait: bool, username: &str, password: &str) -> Result<std::result::Result<u32, LoginError>> {
        let Some((id, db_password, password_hash)) = sqlx::query_as::<_, (u32, Option<String>, Option<String>)>("SELECT id, password, password_hash FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await?
        else {
            warn!(self.logger, "User {:?} not found", username.chars().take(32).collect::<String>());
            // No password check for a name that doesn't exist: the answer says so anyway
            // ("Unknown user"), and anyone can look names up, so a check as long as a real one
            // hid nothing, and sign-ins for made-up names took every turn (a stranger from a
            // few hundred addresses kept every game from signing in).
            return Ok(Err(LoginError::NotFound));
        };

        let maybe_id = match (db_password, password_hash) {
            // Accounts without any password (the server's own, disabled ones) can't log in.
            (None, None) => Ok(Err(LoginError::InvalidPassword)),
            (Some(_), Some(_)) => Err(eyre!("password and password_hash set for user {}", id)),
            (Some(db_password), None) => {
                info!(self.logger, "Verify plain password of {}", username);
                // Compared in constant time, and on success a player's is hashed like every
                // other account's, so the plain password isn't kept. (The server's own accounts
                // keep theirs: the game's plain Login, which they use, needs it.)
                if crate::api::constant_time_eq(db_password.as_bytes(), password.as_bytes()) {
                    let player = self.is_player_account(id).await.unwrap_or(false);
                    if let Err(e) = if player { self.set_password(id, password).await } else { Ok(()) } {
                        warn!(self.logger, "Couldn't hash {username}'s plain password: {e}");
                    }
                    Ok(Ok(id))
                } else {
                    Ok(Err(LoginError::InvalidPassword))
                }
            }
            (None, Some(password_hash)) => {
                info!(self.logger, "Verify password hash of {}", username);
                PasswordHash::new(&password_hash).map_err(|_| eyre!("password hash parsing failed"))?;
                let password = password.to_owned();
                let ok = hashing_or_busy(wait, move || {
                    PasswordHash::new(&password_hash).is_ok_and(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
                })
                .await?;
                Ok(if ok { Ok(id) } else { Err(LoginError::InvalidPassword) })
            }
        }?;

        if let Ok(user_id) = maybe_id {
            if let Some(ban) = self.active_ban(user_id).await? {
                warn!(self.logger, "User {user_id} is banned; sign-in refused");
                return Ok(Err(LoginError::Banned(ban)));
            }
            // (Upstream's "SET last_login = CURRENT_TIMESTAMP AND is_online=1"
            // stored a boolean in last_login.) Being online is set when the game
            // opens a session (create_user_session), not by a launcher login.
            sqlx::query("UPDATE users SET last_login = CURRENT_TIMESTAMP WHERE id = ?")
                .bind(user_id)
                .execute(&self.pool)
                .await?;
        }

        Ok(maybe_id)
    }

    pub fn login_user(&self, username: &str, password: &str) -> Result<std::result::Result<u32, LoginError>> {
        run(self.login_user_async(username, password))?
    }

    /// [`Self::login_user`] for the game's own sign-in (LoginEx), which holds its service's
    /// only thread: [`Busy`] at once when the password checks are all taken, not a wait.
    pub fn login_user_now(&self, username: &str, password: &str) -> Result<std::result::Result<u32, LoginError>> {
        run(self.login_user_waiting(false, username, password))?
    }

    pub fn register_user(&self, username: &str, password: &str, ubi_id: Option<&str>) -> Result<()> {
        run(self.register_user_async(username, password, ubi_id))?
    }

    pub async fn register_user_async(&self, username: &str, password: &str, ubi_id: Option<&str>) -> Result<()> {
        let password = password.to_owned();
        let password_hash = hashing(move || {
            let salt = SaltString::try_from_rng(&mut OsRng).unwrap();
            Argon2::default().hash_password(password.as_bytes(), salt.as_salt()).map(|h| h.to_string())
        })
        .await?
        .map_err(|_| eyre!("password hashing failed"))?;
        Ok(self.register_user_unsafe_async(username, &password_hash, ubi_id).await?)
    }

    async fn register_user_unsafe_async(&self, username: &str, password: &str, ubi_id: Option<&str>) -> sqlx::Result<()> {
        sqlx::query("INSERT INTO users (username, password_hash, ubi_id, name_key, token_epoch, tickets_after) VALUES (?, ?, ?, ?, ?, unixepoch())")
            .bind(username)
            .bind(password)
            .bind(ubi_id)
            .bind(name_key(username))
            .bind((rand::random::<i64>() & i64::MAX).max(1))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Whether a game ticket for `user_id` that's good until `valid_until` (and so was issued
    /// `lifetime` seconds before) may still connect: the account is there, not banned, and
    /// the ticket isn't from before its password changed or it was banned.
    pub fn ticket_accepted(&self, user_id: u32, valid_until: u64, lifetime: u64) -> Result<bool> {
        let after: Option<i64> = run(sqlx::query_scalar("SELECT tickets_after FROM users WHERE id = ?").bind(user_id).fetch_optional(&self.pool))??;
        let Some(after) = after else { return Ok(false) };
        let issued = valid_until.saturating_sub(lifetime);
        Ok(issued >= u64::try_from(after).unwrap_or(0) && !self.banned(user_id)?)
    }

    pub fn find_password_for_user(&self, user_id: u32) -> Result<Option<String>> {
        let password = run(sqlx::query_as::<_, (Option<String>,)>("SELECT password FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool))??
        .and_then(|row| row.0);
        Ok(password)
    }

    pub fn find_user_by_ubi_id(&self, ubi_id: &str) -> Result<Option<User>> {
        run(self.find_user_by_ubi_id_async(ubi_id))?
    }

    pub async fn find_user_by_ubi_id_async(&self, ubi_id: &str) -> Result<Option<User>> {
        Ok(sqlx::query_as("SELECT id, username, ubi_id, is_online FROM users WHERE ubi_id = ?")
            .bind(ubi_id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn find_user_by_id_async(&self, id: u32) -> Result<Option<User>> {
        Ok(sqlx::query_as("SELECT id, username, ubi_id, is_online FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub fn find_user_id_by_name(&self, username: &str) -> Result<Option<u32>> {
        let uid = run(sqlx::query_as::<_, (u32,)>("SELECT id FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool))??
        .map(|row| row.0);
        Ok(uid)
    }

    pub fn find_ubi_id_by_user_id(&self, user_id: u32) -> Result<Option<String>> {
        run(self.find_ubi_id_by_user_id_async(user_id))?
    }

    pub async fn find_ubi_id_by_user_id_async(&self, user_id: u32) -> Result<Option<String>> {
        let ubi_id = sqlx::query_as::<_, (Option<String>,)>("SELECT ubi_id FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .and_then(|row| row.0);
        Ok(ubi_id)
    }

    pub fn find_username_by_user_id(&self, user_id: u32) -> Result<Option<String>> {
        run(self.find_username_by_user_id_async(user_id))?
    }

    pub async fn find_username_by_user_id_async(&self, user_id: u32) -> Result<Option<String>> {
        let ubi_id = sqlx::query_as::<_, (Option<String>,)>("SELECT username FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .and_then(|row| row.0);
        Ok(ubi_id)
    }

    pub fn find_user_id_by_ubi_id(&self, ubi_id: &str) -> Result<Option<u32>> {
        run(self.find_user_id_by_ubi_id_async(ubi_id))?
    }

    pub async fn find_user_id_by_ubi_id_async(&self, ubi_id: &str) -> Result<Option<u32>> {
        let uid = sqlx::query_as::<_, (u32,)>("SELECT id FROM users WHERE ubi_id = ?")
            .bind(ubi_id)
            .fetch_optional(&self.pool)
            .await?
            .map(|row| row.0);
        Ok(uid)
    }

    pub fn create_user_session(&self, user_id: u32, key: &[u8]) -> Result<()> {
        use std::fmt::Write;
        let mut s = String::new();
        for c in key {
            write!(&mut s, "{c:02X}")?;
        }
        run(async {
            // Each ticket request adds one; keep the newest few, not one per request forever.
            sqlx::query("DELETE FROM user_sessions WHERE user_id = ? AND id NOT IN (SELECT id FROM user_sessions WHERE user_id = ? ORDER BY created_at DESC LIMIT 3)")
                .bind(user_id)
                .bind(user_id)
                .execute(&self.pool)
                .await?;
            sqlx::query("INSERT INTO user_sessions (id, user_id) VALUES (?, ?)")
                .bind(s)
                .bind(user_id)
                .execute(&self.pool)
                .await
        })??;

        Ok(())
    }

    /// Marks `user_id` online: they have a signed-in connection to the game
    /// service. A ticket alone (the launcher's connection test, a sign-in that
    /// went no further) doesn't count; the connection closing or expiring ends it
    /// (`delete_user_session`).
    pub fn set_online(&self, user_id: u32) -> Result<()> {
        run(async { sqlx::query("UPDATE users SET is_online=1 WHERE id=?").bind(user_id).execute(&self.pool).await })??;
        Ok(())
    }

    pub fn delete_user_session(&self, user_id: u32) -> Result<()> {
        run(async {
            // Their game is gone: their time in any match ends (R2).
            self.close_stints(players::Stints::User(user_id), players::StintEnd::Now).await?;
            sqlx::query("DELETE FROM station_urls WHERE user_id = ?").bind(user_id).execute(&self.pool).await?;
            // Their game is gone: it's in nobody's match or party now, as a guest or as a
            // participant, and a room whose host had left before them, with nobody else in it,
            // ends (see `leave_game_session`).
            //
            // Participants too: a player the server put in a room the game then never got
            // into (the friend search adds them before answering, `search_sessions_with_participants`)
            // has no host's game to remove them, and stayed counted after signing out. Cloud's
            // match 965 (na1, 5 Dec 2026) showed 8/8 with seven in it for over an hour, and
            // two host migrations carried the signed-out player into the next rooms.
            sqlx::query(
                "UPDATE game_sessions SET destroyed_at = CURRENT_TIMESTAMP
                 WHERE destroyed_at IS NULL
                   AND id IN (SELECT game_id FROM guests WHERE user_id = ?1 UNION SELECT game_id FROM participants WHERE user_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM participants p WHERE p.game_id = game_sessions.id AND p.user_id != ?1)
                   AND NOT EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = game_sessions.id AND gu.user_id != ?1)",
            )
            .bind(user_id)
            .execute(&self.pool)
            .await?;
            sqlx::query("DELETE FROM guests WHERE user_id = ?").bind(user_id).execute(&self.pool).await?;
            // Only from others' rooms still open: an ended one keeps who was in it, and their own
            // end just below with them in it, as before.
            sqlx::query("DELETE FROM participants WHERE user_id = ?1 AND game_id IN (SELECT id FROM game_sessions WHERE destroyed_at IS NULL AND creator_id != ?1)")
                .bind(user_id)
                .execute(&self.pool)
                .await?;
            // Only the sessions still open: one that ended keeps its end (a finished match's length).
            sqlx::query("UPDATE game_sessions SET destroyed_at=CURRENT_TIMESTAMP WHERE creator_id = ? AND destroyed_at IS NULL")
                .bind(user_id)
                .execute(&self.pool)
                .await?;
            sqlx::query("DELETE FROM user_sessions WHERE user_id = ?").bind(user_id).execute(&self.pool).await?;
            // Matches that just ended with them: the others' time in them ends too.
            self.close_stints(players::Stints::EndedGames, players::StintEnd::Now).await?;
            // They're gone: friends must no longer see a session to join.
            sqlx::query("DELETE FROM advertised_sessions WHERE user_id = ?").bind(user_id).execute(&self.pool).await?;
            // Only called once the user's last game connection is gone.
            sqlx::query("UPDATE users SET is_online=0 WHERE id=?").bind(user_id).execute(&self.pool).await
        })??;

        Ok(())
    }

    pub fn invalidate_sessions(&self) -> Result<()> {
        run(async {
            // Time in matches ended when the server last marked it, not now: it was down since
            // (R2). Before the sessions go, and their match_players rows with them.
            self.close_stints(players::Stints::All, players::StintEnd::LastSeen).await?;
            sqlx::query("DELETE FROM station_urls").execute(&self.pool).await?;
            sqlx::query("DELETE FROM user_sessions").execute(&self.pool).await?;
            // Nothing survives a restart: no game session is live and every
            // pending invite points at one that's gone. Upstream only marked
            // sessions destroyed, so the tables grew forever.
            sqlx::query("DELETE FROM participants").execute(&self.pool).await?;
            sqlx::query("DELETE FROM guests").execute(&self.pool).await?;
            sqlx::query("DELETE FROM game_session_invites").execute(&self.pool).await?;
            sqlx::query("DELETE FROM advertised_sessions").execute(&self.pool).await?;
            // Matches the coordinator hasn't taken stay (ended now), until it has.
            sqlx::query("UPDATE game_sessions SET destroyed_at = CURRENT_TIMESTAMP WHERE destroyed_at IS NULL")
                .execute(&self.pool)
                .await?;
            sqlx::query(&format!("DELETE FROM game_sessions WHERE {}", players::DONE_WITH)).execute(&self.pool).await?;
            sqlx::query("DELETE FROM invites").execute(&self.pool).await?;
            sqlx::query("UPDATE users SET is_online=0").execute(&self.pool).await
        })??;

        Ok(())
    }

    pub fn create_game_session(&self, user_id: u32, type_id: u32, attributes: String) -> Result<u32> {
        let id = run(sqlx::query("INSERT INTO game_sessions (type_id, creator_id, attributes) VALUES (?, ?, ?)")
            .bind(type_id)
            .bind(user_id)
            .bind(attributes)
            .execute(&self.pool))??
        .last_insert_rowid();

        #[allow(clippy::cast_possible_truncation)]
        #[allow(clippy::cast_sign_loss)]
        Ok(id as u32)
    }

    /// A session's attributes, raw as stored.
    pub fn game_session_attributes(&self, type_id: u32, session_id: u32) -> Result<Option<String>> {
        let row: Option<(String,)> = run(sqlx::query_as("SELECT attributes FROM game_sessions WHERE id = ? AND type_id = ?")
            .bind(session_id)
            .bind(type_id)
            .fetch_optional(&self.pool))??;
        Ok(row.map(|(a,)| a))
    }

    /// Splits the caller off into a fresh session carrying the same attributes.
    ///
    /// The client uses this to detach from whatever group it was in before joining somewhere
    /// else: it abandons its session, splits it, and then adds itself to whatever key came
    /// back. Answering with the key it just abandoned - as this used to - sends it straight
    /// back into the session it was trying to leave.
    ///
    /// Returns `None` when the session is unknown, so the caller can fall back to the old
    /// echo behaviour rather than inventing a session out of nothing.
    pub fn split_game_session(&self, user_id: u32, type_id: u32, session_id: u32) -> Result<Option<u32>> {
        let attributes: Option<(String,)> = run(sqlx::query_as("SELECT attributes FROM game_sessions WHERE id = ? AND type_id = ?")
            .bind(session_id)
            .bind(type_id)
            .fetch_optional(&self.pool))??;
        let Some((attributes,)) = attributes else {
            return Ok(None);
        };
        let new_id = self.create_game_session(user_id, type_id, attributes)?;
        self.add_participants(type_id, new_id, vec![], vec![user_id])?;
        // The copy is as private as the session it came from until its new host announces it
        // (the searches read a room's privacy from its host's announcement): an invite-only
        // party or match was open to anyone for that moment. The splitter's own announcement of
        // the old session goes first, else its host's.
        run(sqlx::query(
            "INSERT INTO advertised_sessions (user_id, session_id, invite_only, session_data, updated_at)
             SELECT ?1, ?2, 1, a.session_data, CURRENT_TIMESTAMP
             FROM advertised_sessions a INNER JOIN game_sessions g ON g.id = ?3
             WHERE a.session_id = ?3 AND a.invite_only = 1 AND a.user_id IN (g.creator_id, ?1)
             ORDER BY a.user_id = ?1 DESC LIMIT 1
             ON CONFLICT(user_id) DO UPDATE SET
                session_id = excluded.session_id,
                invite_only = 1,
                session_data = excluded.session_data,
                updated_at = CURRENT_TIMESTAMP",
        )
        .bind(user_id)
        .bind(new_id)
        .bind(session_id)
        .execute(&self.pool))??;
        info!(self.logger, "split session {session_id} of user {user_id} into new session {new_id}");
        Ok(Some(new_id))
    }

    /// A host migration: `user_id`, a member of `session_id` who isn't its host, takes it
    /// over. Splits it as [`Self::split_game_session`] does, and moves its other members
    /// (participants and guests, as they were) into the new session with them; not its old
    /// host, who is the one leaving. Returns the new session and who moved, or `None` when
    /// the session is unknown.
    ///
    /// The game's migration (`StateMigrateHost`, `StateMigrateHostAddParticipant`) is run by
    /// the new host alone, and adds nobody but itself: the others' games make no server call
    /// and simply follow the new host over Storm. Splitting off the new host alone left
    /// them in the old session under a host who was gone, where nobody could find them.
    pub fn migrate_game_session(&self, user_id: u32, type_id: u32, session_id: u32) -> Result<Option<(u32, Vec<u32>)>> {
        let Some(new_id) = self.split_game_session(user_id, type_id, session_id)? else {
            return Ok(None);
        };
        let (moved, _) = self.move_members(session_id, new_id, user_id, None, &[])?;
        info!(self.logger, "host migration of session {session_id}: {user_id} hosts {new_id}, {moved:?} moved along");
        Ok(Some((new_id, moved)))
    }

    /// A host migration moved `session_id` on to `new_id` under `new_host`, and its old host is
    /// gone: the invitations still pending for it go to the new session, from the new host
    /// where the old host sent them (the invitation holds only while its sender hosts the room,
    /// see `invite_holds_sql`). Returns how many were moved.
    pub fn rebind_invites(&self, session_id: u32, new_id: u32, new_host: u32) -> Result<u64> {
        run(async {
            let mut tx = self.pool.begin().await?;
            let old_host: Option<u32> = sqlx::query_scalar("SELECT creator_id FROM game_sessions WHERE id = ?")
                .bind(session_id)
                .fetch_optional(&mut *tx)
                .await?;
            let moved = sqlx::query(
                "UPDATE invites SET session_id = ?1, sender = CASE WHEN sender = ?3 THEN ?2 ELSE sender END
                 WHERE session_id = ?4 AND consumed_at IS NULL",
            )
            .bind(new_id)
            .bind(new_host)
            .bind(old_host.unwrap_or(new_host))
            .bind(session_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            sqlx::query("UPDATE OR IGNORE game_session_invites SET session_id = ?1, sender = CASE WHEN sender = ?3 THEN ?2 ELSE sender END WHERE session_id = ?4")
                .bind(new_id)
                .bind(new_host)
                .bind(old_host.unwrap_or(new_host))
                .bind(session_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok::<_, eyre::Error>(moved)
        })?
    }

    /// Moves the members of `session_id` (participants and guests, as they were) into
    /// `new_id`, the session `new_host` took it over as: all of them but its old host,
    /// `new_host` and those in `except`, or only `only` (when it's in it and not in `except`).
    /// The old session ends when nobody is left in it. Returns who moved, and whether the old
    /// session ended.
    pub fn move_members(&self, session_id: u32, new_id: u32, new_host: u32, only: Option<u32>, except: &[u32]) -> Result<(Vec<u32>, bool)> {
        run(async {
            let mut tx = self.pool.begin().await?;
            let creator: Option<u32> = sqlx::query_scalar("SELECT creator_id FROM game_sessions WHERE id = ?")
                .bind(session_id)
                .fetch_optional(&mut *tx)
                .await?;
            let creator = creator.unwrap_or(new_host);
            // Everyone but the two and `except` (numbers, written in as they are), or (`?4` not
            // NULL) only `only`.
            let except: String = except.iter().map(|id| format!(", {id}")).collect();
            let filter = format!("game_id = ?1 AND user_id NOT IN (?2, ?3{except}) AND (?4 IS NULL OR user_id = ?4)");
            let mut moved: Vec<u32> = sqlx::query_scalar(&format!("SELECT user_id FROM participants WHERE {filter} UNION SELECT user_id FROM guests WHERE {filter}"))
                .bind(session_id)
                .bind(new_host)
                .bind(creator)
                .bind(only)
                .fetch_all(&mut *tx)
                .await?;
            moved.sort_unstable();
            moved.dedup();
            sqlx::query(&format!(
                "INSERT OR IGNORE INTO participants (game_id, user_id, joined_after)
                 SELECT ?5, user_id, joined_after FROM participants WHERE {filter}"
            ))
            .bind(session_id)
            .bind(new_host)
            .bind(creator)
            .bind(only)
            .bind(new_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(&format!(
                "INSERT OR IGNORE INTO guests (game_id, user_id, joined_at)
                 SELECT ?5, user_id, joined_at FROM guests WHERE {filter}"
            ))
            .bind(session_id)
            .bind(new_host)
            .bind(creator)
            .bind(only)
            .bind(new_id)
            .execute(&mut *tx)
            .await?;
            for table in ["participants", "guests"] {
                sqlx::query(&format!("DELETE FROM {table} WHERE {filter}"))
                    .bind(session_id)
                    .bind(new_host)
                    .bind(creator)
                    .bind(only)
                    .execute(&mut *tx)
                    .await?;
            }
            for &member in &moved {
                sqlx::query("INSERT OR IGNORE INTO past_members (game_id, user_id) VALUES (?, ?)")
                    .bind(new_id)
                    .bind(member)
                    .execute(&mut *tx)
                    .await?;
            }
            let left: i64 = sqlx::query_scalar("SELECT (SELECT COUNT(*) FROM participants WHERE game_id = ?1) + (SELECT COUNT(*) FROM guests WHERE game_id = ?1)")
                .bind(session_id)
                .fetch_one(&mut *tx)
                .await?;
            let ended = !moved.is_empty()
                && left == 0
                && sqlx::query("UPDATE game_sessions SET destroyed_at = CURRENT_TIMESTAMP WHERE id = ? AND destroyed_at IS NULL")
                    .bind(session_id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                    > 0;
            // The members moved on: their time in this match ends (R2), and everyone's if it did.
            for &member in &moved {
                players::close_stints(&mut tx, players::Stints::UserInGame(member, session_id), players::StintEnd::Now).await?;
            }
            if ended {
                players::close_stints(&mut tx, players::Stints::Game(session_id), players::StintEnd::Now).await?;
            }
            tx.commit().await?;
            Ok::<_, eyre::Error>((moved, ended))
        })?
    }

    /// Whether `user_id` has a signed-in game connection ([`Self::set_online`]).
    pub fn is_online(&self, user_id: u32) -> Result<bool> {
        let online: Option<bool> = run(sqlx::query_scalar("SELECT is_online = 1 FROM users WHERE id = ?").bind(user_id).fetch_optional(&self.pool))??;
        Ok(online.unwrap_or(false))
    }

    pub fn update_game_session(&self, type_id: u32, game_id: u32, attributes: String) -> Result<()> {
        let _id = run(sqlx::query("UPDATE game_sessions SET attributes = ? WHERE id = ? AND type_id = ?")
            .bind(attributes)
            .bind(game_id)
            .bind(type_id)
            .execute(&self.pool))??;

        Ok(())
    }

    /// Open sessions of a type for matchmaking, newest first, at most `limit` (`None`: all
    /// of them), without their participants (see [`Self::with_participants`]).
    ///
    /// Only sessions someone could join: live, their host in them, not `exclude_user`'s own,
    /// and not invite-only (a private match is reached through its invitation, and listing
    /// it handed its players' addresses to anyone). Invite-only is what the host's game
    /// announced, or a room with private seats only ([`PRIVATE_SEATS_ONLY`]): the game
    /// announces its lobby, never its private match, which Find Teammate then offered.
    ///
    /// Nor a room full at its current size ([`room_full_sql`]): its host refuses the join
    /// (d15_HB, eu1 2026-10-09, was offered a full co-op room twice), and it took a result
    /// the player could have used. Hidden only while full: the host raising the size, or
    /// someone leaving, brings it back in the next search.
    pub fn search_sessions(&self, type_id: u32, exclude_user: u32, limit: Option<u32>) -> Result<Vec<GameSession>> {
        Ok(run(sqlx::query_as(&format!(
            r"
            SELECT g.type_id AS session_type, g.id AS session_id, g.creator_id, COALESCE(g.attributes, '') AS attributes
            FROM game_sessions g
            WHERE g.type_id = ? AND g.creator_id != ? AND g.destroyed_at IS NULL
              AND EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = g.creator_id)
              AND NOT EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1)
              AND NOT {PRIVATE_SEATS_ONLY}
              AND NOT {full}
            ORDER BY g.id DESC
            LIMIT ?
            ",
            full = room_full_sql()
        ))
        .bind(type_id)
        .bind(exclude_user)
        .bind(limit.map_or(-1, i64::from))
        .fetch_all(&self.pool))??)
    }

    /// Fills in the sessions' participants, with station URLs as `urls` says: two queries
    /// for all of them, where there were two per session and participant.
    pub fn with_participants(&self, sessions: Vec<GameSession>, urls: UrlsFor) -> Result<Vec<GameSession>> {
        run(self.with_participants_async(sessions, urls))?
    }

    pub async fn with_participants_async(&self, mut sessions: Vec<GameSession>, urls: UrlsFor) -> Result<Vec<GameSession>> {
        if sessions.is_empty() {
            return Ok(sessions);
        }
        // Participants, then guests (who joined a public match: the game sees them in it, as it
        // did on the original servers, where a join made a participant).
        let mut query = sqlx::QueryBuilder::new(
            "SELECT game_id, user_id, username, k FROM (
               SELECT p.game_id, p.user_id, u.username, 0 AS k, p.rowid AS o FROM participants p JOIN users u ON u.id = p.user_id WHERE p.game_id IN (",
        );
        let mut ids = query.separated(",");
        for session in &sessions {
            ids.push_bind(session.session_id);
        }
        query.push(") UNION ALL SELECT gu.game_id, gu.user_id, u.username, 1, gu.joined_at FROM guests gu JOIN users u ON u.id = gu.user_id WHERE gu.game_id IN (");
        let mut ids = query.separated(",");
        for session in &sessions {
            ids.push_bind(session.session_id);
        }
        query.push(")) ORDER BY k, o, user_id");
        let members: Vec<(u32, u32, String, i64)> = query.build_query_as().fetch_all(&self.pool).await?;
        // Guests are listed, never with their addresses: whoever searches gets the host's (and
        // the participants', as before); a guest's reach the others through the host.
        let guests: std::collections::HashSet<(u32, u32)> = members.iter().filter(|m| m.3 == 1).map(|m| (m.0, m.1)).collect();
        for (game_id, user_id, name, _) in members {
            if let Some(session) = sessions.iter_mut().find(|s| s.session_id == game_id) {
                session.participants.push(Participant {
                    user_id,
                    name,
                    station_urls: vec![],
                });
            }
        }

        let wanted = |session: &GameSession, p: &Participant| {
            !guests.contains(&(session.session_id, p.user_id))
                && match urls {
                    UrlsFor::Hosts => p.user_id == session.creator_id,
                    UrlsFor::AllBut(user) => p.user_id != user,
                }
        };
        let mut users: Vec<u32> = sessions.iter().flat_map(|s| s.participants.iter().filter(|p| wanted(s, p)).map(|p| p.user_id)).collect();
        users.sort_unstable();
        users.dedup();
        if users.is_empty() {
            return Ok(sessions);
        }
        let mut query = sqlx::QueryBuilder::new("SELECT user_id, url FROM station_urls WHERE user_id IN (");
        let mut ids = query.separated(",");
        for user in &users {
            ids.push_bind(*user);
        }
        query.push(") ORDER BY rowid");
        let rows: Vec<(u32, String)> = query.build_query_as().fetch_all(&self.pool).await?;
        for session in &mut sessions {
            let creator = session.creator_id;
            for p in &mut session.participants {
                let keep = !guests.contains(&(session.session_id, p.user_id))
                    && match urls {
                        UrlsFor::Hosts => p.user_id == creator,
                        UrlsFor::AllBut(user) => p.user_id != user,
                    };
                if keep {
                    p.station_urls = rows.iter().filter(|(u, _)| *u == p.user_id).map(|(_, url)| url.clone()).collect();
                }
            }
        }
        Ok(sessions)
    }

    /// Which of these sessions are invite-only: announced so by their hosts, or
    /// with private seats only ([`PRIVATE_SEATS_ONLY`]).
    pub fn invite_only_among(&self, session_ids: &[u32]) -> Result<Vec<u32>> {
        run(self.invite_only_among_async(session_ids))?
    }

    pub async fn invite_only_among_async(&self, session_ids: &[u32]) -> Result<Vec<u32>> {
        if session_ids.is_empty() {
            return Ok(vec![]);
        }
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT g.id FROM game_sessions g WHERE (EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1) OR {PRIVATE_SEATS_ONLY}) AND g.id IN ("
        ));
        let mut ids = query.separated(",");
        for id in session_ids {
            ids.push_bind(*id);
        }
        query.push(") ORDER BY g.id");
        Ok(query.build_query_scalar().fetch_all(&self.pool).await?)
    }

    /// How many are in each of these sessions (participants and guests, as a room's fullness
    /// counts them), by session; a session not found isn't in it.
    pub fn member_counts(&self, session_ids: &[u32]) -> Result<HashMap<u32, u32>> {
        if session_ids.is_empty() {
            return Ok(HashMap::new());
        }
        run(async {
            let mut query = sqlx::QueryBuilder::new(format!("SELECT g.id, {MEMBERS_SQL} FROM game_sessions g WHERE g.id IN ("));
            let mut ids = query.separated(",");
            for id in session_ids {
                ids.push_bind(*id);
            }
            query.push(")");
            let rows: Vec<(u32, i64)> = query.build_query_as().fetch_all(&self.pool).await?;
            Ok::<_, eyre::Error>(rows.into_iter().map(|(id, n)| (id, u32::try_from(n.max(0)).unwrap_or(u32::MAX))).collect())
        })?
    }

    /// Which of these players host a live private match (a match room, `113 => 0`, with private
    /// seats only). A host's game goes on advertising its party while it hosts one (the gamebox,
    /// 2026-11-06: gbox1 advertised party 11 while hosting private match 14), so the friend
    /// list's private-match mark, which a party's leader goes by to take the party along, can't
    /// come from the advertised session alone.
    pub async fn private_match_hosts_among_async(&self, user_ids: &[u32]) -> Result<Vec<u32>> {
        if user_ids.is_empty() {
            return Ok(vec![]);
        }
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT DISTINCT g.creator_id FROM game_sessions g WHERE g.destroyed_at IS NULL AND {} = 0 AND {PRIVATE_SEATS_ONLY} AND g.creator_id IN (",
            attribute_sql(113)
        ));
        let mut ids = query.separated(",");
        for id in user_ids {
            ids.push_bind(*id);
        }
        query.push(")");
        Ok(query.build_query_scalar().fetch_all(&self.pool).await?)
    }

    /// Which of these sessions are matches (room kind 0, `113 => 0`), not parties: the friend
    /// list tells a private match from an invite-only party by it.
    pub async fn matches_among_async(&self, session_ids: &[u32]) -> Result<Vec<u32>> {
        if session_ids.is_empty() {
            return Ok(vec![]);
        }
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT g.id FROM game_sessions g WHERE g.destroyed_at IS NULL AND {} = 0 AND g.id IN (",
            attribute_sql(113)
        ));
        let mut ids = query.separated(",");
        for id in session_ids {
            ids.push_bind(*id);
        }
        query.push(") ORDER BY g.id");
        Ok(query.build_query_scalar().fetch_all(&self.pool).await?)
    }

    /// Which of `session_ids` have someone `me` blocked in them (a participant, the host among
    /// them, or a guest): quick match leaves them out (the 0.5.0 plan's L2).
    pub fn with_blocked_among(&self, me: u32, session_ids: &[u32]) -> Result<Vec<u32>> {
        run(self.with_block_among_async(me, session_ids, false))?
    }

    /// [`Self::with_blocked_among`], from async code (JoinRoom).
    pub async fn with_blocked_among_async(&self, me: u32, session_ids: &[u32]) -> Result<Vec<u32>> {
        self.with_block_among_async(me, session_ids, false).await
    }

    /// Which of `session_ids` have someone in them who blocked `me`: quick match leaves them out
    /// too, without a word (0.5.7: a blocked player's search found the blocker's lobby and joined
    /// it, Tea_bag's report of 29 Nov; the Matches tab already left such matches out).
    pub fn with_blocker_among(&self, me: u32, session_ids: &[u32]) -> Result<Vec<u32>> {
        run(self.with_block_among_async(me, session_ids, true))?
    }

    /// [`Self::with_blocker_among`], from async code (JoinRoom).
    pub async fn with_blocker_among_async(&self, me: u32, session_ids: &[u32]) -> Result<Vec<u32>> {
        self.with_block_among_async(me, session_ids, true).await
    }

    /// The sessions with a block between `me` and someone in them: `me`'s own (`me` blocked
    /// them), or `theirs` (they blocked `me`).
    async fn with_block_among_async(&self, me: u32, session_ids: &[u32], theirs: bool) -> Result<Vec<u32>> {
        if session_ids.is_empty() {
            return Ok(vec![]);
        }
        let (mine_col, member_col) = if theirs { ("r.other_id", "r.user_id") } else { ("r.user_id", "r.other_id") };
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT g.id FROM game_sessions g WHERE EXISTS (
               SELECT 1 FROM relationships r WHERE {mine_col} = "
        ));
        query.push_bind(me);
        query.push(format!(
            " AND r.kind = 'block' AND (
                 {member_col} IN (SELECT p.user_id FROM participants p WHERE p.game_id = g.id)
                 OR {member_col} IN (SELECT gu.user_id FROM guests gu WHERE gu.game_id = g.id)))
             AND g.id IN ("
        ));
        let mut ids = query.separated(",");
        for id in session_ids {
            ids.push_bind(*id);
        }
        query.push(") ORDER BY g.id");
        Ok(query.build_query_scalar().fetch_all(&self.pool).await?)
    }

    pub fn add_participants(&self, _type_id: u32, session_id: u32, private_participants: Vec<u32>, public_participants: Vec<u32>) -> Result<()> {
        if private_participants.is_empty() && public_participants.is_empty() {
            warn!(self.logger, "Empty participant list");
            return Ok(());
        }
        // A guest made a participant is one, listed once.
        let added: Vec<u32> = private_participants.iter().chain(&public_participants).copied().collect();
        let mut builder = sqlx::QueryBuilder::new("INSERT OR REPLACE INTO participants (game_id, user_id, joined_after) ");

        builder.push_values(
            private_participants.into_iter().chain(public_participants).map(|user_id| (session_id, user_id)),
            |mut b, (session_id, user_id)| {
                b.push_bind(session_id).push_bind(user_id).push("(SELECT COALESCE(MAX(id), 0) FROM game_sessions)");
            },
        );
        let query = builder.build();
        debug!(self.logger, "SQL: {}", query.sql());
        run(query.execute(&self.pool))??;
        for user_id in added {
            run(sqlx::query("DELETE FROM guests WHERE game_id = ? AND user_id = ?")
                .bind(session_id)
                .bind(user_id)
                .execute(&self.pool))??;
            self.note_past_member(session_id, user_id)?;
        }
        Ok(())
    }

    /// Notes that `user_id` is in `session_id` (see the `past_members` table).
    fn note_past_member(&self, session_id: u32, user_id: u32) -> Result<()> {
        run(sqlx::query("INSERT OR IGNORE INTO past_members (game_id, user_id) VALUES (?, ?)")
            .bind(session_id)
            .bind(user_id)
            .execute(&self.pool))??;
        Ok(())
    }

    /// Whether `user_id` has been in session `session_id` at any time, as a participant or a
    /// guest, whether or not they still are.
    pub fn was_member(&self, session_id: u32, user_id: u32) -> Result<bool> {
        let n: i64 = run(sqlx::query_scalar("SELECT COUNT(*) FROM past_members WHERE game_id = ? AND user_id = ?")
            .bind(session_id)
            .bind(user_id)
            .fetch_one(&self.pool))??;
        Ok(n > 0)
    }

    pub async fn remove_participants_async(&self, _type_id: u32, session_id: u32, participants: Vec<u32>) -> Result<()> {
        let stmt = self.pool.prepare("DELETE FROM participants WHERE game_id = ? AND user_id = ?").await?;

        let guest = self.pool.prepare("DELETE FROM guests WHERE game_id = ? AND user_id = ?").await?;
        for p in participants {
            stmt.query().bind(session_id).bind(p).execute(&self.pool).await?;
            guest.query().bind(session_id).bind(p).execute(&self.pool).await?;
            // Out of it: their time in it ends (R2).
            self.close_stints(players::Stints::UserInGame(p, session_id), players::StintEnd::Now).await?;
        }
        Ok(())
    }

    /// Notes that `user_id` joined `session_id` with JoinSession (see the `guests` table).
    /// Not for its host or a participant, nor a session that's over; and, unless `invited`,
    /// only a public session (its host in it, not invite-only as its host announced, not
    /// private seats only): JoinSession names any id, and a guest may be probed to the
    /// others. Whether it was noted.
    ///
    /// Full or not: JoinSession comes once the host's game let them in, so there was a seat,
    /// whatever this count said (it misses who came with a party, and keeps who left unseen).
    /// Refusing them here undercounted the match from then on (eu1, 0.4.4's first 40 h: 16 of
    /// 121 players joining from a search, against 1 of 31 before), and searches offered it
    /// full (Joni74, Quam's room 165: ten times). One match at a time still stops an account
    /// hiding lobbies by joining them.
    pub fn add_guest(&self, session_id: u32, user_id: u32, invited: bool) -> Result<bool> {
        run(async {
            let added = sqlx::query(&format!(
                "INSERT OR IGNORE INTO guests (game_id, user_id, joined_at)
                 SELECT g.id, ?1, unixepoch() FROM game_sessions g
                 WHERE g.id = ?2 AND g.destroyed_at IS NULL AND g.creator_id != ?1
                   AND NOT EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                   AND (?3 OR (EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = g.creator_id)
                        AND NOT EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1)
                        AND NOT {PRIVATE_SEATS_ONLY}))"
            ))
            .bind(user_id)
            .bind(session_id)
            .bind(invited)
            .execute(&self.pool)
            .await?
            .rows_affected()
                > 0;
            // A player is a guest of one match (and one party) at a time: joining another
            // leaves the last. Guests count towards a room being full ([`room_full_sql`]),
            // which hides it from matchmaking, so one account joining room after room would
            // otherwise hide every public lobby from everyone else. The friend search's
            // pre-add puts a player among a room's participants before their game joins:
            // left there, a join that finishes elsewhere leaves them counted in both (a
            // ghost seat). So leave every other open room of the kind, participant or guest,
            // and end one nobody is left in.
            if added {
                let kind = attribute_sql(113);
                let kind_of_this = kind.replace("g.attributes", "t.attributes");
                let others: Vec<u32> = sqlx::query_scalar(&format!(
                    "SELECT g.id FROM game_sessions g
                     WHERE g.destroyed_at IS NULL AND g.id != ?2 AND g.creator_id != ?1
                       AND {kind} = (SELECT {kind_of_this} FROM game_sessions t WHERE t.id = ?2)
                       AND (EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                            OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?1))"
                ))
                .bind(user_id)
                .bind(session_id)
                .fetch_all(&self.pool)
                .await?;
                for other in others {
                    sqlx::query("DELETE FROM participants WHERE game_id = ? AND user_id = ?")
                        .bind(other)
                        .bind(user_id)
                        .execute(&self.pool)
                        .await?;
                    sqlx::query("DELETE FROM guests WHERE game_id = ? AND user_id = ?")
                        .bind(other)
                        .bind(user_id)
                        .execute(&self.pool)
                        .await?;
                    // Out of it: their time in it ends (R2).
                    self.close_stints(players::Stints::UserInGame(user_id, other), players::StintEnd::Now).await?;
                    let left: i64 = sqlx::query_scalar("SELECT (SELECT COUNT(*) FROM participants WHERE game_id = ?1) + (SELECT COUNT(*) FROM guests WHERE game_id = ?1)")
                        .bind(other)
                        .fetch_one(&self.pool)
                        .await?;
                    if left == 0 {
                        sqlx::query("UPDATE game_sessions SET destroyed_at = CURRENT_TIMESTAMP WHERE id = ? AND destroyed_at IS NULL")
                            .bind(other)
                            .execute(&self.pool)
                            .await?;
                    }
                }
                sqlx::query("INSERT OR IGNORE INTO past_members (game_id, user_id) VALUES (?, ?)")
                    .bind(session_id)
                    .bind(user_id)
                    .execute(&self.pool)
                    .await?;
            }
            Ok::<_, eyre::Error>(added)
        })?
    }

    pub fn remove_participants(&self, type_id: u32, session_id: u32, participants: Vec<u32>) -> Result<()> {
        run(self.remove_participants_async(type_id, session_id, participants))?
    }

    pub fn delete_game_session(&self, creator_id: u32, type_id: u32, session_id: u32) -> Result<u64> {
        Ok(run(
            sqlx::query("UPDATE game_sessions SET destroyed_at=CURRENT_TIMESTAMP WHERE creator_id = ? AND type_id = ? AND id = ?")
                .bind(creator_id)
                .bind(type_id)
                .bind(session_id)
                .execute(&self.pool),
        )??
        .rows_affected())
    }

    /// Ends `creator_id`'s rooms `sessions` that are still open; answers how many were.
    pub fn end_game_sessions(&self, creator_id: u32, sessions: &[u32]) -> Result<u64> {
        let mut ended = 0;
        for session_id in sessions {
            ended += run(
                sqlx::query("UPDATE game_sessions SET destroyed_at=CURRENT_TIMESTAMP WHERE creator_id = ? AND id = ? AND destroyed_at IS NULL")
                    .bind(creator_id)
                    .bind(session_id)
                    .execute(&self.pool),
            )??
            .rows_affected();
        }
        Ok(ended)
    }

    pub fn register_urls(&self, user_id: u32, urls: Vec<String>) -> Result<()> {
        if urls.is_empty() {
            warn!(self.logger, "Empty url list");
            return Ok(());
        }

        let mut builder = sqlx::QueryBuilder::new("INSERT OR REPLACE INTO station_urls (user_id, url) ");

        builder.push_values(urls.into_iter().map(|url| (user_id, url)), |mut b, (user_id, url)| {
            b.push_bind(user_id).push_bind(url);
        });
        let query = builder.build();
        debug!(self.logger, "SQL: {}", query.sql());
        run(async {
            query.execute(&self.pool).await?;
            // Registering again added to what was there, without end. Only the newest few
            // stay (a URL registered again counts as new).
            sqlx::query("DELETE FROM station_urls WHERE user_id = ? AND rowid NOT IN (SELECT rowid FROM station_urls WHERE user_id = ? ORDER BY rowid DESC LIMIT ?)")
                .bind(user_id)
                .bind(user_id)
                .bind(i64::from(MAX_STATION_URLS))
                .execute(&self.pool)
                .await
        })??;
        Ok(())
    }

    /// Players' accounts, for the admin list: not the server's own logins, nor
    /// upstream's sample accounts (no credentials: nobody can sign in to them).
    pub async fn list_users_async(&self) -> Result<Vec<User>> {
        Ok(
            sqlx::query_as("SELECT id, username, ubi_id, is_online FROM users WHERE ubi_id IS NOT NULL AND (password IS NOT NULL OR password_hash IS NOT NULL)")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// Publishes the game session a player is currently in, or clears it when `session_id`
    /// is `None`.
    ///
    /// Friends read this through [`list_users_async`]; it is what lets an accepted invitation
    /// find its destination.
    pub async fn set_advertised_session_async(&self, user_id: u32, session_id: Option<u32>, invite_only: bool, session_data: &[u8]) -> Result<()> {
        match session_id {
            Some(session_id) => {
                info!(
                    self.logger,
                    "user {user_id} advertises session {session_id} (invite_only={invite_only}, {} bytes of payload)",
                    session_data.len()
                );
                sqlx::query(
                    "INSERT INTO advertised_sessions (user_id, session_id, invite_only, session_data, updated_at)
                     VALUES (?, ?, ?, ?, CURRENT_TIMESTAMP)
                     ON CONFLICT(user_id) DO UPDATE SET
                        session_id = excluded.session_id,
                        invite_only = excluded.invite_only,
                        session_data = excluded.session_data,
                        updated_at = CURRENT_TIMESTAMP",
                )
                .bind(user_id)
                .bind(session_id)
                .bind(i32::from(invite_only))
                .bind(session_data.to_vec())
                .execute(&self.pool)
                .await?;
            }
            None => {
                info!(self.logger, "user {user_id} no longer advertises a session");
                sqlx::query("DELETE FROM advertised_sessions WHERE user_id = ?").bind(user_id).execute(&self.pool).await?;
            }
        }
        Ok(())
    }

    /// All currently advertised sessions, keyed by user: id, private flag and payload.
    pub async fn list_advertised_sessions_async(&self) -> Result<HashMap<u32, (u32, bool, Vec<u8>)>> {
        let rows: Vec<(u32, u32, i32, Option<Vec<u8>>)> = sqlx::query_as("SELECT user_id, session_id, invite_only, session_data FROM advertised_sessions")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(user_id, session_id, invite_only, data)| (user_id, (session_id, invite_only != 0, data.unwrap_or_default())))
            .collect())
    }

    /// Sessions the user currently hosts, newest first.
    ///
    /// Only sessions the game could actually be joined into are returned: not destroyed, the
    /// creator present as a participant, and station URLs registered. The caller picks which
    /// one an invitation should point at - the attributes decide whether it is a private room
    /// or an ordinary lobby, and that knowledge belongs in the protocol layer, not here.
    pub async fn find_host_sessions_async(&self, user_id: u32) -> Result<Vec<GameSession>> {
        Ok(sqlx::query_as(
            r"
            SELECT g.type_id AS session_type, g.id AS session_id, g.creator_id, g.attributes
            FROM game_sessions g
            INNER JOIN participants p ON p.game_id = g.id AND p.user_id = g.creator_id
            WHERE g.creator_id = ?
              AND g.destroyed_at IS NULL
            ORDER BY g.id DESC
            ",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// The host of the live match (room kind 0) `user_id` is in without hosting it, the newest if
    /// several: whose rules their game should have (0.5.2's R4).
    pub async fn match_host_of_async(&self, user_id: u32) -> Result<Option<u32>> {
        let query = format!(
            r"
            SELECT g.creator_id
            FROM game_sessions g
            WHERE g.creator_id != ?1
              AND g.destroyed_at IS NULL
              AND {kind} = 0
              AND (EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                   OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?1))
            ORDER BY g.id DESC LIMIT 1
            ",
            kind = attribute_sql(113)
        );
        Ok(sqlx::query_scalar(&query).bind(user_id).fetch_optional(&self.pool).await?)
    }

    /// The parties (room kind 1) `user_id` is a participant of without hosting them, their
    /// host still in them, newest first: where a member's invitation may lead (the invite
    /// handler checks the host trusts them). Not a party they're only a guest of: anyone may
    /// join one by its id.
    pub async fn member_parties_async(&self, user_id: u32) -> Result<Vec<GameSession>> {
        let query = format!(
            r"
            SELECT g.type_id AS session_type, g.id AS session_id, g.creator_id, g.attributes
            FROM game_sessions g
            INNER JOIN participants h ON h.game_id = g.id AND h.user_id = g.creator_id
            WHERE g.creator_id != ?1
              AND g.destroyed_at IS NULL
              AND {kind} = 1
              AND EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
            ORDER BY g.id DESC
            ",
            kind = attribute_sql(113)
        );
        Ok(sqlx::query_as(&query).bind(user_id).fetch_all(&self.pool).await?)
    }

    /// The parties (room kind 1) `host` hosts and is in, with who else is in each (participants
    /// and guests): `(session type, session, members)`, newest first.
    pub fn hosted_parties(&self, host: u32) -> Result<Vec<(u32, u32, Vec<u32>)>> {
        let query = format!(
            r"
            SELECT g.type_id, g.id
            FROM game_sessions g
            INNER JOIN participants h ON h.game_id = g.id AND h.user_id = g.creator_id
            WHERE g.creator_id = ?1
              AND g.destroyed_at IS NULL
              AND {kind} = 1
            ORDER BY g.id DESC
            ",
            kind = attribute_sql(113)
        );
        run(async {
            let parties: Vec<(u32, u32)> = sqlx::query_as(&query).bind(host).fetch_all(&self.pool).await?;
            let mut out = Vec::with_capacity(parties.len());
            for (type_id, id) in parties {
                let members: Vec<u32> = sqlx::query_scalar(
                    "SELECT user_id FROM participants WHERE game_id = ?1 AND user_id != ?2 UNION SELECT user_id FROM guests WHERE game_id = ?1 AND user_id != ?2",
                )
                .bind(id)
                .bind(host)
                .fetch_all(&self.pool)
                .await?;
                out.push((type_id, id, members));
            }
            Ok::<_, eyre::Error>(out)
        })?
    }

    /// Asks `member` back into `leader`'s party `session_id`: an ordinary invitation from the party's
    /// host (it holds while the host hosts the room, even for a party announced invite-only, which a
    /// join request ([`Self::add_join_request`]) is refused). The caller marks it as one the game
    /// takes without a click ([`crate::escorts::mark_return_invite`]).
    pub fn add_return_invite(&self, leader: u32, member: u32, session_type: u32, session_id: u32) -> Result<i64> {
        run(self.add_invite_async(leader, member, Some(session_type), Some(session_id)))?
    }

    /// [`Self::add_join_request_async`], for the game's own (synchronous) services.
    pub fn add_join_request(&self, host: u32, joiner: u32, session_type: u32, session_id: u32) -> Result<i64> {
        run(self.add_join_request_async(host, None, joiner, session_type, session_id))?
    }

    /// The sessions `user_id` is in without hosting them (as a participant, or a guest who
    /// joined a public match), their host still in them, newest first: where a friend's join
    /// request (`JoinNow`) may lead. Of any kind: the caller tells a party from a match.
    pub async fn member_sessions_async(&self, user_id: u32) -> Result<Vec<GameSession>> {
        Ok(sqlx::query_as(
            r"
            SELECT g.type_id AS session_type, g.id AS session_id, g.creator_id, g.attributes
            FROM game_sessions g
            INNER JOIN participants h ON h.game_id = g.id AND h.user_id = g.creator_id
            WHERE g.creator_id != ?1
              AND g.destroyed_at IS NULL
              AND (EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                   OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?1))
            ORDER BY g.id DESC
            ",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Records one pending invitation, optionally bound to an exact room.
    ///
    /// A receiver keeps one invitation per sender (a new one from the same sender replaces
    /// theirs) and at most [`MAX_PENDING_INVITES`], so one player can't push everyone else's
    /// invitations out. Answering tells them apart by sender: the game searches for the
    /// inviter's session (see [`Self::find_pending_invited_session`]). Passing `None` for the
    /// room keeps the invitation unbound, which behaves exactly like it did before rooms were
    /// tracked.
    pub async fn add_invite_async(&self, sender_id: u32, receiver_id: u32, session_type: Option<u32>, session_id: Option<u32>) -> Result<i64> {
        match (session_type, session_id) {
            (Some(type_id), Some(id)) => info!(self.logger, "sending invite from {sender_id} to {receiver_id}, bound to session {id} (type {type_id})"),
            _ => info!(self.logger, "sending invite from {sender_id} to {receiver_id}, unbound - no active session found"),
        }
        crate::session_events::note(
            crate::session_events::Who::Id(sender_id),
            "invite",
            serde_json::json!({ "to": receiver_id, "room": session_id }),
        );
        self.insert_invite_async(sender_id, receiver_id, session_type, session_id, false).await
    }

    /// Records the invitation a join request (`JoinNow`) stands on: to `joiner`, bound to
    /// `host`'s room, kept like any invitation (see [`Self::add_invite_async`]). From the host
    /// when the friend joined through is the host; else from that friend (`via`), a member of
    /// the room, so it holds as a member's invitation does ([`invite_holds_sql`]). The session
    /// log notes a join request by the joiner, since nobody invited anyone.
    ///
    /// The row is marked `join_request`: it's delivered as a join the player asked for
    /// (`InviteEvent.requested`), and holds only while its room is a party or a public match.
    /// Another invitation (one already waiting, or a later one from the same sender, which
    /// replaces it) isn't marked.
    pub async fn add_join_request_async(&self, host: u32, via: Option<u32>, joiner: u32, session_type: u32, session_id: u32) -> Result<i64> {
        match via {
            Some(via) => info!(
                self.logger,
                "join request from {joiner} to {host}'s session {session_id} (type {session_type}) through {via}"
            ),
            None => info!(self.logger, "join request from {joiner} to {host}'s session {session_id} (type {session_type})"),
        }
        crate::session_events::note(
            crate::session_events::Who::Id(joiner),
            "join-request",
            serde_json::json!({ "host": host, "room": session_id, "via": via }),
        );
        self.insert_invite_async(via.unwrap_or(host), joiner, Some(session_type), Some(session_id), true).await
    }

    /// Records the invitation ([`Self::add_invite_async`]), `join_request` for one a join
    /// request queued ([`Self::add_join_request_async`]).
    async fn insert_invite_async(&self, sender_id: u32, receiver_id: u32, session_type: Option<u32>, session_id: Option<u32>, join_request: bool) -> Result<i64> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM invites WHERE (receiver = ? AND sender = ?) OR consumed_at IS NOT NULL OR expires_at IS NULL OR expires_at <= CURRENT_TIMESTAMP")
            .bind(receiver_id)
            .bind(sender_id)
            .execute(&mut *transaction)
            .await?;
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM invites WHERE receiver = ?")
            .bind(receiver_id)
            .fetch_one(&mut *transaction)
            .await?;
        if pending >= MAX_PENDING_INVITES {
            return Err(eyre!("{receiver_id} already has {pending} invitations waiting"));
        }
        let id = sqlx::query("INSERT INTO invites (sender, receiver, session_type, session_id, join_request, expires_at) VALUES (?, ?, ?, ?, ?, datetime('now', '+5 minutes'))")
            .bind(sender_id)
            .bind(receiver_id)
            .bind(session_type)
            .bind(session_id)
            .bind(join_request)
            .execute(&mut *transaction)
            .await?
            .last_insert_rowid();
        transaction.commit().await?;
        Ok(id)
    }

    /// Hands each invitation to the game exactly once, but keeps the room binding.
    ///
    /// The binding has to outlive the event: the client only starts looking for the session
    /// *after* it has accepted, and it may repeat that search several times. Deleting the row
    /// on delivery - as this used to do - is precisely what left those searches unanswered.
    /// The row disappears once the join succeeds, or after five minutes.
    pub async fn take_invite_async(&self, user_id: u32) -> Result<Option<Invite>> {
        // Polled every second by every game: a read unless there's something to hand out
        // (expired invitations are purged every few minutes, not here).
        let waiting: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM invites WHERE receiver = ? AND delivered_at IS NULL AND consumed_at IS NULL AND expires_at > CURRENT_TIMESTAMP")
                .bind(user_id)
                .fetch_one(&self.pool)
                .await?;
        if waiting == 0 {
            return Ok(None);
        }
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let invite: Option<Invite> = sqlx::query_as(
            r"
            SELECT id, sender, receiver, session_type, session_id, join_request
            FROM invites
            WHERE receiver = ? AND delivered_at IS NULL AND consumed_at IS NULL AND expires_at > CURRENT_TIMESTAMP
            ORDER BY created, id
            LIMIT 1
            ",
        )
        .bind(user_id)
        .fetch_optional(&mut *transaction)
        .await?;
        if let Some(invite) = invite {
            sqlx::query("UPDATE invites SET delivered_at = CURRENT_TIMESTAMP WHERE id = ?")
                .bind(invite.id)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(invite)
    }

    /// The room a pending invitation points at, ready to be returned as a search result.
    ///
    /// This deliberately ignores the matchmaking attributes the client sent along: a private
    /// room carries property 103 = 0 and would never match an ordinary search query. That
    /// filter is the whole reason invited players could not join.
    ///
    /// With invitations from several players waiting, the one from a player in `hosts` (the
    /// participants the game is searching for: the inviter it accepted) wins; otherwise the
    /// newest.
    pub fn find_pending_invited_session(&self, receiver_id: u32, session_type: u32, hosts: &[u32]) -> Result<Option<GameSession>> {
        run(self.find_pending_invited_session_async(receiver_id, session_type, hosts))?
    }

    pub async fn find_pending_invited_session_async(&self, receiver_id: u32, session_type: u32, hosts: &[u32]) -> Result<Option<GameSession>> {
        let query = |columns: &str| {
            format!(
                r"
            SELECT {columns}
            FROM invites i
            INNER JOIN game_sessions g ON g.id = i.session_id AND g.type_id = i.session_type
            INNER JOIN participants p ON p.game_id = g.id AND p.user_id = g.creator_id
            WHERE i.receiver = ?
              AND i.session_type = ?
              AND i.consumed_at IS NULL
              AND i.expires_at > CURRENT_TIMESTAMP
              AND {holds}
              AND g.destroyed_at IS NULL
            ORDER BY i.created DESC, i.id DESC
            ",
                holds = invite_holds_sql("i")
            )
        };
        let mut candidates: Vec<GameSession> = sqlx::query_as(&query("g.type_id AS session_type, g.id AS session_id, g.creator_id, g.attributes"))
            .bind(receiver_id)
            .bind(session_type)
            .fetch_all(&self.pool)
            .await?;
        // Who sent each, in the same order: a party member's invitation is to their host's
        // room, and the game searches for the member it accepted.
        let senders: Vec<u32> = sqlx::query_scalar(&query("i.sender")).bind(receiver_id).bind(session_type).fetch_all(&self.pool).await?;
        let pick = candidates
            .iter()
            .zip(senders.iter().map(Some).chain(std::iter::repeat(None)))
            .position(|(s, sender)| hosts.contains(&s.creator_id) || sender.is_some_and(|sender| hosts.contains(sender)))
            .unwrap_or(0);
        let session = (!candidates.is_empty()).then(|| candidates.swap_remove(pick));
        self.invited_room_with_participants(session, receiver_id).await
    }

    /// The room a join asked for without an invitation ([`crate::join_now`]) leads into, as
    /// [`Self::find_pending_invited_session`] answers for an invitation: while the invitation
    /// it stands in for would hold (from `target`'s member joined through, else its host;
    /// marked a join request, so only while the room is still a public match, the member in
    /// it, and nobody blocked: [`invite_holds_sql`]), its host still in it, and the friend the
    /// game searches for still in it (the host, a member or a guest).
    pub fn find_join_target_session(&self, receiver_id: u32, target: &crate::join_now::Target) -> Result<Option<GameSession>> {
        run(self.find_join_target_session_async(receiver_id, target))?
    }

    pub async fn find_join_target_session_async(&self, receiver_id: u32, target: &crate::join_now::Target) -> Result<Option<GameSession>> {
        let session: Option<GameSession> = sqlx::query_as(&format!(
            r"
            SELECT g.type_id AS session_type, g.id AS session_id, g.creator_id, g.attributes
            FROM (SELECT ?1 AS sender, ?2 AS receiver, ?3 AS session_type, ?4 AS session_id, 1 AS join_request) i
            INNER JOIN game_sessions g ON g.id = i.session_id AND g.type_id = i.session_type
            INNER JOIN participants p ON p.game_id = g.id AND p.user_id = g.creator_id
            WHERE {holds}
              AND g.destroyed_at IS NULL
              AND (g.creator_id = ?5
                   OR EXISTS (SELECT 1 FROM participants f WHERE f.game_id = g.id AND f.user_id = ?5)
                   OR EXISTS (SELECT 1 FROM guests fg WHERE fg.game_id = g.id AND fg.user_id = ?5))
            ",
            holds = invite_holds_sql("i")
        ))
        .bind(target.sender())
        .bind(receiver_id)
        .bind(target.session_type)
        .bind(target.room)
        // The friend the game searches for is still in it: one who left (a host migration
        // moved the join on) leads elsewhere, as their own game's room would.
        .bind(target.friend)
        .fetch_optional(&self.pool)
        .await?;
        self.invited_room_with_participants(session, receiver_id).await
    }

    /// `session` with its participants, and their addresses but `receiver_id`'s.
    async fn invited_room_with_participants(&self, mut session: Option<GameSession>, receiver_id: u32) -> Result<Option<GameSession>> {
        {
            let Some(session) = session.as_mut() else {
                return Ok(None);
            };
            session.participants = sqlx::query_as("SELECT user_id, username as name FROM participants p, users u WHERE u.id = user_id AND game_id = ?")
                .bind(session.session_id)
                .fetch_all(&self.pool)
                .await?;
            for participant in &mut session.participants {
                // Same reasoning as in search_sessions: the searching client has no use for
                // its own address and tries to connect to itself when it gets one.
                if participant.user_id == receiver_id {
                    continue;
                }
                participant.station_urls = sqlx::query_as("SELECT url FROM station_urls WHERE user_id = ?")
                    .bind(participant.user_id)
                    .fetch_all(&self.pool)
                    .await?
                    .into_iter()
                    .map(|r: (String,)| r.0)
                    .collect();
            }
        }
        Ok(session)
    }

    /// Retires the invitation once its room has actually been joined.
    ///
    /// Called after `JoinSession`, never before - an invitation consumed too early is exactly
    /// the failure this whole mechanism exists to avoid.
    pub fn consume_invite_for_session(&self, receiver_id: u32, session_type: u32, session_id: u32) -> Result<bool> {
        let affected = run(sqlx::query(&format!(
            "UPDATE invites SET consumed_at = CURRENT_TIMESTAMP WHERE receiver = ? AND session_type = ? AND session_id = ? AND consumed_at IS NULL AND {}",
            invite_holds_sql("invites")
        ))
        .bind(receiver_id)
        .bind(session_type)
        .bind(session_id)
        .execute(&self.pool))??
        .rows_affected();
        Ok(affected > 0)
    }

    /// Drops the invitations waiting for `receiver`, but the one into `keep` (the room they just
    /// joined). An invitation nobody accepted answered the player's next quick match searches
    /// for five minutes (query 8, `game_session_ex`): one asking for a new match, or one already
    /// in another room, was put in the inviter's room after all, or sent to a room it no longer
    /// meant to join (na1, 13 Nov 2026: 119 of 129 such answers ended in no join). How many.
    pub async fn drop_invites_to_async(&self, receiver: u32, keep: Option<u32>) -> Result<u64> {
        Ok(
            sqlx::query("DELETE FROM invites WHERE receiver = ? AND consumed_at IS NULL AND (? IS NULL OR session_id IS NOT ?)")
                .bind(receiver)
                .bind(keep)
                .bind(keep)
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }

    pub fn drop_invites_to(&self, receiver: u32, keep: Option<u32>) -> Result<u64> {
        run(self.drop_invites_to_async(receiver, keep))?
    }

    /// Drops the invitation waiting for `receiver` into `session_id` (a join into it that a
    /// retry can't mend). How many.
    pub fn drop_invite_into(&self, receiver: u32, session_id: u32) -> Result<u64> {
        Ok(run(sqlx::query("DELETE FROM invites WHERE receiver = ? AND session_id = ? AND consumed_at IS NULL")
            .bind(receiver)
            .bind(session_id)
            .execute(&self.pool))??
        .rows_affected())
    }

    /// Records an invitation into a game session for every recipient.
    ///
    /// Inviting the same player twice refreshes the pending invitation rather than adding a
    /// second one - the game lets a host click "invite" repeatedly and expects one entry.
    pub fn add_game_session_invites(&self, session_type: u32, session_id: u32, sender: u32, receivers: &[u32], message: &str) -> Result<()> {
        if receivers.is_empty() {
            warn!(self.logger, "Empty recipient list for game session invite");
            return Ok(());
        }
        let mut builder = sqlx::QueryBuilder::new("INSERT OR REPLACE INTO game_session_invites (session_type, session_id, sender, receiver, message) ");
        builder.push_values(receivers.iter().copied(), |mut b, receiver| {
            b.push_bind(session_type).push_bind(session_id).push_bind(sender).push_bind(receiver).push_bind(message);
        });
        let query = builder.build();
        debug!(self.logger, "SQL: {}", query.sql());
        run(query.execute(&self.pool))??;
        Ok(())
    }

    /// Lists pending invitations addressed to `user_id` that still hold.
    pub fn list_game_session_invites_received(&self, user_id: u32, session_type: u32, offset: u32, size: u32) -> Result<Vec<GameSessionInvite>> {
        self.list_game_session_invites("receiver", user_id, session_type, offset, size, true)
    }

    /// Lists pending invitations sent by `user_id`.
    pub fn list_game_session_invites_sent(&self, user_id: u32, session_type: u32, offset: u32, size: u32) -> Result<Vec<GameSessionInvite>> {
        self.list_game_session_invites("sender", user_id, session_type, offset, size, false)
    }

    /// Shared body of the two listings above; `column` selects the direction, and `held`
    /// applies [`game_session_invite_holds_sql`] (received lists do; sent lists show them all).
    ///
    /// `created_at` goes out in the packed date format Quazal puts on the wire ([`packed_date`]).
    fn list_game_session_invites(&self, column: &str, user_id: u32, session_type: u32, offset: u32, size: u32, held: bool) -> Result<Vec<GameSessionInvite>> {
        // `column` is never user input - it is one of the two literals above.
        let holds = if held {
            format!(" AND {}", game_session_invite_holds_sql(crate::friends_policy::mode(), "i"))
        } else {
            String::new()
        };
        let sql = format!(
            r"SELECT
                    i.session_type,
                    i.session_id,
                    i.sender,
                    i.receiver,
                    i.message,
                    {created_at} AS created_at
                FROM game_session_invites i
                WHERE i.{column} = ? AND i.session_type = ?{holds}
                ORDER BY i.id
                LIMIT ? OFFSET ?",
            created_at = packed_date("i.created_at")
        );
        // A size of 0 means "no limit" on the wire; SQLite spells that -1.
        let limit = if size == 0 { -1i64 } else { i64::from(size) };
        Ok(run(sqlx::query_as(&sql).bind(user_id).bind(session_type).bind(limit).bind(offset).fetch_all(&self.pool))??)
    }

    /// Counts pending invitations in one direction; `column` is `receiver` or `sender`, and
    /// `held` applies the same holds check as the received listing.
    fn count_game_session_invites(&self, column: &str, user_id: u32, session_type: u32, held: bool) -> Result<u32> {
        let holds = if held {
            format!(" AND {}", game_session_invite_holds_sql(crate::friends_policy::mode(), "i"))
        } else {
            String::new()
        };
        let sql = format!("SELECT COUNT(*) FROM game_session_invites i WHERE i.{column} = ? AND i.session_type = ?{holds}");
        let (count,): (i64,) = run(sqlx::query_as(&sql).bind(user_id).bind(session_type).fetch_one(&self.pool))??;
        #[allow(clippy::cast_possible_truncation)]
        #[allow(clippy::cast_sign_loss)]
        Ok(count as u32)
    }

    pub fn count_game_session_invites_received(&self, user_id: u32, session_type: u32) -> Result<u32> {
        self.count_game_session_invites("receiver", user_id, session_type, true)
    }

    pub fn count_game_session_invites_sent(&self, user_id: u32, session_type: u32) -> Result<u32> {
        self.count_game_session_invites("sender", user_id, session_type, false)
    }

    /// Removes a pending invitation once it has been accepted, declined or withdrawn.
    ///
    /// The counterpart is identified by pid because that is all the client sends back: the
    /// recipient knows the sender, the sender knows the recipient.
    pub fn delete_game_session_invite(&self, session_type: u32, session_id: u32, sender: u32, receiver: u32) -> Result<u64> {
        Ok(run(
            sqlx::query("DELETE FROM game_session_invites WHERE session_type = ? AND session_id = ? AND sender = ? AND receiver = ?")
                .bind(session_type)
                .bind(session_id)
                .bind(sender)
                .bind(receiver)
                .execute(&self.pool),
        )??
        .rows_affected())
    }

    /// Who opened a session, live or ended (until it's purged).
    pub fn session_creator(&self, session_id: u32) -> Result<Option<u32>> {
        Ok(run(sqlx::query_scalar("SELECT creator_id FROM game_sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(&self.pool))??)
    }

    /// A room a failed join was about, live or ended (until it's purged): who opened it,
    /// whether it has ended, and its attributes.
    pub fn room_of_failed_join(&self, session_id: u32) -> Result<Option<(u32, bool, String)>> {
        let row: Option<(u32, bool, Option<String>)> = run(sqlx::query_as("SELECT creator_id, destroyed_at IS NOT NULL, attributes FROM game_sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(&self.pool))??;
        Ok(row.map(|(creator, ended, attributes)| (creator, ended, attributes.unwrap_or_default())))
    }

    /// The attributes of the room `creator` opened last, live or ended: their game's data
    /// version is in it (107).
    pub fn newest_room_attributes(&self, creator: u32) -> Result<Option<String>> {
        let row: Option<Option<String>> = run(sqlx::query_scalar("SELECT attributes FROM game_sessions WHERE creator_id = ? ORDER BY id DESC LIMIT 1")
            .bind(creator)
            .fetch_optional(&self.pool))??;
        Ok(row.flatten())
    }

    /// The newest live room `host` opened that anyone may join (as [`Self::hosts_public_session`]
    /// counts them) and `joiner` isn't in: the one a probe to `host` was for.
    pub fn public_room_for(&self, host: u32, joiner: u32) -> Result<Option<u32>> {
        Ok(run(sqlx::query_scalar(&format!(
            "SELECT g.id FROM game_sessions g WHERE g.creator_id = ?1 AND g.destroyed_at IS NULL
               AND EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = g.creator_id)
               AND NOT EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1)
               AND NOT {PRIVATE_SEATS_ONLY}
             ORDER BY g.id DESC LIMIT 1"
        ))
        .bind(host)
        .bind(joiner)
        .fetch_optional(&self.pool))??)
    }

    /// Room `session_id`, when it's live and anyone may join it (as [`Self::public_room_for`]
    /// counts them) and `joiner` isn't in it: its host, type and attributes. For joining a
    /// public match picked from the lobby browser (the API's JoinRoom).
    pub async fn joinable_public_room_async(&self, session_id: u32, joiner: u32) -> Result<Option<(u32, u32, String)>> {
        let row: Option<(u32, u32, Option<String>)> = sqlx::query_as(&format!(
            "SELECT g.creator_id, g.type_id, g.attributes FROM game_sessions g WHERE g.id = ?1 AND g.destroyed_at IS NULL
               AND EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = g.creator_id)
               AND NOT EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1)
               AND NOT {PRIVATE_SEATS_ONLY}"
        ))
        .bind(session_id)
        .bind(joiner)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(host, type_id, attributes)| (host, type_id, attributes.unwrap_or_default())))
    }

    /// Whether `user_id` joined session `session_id` as a guest (from a search: see the
    /// `guests` table) and is still in it, whether or not the session has ended.
    pub fn is_guest(&self, session_id: u32, user_id: u32) -> Result<bool> {
        let n: i64 = run(sqlx::query_scalar("SELECT COUNT(*) FROM guests WHERE game_id = ? AND user_id = ?")
            .bind(session_id)
            .bind(user_id)
            .fetch_one(&self.pool))??;
        Ok(n > 0)
    }

    /// A live session's members (participants and guests) and its seats ([`seats_sql`]: 0
    /// when its host sent none), or None if there's no such session (or it has ended).
    pub fn room_seats(&self, session_id: u32) -> Result<Option<(u32, u32)>> {
        run(self.room_seats_async(session_id))?
    }

    /// [`Storage::room_seats`], for async callers (the API's JoinNow).
    pub async fn room_seats_async(&self, session_id: u32) -> Result<Option<(u32, u32)>> {
        // As i64: a host's attributes are whatever it sent, and a seat count past u32 must
        // read as a big lobby, not fail the invitee's search.
        let row: Option<(i64, i64)> = sqlx::query_as(&format!(
            "SELECT {MEMBERS_SQL}, {} FROM game_sessions g WHERE g.id = ? AND g.destroyed_at IS NULL",
            seats_sql()
        ))
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;
        let clamp = |n: i64| u32::try_from(n.max(0)).unwrap_or(u32::MAX);
        Ok(row.map(|(members, seats)| (clamp(members), clamp(seats))))
    }

    /// The live sessions of type 1 `user_id` is in (as participant or guest), with their host,
    /// attributes and everyone else in them.
    pub fn live_rooms_of(&self, user_id: u32) -> Result<Vec<LiveRoom>> {
        run(async {
            let rows: Vec<(u32, u32, Option<String>)> = sqlx::query_as(
                "SELECT g.id, g.creator_id, g.attributes FROM game_sessions g
                 WHERE g.type_id = 1 AND g.destroyed_at IS NULL
                   AND (g.id IN (SELECT game_id FROM participants WHERE user_id = ?1) OR g.id IN (SELECT game_id FROM guests WHERE user_id = ?1))
                 ORDER BY g.id",
            )
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?;
            let mut rooms = Vec::with_capacity(rows.len());
            for (id, creator, attributes) in rows {
                let others: Vec<u32> = sqlx::query_scalar(
                    "SELECT user_id FROM participants WHERE game_id = ?1 AND user_id != ?2 UNION SELECT user_id FROM guests WHERE game_id = ?1 AND user_id != ?2",
                )
                .bind(id)
                .bind(user_id)
                .fetch_all(&self.pool)
                .await?;
                rooms.push(LiveRoom {
                    id,
                    creator,
                    attributes: attributes.unwrap_or_default(),
                    others,
                });
            }
            Ok::<_, eyre::Error>(rooms)
        })?
    }

    /// A live session's host and participants, or None if there's no such
    /// session (or it has ended).
    pub fn session_members(&self, session_id: u32) -> Result<Option<(u32, Vec<u32>)>> {
        run(async {
            let Some(creator): Option<u32> = sqlx::query_scalar("SELECT creator_id FROM game_sessions WHERE id = ? AND destroyed_at IS NULL")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await?
            else {
                return Ok::<_, eyre::Error>(None);
            };
            let participants: Vec<u32> = sqlx::query_scalar("SELECT user_id FROM participants WHERE game_id = ?")
                .bind(session_id)
                .fetch_all(&self.pool)
                .await?;
            Ok(Some((creator, participants)))
        })?
    }

    /// The other open rooms of the same kind as `session_id` (a match, a party) that `user_id`
    /// is a participant or a guest of without hosting: where the friend search's pre-add of
    /// them into `session_id` leaves them as well, or where their earlier guest join left them.
    /// A player is in one match at a time (a guest's join already takes them out of the last,
    /// [`Self::add_guest`]); a participant the game never removed stayed counted in the room
    /// it was added to and never entered (Cloud's match 965, 5 Dec 2026: seven players counted
    /// as eight), and the same guest seat was left by a search after a search join (0.5.9).
    pub fn other_rooms_of_kind(&self, user_id: u32, session_id: u32) -> Result<Vec<u32>> {
        let kind = attribute_sql(113);
        let kind_of_this = kind.replace("g.attributes", "t.attributes");
        run(async {
            sqlx::query_scalar(&format!(
                "SELECT g.id FROM game_sessions g JOIN participants p ON p.game_id = g.id
                 WHERE p.user_id = ?1 AND g.id != ?2 AND g.creator_id != ?1 AND g.destroyed_at IS NULL
                   AND {kind} = (SELECT {kind_of_this} FROM game_sessions t WHERE t.id = ?2)
                 UNION
                 SELECT g.id FROM game_sessions g JOIN guests gu ON gu.game_id = g.id
                  WHERE gu.user_id = ?1 AND g.id != ?2 AND g.creator_id != ?1 AND g.destroyed_at IS NULL
                    AND {kind} = (SELECT {kind_of_this} FROM game_sessions t WHERE t.id = ?2)
                 ORDER BY 1"
            ))
            .bind(user_id)
            .bind(session_id)
            .fetch_all(&self.pool)
            .await
        })?
        .map_err(Into::into)
    }

    /// A player leaves a session (LeaveSession/AbandonSession): they're no longer in it, and
    /// a session nobody is left in ends. Returns whether it ended.
    ///
    /// Only for someone in it, or its host: anyone else's leaving changes nothing (`None`),
    /// where it used to end a session its host hadn't joined yet.
    ///
    /// Its guests (who joined from a search, or an invitation, with JoinSession: its host
    /// never makes them participants) are in it too: the host leaving a match they're still
    /// playing ends it for nobody, and the last of them leaving ends it. It used to end with
    /// its host's leave, and their games' SplitSession (taking over as host) was then refused
    /// as a split of a session they weren't in.
    pub fn leave_game_session(&self, user_id: u32, session_id: u32) -> Result<Option<bool>> {
        run(async {
            let was_in = sqlx::query("DELETE FROM participants WHERE game_id = ? AND user_id = ?")
                .bind(session_id)
                .bind(user_id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0;
            let was_guest = sqlx::query("DELETE FROM guests WHERE game_id = ? AND user_id = ?")
                .bind(session_id)
                .bind(user_id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0;
            let host: Option<(u32, bool)> = sqlx::query_as("SELECT creator_id, destroyed_at IS NOT NULL FROM game_sessions WHERE id = ?")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await?;
            // Its host, out of it already: the game's LeaveSession after its AbandonSession.
            // It changes nothing, and was noted as a second leave, "the others carry on" after
            // "nobody left, it ends". A host who never joined their session still ends it.
            let host_out = match host {
                Some((creator, ended)) if creator == user_id && !was_in && !was_guest => {
                    ended
                        || sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM past_members WHERE game_id = ? AND user_id = ?")
                            .bind(session_id)
                            .bind(user_id)
                            .fetch_one(&self.pool)
                            .await?
                            > 0
                }
                _ => false,
            };
            if !was_in && !was_guest && (host.map(|(creator, _)| creator) != Some(user_id) || host_out) {
                return Ok::<_, eyre::Error>(None);
            }
            // Out of it: their time in it ends (R2).
            self.close_stints(players::Stints::UserInGame(user_id, session_id), players::StintEnd::Now).await?;
            let left: i64 = sqlx::query_scalar("SELECT (SELECT COUNT(*) FROM participants WHERE game_id = ?1) + (SELECT COUNT(*) FROM guests WHERE game_id = ?1)")
                .bind(session_id)
                .fetch_one(&self.pool)
                .await?;
            if left > 0 {
                return Ok(Some(false));
            }
            let ended = sqlx::query("UPDATE game_sessions SET destroyed_at = CURRENT_TIMESTAMP WHERE id = ? AND destroyed_at IS NULL")
                .bind(session_id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0;
            if ended {
                self.close_stints(players::Stints::Game(session_id), players::StintEnd::Now).await?;
            }
            Ok(Some(ended))
        })?
    }

    /// Sessions of a type any of `participant_ids` is in, newest first, at most `limit`,
    /// with their participants and their hosts' station URLs.
    pub fn search_sessions_with_participants(&self, type_id: u32, participant_ids: &[u32], limit: u32) -> Result<Vec<GameSession>> {
        run(self.search_sessions_with_participants_async(type_id, participant_ids, limit))?
    }

    pub async fn search_sessions_with_participants_async(&self, type_id: u32, participant_ids: &[u32], limit: u32) -> Result<Vec<GameSession>> {
        if participant_ids.is_empty() {
            return Ok(vec![]);
        }
        let mut query = sqlx::QueryBuilder::new(
            "SELECT g.type_id AS session_type, g.id AS session_id, g.creator_id, COALESCE(g.attributes, '') AS attributes
             FROM game_sessions AS g
             WHERE g.type_id = ",
        );
        query.push_bind(type_id);
        // A friend in a public match they joined (a guest) is found there too.
        query.push(" AND g.destroyed_at IS NULL AND (g.id IN (SELECT game_id FROM participants WHERE user_id IN (");
        let mut ids = query.separated(",");
        for id in participant_ids {
            ids.push_bind(*id);
        }
        query.push(")) OR g.id IN (SELECT game_id FROM guests WHERE user_id IN (");
        let mut ids = query.separated(",");
        for id in participant_ids {
            ids.push_bind(*id);
        }
        query.push("))) ORDER BY g.id DESC LIMIT ");
        query.push_bind(i64::from(limit));
        debug!(self.logger, "Searching sessions with participants: {}", query.sql());
        let sessions: Vec<GameSession> = query.build_query_as().fetch_all(&self.pool).await?;
        self.with_participants_async(sessions, UrlsFor::Hosts).await
    }

    /// Whether `user_id` is a player's account (not the server's own, which
    /// have no account id).
    pub async fn is_player_account(&self, user_id: u32) -> Result<bool> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = ? AND ubi_id IS NOT NULL AND ubi_id != ''")
            .bind(user_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(n > 0)
    }

    /// How many live sessions `user_id` hosts.
    pub fn count_live_sessions(&self, user_id: u32) -> Result<u32> {
        // Every live room the host made, including a match it left that its guests play on:
        // leaving those out would let a host past its limit with a second account as a guest
        // of each room. A guest is a guest of one match at a time ([`Self::add_guest`]), so
        // holding a host's rooms against it takes as many accounts.
        let n: i64 = run(sqlx::query_scalar("SELECT COUNT(*) FROM game_sessions WHERE creator_id = ? AND destroyed_at IS NULL")
            .bind(user_id)
            .fetch_one(&self.pool))??;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// The live rooms `user_id` is in, newest first: the room's id, its attributes and how many
    /// players are in it (its host, participants and guests, each once). For R3's warning.
    pub async fn rooms_with_players_of_async(&self, user_id: u32) -> Result<Vec<(u32, String, u32)>> {
        Ok(sqlx::query_as::<_, (i64, String, i64)>(
            "SELECT g.id, COALESCE(g.attributes, ''),
                    (SELECT COUNT(*) FROM (SELECT g.creator_id AS u UNION SELECT p.user_id FROM participants p WHERE p.game_id = g.id
                                           UNION SELECT gu.user_id FROM guests gu WHERE gu.game_id = g.id))
             FROM game_sessions g WHERE g.destroyed_at IS NULL
               AND (g.creator_id = ?1 OR EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                    OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?1))
             ORDER BY g.id DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|(id, a, n)| (u32::try_from(id).unwrap_or(0), a, u32::try_from(n).unwrap_or(0)))
        .collect())
    }

    /// Whether two players are in a live session together (either hosting).
    pub fn share_session(&self, a: u32, b: u32) -> Result<bool> {
        let n: i64 = run(sqlx::query_scalar(
            // Participants and guests (who joined a public match: the `guests` table), so two
            // guests of one match may be probed to each other (eu1, 2026-10-06: tacit_danger's
            // game asked to probe Ghost_Leader's, both guests in a match, and was refused).
            "SELECT COUNT(*) FROM game_sessions g WHERE g.destroyed_at IS NULL
               AND (g.creator_id = ?1 OR EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                    OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?1))
               AND (g.creator_id = ?2 OR EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?2)
                    OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?2))",
        )
        .bind(a)
        .bind(b)
        .fetch_one(&self.pool))??;
        Ok(n > 0)
    }

    /// The newest live match room `user_id` is in (not a lobby), for their stats write (RP5).
    pub fn match_room_of(&self, user_id: u32) -> Result<Option<u32>> {
        let rooms: Vec<(i64, String)> = run(sqlx::query_as(
            "SELECT g.id, COALESCE(g.attributes, '') FROM game_sessions g WHERE g.destroyed_at IS NULL
               AND (g.creator_id = ?1 OR EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                    OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?1))
             ORDER BY g.id DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool))??;
        Ok(rooms
            .into_iter()
            .find(|(_, a)| crate::game_session::attribute_value(a, crate::game_session::PROPERTY_ROOM_KIND) == Some(0))
            .and_then(|(id, _)| u32::try_from(id).ok()))
    }

    /// Whether `a` and `b` share a live session whose members are who they say, for a probe
    /// between them: a private match (invite only, or private seats only), or one either of
    /// them hosts. Anyone may become a member of any other room without playing in it: a
    /// public match or a party (a guest by JoinSession, a participant by adding themselves;
    /// only private rooms refuse that, and party ids are small numbers anyone can try), so
    /// there only the host is.
    pub fn share_session_for_probes(&self, a: u32, b: u32) -> Result<bool> {
        let n: i64 = run(sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM game_sessions g WHERE g.destroyed_at IS NULL
               AND (g.creator_id = ?1 OR EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                    OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?1))
               AND (g.creator_id = ?2 OR EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?2)
                    OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?2))
               AND (g.creator_id IN (?1, ?2)
                    OR EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1)
                    OR {PRIVATE_SEATS_ONLY})"
        ))
        .bind(a)
        .bind(b)
        .fetch_one(&self.pool))??;
        Ok(n > 0)
    }

    /// Whether the relay may carry `sender`'s game traffic to `receiver` (names, any case):
    /// they're in a live session together, `receiver` hosts one anyone may join (matchmaking
    /// reaches the host before its join does), one is on their way into a public one the other
    /// is in ([`crate::pending_joins`]: the match's players reach a newcomer before its join
    /// does), or one has a still-holding invitation for the other (unanswered).
    pub fn may_relay(&self, sender: &str, receiver: &str) -> Result<bool> {
        let ids: Vec<(u32, String)> = run(sqlx::query_as("SELECT id, name_key FROM users WHERE name_key IN (?, ?)")
            .bind(sender.to_lowercase())
            .bind(receiver.to_lowercase())
            .fetch_all(&self.pool))??;
        let id = |name: &str| ids.iter().find(|(_, k)| *k == name.to_lowercase()).map(|(id, _)| *id);
        let (Some(a), Some(b)) = (id(sender), id(receiver)) else {
            return Ok(false);
        };
        if crate::pending_joins::together(a, b) || self.share_session(a, b)? || self.hosts_public_session(b)? {
            return Ok(true);
        }

        let n: i64 = run(sqlx::query_scalar(&format!(
            "SELECT (SELECT COUNT(*) FROM invites i
                       WHERE ((i.sender = ?1 AND i.receiver = ?2) OR (i.sender = ?2 AND i.receiver = ?1))
                         AND i.consumed_at IS NULL AND i.expires_at > CURRENT_TIMESTAMP
                         AND {})
                  + (SELECT COUNT(*) FROM game_session_invites i
                       WHERE ((i.sender = ?1 AND i.receiver = ?2) OR (i.sender = ?2 AND i.receiver = ?1))
                         AND {})",
            invite_holds_sql("i"),
            game_session_invite_holds_sql(crate::friends_policy::mode(), "i"),
        ))
        .bind(a)
        .bind(b)
        .fetch_one(&self.pool))??;
        Ok(n > 0)
    }

    /// Whether one of the two is a party member following its leader into the other's private
    /// match (escorts): its game reaches the host before it's in the room, which
    /// [`Self::may_relay`] doesn't count (the gamebox, 2026-11-06: refused once). Apart from it,
    /// as escorts are kept for the whole server.
    pub fn follows_into_private(&self, sender: &str, receiver: &str) -> Result<bool> {
        let ids: Vec<(u32, String)> = run(sqlx::query_as("SELECT id, name_key FROM users WHERE name_key IN (?, ?)")
            .bind(sender.to_lowercase())
            .bind(receiver.to_lowercase())
            .fetch_all(&self.pool))??;
        let id = |name: &str| ids.iter().find(|(_, k)| *k == name.to_lowercase()).map(|(id, _)| *id);
        let (Some(a), Some(b)) = (id(sender), id(receiver)) else {
            return Ok(false);
        };
        let follows_into = |member: u32, host: u32| {
            crate::escorts::rooms_followed(member)
                .into_iter()
                .any(|room| self.session_creator(room).ok().flatten() == Some(host))
        };
        Ok(follows_into(a, b) || follows_into(b, a))
    }

    /// Whether `host` hosts a session anyone may join: one public matchmaking finds
    /// ([`Self::search_sessions`]), not an invite-only or private one.
    pub fn hosts_public_session(&self, host: u32) -> Result<bool> {
        let n: i64 = run(sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM game_sessions g WHERE g.creator_id = ? AND g.destroyed_at IS NULL
               AND EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = g.creator_id)
               AND NOT EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1)
               AND NOT {PRIVATE_SEATS_ONLY}"
        ))
        .bind(host)
        .fetch_one(&self.pool))??;
        Ok(n > 0)
    }

    /// Whether `room` is live and anyone may join it, as [`Self::hosts_public_session`] counts
    /// rooms (not announced invite-only, not private seats only).
    pub fn is_public_room(&self, room: u32) -> Result<bool> {
        let n: i64 = run(sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM game_sessions g WHERE g.id = ? AND g.destroyed_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1)
               AND NOT {PRIVATE_SEATS_ONLY}"
        ))
        .bind(room)
        .fetch_one(&self.pool))??;
        Ok(n > 0)
    }

    /// Who's in the sessions `host` hosts that anyone may join ([`Self::hosts_public_session`]):
    /// the host, participants and guests, by id and name, a few dozen at most.
    pub fn public_session_members(&self, host: u32) -> Result<Vec<(u32, String)>> {
        Ok(run(sqlx::query_as(&format!(
            "WITH s AS (SELECT g.id FROM game_sessions g WHERE g.creator_id = ?1 AND g.destroyed_at IS NULL
                 AND EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = g.creator_id)
                 AND NOT EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1)
                 AND NOT {PRIVATE_SEATS_ONLY})
             SELECT u.id, u.username FROM users u
              WHERE u.id IN (SELECT user_id FROM participants WHERE game_id IN s)
                 OR u.id IN (SELECT user_id FROM guests WHERE game_id IN s)
              LIMIT 32"
        ))
        .bind(host)
        .fetch_all(&self.pool))??)
    }

    /// The attributes of the live sessions `host` opened and is in together with `member`.
    pub fn rooms_of_host_with(&self, host: u32, member: u32) -> Result<Vec<String>> {
        let rows: Vec<Option<String>> = run(sqlx::query_scalar(
            "SELECT g.attributes FROM game_sessions g WHERE g.destroyed_at IS NULL AND g.creator_id = ?
               AND EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?)
               AND EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?)",
        )
        .bind(host)
        .bind(host)
        .bind(member)
        .fetch_all(&self.pool))??;
        Ok(rows.into_iter().map(Option::unwrap_or_default).collect())
    }

    /// [`Self::rooms_of_host_with`], counting only rooms `member` joined before session
    /// `before` was made (or, joined before that was recorded, any).
    pub fn rooms_of_host_with_before(&self, host: u32, member: u32, before: u32) -> Result<Vec<String>> {
        let rows: Vec<Option<String>> = run(sqlx::query_scalar(
            "SELECT g.attributes FROM game_sessions g JOIN participants m ON m.game_id = g.id AND m.user_id = ?2
              WHERE g.destroyed_at IS NULL AND g.creator_id = ?1
                AND EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                AND (m.joined_after IS NULL OR m.joined_after < ?3)",
        )
        .bind(host)
        .bind(member)
        .bind(before)
        .fetch_all(&self.pool))??;
        Ok(rows.into_iter().map(Option::unwrap_or_default).collect())
    }

    /// Players with an invitation for `user_id` waiting (not consumed, not expired).
    pub async fn pending_inviters(&self, user_id: u32) -> Result<Vec<u32>> {
        Ok(
            sqlx::query_scalar("SELECT DISTINCT sender FROM invites WHERE receiver = ? AND consumed_at IS NULL AND expires_at > CURRENT_TIMESTAMP")
                .bind(user_id)
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// The game session `user_id` is in now (a participant or a guest), for Lobby chat: their
    /// match room if they're in one, else the newest. A player who joins an open match keeps
    /// their own party, made after the match (a higher id), so the newest alone was often a
    /// party of one (Gex, eu1, 2026-10-31: "lobby chat isnt working").
    pub async fn current_room(&self, user_id: u32) -> Result<Option<u32>> {
        Ok(sqlx::query_scalar(
            "SELECT g.id FROM game_sessions g WHERE g.destroyed_at IS NULL
               AND (EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?1)
                    OR EXISTS (SELECT 1 FROM guests q WHERE q.game_id = g.id AND q.user_id = ?1))
             ORDER BY ';' || COALESCE(g.attributes, '') || ';' LIKE '%;113 => 0;%' DESC, g.id DESC LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Every live game session's members (participants, and guests who joined a public match):
    /// session, account, name and identity ("" when not linked), for chat's joins and leaves.
    pub async fn lobby_members(&self) -> Result<Vec<(u32, u32, String, String)>> {
        Ok(sqlx::query_as(
            "SELECT g.id, u.id, COALESCE(u.username, ''), COALESCE(u.global_id, '') FROM game_sessions g
             JOIN (SELECT game_id, user_id FROM participants UNION SELECT game_id, user_id FROM guests) m ON m.game_id = g.id
             JOIN users u ON u.id = m.user_id
             WHERE g.destroyed_at IS NULL",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// `user_id`'s identity (global id), if their account is linked to one.
    pub async fn global_id_of(&self, user_id: u32) -> Result<Option<String>> {
        Ok(sqlx::query_scalar::<_, Option<String>>("SELECT global_id FROM users WHERE id = ?")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .flatten()
            .filter(|g| !g.is_empty()))
    }

    /// The identities of players here `user_id` blocked, or who blocked them: their messages
    /// aren't shown to each other.
    pub async fn blocked_global_ids(&self, user_id: u32) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT u.global_id FROM relationships r JOIN users u ON u.id = CASE WHEN r.user_id = ?1 THEN r.other_id ELSE r.user_id END
             WHERE r.kind = 'block' AND (r.user_id = ?1 OR r.other_id = ?1) AND u.global_id IS NOT NULL",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn is_in_session(&self, user_id: u32, session_id: u32) -> Result<bool> {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM game_sessions g WHERE g.id = ?1 AND g.destroyed_at IS NULL
               AND (g.creator_id = ?2 OR EXISTS (SELECT 1 FROM participants p WHERE p.game_id = g.id AND p.user_id = ?2)
                    OR EXISTS (SELECT 1 FROM guests gu WHERE gu.game_id = g.id AND gu.user_id = ?2))",
        )
        .bind(session_id)
        .bind(user_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(n > 0)
    }

    /// Whether `session_id` is invite-only: a host announced it so, or it has
    /// private seats only ([`PRIVATE_SEATS_ONLY`]).
    pub fn is_invite_only_session(&self, session_id: u32) -> Result<bool> {
        Ok(!self.invite_only_among(&[session_id])?.is_empty())
    }

    /// Whether `user_id` has a pending invitation into `session_id`: the API's
    /// (not consumed, not expired) or the game's own.
    pub fn is_invited(&self, user_id: u32, session_id: u32) -> Result<bool> {
        let n: i64 = run(sqlx::query_scalar(&format!(
            "SELECT (SELECT COUNT(*) FROM invites WHERE receiver = ? AND session_id = ? AND consumed_at IS NULL AND expires_at > CURRENT_TIMESTAMP AND {})
                  + (SELECT COUNT(*) FROM game_session_invites i WHERE i.receiver = ? AND i.session_id = ? AND {})",
            invite_holds_sql("invites"),
            game_session_invite_holds_sql(crate::friends_policy::mode(), "i"),
        ))
        .bind(user_id)
        .bind(session_id)
        .bind(user_id)
        .bind(session_id)
        .fetch_one(&self.pool))??;
        Ok(n > 0)
    }

    /// Whether `sender` invited `receiver` into `session_id` (the game's invitations).
    pub fn game_session_invite_exists(&self, session_id: u32, sender: u32, receiver: u32) -> Result<bool> {
        let n: i64 = run(
            sqlx::query_scalar("SELECT COUNT(*) FROM game_session_invites WHERE session_id = ? AND sender = ? AND receiver = ?")
                .bind(session_id)
                .bind(sender)
                .bind(receiver)
                .fetch_one(&self.pool),
        )??;
        Ok(n > 0)
    }

    /// Whether `sender` has a pending game-session invitation for `receiver` into `session_id`
    /// that still holds in `mode` ([`game_session_invite_holds_sql`]).
    pub fn game_session_invite_holds(&self, mode: crate::config::FriendsMode, session_type: u32, session_id: u32, sender: u32, receiver: u32) -> Result<bool> {
        let n: i64 = run(sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM game_session_invites i
             WHERE i.session_type = ? AND i.session_id = ? AND i.sender = ? AND i.receiver = ?
               AND {}",
            game_session_invite_holds_sql(mode, "i")
        ))
        .bind(session_type)
        .bind(session_id)
        .bind(sender)
        .bind(receiver)
        .fetch_one(&self.pool))??;
        Ok(n > 0)
    }

    /// Deletes what's left of ended sessions and old invitations, which used
    /// to stay until a restart. Called every few minutes. The newest session stays: ids
    /// aren't AUTOINCREMENT, so with the table emptied they started from 1 again, and a
    /// game still holding an old id (a friend's advertised session, an invitation) could
    /// find someone else's new session under it.
    pub async fn purge_stale_async(&self) -> Result<()> {
        sqlx::query(&format!(
            "DELETE FROM game_sessions WHERE destroyed_at IS NOT NULL AND destroyed_at < datetime('now', '-10 minutes') AND {}
               AND id < (SELECT MAX(id) FROM game_sessions)",
            players::DONE_WITH
        ))
        .execute(&self.pool)
        .await?;
        // A match kept for the coordinator (up to two days) keeps its row, but nothing reads
        // who was in it an hour after it ended (a split carries a room on within the minute).
        for table in ["participants", "guests", "past_members"] {
            sqlx::query(&format!(
                "DELETE FROM {table} WHERE game_id IN (SELECT id FROM game_sessions WHERE destroyed_at < datetime('now', '-1 hour'))"
            ))
            .execute(&self.pool)
            .await?;
        }
        sqlx::query("DELETE FROM game_session_invites WHERE created_at < datetime('now', '-30 minutes')")
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM invites WHERE consumed_at IS NOT NULL OR expires_at <= CURRENT_TIMESTAMP")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_user_async(&self, user_id: u32) -> Result<()> {
        sqlx::query("DELETE FROM users WHERE id = ?").bind(user_id).execute(&self.pool).await?;
        // Ids are reused: a new account doesn't inherit this one's client.
        sqlx::query("DELETE FROM client_sign_ins WHERE user_id = ?").bind(user_id).execute(&self.pool).await?;
        Ok(())
    }

    /// A player's station URLs, all of them replaced by `urls` (the NAT helper moved them to
    /// the relay after they registered: the old address mustn't stay among them).
    pub fn replace_urls(&self, user_id: u32, urls: &[String]) -> Result<()> {
        run(async {
            let mut tx = self.pool.begin().await?;
            sqlx::query("DELETE FROM station_urls WHERE user_id = ?").bind(user_id).execute(&mut *tx).await?;
            for url in urls {
                sqlx::query("INSERT OR REPLACE INTO station_urls (user_id, url) VALUES (?, ?)")
                    .bind(user_id)
                    .bind(url)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await
        })??;
        Ok(())
    }

    pub async fn list_urls(&self, user_id: u32) -> Result<Vec<String>> {
        Ok(sqlx::query_as("SELECT url FROM station_urls WHERE user_id = ?")
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r: (String,)| r.0)
            .collect())
    }

    pub async fn list_game_sessions_async(&self) -> Result<Vec<GameSession>> {
        let mut sessions: Vec<GameSession> = sqlx::query_as(
            r"
        SELECT
            g.type_id as session_type,
            g.id as session_id,
            g.creator_id,
            g.attributes
        FROM game_sessions AS g
        WHERE destroyed_at IS NULL
        ",
        )
        .fetch_all(&self.pool)
        .await?;

        for session in &mut sessions {
            session.participants = sqlx::query_as(
                r"
                SELECT
                    user_id,
                    username as name
                FROM participants p, users u
                WHERE u.id = user_id AND game_id = ?
                ",
            )
            .bind(session.session_id)
            .fetch_all(&self.pool)
            .await?;

            for participant in &mut session.participants {
                participant.station_urls = sqlx::query_as(
                    r"
                    SELECT url
                    FROM station_urls
                    WHERE user_id = ?
                    ",
                )
                .bind(participant.user_id)
                .fetch_all(&self.pool)
                .await?
                .into_iter()
                .map(|r: (String,)| r.0)
                .collect();
            }
        }
        Ok(sessions)
    }

    pub async fn delete_game_session_by_id_async(&self, session_id: u32) -> Result<()> {
        sqlx::query("UPDATE game_sessions SET destroyed_at=CURRENT_TIMESTAMP WHERE id = ?")
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[derive(Debug, sqlx::FromRow)]
pub struct User {
    pub id: u32,
    pub username: String,
    pub ubi_id: String,
    pub is_online: bool,
}

/// A pending invitation into a game session (see the `game_session_invites` migration).
#[derive(Debug, sqlx::FromRow)]
pub struct GameSessionInvite {
    pub session_type: u32,
    pub session_id: u32,
    pub sender: u32,
    pub receiver: u32,
    pub message: String,
    /// Creation time, already packed into Quazal's on-the-wire date format.
    pub created_at: u64,
}

#[derive(Debug, sqlx::FromRow)]
pub struct GameSession {
    pub session_type: u32,
    pub session_id: u32,
    pub creator_id: u32,
    pub attributes: String,
    #[sqlx(skip)]
    pub participants: Vec<Participant>,
}

#[derive(Debug, sqlx::FromRow)]
pub struct Participant {
    pub user_id: u32,
    pub name: String,
    #[sqlx(skip)]
    pub station_urls: Vec<String>,
}

#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct Invite {
    pub id: i64,
    pub sender: u32,
    pub receiver: u32,
    /// The room this invitation points at. `None` when the host had no joinable session at
    /// the time of the invitation - the invitation is then delivered but cannot be resolved.
    pub session_type: Option<u32>,
    pub session_id: Option<u32>,
    /// A join request queued it (`JoinNow`): delivered as a join the player asked for.
    pub join_request: bool,
}

/// A live game session and who is in it, for the presence feed.
#[derive(Debug, Clone, Default)]
pub struct LiveSession {
    pub id: u32,
    pub attributes: String,
    pub players: Vec<String>,
    /// Its host's name, and when it was made (Unix seconds).
    pub host: String,
    pub created: i64,
    /// Its host's account, and each player's (in `players`' order).
    pub host_id: u32,
    pub player_ids: Vec<u32>,
    /// Invite only, or with private seats only: not for anyone to join.
    pub private: bool,
}

impl Storage {
    /// Registered players (name, online) and live sessions with their
    /// players, for the community API's presence feed.
    pub fn presence(&self) -> Result<(Vec<(String, bool)>, Vec<LiveSession>)> {
        run(self.presence_async())?
    }

    pub async fn presence_async(&self) -> Result<(Vec<(String, bool)>, Vec<LiveSession>)> {
        let players: Vec<(String, bool)> = sqlx::query_as("SELECT username, is_online FROM users WHERE ubi_id IS NOT NULL ORDER BY username COLLATE NOCASE")
            .fetch_all(&self.pool)
            .await?;
        Ok((players, self.live_sessions_async().await?))
    }

    /// Live sessions with their players (newest first), for presence and what's being played.
    pub async fn live_sessions_async(&self) -> Result<Vec<LiveSession>> {
        let sessions: Vec<(u32, String, String, i64, bool, u32)> = sqlx::query_as(&format!(
            "SELECT g.id, COALESCE(g.attributes, ''), COALESCE(u.username, ''), COALESCE(unixepoch(g.created_at), 0),
                    EXISTS (SELECT 1 FROM advertised_sessions a WHERE a.session_id = g.id AND a.user_id = g.creator_id AND a.invite_only = 1) OR {PRIVATE_SEATS_ONLY}
                    , g.creator_id
             FROM game_sessions g LEFT JOIN users u ON u.id = g.creator_id WHERE g.destroyed_at IS NULL ORDER BY g.id DESC"
        ))
        .fetch_all(&self.pool)
        .await?;
        // Participants and guests (who joined a public match: its host never adds them).
        let members: Vec<(u32, u32, String)> = sqlx::query_as(
            "SELECT p.game_id, u.id, u.username FROM participants p JOIN users u ON u.id = p.user_id
             UNION SELECT gu.game_id, u.id, u.username FROM guests gu JOIN users u ON u.id = gu.user_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let live = sessions
            .into_iter()
            .map(|(id, attributes, host, created, private, host_id)| {
                let mine: Vec<&(u32, u32, String)> = members.iter().filter(|(g, ..)| *g == id).collect();
                LiveSession {
                    id,
                    attributes,
                    host,
                    created,
                    private,
                    host_id,
                    player_ids: mine.iter().map(|(_, user, _)| *user).collect(),
                    players: mine.iter().map(|(.., name)| name.clone()).collect(),
                }
            })
            .filter(|s| !s.players.is_empty())
            .collect();
        Ok(live)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn temp_storage(name: &str) -> (Storage, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("fe-storage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.db");
        let logger = Logger::root(slog::Discard, slog::o!());
        (Storage::open(logger, db.to_str().unwrap()).unwrap(), dir)
    }

    /// A user with an id of the test's choosing, clear of the ids other tests' accounts get
    /// (what the module's process-wide state, e.g. unjoinable.rs, keys by).
    pub(crate) fn insert_user_with_id(storage: &Storage, id: u32, username: &str) {
        run(async {
            sqlx::query(
                "INSERT INTO users (id, username, password_hash, ubi_id, name_key, token_epoch, tickets_after)
                 VALUES (?, ?, 'x', ?, ?, 1, unixepoch())",
            )
            .bind(id)
            .bind(username)
            .bind(format!("ubi-{id}"))
            .bind(name_key(username))
            .execute(&storage.pool)
            .await
        })
        .unwrap()
        .unwrap();
    }

    /// A game session with an id of the test's choosing, clear of the ids other tests' rooms
    /// get (what the module's process-wide state keys by).
    pub(crate) fn insert_game_session_with_id(storage: &Storage, id: u32, creator: u32, type_id: u32, attributes: &str) {
        run(async {
            sqlx::query("INSERT INTO game_sessions (id, type_id, creator_id, attributes) VALUES (?, ?, ?, ?)")
                .bind(id)
                .bind(type_id)
                .bind(creator)
                .bind(attributes)
                .execute(&storage.pool)
                .await
        })
        .unwrap()
        .unwrap();
    }

    /// Lobby chat goes to the match a player joined, not the party they made after it.
    #[test]
    fn the_current_room_is_the_match_before_a_newer_party() {
        let (storage, dir) = temp_storage("current-room");
        let mut ids = vec![];
        for name in ["Host", "Joiner"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host, joiner] = ids[..] else { unreachable!() };
        let current = |user| run(storage.current_room(user)).unwrap().unwrap();
        let game = storage.create_game_session(host, 1, "113 => 0;3 => 4;4 => 0".into()).unwrap();
        storage.add_participants(1, game, vec![], vec![host]).unwrap();
        let party = storage.create_game_session(joiner, 1, "113 => 1;3 => 8;4 => 0".into()).unwrap();
        storage.add_participants(1, party, vec![], vec![joiner]).unwrap();
        assert_eq!(current(joiner), Some(party), "only in their party");
        storage.add_guest(game, joiner, false).unwrap();
        assert_eq!(current(joiner), Some(game), "in the match too");
        assert_eq!(current(host), Some(game));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_split_copy_is_as_private_as_its_room() {
        let (storage, dir) = temp_storage("split-private");
        let mut ids = vec![];
        for name in ["Host", "Member", "Other"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host, member, other] = ids[..] else { unreachable!() };
        let announce = |user, session, invite_only| run(storage.set_advertised_session_async(user, Some(session), invite_only, b"data")).unwrap().unwrap();
        // A party its host announced invite-only.
        let party = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        storage.add_participants(1, party, vec![], vec![host, member, other]).unwrap();
        announce(host, party, true);
        let copy = storage.split_game_session(member, 1, party).unwrap().unwrap();
        assert!(storage.is_invite_only_session(copy).unwrap(), "the copy isn't open to anyone");
        // The member's own announcement of the room goes first, and keeps its data.
        announce(other, party, true);
        let again = storage.split_game_session(other, 1, party).unwrap().unwrap();
        assert!(storage.is_invite_only_session(again).unwrap());
        let ads = run(storage.list_advertised_sessions_async()).unwrap().unwrap();
        assert_eq!(ads.get(&other), Some(&(again, true, b"data".to_vec())));
        // A public room's copy stays public.
        let public = storage.create_game_session(host, 1, "113 => 0".into()).unwrap();
        storage.add_participants(1, public, vec![], vec![host, member]).unwrap();
        announce(host, public, false);
        let open = storage.split_game_session(member, 1, public).unwrap().unwrap();
        assert!(!storage.is_invite_only_session(open).unwrap(), "a public match's copy is public");
        // Matches and parties told apart for the friend list.
        let matches = run(storage.matches_among_async(&[party, copy, public, open, 999_999])).unwrap().unwrap();
        assert_eq!(matches, vec![public, open]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_pending_invitation_follows_a_host_migration() {
        let (storage, dir) = temp_storage("invite-rebind");
        let mut ids = vec![];
        for name in ["Host", "Taker", "Guest"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host, taker, guest] = ids[..] else { unreachable!() };
        let game = storage.create_game_session(host, 1, "113 => 0;3 => 4;4 => 0".into()).unwrap();
        storage.add_participants(1, game, vec![], vec![host, taker]).unwrap();
        storage.add_join_request(host, guest, 1, game).unwrap();
        let found = |s: &Storage| run(s.find_pending_invited_session_async(guest, 1, &[])).unwrap().unwrap().map(|s| s.session_id);
        assert_eq!(found(&storage), Some(game));
        let (copy, _) = storage.migrate_game_session(taker, 1, game).unwrap().unwrap();
        assert_eq!(storage.rebind_invites(game, copy, taker).unwrap(), 1);
        assert_eq!(found(&storage), Some(copy), "the invitation names the room the new host took over");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_database_is_in_wal_mode_for_the_live_backup() {
        let (storage, dir) = temp_storage("wal");
        let mode: String = run(sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&storage.pool)).unwrap().unwrap();
        assert_eq!(mode, "wal");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_database_a_newer_release_migrated_still_opens() {
        let (storage, dir) = temp_storage("newer");
        run(async {
            sqlx::query("INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (29991231000000, 'from a newer release', 1, x'00', 0)")
                .execute(&storage.pool)
                .await
        })
        .unwrap()
        .unwrap();
        drop(storage);
        let logger = Logger::root(slog::Discard, slog::o!());
        Storage::open(logger, dir.join("test.db").to_str().unwrap()).expect("the release before opens it");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sample_accounts_cannot_log_in() {
        let (storage, dir) = temp_storage("samples");
        for name in ["Foo", "sam_the_fisher", "Server"] {
            let id = storage.find_user_id_by_name(name).unwrap();
            assert!(id.is_some(), "{name} should still exist (ids are referenced)");
            for password in ["", "password", "sam"] {
                assert!(
                    matches!(storage.login_user(name, password).unwrap(), Err(LoginError::InvalidPassword)),
                    "{name} must not be able to log in"
                );
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_games_own_sign_in_vouches_for_it() {
        let (storage, dir) = temp_storage("vouches");
        storage.register_user("Dominik", "pw", Some("DOMINIK-UBI")).unwrap();
        let id = storage.find_user_id_by_name("Dominik").unwrap().unwrap();
        let since = crate::clients::now() - crate::clients::VOUCHES_FOR;
        let current = |s: &Storage| run(s.has_current_client(id, since)).unwrap().unwrap();
        let note = |s: &Storage, client: &str, ok: bool| run(s.note_client_sign_in(id, client, ok)).unwrap().unwrap();
        assert!(!current(&storage), "nothing signed in yet");
        // A current launcher alone doesn't let the game in.
        note(&storage, "launcher/0.4.5", true);
        assert!(!current(&storage), "a launcher's sign-in vouched for the game");
        // An outdated (or refused) game, then a current launcher: still refused.
        note(&storage, "game/0.4.3", false);
        note(&storage, "launcher/0.4.5", true);
        assert!(!current(&storage), "a current launcher let an outdated game back in");
        // The current game itself gets in, and a launcher after it changes nothing.
        note(&storage, "game/0.4.5", true);
        assert!(current(&storage), "a current game was kept out");
        note(&storage, "launcher/0.4.5", true);
        assert!(current(&storage));
        // An outdated launcher trying after it still shuts the game out, as before.
        note(&storage, "launcher/0.1.0", false);
        assert!(!current(&storage));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn presence_follows_the_game_connection() {
        let (storage, dir) = temp_storage("presence");
        storage.register_user("Tank", "pw", Some("TANK-UBI")).unwrap();
        let online = |s: &Storage| s.find_user_by_ubi_id("TANK-UBI").unwrap().unwrap().is_online;
        let id = storage.find_user_id_by_name("Tank").unwrap().unwrap();

        assert!(matches!(storage.login_user("Tank", "pw").unwrap(), Ok(_)));
        assert!(!online(&storage), "a launcher login is not being in the game");
        let last_login: Option<String> = run(sqlx::query_scalar("SELECT CAST(last_login AS TEXT) FROM users WHERE id = ?")
            .bind(id)
            .fetch_one(&storage.pool))
        .unwrap()
        .unwrap();
        assert!(last_login.is_some_and(|t| t.len() > 4), "last_login must be a timestamp");

        storage.create_user_session(id, &[0u8; 32]).unwrap();
        assert!(!online(&storage), "a ticket alone (the launcher's connection test) is not being in the game");
        storage.set_online(id).unwrap();
        assert!(online(&storage));
        storage.delete_user_session(id).unwrap();
        assert!(!online(&storage));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restart_clears_sessions_and_invites() {
        let (storage, dir) = temp_storage("restart");
        storage.register_user("Nexus", "pw", Some("NEXUS-UBI")).unwrap();
        let id = storage.find_user_id_by_name("Nexus").unwrap().unwrap();
        let game = storage.create_game_session(id, 1, "101 => 3".into()).unwrap();
        storage.add_participants(1, game, vec![id], vec![]).unwrap();
        let count = |table: &str| -> i64 { run(sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}")).fetch_one(&storage.pool)).unwrap().unwrap() };
        run(storage.set_advertised_session_async(id, Some(game), true, &[1, 2, 3])).unwrap().unwrap();
        storage.invalidate_sessions().unwrap();
        for table in [
            "game_sessions",
            "participants",
            "invites",
            "station_urls",
            "user_sessions",
            "advertised_sessions",
            "game_session_invites",
        ] {
            assert_eq!(count(table), 0, "{table} must be empty after a restart");
        }
        assert!(storage.find_user_id_by_name("Nexus").unwrap().is_some(), "accounts stay");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn signing_out_keeps_the_end_of_sessions_that_already_ended() {
        let (storage, dir) = temp_storage("ended");
        storage.register_user("Host", "pw", Some("HOST")).unwrap();
        let host = storage.find_user_id_by_name("Host").unwrap().unwrap();
        let ended = storage.create_game_session(host, 1, "101 => 3".into()).unwrap();
        let open = storage.create_game_session(host, 1, "101 => 3".into()).unwrap();
        run(sqlx::query("UPDATE game_sessions SET destroyed_at = '2026-01-01 00:00:00' WHERE id = ?")
            .bind(ended)
            .execute(&storage.pool))
        .unwrap()
        .unwrap();
        storage.delete_user_session(host).unwrap();
        let end = |id: u32| -> Option<String> {
            run(sqlx::query_scalar("SELECT destroyed_at FROM game_sessions WHERE id = ?").bind(id).fetch_one(&storage.pool))
                .unwrap()
                .unwrap()
        };
        assert_eq!(end(ended).as_deref(), Some("2026-01-01 00:00:00"), "a finished match keeps its length");
        assert!(end(open).is_some_and(|e| e.as_str() > "2026-01-01 00:00:00"), "the open one ends now");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn purging_ended_sessions_never_hands_an_id_out_again() {
        let (storage, dir) = temp_storage("ids");
        storage.register_user("Host", "pw", Some("HOST")).unwrap();
        let host = storage.find_user_id_by_name("Host").unwrap().unwrap();
        let first = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        let last = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        run(sqlx::query("UPDATE game_sessions SET destroyed_at = datetime('now', '-1 hour')").execute(&storage.pool))
            .unwrap()
            .unwrap();
        run(storage.purge_stale_async()).unwrap().unwrap();
        let next = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        assert!(next > last && last > first, "{first} {last} {next}: ids keep climbing");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn who_was_in_a_long_ended_match_goes_with_the_purge() {
        let (storage, dir) = temp_storage("purge-members");
        for (name, ubi) in [("Host", "HOST"), ("Guest", "GUEST")] {
            storage.register_user(name, "pw", Some(ubi)).unwrap();
        }
        let id = |n: &str| storage.find_user_id_by_name(n).unwrap().unwrap();
        let (host, guest) = (id("Host"), id("Guest"));
        let old = storage.create_game_session(host, 1, "113 => 0".into()).unwrap();
        let recent = storage.create_game_session(host, 1, "113 => 0".into()).unwrap();
        let live = storage.create_game_session(host, 1, "113 => 0".into()).unwrap();
        for room in [old, recent, live] {
            storage.add_participants(1, room, vec![], vec![host, guest]).unwrap();
        }
        // Matches the coordinator hasn't taken yet: their rows stay, their members needn't.
        run(sqlx::query("UPDATE game_sessions SET peak_players = 2").execute(&storage.pool)).unwrap().unwrap();
        run(sqlx::query("UPDATE game_sessions SET destroyed_at = datetime('now', '-2 hours') WHERE id = ?")
            .bind(old)
            .execute(&storage.pool))
        .unwrap()
        .unwrap();
        run(sqlx::query("UPDATE game_sessions SET destroyed_at = datetime('now', '-5 minutes') WHERE id = ?")
            .bind(recent)
            .execute(&storage.pool))
        .unwrap()
        .unwrap();
        run(storage.purge_stale_async()).unwrap().unwrap();
        assert!(storage.session_creator(old).unwrap().is_some(), "kept for the coordinator");
        assert!(!storage.was_member(old, guest).unwrap(), "who was in it went");
        assert!(storage.was_member(recent, guest).unwrap(), "just ended: a split may carry it on");
        assert_eq!(storage.session_members(live).unwrap().unwrap().1.len(), 2);
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn past_members_stay_members_of_a_session_after_they_are_taken_off_it() {
        let (storage, dir) = temp_storage("past-members");
        for (name, ubi) in [("Host", "HOST"), ("Member", "MEMBER"), ("Guest", "GUEST"), ("Stranger", "STRANGER")] {
            storage.register_user(name, "pw", Some(ubi)).unwrap();
        }
        let id = |n: &str| storage.find_user_id_by_name(n).unwrap().unwrap();
        let (host, member, guest, stranger) = (id("Host"), id("Member"), id("Guest"), id("Stranger"));
        let party = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        storage.add_participants(1, party, vec![], vec![host, member]).unwrap();
        assert!(storage.add_guest(party, guest, true).unwrap());
        assert!(storage.was_member(party, member).unwrap());
        assert!(storage.was_member(party, guest).unwrap(), "a guest is a member too");

        storage.remove_participants(1, party, vec![member, guest]).unwrap();
        assert!(!storage.session_members(party).unwrap().unwrap().1.contains(&member));
        assert!(storage.was_member(party, member).unwrap(), "taken off it, still once in it");
        assert!(storage.was_member(party, guest).unwrap());
        assert!(!storage.was_member(party, stranger).unwrap(), "never in it");
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invitations_go_when_the_player_joins_elsewhere_or_the_join_cant_work() {
        let (storage, _dir) = temp_storage("drop-invites");
        for (name, ubi) in [("Tea", "TEA"), ("Other", "OTHER"), ("Player", "PLAYER")] {
            storage.register_user(name, "pw", Some(ubi)).unwrap();
        }
        let id = |n: &str| storage.find_user_id_by_name(n).unwrap().unwrap();
        let (tea, other, player) = (id("Tea"), id("Other"), id("Player"));
        let room = |host| {
            let r = storage.create_game_session(host, 1, "113 => 0;103 => 2165463540;3 => 4;4 => 4".into()).unwrap();
            storage.add_participants(1, r, vec![host], vec![]).unwrap();
            r
        };
        let (teas, others) = (room(tea), room(other));
        let invite = |from, into| run(storage.add_invite_async(from, player, Some(1), Some(into))).unwrap().unwrap();
        let pending = || storage.find_pending_invited_session(player, 1, &[]).unwrap().map(|s| s.session_id);

        // Joined another room: the invitations into others go, not the one into that room.
        invite(tea, teas);
        invite(other, others);
        assert_eq!(storage.drop_invites_to(player, Some(others)).unwrap(), 1);
        assert_eq!(pending(), Some(others), "the room they joined keeps its invitation");

        // Asked for a new match: all of them go.
        invite(tea, teas);
        assert_eq!(storage.drop_invites_to(player, None).unwrap(), 2);
        assert_eq!(pending(), None);

        // A join into one that can't work: only that one goes.
        invite(tea, teas);
        invite(other, others);
        assert_eq!(storage.drop_invite_into(player, teas).unwrap(), 1);
        assert_eq!(pending(), Some(others));
        assert_eq!(storage.drop_invite_into(player, teas).unwrap(), 0);
    }

    #[test]
    fn a_party_members_invitation_is_to_that_party() {
        let (storage, dir) = temp_storage("member-invite");
        for (name, ubi) in [("Host", "HOST"), ("Member", "MEMBER"), ("Friend", "FRIEND")] {
            storage.register_user(name, "pw", Some(ubi)).unwrap();
        }
        let id = |n: &str| storage.find_user_id_by_name(n).unwrap().unwrap();
        let (host, member, friend) = (id("Host"), id("Member"), id("Friend"));
        let party = storage.create_game_session(host, 1, "113 => 1;103 => 0".into()).unwrap();
        storage.add_participants(1, party, vec![], vec![host, member]).unwrap();
        let private = storage.create_game_session(host, 1, "113 => 0;3 => 0;4 => 4".into()).unwrap();
        storage.add_participants(1, private, vec![host, member], vec![]).unwrap();
        // The invite handler binds a member's invitation only for one the host is friends with.
        run(storage.make_friends(host, member)).unwrap().unwrap();

        let parties = run(storage.member_parties_async(member)).unwrap().unwrap();
        assert_eq!(parties.iter().map(|s| s.session_id).collect::<Vec<_>>(), [party], "the party, not the host's private match");
        assert!(run(storage.member_parties_async(host)).unwrap().unwrap().is_empty(), "a host's own rooms are its own");

        run(storage.add_invite_async(member, friend, Some(1), Some(party))).unwrap().unwrap();
        let found = storage.find_pending_invited_session(friend, 1, &[member]).unwrap();
        assert_eq!(found.map(|s| s.session_id), Some(party), "the invited friend finds the member's party");
        assert!(storage.is_invited(friend, party).unwrap());
        // Another host's invitation, older: searching for that host finds its room, and for the
        // member the member's party (by who sent it, not only whose room it is).
        let other_host = {
            storage.register_user("Other", "pw", Some("OTHER")).unwrap();
            id("Other")
        };
        let other_party = storage.create_game_session(other_host, 1, "113 => 1;103 => 0".into()).unwrap();
        storage.add_participants(1, other_party, vec![], vec![other_host]).unwrap();
        run(storage.add_invite_async(other_host, friend, Some(1), Some(other_party))).unwrap().unwrap();
        run(storage.add_invite_async(member, friend, Some(1), Some(party))).unwrap().unwrap();
        let picked = |hosts: &[u32]| storage.find_pending_invited_session(friend, 1, hosts).unwrap().map(|s| s.session_id);
        assert_eq!(picked(&[other_host]), Some(other_party));
        assert_eq!(picked(&[member]), Some(party), "the member's invitation, matched by its sender");

        // Only while the host trusts the member and welcomes the invitee, checked each time.
        run(storage.remove_friend(host, member)).unwrap().unwrap();
        assert!(!storage.is_invited(friend, party).unwrap(), "no longer the host's friend");
        assert!(storage.find_pending_invited_session(friend, 1, &[member]).unwrap().map(|s| s.session_id) != Some(party));
        run(storage.make_friends(host, member)).unwrap().unwrap();
        assert!(storage.is_invited(friend, party).unwrap(), "friends again");
        run(storage.block(host, friend)).unwrap().unwrap().unwrap();
        assert!(!storage.is_invited(friend, party).unwrap(), "the host blocked the invitee");
        assert!(!storage.consume_invite_for_session(friend, 1, party).unwrap());
        run(storage.unblock(host, friend)).unwrap().unwrap();
        run(storage.block(member, host)).unwrap().unwrap().unwrap();
        assert!(!storage.is_invited(friend, party).unwrap(), "the member blocked the host");
        run(storage.unblock(member, host)).unwrap().unwrap();
        run(storage.make_friends(host, member)).unwrap().unwrap();
        assert!(storage.is_invited(friend, party).unwrap(), "all well again");

        // Only while it's a party: its participants may change its attributes, and a member's
        // invitation never leads into a private match.
        storage.update_game_session(1, party, "113 => 0;3 => 0;4 => 4".into()).unwrap();
        assert!(
            storage.find_pending_invited_session(friend, 1, &[member]).unwrap().map(|s| s.session_id) != Some(party),
            "turned into a match"
        );
        assert!(!storage.is_invited(friend, party).unwrap(), "no way into it as a private match");
        assert!(!storage.consume_invite_for_session(friend, 1, party).unwrap(), "nor does joining it count as invited");
        storage.update_game_session(1, party, "113 => 1;103 => 0".into()).unwrap();
        assert!(storage.is_invited(friend, party).unwrap(), "a party again");

        // Only while the member is in it.
        storage.remove_participants(1, party, vec![member]).unwrap();
        assert!(!storage.is_invited(friend, party).unwrap(), "the member left");
        assert!(storage.find_pending_invited_session(friend, 1, &[member]).unwrap().map(|s| s.session_id) != Some(party));

        // A guest of a party (anyone may join one by its id) has no say in it.
        assert!(storage.add_guest(party, member, true).unwrap());
        assert!(
            run(storage.member_parties_async(member)).unwrap().unwrap().is_empty(),
            "a guest isn't a member who may invite"
        );
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_join_without_an_invitation_holds_as_its_invitation_would() {
        let (storage, dir) = temp_storage("join-now");
        for (name, ubi) in [("Host", "HOST"), ("Member", "MEMBER"), ("Joiner", "JOINER")] {
            storage.register_user(name, "pw", Some(ubi)).unwrap();
        }
        let id = |n: &str| storage.find_user_id_by_name(n).unwrap().unwrap();
        let (host, member, joiner) = (id("Host"), id("Member"), id("Joiner"));
        let game = storage.create_game_session(host, 1, "113 => 0;3 => 8;4 => 0".into()).unwrap();
        storage.add_participants(1, game, vec![], vec![host]).unwrap();
        storage.register_urls(host, vec!["prudp:/address=10.0.0.1;port=3074".into()]).unwrap();
        let target = |via: Option<u32>| crate::join_now::Target {
            session_type: 1,
            room: game,
            host,
            via,
            friend: via.unwrap_or(host),
        };
        let found = |via: Option<u32>| storage.find_join_target_session(joiner, &target(via)).unwrap();

        let room = found(None).expect("the host's public match");
        assert_eq!(room.session_id, game);
        assert!(
            room.participants.iter().any(|p| p.user_id == host && !p.station_urls.is_empty()),
            "answered with the host's addresses: {:?}",
            room.participants
        );
        assert!(!storage.is_invited(joiner, game).unwrap(), "no invitation was queued");
        assert!(found(Some(member)).is_none(), "through someone who isn't in it");
        storage.add_guest(game, member, false).unwrap();
        assert!(found(Some(member)).is_some(), "through a guest of the public match (no trust needed)");
        // Through a member, only while the host and the joiner haven't blocked each other (the
        // host's own is checked when it's asked for, as JoinNow does before an invitation from
        // the host); and only while it's still a public match.
        run(storage.block(host, joiner)).unwrap().unwrap().unwrap();
        assert!(found(Some(member)).is_none(), "the host blocked the joiner");
        run(storage.unblock(host, joiner)).unwrap().unwrap();
        storage.update_game_session(1, game, "113 => 0;3 => 0;4 => 8".into()).unwrap();
        assert!(found(None).is_none(), "private seats only: a private match now");
        storage.update_game_session(1, game, "113 => 0;3 => 8;4 => 0".into()).unwrap();
        assert!(found(None).is_some(), "public again");
        // The friend the game searches for gone from it (a host migration moved the join on
        // to a new host): not that room.
        let gone = crate::join_now::Target { friend: joiner, ..target(None) };
        assert!(storage.find_join_target_session(joiner, &gone).unwrap().is_none(), "the friend searched for isn't in it");
        let other = crate::join_now::Target { session_type: 2, ..target(None) };
        assert!(storage.find_join_target_session(joiner, &other).unwrap().is_none(), "another session type");
        drop(storage);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn guests_who_joined_a_public_match_are_in_it_until_they_go() {
        let (storage, dir) = temp_storage("guests");
        for (name, ubi) in [("Host", "HOST"), ("Found", "FOUND"), ("Asked", "ASKED")] {
            storage.register_user(name, "pw", Some(ubi)).unwrap();
        }
        let id = |n: &str| storage.find_user_id_by_name(n).unwrap().unwrap();
        let (host, found, asked) = (id("Host"), id("Found"), id("Asked"));
        let game = storage.create_game_session(host, 1, "113 => 0".into()).unwrap();
        storage.add_participants(1, game, vec![], vec![host]).unwrap();
        let players = |storage: &Storage| {
            let (_, live) = storage.presence().unwrap();
            let mut p = live.into_iter().find(|s| s.id == game).map(|s| s.players).unwrap_or_default();
            p.sort();
            p
        };

        assert!(storage.add_guest(game, found, false).unwrap());
        assert!(storage.add_guest(game, asked, false).unwrap());
        assert!(!storage.add_guest(game, found, false).unwrap(), "joining twice is one guest");
        assert!(!storage.add_guest(game, host, false).unwrap(), "the host is no guest");
        assert_eq!(players(&storage), ["Asked", "Found", "Host"]);
        assert_eq!(storage.session_members(game).unwrap().unwrap().1, [host], "guests get no say over the session");
        assert!(storage.share_session(found, asked).unwrap(), "two guests share the match (NAT probes between them)");
        assert!(storage.share_session(host, found).unwrap());
        assert!(run(storage.is_in_session(found, game)).unwrap().unwrap(), "a guest may announce the match to friends");
        // What the game sees: the host, then the guests; and a friend found in the match.
        let seen = storage.search_sessions_with_participants(1, &[asked], 50).unwrap();
        assert_eq!(seen.len(), 1, "a guest's friends find the match");
        assert_eq!(seen[0].participants.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Host", "Found", "Asked"]);

        assert_eq!(storage.leave_game_session(found, game).unwrap(), Some(false), "a guest leaving ends nothing");
        storage.remove_participants(1, game, vec![asked]).unwrap();
        assert_eq!(players(&storage), ["Host"], "left, and removed by the host");

        assert_eq!(storage.leave_game_session(host, game).unwrap(), Some(true), "the host alone kept it going");
        assert!(!storage.add_guest(game, found, false).unwrap(), "no joining a match that's over");
        // A room matchmaking doesn't list (private seats only): only by invitation.
        let private = storage.create_game_session(host, 1, "113 => 0;3 => 0;4 => 2".into()).unwrap();
        storage.add_participants(1, private, vec![], vec![host]).unwrap();
        assert!(!storage.add_guest(private, found, false).unwrap(), "a private room isn't joined from a search");
        assert!(storage.add_guest(private, found, true).unwrap(), "invited, it is");
        // Made a participant: listed once, and the guest row goes.
        storage.add_participants(1, private, vec![found], vec![]).unwrap();
        let (_, live) = storage.presence().unwrap();
        let p = live.into_iter().find(|s| s.id == private).unwrap().players;
        assert_eq!(p.iter().filter(|n| *n == "Found").count(), 1, "{p:?}");
        // Their game gone: in nobody's match.
        storage.add_guest(private, asked, true).unwrap();
        storage.delete_user_session(asked).unwrap();
        assert!(!storage.share_session(asked, host).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Outside private matches only the host is who they say for probes: anyone may become a
    /// guest of, or add themselves to, a public match or a party without playing. In a
    /// private match, membership is enough.
    #[test]
    fn probes_trust_only_the_host_of_a_public_match() {
        let (storage, dir) = temp_storage("probe_trust");
        for name in ["Host", "Found", "Asked", "Walkin"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
        }
        let id = |n: &str| storage.find_user_id_by_name(n).unwrap().unwrap();
        let (host, found, asked, walkin) = (id("Host"), id("Found"), id("Asked"), id("Walkin"));
        let public = storage.create_game_session(host, 1, "113 => 0;3 => 8;4 => 0".into()).unwrap();
        storage.add_participants(1, public, vec![], vec![host]).unwrap();
        storage.add_guest(public, found, false).unwrap();
        storage.add_guest(public, asked, false).unwrap();
        storage.add_participants(1, public, vec![], vec![walkin]).unwrap();
        let trusted = |a: u32, b: u32| storage.share_session_for_probes(a, b).unwrap();
        assert!(storage.share_session(found, asked).unwrap(), "members all the same (the relay carries them)");
        assert!(!trusted(found, asked) && !trusted(asked, found), "two guests: not on membership alone");
        assert!(!trusted(walkin, found) && !trusted(found, walkin), "nor a participant who added themselves");
        assert!(trusted(found, host) && trusted(host, found) && trusted(walkin, host), "the host, either way");
        // A party: anyone may add themselves to one (its id is all it takes), so only its host.
        let party = storage.create_game_session(walkin, 1, "113 => 1".into()).unwrap();
        storage.add_participants(1, party, vec![], vec![walkin]).unwrap();
        storage.add_guest(party, found, false).unwrap();
        storage.add_participants(1, party, vec![], vec![asked]).unwrap();
        assert!(trusted(walkin, found) && trusted(asked, walkin), "its host, either way");
        assert!(!trusted(found, asked), "two who joined a party: not on membership alone");
        // A private match: its members got in by invitation or with the host.
        let private = storage.create_game_session(host, 1, "113 => 0;3 => 0;4 => 4".into()).unwrap();
        storage.add_participants(1, private, vec![], vec![host]).unwrap();
        storage.add_guest(private, asked, true).unwrap();
        storage.add_guest(private, found, true).unwrap();
        assert!(trusted(found, asked), "a private match");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_relay_carries_only_players_the_server_put_together() {
        let (storage, dir) = temp_storage("relay_pairs");
        for name in ["Host", "Guest", "Stranger", "Friend"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
        }
        let id = |n: &str| storage.find_user_id_by_name(n).unwrap().unwrap();
        let (host, guest, friend) = (id("Host"), id("Guest"), id("Friend"));
        assert!(!storage.may_relay("guest", "host").unwrap(), "no room yet");
        // A private room: its host is reached only by who's in it, or invited.
        let private = storage.create_game_session(host, 1, "113 => 0;3 => 0;4 => 2".into()).unwrap();
        storage.add_participants(1, private, vec![], vec![host]).unwrap();
        assert!(!storage.may_relay("Guest", "Host").unwrap(), "a private room isn't for strangers");
        storage.add_game_session_invites(1, private, host, &[friend], "").unwrap();
        assert!(storage.may_relay("friend", "HOST").unwrap(), "invited");
        assert!(storage.may_relay("host", "friend").unwrap(), "and the other way");
        assert!(!storage.may_relay("Stranger", "Friend").unwrap());
        // A public match: anyone may reach its host (matchmaking does before the join), and
        // the host its guests once they're in.
        let public = storage.create_game_session(host, 1, "113 => 0".into()).unwrap();
        storage.add_participants(1, public, vec![], vec![host]).unwrap();
        assert!(storage.may_relay("Stranger", "Host").unwrap());
        assert!(!storage.may_relay("Host", "Stranger").unwrap(), "not the other way: they may not have joined");
        assert!(storage.add_guest(public, guest, false).unwrap());
        assert!(storage.may_relay("Host", "Guest").unwrap());
        assert!(!storage.may_relay("Stranger", "Guest").unwrap(), "a guest isn't a host");
        assert!(!storage.may_relay("Nobody", "Host").unwrap(), "no such player");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A player who found a public match is reached by its players before their join arrives
    /// (the host's game tells them to connect first), and reaches them; only them, briefly.
    #[test]
    fn the_players_of_a_public_match_reach_a_newcomer_before_the_join() {
        let (storage, dir) = temp_storage("relay_joining");
        for name in ["PjHost", "PjGuest", "PjJoiner", "PjStranger"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
        }
        // Ids no other test's players have: who's joining is kept for the whole server.
        run(sqlx::query("UPDATE users SET id = id + 7000000 WHERE username LIKE 'Pj%'").execute(&storage.pool))
            .unwrap()
            .unwrap();
        let id = |n: &str| storage.find_user_id_by_name(n).unwrap().unwrap();
        let (host, guest, joiner) = (id("PjHost"), id("PjGuest"), id("PjJoiner"));
        let public = storage.create_game_session(host, 1, "113 => 0".into()).unwrap();
        storage.add_participants(1, public, vec![], vec![host]).unwrap();
        assert!(storage.add_guest(public, guest, false).unwrap());
        let mut members = storage.public_session_members(host).unwrap();
        members.sort();
        assert_eq!(members, [(host, "PjHost".to_string()), (guest, "PjGuest".to_string())]);
        assert!(storage.public_session_members(guest).unwrap().is_empty(), "a guest hosts nothing");
        assert!(!storage.may_relay("PjGuest", "PjJoiner").unwrap(), "not before they probe the host");
        // What the probe of the host notes (nat_traversal).
        let ids: Vec<u32> = members.iter().map(|(id, _)| *id).collect();
        crate::pending_joins::note(host, joiner, &ids);
        assert!(storage.may_relay("PjGuest", "PjJoiner").unwrap(), "the guest reaches the newcomer");
        assert!(storage.may_relay("PjJoiner", "PjGuest").unwrap(), "and the other way");
        assert!(storage.may_relay("PjHost", "PjJoiner").unwrap());
        assert!(!storage.may_relay("PjStranger", "PjJoiner").unwrap(), "a stranger still can't");
        assert!(!storage.may_relay("PjStranger", "PjGuest").unwrap());
        // A private room has no members anyone may reach.
        let private = storage.create_game_session(guest, 1, "113 => 0;3 => 0;4 => 2".into()).unwrap();
        storage.add_participants(1, private, vec![], vec![guest]).unwrap();
        assert!(storage.public_session_members(guest).unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The relay only trusts an invitation that still holds. A host blocking the member who
    /// sent it ends that member's invitations; so do a host blocking the receiver and the
    /// sender leaving the room. A party member's API invitation also needs the host's
    /// friendship.
    #[test]
    fn the_relay_counts_only_invitations_that_still_hold() {
        let (storage, dir) = temp_storage("relay-invite-holds");
        let [h1, s1, r1, h2, s2, r2, h3, s3, r3, h4, s4, r4] = [
            8_912_001, 8_912_002, 8_912_003, 8_912_004, 8_912_005, 8_912_006, 8_912_007, 8_912_008, 8_912_009, 8_912_010, 8_912_011, 8_912_012,
        ];
        for (id, name) in [
            (h1, "RelayH1"),
            (s1, "RelayS1"),
            (r1, "RelayR1"),
            (h2, "RelayH2"),
            (s2, "RelayS2"),
            (r2, "RelayR2"),
            (h3, "RelayH3"),
            (s3, "RelayS3"),
            (r3, "RelayR3"),
            (h4, "RelayH4"),
            (s4, "RelayS4"),
            (r4, "RelayR4"),
        ] {
            insert_user_with_id(&storage, id, name);
        }
        let party = |host: u32, sender: u32| {
            let room = storage.create_game_session(host, 1, "113 => 1;3 => 8;4 => 0".into()).unwrap();
            storage.add_participants(1, room, vec![], vec![host, sender]).unwrap();
            room
        };
        let everyone = crate::config::FriendsMode::Everyone;

        // The host blocks the member who sent the invitation.
        let game = party(h1, s1);
        storage.add_game_session_invites(1, game, s1, &[r1], "").unwrap();
        assert!(storage.game_session_invite_holds(everyone, 1, game, s1, r1).unwrap());
        assert!(storage.is_invited(r1, game).unwrap());
        assert!(storage.may_relay("RelayS1", "RelayR1").unwrap());
        run(storage.block(h1, s1)).unwrap().unwrap().unwrap();
        assert!(
            storage.game_session_invite_exists(game, s1, r1).unwrap(),
            "the block pair isn't the invitation pair: the row stays, but no longer holds"
        );
        assert!(!storage.game_session_invite_holds(everyone, 1, game, s1, r1).unwrap(), "the host blocked the sender");
        assert!(!storage.is_invited(r1, game).unwrap());
        assert!(!storage.may_relay("RelayS1", "RelayR1").unwrap());

        // The host blocks the receiver.
        let game = party(h2, s2);
        storage.add_game_session_invites(1, game, s2, &[r2], "").unwrap();
        assert!(storage.may_relay("RelayS2", "RelayR2").unwrap());
        run(storage.block(h2, r2)).unwrap().unwrap().unwrap();
        assert!(storage.game_session_invite_exists(game, s2, r2).unwrap());
        assert!(!storage.game_session_invite_holds(everyone, 1, game, s2, r2).unwrap(), "the host blocked the receiver");
        assert!(!storage.may_relay("RelayS2", "RelayR2").unwrap());

        // The sender leaves the room.
        let game = party(h3, s3);
        storage.add_game_session_invites(1, game, s3, &[r3], "").unwrap();
        assert!(storage.may_relay("RelayS3", "RelayR3").unwrap());
        storage.leave_game_session(s3, game).unwrap();
        assert!(!storage.game_session_invite_holds(everyone, 1, game, s3, r3).unwrap(), "the sender left the room");
        assert!(!storage.may_relay("RelayS3", "RelayR3").unwrap());

        // A party member's API invitation holds while the host has the member as a friend.
        let game = party(h4, s4);
        run(storage.make_friends(h4, s4)).unwrap().unwrap();
        run(storage.add_invite_async(s4, r4, Some(1), Some(game))).unwrap().unwrap();
        assert!(storage.is_invited(r4, game).unwrap());
        assert!(storage.may_relay("RelayS4", "RelayR4").unwrap());
        run(storage.remove_friend(h4, s4)).unwrap().unwrap();
        assert!(!storage.is_invited(r4, game).unwrap());
        assert!(!storage.may_relay("RelayS4", "RelayR4").unwrap(), "the host no longer has the member as a friend");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn leaving_removes_the_player_and_ends_empty_sessions() {
        let (storage, dir) = temp_storage("leave");
        storage.register_user("Host", "pw", Some("HOST")).unwrap();
        storage.register_user("Guest", "pw", Some("GUEST")).unwrap();
        let host = storage.find_user_id_by_name("Host").unwrap().unwrap();
        let guest = storage.find_user_id_by_name("Guest").unwrap().unwrap();
        let lobby = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        storage.add_participants(1, lobby, vec![], vec![host, guest]).unwrap();

        let stranger = storage.find_user_id_by_name("Foo").unwrap().unwrap();
        let early = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        assert_eq!(storage.leave_game_session(stranger, early).unwrap(), None, "a stranger leaving changes nothing");
        assert!(storage.session_members(early).unwrap().is_some(), "the host's new session must not end");

        assert_eq!(storage.leave_game_session(guest, lobby).unwrap(), Some(false), "the host is still there");
        assert!(storage.search_sessions_with_participants(1, &[guest], 50).unwrap().is_empty(), "the guest left");
        assert_eq!(storage.search_sessions_with_participants(1, &[host], 50).unwrap().len(), 1);

        assert_eq!(storage.leave_game_session(host, lobby).unwrap(), Some(true), "nobody left: the session ends");
        assert!(storage.search_sessions_with_participants(1, &[host], 50).unwrap().is_empty());
        assert_eq!(storage.leave_game_session(host, lobby).unwrap(), None, "leaving twice changes nothing");

        // The host's game abandons and then leaves: the second is no second leave, while
        // the others carry on.
        let lobby = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        storage.add_participants(1, lobby, vec![], vec![host, guest]).unwrap();
        assert_eq!(storage.leave_game_session(host, lobby).unwrap(), Some(false), "the guest carries on");
        assert_eq!(storage.leave_game_session(host, lobby).unwrap(), None, "the host is out of it already");
        assert!(storage.session_members(lobby).unwrap().is_some(), "not ended");
        // A host who never joined their own session still ends it.
        let empty = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        assert_eq!(storage.leave_game_session(host, empty).unwrap(), Some(true));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_joins_rooms_are_found() {
        let (storage, dir) = temp_storage("failed-join");
        let mut ids = vec![];
        for name in ["FjHost", "FjJoiner", "FjPrivate"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host, joiner, private] = ids[..] else { unreachable!() };
        let party = storage.create_game_session(joiner, 1, "113 => 1;107 => 3909881133".into()).unwrap();
        let split = storage.create_game_session(joiner, 1, "113 => 1;107 => 3713379539".into()).unwrap();
        assert_eq!(storage.newest_room_attributes(joiner).unwrap().as_deref(), Some("113 => 1;107 => 3713379539"));
        assert_eq!(storage.newest_room_attributes(host).unwrap(), None);
        storage.delete_game_session(joiner, 1, party).unwrap();
        assert_eq!(storage.room_of_failed_join(party).unwrap(), Some((joiner, true, "113 => 1;107 => 3909881133".into())));
        assert_eq!(storage.room_of_failed_join(split).unwrap().map(|(c, ended, _)| (c, ended)), Some((joiner, false)));
        assert_eq!(storage.room_of_failed_join(0).unwrap(), None);

        assert_eq!(storage.public_room_for(host, joiner).unwrap(), None, "no room");
        let open = storage.create_game_session(host, 1, "113 => 0;3 => 2;4 => 0".into()).unwrap();
        storage.add_participants(1, open, vec![], vec![host]).unwrap();
        assert_eq!(storage.public_room_for(host, joiner).unwrap(), Some(open));
        storage.add_participants(1, open, vec![], vec![joiner]).unwrap();
        assert_eq!(storage.public_room_for(host, joiner).unwrap(), None, "not one they're in already");
        let invite_only = storage.create_game_session(private, 1, "113 => 0;3 => 0;4 => 2".into()).unwrap();
        storage.add_participants(1, invite_only, vec![private], vec![]).unwrap();
        assert_eq!(storage.public_room_for(private, joiner).unwrap(), None, "private seats only");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// J1/J2: a player moved to the relay after signing in has their URLs rewritten, the old
    /// address gone from them.
    #[test]
    fn a_moved_players_urls_are_replaced() {
        let (storage, dir) = temp_storage("readdress");
        storage.register_user("Moved", "pw", Some("Moved")).unwrap();
        let id = storage.find_user_id_by_name("Moved").unwrap().unwrap();
        let at_sign_in = vec![
            "prudp:/address=203.0.113.5;port=13000;type=2;hdrType=00000000;RVCID=7".to_string(),
            "prudp:/address=192.168.1.20;port=13000;hdrType=00000000;RVCID=7".to_string(),
        ];
        storage.register_urls(id, at_sign_in.clone()).unwrap();
        let relay: std::net::SocketAddrV4 = "192.0.2.1:40001".parse().unwrap();
        let moved = crate::nat_helper::without_local_when_relayed(crate::nat_helper::urls_with_public_address(at_sign_in, relay), relay, "203.0.113.5".parse().unwrap());
        assert_eq!(
            moved,
            vec!["prudp:/address=192.0.2.1;port=40001;type=2;hdrType=00000000;RVCID=7".to_string()],
            "the relay's, no LAN one"
        );
        storage.replace_urls(id, &moved).unwrap();
        assert_eq!(run(storage.list_urls(id)).unwrap().unwrap(), moved, "nothing of the old address left");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn searches_offer_joinable_rooms_with_their_hosts_addresses() {
        let (storage, dir) = temp_storage("search");
        storage.invalidate_sessions().unwrap(); // the sample session
        let mut ids = vec![];
        for name in ["Host", "Guest", "Private", "Seeker"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            let id = storage.find_user_id_by_name(name).unwrap().unwrap();
            storage.register_urls(id, vec![format!("prudp:/address=10.0.0.{id};port=3074;type=2")]).unwrap();
            ids.push(id);
        }
        let [host, guest, private, seeker] = ids[..] else { unreachable!() };
        let open = storage.create_game_session(host, 1, "113 => 1".into()).unwrap();
        storage.add_participants(1, open, vec![], vec![host, guest]).unwrap();
        let closed = storage.create_game_session(private, 1, "113 => 0".into()).unwrap();
        storage.add_participants(1, closed, vec![private], vec![]).unwrap();
        run(storage.set_advertised_session_async(private, Some(closed), true, &[])).unwrap().unwrap();
        let _hostless = storage.create_game_session(guest, 1, "113 => 1".into()).unwrap();

        let found = storage.search_sessions(1, seeker, None).unwrap();
        assert_eq!(
            found.iter().map(|s| s.session_id).collect::<Vec<_>>(),
            [open],
            "not the invite-only room, nor one without its host"
        );
        assert!(storage.search_sessions(1, host, None).unwrap().is_empty(), "nor the searcher's own");
        let found = storage.with_participants(found, UrlsFor::Hosts).unwrap();
        let urls: Vec<(u32, usize)> = found[0].participants.iter().map(|p| (p.user_id, p.station_urls.len())).collect();
        assert_eq!(urls, [(host, 1), (guest, 0)], "the host's address only");
        let found = storage
            .with_participants(storage.search_sessions(1, seeker, None).unwrap(), UrlsFor::AllBut(guest))
            .unwrap();
        assert_eq!(found[0].participants.iter().map(|p| p.station_urls.len()).collect::<Vec<_>>(), [1, 0]);

        let by_pid = storage.search_sessions_with_participants(1, &[guest, private], 1).unwrap();
        assert_eq!(by_pid.len(), 1, "limited");
        assert_eq!(storage.invite_only_among(&[open, closed]).unwrap(), [closed]);

        // A private co-op match its host's game never announced: private seats only.
        let coop = storage.create_game_session(host, 1, "113 => 0;3 => 0;4 => 2;102 => 3;103 => 0".into()).unwrap();
        storage.add_participants(1, coop, vec![host], vec![]).unwrap();
        let public_coop = storage.create_game_session(guest, 1, "113 => 0;3 => 2;4 => 0;102 => 3;103 => 0".into()).unwrap();
        storage.add_participants(1, public_coop, vec![], vec![guest]).unwrap();
        let found: Vec<u32> = storage.search_sessions(1, seeker, None).unwrap().iter().map(|s| s.session_id).collect();
        assert_eq!(found, [public_coop, open], "a private co-op match isn't offered, a public one is");
        assert!(storage.is_invite_only_session(coop).unwrap());
        assert!(!storage.is_invite_only_session(public_coop).unwrap());
        assert!(!storage.is_invite_only_session(open).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A room full at its current size (attributes 3 + 4, as its host last sent them) isn't
    /// offered, nor takes a result; raised, or without seats, it is.
    #[test]
    fn searches_skip_rooms_full_at_their_current_size() {
        let (storage, dir) = temp_storage("full");
        storage.invalidate_sessions().unwrap(); // the sample session
        let mut ids = vec![];
        for n in 0..9 {
            let name = format!("P{n}");
            storage.register_user(&name, "pw", Some(&name)).unwrap();
            ids.push(storage.find_user_id_by_name(&name).unwrap().unwrap());
        }
        let (host, seeker, players) = (ids[0], ids[1], &ids[2..]);
        let coop = |public: u32| format!("113 => 0;109 => 0;106 => 3564829;3 => {public};4 => 0;101 => 3578398534;102 => 3;103 => 0;105 => 2");
        let found = |storage: &Storage, limit| storage.search_sessions(1, seeker, limit).unwrap().iter().map(|s| s.session_id).collect::<Vec<_>>();

        // Without seats (as before): never full.
        let unknown = storage.create_game_session(ids[8], 1, "113 => 0;102 => 3;103 => 0".into()).unwrap();
        storage.add_participants(1, unknown, vec![], vec![ids[8]]).unwrap();
        storage.add_guest(unknown, ids[7], false).unwrap();
        assert_eq!(storage.room_seats(unknown).unwrap(), Some((2, 0)));

        // A public co-op room at the default 2 seats, its host and one guest in it.
        let room = storage.create_game_session(host, 1, coop(2)).unwrap();
        storage.add_participants(1, room, vec![], vec![host]).unwrap();
        assert_eq!(found(&storage, None), [room, unknown], "a seat free");
        assert!(storage.add_guest(room, players[0], false).unwrap());
        assert_eq!(storage.room_seats(room).unwrap(), Some((2, 2)));
        assert_eq!(found(&storage, None), [unknown], "full: not offered");
        assert_eq!(found(&storage, Some(1)), [unknown], "nor takes a result");

        // The host raises the lobby size: offered again, up to the new size.
        storage.update_game_session(1, room, coop(4)).unwrap();
        assert_eq!(found(&storage, None), [room, unknown], "raised to 4 with 2 in it");
        storage.update_game_session(1, room, coop(6)).unwrap();
        for &p in &players[1..4] {
            assert!(storage.add_guest(room, p, false).unwrap());
        }
        assert_eq!(storage.room_seats(room).unwrap(), Some((5, 6)));
        assert_eq!(found(&storage, None), [room, unknown], "raised to 6 with 5 in it");
        // Participants count as much as guests.
        storage.add_participants(1, room, vec![players[4]], vec![]).unwrap();
        assert_eq!(found(&storage, None), [unknown], "6 in 6 seats");
        storage.leave_game_session(players[1], room).unwrap();
        assert_eq!(found(&storage, None), [room, unknown], "someone left: offered again");

        // Public and private seats add up; read wherever they are in the attributes.
        let mixed = storage.create_game_session(ids[7], 1, "3 => 1;113 => 0;13 => 9;4 => 1".into()).unwrap();
        assert_eq!(storage.room_seats(mixed).unwrap(), Some((0, 2)));
        storage.delete_game_session(ids[7], 1, mixed).unwrap();
        assert_eq!(storage.room_seats(mixed).unwrap(), None, "ended");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A name the rules flag: the account is asked to rename, which clears it.
    #[test]
    fn a_name_not_allowed_is_cleared_by_a_rename() {
        let (storage, dir) = temp_storage("name-not-allowed");
        storage.register_user("Flagged", "pw", Some("Flagged")).unwrap();
        let id = storage.find_user_id_by_name("Flagged").unwrap().unwrap();
        let flagged = |s: &Storage| run(s.player_names()).unwrap().unwrap().into_iter().find(|(i, _, _)| *i == id).unwrap().2;
        assert!(!flagged(&storage));
        run(storage.set_name_not_allowed(id)).unwrap().unwrap();
        assert!(flagged(&storage));
        assert!(run(storage.find_person(id)).unwrap().unwrap().unwrap().name_not_allowed);
        run(storage.rename_user(id, "Better")).unwrap().unwrap().unwrap();
        assert!(!flagged(&storage), "renaming clears it");
        // Allowed by the admins: not flagged again while it's their name.
        run(storage.set_name_not_allowed(id)).unwrap().unwrap();
        run(storage.approve_name(id)).unwrap().unwrap();
        assert!(!run(storage.find_person(id)).unwrap().unwrap().unwrap().name_not_allowed);
        assert!(flagged(&storage), "checked: the start-up check leaves it");
        run(storage.rename_user(id, "Another")).unwrap().unwrap().unwrap();
        assert!(!flagged(&storage), "another name isn't the one checked");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The host leaving a public match its guests are still in ends it for nobody: they're
    /// in it until they go too, and their games may split it (`is_guest`).
    #[test]
    fn a_public_match_outlives_its_host() {
        let (storage, dir) = temp_storage("outlives");
        let mut ids = vec![];
        for name in ["Host", "First", "Second"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host, first, second] = ids[..] else { unreachable!() };
        let game = storage.create_game_session(host, 1, "113 => 0;3 => 4;4 => 0".into()).unwrap();
        storage.add_participants(1, game, vec![], vec![host]).unwrap();
        storage.add_guest(game, first, false).unwrap();
        storage.add_guest(game, second, false).unwrap();
        assert!(storage.is_guest(game, first).unwrap());
        assert!(!storage.is_guest(game, host).unwrap(), "the host is no guest");

        assert_eq!(storage.leave_game_session(host, game).unwrap(), Some(false), "its guests are still in it");
        assert!(storage.session_members(game).unwrap().is_some(), "not ended");
        assert!(run(storage.is_in_session(first, game)).unwrap().unwrap());
        assert!(storage.is_guest(game, second).unwrap(), "a guest may still split it");
        assert!(
            !storage.search_sessions(1, first, None).unwrap().iter().any(|s| s.session_id == game),
            "no host to join: not offered"
        );
        assert_eq!(storage.leave_game_session(first, game).unwrap(), Some(false), "one guest left");
        // The last one's game goes without leaving: nobody's in it, it ends.
        storage.delete_user_session(second).unwrap();
        assert!(storage.session_members(game).unwrap().is_none(), "the last one gone: ended");

        // And one whose last guest leaves.
        let game = storage.create_game_session(host, 1, "113 => 0;3 => 4;4 => 0".into()).unwrap();
        storage.add_participants(1, game, vec![], vec![host]).unwrap();
        storage.add_guest(game, first, false).unwrap();
        assert_eq!(storage.leave_game_session(host, game).unwrap(), Some(false));
        assert_eq!(storage.leave_game_session(first, game).unwrap(), Some(true), "the last one leaves: it ends");
        assert_eq!(storage.leave_game_session(first, game).unwrap(), None, "leaving twice changes nothing");
        // A guest whose game goes while its host is still in it ends nothing.
        let game = storage.create_game_session(host, 1, "113 => 0;3 => 4;4 => 0".into()).unwrap();
        storage.add_participants(1, game, vec![], vec![host]).unwrap();
        storage.add_guest(game, first, false).unwrap();
        storage.delete_user_session(first).unwrap();
        assert!(storage.session_members(game).unwrap().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A participant whose game signs out is out of the others' rooms: the friend search adds a
    /// player to the room before the game joins it, and one whose game never got in (and whom
    /// the host's game therefore never removes) stayed counted after signing out. Cloud's match
    /// 965 (na1, 5 Dec 2026): 8/8 with seven in it, nobody let in, the ghost carried along by
    /// two host migrations.
    #[test]
    fn a_signed_out_participant_leaves_the_others_rooms() {
        let (storage, dir) = temp_storage("ghost-participant");
        let mut ids = vec![];
        for name in ["Host", "Ghost", "Guest", "Taker", "Alone"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host, ghost, guest, taker, alone] = ids[..] else { unreachable!() };
        let match_attrs = "113 => 0;102 => 7;3 => 4;4 => 0";
        let game = storage.create_game_session(host, 1, match_attrs.into()).unwrap();
        storage.add_participants(1, game, vec![], vec![host]).unwrap();
        storage.add_participants(1, game, vec![], vec![taker]).unwrap();
        storage.add_guest(game, guest, false).unwrap();
        // The friend search's add, before a join that never happens.
        storage.add_participants(1, game, vec![ghost], vec![]).unwrap();
        assert_eq!(storage.room_seats(game).unwrap(), Some((4, 4)), "full by our count");

        storage.delete_user_session(ghost).unwrap();
        let (_, participants) = storage.session_members(game).unwrap().expect("still live");
        assert!(!participants.contains(&ghost), "out of it");
        assert_eq!(storage.room_seats(game).unwrap(), Some((3, 4)), "a seat free again");
        assert!(!run(storage.is_in_session(ghost, game)).unwrap().unwrap());
        // A host migration later takes nobody who's gone along.
        let (copy, moved) = storage.migrate_game_session(taker, 1, game).unwrap().unwrap();
        assert!(!moved.contains(&ghost), "not carried into the next room: {moved:?}");
        assert!(!storage.session_members(copy).unwrap().unwrap().1.contains(&ghost));

        // The last one in a room whose host left before them: it ends with them.
        let other = storage.create_game_session(host, 1, match_attrs.into()).unwrap();
        storage.add_participants(1, other, vec![], vec![host, alone]).unwrap();
        assert_eq!(storage.leave_game_session(host, other).unwrap(), Some(false));
        storage.delete_user_session(alone).unwrap();
        assert!(storage.session_members(other).unwrap().is_none(), "nobody left: ended");

        // Their own room still ends with them in it, as it always did.
        let own = storage.create_game_session(alone, 1, match_attrs.into()).unwrap();
        storage.add_participants(1, own, vec![], vec![alone, guest]).unwrap();
        storage.delete_user_session(alone).unwrap();
        assert!(storage.session_members(own).unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A host migration's move leaves out the members it's told to (the new host's game removed
    /// them), and the old session, with them still in it, doesn't end.
    #[test]
    fn a_move_leaves_out_those_excepted() {
        let (storage, dir) = temp_storage("move-except");
        let mut ids = vec![];
        for name in ["Host", "Taker", "Kept", "Moved", "Guest"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host, taker, kept, moved, guest] = ids[..] else { unreachable!() };
        let game = storage.create_game_session(host, 1, "113 => 0;3 => 8;4 => 0".into()).unwrap();
        storage.add_participants(1, game, vec![], vec![host, taker, kept, moved]).unwrap();
        storage.add_guest(game, guest, false).unwrap();
        let copy = storage.split_game_session(taker, 1, game).unwrap().unwrap();
        let (along, ended) = storage.move_members(game, copy, taker, None, &[kept]).unwrap();
        let mut expected = vec![moved, guest];
        expected.sort_unstable();
        assert_eq!(along, expected);
        assert!(!ended);
        let (_, in_game) = storage.session_members(game).unwrap().expect("still live");
        assert!(in_game.contains(&kept) && !in_game.contains(&moved));
        assert!(!storage.session_members(copy).unwrap().unwrap().1.contains(&kept));
        // Excepted, even when asked for alone.
        assert_eq!(storage.move_members(game, copy, taker, Some(kept), &[kept]).unwrap(), (vec![], false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The friend search's pre-add takes the player out of their other matches first (one match
    /// at a time), not out of a party or a match they host.
    #[test]
    fn the_other_rooms_of_a_kind_are_found_for_a_pre_add() {
        let (storage, dir) = temp_storage("other-rooms");
        let mut ids = vec![];
        for name in ["HostA", "HostB", "Mover"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host_a, host_b, mover] = ids[..] else { unreachable!() };
        let match_attrs = "113 => 0;102 => 7;3 => 4;4 => 0";
        let party_attrs = "113 => 1;3 => 4;4 => 0";
        let old_match = storage.create_game_session(host_a, 1, match_attrs.into()).unwrap();
        storage.add_participants(1, old_match, vec![mover], vec![host_a]).unwrap();
        let party = storage.create_game_session(host_a, 1, party_attrs.into()).unwrap();
        storage.add_participants(1, party, vec![mover], vec![host_a]).unwrap();
        let own = storage.create_game_session(mover, 1, match_attrs.into()).unwrap();
        storage.add_participants(1, own, vec![], vec![mover]).unwrap();
        let target = storage.create_game_session(host_b, 1, match_attrs.into()).unwrap();
        storage.add_participants(1, target, vec![], vec![host_b]).unwrap();
        assert_eq!(storage.other_rooms_of_kind(mover, target).unwrap(), vec![old_match], "not the party, not their own match");
        assert!(storage.other_rooms_of_kind(host_b, target).unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A friend search's pre-add leaves a participant row in the room it offered; joining a
    /// different match from a search leaves that room too, and ends it when they were the last
    /// member in it (0.5.9: ghost seats counted in two rooms at once).
    #[test]
    fn a_guest_join_leaves_the_friend_searches_pre_added_seat() {
        let (storage, dir) = temp_storage("pre-added-seat");
        let mut ids = vec![];
        for name in ["PreHostA", "PreHostB", "PreMover"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host_a, host_b, mover] = ids[..] else { unreachable!() };
        let match_attrs = "113 => 0;102 => 7;3 => 4;4 => 0";
        let old_match = storage.create_game_session(host_a, 1, match_attrs.into()).unwrap();
        // The pre-add put the mover in, with nobody else in that room now.
        storage.add_participants(1, old_match, vec![mover], vec![]).unwrap();
        let target = storage.create_game_session(host_b, 1, match_attrs.into()).unwrap();
        storage.add_participants(1, target, vec![], vec![host_b]).unwrap();

        assert!(storage.add_guest(target, mover, false).unwrap());
        assert!(!run(storage.is_in_session(mover, old_match)).unwrap().unwrap(), "the old seat is gone");
        assert!(storage.session_members(old_match).unwrap().is_none(), "nobody left in it: ended");
        assert!(storage.is_guest(target, mover).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A search join left a guest seat in the old match; the friend search's pre-add finds
    /// that room too, so leaving it there doesn't leave a guest counted in two matches.
    #[test]
    fn other_rooms_of_the_kind_include_a_guest_seat() {
        let (storage, dir) = temp_storage("other-rooms-guest");
        let mut ids = vec![];
        for name in ["GuestHostA", "GuestHostB", "GuestMover"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host_a, host_b, mover] = ids[..] else { unreachable!() };
        let match_attrs = "113 => 0;102 => 7;3 => 4;4 => 0";
        let old_match = storage.create_game_session(host_a, 1, match_attrs.into()).unwrap();
        storage.add_participants(1, old_match, vec![], vec![host_a]).unwrap();
        assert!(storage.add_guest(old_match, mover, false).unwrap());
        let target = storage.create_game_session(host_b, 1, match_attrs.into()).unwrap();
        storage.add_participants(1, target, vec![], vec![host_b]).unwrap();
        assert_eq!(storage.other_rooms_of_kind(mover, target).unwrap(), vec![old_match]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Guests count towards a room being full, which hides it from matchmaking: so a guest is
    /// a guest of one match at a time, or one account joining room after room would hide every
    /// public lobby. A join of a full room still counts: the host's game let them in.
    #[test]
    fn nobody_can_hide_lobbies_by_joining_them() {
        let (storage, dir) = temp_storage("hide-lobbies");
        let mut ids = vec![];
        for name in ["HostA", "HostB", "Hider", "Friend", "Searcher"] {
            storage.register_user(name, "pw", Some(name)).unwrap();
            ids.push(storage.find_user_id_by_name(name).unwrap().unwrap());
        }
        let [host_a, host_b, hider, friend, searcher] = ids[..] else { unreachable!() };
        let coop = "113 => 0;102 => 3;3 => 2;4 => 0";
        let a = storage.create_game_session(host_a, 1, coop.into()).unwrap();
        storage.add_participants(1, a, vec![], vec![host_a]).unwrap();
        let b = storage.create_game_session(host_b, 1, coop.into()).unwrap();
        storage.add_participants(1, b, vec![], vec![host_b]).unwrap();
        let offered = |storage: &Storage| storage.search_sessions(1, searcher, None).unwrap().iter().map(|s| s.session_id).collect::<Vec<_>>();

        // Joining a, then b: a guest of b only, so a is offered again.
        assert!(storage.add_guest(a, hider, false).unwrap());
        assert!(!offered(&storage).contains(&a), "a is full");
        assert!(storage.add_guest(b, hider, false).unwrap());
        assert!(!storage.is_guest(a, hider).unwrap(), "joining b left a");
        assert!(offered(&storage).contains(&a) && !offered(&storage).contains(&b));
        // A join of a full room counts (the host's game let them in), invited or not.
        assert!(storage.add_guest(b, searcher, false).unwrap(), "b was full by our count");
        assert!(storage.add_guest(b, friend, true).unwrap(), "invited");
        // A party is another kind of room: joining one keeps the match.
        let party = storage.create_game_session(host_a, 1, "113 => 1;3 => 4;4 => 0".into()).unwrap();
        storage.add_participants(1, party, vec![], vec![host_a]).unwrap();
        assert!(storage.add_guest(party, hider, false).unwrap());
        assert!(storage.is_guest(b, hider).unwrap(), "still in match b");

        // A match its host left, that its guests play on, still counts against the host's
        // limit (otherwise a second account as its guest would take the host past it).
        let before = storage.count_live_sessions(host_b).unwrap();
        assert_eq!(storage.leave_game_session(host_b, b).unwrap(), Some(false));
        assert_eq!(storage.count_live_sessions(host_b).unwrap(), before);

        // Whatever seat count a host sends reads as a big lobby, not an error.
        let huge = storage.create_game_session(host_a, 1, "113 => 0;3 => 4294967295;4 => 1".into()).unwrap();
        storage.add_participants(1, huge, vec![], vec![host_a]).unwrap();
        assert_eq!(storage.room_seats(huge).unwrap(), Some((1, u32::MAX)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_player_keeps_only_their_newest_station_urls() {
        let (storage, dir) = temp_storage("urls");
        storage.register_user("Many", "pw", Some("MANY")).unwrap();
        let id = storage.find_user_id_by_name("Many").unwrap().unwrap();
        for port in 0..20 {
            storage.register_urls(id, vec![format!("prudp:/address=10.0.0.1;port={port};type=2")]).unwrap();
        }
        let urls = run(storage.list_urls(id)).unwrap().unwrap();
        assert_eq!(urls.len(), MAX_STATION_URLS as usize);
        assert!(urls.iter().any(|u| u.contains("port=19;")), "the newest stays: {urls:?}");
        assert!(!urls.iter().any(|u| u.contains("port=0;")), "the oldest goes: {urls:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn registered_users_log_in_with_their_password_only() {
        let (storage, dir) = temp_storage("register");
        storage.register_user("Kiwi", "hunter2", Some("KIWI-UBI")).unwrap();
        assert!(matches!(storage.login_user("Kiwi", "hunter2").unwrap(), Ok(_)));
        assert!(matches!(storage.login_user("Kiwi", "wrong").unwrap(), Err(LoginError::InvalidPassword)));
        let id = storage.find_user_id_by_name("Kiwi").unwrap().unwrap();
        assert_eq!(storage.find_password_for_user(id).unwrap(), None, "new accounts keep no plaintext password");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_new_password_ends_the_games_old_tickets() {
        let (storage, dir) = temp_storage("tickets");
        storage.register_user("Kiwi", "hunter2", Some("KIWI-UBI")).unwrap();
        let id = storage.find_user_id_by_name("Kiwi").unwrap().unwrap();
        let day = 86_400;
        let now = u64::try_from(identity::now()).unwrap();
        // A ticket issued now: good. One for an account that isn't there: not.
        assert!(storage.ticket_accepted(id, now + day, day).unwrap());
        assert!(!storage.ticket_accepted(id + 1000, now + day, day).unwrap());
        // Issued a minute ago, then the password changed: that ticket no longer connects,
        // while one issued after does.
        run(storage.set_password(id, "a-new-one")).unwrap().unwrap();
        // The time after the change, not `now`: on a slow machine (CI) seconds pass between, and
        // a ticket dated `now + 1` could predate the change it was meant to follow.
        let changed = u64::try_from(identity::now()).unwrap();
        assert!(!storage.ticket_accepted(id, now - 60 + day, day).unwrap());
        assert!(storage.ticket_accepted(id, changed + day, day).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
