//! Implements the `GameSessionExProtocolServer` for extended game session management,
//! including advanced session searching capabilities.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::Arc;

use quazal::prudp::ClientRegistry;
use quazal::rmc::types::Property;
use quazal::rmc::types::QList;
use quazal::rmc::Error;
use quazal::rmc::Protocol;
use quazal::ClientInfo;
use quazal::Context;
use slog::Logger;

use crate::game_session::PROPERTY_DATA_VERSION;
use crate::login_required;
use crate::protocols::game_session_ex_service::game_session_ex_protocol::GameSessionExProtocolServer;
use crate::protocols::game_session_ex_service::game_session_ex_protocol::GameSessionExProtocolServerTrait;
use crate::protocols::game_session_ex_service::game_session_ex_protocol::SearchSessionsRequest;
use crate::protocols::game_session_ex_service::game_session_ex_protocol::SearchSessionsResponse;
use crate::protocols::game_session_ex_service::types::GameSessionSearchResultEx;
use crate::protocols::game_session_service::types::GameSessionKey;
use crate::protocols::game_session_service::types::GameSessionParticipant;
use crate::protocols::game_session_service::types::GameSessionSearchResult;
use crate::storage::Storage;
use crate::storage::UrlsFor;

/// How many of a search's first hosts have their relays told of the searcher (G3): the game
/// pings five that answer.
const INTRODUCED_HOSTS: usize = 10;

/// The most open sessions one matchmaking search compares (newest first).
const MAX_SCANNED: u32 = 1000;

/// Implementation of the `GameSessionExProtocolServerTrait` for extended game session operations.
struct GameSessionExProtocolServerImpl {
    storage: Arc<Storage>,
}

