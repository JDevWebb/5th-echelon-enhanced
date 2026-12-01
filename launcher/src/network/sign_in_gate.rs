//! When the launcher may sign in again after a sign-in went wrong, so it never keeps asking a
//! server that has already said no (an outdated launcher on a loop, a wrong password every
//! 30 s): what kind of failure it was decides.
//!
//! - **Can't reach the server** (no connection, a timeout, the server unavailable): tried again,
//!   waiting longer each time ([`CONNECTION_WAITS`]), from the first success on as before.
//! - **This launcher is refused** (outdated, or a build the network doesn't take): not tried
//!   again on that server until the launcher changes (it restarts to update).
//! - **Wrong name or password**: [`WRONG_TRIES`] tries, then none for [`WRONG_WAIT`]; a changed
//!   password is tried at once (the hold is for the password that was refused).
//! - **Banned**: none for [`BANNED_WAIT`].
//! - **The server is busy**: none for [`BUSY_WAIT`].
//! - **Closed for maintenance** (0.5.2: a window keeps all but testers out): none for
//!   [`CLOSED_WAIT`]; the maintenance notice says so ([`kept_out`]).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// Waits after each consecutive failure to connect (the last repeats).
const CONNECTION_WAITS: [u64; 6] = [5, 15, 30, 60, 120, 300];
const WRONG_TRIES: u32 = 3;
const WRONG_WAIT: Duration = Duration::from_secs(30 * 60);
const BANNED_WAIT: Duration = Duration::from_secs(30 * 60);
const BUSY_WAIT: Duration = Duration::from_secs(60);
const CLOSED_WAIT: Duration = Duration::from_secs(60);
/// What a server closed for maintenance starts its refusal with (dedicated_server's maintenance.rs).
pub const CLOSED: &str = "Closed for maintenance";

/// What a sign-in's failure was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    Connection,
    Refused(String),
    Wrong,
    Banned(String),
    Busy,
    /// A maintenance window keeps everyone but its testers out.
    Closed(String),
    /// Anything else: no hold.
    Other,
}

impl Failure {
    pub fn of(e: &super::Error) -> Self {
        use super::Error;
        match e {
            Error::ConnectionFailed | Error::TimedOut => Self::Connection,
            Error::InvalidPassword | Error::UserNotFound => Self::Wrong,
            Error::Rpc(status) => Self::of_status(status),
            _ => Self::Other,
        }
    }

    pub fn of_status(status: &tonic::Status) -> Self {
        use tonic::Code;
        match status.code() {
            Code::Unavailable if status.message().starts_with(CLOSED) => Self::Closed(status.message().to_string()),
            Code::Unavailable | Code::DeadlineExceeded | Code::Cancelled | Code::Unknown => Self::Connection,
            Code::Unauthenticated | Code::NotFound => Self::Wrong,
            Code::FailedPrecondition => Self::Refused(status.message().to_string()),
            Code::PermissionDenied => Self::Banned(status.message().to_string()),
            Code::ResourceExhausted => Self::Busy,
            _ => Self::Other,
        }
    }
}

#[derive(Default)]
struct Held {
    /// Consecutive failures to connect, and until when the next waits.
    connection: (u32, Option<Instant>),
    /// Wrong passwords in a row (for this password), and until when none is tried.
    wrong: (u32, Option<Instant>),
    /// Refused for good (this run), and why.
    refused: Option<String>,
    banned: Option<(Instant, String)>,
    busy: Option<Instant>,
    closed: Option<Instant>,
}

/// The last "closed for maintenance" refusal by each server, and when: the notice under Play
/// says it.
fn kept_out_by() -> std::sync::MutexGuard<'static, HashMap<String, (Instant, String)>> {
    static KEPT_OUT: std::sync::LazyLock<Mutex<HashMap<String, (Instant, String)>>> = std::sync::LazyLock::new(Mutex::default);
    KEPT_OUT.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Why the player's sign-in was refused for maintenance in the last two minutes, if it was
/// (a tester signs in, and then that server's is cleared).
pub fn kept_out() -> Option<String> {
    kept_out_by()
        .values()
        .filter(|(at, _)| at.elapsed() < Duration::from_secs(120))
        .max_by_key(|(at, _)| *at)
        .map(|(_, why)| why.clone())
}

/// Holds by server, and by server, account and password (hashed).
fn held() -> std::sync::MutexGuard<'static, HashMap<String, Held>> {
    static HELD: std::sync::LazyLock<Mutex<HashMap<String, Held>>> = std::sync::LazyLock::new(Mutex::default);
    HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The key for `account` with `secret` on `server`: never the secret itself.
