//! Chat for this server's players (docs/chat.md): the network's coordinator runs it and keeps
//! the messages; this server passes its players' messages on, waits on the coordinator for
//! what's for them, and hands each player what they may see.
//!
//! On only when the coordinator says it runs chat (in its pulse answers, with the network's
//! rules); a server on its own or on another network answers `Unimplemented`.

use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use reqwest::Method;
use serde_json::json;
use serde_json::Value;
use server_api::chat::chat_server::Chat;
use server_api::chat::ChatFriend;
use server_api::chat::Conversation;
use server_api::chat::ConversationsRequest;
use server_api::chat::ConversationsResponse;
use server_api::chat::Empty;
use server_api::chat::FriendsResponse;
use server_api::chat::HistoryRequest;
use server_api::chat::HistoryResponse;
use server_api::chat::LobbyEvent;
use server_api::chat::MarkReadRequest;
use server_api::chat::Message;
use server_api::chat::MessageRequest;
use server_api::chat::Room;
use server_api::chat::SendRequest;
use server_api::chat::SendResponse;
use server_api::chat::StatusRequest;
use server_api::chat::StatusResponse;
use server_api::chat::WaitRequest;
use server_api::chat::WaitResponse;
use slog::warn;
use slog::Logger;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use crate::storage::Storage;

/// How long a player's wait for messages is held open.
const WAIT: Duration = Duration::from_secs(25);
/// The messages kept here for players' waits (each is the coordinator's too).
const KEPT: usize = 2000;
/// The most messages in one answer to a player.
const MAX_ANSWER: usize = 200;
/// A new account posts in Global after this long signed in here, or after a match.
const GLOBAL_AFTER: i64 = 30 * 60;
/// The coordinator unheard for this long: rooms read only.
const AWAY_AFTER: u64 = 90;
/// A player's waits held open at once: the launcher's and the overlay's, and one more while a
/// client starts again before its last wait ends. Each holds a call for up to [`WAIT`].
const WAITS_PER_PLAYER: usize = 3;

/// The coordinator runs chat (its last pulse answer said so).
static ON: AtomicBool = AtomicBool::new(false);
/// The newest message id taken from the coordinator.
static LAST: AtomicI64 = AtomicI64::new(-1);
/// Waits held open, by player.
static WAITING: Mutex<std::collections::BTreeMap<u32, usize>> = Mutex::new(std::collections::BTreeMap::new());

/// A wait of a player's held open; let go when it ends, whichever way.
struct Waiting(u32);

impl Waiting {
    /// One more wait for `user`, unless it already has [`WAITS_PER_PLAYER`].
    fn take(user: u32) -> Option<Self> {
        let mut waiting = WAITING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = waiting.entry(user).or_default();
        if *n >= WAITS_PER_PLAYER {
            return None;
        }
        *n += 1;
        Some(Self(user))
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut waiting = WAITING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = waiting.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                waiting.remove(&self.0);
            }
        }
    }
}
static RELAY_STARTED: AtomicBool = AtomicBool::new(false);

fn kept() -> &'static Mutex<VecDeque<Kept>> {
    static KEPT_MESSAGES: std::sync::OnceLock<Mutex<VecDeque<Kept>>> = std::sync::OnceLock::new();
    KEPT_MESSAGES.get_or_init(Mutex::default)
}

fn arrived() -> &'static tokio::sync::Notify {
    static NOTIFY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// A message as the coordinator sends it.
#[derive(Debug, Clone, PartialEq)]
struct Kept {
    id: i64,
    room: Room,
    conv: String,
    at: i64,
    from: String,
    from_name: String,
    server_name: String,
    to: String,
    body: String,
    /// For a deletion: the message it deletes (0: none).
    deletes: i64,
    /// Typed in the game (its overlay); an older coordinator says nothing: the launcher.
    from_game: bool,
    /// The sender wears the tester badge (BP22, from the coordinator's list).
    tester: bool,
}

impl Kept {
    fn from_json(v: &Value) -> Option<Self> {
        let text = |k: &str, max: usize| hooks_text(v[k].as_str().unwrap_or_default(), max);
        let room = match v["room"].as_str()? {
            "global" => Room::Global,
            "direct" => Room::Direct,
            "lobby" => Room::Lobby,
            _ => return None,
        };
        Some(Self {
            id: v["id"].as_i64()?,
            room,
            conv: v["conv"].as_str()?.to_string(),
            at: v["at"].as_i64().unwrap_or_default(),
            from: v["from"].as_str()?.to_string(),
            from_name: text("from_name", 32),
            server_name: text("server_name", 64),
            to: v["to"].as_str().unwrap_or_default().to_string(),
            body: moderation::clean_message(v["body"].as_str().unwrap_or_default())
                .chars()
                .take(moderation::MAX_MESSAGE)
                .collect(),
            deletes: v["deletes"].as_i64().unwrap_or_default(),
            from_game: v["from_game"].as_bool().unwrap_or_default(),
            tester: v["tester"].as_bool().unwrap_or_default(),
        })
    }