impl<CI> GameSessionExProtocolServerTrait<CI> for GameSessionExProtocolServerImpl {
    /// Handles the `SearchSessions` request, providing extended search capabilities for game sessions.
    ///
    /// This function requires the client to be logged in. It filters sessions based on
    /// various attributes and returns detailed session information.
    fn search_sessions(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: SearchSessionsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<SearchSessionsResponse, Error> {
        #![allow(clippy::unreadable_literal)]

        let user_id = login_required(&*ci)?;
        info!(logger, "Client searches for session: {:?}", request);
        if !crate::rate_limit::game_requests().check(user_id) {
            return Err(Error::AccessDenied);
        }

        // A client that just accepted an invitation looks for the room with query 8, but it
        // sends the ordinary matchmaking attributes along - and a private room carries
        // property 103 = 0, which no ordinary query matches. So it never found the room it
        // had just been invited into. When an invitation is pending, answer with exactly that
        // room and skip the attribute comparison below.
        // Not while the player asked for a new match (search_steer.rs): an invitation that came
        // after the ask (the same host inviting again) took them into its room all the same
        // (na1, 13 Nov 2026). One they accept goes the friend-search way
        // (SearchSessionsWithParticipants), which this doesn't touch.
        let session_type = request.game_session_query.type_id;
        let invited_session = if request.game_session_query.query_id == 8 && !crate::search_steer::wants_new(user_id) {
            rmc_err!(
                self.storage.find_pending_invited_session(user_id, session_type, &[]),
                logger,
                "Error resolving invited room"
            )?
        } else {
            None
        };
        let invitation_search = invited_session.is_some();

        let sessions = if let Some(mut session) = invited_session {
            let opened = crate::game_session::advertise_private_slots_as_public(&session.attributes);
            if opened != session.attributes {
                info!(logger, "Opening a seat in room {}: {} -> {}", session.session_id, session.attributes, opened);
                session.attributes = opened;
            }
            info!(
                logger,
                "Answering invitation search of {user_id} with session {} of host {}", session.session_id, session.creator_id
            );
            crate::join_targets::invited(user_id, session.session_id);
            vec![session]
        } else {
            // Without participants: the attributes decide first, and only the answer's few
            // sessions are read in full (below).
            rmc_err!(
                self.storage.search_sessions(session_type, user_id, Some(MAX_SCANNED)),
                logger,
                "Error searching game sessions"
            )?
        };
        // search svm
        // 103 => 2165463540
        // 106 => 3564829
        // 107 => 3909881133
        // 108 => 0
        // 109 => 0
        // 110 => 0
        // 112 => 1
        // search coop
        // 106 => 3564829
        // 107 => 3909881133
        // 108 => 0
        // 109 => 0
        // 110 => 0
        // coop: 113 => 0;109 => 0;110 => 0;106 => 3564829;107 => 3909881133;108 => 0;3 => 2;4 => 0;101 => 3578398534;102 => 3;103 => 0;105 => 2;112 => 2
        // svm:  113 => 0;109 => 0;110 => 0;106 => 3564829;107 => 3909881133;108 => 0;3 => 4;4 => 0;101 => 72621668;102 => 8;103 => 2165463540;105 => 0;112 => 2
        // coop: 113 => 0;109 => 0;110 => 0;106 => 3564829;107 => 3909881133;108 => 0;3 => 0;4 => 2;101 => 3578398534;102 => 3;103 => 0;105 => 2;112 => 2
        // coop: 113 => 0;109 => 0;110 => 0;106 => 3564829;107 => 3909881133;108 => 0;3 => 0;4 => 2;101 => 1328467886;102 => 5;103 => 0;105 => 2;112 => 2
        // coop: 113 => 0;109 => 0;110 => 0;106 => 3564829;107 => 3909881133;108 => 0;3 => 0;4 => 2;101 => 2573003522;102 => 4;103 => 0;105 => 2;112 => 2

        // 101 => might be map id
        // 102 => might be game mode
        // 4 => might be number of players? (svm)
        // 112 => follows the room's free seats, per team it seems (eu1 room 4375, 24 Oct, a
        //        4v4: 4 with three players in, 2 with four, 1 at seven of eight, up again as
        //        they left); not compared below, nor taken as full at 0, as long as it's
        //        unclear whether 0 is one team full or both
        let mut req_attrs = request.game_session_query.parameters.0.into_iter().map(|p| (p.id, p.value)).collect::<HashMap<_, _>>();
        // if not set assume 0 (required for keeping coop and svm apart)
        if let Entry::Vacant(entry) = req_attrs.entry(103) {
            entry.insert(0);
        }
        let scanned: Vec<_> = sessions
            .into_iter()
            .filter_map(|session| {
                let Ok(attrs) = session.attributes.parse::<QList<Property>>() else {
                    warn!(logger, "skipping session {} with unreadable attributes {:?}", session.session_id, session.attributes);
                    return None;
                };
                let attrs = attrs.0.into_iter().map(|p| (p.id, p.value)).collect::<HashMap<_, _>>();
                Some((session, attrs))
            })
            .collect();
        // Nor a match whose host's game has been turning joiners away (match_started.rs): with
        // it answered, one such match kept every searcher of its mode from playing (eu1, 24-25
        // Oct: 178 stuck searches and 397 locked refusals in three days). A match whose round is
        // under way is answered (0.5.5's JIP): the game takes joiners mid-round. An invitation
        // goes where it was asked to.
        let (scanned, started): (Vec<_>, Vec<_>) = scanned
            .into_iter()
            .partition(|(session, _)| invitation_search || !crate::match_started::refusing(session.session_id));
        let started = started.iter().filter(|(_, attrs)| answers(&req_attrs, attrs, false)).count();
        // Nor one whose joins have been failing from several networks with nobody getting in
        // (unjoinable.rs): its host's game looks fine to the server, but nobody can reach it.
        let (scanned, unjoinable): (Vec<_>, Vec<_>) = scanned
            .into_iter()
            .partition(|(session, _)| invitation_search || !crate::unjoinable::hidden(session.session_id));
        let unjoinable = unjoinable.iter().filter(|(_, attrs)| answers(&req_attrs, attrs, false)).count();
        // Nor a match whose free seats are promised to the players waiting for it
        // (match_queue.rs): they're let in first. An invitation goes where it was asked to.
        let now = std::time::Instant::now();
        let before_queue = scanned.iter().filter(|(_, attrs)| answers(&req_attrs, attrs, false)).count();
        let scanned: Vec<_> = scanned
            .into_iter()
            .filter(|(session, attrs)| {
                if invitation_search {
                    return true;
                }
                // Nobody waiting for it and no seat held in it: nothing to leave alone.
                if crate::match_queue::of(session.session_id, user_id, now).0 == 0 && crate::rejoin::held_for_others(session.session_id, user_id, now, &[]) == 0 {
                    return true;
                }
                let seats = [3, 4].into_iter().map(|a| attrs.get(&a).copied().unwrap_or(0)).fold(0u32, u32::saturating_add);
                let members = self.storage.session_members(session.session_id).ok().flatten().map_or_else(Vec::new, |(_, m)| m);
                crate::match_queue::seated(session.session_id, &members);
                let free = (seats as usize).saturating_sub(members.len());
                // Nor one whose free seats are held for players who lost their connection in it
                // (rejoin.rs, 0.5.8's R12).
                !crate::match_queue::holds_seats(session.session_id, user_id, free, now) && !crate::rejoin::holds_seats(session.session_id, user_id, free, now, &members)
            })
            .collect();
        let held_for_queue = before_queue.saturating_sub(scanned.iter().filter(|(_, attrs)| answers(&req_attrs, attrs, false)).count());
        // The player asked for a new match (search_steer.rs): nothing is found, so their game
        // hosts one, and none of what's open is theirs to hear about.
        let steered = !invitation_search && crate::search_steer::wants_new(user_id);
        let scanned = if steered { Vec::new() } else { scanned };
        // Nor a match with someone they've blocked in it (the 0.5.0 plan's L2): they avoid them
        // without a word to anyone. An invitation goes where it was asked to.
        let blocked = if invitation_search {
            Vec::new()
        } else {
            let ids: Vec<u32> = scanned.iter().map(|(s, _)| s.session_id).collect();
            self.storage.with_blocked_among(user_id, &ids).unwrap_or_else(|e| {
                warn!(logger, "couldn't check the sessions for players {user_id} blocked: {e}");
                Vec::new()
            })
        };
        let (scanned, avoided): (Vec<_>, Vec<_>) = scanned.into_iter().partition(|(s, _)| !blocked.contains(&s.session_id));
        // And one with someone who blocked them, left out without counting (nobody learns who
        // blocked them; the Matches tab does the same).
        let blocker = if invitation_search {
            Vec::new()
        } else {
            let ids: Vec<u32> = scanned.iter().map(|(s, _)| s.session_id).collect();
            self.storage.with_blocker_among(user_id, &ids).unwrap_or_else(|e| {
                warn!(logger, "couldn't check the sessions for players who blocked {user_id}: {e}");
                Vec::new()
            })
        };
        let scanned: Vec<_> = scanned.into_iter().filter(|(s, _)| !blocker.contains(&s.session_id)).collect();
        let avoided = avoided.iter().filter(|(_, attrs)| answers(&req_attrs, attrs, false)).count();
        let hidden = if invitation_search {
            None
        } else {
            other_data(&req_attrs, scanned.iter().map(|(_, attrs)| attrs))
        };
        let other = if invitation_search {
            None
        } else {
            other_mode(&req_attrs, scanned.iter().map(|(_, attrs)| attrs))
        };
        let sessions: Vec<_> = scanned
            .into_iter()
            .filter(|(_, attrs)| invitation_search || answers(&req_attrs, attrs, false))
            // A lobby its host left or went quiet in isn't one to join (host migration).
            .filter(|(session, _)| invitation_search || !crate::game_session::lobby_is_dead(_client_registry, session.session_id, session.creator_id))
            .map(|(session, _)| session)
            .collect();
        // Nearest first, the fuller when as near, and the far ones left out as `[matchmaking]
        // far_ms` says (far_rooms.rs): before the cut, so the near ones are what the game gets.
        // Each room's estimate and what it's from, for the search event (Sessions shows why a
        // room was picked or left out).
        let mut estimates: Vec<(u32, u32, &str)> = Vec::new();
        let (sessions, far) = if invitation_search {
            (sessions, 0)
        } else {
            let me = crate::tunnel::source_ip(*ci.address());
            // The player's own options (search_options.rs, 0.5.8's R10): nearby only leaves far
            // rooms out even when nothing nearer matches.
            let (options, _) = crate::search_options::of(user_id, now);
            let limit = crate::search_options::limit(options, crate::far_rooms::far_ms());
            let members = self.storage.member_counts(&sessions.iter().map(|s| s.session_id).collect::<Vec<_>>()).unwrap_or_else(|e| {
                warn!(logger, "couldn't count the found sessions' players: {e}");
                HashMap::new()
            });
            crate::far_rooms::order_limited(
                sessions
                    .into_iter()
                    .map(|s| {
                        // Through the relays both reached, when both games said (G3); else from
                        // where they are.
                        let by_relays = crate::far_rooms::estimate_by_relays(user_id, s.creator_id);
                        let ms = by_relays.or_else(|| crate::metrics::address_of(s.creator_id).and_then(|host| crate::far_rooms::estimate_ms(me, host)));
                        if let Some(ms) = ms {
                            estimates.push((s.session_id, ms, if by_relays.is_some() { "relays" } else { "places" }));
                        }
                        let found = crate::far_rooms::Found {
                            ms,
                            members: members.get(&s.session_id).copied().unwrap_or(0),
                        };
                        (s, found)
                    })
                    .collect(),
                limit,
            )
        };
        // Matches under way before those still in their lobby (0.5.5's JIP: both are answered),
        // each nearest first as above (a stable sort). A match under way with a seat free (a
        // full one isn't found) is joined mid-round: filling it beats one more lobby waiting for
        // players, and a match short-handed for the rest of its round. Not one raised past its
        // mode's size, though: it comes after the lobbies (search_rank).
        let ranked: Vec<_> = sessions
            .into_iter()
            .map(|s| (search_rank(!invitation_search && crate::match_started::host_says_under_way(s.session_id), &s.attributes), s))
            .collect();
        // A player who prefers dedicated hosts (search_options.rs, 0.5.8's R10) hears of their
        // matches first, whatever their rank (the sort is stable: nearness stays within each).
        let prefer_dedicated = !invitation_search && crate::search_options::of(user_id, now).0.prefer_dedicated;
        let dedicated_hosts = if prefer_dedicated {
            crate::beta::bot_account_ids(&self.storage)
        } else {
            Default::default()
        };
        let mut ranked: Vec<_> = ranked.into_iter().map(|(rank, s)| ((!dedicated_hosts.contains(&s.creator_id), rank), s)).collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        let sessions: Vec<_> = ranked.into_iter().map(|(_, s)| s).take(crate::game_session::MAX_SEARCH_RESULTS as usize).collect();
        // The game QoS-pings the first hosts it got within 2 s (E3): their relays are told of the
        // pair now, so no ping waits on a relay asking the matchmaking server (G3).
        if !invitation_search && crate::relays::network_relays() {
            if let Ok(Some(me)) = self.storage.find_username_by_user_id(user_id) {
                for s in sessions.iter().take(INTRODUCED_HOSTS) {
                    if let Ok(Some(host)) = self.storage.find_username_by_user_id(s.creator_id) {
                        crate::relays::introduce_remote(&me, &host);
                    }
                }
            }
        }
        // The invited room comes with its participants already.
        let sessions = if invitation_search {
            sessions
        } else {
            rmc_err!(self.storage.with_participants(sessions, UrlsFor::AllBut(user_id)), logger, "Error reading participants")?
        };
        // A relayed housemate's LAN address, for a player at the same public address.
        let sessions = crate::game_session::with_house_urls(sessions, user_id, crate::tunnel::source_ip(*ci.address()));
        info!(logger, "Found {} sessions", sessions.len());
        let mut detail = serde_json::json!({ "query": request.game_session_query.query_id, "found": sessions.len() });
        if started > 0 {
            info!(logger, "Left out {started} matches whose hosts are turning joiners away");
            detail["started"] = serde_json::json!(started);
        }
        if unjoinable > 0 {
            info!(logger, "Left out {unjoinable} matches that let nobody in");
            detail["unjoinable"] = serde_json::json!(unjoinable);
        }
        if steered {
            info!(logger, "{user_id} asked for a new match: nothing found, so the game hosts");
            detail["steered"] = "new".into();
        }
        if avoided > 0 {
            info!(logger, "Left out {avoided} matches with someone {user_id} blocked");
            detail["avoided"] = serde_json::json!(avoided);
        }
        if far > 0 {
            info!(logger, "Left out {far} matches whose hosts are far from {user_id}");
            detail["far"] = serde_json::json!(far);
        }
        // Found nothing, but there are lobbies their game data keeps from them: the game
        // says nothing of it, so the player and the admins hear it from us.
        if let Some(hidden) = hidden.filter(|_| sessions.is_empty()) {
            info!(
                logger,
                "{} open lobbies have other game data ({:#010x}, theirs {:#010x})", hidden.lobbies, hidden.mine, hidden.theirs
            );
            detail["other_data"] = serde_json::json!({
                "lobbies": hidden.lobbies,
                "mine": format!("{:#010x}", hidden.mine),
                "theirs": format!("{:#010x}", hidden.theirs),
                "mine_name": server_api::data_versions::name(hidden.mine),
                "theirs_name": server_api::data_versions::name(hidden.theirs),
            });
            // Once a minute at most (as noted), the overlay says so as it happens.
            if let Some(noted) = crate::reports::search_other_data(user_id, hidden.mine, hidden.theirs, hidden.lobbies) {
                let shown = |v: u32| crate::reports::data_shown(Some(v));
                if let Some((title, text)) = server_api::notices::search_notice(&shown(hidden.mine), &shown(hidden.theirs)) {
                    crate::reports::tell(user_id, title, text, Some(noted));
                }
            }
        }
        // Found nothing, but matches of another Spies vs Mercs playlist are open: the game only
        // ever finds its own, so with few players two lone hosts of different modes never meet.
        if let Some(other) = other.filter(|_| sessions.is_empty() && detail.get("other_data").is_none()) {
            let names = (
                server_api::game_names::playlist_mode(other.mine).and_then(server_api::game_names::mode),
                server_api::game_names::mode(other.mode),
            );
            info!(
                logger,
                "{} open matches of playlist {} (game mode {}), this search's {}", other.rooms, other.theirs, other.mode, other.mine
            );
            detail["other_mode"] = serde_json::json!({ "rooms": other.rooms, "playlist": other.theirs, "game_mode": other.mode });
            if let (Some(mine), Some(theirs)) = names {
                if let Some(noted) = crate::reports::search_other_mode(user_id, other.mine, other.theirs, other.rooms) {
                    let (title, text) = server_api::notices::other_mode_notice(mine, theirs, other.rooms);
                    crate::reports::tell(user_id, title, text, Some(noted));
                }
            }
        }
        // Found nothing because what it would have found has hosts turning joiners away (not
        // matches under way, which are answered since JIP): the game only says it's searching,
        // so the player hears why from us.
        if sessions.is_empty() && started > 0 && !steered && detail.get("other_data").is_none() && detail.get("other_mode").is_none() {
            if let Some(noted) = crate::reports::search_under_way(user_id, started) {
                let (title, text) = server_api::notices::under_way_notice(started);
                crate::reports::tell(user_id, title, text, Some(noted));
            }
        }
        // The rooms it answered with, to follow a search to the join or refusal after it.
        detail["rooms"] = sessions.iter().take(10).map(|s| s.session_id).collect::<Vec<_>>().into();
        // And each one's estimated round trip to the searcher (with far rooms on), by room:
        // [ms, "relays"] through the relays both games reached, or [ms, "places"] from where the
        // players are. An object of short lists, as the coordinator keeps a detail (a list of
        // objects comes out empty there).
        let answered: serde_json::Map<String, serde_json::Value> = sessions
            .iter()
            .take(8)
            .filter_map(|s| estimates.iter().find(|(id, ..)| *id == s.session_id))
            .map(|(room, ms, by)| (room.to_string(), serde_json::json!([ms, by])))
            .collect();
        if !answered.is_empty() {
            detail["estimates"] = answered.into();
        }
        crate::session_events::note(crate::session_events::Who::Id(user_id), "search", detail);
        if !invitation_search {
            let n = |c: usize| u32::try_from(c).unwrap_or(u32::MAX);
            crate::search_status::searched(
                user_id,
                crate::search_status::Counts {
                    found: n(sessions.len()),
                    turned_away: n(started),
                    held_for_queue: n(held_for_queue),
                    blocked: n(avoided),
                    too_far: n(far),
                    new_match: steered,
                },
                std::time::Instant::now(),
            );
            crate::join_targets::searched(user_id, sessions.iter().map(|s| (s.session_id, s.creator_id)));
        }
        Ok(SearchSessionsResponse {
            search_results: QList(
                sessions
                    .into_iter()
                    .map(|session| GameSessionSearchResultEx {
                        game_session_search_result: GameSessionSearchResult {
                            session_key: GameSessionKey {
                                session_id: session.session_id,
                                type_id: session.session_type,
                            },
                            host_pid: session.creator_id,
                            host_urls: QList::parse_lossy(session.participants.iter().filter(|p| p.user_id == session.creator_id).flat_map(|p| p.station_urls.iter())),
                            attributes: session.attributes.parse().unwrap_or_default(),
                        },
                        participants: QList(
                            session
                                .participants
                                .into_iter()
                                .map(|participant| GameSessionParticipant {
                                    pid: participant.user_id,
                                    name: participant.name,
                                    station_urls: QList::parse_lossy(&participant.station_urls),
                                })
                                .collect(),
                        ),
                    })
                    .collect(),
            ),
        })
    }
}

/// Where a quick match search puts a room it found, first to last: a match under way (joined
/// mid-round), then the rooms still in their lobby, then a match under way that its host raised
/// past its mode's size ([`crate::game_session::past_mode_size`]: above it some players' games
/// can crash or freeze). Such a match is still found, only not ahead of the rest.
fn search_rank(under_way: bool, attributes: &str) -> u8 {
    match (under_way, crate::game_session::past_mode_size(attributes)) {
        (true, false) => 0,
        (false, _) => 1,
        (true, true) => 2,
    }
}

/// Whether a session's attributes answer a search's: every one the search names but 112
/// (the search says 1 where the room says 2: no idea what it means, and we'd like those rooms
/// found) and, with `any_data`, the game data ([`PROPERTY_DATA_VERSION`]).
fn answers(search: &HashMap<u32, u32>, session: &HashMap<u32, u32>, any_data: bool) -> bool {
    search
        .iter()
        .all(|(id, value)| *id == 112 || (any_data && *id == PROPERTY_DATA_VERSION) || session.get(id) == Some(value))
}

/// Open lobbies a search would have found but for their game data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OtherData {
    lobbies: usize,
    /// The searcher's data.
    mine: u32,
    /// What most of those lobbies have.
    theirs: u32,
}

