//! Runs test scenarios against a 5th Echelon (Enhanced) server with headless
//! players. Each run registers fresh accounts.
//!
//!     testbot [--server 127.0.0.1] [scenario ...]
//!
//! With no scenario names, runs them all. Exits non-zero if any fails.

use std::net::IpAddr;
use std::net::UdpSocket;
use std::time::Duration;

use eyre::ensure;
use eyre::eyre;
use eyre::Result;
use eyre::WrapErr as _;
use quazal::rmc::types::Property;
use sc_bl_protocols::game_session_service::types::GameSessionSearchWithParticipantsResult;
use testbot::bot::Bot;
use testbot::bot::Places;
use testbot::bot::Variant;
use testbot::bot::LOBBY;
use testbot::bot::PRIVATE_MATCH;

mod beta_cmd;
mod migration_scenarios;

const PASSWORD: &str = "testbot-password";

struct Ctx {
    server: IpAddr,
    run: u32,
    n: u32,
}

impl Ctx {
    /// Registers and logs in a fresh player.
    async fn player(&mut self, role: &str) -> Result<Bot> {
        self.n += 1;
        let name = format!("{role}{}_{}", self.run, self.n);
        Bot::register(self.server, &name, PASSWORD).await?;
        Bot::login(self.server, &name, PASSWORD).await
    }
}

use server_api::friends::join_now_response::Status as JoinStatus;
use server_api::friends::Relation;
use server_api::misc::friend_event::Kind;

/// The host players sign: the server as they reached it.
fn server_id(server: IpAddr) -> Result<String> {
    Ok(server.to_string())
}

fn names(players: &[server_api::friends::Player]) -> Vec<&str> {
    players.iter().map(|p| p.username.as_str()).collect()
}

/// A friend request, its notice, accepting it, and removing the friend.
async fn friends(ctx: &mut Ctx) -> Result<()> {
    let a = ctx.player("Kiwi").await?;
    let b = ctx.player("Tank").await?;
    ensure!(a.friend_change("request", &b.name).await? == Relation::RequestSent, "the request wasn't sent");
    ensure!(
        b.poll_friend_event(Duration::from_secs(3)).await? == Some((Kind::Request, a.name.clone())),
        "no request notice for the other player"
    );
    ensure!(names(&b.relationships().await?.requests_received) == [a.name.as_str()], "the request isn't waiting");
    // By any case of the name.
    ensure!(
        b.friend_change("accept", &a.name.to_uppercase()).await? == Relation::Friend,
        "accepting didn't make friends"
    );
    ensure!(
        a.poll_friend_event(Duration::from_secs(3)).await? == Some((Kind::Accepted, b.name.clone())),
        "no accepted notice"
    );
    ensure!(names(&a.relationships().await?.friends) == [b.name.as_str()], "not in the friend list");
    let part = &b.name[..b.name.len() - 1];
    ensure!(a.search(part).await?.contains(&(b.name.clone(), Relation::Friend)), "search doesn't show the friend");
    ensure!(a.friend_change("remove", &b.name).await? == Relation::None, "removing failed");
    ensure!(b.relationships().await?.friends.is_empty(), "still friends on the other side");
    a.disconnect().await?;
    b.disconnect().await
}

/// A block hides both players from each other and stops invites.
async fn block(ctx: &mut Ctx) -> Result<()> {
    let a = ctx.player("Blocker").await?;
    let b = ctx.player("Pest").await?;
    ensure!(a.friend_change("block", &b.name).await? == Relation::Blocked, "blocking failed");
    ensure!(!b.friends().await?.iter().any(|(n, _)| *n == a.name), "the blocker is still on the pest's game friend list");
    // An invite looks sent (nobody learns they're blocked) but never arrives.
    b.try_invite(&a.name).await.map_err(|e| eyre!("a blocked invite should look sent: {e}"))?;
    ensure!(a.poll_invite(Duration::from_millis(800)).await?.is_none(), "the pest's invite arrived");
    ensure!(b.search(&a.name).await?.is_empty(), "the pest can find the blocker");
    ensure!(b.friend_change("request", &a.name).await? == Relation::RequestSent, "a blocked request should look sent");
    ensure!(a.relationships().await?.requests_received.is_empty(), "but must not arrive");
    ensure!(a.friend_change("unblock", &b.name).await? == Relation::None, "unblocking failed");
    ensure!(b.friends().await?.iter().any(|(n, _)| *n == a.name), "unblocked, but still hidden");
    a.disconnect().await?;
    b.disconnect().await
}

/// Invitations from two players both arrive (one no longer replaces the other).
async fn invite_queue(ctx: &mut Ctx) -> Result<()> {
    let host1 = ctx.player("Host").await?;
    let host2 = ctx.player("Host").await?;
    let guest = ctx.player("Guest").await?;
    host1.invite(&guest.name).await?;
    host2.invite(&guest.name).await?;
    let mut got = vec![
        guest.poll_invite(Duration::from_secs(3)).await?.unwrap_or_default(),
        guest.poll_invite(Duration::from_secs(3)).await?.unwrap_or_default(),
    ];
    got.sort();
    let mut want = vec![host1.name.clone(), host2.name.clone()];
    want.sort();
    ensure!(got == want, "invitations lost: got {got:?}");
    host1.disconnect().await?;
    host2.disconnect().await?;
    guest.disconnect().await
}

/// An identity links to an account, and signs in to it with a new password.
async fn identity_login(ctx: &mut Ctx) -> Result<()> {
    let id = server_id(ctx.server)?;
    let me = identity::Identity::generate();
    let a = ctx.player("Keyed").await?;
    let now = identity::now();
    ensure!(a.link(&me, "another-server.example", now).await.is_err(), "a link signed for another server was taken");
    a.link(&me, &id, now).await.map_err(|e| eyre!("linking: {e}"))?;
    let name = a.name.clone();
    a.disconnect().await?;
    // A new PC that doesn't know the name: the key finds the account, as the launcher does.
    let found = testbot::bot::key_login(ctx.server, &me, &id, "", now, "")
        .await
        .map_err(|e| eyre!("key login without a name: {e}"))?;
    ensure!(found == name, "the key found {found:?}, not {name:?}");
    let stranger = testbot::bot::key_login(ctx.server, &identity::Identity::generate(), &id, "", now, "").await;
    ensure!(
        matches!(&stranger, Err(s) if s.code() == tonic::Code::NotFound),
        "an identity with no account here: {stranger:?}"
    );
    // A new PC: sign in with the key, set a new password.
    testbot::bot::key_login(ctx.server, &me, &id, &name, now + 1, "a-new-password-1")
        .await
        .map_err(|e| eyre!("key login: {e}"))?;
    ensure!(
        testbot::bot::key_login(ctx.server, &me, &id, &name, now + 1, "").await.is_err(),
        "the same signature worked twice"
    );
    ensure!(
        testbot::bot::key_login(ctx.server, &identity::Identity::generate(), &id, &name, now + 2, "stolen-password")
            .await
            .is_err(),
        "another key signed in"
    );
    // A server that got a key login signed for it can't reuse it here (another host), nor
    // change the password it sets.
    let for_elsewhere = me.sign_login("rogue.example", &name, now + 3, "a-new-password-1");
    let replayed = async {
        let channel = testbot::bot::api_endpoint(ctx.server).map_err(|e| eyre!(e))?.connect().await?;
        server_api::users::users_client::UsersClient::new(channel)
            .key_login(server_api::users::KeyLoginRequest {
                username: name.clone(),
                global_id: me.global_id(),
                time: now + 3,
                signature: for_elsewhere,
                new_password: "attackers-password".into(),
                host: "rogue.example".into(),
                client: testbot::bot::LAUNCHER_CLIENT.into(),
                build: String::new(),
                hardware: Vec::new(),
                vm: String::new(),
            })
            .await?;
        Ok::<(), eyre::Report>(())
    };
    ensure!(replayed.await.is_err(), "a key login signed for another host was taken");
    ensure!(Bot::login(ctx.server, &name, PASSWORD).await.is_err(), "the old password still works");
    // Unlinked, the key no longer signs in.
    let a = Bot::login(ctx.server, &name, "a-new-password-1").await?;
    a.unlink().await.map_err(|e| eyre!("unlinking: {e}"))?;
    ensure!(
        testbot::bot::key_login(ctx.server, &me, &id, &name, now + 4, "").await.is_err(),
        "the key signed in to an unlinked account"
    );
    a.disconnect().await
}

/// A server with `[limits] require_identity`: no account without an
/// identity, the identity finds its account, and accounts stay linked.
async fn identity_required(ctx: &mut Ctx) -> Result<()> {
    let id = server_id(ctx.server)?;
    let name = format!("Plain{}", ctx.run);
    let plain = Bot::register_as(ctx.server, &name, PASSWORD, None).await;
    ensure!(
        matches!(&plain, Err(s) if s.code() == tonic::Code::FailedPrecondition),
        "an account without an identity: {plain:?}"
    );
    let me = identity::Identity::generate();
    let name = format!("Keyed{}", ctx.run);
    let now = identity::now();
    ensure!(
        matches!(testbot::bot::key_login(ctx.server, &me, &id, "", now, "").await, Err(s) if s.code() == tonic::Code::NotFound),
        "an identity found an account before it had one"
    );
    Bot::register_as(ctx.server, &name, PASSWORD, Some((&me, &id)))
        .await
        .map_err(|e| eyre!("registering with an identity: {e}"))?;
    let found = testbot::bot::key_login(ctx.server, &me, &id, "", now + 1, "a-new-password-1")
        .await
        .map_err(|e| eyre!("key login: {e}"))?;
    ensure!(found == name, "the key found {found:?}, not {name:?}");
    let a = Bot::login(ctx.server, &name, "a-new-password-1").await?;
    ensure!(a.unlink().await.is_err(), "an account was unlinked");
    a.disconnect().await
}

/// The launcher's direct-connection test reaches this machine: behind a
/// reverse proxy too, where the server must use the forwarded address.
async fn direct_test(ctx: &mut Ctx) -> Result<()> {
    let a = ctx.player("Direct").await?;
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:13000").await?;
    let answer = tokio::spawn(async move {
        let mut buf = [0u8; 256];
        let (n, from) = socket.recv_from(&mut buf).await?;
        let challenge = buf[..n].strip_prefix(b"P2P Test - ").ok_or_else(|| eyre!("not a challenge"))?.to_vec();
        socket.send_to(&challenge, from).await?;
        Ok::<_, eyre::Report>(challenge)
    });
    let challenge: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    let back = a
        .test_direct(challenge.clone())
        .await
        .map_err(|e| eyre!("the server couldn't reach this machine: {}", e.message()))?;
    ensure!(back == challenge, "the challenge came back changed");
    ensure!(
        tokio::time::timeout(std::time::Duration::from_secs(2), answer).await??? == challenge,
        "a different challenge arrived"
    );
    a.disconnect().await
}

/// A player's report after a game, as the launcher sends it: the server tells what it saw
/// of the session, and takes the report with a log; a file that isn't one of the
/// launcher's is refused, and a player sends a few a day at most.
/// The game's diagnostics: kept up to the request's and the player's limits, never from
/// someone not signed in.
async fn client_log(ctx: &mut Ctx) -> Result<()> {
    let a = ctx.player("Logger").await?;
    let line = |i: usize| server_api::misc::ClientLogLine {
        at: 0,
        level: "WARN".into(),
        target: "hooks::hooks::nat".into(),
        message: format!("NAT: no answer from the server's NAT helper for {i} s"),
    };
    let kept = a.client_log((0..3).map(line).collect()).await.map_err(|e| eyre!("client log: {}", e.message()))?;
    ensure!(kept == 3, "three lines kept: {kept}");
    let kept = a.client_log((0..100).map(line).collect()).await.map_err(|e| eyre!("client log: {}", e.message()))?;
    ensure!(kept <= 50, "at most 50 a request: {kept}");
    let kept = a.client_log((0..50).map(line).collect()).await.map_err(|e| eyre!("client log: {}", e.message()))?;
    ensure!(kept < 50, "and the player's budget a minute: {kept}");
    a.disconnect().await
}

/// A game that said it was closing (Misc.Closing, as the hooks DLL does when the game quits)
/// and is started again: its earlier connection going isn't taken for a drop, so the server
/// doesn't ask for its log. One that didn't say is asked, as before. Both agreed to send it,
/// were in a friend's lobby, and start again at once; their old connections time out a
/// minute later.
async fn closing_note(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut quit = ctx.player("Quitter").await?;
    let mut dropped = ctx.player("Dropper").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3075;sid=15;type=3"]).await?;
    let lobby = host.create_session(LOBBY).await?;
    host.add_participants(lobby, &[host.pid], &[]).await?;
    for bot in [&mut quit, &mut dropped] {
        let pid = bot.pid;
        bot.add_participants(lobby, &[pid], &[]).await?;
        bot.client_log_agreeing().await.map_err(|e| eyre!("client log: {}", e.message()))?;
    }
    quit.closing().await.map_err(|e| eyre!("closing: {}", e.message()))?;
    let quit = quit.reconnect(ctx.server, PASSWORD, Duration::from_secs(0), false).await?;
    let dropped = dropped.reconnect(ctx.server, PASSWORD, Duration::from_secs(0), false).await?;
    // The old connections go after a minute's quiet; the new games keep talking meanwhile.
    let (mut asked_dropped, mut seen_at) = (None, None);
    let deadline = std::time::Instant::now() + Duration::from_secs(110);
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        host.search_sessions("113 => 1;103 => 0").await?;
        let q = quit.client_log_agreeing().await.map_err(|e| eyre!("client log: {}", e.message()))?;
        ensure!(q.send_log_since == 0, "the quitting game was asked for its log ({:?})", q.send_log_problem);
        let d = dropped.client_log_agreeing().await.map_err(|e| eyre!("client log: {}", e.message()))?;
        if d.send_log_since != 0 {
            asked_dropped = Some(d.send_log_problem);
            seen_at.get_or_insert_with(std::time::Instant::now);
        }
        // One more round after the dropped game's ask: the quitter's old connection went too.
        if seen_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(10)) {
            break;
        }
        ensure!(std::time::Instant::now() < deadline, "the game that dropped wasn't asked for its log");
    }
    ensure!(
        asked_dropped.as_deref() == Some("restarted"),
        "the game that dropped was asked for its log for {asked_dropped:?}, not restarted"
    );
    for bot in [host, quit, dropped] {
        bot.disconnect().await?;
    }
    Ok(())
}

async fn report(ctx: &mut Ctx) -> Result<()> {
    let a = ctx.player("Reporter").await?;
    let summary = a.session_summary().await.map_err(|e| eyre!("session summary: {}", e.message()))?;
    ensure!(summary.started > 0 && summary.ended == 0, "a connected game has a play session going: {summary:?}");
    let log = setup::feedback::attach("bl-tracing.log", "INFO hooks: attaching\n", &setup::feedback::Private::default())?;
    let request = |files: Vec<server_api::misc::ReportFile>| server_api::misc::ReportRequest {
        rating: "bad".into(),
        problems: vec!["join".into()],
        comment: "a test report".into(),
        triggers: vec!["failed_join".into()],
        client: [("launcher".to_string(), "testbot".to_string())].into_iter().collect(),
        files,
    };
    let file = |name: &str| server_api::misc::ReportFile {
        name: name.into(),
        gzip: log.gzip.clone(),
        size: log.size,
    };
    let id = a.report(request(vec![file("bl-tracing.log")])).await.map_err(|e| eyre!("the report: {}", e.message()))?;
    ensure!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()), "a report id: {id:?}");
    let refused = a.report(request(vec![file("../uplay.toml")])).await;
    ensure!(
        matches!(&refused, Err(s) if s.code() == tonic::Code::InvalidArgument),
        "a file named ../uplay.toml: {refused:?}"
    );
    for _ in 0..4 {
        a.report(request(vec![])).await.map_err(|e| eyre!("another report: {}", e.message()))?;
    }
    let sixth = a.report(request(vec![])).await;
    ensure!(matches!(&sixth, Err(s) if s.code() == tonic::Code::ResourceExhausted), "a sixth report today: {sixth:?}");
    // The game's log sent by itself while beta features are on: not one of the player's own
    // (taken past their five), limited a day of its own.
    let beta = || server_api::misc::ReportRequest {
        rating: String::new(),
        problems: vec![],
        comment: String::new(),
        triggers: vec!["beta".into(), "beta:mouse_turn_per_second".into()],
        client: [("launcher".to_string(), "testbot".to_string())].into_iter().collect(),
        files: vec![file("bl-tracing.log")],
    };
    for n in 0..12 {
        a.report(beta()).await.map_err(|e| eyre!("beta log {n} after the day's reports: {}", e.message()))?;
    }
    let more = a.report(beta()).await;
    ensure!(matches!(&more, Err(s) if s.code() == tonic::Code::ResourceExhausted), "a 13th beta log today: {more:?}");
    a.disconnect().await
}

/// A game far from the server (its first resend comes before the answer) sends
/// SYN and CONNECT twice and switches to the last SYN answer's signature: it
/// must still sign in and play.
async fn slow_handshake(ctx: &mut Ctx) -> Result<()> {
    testbot::conn::SLOW_HANDSHAKE.store(true, std::sync::atomic::Ordering::Relaxed);
    let result = async {
        let mut a = ctx.player("Far").await?;
        a.search_sessions("113 => 1;103 => 0")
            .await
            .map_err(|e| eyre!("the game service didn't answer after a repeated handshake: {e}"))?;
        a.disconnect().await
    }
    .await;
    testbot::conn::SLOW_HANDSHAKE.store(false, std::sync::atomic::Ordering::Relaxed);
    result
}

/// Online means signed in to the game service: a ticket alone (the launcher's
/// connection test) isn't, and leaving ends it.
async fn presence(ctx: &mut Ctx) -> Result<()> {
    let seer = ctx.player("Seer").await?;
    let seen = ctx.player("Seen").await?;
    let online = |list: Vec<(String, bool)>, name: &str| list.into_iter().any(|(n, on)| n == name && on);
    ensure!(online(seer.search_online(&seen.name).await?, &seen.name), "a signed-in player isn't online");
    ctx.n += 1;
    let tested = format!("Tested{}_{}", ctx.run, ctx.n);
    Bot::register(ctx.server, &tested, PASSWORD).await?;
    Bot::ticket_only(ctx.server, &tested, PASSWORD).await?;
    ensure!(!online(seer.search_online(&tested).await?, &tested), "a ticket without a game connection counts as online");
    let name = seen.name.clone();
    seen.disconnect().await?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while online(seer.search_online(&name).await?, &name) {
        ensure!(tokio::time::Instant::now() < deadline, "still online after leaving");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    seer.disconnect().await
}

/// A match from creation to deletion: found by its attributes, changed by its host (and
/// found by the new ones only), its guest removed, deleted. Only its members change it,
/// only its host removes others, and only its host deletes it.
async fn session_lifecycle(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut guest = ctx.player("Guest").await?;
    let mut stranger = ctx.player("Stranger").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    // Maps no other scenario's sessions have.
    let (first, second) = (900_000 + ctx.run * 2, 900_001 + ctx.run * 2);
    let attrs = |map: u32| format!("113 => 0;103 => 0;102 => 6;101 => {map}");
    let game = host.create_session(&attrs(first)).await?;
    host.add_participants(game, &[host.pid], &[]).await?;
    let has = |found: Vec<(u32, u32)>| found.iter().any(|(s, _)| *s == game);
    ensure!(has(guest.search_sessions(&attrs(first)).await?), "the match isn't found by its attributes");
    ensure!(
        guest.search_sessions_plain().await?.iter().any(|&(s, h)| s == game && h == host.pid),
        "the plain search doesn't list the match with its host"
    );

    // The host picks another map: found by it, not by the old one.
    host.update_session(game, &attrs(second)).await?;
    ensure!(has(guest.search_sessions(&attrs(second)).await?), "not found by its new map");
    ensure!(!has(guest.search_sessions(&attrs(first)).await?), "still found by its old map");
    ensure!(stranger.update_session(game, &attrs(first)).await.is_err(), "someone not in the match changed it");
    ensure!(has(guest.search_sessions(&attrs(second)).await?), "a refused change changed it");

    // A guest comes in. Only the host removes others; then the guest isn't in it.
    guest.add_participants(game, &[guest.pid], &[]).await?;
    guest.join_session(game).await?;
    let guest_in = |found: Vec<sc_bl_protocols::game_session_service::types::GameSessionSearchWithParticipantsResult>| {
        found.iter().any(|r| r.game_session_search_result.session_key.session_id == game)
    };
    ensure!(guest_in(stranger.search_with_participants(&[guest.pid]).await?), "the guest isn't in the match");
    ensure!(
        stranger.remove_participants(game, &[guest.pid]).await.is_err(),
        "someone not in the match removed the guest"
    );
    ensure!(guest.remove_participants(game, &[host.pid]).await.is_err(), "the guest removed the host");
    host.remove_participants(game, &[guest.pid]).await?;
    ensure!(!guest_in(stranger.search_with_participants(&[guest.pid]).await?), "a removed guest is still in the match");

    // Only the host's delete deletes it.
    stranger.delete_session(game).await?;
    ensure!(has(guest.search_sessions(&attrs(second)).await?), "someone else deleted the host's match");
    host.delete_session(game).await?;
    ensure!(!has(guest.search_sessions(&attrs(second)).await?), "a deleted match is still found");
    for bot in [host, guest, stranger] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// The game's own invitations (GameSession's): sent, counted and listed on both sides,
/// declined, cancelled, accepted (the guest is then in the room). Only someone in the room
/// invites into it, and only an invitation that exists is accepted.
async fn game_invitations(ctx: &mut Ctx) -> Result<()> {
    use sc_bl_protocols::game_session_service::types::GameSessionInvitationReceived;
    use sc_bl_protocols::game_session_service::types::GameSessionKey;
    let mut host = ctx.player("Host").await?;
    let mut guest = ctx.player("Guest").await?;
    let mut other = ctx.player("Other").await?;
    let mut stranger = ctx.player("Stranger").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let room = host.create_session(LOBBY).await?;
    host.add_participants(room, &[host.pid], &[]).await?;

    host.send_invitation(room, &[guest.pid, other.pid], "come play").await?;
    ensure!(host.invitation_counts().await? == (0, 2), "the host's counts");
    ensure!(guest.invitation_counts().await? == (1, 0), "the guest's counts");
    let mut got = guest.invitations_received().await?;
    ensure!(got.len() == 1, "the guest has {} invitations", got.len());
    ensure!(
        (got[0].session_key.session_id, got[0].sender_pid, got[0].message.as_str()) == (room, host.pid, "come play"),
        "the invitation: {:?}",
        got[0]
    );
    // Declined: gone for the guest; the other one is still out.
    guest.decline_invitation(got.remove(0)).await?;
    ensure!(guest.invitation_counts().await? == (0, 0), "declined, still there");
    ensure!(host.invitation_counts().await? == (0, 1), "the host's counts after a decline");
    // Cancelled by the host: gone for the other player.
    let sent = host.invitations_sent().await?;
    let to_other = sent
        .into_iter()
        .find(|i| i.recipient_pid == other.pid)
        .ok_or_else(|| eyre!("the host's sent list lacks the other player"))?;
    host.cancel_invitation(to_other).await?;
    ensure!(other.invitation_counts().await? == (0, 0), "cancelled, still there");

    // Accepted: the guest is in the room.
    host.send_invitation(room, &[guest.pid], "again").await?;
    let invitation = guest.invitations_received().await?.pop().ok_or_else(|| eyre!("the second invitation didn't arrive"))?;
    guest.accept_invitation(invitation).await?;
    let found = stranger.search_with_participants(&[guest.pid]).await?;
    ensure!(
        found.iter().any(|r| r.game_session_search_result.session_key.session_id == room),
        "accepting didn't put the guest in the room"
    );
    ensure!(guest.invitation_counts().await? == (0, 0), "an accepted invitation is still pending");

    // Refused: inviting into a room you aren't in, accepting one nobody sent.
    ensure!(
        stranger.send_invitation(room, &[other.pid], "sneaky").await.is_err(),
        "someone not in the room invited into it"
    );
    let made_up = GameSessionInvitationReceived {
        session_key: GameSessionKey { type_id: 1, session_id: room },
        sender_pid: host.pid,
        message: String::new(),
        creation_time: quazal::rmc::types::DateTime(0),
    };
    ensure!(other.accept_invitation(made_up).await.is_err(), "an invitation nobody sent was accepted");
    ensure!(other.invitation_counts().await? == (0, 0), "a refused invitation was stored");
    for bot in [host, guest, other, stranger] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// Joins the game reports failing are counted in the player's session summary (what a
/// feedback report carries), a different game version apart.
async fn failed_joins(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Joiner").await?;
    // CONNECTION_FAILED, then DATA_VERSION_MISMATCH.
    a.report_failed_joins(&[(123_456, 0xb08a_1a05), (123_457, 0xeea4_40ee)]).await?;
    let summary = a.session_summary().await.map_err(|e| eyre!("session summary: {}", e.message()))?;
    ensure!(
        (summary.failed_joins, summary.version_mismatches) == (2, 1),
        "the summary counts {} failed joins, {} version mismatches",
        summary.failed_joins,
        summary.version_mismatches
    );
    a.disconnect().await
}

/// Stats after matches add up per board and context, the ratios are worked out, stats no
/// board has are left out, and the leaderboard ranks players by their score.
async fn stats(ctx: &mut Ctx) -> Result<()> {
    // Spies vs Mercs, in a game mode (context) no other scenario writes: kills (100),
    // deaths (101), their ratio (102) and the score (127, leaderboard 5).
    const BOARD: u32 = 10;
    const MODE: u32 = 228;
    let mut scorer = ctx.player("Scorer").await?;
    let mut rival = ctx.player("Rival").await?;
    scorer
        .write_stats(&[(BOARD, MODE, &[(100, Variant::I64(9)), (101, Variant::I64(4)), (127, Variant::I64(500))])])
        .await?;
    rival
        .write_stats(&[(BOARD, MODE, &[(100, Variant::I64(3)), (101, Variant::I64(1)), (127, Variant::I64(800))])])
        .await?;
    // Another match: added to what's there. A mode the board doesn't have, and a board that
    // doesn't exist, are left out.
    scorer
        .write_stats(&[
            (BOARD, MODE, &[(100, Variant::I64(1)), (127, Variant::I64(100))]),
            (BOARD, 999, &[(100, Variant::I64(50))]),
            (99, 0, &[(100, Variant::I64(1))]),
        ])
        .await?;
    let read = rival.read_stats(&[scorer.pid, rival.pid], BOARD, MODE, &[100, 101, 102, 127]).await?;
    let of = |pid: u32| {
        read.iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, s)| s.iter().map(|(id, v)| format!("{id}={v}")).collect::<Vec<_>>().join(" "))
    };
    ensure!(
        of(scorer.pid).as_deref() == Some("100=I64(10) 101=I64(4) 102=F64(2.5) 127=I64(600)"),
        "the scorer's stats: {:?}",
        of(scorer.pid)
    );
    ensure!(
        of(rival.pid).as_deref() == Some("100=I64(3) 101=I64(1) 102=F64(3.0) 127=I64(800)"),
        "the rival's stats: {:?}",
        of(rival.pid)
    );
    let other_mode = rival.read_stats(&[scorer.pid], BOARD, 227, &[100]).await?;
    ensure!(other_mode.is_empty(), "stats appeared in another mode: {other_mode:?}");

    // The leaderboard: the rival first, on score.
    let (total, top) = scorer.leaderboard(5, MODE, Places::From(1, 10)).await?;
    let place = |list: &[(u32, u32, String)], pid: u32| list.iter().find(|(p, ..)| *p == pid).map(|(_, rank, score)| (*rank, score.clone()));
    let (rival_place, scorer_place) = (place(&top, rival.pid), place(&top, scorer.pid));
    ensure!(total >= 2, "{total} players on the leaderboard");
    ensure!(
        matches!((&rival_place, &scorer_place), (Some((r, rs)), Some((s, ss))) if r < s && rs == "I64(800)" && ss == "I64(600)"),
        "the leaderboard: rival {rival_place:?}, scorer {scorer_place:?}"
    );
    let (_, around) = rival.leaderboard(5, MODE, Places::Around(scorer.pid, 3)).await?;
    ensure!(place(&around, scorer.pid) == scorer_place, "around the scorer: {around:?}");
    let (_, theirs) = rival.leaderboard(5, MODE, Places::Of(&[scorer.pid])).await?;
    ensure!(place(&theirs, scorer.pid) == scorer_place, "the scorer's own place: {theirs:?}");
    scorer.disconnect().await?;
    rival.disconnect().await
}

/// A name check answers free, taken or not allowed, and makes nothing.
async fn name_check(ctx: &mut Ctx) -> Result<()> {
    use server_api::users::name_available_response::Answer;
    let server = ctx.server;
    let check = |name: String| async move {
        let channel = testbot::bot::api_endpoint(server).map_err(|e| eyre!(e))?.connect().await?;
        let answer = server_api::users::users_client::UsersClient::new(channel)
            .name_available(server_api::users::NameRequest { name })
            .await?
            .into_inner();
        Ok::<_, eyre::Report>((answer.answer(), answer.reason))
    };
    let a = ctx.player("Held").await?;
    let (taken, why) = check(a.name.to_lowercase()).await?;
    ensure!(taken == Answer::Taken && !why.is_empty(), "another player's name, in other case, answered {taken:?}");
    let free = format!("Free{}_{}", ctx.run, ctx.n + 1);
    ensure!(check(free.clone()).await?.0 == Answer::Free, "an unused name isn't free");
    // Checking made nothing: the name is still free to register.
    ensure!(check(free.clone()).await?.0 == Answer::Free, "a checked name was taken by the check");
    Bot::register(ctx.server, &free, PASSWORD).await?;
    ensure!(check(free).await?.0 == Answer::Taken, "a registered name is still free");
    for bad in ["", "Admin", "has space", "x".repeat(33).as_str(), "Kiwі"] {
        let (answer, why) = check(bad.to_string()).await?;
        ensure!(answer == Answer::NotAllowed && !why.is_empty(), "{bad:?} answered {answer:?}");
    }
    a.disconnect().await
}

/// Renaming keeps the account (friends, id) and frees the old name.
async fn rename(ctx: &mut Ctx) -> Result<()> {
    let a = ctx.player("Named").await?;
    let b = ctx.player("Other").await?;
    a.friend_change("request", &b.name).await?;
    b.friend_change("accept", &a.name).await?;
    ensure!(a.rename(&b.name.to_uppercase(), None).await.is_err(), "took another player's name");
    let new = format!("{}x", a.name);
    ensure!(a.rename(&new, None).await? == new, "renaming failed");
    ensure!(names(&b.relationships().await?.friends) == [new.as_str()], "the friend sees the old name");
    let old = a.name.clone();
    a.disconnect().await?;
    Bot::login(ctx.server, &new, PASSWORD).await?.disconnect().await?;
    // The old name is free again.
    Bot::register(ctx.server, &old, PASSWORD).await?;
    Bot::login(ctx.server, &old, PASSWORD).await?.disconnect().await?;
    b.disconnect().await
}

/// In the "mutual" mode: only friends are listed, and only friends invite.
async fn friends_mutual(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let b = ctx.player("Guest").await?;
    ensure!(a.relationships().await?.mode == "mutual", "the server isn't in the mutual mode");
    // Who's online is for friends: an empty search lists none of the strangers who are.
    ensure!(!b.search_online("").await?.iter().any(|(n, _)| *n == a.name), "an empty search listed an online stranger");
    ensure!(b.search_online(&a.name).await?.iter().all(|(_, online)| !online), "a search showed a stranger online");
    ensure!(!b.friends().await?.iter().any(|(n, _)| *n == a.name), "a stranger is on the game's friend list");
    ensure!(a.try_invite(&b.name).await.is_err(), "a stranger could invite");
    // Nor join a stranger's game (JoinNow): NOT_FRIENDS, not a lookup of their sessions.
    let refused = b.join_now(&a.id).await.map_err(|e| eyre!("a stranger's JoinNow was refused outright: {e}"))?;
    ensure!(refused.status() == JoinStatus::NotFriends, "a stranger's JoinNow answered {:?}", refused.status());
    a.friend_change("request", &b.name).await?;
    b.friend_change("accept", &a.name).await?;
    ensure!(b.friends().await?.iter().any(|(n, _)| *n == a.name), "a friend is missing from the game's friend list");
    ensure!(
        b.search_online("").await?.contains(&(a.name.clone(), true)),
        "an empty search doesn't list an online friend"
    );
    a.try_invite(&b.name).await.map_err(|e| eyre!("a friend couldn't invite: {e}"))?;
    ensure!(b.poll_invite(Duration::from_secs(3)).await?.as_deref() == Some(a.name.as_str()), "the invite didn't arrive");
    // Joining a friend who is in a stranger's party (JoinNow): only once that host has the
    // friend as a friend; the invitation is the friend's.
    let mut c = ctx.player("Host").await?;
    c.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let party = c.create_session(LOBBY).await?;
    c.add_participants(party, &[c.pid], &[]).await?;
    a.register_urls(&["prudp:/address=127.0.0.1;port=3075;sid=15;type=3"]).await?;
    a.add_participants(party, &[a.pid], &[]).await?;
    let refused = b.join_now(&a.id).await?;
    ensure!(
        refused.status() == JoinStatus::NotFriendsWithHost,
        "joining through a member the host doesn't trust answered {:?}",
        refused.status()
    );
    c.friend_change("request", &a.name).await?;
    a.friend_change("accept", &c.name).await?;
    let answer = b.join_now(&a.id).await?;
    ensure!(
        answer.status() == JoinStatus::Ok,
        "JoinNow through a friend answered {:?}: {}",
        answer.status(),
        answer.detail
    );
    let got = b.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        got.as_ref().is_some_and(|(from, requested)| *from == a.name && *requested),
        "the friend's invitation isn't delivered as the requested join: {got:?}"
    );
    let priv_game = c.create_session(PRIVATE_MATCH).await?;
    c.add_participants(priv_game, &[], &[c.pid]).await?;
    ensure!(
        c.add_participants(priv_game, &[], &[b.pid]).await.is_err(),
        "in mutual mode the host pulled a stranger into its private match"
    );
    a.disconnect().await?;
    b.disconnect().await?;
    c.disconnect().await
}

