use std::future::Future;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;

use server_api::chat::chat_client::ChatClient;
use server_api::friends::friends_client::FriendsClient;
use server_api::friends::InviteRequest;
use server_api::friends::JoinNowRequest;
use server_api::friends::JoinNowResponse;
use server_api::friends::JoinRoomRequest;
use server_api::friends::ListRequest;
use server_api::friends::NewMatchRequest;
use server_api::friends::Player;
use server_api::friends::RelationshipsRequest;
use server_api::friends::RelationshipsResponse;
use server_api::friends::SearchRequest;
use server_api::friends::SetSessionRequest;
use server_api::friends::TargetRequest;
use server_api::misc::misc_client::MiscClient;
use server_api::misc::ClientLogLine;
use server_api::misc::ClientLogRequest;
use server_api::misc::ClosingRequest;
use server_api::misc::EventRequest;
use server_api::misc::EventResponse;
use server_api::users::users_client::UsersClient;
use server_api::users::LoginRequest;
use tonic::metadata::Ascii;
use tonic::metadata::MetadataValue;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::instrument;
use tracing::warn;

static TOKEN: Mutex<Option<MetadataValue<Ascii>>> = Mutex::new(None);
/// One sign-in again at a time: every thread whose call the server refused would otherwise
/// sign in again, each new token signing out the calls made with the one before.
static RELOGIN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CREDS: Mutex<Option<(String, String)>> = Mutex::new(None);
/// The account id the server gave us at sign-in (the game's "Ubisoft id").
static ACCOUNT_ID: Mutex<Option<String>> = Mutex::new(None);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    IO(#[from] std::io::Error),
    #[error("Missing URL for the api server")]
    MissingUrl,
    #[error("Transport error: {0}")]
    Transport(#[from] tonic::transport::Error),
    #[error("gRPC error: {0}")]
    GRPCStatus(#[from] tonic::Status),
    #[error("Login failure")]
    LoginFailure,
    #[error("Login failure")]
    InvalidToken(#[from] tonic::metadata::errors::InvalidMetadataValue),
    #[error("Not connected")]
    NotConnected,
    #[error("The server refused this game: {0}")]
    Refused(String),
}

/// Why the server refused this game's sign-in (an outdated client, a ban): nothing is sent
/// to it again until the game restarts (after the launcher updates it). Retrying only got
/// the same answer: Renegade's 0.4.1 game was refused 494 times in half an hour (eu1,
/// 2026-10-06), every call it made adding to the server's log.
static REFUSED: Mutex<Option<String>> = Mutex::new(None);
/// Too many sign-ins: none again until then.
static BACK_OFF_UNTIL: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const BACK_OFF: std::time::Duration = std::time::Duration::from_secs(600);
const BUSY_BACK_OFF: std::time::Duration = std::time::Duration::from_secs(20);

/// Signing in again waits until then, and why (the game's other calls go on): after wrong
/// details ([`WRONG_TRIES`] of them, then [`WRONG_WAIT`]) or the server out of reach (a wait
/// growing with each try, [`UNREACHABLE_WAITS`]). Each success starts over.
static LOGIN_HOLD: Mutex<Option<(std::time::Instant, String)>> = Mutex::new(None);
static WRONG: Mutex<u32> = Mutex::new(0);
static UNREACHABLE: Mutex<u32> = Mutex::new(0);
const WRONG_TRIES: u32 = 3;
const WRONG_WAIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const UNREACHABLE_WAITS: [u64; 6] = [5, 15, 30, 60, 120, 300];

/// Holds signing in for `wait`, saying why.
fn hold_login(wait: std::time::Duration, why: String) {
    error!("{why}; not signing in again for {} s", wait.as_secs());
    *LOGIN_HOLD.lock().unwrap_or_else(PoisonError::into_inner) = Some((std::time::Instant::now() + wait, why));
}

/// The refusal standing, if any: calls give up before reaching the server.
fn refusal() -> Result<(), Error> {
    if let Some(why) = REFUSED.lock().unwrap_or_else(PoisonError::into_inner).clone() {
        return Err(Error::Refused(why));
    }
    if BACK_OFF_UNTIL.lock().unwrap_or_else(PoisonError::into_inner).is_some_and(|t| std::time::Instant::now() < t) {
        return Err(Error::Refused("too many sign-ins; trying again later".into()));
    }
    Ok(())
}

static CONNECTION: OnceLock<tonic::transport::Channel> = OnceLock::new();

async fn create_channel() -> std::result::Result<tonic::transport::Channel, Error> {
    // using get + set here instead of get_or_init/get_or_try_init to support async
    if let Some(channel) = CONNECTION.get() {
        tracing::debug!("Reusing connection {channel:?}");
        return Ok(channel.clone());
    }

    let Some(url) = crate::config::URL.get() else {
        return Err(Error::MissingUrl);
    };
    // Through a relay (0.5.5's SR): the connection goes there over HTTPS, and its Caddy passes the
    // calls on to the server. The server's own name stays the API's for everything else.
    let via = hooks_config::get().and_then(|c| c.networking.api_via.clone());
    let connect_to = match via.as_deref().and_then(|v| url::Url::parse(&format!("https://{v}/")).ok()) {
        Some(relay) => {
            tracing::info!("Reaching {} through the relay {}", url.host_str().unwrap_or_default(), relay.host_str().unwrap_or_default());
            relay
        }
        None => url.clone(),
    };
    let url = &connect_to;
    tracing::debug!("Connecting to {url}");
    let mut endpoint = tonic::transport::Channel::from_shared(url.as_str().to_string()).unwrap(); // this should not fail (ideally) as url is a url::Url which gets converted to an Uri
                                                                                                  // HTTPS when the server has it (the launcher sets the URL from what the server reports).
    if url.scheme() == "https" {
        endpoint = endpoint.tls_config(tonic::transport::ClientTlsConfig::new().with_webpki_roots())?;
    } else if crate::config::api_in_clear(url) {
        // Kept working (a server of the player's own may have no certificate), but said plainly.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                "The API server {} is plain HTTP outside the local network: the password and sign-in token cross the internet unencrypted. Ask its owner for HTTPS.",
                url.host_str().unwrap_or_default()
            )
        });
    }
    let channel = endpoint
        .connect_timeout(std::time::Duration::from_secs(1))
        .timeout(std::time::Duration::from_secs(10))
        .connect()
        .await?;
    tracing::debug!("Connected to {url}");
    if CONNECTION.set(channel).is_err() {
        tracing::warn!("API connection was already set before");
    }
    CONNECTION.get().cloned().ok_or(Error::NotConnected)
}

