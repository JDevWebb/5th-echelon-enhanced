//! This module defines and implements the gRPC services for the dedicated server,
//! including Friends, Users, Misc, UsersAdmin, and GamesAdmin services.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use quazal::rmc::types::Property;
use quazal::rmc::types::QList;
use quazal::rmc::types::StationURL;
use server_api::friends;
use server_api::friends::friends_server::Friends;
use server_api::friends::friends_server::FriendsServer;
use server_api::friends::Friend;
use server_api::games;
use server_api::games::games_admin_server::GamesAdmin;
use server_api::games::games_admin_server::GamesAdminServer;
use server_api::misc;
use server_api::misc::misc_server::Misc;
use server_api::misc::misc_server::MiscServer;
use server_api::users;
use server_api::users::users_admin_server::UsersAdmin;
use server_api::users::users_admin_server::UsersAdminServer;
use server_api::users::users_server::Users;
use server_api::users::users_server::UsersServer;
use server_api::users::User;
use slog::Logger;
use sodiumoxide::base64;
use sodiumoxide::crypto::secretbox;
use sodiumoxide::crypto::secretbox::Key;
use sodiumoxide::crypto::secretbox::Nonce;
use tonic::service::LayerExt;
use tonic::transport::Server;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use crate::config::DebugConfig;
use crate::config::FriendsMode;
use crate::federation;
use crate::storage::FriendError;
use crate::storage::FriendEventKind;
use crate::storage::GameSession;
use crate::storage::LoginError;
use crate::storage::Person;
use crate::storage::Relation;
use crate::storage::Storage;

/// The longest password a new one may be: the game hands the password over
/// in a 64-byte buffer.
pub const MAX_PASSWORD: usize = 63;

/// The session payload the game announces and reads back (bytes).
const SESSION_DATA_SIZE: usize = 496;

/// How long a sign-in token is good for. The game and the overlay sign in
/// again on their own when one runs out.
const TOKEN_LIFETIME_SECS: i64 = 30 * 24 * 60 * 60;

/// The game's diagnostic lines (Misc.ClientLog): most taken from one request, and the most
/// of one kept.
const CLIENT_LOG_LINES: usize = 50;
const CLIENT_LOG_CHARS: usize = 300;

/// `text` without control characters, cut to `max` characters.
fn printable(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect::<String>().trim().to_string()
}

/// The caller's user id, put there by [`check_token`].
fn caller<T>(request: &Request<T>) -> Result<u32, Status> {
    request
        .metadata()
        .get("user_id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| Status::unauthenticated("Not signed in"))
}

/// An internal error: the details go to the log, never to the client.
fn internal(e: impl std::fmt::Display) -> Status {
    eprintln!("API internal error: {e}");
    Status::internal("internal error")
}

/// A storage error: [`crate::storage::Busy`] says so (try again), anything
/// else is [`internal`].
fn storage_error(e: eyre::Report) -> Status {
    if e.is::<crate::storage::Busy>() {
        Status::resource_exhausted("The server is busy; try again in a moment")
    } else {
        internal(e)
    }
}

/// Refuses a request carrying a password or sign-in that came over plain
/// HTTP, when `[limits] require_tls_for_credentials` says so (see
/// `rate_limit::credentials_allowed`).
fn require_tls<T>(request: &Request<T>) -> Result<(), Status> {
    let proto = request.metadata().get("x-forwarded-proto").and_then(|v| v.to_str().ok());
    if crate::rate_limit::credentials_allowed(request.remote_addr().map(|a| a.ip()), proto) {
        Ok(())
    } else {
        Err(Status::failed_precondition(crate::rate_limit::TLS_REQUIRED))
    }
}

/// A new sign-in token for `user_id`: the id, the account's token epoch and
/// the time, sealed with the server's key.
fn issue_token(key: &Key, user_id: u32, epoch: i64) -> String {
    let plain = format!("{user_id}:{epoch}:{}", identity::now());
    let n = secretbox::gen_nonce();
    let c = secretbox::seal(plain.as_bytes(), &n, key);
    format!(
        "{}.{}",
        base64::encode(c, base64::Variant::UrlSafeNoPadding),
        base64::encode(n, base64::Variant::UrlSafeNoPadding)
    )
}

/// Whether a new account name is acceptable: 1 to 32 letters, digits, `_`,
/// `-` and `.` (what the launcher's one-click names are made of), and within the rules.
pub fn check_username(name: &str) -> Result<(), &'static str> {
    check_username_form(name)?;
    // Slurs and hate (and sexual content involving minors) aren't names, nor web addresses:
    // the chat rules' line, as names can't be masked (moderation).
    rules().check_name(name).map_err(moderation::NameRefused::says)?;
    Ok(())
}

/// [`check_username`] but the word list: what an admin's rename must meet (the admins decide
/// whether a name the list flags is one, after a player asks for a review).
pub fn check_username_form(name: &str) -> Result<(), &'static str> {
    let n = name.chars().count();
    if n == 0 || n > 32 {
        return Err("names are 1 to 32 characters");
    }
    // ASCII only: other scripts have letters that look like Latin ones ("Kiwi" with a
    // Cyrillic "і"), which would let anyone pose as someone else.
    if !name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')) {
        return Err("names can have letters A-Z, digits, _, - and . only");
    }
    // At least one letter or digit: "-" or ".." named nobody, and ".." in a path to the
    // coordinator (`/v1/names/..`) made the check across the network fail open.
    if !name.bytes().any(|c| c.is_ascii_alphanumeric()) {
        return Err("names need a letter or digit");
    }
    let key: String = identity::name_key(name).chars().filter(char::is_ascii_alphanumeric).collect();
    if RESERVED_NAMES.contains(&key.as_str()) {
        return Err("that name is reserved");
    }
    let folded = look_alikes(&key);
    if RESERVED_WITHIN.iter().any(|word| folded.contains(&look_alikes(word))) {
        return Err("names can't have admin or 5th Echelon in them");
    }
    Ok(())
}

/// `key` with digits and letters that pass for others made one ("Adm1n", "4dmin", "Admln").
fn look_alikes(key: &str) -> String {
    key.chars()
        .map(|c| match c {
            '0' => 'o',
            '1' | 'l' => 'i',
            '3' => 'e',
            '4' => 'a',
            '5' => 's',
            '7' => 't',
            c => c,
        })
        .collect()
}

/// What a player whose name breaks the rules is told, in the game and the launcher.
pub fn name_not_allowed_message(name: &str) -> String {
    format!(
        "Your name {name} breaks this network's rules (no slurs or hate). Choose another in the launcher \
         (Settings › Servers and accounts › Rename), then start the game again. A mistake? Ask for a review \
         in the launcher's Support."
    )
}

/// Names the rules flag that admins checked and allow (the word list's false positives). Always
/// allowed, with whatever the coordinator's admins add (chat.rs).
pub(crate) const ALLOWED_NAMES: &[&str] = &[
    // A player since before the rules (eu1, na1, oceania); flagged in the trial over every name.
    "bedunga",
];

/// The network's chat and name rules, the defaults until the coordinator sends its own (with the
/// words and names its admins checked).
static RULES: std::sync::RwLock<Option<moderation::Rules>> = std::sync::RwLock::new(None);

/// The chat and name rules in force here.
pub fn rules() -> moderation::Rules {
    RULES
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_else(|| moderation::Rules::new(ALLOWED_NAMES.iter().copied(), [], true))
}

/// Takes the network's chat and name rules.
pub fn set_rules(rules: moderation::Rules) {
    *RULES.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rules);
}

/// Names no player may take (compared without case or punctuation): they'd
/// look like the server or its operators speaking.
const RESERVED_NAMES: &[&str] = &[
    "admin",
    "administrator",
    "server",
    "system",
    "moderator",
    "mod",
    "operator",
    "owner",
    "support",
    "staff",
    "root",
    "tracking",
    "ubisoft",
    "5thechelon",
    "fifthechelon",
    "anonymous",
    "nobody",
];

/// Words no player's name may have anywhere in it (compared as [`RESERVED_NAMES`] are, and
/// with look-alikes): "xX_Admin_Xx" or "5thEchelon-Team" would pass for the network's own.
const RESERVED_WITHIN: &[&str] = &["admin", "5thechelon", "fifthechelon"];

fn relation_proto(r: Relation) -> friends::Relation {
    match r {
        Relation::Friend => friends::Relation::Friend,
        Relation::RequestSent => friends::Relation::RequestSent,
        Relation::RequestReceived => friends::Relation::RequestReceived,
        Relation::Blocked => friends::Relation::Blocked,
        // Nobody learns that they were blocked.
        Relation::None | Relation::BlockedBy => friends::Relation::None,
    }
}

/// How far a player's name is known to be theirs.
fn name_status(person: &Person) -> friends::NameStatus {
    match (&person.global_id, person.name_conflict, federation::enabled()) {
        (None, _, _) => friends::NameStatus::Unlinked,
        (Some(_), true, _) => friends::NameStatus::Conflict,
        (Some(_), false, true) => friends::NameStatus::Reserved,
        (Some(_), false, false) => friends::NameStatus::Linked,
    }
}

/// Refuses a signature made for a host this server doesn't go by: what
/// stops a server that claims to be this one from bringing signatures
/// players made for it.
fn signed_host(host: &str) -> Result<(), Status> {
    if federation::is_own_host(host) {
        Ok(())
    } else {
        Err(Status::invalid_argument(format!(
            "This server doesn't go by {host:?}; its operator can add the name to [public] aliases"
        )))
    }
}

/// What a player is told when the name they want is someone else's across
/// the servers sharing friends.
const NAME_HELD_ELSEWHERE: &str = "That name belongs to another player on the servers sharing friends";

fn friend_error(e: FriendError) -> Status {
    match e {
        FriendError::NotFound => Status::not_found(e.to_string()),
        FriendError::Yourself | FriendError::NoRequest => Status::invalid_argument(e.to_string()),
        FriendError::YouBlocked => Status::failed_precondition(e.to_string()),
        FriendError::TooManyRequests => Status::resource_exhausted(e.to_string()),
    }
}

/// A room's map (its attribute 101; stat_boards' game_names::map names it).
const ATTR_MAP: u32 = 101;

/// Property 113 tells a match room (0), private or public, from an ordinary lobby session (1).
///
/// Both live in the same session type, so the attribute is the only thing distinguishing
/// "the match I configured and want my friend in" from "the anteroom every client opens on
/// entering multiplayer". Whether a match is private is the storage's call
/// (`Storage::invite_only_among`): public matches share this room kind.
fn is_match_room(session: &GameSession) -> bool {
    session
        .attributes
        .parse::<QList<Property>>()
        .is_ok_and(|attributes| attributes.0.iter().any(|property| property.id == 113 && property.value == 0))
}

/// Implements the `Friends` gRPC service.
pub struct MyFriends {
    logger: Logger,
    storage: Arc<Storage>,
    debug_config: Arc<DebugConfig>,
    mode: FriendsMode,
}

impl MyFriends {
    /// The player a request names, by account id or else by name.
    async fn target(&self, request: &friends::TargetRequest) -> Result<Person, Status> {
        let person = if !request.id.is_empty() {
            self.storage.find_person_by_ubi_id(&request.id).await
        } else if !request.identity.is_empty() {
            self.storage.find_person_by_global_id(&request.identity).await
        } else {
            self.storage.find_person_by_name(&request.username).await
        };
        person
            .map_err(internal)?
            .filter(|p| !p.ubi_id.is_empty())
            .ok_or_else(|| friend_error(FriendError::NotFound))
    }

    /// `viewer`: who asks, by name: a friend's game they're in already isn't joinable for them
    /// (the launcher offered Join on a friend in the very match it was in, the gamebox 2026-11-06).
    fn player(&self, person: Person, relation: Relation, sessions: Option<&[crate::storage::LiveSession]>, viewer: Option<&str>) -> friends::Player {
        // What someone is doing (and with whom) is for their friends; in the "mutual" mode,
        // so is whether they're online.
        let friend = relation == Relation::Friend;
        let online_shown = friend || self.mode == FriendsMode::Everyone;
        let person = Person {
            is_online: person.is_online && online_shown,
            ..person
        };
        let activity = sessions
            .filter(|_| person.is_online && friend)
            .and_then(|s| crate::community_api::activity_of(&person.username, s))
            .map(|a| {
                let joinable = a.joinable && !viewer.is_some_and(|v| a.with.iter().any(|w| w.eq_ignore_ascii_case(v)));
                friends::Activity {
                    mode: a.mode.into(),
                    room: a.room.into(),
                    with: a.with,
                    map: a.map.unwrap_or_default(),
                    game_mode: a.game_mode.unwrap_or_default(),
                    joinable,
                }
            });
        let status = name_status(&person);
        let mut p = friends::Player {
            identity: person.global_id.as_deref().map(identity::short).unwrap_or_default(),
            tester: person.global_id.as_deref().is_some_and(crate::beta::wears_tag),
            id: person.ubi_id,
            username: person.username,
            is_online: person.is_online || self.debug_config.mark_all_as_online,
            relation: 0,
            activity,
            name: 0,
        };
        p.set_relation(relation_proto(relation));
        p.set_name(status);
        p
    }

    /// Runs a friend change for the caller, with its rate limit, and answers
    /// with where the two stand afterwards (or what `f` says they seem to).
    async fn change<F, Fut>(&self, request: Request<friends::TargetRequest>, what: &str, f: F) -> Result<Response<friends::ChangeResponse>, Status>
    where
        F: FnOnce(u32, Person) -> Fut,
        Fut: Future<Output = Result<Option<Relation>, Status>>,
    {
        let me = caller(&request)?;
        if !crate::rate_limit::friend_changes().check(me) {
            return Err(Status::resource_exhausted("Too many friend changes; try again in a minute"));
        }
        let other = self.target(request.get_ref()).await?;
        if other.id == me {
            return Err(friend_error(FriendError::Yourself));
        }
        info!(self.logger, "{what}: {me} -> {} ({})", other.username, other.id);
        let other_id = other.id;
        let relation = match f(me, other).await? {
            Some(seems) => seems,
            None => self.storage.relation(me, other_id).await.map_err(internal)?,
        };
        let mut resp = friends::ChangeResponse { relation: 0 };
        resp.set_relation(relation_proto(relation));
        Ok(Response::new(resp))
    }
}

impl MyFriends {
    /// A match's free seats for `me`: its public and private seats (attributes 3 and 4) less its
    /// players, and less the seats held in it for others who lost their connection (rejoin.rs).
    async fn free_seats_for(&self, room: u32, me: u32) -> Result<usize, Status> {
        let sessions = self.storage.live_sessions_async().await.map_err(internal)?;
        Ok(sessions.iter().find(|s| s.id == room).map_or(0, |s| {
            crate::match_queue::seated(room, &s.player_ids);
            let seats = [3, 4]
                .into_iter()
                .map(|a| crate::game_session::attribute_value(&s.attributes, a).unwrap_or(0))
                .fold(0u32, u32::saturating_add);
            let free = (seats as usize).saturating_sub(s.player_ids.len());
            free.saturating_sub(crate::rejoin::held_for_others(room, me, std::time::Instant::now(), &s.player_ids))
        }))
    }

    /// `me` joins the public match `target` without an invitation (JoinNow's and JoinRoom's
    /// `direct`): their game raises the accept event for `target.friend` itself, and its friend
    /// search is answered with the match (join_now.rs), checked then as the invitation would
    /// be. Their pending invitations stay as they are. `host_id` goes back in the answer.
    async fn join_directly(&self, me: u32, target: crate::join_now::Target, call: &str, host_id: String) -> Result<Response<friends::JoinNowResponse>, Status> {
        use friends::join_now_response::Status as JoinStatus;
        if !crate::join_now::ask(me, target) {
            return Err(Status::resource_exhausted("Too many players are joining at once; try again in a minute"));
        }
        let crate::join_now::Target { room, host, via, .. } = target;
        crate::session_events::note(
            crate::session_events::Who::Id(me),
            "join-request",
            serde_json::json!({ "host": host, "room": room, "via": via, "direct": true }),
        );
        match via {
            None => info!(self.logger, "{call}: {me} joins {host}'s public match {room} (no invitation: its game joins by itself)"),
            Some(via) => info!(
                self.logger,
                "{call}: {me} joins {host}'s public match {room} through {via} (no invitation: its game joins by itself)"
            ),
        }
        Ok(Response::new(friends::JoinNowResponse {
            status: JoinStatus::Ok as i32,
            host_id,
            direct: true,
            ..Default::default()
        }))
    }
}

#[tonic::async_trait]
impl Friends for MyFriends {
    /// Handles friend invitation requests.
    ///
    /// Only friends may invite in the "mutual" mode, and never across a block; a player can
    /// send 20 a minute, and have five waiting (see `add_invite_async`).
    async fn invite(&self, request: Request<friends::InviteRequest>) -> Result<Response<friends::InviteResponse>, Status> {
        let sender = caller(&request)?;
        debug!(self.logger, "Invite request: {:?} from {}", request, sender);
        if !crate::rate_limit::invites().check(sender) {
            return Err(Status::resource_exhausted("Too many invitations; try again in a minute"));
        }

        let receiver = request.into_inner().id;

        let Some(receiver_id) = self.storage.find_user_id_by_ubi_id_async(&receiver).await.map_err(internal)? else {
            return Err(Status::not_found("User not found"));
        };

        match self.storage.relation(sender, receiver_id).await.map_err(internal)? {
            Relation::Blocked => return Err(Status::permission_denied("You blocked this player")),
            // Someone who blocked the sender: it looks sent and goes nowhere (nobody learns
            // they were blocked).
            Relation::BlockedBy => return Ok(Response::new(friends::InviteResponse {})),
            Relation::Friend => {}
            _ if self.mode == FriendsMode::Mutual => return Err(Status::permission_denied("Only friends can invite each other on this server")),
            _ => {}
        }

        // Bind the invitation to the room the sender is actually in. The event the game
        // receives carries only the sender, so without this the invited client has no way to
        // learn which session it is supposed to join. If the host has no joinable session at
        // all, the invitation stays unbound and behaves as it did before room tracking.
        let host_sessions = self.storage.find_host_sessions_async(sender).await.map_err(internal)?;
        // A host who opened a private match sits in two sessions at once: the anteroom
        // every client opens on entering multiplayer (attribute 113 == 1) and the configured
        // match room itself (113 == 0). Bind the invitation to the match room, so the guest
        // ends up in the match rather than in the host's lobby.
        //
        // The client sorts both rooms by that same attribute when it answers the invitation,
        // and it gives the match room precedence - see `search_sessions_with_participants`
        // in `game_session.rs` for the full picture.
        // A member of someone else's party invites to that party (the game lets them): bound to
        // it, the join counts as by invitation, and the newcomer is in the party even when it's
        // invite-only (eu1: 9 such invitations unbound in five days). Only a participant the
        // host trusts (a friend; not someone who walked in by the party's id), only to someone
        // the host hasn't blocked (nor been blocked by), and only a party: storage checks it's
        // still one, with the member in it, whenever the invitation is used.
        let mut member_parties = Vec::new();
        if host_sessions.is_empty() {
            for party in self.storage.member_parties_async(sender).await.map_err(internal)? {
                let host = party.creator_id;
                let trusted = matches!(self.storage.relation(host, sender).await.map_err(internal)?, Relation::Friend);
                let welcome = !matches!(self.storage.relation(host, receiver_id).await.map_err(internal)?, Relation::Blocked | Relation::BlockedBy);
                if trusted && welcome {
                    member_parties.push(party);
                    break;
                }
            }
        }
        let room = host_sessions
            .iter()
            .find(|session| is_match_room(session))
            .or_else(|| host_sessions.first())
            .or_else(|| member_parties.first());

        match room {
            Some(room) if room.creator_id != sender => {
                info!(
                    self.logger,
                    "Binding invitation to party session {} of host {}, which {sender} is in", room.session_id, room.creator_id
                );
            }
            Some(room) => info!(
                self.logger,
                "Binding invitation to {} {} of host {sender}",
                if is_match_room(room) { "match room" } else { "party session" },
                room.session_id
            ),
            None => warn!(self.logger, "Host {sender} has no joinable session; invitation to {receiver_id} stays unbound"),
        }

        self.storage
            .add_invite_async(sender, receiver_id, room.map(|r| r.session_type), room.map(|r| r.session_id))
            .await
            .map_err(|e| Status::resource_exhausted(format!("Couldn't add invite: {e}")))?;

        Ok(Response::new(friends::InviteResponse {}))
    }

