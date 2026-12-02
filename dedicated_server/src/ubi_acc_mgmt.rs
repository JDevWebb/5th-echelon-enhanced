use std::collections::HashMap;
use std::sync::Arc;

use quazal::prudp::ClientRegistry;
use quazal::rmc::Protocol;

use crate::login_required;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::HasAcceptedLatestTosRequest;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::HasAcceptedLatestTosResponse;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::LookupPrincipalIdsRequest;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::LookupPrincipalIdsResponse;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::LookupUbiAccountIDsByPidsRequest;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::LookupUbiAccountIDsByPidsResponse;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::LookupUsernamesByUbiAccountIDsRequest;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::LookupUsernamesByUbiAccountIDsResponse;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::UbiAccountManagementProtocolServer;
use crate::protocols::ubi_account_management_service::ubi_account_management_protocol::UbiAccountManagementProtocolServerTrait;
use crate::storage::Storage;

/// The most ids one lookup may ask for: the most friends the add-on hands the game
/// (`MAX_FRIENDS` in hooks' `uplay_r1_loader/types.rs`). The game looks its whole friend list
/// up at once, at sign-in and before it follows a friend into their game; at 100, a player
/// with 125 friends was refused every time, so no join of a friend's game from the overlay
/// ever started for him: "host has changed", then a connection error (Iceman, Nov-Dec 2026).
const MAX_LOOKUP: usize = 500;

/// Whether a lookup of `asked` ids is over the bound, said in the log with who asked: the
/// game shows nothing for the refusal, and what it does next fails somewhere else.
fn over_bound(logger: &slog::Logger, user_id: Option<u32>, call: &str, asked: usize) -> bool {
    if asked > MAX_LOOKUP {
        warn!(logger, "{call} of {user_id:?} refused: {asked} ids asked for, {MAX_LOOKUP} at most");
    }
    asked > MAX_LOOKUP
}

/// Implementation of the `UbiAccountManagementProtocolServerTrait` for handling Ubisoft account management requests.

struct UbiAccountManagementProtocolServerImpl {
    storage: Arc<Storage>,
}

impl<T> UbiAccountManagementProtocolServerTrait<T> for UbiAccountManagementProtocolServerImpl {
    /// Handles the `LookupPrincipalIds` request, mapping Ubisoft account IDs to principal IDs (PIDs).
    ///
    /// This function requires the client to be logged in.
    fn lookup_principal_ids(
        &self,
        logger: &slog::Logger,
        _ctx: &quazal::Context,
        ci: &mut quazal::ClientInfo<T>,
        request: LookupPrincipalIdsRequest,
        _client_registry: &ClientRegistry<T>,
        _socket: &std::net::UdpSocket,
    ) -> Result<LookupPrincipalIdsResponse, quazal::rmc::Error> {
        login_required(&*ci)?;
        // Bounded: each id is a query, on the game service's one thread.
        if over_bound(logger, ci.user_id, "LookupPrincipalIds", request.ubi_account_ids.len()) || !crate::rate_limit::game_requests().check(ci.user_id.unwrap_or_default()) {
            return Err(quazal::rmc::Error::AccessDenied);
        }
        if request.ubi_account_ids.is_empty() {
            return Ok(LookupPrincipalIdsResponse { pids: HashMap::default() });
        }
        let ubi_len = request.ubi_account_ids.len();
        let pids: HashMap<_, _> = request
            .ubi_account_ids
            .iter()
            .filter_map(|ubi_id| {
                self.storage
                    .find_user_id_by_ubi_id(ubi_id)
                    .map_err(|e| error!(logger, "storage lookup failed"; "error" => ?e))
                    .ok()
                    .flatten()
                    .map(|uid| (ubi_id.clone(), uid))
            })
            .collect();
        info!(logger, "Lookup requested for {} ubi ids. Found {}", ubi_len, pids.len(),);

        Ok(LookupPrincipalIdsResponse { pids })
    }