    fn to_message(&self, me: &str, my_name: &str) -> Message {
        let mention = format!("@{}", my_name.to_lowercase());
        Message {
            id: self.id,
            room: self.room.into(),
            at: self.at,
            from: self.from.clone(),
            from_name: self.from_name.clone(),
            server_name: self.server_name.clone(),
            to: self.to.clone(),
            body: self.body.clone(),
            mine: self.from == me,
            mentions_me: !my_name.is_empty() && self.from != me && self.body.to_lowercase().contains(&mention),
            deletes: self.deletes,
            from_game: self.from_game,
            tester: self.tester,
        }
    }
}

/// Text from elsewhere, for one line: without control, zero-width or bidi characters, cut short.
fn hooks_text(s: &str, max: usize) -> String {
    moderation::clean(s, max)
}

/// The network's rules from a pulse's `rules`: the coordinator's allow list adds to the names
/// this release allows (`api::ALLOWED_NAMES`), never takes them away.
fn rules_from(chat: &serde_json::Map<String, Value>) -> moderation::Rules {
    let list = |k: &str| -> Vec<String> {
        chat.get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .take(2000)
            .map(str::to_string)
            .collect()
    };
    let (allow, extra) = (list("allow"), list("extra"));
    let invites = chat.get("discord_invites").and_then(Value::as_bool).unwrap_or(true);
    let allowed = crate::api::ALLOWED_NAMES.iter().copied().chain(allow.iter().map(String::as_str));
    moderation::Rules::new(allowed, extra.iter().map(String::as_str), invites)
}

/// Takes a pulse's answer: the network's rules, which then apply to names (and messages) here
/// too, and whether its coordinator runs chat.
pub fn from_pulse(answer: &Value, logger: &Logger) {
    let Some(chat) = answer["rules"].as_object() else {
        ON.store(false, Ordering::Relaxed);
        return;
    };
    crate::api::set_rules(rules_from(chat));
    let on = answer["chat"].as_bool().unwrap_or_default();
    if ON.swap(on, Ordering::Relaxed) != on {
        slog::info!(logger, "Chat: {} (the network's coordinator runs it)", if on { "on" } else { "off" });
    }
}

/// Starts waiting on the coordinator for messages (once): from the newest it has on.
pub fn start_relay(logger: Logger) {
    if RELAY_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        let mut failures = 0u32;
        loop {
            if !ON.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            }
            let after = LAST.load(Ordering::Relaxed);
            match crate::federation::chat_call(Method::GET, &format!("/v1/chat/wait?after={after}"), None).await {
                Ok(answer) => {
                    failures = 0;
                    take(&answer);
                }
                Err(e) => {
                    failures += 1;
                    if failures == 1 || failures % 30 == 0 {
                        warn!(logger, "Chat: waiting on the coordinator failed (trying again): {e}");
                    }
                    tokio::time::sleep(Duration::from_secs(u64::from(failures.min(6)) * 5)).await;
                }
            }
        }
    });
}

/// The coordinator run the cursor's from (its answers' `epoch`; 0 before the first).
static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Keeps a wait's answer's messages and wakes the players waiting.
fn take(answer: &Value) {
    // Another run of the coordinator, maybe restored from a snapshot older than our cursor (it
    // numbers new messages from its own newest on, `since`): back to that, this answer left
    // (asked for again from there). After a plain restart the cursor isn't past it: no change.
    if let (Some(epoch), Some(since)) = (answer["epoch"].as_u64(), answer["since"].as_i64()) {
        let was = EPOCH.swap(epoch, Ordering::Relaxed);
        if was != 0 && was != epoch && LAST.load(Ordering::Relaxed) > since {
            LAST.store(since, Ordering::Relaxed);
            return;
        }
    }
    let messages: Vec<Kept> = answer["messages"].as_array().into_iter().flatten().filter_map(Kept::from_json).collect();
    if let Some(last) = answer["last"].as_i64() {
        LAST.fetch_max(last, Ordering::Relaxed);
    }
    if messages.is_empty() {
        return;
    }
    let mut all = kept().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for m in messages {
        // A deletion: the message goes, and the deletion is kept for players who have it.
        if m.deletes != 0 {
            all.retain(|k| k.id != m.deletes);
        }
        if all.back().is_none_or(|b| b.id < m.id) {
            all.push_back(m);
        }
    }
    while all.len() > KEPT {
        all.pop_front();
    }
    drop(all);
    arrived().notify_waiters();
}