macro_rules! connect {
    ($client:ident) => {{
        refusal()?;
        let channel = create_channel().await?;
        $client::with_interceptor(channel, move |mut req: tonic::Request<_>| {
            let guard = TOKEN.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(token) = (*guard).as_ref() {
                tracing::debug!("Adding auth token");
                req.metadata_mut().insert("authorization", token.clone());
            }
            Ok(req)
        })
    }};
}

#[derive(Clone)]
pub struct Friend {
    pub id: String,
    pub username: String,
    pub is_online: bool,
    /// Session this friend is currently in; 0 means none.
    pub session_id: u32,
    /// Their session is private and can only be entered through an invitation.
    pub invite_only: bool,
    /// Opaque payload of that session, exactly as the host handed it to Uplay.
    pub session_data: Vec<u8>,
    /// Principal id as Quazal uses it - needed to search for the session this friend is in.
    pub pid: u32,
    /// That session is a private match, not an invite-only party (a server before 0.5.0 never
    /// says so).
    pub private_match: bool,
}

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

pub fn runtime() -> Result<&'static tokio::runtime::Runtime, Error> {
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    // Two workers are plenty for a handful of API calls. A runtime sized to
    // the CPU gave the game dozens of extra threads (31 on a 32-thread CPU,
    // as seen under Wine), next to its own five.
    let _ = RUNTIME.set(tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("fe-api").enable_all().build()?);
    Ok(RUNTIME.get().unwrap())
}

fn run<T>(func: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    let result = runtime()?.block_on(func);
    // Calls whose answers keep getting lost: the launcher goes through a relay next time (SR).
    crate::route_check::note(&result);
    result
}

/// Whether the server refused a call because our token is no longer good
/// (e.g. the server's key changed, or the account was signed in elsewhere).
fn is_signed_out(e: &Error) -> bool {
    matches!(e, Error::GRPCStatus(s) if s.code() == tonic::Code::Unauthenticated)
}

/// Runs `call`; if the server says we're signed out, signs in again with the
/// saved credentials and tries once more. Players only see an error when
/// signing in again fails too (upstream showed "Relogin required" and left
/// it to them).
async fn signed_in<T, F, Fut>(call: F) -> Result<T, Error>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, Error>>,
{
    let used = TOKEN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    match call().await {
        Err(e) if is_signed_out(&e) => {
            info!("Signed out by the server");
            match relogin_after(used).await {
                Ok(()) => call().await,
                // Closed for maintenance (0.5.2): the server's words, not "sign in again".
                Err(Some(closed)) => Err(closed),
                Err(None) => Err(e),
            }
        }
        result => result,
    }
}

pub fn invite_friend(id: &str) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(FriendsClient);

        let request = tonic::Request::new(InviteRequest { id: id.into() });

        client.invite(request).await?;
        Ok(())
    }))
}

/// Asks the server to join a friend's game (`JoinNow`), as a game that starts the join itself
/// (`direct`): into a public match the answer says so and no invitation comes; otherwise our
/// game joins on its next event poll, with the invitation. Returns the server's answer
/// (status + why-not), for the overlay to show.
pub fn join_friend(id: &str) -> Result<JoinNowResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(FriendsClient);
        let request = tonic::Request::new(JoinNowRequest { id: id.into(), direct: true });
        Ok(client.join_now(request).await?.into_inner())
    }))
}

/// Joins a public match picked from the overlay's list by its room (`JoinRoom`), as a game
/// that starts the join itself (`direct`; an older server sends its host's invitation on our
/// next event poll instead); the answer names that host (`host_id`).
pub fn join_room(room: u32) -> Result<JoinNowResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(FriendsClient);
        Ok(client.join_room(tonic::Request::new(JoinRoomRequest { room, direct: true })).await?.into_inner())
    }))
}

/// Asks for a new match (`NewMatch`), or takes it back: our quick match searches find nothing
/// until we host one. How long it holds, in seconds.
pub fn new_match(on: bool) -> Result<u32, Error> {
    run(signed_in(|| async {
        let mut client = connect!(FriendsClient);
        Ok(client.new_match(tonic::Request::new(NewMatchRequest { on })).await?.into_inner().seconds)
    }))
}

/// Tells the server what our game saw of the others moving (F9 witness reports, research).
pub fn witness(seen: Vec<server_api::misc::Witnessed>, pawns: u32, named: u32) {
    let result = run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        client
            .witness(tonic::Request::new(server_api::misc::WitnessRequest { seen: seen.clone(), pawns, named }))
            .await?;
        Ok(())
    }));
    if let Err(e) = result {
        tracing::warn!("Telling the server what we saw failed: {e}");
    }
}