    /// Handles the `LookupUbiAccountIDsByPids` request, mapping principal IDs (PIDs) to Ubisoft account IDs.
    ///
    /// This function requires the client to be logged in.
    fn lookup_ubi_account_ids_by_pids(
        &self,
        logger: &slog::Logger,
        _ctx: &quazal::Context,
        ci: &mut quazal::ClientInfo<T>,
        request: LookupUbiAccountIDsByPidsRequest,
        _client_registry: &ClientRegistry<T>,
        _socket: &std::net::UdpSocket,
    ) -> Result<LookupUbiAccountIDsByPidsResponse, quazal::rmc::Error> {
        login_required(&*ci)?;
        // Bounded: each id is a query, on the game service's one thread.
        if over_bound(logger, ci.user_id, "LookupUbiAccountIDsByPids", request.pids.len()) || !crate::rate_limit::game_requests().check(ci.user_id.unwrap_or_default()) {
            return Err(quazal::rmc::Error::AccessDenied);
        }
        if request.pids.is_empty() {
            return Ok(LookupUbiAccountIDsByPidsResponse {
                ubiaccount_ids: HashMap::default(),
            });
        }
        let pid_len = request.pids.len();
        let ubiaccount_ids: HashMap<_, _> = request
            .pids
            .iter()
            .filter_map(|&uid| {
                self.storage
                    .find_ubi_id_by_user_id(uid)
                    .map_err(|e| error!(logger, "storage lookup failed"; "error" => ?e))
                    .ok()
                    .flatten()
                    .map(|ubi_id| (uid, ubi_id))
            })
            .collect();
        info!(logger, "Lookup requested for {} pids. Found {}", pid_len, ubiaccount_ids.len(),);
        Ok(LookupUbiAccountIDsByPidsResponse { ubiaccount_ids })
    }

    /// Handles the `LookupUsernamesByUbiAccountIDs` request, mapping Ubisoft account IDs to
    /// display names.
    ///
    /// The game calls this whenever it has to put a name next to an account: friend lists,
    /// party members and - the reason this was implemented - the invitation dialogs of a
    /// private lobby. Without it the client gets an error instead of a name, so those lists
    /// stay empty and the private lobby never fills.
    ///
    /// Unknown IDs are simply left out of the map rather than reported as an error; that is
    /// how the two lookup methods above behave and the client copes with a partial result.
    ///
    /// This function requires the client to be logged in.
    fn lookup_usernames_by_ubi_account_ids(
        &self,
        logger: &slog::Logger,
        _ctx: &quazal::Context,
        ci: &mut quazal::ClientInfo<T>,
        request: LookupUsernamesByUbiAccountIDsRequest,
        _client_registry: &ClientRegistry<T>,
        _socket: &std::net::UdpSocket,
    ) -> Result<LookupUsernamesByUbiAccountIDsResponse, quazal::rmc::Error> {
        login_required(&*ci)?;
        // Bounded: each id is a query, on the game service's one thread.
        if over_bound(logger, ci.user_id, "LookupUsernamesByUbiAccountIDs", request.ubi_account_ids.len())
            || !crate::rate_limit::game_requests().check(ci.user_id.unwrap_or_default())
        {
            return Err(quazal::rmc::Error::AccessDenied);
        }
        if request.ubi_account_ids.is_empty() {
            return Ok(LookupUsernamesByUbiAccountIDsResponse { usernames: HashMap::default() });
        }
        let ubi_len = request.ubi_account_ids.len();
        let usernames: HashMap<_, _> = request
            .ubi_account_ids
            .iter()
            .filter_map(|ubi_id| {
                self.storage
                    .find_user_by_ubi_id(ubi_id)
                    .map_err(|e| error!(logger, "storage lookup failed"; "error" => ?e))
                    .ok()
                    .flatten()
                    .map(|user| (ubi_id.clone(), user.username))
            })
            .collect();
        info!(logger, "Username lookup requested for {} ubi ids. Found {}", ubi_len, usernames.len(),);

        Ok(LookupUsernamesByUbiAccountIDsResponse { usernames })
    }

    /// Handles the `HasAcceptedLatestTos` request, checking if the user has accepted the latest Terms of Service.
    ///
    /// This function requires the client to be logged in. It currently always returns `true`.
    fn has_accepted_latest_tos(
        &self,
        _logger: &slog::Logger,
        _ctx: &quazal::Context,
        ci: &mut quazal::ClientInfo<T>,
        _request: HasAcceptedLatestTosRequest,
        _client_registry: &ClientRegistry<T>,
        _socket: &std::net::UdpSocket,
    ) -> Result<HasAcceptedLatestTosResponse, quazal::rmc::Error> {
        login_required(&*ci)?;
        Ok(HasAcceptedLatestTosResponse {
            has_accepted: true,
            failed_reasons: vec![],
        })
    }
}

/// Creates a new boxed `UbiAccountManagementProtocolServer` instance.
///
/// This function is typically used to register the Ubisoft account management protocol
/// with the server's protocol dispatcher.
pub fn new_protocol<T: 'static>(storage: Arc<Storage>) -> Box<dyn Protocol<T>> {
    Box::new(UbiAccountManagementProtocolServer::new(UbiAccountManagementProtocolServerImpl { storage }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_friend_list_is_looked_up_at_once() {
        let logger = slog::Logger::root(slog::Discard, slog::o!());
        // 125 friends (the report), and the most the add-on hands the game.
        assert!(!over_bound(&logger, Some(1), "LookupPrincipalIds", 125));
        assert!(!over_bound(&logger, Some(1), "LookupPrincipalIds", 500));
        assert!(over_bound(&logger, Some(1), "LookupPrincipalIds", 501));
    }
}