    /// Joins a friend's game without an invitation (the launcher's/overlay's "Join"): queues an
    /// invitation from the friend to the caller, marked as a join the caller asked for, so the
    /// caller's running game joins on its next event poll. Only a friend (or anyone, in
    /// "everyone" mode) who is in a public match, theirs or someone else's, or in a party:
    /// their own, or someone else's they're a participant of. Joined through a member, the
    /// invitation is the friend's, bound to that room, and holds as a member's invitation does
    /// (`invite_holds_sql`: in a party while its host has the friend as a friend; in a public
    /// match while the friend is in it). A friend in a private match, theirs or not, still
    /// needs a real invitation. A caller whose game starts the join itself (`direct`) gets no
    /// invitation into a public match: the server keeps the match for its friend search
    /// ([`Self::join_directly`]).
    async fn join_now(&self, request: Request<friends::JoinNowRequest>) -> Result<Response<friends::JoinNowResponse>, Status> {
        use friends::join_now_response::Status as JoinStatus;
        let me = caller(&request)?;
        if !crate::rate_limit::invites().check(me) {
            return Err(Status::resource_exhausted("Too many requests; try again in a minute"));
        }
        let reply = |status: JoinStatus, detail: &str| {
            Ok(Response::new(friends::JoinNowResponse {
                status: status as i32,
                detail: detail.to_string(),
                ..Default::default()
            }))
        };
        let friends::JoinNowRequest { id: target, direct } = request.into_inner();
        let Some(friend) = self.storage.find_user_id_by_ubi_id_async(&target).await.map_err(internal)? else {
            return reply(JoinStatus::NotFound, "That player isn't on this server.");
        };
        if friend == me {
            return Err(Status::invalid_argument("You can't join your own game."));
        }
        // Nobody learns they were blocked (as with invitations): a friend or host who blocked
        // the caller answers as if not in a game, or as a stranger does on a friends-only
        // server. Only the caller's own block is named.
        const NOT_IN_A_GAME: &str = "That player isn't in a game right now.";
        match self.storage.relation(me, friend).await.map_err(internal)? {
            Relation::Blocked => return reply(JoinStatus::NotFriends, "You've blocked this player."),
            Relation::Friend => {}
            _ if self.mode == FriendsMode::Mutual => return reply(JoinStatus::NotFriends, "Only friends can join each other on this server."),
            Relation::BlockedBy => return reply(JoinStatus::Offline, NOT_IN_A_GAME),
            _ => {}
        }
        // Where the friend is: the rooms they host, and those they're in as a member (a
        // participant, or a guest who joined from a search). A match wins over the party around
        // it, as the friend list says (`community_api::activity_of`): the anteroom of a host
        // who's in a match isn't a way in (the game finds it locked), the match is. A private
        // match (announced invite-only, or with private seats only) needs a real invitation; a
        // public one (a quick match, a public lobby) anyone may join, so it's joined directly.
        // So does a party its host's game announced invite-only: Join is for an open one.
        let host_sessions = self.storage.find_host_sessions_async(friend).await.map_err(internal)?;
        let member_sessions = self.storage.member_sessions_async(friend).await.map_err(internal)?;
        let closed = self
            .storage
            .invite_only_among_async(&host_sessions.iter().chain(&member_sessions).map(|s| s.session_id).collect::<Vec<_>>())
            .await
            .map_err(internal)?;
        let matches: Vec<&GameSession> = host_sessions.iter().chain(&member_sessions).filter(|s| is_match_room(s)).collect();
        // A private match always needs a real invitation, a friend's too: its host chose who
        // comes in.
        if matches.iter().any(|s| closed.contains(&s.session_id)) {
            return reply(JoinStatus::Private, "That player is in a private match - you need an invitation.");
        }
        const CLOSED_PARTY: &str = "That player's party is invite-only - you need an invitation.";
        // Newest first, theirs before someone else's (as each list is ordered).
        let public_match = matches.first().copied();
        // A public match: its host's invitation when the friend hosts it; else the friend's, as
        // a member of it (`invite_holds_sql`: the host's trust isn't needed, anyone may join a
        // public match), to someone its host hasn't blocked (nor been blocked by).
        // Otherwise their own party; else a party they're a participant of, joined through them
        // as a member's invitation (see the invite handler): only a member the host trusts (a
        // friend), and only to someone the host hasn't blocked (nor been blocked by). Not a
        // party they're only a guest of: a guest's invitation doesn't hold. Checked again
        // whenever the invitation is used (`invite_holds_sql`).
        let (host, session_type, room_id) = match (public_match, host_sessions.first()) {
            (Some(game), _) if game.creator_id == friend => (friend, game.session_type, game.session_id),
            (Some(game), _) => {
                let host = game.creator_id;
                if host == me {
                    return Err(Status::invalid_argument("You're already in that game: it's yours."));
                }
                match self.storage.relation(me, host).await.map_err(internal)? {
                    Relation::Blocked => return reply(JoinStatus::NotFriends, "You've blocked that game's host."),
                    Relation::BlockedBy => return reply(JoinStatus::Offline, NOT_IN_A_GAME),
                    _ => {}
                }
                (host, game.session_type, game.session_id)
            }
            (None, Some(room)) if closed.contains(&room.session_id) => return reply(JoinStatus::Private, CLOSED_PARTY),
            (None, Some(room)) => (friend, room.session_type, room.session_id),
            (None, None) if member_sessions.is_empty() => return reply(JoinStatus::Offline, NOT_IN_A_GAME),
            (None, None) => {
                // A host who blocked the caller is passed over unsaid: when that's every party
                // the friend is in, they answer as not in a game.
                let mut refusal = (
                    JoinStatus::NotFriendsWithHost,
                    "That player can't bring you in: they aren't a member the game's host trusts.",
                );
                let (mut parties, mut hidden) = (0, 0);
                let mut found = None;
                for party in self.storage.member_parties_async(friend).await.map_err(internal)? {
                    parties += 1;
                    let host = party.creator_id;
                    if host == me {
                        return Err(Status::invalid_argument("You're already in that game: it's yours."));
                    }
                    if closed.contains(&party.session_id) {
                        refusal = (JoinStatus::Private, CLOSED_PARTY);
                        continue;
                    }
                    match self.storage.relation(me, host).await.map_err(internal)? {
                        Relation::Blocked => {
                            refusal = (JoinStatus::NotFriends, "You've blocked that game's host.");
                            continue;
                        }
                        Relation::BlockedBy => {
                            hidden += 1;
                            continue;
                        }
                        _ => {}
                    }
                    if !matches!(self.storage.relation(host, friend).await.map_err(internal)?, Relation::Friend) {
                        continue;
                    }
                    found = Some((host, party.session_type, party.session_id));
                    break;
                }
                let Some(found) = found else {
                    if parties > 0 && hidden == parties {
                        return reply(JoinStatus::Offline, NOT_IN_A_GAME);
                    }
                    return reply(refusal.0, refusal.1);
                };
                found
            }
        };
        // Already in it (a party member, or a guest of the match): nothing to join.
        if self.storage.member_sessions_async(me).await.map_err(internal)?.iter().any(|s| s.session_id == room_id) {
            return Err(Status::invalid_argument("You're already in that game."));
        }
        // A match its host's game has been turning joiners away from (match_started.rs). One
        // under way takes them (JIP): they come in mid-round.
        if crate::match_started::refusing(room_id) {
            return reply(JoinStatus::Started, "That player's match isn't taking players now - try again in a moment.");
        }
        // Full at its current size (as the invitee's search finds it, `full_for_invitee`): the
        // join would only fail in the game, after a wait, with a "host has changed" or a
        // connection error (players joining 8-seat matches from the overlay, ca1, Nov 2026).
        // Said in the detail, which every client shows, under STARTED: a match not taking
        // players now.
        if let Some((members, seats)) = self.storage.room_seats_async(room_id).await.map_err(internal)?.filter(|&(m, s)| s > 0 && m >= s) {
            info!(self.logger, "JoinNow: {me} not let into {host}'s session {room_id}: it's full ({members} in {seats} seats)");
            let detail = if public_match.is_some_and(|game| game.session_id == room_id) {
                "That player's match is full - try again when a seat opens."
            } else {
                "That player's party is full - try again when a place opens."
            };
            return reply(JoinStatus::Started, detail);
        }
        let via = (host != friend).then_some(friend);
        // Into a public match, a game that starts the join itself needs no invitation (anyone
        // may join one): the room is kept for its friend search instead (join_now.rs).
        if direct && public_match.is_some() {
            let target = crate::join_now::Target {
                session_type,
                room: room_id,
                host,
                via,
                friend,
            };
            return self.join_directly(me, target, "JoinNow", String::new()).await;
        }
        // The invitation this queues is the one delivered as a requested join (its row says
        // so): another one already waiting for the caller goes out as the ordinary invitation
        // it is. A direct join asked for before goes: the game's search for this friend is to
        // find the invitation's room, not that one (join_now.rs).
        crate::join_now::forget(me);
        let invite = self.storage.add_join_request_async(host, via, me, session_type, room_id).await.map_err(|e| {
            warn!(self.logger, "JoinNow: {me} couldn't queue the join to {host}'s session {room_id}: {e}");
            Status::resource_exhausted("Couldn't queue the join: answer or let some of your waiting invitations go first.")
        })?;
        match via {
            None => info!(self.logger, "JoinNow: {me} joins {host}'s session {room_id} (invitation {invite}, requested)"),
            Some(via) => info!(self.logger, "JoinNow: {me} joins {host}'s session {room_id} through {via} (invitation {invite}, requested)"),
        }
        reply(JoinStatus::Ok, "")
    }

    /// A public match picked from the lobby browser, joined as JoinNow joins a friend's: an
    /// invitation from its host, delivered as a join the caller asked for. Anyone may join a
    /// public match (a search would have offered it), so no friendship is needed.
    async fn join_room(&self, request: Request<friends::JoinRoomRequest>) -> Result<Response<friends::JoinNowResponse>, Status> {
        use friends::join_now_response::Status as JoinStatus;
        let me = caller(&request)?;
        if !crate::rate_limit::invites().check(me) {
            return Err(Status::resource_exhausted("Too many requests; try again in a minute"));
        }
        let reply = |status: JoinStatus, detail: &str| {
            Ok(Response::new(friends::JoinNowResponse {
                status: status as i32,
                detail: detail.to_string(),
                ..Default::default()
            }))
        };
        // Gone, private, a party rather than a match, one they're in or their own, or one whose
        // host blocked them: all the same answer, so nobody learns they were blocked.
        const GONE: &str = "That match isn't open any more.";
        let friends::JoinRoomRequest { room, direct } = request.into_inner();
        let Some((host, session_type, attributes)) = self.storage.joinable_public_room_async(room, me).await.map_err(internal)? else {
            return reply(JoinStatus::NotFound, GONE);
        };
        if crate::game_session::attribute_value(&attributes, 113) != Some(0) {
            return reply(JoinStatus::NotFound, GONE);
        }
        match self.storage.relation(me, host).await.map_err(internal)? {
            Relation::Blocked => return reply(JoinStatus::NotFriends, "You've blocked that match's host."),
            Relation::BlockedBy => return reply(JoinStatus::NotFound, GONE),
            _ => {}
        }
        // Everyone else in it too, as the list and Quick match go (0.5.7): someone they blocked
        // is named; someone who blocked them is the same "gone".
        if !self.storage.with_blocked_among_async(me, &[room]).await.map_err(internal)?.is_empty() {
            return reply(JoinStatus::NotFriends, "You've blocked a player in that match.");
        }
        if !self.storage.with_blocker_among_async(me, &[room]).await.map_err(internal)?.is_empty() {
            return reply(JoinStatus::NotFound, GONE);
        }
        // Left out of the list as letting nobody in (unjoinable.rs): a pick from an older list.
        if crate::unjoinable::hidden(room) {
            return reply(JoinStatus::Started, "That match isn't letting players in now - pick another, or start a new one.");
        }
        if crate::match_started::refusing(room) {
            if crate::match_queue::of(room, me, std::time::Instant::now()).1 > 0 {
                queue_event(me, serde_json::json!({ "room": room, "host": host, "told": "refusing" }));
            }
            return reply(JoinStatus::Started, "That match isn't taking players now - pick another, or start a new one.");
        }
        // Players waiting for it (match_queue.rs) go first: only the first in line, as many as
        // it has free seats, and anyone beyond them.
        let now = std::time::Instant::now();
        // Seats held for players who lost their connection in it are theirs (rejoin.rs).
        let free = self.free_seats_for(room, me).await?;
        let (waiting, place) = crate::match_queue::of(room, me, now);
        if !crate::match_queue::let_in(room, me, free, now) {
            queue_event(
                me,
                serde_json::json!({ "room": room, "host": host, "told": "wait", "place": place, "waiting": waiting, "free": free }),
            );
            return reply(JoinStatus::Queued, "Players are waiting for this match: join its queue.");
        }
        if place > 0 {
            queue_event(
                me,
                serde_json::json!({ "room": room, "host": host, "told": "let_in", "place": place, "waiting": waiting, "free": free }),
            );
        }
        let host_id = self.storage.find_ubi_id_by_user_id_async(host).await.map_err(internal)?.unwrap_or_default();
        // Direct only with the host's account id to answer with: the game raises the accept
        // event for it, and without one no join would start (an invitation then, as before).
        if direct && !host_id.is_empty() {
            let target = crate::join_now::Target {
                session_type,
                room,
                host,
                via: None,
                friend: host,
            };
            return self.join_directly(me, target, "JoinRoom", host_id).await;
        }
        crate::join_now::forget(me);
        let invite = self.storage.add_join_request_async(host, None, me, session_type, room).await.map_err(|e| {
            warn!(self.logger, "JoinRoom: {me} couldn't queue the join to {host}'s session {room}: {e}");
            Status::resource_exhausted("Couldn't queue the join: answer or let some of your waiting invitations go first.")
        })?;
        info!(
            self.logger,
            "JoinRoom: {me} joins {host}'s public match {room} from the lobby browser (invitation {invite}, requested)"
        );
        Ok(Response::new(friends::JoinNowResponse {
            status: JoinStatus::Ok as i32,
            host_id,
            ..Default::default()
        }))
    }

    /// The caller in line for a match that can't take them yet, kept there, or out of it
    /// (match_queue.rs).
    async fn queue_room(&self, request: Request<friends::QueueRoomRequest>) -> Result<Response<friends::QueueRoomResponse>, Status> {
        use friends::queue_room_response::Status as QueueStatus;
        let me = caller(&request)?;
        if !crate::rate_limit::polls().check(me) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let friends::QueueRoomRequest { room, on } = request.into_inner();
        let reply = |status: QueueStatus, place: usize, waiting: usize, detail: &str| {
            Ok(Response::new(friends::QueueRoomResponse {
                status: status as i32,
                place: u32::try_from(place).unwrap_or(u32::MAX),
                waiting: u32::try_from(waiting).unwrap_or(u32::MAX),
                detail: detail.to_string(),
            }))
        };
        let now = std::time::Instant::now();
        if !on {
            let was = crate::match_queue::of(room, me, now).1;
            crate::match_queue::leave(room, me);
            let (waiting, _) = crate::match_queue::of(room, me, now);
            if was > 0 {
                queue_event(me, serde_json::json!({ "room": room, "left": true, "place": was, "waiting": waiting }));
            }
            return reply(QueueStatus::Ok, 0, waiting, "");
        }
        // As JoinRoom: a public match the caller may join, and nobody learns they were blocked.
        const GONE: &str = "That match isn't open any more.";
        let Some((host, _, attributes)) = self.storage.joinable_public_room_async(room, me).await.map_err(internal)? else {
            crate::match_queue::leave(room, me);
            return reply(QueueStatus::NotFound, 0, 0, GONE);
        };
        if crate::game_session::attribute_value(&attributes, 113) != Some(0)
            || matches!(self.storage.relation(me, host).await.map_err(internal)?, Relation::Blocked | Relation::BlockedBy)
        {
            crate::match_queue::leave(room, me);
            return reply(QueueStatus::NotFound, 0, 0, GONE);
        }
        // A new place only where the match can't take them now, as JoinRoom counts it: its host
        // turning joiners away, full, or its free seats held for players who lost their
        // connection in it or promised to the players already waiting. A line for a match
        // anyone can join would let a player hold its seats back from everyone else.
        let (waiting, place) = crate::match_queue::of(room, me, now);
        let mut why = None;
        if place == 0 {
            let free = self.free_seats_for(room, me).await?;
            let refusing = crate::match_started::refusing(room);
            if !refusing && free > waiting {
                return reply(QueueStatus::NotFound, 0, waiting, "That match can be joined now.");
            }
            why = Some(serde_json::json!({ "free": free, "refusing": refusing }));
        }
        match crate::match_queue::wait(room, me, now) {
            Ok((place, waiting)) => {
                // A new place (the launcher's asks to keep it aren't noted).
                if let Some(why) = why {
                    queue_event(me, serde_json::json!({ "room": room, "host": host, "place": place, "waiting": waiting, "why": why }));
                }
                reply(QueueStatus::Ok, place, waiting, "")
            }
            Err(crate::match_queue::Refused::Full) => {
                let (waiting, _) = crate::match_queue::of(room, me, now);
                queue_event(me, serde_json::json!({ "room": room, "host": host, "refused": "full", "waiting": waiting }));
                reply(QueueStatus::Full, 0, waiting, "The queue for this match is full.")
            }
        }
    }

    /// The public matches in full, for the launcher's Matches tab (lobbies.rs).
    async fn lobbies(&self, request: Request<friends::LobbiesRequest>) -> Result<Response<friends::LobbiesResponse>, Status> {
        let me = caller(&request)?;
        if !crate::rate_limit::polls().check(me) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        // Where the caller is: their game's address, else this call's (the launcher's).
        let mine = crate::metrics::address_of(me).or_else(|| client_addr(&request));
        let sessions = self.storage.live_sessions_async().await.map_err(internal)?;
        // Who's in a match is out of its line (match_queue.rs).
        for s in &sessions {
            crate::match_queue::seated(s.id, &s.player_ids);
        }
        let relations = self.storage.relations_of(me).await.map_err(internal)?;
        // Everyone on the server now, for the Matches header (before the list's closures, which
        // can't be held over an await).
        let online = self.storage.player_counts().await.map_or(0, |(online, _)| online);
        let under_way = |room: u32| crate::match_started::under_way_for(room).or_else(|| crate::match_started::started(room).then_some(std::time::Duration::ZERO));
        let ping = |other: u32| crate::far_rooms::estimate_by_relays(me, other).or_else(|| crate::far_rooms::estimate_ms(mine?, crate::metrics::address_of(other)?));
        // A room a migration moved on from, or one that lets nobody in (unjoinable.rs): left out.
        let moved_on = |room: u32| crate::game_session::host_migrated_to(room).is_some() || crate::unjoinable::hidden(room);
        let now = std::time::Instant::now();
        let queue = |room: u32| crate::match_queue::of(room, me, now);
        let held = |room: u32, members: &[u32]| crate::rejoin::held_for_others(room, me, now, members);
        let live = crate::lobbies::Live {
            under_way: &under_way,
            ping: &ping,
            moved_on: &moved_on,
            queue: &queue,
            held: &held,
            refusing: &crate::match_started::refusing,
        };
        let mut list = crate::lobbies::list(me, &sessions, &relations, &live, identity::now());
        list.online = online;
        Ok(Response::new(list))
    }

    /// The caller's quick match searches find nothing until they host a match (search_steer.rs),
    /// or find matches again when they take it back.
    async fn new_match(&self, request: Request<friends::NewMatchRequest>) -> Result<Response<friends::NewMatchResponse>, Status> {
        let me = caller(&request)?;
        if !crate::rate_limit::invites().check(me) {
            return Err(Status::resource_exhausted("Too many requests; try again in a minute"));
        }
        if !request.into_inner().on {
            crate::search_steer::done(me);
            return Ok(Response::new(friends::NewMatchResponse { seconds: 0 }));
        }
        if !crate::search_steer::new_match(me) {
            return Err(Status::resource_exhausted("Too many players asked at once; try again in a minute"));
        }
        // Nor does an invitation they haven't taken lead their search into its room, nor a
        // join they asked for.
        crate::join_now::forget(me);
        let dropped = self.storage.drop_invites_to_async(me, None).await.map_err(internal)?;
        info!(
            self.logger,
            "NewMatch: {me}'s searches find nothing until they host a match{}",
            if dropped > 0 {
                format!(" ({dropped} invitation(s) waiting for them dropped)")
            } else {
                String::new()
            }
        );
        Ok(Response::new(friends::NewMatchResponse {
            seconds: u32::try_from(crate::search_steer::FOR.as_secs()).unwrap_or(u32::MAX),
        }))
    }

    /// The game's friend list: every player in the "everyone" mode (as before friend lists
    /// existed), only friends in the "mutual" mode; never anyone blocked either way.
    async fn list(&self, request: Request<friends::ListRequest>) -> Result<Response<friends::ListResponse>, Status> {
        let me = caller(&request)?;
        debug!(self.logger, "Friendlist request from {me}");
        if !crate::rate_limit::polls().check(me) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let mut people = match self.mode {
            FriendsMode::Everyone => self.storage.everyone_for(me).await.map_err(internal)?,
            FriendsMode::Mutual => self.storage.friends_of(me).await.map_err(internal)?,
        };
        // The list always had the player themselves in it; kept, as the game has always had it.
        people.extend(self.storage.find_person(me).await.map_err(internal)?.filter(|p| !p.ubi_id.is_empty()));
        // Which session everybody is in. The game looks for a friend's session right here in
        // the friend list - it never asks separately - so an accepted invitation is dead
        // without it.
        let sessions = self.storage.list_advertised_sessions_async().await.map_err(internal)?;
        let friend_ids: std::collections::HashSet<u32> = self.storage.friends_of(me).await.map_err(internal)?.into_iter().map(|p| p.id).collect();
        let inviters: std::collections::HashSet<u32> = self.storage.pending_inviters(me).await.map_err(internal)?.into_iter().collect();
        let advertised: Vec<u32> = sessions.values().filter(|(_, invite_only, _)| *invite_only).map(|(id, _, _)| *id).collect();
        let matches: std::collections::HashSet<u32> = self.storage.matches_among_async(&advertised).await.map_err(internal)?.into_iter().collect();
        // Hosting a private match while advertising its party (the game does): in one all the same.
        // Only friends and inviters see a private session (`shared` below): only they are asked about.
        let ids: Vec<u32> = friend_ids.iter().chain(inviters.iter()).copied().collect();
        let private_hosts: std::collections::HashSet<u32> = self.storage.private_match_hosts_among_async(&ids).await.map_err(internal)?.into_iter().collect();
        let friends = people
            .into_iter()
            .map(|u| {
                let (session_id, invite_only, session_data) = sessions.get(&u.id).cloned().unwrap_or_default();
                // A private session's details only go to friends, and to whoever this player
                // invited (the game needs them to join); public ones to anyone.
                let shared = !invite_only || u.id == me || friend_ids.contains(&u.id) || inviters.contains(&u.id);
                let (session_id, session_data) = if shared { (session_id, session_data) } else { (0, Vec::new()) };
                Friend {
                    pid: u.id,
                    id: u.ubi_id,
                    username: u.username,
                    is_online: u.is_online || self.debug_config.mark_all_as_online,
                    session_id,
                    invite_only,
                    session_data,
                    private_match: invite_only && session_id != 0 && (matches.contains(&session_id) || (shared && private_hosts.contains(&u.id))),
                }
            })
            .collect();
        Ok(Response::new(friends::ListResponse { friends }))
    }

