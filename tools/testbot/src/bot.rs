//! A test player: logs in like the game (auth server, ticket, secure server)
//! and like its DLL (gRPC API), and makes the session and invite calls the
//! game makes.

use std::net::IpAddr;
use std::net::SocketAddr;
use std::time::Duration;

use eyre::bail;
use eyre::eyre;
use eyre::Result;
use md5::Digest;
use md5::Md5;
use quazal::prudp::packet::crypt_key;
use quazal::rmc::basic::FromStream;
use quazal::rmc::basic::ReadStream;
use quazal::rmc::basic::ToStream;
use quazal::rmc::types::Any;
use quazal::rmc::types::Property;
use quazal::rmc::types::PropertyVariant;
use quazal::rmc::types::QList;
use quazal::rmc::types::StationURL;
pub use quazal::rmc::types::Variant;
use sc_bl_protocols::authentication_foundation::ticket_granting_protocol as tg;
use sc_bl_protocols::game_session_service::game_session_protocol as gs;
use sc_bl_protocols::game_session_service::types::GameSession;
use sc_bl_protocols::game_session_service::types::GameSessionKey;
use sc_bl_protocols::game_session_service::types::GameSessionSearchWithParticipantsResult;
use sc_bl_protocols::player_stats_service::player_stats_protocol as ps;
use sc_bl_protocols::ubi_authentication::types::UbiAuthenticationLoginCustomData;
use server_api::friends::friends_client::FriendsClient;
use server_api::misc::misc_client::MiscClient;
use server_api::users::users_client::UsersClient;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;

use crate::conn::Conn;

/// Default ports of a 5th Echelon server.
/// What bots sign in to the API as: this release's game client (the DLL) and launcher.
pub const GAME_CLIENT: &str = concat!("game/", env!("FE_RELEASE"));
pub const LAUNCHER_CLIENT: &str = concat!("launcher/", env!("FE_RELEASE"));

pub const AUTH_PORT: u16 = 21126;
pub const API_PORT: u16 = 50051;

/// Where the server is, and on which ports: the defaults, or what its
/// `/api/info` reports (a server behind a reverse proxy).
#[derive(Debug, Clone)]
pub struct Target {
    /// The name the API is reached by (a proxy routes by it).
    pub host: String,
    pub api: u16,
    pub auth: u16,
    pub nat: u16,
    /// The API's HTTPS port, when the server offers it (by name): used then, as the
    /// launcher does (a server that takes passwords only over HTTPS).
    pub api_tls: Option<u16>,
    /// The server makes new accounts only with a player identity: each bot gets one.
    pub identity_required: bool,
}

/// Where each server's services are, when they aren't on the default ports
/// (`--info`: a server behind a reverse proxy).
static TARGETS: std::sync::Mutex<Vec<(IpAddr, Target)>> = std::sync::Mutex::new(Vec::new());

pub fn set_target(server: IpAddr, target: Target) {
    let mut targets = TARGETS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    targets.retain(|(ip, _)| *ip != server);
    targets.push((server, target));
}

pub fn target(server: IpAddr) -> Target {
    let targets = TARGETS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    targets.iter().find(|(ip, _)| *ip == server).map(|(_, t)| t.clone()).unwrap_or_else(|| Target {
        host: server.to_string(),
        api: API_PORT,
        auth: AUTH_PORT,
        nat: nat_proto::DEFAULT_PORT,
        api_tls: None,
        identity_required: false,
    })
}

fn api_url(server: IpAddr) -> String {
    let t = target(server);
    match t.api_tls {
        Some(port) => format!("https://{}:{port}", t.host),
        None => format!("http://{}:{}", t.host, t.api),
    }
}

/// The API's endpoint for `server`: over HTTPS (the usual root certificates) when it offers
/// it, as the launcher reaches it.
pub fn api_endpoint(server: IpAddr) -> std::result::Result<tonic::transport::Endpoint, String> {
    let url = api_url(server);
    let endpoint = Channel::from_shared(url.clone()).map_err(|e| e.to_string())?;
    if url.starts_with("https://") {
        endpoint.tls_config(tonic::transport::ClientTlsConfig::new().with_webpki_roots()).map_err(|e| e.to_string())
    } else {
        Ok(endpoint)
    }
}
/// The secure server's principal id (tickets are issued for it).
const SERVER_PID: u32 = 0x1000;
/// Notification protocol and its one method (server -> client).
const NOTIFICATION_PROTOCOL: u16 = 14;
const PROCESS_NOTIFICATION_EVENT: u32 = 1;

/// Session attribute sets the game uses (see game_session.rs tests):
/// a party lobby ("anteroom") and a private match room.
pub const LOBBY: &str = "113 => 1;103 => 0;3 => 8;4 => 0";
pub const PRIVATE_MATCH: &str = "113 => 0;3 => 0;4 => 8;102 => 7";
/// The session type the game's friend searches use.
pub const SESSION_TYPE: u32 = 1;

pub struct Bot {
    pub name: String,
    /// The account id (as the API names players, e.g. in `JoinNow`).
    pub id: String,
    pub pid: u32,
    /// The NAT helper ticket from signing in.
    pub nat_ticket: nat_proto::Ticket,
    /// The relay pass from signing in (a network's matchmaking server's; empty elsewhere).
    pub relay_pass: Vec<u8>,
    token: String,
    api: Channel,
    secure: Conn,
}

fn decode<T: FromStream>(data: &[u8]) -> Result<T> {
    ReadStream::from_bytes(data).read().map_err(|e| eyre!("decoding answer: {e:?}"))
}

/// The key a ticket is encrypted with for principal `pid` (Quazal's
/// Kerberos: MD5 of the password, repeated 65000 + pid % 1024 times).
fn ticket_key(pid: u32, password: &str) -> Vec<u8> {
    let mut key = password.as_bytes().to_vec();
    for _ in 0..(65000 + pid % 1024) {
        key = Md5::digest(&key).to_vec();
    }
    key
}

/// Signs in to `name` with its identity key (signed for `host`), optionally
/// setting a new password; an empty `name` is whichever account the identity
/// has there. Answers the account's name.
pub async fn key_login(server: IpAddr, identity: &identity::Identity, host: &str, name: &str, time: i64, new_password: &str) -> std::result::Result<String, tonic::Status> {
    let channel = api_endpoint(server)
        .map_err(tonic::Status::internal)?
        .connect()
        .await
        .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    let answer = UsersClient::new(channel)
        .key_login(server_api::users::KeyLoginRequest {
            username: name.into(),
            global_id: identity.global_id(),
            time,
            signature: identity.sign_login(host, name, time, new_password),
            new_password: new_password.into(),
            host: host.into(),
            client: LAUNCHER_CLIENT.into(),
            build: String::new(),
            hardware: Vec::new(),
            vm: String::new(),
        })
        .await?;
    Ok(answer.into_inner().user.map(|u| u.username).unwrap_or_default())
}

/// The launcher's password sign-in, as if through a reverse proxy on the
/// server's machine that names `client` in `X-Forwarded-For` (believed only
/// from loopback, so only against a server on this machine).
pub async fn login_as_client(server: IpAddr, name: &str, password: &str, client: &str) -> std::result::Result<server_api::users::LoginResponse, tonic::Status> {
    let channel = api_endpoint(server)
        .map_err(tonic::Status::internal)?
        .connect()
        .await
        .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    let mut request = tonic::Request::new(server_api::users::LoginRequest {
        username: name.into(),
        password: password.into(),
        client: LAUNCHER_CLIENT.into(),
        build: String::new(),
        hardware: Vec::new(),
        vm: String::new(),
        nat_key: vec![],
        graphics: String::new(),
        files: Vec::new(),
        other_files: Vec::new(),
        relay_pings: Vec::new(),
        nat_off: false,
    });
    request
        .metadata_mut()
        .insert("x-forwarded-for", MetadataValue::try_from(client).map_err(|e| tonic::Status::internal(e.to_string()))?);
    Ok(UsersClient::new(channel).login(request).await?.into_inner())
}

/// The game's API sign-in from a PC with these hardware ids (F10): the server's answer, or
/// its refusal (a banned PC is refused once the coordinator has banned it).
pub async fn api_sign_in_on_pc(
    server: IpAddr,
    name: &str,
    password: &str,
    hardware: Vec<server_api::users::HardwareId>,
) -> std::result::Result<server_api::users::LoginResponse, tonic::Status> {
    let channel = api_endpoint(server)
        .map_err(tonic::Status::internal)?
        .connect()
        .await
        .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    Ok(UsersClient::new(channel)
        .login(server_api::users::LoginRequest {
            username: name.into(),
            password: password.into(),
            client: GAME_CLIENT.into(),
            build: String::new(),
            hardware,
            vm: String::new(),
            nat_key: vec![],
            graphics: String::new(),
            files: Vec::new(),
            other_files: Vec::new(),
            relay_pings: Vec::new(),
            nat_off: false,
        })
        .await?
        .into_inner())
}

/// A registration with the NAT helper, as the hook makes it.
#[derive(Debug, Clone, Copy)]
pub struct NatRegistration {
    pub observed: std::net::SocketAddrV4,
    pub advertise: std::net::SocketAddrV4,
    pub relayed: bool,
    pub tag: nat_proto::Tag,
    pub cookie: nat_proto::Cookie,
}

/// Registers `name` (with its `ticket`) from `socket` at the NAT helper
/// `nat`: a probe for the cookie, then one with it.
/// Shows a relay pass (4 bytes of day, 64 of signature) for `name` to the helper at `nat`, as
/// the game does at a relay other than its server's own: the ticket it grants, if it does.
pub async fn present_pass(socket: &tokio::net::UdpSocket, nat: std::net::SocketAddrV4, name: &str, pass: &[u8]) -> Result<Option<nat_proto::Ticket>> {
    present_pass_with_key(socket, nat, name, pass, Some(&session_key(name))).await
}