/// Sends the player's server a match recording (the replay research): its id there, or why not.
pub fn recording(data: Vec<u8>) -> Result<String, String> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        let answer = client.recording(tonic::Request::new(server_api::misc::RecordingRequest { data: data.clone() })).await?;
        Ok(answer.into_inner().id)
    }))
    .map_err(|e| e.to_string())
}

/// Tells the server what a fair-play check found (F7, F8): report only. Failures are logged.
pub fn fair_play_check(check: &str, detail: &str, value: f64, wine: bool) {
    let (check, detail) = (check.to_string(), detail.to_string());
    let send = async move {
        signed_in(|| async {
            let mut client = connect!(MiscClient);
            client
                .fair_play_check(tonic::Request::new(server_api::misc::FairPlayCheckRequest {
                    check: check.clone(),
                    detail: detail.clone(),
                    value,
                    wine,
                }))
                .await?;
            Ok(())
        })
        .await
    };
    // From inside another call to the server (the weapons check runs while the match state is
    // being sent), blocking would panic: "Cannot start a runtime from within a runtime" (0.5.2,
    // MackyWacky's co-op game, which froze after it once). Sent alongside then, not waited for.
    if tokio::runtime::Handle::try_current().is_ok() {
        if let Ok(rt) = runtime() {
            rt.spawn(async move {
                if let Err(e) = send.await {
                    tracing::warn!("Telling the server a fair-play check failed: {e}");
                }
            });
        }
        return;
    }
    if let Err(e) = run(send) {
        tracing::warn!("Telling the server a fair-play check failed: {e}");
    }
}

/// Whether the game is signed in to its server (a token to call with).
pub fn has_token() -> bool {
    TOKEN.lock().unwrap_or_else(PoisonError::into_inner).is_some()
}

/// Sends the server a crash or freeze from the last run's log (crash_report.rs).
pub fn crash(request: server_api::misc::CrashRequest) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        client.crash(tonic::Request::new(request.clone())).await?;
        Ok(())
    }))
}

/// Sends the server what the crash fixes did (fix_stats.rs).
pub fn crash_fixes(request: server_api::misc::CrashFixesRequest) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        client.crash_fixes(tonic::Request::new(request.clone())).await?;
        Ok(())
    }))
}

/// Who we can report: in our match now, or in one in the last 30 minutes (F5).
pub fn match_players() -> Result<Vec<server_api::misc::MatchPlayer>, Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        Ok(client
            .match_players(tonic::Request::new(server_api::misc::MatchPlayersRequest {}))
            .await?
            .into_inner()
            .players)
    }))
}

/// The beta this server is the test server of, if any (0.5.7's BP16): its build's known issues
/// and what to test. A normal server answers with `beta` false.
pub fn beta_info() -> Result<server_api::misc::BetaInfoResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        Ok(client.beta_info(tonic::Request::new(server_api::misc::BetaInfoRequest {})).await?.into_inner())
    }))
}

/// Each player's connection in a room this game is in (0.5.7, for a lobby list): relayed or
/// direct, through which relay, and their round trip to the server; room 0 is the match room,
/// else the party's; from 0.5.9 servers, the caller's estimated ping to each (the overlay's
/// Match and Friends tabs).
pub fn room_connections(room: u32) -> Result<server_api::misc::RoomConnectionsResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        Ok(client
            .room_connections(tonic::Request::new(server_api::misc::RoomConnectionsRequest { room }))
            .await?
            .into_inner())
    }))
}

/// This player's Quick match search as the server sees it (0.5.7's R9): searching, for how
/// long, and what the last search found and left out. Not used by the overlay yet: for builds
/// that show it.
#[allow(dead_code)]
pub fn search_status() -> Result<server_api::misc::SearchStatusResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        Ok(client.search_status(tonic::Request::new(server_api::misc::SearchStatusRequest {})).await?.into_inner())
    }))
}

/// Players online on the server and in matches (0.5.7's R15). Not used by the overlay yet.
#[allow(dead_code)]
pub fn online_counts() -> Result<server_api::misc::OnlineCountsResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        Ok(client.online_counts(tonic::Request::new(server_api::misc::OnlineCountsRequest {})).await?.into_inner())
    }))
}

/// Why this player's last sign-in was refused or their session ended (0.5.8's R17). Not used by
/// the overlay yet: for builds that show it.
#[allow(dead_code)]
pub fn last_refusal() -> Result<server_api::misc::LastRefusalResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        Ok(client.last_refusal(tonic::Request::new(server_api::misc::LastRefusalRequest {})).await?.into_inner())
    }))
}

/// Reads or sets this player's search options (0.5.8's R10). Not used by the overlay yet.
#[allow(dead_code)]
pub fn search_options(request: server_api::misc::SearchOptionsRequest) -> Result<server_api::misc::SearchOptionsResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        Ok(client.search_options(tonic::Request::new(request.clone())).await?.into_inner())
    }))
}

/// The seat a lost connection left in a match, read (`now` false) or taken back (0.5.8's R12).
/// Not used by the overlay yet.
#[allow(dead_code)]
pub fn rejoin(now: bool) -> Result<server_api::misc::RejoinResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        Ok(client.rejoin(tonic::Request::new(server_api::misc::RejoinRequest { now })).await?.into_inner())
    }))
}

/// Match hours and stones of up to 16 players by name, with the server's stone bands (R2,
/// 0.5.7's R16). Not used by the overlay yet.
#[allow(dead_code)]
pub fn player_hours(names: Vec<String>) -> Result<server_api::misc::PlayerHoursResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        Ok(client
            .player_hours(tonic::Request::new(server_api::misc::PlayerHoursRequest { names: names.clone() }))
            .await?
            .into_inner())
    }))
}