/// The lobbies among `sessions` that answer `search` in all but their game data, if any.
fn other_data<'a>(search: &HashMap<u32, u32>, sessions: impl Iterator<Item = &'a HashMap<u32, u32>>) -> Option<OtherData> {
    let mine = *search.get(&PROPERTY_DATA_VERSION)?;
    let mut counts: HashMap<u32, usize> = HashMap::new();
    for data in sessions
        .filter(|s| answers(search, s, true))
        .filter_map(|s| s.get(&PROPERTY_DATA_VERSION))
        .filter(|data| **data != mine)
    {
        *counts.entry(*data).or_default() += 1;
    }
    let lobbies = counts.values().sum();
    let (theirs, _) = counts.into_iter().max_by_key(|(data, n)| (*n, *data == server_api::data_versions::STOCK))?;
    Some(OtherData { lobbies, mine, theirs })
}

/// Open matches a Spies vs Mercs search would have found but for their playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OtherMode {
    rooms: usize,
    /// The search's playlist (attribute 103).
    mine: u32,
    /// The playlist most of those matches are, and its game mode (attribute 102).
    theirs: u32,
    mode: u32,
}

/// The matches among `sessions` that answer `search` (a Spies vs Mercs one: its playlist set)
/// in all but their playlist, if any: of another playlist, with the same game data.
fn other_mode<'a>(search: &HashMap<u32, u32>, sessions: impl Iterator<Item = &'a HashMap<u32, u32>>) -> Option<OtherMode> {
    let mine = *search.get(&103).filter(|p| **p != 0)?;
    let mut without = search.clone();
    without.remove(&103);
    let mut counts: HashMap<(u32, u32), usize> = HashMap::new();
    for s in sessions.filter(|s| answers(&without, s, false)) {
        match (s.get(&103), s.get(&102)) {
            (Some(&theirs), Some(&mode)) if theirs != 0 && theirs != mine => *counts.entry((theirs, mode)).or_default() += 1,
            _ => {}
        }
    }
    let rooms = counts.values().sum();
    let ((theirs, mode), _) = counts.into_iter().max_by_key(|((playlist, _), n)| (*n, std::cmp::Reverse(*playlist)))?;
    Some(OtherMode { rooms, mine, theirs, mode })
}