    /// Publishes the caller's current game session so their friends can join it.
    ///
    /// A `session_id` of 0 clears the advertisement; that is what the game's
    /// `UPLAY_USER_ClearGameSession` boils down to.
    async fn set_session(&self, request: Request<friends::SetSessionRequest>) -> Result<Response<friends::SetSessionResponse>, Status> {
        let user_id = caller(&request)?;
        let request = request.into_inner();
        debug!(self.logger, "SetSession request from {}: {:?}", user_id, request);
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        // The game's payload is 496 bytes, for a session its player is in: nothing else is
        // stored and handed to others.
        if !(request.session_data.is_empty() || request.session_data.len() == SESSION_DATA_SIZE) {
            return Err(Status::invalid_argument("Session data is 496 bytes"));
        }
        if request.session_id != 0 && !self.storage.is_in_session(user_id, request.session_id).await.map_err(internal)? {
            return Err(Status::permission_denied("Not a session you're in"));
        }

        self.storage
            .set_advertised_session_async(user_id, (request.session_id != 0).then_some(request.session_id), request.invite_only, &request.session_data)
            .await
            .map_err(internal)?;

        Ok(Response::new(friends::SetSessionResponse {}))
    }

    async fn relationships(&self, request: Request<friends::RelationshipsRequest>) -> Result<Response<friends::RelationshipsResponse>, Status> {
        let me = caller(&request)?;
        if !crate::rate_limit::polls().check(me) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        federation::pull_now_and_then(me);
        let sessions = self.storage.presence_async().await.map_err(internal)?.1;
        let me_person = self
            .storage
            .find_person(me)
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::unauthenticated("Unknown user"))?;
        let me_name = me_person.username.clone();
        let list =
            |people: Vec<Person>, relation: Relation| -> Vec<friends::Player> { people.into_iter().map(|p| self.player(p, relation, Some(&sessions), Some(&me_name))).collect() };
        let mut resp = friends::RelationshipsResponse {
            my_name: 0,
            my_identity: me_person.global_id.as_deref().map(identity::short).unwrap_or_default(),
            friends: list(self.storage.friends_of(me).await.map_err(internal)?, Relation::Friend),
            requests_received: list(self.storage.friend_requests(me, true).await.map_err(internal)?, Relation::RequestReceived),
            requests_sent: list(self.storage.friend_requests(me, false).await.map_err(internal)?, Relation::RequestSent),
            blocked: list(self.storage.blocked_by(me).await.map_err(internal)?, Relation::Blocked),
            mode: match self.mode {
                FriendsMode::Everyone => "everyone",
                FriendsMode::Mutual => "mutual",
            }
            .into(),
            elsewhere: federation::friends_elsewhere(me)
                .into_iter()
                .map(|e| friends::FriendElsewhere {
                    username: e.username,
                    server: e.server,
                    region: e.region,
                    host: e.host,
                })
                .collect(),
        };
        // Only the player is told their name isn't allowed.
        resp.set_my_name(if me_person.name_not_allowed {
            friends::NameStatus::NotAllowed
        } else {
            name_status(&me_person)
        });
        Ok(Response::new(resp))
    }

    async fn search(&self, request: Request<friends::SearchRequest>) -> Result<Response<friends::SearchResponse>, Status> {
        let me = caller(&request)?;
        if !crate::rate_limit::searches().check(me) {
            return Err(Status::resource_exhausted("Too many searches; try again in a minute"));
        }
        let query = request.into_inner().query;
        if query.chars().count() > 32 {
            return Err(Status::invalid_argument("Search for at most 32 characters"));
        }
        let found = self
            .storage
            .search_players(me, query.trim(), 25, self.mode == FriendsMode::Everyone)
            .await
            .map_err(internal)?;
        let sessions = self.storage.presence_async().await.map_err(internal)?.1;
        Ok(Response::new(friends::SearchResponse {
            players: found.into_iter().map(|(p, r)| self.player(p, r, Some(&sessions), None)).collect(),
        }))
    }

    async fn request(&self, request: Request<friends::TargetRequest>) -> Result<Response<friends::ChangeResponse>, Status> {
        self.change(request, "Friend request", |me, other| async move {
            let before = self.storage.relation(me, other.id).await.map_err(internal)?;
            let now = self.storage.request_friend(me, other.id).await.map_err(internal)?.map_err(friend_error)?;
            if now == Relation::Friend && before != Relation::Friend {
                federation::record_friends(&self.logger, &self.storage, me, other.id, true).await;
            }
            // A request to someone who blocked the caller looks sent, like any other.
            Ok(Some(now))
        })
        .await
    }

    async fn accept(&self, request: Request<friends::TargetRequest>) -> Result<Response<friends::ChangeResponse>, Status> {
        self.change(request, "Friend accepted", |me, other| async move {
            self.storage.accept_friend(me, other.id).await.map_err(internal)?.map_err(friend_error)?;
            federation::record_friends(&self.logger, &self.storage, me, other.id, true).await;
            Ok(None)
        })
        .await
    }

    async fn decline(&self, request: Request<friends::TargetRequest>) -> Result<Response<friends::ChangeResponse>, Status> {
        self.change(request, "Friend request declined", |me, other| async move {
            match self.storage.relation(me, other.id).await.map_err(internal)? {
                Relation::RequestReceived | Relation::RequestSent => {
                    self.storage.remove_friend(me, other.id).await.map_err(internal)?;
                    Ok(None)
                }
                _ => Err(friend_error(FriendError::NoRequest)),
            }
        })
        .await
    }

    async fn remove(&self, request: Request<friends::TargetRequest>) -> Result<Response<friends::ChangeResponse>, Status> {
        self.change(request, "Friend removed", |me, other| async move {
            if self.storage.remove_friend(me, other.id).await.map_err(internal)? {
                federation::record_friends(&self.logger, &self.storage, me, other.id, false).await;
            }
            Ok(None)
        })
        .await
    }

    async fn block(&self, request: Request<friends::TargetRequest>) -> Result<Response<friends::ChangeResponse>, Status> {
        self.change(request, "Blocked", |me, other| async move {
            self.storage.block(me, other.id).await.map_err(internal)?.map_err(friend_error)?;
            federation::record_block(&self.logger, &self.storage, me, other.id, true).await;
            Ok(None)
        })
        .await
    }

    async fn unblock(&self, request: Request<friends::TargetRequest>) -> Result<Response<friends::ChangeResponse>, Status> {
        self.change(request, "Unblocked", |me, other| async move {
            if self.storage.unblock(me, other.id).await.map_err(internal)? {
                federation::record_block(&self.logger, &self.storage, me, other.id, false).await;
            }
            Ok(None)
        })
        .await
    }

    async fn link_identity(&self, request: Request<friends::LinkIdentityRequest>) -> Result<Response<friends::LinkIdentityResponse>, Status> {
        require_tls(&request)?;
        let me = caller(&request)?;
        let request = request.into_inner();
        let person = self
            .storage
            .find_person(me)
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::unauthenticated("Unknown user"))?;
        if !identity::is_global_id(&request.global_id) {
            return Err(Status::invalid_argument("Not an identity"));
        }
        if !identity::fresh(request.time, identity::now()) {
            return Err(Status::invalid_argument("The signature's time is off; check this PC's clock"));
        }
        signed_host(&request.host)?;
        let message = identity::link_message(&request.host, &person.username, request.time);
        if !identity::verify(&request.global_id, &message, &request.signature) {
            return Err(Status::permission_denied("The signature doesn't match"));
        }
        if person.global_id.as_deref() == Some(request.global_id.as_str()) {
            return Ok(Response::new(friends::LinkIdentityResponse {}));
        }
        if person.global_id.is_some() {
            return Err(Status::already_exists("This account is linked to another identity"));
        }
        self.storage
            .link_global_id(me, &request.global_id)
            .await
            .map_err(|e| Status::already_exists(e.to_string()))?;
        info!(self.logger, "{} ({me}) linked to identity {}", person.username, identity::short(&request.global_id));
        let link = federation::Change::Link {
            global_id: request.global_id,
            username: person.username,
            host: identity::host_key(&request.host),
            time: request.time,
            signature: request.signature,
        };
        federation::linked(&self.logger, &self.storage, me, link).await;
        Ok(Response::new(friends::LinkIdentityResponse {}))
    }

    async fn unlink_identity(&self, request: Request<friends::UnlinkIdentityRequest>) -> Result<Response<friends::UnlinkIdentityResponse>, Status> {
        let me = caller(&request)?;
        if crate::rate_limit::identity_required() {
            return Err(Status::failed_precondition("Accounts on this server stay linked to their identity"));
        }
        let person = self
            .storage
            .find_person(me)
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::unauthenticated("Unknown user"))?;
        if let Some(global_id) = person.global_id {
            if self.storage.unlink_global_id(me).await.map_err(internal)? {
                info!(self.logger, "{} ({me}) unlinked from identity {}", person.username, identity::short(&global_id));
                federation::record(&self.logger, &self.storage, federation::Change::Unlink { global_id }).await;
            }
        }
        Ok(Response::new(friends::UnlinkIdentityResponse {}))
    }

    async fn rename(&self, request: Request<friends::RenameRequest>) -> Result<Response<friends::RenameResponse>, Status> {
        require_tls(&request)?;
        let me = caller(&request)?;
        if !crate::rate_limit::friend_changes().check(me) {
            return Err(Status::resource_exhausted("Too many changes; try again in a minute"));
        }
        let request = request.into_inner();
        let new_name = request.new_name.trim().to_string();
        check_username(&new_name).map_err(Status::invalid_argument)?;
        let person = self
            .storage
            .find_person(me)
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::unauthenticated("Unknown user"))?;
        if let Some(owner) = self.storage.find_person_by_name(&new_name).await.map_err(internal)? {
            if owner.id != me {
                return Err(Status::already_exists("Another player here has that name"));
            }
        }
        // Nor another account's id (renamed accounts keep theirs): one name, one player.
        if self.storage.find_person_by_ubi_id(&new_name).await.map_err(internal)?.is_some_and(|p| p.id != me) {
            return Err(Status::already_exists("Another player here has that name"));
        }
        // A linked account signs its new name; across the group it must be free or theirs.
        let link = match &person.global_id {
            Some(global_id) => {
                if !identity::fresh(request.time, identity::now()) {
                    return Err(Status::invalid_argument("The signature's time is off; check this PC's clock"));
                }
                signed_host(&request.host)?;
                if !identity::verify(global_id, &identity::link_message(&request.host, &new_name, request.time), &request.signature) {
                    return Err(Status::permission_denied("Sign the new name with the identity this account is linked to"));
                }
                match federation::claim_name(global_id, &new_name, &request.host, request.time, &request.signature).await {
                    federation::NameCheck::Taken => return Err(Status::already_exists(NAME_HELD_ELSEWHERE)),
                    federation::NameCheck::NotAllowed => return Err(Status::invalid_argument(moderation::NameRefused::Offensive.says())),
                    _ => {}
                }
                Some(federation::Change::Link {
                    global_id: global_id.clone(),
                    username: new_name.clone(),
                    host: identity::host_key(&request.host),
                    time: request.time,
                    signature: request.signature.clone(),
                })
            }
            None => {
                if federation::name_holder(&new_name).await == federation::NameCheck::Taken {
                    return Err(Status::already_exists(NAME_HELD_ELSEWHERE));
                }
                None
            }
        };
        match self.storage.rename_user(me, &new_name).await.map_err(internal)? {
            Ok(()) => {}
            Err(crate::storage::RenameError::Taken) => return Err(Status::already_exists("Another player here has that name")),
        }
        info!(self.logger, "{} ({me}) is now {new_name}", person.username);
        // The coordinator moves the link to the new name, and frees the old one.
        if let Some(link) = link {
            federation::record(&self.logger, &self.storage, link).await;
        }
        Ok(Response::new(friends::RenameResponse { username: new_name }))
    }
}

/// Authenticates a gRPC request by validating the provided authorization token.
///
/// This function extracts the token from the request metadata, decrypts it using the
/// provided key, and verifies the user ID against the storage. If successful,
/// the user ID is inserted into the request metadata for downstream services.
async fn check_token<T>(logger: &Logger, key: &Key, storage: &Arc<Storage>, mut req: Request<T>) -> Result<Request<T>, Status> {
    let token = req.metadata().get("authorization").ok_or(Status::unauthenticated("Missing authorization"))?;

    let mut parts = token.to_str().map_err(|_| Status::unauthenticated("Invalid token"))?.split('.');
    let c = parts.next().ok_or(Status::unauthenticated("Invalid token"))?;
    let n = parts.next().ok_or(Status::unauthenticated("Invalid token"))?;
    if parts.next().is_some() {
        return Err(Status::unauthenticated("Invalid token"));
    }

    let c = base64::decode(c, base64::Variant::UrlSafeNoPadding).map_err(|()| Status::unauthenticated("Invalid token"))?;
    let n = base64::decode(n, base64::Variant::UrlSafeNoPadding).map_err(|()| Status::unauthenticated("Invalid token"))?;

    let plain = secretbox::open(&c, &Nonce::from_slice(&n).ok_or(Status::unauthenticated("Invalid token"))?, key).map_err(|()| Status::unauthenticated("Invalid token"))?;

    let plain = std::str::from_utf8(&plain).map_err(|_| Status::unauthenticated("Invalid user"))?;
    // "<user id>:<epoch>:<issued>"; older tokens are refused, so their holders sign in
    // again (the game and the overlay do that on their own).
    let mut parts = plain.split(':');
    let (Some(user_id), Some(epoch), Some(issued), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(Status::unauthenticated("Token expired"));
    };
    let issued: i64 = issued.parse().map_err(|_| Status::unauthenticated("Invalid token"))?;
    let epoch: i64 = epoch.parse().map_err(|_| Status::unauthenticated("Invalid token"))?;
    if identity::now() - issued > TOKEN_LIFETIME_SECS {
        return Err(Status::unauthenticated("Token expired"));
    }
    let id: u32 = user_id.parse().map_err(|_| Status::unauthenticated("Invalid user"))?;
    // A new password (or a deleted and reused account) ends the tokens issued before; the
    // server's own accounts never have one.
    if epoch == 0 || storage.token_epoch(id).await.map_err(|_| Status::unauthenticated("Invalid token"))? != epoch {
        return Err(Status::unauthenticated("Signed out"));
    }
    if !storage.is_player_account(id).await.map_err(|_| Status::unauthenticated("Invalid token"))? {
        return Err(Status::unauthenticated("Invalid user"));
    }
    // Nothing online while a maintenance window closes the server, but for its testers (0.5.2).
    crate::maintenance::may_play(id).map_err(Status::unavailable)?;
    // A beta's test server: its testers only (0.5.7). But for linking the account to the
    // player's identity: the gate knows its testers by their identity, so a tester's account here
    // has to be linked before the gate can let it in.
    if let Err(why) = crate::beta::may_play(storage, id).await {
        if req.extensions().get::<LinkCall>().is_none() {
            return Err(Status::permission_denied(why));
        }
    }

    debug!(logger, "Looking for user {user_id}");

    let user = storage
        .find_username_by_user_id_async(user_id.parse().map_err(|_| Status::unauthenticated("Invalid user"))?)
        .await
        .map_err(|_| Status::unauthenticated("Invalid token"))?;

    let Some(user) = user else {
        return Err(Status::unauthenticated("Invalid user"));
    };

    debug!(logger, "Valid token for user {user_id}: {user}");
    // The player's launcher is talking to the server (a relay drop says whether it stopped).
    crate::clients::note_api_call(id);

    req.metadata_mut().insert("user_id", user_id.parse().map_err(|_| Status::unauthenticated("Invalid user"))?);

    Ok(req)
}

/// Implements the `Users` gRPC service.
pub struct MyUsers {
    logger: Logger,
    key: Key,
    storage: Arc<Storage>,
}

/// The client behind a request, through a trusted reverse proxy's
/// `X-Forwarded-For` (see `rate_limit::client_ip`).
fn client_addr<T>(request: &Request<T>) -> Option<std::net::IpAddr> {
    let forwarded = request.metadata().get("x-forwarded-for").and_then(|v| v.to_str().ok());
    let relayed_for = request.metadata().get(crate::relays::RELAYED_FOR).and_then(|v| v.to_str().ok());
    crate::relays::relayed_client(crate::rate_limit::client_ip(request.remote_addr().map(|a| a.ip()), forwarded), relayed_for)
}