/// A relay pass shown for `name` (a `TicketPresent`, signed with `key` when there is one), and its
/// nonce: what the game sends a relay's helper, and the proof that opens a tunnel at a relay.
pub fn pass_message(name: &str, pass: &[u8], key: Option<&identity::Identity>) -> Option<(u32, Vec<u8>)> {
    let (Some(day), Some(signature)) = (pass.get(..4), pass.get(4..68)) else {
        return None;
    };
    let nonce = rand::random::<u32>() | 1;
    let day = u32::from_be_bytes(day.try_into().ok()?);
    let present = nat_proto::Message::TicketPresent {
        nonce,
        name: name.into(),
        day,
        signature: signature.try_into().ok()?,
    };
    let mut data = present.encode();
    if let Some(k) = key {
        nat_proto::add_key(&mut data, &k.public_key(), &k.sign_bytes(&nat_proto::present_message(nonce, name, day)));
    }
    Some((nonce, data))
}

/// [`present_pass`] signed with the game's session key, as a 0.5.0 game shows it.
pub async fn present_pass_with_key(
    socket: &tokio::net::UdpSocket,
    nat: std::net::SocketAddrV4,
    name: &str,
    pass: &[u8],
    key: Option<&identity::Identity>,
) -> Result<Option<nat_proto::Ticket>> {
    let Some((nonce, data)) = pass_message(name, pass, key) else {
        return Ok(None);
    };
    socket.send_to(&data, nat).await?;
    let mut buf = [0u8; 256];
    match tokio::time::timeout(std::time::Duration::from_millis(800), socket.recv_from(&mut buf)).await {
        Ok(Ok((n, _))) => match nat_proto::Message::decode(&buf[..n]) {
            Some(nat_proto::Message::TicketGrant { nonce: n2, ticket }) if n2 == nonce => Ok(Some(ticket)),
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

pub async fn nat_register(socket: &tokio::net::UdpSocket, nat: std::net::SocketAddrV4, flags: u8, name: &str, ticket: nat_proto::Ticket) -> Result<NatRegistration> {
    nat_register_with_key(socket, nat, flags, name, ticket, Some(&session_key(name))).await
}

/// [`nat_register`] with the probes signed with the game's session key, as a 0.5.0 game does.
pub async fn nat_register_with_key(
    socket: &tokio::net::UdpSocket,
    nat: std::net::SocketAddrV4,
    flags: u8,
    name: &str,
    ticket: nat_proto::Ticket,
    key: Option<&identity::Identity>,
) -> Result<NatRegistration> {
    nat_register_saying_loss(socket, nat, flags, name, ticket, key, None).await
}

/// [`nat_register_with_key`], each probe saying `loss` (tenths of a percent of the game's pings
/// lost lately), as a 0.5.7 game does.
pub async fn nat_register_saying_loss(
    socket: &tokio::net::UdpSocket,
    nat: std::net::SocketAddrV4,
    flags: u8,
    name: &str,
    ticket: nat_proto::Ticket,
    key: Option<&identity::Identity>,
    loss: Option<u16>,
) -> Result<NatRegistration> {
    use nat_proto::Message;
    let mut cookie = [0u8; 16];
    let mut buf = [0u8; 256];
    // The round trip of the last exchange, sent with the next probe as the hook does.
    let mut rtt_ms = None;
    // A player not asking for the relay, seen at a public address, has a router port mapping
    // there (as with UPnP), so it stays direct over the internet as on a LAN.
    let mut mapping = None;
    let want_relay = flags & nat_proto::probe_flags::WANT_RELAY != 0;
    for _ in 0..10 {
        let nonce: u32 = rand::random::<u32>() | 1;
        let mut msg = Message::Probe {
            flags,
            nonce,
            mapping,
            name: name.into(),
            ticket,
            cookie,
            rtt_ms,
            reach: None,
            loss,
        }
        .encode();
        if let Some(k) = key {
            nat_proto::add_key(&mut msg, &k.public_key(), &k.sign_bytes(&nat_proto::probe_message(nonce, &cookie, name)));
        }
        let sent = std::time::Instant::now();
        socket.send_to(&msg, nat).await?;
        if let Ok(Ok((n, _))) = tokio::time::timeout(Duration::from_millis(500), socket.recv_from(&mut buf)).await {
            rtt_ms = Some(u16::try_from(sent.elapsed().as_millis()).unwrap_or(u16::MAX).max(1));
            if let Some(Message::ProbeReply {
                nonce: got,
                observed,
                advertise,
                flags,
                cookie: c,
                tag,
                ..
            }) = Message::decode(&buf[..n])
            {
                if got != nonce {
                    continue;
                }
                cookie = c;
                if !want_relay && !nat_proto::is_private(*observed.ip()) {
                    mapping = Some(observed);
                }
                if tag != [0; 8] {
                    return Ok(NatRegistration {
                        observed,
                        advertise,
                        relayed: flags & nat_proto::reply_flags::RELAYED != 0,
                        tag,
                        cookie,
                    });
                }
            }
        }
    }
    bail!("the NAT helper didn't register {name}")
}

/// Parses `a => b;c => d` into session properties.
pub fn properties(attrs: &str) -> QList<Property> {
    attrs.parse().expect("valid attributes")
}

/// The auth server's part of signing in: LoginEx and a ticket for the secure
/// server. Returns the player's pid, the secure server's address and the ticket.
/// Signs in to the gRPC API as `client` ("game/…" for the DLL, "launcher/…").
pub async fn api_sign_in(server: IpAddr, name: &str, password: &str, client: &str) -> Result<(Channel, server_api::users::LoginResponse)> {
    // A game's sign-in carries its session key, as a 0.5.0 game's does (servers whose oldest
    // client is 0.5.0 take only probes signed with it).
    let key = client.starts_with("game/").then(|| session_key(name));
    api_sign_in_with_key(server, name, password, client, key.as_ref()).await
}

/// A test player's session key (G6): the same for a name every time, so [`nat_register`] and
/// [`present_pass`] sign with the key the player's sign-in named, whoever calls them.
pub fn session_key(name: &str) -> identity::Identity {
    use sha2::Digest as _;
    let seed: [u8; 32] = sha2::Sha256::digest(format!("testbot-session\0{}", name.to_lowercase())).into();
    identity::Identity::from_secret(&seed)
}

/// [`api_sign_in`] with the game's session key (0.5.0 on): its NAT ticket and relay pass then
/// name it.
pub async fn api_sign_in_with_key(
    server: IpAddr,
    name: &str,
    password: &str,
    client: &str,
    key: Option<&identity::Identity>,
) -> Result<(Channel, server_api::users::LoginResponse)> {
    let api = api_endpoint(server).map_err(|e| eyre!(e))?.connect().await?;
    let login = UsersClient::new(api.clone())
        .login(server_api::users::LoginRequest {
            username: name.into(),
            password: password.into(),
            client: client.into(),
            build: String::new(),
            hardware: Vec::new(),
            vm: String::new(),
            nat_key: key.map(|k| k.public_key().to_vec()).unwrap_or_default(),
            // As the game's add-on says it (a bot plays as a DirectX 11 game).
            graphics: if client.starts_with("game/") { "dx11".into() } else { String::new() },
            files: Vec::new(),
            other_files: Vec::new(),
            relay_pings: Vec::new(),
            nat_off: false,
        })
        .await?
        .into_inner();
    Ok((api, login))
}

async fn request_ticket(server: IpAddr, name: &str, password: &str) -> Result<(u32, SocketAddr, tg::RequestTicketResponse)> {
    let (pid, secure, ticket) = request_ticket_at(SocketAddr::new(server, target(server).auth), name, password).await?;
    // A server that names no address for its secure service: the one signed in to.
    let secure = if secure.ip().is_unspecified() { SocketAddr::new(server, secure.port()) } else { secure };
    Ok((pid, secure, ticket))
}

/// LoginEx and a ticket for the secure server, at the sign-in service at `login`: the secure
/// server's address as the sign-in names it (0.0.0.0: the one signed in to).
async fn request_ticket_at(login_at: SocketAddr, name: &str, password: &str) -> Result<(u32, SocketAddr, tg::RequestTicketResponse)> {
    // Auth server: LoginEx and a ticket for the secure server.
    let (mut auth, _) = Conn::connect(login_at, vec![]).await?;
    let login = tg::LoginExRequest {
        str_user_name: name.into(),
        o_extra_data: Any::new(
            "UbiAuthenticationLoginCustomData".into(),
            UbiAuthenticationLoginCustomData {
                data: quazal::rmc::types::Data,
                user_name: name.into(),
                online_key: "AAAA-BBBB-CCCC".into(),
                password: password.into(),
            }
            .to_bytes(),
        ),
    };
    let resp: tg::LoginExResponse = decode(
        &auth
            .call(tg::TICKET_GRANTING_PROTOCOL_ID, tg::TicketGrantingProtocolMethod::LoginEx as u32, login.to_bytes())
            .await?,
    )?;
    let pid = resp.pid_principal;
    let url = &resp.p_connection_data.url_regular_protocols;
    let secure_addr = SocketAddr::new(url.address.parse()?, url.port);
    let ticket: tg::RequestTicketResponse = decode(
        &auth
            .call(
                tg::TICKET_GRANTING_PROTOCOL_ID,
                tg::TicketGrantingProtocolMethod::RequestTicket as u32,
                tg::RequestTicketRequest {
                    id_source: pid,
                    id_target: SERVER_PID,
                }
                .to_bytes(),
            )
            .await?,
    )?;
    auth.disconnect().await?;
    Ok((pid, secure_addr, ticket))
}

impl Bot {
    /// Creates an account through the gRPC API (as the launcher's Register).
    pub async fn register(server: IpAddr, name: &str, password: &str) -> Result<()> {
        // A server that wants an identity for new accounts: a new one, signed for its name.
        let t = target(server);
        if t.identity_required {
            let id = identity::Identity::generate();
            return Ok(Self::register_as(server, name, password, Some((&id, &t.host))).await?);
        }
        Ok(Self::register_as(server, name, password, None).await?)
    }

    /// Creates an account, linked to `identity` (signed for the server with
    /// id `server_id`) when given, as the launcher does.
    pub async fn register_as(server: IpAddr, name: &str, password: &str, identity: Option<(&identity::Identity, &str)>) -> std::result::Result<(), tonic::Status> {
        let channel = api_endpoint(server)
            .map_err(tonic::Status::internal)?
            .connect()
            .await
            .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
        let time = identity::now();
        let (global_id, signature) = identity.map_or_else(Default::default, |(id, host)| (id.global_id(), id.sign_link(host, name, time)));
        let host = identity.map(|(_, host)| host.to_string()).unwrap_or_default();
        UsersClient::new(channel)
            .register(server_api::users::RegisterRequest {
                username: name.into(),
                password: password.into(),
                ubi_id: String::new(),
                global_id,
                time,
                signature,
                host,
                client: LAUNCHER_CLIENT.into(),
                build: String::new(),
            })
            .await?;
        Ok(())
    }

    /// Logs in like the game and its DLL: the DLL's gRPC sign-in as the game starts, then
    /// LoginEx on the auth server, a ticket for the secure server, and the secure connection.
    pub async fn login(server: IpAddr, name: &str, password: &str) -> Result<Bot> {
        Self::login_from(server, name, password, "0.0.0.0".parse()?).await
    }

    /// The game's sign-in (LoginEx, a ticket, the secure server) at the given addresses, after the
    /// API sign-in the caller made (`api`, `signed_in`): through a tunnel's local sockets, as a
    /// game signing in through its relay does (0.5.5's SR).
    pub async fn login_with(api: Channel, signed_in: server_api::users::LoginResponse, name: &str, password: &str, login_at: SocketAddr, secure_at: SocketAddr) -> Result<Bot> {
        let (pid, _, ticket) = request_ticket_at(login_at, name, password).await?;
        Self::connect_secure(api, signed_in, name, pid, secure_at, ticket, "0.0.0.0:0".parse()?, None).await
    }

    /// Like [`Self::login`], but the secure connection comes from `secure_from`, another
    /// address than the one that asked for the ticket.
    pub async fn login_from(server: IpAddr, name: &str, password: &str, secure_from: IpAddr) -> Result<Bot> {
        let (api, signed_in) = api_sign_in(server, name, password, GAME_CLIENT).await?;
        let (pid, secure_addr, ticket) = request_ticket(server, name, password).await?;
        Self::connect_secure(api, signed_in, name, pid, secure_addr, ticket, SocketAddr::new(secure_from, 0), None).await
    }

    /// The game loses the server without a goodbye, stays quiet for `quiet`, then signs in
    /// again (LoginEx, a ticket, the secure server) from the same address and port, as a game
    /// does after a drop: its old connection is still open on the server. With
    /// `same_session`, the new connection also has the old one's PRUDP session number.
    pub async fn reconnect(self, server: IpAddr, password: &str, quiet: Duration, same_session: bool) -> Result<Bot> {
        let from = self.secure.local_addr()?;
        let session = same_session.then(|| self.secure.session_id());
        let name = self.name.clone();
        drop(self);
        tokio::time::sleep(quiet).await;
        let (api, signed_in) = api_sign_in(server, &name, password, GAME_CLIENT).await?;
        let (pid, secure_addr, ticket) = request_ticket(server, &name, password).await?;
        Self::connect_secure(api, signed_in, &name, pid, secure_addr, ticket, from, session).await
    }

    /// The game's own sign-in (LoginEx and a ticket) and nothing else: no client signing in
    /// to the API first, as with an outdated client DLL.
    pub async fn game_sign_in_only(server: IpAddr, name: &str, password: &str) -> Result<()> {
        request_ticket(server, name, password).await.map(|_| ())
    }

    /// Signs in to the auth server and takes a ticket for the secure server,
    /// then stops there, as the launcher's connection test does. After the game client's
    /// sign-in: only that vouches for the game's (a launcher's doesn't).
    pub async fn ticket_only(server: IpAddr, name: &str, password: &str) -> Result<()> {
        api_sign_in(server, name, password, GAME_CLIENT).await?;
        request_ticket(server, name, password).await.map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_secure(
        api: Channel,
        login: server_api::users::LoginResponse,
        name: &str,
        pid: u32,
        secure_addr: SocketAddr,
        ticket: tg::RequestTicketResponse,
        from: SocketAddr,
        session: Option<u8>,
    ) -> Result<Bot> {
        // The ticket: RC4 under the account's key (the dummy password for
        // accounts with only a hash), then an HMAC we don't need to check.
        let buf = &ticket.buf_response;
        if buf.len() < 16 + 4 + 16 {
            bail!("ticket too short");
        }
        let plain = crypt_key(&ticket_key(pid, "UbiDummyPwd"), &buf[..buf.len() - 16]);
        let session_key = plain[..16].to_vec();
        let sealed: Vec<u8> = decode(&plain[20..])?;

        // Secure server: present the sealed ticket and an encrypted challenge.
        let challenge: u32 = rand::random();
        let mut connect_data = pid.to_bytes();
        connect_data.extend(0u32.to_bytes());
        connect_data.extend(challenge.to_bytes());
        let mut payload = sealed.to_bytes();
        payload.extend(crypt_key(&session_key, &connect_data).to_bytes());
        let (secure, answer) = Conn::connect_as(from, secure_addr, payload, session.unwrap_or_else(rand::random)).await?;
        let answer: Vec<u8> = decode(&answer).map_err(|_| eyre!("the secure server rejected the ticket"))?;
        if decode::<u32>(&answer)? != challenge.wrapping_add(1) {
            bail!("the secure server answered the challenge wrongly");
        }

        let nat_ticket = login.nat_ticket.as_slice().try_into().unwrap_or([0; 16]);
        Ok(Bot {
            name: name.into(),
            id: login.user.map(|u| u.id).unwrap_or_default(),
            pid,
            nat_ticket,
            relay_pass: login.relay_pass,
            token: login.token,
            api,
            secure,
        })
    }

    fn authed<T>(&self, msg: T) -> tonic::Request<T> {
        let mut req = tonic::Request::new(msg);
        req.metadata_mut().insert("authorization", MetadataValue::try_from(self.token.as_str()).expect("token"));
        req
    }

    async fn gs<Resp: FromStream>(&mut self, method: gs::GameSessionProtocolMethod, req: impl ToStream) -> Result<Resp> {
        decode(&self.secure.call(gs::GAME_SESSION_PROTOCOL_ID, method as u32, req.to_bytes()).await?)
    }

    /// Whether the server closes this game's connection within `wait` (the
    /// account signed in somewhere else).
    pub async fn signed_out(&mut self, wait: Duration) -> Result<bool> {
        self.secure.closed_by_server(wait).await
    }

    /// Registers where other players reach this one (the game's own station URLs).
    pub async fn register_urls(&mut self, urls: &[&str]) -> Result<()> {
        let station_urls = QList(urls.iter().map(|u| u.parse::<StationURL>().map_err(|e| eyre!("{u}: {e:?}"))).collect::<Result<_>>()?);
        self.gs::<gs::RegisterUrLsResponse>(gs::GameSessionProtocolMethod::RegisterUrLs, gs::RegisterUrLsRequest { station_urls })
            .await?;
        Ok(())
    }

    /// Creates a session with the given attributes and returns its id.
    pub async fn create_session(&mut self, attrs: &str) -> Result<u32> {
        let resp: gs::CreateSessionResponse = self
            .gs(
                gs::GameSessionProtocolMethod::CreateSession,
                gs::CreateSessionRequest {
                    game_session: GameSession {
                        type_id: SESSION_TYPE,
                        attributes: properties(attrs),
                    },
                },
            )
            .await?;
        Ok(resp.game_session_key.session_id)
    }

    /// Creates a session, sending the request twice (a retransmission).
    pub async fn create_session_twice(&mut self, attrs: &str) -> Result<u32> {
        let req = gs::CreateSessionRequest {
            game_session: GameSession {
                type_id: SESSION_TYPE,
                attributes: properties(attrs),
            },
        };
        let resp: gs::CreateSessionResponse = decode(
            &self
                .secure
                .call_twice(gs::GAME_SESSION_PROTOCOL_ID, gs::GameSessionProtocolMethod::CreateSession as u32, req.to_bytes())
                .await?,
        )?;
        Ok(resp.game_session_key.session_id)
    }

    /// Matchmaking search (GameSessionEx): other players' sessions whose
    /// attributes match `attrs`. Returns (session id, host pid).
    pub async fn search_sessions(&mut self, attrs: &str) -> Result<Vec<(u32, u32)>> {
        use sc_bl_protocols::game_session_ex_service::game_session_ex_protocol as gsx;
        use sc_bl_protocols::game_session_service::types::GameSessionQuery;
        let req = gsx::SearchSessionsRequest {
            game_session_query: GameSessionQuery {
                type_id: SESSION_TYPE,
                query_id: 0,
                parameters: properties(attrs),
            },
        };
        let resp: gsx::SearchSessionsResponse = decode(
            &self
                .secure
                .call(gsx::GAME_SESSION_EX_PROTOCOL_ID, gsx::GameSessionExProtocolMethod::SearchSessions as u32, req.to_bytes())
                .await?,
        )?;
        Ok(resp
            .search_results
            .0
            .iter()
            .map(|r| (r.game_session_search_result.session_key.session_id, r.game_session_search_result.host_pid))
            .collect())
    }

    /// Changes a session's attributes (the game sends them all).
    pub async fn update_session(&mut self, session: u32, attrs: &str) -> Result<()> {
        use sc_bl_protocols::game_session_service::types::GameSessionUpdate;
        self.gs::<gs::UpdateSessionResponse>(
            gs::GameSessionProtocolMethod::UpdateSession,
            gs::UpdateSessionRequest {
                game_session_update: GameSessionUpdate {
                    session_key: key(session),
                    attributes: properties(attrs),
                },
            },
        )
        .await?;
        Ok(())
    }

    pub async fn delete_session(&mut self, session: u32) -> Result<()> {
        self.gs::<gs::DeleteSessionResponse>(gs::GameSessionProtocolMethod::DeleteSession, gs::DeleteSessionRequest { game_session_key: key(session) })
            .await?;
        Ok(())
    }

    pub async fn remove_participants(&mut self, session: u32, pids: &[u32]) -> Result<()> {
        self.gs::<gs::RemoveParticipantsResponse>(
            gs::GameSessionProtocolMethod::RemoveParticipants,
            gs::RemoveParticipantsRequest {
                game_session_key: key(session),
                participant_ids: QList(pids.to_vec()),
            },
        )
        .await?;
        Ok(())
    }

    /// The game's report of joins that failed: (session, error code).
    pub async fn report_failed_joins(&mut self, failed: &[(u32, u32)]) -> Result<()> {
        use sc_bl_protocols::game_session_service::types::GameSessionUnsuccessfulJoinSession;
        #[allow(clippy::cast_possible_wrap)]
        let list = failed
            .iter()
            .map(|&(session, code)| GameSessionUnsuccessfulJoinSession {
                session_key: key(session),
                error_category: 0,
                error_code: code as i32,
            })
            .collect();
        self.gs::<gs::ReportUnsuccessfulJoinSessionsResponse>(
            gs::GameSessionProtocolMethod::ReportUnsuccessfulJoinSessions,
            gs::ReportUnsuccessfulJoinSessionsRequest {
                unsuccessful_join_sessions: QList(list),
            },
        )
        .await?;
        Ok(())
    }

    /// The plain (not GameSessionEx) search: every session of the type whose host can be
    /// reached. Returns (session id, host pid).
    pub async fn search_sessions_plain(&mut self) -> Result<Vec<(u32, u32)>> {
        use sc_bl_protocols::game_session_service::types::GameSessionQuery;
        let resp: gs::SearchSessionsResponse = self
            .gs(
                gs::GameSessionProtocolMethod::SearchSessions,
                gs::SearchSessionsRequest {
                    game_session_query: GameSessionQuery {
                        type_id: SESSION_TYPE,
                        query_id: 0,
                        parameters: QList(vec![]),
                    },
                },
            )
            .await?;
        Ok(resp.search_results.0.iter().map(|r| (r.session_key.session_id, r.host_pid)).collect())
    }

    /// The game's own invitation into a session (GameSession, not the overlay's).
    pub async fn send_invitation(&mut self, session: u32, to: &[u32], message: &str) -> Result<()> {
        use sc_bl_protocols::game_session_service::types::GameSessionInvitation;
        self.gs::<gs::SendInvitationResponse>(
            gs::GameSessionProtocolMethod::SendInvitation,
            gs::SendInvitationRequest {
                invitation: GameSessionInvitation {
                    session_key: key(session),
                    recipient_pids: QList(to.to_vec()),
                    message: message.into(),
                },
            },
        )
        .await?;
        Ok(())
    }

    /// (received, sent) invitation counts.
    pub async fn invitation_counts(&mut self) -> Result<(u32, u32)> {
        let received: gs::GetInvitationReceivedCountResponse = self
            .gs(
                gs::GameSessionProtocolMethod::GetInvitationReceivedCount,
                gs::GetInvitationReceivedCountRequest {
                    game_session_type_id: SESSION_TYPE,
                },
            )
            .await?;
        let sent: gs::GetInvitationSentCountResponse = self
            .gs(
                gs::GameSessionProtocolMethod::GetInvitationSentCount,
                gs::GetInvitationSentCountRequest {
                    game_session_type_id: SESSION_TYPE,
                },
            )
            .await?;
        Ok((received.count, sent.count))
    }

    pub async fn invitations_received(&mut self) -> Result<Vec<sc_bl_protocols::game_session_service::types::GameSessionInvitationReceived>> {
        let resp: gs::GetInvitationsReceivedResponse = self
            .gs(
                gs::GameSessionProtocolMethod::GetInvitationsReceived,
                gs::GetInvitationsReceivedRequest {
                    game_session_type_id: SESSION_TYPE,
                    result_range: quazal::rmc::types::ResultRange { offset: 0, size: 20 },
                },
            )
            .await?;
        Ok(resp.invitations.0)
    }

    pub async fn invitations_sent(&mut self) -> Result<Vec<sc_bl_protocols::game_session_service::types::GameSessionInvitationSent>> {
        let resp: gs::GetInvitationsSentResponse = self
            .gs(
                gs::GameSessionProtocolMethod::GetInvitationsSent,
                gs::GetInvitationsSentRequest {
                    game_session_type_id: SESSION_TYPE,
                    result_range: quazal::rmc::types::ResultRange { offset: 0, size: 20 },
                },
            )
            .await?;
        Ok(resp.invitations.0)
    }

    pub async fn accept_invitation(&mut self, invitation: sc_bl_protocols::game_session_service::types::GameSessionInvitationReceived) -> Result<()> {
        self.gs::<gs::AcceptInvitationResponse>(
            gs::GameSessionProtocolMethod::AcceptInvitation,
            gs::AcceptInvitationRequest {
                game_session_invitation: invitation,
            },
        )
        .await?;
        Ok(())
    }

    pub async fn decline_invitation(&mut self, invitation: sc_bl_protocols::game_session_service::types::GameSessionInvitationReceived) -> Result<()> {
        self.gs::<gs::DeclineInvitationResponse>(
            gs::GameSessionProtocolMethod::DeclineInvitation,
            gs::DeclineInvitationRequest {
                game_session_invitation: invitation,
            },
        )
        .await?;
        Ok(())
    }

    pub async fn cancel_invitation(&mut self, invitation: sc_bl_protocols::game_session_service::types::GameSessionInvitationSent) -> Result<()> {
        self.gs::<gs::CancelInvitationResponse>(
            gs::GameSessionProtocolMethod::CancelInvitation,
            gs::CancelInvitationRequest {
                game_session_invitation: invitation,
            },
        )
        .await?;
        Ok(())
    }

    async fn ps<Resp: FromStream>(&mut self, method: ps::PlayerStatsProtocolMethod, req: impl ToStream) -> Result<Resp> {
        decode(&self.secure.call(ps::PLAYER_STATS_PROTOCOL_ID, method as u32, req.to_bytes()).await?)
    }

    /// Stats after a match, as the game writes them: (board, context, [(stat, value)]).
    pub async fn write_stats(&mut self, updates: &[(u32, u32, &[(u32, Variant)])]) -> Result<()> {
        use sc_bl_protocols::player_stats_service::types::PlayerStatUpdate;
        let player_stat_updates = updates
            .iter()
            .map(|(board, context, stats)| PlayerStatUpdate {
                board_id: *board,
                context_ids: QList(vec![*context]),
                stats: QList(stats.iter().map(|(id, value)| PropertyVariant { id: *id, value: value.clone() }).collect()),
            })
            .collect();
        self.ps::<ps::WriteStatsResponse>(
            ps::PlayerStatsProtocolMethod::WriteStats,
            ps::WriteStatsRequest {
                player_stat_updates: QList(player_stat_updates),
            },
        )
        .await?;
        Ok(())
    }

    /// Players' stats on a board in a context: per player, (stat, value as Debug text).
    pub async fn read_stats(&mut self, pids: &[u32], board: u32, context: u32, stats: &[u32]) -> Result<Vec<(u32, Vec<(u32, String)>)>> {
        use sc_bl_protocols::player_stats_service::types::StatboardQuery;
        let resp: ps::ReadStatsByPlayersResponse = self
            .ps(
                ps::PlayerStatsProtocolMethod::ReadStatsByPlayers,
                ps::ReadStatsByPlayersRequest {
                    player_pids: QList(pids.to_vec()),
                    queries: QList(vec![StatboardQuery {
                        board_id: board,
                        context_ids: QList(vec![context]),
                        reset_frequency: 0,
                        stat_ids: QList(stats.to_vec()),
                        sort_criterias: QList(vec![]),
                    }]),
                },
            )
            .await?;
        Ok(resp
            .results
            .0
            .into_iter()
            .flat_map(|r| r.player_stat_sets.0)
            .map(|set| (set.player_pid, set.stats.0.into_iter().map(|p| (p.id, format!("{:?}", p.value))).collect()))
            .collect())
    }

    /// A leaderboard's places: from a rank, around a player, or for players. Returns the
    /// total and (pid, rank, score as Debug text).
    pub async fn leaderboard(&mut self, board: u32, context: u32, wanted: Places<'_>) -> Result<(u32, Vec<(u32, u32, String)>)> {
        use sc_bl_protocols::player_stats_service::types::LeaderboardQuery;
        let queries = QList(vec![LeaderboardQuery {
            board_id: board,
            context_id: context,
            reset_frequency: 0,
            stat_ids: QList(vec![]),
        }]);
        let results = match wanted {
            Places::From(starting_rank, count) => {
                self.ps::<ps::ReadLeaderboardsByRankResponse>(
                    ps::PlayerStatsProtocolMethod::ReadLeaderboardsByRank,
                    ps::ReadLeaderboardsByRankRequest { starting_rank, count, queries },
                )
                .await?
                .results
            }
            Places::Around(player_pid, count) => {
                self.ps::<ps::ReadLeaderboardsNearPlayerResponse>(
                    ps::PlayerStatsProtocolMethod::ReadLeaderboardsNearPlayer,
                    ps::ReadLeaderboardsNearPlayerRequest { player_pid, count, queries },
                )
                .await?
                .results
            }
            Places::Of(pids) => {
                self.ps::<ps::ReadLeaderboardsByPlayersResponse>(
                    ps::PlayerStatsProtocolMethod::ReadLeaderboardsByPlayers,
                    ps::ReadLeaderboardsByPlayersRequest {
                        player_pids: QList(pids.to_vec()),
                        queries,
                    },
                )
                .await?
                .results
            }
        };
        let result = results.0.into_iter().next().ok_or_else(|| eyre!("no leaderboard in the answer"))?;
        Ok((
            result.leaderboard_total_player_count,
            result
                .player_ranks
                .0
                .into_iter()
                .map(|r| (r.player_stat_set.player_pid, r.rank, format!("{:?}", r.score)))
                .collect(),
        ))
    }

    /// Simulated loss: the next push from the server is dropped unacknowledged.
    pub fn drop_next_push(&mut self) {
        self.secure.drop_requests += 1;
    }

    /// Adds participants to a session (the host adding a guest, or a guest itself).
    pub async fn add_participants(&mut self, session: u32, public: &[u32], private: &[u32]) -> Result<()> {
        self.gs::<gs::AddParticipantsResponse>(
            gs::GameSessionProtocolMethod::AddParticipants,
            gs::AddParticipantsRequest {
                game_session_key: key(session),
                public_participant_ids: QList(public.to_vec()),
                private_participant_ids: QList(private.to_vec()),
            },
        )
        .await?;
        Ok(())
    }

    /// The friend search an invited game makes: sessions the given players are in.
    pub async fn search_with_participants(&mut self, pids: &[u32]) -> Result<Vec<GameSessionSearchWithParticipantsResult>> {
        let resp: gs::SearchSessionsWithParticipantsResponse = self
            .gs(
                gs::GameSessionProtocolMethod::SearchSessionsWithParticipants,
                gs::SearchSessionsWithParticipantsRequest {
                    game_session_type_id: SESSION_TYPE,
                    participant_ids: QList(pids.to_vec()),
                },
            )
            .await?;
        Ok(resp.search_results.0)
    }

    pub async fn join_session(&mut self, session: u32) -> Result<()> {
        self.gs::<gs::JoinSessionResponse>(gs::GameSessionProtocolMethod::JoinSession, gs::JoinSessionRequest { game_session_key: key(session) })
            .await?;
        Ok(())
    }

    pub async fn leave_session(&mut self, session: u32) -> Result<()> {
        self.gs::<gs::LeaveSessionResponse>(gs::GameSessionProtocolMethod::LeaveSession, gs::LeaveSessionRequest { game_session_key: key(session) })
            .await?;
        Ok(())
    }

    pub async fn abandon_session(&mut self, session: u32) -> Result<()> {
        self.gs::<gs::AbandonSessionResponse>(gs::GameSessionProtocolMethod::AbandonSession, gs::AbandonSessionRequest { game_session_key: key(session) })
            .await?;
        Ok(())
    }

    /// Splits out of a session (the invite route); returns the session to use.
    pub async fn split_session(&mut self, session: u32) -> Result<u32> {
        let resp: gs::SplitSessionResponse = self
            .gs(gs::GameSessionProtocolMethod::SplitSession, gs::SplitSessionRequest { game_session_key: key(session) })
            .await?;
        Ok(resp.game_session_key_migrated.session_id)
    }

    /// Announces the session this player is in, as the game's DLL does
    /// (`UPLAY_USER_SetGameSession`): invite-only for a private match.
    pub async fn set_session(&self, session: u32, invite_only: bool) -> Result<()> {
        FriendsClient::new(self.api.clone())
            .set_session(self.authed(server_api::friends::SetSessionRequest {
                session_id: session,
                invite_only,
                session_data: vec![],
            }))
            .await?;
        Ok(())
    }

    /// Invites a friend (by account name) as the game's DLL does.
    pub async fn invite(&self, friend: &str) -> Result<()> {
        FriendsClient::new(self.api.clone())
            .invite(self.authed(server_api::friends::InviteRequest { id: friend.into() }))
            .await?;
        Ok(())
    }

    /// Polls for an invitation as the DLL does every second; returns the
    /// inviter's name.
    pub async fn poll_invite(&self, wait: Duration) -> Result<Option<String>> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let resp = MiscClient::new(self.api.clone())
                .event(self.authed(server_api::misc::EventRequest { notices: false }))
                .await?
                .into_inner();
            if let Some(sender) = resp.invite.and_then(|i| i.sender) {
                return Ok(Some(sender.username));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Polls for an invitation as the DLL does every second: the inviter's name and whether
    /// it's a join this player asked for (`JoinNow`'s `requested`).
    pub async fn poll_invite_event(&self, wait: Duration) -> Result<Option<(String, bool)>> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let resp = MiscClient::new(self.api.clone())
                .event(self.authed(server_api::misc::EventRequest { notices: false }))
                .await?
                .into_inner();
            if let Some(invite) = resp.invite {
                let from = invite.sender.map(|s| s.username).unwrap_or_default();
                return Ok(Some((from, invite.requested)));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Asks to join the game of the player with account id `id` without an invitation, as the
    /// launcher's and the overlay's Join do (`JoinNow`): the server's answer, or its refusal.
    pub async fn join_now(&self, id: &str) -> std::result::Result<server_api::friends::JoinNowResponse, tonic::Status> {
        self.join_now_as(id, false).await
    }

    /// [`Self::join_now`] as a game that starts the join itself (`direct`): into a public match,
    /// no invitation; the game's friend search is answered with the match.
    pub async fn join_now_direct(&self, id: &str) -> std::result::Result<server_api::friends::JoinNowResponse, tonic::Status> {
        self.join_now_as(id, true).await
    }

    async fn join_now_as(&self, id: &str, direct: bool) -> std::result::Result<server_api::friends::JoinNowResponse, tonic::Status> {
        Ok(FriendsClient::new(self.api.clone())
            .join_now(self.authed(server_api::friends::JoinNowRequest { id: id.into(), direct }))
            .await?
            .into_inner())
    }

    /// Joins a public match picked from the lobby browser by its room (`JoinRoom`).
    pub async fn join_room(&self, room: u32) -> std::result::Result<server_api::friends::JoinNowResponse, tonic::Status> {
        self.join_room_as(room, false).await
    }

    /// [`Self::join_room`] as a game that starts the join itself (`direct`).
    pub async fn join_room_direct(&self, room: u32) -> std::result::Result<server_api::friends::JoinNowResponse, tonic::Status> {
        self.join_room_as(room, true).await
    }

    async fn join_room_as(&self, room: u32, direct: bool) -> std::result::Result<server_api::friends::JoinNowResponse, tonic::Status> {
        Ok(FriendsClient::new(self.api.clone())
            .join_room(self.authed(server_api::friends::JoinRoomRequest { room, direct }))
            .await?
            .into_inner())
    }

    /// In line for a match under way or full (or out of it), as the launcher's Matches does
    /// while it waits (`QueueRoom`).
    pub async fn queue_room(&self, room: u32, on: bool) -> std::result::Result<server_api::friends::QueueRoomResponse, tonic::Status> {
        Ok(FriendsClient::new(self.api.clone())
            .queue_room(self.authed(server_api::friends::QueueRoomRequest { room, on }))
            .await?
            .into_inner())
    }

    /// The public matches in full, as the launcher's Matches tab asks (`Lobbies`).
    pub async fn lobbies(&self) -> std::result::Result<server_api::friends::LobbiesResponse, tonic::Status> {
        Ok(FriendsClient::new(self.api.clone())
            .lobbies(self.authed(server_api::friends::LobbiesRequest {}))
            .await?
            .into_inner())
    }

    /// The host's game's match state with its players' sides (`MatchState`).
    pub async fn match_state_with_team(&self, under_way: bool, state: &str, team: &[(&str, &str)]) -> std::result::Result<(), tonic::Status> {
        MiscClient::new(self.api.clone())
            .match_state(
                self.authed(server_api::misc::MatchStateRequest {
                    under_way,
                    state: state.into(),
                    settings: [("m_fSpyRespawnTime".to_string(), 7.0)].into_iter().collect(),
                    team: team
                        .iter()
                        .map(|(name, side)| server_api::misc::TeamPlayer {
                            name: (*name).into(),
                            side: (*side).into(),
                        })
                        .collect(),
                    peer: 0,
                    weapons: Default::default(),
                    round_result: Default::default(),
                    xp: 0,
                }),
            )
            .await?;
        Ok(())
    }

    /// Asks for (or takes back) a new match: searches find nothing until this player hosts
    /// (`NewMatch`). The seconds it holds.
    pub async fn new_match(&self, on: bool) -> std::result::Result<u32, tonic::Status> {
        Ok(FriendsClient::new(self.api.clone())
            .new_match(self.authed(server_api::friends::NewMatchRequest { on }))
            .await?
            .into_inner()
            .seconds)
    }

    /// Friends as the game's friend list shows them: (name, online).
    pub async fn friends(&self) -> Result<Vec<(String, bool)>> {
        let resp = FriendsClient::new(self.api.clone())
            .list(self.authed(server_api::friends::ListRequest {}))
            .await?
            .into_inner();
        Ok(resp.friends.into_iter().map(|f| (f.username, f.is_online)).collect())
    }

    /// The friend list's sessions: (name, session, invite only, private match), as the game
    /// gets them.
    pub async fn friend_sessions(&self) -> Result<Vec<(String, u32, bool, bool)>> {
        let resp = FriendsClient::new(self.api.clone())
            .list(self.authed(server_api::friends::ListRequest {}))
            .await?
            .into_inner();
        Ok(resp.friends.into_iter().map(|f| (f.username, f.session_id, f.invite_only, f.private_match)).collect())
    }

    /// Tries to invite a player, returning the server's refusal if any.
    pub async fn try_invite(&self, friend: &str) -> std::result::Result<(), tonic::Status> {
        FriendsClient::new(self.api.clone())
            .invite(self.authed(server_api::friends::InviteRequest { id: friend.into() }))
            .await?;
        Ok(())
    }

    /// A friend change towards the player called `name`, as the overlay makes it.
    pub async fn friend_change(&self, change: &str, name: &str) -> std::result::Result<server_api::friends::Relation, tonic::Status> {
        self.friend_change_to(
            change,
            server_api::friends::TargetRequest {
                id: String::new(),
                username: name.into(),
                identity: String::new(),
            },
        )
        .await
    }

    /// A friend change towards the player with `identity`, as chat makes it.
    pub async fn friend_change_by_identity(&self, change: &str, identity: &str) -> std::result::Result<server_api::friends::Relation, tonic::Status> {
        self.friend_change_to(
            change,
            server_api::friends::TargetRequest {
                id: String::new(),
                username: String::new(),
                identity: identity.into(),
            },
        )
        .await
    }

    async fn friend_change_to(&self, change: &str, target: server_api::friends::TargetRequest) -> std::result::Result<server_api::friends::Relation, tonic::Status> {
        let mut c = FriendsClient::new(self.api.clone());
        let req = self.authed(target);
        let resp = match change {
            "request" => c.request(req).await?,
            "accept" => c.accept(req).await?,
            "decline" => c.decline(req).await?,
            "remove" => c.remove(req).await?,
            "block" => c.block(req).await?,
            "unblock" => c.unblock(req).await?,
            other => return Err(tonic::Status::invalid_argument(format!("no change {other}"))),
        };
        Ok(resp.into_inner().relation())
    }

    /// Renames this account (signed with `identity` for `server_id` if linked).
    pub async fn rename(&self, new_name: &str, identity: Option<(&identity::Identity, &str)>) -> std::result::Result<String, tonic::Status> {
        let time = identity::now();
        let signature = identity.map(|(id, host)| id.sign_link(host, new_name, time)).unwrap_or_default();
        let host = identity.map(|(_, host)| host.to_string()).unwrap_or_default();
        let resp = FriendsClient::new(self.api.clone())
            .rename(self.authed(server_api::friends::RenameRequest {
                new_name: new_name.into(),
                time,
                signature,
                host,
            }))
            .await?;
        Ok(resp.into_inner().username)
    }

    /// Friends, requests both ways and blocks.
    pub async fn relationships(&self) -> Result<server_api::friends::RelationshipsResponse> {
        Ok(FriendsClient::new(self.api.clone())
            .relationships(self.authed(server_api::friends::RelationshipsRequest {}))
            .await?
            .into_inner())
    }

    /// Player search: names and whether each is online.
    pub async fn search_online(&self, query: &str) -> Result<Vec<(String, bool)>> {
        let found = FriendsClient::new(self.api.clone())
            .search(self.authed(server_api::friends::SearchRequest { query: query.into() }))
            .await?
            .into_inner()
            .players;
        Ok(found.into_iter().map(|p| (p.username, p.is_online)).collect())
    }

    /// Player search: names and how they stand to us.
    pub async fn search(&self, query: &str) -> Result<Vec<(String, server_api::friends::Relation)>> {
        let found = FriendsClient::new(self.api.clone())
            .search(self.authed(server_api::friends::SearchRequest { query: query.into() }))
            .await?
            .into_inner()
            .players;
        Ok(found.into_iter().map(|p| (p.username.clone(), p.relation())).collect())
    }

    /// Links this account to `identity`, signed for `host` (the server as reached).
    pub async fn link(&self, identity: &identity::Identity, host: &str, time: i64) -> std::result::Result<(), tonic::Status> {
        FriendsClient::new(self.api.clone())
            .link_identity(self.authed(server_api::friends::LinkIdentityRequest {
                global_id: identity.global_id(),
                time,
                signature: identity.sign_link(host, &self.name, time),
                host: host.into(),
            }))
            .await?;
        Ok(())
    }

    /// The launcher's direct-connection test: the server sends `challenge` to
    /// this machine's UDP 13000, from wherever it sees this player, and
    /// returns what came back.
    pub async fn test_direct(&self, challenge: Vec<u8>) -> std::result::Result<Vec<u8>, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .test_p2p(self.authed(server_api::misc::TestP2pRequest { challenge }))
            .await?
            .into_inner()
            .challenge)
    }

    /// Names players this game couldn't reach, as the add-on does (0.5.5's JC4).
    pub async fn unreachable_peers(&self, peers: Vec<server_api::misc::UnreachablePeer>) -> std::result::Result<(), tonic::Status> {
        MiscClient::new(self.api.clone())
            .unreachable_peers(self.authed(server_api::misc::UnreachablePeersRequest { peers }))
            .await?;
        Ok(())
    }

    /// What the server saw of this player's last game session.
    pub async fn session_summary(&self) -> std::result::Result<server_api::misc::SessionSummaryResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .session_summary(self.authed(server_api::misc::SessionSummaryRequest {}))
            .await?
            .into_inner())
    }

    /// Says whether this player's match is under way, as a 0.5.0 game does (`MatchState`).
    /// What this player's game saw of the others moving (F9).
    pub async fn witness(&self, seen: Vec<server_api::misc::Witnessed>) -> std::result::Result<(), tonic::Status> {
        MiscClient::new(self.api.clone())
            .witness(self.authed(server_api::misc::WitnessRequest {
                pawns: u32::try_from(seen.len()).unwrap_or(0) + 1,
                named: u32::try_from(seen.len()).unwrap_or(0),
                seen,
            }))
            .await?;
        Ok(())
    }

    /// Sends a match recording (the replay research): the server's id for it.
    /// This player's Quick match search as the server sees it (0.5.7's R9).
    pub async fn search_status(&self) -> std::result::Result<server_api::misc::SearchStatusResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .search_status(self.authed(server_api::misc::SearchStatusRequest {}))
            .await?
            .into_inner())
    }

    /// Why this player's last sign-in was refused or session ended (0.5.8's R17).
    pub async fn last_refusal(&self) -> std::result::Result<server_api::misc::LastRefusalResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .last_refusal(self.authed(server_api::misc::LastRefusalRequest {}))
            .await?
            .into_inner())
    }

    /// This player's search options, read (`set` false) or set (0.5.8's R10).
    pub async fn search_options(&self, set: bool, nearby_only: bool, prefer_dedicated: bool) -> std::result::Result<server_api::misc::SearchOptionsResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .search_options(self.authed(server_api::misc::SearchOptionsRequest {
                set,
                nearby_only,
                prefer_dedicated,
            }))
            .await?
            .into_inner())
    }

    /// The seat a lost connection left in a match, read or taken back (0.5.8's R12).
    pub async fn rejoin(&self, now: bool) -> std::result::Result<server_api::misc::RejoinResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .rejoin(self.authed(server_api::misc::RejoinRequest { now }))
            .await?
            .into_inner())
    }

    /// Players online and in matches (0.5.7's R15).
    pub async fn online_counts(&self) -> std::result::Result<server_api::misc::OnlineCountsResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .online_counts(self.authed(server_api::misc::OnlineCountsRequest {}))
            .await?
            .into_inner())
    }

    /// Match hours and stones of players by name, with the server's bands (R2, 0.5.7's R16).
    pub async fn player_hours(&self, names: Vec<String>) -> std::result::Result<server_api::misc::PlayerHoursResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .player_hours(self.authed(server_api::misc::PlayerHoursRequest { names }))
            .await?
            .into_inner())
    }

    /// Each player's connection in a room this player is in (0.5.7, for a lobby list).
    pub async fn room_connections(&self, room: u32) -> std::result::Result<server_api::misc::RoomConnectionsResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .room_connections(self.authed(server_api::misc::RoomConnectionsRequest { room }))
            .await?
            .into_inner())
    }

    /// The beta's info, as the overlay's Beta tab asks it (BP16).
    pub async fn beta_info(&self) -> std::result::Result<server_api::misc::BetaInfoResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .beta_info(self.authed(server_api::misc::BetaInfoRequest::default()))
            .await?
            .into_inner())
    }

    /// A bug report or after-match answers from the game (BP13, BP15).
    pub async fn beta_report(&self, report: server_api::misc::BetaReportRequest) -> std::result::Result<(), tonic::Status> {
        MiscClient::new(self.api.clone()).beta_report(self.authed(report)).await?;
        Ok(())
    }

    /// A crash of the game, as its add-on tells it at the next start.
    pub async fn crash(&self, crash: server_api::misc::CrashRequest) -> std::result::Result<(), tonic::Status> {
        MiscClient::new(self.api.clone()).crash(self.authed(crash)).await?;
        Ok(())
    }

    pub async fn recording(&self, data: Vec<u8>) -> std::result::Result<String, tonic::Status> {
        let answer = MiscClient::new(self.api.clone())
            .recording(self.authed(server_api::misc::RecordingRequest { data }))
            .await?;
        Ok(answer.into_inner().id)
    }

    /// What the add-on's fair-play checks found (F7, F8).
    pub async fn fair_play_check(&self, check: &str, detail: &str, value: f64) -> std::result::Result<(), tonic::Status> {
        MiscClient::new(self.api.clone())
            .fair_play_check(self.authed(server_api::misc::FairPlayCheckRequest {
                check: check.into(),
                detail: detail.into(),
                value,
                wine: false,
            }))
            .await?;
        Ok(())
    }

    /// Who this player can report: in their match, or lately (F5).
    pub async fn match_players(&self) -> std::result::Result<Vec<server_api::misc::MatchPlayer>, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .match_players(self.authed(server_api::misc::MatchPlayersRequest {}))
            .await?
            .into_inner()
            .players)
    }

    /// Reports player `id` (F5): the report's id.
    pub async fn report_player(&self, id: u32, reason: &str, text: &str) -> std::result::Result<String, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .report_player(self.authed(server_api::misc::ReportPlayerRequest {
                id: id.to_string(),
                reason: reason.into(),
                text: text.into(),
                chat_lines: Vec::new(),
            }))
            .await?
            .into_inner()
            .id)
    }

    pub async fn match_state(&self, under_way: bool, state: &str) -> std::result::Result<(), tonic::Status> {
        MiscClient::new(self.api.clone())
            .match_state(self.authed(server_api::misc::MatchStateRequest {
                under_way,
                state: state.into(),
                settings: Default::default(),
                team: Vec::new(),
                peer: 0,
                weapons: Default::default(),
                round_result: Default::default(),
                xp: 0,
            }))
            .await?;
        Ok(())
    }

    /// Sends the game's diagnostic lines, as the hooks DLL does; answers how many were kept.
    pub async fn client_log(&self, lines: Vec<server_api::misc::ClientLogLine>) -> std::result::Result<u32, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .client_log(self.authed(server_api::misc::ClientLogRequest {
                lines,
                dropped: 0,
                full_logs: false,
            }))
            .await?
            .into_inner()
            .kept)
    }

    /// Sends no lines, saying the player agreed to send the game's log when something goes
    /// wrong, as the hooks DLL does for them; answers what the server asked for.
    pub async fn client_log_agreeing(&self) -> std::result::Result<server_api::misc::ClientLogResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .client_log(self.authed(server_api::misc::ClientLogRequest {
                lines: vec![],
                dropped: 0,
                full_logs: true,
            }))
            .await?
            .into_inner())
    }

    /// Says the game is closing normally, as the hooks DLL does from `UPLAY_Quit`.
    pub async fn closing(&self) -> std::result::Result<(), tonic::Status> {
        MiscClient::new(self.api.clone()).closing(self.authed(server_api::misc::ClosingRequest {})).await?;
        Ok(())
    }

    /// Sends a report, as the launcher does after a game; answers its id.
    pub async fn report(&self, report: server_api::misc::ReportRequest) -> std::result::Result<String, tonic::Status> {
        Ok(MiscClient::new(self.api.clone()).report(self.authed(report)).await?.into_inner().id)
    }

    /// Unlinks this account from its identity.
    pub async fn unlink(&self) -> std::result::Result<(), tonic::Status> {
        FriendsClient::new(self.api.clone())
            .unlink_identity(self.authed(server_api::friends::UnlinkIdentityRequest {}))
            .await?;
        Ok(())
    }

    /// Chat's status for this player (`Chat.Status`).
    pub async fn chat_status(&self) -> std::result::Result<server_api::chat::StatusResponse, tonic::Status> {
        Ok(server_api::chat::chat_client::ChatClient::new(self.api.clone())
            .status(self.authed(server_api::chat::StatusRequest {}))
            .await?
            .into_inner())
    }

    /// Sends a chat message: to a room, or (`to`, an identity) a friend.
    pub async fn chat_send(&self, room: server_api::chat::Room, to: &str, text: &str) -> std::result::Result<server_api::chat::SendResponse, tonic::Status> {
        Ok(server_api::chat::chat_client::ChatClient::new(self.api.clone())
            .send(self.authed(server_api::chat::SendRequest {
                room: room.into(),
                to: to.into(),
                text: text.into(),
                from_game: false,
            }))
            .await?
            .into_inner())
    }

    /// Waits for chat messages after `after`, until one with `body` comes or `wait` runs out:
    /// the bodies seen.
    pub async fn chat_wait_for(&self, after: i64, body: &str, wait: Duration) -> Result<Vec<String>> {
        let seen = self.chat_wait_until(after, wait, |m| m.body == body).await?;
        Ok(seen.into_iter().map(|m| m.body).collect())
    }

    /// Waits for chat messages after `after`, until one that `done` likes comes or `wait` runs
    /// out: the messages seen.
    pub async fn chat_wait_until(&self, after: i64, wait: Duration, done: impl Fn(&server_api::chat::Message) -> bool) -> Result<Vec<server_api::chat::Message>> {
        let deadline = tokio::time::Instant::now() + wait;
        let mut seen = Vec::new();
        let mut after = after;
        while tokio::time::Instant::now() < deadline {
            let left = deadline - tokio::time::Instant::now();
            let mut client = server_api::chat::chat_client::ChatClient::new(self.api.clone());
            let Ok(answer) = tokio::time::timeout(
                left,
                client.wait(self.authed(server_api::chat::WaitRequest {
                    after,
                    wait_seconds: 0,
                    events: false,
                    after_event: 0,
                })),
            )
            .await
            else {
                break;
            };
            let answer = answer?.into_inner();
            after = answer.last.max(after);
            seen.extend(answer.messages);
            if seen.iter().any(&done) {
                break;
            }
        }
        Ok(seen)
    }

    /// The friends this player can message, with their identities.
    pub async fn chat_friends(&self) -> std::result::Result<Vec<server_api::chat::ChatFriend>, tonic::Status> {
        Ok(server_api::chat::chat_client::ChatClient::new(self.api.clone())
            .friends(self.authed(server_api::chat::Empty {}))
            .await?
            .into_inner()
            .friends)
    }

    /// Deletes one of this player's chat messages.
    pub async fn chat_delete(&self, id: i64) -> std::result::Result<(), tonic::Status> {
        server_api::chat::chat_client::ChatClient::new(self.api.clone())
            .delete(self.authed(server_api::chat::MessageRequest { id, why: String::new() }))
            .await?;
        Ok(())
    }

    /// Polls events as a game that shows notices in its overlay (0.4.4 and later) does, until
    /// a notice comes: its title and text.
    pub async fn poll_notice(&self, wait: Duration) -> Result<Option<(String, String)>> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let resp = MiscClient::new(self.api.clone())
                .event(self.authed(server_api::misc::EventRequest { notices: true }))
                .await?
                .into_inner();
            if let Some(notice) = resp.notice {
                return Ok(Some((notice.title, notice.text)));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Waits for a friend event (a request or an accepted one): its kind
    /// and who from.
    pub async fn poll_friend_event(&self, wait: Duration) -> Result<Option<(server_api::misc::friend_event::Kind, String)>> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let resp = MiscClient::new(self.api.clone())
                .event(self.authed(server_api::misc::EventRequest { notices: false }))
                .await?
                .into_inner();
            if let Some(event) = resp.friend {
                let from = event.from.as_ref().map(|u| u.username.clone()).unwrap_or_default();
                return Ok(Some((event.kind(), from)));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Waits for a notification the server pushes to this player.
    pub async fn wait_notification(&mut self, wait: Duration) -> Result<Option<NotificationEvent>> {
        match self.secure.wait_request(NOTIFICATION_PROTOCOL, PROCESS_NOTIFICATION_EVENT, wait).await? {
            Some(req) => Ok(Some(NotificationEvent::decode(&req.parameters)?)),
            None => Ok(None),
        }
    }

    /// This game's connection id on the secure server (Register, as the game does at the
    /// start): what other players' games name it by (RVCID) in probe requests.
    pub async fn connection_id(&mut self) -> Result<u32> {
        use sc_bl_protocols::secure_connection_service::secure_connection_protocol as sc;
        let resp: sc::RegisterResponse = decode(
            &self
                .secure
                .call(
                    sc::SECURE_CONNECTION_PROTOCOL_ID,
                    sc::SecureConnectionProtocolMethod::Register as u32,
                    sc::RegisterRequest { vec_my_urls: vec![] }.to_bytes(),
                )
                .await?,
        )?;
        Ok(resp.pid_connection_id)
    }

    /// Asks the server to have the games on these connections (ids from
    /// [`Self::connection_id`]) probe this one at `station` (RequestProbeInitiationExt, as the
    /// game asks before it connects to another player's).
    pub async fn request_probes(&mut self, station: &str, targets: &[u32]) -> Result<()> {
        use sc_bl_protocols::nat_traversal::nat_traversal_protocol as nt;
        let url = |s: &str| s.parse::<StationURL>().map_err(|e| eyre!("{s}: {e:?}"));
        let request = nt::RequestProbeInitiationExtRequest {
            url_target_list: QList(
                targets
                    .iter()
                    .map(|t| url(&format!("udp:/address=127.0.0.1;port=13000;RVCID={t}")))
                    .collect::<Result<_>>()?,
            ),
            url_station_to_probe: url(station)?,
        };
        self.secure
            .call(
                nt::NAT_TRAVERSAL_PROTOCOL_ID,
                nt::NatTraversalProtocolMethod::RequestProbeInitiationExt as u32,
                request.to_bytes(),
            )
            .await?;
        Ok(())
    }

    /// Waits for the server telling this game to probe another (InitiateProbe): the station
    /// it's told to send to.
    pub async fn wait_probe(&mut self, wait: Duration) -> Result<Option<String>> {
        use sc_bl_protocols::nat_traversal::nat_traversal_protocol as nt;
        match self
            .secure
            .wait_request(nt::NAT_TRAVERSAL_PROTOCOL_ID, nt::NatTraversalProtocolMethod::InitiateProbe as u32, wait)
            .await?
        {
            Some(req) => Ok(Some(decode::<nt::InitiateProbeRequest>(&req.parameters)?.url_station_to_probe.to_string())),
            None => Ok(None),
        }
    }

    /// Leaves the secure server (the game closing).
    pub async fn disconnect(self) -> Result<()> {
        self.secure.disconnect().await
    }
}

/// A NotificationEvent the server pushes (protocol 14). Decoded here because
/// sc_bl_protocols' protocol_foundation feature doesn't build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEvent {
    pub pid_source: u32,
    pub ui_type: u32,
    pub ui_param_1: u32,
    pub ui_param_2: u32,
    pub str_param: String,
    pub ui_param_3: u32,
}

