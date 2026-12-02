use std::sync::Arc;

use quazal::kerberos::KerberosTicket;
use quazal::kerberos::KerberosTicketInternal;
use quazal::kerberos::SESSION_KEY_SIZE;
use quazal::prudp::ClientRegistry;
use quazal::rmc::types::QResult;
use quazal::rmc::types::StationURL;
use quazal::rmc::Protocol;
use quazal::Context;
use rand::TryRngCore;

pub use crate::protocols::authentication_foundation::ticket_granting_protocol::*;
pub use crate::protocols::authentication_foundation::types::*;
use crate::protocols::ubi_authentication::types::UbiAuthenticationLoginCustomData;
use crate::storage::Storage;
use crate::SERVER_PID;

/// Implementation of the `TicketGrantingProtocolServerTrait` for handling ticket-granting requests.
struct TicketGrantingProtocolServerImpl {
    storage: Arc<Storage>,
}

impl TicketGrantingProtocolServerImpl {
    /// Generates a new session key for a user and stores it in the database.
    fn get_session_key(&self, logger: &slog::Logger, user_id: u32) -> [u8; SESSION_KEY_SIZE] {
        let mut key = [0u8; SESSION_KEY_SIZE];
        rand::rngs::OsRng.try_fill_bytes(&mut key).expect("Generating session key");

        if let Err(e) = self.storage.create_user_session(user_id, &key) {
            eprintln!("Error saving user session: {e}");
            error!(logger, "Error saving user session: {e}");
        }

        key
    }

    /// Retrieves the password for a user by their principal ID (PID).
    #[allow(unreachable_code)]
    fn get_password_by_pid(&self, logger: &slog::Logger, pid: u32) -> quazal::rmc::Result<Option<String>> {
        self.storage.find_password_for_user(pid).map_err(|e| {
            eprintln!("Error finding user password: {e}");
            error!(logger, "Error finding user password: {e}");
            quazal::rmc::Error::InternalError
        })
    }

    /// Retrieves the password for a user by their username.
    fn get_password_by_username(&self, logger: &slog::Logger, username: &str) -> quazal::rmc::Result<Option<String>> {
        Ok(self
            .get_pid_by_username(logger, username)?
            .map(|uid| self.get_password_by_pid(logger, uid))
            .transpose()?
            .flatten())
    }

    /// Retrieves the principal ID (PID) for a user by their username.
    #[allow(unreachable_code)]
    fn get_pid_by_username(&self, logger: &slog::Logger, username: &str) -> quazal::rmc::Result<Option<u32>> {
        self.storage.find_user_id_by_name(username).map_err(|e| {
            eprintln!("Error finding user password: {e}");
            error!(logger, "Error finding user password: {e}");
            quazal::rmc::Error::InternalError
        })
    }

    /// Whether the game may sign in to the account: player accounts only after a current
    /// client signed in to the API (see [`crate::clients`]). The server's own accounts
    /// (Tracking) have no client.
    fn has_current_client(&self, logger: &slog::Logger, user_id: u32) -> quazal::rmc::Result<bool> {
        if crate::clients::minimum().is_none() {
            return Ok(true);
        }
        let since = crate::clients::now() - crate::clients::VOUCHES_FOR;
        let check = async { Ok::<_, eyre::Report>(!self.storage.is_player_account(user_id).await? || self.storage.has_current_client(user_id, since).await?) };
        crate::storage::run(check).and_then(|r| r).map_err(|e| {
            error!(logger, "Error checking the client for user {user_id}: {e}");
            quazal::rmc::Error::InternalError
        })
    }