/// Wrong passwords for an account from one address stop that address only:
/// its owner, elsewhere, still signs in. (Through the loopback "proxy", so
/// against a server on this machine.)
async fn login_lockout(ctx: &mut Ctx) -> Result<()> {
    use testbot::bot::login_as_client;
    let owner = ctx.player("Owner").await?;
    let (home, stranger, travel) = ("198.51.100.10", "203.0.113.66", "192.0.2.77");
    login_as_client(ctx.server, &owner.name, PASSWORD, home)
        .await
        .map_err(|e| eyre!("the owner's first sign-in: {e}"))?;
    let mut refused = None;
    for i in 0..15 {
        match login_as_client(ctx.server, &owner.name, "not-the-password", stranger).await {
            Err(e) if e.code() == tonic::Code::ResourceExhausted => {
                refused = Some(i);
                break;
            }
            Err(e) if e.code() == tonic::Code::Unauthenticated => {}
            other => return Err(eyre!("a wrong password answered {other:?}")),
        }
    }
    ensure!(refused == Some(10), "the guessing address was stopped after {refused:?} tries, not 10");
    ensure!(
        login_as_client(ctx.server, &owner.name, PASSWORD, stranger).await.is_err(),
        "the guessing address still got in"
    );
    login_as_client(ctx.server, &owner.name, PASSWORD, home)
        .await
        .map_err(|e| eyre!("the owner was locked out at home: {e}"))?;
    login_as_client(ctx.server, &owner.name, PASSWORD, travel)
        .await
        .map_err(|e| eyre!("the owner was locked out elsewhere: {e}"))?;
    owner.disconnect().await
}

/// Two servers sharing a coordinator (`--other` is the second): friends made
/// on one show up on the other once both players link there too.
/// Chat across two servers sharing a coordinator that runs it (docs/chat.md): Global reaches
/// the other server, a direct message the friend there and nobody else, a lobby only its own
/// players; a link is refused; a player not linked to an identity is told why there's none.
async fn chat(ctx: &mut Ctx, other: IpAddr) -> Result<()> {
    use server_api::chat::Room;
    let (id_a, id_b) = (server_id(ctx.server)?, server_id(other)?);
    let (kiwi_key, tank_key) = (identity::Identity::generate(), identity::Identity::generate());
    let mut kiwi = ctx.player("ChatKiwi").await?;
    let mut tank = ctx.player("ChatTank").await?;
    let plain = ctx.player("ChatPlain").await?;
    kiwi.link(&kiwi_key, &id_a, identity::now()).await?;
    tank.link(&tank_key, &id_a, identity::now()).await?;
    kiwi.friend_change("request", &tank.name).await?;
    tank.friend_change("accept", &kiwi.name).await?;
    let tank_b_name = format!("{}B", tank.name);
    Bot::register(other, &tank_b_name, PASSWORD).await?;
    let tank_b = Bot::login(other, &tank_b_name, PASSWORD).await?;
    tank_b.link(&tank_key, &id_b, identity::now()).await?;

    // Chat comes on with a pulse answer (every 10 s).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    loop {
        let (a, b) = (kiwi.chat_status().await.wrap_err("chat status")?, tank_b.chat_status().await.wrap_err("chat status on B")?);
        if a.available && b.available {
            ensure!(a.me == kiwi_key.global_id(), "chat names Kiwi by another identity");
            break;
        }
        ensure!(tokio::time::Instant::now() < deadline, "chat didn't come on: {a:?} {b:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let plain_status = plain.chat_status().await?;
    ensure!(
        !plain_status.available && plain_status.why_not.contains("identity"),
        "a player without an identity: {plain_status:?}"
    );
    // Friends to message, by identity.
    let friends = kiwi.chat_friends().await.wrap_err("chat friends")?;
    ensure!(
        friends.iter().any(|f| f.identity == tank_key.global_id() && f.name == tank.name),
        "Tank isn't among Kiwi's friends to message: {friends:?}"
    );
    // Chat's friend changes go by identity (a name may be another account's here).
    let seer_key = identity::Identity::generate();
    let seer = ctx.player("ChatSeer").await?;
    seer.link(&seer_key, &id_a, identity::now()).await?;
    let relation = kiwi
        .friend_change_by_identity("request", &seer_key.global_id())
        .await
        .wrap_err("a friend request by identity")?;
    ensure!(relation == server_api::friends::Relation::RequestSent, "a friend request by identity: {relation:?}");
    let nobody = kiwi.friend_change_by_identity("block", &identity::Identity::generate().global_id()).await;
    ensure!(
        nobody.as_ref().is_err_and(|s| s.code() == tonic::Code::NotFound),
        "an identity with no account here: {nobody:?}"
    );
    // New accounts wait 30 minutes for Global: these bots are new.
    ensure!(!kiwi.chat_status().await?.may_post_global, "a new account may post in Global at once");

    // Direct: to the friend's identity, read on the other server; not by someone else.
    let sent = kiwi
        .chat_send(Room::Direct, &tank_key.global_id(), "meet on EU?")
        .await
        .wrap_err("sending the direct message")?;
    let id = sent.message.as_ref().ok_or_else(|| eyre!("not sent: {} {}", sent.refused, sent.says))?.id;
    let seen = tank_b
        .chat_wait_for(id - 1, "meet on EU?", Duration::from_secs(40))
        .await
        .wrap_err("waiting for the direct message on B")?;
    ensure!(
        seen.iter().any(|b| b == "meet on EU?"),
        "the direct message didn't reach the friend on the other server: {seen:?}"
    );
    // Deleted by its sender: a deletion reaches the friend's server too.
    kiwi.chat_delete(id).await.wrap_err("deleting the direct message")?;
    let seen = tank_b
        .chat_wait_until(id, Duration::from_secs(40), |m| m.deletes == id)
        .await
        .wrap_err("waiting for the deletion on B")?;
    ensure!(
        seen.iter().any(|m| m.deletes == id && m.body.is_empty()),
        "the deletion didn't reach the friend on the other server: {seen:?}"
    );
    let refused = plain.chat_status().await?;
    ensure!(!refused.available, "a player without an identity can chat");

    // Lobby: the players in Kiwi's lobby on this server only.
    let lobby = kiwi.create_session(LOBBY).await?;
    kiwi.add_participants(lobby, &[kiwi.pid], &[]).await?;
    tank.add_participants(lobby, &[tank.pid], &[]).await?;
    let sent = kiwi.chat_send(Room::Lobby, "", "ready up").await.wrap_err("sending to the lobby")?;
    let id = sent.message.as_ref().ok_or_else(|| eyre!("lobby message not sent: {} {}", sent.refused, sent.says))?.id;
    let seen = tank
        .chat_wait_for(id - 1, "ready up", Duration::from_secs(40))
        .await
        .wrap_err("waiting for the lobby message")?;
    ensure!(seen.iter().any(|b| b == "ready up"), "the lobby message didn't reach a player in the lobby: {seen:?}");
    let elsewhere = tank_b.chat_wait_for(id - 1, "ready up", Duration::from_secs(3)).await.wrap_err("the lobby message on B")?;
    ensure!(!elsewhere.iter().any(|b| b == "ready up"), "a lobby message reached the other server");

    // The rules: a link is refused.
    let refused = kiwi
        .chat_send(Room::Direct, &tank_key.global_id(), "free skins at example.com")
        .await
        .wrap_err("sending a link")?;
    ensure!(refused.message.is_none() && !refused.says.is_empty(), "a link was sent: {refused:?}");
    for bot in [kiwi, tank, plain, tank_b, seer] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// This run's PC: hardware ids made from `FES_HW_SEED` (the federation test sets one per run).
/// Hashed with one salt for every server, unlike real clients (which salt per server, so a
/// network's servers can't match one PC across them): this tests the coordinator's matching.
fn test_pc() -> Vec<server_api::users::HardwareId> {
    let seed = std::env::var("FES_HW_SEED").unwrap_or_else(|_| String::from("testbot"));
    ["machine-guid", "smbios-uuid", "disk-serial"]
        .into_iter()
        .filter_map(|kind| hwid::hash("id:testbot", kind, &format!("{seed}-{kind}-pc")))
        .map(|id| server_api::users::HardwareId {
            kind: id.kind.to_string(),
            hash: id.hash,
        })
        .collect()
}

/// F10, first half: a player with an identity signs in from the test PC (prints the identity,
/// for the admin's ban the script makes next).
/// Links `key` to the player, unless the server already linked one at registration (a server
/// that wants an identity for new accounts: `Bot::register` makes one): the hardware scenarios
/// need the account, not that identity.
async fn link_unless_linked(bot: &Bot, key: &identity::Identity, server: IpAddr) -> Result<()> {
    match bot.link(key, &server_id(server)?, identity::now()).await {
        Err(status) if status.code() == tonic::Code::AlreadyExists => Ok(()),
        other => other.map_err(|e| eyre!("linking an identity: {e}")),
    }
}

async fn hardware_first(ctx: &mut Ctx) -> Result<()> {
    let key = identity::Identity::generate();
    let bot = ctx.player("HwA").await?;
    link_unless_linked(&bot, &key, ctx.server).await?;
    testbot::bot::api_sign_in_on_pc(ctx.server, &bot.name, PASSWORD, test_pc())
        .await
        .map_err(|e| eyre!("signing in from the test PC: {e}"))?;
    println!("HW_IDENTITY={}", key.global_id());
    Ok(())
}

/// F10, second half (after an admin banned the first half's identity): a new player, another
/// identity, on another server, from the same PC is let in at first, then refused once the
/// coordinator has matched the PC and the server carried out its ban.
async fn hardware_second(ctx: &mut Ctx) -> Result<()> {
    let key = identity::Identity::generate();
    let bot = ctx.player("HwB").await?;
    link_unless_linked(&bot, &key, ctx.server).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        match testbot::bot::api_sign_in_on_pc(ctx.server, &bot.name, PASSWORD, test_pc()).await {
            Err(status) if status.code() == tonic::Code::PermissionDenied => {
                ensure!(status.message().contains("PC"), "refused, but not for the PC: {}", status.message());
                println!("HW_REFUSED={}", key.global_id());
                return Ok(());
            }
            Err(status) => return Err(eyre!("signing in from the test PC: {status}")),
            Ok(_) => {}
        }
        ensure!(tokio::time::Instant::now() < deadline, "a new account on a banned player's PC was still let in after 120 s");
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

async fn federation(ctx: &mut Ctx, other: IpAddr) -> Result<()> {
    let (id_a, id_b) = (server_id(ctx.server)?, server_id(other)?);
    let (kiwi_key, tank_key) = (identity::Identity::generate(), identity::Identity::generate());
    let kiwi = ctx.player("Kiwi").await?;
    let tank = ctx.player("Tank").await?;
    kiwi.link(&kiwi_key, &id_a, identity::now()).await?;
    tank.link(&tank_key, &id_a, identity::now()).await?;
    kiwi.friend_change("request", &tank.name).await?;
    tank.friend_change("accept", &kiwi.name).await?;

    // The same people on the second server, with accounts of their own.
    let on_b = |name: &str| format!("{name}B");
    for (bot, key) in [(&kiwi, &kiwi_key), (&tank, &tank_key)] {
        Bot::register(other, &on_b(&bot.name), PASSWORD).await?;
        let there = Bot::login(other, &on_b(&bot.name), PASSWORD).await?;
        there.link(key, &id_b, identity::now()).await?;
        there.disconnect().await?;
    }
    let kiwi_b = Bot::login(other, &on_b(&kiwi.name), PASSWORD).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if names(&kiwi_b.relationships().await?.friends) == [on_b(&tank.name).as_str()] {
            break;
        }
        ensure!(tokio::time::Instant::now() < deadline, "the friendship didn't reach the second server");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Tank is online on the first server only: the second tells Kiwi where to find them.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(100);
    loop {
        let r = kiwi_b.relationships().await?;
        if r.elsewhere.iter().any(|e| e.username == tank.name && !e.host.is_empty()) {
            break;
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "a friend online on the first server wasn't shown on the second: {:?}",
            r.elsewhere
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    // Names are reserved across the two servers: someone else can't be Kiwi on the second.
    let impostor = identity::Identity::generate();
    ensure!(
        Bot::register_as(other, &kiwi.name.to_lowercase(), PASSWORD, Some((&impostor, &id_b))).await.is_err(),
        "another identity took a reserved name"
    );
    ensure!(
        Bot::register(other, &kiwi.name, PASSWORD).await.is_err(),
        "an account without an identity took a reserved name"
    );
    // Kiwi can take their own name there (renaming their account on the second server).
    kiwi_b
        .rename(&kiwi.name, Some((&kiwi_key, &id_b)))
        .await
        .map_err(|e| eyre!("Kiwi couldn't take their own name: {e}"))?;
    // An account made on the second server before someone reserved its name elsewhere is
    // flagged when it links, and renaming clears it.
    let clash = format!("Clash{}", ctx.run);
    Bot::register(other, &clash, PASSWORD).await?;
    Bot::register_as(ctx.server, &clash, PASSWORD, Some((&identity::Identity::generate(), &id_a))).await?;
    let late_key = identity::Identity::generate();
    let late = Bot::login(other, &clash, PASSWORD).await?;
    late.link(&late_key, &id_b, identity::now()).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while late.relationships().await?.my_name() != server_api::friends::NameStatus::Conflict {
        ensure!(tokio::time::Instant::now() < deadline, "the name clash wasn't flagged");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    late.rename(&format!("{clash}b"), Some((&late_key, &id_b))).await.map_err(|e| eyre!("renaming: {e}"))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while late.relationships().await?.my_name() != server_api::friends::NameStatus::Reserved {
        ensure!(tokio::time::Instant::now() < deadline, "renaming didn't clear the clash");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    late.disconnect().await?;

    // A block on the second server reaches the first.
    kiwi_b.friend_change("block", &on_b(&tank.name)).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    loop {
        let r = kiwi.relationships().await?;
        if r.friends.is_empty() && names(&r.blocked) == [tank.name.as_str()] {
            break;
        }
        ensure!(tokio::time::Instant::now() < deadline, "the block didn't reach the first server");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    kiwi_b.disconnect().await?;
    kiwi.disconnect().await?;
    tank.disconnect().await
}

fn attr(attrs: &[Property], id: u32) -> Option<u32> {
    attrs.iter().find(|p| p.id == id).map(|p| p.value)
}

fn has_session(found: &[GameSessionSearchWithParticipantsResult], session: u32) -> bool {
    found.iter().any(|r| r.game_session_search_result.session_key.session_id == session)
}

/// Login chain end to end, and presence in the friends list.
async fn login(ctx: &mut Ctx) -> Result<()> {
    let a = ctx.player("Host").await?;
    let b = ctx.player("Guest").await?;
    let online = |list: &[(String, bool)], name: &str| list.iter().find(|(n, _)| n == name).map(|(_, o)| *o);
    ensure!(online(&b.friends().await?, &a.name) == Some(true), "the host isn't shown online to the guest");
    let a_name = a.name.clone();
    a.disconnect().await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    ensure!(online(&b.friends().await?, &a_name) == Some(false), "a player who quit still shows online");
    b.disconnect().await
}

/// Makes `a` and `b` friends: `a` asks, `b` accepts.
async fn befriend(a: &Bot, b: &Bot) -> Result<()> {
    a.friend_change("request", &b.name).await?;
    b.friend_change("accept", &a.name).await?;
    Ok(())
}

/// Joining a friend's game without an invitation (the launcher's and the overlay's Join,
/// `JoinNow`), outside a match (`join-now-match` has the matches): a friend hosting a public
/// room is joined with an invitation marked as requested; one not in a game isn't (OFFLINE);
/// nor oneself. An older invitation from someone else, already waiting, is delivered first and
/// as it is: not as the requested join. A friend who is a member of someone else's party is
/// joined through: the invitation is the friend's, to the host's party, found by the search
/// for the friend - only once the host has the friend as a friend (NOT_FRIENDS_WITH_HOST
/// before), and not through someone who's only a guest of the party (NOT_FRIENDS_WITH_HOST).
async fn join_now(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut guest = ctx.player("Guest").await?;
    let other = ctx.player("Host").await?;
    befriend(&host, &guest).await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = host.create_session(LOBBY).await?;
    host.add_participants(lobby, &[host.pid], &[]).await?;
    // The friend list says who can be joined: that's where the Join button goes.
    let listed = guest.relationships().await?;
    let friend = listed.friends.iter().find(|p| p.username == host.name).ok_or_else(|| eyre!("the host isn't a friend"))?;
    ensure!(
        friend.activity.as_ref().is_some_and(|a| a.joinable),
        "the friend list doesn't say the host can be joined: {friend:?}"
    );

    // A party its host's game announced invite-only needs a real invitation, a friend's too;
    // open again, it can be joined.
    host.set_session(lobby, true).await?;
    let listed = guest.relationships().await?;
    let friend = listed.friends.iter().find(|p| p.username == host.name).ok_or_else(|| eyre!("the host isn't a friend"))?;
    ensure!(
        friend.activity.as_ref().is_some_and(|a| !a.joinable),
        "the friend list offers Join into an invite-only party: {friend:?}"
    );
    let refused = guest.join_now(&host.id).await?;
    ensure!(refused.status() == JoinStatus::Private, "joining an invite-only party answered {:?}", refused.status());
    ensure!(
        guest.poll_invite_event(Duration::from_secs(1)).await?.is_none(),
        "a refused join still queued an invitation"
    );
    host.set_session(lobby, false).await?;

    // A game that starts the join itself (`direct`) still gets the invitation into a party:
    // only a public match is joined without one.
    let asker = ctx.player("Guest").await?;
    befriend(&host, &asker).await?;
    let answer = asker.join_now_direct(&host.id).await?;
    ensure!(
        answer.status() == JoinStatus::Ok && !answer.direct,
        "JoinNow (direct) into a party answered {:?} (direct {}): {}",
        answer.status(),
        answer.direct,
        answer.detail
    );
    let got = asker.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        got.as_ref().is_some_and(|(from, requested)| *from == host.name && *requested),
        "a direct join into a party didn't queue the requested invitation: {got:?}"
    );
    asker.disconnect().await?;

    ensure!(guest.join_now(&guest.id).await.is_err(), "joining oneself wasn't refused");
    let refused = guest.join_now(&other.id).await?;
    ensure!(refused.status() == JoinStatus::Offline, "joining someone not in a game answered {:?}", refused.status());

    // Someone else's invitation is already waiting when the player clicks Join.
    other.invite(&guest.name).await?;
    let answer = guest.join_now(&host.id).await?;
    ensure!(answer.status() == JoinStatus::Ok, "JoinNow answered {:?}: {}", answer.status(), answer.detail);
    let first = guest.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        first.as_ref().is_some_and(|(from, requested)| *from == other.name && !requested),
        "the older invitation isn't delivered first, as an ordinary one: {first:?}"
    );
    let second = guest.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        second.as_ref().is_some_and(|(from, requested)| *from == host.name && *requested),
        "the host's invitation isn't delivered as the requested join: {second:?}"
    );
    // The host's own invitation afterwards (replacing the join request's) is an ordinary one.
    host.invite(&guest.name).await?;
    let third = guest.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        third.as_ref().is_some_and(|(from, requested)| *from == host.name && !requested),
        "the host's own invitation is delivered as a requested join: {third:?}"
    );

    // A friend who is a member of someone else's party: joined through them, once the party's
    // host has them as a friend.
    let mut member = ctx.player("Guest").await?;
    befriend(&member, &guest).await?;
    let mut party_host = ctx.player("Host").await?;
    party_host.register_urls(&["prudp:/address=127.0.0.1;port=3077;sid=15;type=3"]).await?;
    let party = party_host.create_session(LOBBY).await?;
    party_host.add_participants(party, &[party_host.pid], &[]).await?;
    member.register_urls(&["prudp:/address=127.0.0.1;port=3078;sid=15;type=3"]).await?;
    member.add_participants(party, &[member.pid], &[]).await?;
    member.join_session(party).await?;
    let listed = guest.relationships().await?;
    let friend = listed
        .friends
        .iter()
        .find(|p| p.username == member.name)
        .ok_or_else(|| eyre!("the member isn't a friend"))?;
    ensure!(
        friend.activity.as_ref().is_some_and(|a| a.joinable),
        "the friend list doesn't say the member can be joined: {friend:?}"
    );
    let refused = guest.join_now(&member.id).await?;
    ensure!(
        refused.status() == JoinStatus::NotFriendsWithHost,
        "joining through a member the host doesn't trust answered {:?}",
        refused.status()
    );
    befriend(&party_host, &member).await?;
    let answer = guest.join_now(&member.id).await?;
    ensure!(
        answer.status() == JoinStatus::Ok,
        "JoinNow through a member answered {:?}: {}",
        answer.status(),
        answer.detail
    );
    let got = guest.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        got.as_ref().is_some_and(|(from, requested)| *from == member.name && *requested),
        "the member's invitation isn't delivered as the requested join: {got:?}"
    );
    // As the game does on accepting: it searches for the friend it accepted, and must be
    // answered with the host's party.
    let found = guest.search_with_participants(&[member.pid]).await?;
    ensure!(
        found.iter().any(|r| r.game_session_search_result.session_key.session_id == party),
        "the search for the member doesn't lead to the host's party: {found:?}"
    );

    // A friend who is only a guest of that party (they joined it from a search): their
    // invitation wouldn't hold, so they can't bring anyone in, even with the host's trust.
    let mut walker = ctx.player("Guest").await?;
    befriend(&walker, &guest).await?;
    befriend(&party_host, &walker).await?;
    walker.register_urls(&["prudp:/address=127.0.0.1;port=3080;sid=15;type=3"]).await?;
    walker.join_session(party).await?;
    let refused = guest.join_now(&walker.id).await?;
    ensure!(
        refused.status() == JoinStatus::NotFriendsWithHost,
        "joining through a party's guest answered {:?}",
        refused.status()
    );

    // Blocks: the caller's own is named; one against the caller isn't (as with invitations),
    // the friend answers as not in a game.
    guest.friend_change("block", &member.name).await?;
    let refused = guest.join_now(&member.id).await?;
    ensure!(
        refused.status() == JoinStatus::NotFriends,
        "joining someone the caller blocked answered {:?}",
        refused.status()
    );
    host.friend_change("block", &guest.name).await?;
    let refused = guest.join_now(&host.id).await?;
    ensure!(
        refused.status() == JoinStatus::Offline,
        "joining a host who blocked the caller answered {:?}",
        refused.status()
    );

    host.disconnect().await?;
    guest.disconnect().await?;
    other.disconnect().await?;
    member.disconnect().await?;
    party_host.disconnect().await?;
    walker.disconnect().await
}

/// `JoinNow` into a match: a friend in a private match - their own, also with their anteroom
/// beside it, or someone else's - answers PRIVATE, and nothing is queued. A friend in a public
/// match - hosting it, with their anteroom beside it, or a guest of a stranger's - is joined
/// into the match itself, with the requested invitation (not through a host who blocked the
/// caller).
async fn join_now_match(ctx: &mut Ctx) -> Result<()> {
    let mut fan = ctx.player("Guest").await?;

    // A private match needs a real invitation.
    let mut private = ctx.player("Host").await?;
    private.register_urls(&["prudp:/address=127.0.0.1;port=3076;sid=15;type=3"]).await?;
    let game = private.create_session(PRIVATE_MATCH).await?;
    private.add_participants(game, &[], &[private.pid]).await?;
    let refused = fan.join_now(&private.id).await?;
    ensure!(refused.status() == JoinStatus::Private, "joining a private match answered {:?}", refused.status());
    let refused = fan.join_now_direct(&private.id).await?;
    ensure!(
        refused.status() == JoinStatus::Private && !refused.direct,
        "joining a private match (direct) answered {:?}",
        refused.status()
    );
    ensure!(fan.poll_invite_event(Duration::from_secs(1)).await?.is_none(), "a refused join still queued an invitation");

    // A friend hosting a private match, with the anteroom every game opens beside it: the
    // match is what they're in, and it needs a real invitation, a friend's too (the host
    // chose who comes in; the anteroom isn't a way in).
    let mut busy = ctx.player("Host").await?;
    befriend(&busy, &fan).await?;
    busy.register_urls(&["prudp:/address=127.0.0.1;port=3081;sid=15;type=3"]).await?;
    let anteroom = busy.create_session(LOBBY).await?;
    busy.add_participants(anteroom, &[busy.pid], &[]).await?;
    let game = busy.create_session(PRIVATE_MATCH).await?;
    busy.add_participants(game, &[], &[busy.pid]).await?;
    let listed = fan.relationships().await?;
    let friend = listed
        .friends
        .iter()
        .find(|p| p.username == busy.name)
        .ok_or_else(|| eyre!("the private match's host isn't a friend"))?;
    ensure!(
        friend.activity.as_ref().is_some_and(|a| !a.joinable),
        "the friend list offers Join into a friend's private match: {friend:?}"
    );
    let refused = fan.join_now(&busy.id).await?;
    ensure!(
        refused.status() == JoinStatus::Private,
        "joining a friend with an anteroom beside their private match answered {:?}",
        refused.status()
    );
    ensure!(fan.poll_invite_event(Duration::from_secs(1)).await?.is_none(), "a refused join still queued an invitation");

    // A friend in someone else's private match: a real invitation is needed.
    let inside = ctx.player("Guest").await?;
    befriend(&inside, &fan).await?;
    let mut match_host = ctx.player("Host").await?;
    match_host.register_urls(&["prudp:/address=127.0.0.1;port=3079;sid=15;type=3"]).await?;
    befriend(&match_host, &inside).await?;
    let game = match_host.create_session(PRIVATE_MATCH).await?;
    match_host.add_participants(game, &[], &[match_host.pid, inside.pid]).await?;
    let refused = fan.join_now(&inside.id).await?;
    ensure!(
        refused.status() == JoinStatus::Private,
        "joining a friend in a private match answered {:?}",
        refused.status()
    );

    // A friend hosting a public match (a quick match or a public lobby), with the anteroom
    // every game opens beside it: joined into the match itself - the anteroom of a host who is
    // in a match is no way in (the game finds it locked).
    let mut public_host = ctx.player("Host").await?;
    befriend(&public_host, &fan).await?;
    public_host.register_urls(&["prudp:/address=127.0.0.1;port=3082;sid=15;type=3"]).await?;
    let anteroom = public_host.create_session(LOBBY).await?;
    public_host.add_participants(anteroom, &[public_host.pid], &[]).await?;
    let public_game = public_host.create_session(PUBLIC_MATCH).await?;
    public_host.add_participants(public_game, &[public_host.pid], &[]).await?;
    let listed = fan.relationships().await?;
    let friend = listed
        .friends
        .iter()
        .find(|p| p.username == public_host.name)
        .ok_or_else(|| eyre!("the public match's host isn't a friend"))?;
    ensure!(
        friend.activity.as_ref().is_some_and(|a| a.joinable && a.room == "match"),
        "the friend list doesn't say a friend hosting a public match can be joined: {friend:?}"
    );
    let answer = fan.join_now(&public_host.id).await?;
    ensure!(
        answer.status() == JoinStatus::Ok,
        "joining a friend hosting a public match answered {:?}: {}",
        answer.status(),
        answer.detail
    );
    let got = fan.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        got.as_ref().is_some_and(|(from, requested)| *from == public_host.name && *requested),
        "the public match host's invitation isn't delivered as the requested join: {got:?}"
    );
    fan.register_urls(&["prudp:/address=127.0.0.1;port=3083;sid=15;type=3"]).await?;
    let found = fan.search_with_participants(&[public_host.pid]).await?;
    ensure!(
        found.iter().any(|r| r.game_session_search_result.session_key.session_id == public_game),
        "the search for the public match's host doesn't lead to the match: {found:?}"
    );

    // The same join by a game that starts it itself (`direct`): no invitation; its search for
    // the friend is answered as an invitation's would be - the match and the host's anteroom,
    // the joiner already among the match's players - and its join ends the ask.
    let mut quick = ctx.player("Guest").await?;
    befriend(&public_host, &quick).await?;
    quick.register_urls(&["prudp:/address=127.0.0.1;port=3301;sid=15;type=3"]).await?;
    let answer = quick.join_now_direct(&public_host.id).await?;
    ensure!(
        answer.status() == JoinStatus::Ok && answer.direct,
        "JoinNow (direct) into a friend's public match answered {:?} (direct {}): {}",
        answer.status(),
        answer.direct,
        answer.detail
    );
    ensure!(
        quick.poll_invite_event(Duration::from_secs(1)).await?.is_none(),
        "a direct join into a public match queued an invitation"
    );
    let found = quick.search_with_participants(&[public_host.pid]).await?;
    let rooms: Vec<u32> = found.iter().map(|r| r.game_session_search_result.session_key.session_id).collect();
    ensure!(
        rooms.contains(&public_game) && rooms.contains(&anteroom),
        "the direct join's friend search isn't answered with the match and the anteroom: {rooms:?}"
    );
    ensure!(
        found
            .iter()
            .find(|r| r.game_session_search_result.session_key.session_id == public_game)
            .is_some_and(|r| r.participant_ids.contains(&quick.pid)),
        "the joiner isn't put in the match before the answer: {found:?}"
    );
    quick.join_session(public_game).await?;
    match quick.join_now_direct(&public_host.id).await {
        Err(status) if status.code() == tonic::Code::InvalidArgument => {}
        other => eyre::bail!("a direct join into a match the caller got into answered {other:?}"),
    }
    quick.disconnect().await?;
    // Its round under way (as its host's game says): joined mid-round, directly all the same.
    public_host.match_state(true, "RoundState_Started").await?;
    let mut mid_round = ctx.player("Guest").await?;
    befriend(&public_host, &mid_round).await?;
    mid_round.register_urls(&["prudp:/address=127.0.0.1;port=3305;sid=15;type=3"]).await?;
    let answer = mid_round.join_now_direct(&public_host.id).await?;
    ensure!(
        answer.status() == JoinStatus::Ok && answer.direct,
        "JoinNow (direct) into a match under way answered {:?} (direct {}): {}",
        answer.status(),
        answer.direct,
        answer.detail
    );
    let found = mid_round.search_with_participants(&[public_host.pid]).await?;
    ensure!(
        found.iter().any(|r| r.game_session_search_result.session_key.session_id == public_game),
        "the direct join's search doesn't lead into the match under way: {found:?}"
    );
    mid_round.disconnect().await?;
    public_host.match_state(false, "RoundState_PreRound").await?;

    // A match its host's game turned a joiner away from as started (LOCKED_SESSION): the
    // friend list stops offering Join there, and JoinNow says it has started.
    let mut turned_away = ctx.player("Guest").await?;
    turned_away.register_urls(&["prudp:/address=127.0.0.1;port=3088;sid=15;type=3"]).await?;
    let later = ctx.player("Guest").await?;
    befriend(&public_host, &later).await?;
    let offered = |listed: server_api::friends::RelationshipsResponse| {
        listed
            .friends
            .iter()
            .find(|p| p.username == public_host.name)
            .and_then(|p| p.activity.as_ref())
            .is_some_and(|a| a.joinable)
    };
    // A report about a room the server never gave the player counts for nothing: the game
    // names any session id it likes.
    turned_away.report_failed_joins(&[(public_game, 0x9718_2b1b)]).await?;
    ensure!(offered(later.relationships().await?), "a made-up report closed the match to Join");
    // Turned away from the room its search led to: the match counts as started.
    let mut searcher = ctx.player("Guest").await?;
    searcher.register_urls(&["prudp:/address=127.0.0.1;port=3089;sid=15;type=3"]).await?;
    let found = searcher.search_sessions(PUBLIC_MATCH).await?;
    ensure!(
        found.iter().any(|(session, _)| *session == public_game),
        "matchmaking doesn't find the public match: {found:?}"
    );
    searcher.report_failed_joins(&[(public_game, 0x9718_2b1b)]).await?;
    ensure!(
        !offered(later.relationships().await?),
        "the friend list still offers Join into a match a join was refused from as started"
    );
    let refused = later.join_now(&public_host.id).await?;
    ensure!(refused.status() == JoinStatus::Started, "joining a started match answered {:?}", refused.status());
    let refused = later.join_now_direct(&public_host.id).await?;
    ensure!(
        refused.status() == JoinStatus::Started && !refused.direct,
        "joining a started match (direct) answered {:?} (direct {})",
        refused.status(),
        refused.direct
    );
    // Nor does matchmaking hand it out any more: a searcher's game waited on it or was
    // turned away, and one started match kept everyone from playing (eu1, 24-25 Oct).
    let mut next = ctx.player("Guest").await?;
    next.register_urls(&["prudp:/address=127.0.0.1;port=3090;sid=15;type=3"]).await?;
    let found = next.search_sessions(PUBLIC_MATCH).await?;
    ensure!(
        !found.iter().any(|(session, _)| *session == public_game),
        "matchmaking still finds a match a join was refused from as started: {found:?}"
    );
    next.disconnect().await?;
    turned_away.disconnect().await?;
    later.disconnect().await?;
    searcher.disconnect().await?;

    // A friend who joined a stranger's public match (a guest of it, from matchmaking), their
    // own anteroom beside it: joined through them into that match, the host's trust not needed
    // (anyone may join a public match) - unless the host and the caller blocked each other.
    let mut player = ctx.player("Guest").await?;
    befriend(&player, &fan).await?;
    let mut stranger_host = ctx.player("Host").await?;
    stranger_host.register_urls(&["prudp:/address=127.0.0.1;port=3084;sid=15;type=3"]).await?;
    let stranger_game = stranger_host.create_session(PUBLIC_MATCH).await?;
    stranger_host.add_participants(stranger_game, &[stranger_host.pid], &[]).await?;
    player.register_urls(&["prudp:/address=127.0.0.1;port=3085;sid=15;type=3"]).await?;
    let own = player.create_session(LOBBY).await?;
    player.add_participants(own, &[player.pid], &[]).await?;
    player.join_session(stranger_game).await?;
    let listed = fan.relationships().await?;
    let friend = listed
        .friends
        .iter()
        .find(|p| p.username == player.name)
        .ok_or_else(|| eyre!("the public match's guest isn't a friend"))?;
    ensure!(
        friend.activity.as_ref().is_some_and(|a| a.joinable && a.room == "match"),
        "the friend list doesn't say a friend in a public match can be joined: {friend:?}"
    );
    let answer = fan.join_now(&player.id).await?;
    ensure!(
        answer.status() == JoinStatus::Ok,
        "joining a friend in someone else's public match answered {:?}: {}",
        answer.status(),
        answer.detail
    );
    let got = fan.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        got.as_ref().is_some_and(|(from, requested)| *from == player.name && *requested),
        "the public match guest's invitation isn't delivered as the requested join: {got:?}"
    );
    let found = fan.search_with_participants(&[player.pid]).await?;
    ensure!(
        found.iter().any(|r| r.game_session_search_result.session_key.session_id == stranger_game),
        "the search for the public match's guest doesn't lead to the match: {found:?}"
    );
    // Through them by a game that starts the join itself: no invitation, the same match.
    let mut buddy = ctx.player("Guest").await?;
    befriend(&player, &buddy).await?;
    let answer = buddy.join_now_direct(&player.id).await?;
    ensure!(
        answer.status() == JoinStatus::Ok && answer.direct,
        "JoinNow (direct) through a guest of a public match answered {:?} (direct {}): {}",
        answer.status(),
        answer.direct,
        answer.detail
    );
    ensure!(
        buddy.poll_invite_event(Duration::from_secs(1)).await?.is_none(),
        "a direct join through a guest queued an invitation"
    );
    buddy.register_urls(&["prudp:/address=127.0.0.1;port=3302;sid=15;type=3"]).await?;
    let found = buddy.search_with_participants(&[player.pid]).await?;
    ensure!(
        found.iter().any(|r| r.game_session_search_result.session_key.session_id == stranger_game),
        "the direct join's search for the guest doesn't lead to the match: {found:?}"
    );
    buddy.disconnect().await?;
    // A host who blocked the caller isn't named (as with invitations): the friend answers as
    // not in a game.
    stranger_host.friend_change("block", &fan.name).await?;
    let refused = fan.join_now(&player.id).await?;
    ensure!(
        refused.status() == JoinStatus::Offline,
        "joining into the public match of a host who blocked the caller answered {:?}",
        refused.status()
    );

    // Already in the match (joined from the search): nothing to join.
    fan.join_session(public_game).await?;
    match fan.join_now(&public_host.id).await {
        Err(status) if status.code() == tonic::Code::InvalidArgument => {}
        other => eyre::bail!("joining a match the caller is already in answered {other:?}"),
    }

    // A friend's join request into a public match its host then makes private (invite-only):
    // its invitation no longer leads in, as a search wouldn't - the host never invited anyone.
    let mut late = ctx.player("Guest").await?;
    let mut closing = ctx.player("Host").await?;
    befriend(&closing, &late).await?;
    closing.register_urls(&["prudp:/address=127.0.0.1;port=3086;sid=15;type=3"]).await?;
    let closing_game = closing.create_session(PUBLIC_MATCH).await?;
    closing.add_participants(closing_game, &[closing.pid], &[]).await?;
    let answer = late.join_now(&closing.id).await?;
    ensure!(
        answer.status() == JoinStatus::Ok,
        "joining a friend hosting a public match answered {:?}: {}",
        answer.status(),
        answer.detail
    );
    let got = late.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        got.as_ref().is_some_and(|(_, requested)| *requested),
        "the join request isn't delivered as requested: {got:?}"
    );
    // So for a direct join (no invitation): the match it asked for stops leading in.
    let mut later_one = ctx.player("Guest").await?;
    befriend(&closing, &later_one).await?;
    let answer = later_one.join_now_direct(&closing.id).await?;
    ensure!(answer.status() == JoinStatus::Ok && answer.direct, "JoinNow (direct) answered {:?}", answer.status());
    closing.set_session(closing_game, true).await?;
    later_one.register_urls(&["prudp:/address=127.0.0.1;port=3303;sid=15;type=3"]).await?;
    let found = later_one.search_with_participants(&[closing.pid]).await?;
    ensure!(
        !found.iter().any(|r| r.game_session_search_result.session_key.session_id == closing_game),
        "a direct join still leads into a match its host made private: {found:?}"
    );
    later_one.disconnect().await?;
    late.register_urls(&["prudp:/address=127.0.0.1;port=3087;sid=15;type=3"]).await?;
    let found = late.search_with_participants(&[closing.pid]).await?;
    ensure!(
        !found.iter().any(|r| r.game_session_search_result.session_key.session_id == closing_game),
        "a join request still leads into a match its host made private: {found:?}"
    );

    fan.disconnect().await?;
    private.disconnect().await?;
    busy.disconnect().await?;
    inside.disconnect().await?;
    match_host.disconnect().await?;
    public_host.disconnect().await?;
    player.disconnect().await?;
    late.disconnect().await?;
    closing.disconnect().await?;
    stranger_host.disconnect().await
}