impl NotificationEvent {
    fn decode(data: &[u8]) -> Result<Self> {
        let mut s = ReadStream::from_bytes(data);
        let mut next = || -> Result<u32> { s.read::<u32>().map_err(|e| eyre!("{e:?}")) };
        let (pid_source, ui_type, ui_param_1, ui_param_2) = (next()?, next()?, next()?, next()?);
        let str_param: String = s.read().map_err(|e| eyre!("{e:?}"))?;
        let ui_param_3: u32 = s.read().map_err(|e| eyre!("{e:?}"))?;
        Ok(Self {
            pid_source,
            ui_type,
            ui_param_1,
            ui_param_2,
            str_param,
            ui_param_3,
        })
    }
}

/// Which places of a leaderboard to read.
pub enum Places<'a> {
    /// From a rank (1 is the top), this many.
    From(u32, u32),
    /// Around a player, this many.
    Around(u32, u32),
    /// These players'.
    Of(&'a [u32]),
}

fn key(session_id: u32) -> GameSessionKey {
    GameSessionKey {
        type_id: SESSION_TYPE,
        session_id,
    }
}

/// A player signed in to the API only, as the launcher is: no game connection, so it can act
/// for an account whose real game is running (gamebox: friends and invitations for copies of
/// the game).
pub struct ApiPlayer {
    pub name: String,
    api: Channel,
    token: String,
}