pub fn new_protocol<T: 'static>(storage: Arc<Storage>) -> Box<dyn Protocol<T>> {
    Box::new(GameSessionExProtocolServer::new(GameSessionExProtocolServerImpl { storage }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STOCK: u32 = server_api::data_versions::STOCK;
    const MODDED: u32 = 0xc37e_d697;

    fn attrs(list: &[(u32, u32)]) -> HashMap<u32, u32> {
        list.iter().copied().collect()
    }

    /// ijsman's two PCs on na1 (2026-10-10): one modded, one not, each searching and finding
    /// nothing while the other's lobby was open.
    #[test]
    fn lobbies_hidden_by_game_data_are_counted() {
        let search = attrs(&[(106, 3_564_829), (107, MODDED), (103, 0), (112, 1)]);
        let stock = attrs(&[(106, 3_564_829), (107, STOCK), (103, 0), (112, 2)]);
        let other_mode = attrs(&[(106, 3_564_829), (107, STOCK), (103, 2_165_463_540), (112, 2)]);
        let same = attrs(&[(106, 3_564_829), (107, MODDED), (103, 0), (112, 2)]);
        assert!(answers(&search, &same, false), "112 never decides");
        assert!(!answers(&search, &stock, false) && answers(&search, &stock, true));
        assert_eq!(
            other_data(&search, [&stock, &stock, &other_mode].into_iter()),
            Some(OtherData {
                lobbies: 2,
                mine: MODDED,
                theirs: STOCK
            }),
            "only lobbies the search wants otherwise"
        );
        assert_eq!(other_data(&search, [&other_mode, &same].into_iter()), None);
        let no_data = attrs(&[(106, 3_564_829), (103, 0)]);
        assert_eq!(other_data(&no_data, [&stock].into_iter()), None, "a search without game data");
        // Several others: most of them, the unmodified game on a tie.
        let a = attrs(&[(106, 3_564_829), (107, 1), (103, 0)]);
        assert_eq!(other_data(&search, [&a, &stock].into_iter()).map(|o| (o.lobbies, o.theirs)), Some((2, STOCK)));
        assert_eq!(other_data(&search, [&a, &a, &stock].into_iter()).map(|o| o.theirs), Some(1));
    }

    /// Pa3cio's Classic searches on eu1 (2026-10-20) found nothing while Tea_bag hosted
    /// Blacklist.
    #[test]
    fn matches_of_another_playlist_are_counted() {
        const CLASSIC: u32 = 2_165_463_540;
        const BLACKLIST: u32 = 4_008_726_265;
        let search = attrs(&[(106, 3_564_829), (107, STOCK), (103, CLASSIC), (112, 1)]);
        let blacklist = attrs(&[(106, 3_564_829), (107, STOCK), (103, BLACKLIST), (102, 7), (112, 2)]);
        let modded = attrs(&[(106, 3_564_829), (107, MODDED), (103, BLACKLIST), (102, 7)]);
        let private = attrs(&[(106, 3_564_829), (107, STOCK), (103, 0), (102, 7)]);
        let classic = attrs(&[(106, 3_564_829), (107, STOCK), (103, CLASSIC), (102, 8)]);
        assert_eq!(
            other_mode(&search, [&blacklist, &blacklist, &modded, &private, &classic].into_iter()),
            Some(OtherMode {
                rooms: 2,
                mine: CLASSIC,
                theirs: BLACKLIST,
                mode: 7
            }),
            "not other game data, a private match, nor its own playlist's"
        );
        let coop_search = attrs(&[(106, 3_564_829), (107, STOCK), (103, 0)]);
        assert_eq!(other_mode(&coop_search, [&blacklist].into_iter()), None, "only a Spies vs Mercs search");
        assert_eq!(other_mode(&search, [&classic].into_iter()), None);
    }

    /// A Blacklist match (made for 8) under way first, then the lobbies, and one raised to 10
    /// under way after them: still found, each group in the order it came (nearest first).
    #[test]
    fn a_match_under_way_past_its_modes_size_comes_after_the_lobbies() {
        let at_8 = "113 => 0;3 => 8;4 => 0;102 => 7;103 => 4008726265";
        let at_10 = "113 => 0;3 => 10;4 => 0;102 => 7;103 => 4008726265";
        let unknown = "113 => 0;3 => 16;4 => 0;102 => 42";
        let found = [(1, true, at_10), (2, false, at_8), (3, true, at_8), (4, false, at_10), (5, true, unknown), (6, true, at_8)];
        let mut ranked: Vec<_> = found.iter().map(|(id, under_way, a)| (search_rank(*under_way, a), *id)).collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        assert_eq!(
            ranked.into_iter().map(|(_, id)| id).collect::<Vec<_>>(),
            vec![3, 5, 6, 2, 4, 1],
            "a lobby raised past its size keeps its place; a mode not known here has no limit"
        );
        assert_eq!(search_rank(false, at_10), search_rank(false, at_8), "only a match under way is moved");
    }
}