/// A crash's release as its log gave it: a release name ("0.5.4", "0.5.5-dev"), else none.
fn crash_release(said: &str) -> Option<String> {
    let said = said.trim();
    (!said.is_empty() && said.len() <= 32 && said.starts_with(|c: char| c.is_ascii_digit()) && said.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')))
        .then(|| said.to_string())
}

#[tonic::async_trait]
impl Users for MyUsers {
    /// Handles user login requests.
    ///
    /// Authenticates the user against the storage and generates an authorization token upon successful login.
    async fn login(&self, request: Request<users::LoginRequest>) -> Result<Response<users::LoginResponse>, Status> {
        require_tls(&request)?;
        let peer = client_addr(&request);
        let request = request.into_inner();
        let username = request.username;
        let password = request.password;
        // Kept in session events and the database, and shown to admins: one line of what can
        // be read (a real client's name is never longer, nor has anything else).
        let client = moderation::clean(&request.client, 128);
        let build = request.build;
        let (hardware, vm) = (request.hardware, request.vm);
        let nat_key: Option<nat_proto::SessionKey> = request.nat_key.as_slice().try_into().ok();
        let graphics = request.graphics;
        let (files, other_files) = (request.files, request.other_files);
        let relay_pings = request.relay_pings;
        let nat_off = request.nat_off;
        // Nothing costly for what can't be an account.
        if username.chars().count() > 32 || password.len() > 128 {
            return Err(Status::unauthenticated("Invalid login"));
        }
        let attempt = crate::rate_limit::begin_login(peer, &username).map_err(|refused| {
            crate::session_events::refused(crate::session_events::Who::Name(username.clone()), refused.reason(), "api", Some(client.as_str()));
            Status::resource_exhausted(refused.message())
        })?;
        // An outdated client retrying what was refused a moment ago: the same answer, without
        // the password hash again (the password was right then, as it is now).
        if let Some(why) = crate::clients::refused_lately(&username, &client, &password) {
            crate::session_events::refused(crate::session_events::Who::Name(username.clone()), "outdated", "api", Some(client.as_str()));
            attempt.succeeded();
            // Answered after a while: an old game left running retries as soon as it's
            // answered (AAYF's 0.4.2 game, na1: 48,269 times in 40 h), and the answer won't change.
            tokio::time::sleep(crate::clients::REFUSED_AGAIN_AFTER).await;
            return Err(Status::failed_precondition(why));
        }

        let maybe_user = self.storage.login_user_async(&username, &password).await.map_err(storage_error)?;

        let user_id = maybe_user.map_err(|err| {
            attempt.failed();
            crate::metrics::failed_login();
            let who = || crate::session_events::Who::Name(username.clone());
            match &err {
                LoginError::InvalidPassword => crate::session_events::refused(who(), "wrong_password", "api", Some(client.as_str())),
                LoginError::Banned(_) => crate::session_events::refused(who(), "banned", "api", Some(client.as_str())),
                LoginError::NotFound => {}
            }
            match err {
                LoginError::InvalidPassword => Status::unauthenticated("Invalid login"),
                // The launcher needs to know a saved account is gone (to make a new one);
                // names can be looked up by anyone signed in anyway.
                LoginError::NotFound => Status::not_found("Unknown user"),
                LoginError::Banned(ban) => Status::permission_denied(crate::players::banned_message(&ban)),
            }
        })?;
        // The server's own accounts (Tracking's password is the game's, so public) never get
        // an API session.
        if !self.storage.is_player_account(user_id).await.map_err(internal)? {
            attempt.failed();
            return Err(Status::unauthenticated("Invalid login"));
        }
        attempt.succeeded();
        // A maintenance window closes the server to all but its testers (0.5.2).
        if let Err(why) = crate::maintenance::may_play(user_id) {
            crate::session_events::refused(crate::session_events::Who::Id(user_id), "maintenance", "api", Some(client.as_str()));
            return Err(Status::unavailable(why));
        }
        // A beta's test server: its testers only (0.5.7). The launcher still signs in, as the
        // token it gets works for linking the player's identity only (see `check_token`): the
        // gate knows testers by it. The game's add-on (which never links) is refused as
        // before, so it stops there: with a linking-only token its next calls were refused
        // and it signed in again every few seconds. The game's own sign-in stays closed too
        // (ticket.rs).
        if let Err(why) = crate::beta::may_play(&self.storage, user_id).await {
            if !beta_links_only(&client) {
                crate::session_events::refused(crate::session_events::Who::Id(user_id), "beta", "api", Some(client.as_str()));
                return Err(Status::permission_denied(why));
            }
            info!(self.logger, "{username} signed in to the beta's server, not a tester: linking only");
        }
        // Their PC's ids, for the coordinator (F10): a PC tied to a banned player's is banned.
        crate::hardware::note(user_id, &hardware, &vm, peer);
        if let Err(refusal) = self.admit(user_id, &username, &client, &build).await {
            if refusal.code() == tonic::Code::FailedPrecondition {
                crate::clients::refused(user_id, &username, &client, &password);
            }
            return Err(refusal);
        }

        // A name that breaks the rules keeps the game out (the launcher still signs in: it's
        // where the player chooses another).
        if client.starts_with("game/") {
            if let Some(why) = self.name_refused(user_id).await? {
                crate::session_events::refused(crate::session_events::Who::Id(user_id), "name_not_allowed", "api", Some(client.as_str()));
                return Err(Status::failed_precondition(why));
            }
        }

        info!(self.logger, "Login successful for {username}");
        crate::metrics::api_login();
        if client.starts_with("game/") {
            crate::clients::note_graphics(user_id, &graphics);
            crate::clients::note_files(user_id, &files, &other_files);
            crate::far_rooms::note_pings(user_id, relay_pings.iter().map(|p| (p.relay.as_str(), p.ms)));
            crate::nat_helper::game_nat_off(&username, nat_off);
            crate::join_targets::signed_in(user_id);
        }
        // Over TLS with the password: the game's ticket is good from this address too.
        if let Some(ip) = peer {
            crate::clients::note_api_address(user_id, ip);
        }
        self.signed_in(user_id, nat_key).await
    }

    /// Handles user registration requests.
    ///
    /// Registers a new user in the storage, handling potential conflicts like duplicate usernames or Ubisoft IDs.
    async fn register(&self, request: Request<users::RegisterRequest>) -> Result<Response<users::RegisterResponse>, Status> {
        require_tls(&request)?;
        if !crate::rate_limit::registrations().check(client_addr(&request)) {
            return Err(Status::resource_exhausted("Too many new accounts from this address; try again later"));
        }
        let request = request.into_inner();
        crate::clients::check(&request.client).map_err(Status::failed_precondition)?;
        let username = request.username.trim().to_string();
        let password = request.password;
        check_username(&username).map_err(Status::invalid_argument)?;
        if password.len() < 8 || password.len() > MAX_PASSWORD {
            return Err(Status::invalid_argument("Passwords are 8 to 63 characters (the game's limit)"));
        }
        if !crate::rate_limit::registration_open() {
            return Err(Status::permission_denied("This server doesn't take new accounts"));
        }
        // With an identity, its signature must hold before anything is made.
        let identity_link = if request.global_id.is_empty() {
            if crate::rate_limit::identity_required() {
                return Err(Status::failed_precondition(
                    "Accounts on this server are linked to a player identity; update the 5th Echelon launcher",
                ));
            }
            if federation::name_holder(&username).await == federation::NameCheck::Taken {
                return Err(Status::already_exists(NAME_HELD_ELSEWHERE));
            }
            None
        } else {
            if !identity::is_global_id(&request.global_id) || !identity::fresh(request.time, identity::now()) {
                return Err(Status::invalid_argument("Not a valid identity signature; check this PC's clock"));
            }
            signed_host(&request.host)?;
            if !identity::verify(&request.global_id, &identity::link_message(&request.host, &username, request.time), &request.signature) {
                return Err(Status::permission_denied("The identity's signature doesn't match"));
            }
            if self.storage.find_person_by_global_id(&request.global_id).await.map_err(internal)?.is_some() {
                return Err(Status::already_exists("This identity already has an account here"));
            }
            Some((request.global_id.clone(), request.time, request.signature.clone(), identity::host_key(&request.host)))
        };
        // Taken here. If the one holding it has no identity and the name is this identity's
        // across the group, that account is told to rename.
        if let Some(holder) = self.storage.find_person_by_name(&username).await.map_err(internal)? {
            if let (None, Some((global_id, time, signature, host))) = (&holder.global_id, &identity_link) {
                if federation::claim_name(global_id, &username, host, *time, signature).await == federation::NameCheck::Ours {
                    self.storage.set_name_conflict_by_id(holder.id, true).await.map_err(internal)?;
                    info!(self.logger, "{username} here has no identity, and the name is someone else's across the group: flagged");
                }
            }
            return Err(Status::already_exists("Username already taken"));
        }
        // The account id is set here, so a client can't claim someone else's: the name, unless
        // a renamed account still has it.
        let ubi_id = self.storage.free_ubi_id(&username).await.map_err(internal)?;

        let error = if let Err(err) = self.storage.register_user_async(&username, &password, Some(&ubi_id)).await {
            if err.is::<crate::storage::Busy>() {
                return Err(storage_error(err));
            }
            match err.downcast::<sqlx::Error>() {
                Ok(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => return Err(Status::already_exists("Username already taken")),
                Ok(err) => return Err(internal(err)),
                Err(err) => return Err(internal(err)),
            }
        } else {
            String::new()
        };
        info!(self.logger, "New user {username} registered");
        crate::metrics::registration();
        if let Some((global_id, time, signature, host)) = identity_link {
            let Some(person) = self.storage.find_person_by_name(&username).await.map_err(internal)? else {
                return Err(Status::internal("internal error"));
            };
            // Claimed only now the account exists: a registration that fails leaves no claim
            // behind. Held by someone else across the group: the account goes again.
            match federation::claim_name(&global_id, &username, &host, time, &signature).await {
                federation::NameCheck::Taken => {
                    self.storage.delete_user_async(person.id).await.map_err(internal)?;
                    return Err(Status::already_exists(NAME_HELD_ELSEWHERE));
                }
                federation::NameCheck::NotAllowed => {
                    self.storage.delete_user_async(person.id).await.map_err(internal)?;
                    return Err(Status::invalid_argument(moderation::NameRefused::Offensive.says()));
                }
                _ => {}
            }
            self.storage.link_global_id(person.id, &global_id).await.map_err(internal)?;
            let link = federation::Change::Link {
                global_id,
                username: username.clone(),
                host,
                time,
                signature,
            };
            federation::linked(&self.logger, &self.storage, person.id, link).await;
        }
        Ok(Response::new(users::RegisterResponse {
            error,
            user: Some(User {
                id: ubi_id,
                username,
                ips: vec![],
            }),
        }))
    }

    /// Whether a name is free for a new account, without making one: checked as
    /// [`Self::register`] would, here and across the servers sharing friends.
    async fn name_available(&self, request: Request<users::NameRequest>) -> Result<Response<users::NameAvailableResponse>, Status> {
        use users::name_available_response::Answer;
        if !crate::rate_limit::name_checks().check(client_addr(&request)) {
            return Err(Status::resource_exhausted("Too many name checks from this address; try again later"));
        }
        let name = request.into_inner().name.trim().to_string();
        let answer = |answer: Answer, reason: &str| {
            Ok(Response::new(users::NameAvailableResponse {
                answer: answer.into(),
                reason: reason.to_string(),
            }))
        };
        if let Err(why) = check_username(&name) {
            return answer(Answer::NotAllowed, &format!("{}{}", why[..1].to_uppercase(), &why[1..]));
        }
        if self.storage.find_person_by_name(&name).await.map_err(internal)?.is_some() {
            return answer(Answer::Taken, "Someone here already has that name");
        }
        if federation::name_holder(&name).await == federation::NameCheck::Taken {
            return answer(Answer::Taken, NAME_HELD_ELSEWHERE);
        }
        answer(Answer::Free, "")
    }

    /// Signs in with the identity key the account is linked to (see `identity`).
    /// Without a username: to whichever account here is linked to the identity
    /// (the launcher finding a player's account), or `NotFound` when none is.
    async fn key_login(&self, request: Request<users::KeyLoginRequest>) -> Result<Response<users::LoginResponse>, Status> {
        require_tls(&request)?;
        let peer = client_addr(&request);
        let request = request.into_inner();
        // Failures count against the account, or the identity when there's no name: as key
        // sign-ins, apart from passwords (see `rate_limit::begin_key_login`).
        let limit_key = if request.username.is_empty() {
            request.global_id.clone()
        } else {
            request.username.clone()
        };
        if request.username.chars().count() > 32 || request.global_id.len() > 64 {
            return Err(Status::resource_exhausted("Too many failed logins; try again later"));
        }
        let attempt = crate::rate_limit::begin_key_login(peer, &limit_key).map_err(|refused| Status::resource_exhausted(refused.message()))?;
        // One answer for every failure: which accounts are linked to which identity isn't
        // anyone's business.
        let refused = |_why: &str| {
            attempt.failed();
            Status::unauthenticated("Signing in with this identity didn't work")
        };
        if !identity::fresh(request.time, identity::now()) {
            return Err(Status::invalid_argument("The signature's time is off; check this PC's clock"));
        }
        signed_host(&request.host)?;
        let person = if request.username.is_empty() {
            // The signature proves the identity first: only its holder learns whether it has
            // an account here.
            let message = identity::login_message(&request.host, "", request.time, &request.new_password);
            if !identity::is_global_id(&request.global_id) || !identity::verify(&request.global_id, &message, &request.signature) {
                return Err(refused("The signature doesn't match"));
            }
            match self.storage.find_person_by_global_id(&request.global_id).await.map_err(internal)? {
                Some(person) => person,
                // Not a failed sign-in: a player new here.
                None => {
                    attempt.succeeded();
                    return Err(Status::not_found("No account here is linked to this identity"));
                }
            }
        } else {
            let person = self
                .storage
                .find_person_by_name(&request.username)
                .await
                .map_err(internal)?
                .ok_or_else(|| refused("Unknown user"))?;
            if person.global_id.as_deref() != Some(request.global_id.as_str()) {
                return Err(refused("This account isn't linked to that identity"));
            }
            let message = identity::login_message(&request.host, &person.username, request.time, &request.new_password);
            if !identity::verify(&request.global_id, &message, &request.signature) {
                return Err(refused("The signature doesn't match"));
            }
            person
        };
        if !self.storage.is_player_account(person.id).await.map_err(internal)? {
            return Err(refused("Not a player's account"));
        }
        // Before anything changes: a banned account's key changes nothing either (not its
        // password, nor where it last signed in from).
        if let Some(ban) = self.storage.active_ban(person.id).await.map_err(internal)? {
            return Err(Status::permission_denied(crate::players::banned_message(&ban)));
        }
        // Before the password changes: an outdated launcher changes nothing.
        crate::hardware::note(person.id, &request.hardware, &request.vm, peer);
        self.admit(person.id, &person.username, &moderation::clean(&request.client, 128), &request.build).await?;
        if !self.storage.use_key_login(person.id, request.time).await.map_err(internal)? {
            return Err(refused("That signature was already used"));
        }
        if !request.new_password.is_empty() {
            if request.new_password.len() < 8 || request.new_password.len() > MAX_PASSWORD {
                return Err(Status::invalid_argument("Passwords are 8 to 63 characters (the game's limit)"));
            }
            self.storage.set_password(person.id, &request.new_password).await.map_err(storage_error)?;
            info!(self.logger, "{} set a new password with their identity key", person.username);
        }
        attempt.succeeded();
        info!(self.logger, "Key login successful for {}", person.username);
        crate::metrics::api_login();
        if let Some(ip) = peer {
            crate::clients::note_api_address(person.id, ip);
        }
        self.signed_in(person.id, None).await
    }
}

impl MyUsers {
    /// Lets `client` finish signing in to the account (whose password or key it proved), or
    /// refuses an outdated one. Either way it's noted: the game's own sign-in is let through
    /// only after the current game client's (a launcher's doesn't vouch for it: see
    /// [`crate::clients`]).
    async fn admit(&self, user_id: u32, username: &str, client: &str, build: &str) -> Result<(), Status> {
        let verdict = crate::clients::check(client);
        // Its build, before the sign-in is noted: a current client's sign-in lets the game in
        // for a day, so a build the network refuses must count as refused here, as an outdated
        // client does (from the security review: noted first, a refused build still let the
        // game in).
        let refused_build = match verdict {
            Ok(()) => self.check_build(user_id, username, client, build).await.err(),
            Err(_) => None,
        };
        let admitted = verdict.is_ok() && refused_build.is_none();
        self.storage.note_client_sign_in(user_id, client, admitted).await.map_err(internal)?;
        if admitted && crate::clients::vouches_for_game(client) {
            crate::clients::admitted(user_id);
        }
        if let Some(refusal) = refused_build {
            return Err(refusal);
        }
        verdict.map_err(|why| {
            if crate::clients::worth_saying(username) {
                warn!(self.logger, "Refused {username}'s outdated client {client:?} (said once an hour; Sessions counts them all)");
            }
            crate::session_events::refused(crate::session_events::Who::Id(user_id), "outdated", "api", Some(client));
            let why = if client.starts_with("game/") {
                crate::clients::started_without_launcher(user_id, why)
            } else {
                why
            };
            Status::failed_precondition(why)
        })
    }

    /// Whether `client`'s build is one the network takes (clients::judge): a signed release's,
    /// or any for an identity the admins allowed. Reported (Sessions, the log once an hour per
    /// build) when it isn't; refused too when the network enforces it.
    async fn check_build(&self, user_id: u32, username: &str, client: &str, build: &str) -> Result<(), Status> {
        let identity = self.storage.find_person(user_id).await.map_err(internal)?.and_then(|p| p.global_id);
        // A release candidate's game (BP21): its files are checked at the game's sign-in.
        if client.starts_with("game/") {
            crate::clients::note_rc(user_id, crate::clients::is_rc_build(build));
        }
        let crate::clients::Verdict::Unverified { why, enforced } = crate::clients::judge(build, identity.as_deref()) else {
            return Ok(());
        };
        if crate::clients::is_rc_build(build) {
            return Err(Status::failed_precondition(
                "This is a 5th Echelon release candidate, for its testers only. Turn off beta mode in the launcher (Settings › Beta testing) to play with the release.",
            ));
        }
        let short: String = build.chars().take(16).collect();
        if crate::clients::worth_saying(&format!("build/{user_id}/{short}")) {
            warn!(
                self.logger,
                "{username}'s {client:?} isn't one of the project's releases ({why}{}){} (said once an hour)",
                if short.is_empty() { String::new() } else { format!(", build {short}…") },
                if enforced { "; refused" } else { "" }
            );
            crate::session_events::note(
                crate::session_events::Who::Id(user_id),
                "client_unverified",
                serde_json::json!({ "client": client, "build": short, "why": why, "refused": enforced }),
            );
        }
        if enforced {
            return Err(Status::failed_precondition(
                "This network takes only the project's own releases of the launcher and the game add-on. \
                 Download the launcher again from https://github.com/JDevWebb/5th-echelon-enhanced/releases \
                 (developers: ask the network's admins to allow your identity).",
            ));
        }
        Ok(())
    }

    /// Why the game may not sign in as `user_id`: their name breaks the network's rules
    /// (flagged at start or by an admin's "Ask to rename"), until they rename.
    async fn name_refused(&self, user_id: u32) -> Result<Option<String>, Status> {
        let person = self.storage.find_person(user_id).await.map_err(internal)?;
        Ok(person.filter(|p| p.name_not_allowed).map(|p| name_not_allowed_message(&p.username)))
    }

    /// The answer to a successful sign-in: a token, and who they are (the
    /// account id the game should use).
    /// `nat_key`: the game's session key, which its NAT ticket and relay pass then name.
    async fn signed_in(&self, user_id: u32, nat_key: Option<nat_proto::SessionKey>) -> Result<Response<users::LoginResponse>, Status> {
        // Every way in ends here: a password, or the identity key.
        if let Some(ban) = self.storage.active_ban(user_id).await.map_err(internal)? {
            return Err(Status::permission_denied(crate::players::banned_message(&ban)));
        }
        let person = self.storage.find_person(user_id).await.map_err(internal)?;
        let epoch = self.storage.token_epoch(user_id).await.map_err(internal)?;
        let nat_ticket = person
            .as_ref()
            .and_then(|p| crate::nat_helper::ticket_for(&p.username, nat_key.as_ref()))
            .map(Vec::from)
            .unwrap_or_default();
        let relay_pass = person.as_ref().and_then(|p| crate::relay_pass::issue(&p.username, nat_key.as_ref())).unwrap_or_default();
        Ok(Response::new(users::LoginResponse {
            nat_ticket,
            relay_pass,
            sign_in_stalled: crate::session_events::sign_in_stalled_recently(user_id),
            error: String::new(),
            token: issue_token(&self.key, user_id, epoch),
            user: person.map(|p| User {
                id: p.ubi_id,
                username: p.username,
                ips: vec![],
            }),
        }))
    }
}

/// Implements the `Misc` gRPC service.
pub struct MyMisc {
    logger: Logger,
    storage: Arc<Storage>,
    debug_config: Arc<DebugConfig>,
}

/// The match room `user` is in now (hosting or a member), if any: a room whose attribute 113
/// is 0 (as session_events tells them).
async fn match_room_now(storage: &Storage, user: u32) -> Option<u32> {
    let mut rooms = storage.find_host_sessions_async(user).await.ok()?;
    rooms.extend(storage.member_sessions_async(user).await.ok()?);
    rooms
        .into_iter()
        .find(|g| crate::game_session::attribute_value(&g.attributes, 113) == Some(0))
        .map(|g| g.session_id)
}

#[tonic::async_trait]
impl Misc for MyMisc {
    /// Handles event requests, primarily for retrieving pending friend invites.
    async fn event(&self, request: Request<misc::EventRequest>) -> Result<Response<misc::EventResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        // Only a game that shows notices takes them (and so counts them as told), and only
        // in an answer that's going out: taken earlier, one lost to an error below would count
        // as told.
        let wants_notices = request.get_ref().notices;
        let notice = || {
            wants_notices
                .then(|| crate::reports::take_notice(user_id))
                .flatten()
                .map(|(title, text)| misc::Notice { title, text })
        };

        // The mode's size for the match the player is in, for the overlay's warning; nothing
        // when it can't be read (a warning, not worth failing the poll for).
        let rooms = self.storage.rooms_with_players_of_async(user_id).await.unwrap_or_default();
        let match_size = rooms.iter().find_map(|(_, a, _)| crate::game_session::mode_size(a)).unwrap_or(0);
        // R3: a match room with more players than its mode was made for (a host raised it past
        // its size): the player is told once, and still plays.
        if let Some((room, size, players)) = rooms
            .iter()
            .find_map(|(room, a, n)| crate::game_session::mode_size(a).filter(|s| n > s).map(|s| (*room, s, *n)))
        {
            crate::oversized::seen(user_id, room, size, players);
        }

        let Some(invite) = self.storage.take_invite_async(user_id).await.map_err(|e| {
            error!(self.logger, "Error getting latest invite for user: {e}");
            Status::internal("internal error")
        })?
        else {
            // No invitation: a friend request or an accepted one, if any.
            let friend = self.storage.take_friend_event(user_id).await.map_err(internal)?.map(|(kind, from)| {
                let mut event = misc::FriendEvent {
                    kind: 0,
                    from: Some(User {
                        id: from.ubi_id,
                        username: from.username,
                        ips: vec![],
                    }),
                };
                event.set_kind(match kind {
                    FriendEventKind::Request => misc::friend_event::Kind::Request,
                    FriendEventKind::Accepted => misc::friend_event::Kind::Accepted,
                });
                event
            });
            return Ok(Response::new(misc::EventResponse {
                invite: None,
                friend,
                support_unread: crate::support::unread(user_id),
                notice: notice(),
                match_size,
            }));
        };

        let Some(sender) = self.storage.find_user_by_id_async(invite.sender).await.map_err(|e| {
            error!(self.logger, "Error getting ubi id for user: {e}");
            Status::internal("internal error")
        })?
        else {
            return Err(Status::not_found(""));
        };

        // Worth a line of its own: if the room is missing here, the invited client will search
        // for a session the server cannot name, and the join fails for that reason alone.
        match (invite.session_type, invite.session_id) {
            (Some(session_type), Some(session_id)) => info!(
                self.logger,
                "Delivering invitation from {} to {}, bound to session {session_id} (type {session_type})", invite.sender, invite.receiver
            ),
            _ => warn!(
                self.logger,
                "Delivering UNBOUND invitation from {} to {} - the receiver will not find a room to join", invite.sender, invite.receiver
            ),
        }
        crate::session_events::note(
            crate::session_events::Who::Id(invite.receiver),
            "invite_delivered",
            serde_json::json!({ "from": invite.sender, "room": invite.session_id, "requested": invite.join_request }),
        );

        Ok(Response::new(misc::EventResponse {
            support_unread: crate::support::unread(user_id),
            invite: Some(misc::InviteEvent {
                id: invite.id,
                sender: Some(User {
                    id: sender.ubi_id,
                    username: sender.username,
                    ips: vec![],
                }),
                force_join: self.debug_config.force_joins,
                // The invitation a launcher/overlay "join a friend" (JoinNow) queued: a join the
                // player asked for (the game takes it without a click only if it asked for it
                // itself); any other waiting invitation isn't.
                requested: (invite.join_request || crate::escorts::is_return_invite(invite.id)) && invite.session_id.is_some(),
            }),
            friend: None,
            notice: notice(),
            match_size,
        }))
    }

    /// Handles P2P testing requests.
    ///
    /// Attempts to establish a UDP connection with the client and exchanges a challenge.
    /// What the server saw of the player's last game session, for the launcher to decide
    /// whether to ask how it went.
    async fn session_summary(&self, request: Request<misc::SessionSummaryRequest>) -> Result<Response<misc::SessionSummaryResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::game_requests().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let storage = Arc::clone(&self.storage);
        let summary = tokio::task::spawn_blocking(move || crate::reports::summary(&storage, user_id))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        let (mismatch_host, mismatch_mine, mismatch_theirs) = summary.mismatch_shown();
        let (other_data_mine, other_data_theirs) = summary.search_mismatch_shown();
        Ok(Response::new(misc::SessionSummaryResponse {
            started: summary.started,
            ended: summary.ended,
            failed_joins: summary.failed_joins,
            version_mismatches: summary.version_mismatches,
            relayed: summary.relayed,
            matches: summary.matches,
            json: summary.json.to_string(),
            mismatch_host,
            mismatch_mine,
            mismatch_theirs,
            searches_other_data: summary.searches_other_data,
            other_data_mine,
            other_data_theirs,
            joins_explained: summary.joins_explained,
            mismatches_explained: summary.mismatches_explained,
            searches_explained: summary.searches_explained,
        }))
    }

    /// The game's warnings, errors and network events (redacted on the player's PC), kept
    /// as session events (`client_log`) for the admin UI: at most [`CLIENT_LOG_LINES`] a
    /// request and the player's budget a minute (rate_limit.rs); the rest are counted.
    async fn client_log(&self, request: Request<misc::ClientLogRequest>) -> Result<Response<misc::ClientLogResponse>, Status> {
        let user_id = caller(&request)?;
        let request = request.into_inner();
        // Whether the player agreed to send the whole log when something goes wrong.
        let name = if request.full_logs {
            self.storage.find_username_by_user_id_async(user_id).await.ok().flatten()
        } else {
            None
        };
        crate::full_logs::diagnostics(user_id, name.as_deref(), request.full_logs);
        let mut kept = 0u32;
        let mut over = request.dropped;
        for line in request.lines.iter().take(CLIENT_LOG_LINES) {
            if !crate::rate_limit::client_log_lines().check(user_id) {
                over = over.saturating_add(1);
                continue;
            }
            let level = match line.level.as_str() {
                "ERROR" => "error",
                "WARN" => "warn",
                _ => "info",
            };
            crate::session_events::note(
                crate::session_events::Who::Id(user_id),
                "client_log",
                serde_json::json!({
                    "level": level,
                    "target": printable(&line.target, 60),
                    // Not the PC's time: the same line again soon is then one event, counted.
                    "message": printable(&line.message, CLIENT_LOG_CHARS),
                }),
            );
            kept += 1;
        }
        over = over.saturating_add(u32::try_from(request.lines.len().saturating_sub(CLIENT_LOG_LINES)).unwrap_or(u32::MAX));
        if over > 0 {
            crate::session_events::note(
                crate::session_events::Who::Id(user_id),
                "client_log",
                serde_json::json!({ "level": "info", "target": "", "message": "some lines were left out (too many at once)" }),
            );
        }
        let (send_log_since, send_log_problem) = crate::full_logs::ask(user_id).map_or((0, String::new()), |(since, problem)| (since, problem.to_string()));
        Ok(Response::new(misc::ClientLogResponse {
            kept,
            send_log_since,
            send_log_problem,
        }))
    }

    /// The player's game is closing normally (0.4.5 games, as they quit; they send no goodbye
    /// on the game connection): its connection going in the next couple of minutes is the
    /// quit, not a drop or a restart, and asks for no log (session_events::closing).
    /// The host's game says whether its match is under way (0.5.0 plan M2): the match rooms it
    /// hosts are left out of searches, the friend list's Join and JoinNow while it is.
    async fn join_never_got_in(&self, request: Request<misc::JoinNeverGotInRequest>) -> Result<Response<misc::JoinNeverGotInResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::game_requests().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let storage = Arc::clone(&self.storage);
        let logger = self.logger.clone();
        tokio::task::spawn_blocking(move || crate::game_session::join_never_got_in(&storage, &logger, user_id))
            .await
            .map_err(internal)?;
        Ok(Response::new(misc::JoinNeverGotInResponse {}))
    }

    async fn unreachable_peers(&self, request: Request<misc::UnreachablePeersRequest>) -> Result<Response<misc::UnreachablePeersResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::game_requests().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let peers: Vec<crate::unreachable::Peer> = request
            .into_inner()
            .peers
            .into_iter()
            .take(crate::unreachable::MAX_PEERS)
            .map(|p| crate::unreachable::Peer {
                ip: p.ip,
                port: p.port,
                local_ip: p.local_ip,
                local_port: p.local_port,
                rvcid: p.rvcid,
            })
            .collect();
        let storage = Arc::clone(&self.storage);
        let logger = self.logger.clone();
        tokio::task::spawn_blocking(move || crate::unreachable::reported(&storage, &logger, user_id, &peers))
            .await
            .map_err(internal)?;
        Ok(Response::new(misc::UnreachablePeersResponse {}))
    }

    async fn match_state(&self, request: Request<misc::MatchStateRequest>) -> Result<Response<misc::MatchStateResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let r = request.into_inner();
        let hosted: Vec<_> = self
            .storage
            .find_host_sessions_async(user_id)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|s| is_match_room(s))
            .collect();
        let rooms: Vec<u32> = hosted.iter().map(|s| s.session_id).collect();
        // The match's game mode (attribute 102), for R2's menu ranges.
        let game_mode = hosted.iter().find_map(|s| crate::game_session::attribute_value(&s.attributes, 102));
        crate::match_started::host_says(&rooms, r.under_way);
        // Its state, settings and sides, for the launcher's Matches tab.
        crate::lobbies::said(&rooms, &r.state, &r.settings, &r.team);
        // Each change, for the Sessions page (and to check the game's state against joins).
        static LAST: std::sync::LazyLock<std::sync::Mutex<HashMap<u32, String>>> = std::sync::LazyLock::new(Default::default);
        let state = printable(&r.state, 40);
        let changed = {
            let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.len() >= 50_000 {
                last.clear();
            }
            last.insert(user_id, state.clone()).as_deref() != Some(state.as_str())
        };
        if changed {
            info!(
                self.logger,
                "User {user_id}'s match: {state} ({}), rooms {rooms:?}",
                if r.under_way { "under way" } else { "joinable" }
            );
            crate::session_events::note(
                crate::session_events::Who::Id(user_id),
                "match_state",
                serde_json::json!({ "state": state, "under_way": r.under_way, "rooms": rooms }),
            );
        }
        // The add-on's fair-play heartbeat stopped while its match is under way (0.5.2's H).
        let silent = crate::fair_play_beats::beats().match_said(user_id, r.under_way, std::time::Instant::now());
        if let Some(silent) = silent {
            warn!(self.logger, "Fair play: {user_id}'s add-on stopped its heartbeat in a match ({} s)", silent.as_secs());
            crate::session_events::note(
                crate::session_events::Who::Id(user_id),
                "fair_play",
                serde_json::json!({
                    "check": "heartbeat",
                    "detail": format!("the add-on's checks stopped reporting during a match under way ({} min so far): switched off, or their thread stopped", silent.as_secs() / 60),
                    "value": silent.as_secs(),
                    "wine": false,
                }),
            );
        }
        // The weapon archetypes' hashes (W1): a host's kept, a guest's compared with its host's.
        if !r.weapons.is_empty() {
            if !rooms.is_empty() {
                crate::weapon_check::weapons().host_said(user_id, &r.weapons);
            } else if let Ok(Some(host)) = self.storage.match_host_of_async(user_id).await {
                let noted = crate::weapon_check::weapons().guest_said(user_id, host, &r.weapons);
                if let Some(detail) = noted {
                    warn!(
                        self.logger,
                        "Fair play: {user_id}'s game has other weapon stats than its host {host}'s: {}", detail["detail"]
                    );
                    crate::session_events::note(crate::session_events::Who::Id(user_id), "fair_play", detail);
                }
            }
        }
        // A guest's: their game's rules against their host's (R4, consensus).
        if rooms.is_empty() && !r.settings.is_empty() {
            if let Ok(Some(host)) = self.storage.match_host_of_async(user_id).await {
                if let Some(detail) = crate::round_settings::guest_said(user_id, host, r.under_way, &r.settings) {
                    warn!(self.logger, "Fair play: {user_id}'s game reads other rules than its host {host}'s: {}", detail["detail"]);
                    crate::session_events::note(crate::session_events::Who::Id(user_id), "fair_play", detail);
                }
            }
        }
        // The round's settings (F4): noted as a round starts, and any change while it runs.
        if !rooms.is_empty() {
            if let Some(detail) = crate::round_settings::said(user_id, r.under_way, &r.settings) {
                let mut detail = detail;
                detail["rooms"] = serde_json::json!(rooms);
                crate::session_events::note(crate::session_events::Who::Id(user_id), "round_settings", detail);
                // R2: rules no menu of the game offers for this mode (noted with each round's
                // rules: as it starts, and as they change).
                let outside = game_mode.map(|m| crate::round_settings::outside_menu(m, &r.settings)).unwrap_or_default();
                if !outside.is_empty() {
                    warn!(self.logger, "Fair play: {user_id} hosts with rules no menu offers: {}", outside.join(", "));
                    crate::session_events::note(
                        crate::session_events::Who::Id(user_id),
                        "fair_play",
                        serde_json::json!({
                            "check": "rules",
                            "detail": format!("their match's rules aren't any the game's menus offer: {}", outside.join(", ")),
                            "value": outside.len(),
                            "wine": false,
                        }),
                    );
                }
            }
        }
        // A round just ended: its result, as this player's game has it (0.5.6's RP5). The host's
        // is the match's word; a guest's is kept to compare.
        if !r.round_result.is_empty() {
            let room = match rooms.first() {
                Some(room) => Some(*room),
                None => self
                    .storage
                    .rooms_with_players_of_async(user_id)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .find(|(_, a, _)| crate::game_session::attribute_value(a, crate::game_session::PROPERTY_ROOM_KIND) == Some(0))
                    .map(|(room, ..)| room),
            };
            if let Some(room) = room {
                crate::session_events::note(
                    crate::session_events::Who::Id(user_id),
                    "round_result",
                    round_result(room, !rooms.is_empty(), &r.round_result),
                );
            }
        }
        // N2: the XP their game's profile says (the rank shown comes from it), once a day a player,
        // for comparing with what their stats imply (0.5.6: gathered first).
        if r.xp > 0 && crate::profile_xp::first_today(user_id, identity::now()) {
            crate::session_events::note(crate::session_events::Who::Id(user_id), "profile", serde_json::json!({ "xp": r.xp }));
        }
        // Its player's number in the session, and everyone's in its room back (peer_names.rs).
        crate::peer_names::said(user_id, r.peer);
        let mut rooms = self.storage.find_host_sessions_async(user_id).await.map_err(internal)?;
        rooms.extend(self.storage.member_sessions_async(user_id).await.map_err(internal)?);
        rooms.retain(is_match_room);
        // Its map's name, for its recordings (the game's own level name isn't readable).
        let map = rooms
            .iter()
            .find_map(|s| crate::game_session::attribute_value(&s.attributes, ATTR_MAP))
            .and_then(stat_boards::game_names::map)
            .unwrap_or_default()
            .to_string();
        let peers = if r.peer == 0 || rooms.is_empty() {
            Vec::new()
        } else {
            let rooms = self
                .storage
                .with_participants_async(rooms, crate::storage::UrlsFor::AllBut(user_id))
                .await
                .map_err(internal)?;
            let mut players: Vec<(u32, String)> = rooms.iter().flat_map(|s| s.participants.iter().map(|p| (p.user_id, p.name.clone()))).collect();
            players.sort();
            players.dedup();
            crate::peer_names::of(&players)
        };
        Ok(Response::new(misc::MatchStateResponse {
            peers: peers.into_iter().map(|(peer, name)| misc::PeerName { peer, name }).collect(),
            map,
        }))
    }

    async fn closing(&self, request: Request<misc::ClosingRequest>) -> Result<Response<misc::ClosingResponse>, Status> {
        let user_id = caller(&request)?;
        let name = self.storage.find_username_by_user_id_async(user_id).await.ok().flatten();
        info!(self.logger, "User {user_id}'s game is closing (a normal quit)");
        crate::session_events::closing(user_id, name.as_deref());
        Ok(Response::new(misc::ClosingResponse {}))
    }

    /// A player's feedback, with their logs if they agreed: queued for the coordinator with
    /// this server's side added (reports.rs).
    async fn report(&self, request: Request<misc::ReportRequest>) -> Result<Response<misc::ReportResponse>, Status> {
        let user_id = caller(&request)?;
        let peer = client_addr(&request);
        let r = request.into_inner();
        // What it carried, to say so if it's refused.
        let (files, bytes) = (r.files.len(), r.files.iter().map(|f| f.gzip.len()).sum::<usize>());
        // The game's log the server asked for (full_logs.rs): only then, and not counted
        // with the player's own reports.
        let auto = r.triggers.iter().any(|t| t == "auto");
        let asked = auto.then(|| crate::full_logs::answered(user_id)).flatten();
        if auto && asked.is_none() {
            return Err(Status::failed_precondition("The server didn't ask for this game's log"));
        }
        // The game's log the launcher sends by itself each time the game closes while the
        // player tries beta features (they agreed to it there): filed with the logs the server
        // asks for (`auto`, the coordinator's Automatic), limited a day of its own.
        let beta = !auto && r.triggers.iter().any(|t| t == "beta");
        if beta && !crate::reports::beta_log_allowed(user_id) {
            return Err(Status::resource_exhausted("Enough beta logs for today; thanks, they're with the admins"));
        }
        let mut triggers = r.triggers;
        if beta {
            triggers.insert(0, "auto".to_string());
        }
        let incoming = crate::reports::Incoming {
            rating: r.rating,
            problems: r.problems,
            comment: r.comment,
            triggers,
            client: r.client.into_iter().collect(),
            files: r.files.into_iter().map(|f| (f.name, f.gzip, f.size)).collect(),
        };
        match crate::reports::accept(&self.storage, user_id, peer, incoming, auto || beta).await.map_err(internal)? {
            Ok(id) => {
                info!(self.logger, "Report {id} from {user_id}, for the coordinator");
                let asked = asked.or(beta.then_some("beta"));
                if let Some(problem) = asked {
                    crate::session_events::note(
                        crate::session_events::Who::Id(user_id),
                        "log_sent",
                        serde_json::json!({ "report": id, "problem": problem, "files": files, "bytes": bytes }),
                    );
                }
                crate::federation::report_queued();
                Ok(Response::new(misc::ReportResponse { id }))
            }
            Err(refused) => {
                // The player sees why; the admins see it here and on the Sessions page.
                let (reason, why, status) = match refused {
                    crate::reports::Refused::TooMany => (
                        "too_many",
                        "too many reports today",
                        Status::resource_exhausted("You've sent a few reports today already; thanks, they're with the admins"),
                    ),
                    crate::reports::Refused::Invalid(why) => ("invalid", why, Status::invalid_argument(why)),
                };
                warn!(self.logger, "Refused a report from {user_id}: {why} ({files} files, {} KB)", bytes / 1024);
                crate::session_events::note(
                    crate::session_events::Who::Id(user_id),
                    "report_refused",
                    serde_json::json!({ "reason": reason, "why": why, "files": files, "bytes": bytes }),
                );
                Err(status)
            }
        }
    }

    /// What a tester's game saw of the others moving (F9 witness reports, research): the
    /// counts as a `witness` event on them, and each player they shared a room with lately seen
    /// well over the game's speed for [`WITNESS_OVER`] s or more, by two witnesses or more in
    /// the room (speed_witness.rs), as a `witnessed` event on that player, naming the witness
    /// (the Sessions page counts independent witnesses).
    async fn witness(&self, request: Request<misc::WitnessRequest>) -> Result<Response<misc::WitnessResponse>, Status> {
        const WITNESS_OVER: u32 = 3;
        // A report covers a minute: more over seconds than that aren't a game's.
        const MOST_OVER: u32 = 60;
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        // Every player reports (all are its testers: the user, 2026-10-31). The coordinator
        // counts a witness by their PC and network as well (its player_hardware), so many
        // accounts on one connection, or one PC behind many, are one witness on the Sessions
        // page; the event names only the witness's account.

        // One report a minute a witness, and each player they saw once in it.
        static LAST: std::sync::LazyLock<std::sync::Mutex<HashMap<u32, std::time::Instant>>> = std::sync::LazyLock::new(Default::default);
        {
            let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.get(&user_id).is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(50)) {
                return Err(Status::resource_exhausted("One witness report a minute"));
            }
            if last.len() >= 10_000 {
                last.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(60));
            }
            last.insert(user_id, std::time::Instant::now());
        }
        let mut r = request.into_inner();
        r.seen
            .retain(|s| s.max_speed.is_finite() && s.max_speed >= 0.0 && s.ground_speed.is_finite() && s.ground_speed > 0.0 && s.over_seconds <= MOST_OVER);
        let mut names = std::collections::HashSet::new();
        r.seen.retain(|s| names.insert(s.name.to_lowercase()));
        // Refreshed first, then only players they shared a room with lately.
        let _ = crate::player_reports::players(&self.storage, user_id).await.map_err(internal)?;
        let known = crate::player_reports::recent(user_id);
        let mut over = Vec::new();
        for seen in r.seen.iter().take(32) {
            let Some((id, name, room)) = known.iter().find(|(_, n, _)| n.eq_ignore_ascii_case(&seen.name)) else {
                continue;
            };
            // TK4: three teamkills or more in this match, as this witness's game saw them (0.5.6).
            if seen.teamkills >= crate::fire_rates::TEAMKILLS_NOTED && seen.teamkills <= 100 {
                crate::session_events::note(
                    crate::session_events::Who::Id(*id),
                    "witnessed",
                    serde_json::json!({ "by": user_id, "room": room, "check": "teamkill", "teamkills": seen.teamkills }),
                );
            }
            // W3: their fire rate against everyone else's with the weapon class (0.5.6).
            if seen.shots >= 2 {
                if let Some(median) = crate::fire_rates::seen(*id, &printable(&seen.weapon, 64), seen.fastest_shot_ms) {
                    crate::session_events::note(
                        crate::session_events::Who::Id(*id),
                        "witnessed",
                        serde_json::json!({
                            "by": user_id, "room": room, "check": "fire_rate", "weapon": printable(&seen.weapon, 64),
                            "fastest_shot_ms": seen.fastest_shot_ms.round(), "others_ms": median.round(), "shots": seen.shots,
                        }),
                    );
                }
            }
            if seen.over_seconds < WITNESS_OVER || !crate::speed_witness::fast_enough(seen.max_speed, seen.ground_speed) {
                continue;
            }
            over.push(name.clone());
            // Noted only once another player's game in the room saw it too (0.5.7): one game
            // catching up on a lagging character looks the same.
            let Some(witnesses) = crate::speed_witness::sighted(*id, *room, user_id, std::time::Instant::now()) else {
                continue;
            };
            crate::session_events::note(
                crate::session_events::Who::Id(*id),
                "witnessed",
                serde_json::json!({
                    "by": user_id, "room": room, "max_speed": seen.max_speed.round(),
                    "ground_speed": seen.ground_speed.round(), "over_seconds": seen.over_seconds, "witnesses": witnesses,
                }),
            );
        }
        crate::session_events::note(
            crate::session_events::Who::Id(user_id),
            "witness",
            serde_json::json!({ "pawns": r.pawns, "named": r.named, "seen": r.seen.len(), "over": over }),
        );
        Ok(Response::new(misc::WitnessResponse {}))
    }

    /// A match recording from the player's game (the replay research): kept a week
    /// (recordings.rs), a `recording` event on the player saying what it holds.
    async fn recording(&self, request: Request<misc::RecordingRequest>) -> Result<Response<misc::RecordingResponse>, Status> {
        let user_id = caller(&request)?;
        let data = request.into_inner().data;
        // Unpacking it to check it is work: off the runtime's threads.
        let kept = tokio::task::spawn_blocking(move || crate::recordings::keep(user_id, &data)).await.map_err(internal)?;
        match kept {
            Ok(k) => {
                crate::session_events::note(
                    crate::session_events::Who::Id(user_id),
                    "recording",
                    serde_json::json!({
                        "id": k.id, "map": k.map, "mode": k.mode, "seconds": k.seconds.round(), "size": k.size,
                        "key": crate::recordings::r2_store().map(|_| crate::recordings::r2_key(&k.id, k.received)),
                        "characters": k.characters, "named": k.named, "shots": k.shots, "kills": k.kills, "started": k.started,
                    }),
                );
                Ok(Response::new(misc::RecordingResponse { id: k.id }))
            }
            Err(why @ (crate::recordings::Refused::TooSoon | crate::recordings::Refused::TooMany | crate::recordings::Refused::Busy)) => {
                Err(Status::resource_exhausted(why.to_string()))
            }
            Err(why) => Err(Status::invalid_argument(why.to_string())),
        }
    }

    /// What the add-on's fair-play checks found (F7, F8): a session event, report only.
    async fn fair_play_check(&self, request: Request<misc::FairPlayCheckRequest>) -> Result<Response<misc::FairPlayCheckResponse>, Status> {
        let user_id = caller(&request)?;
        let r = request.into_inner();
        if !matches!(
            r.check.as_str(),
            "speed" | "code" | "mods" | "self" | "heartbeat" | "weapon" | "pawn" | "name" | "trainer" | "tools" | "ammo" | "teleport" | "held"
        ) {
            return Err(Status::invalid_argument("Not a check"));
        }
        // W2 before 0.5.7 read the cheat switches on every firing component, templates in their
        // packages included ("Package", "None": about 200 players flagged); 0.5.7 reads only the
        // weapons characters hold, and players flagged dozens of times on 0.5.6 went silent on
        // it (1 Dec 2026). An older game's weapon report is noise: dropped.
        if r.check == "weapon" {
            let client = self.storage.last_client(user_id).await.ok().flatten().unwrap_or_default();
            if !weapon_check_trusted(&client) {
                return Ok(Response::new(misc::FairPlayCheckResponse {}));
            }
        }
        // The add-on's heartbeat in a match (0.5.2's H): kept, not an event of its own.
        if r.check == "heartbeat" {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // finite and not negative
            let count = if r.value.is_finite() && r.value >= 0.0 { r.value as u64 } else { 0 };
            crate::fair_play_beats::beats().beat(user_id, count, std::time::Instant::now());
            return Ok(Response::new(misc::FairPlayCheckResponse {}));
        }
        // Once a minute a check at most; more say nothing new.
        static LAST: std::sync::LazyLock<std::sync::Mutex<HashMap<(u32, String), std::time::Instant>>> = std::sync::LazyLock::new(Default::default);
        {
            let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.len() >= 50_000 {
                last.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(60));
            }
            let key = (user_id, r.check.clone());
            if last.get(&key).is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(60)) {
                return Ok(Response::new(misc::FairPlayCheckResponse {}));
            }
            last.insert(key, std::time::Instant::now());
        }
        // A known trainer's report carries the modules' hashes after it: room for them (0.5.8).
        let detail = printable(&r.detail, if r.check == "trainer" { 600 } else { 300 });
        let value = if r.value.is_finite() { (r.value * 100.0).round() / 100.0 } else { 0.0 };
        warn!(
            self.logger,
            "Fair play check from {user_id}: {} {value} ({detail}){}",
            r.check,
            if r.wine { ", under Wine" } else { "" }
        );
        crate::session_events::note(
            crate::session_events::Who::Id(user_id),
            "fair_play",
            serde_json::json!({ "check": r.check, "detail": detail, "value": value, "wine": r.wine }),
        );
        Ok(Response::new(misc::FairPlayCheckResponse {}))
    }

    /// A crash or freeze of the player's game, from its log at its next start (the add-on's
    /// crash_report.rs): a session event (`crash`) for the admin UI's Crashes page. Ten an hour
    /// at most: a game sends a run's last five.
    ///
    /// A silent end (0.5.9's F8: the run's log just stopped, no crash or freeze line) comes the
    /// same way, from the launcher as the game goes or the add-on at the next start: kind
    /// `silent_end`, its place the game's executable or nothing (there is no address). The
    /// Crashes page keeps those apart from the crashes and freezes.
    async fn crash(&self, request: Request<misc::CrashRequest>) -> Result<Response<misc::CrashResponse>, Status> {
        let user_id = caller(&request)?;
        let r = request.into_inner();
        let place_ok = match r.kind.as_str() {
            "exception" | "freeze" => crash_place(&r.place),
            "silent_end" => silent_end_place(&r.place),
            _ => false,
        };
        if !place_ok {
            return Err(Status::invalid_argument("Not a crash"));
        }
        if !within(&CRASHES, user_id, 10, 3600) {
            return Ok(Response::new(misc::CrashResponse {}));
        }
        // The release of the run that crashed, from its log (0.5.5 add-ons), else the release as
        // the server saw the game sign in: the Crashes page tells a fixed crash come back by it,
        // and a crash is sent at the next start, which may be a newer release's (Glacio1, 17
        // Nov 2026: a 0.5.3 crash reported by 0.5.4 looked like the fix had failed).
        let signed_in = self
            .storage
            .last_client(user_id)
            .await
            .ok()
            .flatten()
            .and_then(|c| c.strip_prefix("game/").map(str::to_string))
            .unwrap_or_default();
        let from_log = crash_release(&r.run_release);
        let release_from = if from_log.is_some() { "log" } else { "sign_in" };
        let release = from_log.unwrap_or(signed_in);
        let reported_after_s = (identity::now() - r.at).max(0);
        let place = printable(&r.place, 120);
        if r.kind == "silent_end" {
            warn!(
                self.logger,
                "Silent end from {user_id}: {}",
                if place.is_empty() { "game not named" } else { place.as_str() }
            );
        } else {
            warn!(self.logger, "Crash from {user_id}: {} at {place}{}", r.kind, if r.fatal { " (fatal)" } else { "" });
        }
        // The coordinator keeps strings of up to 200 characters and lists of up to 32 (16 frames are enough here): the
        // stack and callers go as their frames, the registers line as its parts.
        let parts = |text: &str, by: &str| {
            text.split(by)
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .take(16)
                .map(|p| printable(p, 190))
                .collect::<Vec<_>>()
        };
        crate::session_events::note(
            crate::session_events::Who::Id(user_id),
            "crash",
            serde_json::json!({
                "kind": r.kind,
                "at": r.at,
                "code": printable(&r.code, 120),
                "place": place,
                "stack": parts(&r.stack, ", "),
                "registers": parts(&r.registers, "; "),
                "callers": parts(&r.callers, ", "),
                "doing": printable(&r.doing, 190),
                "fatal": r.fatal,
                "release": printable(&release, 32),
                "release_from": release_from,
                "reported_after_s": reported_after_s,
            }),
        );
        Ok(Response::new(misc::CrashResponse {}))
    }

    /// What the add-on's crash fixes did: which went in, and how often each kept the game from
    /// crashing (a session event, `crash_fixes`). Once a minute at most.
    /// A name this player's game showed for another player of its match (a chat line's sender)
    /// that isn't the one the server has for their number (0.5.6's N1).
    async fn name_seen(&self, request: Request<misc::NameSeenRequest>) -> Result<Response<misc::NameSeenResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let r = request.into_inner();
        let shown = printable(&r.shown, 40);
        if (r.account == 0 && (r.peer == 0 || r.peer > crate::peer_names::MOST_PEER)) || shown.trim().is_empty() {
            return Ok(Response::new(misc::NameSeenResponse {}));
        }
        // The witness's match room and its players (the witness too), named by their numbers.
        let mut rooms = self.storage.find_host_sessions_async(user_id).await.map_err(internal)?;
        rooms.extend(self.storage.member_sessions_async(user_id).await.map_err(internal)?);
        rooms.retain(is_match_room);
        rooms.truncate(1);
        let Some(room) = rooms.first().map(|s| s.session_id) else {
            return Ok(Response::new(misc::NameSeenResponse {}));
        };
        let sessions = self
            .storage
            .with_participants_async(rooms, crate::storage::UrlsFor::AllBut(user_id))
            .await
            .map_err(internal)?;
        let mut players: Vec<(u32, String)> = sessions.iter().flat_map(|s| s.participants.iter().map(|p| (p.user_id, p.name.clone()))).collect();
        players.sort();
        players.dedup();
        // By the account the session's player list gives (0.5.6), else by the number.
        let found = if r.account != 0 {
            players.iter().find(|(id, _)| *id == r.account).map(|(id, name)| (*id, name.clone()))
        } else {
            crate::peer_names::of(&players)
                .into_iter()
                .find(|(peer, _)| *peer == r.peer)
                .and_then(|(_, real)| players.iter().find(|(_, n)| *n == real).map(|(id, _)| (*id, real)))
        };
        let Some((target, real)) = found else {
            return Ok(Response::new(misc::NameSeenResponse {}));
        };
        match crate::name_witness::seen(user_id, room, target, &real, &shown) {
            crate::name_witness::Seen2::Nothing => {}
            crate::name_witness::Seen2::Note => {
                warn!(self.logger, "Fair play: {user_id}'s game showed {real} ({target}) as {shown:?} in room {room}");
                crate::session_events::note(
                    crate::session_events::Who::Id(target),
                    "fair_play",
                    serde_json::json!({
                        "check": "name",
                        "detail": format!("shown to the other players as {shown:?}, not their name (another player's game saw it, in the chat or the session's player list)"),
                        "value": 1,
                        "room": room,
                        "witness": user_id,
                        "wine": false,
                    }),
                );
            }
            crate::name_witness::Seen2::Tell => {
                warn!(
                    self.logger,
                    "Fair play: {real} ({target}) is shown as {shown:?} in room {room} (two witnesses): the match is told"
                );
                for (id, _) in &players {
                    crate::reports::tell(*id, String::from("A player's name isn't theirs"), format!("{shown} is really {real}."), None);
                }
            }
        }
        Ok(Response::new(misc::NameSeenResponse {}))
    }

    async fn crash_fixes(&self, request: Request<misc::CrashFixesRequest>) -> Result<Response<misc::CrashFixesResponse>, Status> {
        let user_id = caller(&request)?;
        let r = request.into_inner();
        if !within(&CRASH_FIXES, user_id, 1, 60) {
            return Ok(Response::new(misc::CrashFixesResponse {}));
        }
        // Lists of names (the coordinator keeps lists of plain values, 32 at most; DX11 has 20
        // fixes since 0.5.8, and at 16 the last ones never showed, installed or missing).
        let fixes = r.fixes.iter().take(32);
        let installed: Vec<String> = fixes.clone().filter(|f| f.installed).map(|f| printable(&f.name, 40)).collect();
        let missing: Vec<String> = fixes.clone().filter(|f| !f.installed).map(|f| printable(&f.name, 40)).collect();
        let saves: Vec<String> = fixes.filter(|f| f.saves > 0).map(|f| format!("{}:{}", printable(&f.name, 40), f.saves)).collect();
        crate::session_events::note(
            crate::session_events::Who::Id(user_id),
            "crash_fixes",
            serde_json::json!({
                "first": r.first,
                "exe": printable(&r.exe, 40),
                "release": printable(&r.release, 32),
                "installed": installed,
                "missing": missing,
                "saves": saves,
            }),
        );
        Ok(Response::new(misc::CrashFixesResponse {}))
    }

    /// Who the player can report: in their match now, or in one in the last 30 minutes (F5).
    async fn match_players(&self, request: Request<misc::MatchPlayersRequest>) -> Result<Response<misc::MatchPlayersResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let players = crate::player_reports::players(&self.storage, user_id).await.map_err(internal)?;
        Ok(Response::new(misc::MatchPlayersResponse {
            players: players.into_iter().map(|(id, name, now)| misc::MatchPlayer { id: id.to_string(), name, now }).collect(),
        }))
    }

    /// Each player's connection in a room the caller is in (0.5.7, for a lobby list): host or
    /// member, else refused; room 0 is the caller's match room, else their party's.
    async fn room_connections(&self, request: Request<misc::RoomConnectionsRequest>) -> Result<Response<misc::RoomConnectionsResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let wanted = request.into_inner().room;
        let mut rooms = self.storage.find_host_sessions_async(user_id).await.map_err(internal)?;
        rooms.extend(self.storage.member_sessions_async(user_id).await.map_err(internal)?);
        let is_match = |g: &crate::storage::GameSession| crate::game_session::attribute_value(&g.attributes, 113) == Some(0);
        let at = if wanted == 0 {
            rooms.iter().position(|g| is_match(g)).or_else(|| (!rooms.is_empty()).then_some(0))
        } else {
            rooms.iter().position(|g| g.session_id == wanted)
        };
        let Some(room) = at.map(|i| rooms.swap_remove(i)) else {
            if wanted == 0 {
                return Ok(Response::new(misc::RoomConnectionsResponse::default()));
            }
            return Err(Status::permission_denied("Not a room you're in"));
        };
        let host = room.creator_id;
        let session = room.session_id;
        let with = self.storage.with_participants_async(vec![room], crate::storage::UrlsFor::Hosts).await.map_err(internal)?;
        let participants: Vec<_> = with.into_iter().flat_map(|g| g.participants).collect();
        // The caller's own connection, for each other player's estimated ping (ping_estimate.rs).
        let mine = participants.iter().find(|p| p.user_id == user_id).and_then(|p| crate::nat_helper::connection_of(&p.name));
        let players = participants
            .into_iter()
            .map(|p| {
                let c = crate::nat_helper::connection_of(&p.name);
                let estimate = match (&mine, &c) {
                    (Some(me), Some(them)) if p.user_id != user_id => crate::ping_estimate::estimate(me, them, crate::ping_estimate::between),
                    _ => None,
                };
                // Loss only for a relayed player (R11): their game traffic takes the route the
                // pings measure; a direct player's goes straight to the other games.
                let loss = c.as_ref().filter(|c| c.relayed).and_then(|c| c.loss);
                misc::RoomConnection {
                    id: p.user_id.to_string(),
                    host: p.user_id == host,
                    known: c.is_some(),
                    relayed: c.as_ref().is_some_and(|c| c.relayed),
                    relay: c.as_ref().and_then(|c| c.relay.as_deref()).map(crate::relays::name_of).unwrap_or_default(),
                    ping_ms: c.and_then(|c| c.rtt_ms).map_or(0, u32::from),
                    loss_known: loss.is_some(),
                    loss_tenths: loss.map_or(0, u32::from),
                    estimate_ms: estimate.unwrap_or(0),
                    name: p.name,
                }
            })
            .collect();
        Ok(Response::new(misc::RoomConnectionsResponse { room: session, players }))
    }

    /// The caller's Quick match search (0.5.7's R9): searching while their game searched in the
    /// last 30 s and they aren't in a match room; the run's length and the last search's counts.
    async fn search_status(&self, request: Request<misc::SearchStatusRequest>) -> Result<Response<misc::SearchStatusResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let now = std::time::Instant::now();
        let Some(run) = crate::search_status::of(user_id, now) else {
            return Ok(Response::new(misc::SearchStatusResponse::default()));
        };
        let in_match = match_room_now(&self.storage, user_id).await.is_some();
        let name = self.storage.find_username_by_user_id_async(user_id).await.map_err(internal)?.unwrap_or_default();
        let relay = crate::nat_helper::connection_of(&name)
            .and_then(|c| c.relay)
            .map(|id| crate::relays::name_of(&id))
            .unwrap_or_default();
        let c = run.counts;
        Ok(Response::new(misc::SearchStatusResponse {
            searching: run.searching(now) && !in_match,
            seconds: u32::try_from(now.saturating_duration_since(run.first).as_secs()).unwrap_or(u32::MAX),
            searches: run.searches,
            found: c.found,
            turned_away: c.turned_away,
            held_for_queue: c.held_for_queue,
            blocked: c.blocked,
            too_far: c.too_far,
            new_match: c.new_match,
            relay,
        }))
    }

    /// Players online on this server and in match rooms (0.5.7's R15), counted at most every
    /// few seconds for everyone.
    async fn online_counts(&self, request: Request<misc::OnlineCountsRequest>) -> Result<Response<misc::OnlineCountsResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        static COUNTED: std::sync::Mutex<Option<(std::time::Instant, u32, u32)>> = std::sync::Mutex::new(None);
        const FRESH: std::time::Duration = std::time::Duration::from_secs(5);
        let cached = *COUNTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (online, in_matches) = match cached.filter(|(at, ..)| at.elapsed() < FRESH) {
            Some((_, online, in_matches)) => (online, in_matches),
            None => {
                let (online, _) = self.storage.player_counts().await.map_err(internal)?;
                let sessions = self.storage.live_sessions_async().await.map_err(internal)?;
                let in_matches = sessions
                    .iter()
                    .filter(|s| crate::game_session::attribute_value(&s.attributes, 113) == Some(0))
                    .map(|s| s.players.len())
                    .sum::<usize>();
                let in_matches = u32::try_from(in_matches).unwrap_or(u32::MAX);
                *COUNTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((std::time::Instant::now(), online, in_matches));
                (online, in_matches)
            }
        };
        Ok(Response::new(misc::OnlineCountsResponse { online, in_matches }))
    }

    /// Why the caller's last sign-in was refused or their session ended (0.5.8's R17), kept ten
    /// minutes: for the game's error cards.
    async fn last_refusal(&self, request: Request<misc::LastRefusalRequest>) -> Result<Response<misc::LastRefusalResponse>, Status> {
        use misc::last_refusal_response::Reason as Wire;

        use crate::refusals::Reason;
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let Some(r) = crate::refusals::last(user_id) else {
            return Ok(Response::new(misc::LastRefusalResponse::default()));
        };
        let reason = match r.reason {
            Reason::SignedInElsewhere => Wire::SignedInElsewhere,
            Reason::ClientTooOld => Wire::ClientTooOld,
            Reason::MatchFull => Wire::MatchFull,
            Reason::Other => Wire::Other,
        };
        Ok(Response::new(misc::LastRefusalResponse {
            found: true,
            reason: reason as i32,
            detail: r.detail,
            at: r.at,
            seconds_ago: r.seconds_ago,
        }))
    }

    /// The caller's search options, to read or to set (0.5.8's R10): honoured by their next
    /// searches (search_options.rs).
    async fn search_options(&self, request: Request<misc::SearchOptionsRequest>) -> Result<Response<misc::SearchOptionsResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let request = request.into_inner();
        let now = std::time::Instant::now();
        if request.set {
            let options = crate::search_options::Options {
                nearby_only: request.nearby_only,
                prefer_dedicated: request.prefer_dedicated,
            };
            if !crate::search_options::set(user_id, options, now) {
                return Err(Status::resource_exhausted("Too many players have options set; try again in a minute"));
            }
        }
        let (o, seconds_left) = crate::search_options::of(user_id, now);
        Ok(Response::new(misc::SearchOptionsResponse {
            nearby_only: o.nearby_only,
            prefer_dedicated: o.prefer_dedicated,
            seconds_left,
        }))
    }

    /// The seat a lost connection left in a public match (0.5.8's R12), to read or to take back
    /// (rejoin.rs). Taking it back asks for the join as JoinRoom's `direct` does: their game's
    /// next friend search is answered with the match (join_now.rs).
    async fn rejoin(&self, request: Request<misc::RejoinRequest>) -> Result<Response<misc::RejoinResponse>, Status> {
        let me = caller(&request)?;
        if !crate::rate_limit::polls().check(me) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let now = std::time::Instant::now();
        let Some((seat, left)) = crate::rejoin::of(me, now) else {
            return Ok(Response::new(misc::RejoinResponse::default()));
        };
        let mut reply = misc::RejoinResponse {
            held: true,
            room: seat.room,
            seconds_left: u32::try_from(left.as_secs()).unwrap_or(0),
            ..Default::default()
        };
        if !request.into_inner().now {
            return Ok(Response::new(reply));
        }
        // Asking for the join is JoinRoom's, and as limited.
        if !crate::rate_limit::invites().check(me) {
            return Err(Status::resource_exhausted("Too many requests; try again in a minute"));
        }
        // Still there, a public match with its host in it (their own row in it, if the server
        // has one still, doesn't matter).
        let sessions = self.storage.live_sessions_async().await.map_err(internal)?;
        let Some(live) = sessions
            .iter()
            .find(|s| s.id == seat.room && !s.private && crate::game_session::attribute_value(&s.attributes, 113) == Some(0))
        else {
            crate::rejoin::took(me);
            return Ok(Response::new(misc::RejoinResponse::default()));
        };
        let (host, session_type) = (live.host_id, seat.session_type);
        // As JoinRoom checks it: not a match whose host they blocked or who blocked them, nor
        // with players of either kind in it, nor one that isn't taking players now. Said
        // as it says it: nothing is asked, and the seat stays held for a retry.
        match self.storage.relation(me, host).await.map_err(internal)? {
            Relation::Blocked | Relation::BlockedBy => {
                crate::rejoin::took(me);
                return Ok(Response::new(misc::RejoinResponse::default()));
            }
            _ => {}
        }
        if !self.storage.with_blocked_among_async(me, &[seat.room]).await.map_err(internal)?.is_empty()
            || !self.storage.with_blocker_among_async(me, &[seat.room]).await.map_err(internal)?.is_empty()
        {
            crate::rejoin::took(me);
            return Ok(Response::new(misc::RejoinResponse::default()));
        }
        if crate::match_started::refusing(seat.room) {
            return Ok(Response::new(reply));
        }
        // Seats free for them: the match's, less the others in it, less the seats held for
        // other players (theirs is among what's left), and the players waiting for it go first.
        let seats = [3, 4]
            .into_iter()
            .map(|a| crate::game_session::attribute_value(&live.attributes, a).unwrap_or(0))
            .fold(0u32, u32::saturating_add) as usize;
        let others: Vec<u32> = live.player_ids.iter().copied().filter(|p| *p != me).collect();
        let free = seats
            .saturating_sub(others.len())
            .saturating_sub(crate::rejoin::held_for_others(seat.room, me, now, &live.player_ids));
        if free == 0 {
            // Full as it stands: they may have to wait for a seat (the seat stays theirs for the
            // time it's held), which the game's refusal says as it does for anyone.
            crate::refusals::note(me, crate::refusals::Reason::MatchFull, "");
            return Ok(Response::new(reply));
        }
        if !crate::match_queue::let_in(seat.room, me, free, now) {
            return Ok(Response::new(reply));
        }
        let target = crate::join_now::Target {
            session_type,
            room: seat.room,
            host,
            via: None,
            friend: host,
        };
        if !crate::join_now::ask(me, target) {
            return Err(Status::resource_exhausted("Too many players are joining at once; try again in a minute"));
        }
        crate::session_events::note(
            crate::session_events::Who::Id(me),
            "join-request",
            serde_json::json!({ "host": host, "room": seat.room, "via": "rejoin", "direct": true }),
        );
        info!(self.logger, "Rejoin: {me} takes back their seat in {host}'s public match {}", seat.room);
        reply.asked = true;
        reply.host_id = self.storage.find_ubi_id_by_user_id_async(host).await.map_err(internal)?.unwrap_or_default();
        Ok(Response::new(reply))
    }

    /// Match hours and stone of up to 16 players by account name (R2): for the names the game
    /// shows. Unknown names are left out.
    /// A beta's switches for the room starting (BP18), for the dedicated host: noted with the
    /// room (a session event), so its matches show which switches it ran with.
    async fn beta_switches(&self, request: Request<misc::BetaSwitchesRequest>) -> Result<Response<misc::BetaSwitchesResponse>, Status> {
        let user_id = caller(&request)?;
        let room = request.into_inner().room;
        let Some((programme, switches)) = crate::beta::gate().switches() else {
            return Ok(Response::new(misc::BetaSwitchesResponse::default()));
        };
        // Room 0: a client's read at sign-in (the dedicated beta's DLL takes `host_ids` from it,
        // agreed with 5ee-dedicated), not a room starting: not noted, or every sign-in would be.
        if room != 0 {
            crate::session_events::note(
                crate::session_events::Who::Id(user_id),
                "beta_switches",
                serde_json::json!({ "room": room, "programme": programme, "switches": switches }),
            );
        } else if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        Ok(Response::new(misc::BetaSwitchesResponse {
            beta: true,
            programme,
            switches: switches.into_iter().collect(),
        }))
    }

    /// The overlay's Beta tab (BP16): the current build's known issues and what to test.
    async fn beta_info(&self, request: Request<misc::BetaInfoRequest>) -> Result<Response<misc::BetaInfoResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let Some((programme, build, issues, checklist)) = crate::beta::gate().info() else {
            return Ok(Response::new(misc::BetaInfoResponse::default()));
        };
        let now = identity::now();
        let playtest = crate::beta::gate().playtest().filter(|p| p.ends_at > now && p.starts_at < now + 86_400);
        Ok(Response::new(misc::BetaInfoResponse {
            beta: true,
            programme,
            build,
            issues: issues.into_iter().map(|(title, workaround)| misc::BetaIssue { title, workaround }).collect(),
            checklist,
            playtest_at: playtest.as_ref().map_or(0, |p| p.starts_at),
            playtest_now: playtest.as_ref().is_some_and(|p| p.under_way(now)),
            playtest: playtest.map(|p| p.about).unwrap_or_default(),
        }))
    }

    /// A member's bug report or after-match answers from the overlay (BP13, BP15): a session
    /// event (`beta_bug`, `beta_rating`) the coordinator files in the beta's inbox. Only on a
    /// beta's test server, from its members (they're the only ones signed in); 20 bug reports a
    /// day and 30 ratings a day at most (the coordinator holds the same).
    async fn beta_report(&self, request: Request<misc::BetaReportRequest>) -> Result<Response<misc::BetaReportResponse>, Status> {
        let user_id = caller(&request)?;
        if crate::beta::gate().programme().is_none() {
            return Err(Status::failed_precondition("Not a beta's test server"));
        }
        let r = request.into_inner();
        let (kind, most) = match r.kind.as_str() {
            "bug" => ("beta_bug", 20),
            "rating" => ("beta_rating", 30),
            _ => return Err(Status::invalid_argument("A bug or a rating")),
        };
        let window = if kind == "beta_bug" { &BETA_BUGS } else { &BETA_RATINGS };
        if !within(window, user_id, most, 86_400) {
            return Err(Status::resource_exhausted("That's the most for today; thank you"));
        }
        if kind == "beta_bug" && r.text.trim().is_empty() {
            return Err(Status::invalid_argument("Say what happened"));
        }
        // The match: the game's number is its own party's session (0.5.7's gamebox run: 7 and 9
        // for room 8), so the match room the player is in, or was in last, from here; the
        // game's kept as `game_room`.
        let room = match match_room_now(&self.storage, user_id).await.or_else(|| crate::session_events::last_match(user_id)) {
            Some(room) => room,
            None => r.room,
        };
        let detail = if kind == "beta_bug" {
            serde_json::json!({
                "build": r.build, "room": room, "game_room": r.room, "round": r.round, "text": printable(&r.text, 200), "category": printable(&r.category, 20),
                "severity": printable(&r.severity, 20), "replay_at": r.replay_at.is_finite().then_some(r.replay_at), "dx": printable(&r.dx, 8),
                "files_ok": crate::beta::files_ok(user_id, "").is_ok(),
            })
        } else {
            serde_json::json!({ "build": r.build, "room": room, "game_room": r.room, "lag": printable(&r.lag, 10), "hits": printable(&r.hits, 10), "broke": printable(&r.broke, 10) })
        };
        crate::session_events::note(crate::session_events::Who::Id(user_id), kind, detail);
        Ok(Response::new(misc::BetaReportResponse {}))
    }

    async fn player_hours(&self, request: Request<misc::PlayerHoursRequest>) -> Result<Response<misc::PlayerHoursResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let names = request.into_inner().names;
        if names.len() > crate::match_hours::MOST_NAMES {
            return Err(Status::invalid_argument("At most 16 names"));
        }
        let names: Vec<String> = names.into_iter().filter(|n| !n.is_empty() && n.len() <= 64).collect();
        let found = self.storage.match_seconds_of(&names).await.map_err(internal)?;
        Ok(Response::new(misc::PlayerHoursResponse {
            players: found
                .into_iter()
                .map(|(name, seconds)| {
                    let hours = crate::match_hours::hours(seconds);
                    misc::PlayerHours {
                        name,
                        hours,
                        stone: crate::match_hours::stone(hours).into(),
                    }
                })
                .collect(),
            bands: crate::match_hours::bands()
                .into_iter()
                .map(|(stone, from_hours)| misc::StoneBand { stone: stone.into(), from_hours })
                .collect(),
        }))
    }

    /// A report of a player the caller played with lately, for the network's admins (F5).
    async fn report_player(&self, request: Request<misc::ReportPlayerRequest>) -> Result<Response<misc::ReportResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::polls().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let peer = client_addr(&request);
        let r = request.into_inner();
        let target: u32 = r.id.parse().map_err(|_| Status::invalid_argument("Not a player"))?;
        match crate::player_reports::report(&self.storage, user_id, peer, target, &r.reason, &r.text, &r.chat_lines)
            .await
            .map_err(internal)?
        {
            Ok(id) => {
                info!(self.logger, "Report {id}: {user_id} reported player {target} ({})", r.reason);
                Ok(Response::new(misc::ReportResponse { id }))
            }
            Err(refused) => {
                use crate::player_reports::Refused;
                let message = refused.message();
                Err(match refused {
                    Refused::NotSeen => Status::failed_precondition(message),
                    Refused::BadReason => Status::invalid_argument(message),
                    Refused::Again | Refused::TooMany => Status::resource_exhausted(message),
                })
            }
        }
    }

    async fn test_p2p(&self, request: Request<misc::TestP2pRequest>) -> Result<Response<misc::TestP2pResponse>, Status> {
        let user_id = caller(&request)?;
        if !crate::rate_limit::game_requests().check(user_id) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        // The player's own address: behind a reverse proxy, the one it forwards
        // (trusted from listed proxies and this machine only), not the proxy's.
        let ip = client_addr(&request).ok_or(Status::failed_precondition("no client address"))?;
        let client_addr = std::net::SocketAddr::new(ip, 13_000);
        let request = request.into_inner();
        let mut resp_data = b"P2P Test - ".to_vec();
        resp_data.extend(request.challenge);

        let buf = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
            socket.connect(client_addr).await?;
            socket.send(&resp_data).await?;
            let mut buf = [0; 1024];
            let len = socket.recv(&mut buf).await?;
            Ok(buf[..len].to_vec())
        });
        let Ok(challenge) = buf.await else {
            return Err(Status::deadline_exceeded("client didn't response in time"));
        };
        let Ok(challenge): std::io::Result<Vec<u8>> = challenge else {
            return Err(Status::unknown(format!("P2P communication failed: {}", challenge.unwrap_err())));
        };

        // Reached at its game port by this server's own packet: a lasting move to the relay made
        // at this address is undone (0.5.6's JC2).
        if let std::net::IpAddr::V4(v4) = ip.to_canonical() {
            let storage = Arc::clone(&self.storage);
            let logger = self.logger.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(Some(name)) = storage.find_username_by_user_id(user_id) {
                    crate::relay_moves::reached(&storage, &logger, user_id, &name, v4);
                }
            })
            .await;
        }
        Ok(Response::new(misc::TestP2pResponse { challenge }))
    }
}