fn account_key(server: &str, account: &str, secret: &str) -> String {
    format!("{server}\n{}\n{}", account.to_lowercase(), super::secret_fingerprint(secret))
}

/// Why a sign-in to `server` as `account` with `secret` may not be tried now, if it may not.
pub fn why_not(server: &str, account: &str, secret: &str) -> Option<String> {
    why_not_at(server, account, secret, Instant::now())
}

fn why_not_at(server: &str, account: &str, secret: &str, now: Instant) -> Option<String> {
    let all = held();
    let left = |until: Instant| until.saturating_duration_since(now);
    if let Some(h) = all.get(server) {
        if let Some(why) = &h.refused {
            return Some(format!("{why} (not signing in again until the launcher is updated)"));
        }
        if let Some(until) = h.closed.filter(|u| *u > now) {
            return Some(format!("{CLOSED}; signing in again in {} s", left(until).as_secs().max(1)));
        }
        if let Some(until) = h.busy.filter(|u| *u > now) {
            return Some(format!("The server is busy; signing in again in {} s", left(until).as_secs().max(1)));
        }
        if let (n, Some(until)) = h.connection {
            if until > now {
                // The last cause, so a player's screenshot says it too ("timed out", a certificate).
                let why = setup::net_log::last("Sign-in", setup::net_log::host_of(server))
                    .or_else(|| setup::net_log::last("API connection", setup::net_log::host_of(server)))
                    .map(|why| format!(": {}", why.chars().take(160).collect::<String>()))
                    .unwrap_or_default();
                return Some(format!("Couldn't reach the server ({n} times{why}); trying again in {} s", left(until).as_secs().max(1)));
            }
        }
    }
    if let Some(h) = all.get(&account_key(server, account, secret)) {
        if let Some((until, why)) = h.banned.as_ref().filter(|(u, _)| *u > now) {
            return Some(format!("{why} (not signing in again for {} min)", left(*until).as_secs().div_ceil(60)));
        }
        if let (_, Some(until)) = h.wrong {
            if until > now {
                return Some(format!(
                    "The server refused this account's password {WRONG_TRIES} times; not trying it again for {} min (check it in Settings › Servers and accounts)",
                    left(until).as_secs().div_ceil(60)
                ));
            }
        }
    }
    None
}

/// How a sign-in went: `None` signed in, else its failure.
pub fn record(server: &str, account: &str, secret: &str, failure: Option<&Failure>) {
    record_at(server, account, secret, failure, Instant::now());
}

fn record_at(server: &str, account: &str, secret: &str, failure: Option<&Failure>, now: Instant) {
    let mut all = held();
    if all.len() > 1000 {
        all.clear();
    }
    let key = account_key(server, account, secret);
    match failure {
        None => {
            all.remove(&key);
            if let Some(h) = all.get_mut(server) {
                (h.connection, h.busy, h.closed) = ((0, None), None, None);
            }
            kept_out_by().remove(server);
        }
        Some(Failure::Connection) => {
            let h = all.entry(server.to_string()).or_default();
            h.connection.0 += 1;
            let wait = CONNECTION_WAITS[(h.connection.0 as usize - 1).min(CONNECTION_WAITS.len() - 1)];
            h.connection.1 = Some(now + Duration::from_secs(wait));
        }
        Some(Failure::Refused(why)) => all.entry(server.to_string()).or_default().refused = Some(why.clone()),
        Some(Failure::Busy) => all.entry(server.to_string()).or_default().busy = Some(now + BUSY_WAIT),
        Some(Failure::Closed(why)) => {
            all.entry(server.to_string()).or_default().closed = Some(now + CLOSED_WAIT);
            kept_out_by().insert(server.to_string(), (now, why.clone()));
        }
        Some(Failure::Banned(why)) => all.entry(key).or_default().banned = Some((now + BANNED_WAIT, why.clone())),
        Some(Failure::Wrong) => {
            let h = all.entry(key).or_default();
            h.wrong.0 += 1;
            if h.wrong.0 >= WRONG_TRIES {
                h.wrong = (0, Some(now + WRONG_WAIT));
            }
        }
        Some(Failure::Other) => {}
    }
}