    /// Why the game may not sign in to the account now (its password already checked, or it
    /// was refused a moment ago: see [`RefusedGames`]), said and noted as a refused sign-in; or
    /// `None`.
    fn refusal(&self, logger: &slog::Logger, user_id: u32, ubi_username: &str) -> quazal::rmc::Result<Option<&'static str>> {
        if !self.has_current_client(logger, user_id)? {
            if crate::clients::worth_saying(&format!("game/{ubi_username}")) {
                warn!(
                    logger,
                    "login refused for {:?}: its game client is outdated (or didn't sign in to the API) (said once an hour)", ubi_username
                );
            }
            crate::session_events::refused(crate::session_events::Who::Id(user_id), "no_current_client", "game", None);
            return Ok(Some("no_current_client"));
        }
        // A maintenance window closes the server to all but its testers (0.5.2).
        if crate::maintenance::may_play(user_id).is_err() {
            crate::session_events::refused(crate::session_events::Who::Id(user_id), "maintenance", "game", None);
            return Ok(Some("maintenance"));
        }
        // A beta's test server: its testers only (0.5.7).
        if crate::storage::run(crate::beta::may_play(&self.storage, user_id)).is_ok_and(|r| r.is_err()) {
            crate::session_events::refused(crate::session_events::Who::Id(user_id), "beta", "game", None);
            return Ok(Some("beta"));
        }
        // And only with the original game files and the beta's own (BP11).
        if let Err(why) = crate::beta::files_ok(user_id, ubi_username) {
            if crate::clients::worth_saying(&format!("files/{ubi_username}")) {
                warn!(logger, "login refused for {:?} on the beta's server: {why} (said once an hour)", ubi_username);
            }
            crate::session_events::refused(crate::session_events::Who::Id(user_id), "beta_files", "game", None);
            return Ok(Some("beta_files"));
        }
        // A name that breaks the rules: the game stays out until they choose another (the
        // overlay and the launcher say how).
        if crate::storage::run(self.storage.find_person(user_id))
            .ok()
            .and_then(Result::ok)
            .flatten()
            .is_some_and(|p| p.name_not_allowed)
        {
            if crate::clients::worth_saying(&format!("name/{ubi_username}")) {
                warn!(
                    logger,
                    "login refused for {:?}: its name breaks the rules, and it hasn't chosen another (said once an hour)", ubi_username
                );
            }
            crate::session_events::refused(crate::session_events::Who::Id(user_id), "name_not_allowed", "game", None);
            return Ok(Some("name_not_allowed"));
        }
        // Let in: what it was refused or ended for before is over (0.5.8's R17).
        crate::refusals::clear(user_id);
        Ok(None)
    }

    /// Authenticates a user with their username and password.
    #[allow(unreachable_code)]
    fn login(&self, logger: &slog::Logger, username: &str, password: &str) -> quazal::rmc::Result<Option<u32>> {
        self.storage
            .login_user_now(username, password)
            .map_err(|e| {
                eprintln!("Error finding user password: {e}");
                error!(logger, "Error finding user password: {e}");
                quazal::rmc::Error::InternalError
            })
            .map(Result::ok)
    }
}

/// How long a ticket lets its holder connect to the secure service. The
/// server checks it only when the game connects (right after login), so it
/// never cuts off a game in progress; it just stops a copied ticket working
/// forever (upstream's never expired).
pub(crate) const TICKET_LIFETIME: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

fn ticket_expiry() -> u64 {
    (std::time::SystemTime::now() + TICKET_LIFETIME)
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(u64::MAX)
}

/// Creates the `RVConnectionData` for a client.
fn get_connection_data(ctx: &Context, pid: u32) -> RVConnectionData {
    ctx.secure_server_addr.map_or_else(
        || RVConnectionData {
            url_regular_protocols: format!("prudp:/address={};port={};CID=1;PID={};sid=2;stream=3;type=2", ctx.listen.ip(), ctx.listen.port(), pid)
                .parse()
                .unwrap(),
            lst_special_protocols: vec![],
            url_special_protocols: StationURL::default(),
        },
        |a| RVConnectionData {
            url_regular_protocols: format!(
                // CID => ConnectionID
                // PID => PrincipalID
                // RVCID => RVConnectionID
                // sid => StreamID
                // stream => StreamType
                "prudps:/address={};port={};CID=1;PID={};sid=1;stream=3;type=2",
                a.ip(),
                a.port(),
                pid
            )
            .parse()
            .unwrap(),
            lst_special_protocols: vec![],
            url_special_protocols: StationURL::default(),
        },
    )
}