/// A beta tester's bug report or a match's quick questions (0.5.7's BP13, BP15).
pub fn beta_report(request: server_api::misc::BetaReportRequest) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        client.beta_report(tonic::Request::new(request.clone())).await?;
        Ok(())
    }))
}

/// Reports a player we played with lately to the network's admins (F5).
pub fn report_player(id: &str, reason: &str, text: &str, chat_lines: Vec<String>) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        client
            .report_player(tonic::Request::new(server_api::misc::ReportPlayerRequest {
                id: id.to_string(),
                reason: reason.to_string(),
                text: text.to_string(),
                chat_lines: chat_lines.clone(),
            }))
            .await?;
        Ok(())
    }))
}

/// Tells the server this game showed player number `peer` (or account `account`, when known) as
/// `shown`, which isn't (or may not be) the name it has for them (match_chat.rs, net_names.rs;
/// 0.5.6's N1). Failures are only logged.
pub fn name_seen(peer: u32, shown: &str, account: u32) {
    let result = run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        client
            .name_seen(tonic::Request::new(server_api::misc::NameSeenRequest {
                peer,
                shown: shown.to_string(),
                account,
            }))
            .await?;
        Ok(())
    }));
    if let Err(e) = result {
        tracing::warn!("Saying a name shown failed: {e}");
    }
}

/// Tells the server the game gave up on a join without getting into the match (game_state.rs):
/// it takes the player out of that room and tells them why. Failures are only logged.
pub fn join_never_got_in() {
    let result = run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        client.join_never_got_in(tonic::Request::new(server_api::misc::JoinNeverGotInRequest {})).await?;
        Ok(())
    }));
    if let Err(e) = result {
        tracing::warn!("Telling the server the join didn't get in failed: {e}");
    }
}

/// Tells the server which players Storm couldn't reach (unreachable.rs, 0.5.5's JC4): it finds
/// who they are and moves one that two players' games couldn't reach to the relay. Failures are
/// only logged.
pub fn unreachable_peers(peers: Vec<server_api::misc::UnreachablePeer>) {
    let result = run(signed_in(|| {
        let peers = peers.clone();
        async move {
            let mut client = connect!(MiscClient);
            client.unreachable_peers(tonic::Request::new(server_api::misc::UnreachablePeersRequest { peers })).await?;
            Ok(())
        }
    }));
    if let Err(e) = result {
        tracing::warn!("Telling the server which players couldn't be reached failed: {e}");
    }
}

/// Tells the server whether this game's match is under way (round_state.rs): it leaves a match
/// its host says is under way out of searches. Failures are only logged.
pub fn match_state(under_way: bool, state: &str, settings: &std::collections::BTreeMap<String, f32>, round_result: &std::collections::BTreeMap<String, f32>) {
    let result = run(signed_in(|| async {
        let mut client = connect!(MiscClient);
        let response = client
            .match_state(tonic::Request::new(server_api::misc::MatchStateRequest {
                under_way,
                state: state.to_string(),
                settings: settings.iter().map(|(k, v)| (k.clone(), *v)).collect(),
                // Who's on which side (the launcher's Matches tab).
                team: crate::roster::current()
                    .into_iter()
                    .map(|(name, side)| server_api::misc::TeamPlayer { name, side: side.into() })
                    .collect(),
                peer: crate::pawns::own_peer(),
                // The weapon archetypes' hashes (W1), when they're due.
                weapons: crate::weapons::for_match_state(under_way),
                round_result: round_result.iter().map(|(k, v)| (k.clone(), *v)).collect(),
                xp: crate::round_state::profile_xp().unwrap_or(0),
            }))
            .await?
            .into_inner();
        // The room's map, by the server's name for it (the level's isn't readable).
        crate::round_state::set_server_map(&response.map);
        // The other players' names by their numbers: theirs aren't in this game's memory.
        if !response.peers.is_empty() {
            crate::pawns::set_peer_names(response.peers.into_iter().map(|p| (p.peer, p.name)).collect());
        }
        Ok(())
    }));
    if let Err(e) = result {
        tracing::warn!("Telling the server the match state failed: {e}");
    }
}

/// The friend list, giving up after `limit` (the game waits on it).
pub fn list_friends_within(limit: std::time::Duration) -> Result<Vec<Friend>, Error> {
    runtime()?.block_on(async { tokio::time::timeout(limit, async { list_friends_async().await }).await.map_err(|_| Error::NotConnected)? })
}

async fn list_friends_async() -> Result<Vec<Friend>, Error> {
    signed_in(|| async {
        let mut client = connect!(FriendsClient);

        let request = tonic::Request::new(ListRequest {});

        let response = client.list(request).await?.into_inner();
        // Kept (as the last list) and logged: bounded here, whatever the server sends.
        Ok(response
            .friends
            .into_iter()
            .take(crate::uplay_r1_loader::MAX_FRIENDS)
            .map(|f| Friend {
                id: f.id,
                username: f.username,
                is_online: f.is_online,
                session_id: f.session_id,
                invite_only: f.invite_only,
                session_data: crate::uplay_r1_loader::session_data_for_game(f.session_data),
                pid: f.pid,
                private_match: f.private_match,
            })
            .collect())
    })
    .await
}

/// A session announcement for [`announce_game_session`].
type Announcement = (Option<u32>, bool, Vec<u8>);