/// Runs `sign_in` unless a hold says not to (then [`super::Error::Held`]), and notes how it went.
pub async fn gated<T>(server: &str, account: &str, secret: &str, sign_in: impl std::future::Future<Output = Result<T, super::Error>>) -> Result<T, super::Error> {
    if let Some(why) = why_not(server, account, secret) {
        return Err(super::Error::Held(why));
    }
    let result = sign_in.await;
    let host = setup::net_log::host_of(server);
    match &result {
        Ok(_) => {
            setup::net_log::answered("Sign-in", host);
            record(server, account, secret, None);
        }
        Err(e) => {
            // The server's own answer (a connection that failed is logged where it failed).
            match e {
                super::Error::ConnectionFailed => {}
                super::Error::Rpc(status) => setup::net_log::failed("Sign-in", host, &format!("{:?}: {}", status.code(), status.message())),
                e => setup::net_log::failed("Sign-in", host, &e.to_string()),
            }
            record(server, account, secret, Some(&Failure::of(e)));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_failure_holds_as_long_as_it_should() {
        let t = Instant::now();
        let s = "https://holds.test";
        // Three wrong passwords, then 30 minutes off; another password is tried at once.
        for _ in 0..2 {
            record_at(s, "Kiwi", "bad", Some(&Failure::Wrong), t);
            assert_eq!(why_not_at(s, "Kiwi", "bad", t), None);
        }
        record_at(s, "Kiwi", "bad", Some(&Failure::Wrong), t);
        assert!(why_not_at(s, "Kiwi", "bad", t).unwrap().contains("30 min"));
        assert!(why_not_at(s, "Kiwi", "bad", t + Duration::from_secs(29 * 60)).is_some());
        assert_eq!(why_not_at(s, "Kiwi", "bad", t + Duration::from_secs(31 * 60)), None);
        assert_eq!(why_not_at(s, "Kiwi", "fixed", t), None, "a new password");
        // Can't connect: 5 s, then 15 s.
        record_at(s, "Tank", "pw", Some(&Failure::Connection), t);
        assert!(why_not_at(s, "Tank", "pw", t + Duration::from_secs(4)).is_some());
        assert_eq!(why_not_at(s, "Tank", "pw", t + Duration::from_secs(6)), None);
        record_at(s, "Tank", "pw", Some(&Failure::Connection), t + Duration::from_secs(6));
        assert!(why_not_at(s, "Tank", "pw", t + Duration::from_secs(20)).is_some());
        record_at(s, "Tank", "pw", None, t + Duration::from_secs(22));
        assert_eq!(why_not_at(s, "Tank", "pw", t + Duration::from_secs(22)), None, "connected: as before");
        // Outdated: never again on that server, whoever signs in.
        let o = "https://outdated.test";
        record_at(o, "Kiwi", "pw", Some(&Failure::Refused("Update the launcher".into())), t);
        assert!(why_not_at(o, "Nova", "other", t + Duration::from_secs(86_400)).unwrap().starts_with("Update the launcher"));
        assert_eq!(why_not_at("https://elsewhere.test", "Kiwi", "pw", t), None);
    }

    #[test]
    fn failures_are_told_apart() {
        assert_eq!(Failure::of_status(&tonic::Status::unavailable("x")), Failure::Connection);
        assert_eq!(Failure::of_status(&tonic::Status::unauthenticated("x")), Failure::Wrong);
        assert_eq!(Failure::of_status(&tonic::Status::failed_precondition("old")), Failure::Refused("old".into()));
        assert_eq!(Failure::of_status(&tonic::Status::permission_denied("banned")), Failure::Banned("banned".into()));
        assert_eq!(Failure::of_status(&tonic::Status::resource_exhausted("busy")), Failure::Busy);
        assert_eq!(Failure::of(&crate::network::Error::ConnectionFailed), Failure::Connection);
    }

    /// A server closed for maintenance: tried again after a minute, said by the notice; a
    /// sign-in that works (a tester) clears it.
    #[test]
    fn closed_for_maintenance_waits_a_minute_and_is_said() {
        let t = Instant::now();
        let s = "https://closed.test";
        let status = tonic::Status::unavailable("Closed for maintenance until 21:30 UTC. Only testers can play until then.");
        let f = Failure::of_status(&status);
        assert!(matches!(f, Failure::Closed(_)));
        assert_eq!(
            Failure::of_status(&tonic::Status::unavailable("down")),
            Failure::Connection,
            "a plain unavailable is a connection failure"
        );
        record_at(s, "Kiwi", "pw", Some(&f), t);
        assert!(why_not_at(s, "Kiwi", "pw", t + Duration::from_secs(30)).unwrap().starts_with("Closed for maintenance"));
        assert_eq!(why_not_at(s, "Kiwi", "pw", t + Duration::from_secs(61)), None);
        assert!(kept_out().is_some());
        record_at(s, "Kiwi", "pw", None, t + Duration::from_secs(62));
        assert!(kept_out().is_none());
    }
}