impl<T> TicketGrantingProtocolServerTrait<T> for TicketGrantingProtocolServerImpl {
    fn login(
        &self,
        logger: &slog::Logger,
        ctx: &Context,
        ci: &mut quazal::ClientInfo<T>,
        request: LoginRequest,
        _client_registry: &ClientRegistry<T>,
        _socket: &std::net::UdpSocket,
    ) -> Result<LoginResponse, quazal::rmc::Error> {
        // Nothing checks a password here, but each try looks a name up: the same limit on
        // tries per address as the other logins.
        if request.str_user_name.chars().count() > crate::rate_limit::MAX_NAME || !crate::rate_limit::plain_login(Some(crate::tunnel::source_ip(*ci.address()))) {
            warn!(logger, "plain login from {} refused (too many, or too long a name)", ci.address().ip());
            return Err(quazal::rmc::Error::AccessDenied);
        }
        let Some(user_id) = self.get_pid_by_username(logger, &request.str_user_name)? else {
            warn!(logger, "user {:?} not found", request.str_user_name);
            return Err(quazal::rmc::Error::AccessDenied);
        };
        // Plain Login proves nothing by itself: the ticket is sealed with the
        // user's stored plaintext password, so only its owner can use it.
        // Accounts registered through the launcher keep only a hash, and
        // sealing theirs with the well-known dummy password let anyone who
        // knew a username log in as them. They must use LoginEx.
        let Some(password) = self.get_password_by_username(logger, &request.str_user_name)? else {
            warn!(logger, "plain login refused for {:?}: no plaintext password (use LoginEx)", request.str_user_name);
            return Err(quazal::rmc::Error::AccessDenied);
        };
        if !self.has_current_client(logger, user_id)? {
            warn!(logger, "plain login refused for {:?}: no current client signed in", request.str_user_name);
            return Err(quazal::rmc::Error::AccessDenied);
        }
        let password = Some(password);
        ci.user_id = Some(user_id);
        let session_key = self.get_session_key(logger, user_id);
        let ticket = KerberosTicket {
            session_key,
            pid: SERVER_PID,
            internal: KerberosTicketInternal {
                principle_id: user_id,
                valid_until: ticket_expiry(),
                session_key,
                issued_to: [0; 16],
            }
            .for_address(ci.address().ip()),
        };
        Ok(LoginResponse {
            return_value: QResult::Ok,
            pid_principal: user_id,
            pbuf_response: ticket.as_bytes(user_id, password.as_deref(), &ctx.ticket_key),
            p_connection_data: get_connection_data(ctx, 2),
            str_return_msg: String::new(),
        })
    }