/// A round's result as a `round_result` session event (0.5.6's RP5): the room, whether it's the
/// host's word, and the match manager's numbers by short names (only those that are sane ints).
fn round_result(room: u32, host: bool, values: &HashMap<String, f32>) -> serde_json::Value {
    const NAMES: [(&str, &str); 6] = [
        ("m_iRoundNumber", "round"),
        ("m_iRoundWinningTeam", "winner_team"),
        ("m_iRoundWinningPlayer", "winner_player"),
        ("m_iNumRounds", "rounds"),
        ("m_iNumHackComplete", "hacks"),
        ("m_iRoundScore", "score"),
    ];
    let mut d = serde_json::Map::new();
    d.insert("room".into(), serde_json::json!(room));
    d.insert("host".into(), serde_json::json!(host));
    for (name, short) in NAMES {
        if let Some(v) = values.get(name).filter(|v| v.is_finite() && v.abs() <= 1_000_000.0) {
            #[allow(clippy::cast_possible_truncation)]
            d.insert(short.into(), serde_json::json!(*v as i64));
        }
    }
    serde_json::Value::Object(d)
}

/// Implements the `UsersAdmin` gRPC service for administrative user management.
pub struct MyUsersAdmin {
    logger: Logger,
    storage: Arc<Storage>,
}