/// Queues a session announcement (see [`set_game_session`]) for a background
/// thread, in order, so the game thread that calls `UPLAY_USER_SetGameSession`
/// never waits on the network.
pub fn announce_game_session(session_id: Option<u32>, invite_only: bool, session_data: &[u8]) {
    crate::game_state::session(session_id, invite_only);
    static QUEUE: OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<Announcement>>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Announcement>();
        let spawned = std::thread::Builder::new().name("session-announcer".into()).spawn(move || {
            for (session_id, invite_only, data) in rx {
                match set_game_session(session_id, invite_only, &data) {
                    Ok(()) => tracing::info!("Session {session_id:?} announced (invite_only={invite_only})"),
                    // Not fatal: invitations into this session won't work, the rest does.
                    Err(e) => tracing::error!("Announcing session {session_id:?} failed: {e:?}"),
                }
            }
        });
        if let Err(e) = spawned {
            tracing::error!("Couldn't start the session announcer: {e}");
        }
        std::sync::Mutex::new(tx)
    });
    if let Ok(tx) = queue.lock() {
        let _ = tx.send((session_id, invite_only, session_data.to_vec()));
    }
}

/// Publishes the session this player is in, so it reaches their friends' friend lists.
///
/// `session_id` of `None` clears the advertisement. Called from
/// `UPLAY_USER_SetGameSession` / `UPLAY_USER_ClearGameSession`.
pub fn set_game_session(session_id: Option<u32>, invite_only: bool, session_data: &[u8]) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(FriendsClient);

        let request = tonic::Request::new(SetSessionRequest {
            session_id: session_id.unwrap_or(0),
            invite_only,
            session_data: session_data.to_vec(),
        });

        client.set_session(request).await?;
        Ok(())
    }))
}

/// This PC's hardware ids, found once (under Wine or Proton, the Linux machine's).
fn hardware() -> &'static hwid::Hardware {
    static FOUND: std::sync::OnceLock<hwid::Hardware> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| {
        let found = hwid::collect(hooks_config::running_under_wine());
        let kinds = found.kinds();
        info!(
            "Hardware ids for sign-in: {} ({}){}",
            kinds.len(),
            kinds.join(", "),
            found.vm.as_ref().map(|v| format!(", a {v} virtual machine")).unwrap_or_default()
        );
        found
    })
}

/// The salt for the hardware hashes on the server signed in to: uplay.toml's (its `ServerId`,
/// else the API's host name), the launcher's for the same server ([`hooks_config::hardware_salt`]).
fn hardware_salt() -> String {
    match (hooks_config::get(), crate::config::URL.get()) {
        (Some(cfg), Some(url)) => hooks_config::hardware_salt(cfg.server_id.as_deref(), url),
        (Some(cfg), None) => cfg.hardware_salt(),
        (None, Some(url)) => hooks_config::hardware_salt(None, url),
        (None, None) => hooks_config::hardware_salt(None, &hooks_config::default().api_server),
    }
}