    fn login_ex(
        &self,
        logger: &slog::Logger,
        ctx: &Context,
        ci: &mut quazal::ClientInfo<T>,
        request: LoginExRequest,
        _client_registry: &ClientRegistry<T>,
        _socket: &std::net::UdpSocket,
    ) -> Result<LoginExResponse, quazal::rmc::Error> {
        let username = request.str_user_name;
        let mut registry = quazal::rmc::types::ClassRegistry::default();
        registry.register_class::<UbiAuthenticationLoginCustomData>("UbiAuthenticationLoginCustomData");
        let ubi_data = request.o_extra_data.into_inner(&registry)?;
        let ubi_data: Option<&UbiAuthenticationLoginCustomData> = ubi_data.as_any().downcast_ref();
        let Some(UbiAuthenticationLoginCustomData {
            user_name: ubi_username,
            password,
            ..
        }) = ubi_data
        else {
            error!(logger, "Error parsing UbiAuthenticationLoginCustomData");
            return Err(quazal::rmc::Error::ParsingError);
        };

        // No account has a longer name: not looked up, counted or logged in full.
        if ubi_username.chars().count() > crate::rate_limit::MAX_NAME || username.chars().count() > crate::rate_limit::MAX_NAME {
            warn!(logger, "LoginEx from {} with too long a name; refused", ci.address().ip());
            return Err(quazal::rmc::Error::AccessDenied);
        }
        // A game through the tunnel (0.5.2's T) is at 127.0.0.1: its player's real address.
        let ip = crate::tunnel::source_ip(*ci.address());
        // A game refused here a moment ago (an outdated client, a maintenance window, a beta's
        // server) tries again every few seconds for as long as it's open: asked again only what
        // refused it, without its password hashed or counted against the address's sign-ins
        // (a game left open there used up most of them). Whatever let it in now, the whole
        // sign-in follows.
        if let Some(user_id) = refused_games().get(ubi_username, ip) {
            if self.refusal(logger, user_id, ubi_username)?.is_some() {
                refused_games().refused(ubi_username, ip, user_id);
                return Err(quazal::rmc::Error::AccessDenied);
            }
            refused_games().forget(ubi_username, ip);
        }
        info!(logger, "LoginEx attempt by {:?} ({:?})", ubi_username, username);
        let peer = Some(ip);
        // The game signs in where its launcher just did (over TLS): that address is the
        // player's, and others' failures for the name don't hold it up.
        let vouched = self
            .storage
            .find_user_id_by_name(ubi_username)
            .ok()
            .flatten()
            .is_some_and(|id| crate::clients::address_proven(id, ip));
        let attempt = match crate::rate_limit::begin_login_vouched(peer, ubi_username, vouched) {
            Ok(attempt) => attempt,
            Err(refused) => {
                if crate::clients::worth_saying(&format!("too-many/{ubi_username}")) {
                    let what = match refused {
                        crate::rate_limit::Refused::Flood => "too many logins",
                        crate::rate_limit::Refused::Failures => "too many failed logins",
                    };
                    warn!(logger, "{what} from {ip} or for {ubi_username:?}; refused (said once an hour)");
                }
                crate::session_events::refused(crate::session_events::Who::Name(ubi_username.clone()), refused.reason(), "game", None);
                return Err(quazal::rmc::Error::AccessDenied);
            }
        };

        // An error (e.g. the server too busy checking passwords) isn't a failed login.
        let Some(user_id) = self.login(logger, ubi_username, password)? else {
            attempt.failed();
            crate::metrics::failed_login();
            warn!(logger, "login failed for {:?}", ubi_username);
            crate::session_events::refused(crate::session_events::Who::Name(ubi_username.clone()), "wrong_password", "game", None);
            return Err(quazal::rmc::Error::AccessDenied);
        };
        attempt.succeeded();
        if self.refusal(logger, user_id, ubi_username)?.is_some() {
            refused_games().refused(ubi_username, ip, user_id);
            return Err(quazal::rmc::Error::AccessDenied);
        }
        refused_games().forget(ubi_username, ip);
        info!(logger, "login successful for {:?}", ubi_username);
        // The game's renderer, as its add-on said at its sign-in (the Sessions page counts each).
        let detail = match crate::clients::graphics(user_id) {
            Some(graphics) => serde_json::json!({ "graphics": graphics }),
            None => serde_json::json!({}),
        };
        crate::session_events::note(crate::session_events::Who::Id(user_id), "signin", detail);
        // The game's files, as its add-on hashed them (D0, report only: the Sessions page shows
        // a player whose files differ from everyone else's).
        if let Some(files) = crate::clients::files_detail(user_id) {
            crate::session_events::note(crate::session_events::Who::Id(user_id), "game_files", files);
        }

        ci.user_id = Some(user_id);
        let session_key = self.get_session_key(logger, user_id);
        let ticket = KerberosTicket {
            session_key,
            pid: SERVER_PID,
            internal: KerberosTicketInternal {
                principle_id: user_id,
                valid_until: ticket_expiry(),
                session_key,
                issued_to: [0; 16],
            }
            .for_address(ci.address().ip()),
        };
        Ok(LoginExResponse {
            return_value: QResult::Ok,
            pid_principal: user_id,
            pbuf_response: ticket.as_bytes(user_id, None, &ctx.ticket_key),
            p_connection_data: get_connection_data(ctx, SERVER_PID),
            str_return_msg: String::new(),
        })
    }

    fn request_ticket(
        &self,
        logger: &slog::Logger,
        ctx: &Context,
        ci: &mut quazal::ClientInfo<T>,
        request: RequestTicketRequest,
        _client_registry: &ClientRegistry<T>,
        _socket: &std::net::UdpSocket,
    ) -> Result<RequestTicketResponse, quazal::rmc::Error> {
        let user_id = request.id_source;
        let server_id = request.id_target;
        if !matches!(ci.user_id, Some(uid) if uid == user_id) {
            warn!(logger, "Ticket request for {} to {} denied (user: {:?})", user_id, server_id, ci.user_id);
            return Err(quazal::rmc::Error::AccessDenied);
        }
        let session_key = self.get_session_key(logger, user_id);
        let ticket = KerberosTicket {
            session_key,
            pid: server_id,
            internal: KerberosTicketInternal {
                principle_id: user_id,
                valid_until: ticket_expiry(),
                session_key,
                issued_to: [0; 16],
            }
            .for_address(ci.address().ip()),
        };
        Ok(RequestTicketResponse {
            return_value: QResult::Ok,
            buf_response: ticket.as_bytes(user_id, self.get_password_by_pid(logger, user_id)?.as_deref(), &ctx.ticket_key),
        })
    }
}

/// Creates a new boxed `TicketGrantingProtocolServer` instance.
///
/// This function is typically used to register the ticket-granting protocol
/// with the server's protocol dispatcher.
pub fn new_protocol<T: 'static>(storage: Arc<Storage>) -> Box<dyn Protocol<T>> {
    Box::new(TicketGrantingProtocolServer::new(TicketGrantingProtocolServerImpl { storage }))
}