#[tonic::async_trait]
impl UsersAdmin for MyUsersAdmin {
    /// Handles requests to list all users.
    ///
    /// Retrieves user information and their associated IP addresses from storage.
    async fn list(&self, request: Request<users::ListRequest>) -> Result<Response<users::ListResponse>, Status> {
        let _request = request.into_inner();
        let Ok(db_users) = self.storage.list_users_async().await else {
            return Err(Status::internal("Error listing users"));
        };

        let mut users = vec![];
        for user in db_users {
            let urls = self.storage.list_urls(user.id).await.map_err(|e| Status::internal(format!("{e:?}")))?;
            let ips = urls
                .into_iter()
                .map(|u| u.parse::<StationURL>())
                .filter_map(Result::ok)
                .map(|u| u.address)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            users.push(User {
                id: user.ubi_id,
                username: user.username,
                ips,
            });
        }

        let resp = users::ListResponse {
            #[allow(clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
            total: users.len() as i32,
            users,
        };
        Ok(Response::new(resp))
    }

    /// Handles requests to retrieve a single user's details.
    ///
    /// Retrieves user information and their associated IP addresses from storage based on the provided user ID.
    async fn get(&self, request: Request<users::GetRequest>) -> Result<Response<users::GetResponse>, Status> {
        let request = request.into_inner();
        let user_id = request.id;
        let user_id: u32 = user_id.parse().map_err(|_| Status::invalid_argument("Invalid ID"))?;
        let Ok(user) = self.storage.find_user_by_id_async(user_id).await else {
            return Err(Status::internal("Error retrieving user"));
        };

        let Some(user) = user else {
            return Err(Status::not_found("User not found"));
        };

        let urls = self.storage.list_urls(user.id).await.map_err(|e| Status::internal(format!("{e:?}")))?;
        let ips = urls
            .into_iter()
            .map(|u| u.parse::<StationURL>())
            .filter_map(Result::ok)
            .map(|u| u.address)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let resp = users::GetResponse {
            user: Some(User {
                id: user.ubi_id,
                username: user.username,
                ips,
            }),
        };
        Ok(Response::new(resp))
    }