impl ApiPlayer {
    /// Signs in as the launcher does.
    pub async fn sign_in(server: IpAddr, name: &str, password: &str) -> Result<Self> {
        let (api, login) = api_sign_in(server, name, password, LAUNCHER_CLIENT).await?;
        Ok(Self {
            name: name.into(),
            api,
            token: login.token,
        })
    }

    fn authed<T>(&self, msg: T) -> tonic::Request<T> {
        let mut req = tonic::Request::new(msg);
        req.metadata_mut().insert("authorization", MetadataValue::try_from(self.token.as_str()).expect("token"));
        req
    }

    /// A friend change towards `name` ("request", "accept", ...), as the overlay makes it.
    pub async fn friend_change(&self, change: &str, name: &str) -> std::result::Result<server_api::friends::Relation, tonic::Status> {
        let mut c = FriendsClient::new(self.api.clone());
        let req = self.authed(server_api::friends::TargetRequest {
            id: String::new(),
            username: name.into(),
            identity: String::new(),
        });
        let resp = match change {
            "request" => c.request(req).await?,
            "accept" => c.accept(req).await?,
            "remove" => c.remove(req).await?,
            other => return Err(tonic::Status::invalid_argument(format!("no change {other}"))),
        };
        Ok(resp.into_inner().relation())
    }