async fn login_async(username: &str, password: &str) -> Result<(), Error> {
    {
        let mut guard = CREDS.lock().unwrap_or_else(PoisonError::into_inner);
        // Other details than those refused: tried at once.
        if guard.as_ref().is_some_and(|(u, p)| u != username || p != password) {
            *WRONG.lock().unwrap_or_else(PoisonError::into_inner) = 0;
            let _ = LOGIN_HOLD.lock().unwrap_or_else(PoisonError::into_inner).take();
        }
        *guard = Some((String::from(username), String::from(password)));
    }
    if let Some((until, why)) = LOGIN_HOLD
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .filter(|(until, _)| std::time::Instant::now() < *until)
    {
        let _ = until;
        return Err(Error::Refused(why));
    }

    // No connection at all is the server out of reach too: the same growing wait.
    if let Err(e) = create_channel().await {
        let tries = {
            let mut n = UNREACHABLE.lock().unwrap_or_else(PoisonError::into_inner);
            *n += 1;
            *n
        };
        let wait = UNREACHABLE_WAITS[(tries as usize - 1).min(UNREACHABLE_WAITS.len() - 1)];
        hold_login(
            std::time::Duration::from_secs(wait),
            format!("Couldn't connect to the server to sign in ({e}, {tries} times)"),
        );
        return Err(e);
    }
    let mut client = connect!(UsersClient);
    // The game's files, hashed (D0): waited for, as a sign-in without them stands for the game
    // (a beta's server refuses a game that didn't say them).
    let files = crate::file_check::ready(crate::file_check::WAIT).await;
    if files.is_none() {
        warn!("Signing in without the game's files: not read yet");
    }

    let request = tonic::Request::new(LoginRequest {
        username: String::from(username),
        password: String::from(password),
        // Servers refuse clients older than they allow, and let the game sign in only after
        // a current one has.
        client: concat!("game/", env!("FE_RELEASE")).into(),
        build: BUILD.get().cloned().unwrap_or_default(),
        // This PC's hardware ids, hashed (F10: a ban holds for the PC too), salted for this
        // server as the launcher salts them (its id from uplay.toml, else its host name), so
        // they mean nothing to any other.
        hardware: hardware()
            .ids(&hardware_salt())
            .into_iter()
            .map(|i| server_api::users::HardwareId {
                kind: i.kind.to_string(),
                hash: i.hash,
            })
            .collect(),
        vm: hardware().vm.clone().unwrap_or_default(),
        // The session key the NAT ticket and relay pass then name (G6).
        nat_key: crate::hooks::nat::session_key().public_key().to_vec(),
        graphics: crate::overlay::Engine::detect().map(crate::overlay::Engine::name).unwrap_or_default().into(),
        nat_off: crate::hooks::nat::is_off(),
        // The game's files, hashed (D0).
        files: files
            .map(|f| {
                f.hashed
                    .iter()
                    .map(|h| server_api::users::GameFile {
                        name: h.name.clone(),
                        size: h.size,
                        sha256: h.sha256.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        other_files: files.map(|f| f.others.clone()).unwrap_or_default(),
        // The launcher's pings to the relays (G3: the matchmaking server's estimate of how far
        // apart two players are).
        relay_pings: crate::hooks::nat::relay_pings()
            .iter()
            .map(|(relay, ms)| server_api::users::RelayPing { relay: relay.clone(), ms: *ms })
            .collect(),
    });

    debug!("logging in");
    let response = match client.login(request).await {
        Ok(response) => response.into_inner(),
        // This client is older than the server allows (the game won't be let in either), or
        // the account is banned: asking again changes nothing until the game restarts.
        Err(status) if matches!(status.code(), tonic::Code::FailedPrecondition | tonic::Code::PermissionDenied) => {
            error!("The server refused this client: {}; not signing in again until the game restarts", status.message());
            crate::community::say(status.message().to_string(), true);
            *REFUSED.lock().unwrap_or_else(PoisonError::into_inner) = Some(status.message().to_string());
            return Err(status.into());
        }
        // Too many sign-ins: a long wait. The server merely busy (its database, for a moment)
        // answers the same code: a short one, or a hiccup would silence the game for minutes.
        Err(status) if status.code() == tonic::Code::ResourceExhausted => {
            let wait = if status.message().to_lowercase().contains("too many") {
                BACK_OFF
            } else {
                BUSY_BACK_OFF
            };
            error!("Sign-in refused: {}; trying again in {} s", status.message(), wait.as_secs());
            *BACK_OFF_UNTIL.lock().unwrap_or_else(PoisonError::into_inner) = Some(std::time::Instant::now() + wait);
            return Err(status.into());
        }
        // The server never answered: a timeout, or the connection dropped or reset. Not a
        // refusal, so the launcher doesn't ask about one (it reads "Sign-in failed:" as that).
        Err(status)
            if matches!(
                status.code(),
                tonic::Code::Unavailable | tonic::Code::DeadlineExceeded | tonic::Code::Cancelled | tonic::Code::Unknown
            ) =>
        {
            let tries = {
                let mut n = UNREACHABLE.lock().unwrap_or_else(PoisonError::into_inner);
                *n += 1;
                *n
            };
            let wait = UNREACHABLE_WAITS[(tries as usize - 1).min(UNREACHABLE_WAITS.len() - 1)];
            hold_login(
                std::time::Duration::from_secs(wait),
                format!("Couldn't reach the server to sign in ({}, {tries} times)", status.message()),
            );
            return Err(status.into());
        }
        // Wrong details: three tries, then half an hour off (other details are tried at once).
        Err(status) if matches!(status.code(), tonic::Code::Unauthenticated | tonic::Code::NotFound) => {
            error!("Sign-in failed: {}", status.message());
            let tries = {
                let mut n = WRONG.lock().unwrap_or_else(PoisonError::into_inner);
                *n += 1;
                *n
            };
            if tries >= WRONG_TRIES {
                *WRONG.lock().unwrap_or_else(PoisonError::into_inner) = 0;
                hold_login(WRONG_WAIT, format!("The server refused this account's details {tries} times"));
            }
            return Err(status.into());
        }
        Err(status) => {
            error!("Sign-in failed: {}", status.message());
            return Err(status.into());
        }
    };
    // Through to the server: each hold starts over.
    *UNREACHABLE.lock().unwrap_or_else(PoisonError::into_inner) = 0;
    if !response.error.is_empty() {
        error!("Login error: {}", response.error);
        return Err(Error::LoginFailure);
    } else if !response.token.is_empty() {
        info!("Login successful");
        let _ = CLOSED.lock().unwrap_or_else(PoisonError::into_inner).take();
        *WRONG.lock().unwrap_or_else(PoisonError::into_inner) = 0;
        let _ = LOGIN_HOLD.lock().unwrap_or_else(PoisonError::into_inner).take();
        crate::uplay_r1_loader::signed_in();
        {
            let mut guard = TOKEN.lock().unwrap_or_else(PoisonError::into_inner);
            *guard = Some(response.token.parse()?);
        }
        // The NAT helper registers this game under our name only with this ticket.
        crate::hooks::set_nat_ticket(&response.nat_ticket);
        // At a relay other than the server's own, this pass gets a ticket of its own.
        crate::hooks::set_relay_pass(&response.relay_pass);
        // The server saw our reliable sign-in replies go unacknowledged: the launcher can
        // sign this network in through the relay next time.
        if response.sign_in_stalled {
            crate::route_check::sign_in_stalled();
        }
        // The game copies it into a 64-byte buffer: only a short, plain id is taken.
        match response.user.map(|u| u.id).filter(|id| !id.is_empty()) {
            Some(id) if is_plain_id(&id) => *ACCOUNT_ID.lock().unwrap_or_else(PoisonError::into_inner) = Some(id),
            Some(_) => error!("The server sent an account id the game can't take; keeping the one from the settings"),
            None => {}
        }
    }
    Ok(())
}

pub use hooks_config::text::is_plain_id;

/// The account id the server knows us by, once signed in. The game should
/// use this, not whatever the settings file says.
pub fn account_id() -> Option<String> {
    ACCOUNT_ID.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// A change to how we stand to another player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FriendChange {
    Request,
    Accept,
    Decline,
    Remove,
    Block,
    Unblock,
}

/// Our friends, friend requests both ways and blocks.
pub fn relationships() -> Result<RelationshipsResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(FriendsClient);
        Ok(client.relationships(tonic::Request::new(RelationshipsRequest {})).await?.into_inner())
    }))
}