    /// Handles requests to delete a user.
    ///
    /// Deletes a user from storage based on their Ubisoft ID.
    async fn delete(&self, request: Request<users::DeleteRequest>) -> Result<Response<users::DeleteResponse>, Status> {
        let request = request.into_inner();
        let Some(user) = self
            .storage
            .find_user_by_ubi_id_async(&request.id)
            .await
            .map_err(|_| Status::invalid_argument("Invalid ID"))?
        else {
            return Err(Status::not_found("User not found"));
        };
        let global_id = self.storage.find_person(user.id).await.ok().flatten().and_then(|p| p.global_id);
        match self.storage.delete_user_async(user.id).await {
            Ok(()) => {
                warn!(self.logger, "Deleted user {user:?}");
                if let Some(global_id) = global_id {
                    federation::record(&self.logger, &self.storage, federation::Change::Unlink { global_id }).await;
                }
                Ok(Response::new(users::DeleteResponse {}))
            }
            Err(e) => Err(Status::internal(format!("{e:?}"))),
        }
    }
}

/// Implements the `GamesAdmin` gRPC service for administrative game session management.
struct MyGamesAdmin {
    logger: Logger,
    storage: Arc<Storage>,
}

#[tonic::async_trait]
impl GamesAdmin for MyGamesAdmin {
    /// Handles requests to list all active game sessions.
    ///
    /// Retrieves game session information from storage and parses game-specific attributes.
    async fn list(&self, request: Request<games::ListRequest>) -> Result<Response<games::ListResponse>, Status> {
        let _request = request.into_inner();
        let sessions = self.storage.list_game_sessions_async().await.map_err(|e| {
            error!(self.logger, "Error listing games: {e}");
            Status::internal(format!("{e:?}"))
        })?;

        Ok(Response::new(games::ListResponse {
            games: sessions
                .into_iter()
                .map(|s| {
                    let attributes: QList<Property> = s
                        .attributes
                        .parse()
                        .inspect_err(|e| {
                            error!(self.logger, "Error parsing game type: {e}");
                        })
                        .unwrap_or_default();
                    let attributes: HashMap<u32, u32> = attributes.0.into_iter().map(|p| (p.id, p.value)).collect();

                    // 113 is the room kind (0 match, 1 lobby) and 103 is non-zero
                    // for Spies vs Mercs (see game_session.rs).
                    let mode = if attributes.get(&103).is_some_and(|v| *v != 0) { "SvM" } else { "Co-op" };
                    let game_type = match attributes.get(&113) {
                        Some(&1) => format!("{mode} lobby"),
                        _ => format!("{mode} match"),
                    };

                    games::Game {
                        id: s.session_id,
                        creator: s.participants.iter().find(|p| p.user_id == s.creator_id).map(|p| p.name.clone()).unwrap_or_default(),
                        participants: s.participants.into_iter().filter(|p| p.user_id != s.creator_id).map(|p| p.name).collect(),
                        game_type,
                    }
                })
                .collect(),
        }))
    }

    /// Handles requests to delete a game session.
    ///
    /// Deletes a game session from storage based on its session ID.
    async fn delete(&self, request: Request<games::DeleteRequest>) -> Result<Response<games::DeleteResponse>, Status> {
        let request = request.into_inner();
        let session_id = request.id;
        match self.storage.delete_game_session_by_id_async(session_id).await {
            Ok(()) => {
                warn!(self.logger, "Deleted game session {session_id:?}");
                Ok(Response::new(games::DeleteResponse {}))
            }
            Err(e) => Err(Status::internal(format!("{e:?}"))),
        }
    }
}

/// Whether a game's `weapon` fair-play reports mean anything: from 0.5.7's add-on on (see
/// `fair_play_check`); an unknown client is taken (a sign-in always names one).
fn weapon_check_trusted(client: &str) -> bool {
    match client.strip_prefix("game/").and_then(crate::clients::parse) {
        Some(v) => v >= [0, 5, 7],
        None => !client.starts_with("game/"),
    }
}

/// Whether a client not (yet) one of a beta server's testers signs in for linking only: the
/// launcher, which links the player's identity (the gate knows testers by it). Not the game's
/// add-on (`game/<release>`), which never links: it's refused as it always was.
fn beta_links_only(client: &str) -> bool {
    !client.starts_with("game/")
}

/// Marks a call to Friends' LinkIdentity: the one call a beta's test server takes from a
/// signed-in player who isn't one of its testers (yet), see `check_token`.
#[derive(Clone, Copy)]
struct LinkCall;

const LINK_IDENTITY_PATH: &str = "/friends.Friends/LinkIdentity";

fn mark_link_call<B>(mut req: tonic::codegen::http::Request<B>) -> tonic::codegen::http::Request<B> {
    if req.uri().path() == LINK_IDENTITY_PATH {
        req.extensions_mut().insert(LinkCall);
    }
    req
}

/// Creates an authenticated gRPC service.
///
/// This function wraps a gRPC service with an interceptor that validates
/// an authorization token present in the request metadata.
fn authenticated<S>(
    service: S,
    logger: Logger,
    key: Key,
    storage: Arc<Storage>,
) -> tonic_async_interceptor::AsyncInterceptedService<S, impl tonic_async_interceptor::AsyncInterceptor<Future = impl Future<Output = Result<Request<()>, Status>> + Send> + Clone>
{
    tonic_async_interceptor::AsyncInterceptedService::new(service, move |req: Request<()>| {
        let storage = Arc::clone(&storage);
        let logger = logger.clone();
        let key = key.clone();
        async move {
            let peer = client_addr(&req);
            let this = check_token(&logger, &key, &storage, req).await;
            if let Err(ref e) = this {
                // An outdated game whose sign-in was refused keeps calling without a token
                // (857 in two days on eu1, nearly all from two outdated games): once an hour per
                // address and reason.
                if crate::clients::worth_saying(&format!("auth/{peer:?}/{}", e.message())) {
                    error!(logger, "Auth failure from {peer:?}: {e} (said once an hour)");
                }
            }
            this
        }
    })
}

/// Creates a gRPC service with preshared key authentication.
///
/// This function wraps a gRPC service with an interceptor that validates
/// a preshared key present in the "authorization" metadata of the request.
fn preshared_authentication<S>(service: S, key: String) -> tonic::service::interceptor::InterceptedService<S, impl tonic::service::Interceptor + Clone> {
    tonic::service::interceptor::InterceptedService::new(service, move |req: Request<()>| {
        let header_value = req.metadata().get("authorization").ok_or(Status::unauthenticated("Missing authorization"))?;
        let token = header_value.to_str().map_err(|_| Status::unauthenticated("Invalid token"))?;

        if constant_time_eq(token.as_bytes(), key.as_bytes()) {
            Ok(req)
        } else {
            Err(Status::permission_denied("Invalid token"))
        }
    })
}

/// The admin key as text, for pasting into the launcher's "Manage a server".
const ADMIN_KEY_TEXT_FILE: &str = "admin-key.txt";

/// Compares two secrets without the time taken depending on where they
/// differ, so the admin key can't be guessed a character at a time.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Encodes a byte slice into a Base32 string.
fn base32(data: &[u8]) -> String {
    let mut s = String::new();
    for chunk in data.chunks(5) {
        let mut value = 0u64;
        let mut i = 0;
        for c in chunk {
            value <<= 8;
            value |= u64::from(*c);
            i += 1;
        }
        value <<= 8 * (5 - i);
        if i == 8 {
            i = 0;
        } else {
            i = 8 - (i * 8 + 4) / 5;
        }
        for i in (i..8).rev() {
            let ch = match ((value >> (5 * i)) & 0b11111) as u8 {
                b @ 0..=9 => b'0' + b,
                b @ 10..=31 => b'A' + b - 10,
                b => unreachable!("{b:?}"),
            };
            s.push(ch as char);
        }
    }
    s
}