    /// Friends as the friend list shows them: (name, online).
    pub async fn friends(&self) -> Result<Vec<(String, bool)>> {
        let resp = FriendsClient::new(self.api.clone())
            .list(self.authed(server_api::friends::ListRequest {}))
            .await?
            .into_inner();
        Ok(resp.friends.into_iter().map(|f| (f.username, f.is_online)).collect())
    }

    /// In line for a match under way or full (or out of it), as the launcher's Matches does
    /// while it waits (`QueueRoom`).
    pub async fn queue_room(&self, room: u32, on: bool) -> std::result::Result<server_api::friends::QueueRoomResponse, tonic::Status> {
        Ok(FriendsClient::new(self.api.clone())
            .queue_room(self.authed(server_api::friends::QueueRoomRequest { room, on }))
            .await?
            .into_inner())
    }

    /// Joins a public match by its room, as the launcher's Matches tab does: the server has its
    /// host invite this player's game (which takes it by itself with AutoJoinInvite).
    pub async fn join_room(&self, room: u32) -> std::result::Result<server_api::friends::JoinNowResponse, tonic::Status> {
        Ok(FriendsClient::new(self.api.clone())
            .join_room(self.authed(server_api::friends::JoinRoomRequest { room, direct: false }))
            .await?
            .into_inner())
    }