/// Players whose name contains `query`, or who's online for an empty one.
pub fn search_players(query: &str) -> Result<Vec<Player>, Error> {
    run(signed_in(|| async {
        let mut client = connect!(FriendsClient);
        let request = tonic::Request::new(SearchRequest { query: query.into() });
        Ok(client.search(request).await?.into_inner().players)
    }))
}

/// Changes how we stand to the player with account id `id` (none known, from chat: by their
/// identity, never by a name, which may be another account's here).
pub fn change_friend(change: FriendChange, id: &str, identity: &str) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(FriendsClient);
        let request = tonic::Request::new(TargetRequest {
            id: id.into(),
            username: String::new(),
            identity: if id.is_empty() { identity.into() } else { String::new() },
        });
        match change {
            FriendChange::Request => client.request(request).await?,
            FriendChange::Accept => client.accept(request).await?,
            FriendChange::Decline => client.decline(request).await?,
            FriendChange::Remove => client.remove(request).await?,
            FriendChange::Block => client.block(request).await?,
            FriendChange::Unblock => client.unblock(request).await?,
        };
        Ok(())
    }))
}

/// The name we signed in with, once login has been attempted.
pub fn username() -> Option<String> {
    CREDS.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|(username, _)| username.clone())
}

#[instrument(skip(password))]
pub fn login(username: &str, password: &str) -> Result<(), Error> {
    run(login_async(username, password))
}

#[instrument]
pub async fn event() -> Result<EventResponse, Error> {
    signed_in(|| async {
        let mut client = connect!(MiscClient);

        // This game shows the server's notices (a join that failed, and why) in its overlay.
        let request = tonic::Request::new(EventRequest { notices: true });

        Ok(client.event(request).await?.into_inner())
    })
    .await
}

/// Sends the game's diagnostics (diagnostics.rs). Not before the game signed in: there's
/// nobody to send them as.
pub async fn client_log(lines: Vec<ClientLogLine>, dropped: u32, full_logs: bool) -> Result<server_api::misc::ClientLogResponse, Error> {
    if TOKEN.lock().unwrap_or_else(PoisonError::into_inner).is_none() {
        return Err(Error::NotConnected);
    }
    signed_in(|| {
        let lines = lines.clone();
        async move {
            let mut client = connect!(MiscClient);
            Ok(client.client_log(tonic::Request::new(ClientLogRequest { lines, dropped, full_logs })).await?.into_inner())
        }
    })
    .await
}

/// Tells the server the game is closing normally (Misc.Closing), so its connection going
/// isn't taken for a drop or a restart. From `UPLAY_Quit`, on the game's way out: one try
/// with the token it has (no signing in again), given up after `limit` so the quit is never
/// held up. Never from the DLL's unload (the loader lock: nothing that waits).
pub fn closing(limit: std::time::Duration) {
    if TOKEN.lock().unwrap_or_else(PoisonError::into_inner).is_none() {
        return;
    }
    let Ok(rt) = runtime() else { return };
    let sent = rt.block_on(async {
        tokio::time::timeout(limit, async {
            let mut client = connect!(MiscClient);
            client.closing(tonic::Request::new(ClosingRequest {})).await?;
            Ok::<_, Error>(())
        })
        .await
    });
    match sent {
        Ok(Ok(())) => info!("Told the server the game is closing"),
        Ok(Err(e)) => debug!("Couldn't tell the server the game is closing: {e}"),
        Err(_) => debug!("Couldn't tell the server the game is closing in time"),
    }
}

/// Sends a report as the game (its log, when the server asked for it: diagnostics.rs).
pub async fn report(report: server_api::misc::ReportRequest) -> Result<String, Error> {
    signed_in(|| {
        let report = report.clone();
        async move {
            let mut client = connect!(MiscClient);
            Ok(client.report(tonic::Request::new(report)).await?.into_inner().id)
        }
    })
    .await
}

/// The SHA-256 (hex) of this DLL's own file, sent when the game signs in: servers tell the
/// project's signed releases from other builds by it ([`set_build`]).
static BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Hashes the DLL at `path` for [`BUILD`] (at start; left empty if it can't be read).
pub fn set_build(path: &std::path::Path) {
    use sha2::Digest as _;
    if let Ok(bytes) = std::fs::read(path) {
        let _ = BUILD.set(format!("{:x}", sha2::Sha256::digest(bytes)));
    }
}

/// Signs in again with the saved credentials.
#[instrument]
pub async fn relogin() -> bool {
    let used = TOKEN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    relogin_after(used).await.is_ok()
}

/// Signs in again, unless another call already did since `used` (the token a refused call
/// went out with): then that token is the one to use. The token in use stays until a new one
/// replaces it; clearing it first sent the game's other calls out without one ("Missing
/// authorization" on eu1, seconds after each sign-in).
async fn relogin_after(used: Option<MetadataValue<Ascii>>) -> Result<(), Option<Error>> {
    let _one = RELOGIN.lock().await;
    let now = TOKEN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if now.is_some() && now != used {
        return Ok(());
    }
    let Some((username, password)) = CREDS.lock().unwrap_or_else(PoisonError::into_inner).clone() else {
        return Err(None);
    };
    info!("Signing in again");
    match login_async(&username, &password).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = TOKEN.lock().unwrap_or_else(PoisonError::into_inner).take();
            Err(closed_for_maintenance(&e).map(Error::Refused))
        }
    }
}