/// Starts the gRPC server, binding to the specified address and registering services.
///
/// This function initializes the server, sets up reflection services, and registers
/// the Friends, Users, and Misc gRPC services. Optionally, it enables and registers
/// administrative services (UsersAdmin and GamesAdmin) if `enable_admin_services` is true.
pub async fn start_server(
    logger: Logger,
    storage: Arc<Storage>,
    server_addr: SocketAddr,
    debug_config: Arc<DebugConfig>,
    enable_admin_services: bool,
    reflection: bool,
    friends_mode: FriendsMode,
    print_admin_key: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Kept across restarts, so logged-in launchers and games stay logged in.
    let key = crate::keys::load_or_create(std::path::Path::new(crate::keys::API_KEY_FILE))?;
    info!(logger, "Listening on {server_addr}");
    let logger_for_incoming = logger.clone();
    // Reflection lists every call to anyone who asks; only for debugging.
    let (reflection_v1alpha, reflection_v1) = if reflection {
        (
            Some(
                tonic_reflection::server::Builder::configure()
                    .register_encoded_file_descriptor_set(users::FILE_DESCRIPTOR_SET)
                    .register_encoded_file_descriptor_set(friends::FILE_DESCRIPTOR_SET)
                    .register_encoded_file_descriptor_set(misc::FILE_DESCRIPTOR_SET)
                    .build_v1alpha()
                    .unwrap(),
            ),
            Some(
                tonic_reflection::server::Builder::configure()
                    .register_encoded_file_descriptor_set(users::FILE_DESCRIPTOR_SET)
                    .register_encoded_file_descriptor_set(friends::FILE_DESCRIPTOR_SET)
                    .register_encoded_file_descriptor_set(misc::FILE_DESCRIPTOR_SET)
                    .build_v1()
                    .unwrap(),
            ),
        )
    } else {
        (None, None)
    };
    // Bounded, so connections from strangers can't hold the server's memory: a request
    // body is only read by a running call, and a connection has a few at a time (within
    // the HTTP/2 window); a call has a deadline, and a
    // connection that sends nothing is closed (see `incoming`).
    let builder = Server::builder()
        .max_concurrent_streams(MAX_STREAMS_PER_CONNECTION)
        .initial_connection_window_size(WINDOW)
        .initial_stream_window_size(WINDOW)
        .concurrency_limit_per_connection(MAX_CALLS_PER_CONNECTION)
        .timeout(CALL_DEADLINE)
        .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
        .http2_max_header_list_size(MAX_HEADERS)
        .add_optional_service(reflection_v1alpha)
        .add_optional_service(reflection_v1)
        // Chat on the community network (chat.rs): Unimplemented elsewhere.
        .add_service(authenticated(
            {
                // Who joins and leaves the lobbies, for their chat.
                crate::chat::start_lobby_watch(Arc::clone(&storage), logger.clone());
                server_api::chat::chat_server::ChatServer::new(crate::chat::MyChat {
                    logger: logger.clone(),
                    storage: Arc::clone(&storage),
                })
            },
            logger.clone(),
            key.clone(),
            Arc::clone(&storage),
        ))
        .add_service(
            tower::util::MapRequestLayer::new(mark_link_call).named_layer(authenticated(
                FriendsServer::new(MyFriends {
                    logger: logger.clone(),
                    storage: Arc::clone(&storage),
                    debug_config: Arc::clone(&debug_config),
                    mode: friends_mode,
                })
                .max_decoding_message_size(MAX_MESSAGE),
                logger.clone(),
                key.clone(),
                Arc::clone(&storage),
            )),
        )
        .add_service(authenticated(
            // A player's report carries their logs (reports.rs keeps them under 6 MB): only
            // a few calls at once, across every connection, read a body that size (after
            // the token is checked, which comes first).
            tower::limit::GlobalConcurrencyLimitLayer::new(MAX_MISC_CALLS).named_layer(
                MiscServer::new(MyMisc {
                    logger: logger.clone(),
                    storage: Arc::clone(&storage),
                    debug_config,
                })
                .max_decoding_message_size(8 * 1024 * 1024),
            ),
            logger.clone(),
            key.clone(),
            Arc::clone(&storage),
        ))
        .add_service(
            // Signing in and registering, before any token: small messages only.
            UsersServer::new(MyUsers {
                logger: logger.clone(),
                storage: Arc::clone(&storage),
                key,
            })
            .max_decoding_message_size(MAX_SIGN_IN_MESSAGE),
        );

    let builder = if enable_admin_services {
        warn!(logger, "Enabling admin services");
        let preshared = base32(&crate::keys::load_or_create(std::path::Path::new(crate::keys::ADMIN_KEY_FILE))?.0);
        // The launcher (which started this server) reads it from stdout; anyone else reads
        // the file, so it doesn't end up in service logs.
        if print_admin_key {
            println!("Admin Key: {preshared}");
        }
        crate::keys::write_secret_text(std::path::Path::new(ADMIN_KEY_TEXT_FILE), &preshared)?;
        info!(logger, "Admin API on; the key is in {ADMIN_KEY_TEXT_FILE}");
        builder
            .add_service(preshared_authentication(
                UsersAdminServer::new(MyUsersAdmin {
                    logger: logger.clone(),
                    storage: Arc::clone(&storage),
                }),
                preshared.clone(),
            ))
            .add_service(preshared_authentication(GamesAdminServer::new(MyGamesAdmin { logger, storage }), preshared))
    } else {
        builder
    };

    builder.serve_with_incoming(incoming(logger_for_incoming, server_addr).await?).await?;
    Ok(())
}

/// Calls running at once on one connection: as many as it may have streams, so none waits
/// behind another. A reverse proxy carries every player's calls over a few connections and
/// opens another once one has all its streams; with fewer running than open, chat's waits
/// (held for up to 25 s) held up everyone's sign-ins and friend lists behind Caddy (0.4.6).
/// A call's body is still only read once its token is checked, and sign-ins' are small.
const MAX_CALLS_PER_CONNECTION: usize = MAX_STREAMS_PER_CONNECTION as usize;
/// What a client may send ahead of what's read, per connection and per stream (HTTP/2 flow
/// control; hyper's default is 1 MB): a connection that hasn't signed in holds at most this,
/// plus the sign-in messages its calls are reading (`MAX_SIGN_IN_MESSAGE` each).
const WINDOW: u32 = 256 * 1024;
/// Streams open at once on one connection (HTTP/2 refuses more).
const MAX_STREAMS_PER_CONNECTION: u32 = 16;
/// How long a call may take, reading its request included (a report's 6 MB on a slow line).
const CALL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);
/// HTTP/2 pings, so a connection whose client is gone is closed, and a live one isn't
/// taken for idle (see `IDLE`).
const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const KEEPALIVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// A connection that sends nothing for this long (not even the answer to a ping) is closed.
const IDLE: std::time::Duration = std::time::Duration::from_secs(90);
const MAX_HEADERS: u32 = 16 * 1024;
/// Largest message for friends calls, and for signing in and registering.
const MAX_MESSAGE: usize = 256 * 1024;
const MAX_SIGN_IN_MESSAGE: usize = 64 * 1024;
/// `Misc` calls (reports, logs) running at once, across every connection.
const MAX_MISC_CALLS: usize = 16;
/// Connections at once, and from one address (not counted per address for a reverse proxy
/// on this machine: everything through it comes from its address).
const MAX_CONNECTIONS: usize = 1024;
const MAX_CONNECTIONS_PER_IP: usize = 64;

/// The API's connections: refused beyond [`MAX_CONNECTIONS`] (or [`MAX_CONNECTIONS_PER_IP`]
/// from one address), and closed after [`IDLE`] without a byte from the client.
async fn incoming(logger: Logger, addr: SocketAddr) -> std::io::Result<tokio_stream::wrappers::ReceiverStream<std::io::Result<Limited>>> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let per_ip = quazal::prudp::many_per_ip().unwrap_or(MAX_CONNECTIONS_PER_IP);
    let open = Arc::new(crate::simple_http::Open::new(MAX_CONNECTIONS.max(per_ip), per_ip));
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    // E.g. out of file descriptors: back off instead of stopping.
                    warn!(logger, "API: accept failed: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            let ip = peer.ip();
            let per_ip = Some(ip).filter(|ip| !crate::rate_limit::is_proxy(*ip));
            let Some(slot) = open.take(per_ip, true) else {
                if crate::clients::worth_saying(&format!("api-connections/{}", crate::rate_limit::bucket_of(ip))) {
                    warn!(logger, "API: too many connections; refusing {ip}'s (said once an hour)");
                }
                continue;
            };
            let _ = stream.set_nodelay(true);
            let limited = Limited {
                inner: stream,
                idle: Box::pin(tokio::time::sleep(IDLE)),
                _slot: slot,
            };
            if tx.send(Ok(limited)).await.is_err() {
                return;
            }
        }
    });
    Ok(tokio_stream::wrappers::ReceiverStream::new(rx))
}

/// An API connection: holds its place among the [`MAX_CONNECTIONS`], and fails once the
/// client has sent nothing for [`IDLE`].
struct Limited {
    inner: tokio::net::TcpStream,
    idle: std::pin::Pin<Box<tokio::time::Sleep>>,
    _slot: crate::simple_http::Slot,
}

impl tokio::io::AsyncRead for Limited {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        let before = buf.filled().len();
        match std::pin::Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() > before {
                    let until = tokio::time::Instant::now() + IDLE;
                    self.idle.as_mut().reset(until);
                }
                Poll::Ready(Ok(()))
            }
            Poll::Pending => match self.idle.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "idle connection"))),
                Poll::Pending => Poll::Pending,
            },
            other => other,
        }
    }
}

impl tokio::io::AsyncWrite for Limited {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, bufs: &[std::io::IoSlice<'_>]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// So calls see the client's address (`Request::remote_addr`), as with tonic's own listener.
impl tonic::transport::server::Connected for Limited {
    type ConnectInfo = tonic::transport::server::TcpConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.inner.connect_info()
    }
}

#[cfg(test)]
mod tests {
    /// On a beta's server a non-tester's launcher signs in for linking; the game's add-on is
    /// refused (with a linking-only token it signed in again and again).
    #[test]
    fn only_the_launcher_signs_in_to_link_on_a_betas_server() {
        assert!(super::beta_links_only("launcher/0.5.7"));
        assert!(super::weapon_check_trusted("game/0.5.7") && super::weapon_check_trusted("game/0.5.8-dev"));
        assert!(!super::weapon_check_trusted("game/0.5.6") && !super::weapon_check_trusted("game/0.4.9"));
        assert!(!super::weapon_check_trusted("game/nonsense") && super::weapon_check_trusted(""));
        assert!(!super::beta_links_only("game/0.5.7"));
        assert!(!super::beta_links_only("game/0.5.7-ded.1"));
    }

    /// A beta's test server takes LinkIdentity from a player who isn't a tester yet (their
    /// account's link is how the gate knows them): only that call is marked.
    #[test]
    fn only_the_identity_link_is_marked_for_the_beta_gate() {
        let req = |path: &str| tonic::codegen::http::Request::builder().uri(path).body(()).unwrap();
        assert!(super::mark_link_call(req("/friends.Friends/LinkIdentity")).extensions().get::<super::LinkCall>().is_some());
        for other in [
            "/friends.Friends/Relationships",
            "/friends.Friends/UnlinkIdentity",
            "/misc.Misc/BetaSwitches",
            "/friends.Friends/LinkIdentityX",
        ] {
            assert!(super::mark_link_call(req(other)).extensions().get::<super::LinkCall>().is_none(), "{other}");
        }
    }

    /// A crash keeps its run's release as its log said it, when that's a release name.
    #[test]
    fn a_crash_release_is_a_release_name() {
        assert_eq!(super::crash_release("0.5.3").as_deref(), Some("0.5.3"));
        assert_eq!(super::crash_release(" 0.5.5-dev ").as_deref(), Some("0.5.5-dev"));
        for not in ["", "latest", "0.5.3; drop table", "9.9.9.9.9.9.9.9.9.9.9.9.9.9.9.9.9.9.9"] {
            assert_eq!(super::crash_release(not), None, "{not:?}");
        }
    }

    use super::check_username;
    use super::check_username_form;

    #[test]
    fn names_need_a_letter_or_digit() {
        assert!(check_username("Kiwi_2").is_ok());
        assert!(check_username("k.").is_ok());
        for name in ["-", "..", "_", "._-", ""] {
            assert!(check_username(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn names_cant_have_admin_or_5th_echelon_in_them() {
        for name in [
            "Admin",
            "xX_Admin_Xx",
            "TheAdministrator",
            "Adm1n",
            "4dmin",
            "Admln",
            "server_admin",
            "5th-echelon",
            "5thEchelon_Team",
            "5th.Echelon",
            "FifthEchelon",
            "5th_3chelon",
            "Kiwi5thEchelon",
        ] {
            assert!(check_username(name).is_err(), "{name:?}");
            assert!(check_username_form(name).is_err(), "an admin's rename can't grant {name:?}");
        }
        for name in ["Kiwi_2", "Adam", "Echelon", "Fifth", "Sam_Fisher", "Admiral", "5thWave"] {
            assert!(check_username(name).is_ok(), "{name:?}");
        }
    }

    #[test]
    fn names_follow_the_chat_rules() {
        // Swearing and crude names are allowed; slurs, hate and web addresses aren't.
        assert!(check_username("SirCooms").is_ok());
        assert!(check_username("Shitstorm").is_ok());
        let slur: String = "regg1n".chars().rev().collect();
        assert_eq!(check_username(&format!("{slur}_x")), Err(moderation::NameRefused::Offensive.says()));
        assert_eq!(check_username_form(&format!("{slur}_x")), Ok(()), "an admin's rename decides");
        assert_eq!(check_username("evil.com"), Err("Names can't be web addresses. Try another one."));
        // Checked by the admins: allowed.
        super::set_rules(moderation::Rules::new([&*format!("{slur}_x")], [], true));
        assert!(check_username(&format!("{slur}_x")).is_ok());
        super::set_rules(moderation::Rules::new(super::ALLOWED_NAMES.iter().copied(), [], true));
        // A player's name the word list flags, which the admins checked.
        assert!(check_username("Bedunga").is_ok());
    }
}

/// A crash's place as the add-on writes it: `module+0xhex` (a module's file name), or a bare
/// `0xhex` address outside any module. Nothing else (it names the Crashes page's groups and
/// its alerts).
fn crash_place(place: &str) -> bool {
    let hex = |h: &str| (1..=8).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit());
    match place.split_once("+0x") {
        Some((module, offset)) => (1..=64).contains(&module.len()) && module.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) && hex(offset),
        None => place.strip_prefix("0x").is_some_and(hex),
    }
}

/// A silent end's place as the add-on and launcher write it (`crash_log::silent_end`): the
/// game's executable (`Blacklist_DX11_game.exe`), or nothing when the log didn't name it.
fn silent_end_place(place: &str) -> bool {
    place.is_empty()
        || ((1..=64).contains(&place.len()) && place.to_ascii_lowercase().ends_with(".exe") && place.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')))
}

#[cfg(test)]
mod player_hours_tests {
    use std::sync::Arc;

    use server_api::misc::misc_server::Misc as _;
    use server_api::misc::PlayerHoursRequest;
    use tonic::Request;

    /// R2's PlayerHours: by name ignoring case, unknown names left out, at most 16, signed in.
    #[test]
    fn player_hours_answers_known_names_only() {
        let (storage, dir) = crate::storage::tests::temp_storage("player-hours");
        storage.register_user("Ada", "pw", Some("Ada-UBI")).unwrap();
        let ada = storage.find_user_id_by_name("Ada").unwrap().unwrap();
        assert!(crate::storage::run(storage.add_match_seconds("Ada", 11 * 3600 + 59)).unwrap().unwrap());
        let misc = super::MyMisc {
            logger: slog::Logger::root(slog::Discard, slog::o!()),
            storage: Arc::new(storage),
            debug_config: Arc::new(dedicated_server_config::DebugConfig::default()),
        };
        let ask = |names: Vec<&str>, signed_in: bool| {
            let mut r = Request::new(PlayerHoursRequest {
                names: names.into_iter().map(String::from).collect(),
            });
            if signed_in {
                r.metadata_mut().insert("user_id", ada.to_string().parse().unwrap());
            }
            r
        };
        let call = |r| crate::storage::run(misc.player_hours(r)).unwrap();
        let got = call(ask(vec!["ADA", "nobody"], true)).unwrap().into_inner().players;
        assert_eq!(got.len(), 1, "an unknown name left out");
        assert_eq!(
            (got[0].name.as_str(), got[0].hours, got[0].stone.as_str()),
            ("Ada", 11, "Amethyst"),
            "its own spelling, whole hours"
        );
        let seventeen = vec!["x"; 17];
        assert_eq!(call(ask(seventeen, true)).unwrap_err().code(), tonic::Code::InvalidArgument);
        assert_eq!(call(ask(vec!["Ada"], false)).unwrap_err().code(), tonic::Code::Unauthenticated);
        drop(misc);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod crash_place_tests {
    #[test]
    fn only_a_module_and_offset_or_an_address() {
        assert!(super::crash_place("Blacklist_DX11_game.exe+0x6f205a"));
        assert!(super::crash_place("xaudio2_9.dll+0x3da72"));
        assert!(super::crash_place("0x1e41f20"));
        assert!(!super::crash_place(""));
        assert!(!super::crash_place("[click](https://x.example)+0x1"));
        assert!(!super::crash_place("a b.exe+0x1"));
        assert!(!super::crash_place("x.exe+0x123456789"));
        assert!(!super::crash_place("x.exe+0x12g"));
    }

    /// A silent end (0.5.9's F8) has no address: the game's executable or nothing.
    #[test]
    fn a_silent_ends_place_is_the_exe_or_nothing() {
        assert!(super::silent_end_place("Blacklist_DX11_game.exe"));
        assert!(super::silent_end_place("Blacklist_game.EXE"));
        assert!(super::silent_end_place(""));
        assert!(!super::silent_end_place("Blacklist_DX11_game.exe+0x6f205a"), "an address is a crash's");
        assert!(!super::silent_end_place("d3d9.dll"));
        assert!(!super::silent_end_place("a b.exe"));
        assert!(!super::silent_end_place("[x](https://x.example).exe"));
        assert!(!super::silent_end_place(&format!("{}.exe", "a".repeat(61))));
        // A crash's place is still checked as before, and a silent end's isn't one.
        assert!(!super::crash_place("Blacklist_DX11_game.exe"));
    }
}

/// The game server takes a silent end (0.5.9's F8) as a `crash` request of its own kind, and
/// refuses kinds it doesn't know.
#[cfg(test)]
mod crash_kind_tests {
    use std::sync::Arc;

    use server_api::misc::misc_server::Misc as _;
    use server_api::misc::CrashRequest;
    use tonic::Request;

    #[test]
    fn a_silent_end_is_taken_and_unknown_kinds_are_not() {
        let (storage, dir) = crate::storage::tests::temp_storage("crash-kinds");
        let misc = super::MyMisc {
            logger: slog::Logger::root(slog::Discard, slog::o!()),
            storage: Arc::new(storage),
            debug_config: Arc::new(dedicated_server_config::DebugConfig::default()),
        };
        let ask = |kind: &str, place: &str| {
            let mut r = Request::new(CrashRequest {
                kind: kind.into(),
                at: 1_800_000_000,
                code: "the log just stopped, exit code not known".into(),
                place: place.into(),
                doing: "ran 299 s".into(),
                fatal: true,
                run_release: "0.5.9".into(),
                ..Default::default()
            });
            // An id no other test's window uses (the rate limit is per player, process-wide).
            r.metadata_mut().insert("user_id", "4000000001".parse().unwrap());
            r
        };
        let call = |r| crate::storage::run(misc.crash(r)).unwrap();
        assert!(call(ask("silent_end", "Blacklist_DX11_game.exe")).is_ok());
        assert!(call(ask("silent_end", "")).is_ok(), "the log didn't name the game");
        assert_eq!(call(ask("silent_end", "x.exe+0x1")).unwrap_err().code(), tonic::Code::InvalidArgument);
        assert_eq!(call(ask("exception", "Blacklist_DX11_game.exe")).unwrap_err().code(), tonic::Code::InvalidArgument);
        assert_eq!(call(ask("exit", "")).unwrap_err().code(), tonic::Code::InvalidArgument);
        assert!(call(ask("exception", "Blacklist_DX11_game.exe+0x6f205a")).is_ok());
        drop(misc);
        let _ = std::fs::remove_dir_all(dir);
    }
}

type Window = std::sync::LazyLock<std::sync::Mutex<HashMap<u32, (std::time::Instant, u32)>>>;
/// Crashes and crash-fix counts per player: when the window began, and how many in it.
static CRASHES: Window = std::sync::LazyLock::new(Default::default);
static CRASH_FIXES: Window = std::sync::LazyLock::new(Default::default);
/// A beta's bug reports and after-match answers per member (BP13, BP15).
static BETA_BUGS: Window = std::sync::LazyLock::new(Default::default);
static BETA_RATINGS: Window = std::sync::LazyLock::new(Default::default);

/// Whether one more from `user_id` fits in `most` per `secs` seconds (and counts it).
fn within(window: &Window, user_id: u32, most: u32, secs: u64) -> bool {
    let span = std::time::Duration::from_secs(secs);
    let mut w = window.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if w.len() >= 50_000 {
        w.retain(|_, (since, _)| since.elapsed() < span);
    }
    let entry = w.entry(user_id).or_insert((std::time::Instant::now(), 0));
    if entry.0.elapsed() >= span {
        *entry = (std::time::Instant::now(), 0);
    }
    if entry.1 >= most {
        return false;
    }
    entry.1 += 1;
    true
}

/// A step in a player's wait for a match (match_queue.rs), for the Sessions page: a place taken,
/// left, refused, and what JoinRoom told one in line.
fn queue_event(me: u32, detail: serde_json::Value) {
    crate::session_events::note(crate::session_events::Who::Id(me), "queue", detail);
}