/// Choosing your match (the 0.5.0 plan's L2): "New match" makes the player's searches find
/// nothing until they host one, so their game starts a fresh match rather than join an open
/// one; taken back, or once they host, searches find matches again. A public match picked from
/// the lobby browser is joined by its room (`JoinRoom`, the requested invitation from its
/// host); a private match, a party, or a host who blocked the caller answer NOT_FOUND alike,
/// and the caller's own block of the host is named. A match with someone the searcher blocked
/// in it is left out of their searches, and one with someone who blocked the searcher too.
/// The launcher's Matches tab (Lobbies): a public match in full (its host, a party, a friend,
/// its state, round and sides from the host's game), one hosted by someone the viewer blocked
/// left out and counted, a private one only counted.
async fn lobbies(ctx: &mut Ctx) -> Result<()> {
    let map = 920_000 + ctx.run;
    let open = format!("113 => 0;103 => 1;3 => 8;4 => 0;102 => 7;101 => {map}");
    let mut host = ctx.player("Host").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3191;sid=15;type=3"]).await?;
    let room = host.create_session(&open).await?;
    host.add_participants(room, &[host.pid], &[]).await?;
    // Two who came as a party: one's party, both in it, then both into the match.
    let mut leader = ctx.player("Guest").await?;
    leader.register_urls(&["prudp:/address=127.0.0.1;port=3192;sid=15;type=3"]).await?;
    let mut member = ctx.player("Guest").await?;
    member.register_urls(&["prudp:/address=127.0.0.1;port=3193;sid=15;type=3"]).await?;
    let party = leader.create_session("113 => 1;3 => 4;4 => 0").await?;
    leader.add_participants(party, &[leader.pid], &[]).await?;
    member.join_session(party).await?;
    leader.join_session(room).await?;
    member.join_session(room).await?;
    // The viewer, a friend of the host's.
    let mut viewer = ctx.player("Guest").await?;
    viewer.register_urls(&["prudp:/address=127.0.0.1;port=3194;sid=15;type=3"]).await?;
    viewer.friend_change("request", &host.name).await?;
    host.friend_change("accept", &viewer.name).await?;
    // A match whose host the viewer blocked, and a private one.
    let mut blocked = ctx.player("Host").await?;
    blocked.register_urls(&["prudp:/address=127.0.0.1;port=3195;sid=15;type=3"]).await?;
    let hidden = blocked.create_session(&open).await?;
    blocked.add_participants(hidden, &[blocked.pid], &[]).await?;
    viewer.friend_change("block", &blocked.name).await?;
    let mut private = ctx.player("Host").await?;
    private.register_urls(&["prudp:/address=127.0.0.1;port=3196;sid=15;type=3"]).await?;
    let secret = private.create_session(&format!("113 => 0;103 => 1;3 => 0;4 => 4;102 => 7;101 => {map}")).await?;
    private.add_participants(secret, &[private.pid], &[]).await?;
    // The host's game: a round started, and who's on which side.
    host.match_state_with_team(false, "RoundState_PreRound", &[]).await?;
    host.match_state_with_team(true, "RoundState_Started", &[(&host.name, "spy"), (&leader.name, "merc"), (&member.name, "merc")])
        .await?;

    let seen = viewer.lobbies().await?;
    let mine = seen
        .lobbies
        .iter()
        .find(|l| l.room == room)
        .ok_or_else(|| eyre!("the host's match isn't listed: {seen:?}"))?;
    ensure!(!seen.lobbies.iter().any(|l| l.room == hidden), "a match hosted by someone the viewer blocked is listed");
    ensure!(!seen.lobbies.iter().any(|l| l.room == secret), "a private match is listed");
    ensure!(seen.hidden_blocked >= 1 && seen.private_matches >= 1, "left-out matches aren't counted: {seen:?}");
    ensure!(seen.lobbies.first().map(|l| l.room) == Some(room), "a friend's match isn't first");
    let names: Vec<&str> = mine.players.iter().map(|p| p.name.as_str()).collect();
    ensure!(names.len() == 3 && names[0] == host.name, "players (the host first): {names:?}");
    let p = |name: &str| mine.players.iter().find(|p| p.name == name);
    ensure!(p(&host.name).is_some_and(|p| p.host && p.friend && p.team == "spy"), "the host: {:?}", p(&host.name));
    let (l, m) = (p(&leader.name), p(&member.name));
    ensure!(
        l.zip(m).is_some_and(|(l, m)| l.party != 0 && l.party == m.party && l.team == "merc" && !l.friend),
        "the party: {l:?} {m:?}"
    );
    ensure!(
        mine.under_way && mine.state == "RoundState_Started" && mine.round == 1 && mine.seats == 8 && mine.settings.contains_key("m_fSpyRespawnTime"),
        "the match's state: {mine:?}"
    );
    // A guest of the match sees it too.
    ensure!(leader.lobbies().await?.lobbies.iter().any(|l| l.room == room), "a player in it doesn't see their match");
    for bot in [host, leader, member, viewer, blocked, private] {
        bot.disconnect().await?;
    }
    Ok(())
}

async fn choose_match(ctx: &mut Ctx) -> Result<()> {
    // A map no other scenario's matches have, so only these are found.
    let map = 910_000 + ctx.run;
    let open = format!("113 => 0;103 => 1;3 => 8;4 => 0;102 => 8;101 => {map}");
    let mut camper = ctx.player("Host").await?;
    camper.register_urls(&["prudp:/address=127.0.0.1;port=3091;sid=15;type=3"]).await?;
    let camped = camper.create_session(&open).await?;
    camper.add_participants(camped, &[camper.pid], &[]).await?;
    let mut seeker = ctx.player("Guest").await?;
    seeker.register_urls(&["prudp:/address=127.0.0.1;port=3092;sid=15;type=3"]).await?;
    let finds = |found: &[(u32, u32)], room: u32| found.iter().any(|(s, _)| *s == room);
    ensure!(finds(&seeker.search_sessions(&open).await?, camped), "the open match isn't found to begin with");

    // New match: nothing found, for both of the game's searches; taken back, found again.
    ensure!(seeker.new_match(true).await? > 0, "a new match asked for doesn't say how long it holds");
    ensure!(
        seeker.search_sessions(&open).await?.is_empty(),
        "a player who asked for a new match was offered an open one"
    );
    ensure!(seeker.search_sessions(&open).await?.is_empty(), "the game's second search found an open match");
    ensure!(seeker.new_match(false).await? == 0, "taking it back still holds");
    ensure!(finds(&seeker.search_sessions(&open).await?, camped), "taken back, the open match isn't found");

    // Asked again, then hosting: their own match is open to others, and their searches find
    // matches again.
    seeker.new_match(true).await?;
    ensure!(seeker.search_sessions(&open).await?.is_empty(), "asked again, an open match was offered");
    let fresh = seeker.create_session(&open).await?;
    seeker.add_participants(fresh, &[seeker.pid], &[]).await?;
    ensure!(
        finds(&seeker.search_sessions(&open).await?, camped),
        "after hosting, the player's searches still find nothing"
    );
    let mut other = ctx.player("Guest").await?;
    other.register_urls(&["prudp:/address=127.0.0.1;port=3093;sid=15;type=3"]).await?;
    let found = other.search_sessions(&open).await?;
    ensure!(finds(&found, fresh) && finds(&found, camped), "another player doesn't find both matches: {found:?}");

    // Someone blocked in a match, its host or one of its players: that match is left out of
    // the blocker's searches, and only theirs.
    other.friend_change("block", &camper.name).await?;
    let found = other.search_sessions(&open).await?;
    ensure!(finds(&found, fresh) && !finds(&found, camped), "a match hosted by someone blocked was offered: {found:?}");
    let mut member = ctx.player("Guest").await?;
    member.register_urls(&["prudp:/address=127.0.0.1;port=3096;sid=15;type=3"]).await?;
    member.join_session(fresh).await?;
    other.friend_change("block", &member.name).await?;
    ensure!(other.search_sessions(&open).await?.is_empty(), "a match with a blocked player in it was offered");
    // And the other way (0.5.7, Tea_bag's report: a blocked player's Quick match put them in the
    // blocker's lobby): a match the blocker is in is left out of the blocked player's searches.
    let theirs = other.create_session(&open).await?;
    other.add_participants(theirs, &[other.pid], &[]).await?;
    let found = member.search_sessions(&open).await?;
    ensure!(!finds(&found, theirs), "the blocker's match was offered to a player they blocked: {found:?}");
    let mut bystander = ctx.player("Guest").await?;
    bystander.register_urls(&["prudp:/address=127.0.0.1;port=3095;sid=15;type=3"]).await?;
    let found = bystander.search_sessions(&open).await?;
    ensure!(
        finds(&found, fresh) && finds(&found, camped) && finds(&found, theirs),
        "someone else's block hid matches from another player: {found:?}"
    );
    other.delete_session(theirs).await?;
    // And picked from the Matches tab: the blocker a guest in someone else's match is the same
    // "gone" to the player they blocked (Join checked the host only).
    let side = bystander.create_session(&open).await?;
    bystander.add_participants(side, &[bystander.pid], &[]).await?;
    other.join_session(side).await?;
    let refused = member.join_room(side).await?;
    ensure!(
        refused.status() == JoinStatus::NotFound,
        "a match with a guest who blocked the picker answered {:?}: {}",
        refused.status(),
        refused.detail
    );
    other.leave_session(side).await?;
    bystander.delete_session(side).await?;
    bystander.disconnect().await?;
    other.friend_change("unblock", &camper.name).await?;
    other.friend_change("unblock", &member.name).await?;
    member.disconnect().await?;

    // Join room: a public match picked from the browser, joined with its host's invitation.
    let picker = ctx.player("Guest").await?;
    let answer = picker.join_room(fresh).await?;
    ensure!(
        answer.status() == JoinStatus::Ok,
        "joining a picked public match answered {:?}: {}",
        answer.status(),
        answer.detail
    );
    ensure!(
        answer.host_id == seeker.id,
        "the picked match's host isn't named for the join request: {:?}",
        answer.host_id
    );
    let got = picker.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        got.as_ref().is_some_and(|(from, requested)| *from == seeker.name && *requested),
        "the picked match's host's invitation isn't delivered as the requested join: {got:?}"
    );
    // Picked by a game that starts the join itself (`direct`): no invitation, the host named,
    // and the game's search for the host leads into the match.
    let mut chooser = ctx.player("Guest").await?;
    let answer = chooser.join_room_direct(fresh).await?;
    ensure!(
        answer.status() == JoinStatus::Ok && answer.direct && answer.host_id == seeker.id,
        "joining a picked public match (direct) answered {:?} (direct {}, host {:?}): {}",
        answer.status(),
        answer.direct,
        answer.host_id,
        answer.detail
    );
    ensure!(chooser.poll_invite_event(Duration::from_secs(1)).await?.is_none(), "a direct pick queued an invitation");
    chooser.register_urls(&["prudp:/address=127.0.0.1;port=3304;sid=15;type=3"]).await?;
    let found = chooser.search_with_participants(&[seeker.pid]).await?;
    ensure!(
        found.iter().any(|r| r.game_session_search_result.session_key.session_id == fresh),
        "the direct pick's search for the host doesn't lead to the match: {found:?}"
    );
    chooser.disconnect().await?;
    // Not a match: a party, a private match, a room that isn't there.
    let mut partying = ctx.player("Host").await?;
    partying.register_urls(&["prudp:/address=127.0.0.1;port=3094;sid=15;type=3"]).await?;
    let party = partying.create_session(LOBBY).await?;
    partying.add_participants(party, &[partying.pid], &[]).await?;
    let private = partying.create_session(PRIVATE_MATCH).await?;
    partying.add_participants(private, &[], &[partying.pid]).await?;
    for (room, what) in [(party, "a party"), (private, "a private match"), (u32::MAX - 1, "a room that isn't there")] {
        let refused = picker.join_room(room).await?;
        ensure!(refused.status() == JoinStatus::NotFound, "joining {what} from the browser answered {:?}", refused.status());
    }
    ensure!(
        picker.poll_invite_event(Duration::from_secs(1)).await?.is_none(),
        "a refused pick still queued an invitation"
    );
    // Blocks: the host's is unsaid, the caller's own is named.
    camper.friend_change("block", &picker.name).await?;
    let refused = picker.join_room(camped).await?;
    ensure!(refused.status() == JoinStatus::NotFound, "a host who blocked the picker answered {:?}", refused.status());
    camper.friend_change("unblock", &picker.name).await?;
    picker.friend_change("block", &camper.name).await?;
    let refused = picker.join_room(camped).await?;
    ensure!(
        refused.status() == JoinStatus::NotFriends,
        "picking a match of a host one blocked answered {:?}",
        refused.status()
    );

    camper.disconnect().await?;
    seeker.disconnect().await?;
    other.disconnect().await?;
    partying.disconnect().await?;
    picker.disconnect().await
}

/// A public Spies vs Mercs match room (room kind 0, public seats), as matchmaking makes it.
const PUBLIC_MATCH: &str = "113 => 0;103 => 1;3 => 8;4 => 0;102 => 8";

/// Invite into a lobby: delivered, found by the friend search, joinable.
async fn lobby_invite(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    a.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;

    a.invite(&b.name).await?;
    let from = b.poll_invite(Duration::from_secs(3)).await?;
    ensure!(from.as_deref() == Some(a.name.as_str()), "invite not delivered (got {from:?})");

    let found = b.search_with_participants(&[a.pid]).await?;
    let room = found
        .iter()
        .find(|r| r.game_session_search_result.session_key.session_id == lobby)
        .ok_or_else(|| eyre!("the friend search didn't return the host's lobby: {found:?}"))?;
    ensure!(room.game_session_search_result.host_pid == a.pid, "wrong host");
    ensure!(!room.game_session_search_result.host_urls.0.is_empty(), "no host address to connect to");

    b.add_participants(lobby, &[b.pid], &[]).await?;
    b.join_session(lobby).await?;
    ensure!(b.wait_notification(Duration::from_millis(500)).await?.is_none(), "a public lobby join got a push");
    a.disconnect().await?;
    b.disconnect().await
}

/// Invite into a private match: the search returns the match room and the
/// host's lobby, and the guest that adds itself gets the "come in" push.
async fn private_match_invite(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    a.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    b.register_urls(&["prudp:/address=127.0.0.1;port=3075;sid=15;type=3"]).await?;
    let lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    let game = a.create_session(PRIVATE_MATCH).await?;
    a.add_participants(game, &[], &[a.pid]).await?;
    // As the game does: the host's lobby is announced invite-only, and the guest isn't in it
    // (e.g. invited back after leaving the match). The answer must still carry it.
    a.set_session(lobby, true).await?;
    let own = b.create_session(LOBBY).await?; // every player opens a lobby on entering multiplayer
    b.add_participants(own, &[b.pid], &[]).await?;

    a.invite(&b.name).await?;
    ensure!(b.poll_invite(Duration::from_secs(3)).await?.is_some(), "invite not delivered");
    let found = b.search_with_participants(&[a.pid]).await?;
    let kinds: Vec<(u32, Option<u32>)> = found
        .iter()
        .map(|r| (r.game_session_search_result.session_key.session_id, attr(&r.game_session_search_result.attributes.0, 113)))
        .collect();
    ensure!(kinds.contains(&(game, Some(0))), "the match room is missing from the answer: {kinds:?}");
    ensure!(kinds.iter().any(|(_, k)| *k == Some(1)), "the host's lobby is missing from the answer: {kinds:?}");

    // The game's invite route: abandon and split out of its own lobby, then add itself.
    b.abandon_session(own).await?;
    b.split_session(own).await?;
    b.add_participants(game, &[], &[b.pid]).await?;
    let push = b
        .wait_notification(Duration::from_secs(3))
        .await?
        .ok_or_else(|| eyre!("no 'come in' push for the private match"))?;
    ensure!(push.ui_type == 7003, "push type {} (want 7003)", push.ui_type);
    ensure!(push.ui_param_1 == b.pid, "push names player {} (want {})", push.ui_param_1, b.pid);
    ensure!(push.ui_param_2 == game, "push names session {} (want {game})", push.ui_param_2);
    a.disconnect().await?;
    b.disconnect().await
}