/// How often the lobbies' members are looked at, for who joined and left.
const LOBBY_LOOK_EVERY: Duration = Duration::from_secs(2);
/// The joins and leaves kept, of all lobbies here together.
const LOBBY_EVENTS_KEPT: usize = 1000;

/// Who joined or left a lobby (or match) here, for its players' waits: in memory, for the
/// lobby's life only (dropped when it ends), never stored or sent to the coordinator.
#[derive(Debug, Clone, PartialEq)]
struct Joined {
    id: u64,
    at: i64,
    lobby: u32,
    user: u32,
    name: String,
    identity: String,
    joined: bool,
}

/// The lobbies' members as last seen, and what changed.
#[derive(Default)]
struct Lobbies {
    /// Each live lobby's members: account, and (name, identity).
    members: std::collections::BTreeMap<u32, std::collections::BTreeMap<u32, (String, String)>>,
    events: VecDeque<Joined>,
    /// The next event's id: from the time this server started (in milliseconds), so a client's
    /// cursor from before a restart is below the new ones.
    next: u64,
    looked: bool,
}

impl Lobbies {
    /// Takes the lobbies' members now (lobby, account, name, identity): who joined or left since
    /// the last look. None the first time (who's there already didn't just join); a lobby new
    /// since, its members all joined; a lobby gone, its events go with it. Says whether any came.
    fn look(&mut self, now: i64, members: Vec<(u32, u32, String, String)>) -> bool {
        let mut seen: std::collections::BTreeMap<u32, std::collections::BTreeMap<u32, (String, String)>> = std::collections::BTreeMap::new();
        for (lobby, user, name, identity) in members {
            seen.entry(lobby).or_default().insert(user, (name, identity));
        }
        let old = std::mem::replace(&mut self.members, seen);
        if !std::mem::replace(&mut self.looked, true) {
            if self.next == 0 {
                self.next = u64::try_from(now).unwrap_or_default() * 1000;
            }
            return false;
        }
        let before = self.events.len();
        let mut add = |lobby: u32, user: u32, (name, identity): &(String, String), joined: bool, events: &mut VecDeque<Joined>| {
            self.next += 1;
            events.push_back(Joined {
                id: self.next,
                at: now,
                lobby,
                user,
                name: hooks_text(name, 32),
                identity: identity.clone(),
                joined,
            });
        };
        for (lobby, now_in) in &self.members {
            let was_in = old.get(lobby);
            for (user, who) in now_in {
                if was_in.is_none_or(|w| !w.contains_key(user)) {
                    add(*lobby, *user, who, true, &mut self.events);
                }
            }
            for (user, who) in was_in.into_iter().flatten() {
                if !now_in.contains_key(user) {
                    add(*lobby, *user, who, false, &mut self.events);
                }
            }
        }
        let added = self.events.len() > before;
        let live = &self.members;
        self.events.retain(|e| live.contains_key(&e.lobby));
        while self.events.len() > LOBBY_EVENTS_KEPT {
            self.events.pop_front();
        }
        added
    }

    /// `lobby`'s joins and leaves after `after`, for a player (`user`) who doesn't see `blocked`.
    fn for_player(&self, lobby: Option<u32>, after: u64, user: u32, blocked: &[String]) -> Vec<LobbyEvent> {
        let Some(lobby) = lobby else { return Vec::new() };
        self.events
            .iter()
            .filter(|e| e.lobby == lobby && e.id > after && (e.identity.is_empty() || !blocked.contains(&e.identity)))
            .map(|e| LobbyEvent {
                id: e.id,
                at: e.at,
                lobby: e.lobby,
                name: e.name.clone(),
                identity: e.identity.clone(),
                joined: e.joined,
                mine: e.user == user,
            })
            .collect()
    }
}

fn lobbies() -> &'static Mutex<Lobbies> {
    static LOBBIES: std::sync::OnceLock<Mutex<Lobbies>> = std::sync::OnceLock::new();
    LOBBIES.get_or_init(Mutex::default)
}

static LOBBY_WATCH_STARTED: AtomicBool = AtomicBool::new(false);