/// Games refused a sign-in a moment ago, by name and address, with their account: a refused
/// game tries again every few seconds for as long as it's open, and its retries are asked
/// again only what refused it (see `login_ex`). It only ever refuses sooner: never a way in.
struct RefusedGames {
    seen: std::sync::Mutex<std::collections::HashMap<(String, std::net::IpAddr), (u32, std::time::Instant)>>,
}

impl RefusedGames {
    /// How long after its last refusal a game is remembered.
    const FOR: std::time::Duration = std::time::Duration::from_secs(10 * 60);
    /// The most kept; past it (after the stale ones go), a game isn't remembered, and its
    /// retries take the whole sign-in as before.
    const MAX: usize = 10_000;

    fn new() -> Self {
        Self {
            seen: std::sync::Mutex::default(),
        }
    }

    fn key(name: &str, ip: std::net::IpAddr) -> (String, std::net::IpAddr) {
        (name.to_lowercase(), ip)
    }

    fn get(&self, name: &str, ip: std::net::IpAddr) -> Option<u32> {
        self.get_at(name, ip, std::time::Instant::now())
    }

    fn get_at(&self, name: &str, ip: std::net::IpAddr, now: std::time::Instant) -> Option<u32> {
        let seen = self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.get(&Self::key(name, ip)).filter(|(_, at)| now.duration_since(*at) < Self::FOR).map(|(id, _)| *id)
    }

    fn refused(&self, name: &str, ip: std::net::IpAddr, user_id: u32) {
        self.refused_at(name, ip, user_id, std::time::Instant::now());
    }

    fn refused_at(&self, name: &str, ip: std::net::IpAddr, user_id: u32, now: std::time::Instant) {
        let mut seen = self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = Self::key(name, ip);
        if seen.len() >= Self::MAX && !seen.contains_key(&key) {
            seen.retain(|_, (_, at)| now.duration_since(*at) < Self::FOR);
            if seen.len() >= Self::MAX {
                return;
            }
        }
        seen.insert(key, (user_id, now));
    }

    fn forget(&self, name: &str, ip: std::net::IpAddr) {
        self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&Self::key(name, ip));
    }
}

fn refused_games() -> &'static RefusedGames {
    static GAMES: std::sync::OnceLock<RefusedGames> = std::sync::OnceLock::new();
    GAMES.get_or_init(RefusedGames::new)
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::time::Duration;
    use std::time::Instant;

    use super::RefusedGames;

    #[test]
    fn a_refused_game_is_remembered_by_name_and_address_for_a_while() {
        let games = RefusedGames::new();
        let home: IpAddr = "203.0.113.5".parse().unwrap();
        let other: IpAddr = "198.51.100.7".parse().unwrap();
        let t = Instant::now();
        games.refused_at("Ded2", home, 1002, t);
        assert_eq!(games.get_at("ded2", home, t + Duration::from_secs(6)), Some(1002));
        // Not from another address, and not for another name.
        assert_eq!(games.get_at("ded2", other, t), None);
        assert_eq!(games.get_at("ded4", home, t), None);
        // Each refusal keeps it; ten minutes after the last one, it's gone.
        games.refused_at("ded2", home, 1002, t + Duration::from_secs(9 * 60));
        assert_eq!(games.get_at("ded2", home, t + Duration::from_secs(18 * 60)), Some(1002));
        assert_eq!(games.get_at("ded2", home, t + Duration::from_secs(19 * 60)), None);
        // Let in: forgotten at once.
        games.refused_at("ded2", home, 1002, t);
        games.forget("DED2", home);
        assert_eq!(games.get_at("ded2", home, t), None);
    }

    #[test]
    fn past_the_most_kept_a_game_isnt_remembered() {
        let games = RefusedGames::new();
        let t = Instant::now();
        for i in 0..RefusedGames::MAX {
            games.refused_at(&format!("p{i}"), "10.0.0.1".parse().unwrap(), 1, t);
        }
        games.refused_at("late", "10.0.0.1".parse().unwrap(), 2, t);
        assert_eq!(games.get_at("late", "10.0.0.1".parse().unwrap(), t), None);
        // Once the others are stale, there's room again.
        let later = t + RefusedGames::FOR;
        games.refused_at("late", "10.0.0.1".parse().unwrap(), 2, later);
        assert_eq!(games.get_at("late", "10.0.0.1".parse().unwrap(), later), Some(2));
    }
}