    /// Sends a chat message as the launcher does: to a room, or (`to`, an identity) a friend.
    pub async fn chat_send(&self, room: server_api::chat::Room, to: &str, text: &str) -> std::result::Result<server_api::chat::SendResponse, tonic::Status> {
        Ok(server_api::chat::chat_client::ChatClient::new(self.api.clone())
            .send(self.authed(server_api::chat::SendRequest {
                room: room.into(),
                to: to.into(),
                text: text.into(),
                from_game: false,
            }))
            .await?
            .into_inner())
    }

    /// The launcher's New match (or, `on` false, taking it back): this player's searches find
    /// nothing until they host. The seconds it holds.
    pub async fn new_match(&self, on: bool) -> std::result::Result<u32, tonic::Status> {
        Ok(FriendsClient::new(self.api.clone())
            .new_match(self.authed(server_api::friends::NewMatchRequest { on }))
            .await?
            .into_inner()
            .seconds)
    }

    /// Why this player's last sign-in was refused or session ended (0.5.8's R17).
    pub async fn last_refusal(&self) -> std::result::Result<server_api::misc::LastRefusalResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .last_refusal(self.authed(server_api::misc::LastRefusalRequest {}))
            .await?
            .into_inner())
    }

    /// This player's search options (0.5.8's R10).
    pub async fn search_options(&self) -> std::result::Result<server_api::misc::SearchOptionsResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .search_options(self.authed(server_api::misc::SearchOptionsRequest::default()))
            .await?
            .into_inner())
    }

    /// The seat a lost connection left in a match, read or taken back (0.5.8's R12).
    pub async fn rejoin(&self, now: bool) -> std::result::Result<server_api::misc::RejoinResponse, tonic::Status> {
        Ok(MiscClient::new(self.api.clone())
            .rejoin(self.authed(server_api::misc::RejoinRequest { now }))
            .await?
            .into_inner())
    }

    /// The public matches as the launcher's Matches tab gets them.
    pub async fn lobbies(&self) -> Result<server_api::friends::LobbiesResponse> {
        Ok(FriendsClient::new(self.api.clone())
            .lobbies(self.authed(server_api::friends::LobbiesRequest {}))
            .await?
            .into_inner())
    }

    /// Invites a friend (by account name) to this player's game, as the overlay's Invite does.
    pub async fn invite(&self, friend: &str) -> std::result::Result<(), tonic::Status> {
        FriendsClient::new(self.api.clone())
            .invite(self.authed(server_api::friends::InviteRequest { id: friend.into() }))
            .await?;
        Ok(())
    }
}