/// Starts looking at the lobbies' members (once), while chat is on, for who joins and leaves.
pub fn start_lobby_watch(storage: Arc<Storage>, logger: Logger) {
    if LOBBY_WATCH_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        let mut failed = false;
        loop {
            tokio::time::sleep(LOBBY_LOOK_EVERY).await;
            if !ON.load(Ordering::Relaxed) {
                // Off: the next look starts afresh, not with everyone joining.
                *lobbies().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Lobbies::default();
                continue;
            }
            match storage.lobby_members().await {
                Ok(members) => {
                    failed = false;
                    let came = lobbies().lock().unwrap_or_else(std::sync::PoisonError::into_inner).look(identity::now(), members);
                    if came {
                        arrived().notify_waiters();
                    }
                }
                Err(e) => {
                    if !std::mem::replace(&mut failed, true) {
                        warn!(logger, "Chat: the lobbies' members couldn't be read: {e}");
                    }
                }
            }
        }
    });
}

/// What a player is, as chat sees them.
struct Caller {
    user: u32,
    me: String,
    name: String,
    lobby: Option<u32>,
}

pub struct MyChat {
    pub logger: Logger,
    pub storage: Arc<Storage>,
}

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

impl MyChat {
    /// The caller, if chat is open to them (on here, their account linked to an identity).
    async fn caller<T>(&self, request: &Request<T>) -> Result<Caller, Status> {
        if !ON.load(Ordering::Relaxed) {
            return Err(Status::unimplemented("no chat on this server's network"));
        }
        let user = request
            .metadata()
            .get("user_id")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| Status::unauthenticated("Not signed in"))?;
        let me = self
            .storage
            .global_id_of(user)
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::failed_precondition("Chat needs your account linked to your identity: set it up again in the launcher."))?;
        // The storage's synchronous calls run their own runtime: not on this one's threads.
        let storage = Arc::clone(&self.storage);
        let name = tokio::task::spawn_blocking(move || storage.find_username_by_user_id(user).ok().flatten().unwrap_or_default())
            .await
            .map_err(internal)?;
        let lobby = self.storage.current_room(user).await.map_err(internal)?;
        Ok(Caller { user, me, name, lobby })
    }

    /// Whether `c` may post in Global: 30 minutes signed in here, or a match played. Not when
    /// their record can't be read (`None` is only for a record that says so).
    async fn global_wait(&self, c: &Caller) -> Option<String> {
        let (storage, user) = (Arc::clone(&self.storage), c.user);
        let record = match tokio::task::spawn_blocking(move || storage.player_records(Some(&[user]))).await {
            Ok(Ok(mut records)) => records.pop(),
            Ok(Err(e)) => {
                warn!(self.logger, "Chat: player {user}'s record couldn't be read: {e}");
                None
            }
            Err(e) => {
                warn!(self.logger, "Chat: player {user}'s record couldn't be read: {e}");
                None
            }
        };
        let Some(record) = record else {
            return Some("Global can't check your account right now; try again in a minute.".into());
        };
        if record.play_seconds >= GLOBAL_AFTER || record.matches > 0 {
            return None;
        }
        let left = (GLOBAL_AFTER - record.play_seconds + 59) / 60;
        Some(format!("New accounts can post in Global after 30 minutes signed in, or a match: {left} more minutes."))
    }

    /// The conversation a room means for `c`.
    fn conv(c: &Caller, room: Room, with: &str) -> Result<String, Status> {
        match room {
            Room::Global => Ok("global".into()),
            Room::Direct if identity::is_global_id(with) && with != c.me => Ok(direct_conv(&c.me, with)),
            Room::Direct => Err(Status::invalid_argument("a direct conversation needs a friend's identity")),
            Room::Lobby => c
                .lobby
                .map(|session| format!("lobby:{}:{session}", crate::federation::server_id()))
                .ok_or_else(|| Status::failed_precondition("You're not in a lobby or match.")),
        }
    }
}

/// The direct conversation between two identities, as the coordinator names it.
fn direct_conv(a: &str, b: &str) -> String {
    if a < b {
        format!("direct:{a}|{b}")
    } else {
        format!("direct:{b}|{a}")
    }
}

/// Whether `c` may see `m`, given who they've blocked or been blocked by.
fn visible(c: &Caller, m: &Kept, blocked: &[String]) -> bool {
    if blocked.contains(&m.from) {
        return false;
    }
    match m.room {
        Room::Global => true,
        Room::Direct => m.from == c.me || m.to == c.me,
        Room::Lobby => c.lobby.is_some_and(|s| m.conv == format!("lobby:{}:{s}", crate::federation::server_id())),
    }
}