/// A room full at its current size (attributes 3 + 4, as the host last sent them) isn't
/// offered by matchmaking, and an invitee isn't put into it; the host raising the size (co-op
/// lobbies go from 2 to 4-6) opens it again.
async fn full_room(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut guest = ctx.player("Guest").await?;
    let mut seeker = ctx.player("Seeker").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    // A public co-op room on a map no other scenario has, at the default 2 seats.
    let map = 910_000 + ctx.run;
    let coop = |public: u32| format!("113 => 0;103 => 0;102 => 3;101 => {map};3 => {public};4 => 0");
    let query = format!("113 => 0;103 => 0;102 => 3;101 => {map}");
    let room = host.create_session(&coop(2)).await?;
    host.add_participants(room, &[], &[host.pid]).await?;
    let offered = |found: Vec<(u32, u32)>| found.iter().any(|(s, _)| *s == room);
    ensure!(offered(seeker.search_sessions(&query).await?), "a co-op room with a free seat isn't offered");
    guest.join_session(room).await?;
    ensure!(!offered(seeker.search_sessions(&query).await?), "a full co-op room (2 of 2) is offered");
    ensure!(!seeker.search_sessions_plain().await?.iter().any(|&(s, _)| s == room), "the plain search lists a full room");
    host.update_session(room, &coop(4)).await?;
    ensure!(offered(seeker.search_sessions(&query).await?), "raised to 4 seats, 2 in it: not offered");

    // A private 2-seat co-op match, two invited: the first takes the seat, the second isn't
    // put into it until the host raises the size.
    let mut second = ctx.player("Second").await?;
    let game = host.create_session("113 => 0;103 => 0;102 => 3;3 => 0;4 => 2").await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    host.set_session(game, true).await?;
    host.invite(&seeker.name).await?;
    host.invite(&second.name).await?;
    ensure!(seeker.poll_invite(Duration::from_secs(3)).await?.is_some(), "invite not delivered");
    ensure!(second.poll_invite(Duration::from_secs(3)).await?.is_some(), "second invite not delivered");
    ensure!(
        has_session(&seeker.search_with_participants(&[host.pid]).await?, game),
        "the invited player doesn't find the match"
    );
    let members = |found: &[GameSessionSearchWithParticipantsResult]| {
        found
            .iter()
            .find(|r| r.game_session_search_result.session_key.session_id == game)
            .map(|r| r.participant_ids.0.clone())
            .unwrap_or_default()
    };
    ensure!(
        members(&host.search_with_participants(&[host.pid]).await?).contains(&seeker.pid),
        "the first invitee wasn't added"
    );
    let found = second.search_with_participants(&[host.pid]).await?;
    ensure!(has_session(&found, game), "the second invitee isn't answered with the match");
    ensure!(!members(&found).contains(&second.pid), "the second invitee was put into a full match");
    host.update_session(game, "113 => 0;103 => 0;102 => 3;3 => 0;4 => 4").await?;
    ensure!(
        members(&second.search_with_participants(&[host.pid]).await?).contains(&second.pid),
        "raised to 4 seats, the second invitee still isn't added"
    );
    for bot in [host, guest, seeker, second] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// The host leaving a public match its guests (who joined from a search) are still in ends
/// it for nobody: a guest's game may split it to carry on. A stranger still may not.
async fn host_leaves_match(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut guest = ctx.player("Guest").await?;
    let mut stranger = ctx.player("Stranger").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let game = host.create_session("113 => 0;103 => 0;102 => 3;3 => 4;4 => 0").await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    guest.join_session(game).await?;
    ensure!(stranger.split_session(game).await.is_err(), "a stranger split the match");
    host.abandon_session(game).await?;
    let split = guest
        .split_session(game)
        .await
        .map_err(|e| eyre!("a guest's split of the match its host left was refused: {e}"))?;
    ensure!(split != game, "the split made no new session");
    ensure!(stranger.split_session(game).await.is_err(), "a stranger split the match once its host left");
    for bot in [host, guest, stranger] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// Host migration: a party's host leaves and the member Storm elected takes the party over,
/// the way the game does it: RegisterURLs, SplitSession of the party, AddParticipants of
/// itself, RemoveParticipants of the old host, UpdateSession. The other members' games make
/// no call (they follow the new host over Storm), and the old host's own AbandonSession and
/// LeaveSession come after (their game leaves over Storm first). The party carries on under
/// the new host with everyone left in it, and the old one ends. The same for a public match
/// its guests (who joined from a search) carry on.
async fn host_migration(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut heir = ctx.player("Heir").await?;
    let mut member = ctx.player("Member").await?;
    let mut friend = ctx.player("Friend").await?;
    for (bot, port) in [(&mut host, 3074), (&mut heir, 3075), (&mut member, 3076)] {
        bot.register_urls(&[&format!("prudp:/address=127.0.0.1;port={port};sid=15;type=3")]).await?;
    }
    let party = host.create_session(LOBBY).await?;
    host.add_participants(party, &[host.pid], &[]).await?;
    for p in [&mut heir, &mut member] {
        p.add_participants(party, &[p.pid], &[]).await?;
        p.join_session(party).await?;
    }
    let room = |found: &[GameSessionSearchWithParticipantsResult], session: u32| {
        found.iter().find(|r| r.game_session_search_result.session_key.session_id == session).map(|r| {
            let mut members = r.participant_ids.0.clone();
            members.sort_unstable();
            (r.game_session_search_result.host_pid, members, !r.game_session_search_result.host_urls.0.is_empty())
        })
    };
    let sorted = |mut pids: Vec<u32>| {
        pids.sort_unstable();
        pids
    };

    // The host leaves: over Storm, and on the server its game abandons the party (a session
    // that may migrate is abandoned, not deleted); the heir's game migrates. (The host's
    // abandon arriving after the split: host-migration-guest.)
    host.abandon_session(party).await?;
    heir.register_urls(&["prudp:/address=127.0.0.1;port=3075;sid=15;type=3"]).await?;
    let migrated = heir
        .split_session(party)
        .await
        .map_err(|e| eyre!("the heir's split of the party its host left was refused: {e}"))?;
    ensure!(migrated != party, "the split made no new session");
    heir.add_participants(migrated, &[heir.pid], &[]).await?;
    heir.remove_participants(migrated, &[host.pid]).await?;
    heir.update_session(migrated, LOBBY).await?;
    let found = friend.search_with_participants(&[member.pid]).await?;
    ensure!(
        room(&found, migrated) == Some((heir.pid, sorted(vec![heir.pid, member.pid]), true)),
        "the migrated party isn't the heir's with everyone left in it, or the member isn't found there: {:?} (want host {}, members {:?})",
        found
            .iter()
            .map(|r| (
                r.game_session_search_result.session_key.session_id,
                r.game_session_search_result.host_pid,
                r.participant_ids.0.clone()
            ))
            .collect::<Vec<_>>(),
        heir.pid,
        sorted(vec![heir.pid, member.pid])
    );
    ensure!(room(&found, party).is_none(), "the member is still found in the old party");

    // Another member's game running the same migration joins the same party, not a new one.
    let again = member
        .split_session(party)
        .await
        .map_err(|e| eyre!("a member's split of the migrated party was refused: {e}"))?;
    ensure!(again == migrated, "a second split of the migrated party made another session ({again}, not {migrated})");
    member.add_participants(migrated, &[member.pid], &[]).await?;
    ensure!(
        room(&friend.search_with_participants(&[heir.pid]).await?, migrated) == Some((heir.pid, sorted(vec![heir.pid, member.pid]), true)),
        "after the second split, the migrated party lost someone"
    );

    // The old host's last call arrives: it's gone from both, and the old party ends.
    host.leave_session(party).await?;
    let found = friend.search_with_participants(&[host.pid, heir.pid, member.pid]).await?;
    ensure!(room(&found, party).is_none(), "the old party is still there after its host left");
    ensure!(
        room(&found, migrated).is_some_and(|(_, members, _)| !members.contains(&host.pid)),
        "the old host is in the migrated party"
    );

    // A public match: the host abandons first, then a guest's game migrates; the other guest
    // carries on with it.
    let mut guest = ctx.player("Guest").await?;
    let mut other = ctx.player("Guest").await?;
    let game = host.create_session("113 => 0;103 => 0;102 => 3;3 => 4;4 => 0").await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    guest.join_session(game).await?;
    other.join_session(game).await?;
    host.abandon_session(game).await?;
    let carried = guest.split_session(game).await.map_err(|e| eyre!("the guest's split of the match was refused: {e}"))?;
    guest.add_participants(carried, &[], &[guest.pid]).await?;
    let found = friend.search_with_participants(&[other.pid]).await?;
    ensure!(
        room(&found, carried).is_some_and(|(h, members, _)| h == guest.pid && members == sorted(vec![guest.pid, other.pid])),
        "the other guest didn't carry on in the migrated match: {:?}",
        room(&found, carried)
    );
    ensure!(room(&found, game).is_none(), "the other guest is still found in the match its host left");
    for bot in [host, heir, member, friend, guest, other] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// The members, sorted, and the host of `session` in a search's results.
fn room_in(found: &[GameSessionSearchWithParticipantsResult], session: u32) -> Option<(u32, Vec<u32>)> {
    found.iter().find(|r| r.game_session_search_result.session_key.session_id == session).map(|r| {
        let mut members = r.participant_ids.0.clone();
        members.sort_unstable();
        (r.game_session_search_result.host_pid, members)
    })
}

/// The abandon variant of a host migration: the game taking over a match lobby whose host left
/// first abandons it (its online service still holds a session of its own, `StateAbandon`
/// before `StateMigrateHost`), then splits it. It still takes the others along, but only once
/// the host is out of it: a member who abandons while its host is still there splits off alone.
async fn host_migration_abandon(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut heir = ctx.player("Heir").await?;
    let mut guest = ctx.player("Guest").await?;
    let mut friend = ctx.player("Friend").await?;
    let game = host.create_session("113 => 0;103 => 0;102 => 3;3 => 4;4 => 0").await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    heir.join_session(game).await?;
    guest.join_session(game).await?;

    // The host's game leaves (AbandonSession, as a session that may migrate does), then the
    // heir's game abandons and splits.
    host.abandon_session(game).await?;
    heir.abandon_session(game).await?;
    let migrated = heir
        .split_session(game)
        .await
        .map_err(|e| eyre!("the heir's split of the match it abandoned was refused: {e}"))?;
    ensure!(migrated != game, "the split made no new session");
    heir.add_participants(migrated, &[], &[heir.pid]).await?;
    let mut both = vec![heir.pid, guest.pid];
    both.sort_unstable();
    let found = friend.search_with_participants(&[guest.pid]).await?;
    ensure!(
        room_in(&found, migrated) == Some((heir.pid, both.clone())),
        "the guest didn't carry on in the heir's match: {:?}",
        room_in(&found, migrated)
    );
    ensure!(room_in(&found, game).is_none(), "the guest is still found in the match its host left");

    // A member who abandons and splits while its host is still in: alone, the others stay.
    let party = host.create_session(LOBBY).await?;
    host.add_participants(party, &[host.pid], &[]).await?;
    for p in [&mut heir, &mut guest] {
        p.add_participants(party, &[p.pid], &[]).await?;
        p.join_session(party).await?;
    }
    heir.abandon_session(party).await?;
    let own = heir
        .split_session(party)
        .await
        .map_err(|e| eyre!("a member's split of the party it abandoned was refused: {e}"))?;
    let mut stay = vec![host.pid, guest.pid];
    stay.sort_unstable();
    let found = friend.search_with_participants(&[guest.pid, heir.pid]).await?;
    ensure!(
        room_in(&found, party) == Some((host.pid, stay)),
        "the party lost someone to a member splitting off: {:?}",
        room_in(&found, party)
    );
    ensure!(
        room_in(&found, own).is_none_or(|(h, members)| h == heir.pid && !members.contains(&guest.pid)),
        "the member splitting off took the guest along: {:?}",
        room_in(&found, own)
    );
    for bot in [host, heir, guest, friend] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A guest splits a match while its host is still in it and signed in: nothing tells that from
/// a guest splitting off on its own, so only the guest moves. The others follow once the host
/// leaves it (its AbandonSession arriving after the split), or signs out, or when their own
/// game splits the same match.
async fn host_migration_guest(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut first = ctx.player("Guest").await?;
    let mut second = ctx.player("Guest").await?;
    let mut third = ctx.player("Guest").await?;
    let mut friend = ctx.player("Friend").await?;
    let attributes = "113 => 0;103 => 0;102 => 3;3 => 4;4 => 0";
    let sorted = |mut pids: Vec<u32>| {
        pids.sort_unstable();
        pids
    };

    // The host's leave comes after the split.
    let game = host.create_session(attributes).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    for g in [&mut first, &mut second, &mut third] {
        g.join_session(game).await?;
    }
    let split = first.split_session(game).await.map_err(|e| eyre!("the guest's split of the match was refused: {e}"))?;
    ensure!(split != game, "the split made no new session");
    first.add_participants(split, &[], &[first.pid]).await?;
    let found = friend.search_with_participants(&[second.pid, third.pid, first.pid]).await?;
    ensure!(
        room_in(&found, game) == Some((host.pid, sorted(vec![host.pid, second.pid, third.pid]))),
        "with its host still in, a guest's split took the others out of the match: {:?}",
        room_in(&found, game)
    );
    ensure!(
        room_in(&found, split).is_some_and(|(h, members)| h == first.pid && members == vec![first.pid]),
        "the splitting guest isn't alone in its own session: {:?}",
        room_in(&found, split)
    );
    // One of the others' game runs the migration too: it joins the splitter's session.
    let again = second.split_session(game).await.map_err(|e| eyre!("the second guest's split was refused: {e}"))?;
    ensure!(again == split, "the second guest's split made another session ({again}, not {split})");
    // The host's leave arrives: the rest follow.
    host.abandon_session(game).await?;
    host.leave_session(game).await?;
    let found = friend.search_with_participants(&[second.pid, third.pid]).await?;
    ensure!(
        room_in(&found, split) == Some((first.pid, sorted(vec![first.pid, second.pid, third.pid]))),
        "after its host left, the others didn't follow the guest who took over: {:?}",
        room_in(&found, split)
    );
    ensure!(room_in(&found, game).is_none(), "the old match is still there after its host left");

    // The host signs out (its game gone) instead of leaving: the same.
    let game = host.create_session(attributes).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    let mut fourth = ctx.player("Guest").await?;
    let mut fifth = ctx.player("Guest").await?;
    fourth.join_session(game).await?;
    fifth.join_session(game).await?;
    let split = fourth
        .split_session(game)
        .await
        .map_err(|e| eyre!("the guest's split of the second match was refused: {e}"))?;
    fourth.add_participants(split, &[], &[fourth.pid]).await?;
    host.disconnect().await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let found = friend.search_with_participants(&[fifth.pid]).await?;
        if room_in(&found, split) == Some((fourth.pid, sorted(vec![fourth.pid, fifth.pid]))) {
            break;
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "after its host signed out, the other guest didn't follow: {:?} {:?}",
            room_in(&found, split),
            room_in(&found, game)
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    for bot in [first, second, third, fourth, fifth, friend] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// Nobody joins a private match uninvited: not by naming themselves twice (private and
/// public), nor for sharing some other room with the host. The host's own party follows it
/// in, by adding itself or being added; a blocked player can't be pulled in.
async fn private_room_join(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut party = ctx.player("Party").await?;
    let mut carried = ctx.player("Party").await?;
    let mut stranger = ctx.player("Stranger").await?;
    let mut blocked = ctx.player("Blocked").await?;
    blocked.friend_change("block", &host.name).await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = host.create_session(LOBBY).await?;
    host.add_participants(lobby, &[host.pid], &[]).await?;
    for p in [&mut party, &mut carried] {
        p.add_participants(lobby, &[p.pid], &[]).await?;
        p.join_session(lobby).await?;
    }
    // The host also sits in the stranger's public lobby: a room the two share.
    let public = stranger.create_session(LOBBY).await?;
    stranger.add_participants(public, &[stranger.pid], &[]).await?;
    host.add_participants(public, &[host.pid], &[]).await?;
    let game = host.create_session(PRIVATE_MATCH).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    host.set_session(game, true).await?;

    ensure!(
        stranger.add_participants(game, &[stranger.pid], &[stranger.pid]).await.is_err(),
        "[me, me] joined a private match uninvited"
    );
    ensure!(
        stranger.add_participants(game, &[], &[stranger.pid]).await.is_err(),
        "a stranger joined a private match uninvited"
    );
    ensure!(
        host.add_participants(game, &[], &[blocked.pid]).await.is_err(),
        "the host pulled a blocked player into its private match"
    );
    ensure!(
        blocked.wait_notification(Duration::from_millis(500)).await?.is_none(),
        "the blocked player was nudged into the match"
    );

    party
        .add_participants(game, &[], &[party.pid])
        .await
        .map_err(|e| eyre!("the host's party couldn't follow it: {e}"))?;
    host.add_participants(game, &[], &[carried.pid])
        .await
        .map_err(|e| eyre!("the host couldn't take its party along: {e}"))?;
    let push = carried
        .wait_notification(Duration::from_secs(3))
        .await?
        .ok_or_else(|| eyre!("no 'come in' push for the party"))?;
    ensure!(push.ui_type == 7003 && push.ui_param_2 == game, "wrong push: {push:?}");
    // A guest of the match brings in only a friend of its own the host invited too.
    let mut invitee = ctx.player("Invitee").await?;
    let partys_friend = ctx.player("Friend").await?;
    befriend(&party, &partys_friend).await?;
    befriend(&party, &invitee).await?;
    ensure!(
        party.add_participants(game, &[], &[partys_friend.pid]).await.is_err(),
        "a guest of a private match brought its own friend in"
    );
    host.send_invitation(game, &[invitee.pid], "come in").await?;
    party
        .add_participants(game, &[], &[invitee.pid])
        .await
        .map_err(|e| eyre!("a guest couldn't bring in a player the host invited: {e}"))?;
    while invitee.wait_notification(Duration::from_millis(300)).await?.is_some() {}
    invitee.disconnect().await?;
    partys_friend.disconnect().await?;
    // A stranger who adds themselves to the host's (public) party after the match was made
    // isn't the party that follows it: they can't walk in that way either.
    stranger.add_participants(lobby, &[stranger.pid], &[]).await?;
    ensure!(
        stranger.add_participants(game, &[], &[stranger.pid]).await.is_err(),
        "a stranger joined a private match through the host's party, after the match was made"
    );
    for p in [host, party, carried, stranger, blocked] {
        p.disconnect().await?;
    }
    Ok(())
}

/// Who may take a room over. Only a member still in it: one who left it (LeaveSession) and
/// splits it once its host has gone splits off alone, and the others stay. A member's split
/// while its host is still there is a claim that waits for the host, and it's void if the
/// host ends the room (DeleteSession, as after a private match) instead of going: the host
/// signing out then hands nobody to the claimant, and nobody is told the room moved.
async fn host_migration_claims(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut leaver = ctx.player("Guest").await?;
    let mut heir = ctx.player("Guest").await?;
    let mut stays = ctx.player("Guest").await?;
    let mut friend = ctx.player("Friend").await?;
    let attributes = "113 => 0;103 => 0;102 => 3;3 => 4;4 => 0";

    // A guest leaves the match, then its host goes, then the one who left splits it.
    let game = host.create_session(attributes).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    for g in [&mut leaver, &mut heir, &mut stays] {
        g.join_session(game).await?;
    }
    leaver.leave_session(game).await?;
    host.abandon_session(game).await?;
    let own = leaver
        .split_session(game)
        .await
        .map_err(|e| eyre!("the split of a match the player just left was refused: {e}"))?;
    let found = friend.search_with_participants(&[heir.pid, stays.pid, leaver.pid]).await?;
    ensure!(
        room_in(&found, own).is_none_or(|(_, members)| !members.contains(&heir.pid) && !members.contains(&stays.pid)),
        "a player who had left the match took it over: {:?}",
        room_in(&found, own)
    );
    // A member still in it takes it over, with the others.
    let taken = heir.split_session(game).await.map_err(|e| eyre!("the heir's split was refused: {e}"))?;
    heir.add_participants(taken, &[], &[heir.pid]).await?;
    let found = friend.search_with_participants(&[stays.pid]).await?;
    let mut both = vec![heir.pid, stays.pid];
    both.sort_unstable();
    ensure!(
        room_in(&found, taken) == Some((heir.pid, both)),
        "the member still in the match didn't take it over: {:?}",
        room_in(&found, taken)
    );

    // One who abandoned the match more than a few seconds before splitting it is no member to
    // hand it to (the game abandons and splits back to back).
    let game = host.create_session(attributes).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    let mut late = ctx.player("Guest").await?;
    let mut left_behind = ctx.player("Guest").await?;
    late.join_session(game).await?;
    left_behind.join_session(game).await?;
    late.abandon_session(game).await?;
    tokio::time::sleep(Duration::from_secs(11)).await;
    host.abandon_session(game).await?;
    let own = late.split_session(game).await.map_err(|e| eyre!("a late split was refused: {e}"))?;
    let found = friend.search_with_participants(&[left_behind.pid]).await?;
    ensure!(
        room_in(&found, own).is_none_or(|(_, members)| !members.contains(&left_behind.pid)),
        "a player who abandoned the match 11 s earlier took it over: {:?}",
        room_in(&found, own)
    );
    late.disconnect().await?;
    left_behind.disconnect().await?;

    // A claim on a match its host then ends.
    let game = host.create_session(attributes).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    let mut claimant = ctx.player("Guest").await?;
    let mut other = ctx.player("Guest").await?;
    claimant.join_session(game).await?;
    other.join_session(game).await?;
    let claim = claimant.split_session(game).await.map_err(|e| eyre!("the guest's split was refused: {e}"))?;
    claimant.add_participants(claim, &[], &[claimant.pid]).await?;
    host.delete_session(game).await?;
    host.disconnect().await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let found = friend.search_with_participants(&[other.pid, claimant.pid]).await?;
    ensure!(
        room_in(&found, claim).is_none_or(|(_, members)| !members.contains(&other.pid)),
        "a match its host ended was handed to the member who had split it: {:?}",
        room_in(&found, claim)
    );
    while let Some(n) = other.wait_notification(Duration::from_millis(500)).await? {
        ensure!(n.ui_type != 7001, "the other guest was told the ended match moved: {n:?}");
    }
    for bot in [leaver, heir, stays, friend, claimant, other] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A party's leader invited into someone else's private match takes its party along: the game
/// of the leader tells the members over Storm to follow it (hook `party_follow`, the "host migration" beta), and the
/// members then join the match like any player of the party of a host would, which the server
/// has to let them: the leader's search for the match notes its party, and its members are
/// added by the match's host or add themselves. Nobody else is, and the party is kept (the
/// leader neither abandons nor splits it).
async fn party_escort(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut leader = ctx.player("Leader").await?;
    let mut member = ctx.player("Member").await?;
    let mut other = ctx.player("Member").await?;
    let mut stray = ctx.player("Stray").await?;
    let mut unknown = ctx.player("Unknown").await?;
    let mut blocker = ctx.player("Blocker").await?;
    let mut outsider = ctx.player("Outsider").await?;
    for (bot, port) in [
        (&mut host, 3074),
        (&mut leader, 3075),
        (&mut member, 3076),
        (&mut other, 3077),
        (&mut stray, 3078),
        (&mut unknown, 3079),
        (&mut blocker, 3081),
        (&mut outsider, 3082),
    ] {
        bot.register_urls(&[&format!("prudp:/address=127.0.0.1;port={port};sid=15;type=3")]).await?;
    }
    // The host knows two of the leader's party; the third is a stranger to it, and the fourth
    // was a friend and blocked it. One friend of the host's isn't in the party at all.
    befriend(&host, &member).await?;
    befriend(&host, &other).await?;
    befriend(&host, &blocker).await?;
    blocker.friend_change("block", &host.name).await?;
    befriend(&host, &outsider).await?;
    let sorted = |mut pids: Vec<u32>| {
        pids.sort_unstable();
        pids
    };

    // The host's private match, with the lobby every game opens beside it.
    let lobby = host.create_session(LOBBY).await?;
    host.add_participants(lobby, &[host.pid], &[]).await?;
    host.set_session(lobby, true).await?;
    let game = host.create_session(PRIVATE_MATCH).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    // The leader's party, with two members in it (as invited players join).
    let party = leader.create_session(LOBBY).await?;
    leader.add_participants(party, &[leader.pid], &[]).await?;
    for p in [&mut member, &mut other, &mut unknown, &mut blocker] {
        p.add_participants(party, &[p.pid], &[]).await?;
        p.join_session(party).await?;
    }

    // Nobody outside the party (or blocked) is let in, before anyone is invited.
    ensure!(
        host.add_participants(game, &[], &[blocker.pid]).await.is_err(),
        "the host added a blocked player to its private match"
    );
    ensure!(
        stray.add_participants(game, &[], &[stray.pid]).await.is_err(),
        "a stranger joined the private match before anyone was invited"
    );
    ensure!(
        member.add_participants(game, &[], &[member.pid]).await.is_err(),
        "a party member joined the private match before its leader was invited"
    );

    // The host invites the leader, and the leader accepts: the friend search. The party is kept.
    host.invite(&leader.name).await?;
    ensure!(leader.poll_invite(Duration::from_secs(3)).await?.is_some(), "the invitation isn't delivered");
    let found = leader.search_with_participants(&[host.pid]).await?;
    ensure!(has_session(&found, game), "the invited leader isn't answered with the match");
    leader.add_participants(game, &[], &[leader.pid]).await?;
    let push = leader
        .wait_notification(Duration::from_secs(3))
        .await?
        .ok_or_else(|| eyre!("no 'come in' push for the leader"))?;
    ensure!(push.ui_type == 7003 && push.ui_param_2 == game, "wrong push for the leader: {push:?}");
    let found = stray.search_with_participants(&[leader.pid]).await?;
    ensure!(
        room_in(&found, party) == Some((leader.pid, sorted(vec![leader.pid, member.pid, other.pid, unknown.pid, blocker.pid]))),
        "the leader's party isn't kept: {:?}",
        room_in(&found, party)
    );
    // Only the host brings its players in: not the leader, though the member is in its party.
    ensure!(
        leader.add_participants(game, &[], &[member.pid]).await.is_err(),
        "the leader, a guest of the match, added its party member to it"
    );

    // The leader's game sent its members after it. (i) The host adds one, as its game does for
    // every player who completes the join: it gets the push that opens its join gate.
    host.add_participants(game, &[], &[member.pid])
        .await
        .map_err(|e| eyre!("the host couldn't take the leader's party member in: {e}"))?;
    let push = member
        .wait_notification(Duration::from_secs(3))
        .await?
        .ok_or_else(|| eyre!("no 'come in' push for the party member"))?;
    ensure!(
        push.ui_type == 7003 && push.ui_param_1 == member.pid && push.ui_param_2 == game && push.pid_source == host.pid,
        "wrong push for the party member: {push:?}"
    );
    // (iii) The other adds itself, and is told too.
    other
        .add_participants(game, &[], &[other.pid])
        .await
        .map_err(|e| eyre!("the party member couldn't join the match after its leader: {e}"))?;
    let push = other
        .wait_notification(Duration::from_secs(3))
        .await?
        .ok_or_else(|| eyre!("no 'come in' push for the member that joined itself"))?;
    ensure!(push.ui_type == 7003 && push.ui_param_1 == other.pid && push.ui_param_2 == game, "wrong push: {push:?}");
    // (ii), (iv) An unblocked party member is admitted in "everyone" mode, and adds itself;
    // a stranger, an outsider or a blocked member isn't.
    unknown
        .add_participants(game, &[], &[unknown.pid])
        .await
        .map_err(|e| eyre!("an unblocked party member couldn't join the match after its leader: {e}"))?;
    let push = unknown
        .wait_notification(Duration::from_secs(3))
        .await?
        .ok_or_else(|| eyre!("no 'come in' push for the unblocked party member"))?;
    ensure!(push.ui_type == 7003 && push.ui_param_1 == unknown.pid && push.ui_param_2 == game, "wrong push: {push:?}");
    ensure!(
        host.add_participants(game, &[], &[blocker.pid]).await.is_err(),
        "the host added a blocked party member to its private match"
    );
    ensure!(
        blocker.add_participants(game, &[], &[blocker.pid]).await.is_err(),
        "a party member who blocked the host joined its private match"
    );
    ensure!(
        outsider.add_participants(game, &[], &[outsider.pid]).await.is_err(),
        "a friend of the host outside the leader's party walked in uninvited"
    );
    ensure!(
        stray.add_participants(game, &[], &[stray.pid]).await.is_err(),
        "a stranger joined the private match with the party"
    );

    // (v) The match has all of them.
    let found = leader.search_with_participants(&[host.pid]).await?;
    ensure!(
        room_in(&found, game) == Some((host.pid, sorted(vec![host.pid, leader.pid, member.pid, other.pid, unknown.pid]))),
        "the match doesn't have the host, the leader and its party in it: {:?}",
        room_in(&found, game)
    );
    // Once the leader has left the match, its party can't follow it in any more.
    let mut late = ctx.player("Member").await?;
    late.register_urls(&["prudp:/address=127.0.0.1;port=3080;sid=15;type=3"]).await?;
    befriend(&host, &late).await?;
    late.add_participants(party, &[late.pid], &[]).await?;
    late.join_session(party).await?;
    leader.leave_session(game).await?;
    ensure!(
        late.add_participants(game, &[], &[late.pid]).await.is_err(),
        "a party member followed its leader into the match after the leader had left it"
    );
    for bot in [host, leader, member, other, stray, unknown, blocker, outsider, late] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// The way back of a party that followed its leader into a private match (`party-escort`): the
/// match is dissolved, the leader's game leaves its party and hosts a new one, and the member,
/// who saw its party's host go, migrates the old party alone (live, 2026-10-23). The server asks
/// the member that came along into the leader's new party with an invitation it takes up without
/// a click; a member that did not come, and one asked before the match is over, are not asked.
async fn party_return(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut leader = ctx.player("Leader").await?;
    let mut member = ctx.player("Member").await?;
    let mut stayed = ctx.player("Stayed").await?;
    for (bot, port) in [(&mut host, 3074), (&mut leader, 3075), (&mut member, 3076), (&mut stayed, 3077)] {
        bot.register_urls(&[&format!("prudp:/address=127.0.0.1;port={port};sid=15;type=3")]).await?;
    }
    befriend(&host, &member).await?;
    befriend(&host, &stayed).await?;
    let lobby = host.create_session(LOBBY).await?;
    host.add_participants(lobby, &[host.pid], &[]).await?;
    host.set_session(lobby, true).await?;
    let game = host.create_session(PRIVATE_MATCH).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    let party = leader.create_session(LOBBY).await?;
    leader.add_participants(party, &[leader.pid], &[]).await?;
    for p in [&mut member, &mut stayed] {
        p.add_participants(party, &[p.pid], &[]).await?;
        p.join_session(party).await?;
    }

    // The leader is invited into the match and takes its party along; one member comes in, the
    // other stays out.
    host.invite(&leader.name).await?;
    ensure!(leader.poll_invite(Duration::from_secs(3)).await?.is_some(), "the invitation isn't delivered");
    let found = leader.search_with_participants(&[host.pid]).await?;
    ensure!(has_session(&found, game), "the invited leader isn't answered with the match");
    leader.add_participants(game, &[], &[leader.pid]).await?;
    host.add_participants(game, &[], &[member.pid])
        .await
        .map_err(|e| eyre!("the host couldn't take the leader's party member in: {e}"))?;

    // A new party opened while the match goes on asks nobody.
    let early = leader.create_session(LOBBY).await?;
    leader.add_participants(early, &[leader.pid], &[]).await?;
    ensure!(
        member.poll_invite_event(Duration::from_secs(2)).await?.is_none(),
        "the member was asked back while the match goes on"
    );

    // The match is dissolved: the leader leaves it and its party (the original's way back), the
    // member's game migrates the party alone.
    leader.leave_session(game).await?;
    leader.abandon_session(party).await?;
    leader.leave_session(party).await?;
    leader.leave_session(early).await?;
    let alone = member
        .split_session(party)
        .await
        .map_err(|e| eyre!("the member's split of the party its leader left was refused: {e}"))?;
    member.add_participants(alone, &[member.pid], &[]).await?;
    host.leave_session(game).await?;
    member.leave_session(game).await?;

    // The leader announces a new party: the member that came is asked into it, as a join it
    // requested; the one that stayed behind is not.
    let again = leader.create_session(LOBBY).await?;
    leader.add_participants(again, &[leader.pid], &[]).await?;
    leader.set_session(again, false).await?;
    let got = member.poll_invite_event(Duration::from_secs(3)).await?;
    ensure!(
        got.as_ref().is_some_and(|(from, requested)| *from == leader.name && *requested),
        "the member isn't asked into the leader's new party as the requested join: {got:?}"
    );
    ensure!(stayed.poll_invite_event(Duration::from_secs(1)).await?.is_none(), "the member that stayed behind was asked");
    // As the game does on accepting: search for the leader, then join its party.
    let found = member.search_with_participants(&[leader.pid]).await?;
    ensure!(has_session(&found, again), "the search for the leader doesn't lead to its new party: {found:?}");
    member.add_participants(again, &[member.pid], &[]).await?;
    member.join_session(again).await?;
    let found = host.search_with_participants(&[leader.pid]).await?;
    let mut both = vec![leader.pid, member.pid];
    both.sort_unstable();
    ensure!(
        room_in(&found, again) == Some((leader.pid, both)),
        "the member isn't in the leader's party: {:?}",
        room_in(&found, again)
    );
    // Once only: another party of the leader asks nobody.
    let more = leader.create_session(LOBBY).await?;
    leader.add_participants(more, &[leader.pid], &[]).await?;
    ensure!(member.poll_invite_event(Duration::from_secs(1)).await?.is_none(), "the member was asked a second time");
    for bot in [host, leader, member, stayed] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A party member (not its leader) invited into someone else's private match leaves its party
/// alone, as the game has it: its game splits the party's session while the leader is still in
/// it, then joins the match by invitation. The party carries on without it, and when the leader
/// leaves later the rest of the party is not moved into the session the member split off.
async fn party_member_leaves_for_match(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut leader = ctx.player("Leader").await?;
    let mut member = ctx.player("Member").await?;
    let mut other = ctx.player("Member").await?;
    let mut friend = ctx.player("Friend").await?;
    for (bot, port) in [(&mut host, 3074), (&mut leader, 3075), (&mut member, 3076), (&mut other, 3077)] {
        bot.register_urls(&[&format!("prudp:/address=127.0.0.1;port={port};sid=15;type=3")]).await?;
    }
    let lobby = host.create_session(LOBBY).await?;
    host.add_participants(lobby, &[host.pid], &[]).await?;
    host.set_session(lobby, true).await?;
    let game = host.create_session(PRIVATE_MATCH).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    let party = leader.create_session(LOBBY).await?;
    leader.add_participants(party, &[leader.pid], &[]).await?;
    for p in [&mut member, &mut other] {
        p.add_participants(party, &[p.pid], &[]).await?;
        p.join_session(party).await?;
    }

    // The host invites the member; its game leaves the party (a split while the leader is still
    // in it) and joins the match by adding itself.
    host.invite(&member.name).await?;
    ensure!(member.poll_invite(Duration::from_secs(3)).await?.is_some(), "the invitation isn't delivered");
    let found = member.search_with_participants(&[host.pid]).await?;
    ensure!(has_session(&found, game), "the invited member isn't answered with the match");
    let alone = member.split_session(party).await?;
    member.add_participants(alone, &[member.pid], &[]).await?;
    member.add_participants(game, &[], &[member.pid]).await?;

    // The leader leaves the party later: the party's other member is not taken into the
    // session the first one split off for the match.
    leader.abandon_session(party).await?;
    leader.leave_session(party).await?;
    let found = friend.search_with_participants(&[other.pid, member.pid]).await?;
    ensure!(
        room_in(&found, alone).is_none_or(|(_, members)| !members.contains(&other.pid)),
        "the member that went to the match took the party's other member along: {:?}",
        room_in(&found, alone)
    );
    for bot in [host, leader, member, other, friend] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// Splitting makes sessions: only of a session the player is in (or just left), and no
/// more than creating them would.
async fn split_limits(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut stranger = ctx.player("Stranger").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = host.create_session(LOBBY).await?;
    host.add_participants(lobby, &[host.pid], &[]).await?;
    ensure!(stranger.split_session(lobby).await.is_err(), "a stranger split someone else's session");
    let mut made = 0;
    while host.split_session(lobby).await.is_ok() {
        made += 1;
        ensure!(made < 40, "splitting is unlimited");
    }
    ensure!(made > 0, "the host couldn't split its own session");
    host.disconnect().await?;
    stranger.disconnect().await
}

/// A private match isn't handed to strangers: not in matchmaking, and not by searching for
/// its host. Its own players, and the invited, still find it.
async fn private_room_hidden(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut guest = ctx.player("Guest").await?;
    let mut stranger = ctx.player("Stranger").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = host.create_session(LOBBY).await?;
    host.add_participants(lobby, &[host.pid], &[]).await?;
    // A match matchmaking would find (103 => 0), if it weren't invite-only.
    let game = host.create_session("113 => 0;103 => 0;3 => 0;4 => 8;102 => 7").await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    host.set_session(game, true).await?;
    ensure!(
        !stranger.search_sessions("113 => 0;102 => 7").await?.iter().any(|(s, _)| *s == game),
        "matchmaking offered a private match"
    );
    let found = stranger.search_with_participants(&[host.pid]).await?;
    ensure!(!has_session(&found, game), "a stranger found the private match by its host");
    ensure!(has_session(&found, lobby), "the host's public lobby went missing too");
    host.invite(&guest.name).await?;
    ensure!(guest.poll_invite(Duration::from_secs(3)).await?.is_some(), "invite not delivered");
    ensure!(
        has_session(&guest.search_with_participants(&[host.pid]).await?, game),
        "the invited guest doesn't find the match"
    );
    for p in [host, guest, stranger] {
        p.disconnect().await?;
    }
    Ok(())
}

/// A host who quits takes their lobby with them.
async fn cleanup(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    a.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    let host = a.pid;
    ensure!(has_session(&b.search_with_participants(&[host]).await?, lobby), "lobby not found while the host is there");
    a.disconnect().await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    ensure!(
        !has_session(&b.search_with_participants(&[host]).await?, lobby),
        "the lobby of a host who quit is still found"
    );
    b.disconnect().await
}

/// With trusted_subnet covering the players, an address from the wrong
/// adapter is replaced by the one the server saw (run with trusted_subnet =
/// 127.0.0.0/8 for a local server).
async fn trusted_subnet(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    a.register_urls(&["prudp:/address=192.168.1.50;port=3074;sid=15;type=3"]).await?; // the home network adapter
    let lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    let found = b.search_with_participants(&[a.pid]).await?;
    let room = found
        .iter()
        .find(|r| r.game_session_search_result.session_key.session_id == lobby)
        .ok_or_else(|| eyre!("lobby not found"))?;
    let addrs: Vec<String> = room.game_session_search_result.host_urls.0.iter().map(|u| u.address.clone()).collect();
    ensure!(!addrs.iter().any(|a| a == "192.168.1.50"), "the wrong-adapter address reached the friend: {addrs:?}");
    ensure!(addrs.iter().any(|a| a.starts_with("127.")), "not corrected to the observed address: {addrs:?}");
    a.disconnect().await?;
    b.disconnect().await
}

/// A station URL's address is checked whatever its scheme: a `udp:` URL naming someone
/// else's address is corrected, and a host name never reaches other players.
async fn station_url_schemes(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    a.register_urls(&["udp:/address=198.51.100.1;port=3074;type=2", "prudps:/address=victim.example;port=3074;type=3"])
        .await?;
    let lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    let found = b.search_with_participants(&[a.pid]).await?;
    let room = found
        .iter()
        .find(|r| r.game_session_search_result.session_key.session_id == lobby)
        .ok_or_else(|| eyre!("lobby not found"))?;
    let addrs: Vec<String> = room.game_session_search_result.host_urls.0.iter().map(|u| u.address.clone()).collect();
    ensure!(
        !addrs.is_empty() && addrs.iter().all(|a| a.starts_with("127.")),
        "another address reached the friend: {addrs:?}"
    );
    a.disconnect().await?;
    b.disconnect().await
}

/// The newest sign-in wins: the same account signing in from another PC
/// closes the first game's connection, and what it left (its lobby) goes with
/// it; the new one works as usual.
async fn second_sign_in(ctx: &mut Ctx) -> Result<()> {
    let mut first = ctx.player("Twin").await?;
    let mut friend = ctx.player("Friend").await?;
    first.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = first.create_session(LOBBY).await?;
    first.add_participants(lobby, &[first.pid], &[]).await?;
    ensure!(
        has_session(&friend.search_with_participants(&[first.pid]).await?, lobby),
        "the first game's lobby isn't found"
    );

    // Another socket: another PC, as the server sees it.
    let mut second = Bot::login(ctx.server, &first.name, PASSWORD).await?;
    ensure!(first.signed_out(Duration::from_secs(3)).await?, "the first game wasn't disconnected");
    ensure!(
        !has_session(&friend.search_with_participants(&[first.pid]).await?, lobby),
        "the first game's lobby outlived its connection"
    );
    second.register_urls(&["prudp:/address=127.0.0.1;port=3075;sid=15;type=3"]).await?;
    let again = second.create_session(LOBBY).await?;
    second.add_participants(again, &[second.pid], &[]).await?;
    ensure!(
        has_session(&friend.search_with_participants(&[second.pid]).await?, again),
        "the second game's lobby isn't found"
    );
    second.disconnect().await?;
    friend.disconnect().await
}

/// How a test player reaches other players: no word with the NAT helper (a LAN, or a hook
/// that never registered), a direct address, or through the server's relay.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reach {
    Unregistered,
    Direct,
    Relayed,
}

/// A game that loses the server mid-session signs in again from the same address and ports
/// while its old connection is still open there (the server only notices it's gone after a
/// minute): at once or after a few quiet seconds, with a new PRUDP session number or, by
/// chance, the old one; for a player reached directly, through the relay, or not registered
/// with the NAT helper at all. Each time it's signed in and served, registers with the NAT
/// helper again, can be reached, and friends find the lobby it makes; once the old
/// connections time out, the lobbies the dropped games made are gone, the player is out of
/// the friend's lobby they joined, and nothing of the new game's is touched (its lobby, a
/// lobby it joined again). Every problem is listed, not just the first.
async fn reconnect(ctx: &mut Ctx) -> Result<()> {
    let mut cases = vec![];
    for reach in [Reach::Unregistered, Reach::Direct, Reach::Relayed] {
        cases.push((reach, ctx.player("Dropped").await?, ctx.player("Friend").await?));
    }
    let server = ctx.server;
    let mut runs = cases.into_iter().map(|(reach, a, friend)| reconnect_case(server, reach, a, friend));
    let (Some(x), Some(y), Some(z)) = (runs.next(), runs.next(), runs.next()) else {
        unreachable!()
    };
    let (x, y, z) = tokio::join!(x, y, z);
    let problems: Vec<String> = [x, y, z].into_iter().flat_map(|r| r.unwrap_or_else(|e| vec![format!("{e}")])).collect();
    for p in &problems {
        println!("  {p}");
    }
    ensure!(problems.is_empty(), "{} problem(s) reconnecting", problems.len());
    Ok(())
}

/// The NAT helper registration of a player reached as `reach`, from `socket` (the game's
/// Storm socket, the same port across restarts).
async fn reconnect_register(server: IpAddr, reach: Reach, socket: &tokio::net::UdpSocket, bot: &Bot) -> Result<Option<testbot::bot::NatRegistration>> {
    let flags = match reach {
        Reach::Unregistered => return Ok(None),
        Reach::Direct => 0,
        Reach::Relayed => nat_proto::probe_flags::WANT_RELAY,
    };
    let r = testbot::bot::nat_register(socket, nat_addr(server, false)?, flags, &bot.name, bot.nat_ticket).await?;
    ensure!(r.relayed == (reach == Reach::Relayed), "registered as relayed: {}", r.relayed);
    Ok(Some(r))
}

/// Whether a packet `friend` sends through the relay to `to` reaches `socket`.
async fn reconnect_relays(
    server: IpAddr,
    from: &tokio::net::UdpSocket,
    from_reg: &testbot::bot::NatRegistration,
    to: &tokio::net::UdpSocket,
    to_reg: &testbot::bot::NatRegistration,
) -> Result<bool> {
    use nat_proto::Message;
    let payload = rand::random::<u64>().to_be_bytes().to_vec();
    let msg = Message::DataTo {
        tag: from_reg.tag,
        to: to_reg.advertise,
        payload: payload.clone(),
    };
    from.send_to(&msg.encode(), nat_addr(server, false)?).await?;
    Ok(matches!(nat_wait_data(to, Duration::from_secs(2)).await, Some(Message::DataFrom { payload: p, .. }) if p == payload))
}

async fn reconnect_case(server: IpAddr, reach: Reach, mut a: Bot, mut friend: Bot) -> Result<Vec<String>> {
    let mut problems = vec![];
    let a_nat = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let f_nat = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let mut a_reg = reconnect_register(server, reach, &a_nat, &a).await?;
    // The friend is reached the same way (a relayed player's friends often are too).
    let mut f_reg = reconnect_register(server, reach, &f_nat, &friend).await?;
    a.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let mut lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    // Two lobbies of the friend's: each dropped game joins the first; the second, the first
    // game only, and the last game again.
    friend.register_urls(&["prudp:/address=127.0.0.1;port=3075;sid=15;type=3"]).await?;
    let (theirs, rejoined) = (friend.create_session(LOBBY).await?, friend.create_session(LOBBY).await?);
    friend.add_participants(theirs, &[friend.pid], &[]).await?;
    friend.add_participants(rejoined, &[friend.pid], &[]).await?;
    a.add_participants(rejoined, &[a.pid], &[]).await?;
    let mut lost = vec![];
    for (quiet, same_session) in [(0, false), (0, true), (6, false), (6, true)] {
        a.add_participants(theirs, &[a.pid], &[]).await?;
        let how = format!(
            "{reach:?}, reconnecting after {quiet} s with {} session number",
            if same_session { "the same" } else { "a new" }
        );
        let name = a.name.clone();
        a = match a.reconnect(server, PASSWORD, Duration::from_secs(quiet), same_session).await {
            Ok(a) => a,
            Err(e) => {
                problems.push(format!("{how}: {e}"));
                // Started again: another port, so the case goes on.
                Bot::login(server, &name, PASSWORD).await?
            }
        };
        if let Err(e) = a.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await {
            problems.push(format!("{how}: the game service didn't serve the new connection: {e}"));
            continue;
        }
        if reach != Reach::Unregistered {
            match reconnect_register(server, reach, &a_nat, &a).await {
                Ok(r) => a_reg = r,
                Err(e) => problems.push(format!("{how}: registering with the NAT helper again: {e}")),
            }
        }
        if let (Reach::Relayed, Some(ar), Some(fr)) = (reach, &a_reg, &f_reg) {
            if !reconnect_relays(server, &f_nat, fr, &a_nat, ar).await? {
                problems.push(format!("{how}: the relay doesn't reach the reconnected player"));
            }
            if !reconnect_relays(server, &a_nat, ar, &f_nat, fr).await? {
                problems.push(format!("{how}: the reconnected player's packets aren't relayed"));
            }
        }
        lost.push(lobby);
        lobby = a.create_session(LOBBY).await?;
        a.add_participants(lobby, &[a.pid], &[]).await?;
        if !has_session(&friend.search_with_participants(&[a.pid]).await?, lobby) {
            problems.push(format!("{how}: friends don't find the new lobby"));
        }
    }
    a.add_participants(rejoined, &[a.pid], &[]).await?;
    // The old connections time out (a minute without a packet) and the old NAT helper
    // registrations (90 s): the new game keeps talking, as a game's own traffic does.
    let until = std::time::Instant::now() + Duration::from_secs(100);
    while std::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_secs(10)).await;
        a.search_sessions("113 => 1;103 => 0").await?;
        friend.search_sessions("113 => 1;103 => 0").await?;
        if reach != Reach::Unregistered {
            a_reg = reconnect_register(server, reach, &a_nat, &a).await.map_err(|e| eyre!("{reach:?}: re-probing: {e}"))?;
            f_reg = reconnect_register(server, reach, &f_nat, &friend).await.map_err(|e| eyre!("{reach:?}: re-probing: {e}"))?;
        }
    }
    let found = friend.search_with_participants(&[a.pid]).await?;
    if !has_session(&found, lobby) {
        problems.push(format!("{reach:?}: the old connections timing out took the new game's lobby with them"));
    }
    let stale: Vec<u32> = lost.into_iter().filter(|l| has_session(&found, *l)).collect();
    if !stale.is_empty() {
        problems.push(format!(
            "{reach:?}: the old connections timed out, but friends still find the lobbies the dropped games made ({stale:?})"
        ));
    }
    if has_session(&found, theirs) {
        problems.push(format!(
            "{reach:?}: the old connections timed out, but the player is still in the friend's lobby the dropped games joined"
        ));
    }
    if !has_session(&found, rejoined) {
        problems.push(format!(
            "{reach:?}: the old connections timing out took the player out of a lobby the new game joined again"
        ));
    }
    if !has_session(&friend.search_with_participants(&[friend.pid]).await?, theirs) {
        problems.push(format!("{reach:?}: the friend's own lobby ended when the dropped player's old connections did"));
    }
    if let (Reach::Relayed, Some(ar), Some(fr)) = (reach, &a_reg, &f_reg) {
        if !reconnect_relays(server, &f_nat, fr, &a_nat, ar).await? || !reconnect_relays(server, &a_nat, ar, &f_nat, fr).await? {
            problems.push(format!("{reach:?}: once the old registrations expired, the relay no longer carries the reconnected player"));
        }
    }
    a.disconnect().await?;
    friend.disconnect().await?;
    Ok(problems)
}

/// A ticket works only from the address that asked for it, or one next to it (a VPN's other
/// exit, the same /24): someone who saw it (and the CONNECT) on the way can't sign in with it
/// from elsewhere. Needs a server on loopback, where 127.0.0.2 is a neighbouring address and
/// 127.0.2.1 a farther one.
async fn ticket_elsewhere(ctx: &mut Ctx) -> Result<()> {
    if !ctx.server.is_loopback() {
        println!("  (skipped: needs a server on 127.0.0.1)");
        return Ok(());
    }
    ctx.n += 1;
    let name = format!("Ticket{}_{}", ctx.run, ctx.n);
    Bot::register(ctx.server, &name, PASSWORD).await?;
    let stolen = Bot::login_from(ctx.server, &name, PASSWORD, "127.0.2.1".parse()?).await;
    ensure!(stolen.is_err(), "a ticket was used from another address");
    let neighbour = Bot::login_from(ctx.server, &name, PASSWORD, "127.0.0.2".parse()?).await;
    ensure!(neighbour.is_ok(), "a ticket from the next address (a VPN's other exit) was refused");
    neighbour?.disconnect().await?;
    Bot::login(ctx.server, &name, PASSWORD).await?.disconnect().await
}

/// A flood of SYNs that never go on to CONNECT (what forged sources look like) leaves
/// nothing behind, so it doesn't keep anyone from signing in, not even from the same address.
async fn syn_flood(ctx: &mut Ctx) -> Result<()> {
    use quazal::prudp::packet::PacketFlag;
    use quazal::prudp::packet::PacketType;
    use quazal::prudp::packet::QPacket;
    use quazal::prudp::packet::StreamType;
    use quazal::prudp::packet::VPort;
    let qctx = quazal::Context::splinter_cell_blacklist();
    let auth = (ctx.server, testbot::bot::target(ctx.server).auth);
    for _ in 0..40 {
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        for session in 0..50u8 {
            let syn = QPacket {
                source: VPort {
                    port: 15,
                    stream_type: StreamType::RVSec,
                },
                destination: VPort {
                    port: 1,
                    stream_type: StreamType::RVSec,
                },
                packet_type: PacketType::Syn,
                flags: PacketFlag::NeedAck.into(),
                conn_signature: Some(0),
                session_id: session,
                ..Default::default()
            };
            sock.send_to(&syn.to_bytes(&qctx), auth)?;
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let a = ctx.player("Flooded").await?;
    a.disconnect().await
}

/// Junk on the server's ports doesn't take it down.
async fn bad_packets(ctx: &mut Ctx) -> Result<()> {
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    let junk: [&[u8]; 5] = [
        b"",
        b"\x31\x3f\x04\x00\x00\x00\x00\x00\x00\x00",
        b"\xff\xff\xff\xff\xff\xff",
        &[0x3f; 900],
        b"\x31\x3f\x02\x00\x00\x00\x00\x00\x00\x00\x00\xff\xff",
    ];
    for port in [21126u16, 21127] {
        for j in junk {
            sock.send_to(j, (ctx.server, port))?;
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let a = ctx.player("After").await?;
    a.disconnect().await
}

/// A guest who leaves a lobby is no longer in it (friends' searches for them
/// don't return it).
async fn leave_session(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    a.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    b.add_participants(lobby, &[b.pid], &[]).await?;
    b.join_session(lobby).await?;
    let guest = b.pid;
    ensure!(
        has_session(&a.search_with_participants(&[guest]).await?, lobby),
        "the guest isn't in the lobby after joining"
    );
    b.leave_session(lobby).await?;
    ensure!(
        !has_session(&a.search_with_participants(&[guest]).await?, lobby),
        "the guest is still in the lobby after leaving"
    );
    ensure!(has_session(&b.search_with_participants(&[a.pid]).await?, lobby), "the host's lobby went with the guest");
    a.disconnect().await?;
    b.disconnect().await
}

/// A host who abandons their lobby (nobody left in it) ends it.
async fn abandon_empty(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    a.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    ensure!(has_session(&b.search_with_participants(&[a.pid]).await?, lobby), "lobby not found");
    a.abandon_session(lobby).await?;
    ensure!(
        !has_session(&b.search_with_participants(&[a.pid]).await?, lobby),
        "an abandoned, empty lobby is still found"
    );
    ensure!(
        !b.search_sessions("113 => 1;103 => 0").await?.iter().any(|(s, _)| *s == lobby),
        "an abandoned, empty lobby is still offered by matchmaking"
    );
    a.disconnect().await?;
    b.disconnect().await
}

/// A retransmitted CreateSession (the same packet twice) creates one session.
async fn duplicate_request(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    a.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let lobby = a.create_session_twice(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mine: Vec<u32> = b
        .search_sessions("113 => 1;103 => 0")
        .await?
        .into_iter()
        .filter(|(_, host)| *host == a.pid)
        .map(|(s, _)| s)
        .collect();
    ensure!(mine == [lobby], "a retransmitted request created {} sessions: {mine:?}", mine.len());
    a.disconnect().await?;
    b.disconnect().await
}

/// A lost "come in" push is sent again, so the guest still gets into the match.
async fn lost_push(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    a.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    b.register_urls(&["prudp:/address=127.0.0.1;port=3075;sid=15;type=3"]).await?;
    let lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    let game = a.create_session(PRIVATE_MATCH).await?;
    a.add_participants(game, &[], &[a.pid]).await?;
    let own = b.create_session(LOBBY).await?;
    b.add_participants(own, &[b.pid], &[]).await?;
    a.invite(&b.name).await?;
    ensure!(b.poll_invite(Duration::from_secs(3)).await?.is_some(), "invite not delivered");
    b.search_with_participants(&[a.pid]).await?;
    b.abandon_session(own).await?;
    b.split_session(own).await?;
    b.drop_next_push();
    b.add_participants(game, &[], &[b.pid]).await?;
    let push = b
        .wait_notification(Duration::from_secs(5))
        .await?
        .ok_or_else(|| eyre!("the lost push was never sent again"))?;
    ensure!(push.ui_type == 7003 && push.ui_param_2 == game, "wrong push: {push:?}");
    a.disconnect().await?;
    b.disconnect().await
}

/// The NAT helper's address.
fn nat_addr(server: IpAddr, second: bool) -> Result<std::net::SocketAddrV4> {
    let IpAddr::V4(ip) = server else { return Err(eyre!("the NAT helper needs IPv4")) };
    let port = testbot::bot::target(server).nat;
    Ok(std::net::SocketAddrV4::new(ip, if second { port + 1 } else { port }))
}

async fn nat_wait(sock: &tokio::net::UdpSocket, wait: Duration) -> Option<nat_proto::Message> {
    let mut buf = [0u8; 2048];
    let (n, _) = tokio::time::timeout(wait, sock.recv_from(&mut buf)).await.ok()?.ok()?;
    nat_proto::Message::decode(&buf[..n])
}

/// The next relayed packet, skipping late answers to earlier probes.
async fn nat_wait_data(sock: &tokio::net::UdpSocket, wait: Duration) -> Option<nat_proto::Message> {
    let until = tokio::time::Instant::now() + wait;
    loop {
        let left = until.checked_duration_since(tokio::time::Instant::now())?;
        match nat_wait(sock, left).await? {
            nat_proto::Message::ProbeReply { .. } => continue,
            other => return Some(other),
        }
    }
}

/// The NAT helper tells anyone the address it sees, on both of its ports, but
/// registers only a player with their ticket who proved the address.
async fn nat_probe_scenario(ctx: &mut Ctx) -> Result<()> {
    use nat_proto::Message;
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let local = sock.local_addr()?;
    let probe = |flags, nonce| {
        Message::Probe {
            flags,
            nonce,
            mapping: None,
            name: String::new(),
            ticket: [0; 16],
            cookie: [0; 16],
            rtt_ms: None,
            reach: None,
            loss: None,
        }
        .encode()
    };
    sock.send_to(&probe(0, 7), nat_addr(ctx.server, false)?).await?;
    let Some(Message::ProbeReply { observed, tag, .. }) = nat_wait(&sock, Duration::from_secs(2)).await else {
        return Err(eyre!("no answer to a plain probe"));
    };
    ensure!(observed.port() == local.port(), "observed {observed}, but the socket is {local}");
    ensure!(tag == [0; 8], "a probe without a ticket was registered");
    sock.send_to(&probe(nat_proto::probe_flags::SECOND_PORT, 8), nat_addr(ctx.server, true)?).await?;
    match nat_wait(&sock, Duration::from_secs(2)).await {
        Some(Message::ProbeReply { observed: o2, .. }) => ensure!(o2 == observed, "the second port saw {o2}, the first {observed}"),
        other => return Err(eyre!("unexpected answer {other:?}")),
    }

    let player = ctx.player("Prober").await?;
    let r = testbot::bot::nat_register(&sock, nat_addr(ctx.server, false)?, 0, &player.name, player.nat_ticket).await?;
    ensure!(
        r.advertise == r.observed && !r.relayed,
        "a local player is advertised as {} (relayed: {})",
        r.advertise,
        r.relayed
    );
    // Someone else's name, without its ticket, gets nowhere.
    let other = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    ensure!(
        testbot::bot::nat_register(&other, nat_addr(ctx.server, false)?, 0, &player.name, [9; 16]).await.is_err(),
        "a probe with a forged ticket registered"
    );
    player.disconnect().await
}

/// The game's session key (G6): a game that signs in with one gets a ticket for that key,
/// and registers with probes signed with it; the same ticket copied without the key, or
/// shown with another key, registers nothing. A relay pass for the key is taken only signed
/// with it.
async fn nat_key(ctx: &mut Ctx) -> Result<()> {
    let nat = nat_addr(ctx.server, false)?;
    let player = ctx.player("Keyed").await?;
    let key = identity::Identity::generate();
    let (_, signed_in) = testbot::bot::api_sign_in_with_key(ctx.server, &player.name, PASSWORD, testbot::bot::GAME_CLIENT, Some(&key)).await?;
    let ticket: nat_proto::Ticket = signed_in.nat_ticket.as_slice().try_into().map_err(|_| eyre!("no NAT ticket"))?;
    ensure!(ticket != player.nat_ticket, "the ticket for a session key is the keyless one");
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let registered = testbot::bot::nat_register_with_key(&socket, nat, 0, &player.name, ticket, Some(&key)).await?;
    ensure!(registered.tag != [0; 8], "a keyed game didn't register");
    // Copied off the wire: the ticket without the key, or with another.
    let thief = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    ensure!(
        testbot::bot::nat_register_with_key(&thief, nat, 0, &player.name, ticket, None).await.is_err(),
        "a keyed ticket registered without its key"
    );
    let other = identity::Identity::generate();
    ensure!(
        testbot::bot::nat_register_with_key(&thief, nat, 0, &player.name, ticket, Some(&other)).await.is_err(),
        "a keyed ticket registered with another key"
    );
    // A relay pass for the key (on a matchmaking server, which signs them).
    if !signed_in.relay_pass.is_empty() {
        let pass_socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
        ensure!(
            testbot::bot::present_pass_with_key(&pass_socket, nat, &player.name, &signed_in.relay_pass, None)
                .await?
                .is_none(),
            "a keyed pass was taken without its key"
        );
        let granted = testbot::bot::present_pass_with_key(&pass_socket, nat, &player.name, &signed_in.relay_pass, Some(&key)).await?;
        ensure!(granted == Some(ticket), "the keyed pass wasn't answered with the keyed ticket: {granted:?}");
    }
    player.disconnect().await
}

/// Two players, one relayed: packets reach each other through the relay,
/// each seeing the other at its advertised address; strangers, and packets
/// without the right tag, get nowhere.
/// The host's game says its match is under way (0.5.0 plan M2, from the game's own round
/// state): searches still offer it, for the game takes joiners mid-round (0.5.5's JIP), and
/// another player saying so of a match they don't host changes nothing. Only the host's game
/// turning a joiner away (a locked refusal of the room the search offered) leaves it out.
async fn match_state(ctx: &mut Ctx) -> Result<()> {
    let map = 920_000 + ctx.run;
    // Blacklist's game mode (7): made for 8, as many seats as it has.
    let open = format!("113 => 0;103 => 1;3 => 8;4 => 0;102 => 7;101 => {map}");
    let mut host = ctx.player("Host").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3097;sid=15;type=3"]).await?;
    let game = host.create_session(&open).await?;
    host.add_participants(game, &[host.pid], &[]).await?;
    let mut seeker = ctx.player("Guest").await?;
    seeker.register_urls(&["prudp:/address=127.0.0.1;port=3098;sid=15;type=3"]).await?;
    let finds = |found: &[(u32, u32)]| found.iter().any(|(s, _)| *s == game);
    ensure!(finds(&seeker.search_sessions(&open).await?), "the match isn't found to begin with");
    seeker.match_state(true, "RoundState_Started").await?;
    ensure!(finds(&seeker.search_sessions(&open).await?), "someone else's word hid the host's match");
    host.match_state(true, "RoundState_Started").await?;
    ensure!(finds(&seeker.search_sessions(&open).await?), "a match under way wasn't offered (joining mid-round)");
    // A second match, still in its lobby: offered after the one under way (filling a match
    // mid-round first).
    let mut lobby_host = ctx.player("Host").await?;
    lobby_host.register_urls(&["prudp:/address=127.0.0.1;port=3099;sid=15;type=3"]).await?;
    let lobby = lobby_host.create_session(&open).await?;
    lobby_host.add_participants(lobby, &[lobby_host.pid], &[]).await?;
    let order: Vec<u32> = seeker.search_sessions(&open).await?.iter().map(|(s, _)| *s).collect();
    ensure!(
        order.contains(&game) && order.contains(&lobby) && order.iter().position(|s| *s == game) < order.iter().position(|s| *s == lobby),
        "a match in its lobby was offered before one under way: {order:?} (lobby {lobby}, under way {game})"
    );
    // A third, under way but raised past its mode's 8 (the overlay's "Most players"): still
    // offered, but after the lobby. The search names no seats, so it finds all three.
    let mut raised_host = ctx.player("Host").await?;
    raised_host.register_urls(&["prudp:/address=127.0.0.1;port=3100;sid=15;type=3"]).await?;
    let raised = raised_host.create_session(&format!("113 => 0;103 => 1;3 => 10;4 => 0;102 => 7;101 => {map}")).await?;
    raised_host.add_participants(raised, &[raised_host.pid], &[]).await?;
    raised_host.match_state(true, "RoundState_Started").await?;
    let any_seats = format!("113 => 0;103 => 1;102 => 7;101 => {map}");
    let order: Vec<u32> = seeker.search_sessions(&any_seats).await?.iter().map(|(s, _)| *s).collect();
    let at = |room: u32| order.iter().position(|s| *s == room);
    ensure!(
        at(game).is_some() && at(game) < at(lobby) && at(lobby) < at(raised) && at(raised).is_some(),
        "a match under way past its mode's size wasn't offered after the lobby: {order:?} (under way {game}, lobby {lobby}, raised {raised})"
    );
    raised_host.disconnect().await?;
    lobby_host.disconnect().await?;
    host.match_state(false, "RoundState_PreRound").await?;
    ensure!(finds(&seeker.search_sessions(&open).await?), "the host said it's joinable, but it isn't found");
    // The host's game turns the seeker away as locked: now it's left out.
    seeker.report_failed_joins(&[(game, 0x9718_2b1b)]).await?;
    ensure!(
        !finds(&seeker.search_sessions(&open).await?),
        "a match its host's game turned a joiner away from was offered"
    );
    host.disconnect().await?;
    seeker.disconnect().await
}

/// The queue for a full public match (QueueRoom, as the launcher's Matches does it, then
/// JoinRoom): two in line take places 1 and 2; while it's full nobody is let in, in line or not;
/// when a seat opens only the first in line gets it (the second and someone not in line are
/// told to queue); once the first is in, the second moves up. The list shows each one's place,
/// a match with a free seat and nobody waiting takes no queue, and leaving the line lets it go.
async fn match_queue(ctx: &mut Ctx) -> Result<()> {
    use server_api::friends::queue_room_response::Status as QueueStatus;
    let map = 930_000 + ctx.run;
    let two_seats = format!("113 => 0;103 => 1;3 => 2;4 => 0;102 => 8;101 => {map}");
    let mut host = ctx.player("Host").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3291;sid=15;type=3"]).await?;
    let room = host.create_session(&two_seats).await?;
    host.add_participants(room, &[host.pid], &[]).await?;
    let mut guest = ctx.player("Guest").await?;
    guest.register_urls(&["prudp:/address=127.0.0.1;port=3292;sid=15;type=3"]).await?;
    guest.join_session(room).await?;
    let mut first = ctx.player("Guest").await?;
    first.register_urls(&["prudp:/address=127.0.0.1;port=3293;sid=15;type=3"]).await?;
    let second = ctx.player("Guest").await?;
    let other = ctx.player("Guest").await?;

    // Full: in line, first and second.
    let r = first.queue_room(room, true).await?;
    ensure!(r.status() == QueueStatus::Ok && (r.place, r.waiting) == (1, 1), "the first in line: {r:?}");
    let r = second.queue_room(room, true).await?;
    ensure!(r.status() == QueueStatus::Ok && (r.place, r.waiting) == (2, 2), "the second in line: {r:?}");
    let r = first.queue_room(room, true).await?;
    ensure!((r.place, r.waiting) == (1, 2), "asking again kept no place: {r:?}");
    for (who, p) in [("the first in line", &first), ("someone not in line", &other)] {
        let r = p.join_room(room).await?;
        ensure!(r.status() == JoinStatus::Queued, "{who} was let into a full match: {:?}", r.status());
    }
    let listed = first.lobbies().await?;
    let seen = listed.lobbies.iter().find(|l| l.room == room).ok_or_else(|| eyre!("the full match isn't listed"))?;
    ensure!((seen.queue_place, seen.waiting) == (1, 2), "the list says place {} of {}", seen.queue_place, seen.waiting);

    // A seat opens: the first in line only.
    guest.leave_session(room).await?;
    for (who, p) in [("the second in line", &second), ("someone not in line", &other)] {
        let r = p.join_room(room).await?;
        ensure!(r.status() == JoinStatus::Queued, "{who} took the seat the first in line waits for: {:?}", r.status());
    }
    let r = first.join_room(room).await?;
    ensure!(
        r.status() == JoinStatus::Ok,
        "the first in line wasn't let in to the open seat: {:?} {}",
        r.status(),
        r.detail
    );
    first.join_session(room).await?;
    // In: the second moves up (the list notes who's in).
    first.lobbies().await?;
    let r = second.queue_room(room, true).await?;
    ensure!(r.status() == QueueStatus::Ok && (r.place, r.waiting) == (1, 1), "the second didn't move up: {r:?}");
    let r = second.queue_room(room, false).await?;
    ensure!(r.status() == QueueStatus::Ok && r.waiting == 0, "leaving the line kept a place: {r:?}");

    // A match with a free seat and nobody waiting: no queue, just join.
    let mut open_host = ctx.player("Host").await?;
    open_host.register_urls(&["prudp:/address=127.0.0.1;port=3294;sid=15;type=3"]).await?;
    let open = open_host.create_session(&format!("113 => 0;103 => 1;3 => 8;4 => 0;102 => 8;101 => {}", map + 500)).await?;
    open_host.add_participants(open, &[open_host.pid], &[]).await?;
    let r = other.queue_room(open, true).await?;
    ensure!(r.status() == QueueStatus::NotFound, "a match with free seats took a queue: {r:?}");
    let r = other.join_room(open).await?;
    ensure!(r.status() == JoinStatus::Ok, "a match with free seats wasn't joined: {:?} {}", r.status(), r.detail);

    open_host.disconnect().await?;
    first.disconnect().await?;
    guest.disconnect().await?;
    host.disconnect().await
}

/// The one open seat is held for a player who lost their connection (rejoin.rs): the list says
/// so, the first in line is told to wait and keeps their place, and is let in once the seat is
/// given up, asking as the launcher does.
async fn match_queue_held(ctx: &mut Ctx) -> Result<()> {
    use server_api::friends::queue_room_response::Status as QueueStatus;
    let attrs = format!("113 => 0;103 => 1;3 => 2;4 => 0;102 => 8;101 => {}", 935_000 + ctx.run);
    let mut host = ctx.player("Host").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3295;sid=15;type=3"]).await?;
    let room = host.create_session(&attrs).await?;
    host.add_participants(room, &[host.pid], &[]).await?;
    let mut lost = ctx.player("Guest").await?;
    lost.add_participants(room, &[lost.pid], &[]).await?;
    let waiter = ctx.player("Guest").await?;
    let late = ctx.player("Guest").await?;
    let r = waiter.queue_room(room, true).await?;
    ensure!(r.status() == QueueStatus::Ok && r.place == 1, "no place in a full match's line: {r:?}");
    // The member's game goes quiet, and the host's drops it.
    for _ in 0..7 {
        host.update_session(room, &attrs).await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    host.remove_participants(room, &[lost.pid]).await?;
    let listed = waiter.lobbies().await?;
    let seen = listed.lobbies.iter().find(|l| l.room == room).ok_or_else(|| eyre!("the match isn't listed"))?;
    ensure!(
        (seen.players.len(), seen.held, seen.refusing, seen.queue_place) == (1, 1, false, 1),
        "the list doesn't say the open seat is held: {seen:?}"
    );
    let r = waiter.join_room(room).await?;
    ensure!(r.status() == JoinStatus::Queued, "let into a held seat: {:?}", r.status());
    // With nobody in line, the held seat alone makes it a match to wait for.
    let r = waiter.queue_room(room, false).await?;
    ensure!(r.status() == QueueStatus::Ok && r.waiting == 0, "leaving the line kept a place: {r:?}");
    let r = waiter.queue_room(room, true).await?;
    ensure!(r.status() == QueueStatus::Ok && (r.place, r.waiting) == (1, 1), "no line for a held seat: {r:?}");
    let r = late.queue_room(room, true).await?;
    ensure!(r.status() == QueueStatus::Ok && r.place == 2, "no place behind a held seat: {r:?}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(150);
    loop {
        ensure!(tokio::time::Instant::now() < deadline, "the first in line was never let in");
        tokio::time::sleep(Duration::from_secs(5)).await;
        host.update_session(room, &attrs).await?;
        let r = waiter.queue_room(room, true).await?;
        ensure!(r.status() == QueueStatus::Ok && r.place == 1, "the place was lost while waiting: {r:?}");
        let listed = waiter.lobbies().await?;
        let held = listed.lobbies.iter().find(|l| l.room == room).map(|l| l.held);
        let r = waiter.join_room(room).await?;
        ensure!(
            (held == Some(0)) == (r.status() == JoinStatus::Ok),
            "the list says {held:?} held, JoinRoom {:?}",
            r.status()
        );
        if r.status() == JoinStatus::Ok {
            break;
        }
    }
    host.disconnect().await
}

/// Witness reports (F9, every player): a guest in the host's match reports seeing the host too
/// fast and a player they never played with (left out quietly); a second report at once is
/// refused.
async fn witness(ctx: &mut Ctx) -> Result<()> {
    let open = format!("113 => 0;103 => 0;102 => 6;101 => {}", 940_000 + ctx.run);
    let mut host = ctx.player("Host").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3097;sid=15;type=3"]).await?;
    let room = host.create_session(&open).await?;
    host.add_participants(room, &[host.pid], &[]).await?;
    let mut guest = ctx.player("Guest").await?;
    ensure!(guest.search_sessions(&open).await?.iter().any(|(s, _)| *s == room), "the match isn't found");
    guest.add_participants(room, &[guest.pid], &[]).await?;
    guest.join_session(room).await?;
    let seen = |name: &str| server_api::misc::Witnessed {
        name: name.into(),
        max_speed: 1400.0,
        ground_speed: 450.0,
        over_seconds: 6,
        ..Default::default()
    };
    guest.witness(vec![seen(&host.name), seen("NoSuchPlayer")]).await?;
    // One report a minute a witness.
    match guest.witness(vec![seen(&host.name)]).await {
        Err(s) if s.code() == tonic::Code::ResourceExhausted => {}
        other => return Err(eyre!("a second report at once: {other:?}")),
    }
    host.disconnect().await?;
    guest.disconnect().await
}

/// A match recording (the replay research) is kept and given an id; another at once is
/// refused (one a minute), as is one that isn't a recording or has nobody in it, and a
/// refused one counts towards the minute too (each is unpacked to be checked).
async fn recording(ctx: &mut Ctx) -> Result<()> {
    let made = |recorder: &str, characters: u16| -> Result<Vec<u8>> {
        let mut w = replay::Writer::new(
            Vec::new(),
            &replay::Header {
                recorder: recorder.into(),
                map: "ADV_01".into(),
                ..Default::default()
            },
        )?;
        for id in 1..=characters {
            w.write(&replay::Record::Pawn {
                t: 0,
                id,
                class: "EMPSpy".into(),
                name: format!("P{id}"),
                team: 0,
            })?;
        }
        for i in 0..=610u32 {
            let pawns = (1..=characters)
                .map(|id| replay::PawnState {
                    id,
                    at: [i as f32 * 10.0, f32::from(id) * 100.0, 0.0],
                    yaw: 0,
                    pitch: 0,
                    health: 100,
                    firing: false,
                })
                .collect();
            w.write(&replay::Record::Frame { t: i * 100, pawns })?;
        }
        Ok(w.finish()?)
    };
    let refused = |what: &str, got: std::result::Result<String, tonic::Status>, code: tonic::Code| match got {
        Err(s) if s.code() == code => Ok(()),
        other => Err(eyre!("{what}: {other:?}")),
    };
    let garbage = ctx.player("Garbage").await?;
    refused("garbage", garbage.recording(b"not a recording".to_vec()).await, tonic::Code::InvalidArgument)?;
    refused(
        "a good one right after garbage",
        garbage.recording(made(&garbage.name, 2)?).await,
        tonic::Code::ResourceExhausted,
    )?;
    let empty = ctx.player("Empty").await?;
    refused("nobody in it", empty.recording(made(&empty.name, 0)?).await, tonic::Code::InvalidArgument)?;
    let bot = ctx.player("Recorder").await?;
    let id = bot.recording(made(&bot.name, 2)?).await?;
    ensure!(id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()), "the id {id:?}");
    refused("a second recording at once", bot.recording(made(&bot.name, 2)?).await, tonic::Code::ResourceExhausted)?;
    for b in [garbage, empty, bot] {
        b.disconnect().await?;
    }
    Ok(())
}

/// The add-on's fair-play checks (F7, F8) are taken, again within a minute quietly, and a
/// check that isn't one is refused.
async fn fair_play_check(ctx: &mut Ctx) -> Result<()> {
    let bot = ctx.player("Checked").await?;
    bot.fair_play_check("speed", "the game's clocks ran 1.50x real time for 30 s", 1.5).await?;
    bot.fair_play_check("speed", "again", 1.5).await?;
    bot.fair_play_check("code", "2 chunks of the game's code changed", 2.0).await?;
    match bot.fair_play_check("aimbot", "", 1.0).await {
        Err(s) if s.code() == tonic::Code::InvalidArgument => {}
        other => return Err(eyre!("a check that isn't one: {other:?}")),
    }
    bot.disconnect().await
}

/// Reporting a player (F5): a guest in the host's match sees the host to report, and reports
/// them; again soon is refused, as are a player they never played with and a reason that
/// isn't one. The host sees the guest the same way.
async fn report_player(ctx: &mut Ctx) -> Result<()> {
    let open = format!("113 => 0;103 => 0;102 => 6;101 => {}", 930_000 + ctx.run);
    let mut host = ctx.player("Host").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3097;sid=15;type=3"]).await?;
    let room = host.create_session(&open).await?;
    host.add_participants(room, &[host.pid], &[]).await?;
    let mut guest = ctx.player("Guest").await?;
    let stranger = ctx.player("Stranger").await?;
    ensure!(guest.search_sessions(&open).await?.iter().any(|(s, _)| *s == room), "the match isn't found");
    guest.add_participants(room, &[guest.pid], &[]).await?;
    guest.join_session(room).await?;
    let seen = guest.match_players().await?;
    ensure!(
        seen.iter().any(|p| p.id == host.pid.to_string() && p.name == host.name && p.now),
        "the guest doesn't see the host to report: {seen:?}"
    );
    ensure!(host.match_players().await?.iter().any(|p| p.id == guest.pid.to_string()), "the host doesn't see the guest");
    let refused = |r: std::result::Result<String, tonic::Status>, code: tonic::Code, what: &str| -> Result<()> {
        match r {
            Err(s) if s.code() == code => Ok(()),
            other => Err(eyre!("{what}: {other:?}")),
        }
    };
    refused(
        guest.report_player(host.pid, "wallhacks", "").await,
        tonic::Code::InvalidArgument,
        "a reason that isn't one",
    )?;
    refused(
        guest.report_player(stranger.pid, "cheating", "").await,
        tonic::Code::FailedPrecondition,
        "a player never played with",
    )?;
    let id = guest.report_player(host.pid, "cheating", "Shot through walls all round").await?;
    ensure!(!id.is_empty(), "no report id");
    refused(
        guest.report_player(host.pid, "griefing", "").await,
        tonic::Code::ResourceExhausted,
        "the same player again at once",
    )?;
    host.disconnect().await?;
    stranger.disconnect().await?;
    guest.disconnect().await
}

/// Relay passes (global matchmaking): a network's matchmaking server signs one at sign-in,
/// which its own helper (and the network's relays that trust its key) answers with a ticket
/// for that name, good to register with; a pass changed by a bit, or shown for another name,
/// gets nothing. Any other server signs none, and a made-up pass gets nothing there either.
async fn relay_pass(ctx: &mut Ctx) -> Result<()> {
    let nat = nat_addr(ctx.server, false)?;
    let player = ctx.player("Relayed").await?;
    let other = ctx.player("Direct").await?;
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    if player.relay_pass.is_empty() {
        // bots.sh's MATCHMAKING=1 run is against a matchmaking server, which signs them.
        ensure!(std::env::var_os("MATCHMAKING").is_none(), "the matchmaking server signed no relay pass");
        let made_up = [7u8; 68];
        ensure!(
            testbot::bot::present_pass(&socket, nat, &player.name, &made_up).await?.is_none(),
            "a server that signs no passes took a made-up one"
        );
        return Ok(());
    }
    ensure!(player.relay_pass.len() == 68, "a relay pass is 68 bytes, not {}", player.relay_pass.len());
    let granted = testbot::bot::present_pass(&socket, nat, &player.name, &player.relay_pass).await?;
    ensure!(granted == Some(player.nat_ticket), "the pass wasn't answered with the player's ticket: {granted:?}");
    let registered = testbot::bot::nat_register(&socket, nat, 0, &player.name, granted.unwrap_or_default()).await?;
    ensure!(registered.tag != [0; 8], "the granted ticket didn't register the game");
    let mut changed = player.relay_pass.clone();
    changed[20] ^= 1;
    ensure!(
        testbot::bot::present_pass(&socket, nat, &player.name, &changed).await?.is_none(),
        "a changed pass was taken"
    );
    ensure!(
        testbot::bot::present_pass(&socket, nat, &other.name, &player.relay_pass).await?.is_none(),
        "a pass was taken for another player's name"
    );
    Ok(())
}

async fn nat_relay(ctx: &mut Ctx) -> Result<()> {
    use nat_proto::Message;
    let nat = nat_addr(ctx.server, false)?;
    let (mut pa, mut pb) = (ctx.player("Relayed").await?, ctx.player("Direct").await?);
    let a = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let b = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    // Someone at another address (on loopback, 127.0.0.3): the same address with the tag is the
    // player's own other port, which the relay takes (see below).
    let stranger = tokio::net::UdpSocket::bind(if ctx.server.is_loopback() { "127.0.0.3:0" } else { "0.0.0.0:0" }).await?;
    let ra = testbot::bot::nat_register(&a, nat, nat_proto::probe_flags::WANT_RELAY, &pa.name, pa.nat_ticket).await?;
    let rb = testbot::bot::nat_register(&b, nat, 0, &pb.name, pb.nat_ticket).await?;
    ensure!(ra.relayed && !rb.relayed, "relayed: a {}, b {}", ra.relayed, rb.relayed);
    ensure!(ra.advertise.port() >= 40000, "a relay address was expected, got {}", ra.advertise);

    let send = |tag, to, payload: &[u8]| {
        Message::DataTo {
            tag,
            to,
            payload: payload.to_vec(),
        }
        .encode()
    };
    // Strangers: the relay carries game traffic only between players the server put together.
    b.send_to(&send(rb.tag, ra.advertise, b"from a stranger"), nat).await?;
    ensure!(
        nat_wait_data(&a, Duration::from_millis(600)).await.is_none(),
        "the relay carried a packet between two players in no room together"
    );
    let room = pa.create_session(LOBBY).await?;
    pa.add_participants(room, &[pa.pid], &[]).await?;
    pb.add_participants(room, &[pb.pid], &[]).await?;
    // The refusal stands a second (the game retries; its join may come a moment later).
    tokio::time::sleep(Duration::from_millis(1100)).await;
    b.send_to(&send(rb.tag, ra.advertise, b"to the relayed player"), nat).await?;
    ensure!(
        nat_wait_data(&a, Duration::from_secs(2)).await
            == Some(Message::DataFrom {
                tag: ra.tag,
                from: rb.advertise,
                payload: b"to the relayed player".to_vec()
            }),
        "the relayed player got something else"
    );
    a.send_to(&send(ra.tag, rb.advertise, b"and back"), nat).await?;
    let got = nat_wait_data(&b, Duration::from_secs(2)).await;
    ensure!(
        got == Some(Message::DataFrom {
            tag: rb.tag,
            from: ra.advertise,
            payload: b"and back".to_vec()
        }),
        "the direct player got something else: {got:?} (a: {ra:?}, b: {rb:?})"
    );
    // The largest game packet, as Storm sends them while a co-op mission loads.
    let full = vec![0x33; nat_proto::MAX_PAYLOAD];
    b.send_to(&send(rb.tag, ra.advertise, &full), nat).await?;
    ensure!(
        nat_wait_data(&a, Duration::from_secs(2)).await
            == Some(Message::DataFrom {
                tag: ra.tag,
                from: rb.advertise,
                payload: full
            }),
        "a full-size game packet wasn't relayed"
    );
    if ctx.server.is_loopback() {
        stranger.send_to(&send(rb.tag, ra.advertise, b"spam"), nat).await?;
    }
    b.send_to(&send([1; 8], ra.advertise, b"wrong tag"), nat).await?;
    ensure!(
        nat_wait_data(&a, Duration::from_millis(400)).await.is_none(),
        "a stranger's or an untagged packet was relayed"
    );
    // The player's game sending from another port of its address (its second Storm socket,
    // or a NAT giving each its own), with its tag: theirs, and the answer comes back there.
    let b2 = tokio::net::UdpSocket::bind(b.local_addr()?.ip().to_string() + ":0").await?;
    b2.send_to(&send(rb.tag, ra.advertise, b"from my other port"), nat).await?;
    ensure!(
        nat_wait_data(&a, Duration::from_secs(2)).await
            == Some(Message::DataFrom {
                tag: ra.tag,
                from: rb.advertise,
                payload: b"from my other port".to_vec()
            }),
        "the player's traffic from another port of its address wasn't relayed"
    );
    a.send_to(&send(ra.tag, rb.advertise, b"back to the other port"), nat).await?;
    ensure!(
        nat_wait_data(&b2, Duration::from_secs(2)).await
            == Some(Message::DataFrom {
                tag: rb.tag,
                from: ra.advertise,
                payload: b"back to the other port".to_vec()
            }),
        "the answer didn't go back to the port that sent"
    );
    pa.disconnect().await?;
    pb.disconnect().await
}

/// A relayed player joins a direct player's match, both games having told the NAT helper
/// their round trip to it: the join is noted with how the two reach each other (the
/// federation test checks it reaches the coordinator).
async fn relay_ping(ctx: &mut Ctx) -> Result<()> {
    let nat = nat_addr(ctx.server, false)?;
    let (mut host, mut guest) = (ctx.player("PingHost").await?, ctx.player("PingGuest").await?);
    let (h, g) = (tokio::net::UdpSocket::bind("0.0.0.0:0").await?, tokio::net::UdpSocket::bind("0.0.0.0:0").await?);
    let rh = testbot::bot::nat_register(&h, nat, 0, &host.name, host.nat_ticket).await?;
    let rg = testbot::bot::nat_register(&g, nat, nat_proto::probe_flags::WANT_RELAY, &guest.name, guest.nat_ticket).await?;
    ensure!(rg.relayed && !rh.relayed, "relayed: guest {}, host {}", rg.relayed, rh.relayed);
    let room = host.create_session("113 => 0;3 => 8;4 => 0;102 => 7").await?;
    host.add_participants(room, &[host.pid], &[]).await?;
    guest.join_session(room).await?;
    // Saved every couple of seconds; the players stay until then.
    tokio::time::sleep(Duration::from_secs(3)).await;
    guest.disconnect().await?;
    host.disconnect().await
}

/// A game that still registers its local address gets the public one the
/// NAT helper found (with the local one kept for players on its network).
/// Global matchmaking (G1 items 5 and 7): players signed in to the network's matchmaking
/// server (`--server`) use a relay elsewhere (`--other`, a relay-only server trusting its
/// passes). Each shows the relay its pass for a ticket and registers there, relayed; the relay
/// reports them to the matchmaking server, which then gives the relay's address for them in
/// their station URLs; and the relay carries traffic to a player only once the matchmaking
/// server says it put the two together (here, a public match the receiver hosts, which anyone
/// may join), never before.
async fn cross_relay(ctx: &mut Ctx, relay: IpAddr) -> Result<()> {
    use nat_proto::Message;
    let at_relay = nat_addr(relay, false)?;
    let mut host = ctx.player("Host").await?;
    let mut guest = ctx.player("Guest").await?;
    let stranger = ctx.player("Stranger").await?;
    let mut sockets = Vec::new();
    let mut regs = Vec::new();
    for p in [&host, &guest, &stranger] {
        ensure!(p.relay_pass.len() == 68, "{} got no relay pass from the matchmaking server", p.name);
        let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
        let ticket = testbot::bot::present_pass(&socket, at_relay, &p.name, &p.relay_pass)
            .await?
            .ok_or_else(|| eyre!("the relay didn't take {}'s pass", p.name))?;
        let reg = testbot::bot::nat_register(&socket, at_relay, nat_proto::probe_flags::WANT_RELAY, &p.name, ticket).await?;
        ensure!(
            reg.relayed
                && reg.advertise.ip()
                    == &match relay {
                        IpAddr::V4(v4) => v4,
                        IpAddr::V6(_) => return Err(eyre!("IPv4 only")),
                    },
            "{} isn't relayed at the relay: {reg:?}",
            p.name
        );
        sockets.push(socket);
        regs.push(reg);
    }
    // The relay reports every 2 s.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let send = |tag, to, payload: &[u8]| {
        Message::DataTo {
            tag,
            to,
            payload: payload.to_vec(),
        }
        .encode()
    };
    // Before the host is in any room the matchmaking server put nobody with them: refused.
    let host_at = regs[0].advertise;
    sockets[2].send_to(&send(regs[2].tag, host_at, b"from a stranger"), at_relay).await?;
    ensure!(
        nat_wait_data(&sockets[0], Duration::from_millis(2500)).await.is_none(),
        "the relay carried a packet to a player the matchmaking server put with nobody"
    );
    host.register_urls(&["prudp:/address=127.0.0.1;port=13000;RVCID=5;hdrType=0;type=2"]).await?;
    let game = host.create_session(PUBLIC_MATCH).await?;
    host.add_participants(game, &[host.pid], &[]).await?;
    let found = guest.search_with_participants(&[host.pid]).await?;
    let room = found
        .iter()
        .find(|r| r.game_session_search_result.session_key.session_id == game)
        .ok_or_else(|| eyre!("the host's match isn't found"))?;
    let advertised: Vec<(String, u16)> = room.game_session_search_result.host_urls.0.iter().map(|u| (u.address.clone(), u.port)).collect();
    ensure!(
        advertised.contains(&(host_at.ip().to_string(), host_at.port())),
        "the matchmaking server doesn't give the relay's address {host_at} for the host: {advertised:?}"
    );
    // The guest, to the host of a public match: asked, allowed, carried (the game resends, so
    // a packet sent while the relay asks may be the one that's carried).
    let mut carried = None;
    for _ in 0..4 {
        sockets[1].send_to(&send(regs[1].tag, host_at, b"from the guest"), at_relay).await?;
        if let Some(Message::DataFrom { payload, .. }) = nat_wait_data(&sockets[0], Duration::from_millis(800)).await {
            carried = Some(payload);
            break;
        }
    }
    ensure!(
        carried.as_deref() == Some(b"from the guest".as_slice()),
        "the relay didn't carry the guest's packet: {carried:?}"
    );
    host.disconnect().await?;
    guest.disconnect().await?;
    stranger.disconnect().await
}

/// 0.5.4: a guest relayed at relay B (`--third`) joins a host who's direct at relay A
/// (`--other`). Relay B has no registration for the host's own address; the matchmaking server,
/// putting the two together (the guest's probe of the host, as the game asks before it joins),
/// tells relay B where the host is (link Locate), so the guest's packets for the host's address
/// go to relay A and on to the host. Before, relay B dropped them as "nobody's address" (ca1,
/// 16 Nov 2026: Tea_bag at de1 joining John_Fisher, direct at us1).
/// 0.5.5's SR, signing in through a relay, end to end: the API through the relay's Caddy (which
/// passes it on to the matchmaking server with the player's address: its direct-connection test
/// reaches this machine, not the relay), a tunnel at the relay opened with the relay pass that
/// sign-in gave, the game's sign-in and secure service through the tunnel to the matchmaking
/// server, and the game's registration at the relay's helper through it, relayed.
async fn relay_sign_in(ctx: &mut Ctx, relay: IpAddr, relay_name: Option<&str>) -> Result<()> {
    ctx.n += 1;
    let name = format!("Faraway{}_{}", ctx.run, ctx.n);
    Bot::register(ctx.server, &name, PASSWORD).await?;
    // The relay's Caddy, as the launcher reaches it by the relay's name: HTTPS on 443 for a real
    // relay named so (the test network), else plain port 80 (relay-test's).
    let named = relay_name.filter(|n| n.parse::<IpAddr>().is_err());
    let mm = testbot::bot::target(ctx.server);
    testbot::bot::set_target(
        relay,
        testbot::bot::Target {
            host: named.map_or_else(|| relay.to_string(), str::to_string),
            api: 80,
            auth: testbot::bot::AUTH_PORT,
            nat: nat_proto::DEFAULT_PORT,
            api_tls: named.map(|_| 443),
            identity_required: mm.identity_required,
        },
    );
    let (api, signed_in) = testbot::bot::api_sign_in(relay, &name, PASSWORD, testbot::bot::GAME_CLIENT)
        .await
        .map_err(|e| eyre!("the API sign-in through the relay failed: {e}"))?;
    ensure!(signed_in.relay_pass.len() >= 68, "the sign-in through the relay gave no relay pass");
    let key = testbot::bot::session_key(&name);
    let (_, proof) = testbot::bot::pass_message(&name, &signed_in.relay_pass, Some(&key)).ok_or_else(|| eyre!("an unreadable relay pass"))?;
    let tunnel_url = named.map_or_else(|| format!("ws://{relay}/tunnel"), |n| format!("wss://{n}/tunnel"));
    let tunnel = testbot::bot::open_tunnel(&tunnel_url, &proof).await?;
    let pass = signed_in.relay_pass.clone();
    let mut bot = testbot::bot::Bot::login_with(api, signed_in, &name, PASSWORD, tunnel.login, tunnel.secure)
        .await
        .map_err(|e| eyre!("the game's sign-in through the relay's tunnel failed (the relay pass was taken: the matchmaking server saw the player's own address): {e}"))?;
    // The secure service answers through it.
    let game = bot.create_session(LOBBY).await?;
    bot.add_participants(game, &[bot.pid], &[]).await?;
    // The matchmaking server saw the player's own address through the relay's Caddy (X-5E-Relayed-
    // For, believed from the network's relays): its direct test reaches this machine's 13000.
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:13000").await?;
    let answer = tokio::spawn(async move {
        let mut buf = [0u8; 256];
        let (n, from) = socket.recv_from(&mut buf).await?;
        let challenge = buf[..n].strip_prefix(b"P2P Test - ").ok_or_else(|| eyre!("not a challenge"))?.to_vec();
        socket.send_to(&challenge, from).await?;
        Ok::<_, eyre::Report>(challenge)
    });
    let challenge: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    let back = bot.test_direct(challenge.clone()).await.map_err(|e| {
        eyre!(
            "the matchmaking server didn't take the player's address from the relay (its direct test didn't reach here): {}",
            e.message()
        )
    })?;
    ensure!(back == challenge, "the challenge came back changed");
    ensure!(tokio::time::timeout(Duration::from_secs(2), answer).await??? == challenge, "a different challenge arrived");
    // The game's NAT traffic: the relay's helper, through the same tunnel.
    let std::net::SocketAddr::V4(helper) = tunnel.helper else {
        return Err(eyre!("the tunnel's helper socket isn't IPv4"));
    };
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let ticket = testbot::bot::present_pass(&sock, helper, &name, &pass)
        .await?
        .ok_or_else(|| eyre!("the relay's helper didn't take the pass through the tunnel"))?;
    let reg = testbot::bot::nat_register(&sock, helper, nat_proto::probe_flags::WANT_RELAY, &name, ticket).await?;
    ensure!(
        reg.relayed && IpAddr::V4(*reg.advertise.ip()) == relay,
        "registered through the tunnel as {} (relayed: {})",
        reg.advertise,
        reg.relayed
    );
    Ok(())
}

/// 0.5.5's JC4 and JC2: two players' games name a direct host they couldn't reach. The host is
/// relayed from its next probe, and again when it signs in anew from the same address after its
/// registration lapsed: the move lasts on that network.
async fn unreachable_peer(ctx: &mut Ctx) -> Result<()> {
    let at = nat_addr(ctx.server, false)?;
    let mut host = ctx.player("Unreached").await?;
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let first = testbot::bot::nat_register(&sock, at, 0, &host.name, host.nat_ticket).await?;
    ensure!(!first.relayed, "the host should start direct here");
    host.register_urls(&[&format!("prudp:/address={};port={};RVCID=5;hdrType=0;type=2", first.advertise.ip(), first.advertise.port())])
        .await?;
    let game = host.create_session(PUBLIC_MATCH).await?;
    host.add_participants(game, &[host.pid], &[]).await?;
    // As the game's memory may hold it: the address's bytes the other way round (the server
    // tries both orders).
    let peer = server_api::misc::UnreachablePeer {
        ip: u32::from(*first.advertise.ip()).swap_bytes(),
        port: u32::from(first.advertise.port()),
        local_ip: 0,
        local_port: 0,
        rvcid: 5,
    };
    let one = ctx.player("Reporter").await?;
    one.unreachable_peers(vec![peer]).await?;
    let still = testbot::bot::nat_register(&sock, at, 0, &host.name, host.nat_ticket).await?;
    ensure!(!still.relayed, "one player's word moved the host");
    let two = ctx.player("Witness").await?;
    two.unreachable_peers(vec![peer]).await?;
    let moved = testbot::bot::nat_register(&sock, at, 0, &host.name, host.nat_ticket).await?;
    ensure!(moved.relayed, "two players couldn't reach the host, but it's still direct ({})", moved.advertise);
    // A new session, once the old registration has lapsed (90 s): relayed from the start.
    let name = host.name.clone();
    host.disconnect().await?;
    tokio::time::sleep(Duration::from_secs(95)).await;
    let host = Bot::login(ctx.server, &name, PASSWORD).await?;
    let again = testbot::bot::nat_register(&sock, at, 0, &name, host.nat_ticket).await?;
    ensure!(again.relayed, "signed in anew from the same address, the host is direct again ({})", again.advertise);
    Ok(())
}

async fn cross_relay_direct_host(ctx: &mut Ctx, relay_a: IpAddr, relay_b: IpAddr) -> Result<()> {
    use nat_proto::Message;
    let (at_a, at_b) = (nat_addr(relay_a, false)?, nat_addr(relay_b, false)?);
    let mut host = ctx.player("Host").await?;
    let mut guest = ctx.player("Guest").await?;
    let register = |p: &testbot::bot::Bot, at, flags| {
        let (name, pass) = (p.name.clone(), p.relay_pass.clone());
        async move {
            let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
            let ticket = testbot::bot::present_pass(&socket, at, &name, &pass)
                .await?
                .ok_or_else(|| eyre!("the relay didn't take {name}'s pass"))?;
            let reg = testbot::bot::nat_register(&socket, at, flags, &name, ticket).await?;
            Ok::<_, eyre::Report>((socket, reg))
        }
    };
    let (sh, rh) = register(&host, at_a, 0).await?;
    let (sg, rg) = register(&guest, at_b, nat_proto::probe_flags::WANT_RELAY).await?;
    ensure!(!rh.relayed && rg.relayed, "relayed: host {}, guest {}", rh.relayed, rg.relayed);
    // Both relays report every 2 s.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let send = |tag, to, payload: &[u8]| {
        Message::DataTo {
            tag,
            to,
            payload: payload.to_vec(),
        }
        .encode()
    };
    // Before the matchmaking server put them together: relay B doesn't know the address.
    sg.send_to(&send(rg.tag, rh.advertise, b"too soon"), at_b).await?;
    ensure!(
        nat_wait_data(&sh, Duration::from_millis(2500)).await.is_none(),
        "a packet reached a direct host at another relay before the matchmaking server put the two together"
    );
    host.register_urls(&[&format!("prudp:/address={};port={};RVCID=5;hdrType=0;type=2", rh.advertise.ip(), rh.advertise.port())])
        .await?;
    let game = host.create_session(PUBLIC_MATCH).await?;
    host.add_participants(game, &[host.pid], &[]).await?;
    // The guest's game asks for the host's probe before it joins: they're put together.
    let h = host.connection_id().await?;
    guest
        .request_probes(&format!("udp:/address={};port={}", rg.advertise.ip(), rg.advertise.port()), &[h])
        .await?;
    // Guest to host: through relay B, forwarded to relay A, delivered to the host's own socket.
    let mut carried = None;
    for _ in 0..5 {
        sg.send_to(&send(rg.tag, rh.advertise, b"to the direct host"), at_b).await?;
        if let Some(Message::DataFrom { from, payload, .. }) = nat_wait_data(&sh, Duration::from_millis(800)).await {
            carried = Some((from, payload));
            break;
        }
    }
    ensure!(
        carried == Some((rg.advertise, b"to the direct host".to_vec())),
        "the guest's packet for the direct host at another relay wasn't forwarded and delivered: {carried:?}"
    );
    // And back: the host's game sends to the guest's relay address through its own relay.
    let mut back = None;
    for _ in 0..5 {
        sh.send_to(&send(rh.tag, rg.advertise, b"back again"), at_a).await?;
        if let Some(Message::DataFrom { from, payload, .. }) = nat_wait_data(&sg, Duration::from_millis(800)).await {
            back = Some((from, payload));
            break;
        }
    }
    ensure!(
        back == Some((rh.advertise, b"back again".to_vec())),
        "the host's reply didn't come back through both relays: {back:?}"
    );
    host.disconnect().await?;
    guest.disconnect().await
}

/// Global matchmaking (G1 item 8): two players signed in to the matchmaking server
/// (`--server`), each relayed at a different relay (`--other`, `--third`). The host's game
/// sends to the guest's address on the other relay through its own, which forwards it; it
/// arrives as relayed data from the host's address, once the matchmaking server says it put
/// them together (the guest hosts a public match), and the reply finds its way back.
async fn cross_relay_forward(ctx: &mut Ctx, relay_a: IpAddr, relay_b: IpAddr) -> Result<()> {
    use nat_proto::Message;
    let (at_a, at_b) = (nat_addr(relay_a, false)?, nat_addr(relay_b, false)?);
    let near = ctx.player("Host").await?;
    let mut far = ctx.player("Guest").await?;
    let mut register = |p: &testbot::bot::Bot, at| {
        let (name, pass) = (p.name.clone(), p.relay_pass.clone());
        async move {
            let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
            let ticket = testbot::bot::present_pass(&socket, at, &name, &pass)
                .await?
                .ok_or_else(|| eyre!("the relay didn't take {name}'s pass"))?;
            let reg = testbot::bot::nat_register(&socket, at, nat_proto::probe_flags::WANT_RELAY, &name, ticket).await?;
            ensure!(reg.relayed, "{name} isn't relayed: {reg:?}");
            Ok::<_, eyre::Report>((socket, reg))
        }
    };
    let (sa, ra) = register(&near, at_a).await?;
    let (sb, rb) = register(&far, at_b).await?;
    // Both relays report every 2 s.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let send = |tag, to, payload: &[u8]| {
        Message::DataTo {
            tag,
            to,
            payload: payload.to_vec(),
        }
        .encode()
    };
    // Before the matchmaking server put them together: forwarded, but not delivered there.
    sa.send_to(&send(ra.tag, rb.advertise, b"too soon"), at_a).await?;
    ensure!(
        nat_wait_data(&sb, Duration::from_millis(2500)).await.is_none(),
        "relay B delivered a forwarded packet between players the matchmaking server didn't put together"
    );
    let game = far.create_session(PUBLIC_MATCH).await?;
    far.add_participants(game, &[far.pid], &[]).await?;
    // Near to far: through relay A, forwarded to relay B (asked about there first, so a packet
    // or two may go before one is carried, as a game resends).
    let mut carried = None;
    for _ in 0..5 {
        sa.send_to(&send(ra.tag, rb.advertise, b"to the far relay"), at_a).await?;
        if let Some(Message::DataFrom { from, payload, .. }) = nat_wait_data(&sb, Duration::from_millis(800)).await {
            carried = Some((from, payload));
            break;
        }
    }
    ensure!(
        carried == Some((ra.advertise, b"to the far relay".to_vec())),
        "the packet wasn't forwarded from relay A to relay B as from the host's address: {carried:?}"
    );
    // And back: far to near.
    let mut back = None;
    for _ in 0..5 {
        sb.send_to(&send(rb.tag, ra.advertise, b"back again"), at_b).await?;
        if let Some(Message::DataFrom { from, payload, .. }) = nat_wait_data(&sa, Duration::from_millis(800)).await {
            back = Some((from, payload));
            break;
        }
    }
    ensure!(
        back == Some((rb.advertise, b"back again".to_vec())),
        "the reply didn't come back through both relays: {back:?}"
    );
    // A stranger at relay B hosting a public match of their own can't reach the near player,
    // who never sent them anything (the pair is asked the way the packet goes).
    let mut stranger = ctx.player("Stranger").await?;
    let (ss, rs) = register(&stranger, at_b).await?;
    let own = stranger.create_session(PUBLIC_MATCH).await?;
    stranger.add_participants(own, &[stranger.pid], &[]).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    for _ in 0..3 {
        ss.send_to(&send(rs.tag, ra.advertise, b"from a stranger"), at_b).await?;
    }
    ensure!(
        nat_wait_data(&sa, Duration::from_millis(2500)).await.is_none(),
        "a stranger hosting a public match reached a player at another relay"
    );
    stranger.disconnect().await?;
    near.disconnect().await?;
    far.disconnect().await
}

async fn nat_public_address(ctx: &mut Ctx) -> Result<()> {
    let mut a = ctx.player("Host").await?;
    let mut b = ctx.player("Guest").await?;
    let storm = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let advertise = testbot::bot::nat_register(&storm, nat_addr(ctx.server, false)?, 0, &a.name, a.nat_ticket).await?.advertise;
    // 127.0.0.1 is what the trusted_subnet rule would give too, so only the
    // NAT helper changes the port.
    a.register_urls(&["prudp:/address=127.0.0.1;port=13000;RVCID=5;hdrType=0;type=2"]).await?;
    let lobby = a.create_session(LOBBY).await?;
    a.add_participants(lobby, &[a.pid], &[]).await?;
    let found = b.search_with_participants(&[a.pid]).await?;
    let room = found
        .iter()
        .find(|r| r.game_session_search_result.session_key.session_id == lobby)
        .ok_or_else(|| eyre!("lobby not found"))?;
    let urls: Vec<(String, u16, Option<String>)> = room
        .game_session_search_result
        .host_urls
        .0
        .iter()
        .map(|u| (u.address.clone(), u.port, u.params.get("type").cloned()))
        .collect();
    ensure!(
        urls.contains(&(advertise.ip().to_string(), advertise.port(), Some("2".into()))),
        "the public address {advertise} isn't advertised: {urls:?}"
    );
    ensure!(urls.contains(&("127.0.0.1".into(), 13000, None)), "the local address wasn't kept: {urls:?}");
    a.disconnect().await?;
    b.disconnect().await
}

/// Clients older than the server allows can't sign in, and neither can the game after one
/// tried; a current client lets it in.
async fn outdated_client(ctx: &mut Ctx) -> Result<()> {
    use testbot::bot::api_sign_in;
    ctx.n += 1;
    let name = format!("Outdated{}_{}", ctx.run, ctx.n);
    Bot::register(ctx.server, &name, PASSWORD).await?;
    ensure!(
        Bot::game_sign_in_only(ctx.server, &name, PASSWORD).await.is_err(),
        "the game signed in with no client signing in first"
    );
    for client in ["game/0.0.1", "", "launcher/0.1.0-dev"] {
        match api_sign_in(ctx.server, &name, PASSWORD, client).await {
            Err(e) if e.downcast_ref::<tonic::Status>().is_some_and(|s| s.code() == tonic::Code::FailedPrecondition) => {}
            other => return Err(eyre!("the client {client:?} wasn't refused: {:?}", other.map(|_| ()))),
        }
        ensure!(
            Bot::game_sign_in_only(ctx.server, &name, PASSWORD).await.is_err(),
            "the game signed in after the client {client:?}"
        );
    }
    // The same outdated sign-in again within a minute: the same answer, after a while (an old
    // game left running retries as soon as it's answered).
    let started = std::time::Instant::now();
    match api_sign_in(ctx.server, &name, PASSWORD, "game/0.0.1").await {
        Err(e) if e.downcast_ref::<tonic::Status>().is_some_and(|s| s.code() == tonic::Code::FailedPrecondition) => {}
        other => return Err(eyre!("a repeated outdated sign-in wasn't refused: {:?}", other.map(|_| ()))),
    }
    ensure!(started.elapsed() >= std::time::Duration::from_secs(9), "a repeated outdated sign-in was answered at once");
    // A current client lets the game in; an outdated one trying after it shuts it out again.
    Bot::login(ctx.server, &name, PASSWORD).await.map_err(|e| eyre!("a current client couldn't play: {e}"))?;
    ensure!(api_sign_in(ctx.server, &name, PASSWORD, "game/0.0.1").await.is_err(), "an outdated client was let in");
    ensure!(
        Bot::game_sign_in_only(ctx.server, &name, PASSWORD).await.is_err(),
        "the game signed in after an outdated client tried"
    );
    // A current launcher signing in doesn't let the outdated game back in (dominik99's 0.4.3
    // game got in after their 0.4.4 launcher signed in); the launcher itself still signs in.
    api_sign_in(ctx.server, &name, PASSWORD, testbot::bot::LAUNCHER_CLIENT)
        .await
        .map_err(|e| eyre!("a current launcher couldn't sign in: {e}"))?;
    ensure!(
        Bot::game_sign_in_only(ctx.server, &name, PASSWORD).await.is_err(),
        "a current launcher's sign-in let an outdated game in"
    );
    api_sign_in(ctx.server, &name, PASSWORD, testbot::bot::GAME_CLIENT).await?;
    Bot::game_sign_in_only(ctx.server, &name, PASSWORD)
        .await
        .map_err(|e| eyre!("the game couldn't sign in after a current client: {e}"))?;
    Ok(())
}

/// A refused game tries its sign-in again every few seconds for as long as it's open: each try
/// is refused while what refused it holds, and once it doesn't, the next try is a whole sign-in
/// again (a wrong password is still refused, the right one gets in).
async fn refused_game_retries(ctx: &mut Ctx) -> Result<()> {
    use testbot::bot::api_sign_in;
    ctx.n += 1;
    let name = format!("Retry{}_{}", ctx.run, ctx.n);
    Bot::register(ctx.server, &name, PASSWORD).await?;
    for i in 0..5 {
        ensure!(
            Bot::game_sign_in_only(ctx.server, &name, PASSWORD).await.is_err(),
            "try {i}: the game signed in with no client signing in first"
        );
    }
    api_sign_in(ctx.server, &name, PASSWORD, testbot::bot::GAME_CLIENT).await?;
    ensure!(
        Bot::game_sign_in_only(ctx.server, &name, "not-the-password").await.is_err(),
        "a refused game's retry signed in with a wrong password"
    );
    Bot::game_sign_in_only(ctx.server, &name, PASSWORD)
        .await
        .map_err(|e| eyre!("the game couldn't sign in once a current client had: {e}"))?;
    Ok(())
}

/// A lobby list's connections (0.5.7's RoomConnections): each player in the caller's match room
/// with whether they're its host, relayed or direct and through which relay; a room the caller
/// isn't in is refused, and nothing is said of addresses.
async fn room_connections(ctx: &mut Ctx) -> Result<()> {
    let nat = nat_addr(ctx.server, false)?;
    let (mut host, mut guest) = (ctx.player("ConnHost").await?, ctx.player("ConnGuest").await?);
    let outsider = ctx.player("ConnOut").await?;
    let h = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let g = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let rh = testbot::bot::nat_register(&h, nat, nat_proto::probe_flags::WANT_RELAY, &host.name, host.nat_ticket).await?;
    let rg = testbot::bot::nat_register(&g, nat, 0, &guest.name, guest.nat_ticket).await?;
    ensure!(rh.relayed && !rg.relayed, "relayed: host {}, guest {}", rh.relayed, rg.relayed);
    // A public match (a private one needs an invitation).
    let room = host.create_session("113 => 0;3 => 8;4 => 0;102 => 7").await?;
    host.add_participants(room, &[host.pid], &[]).await?;
    guest.add_participants(room, &[guest.pid], &[]).await?;
    let got = guest.room_connections(0).await.map_err(|s| eyre!("the guest's ask: {}", s.message()))?;
    ensure!(got.room == room, "the guest's match room is {room}, the answer's {}", got.room);
    let of = |name: &str| got.players.iter().find(|p| p.name == name).cloned();
    let (Some(ph), Some(pg)) = (of(&host.name), of(&guest.name)) else {
        return Err(eyre!("the room's players: {:?}", got.players.iter().map(|p| &p.name).collect::<Vec<_>>()));
    };
    ensure!(ph.host && !pg.host, "the host: {} and {}", ph.host, pg.host);
    ensure!(ph.known && ph.relayed && ph.relay.is_empty(), "the host's connection: {ph:?}");
    ensure!(pg.known && !pg.relayed, "the guest's connection: {pg:?}");
    ensure!(host.room_connections(room).await.is_ok_and(|r| r.players.len() == 2), "the host's ask by the room");
    match outsider.room_connections(room).await {
        Err(s) if s.code() == tonic::Code::PermissionDenied => {}
        other => return Err(eyre!("someone not in the room was answered: {other:?}")),
    }
    ensure!(outsider.room_connections(0).await.is_ok_and(|r| r.room == 0 && r.players.is_empty()), "no room, no players");
    host.disconnect().await?;
    guest.disconnect().await?;
    outsider.disconnect().await
}

/// 5ee-dedicated's lobby board (0.5.7's R9, R11, R15, R16): a searcher's Quick match search as
/// the server saw it, until they're in a match; loss told for a relayed player only; online and
/// in-match counts; and the server's stone bands with match hours.
async fn lobby_board(ctx: &mut Ctx) -> Result<()> {
    let nat = nat_addr(ctx.server, false)?;
    let (mut host, mut seeker) = (ctx.player("BoardHost").await?, ctx.player("BoardSeek").await?);
    let h = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let g = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    let key = |name: &str| testbot::bot::session_key(name);
    let rh = testbot::bot::nat_register_saying_loss(&h, nat, nat_proto::probe_flags::WANT_RELAY, &host.name, host.nat_ticket, Some(&key(&host.name)), Some(25)).await?;
    let rg = testbot::bot::nat_register_saying_loss(&g, nat, 0, &seeker.name, seeker.nat_ticket, Some(&key(&seeker.name)), Some(40)).await?;
    ensure!(rh.relayed && !rg.relayed, "relayed: host {}, seeker {}", rh.relayed, rg.relayed);

    let before = seeker.search_status().await.map_err(|s| eyre!("search status: {}", s.message()))?;
    ensure!(!before.searching && before.searches == 0, "before any search: {before:?}");
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    // A map no other scenario's rooms have.
    let attrs = format!("113 => 0;103 => 0;102 => 7;101 => {}", 950_000 + ctx.run);
    let room = host.create_session(&format!("{attrs};3 => 8;4 => 0")).await?;
    host.add_participants(room, &[host.pid], &[]).await?;
    for _ in 0..2 {
        seeker.search_sessions(&attrs).await?;
    }
    let s = seeker.search_status().await.map_err(|s| eyre!("search status: {}", s.message()))?;
    ensure!(s.searching && s.searches == 2 && s.found >= 1 && !s.new_match, "after two searches: {s:?}");
    seeker.add_participants(room, &[seeker.pid], &[]).await?;
    let s = seeker.search_status().await.map_err(|s| eyre!("search status: {}", s.message()))?;
    ensure!(!s.searching, "in a match, not searching: {s:?}");

    let got = seeker.room_connections(0).await.map_err(|s| eyre!("room connections: {}", s.message()))?;
    let of = |name: &str| got.players.iter().find(|p| p.name == name).cloned();
    let (Some(ph), Some(pg)) = (of(&host.name), of(&seeker.name)) else {
        return Err(eyre!("the room's players: {:?}", got.players.iter().map(|p| &p.name).collect::<Vec<_>>()));
    };
    ensure!(ph.loss_known && ph.loss_tenths == 25, "the relayed host's loss: {ph:?}");
    ensure!(!pg.loss_known, "a direct player's loss isn't told: {pg:?}");

    let counts = seeker.online_counts().await.map_err(|s| eyre!("online counts: {}", s.message()))?;
    ensure!(counts.online >= 2 && counts.in_matches >= 2, "online counts: {counts:?}");
    let hours = seeker.player_hours(vec![host.name.clone()]).await.map_err(|s| eyre!("player hours: {}", s.message()))?;
    let bands: Vec<(&str, u32)> = hours.bands.iter().map(|b| (b.stone.as_str(), b.from_hours)).collect();
    ensure!(
        bands.len() == 7 && bands[0] == ("Quartz", 0) && bands[6].0 == "Diamond" && bands.windows(2).all(|w| w[0].1 <= w[1].1),
        "the stone bands: {bands:?}"
    );
    ensure!(
        hours.players.iter().any(|p| p.name.eq_ignore_ascii_case(&host.name) && p.stone == "Quartz"),
        "the host's hours: {:?}",
        hours.players
    );
    host.disconnect().await?;
    seeker.disconnect().await
}

/// 0.5.8's calls for the dedicated host's screens: why a sign-in was refused or a session ended
/// (R17), a player's search options (R10), and the seat a lost connection leaves in a match (R12).
async fn game_ux_calls(ctx: &mut Ctx) -> Result<()> {
    use server_api::misc::last_refusal_response::Reason;
    use testbot::bot::api_sign_in;
    let status = |what: &'static str| move |s: tonic::Status| eyre!("{what}: {}", s.message());

    // R17, a client too old: the player's current game is signed in, an old client tries.
    let p = ctx.player("Refused").await?;
    ensure!(!p.last_refusal().await.map_err(status("last refusal"))?.found, "a refusal before any");
    ensure!(api_sign_in(ctx.server, &p.name, PASSWORD, "game/0.0.1").await.is_err(), "an outdated client was let in");
    let r = p.last_refusal().await.map_err(status("last refusal"))?;
    ensure!(
        r.found && r.reason == Reason::ClientTooOld as i32 && r.detail == "game/0.0.1" && r.seconds_ago < 5 && r.at > 1_700_000_000,
        "after an outdated client: {r:?}"
    );

    // R17, signed in elsewhere: the same account's game signs in from another address, which
    // closes the first one's connections (needs a server on this machine).
    if ctx.server.is_loopback() {
        let first = ctx.player("Elsewhere").await?;
        ensure!(!first.last_refusal().await.map_err(status("last refusal"))?.found, "a refusal before the second sign-in");
        let second = Bot::login_from(ctx.server, &first.name, PASSWORD, "127.0.0.2".parse()?).await?;
        let r = first.last_refusal().await.map_err(status("last refusal"))?;
        ensure!(r.found && r.reason == Reason::SignedInElsewhere as i32, "after a second sign-in: {r:?}");
        second.disconnect().await?;
        // The same player's game starting again from the same address (a new port) is not
        // "elsewhere": nothing is told, and the refusals before it are cleared by a game let in.
        let again = ctx.player("Restart").await?;
        let restarted = Bot::login(ctx.server, &again.name, PASSWORD).await?;
        let r = again.last_refusal().await.map_err(status("last refusal"))?;
        ensure!(!r.found, "a restart from the same address was told as signed in elsewhere: {r:?}");
        restarted.disconnect().await?;
    } else {
        println!("  (signed in elsewhere skipped: needs a server on 127.0.0.1)");
    }

    // R17, a match full: a join the game reports as full, after a search that found the room.
    let attrs = format!("113 => 0;103 => 0;102 => 7;101 => {}", 960_000 + ctx.run);
    let (mut host, mut guest, mut seeker) = (ctx.player("UxHost").await?, ctx.player("UxGuest").await?, ctx.player("UxSeek").await?);
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let full = host.create_session(&format!("{attrs};3 => 2;4 => 0")).await?;
    host.add_participants(full, &[], &[host.pid]).await?;
    guest.join_session(full).await?;
    seeker.search_sessions(&attrs).await?;
    seeker.report_failed_joins(&[(full, 0xcf96_4066)]).await?;
    let r = seeker.last_refusal().await.map_err(status("last refusal"))?;
    ensure!(r.found && r.reason == Reason::MatchFull as i32, "after a full match: {r:?}");

    // R10: options are read back, a request's omissions go back to the defaults, and a read
    // changes nothing.
    let d = seeker.search_options(false, false, false).await.map_err(status("options"))?;
    ensure!((d.nearby_only, d.prefer_dedicated, d.seconds_left) == (false, false, 0), "defaults: {d:?}");
    let o = seeker.search_options(true, true, true).await.map_err(status("options"))?;
    ensure!(o.nearby_only && o.prefer_dedicated && o.seconds_left > 3_500, "set: {o:?}");
    let read = seeker.search_options(false, false, false).await.map_err(status("options"))?;
    ensure!(read.nearby_only && read.prefer_dedicated && read.seconds_left > 3_500, "a read changed them: {read:?}");
    let o = seeker.search_options(true, false, false).await.map_err(status("options"))?;
    ensure!(o.seconds_left == 0 && !o.nearby_only && !o.prefer_dedicated, "back to the defaults: {o:?}");
    // Searching with the options set (nearby only, dedicated first) never finds a full match.
    // This server places no one, so nobody is "far" and the open rooms stay.
    seeker.search_options(true, true, true).await.map_err(status("options"))?;
    let found = seeker.search_sessions(&attrs).await?;
    ensure!(found.iter().all(|(s, _)| *s != full), "a full match was found: {found:?}");
    seeker.search_options(true, false, false).await.map_err(status("options"))?;
    host.disconnect().await?;
    guest.disconnect().await?;
    seeker.disconnect().await?;

    // R12, the host removing a member: one still talking to the server was sent away (a kick, or
    // a leave): no seat is held for them; one that has gone quiet lost their connection, and
    // their seat is held from the removal, without waiting for the server's own to expire.
    let rattrs = format!("113 => 0;103 => 0;102 => 7;101 => {}", 980_000 + ctx.run);
    let room_attrs = format!("{rattrs};3 => 4;4 => 0");
    let (mut rhost, mut talking, mut quiet) = (ctx.player("RemHost").await?, ctx.player("RemTalking").await?, ctx.player("RemQuiet").await?);
    rhost.register_urls(&["prudp:/address=127.0.0.1;port=3076;sid=15;type=3"]).await?;
    let rroom = rhost.create_session(&room_attrs).await?;
    rhost.add_participants(rroom, &[], &[rhost.pid]).await?;
    // As a real game joins: a participant (a guest's removal is read as their own leave).
    talking.add_participants(rroom, &[talking.pid], &[]).await?;
    quiet.add_participants(rroom, &[quiet.pid], &[]).await?;
    // Quiet for longer than a healthy game's pings leave it; the other one speaks just now.
    for _ in 0..7 {
        rhost.update_session(rroom, &room_attrs).await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    talking.search_sessions(&rattrs).await?;
    rhost.remove_participants(rroom, &[talking.pid, quiet.pid]).await?;
    ensure!(
        !talking.rejoin(false).await.map_err(status("rejoin"))?.held,
        "a seat was held for a player the host removed while they were talking to the server"
    );
    let seat = quiet.rejoin(false).await.map_err(status("rejoin"))?;
    ensure!(
        seat.held && seat.room == rroom && seat.seconds_left > 50,
        "no seat was held at once for a quiet player the host removed: {seat:?}"
    );
    rhost.disconnect().await?;
    talking.disconnect().await?;

    // R12: a member whose game goes quiet keeps their seat a minute.
    let attrs = format!("113 => 0;103 => 0;102 => 7;101 => {}", 970_000 + ctx.run);
    let (mut host, mut member) = (ctx.player("SeatHost").await?, ctx.player("SeatMember").await?);
    host.register_urls(&["prudp:/address=127.0.0.1;port=3075;sid=15;type=3"]).await?;
    let room_attrs = format!("{attrs};3 => 2;4 => 0");
    let room = host.create_session(&room_attrs).await?;
    host.add_participants(room, &[], &[host.pid]).await?;
    member.join_session(room).await?;
    ensure!(!member.rejoin(false).await.map_err(status("rejoin"))?.held, "a seat held before any loss");
    let mut other = ctx.player("SeatOther").await?;
    ensure!(other.search_sessions(&attrs).await?.is_empty(), "a full match was found");
    other.disconnect().await?;
    // The member's game goes quiet (no goodbye); the host keeps talking, as a game's pings do.
    let quiet_since = tokio::time::Instant::now();
    let deadline = quiet_since + Duration::from_secs(90);
    let held = loop {
        ensure!(tokio::time::Instant::now() < deadline, "no seat was held 90 s after the member went quiet");
        host.update_session(room, &room_attrs).await?;
        let r = member.rejoin(false).await.map_err(status("rejoin"))?;
        if r.held {
            break r;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    ensure!(held.room == room && held.seconds_left > 40 && !held.asked, "the seat: {held:?}");
    // One seat is free and it's the member's: another player's search leaves the room alone,
    // the member's own finds it.
    host.update_session(room, &room_attrs).await?;
    ensure!(
        !member_search(&mut ctx.player("SeatOther").await?, &attrs, room).await?,
        "a seat held for a player who lost their connection was offered to someone else"
    );
    ensure!(
        !member_search(&mut ctx.player("SeatBack").await?, &attrs, room).await?,
        "the held seat was offered to a third player"
    );
    let asked = member.rejoin(true).await.map_err(status("rejoin"))?;
    ensure!(
        asked.held && asked.asked && asked.room == room && !asked.host_id.is_empty(),
        "asking for the join: {asked:?}"
    );
    // The game signs in again, finds the room (its own seat is free to it) and joins: the seat
    // is taken back.
    let mut back = Bot::login(ctx.server, &member.name, PASSWORD).await?;
    ensure!(member_search(&mut back, &attrs, room).await?, "the player's own seat wasn't offered to them");
    back.join_session(room).await?;
    ensure!(!back.rejoin(false).await.map_err(status("rejoin"))?.held, "the seat was still held after the player joined");
    host.disconnect().await?;
    back.disconnect().await
}

/// Whether `player`'s search for `attrs` finds `room`.
async fn member_search(player: &mut Bot, attrs: &str, room: u32) -> Result<bool> {
    Ok(player.search_sessions(attrs).await?.iter().any(|(s, _)| *s == room))
}

/// A probe between players of a public match goes ahead only with its host, or when both
/// games asked to reach each other (as two players really in the match do): anyone may be
/// counted in a public match without playing in it, and a probe hands each side the other's
/// address. Three players and a stranger, as in a real match.
async fn public_match_probes(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut first = ctx.player("Guest").await?;
    let mut second = ctx.player("Guest").await?;
    let mut stranger = ctx.player("Stranger").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let game = host.create_session("113 => 0;103 => 1;3 => 8;4 => 0;102 => 8").await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    first.join_session(game).await?;
    second.join_session(game).await?;
    // The stranger adds themselves (public rooms let anyone) and plays no part.
    stranger.add_participants(game, &[], &[stranger.pid]).await?;
    let (h, f, s) = (host.connection_id().await?, first.connection_id().await?, second.connection_id().await?);
    let station = |port: u16| format!("udp:/address=127.0.0.1;port={port}");
    let quiet = Duration::from_millis(700);

    // Guest to guest, the other not having asked: refused; the relay carries them instead.
    first.request_probes(&station(13001), &[s]).await?;
    ensure!(second.wait_probe(quiet).await?.is_none(), "a guest was probed for another guest who hadn't asked");
    // The other asks back: both games want it, so it goes ahead.
    second.request_probes(&station(13002), &[f]).await?;
    ensure!(
        first.wait_probe(Duration::from_secs(3)).await?.is_some_and(|url| url.contains("13002")),
        "two guests who both asked weren't probed to each other"
    );
    // The host, either way.
    first.request_probes(&station(13001), &[h]).await?;
    ensure!(host.wait_probe(Duration::from_secs(3)).await?.is_some(), "a guest couldn't reach the host");
    host.request_probes(&station(13000), &[s]).await?;
    ensure!(second.wait_probe(Duration::from_secs(3)).await?.is_some(), "the host couldn't reach a guest");
    // The stranger: never, for anyone but the host.
    stranger.request_probes(&station(13009), &[f, s]).await?;
    ensure!(first.wait_probe(quiet).await?.is_none(), "a stranger in the match was probed to a guest");
    ensure!(second.wait_probe(quiet).await?.is_none(), "a stranger in the match was probed to a guest");
    for bot in [host, first, second, stranger] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// The same in a party: anyone may join one by its id, so a probe between its members goes
/// ahead only with its host, or when both games asked.
async fn party_probes(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut friend = ctx.player("Friend").await?;
    let mut stranger = ctx.player("Stranger").await?;
    let party = host.create_session(LOBBY).await?;
    host.add_participants(party, &[host.pid], &[]).await?;
    friend.add_participants(party, &[friend.pid], &[]).await?;
    // The stranger joins by the party's id alone, as anyone could.
    stranger.join_session(party).await?;
    let (h, f) = (host.connection_id().await?, friend.connection_id().await?);
    let quiet = Duration::from_millis(700);
    stranger.request_probes("udp:/address=127.0.0.1;port=13019", &[f]).await?;
    ensure!(friend.wait_probe(quiet).await?.is_none(), "a stranger in a party was probed to a member");
    stranger.request_probes("udp:/address=127.0.0.1;port=13019", &[h]).await?;
    ensure!(host.wait_probe(Duration::from_secs(3)).await?.is_some(), "the party's host, as anyone's");
    friend.request_probes("udp:/address=127.0.0.1;port=13018", &[h]).await?;
    ensure!(host.wait_probe(Duration::from_secs(3)).await?.is_some(), "a member couldn't reach the host");
    for bot in [host, friend, stranger] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A party member the game took off the party's participants may still split it to carry it
/// on (eu1 2026-10-12: five members of one party refused at once); a stranger still may not.
async fn party_member_split(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut member = ctx.player("Member").await?;
    let mut stranger = ctx.player("Stranger").await?;
    let party = host.create_session(LOBBY).await?;
    host.add_participants(party, &[host.pid], &[]).await?;
    member.add_participants(party, &[member.pid], &[]).await?;
    member.remove_participants(party, &[member.pid]).await?;
    ensure!(stranger.split_session(party).await.is_err(), "a stranger split the party");
    let split = member
        .split_session(party)
        .await
        .map_err(|e| eyre!("a member taken off the party's participants couldn't split it: {e}"))?;
    ensure!(split != party, "the split made no new session");
    for bot in [host, member, stranger] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A party member the host is friends with invites to the party: the newcomer gets into it
/// though it's invite-only. Someone who walked in by the party's id may not, and a member's
/// invitation never leads into a private match, even one the party was turned into.
async fn member_invite(ctx: &mut Ctx) -> Result<()> {
    let mut host = ctx.player("Host").await?;
    let mut member = ctx.player("Member").await?;
    let mut newcomer = ctx.player("Newcomer").await?;
    let mut walkin = ctx.player("Walkin").await?;
    let mut other = ctx.player("Other").await?;
    let mut late = ctx.player("Late").await?;
    ensure!(host.friend_change("request", &member.name).await? == Relation::RequestSent, "no friend request");
    ensure!(member.friend_change("accept", &host.name).await? == Relation::Friend, "not friends");
    let party = host.create_session(LOBBY).await?;
    host.add_participants(party, &[host.pid], &[]).await?;
    member.add_participants(party, &[member.pid], &[]).await?;
    // Walks in by the party's id while it's public; then the host makes it invite-only.
    walkin.add_participants(party, &[walkin.pid], &[]).await?;
    host.set_session(party, true).await?;
    let in_party = |found: &[GameSessionSearchWithParticipantsResult], who: u32| {
        found
            .iter()
            .find(|r| r.game_session_search_result.session_key.session_id == party)
            .is_some_and(|r| r.participant_ids.0.contains(&who))
    };

    member.invite(&newcomer.name).await?;
    ensure!(newcomer.poll_invite(Duration::from_secs(3)).await?.is_some(), "the member's invitation wasn't delivered");
    ensure!(
        has_session(&newcomer.search_with_participants(&[member.pid]).await?, party),
        "the newcomer doesn't find the member's party"
    );
    newcomer.join_session(party).await?;
    ensure!(
        in_party(&host.search_with_participants(&[host.pid]).await?, newcomer.pid),
        "invited by a member, the newcomer isn't in the invite-only party"
    );

    // Walked in by the party's id: not a member the host trusts.
    walkin.invite(&other.name).await?;
    ensure!(other.poll_invite(Duration::from_secs(3)).await?.is_some(), "the walk-in's invitation wasn't delivered");
    other.join_session(party).await?;
    ensure!(
        !in_party(&host.search_with_participants(&[host.pid]).await?, other.pid),
        "invited by someone who walked in, a stranger got into the invite-only party"
    );

    // Turned into a private match, the member's invitation leads nowhere.
    member.invite(&late.name).await?;
    ensure!(late.poll_invite(Duration::from_secs(3)).await?.is_some(), "the second invitation wasn't delivered");
    host.update_session(party, PRIVATE_MATCH).await?;
    ensure!(
        late.add_participants(party, &[], &[late.pid]).await.is_err(),
        "a member's invitation got someone into a private match"
    );
    for bot in [host, member, newcomer, walkin, other, late] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A failed join is explained in the game's overlay the moment it's reported (a game that
/// shows notices takes them from the event poll), and what was explained there isn't counted
/// for the launcher's "how did it go"; a failure with no known reason still is. A game that
/// doesn't show notices (before 0.4.4) never takes them, so nothing counts as explained for
/// it; and the game's own room isn't a failure to tell anyone about.
async fn join_notice(ctx: &mut Ctx) -> Result<()> {
    const LOCKED: u32 = 0x9718_2b1b;
    const TIMED_OUT: u32 = 0xac2d_801a;
    let mut host = ctx.player("Host").await?;
    let mut joiner = ctx.player("Joiner").await?;
    let mut old = ctx.player("OldGame").await?;
    let lobby = host.create_session(LOBBY).await?;
    host.add_participants(lobby, &[host.pid], &[]).await?;
    let wait = Duration::from_secs(3);

    // Tried twice (as a game retrying its join): one notice, explaining both.
    joiner.report_failed_joins(&[(lobby, LOCKED)]).await?;
    joiner.report_failed_joins(&[(lobby, LOCKED)]).await?;
    let (title, text) = joiner.poll_notice(wait).await?.ok_or_else(|| eyre!("no notice for a locked session"))?;
    ensure!(title == "Couldn't join: the session is locked", "{title}");
    ensure!(text.contains("turning players away"), "{text}");
    ensure!(joiner.poll_notice(Duration::from_millis(600)).await?.is_none(), "the retry was a notice of its own");
    let summary = joiner.session_summary().await?;
    ensure!(
        summary.failed_joins == 2 && summary.joins_explained == 2,
        "explained in the game, so not for the launcher to ask about: {summary:?}"
    );

    joiner.report_failed_joins(&[(lobby, TIMED_OUT)]).await?;
    let (title, _) = joiner.poll_notice(wait).await?.ok_or_else(|| eyre!("no notice for a join that timed out"))?;
    ensure!(title == "Couldn't join", "{title}");
    let summary = joiner.session_summary().await?;
    ensure!(
        summary.failed_joins == 3 && summary.joins_explained == 2,
        "a failure with no known reason is still the launcher's to ask about: {summary:?}"
    );

    // The joiner's own lobby: the game's own churn, nothing to tell.
    let own = joiner.create_session(LOBBY).await?;
    joiner.add_participants(own, &[joiner.pid], &[]).await?;
    joiner.report_failed_joins(&[(own, LOCKED)]).await?;
    ensure!(joiner.poll_notice(Duration::from_secs(1)).await?.is_none(), "a notice for the game's own room");

    // A game that doesn't show notices polls without asking for them.
    old.report_failed_joins(&[(lobby, LOCKED)]).await?;
    ensure!(old.poll_invite(Duration::from_secs(1)).await?.is_none());
    let summary = old.session_summary().await?;
    ensure!(
        summary.failed_joins == 1 && summary.joins_explained == 0,
        "a game that can't show notices had one counted as explained: {summary:?}"
    );
    for bot in [host, joiner, old] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A join that failed between games with different data is put down to the mod, whatever
/// the game called it (a PEC.ini mod joining a stock host got CONNECTION_FAILED): told in the
/// overlay and counted as a mismatch. Between games with the same data it stays the join's own.
async fn join_other_data(ctx: &mut Ctx) -> Result<()> {
    const STOCK: u32 = 0xe90c_0d2d;
    const PEC_MOD: u32 = 0xf93d_2b07;
    const CONNECTION_FAILED: u32 = 0xb08a_1a05;
    let mut host = ctx.player("Host").await?;
    let mut modded = ctx.player("Modded").await?;
    let mut plain = ctx.player("Plain").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let map = 930_000 + ctx.run;
    let lobby = host
        .create_session(&format!("113 => 0;103 => 1;3 => 8;4 => 0;102 => 8;101 => {map};107 => {STOCK}"))
        .await?;
    host.add_participants(lobby, &[], &[host.pid]).await?;
    // Each joiner's own party, with their game's data; then the lobby, found by a search.
    for (bot, data) in [(&mut modded, PEC_MOD), (&mut plain, STOCK)] {
        let party = bot.create_session(&format!("113 => 1;103 => 0;3 => 2;4 => 0;107 => {data}")).await?;
        bot.add_participants(party, &[bot.pid], &[]).await?;
        let found = bot.search_sessions(&format!("113 => 0;103 => 1;102 => 8;101 => {map};107 => {STOCK}")).await?;
        ensure!(found.iter().any(|(s, _)| *s == lobby), "{} didn't find the lobby", bot.name);
    }
    let wait = Duration::from_secs(3);

    modded.report_failed_joins(&[(lobby, CONNECTION_FAILED)]).await?;
    let (title, text) = modded.poll_notice(wait).await?.ok_or_else(|| eyre!("no notice for the modded join"))?;
    ensure!(title == "Couldn't join: different game data", "{title}: {text}");
    ensure!(text.contains(&host.name) && text.contains("Everyone in a match needs the same mods"), "{text}");
    let summary = modded.session_summary().await.map_err(|e| eyre!("session summary: {}", e.message()))?;
    ensure!(
        (summary.failed_joins, summary.version_mismatches) == (1, 1) && summary.mismatch_host == host.name && summary.mismatch_theirs == "unmodified",
        "not counted as a mismatch: {summary:?}"
    );

    plain.report_failed_joins(&[(lobby, CONNECTION_FAILED)]).await?;
    let (title, text) = plain.poll_notice(wait).await?.ok_or_else(|| eyre!("no notice for the plain join"))?;
    ensure!(title == "Couldn't join" && text.contains("didn't let you in in time"), "{title}: {text}");
    let summary = plain.session_summary().await.map_err(|e| eyre!("session summary: {}", e.message()))?;
    ensure!(
        (summary.failed_joins, summary.version_mismatches) == (1, 0),
        "the same data, counted as a mismatch: {summary:?}"
    );
    for bot in [host, modded, plain] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A room closing as a player joins it: the game reports its host LEAVING and, in the same
/// second, TICKET_PENDING (often against its own party). That's one failure, told and
/// explained once; a TICKET_PENDING on its own is still a failure of its own.
async fn join_room_closing(ctx: &mut Ctx) -> Result<()> {
    const LEAVING: u32 = 0x33ae_7adc;
    const TICKET_PENDING: u32 = 0xca47_3b80;
    let mut host = ctx.player("Host").await?;
    let mut joiner = ctx.player("Joiner").await?;
    let mut alone = ctx.player("Alone").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let map = 940_000 + ctx.run;
    let lobby = host.create_session(&format!("113 => 0;103 => 1;3 => 8;4 => 0;102 => 8;101 => {map}")).await?;
    host.add_participants(lobby, &[], &[host.pid]).await?;
    let party = joiner.create_session(LOBBY).await?;
    joiner.add_participants(party, &[joiner.pid], &[]).await?;
    for bot in [&mut joiner, &mut alone] {
        let found = bot.search_sessions(&format!("113 => 0;103 => 1;102 => 8;101 => {map}")).await?;
        ensure!(found.iter().any(|(s, _)| *s == lobby), "{} didn't find the lobby", bot.name);
    }
    let wait = Duration::from_secs(3);

    joiner.report_failed_joins(&[(lobby, LEAVING)]).await?;
    joiner.report_failed_joins(&[(party, TICKET_PENDING)]).await?;
    let (title, _) = joiner.poll_notice(wait).await?.ok_or_else(|| eyre!("no notice for the room closing"))?;
    ensure!(title == "Couldn't join: that room had just closed", "{title}");
    if let Some((title, text)) = joiner.poll_notice(Duration::from_millis(800)).await? {
        return Err(eyre!("the TICKET_PENDING after it was told too: {title}: {text}"));
    }
    let summary = joiner.session_summary().await.map_err(|e| eyre!("session summary: {}", e.message()))?;
    ensure!((summary.failed_joins, summary.joins_explained) == (1, 1), "one failure, explained, not two: {summary:?}");

    alone.report_failed_joins(&[(lobby, TICKET_PENDING)]).await?;
    let (title, _) = alone.poll_notice(wait).await?.ok_or_else(|| eyre!("no notice for a TICKET_PENDING on its own"))?;
    ensure!(title == "Couldn't join", "{title}");
    let summary = alone.session_summary().await.map_err(|e| eyre!("session summary: {}", e.message()))?;
    ensure!(
        (summary.failed_joins, summary.joins_explained) == (1, 0),
        "a TICKET_PENDING on its own is a failure: {summary:?}"
    );
    for bot in [host, joiner, alone] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// Who's online (an empty search, the launcher's "Online now" and the overlay's Find players),
/// on a server in the "everyone" mode: others online, not the player, not someone they blocked
/// or who blocked them, and not someone who went offline. (The "mutual" mode, friends only, is
/// friends-mutual's.)
async fn who_is_online(ctx: &mut Ctx) -> Result<()> {
    let a = ctx.player("Looker").await?;
    let b = ctx.player("Online").await?;
    let c = ctx.player("Blocker").await?;
    let d = ctx.player("Leaver").await?;
    let online = |found: &[(String, bool)], name: &str| found.iter().any(|(n, on)| n == name && *on);
    let found = a.search_online("").await?;
    ensure!(online(&found, &b.name) && online(&found, &d.name), "others online aren't listed: {found:?}");
    ensure!(!found.iter().any(|(n, _)| *n == a.name), "the player is listed to themselves");
    c.friend_change("block", &a.name).await?;
    ensure!(!a.search_online("").await?.iter().any(|(n, _)| *n == c.name), "someone who blocked the player is listed");
    ensure!(!c.search_online("").await?.iter().any(|(n, _)| *n == a.name), "someone the player blocked is listed");
    let leaver = d.name.clone();
    d.disconnect().await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if !online(&a.search_online("").await?, &leaver) {
            break;
        }
        ensure!(tokio::time::Instant::now() < deadline, "someone who left is still listed online");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    for bot in [a, b, c] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// Someone joining a public match from a search reaches its players through the relay
/// before their join reaches the server (the host's game has them connect first), once
/// they've probed its host: not before, and not by probes.
async fn relay_to_joiner(ctx: &mut Ctx) -> Result<()> {
    use nat_proto::Message;
    let nat = nat_addr(ctx.server, false)?;
    let mut host = ctx.player("Host").await?;
    let mut member = ctx.player("Member").await?;
    let mut joiner = ctx.player("Joiner").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let game = host.create_session("113 => 0;103 => 1;3 => 8;4 => 0;102 => 7").await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    member.join_session(game).await?;
    let (m, j) = (tokio::net::UdpSocket::bind("0.0.0.0:0").await?, tokio::net::UdpSocket::bind("0.0.0.0:0").await?);
    let rm = testbot::bot::nat_register(&m, nat, nat_proto::probe_flags::WANT_RELAY, &member.name, member.nat_ticket).await?;
    let rj = testbot::bot::nat_register(&j, nat, 0, &joiner.name, joiner.nat_ticket).await?;
    ensure!(rm.relayed && !rj.relayed, "relayed: member {}, joiner {}", rm.relayed, rj.relayed);
    let send = |payload: &[u8]| {
        Message::DataTo {
            tag: rm.tag,
            to: rj.advertise,
            payload: payload.to_vec(),
        }
        .encode()
    };
    m.send_to(&send(b"too soon"), nat).await?;
    ensure!(nat_wait_data(&j, Duration::from_millis(600)).await.is_none(), "relayed to someone in no match yet");
    // The joiner's game probes the host it found.
    let h = host.connection_id().await?;
    joiner.request_probes("udp:/address=127.0.0.1;port=13005", &[h]).await?;
    ensure!(host.wait_probe(Duration::from_secs(3)).await?.is_some(), "the joiner couldn't probe the public host");
    // The refusal above stands a second.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    m.send_to(&send(b"welcome"), nat).await?;
    ensure!(
        nat_wait_data(&j, Duration::from_secs(2)).await
            == Some(Message::DataFrom {
                tag: rj.tag,
                from: rm.advertise,
                payload: b"welcome".to_vec()
            }),
        "a player of the match didn't reach the joiner through the relay"
    );
    for bot in [host, member, joiner] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A search that finds nothing while a lobby with other game data is open (one PC modded, the
/// other not) is told: the player's summary counts it and names both sides' data.
async fn search_other_data(ctx: &mut Ctx) -> Result<()> {
    const STOCK: u32 = 0xe90c_0d2d;
    const BALACLAVA: u32 = 0xdd55_acd3;
    let mut host = ctx.player("Host").await?;
    let mut modded = ctx.player("Modded").await?;
    let mut plain = ctx.player("Plain").await?;
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let map = 920_000 + ctx.run;
    let game = host
        .create_session(&format!("113 => 0;103 => 1;3 => 8;4 => 0;102 => 8;101 => {map};107 => {STOCK}"))
        .await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    let query = |data: u32| format!("113 => 0;103 => 1;102 => 8;101 => {map};107 => {data}");
    ensure!(
        plain.search_sessions(&query(STOCK)).await?.iter().any(|(s, _)| *s == game),
        "the same data doesn't find the lobby"
    );
    ensure!(modded.search_sessions(&query(BALACLAVA)).await?.is_empty(), "other data found the lobby");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let summary = modded.session_summary().await.map_err(|e| eyre!("session summary: {}", e.message()))?;
        if summary.searches_other_data > 0 {
            ensure!(
                !summary.other_data_mine.is_empty() && !summary.other_data_theirs.is_empty() && summary.other_data_mine != summary.other_data_theirs,
                "both sides' data aren't named: mine {:?}, theirs {:?}",
                summary.other_data_mine,
                summary.other_data_theirs
            );
            break;
        }
        ensure!(tokio::time::Instant::now() < deadline, "the summary doesn't count the hidden lobby");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // The game's overlay says so as it happens, and then the launcher needn't ask.
    let (title, text) = modded
        .poll_notice(Duration::from_secs(3))
        .await?
        .ok_or_else(|| eyre!("no notice for lobbies hidden by game data"))?;
    ensure!(title == "No lobbies with your game data" && text.contains("unmodified"), "{title}: {text}");
    let summary = modded.session_summary().await.map_err(|e| eyre!("session summary: {}", e.message()))?;
    ensure!(
        summary.searches_explained == summary.searches_other_data,
        "told in the game, still counted for the launcher: {summary:?}"
    );
    for bot in [host, modded, plain] {
        bot.disconnect().await?;
    }
    Ok(())
}

/// A GET to the server's community API (its config port: `CONFIG_PORT`, else 80), as the
/// launcher and the overlay ask it; the body of a 200.
fn community_get(server: IpAddr, path: &str) -> Result<String> {
    use std::io::Read;
    use std::io::Write;
    let port: u16 = std::env::var("CONFIG_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(80);
    let mut stream = std::net::TcpStream::connect_timeout(&std::net::SocketAddr::new(server, port), Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    // By the name it's reached by (--info): a proxy in front routes by it.
    let host = testbot::bot::target(server).host;
    write!(stream, "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (head, body) = response.split_once("\r\n\r\n").ok_or_else(|| eyre!("no HTTP answer"))?;
    ensure!(
        head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200"),
        "{path}: {}",
        head.lines().next().unwrap_or_default()
    );
    Ok(body.to_string())
}

/// What's being played: a friend's line has the match's mode and map, and the server's
/// `/api/playing` lists the public match (mode, map, players and seats) and only counts the
/// private one.
async fn whats_being_played(ctx: &mut Ctx) -> Result<()> {
    const VIRUS_VAULT: u32 = 0x05F6_9010;
    let mut host = ctx.player("Host").await?;
    let mut friend = ctx.player("Friend").await?;
    let mut coop = ctx.player("Coop").await?;
    ensure!(host.friend_change("request", &friend.name).await? == Relation::RequestSent, "the request wasn't sent");
    ensure!(friend.friend_change("accept", &host.name).await? == Relation::Friend, "not friends");
    host.register_urls(&["prudp:/address=127.0.0.1;port=3074;sid=15;type=3"]).await?;
    let game = host.create_session(&format!("113 => 0;103 => 1;3 => 8;4 => 0;102 => 8;101 => {VIRUS_VAULT}")).await?;
    host.add_participants(game, &[], &[host.pid]).await?;
    friend.join_session(game).await?;
    let private = coop.create_session("113 => 0;103 => 0;3 => 0;4 => 2;102 => 3").await?;
    coop.add_participants(private, &[], &[coop.pid]).await?;

    // The friend's line: SvM Classic on Virus Vault.
    let lists = friend.relationships().await?;
    let line = lists.friends.iter().find(|p| p.username == host.name).and_then(|p| p.activity.clone());
    ensure!(
        line.as_ref().is_some_and(|a| a.game_mode == 8 && a.map == VIRUS_VAULT && a.room == "match"),
        "the friend's activity: {line:?}"
    );
    ensure!(
        line.as_ref().and_then(server_api::playing::activity_what).as_deref() == Some("SvM Classic · Virus Vault"),
        "reads as {:?}",
        line.as_ref().and_then(server_api::playing::activity_what)
    );

    // The server's list (worked out at most every 5 seconds).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let server = ctx.server;
        let body = tokio::task::spawn_blocking(move || community_get(server, "/api/playing")).await??;
        let playing: server_api::playing::Playing = serde_json::from_str(&body)?;
        let listed = playing.matches.iter().find(|m| m.map == Some(VIRUS_VAULT) && m.game_mode == Some(8));
        if let Some(m) = listed {
            ensure!((m.players, m.seats) == (2, 8), "the public match reads {}", m.line());
            // 8 seats in a mode made for 4: the line says so (Playing now's warning).
            ensure!(m.line() == "SvM Classic · Virus Vault · 2/8 (made for 4)", "{}", m.line());
            ensure!(playing.private_matches >= 1, "the private match isn't counted: {body}");
            ensure!(!body.contains(&host.name) && !body.contains(&coop.name), "names in what's being played: {body}");
            break;
        }
        ensure!(tokio::time::Instant::now() < deadline, "the public match isn't listed: {body}");
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    for bot in [host, friend, coop] {
        bot.disconnect().await?;
    }
    Ok(())
}

const SCENARIOS: &[&str] = &[
    "login",
    "public-match-probes",
    "party-probes",
    "party-member-split",
    "member-invite",
    "join-notice",
    "join-other-data",
    "join-room-closing",
    "who-is-online",
    "relay-to-joiner",
    "search-other-data",
    "whats-being-played",
    "lobby-invite",
    "private-match-invite",
    "cleanup",
    "trusted-subnet",
    "bad-packets",
    "leave-session",
    "abandon-empty",
    "duplicate-request",
    "lost-push",
    "nat-probe",
    "nat-relay",
    "unreachable-peer",
    "relay-ping",
    "nat-public-address",
    "friends",
    "block",
    "invite-queue",
    "join-now",
    "join-now-match",
    "choose-match",
    "lobbies",
    "match-queue",
    "match-queue-held",
    "relay-pass",
    "nat-key",
    "match-state",
    "report-player",
    "fair-play-check",
    "witness",
    "recording",
    "identity-login",
    "rename",
    "direct-test",
    "presence",
    "slow-handshake",
    "second-sign-in",
    "reconnect",
    "closing-note",
    "ticket-elsewhere",
    "private-room-join",
    "full-room",
    "host-leaves-match",
    "host-migration",
    "host-migration-abandon",
    "host-migration-guest",
    "party-escort",
    "party-return",
    "party-member-leaves-for-match",
    "host-migration-claims",
    "host-migration-silent",
    "host-migration-cascade",
    "host-migration-invite",
    "host-migration-host-returns",
    "host-migration-parties",
    "private-match-ends",
    "party-return-stays",
    "friend-list-private-match",
    "split-limits",
    "private-room-hidden",
    "station-url-schemes",
    "syn-flood",
    "login-lockout",
    "outdated-client",
    "refused-game-retries",
    "room-connections",
    "lobby-board",
    "game-ux-calls",
    "report",
    "client-log",
    "name-check",
    "session-lifecycle",
    "game-invitations",
    "failed-joins",
    "stats",
];

/// The stack for the scenarios' thread and the runtime's: a debug build's futures are big, and
/// Windows gives a program's main thread only 1 MB (Linux 8 MB), which they overflowed.
const STACK: usize = 16 * 1024 * 1024;

fn main() -> Result<()> {
    std::thread::Builder::new()
        .name("testbot".into())
        .stack_size(STACK)
        .spawn(|| tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(STACK).build()?.block_on(run()))?
        .join()
        .map_err(|_| eyre!("the test players' thread panicked"))?
}

async fn run() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut host = String::from("127.0.0.1");
    if let Some(i) = args.iter().position(|a| a == "--server") {
        host = args.get(i + 1).ok_or_else(|| eyre!("--server needs an address"))?.clone();
        args.drain(i..=i + 1);
    }
    let mut other: Option<IpAddr> = None;
    let mut other_host = None;
    if let Some(i) = args.iter().position(|a| a == "--other") {
        let o = args.get(i + 1).ok_or_else(|| eyre!("--other needs an address"))?.clone();
        other = Some(o.parse().ok().or_else(|| setup::net::resolve(&o)).ok_or_else(|| eyre!("can't resolve {o}"))?);
        other_host = Some(o);
        args.drain(i..=i + 1);
    }
    // A third server (cross-relay-forward: a second relay).
    let mut third: Option<IpAddr> = None;
    if let Some(i) = args.iter().position(|a| a == "--third") {
        let t = args.get(i + 1).ok_or_else(|| eyre!("--third needs an address"))?.clone();
        third = Some(t.parse().ok().or_else(|| setup::net::resolve(&t)).ok_or_else(|| eyre!("can't resolve {t}"))?);
        args.drain(i..=i + 1);
    }
    let server: IpAddr = match host.parse() {
        Ok(ip) => ip,
        Err(_) => setup::net::resolve(&host).ok_or_else(|| eyre!("can't resolve {host}"))?,
    };
    // --info: take the ports from the server's /api/info, as the launcher
    // does (a server behind a reverse proxy or with remapped ports).
    if let Some(i) = args.iter().position(|a| a == "--info") {
        args.remove(i);
        // Each server's own ports (the second server's too, for federation).
        let both = [Some((server, host.clone())), other.zip(other_host.clone())];
        for (ip, name) in both.into_iter().flatten() {
            let info = setup::server_info::fetch(&name, Duration::from_secs(5)).ok_or_else(|| eyre!("no /api/info from {name}"))?;
            // A relay alone lists only its NAT helper's port, which the scenarios use there.
            let ports = match info.ports {
                Some(ports) => ports,
                None if info.moved_to.is_some() || ip != server => setup::server_info::Ports {
                    api: testbot::bot::API_PORT,
                    login: testbot::bot::AUTH_PORT,
                    nat: Some(nat_proto::DEFAULT_PORT),
                    api_tls: None,
                    secure: None,
                    tunnel: false,
                },
                None => return Err(eyre!("{name}'s /api/info has no ports")),
            };
            println!("{name}: API {}, login {}, NAT {:?}", ports.api, ports.login, ports.nat);
            testbot::bot::set_target(
                ip,
                testbot::bot::Target {
                    host: name.clone(),
                    api: ports.api,
                    auth: ports.login,
                    nat: ports.nat.ok_or_else(|| eyre!("the NAT helper is off"))?,
                    // HTTPS by name, as the launcher uses it.
                    api_tls: ports.api_tls.filter(|_| name.parse::<IpAddr>().is_err()),
                    identity_required: info.features.iter().any(|f| f == "identity-required"),
                },
            );
        }
    }
    if args.first().map(String::as_str) == Some("load") {
        let options = testbot::load::Options::parse(&args[1..])?;
        return testbot::load::run(server, options).await;
    }
    if args.first().map(String::as_str) == Some("accounts") {
        return accounts(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("friends") {
        return make_friends(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("request") {
        return friend_request(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("say") {
        return say(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("unfriend") {
        return unfriend(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("invite") {
        return invite_to(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("join") {
        return join_room_as(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("lobbies") {
        return show_lobbies(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("queue") {
        return queue_as(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("beta") {
        return beta_cmd::run(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("calls") {
        return calls_as(server, &args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("new-match") {
        return new_match_as(server, &args[1..]).await;
    }
    let names: Vec<&str> = if args.is_empty() {
        SCENARIOS.to_vec()
    } else {
        args.iter().map(String::as_str).collect()
    };
    let mut ctx = Ctx {
        server,
        run: rand::random::<u16>().into(),
        n: 0,
    };
    let mut failed = 0;
    for name in names {
        let limit = match name {
            "federation" => 300,
            "hardware-second" => 150,
            "cross-relay" => 60,
            "cross-relay-forward" => 60,
            "cross-relay-direct-host" => 60,
            "unreachable-peer" => 150,
            "relay-sign-in" => 60,
            "chat" => 120,
            "reconnect" | "closing-note" => 180,
            // About a dozen players and three parts (private refusals, a public match, one
            // started): 18-21 s of the 30 on main's CI, and over it in every run of PRs #7
            // and #8 (MPW1412's note on #7). PR #18's direct joins added two players: 49-57 s
            // of the 60 on the homelab's capped build, and over it one run in four.
            "join-now-match" => 90,
            // A host's 20 s of silence, and an abandon 11 s before its split.
            "host-migration-silent" | "host-migration-host-returns" => 90,
            "host-migration-claims" => 60,
            // A member's connection going quiet, which the server gives up on after about a
            // minute (R12's seat), and the 10 s the rest takes.
            "game-ux-calls" => 150,
            // A held seat given up: a minute from the removal, and another from when the server
            // itself gives up on the quiet connection.
            "match-queue-held" => 200,
            // Escorted parties into private matches: 23 s of the 30 alone on the homelab, and
            // over it once in a full run (25 Nov).
            "party-escort" => 60,
            _ => 30,
        };
        let result = tokio::time::timeout(Duration::from_secs(limit), async {
            match name {
                "login" => login(&mut ctx).await,
                "lobby-invite" => lobby_invite(&mut ctx).await,
                "private-match-invite" => private_match_invite(&mut ctx).await,
                "cleanup" => cleanup(&mut ctx).await,
                "trusted-subnet" => trusted_subnet(&mut ctx).await,
                "bad-packets" => bad_packets(&mut ctx).await,
                "leave-session" => leave_session(&mut ctx).await,
                "abandon-empty" => abandon_empty(&mut ctx).await,
                "duplicate-request" => duplicate_request(&mut ctx).await,
                "lost-push" => lost_push(&mut ctx).await,
                "nat-probe" => nat_probe_scenario(&mut ctx).await,
                "unreachable-peer" => unreachable_peer(&mut ctx).await,
                "nat-relay" => nat_relay(&mut ctx).await,
                "relay-ping" => relay_ping(&mut ctx).await,
                "nat-public-address" => nat_public_address(&mut ctx).await,
                "friends" => friends(&mut ctx).await,
                "block" => block(&mut ctx).await,
                "invite-queue" => invite_queue(&mut ctx).await,
                "join-now" => join_now(&mut ctx).await,
                "join-now-match" => join_now_match(&mut ctx).await,
                "choose-match" => choose_match(&mut ctx).await,
                "lobbies" => lobbies(&mut ctx).await,
                "match-queue" => match_queue(&mut ctx).await,
                "match-queue-held" => match_queue_held(&mut ctx).await,
                "relay-pass" => relay_pass(&mut ctx).await,
                "nat-key" => nat_key(&mut ctx).await,
                "match-state" => match_state(&mut ctx).await,
                "report-player" => report_player(&mut ctx).await,
                "fair-play-check" => fair_play_check(&mut ctx).await,
                "witness" => witness(&mut ctx).await,
                "recording" => recording(&mut ctx).await,
                "identity-login" => identity_login(&mut ctx).await,
                "rename" => rename(&mut ctx).await,
                "direct-test" => direct_test(&mut ctx).await,
                "presence" => presence(&mut ctx).await,
                "slow-handshake" => slow_handshake(&mut ctx).await,
                "second-sign-in" => second_sign_in(&mut ctx).await,
                "reconnect" => reconnect(&mut ctx).await,
                "closing-note" => closing_note(&mut ctx).await,
                "ticket-elsewhere" => ticket_elsewhere(&mut ctx).await,
                "private-room-join" => private_room_join(&mut ctx).await,
                "full-room" => full_room(&mut ctx).await,
                "host-leaves-match" => host_leaves_match(&mut ctx).await,
                "host-migration" => host_migration(&mut ctx).await,
                "host-migration-abandon" => host_migration_abandon(&mut ctx).await,
                "host-migration-guest" => host_migration_guest(&mut ctx).await,
                "party-escort" => party_escort(&mut ctx).await,
                "party-return" => party_return(&mut ctx).await,
                "party-member-leaves-for-match" => party_member_leaves_for_match(&mut ctx).await,
                "host-migration-claims" => host_migration_claims(&mut ctx).await,
                "host-migration-silent" => migration_scenarios::host_migration_silent(&mut ctx).await,
                "host-migration-cascade" => migration_scenarios::host_migration_cascade(&mut ctx).await,
                "host-migration-invite" => migration_scenarios::host_migration_invite(&mut ctx).await,
                "host-migration-host-returns" => migration_scenarios::host_migration_host_returns(&mut ctx).await,
                "host-migration-parties" => migration_scenarios::host_migration_parties(&mut ctx).await,
                "private-match-ends" => migration_scenarios::private_match_ends(&mut ctx).await,
                "party-return-stays" => migration_scenarios::party_return_stays(&mut ctx).await,
                "friend-list-private-match" => migration_scenarios::friend_list_private_match(&mut ctx).await,
                "public-match-probes" => public_match_probes(&mut ctx).await,
                "party-probes" => party_probes(&mut ctx).await,
                "party-member-split" => party_member_split(&mut ctx).await,
                "member-invite" => member_invite(&mut ctx).await,
                "join-notice" => join_notice(&mut ctx).await,
                "join-other-data" => join_other_data(&mut ctx).await,
                "join-room-closing" => join_room_closing(&mut ctx).await,
                "who-is-online" => who_is_online(&mut ctx).await,
                "relay-to-joiner" => relay_to_joiner(&mut ctx).await,
                "search-other-data" => search_other_data(&mut ctx).await,
                "whats-being-played" => whats_being_played(&mut ctx).await,
                "split-limits" => split_limits(&mut ctx).await,
                "private-room-hidden" => private_room_hidden(&mut ctx).await,
                "station-url-schemes" => station_url_schemes(&mut ctx).await,
                "syn-flood" => syn_flood(&mut ctx).await,
                "login-lockout" => login_lockout(&mut ctx).await,
                "outdated-client" => outdated_client(&mut ctx).await,
                "refused-game-retries" => refused_game_retries(&mut ctx).await,
                "room-connections" => room_connections(&mut ctx).await,
                "lobby-board" => lobby_board(&mut ctx).await,
                "game-ux-calls" => game_ux_calls(&mut ctx).await,
                "report" => report(&mut ctx).await,
                "client-log" => client_log(&mut ctx).await,
                "name-check" => name_check(&mut ctx).await,
                "session-lifecycle" => session_lifecycle(&mut ctx).await,
                "game-invitations" => game_invitations(&mut ctx).await,
                "failed-joins" => failed_joins(&mut ctx).await,
                "stats" => stats(&mut ctx).await,
                // Not in the default list: a server in the "mutual" mode, one requiring
                // identities, and two servers.
                "friends-mutual" => friends_mutual(&mut ctx).await,
                "identity-required" => identity_required(&mut ctx).await,
                "federation" => match other {
                    Some(other) => federation(&mut ctx, other).await,
                    None => Err(eyre!("federation needs --other <second server>")),
                },
                // The two halves of the federation test's hardware ban (F10), an admin's ban
                // between them (scripts/federation-test.sh).
                "hardware-first" => hardware_first(&mut ctx).await,
                "hardware-second" => hardware_second(&mut ctx).await,
                "chat" => match other {
                    Some(other) => chat(&mut ctx, other).await,
                    None => Err(eyre!("chat needs --other <second server>")),
                },
                "cross-relay" => match other {
                    Some(relay) => cross_relay(&mut ctx, relay).await,
                    None => Err(eyre!("cross-relay needs --other <the relay>")),
                },
                "cross-relay-forward" => match (other, third) {
                    (Some(a), Some(b)) => cross_relay_forward(&mut ctx, a, b).await,
                    _ => Err(eyre!("cross-relay-forward needs --other <a relay> --third <another relay>")),
                },
                "relay-sign-in" => match other {
                    Some(relay) => relay_sign_in(&mut ctx, relay, other_host.as_deref()).await,
                    None => Err(eyre!("relay-sign-in needs --other <the relay, behind its Caddy>")),
                },
                "cross-relay-direct-host" => match (other, third) {
                    (Some(a), Some(b)) => cross_relay_direct_host(&mut ctx, a, b).await,
                    _ => Err(eyre!("cross-relay-direct-host needs --other <a relay> --third <another relay>")),
                },
                other => Err(eyre!("unknown scenario {other:?} (known: {})", SCENARIOS.join(", "))),
            }
        })
        .await
        .unwrap_or_else(|_| Err(eyre!("timed out")));
        match result {
            Ok(()) => println!("PASS {name}"),
            Err(e) => {
                failed += 1;
                println!("FAIL {name}: {e:#}");
            }
        }
    }
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// `accounts NAME...`: named accounts on the server, as the launcher makes them (with an
/// identity where the server wants one), for test clients that sign in on their own (real
/// copies of the game). The password comes from TESTBOT_ACCOUNT_PASSWORD, never the command
/// line. A name already there is checked by signing in with that password.
async fn accounts(server: IpAddr, names: &[String]) -> Result<()> {
    let password = account_password()?;
    if !(8..=63).contains(&password.len()) {
        return Err(eyre!("the password must be 8-63 characters (the game's limit)"));
    }
    if names.is_empty() {
        return Err(eyre!("accounts NAME..."));
    }
    let mut failed = 0;
    for name in names {
        match Bot::register(server, name, &password).await {
            Ok(()) => println!("{name}: made"),
            Err(e) if e.to_string().contains("taken") || e.to_string().contains("already") => match Bot::login(server, name, &password).await {
                Ok(_) => println!("{name}: already there, and the password signs in"),
                Err(e) => {
                    failed += 1;
                    println!("{name}: already there, but signing in failed: {e}");
                }
            },
            Err(e) => {
                failed += 1;
                println!("{name}: {e}");
            }
        }
    }
    if failed > 0 {
        return Err(eyre!("{failed} of {} accounts not ready", names.len()));
    }
    Ok(())
}

/// The password for `accounts`, `friends` and `invite`, from TESTBOT_ACCOUNT_PASSWORD.
fn account_password() -> Result<String> {
    std::env::var("TESTBOT_ACCOUNT_PASSWORD").map_err(|_| eyre!("set TESTBOT_ACCOUNT_PASSWORD"))
}

/// `friends NAME...`: each of the named accounts friends with every other (a request and its
/// acceptance), signed in to the API only, as the launcher is: their games may be running.
async fn make_friends(server: IpAddr, names: &[String]) -> Result<()> {
    if names.len() < 2 {
        return Err(eyre!("friends NAME NAME..."));
    }
    let password = account_password()?;
    let mut players = Vec::new();
    for name in names {
        players.push(
            testbot::bot::ApiPlayer::sign_in(server, name, &password)
                .await
                .wrap_err_with(|| format!("signing in as {name}"))?,
        );
    }
    for (i, a) in players.iter().enumerate() {
        let theirs = a.friends().await?;
        for b in &players[i + 1..] {
            if theirs.iter().any(|(n, _)| n.eq_ignore_ascii_case(&b.name)) {
                println!("{} and {}: friends already", a.name, b.name);
                continue;
            }
            let sent = a.friend_change("request", &b.name).await.map_err(|e| eyre!("{} asking {}: {e}", a.name, b.name))?;
            let now = if sent == Relation::Friend {
                sent
            } else {
                b.friend_change("accept", &a.name).await.map_err(|e| eyre!("{} accepting {}: {e}", b.name, a.name))?
            };
            ensure!(now == Relation::Friend, "{} and {}: {now:?}, not friends", a.name, b.name);
            println!("{} and {}: friends", a.name, b.name);
        }
    }
    Ok(())
}

/// `say NAME global|lobby|@IDENTITY TEXT...`: NAME (signed in to the API only, as the launcher)
/// sends one chat message to Global, its lobby, or a friend by identity (`@K7QF-2M9D`).
async fn say(server: IpAddr, args: &[String]) -> Result<()> {
    let [name, to, words @ ..] = args else {
        return Err(eyre!("say NAME global|lobby|@IDENTITY TEXT..."));
    };
    ensure!(!words.is_empty(), "say NAME global|lobby|@IDENTITY TEXT...");
    let (room, friend) = match to.as_str() {
        "global" => (server_api::chat::Room::Global, ""),
        "lobby" => (server_api::chat::Room::Lobby, ""),
        _ => match to.strip_prefix('@') {
            Some(id) => (server_api::chat::Room::Direct, id),
            None => return Err(eyre!("say NAME global|lobby|@IDENTITY TEXT...")),
        },
    };
    let player = testbot::bot::ApiPlayer::sign_in(server, name, &account_password()?).await?;
    let sent = player.chat_send(room, friend, &words.join(" ")).await.map_err(|e| eyre!("{name}: {e}"))?;
    println!("{name} -> {to}: {sent:?}");
    Ok(())
}

/// `request A B`: A asks B to be friends (or accepts B's request): only A signs in, so B may be
/// an account without the test password (one a launcher made).
async fn friend_request(server: IpAddr, names: &[String]) -> Result<()> {
    let [a, b] = names else {
        return Err(eyre!("request NAME NAME"));
    };
    let a = testbot::bot::ApiPlayer::sign_in(server, a, &account_password()?).await?;
    let now = a.friend_change("request", b).await.map_err(|e| eyre!("{} asking {b}: {e}", a.name))?;
    println!("{} and {b}: {now:?}", a.name);
    Ok(())
}

/// `unfriend A B`: A removes B from its friends (the gamebox's party tests: a member who isn't
/// the host's friend).
async fn unfriend(server: IpAddr, names: &[String]) -> Result<()> {
    let [a, b] = names else {
        return Err(eyre!("unfriend NAME NAME"));
    };
    let a = testbot::bot::ApiPlayer::sign_in(server, a, &account_password()?).await?;
    let now = a.friend_change("remove", b).await.map_err(|e| eyre!("{} removing {b}: {e}", a.name))?;
    println!("{} and {b}: {now:?}", a.name);
    Ok(())
}

/// `invite HOST NAME...`: HOST invites each of the others to its game (signed in to the API
/// only, as the launcher is: its real game, running, is what they join).
async fn invite_to(server: IpAddr, names: &[String]) -> Result<()> {
    let [host, guests @ ..] = names else {
        return Err(eyre!("invite HOST NAME..."));
    };
    if guests.is_empty() {
        return Err(eyre!("invite HOST NAME..."));
    }
    let host = testbot::bot::ApiPlayer::sign_in(server, host, &account_password()?).await?;
    let mut failed = 0;
    for guest in guests {
        match host.invite(guest).await {
            Ok(()) => println!("{} invited {guest}", host.name),
            Err(e) => {
                failed += 1;
                println!("{} inviting {guest}: {}", host.name, e.message());
            }
        }
    }
    ensure!(failed == 0, "{failed} of {} invitations refused", guests.len());
    Ok(())
}

/// `lobbies NAME`: the public matches as NAME's Matches tab gets them, one line per match (room,
/// kind, mode, map, state, round) and its players (H: host, the team, the party).
async fn show_lobbies(server: IpAddr, names: &[String]) -> Result<()> {
    let [name] = names else {
        return Err(eyre!("lobbies NAME"));
    };
    let resp = testbot::bot::ApiPlayer::sign_in(server, name, &account_password()?).await?.lobbies().await?;
    for l in &resp.lobbies {
        let players: Vec<String> = l
            .players
            .iter()
            .map(|p| {
                format!(
                    "{}{}{}{}",
                    if p.host { "H:" } else { "" },
                    p.name,
                    if p.team.is_empty() { String::new() } else { format!("/{}", p.team) },
                    if p.party > 0 { format!(" (party {})", p.party) } else { String::new() }
                )
            })
            .collect();
        println!(
            "room {} {} mode {} map {} seats {}/{} open {}s state {:?}{} round {}{}: {}",
            l.room,
            l.kind,
            l.game_mode,
            l.map,
            l.players.len(),
            l.seats,
            l.open_secs,
            l.state,
            if l.under_way { format!(" under way {}s", l.under_way_secs) } else { String::new() },
            l.round,
            if l.waiting > 0 {
                format!(" waiting {} (place {})", l.waiting, l.queue_place)
            } else {
                String::new()
            },
            players.join(", ")
        );
    }
    println!(
        "left out: {} blocked, {} private matches ({} players), {} in parties",
        resp.hidden_blocked, resp.private_matches, resp.private_players, resp.party_players
    );
    Ok(())
}

/// `join ROOM NAME...`: each named player joins the public match ROOM, as the launcher's
/// Matches tab's Join does (signed in to the API only; their games, running, take the host's
/// invitation).
/// `new-match on|off NAME...`: the launcher's New match for these players (their searches find
/// nothing until they host), or taking it back (the gamebox's navigation runs).
async fn new_match_as(server: IpAddr, args: &[String]) -> Result<()> {
    let [on, names @ ..] = args else {
        return Err(eyre!("new-match on|off NAME..."));
    };
    let on = match on.as_str() {
        "on" => true,
        "off" => false,
        _ => return Err(eyre!("new-match on|off NAME...")),
    };
    let password = account_password()?;
    for name in names {
        let p = testbot::bot::ApiPlayer::sign_in(server, name, &password).await?;
        let seconds = p.new_match(on).await.map_err(|e| eyre!("{name}: {}", e.message()))?;
        println!("{name}: new match {} ({seconds} s)", if on { "on" } else { "off" });
    }
    Ok(())
}

/// `calls [rejoin] NAME...`: 0.5.8's calls for the dedicated host's screens as these players'
/// launcher asks them (the gamebox's runs): why their last sign-in was refused or session ended
/// (LastRefusal), their search options, and the seat a lost connection left in a match (Rejoin;
/// `rejoin` first asks for the join back).
async fn calls_as(server: IpAddr, args: &[String]) -> Result<()> {
    let ask = args.first().is_some_and(|a| a == "rejoin");
    let names = if ask { &args[1..] } else { args };
    let password = account_password()?;
    for name in names {
        let p = testbot::bot::ApiPlayer::sign_in(server, name, &password).await?;
        let refusal = p.last_refusal().await.map_err(|e| eyre!("{name}: last refusal: {}", e.message()))?;
        let options = p.search_options().await.map_err(|e| eyre!("{name}: search options: {}", e.message()))?;
        let seat = p.rejoin(ask).await.map_err(|e| eyre!("{name}: rejoin: {}", e.message()))?;
        println!("{name}: refusal {refusal:?}; options {options:?}; seat {seat:?}");
    }
    Ok(())
}

/// `queue ROOM SECS NAME...`: the named players get in line for ROOM, in that order, and keep
/// their places SECS seconds (asking again every 10 s, as a waiting launcher does), then leave
/// the line; each ask's place is said. With `join` at the end of a pass, each joins as soon as
/// the line lets them (JoinRoom), as the launcher does by itself.
async fn queue_as(server: IpAddr, args: &[String]) -> Result<()> {
    let [room, secs, names @ ..] = args else {
        return Err(eyre!("queue ROOM SECS NAME... [join]"));
    };
    let room: u32 = room.parse().map_err(|_| eyre!("queue ROOM SECS NAME...: ROOM is a number"))?;
    let secs: u64 = secs.parse().map_err(|_| eyre!("queue ROOM SECS NAME...: SECS is a number"))?;
    let join = names.last().is_some_and(|n| n == "join");
    let names: Vec<&String> = names.iter().filter(|n| *n != "join").collect();
    let password = account_password()?;
    let mut players = Vec::new();
    for name in &names {
        players.push(((*name).clone(), testbot::bot::ApiPlayer::sign_in(server, name, &password).await?));
    }
    let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut joined: Vec<String> = Vec::new();
    loop {
        for (name, p) in &players {
            if joined.contains(name) {
                continue;
            }
            match p.queue_room(room, true).await {
                Ok(r) => println!("{name} in line for room {room}: status {} place {} of {} {}", r.status, r.place, r.waiting, r.detail),
                Err(e) => println!("{name} in line for room {room}: {}", e.message()),
            }
            if join {
                if let Ok(r) = p.join_room(room).await {
                    if r.status == 0 {
                        println!("{name} let in to room {room}");
                        joined.push(name.clone());
                    }
                }
            }
        }
        if std::time::Instant::now() >= end || joined.len() == players.len() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
    for (name, p) in &players {
        if !joined.contains(name) {
            let _ = p.queue_room(room, false).await;
        }
    }
    Ok(())
}

async fn join_room_as(server: IpAddr, args: &[String]) -> Result<()> {
    let [room, names @ ..] = args else {
        return Err(eyre!("join ROOM NAME..."));
    };
    let room: u32 = room.parse().map_err(|_| eyre!("join ROOM NAME...: ROOM is a number"))?;
    let password = account_password()?;
    let mut failed = 0;
    for name in names {
        let p = testbot::bot::ApiPlayer::sign_in(server, name, &password).await?;
        match p.join_room(room).await {
            Ok(r) => println!("{name} joining room {room}: status {} {}", r.status, r.detail),
            Err(e) => {
                failed += 1;
                println!("{name} joining room {room}: {}", e.message());
            }
        }
    }
    ensure!(failed == 0, "{failed} of {} joins refused", names.len());
    Ok(())
}