/// A tunnel to a server or relay, as the add-on opens one for a player whose UDP is blocked or
/// who signs in through their relay (0.5.2's T, 0.5.5's SR): one WebSocket, its first message the
/// proof of the name, then each datagram framed with its service. The game's sockets talk to the
/// local ones here as they would to the services; what comes back goes to whoever last sent.
pub struct Tunnel {
    pub login: SocketAddr,
    pub secure: SocketAddr,
    pub helper: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Opens a tunnel at `url` (`ws://HOST/tunnel`), proving the name with `proof` (a signed probe,
/// or at a relay a signed relay pass: [`pass_message`]).
pub async fn open_tunnel(url: &str, proof: &[u8]) -> Result<Tunnel> {
    use futures_util::SinkExt;
    use futures_util::StreamExt;
    use nat_proto::tunnel;
    use tokio_tungstenite::tungstenite::Message as Ws;
    let (ws, _) = if url.starts_with("wss://") {
        // A real relay's Caddy (the test network): TLS with the usual web roots, as the add-on.
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tls = tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(config));
        tokio_tungstenite::connect_async_tls_with_config(url, None, false, Some(tls)).await?
    } else {
        tokio_tungstenite::connect_async(url).await?
    };
    let (mut sink, mut stream) = ws.split();
    sink.send(Ws::Binary(tunnel::frame(tunnel::AUTH, proof).into())).await?;
    let mut socks = Vec::new();
    for _ in 0..3 {
        socks.push(std::sync::Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await?));
    }
    let (login, secure, helper) = (socks[0].local_addr()?, socks[1].local_addr()?, socks[2].local_addr()?);
    let services = [tunnel::LOGIN, tunnel::SECURE, tunnel::HELPER];
    let task = tokio::spawn(async move {
        let mut clients: [Option<SocketAddr>; 3] = [None; 3];
        let (mut b0, mut b1, mut b2) = ([0u8; 2048], [0u8; 2048], [0u8; 2048]);
        loop {
            let (i, got) = tokio::select! {
                message = stream.next() => {
                    match message {
                        Some(Ok(Ws::Binary(data))) => {
                            if let Some((service, datagram)) = tunnel::parse(&data) {
                                if let Some(i) = services.iter().position(|s| *s == service) {
                                    if let Some(to) = clients[i] {
                                        let _ = socks[i].send_to(datagram, to).await;
                                    }
                                }
                            }
                        }
                        Some(Ok(_)) => {}
                        _ => break,
                    }
                    continue;
                }
                r = socks[0].recv_from(&mut b0) => (0, r.map(|(n, from)| (b0[..n].to_vec(), from))),
                r = socks[1].recv_from(&mut b1) => (1, r.map(|(n, from)| (b1[..n].to_vec(), from))),
                r = socks[2].recv_from(&mut b2) => (2, r.map(|(n, from)| (b2[..n].to_vec(), from))),
            };
            let Ok((datagram, from)) = got else { continue };
            clients[i] = Some(from);
            if sink.send(Ws::Binary(tunnel::frame(services[i], &datagram).into())).await.is_err() {
                break;
            }
        }
    });
    Ok(Tunnel { login, secure, helper, task })
}