#[tonic::async_trait]
impl Chat for MyChat {
    async fn status(&self, request: Request<StatusRequest>) -> Result<Response<StatusResponse>, Status> {
        if !ON.load(Ordering::Relaxed) {
            return Ok(Response::new(StatusResponse {
                available: false,
                why_not: "This server's network has no chat.".into(),
                ..StatusResponse::default()
            }));
        }
        let c = match self.caller(&request).await {
            Ok(c) => c,
            Err(e) if e.code() == tonic::Code::FailedPrecondition => {
                return Ok(Response::new(StatusResponse {
                    available: false,
                    why_not: e.message().to_string(),
                    ..StatusResponse::default()
                }))
            }
            Err(e) => return Err(e),
        };
        let global_wait = self.global_wait(&c).await;
        let sessions = self.storage.live_sessions_async().await.unwrap_or_default();
        let in_match = crate::community_api::activity_of(&c.name, &sessions).is_some_and(|a| a.room == "match");
        let away = crate::federation::coordinator_seen_ago().is_none_or(|s| s > AWAY_AFTER);
        Ok(Response::new(StatusResponse {
            available: true,
            why_not: String::new(),
            read_only: away,
            may_post_global: global_wait.is_none(),
            global_wait: global_wait.unwrap_or_default(),
            lobby: c.lobby.unwrap_or(0),
            me: c.me,
            in_match,
        }))
    }

    async fn send(&self, request: Request<SendRequest>) -> Result<Response<SendResponse>, Status> {
        let c = self.caller(&request).await?;
        if !crate::rate_limit::game_requests().check(c.user) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let r = request.into_inner();
        let room = Room::try_from(r.room).map_err(|_| Status::invalid_argument("not a room"))?;
        let refused = |code: &str, says: String| {
            Ok(Response::new(SendResponse {
                message: None,
                refused: code.into(),
                says,
            }))
        };
        if room == Room::Global {
            if let Some(wait) = self.global_wait(&c).await {
                return refused("global_wait", wait);
            }
        }
        // Here first, for a quick answer; the coordinator decides.
        if let Err(why) = crate::api::rules().check_message(&r.text) {
            return refused("rules", why.says().into());
        }
        let mut body = json!({ "from": c.me, "text": r.text });
        // Typed in the game: said only when so, for an older coordinator's sake.
        if r.from_game {
            body["from_game"] = true.into();
        }
        match room {
            Room::Global => body["room"] = "global".into(),
            Room::Direct => {
                if !identity::is_global_id(&r.to) {
                    return Err(Status::invalid_argument("a direct message needs a friend's identity"));
                }
                body["room"] = "direct".into();
                body["to"] = r.to.into();
            }
            Room::Lobby => {
                let Some(session) = c.lobby else {
                    return refused("no_lobby", "You're not in a lobby or match.".into());
                };
                body["room"] = "lobby".into();
                body["session"] = session.into();
            }
        }
        let answer = crate::federation::chat_call(Method::POST, "/v1/chat/send", Some(&body)).await.map_err(|e| {
            warn!(self.logger, "Chat: a message from {} couldn't reach the coordinator: {e}", c.user);
            Status::unavailable("Chat can't reach the network right now; try again in a minute.")
        })?;
        if let Some(code) = answer["refused"].as_str() {
            return refused(code, hooks_text(answer["says"].as_str().unwrap_or_default(), 200));
        }
        let message = Kept::from_json(&answer["message"]).ok_or_else(|| Status::internal("no message in the answer"))?;
        Ok(Response::new(SendResponse {
            message: Some(message.to_message(&c.me, &c.name)),
            refused: String::new(),
            says: String::new(),
        }))
    }