/// The server's refusal while a maintenance window keeps all but testers out (0.5.2), in its
/// words ("Closed for maintenance until 21:00 UTC. Only testers can play until then...").
fn closed_for_maintenance(e: &Error) -> Option<String> {
    let text = match e {
        Error::GRPCStatus(s) => s.message(),
        Error::Refused(why) => why.as_str(),
        _ => return None,
    };
    // Also inside a held sign-in's "Couldn't reach the server to sign in (...)".
    let at = text.find("Closed for maintenance")?;
    let mut why = text[at..].trim_end_matches(|c| c == ')' || c == ' ');
    // A held sign-in's count after it (", 5 times").
    if let Some((before, after)) = why.rsplit_once(", ") {
        if after.strip_suffix(" times").is_some_and(|n| n.chars().all(|c| c.is_ascii_digit())) {
            why = before;
        }
    }
    let why = why.to_string();
    *CLOSED.lock().unwrap_or_else(PoisonError::into_inner) = Some(why.clone());
    Some(why)
}

/// The server's last refusal of a sign-in for maintenance, until a sign-in goes through: every
/// call's "signed out" is that meanwhile (the event poll's said "sign in again", alternating
/// with the others' "closed for maintenance": the Surface, 16 Nov 2026).
static CLOSED: Mutex<Option<String>> = Mutex::new(None);

/// Why the server refused this game's sign-in, while it's closed for maintenance.
pub fn closed_now() -> Option<String> {
    CLOSED.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Chat on the player's server (docs/chat.md): whether it's open to them, and what they may do.
pub fn chat_status() -> Result<server_api::chat::StatusResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(ChatClient);
        Ok(client.status(tonic::Request::new(server_api::chat::StatusRequest {})).await?.into_inner())
    }))
}

/// The chat messages for the player after `after`, and who joined or left their lobby after
/// `after_event`: at once, or when one comes, within 8 s (the overlay's calls time out at 10).
pub fn chat_wait(after: i64, after_event: u64) -> Result<server_api::chat::WaitResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(ChatClient);
        let request = tonic::Request::new(server_api::chat::WaitRequest {
            after,
            wait_seconds: 8,
            events: true,
            after_event,
        });
        Ok(client.wait(request).await?.into_inner())
    }))
}

pub fn chat_send(room: server_api::chat::Room, to: &str, text: &str) -> Result<server_api::chat::SendResponse, Error> {
    run(signed_in(|| async {
        let mut client = connect!(ChatClient);
        let request = tonic::Request::new(server_api::chat::SendRequest {
            room: room.into(),
            to: to.into(),
            text: text.into(),
            // From the overlay: the IN GAME tag beside it.
            from_game: true,
        });
        Ok(client.send(request).await?.into_inner())
    }))
}

pub fn chat_history(room: server_api::chat::Room, with: &str) -> Result<Vec<server_api::chat::Message>, Error> {
    run(signed_in(|| async {
        let mut client = connect!(ChatClient);
        let request = tonic::Request::new(server_api::chat::HistoryRequest {
            room: room.into(),
            with: with.into(),
            before: 0,
            limit: 50,
        });
        Ok(client.history(request).await?.into_inner().messages)
    }))
}

/// Friends the player can message, with their identities.
pub fn chat_friends() -> Result<Vec<server_api::chat::ChatFriend>, Error> {
    run(signed_in(|| async {
        let mut client = connect!(ChatClient);
        Ok(client.friends(tonic::Request::new(server_api::chat::Empty {})).await?.into_inner().friends)
    }))
}

pub fn chat_report(id: i64, why: &str) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(ChatClient);
        client.report(tonic::Request::new(server_api::chat::MessageRequest { id, why: why.into() })).await?;
        Ok(())
    }))
}

pub fn chat_delete(id: i64) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(ChatClient);
        client.delete(tonic::Request::new(server_api::chat::MessageRequest { id, why: String::new() })).await?;
        Ok(())
    }))
}

/// The player's direct conversations, with how many messages in each the server counts unread.
pub fn chat_conversations() -> Result<Vec<server_api::chat::Conversation>, Error> {
    run(signed_in(|| async {
        let mut client = connect!(ChatClient);
        Ok(client
            .conversations(tonic::Request::new(server_api::chat::ConversationsRequest {}))
            .await?
            .into_inner()
            .conversations)
    }))
}

pub fn chat_mark_read(with: &str, up_to: i64) -> Result<(), Error> {
    run(signed_in(|| async {
        let mut client = connect!(ChatClient);
        let request = tonic::Request::new(server_api::chat::MarkReadRequest {
            room: server_api::chat::Room::Direct.into(),
            with: with.into(),
            up_to,
        });
        client.mark_read(request).await?;
        Ok(())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fair-play check made while another call to the server is running (the weapons check,
    /// inside the match state's) goes out alongside it: blocking there panicked in 0.5.2.
    #[test]
    fn a_fair_play_check_inside_another_call_doesnt_block() {
        runtime().unwrap().block_on(async {
            fair_play_check("weapon", "test", 1.0, false);
        });
    }

    /// Closed for maintenance is found in the server's refusal and in a held sign-in's message,
    /// and is what every sign-out says until a sign-in goes through.
    #[test]
    fn closed_for_maintenance_is_remembered() {
        let held = Error::Refused("Couldn't reach the server to sign in (Closed for maintenance (test) until 18:54 UTC. Only testers can play until then., 2 times)".into());
        let why = closed_for_maintenance(&held).expect("found inside the held message");
        assert_eq!(why, "Closed for maintenance (test) until 18:54 UTC. Only testers can play until then.", "without the count");
        assert_eq!(closed_now().as_deref(), Some(why.as_str()));
        assert_eq!(closed_for_maintenance(&Error::Refused("too many sign-ins".into())), None);
        let _ = CLOSED.lock().unwrap_or_else(PoisonError::into_inner).take();
        assert_eq!(closed_now(), None, "cleared by a sign-in");
    }
}
