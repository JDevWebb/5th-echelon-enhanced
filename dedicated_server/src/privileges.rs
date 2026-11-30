//! Implements the `PrivilegesProtocolServer` for handling user privilege requests.

use std::collections::HashMap;
use std::sync::OnceLock;

use quazal::prudp::ClientRegistry;
use quazal::rmc::Error;
use quazal::rmc::Protocol;
use quazal::ClientInfo;
use quazal::Context;
use sc_bl_protocols::privileges_service::types::Privilege;
use slog::Logger;

use crate::login_or_service_required as login_required;
use crate::protocols::privileges_service::privileges_protocol::GetPrivilegesRequest;
use crate::protocols::privileges_service::privileges_protocol::GetPrivilegesResponse;
use crate::protocols::privileges_service::privileges_protocol::PrivilegesProtocolServer;
use crate::protocols::privileges_service::privileges_protocol::PrivilegesProtocolServerTrait;

/// The game's content packages that can't be had any more: its pre-order, DLC and
/// Uplay-reward packages, which only Ubisoft's servers gave out (the game names them in
/// `NetOnlineContentRightsManager`, 2000 on in order). Left out: the early-access packages
/// (2000, 2001, 2003-2007, 2017, 2018: those items unlock in play anyway), the ARX160 and SA58
/// (2008, 2028: no item uses them; both come from the black market and the merc store), the
/// Revenant suit (2029: no item uses it; the suit comes from Charlie's four missions), the
/// dashboard theme (2030), the $200,000 reward (2031) and the online pass (2035).
pub const LOST_CONTENT: [(u32, &str); 21] = [
    (2002, "eExclusiveCrossbowwithgasarrows"),
    (2009, "eGlowsGold"),
    (2010, "eGlowsAmber"),
    (2011, "eGlowsWhite"),
    (2012, "eUpperEchelonSuit"),
    (2013, "e4EEclipseSuit"),
    (2014, "eWhisperBoots"),
    (2015, "eTacticalGloves"),
    (2016, "eMBSBoots"),
    (2019, "eExclusiveMercSkin"),
    (2020, "eExclusiveSpySkin"),
    (2021, "eHunterMapDeadCoast"),
    (2022, "eGhostMapBillionairesYacht"),
    (2023, "eUSP45HandgunSPMPSpies"),
    (2024, "eG36CRifleSPMPMercs"),
    (2025, "eMP510SMGSPMPSpies"),
    (2026, "eACS12ShotgunSPMPMercs"),
    (2027, "ePP19BlackMarketSMGSPMPSpies"),
    (2032, "eGlowsBlue"),
    (2033, "eAlphaSuitTorsoPiece"),
    (2034, "eRavenSuit"),
];

static UNLOCK_LOST: OnceLock<bool> = OnceLock::new();

/// The server's `[content] unlock_lost`, set once at start (on unless set otherwise).
pub fn set_unlock_lost(on: bool) {
    let _ = UNLOCK_LOST.set(on);
}

/// Whether players get the lost content (`[content] unlock_lost`, on unless turned off).
pub fn unlock_lost() -> bool {
    *UNLOCK_LOST.get().unwrap_or(&true)
}

/// What a signed-in player holds: "PlayOnline", and the lost content unless the server
/// turned it off.
fn privileges(unlock_lost: bool) -> HashMap<u32, Privilege> {
    let mut privileges = HashMap::from([(
        1,
        Privilege {
            id: 1,
            description: "PlayOnline".into(),
        },
    )]);
    if unlock_lost {
        for (id, name) in LOST_CONTENT {
            privileges.insert(id, Privilege { id, description: name.into() });
        }
    }
    privileges
}

/// Implementation of the `PrivilegesProtocolServerTrait` for managing user privileges.
struct PrivilegesProtocolServerImpl;

impl<T> PrivilegesProtocolServerTrait<T> for PrivilegesProtocolServerImpl {
    /// Handles the `GetPrivileges` request (the game asks once it has signed in).
    fn get_privileges(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<T>,
        _request: GetPrivilegesRequest,
        _client_registry: &ClientRegistry<T>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetPrivilegesResponse, Error> {
        login_required(&*ci)?;
        Ok(GetPrivilegesResponse {
            privileges: privileges(unlock_lost()),
        })
    }
}

/// Creates a new boxed `PrivilegesProtocolServer` instance.
///
/// This function is typically used to register the privileges protocol
/// with the server's protocol dispatcher.
pub fn new_protocol<T: 'static>() -> Box<dyn Protocol<T>> {
    Box::new(PrivilegesProtocolServer::new(PrivilegesProtocolServerImpl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_content_is_granted_unless_turned_off() {
        let on = privileges(true);
        assert_eq!(on.len(), 22);
        assert_eq!(on[&1].description, "PlayOnline");
        assert_eq!(on[&2023].description, "eUSP45HandgunSPMPSpies");
        // Never the money reward, and nothing that unlocks in play.
        for id in [2000, 2001, 2003, 2004, 2005, 2006, 2007, 2008, 2017, 2018, 2028, 2029, 2030, 2031, 2035] {
            assert!(!on.contains_key(&id), "{id}");
        }
        assert!(on.keys().all(|id| *id == 1 || (2000..=2035).contains(id)));
        let off = privileges(false);
        assert_eq!(off.keys().copied().collect::<Vec<_>>(), vec![1]);
    }
}