    async fn wait(&self, request: Request<WaitRequest>) -> Result<Response<WaitResponse>, Status> {
        let mut c = self.caller(&request).await?;
        if !crate::rate_limit::polls().check(c.user) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let Some(_waiting) = Waiting::take(c.user) else {
            return Err(Status::resource_exhausted("Too many waits for messages at once; slow down"));
        };
        let r = request.into_inner();
        let after = r.after;
        // Who joins and leaves the lobby, for a client that asks (an older one doesn't).
        let (events_wanted, after_event) = (r.events, r.after_event);
        let hold = match r.wait_seconds {
            0 => WAIT,
            s => Duration::from_secs(u64::from(s)).min(WAIT),
        };
        let blocked = self.storage.blocked_global_ids(c.user).await.map_err(internal)?;
        let deadline = tokio::time::Instant::now() + hold;
        let mut woken = false;
        loop {
            let notified = arrived().notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // Woken by new messages: the lobby the player is in now, not when the wait began
            // (R4: one who left kept getting its messages for the rest of the wait).
            if woken {
                c.lobby = self.storage.current_room(c.user).await.map_err(internal)?;
            }
            woken = true;
            let (messages, newest) = {
                let all = kept().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let newest = all.back().map_or(after, |m| m.id.max(after));
                let fits: Vec<&Kept> = all.iter().filter(|m| m.id > after && visible(&c, m, &blocked)).collect();
                // A client just started (nothing taken yet) gets the newest of what's kept, in one
                // answer, which it takes as already seen; one catching up after a break, the
                // oldest it missed first.
                let fits = if after <= 0 {
                    &fits[fits.len().saturating_sub(MAX_ANSWER)..]
                } else {
                    &fits[..fits.len().min(MAX_ANSWER)]
                };
                let mine: Vec<Message> = fits.iter().map(|m| m.to_message(&c.me, &c.name)).collect();
                (mine, newest)
            };
            let events = if events_wanted {
                lobbies()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .for_player(c.lobby, after_event, c.user, &blocked)
            } else {
                Vec::new()
            };
            let last_event = events.last().map_or(after_event, |e| e.id);
            if !messages.is_empty() || !events.is_empty() {
                let last = messages.last().map_or(newest, |m| m.id);
                return Ok(Response::new(WaitResponse {
                    messages,
                    last,
                    events,
                    last_event,
                }));
            }
            // Nothing for this player in what came: past it all next time.
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(Response::new(WaitResponse {
                    messages: vec![],
                    last: newest,
                    events: vec![],
                    last_event,
                }));
            }
        }
    }

    async fn history(&self, request: Request<HistoryRequest>) -> Result<Response<HistoryResponse>, Status> {
        let c = self.caller(&request).await?;
        if !crate::rate_limit::polls().check(c.user) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let r = request.into_inner();
        let room = Room::try_from(r.room).map_err(|_| Status::invalid_argument("not a room"))?;
        let conv = Self::conv(&c, room, &r.with)?;
        let path = format!(
            "/v1/chat/history?for={}&conv={}&before={}&limit={}",
            crate::federation::query_value(&c.me),
            crate::federation::query_value(&conv),
            r.before.max(0),
            r.limit.clamp(1, 100)
        );
        let answer = crate::federation::chat_call(Method::GET, &path, None)
            .await
            .map_err(|e| Status::unavailable(e.to_string()))?;
        let blocked = self.storage.blocked_global_ids(c.user).await.map_err(internal)?;
        let messages = answer["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Kept::from_json)
            .filter(|m| !blocked.contains(&m.from))
            .map(|m| m.to_message(&c.me, &c.name))
            .collect();
        Ok(Response::new(HistoryResponse { messages }))
    }

    async fn conversations(&self, request: Request<ConversationsRequest>) -> Result<Response<ConversationsResponse>, Status> {
        let c = self.caller(&request).await?;
        if !crate::rate_limit::polls().check(c.user) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let path = format!("/v1/chat/conversations?for={}", crate::federation::query_value(&c.me));
        let answer = crate::federation::chat_call(Method::GET, &path, None)
            .await
            .map_err(|e| Status::unavailable(e.to_string()))?;
        // Those the player blocked here, as their messages are left out of waits and history.
        let blocked = self.storage.blocked_global_ids(c.user).await.map_err(internal)?;
        let conversations = answer["conversations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["with"].as_str().is_none_or(|with| !blocked.iter().any(|b| b == with)))
            .filter_map(|v| {
                Some(Conversation {
                    with: v["with"].as_str()?.to_string(),
                    with_name: hooks_text(v["with_name"].as_str().unwrap_or_default(), 32),
                    last: v["last"].as_i64().unwrap_or_default(),
                    at: v["at"].as_i64().unwrap_or_default(),
                    unread: u32::try_from(v["unread"].as_i64().unwrap_or_default().clamp(0, 9999)).unwrap_or_default(),
                })
            })
            .collect();
        Ok(Response::new(ConversationsResponse { conversations }))
    }

    async fn mark_read(&self, request: Request<MarkReadRequest>) -> Result<Response<Empty>, Status> {
        let c = self.caller(&request).await?;
        let r = request.into_inner();
        let room = Room::try_from(r.room).map_err(|_| Status::invalid_argument("not a room"))?;
        let conv = Self::conv(&c, room, &r.with)?;
        crate::federation::chat_call(Method::POST, "/v1/chat/read", Some(&json!({ "for": c.me, "conv": conv, "up_to": r.up_to })))
            .await
            .map_err(|e| Status::unavailable(e.to_string()))?;
        Ok(Response::new(Empty {}))
    }

    async fn delete(&self, request: Request<MessageRequest>) -> Result<Response<Empty>, Status> {
        let c = self.caller(&request).await?;
        let r = request.into_inner();
        crate::federation::chat_call(Method::POST, "/v1/chat/delete", Some(&json!({ "for": c.me, "id": r.id })))
            .await
            .map_err(|e| Status::not_found(e.to_string()))?;
        // Gone here too, for waits to come.
        kept().lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|m| m.id != r.id);
        Ok(Response::new(Empty {}))
    }

    async fn friends(&self, request: Request<Empty>) -> Result<Response<FriendsResponse>, Status> {
        let c = self.caller(&request).await?;
        let friends = self
            .storage
            .friends_of(c.user)
            .await
            .map_err(internal)?
            .into_iter()
            .filter_map(|p| {
                Some(ChatFriend {
                    identity: p.global_id?,
                    name: p.username,
                    online: p.is_online,
                })
            })
            .collect();
        Ok(Response::new(FriendsResponse { friends }))
    }

    async fn report(&self, request: Request<MessageRequest>) -> Result<Response<Empty>, Status> {
        let c = self.caller(&request).await?;
        if !crate::rate_limit::game_requests().check(c.user) {
            return Err(Status::resource_exhausted("Too many requests; slow down"));
        }
        let r = request.into_inner();
        crate::federation::chat_call(Method::POST, "/v1/chat/report", Some(&json!({ "for": c.me, "id": r.id, "why": hooks_text(&r.why, 300) })))
            .await
            .map_err(|e| Status::not_found(e.to_string()))?;
        Ok(Response::new(Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A coordinator restored from an older snapshot (a new epoch, its newest message below
    /// our cursor): the cursor goes back to it; after a plain restart it stays.
    #[test]
    fn a_restored_coordinator_takes_the_cursor_back() {
        let answer = |epoch: u64, since: i64, last: i64| serde_json::json!({ "messages": [], "last": last, "epoch": epoch, "since": since });
        take(&answer(11, 0, 100));
        assert_eq!(LAST.load(Ordering::Relaxed), 100);
        // Restarted, not restored: its newest was 100 when it began.
        take(&answer(13, 100, 120));
        assert_eq!(LAST.load(Ordering::Relaxed), 120);
        // Restored from a snapshot whose newest was 90: back to 90, that answer left.
        take(&answer(15, 90, 130));
        assert_eq!(LAST.load(Ordering::Relaxed), 90);
        take(&answer(15, 90, 95));
        assert_eq!(LAST.load(Ordering::Relaxed), 95);
    }

    #[test]
    fn a_player_holds_only_a_few_waits_at_once() {
        let user = 4_000_000_001;
        let held: Vec<Waiting> = (0..WAITS_PER_PLAYER).map(|_| Waiting::take(user).expect("within the limit")).collect();
        assert!(Waiting::take(user).is_none(), "one over");
        assert!(Waiting::take(user + 1).is_some(), "another player's own");
        drop(held);
        assert!(Waiting::take(user).is_some(), "let go when they end");
        assert!(!WAITING.lock().unwrap().contains_key(&user), "nothing kept for a player with none");
    }

    #[test]
    fn the_coordinators_rules_keep_the_names_this_release_allows() {
        let without = moderation::Rules::new([], [], true);
        let rules = rules_from(json!({ "allow": ["Someone_ok"], "extra": [], "discord_invites": true }).as_object().unwrap());
        for name in crate::api::ALLOWED_NAMES {
            assert_eq!(rules.check_name(name), Ok(()), "{name}");
            // (The test is only worth it while the word list would refuse it on its own.)
            assert!(without.check_name(name).is_err(), "{name} isn't refused by the list any more");
        }
    }

    fn kept_message(id: i64, room: &str, conv: &str, from: &str, to: &str) -> Value {
        json!({ "id": id, "room": room, "conv": conv, "at": 1, "from": from, "from_name": "Kiwi\u{202e}", "server_name": "EU", "to": to, "body": "hi @Tank" })
    }

    #[test]
    fn a_player_sees_only_what_is_theirs() {
        let me = Caller {
            user: 1,
            me: "me".into(),
            name: "Tank".into(),
            lobby: Some(7),
        };
        let lobby = format!("lobby:{}:7", crate::federation::server_id());
        let other_lobby = format!("lobby:{}:8", crate::federation::server_id());
        let see = |v: Value, blocked: &[String]| visible(&me, &Kept::from_json(&v).unwrap(), blocked);
        assert!(see(kept_message(1, "global", "global", "kiwi", ""), &[]));
        assert!(!see(kept_message(1, "global", "global", "kiwi", ""), &["kiwi".into()]), "blocked");
        assert!(see(kept_message(2, "direct", "direct:kiwi|me", "kiwi", "me"), &[]));
        assert!(!see(kept_message(3, "direct", "direct:a|b", "a", "b"), &[]), "someone else's");
        assert!(see(kept_message(4, "lobby", &lobby, "kiwi", ""), &[]));
        assert!(!see(kept_message(5, "lobby", &other_lobby, "kiwi", ""), &[]), "another lobby");
        let m = Kept::from_json(&kept_message(6, "global", "global", "kiwi", "")).unwrap();
        assert_eq!(m.from_name, "Kiwi", "no control characters");
        let shown = m.to_message("me", "Tank");
        assert!(shown.mentions_me && !shown.mine);
        assert!(Kept::from_json(&json!({ "id": 1, "room": "elsewhere", "conv": "x", "from": "y" })).is_none());
    }

    #[test]
    fn a_message_typed_in_the_game_says_so_and_an_older_coordinators_doesnt() {
        let lobby = format!("lobby:{}:7", crate::federation::server_id());
        let mut v = kept_message(1, "lobby", &lobby, "kiwi", "");
        let m = Kept::from_json(&v).unwrap();
        assert!(!m.from_game, "an older coordinator's: from the launcher");
        assert!(!m.to_message("me", "Tank").from_game);
        v["from_game"] = true.into();
        let m = Kept::from_json(&v).unwrap();
        assert!(m.from_game);
        assert!(m.to_message("me", "Tank").from_game, "passed on to the player");
    }

    fn member(lobby: u32, user: u32, name: &str) -> (u32, u32, String, String) {
        (lobby, user, name.into(), format!("id-{name}"))
    }

    #[test]
    fn joins_and_leaves_come_from_the_lobbies_members() {
        let mut l = Lobbies::default();
        // The first look: who's there already didn't just join.
        assert!(!l.look(1000, vec![member(7, 1, "Tank"), member(7, 2, "Kiwi")]));
        assert!(l.events.is_empty());
        // Orrin joins 7; Kiwi leaves it.
        assert!(l.look(1002, vec![member(7, 1, "Tank"), member(7, 3, "Orrin")]));
        let seen = l.for_player(Some(7), 0, 1, &[]);
        let said: Vec<(&str, bool)> = seen.iter().map(|e| (e.name.as_str(), e.joined)).collect();
        assert_eq!(said, vec![("Orrin", true), ("Kiwi", false)]);
        assert!(seen.iter().all(|e| e.lobby == 7 && e.at == 1002 && !e.mine));
        // Nothing new: none, and nothing again after the last one taken.
        assert!(!l.look(1004, vec![member(7, 1, "Tank"), member(7, 3, "Orrin")]));
        assert!(l.for_player(Some(7), seen[1].id, 1, &[]).is_empty());
        // A new lobby: its members joined; the player's own join is theirs (`mine`).
        assert!(l.look(1006, vec![member(7, 1, "Tank"), member(7, 3, "Orrin"), member(8, 4, "Pell")]));
        let eight = l.for_player(Some(8), 0, 4, &[]);
        assert_eq!(eight.len(), 1);
        assert!(eight[0].joined && eight[0].mine);
        // Only the player's own lobby's, never another's, and none without a lobby.
        assert!(l.for_player(Some(7), 0, 1, &[]).iter().all(|e| e.lobby == 7));
        assert!(l.for_player(None, 0, 1, &[]).is_empty());
        // Someone the player blocked: left out.
        assert_eq!(l.for_player(Some(7), 0, 1, &["id-Orrin".into()]).len(), 1);
        // Lobby 7 ends: its joins and leaves go with it, kept for no longer than the lobby.
        assert!(!l.look(1008, vec![member(8, 4, "Pell")]));
        assert!(l.for_player(Some(7), 0, 1, &[]).is_empty());
        assert_eq!(l.for_player(Some(8), 0, 4, &[]).len(), 1);
    }

    #[test]
    fn event_ids_follow_on_after_a_restart() {
        let mut before = Lobbies::default();
        before.look(1000, vec![]);
        before.look(1001, vec![member(7, 1, "Tank")]);
        let last = before.events.back().unwrap().id;
        let mut after = Lobbies::default();
        after.look(1100, vec![]);
        after.look(1101, vec![member(7, 2, "Kiwi")]);
        assert!(after.events.back().unwrap().id > last, "a client's cursor from before is below the new ones");
    }
}
