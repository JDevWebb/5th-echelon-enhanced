use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use tower::ServiceExt as _;

use super::*;

struct Test {
    router: Router,
    c: Arc<Coordinator>,
    dir: std::path::PathBuf,
}

impl Drop for Test {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn start(name: &str) -> Test {
    // Each test its own folder, even two with the same name: one's clean-up removing the
    // other's database failed tests at random ("no such table").
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("fe-coord-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let c = Arc::new(Coordinator::open(&dir.join("c.db").to_string_lossy(), "TOKEN".into()).await.unwrap());
    Test {
        router: Arc::clone(&c)
            .router()
            .layer(axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from(([192, 0, 2, 1], 1)))),
        c,
        dir,
    }
}

impl Test {
    async fn call(&self, method: &str, path: &str, secret: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header("host", "coordinator.test");
        if let Some(s) = secret {
            req = req.header("authorization", format!("Bearer {s}"));
        }
        let req = req.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string()))).unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Joins as `server_id`, going by the host name `server_id` too.
    async fn join(&self, server_id: &str) -> String {
        let (status, v) = self.call("POST", "/v1/join", None, Some(json!({ "token": "TOKEN", "server_id": server_id }))).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let secret = v["secret"].as_str().unwrap().to_string();
        let (status, v) = self
            .call(
                "POST",
                "/v1/heartbeat",
                Some(&secret),
                Some(json!({ "name": server_id, "host": server_id, "names": [server_id], "listed": false })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        secret
    }

    async fn changes(&self, secret: &str, changes: Value) -> Vec<Value> {
        let (status, v) = self.call("POST", "/v1/changes", Some(secret), Some(json!({ "changes": changes }))).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        v["results"].as_array().unwrap().clone()
    }

    async fn relations(&self, secret: &str, global_id: &str) -> (StatusCode, Value) {
        self.call("GET", &format!("/v1/relations/{global_id}"), Some(secret), None).await
    }
}

fn link(who: &identity::Identity, host: &str, username: &str) -> Value {
    link_at(who, host, username, identity::now())
}

fn link_at(who: &identity::Identity, host: &str, username: &str, time: i64) -> Value {
    json!({ "op": "link", "global_id": who.global_id(), "username": username, "host": host, "time": time, "signature": who.sign_link(host, username, time) })
}

/// A heartbeat for the server `name` (its host the name in lower case), with these players online.
fn beat(name: &str, online: &[&identity::Identity]) -> Value {
    json!({ "name": name, "host": name.to_lowercase(), "region": "Oceania", "online": online.iter().map(|p| p.global_id()).collect::<Vec<_>>() })
}

/// `who`'s entry in a relations answer.
fn rel(v: &Value, who: &identity::Identity) -> Value {
    v["relations"].as_array().unwrap().iter().find(|r| r["other"] == json!(who.global_id())).cloned().unwrap()
}

#[tokio::test]
async fn a_database_a_newer_release_migrated_still_opens() {
    let t = start("newer").await;
    sqlx::query("INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (29991231000000, 'from a newer release', 1, x'00', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    Coordinator::open(&t.dir.join("c.db").to_string_lossy(), "TOKEN".into())
        .await
        .expect("the release before opens it");
}

#[tokio::test]
async fn joining_needs_the_token() {
    let t = start("join").await;
    let (status, _) = t.call("POST", "/v1/join", None, Some(json!({ "token": "WRONG", "server_id": "a" }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = t.call("POST", "/v1/heartbeat", Some("nope"), Some(json!({ "name": "A", "host": "a.example" }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let secret = t.join("server-a").await;
    let (status, _) = t
        .call("POST", "/v1/heartbeat", Some(&secret), Some(json!({ "name": "A", "host": "server-a", "listed": true })))
        .await;
    assert_eq!(status, StatusCode::OK);
    // Joining again as an existing server needs its current secret.
    let (status, _) = t.call("POST", "/v1/join", None, Some(json!({ "token": "TOKEN", "server_id": "server-a" }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "anyone with the token could take a member over");
    let (status, v) = t.call("POST", "/v1/join", Some(&secret), Some(json!({ "token": "TOKEN", "server_id": "server-a" }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn listings_are_checked() {
    let t = start("listing").await;
    let secret = t.join("server-a").await;
    for bad in [
        json!([]),
        json!("x"),
        json!({ "name": "A\u{7}", "host": "a.example" }),
        json!({ "name": "A\u{202e}B", "host": "a.example" }),
        json!({ "name": "A", "host": "a b" }),
        json!({ "name": "A", "host": "a.example", "ports": { "api": 0, "login": 1 } }),
        json!({ "name": "A", "host": "a.example", "ports": { "api": 80, "login": 1, "api_tls": 0 } }),
        json!({ "name": "A", "host": "a.example", "online": ["not-an-identity"] }),
    ] {
        let (status, _) = t.call("POST", "/v1/heartbeat", Some(&secret), Some(bad.clone())).await;
        assert!(status.is_client_error(), "{bad} was taken ({status})");
    }
    let (status, _) = t.call("GET", "/v1/servers", None, None).await;
    assert_eq!(status, StatusCode::OK, "the directory still answers");
}

#[tokio::test]
async fn a_server_only_uses_its_own_names() {
    let t = start("names-own").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    // B says it's server-a too: ignored, the name is A's.
    t.call("POST", "/v1/heartbeat", Some(&b), Some(json!({ "name": "B", "host": "server-b", "names": ["server-a"] })))
        .await;
    let kiwi = identity::Identity::generate();
    // A signature players made for A (server-a), brought by B.
    let r = t.changes(&b, json!([link(&kiwi, "server-a", "Kiwi")])).await;
    assert!(r[0]["error"].as_str().unwrap().contains("isn't one of this server's names"), "{r:?}");
    let r = t.changes(&a, json!([link(&kiwi, "server-a", "Kiwi")])).await;
    assert!(r[0].get("error").is_none(), "{r:?}");
}

#[tokio::test]
async fn directory_lists_live_listed_servers_busiest_first() {
    let t = start("directory").await;
    for (id, players, listed) in [("quiet", 1, true), ("busy", 40, true), ("hidden", 99, false)] {
        let secret = t.join(id).await;
        t.call(
            "POST",
            "/v1/heartbeat",
            Some(&secret),
            Some(json!({ "name": id, "host": id, "listed": listed, "players_online": players })),
        )
        .await;
    }
    t.join("never-heard-from").await;
    let (_, v) = t.call("GET", "/v1/servers", None, None).await;
    let names: Vec<&str> = v["servers"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["busy", "quiet"]);
    assert_eq!(v["servers"][0]["id"], "busy");
}

/// The matchmaking server's other names are listed with it (global matchmaking: launchers of
/// a server that moved follow to its record, one of its names, not its host), only public
/// domain names, and only for the server the operator named the matchmaking server: names are
/// recorded first come, unchecked, so another member's aren't listed (it could claim a name it
/// controls and send its players there).
#[tokio::test]
async fn the_directory_lists_the_matchmaking_servers_other_names() {
    let t = start("also").await;
    let (mm, relay) = (t.join("mm").await, t.join("relay").await);
    let beat = |host: &str, names: &[&str]| json!({ "name": host, "host": host, "names": names });
    t.call(
        "POST",
        "/v1/heartbeat",
        Some(&mm),
        Some(beat("mm.example.net", &["match.example.net", "203.0.113.7", "box.lan", "router.local"])),
    )
    .await;
    t.call(
        "POST",
        "/v1/heartbeat",
        Some(&relay),
        Some(beat("eu1.example.net", &["match.example.net", "evil.example.org"])),
    )
    .await;
    let also = |v: &Value, id: &str| v["servers"].as_array().unwrap().iter().find(|s| s["id"] == id).map(|s| s["also"].clone()).unwrap();
    let (_, v) = t.call("GET", "/v1/servers", None, None).await;
    assert_eq!(also(&v, "mm"), Value::Null, "no matchmaking server named yet: {v}");
    t.c.set_matchmaking_server("mm");
    let (_, v) = t.call("GET", "/v1/servers", None, None).await;
    assert_eq!(also(&v, "mm"), json!(["match.example.net"]), "public names only, not its host: {v}");
    assert_eq!(also(&v, "relay"), Value::Null, "another member's names aren't vouched for: {v}");
}

/// The network's NAT helpers and relays (global matchmaking): every member running one is in
/// `helpers`, a relay-only member too (listed or not); a relay is never a place to play, so it
/// stays out of `servers`; a relay on a private address, or one that doesn't read, is left out.
#[tokio::test]
async fn the_directory_lists_the_networks_relays() {
    let t = start("helpers").await;
    let relay = |ip: &str| json!({ "ip": ip, "port": 21128, "ports": [40000, 40999] });
    for (id, role, listed, relay) in [
        ("game", "game", true, relay("1.2.3.4")),
        ("relay", "relay", false, relay("5.6.7.8")),
        ("private", "game", true, relay("192.168.1.20")),
        ("broken", "game", true, json!({ "ip": "9.9.9.9", "port": 21128, "ports": [40999, 40000] })),
        ("unlisted", "game", false, relay("9.9.9.10")),
    ] {
        let secret = t.join(id).await;
        let (status, v) = t
            .call(
                "POST",
                "/v1/heartbeat",
                Some(&secret),
                Some(json!({ "name": id, "host": id, "listed": listed, "role": role, "relay": relay })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{v}");
    }
    let old = t.join("old").await;
    t.call("POST", "/v1/heartbeat", Some(&old), Some(json!({ "name": "old", "host": "old", "listed": true })))
        .await;
    let (_, v) = t.call("GET", "/v1/servers", None, None).await;
    let mut servers: Vec<&str> = v["servers"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
    servers.sort_unstable();
    assert_eq!(servers, ["broken", "game", "old", "private"], "a relay is no place to play");
    let helpers: Vec<(&str, &str, &str)> = v["helpers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h["id"].as_str().unwrap(), h["role"].as_str().unwrap(), h["ip"].as_str().unwrap()))
        .collect();
    assert_eq!(helpers.len(), 2, "{helpers:?}");
    assert!(helpers.contains(&("game", "game", "1.2.3.4")) && helpers.contains(&("relay", "relay", "5.6.7.8")));
}

/// Members running a helper get a link to each other in their heartbeats: the same key both
/// ways, a different one per pair, flagged when the other end is the matchmaking server; a
/// member without a helper gets none, and keys never reach the public directory.
#[tokio::test]
async fn members_with_helpers_get_a_key_per_link() {
    let t = start("links").await;
    // Its operator says which member is the matchmaking server; a member saying so of itself
    // (eu, below) isn't taken.
    t.c.set_matchmaking_server("mm");
    let relay = |ip: &str| json!({ "ip": ip, "port": 21128, "ports": [40000, 40999] });
    let mut secrets = std::collections::HashMap::new();
    for (id, body) in [
        ("mm", json!({ "name": "mm", "host": "mm", "relay": relay("1.2.3.4"), "matchmaking": true })),
        ("syd", json!({ "name": "syd", "host": "syd", "role": "relay", "listed": false, "relay": relay("5.6.7.8") })),
        ("eu", json!({ "name": "eu", "host": "eu", "relay": relay("9.9.9.9"), "matchmaking": true })),
        ("lan", json!({ "name": "lan", "host": "lan" })),
    ] {
        let secret = t.join(id).await;
        t.call("POST", "/v1/heartbeat", Some(&secret), Some(body)).await;
        secrets.insert(id, secret);
    }
    let links = |id: &'static str| {
        let secret = secrets[id].clone();
        let t = &t;
        async move {
            let (_, v) = t.call("POST", "/v1/heartbeat", Some(&secret), Some(json!({ "name": id, "host": id, "relay": if id == "lan" { Value::Null } else { json!({ "ip": "1.1.1.1", "port": 21128, "ports": [40000, 40999] }) }, "role": if id == "syd" { "relay" } else { "game" }, "listed": id != "syd", "matchmaking": id == "mm" }))).await;
            v["links"].clone()
        }
    };
    let (syd, mm, lan) = (links("syd").await, links("mm").await, links("lan").await);
    let key = |links: &Value, to: &str| links.as_array().unwrap().iter().find(|l| l["id"] == to).map(|l| l["key"].as_str().unwrap().to_string());
    assert!(key(&syd, "mm").is_some() && key(&syd, "mm") == key(&mm, "syd"), "the same key both ways: {syd} {mm}");
    assert_ne!(key(&syd, "mm"), key(&syd, "eu"), "a key per pair");
    assert!(key(&syd, "syd").is_none(), "no link to itself");
    assert!(syd.as_array().unwrap().iter().any(|l| l["id"] == "mm" && l["matchmaking"] == true));
    assert!(
        syd.as_array().unwrap().iter().any(|l| l["id"] == "eu" && l["matchmaking"] == false),
        "a member can't make itself the matchmaking server"
    );
    assert!(lan.is_null(), "a member without a helper gets no links: {lan}");
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert!(!dir.to_string().contains("\"key\""), "keys stay out of the directory");
    // A member that joins again (new credentials) gets new keys, and its peers with it.
    let before = key(&syd, "eu");
    let (status, v) = t.call("POST", "/v1/join", Some(&secrets["eu"]), Some(json!({ "token": "TOKEN", "server_id": "eu" }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let syd = links("syd").await;
    assert!(key(&syd, "eu").is_some() && key(&syd, "eu") != before, "keys follow a member's credentials");
}

#[tokio::test]
async fn the_directory_carries_a_rollout_through_its_stages() {
    let t = start("rollout").await;
    let beat = |id: &str, version: &str, players: u32| json!({ "name": id, "host": id, "listed": true, "auto_update": true, "version": version, "players_online": players });
    let (quiet, busy) = (t.join("quiet").await, t.join("busy").await);
    t.call("POST", "/v1/heartbeat", Some(&quiet), Some(beat("quiet", "1.0.0", 0))).await;
    t.call("POST", "/v1/heartbeat", Some(&busy), Some(beat("busy", "1.0.0", 3))).await;
    let rollout = || async { t.call("GET", "/v1/servers", None, None).await.1 };
    assert!(rollout().await.get("rollout").is_none(), "nothing going out");
    update_window(&t, None).await;

    // Canary: the quietest server first.
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    let v = rollout().await;
    let r = &v["rollout"];
    assert_eq!(
        (r["release"].as_str(), r["stage"].as_str(), r["canary"].as_str()),
        (Some("1.1.0"), Some("canary"), Some("quiet"))
    );
    assert_eq!(
        (r["healthy_for"].as_i64(), r["quiet_wait"].as_i64(), r["windows"].as_bool()),
        (Some(600), Some(0), Some(true)),
        "in an update window: no wait for players, who were told when"
    );
    let started = r["stage_started"].as_i64().unwrap();
    assert!((identity::now() - started).abs() < 5, "Unix seconds, now");
    // Each server's version and players stay in its listing.
    let busy_listing = v["servers"].as_array().unwrap().iter().find(|s| s["id"] == "busy").cloned().unwrap();
    assert_eq!((busy_listing["version"].as_str(), busy_listing["players_online"].as_u64()), (Some("1.0.0"), Some(3)));

    // Verifying: the canary runs it.
    t.call("POST", "/v1/heartbeat", Some(&quiet), Some(beat("quiet", "1.1.0", 0))).await;
    t.c.tick_rollout().await.unwrap();
    assert_eq!(rollout().await["rollout"]["stage"], "verifying");

    // Rolling: healthy long enough.
    sqlx::query("UPDATE rollout SET stage_since = stage_since - 601").execute(&t.c.pool).await.unwrap();
    t.call("POST", "/v1/heartbeat", Some(&quiet), Some(beat("quiet", "1.1.0", 0))).await;
    t.c.tick_rollout().await.unwrap();
    assert_eq!(rollout().await["rollout"]["stage"], "rolling");

    // Paused: not shown.
    t.c.set_paused(true).await.unwrap();
    assert!(rollout().await.get("rollout").is_none(), "paused");
    t.c.set_paused(false).await.unwrap();

    // Done: every server runs it, and the directory says nothing more.
    t.call("POST", "/v1/heartbeat", Some(&busy), Some(beat("busy", "1.1.0", 3))).await;
    t.c.tick_rollout().await.unwrap();
    assert!(rollout().await.get("rollout").is_none(), "done");
}

/// An update window under way for the next hour, for `server` or (None) the whole network:
/// the rollout may update servers in it.
async fn update_window(t: &Test, server: Option<&str>) {
    let now = identity::now();
    sqlx::query("INSERT INTO maintenance (server_id, starts, ends, note, created_by, created_at, kind) VALUES (?, ?, ?, '', 'test', ?, 'update')")
        .bind(server)
        .bind(now - 60)
        .bind(now + 3600)
        .bind(now)
        .execute(&t.c.pool)
        .await
        .unwrap();
}

/// A heartbeat from a server that installs updates (unless `manual`), and what the
/// coordinator answers it to install, if anything.
async fn heartbeat_asks(t: &Test, secret: &str, id: &str, version: &str, players: u32, manual: bool) -> Option<String> {
    let body = json!({ "name": id, "host": id, "listed": true, "auto_update": !manual, "version": version, "players_online": players });
    // More heartbeats than a server may send in a minute: the limit isn't what's tested here.
    t.c.heartbeats.seen.lock().unwrap().clear();
    let (status, answer) = t.call("POST", "/v1/heartbeat", Some(secret), Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer["update"]["version"].as_str().map(str::to_string)
}

async fn stage(t: &Test) -> (String, String) {
    let r = t.c.rollout().await.unwrap();
    (r.stage, r.note)
}

#[tokio::test]
async fn heartbeats_tell_each_server_when_to_update() {
    let t = start("rollout-asks").await;
    let (quiet, busy, manual) = (t.join("quiet").await, t.join("busy").await, t.join("manual").await);
    heartbeat_asks(&t, &quiet, "quiet", "1.0.0", 0, false).await;
    heartbeat_asks(&t, &busy, "busy", "1.0.0", 3, false).await;
    heartbeat_asks(&t, &manual, "manual", "1.0.0", 0, true).await;
    update_window(&t, None).await;
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    assert_eq!(t.c.rollout().await.unwrap().previous.as_deref(), Some("1.0.0"), "what the network ran");

    // The canary (the quietest that installs updates) is asked; nobody else yet.
    assert_eq!(heartbeat_asks(&t, &quiet, "quiet", "1.0.0", 0, false).await.as_deref(), Some("1.1.0"));
    assert_eq!(heartbeat_asks(&t, &busy, "busy", "1.0.0", 3, false).await, None);
    assert_eq!(
        heartbeat_asks(&t, &manual, "manual", "1.0.0", 0, true).await,
        None,
        "a server that doesn't install updates is never picked"
    );

    // Verifying: nobody else is asked while the canary proves it.
    assert_eq!(heartbeat_asks(&t, &quiet, "quiet", "1.1.0", 0, false).await, None, "it runs it already");
    t.c.tick_rollout().await.unwrap();
    assert_eq!(stage(&t).await.0, "verifying");
    assert_eq!(heartbeat_asks(&t, &busy, "busy", "1.0.0", 3, false).await, None);

    // Rolling: in the update window, at once, players on or not (they were told when).
    sqlx::query("UPDATE rollout SET stage_since = stage_since - 601").execute(&t.c.pool).await.unwrap();
    t.c.tick_rollout().await.unwrap();
    assert_eq!(stage(&t).await.0, "rolling");
    assert_eq!(heartbeat_asks(&t, &busy, "busy", "1.0.0", 3, false).await.as_deref(), Some("1.1.0"), "in its window");
    // Offered to a server that doesn't install updates too: its own setting declines it
    // (dedicated_server's self_update::request), and it can update by hand.
    assert_eq!(heartbeat_asks(&t, &manual, "manual", "1.0.0", 0, true).await.as_deref(), Some("1.1.0"));

    // Done once every server that installs updates runs it (the manual one aside).
    heartbeat_asks(&t, &busy, "busy", "1.1.0", 3, false).await;
    t.c.tick_rollout().await.unwrap();
    assert_eq!(stage(&t).await.0, "done");
    // Paused or halted: nobody is asked.
    t.c.set_paused(true).await.unwrap();
    assert_eq!(heartbeat_asks(&t, &manual, "manual", "1.0.0", 0, false).await, None, "paused");
    t.c.set_paused(false).await.unwrap();
    t.c.halt("an admin's test").await.unwrap();
    assert_eq!(heartbeat_asks(&t, &manual, "manual", "1.0.0", 0, false).await, None, "halted");
    assert_eq!(stage(&t).await, ("halted".to_string(), "an admin's test".to_string()));
}

/// Global matchmaking: a relay alone is never the canary (it has no players to prove a release
/// with); in the rolling stage it updates only when it relays nobody; and the network's
/// matchmaking server goes last, once every other member runs the release.
#[tokio::test]
async fn rollouts_know_relays_and_the_matchmaking_server() {
    let t = start("rollout-roles").await;
    t.c.set_matchmaking_server("mm");
    let beat = |secret: String, id: &'static str, version: &'static str, relay: bool, relayed: u32| {
        let t = &t;
        async move {
            let body = json!({ "name": id, "host": id, "listed": !relay, "auto_update": true, "version": version,
                "players_online": if relay { 0 } else { 5 }, "role": if relay { "relay" } else { "game" }, "relayed": relayed });
            t.c.heartbeats.seen.lock().unwrap().clear();
            let (status, answer) = t.call("POST", "/v1/heartbeat", Some(&secret), Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            answer["update"]["version"].as_str().map(str::to_string)
        }
    };
    let (mm, game, syd) = (t.join("mm").await, t.join("game").await, t.join("syd").await);
    beat(mm.clone(), "mm", "1.0.0", false, 0).await;
    beat(game.clone(), "game", "1.0.0", false, 0).await;
    beat(syd.clone(), "syd", "1.0.0", true, 3).await;
    update_window(&t, None).await;
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    // The quietest is the relay (no players), but it's never the canary.
    assert_eq!(beat(syd.clone(), "syd", "1.0.0", true, 3).await, None, "a relay alone isn't the canary");
    let canary = t.c.rollout().await.unwrap().canary;
    assert!(canary.as_deref() == Some("game") || canary.as_deref() == Some("mm"), "{canary:?}");
    // Straight to rolling.
    sqlx::query("UPDATE rollout SET stage = 'rolling', stage_since = ?")
        .bind(identity::now())
        .execute(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(beat(syd.clone(), "syd", "1.0.0", true, 3).await, None, "a relay carrying players waits");
    assert_eq!(beat(syd.clone(), "syd", "1.0.0", true, 0).await.as_deref(), Some("1.1.0"), "then, carrying nobody, updates");
    assert_eq!(beat(mm.clone(), "mm", "1.0.0", false, 0).await, None, "the matchmaking server waits for the others");
    beat(game.clone(), "game", "1.1.0", false, 0).await;
    beat(syd.clone(), "syd", "1.1.0", true, 0).await;
    assert_eq!(beat(mm.clone(), "mm", "1.0.0", false, 0).await.as_deref(), Some("1.1.0"), "then last");
}

/// The matchmaking server on one machine and a game server on the coordinator's (ca1 and de1):
/// the matchmaking server goes once every other member but the coordinator's machine runs the
/// release, then the coordinator's machine. They used to wait for each other until LAST_WAIT
/// (0.5.2 and 0.5.3, 16 Nov 2026: both rollouts finished by hand).
#[tokio::test]
async fn the_matchmaking_server_and_the_coordinators_machine_dont_wait_for_each_other() {
    let t = start("rollout-mm-local").await;
    t.c.set_matchmaking_server("mm");
    let _ = t.c.local_servers.set(vec!["de".into()]);
    let beat = |secret: String, id: &'static str, version: &'static str, relay: bool| {
        let t = &t;
        async move {
            let body = json!({ "name": id, "host": id, "listed": !relay, "auto_update": true, "version": version,
                "players_online": 0, "role": if relay { "relay" } else { "game" }, "relayed": 0 });
            t.c.heartbeats.seen.lock().unwrap().clear();
            let (status, answer) = t.call("POST", "/v1/heartbeat", Some(&secret), Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            answer["update"]["version"].as_str().map(str::to_string)
        }
    };
    let (mm, de, au, syd) = (t.join("mm").await, t.join("de").await, t.join("au").await, t.join("syd").await);
    for (s, id, relay) in [(&mm, "mm", false), (&de, "de", false), (&au, "au", false), (&syd, "syd", true)] {
        beat(s.clone(), id, "1.0.0", relay).await;
    }
    update_window(&t, None).await;
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    sqlx::query("UPDATE rollout SET stage = 'rolling', stage_since = ?")
        .bind(identity::now())
        .execute(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(beat(mm.clone(), "mm", "1.0.0", false).await, None, "the matchmaking server waits for au and syd");
    assert_eq!(beat(de.clone(), "de", "1.0.0", false).await, None, "the coordinator's machine waits for everyone else");
    beat(au.clone(), "au", "1.1.0", false).await;
    beat(syd.clone(), "syd", "1.1.0", true).await;
    assert_eq!(
        beat(mm.clone(), "mm", "1.0.0", false).await.as_deref(),
        Some("1.1.0"),
        "the matchmaking server doesn't wait for the coordinator's machine"
    );
    assert_eq!(
        beat(de.clone(), "de", "1.0.0", false).await,
        None,
        "the coordinator's machine still waits for the matchmaking server"
    );
    beat(mm.clone(), "mm", "1.1.0", false).await;
    assert_eq!(beat(de.clone(), "de", "1.0.0", false).await.as_deref(), Some("1.1.0"), "then last");
}

/// An admin's "Update every server now": no window, no canary, and servers with players on (and
/// a relay carrying players) update at once; the order stays (the matchmaking server after the
/// rest). A halted rollout isn't forced through.
#[tokio::test]
async fn an_admin_can_force_every_server_to_update_now() {
    let t = start("rollout-forced").await;
    t.c.set_matchmaking_server("mm");
    let beat = |secret: String, id: &'static str, version: &'static str, relay: bool, players: u32| {
        let t = &t;
        async move {
            let body = json!({ "name": id, "host": id, "listed": !relay, "auto_update": true, "version": version,
                "players_online": if relay { 0 } else { players }, "role": if relay { "relay" } else { "game" },
                "relayed": if relay { players } else { 0 } });
            t.c.heartbeats.seen.lock().unwrap().clear();
            let (status, answer) = t.call("POST", "/v1/heartbeat", Some(&secret), Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            answer["update"]["version"].as_str().map(str::to_string)
        }
    };
    let (mm, au, syd) = (t.join("mm").await, t.join("au").await, t.join("syd").await);
    beat(mm.clone(), "mm", "1.0.0", false, 9).await;
    beat(au.clone(), "au", "1.0.0", false, 6).await;
    beat(syd.clone(), "syd", "1.0.0", true, 4).await;
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    assert_eq!(beat(au.clone(), "au", "1.0.0", false, 6).await, None, "no window booked");

    // Forced: rolling at once, players on or not.
    let cookie = admin_cookie(&t, "ops", 0).await;
    let (status, answer) = admin_call(&admin_router(&t), "POST", "/api/updates/force", &cookie, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let r = t.c.rollout().await.unwrap();
    assert!(r.forced && r.anytime && r.stage == "rolling", "{r:?}");
    assert_eq!(beat(au.clone(), "au", "1.0.0", false, 6).await.as_deref(), Some("1.1.0"), "players on");
    assert_eq!(beat(syd.clone(), "syd", "1.0.0", true, 4).await.as_deref(), Some("1.1.0"), "a relay carrying players");
    assert_eq!(beat(mm.clone(), "mm", "1.0.0", false, 9).await, None, "the matchmaking server still goes after the rest");
    beat(au.clone(), "au", "1.1.0", false, 6).await;
    beat(syd.clone(), "syd", "1.1.0", true, 4).await;
    assert_eq!(beat(mm.clone(), "mm", "1.0.0", false, 9).await.as_deref(), Some("1.1.0"), "then, players on");

    // A new release starts unforced; a halted one isn't forced through.
    t.c.start_rollout("1.2.0", "the next").await.unwrap();
    assert!(!t.c.rollout().await.unwrap().forced, "a new rollout isn't forced");
    t.c.halt("a test").await.unwrap();
    t.c.force_now().await.unwrap();
    let r = t.c.rollout().await.unwrap();
    assert!(!r.forced && r.stage == "halted", "{r:?}");
}

/// Releases go out only in update windows, booked ahead so players know: nobody is asked
/// without one, a server's own window lets only it update, and other maintenance stops it.
#[tokio::test]
async fn a_rollout_waits_for_update_windows() {
    let t = start("rollout-windows").await;
    let (a, b) = (t.join("a").await, t.join("b").await);
    heartbeat_asks(&t, &a, "a", "1.0.0", 0, false).await;
    heartbeat_asks(&t, &b, "b", "1.0.0", 0, false).await;
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    let r = t.c.rollout().await.unwrap();
    assert_eq!((r.stage.as_str(), r.canary.as_deref(), r.note.as_str()), ("canary", None, updates::WAITING_FOR_WINDOW));
    assert_eq!(heartbeat_asks(&t, &a, "a", "1.0.0", 0, false).await, None, "no window, no update");
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert!(dir.get("rollout").is_none(), "launchers show the windows booked, not a rollout waiting for one");

    // b's window: b tries it first, whatever the order.
    update_window(&t, Some("b")).await;
    t.c.tick_rollout().await.unwrap();
    assert_eq!(t.c.rollout().await.unwrap().canary.as_deref(), Some("b"));
    assert_eq!(heartbeat_asks(&t, &a, "a", "1.0.0", 0, false).await, None, "not a's window");
    assert_eq!(heartbeat_asks(&t, &b, "b", "1.0.0", 5, false).await.as_deref(), Some("1.1.0"), "b's, players on or not");
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert_eq!(dir["rollout"]["stage"], "canary", "shown while a window is under way");

    // Other maintenance on b: no update starts during it.
    sqlx::query("INSERT INTO maintenance (server_id, starts, ends, note, created_by, created_at, kind) VALUES ('b', ?, ?, '', 'test', ?, 'maintenance')")
        .bind(identity::now() - 60)
        .bind(identity::now() + 600)
        .bind(identity::now())
        .execute(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(heartbeat_asks(&t, &b, "b", "1.0.0", 0, false).await, None, "in other maintenance");
    // The canary's window over before it updated: it waits for the next one.
    t.c.tick_rollout().await.unwrap();
    let r = t.c.rollout().await.unwrap();
    assert_eq!((r.canary, r.note.as_str()), (None, updates::WAITING_FOR_WINDOW));
}

/// An admin's "now" lets a rollout go out without windows: each server when it's quiet, or
/// QUIET_WAIT into the stage whatever.
#[tokio::test]
async fn an_admin_can_send_a_rollout_out_without_windows() {
    let t = start("rollout-now").await;
    let (quiet, busy) = (t.join("quiet").await, t.join("busy").await);
    heartbeat_asks(&t, &quiet, "quiet", "1.0.0", 0, false).await;
    heartbeat_asks(&t, &busy, "busy", "1.0.0", 3, false).await;
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    assert_eq!(heartbeat_asks(&t, &quiet, "quiet", "1.0.0", 0, false).await, None);
    t.c.go_now().await.unwrap();
    assert_eq!(heartbeat_asks(&t, &quiet, "quiet", "1.0.0", 0, false).await.as_deref(), Some("1.1.0"), "the canary");
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert_eq!((dir["rollout"]["quiet_wait"].as_i64(), dir["rollout"]["windows"].as_bool()), (Some(7200), Some(false)));
    t.c.promote().await.unwrap();
    assert_eq!(heartbeat_asks(&t, &busy, "busy", "1.0.0", 3, false).await, None, "players are on");
    assert_eq!(heartbeat_asks(&t, &busy, "busy", "1.0.0", 0, false).await.as_deref(), Some("1.1.0"), "they left");
    sqlx::query("UPDATE rollout SET stage_since = stage_since - ?")
        .bind(updates::QUIET_WAIT)
        .execute(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(
        heartbeat_asks(&t, &busy, "busy", "1.0.0", 3, false).await.as_deref(),
        Some("1.1.0"),
        "after QUIET_WAIT, whatever"
    );
    // A new release waits for windows again.
    t.c.start_rollout("1.2.0", "a test").await.unwrap();
    assert!(!t.c.rollout().await.unwrap().anytime);
}

/// The server on the coordinator's machine is never the canary and updates last: its machine's
/// updater installs the coordinator too, which would carry on the rollout under the new
/// release's rules (2026-10-13: 0.4.3's coordinator picked eu1, and 0.4.4 took over half-way).
/// They don't hold it back for ever, though.
#[tokio::test]
async fn the_coordinators_own_machine_updates_last() {
    let t = start("rollout-local").await;
    let _ = t.c.local_servers.set(vec!["eu1".into()]);
    let (eu1, na1, oce) = (t.join("eu1").await, t.join("na1").await, t.join("oceania").await);
    for (s, id) in [(&eu1, "eu1"), (&na1, "na1"), (&oce, "oceania")] {
        heartbeat_asks(&t, s, id, "1.0.0", 0, false).await;
    }
    update_window(&t, None).await;
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    t.c.tick_rollout().await.unwrap();
    let canary = t.c.rollout().await.unwrap().canary.unwrap();
    assert_ne!(canary, "eu1", "never the coordinator's own machine");
    assert_eq!(heartbeat_asks(&t, &eu1, "eu1", "1.0.0", 0, false).await, None);
    let (canary_secret, other, other_secret) = if canary == "na1" { (&na1, "oceania", &oce) } else { (&oce, "na1", &na1) };
    assert_eq!(heartbeat_asks(&t, canary_secret, &canary, "1.0.0", 0, false).await.as_deref(), Some("1.1.0"));
    heartbeat_asks(&t, canary_secret, &canary, "1.1.0", 0, false).await;
    t.c.tick_rollout().await.unwrap();
    sqlx::query("UPDATE rollout SET stage_since = stage_since - 601").execute(&t.c.pool).await.unwrap();
    heartbeat_asks(&t, canary_secret, &canary, "1.1.0", 0, false).await;
    t.c.tick_rollout().await.unwrap();
    assert_eq!(stage(&t).await.0, "rolling");
    // Rolling: the other server first; eu1 only once it runs it.
    assert_eq!(heartbeat_asks(&t, &eu1, "eu1", "1.0.0", 0, false).await, None, "not before the others");
    assert_eq!(heartbeat_asks(&t, other_secret, other, "1.0.0", 0, false).await.as_deref(), Some("1.1.0"));
    heartbeat_asks(&t, other_secret, other, "1.1.0", 0, false).await;
    assert_eq!(heartbeat_asks(&t, &eu1, "eu1", "1.0.0", 0, false).await.as_deref(), Some("1.1.0"), "last");

    // A server that never updates holds it back only so long: the coordinator mustn't be kept
    // off a release (a security fix) for good.
    heartbeat_asks(&t, &eu1, "eu1", "1.1.0", 0, false).await;
    t.c.start_rollout("1.2.0", "a test").await.unwrap();
    t.c.go_now().await.unwrap();
    t.c.promote().await.unwrap();
    assert_eq!(heartbeat_asks(&t, &eu1, "eu1", "1.1.0", 0, false).await, None, "the others first");
    sqlx::query("UPDATE rollout SET stage_since = stage_since - ?")
        .bind(updates::QUIET_WAIT)
        .execute(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(heartbeat_asks(&t, &eu1, "eu1", "1.1.0", 0, false).await.as_deref(), Some("1.2.0"), "but not for ever");
}

#[tokio::test]
async fn a_canary_that_rolls_back_or_never_updates_halts_the_rollout() {
    let t = start("rollout-halts").await;
    let (a, b) = (t.join("a").await, t.join("b").await);
    heartbeat_asks(&t, &a, "a", "1.0.0", 0, false).await;
    heartbeat_asks(&t, &b, "b", "1.0.0", 1, false).await;
    update_window(&t, None).await;
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    assert_eq!(t.c.rollout().await.unwrap().canary.as_deref(), Some("a"));

    // Its updater rolled the release back (it didn't come back healthy there).
    let report = json!({ "metrics": {}, "update": { "auto_update": true, "running": "1.0.0", "updater": { "state": "rolled-back", "version": "1.1.0" } } });
    let (status, _) = t.call("POST", "/v1/metrics", Some(&a), Some(report)).await;
    assert_eq!(status, StatusCode::OK);
    t.c.tick_rollout().await.unwrap();
    let (stage_now, note) = stage(&t).await;
    assert_eq!(stage_now, "halted");
    assert!(note.contains("a couldn't install 1.1.0 (rolled-back)"), "{note}");
    assert_eq!(heartbeat_asks(&t, &b, "b", "1.0.0", 0, false).await, None, "nobody else is asked");

    // A canary that never installs it halts the rollout after CANARY_TIMEOUT.
    t.c.start_rollout("1.2.0", "a test").await.unwrap();
    let canary = t.c.rollout().await.unwrap().canary.unwrap();
    sqlx::query("UPDATE rollout SET stage_since = stage_since - 3 * 3600 - 1").execute(&t.c.pool).await.unwrap();
    t.c.tick_rollout().await.unwrap();
    let (stage_now, note) = stage(&t).await;
    assert_eq!(stage_now, "halted");
    assert!(note.contains(&format!("{canary} hasn't installed 1.2.0")), "{note}");

    // One that stops reporting in while it's verified halts it too.
    t.c.start_rollout("1.3.0", "a test").await.unwrap();
    let canary = t.c.rollout().await.unwrap().canary.unwrap();
    let secret = if canary == "a" { &a } else { &b };
    heartbeat_asks(&t, secret, &canary, "1.3.0", 0, false).await;
    t.c.tick_rollout().await.unwrap();
    assert_eq!(stage(&t).await.0, "verifying");
    sqlx::query("UPDATE servers SET last_seen = last_seen - 600 WHERE id = ?")
        .bind(&canary)
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.tick_rollout().await.unwrap();
    let (stage_now, note) = stage(&t).await;
    assert_eq!(stage_now, "halted");
    assert!(note.contains("stopped reporting in on 1.3.0"), "{note}");
}

#[tokio::test]
async fn new_releases_start_a_rollout_unless_pinned_or_held_back() {
    let t = start("rollout-found").await;
    let found = |v: &'static str| {
        let c = std::sync::Arc::clone(&t.c);
        async move { c.release_found(v, "https://github.com/x/y/releases/tag/v1", "2026-01-01T00:00:00Z").await.unwrap() }
    };
    // This coordinator runs 0.x: the next major version is fine, two ahead isn't.
    assert!(matches!(found("2.0.0").await, updates::Found::Held(why) if why.contains("skips a major version")));
    assert_eq!(found("1.1.0").await, updates::Found::Started);
    assert_eq!(t.c.rollout().await.unwrap().target.as_deref(), Some("1.1.0"));
    assert_eq!(found("1.1.0").await, updates::Found::Kept, "the target already");
    assert!(matches!(found("1.0.5").await, updates::Found::Held(why) if why.contains("isn't newer than 1.1.0")));
    // Pinned: a newer release is only recorded, for an admin to roll out.
    t.c.set_pinned(true).await.unwrap();
    assert_eq!(found("1.2.0").await, updates::Found::Kept);
    assert_eq!(t.c.rollout().await.unwrap().target.as_deref(), Some("1.1.0"));
    let versions: Vec<String> = t.c.releases().await.unwrap().into_iter().map(|r| r.0).collect();
    assert_eq!(versions, ["2.0.0", "1.2.0", "1.1.0", "1.0.5"], "every signed release is recorded, newest first");
}

/// A rollout an admin paused stays paused when a new release turns up (0.5.0's publishing
/// unpaused the cutover's), with no canary picked; an admin's start or resume goes on.
#[tokio::test]
async fn a_paused_rollout_stays_paused_for_a_new_release() {
    let t = start("rollout-paused-found").await;
    let a = t.join("a").await;
    heartbeat_asks(&t, &a, "a", "1.0.0", 0, false).await;
    update_window(&t, None).await;
    t.c.set_paused(true).await.unwrap();
    assert_eq!(t.c.release_found("1.1.0", "", "").await.unwrap(), updates::Found::Started);
    let r = t.c.rollout().await.unwrap();
    assert_eq!((r.target.as_deref(), r.paused, r.canary.as_deref()), (Some("1.1.0"), true, None), "{}", r.note);
    assert!(r.note.contains("paused"), "{}", r.note);
    assert_eq!(heartbeat_asks(&t, &a, "a", "1.0.0", 0, false).await, None, "nobody's asked to update");
    t.c.set_paused(false).await.unwrap();
    t.c.tick_rollout().await.unwrap();
    assert_eq!(t.c.rollout().await.unwrap().canary.as_deref(), Some("a"), "resumed: a canary");
}

#[tokio::test]
async fn rolling_back_goes_to_the_release_before_everywhere_at_once() {
    let t = start("rollout-back").await;
    assert!(t.c.roll_back().await.unwrap_err().contains("no release before"), "nothing to go back to yet");
    let (a, b) = (t.join("a").await, t.join("b").await);
    heartbeat_asks(&t, &a, "a", "1.0.0", 0, false).await;
    heartbeat_asks(&t, &b, "b", "1.0.0", 0, false).await;
    t.c.start_rollout("1.1.0", "a test").await.unwrap();
    t.c.promote().await.unwrap();
    heartbeat_asks(&t, &a, "a", "1.1.0", 0, false).await;
    heartbeat_asks(&t, &b, "b", "1.1.0", 0, false).await;

    assert_eq!(t.c.roll_back().await.unwrap(), "1.0.0");
    let r = t.c.rollout().await.unwrap();
    assert_eq!(
        (r.target.as_deref(), r.previous.as_deref(), r.stage.as_str(), r.pinned),
        (Some("1.0.0"), Some("1.1.0"), "rolling", true)
    );
    // Every server is asked now, players on or not, with no canary.
    assert_eq!(heartbeat_asks(&t, &a, "a", "1.1.0", 9, false).await.as_deref(), Some("1.0.0"));
    assert_eq!(heartbeat_asks(&t, &b, "b", "1.1.0", 0, false).await.as_deref(), Some("1.0.0"));
    // Pinned: the release it went back from isn't rolled out again on its own.
    assert_eq!(t.c.release_found("1.1.0", "", "").await.unwrap(), updates::Found::Kept);
}

#[tokio::test]
async fn an_admin_rolls_out_a_recorded_release_and_promotes_it() {
    let t = start("rollout-admin").await;
    let (quiet, busy) = (t.join("quiet").await, t.join("busy").await);
    heartbeat_asks(&t, &quiet, "quiet", "1.1.0", 0, false).await;
    heartbeat_asks(&t, &busy, "busy", "1.1.0", 2, false).await;
    update_window(&t, None).await;
    assert!(
        t.c.roll_out("1.0.9").await.unwrap_err().contains("isn't a signed release"),
        "only releases the coordinator has seen"
    );
    t.c.release_found("1.0.9", "", "").await.unwrap();
    // An older release, by hand: a canary first, and pinned.
    t.c.roll_out("1.0.9").await.unwrap();
    let r = t.c.rollout().await.unwrap();
    assert_eq!((r.target.as_deref(), r.stage.as_str(), r.pinned), (Some("1.0.9"), "canary", true));
    assert_eq!(t.c.rollout().await.unwrap().canary.as_deref(), Some("quiet"), "the one without players");
    assert_eq!(heartbeat_asks(&t, &busy, "busy", "1.1.0", 0, false).await, None, "not the canary");
    // Promoted: no canary, every quiet server now.
    t.c.promote().await.unwrap();
    assert_eq!(stage(&t).await.0, "rolling");
    assert_eq!(heartbeat_asks(&t, &busy, "busy", "1.1.0", 0, false).await.as_deref(), Some("1.0.9"));
}

#[tokio::test]
async fn friends_made_on_one_server_reach_another() {
    let t = start("sync").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let (kiwi, tank) = (identity::Identity::generate(), identity::Identity::generate());

    // Both play on A and become friends there.
    let r = t
        .changes(
            &a,
            json!([link(&kiwi, "server-a", "Kiwi"), link(&tank, "server-a", "Tank"), { "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": true }]),
        )
        .await;
    assert!(r.iter().all(|r| r.get("error").is_none()), "{r:?}");

    // Kiwi links on B: B may ask for Kiwi's friends, and gets Tank.
    let (status, _) = t.relations(&b, &kiwi.global_id()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "not linked on B yet");
    t.changes(&b, json!([link(&kiwi, "server-b", "Kiwi")])).await;
    let (_, v) = t.relations(&b, &kiwi.global_id()).await;
    assert_eq!(
        v["relations"],
        json!([{ "other": tank.global_id(), "friends": true, "blocked": false, "blocked_by": false }])
    );

    // B can't act for Tank, who never linked there.
    let r = t
        .changes(&b, json!([{ "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": false }]))
        .await;
    assert!(r[0]["error"].as_str().unwrap().contains("isn't linked"));

    // A block on A ends the friendship everywhere, and a friendship can't come back past it.
    t.changes(&a, json!([{ "op": "block", "from": tank.global_id(), "to": kiwi.global_id(), "blocked": true }]))
        .await;
    let (_, v) = t.relations(&b, &kiwi.global_id()).await;
    assert_eq!(
        v["relations"],
        json!([{ "other": tank.global_id(), "friends": false, "blocked": false, "blocked_by": true }])
    );
    let r = t
        .changes(&a, json!([{ "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": true }]))
        .await;
    assert!(r[0]["error"].as_str().unwrap().contains("blocked"));
}

/// A block is lifted only by the server that set it, or by one the blocking player is online on:
/// another member where both are linked can't lift it and then make them friends.
#[tokio::test]
async fn only_the_server_that_set_a_block_or_the_players_own_lifts_it() {
    let t = start("block-origin").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let (kiwi, tank) = (identity::Identity::generate(), identity::Identity::generate());
    for (secret, host) in [(&a, "server-a"), (&b, "server-b")] {
        let r = t.changes(secret, json!([link(&kiwi, host, "Kiwi"), link(&tank, host, "Tank")])).await;
        assert!(r.iter().all(|r| r.get("error").is_none()), "{r:?}");
    }
    let block = |blocked: bool| json!([{ "op": "block", "from": tank.global_id(), "to": kiwi.global_id(), "blocked": blocked }]);
    let befriend = json!([{ "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": true }]);
    let blocked = || async { rel(&t.relations(&a, &kiwi.global_id()).await.1, &tank)["blocked_by"] == json!(true) };
    // Tank blocks Kiwi on A. B can't lift it, nor make them friends past it.
    assert!(t.changes(&a, block(true)).await[0].get("error").is_none());
    assert!(t.changes(&b, block(false)).await[0]["error"].as_str().unwrap().contains("another server"));
    assert!(t.changes(&b, befriend.clone()).await[0]["error"].as_str().unwrap().contains("blocked"));
    assert!(blocked().await);
    // Setting it again on B doesn't make it B's.
    assert!(t.changes(&b, block(true)).await[0].get("error").is_none());
    assert!(t.changes(&b, block(false)).await[0].get("error").is_some());
    assert!(blocked().await);
    // A lifts it.
    assert!(t.changes(&a, block(false)).await[0].get("error").is_none());
    assert!(!blocked().await);
    // Set on B now: lifted on A while Tank plays there.
    assert!(t.changes(&b, block(true)).await[0].get("error").is_none());
    assert!(t.changes(&a, block(false)).await[0].get("error").is_some());
    assert_eq!(t.call("POST", "/v1/heartbeat", Some(&a), Some(beat("server-a", &[&tank]))).await.0, StatusCode::OK);
    assert!(t.changes(&a, block(false)).await[0].get("error").is_none());
    assert!(!blocked().await);
    // A block from before servers were recorded: lifted only where Tank is online (A, not B).
    assert!(t.changes(&b, block(true)).await[0].get("error").is_none());
    sqlx::query("UPDATE blocks SET origin = NULL").execute(&t.c.pool).await.unwrap();
    assert!(t.changes(&b, block(false)).await[0].get("error").is_some());
    assert!(t.changes(&a, block(false)).await[0].get("error").is_none());
    assert!(!blocked().await);
    assert!(t.changes(&b, befriend).await[0].get("error").is_none());
}

#[tokio::test]
async fn friends_see_which_other_server_a_friend_is_on() {
    let t = start("presence").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let (kiwi, tank, pest) = (identity::Identity::generate(), identity::Identity::generate(), identity::Identity::generate());
    t.changes(
        &a,
        json!([link(&kiwi, "server-a", "Kiwi"), link(&pest, "server-a", "Pest"), { "op": "friends", "a": kiwi.global_id(), "b": pest.global_id(), "friends": true }]),
    )
    .await;
    // Tank plays on B only, under another name there; Kiwi and Tank became friends there.
    t.changes(
        &b,
        json!([link(&tank, "server-b", "TankB"), link(&kiwi, "server-b", "Kiwi"), { "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": true }]),
    )
    .await;
    t.call("POST", "/v1/heartbeat", Some(&b), Some(beat("Server-B", &[&kiwi, &tank]))).await;

    // B says Tank is online, and Pest too, who isn't B's to speak for.
    let (status, v) = t.call("POST", "/v1/heartbeat", Some(&b), Some(beat("Server-B", &[&tank, &pest]))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (_, v) = t.relations(&a, &kiwi.global_id()).await;
    assert_eq!(
        rel(&v, &tank)["elsewhere"],
        json!({ "username": "TankB", "server": "Server-B", "region": "Oceania", "host": "server-b" })
    );
    assert!(rel(&v, &pest).get("elsewhere").is_none(), "B spoke for a player it doesn't have");

    // Asked on B itself, B's own players aren't "elsewhere".
    let (_, v) = t.relations(&b, &kiwi.global_id()).await;
    assert!(rel(&v, &tank).get("elsewhere").is_none());

    // Off B's list: offline there.
    t.call("POST", "/v1/heartbeat", Some(&b), Some(beat("Server-B", &[]))).await;
    let (_, v) = t.relations(&a, &kiwi.global_id()).await;
    assert!(rel(&v, &tank).get("elsewhere").is_none());

    // Only friends see it.
    t.call("POST", "/v1/heartbeat", Some(&b), Some(beat("Server-B", &[&tank]))).await;
    t.changes(&b, json!([{ "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": false }]))
        .await;
    let (_, v) = t.relations(&a, &kiwi.global_id()).await;
    assert!(rel(&v, &tank).get("elsewhere").is_none());
}

#[tokio::test]
async fn another_server_cant_hide_where_a_friend_plays() {
    let t = start("presence-rogue").await;
    let (a, b, r) = (t.join("server-a").await, t.join("server-b").await, t.join("server-r").await);
    let (kiwi, tank) = (identity::Identity::generate(), identity::Identity::generate());
    // Tank once visited R; plays on A, where Kiwi and Tank are friends. Kiwi is on B now.
    t.changes(&r, json!([link(&tank, "server-r", "Tank")])).await;
    t.changes(
        &a,
        json!([link(&kiwi, "server-a", "Kiwi"), link(&tank, "server-a", "Tank"), { "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": true }]),
    )
    .await;
    t.changes(&b, json!([link(&kiwi, "server-b", "Kiwi")])).await;
    sqlx::query("UPDATE links SET linked_at = linked_at - 100 WHERE server_id = 'server-r'")
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.call("POST", "/v1/heartbeat", Some(&a), Some(beat("Server-A", &[&kiwi, &tank]))).await;
    // R says Tank is on R: A's word stands too, and Tank linked on A last.
    t.call("POST", "/v1/heartbeat", Some(&r), Some(beat("Server-R", &[&tank]))).await;
    let (_, v) = t.relations(&b, &kiwi.global_id()).await;
    assert_eq!(rel(&v, &tank)["elsewhere"]["server"], "Server-A");
    // Once A no longer lists Tank, R's word is all there is.
    t.call("POST", "/v1/heartbeat", Some(&a), Some(beat("Server-A", &[&kiwi]))).await;
    let (_, v) = t.relations(&b, &kiwi.global_id()).await;
    assert_eq!(rel(&v, &tank)["elsewhere"]["server"], "Server-R");
    // An unlisted server isn't given out.
    let mut hidden = beat("Server-R", &[&tank]);
    hidden["listed"] = json!(false);
    t.call("POST", "/v1/heartbeat", Some(&r), Some(hidden)).await;
    let (_, v) = t.relations(&b, &kiwi.global_id()).await;
    assert!(rel(&v, &tank).get("elsewhere").is_none());
}

#[tokio::test]
async fn friendships_count_where_both_were_seen_online() {
    let t = start("presence-vouched").await;
    let (a, b, r) = (t.join("server-a").await, t.join("server-b").await, t.join("server-r").await);
    let (kiwi, tank) = (identity::Identity::generate(), identity::Identity::generate());
    // Both linked on R once, so R can say they're friends.
    t.changes(
        &r,
        json!([link(&kiwi, "server-r", "Kiwi"), link(&tank, "server-r", "Tank"), { "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": true }]),
    )
    .await;
    t.changes(&a, json!([link(&tank, "server-a", "Tank")])).await;
    t.changes(&b, json!([link(&kiwi, "server-b", "Kiwi")])).await;
    t.call("POST", "/v1/heartbeat", Some(&a), Some(beat("Server-A", &[&tank]))).await;
    let (_, v) = t.relations(&b, &kiwi.global_id()).await;
    assert_eq!(rel(&v, &tank)["friends"], true);
    assert!(rel(&v, &tank).get("elsewhere").is_none(), "R never had them online");
    // R can still say they were: this only makes it say more.
    t.call("POST", "/v1/heartbeat", Some(&r), Some(beat("Server-R", &[&kiwi, &tank]))).await;
    t.call("POST", "/v1/heartbeat", Some(&r), Some(beat("Server-R", &[]))).await;
    let (_, v) = t.relations(&b, &kiwi.global_id()).await;
    assert_eq!(rel(&v, &tank)["elsewhere"]["server"], "Server-A");
}

#[tokio::test]
async fn links_are_limited_per_server() {
    let t = start("link-limits").await;
    let a = t.join("server-a").await;
    // An old signature isn't taken, nor one from the future.
    let kiwi = identity::Identity::generate();
    let r = t.changes(&a, json!([link_at(&kiwi, "server-a", "Kiwi", identity::now() - LINK_SIGNED_FOR - 1)])).await;
    assert!(r[0]["error"].as_str().unwrap().contains("too old"), "{r:?}");
    let r = t.changes(&a, json!([link_at(&kiwi, "server-a", "Kiwi", identity::now() + 3600)])).await;
    assert!(r[0]["error"].as_str().unwrap().contains("too old"), "{r:?}");
    let first = link(&kiwi, "server-a", "Kiwi");
    let mut many = vec![first.clone()];
    for i in 1..MAX_NEW_LINKS_PER_HOUR {
        many.push(link(&identity::Identity::generate(), "server-a", &format!("P{i}")));
    }
    let r = t.changes(&a, json!(many)).await;
    assert!(r.iter().all(|r| r.get("error").is_none()));
    // One more this hour: refused whole, so the server sends it again later.
    let (status, _) = t
        .call(
            "POST",
            "/v1/changes",
            Some(&a),
            Some(json!({ "changes": [link(&identity::Identity::generate(), "server-a", "Late")] })),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // A link it has already (a retry) is no new one.
    let r = t.changes(&a, json!([first])).await;
    assert!(r[0].get("error").is_none(), "{r:?}");
    // The network's matchmaking server takes a region's players at once.
    t.c.set_matchmaking_server("server-mm");
    let mm = t.join("server-mm").await;
    let many: Vec<Value> = (0..MAX_NEW_LINKS_PER_HOUR + 50)
        .map(|i| link(&identity::Identity::generate(), "server-mm", &format!("M{i}")))
        .collect();
    let r = t.changes(&mm, json!(many)).await;
    assert!(r.iter().all(|r| r.get("error").is_none()), "the matchmaking server's links were limited as another's");
}

#[tokio::test]
async fn unused_names_can_be_released() {
    let t = start("purge").await;
    let a = t.join("server-a").await;
    let (kiwi, squat) = (identity::Identity::generate(), identity::Identity::generate());
    t.changes(&a, json!([link(&kiwi, "server-a", "Kiwi"), link(&squat, "server-a", "Squat")])).await;
    t.call("POST", "/v1/heartbeat", Some(&a), Some(beat("server-a", &[&kiwi]))).await;
    assert_eq!(t.c.purge_unused_names("server-a").await.unwrap(), 0, "only links over an hour old");
    sqlx::query("UPDATE links SET linked_at = linked_at - 7200").execute(&t.c.pool).await.unwrap();
    sqlx::query("UPDATE names SET claimed_at = claimed_at - 7200").execute(&t.c.pool).await.unwrap();
    assert_eq!(t.c.purge_unused_names("server-a").await.unwrap(), 1);
    assert_eq!(t.c.owner("squat").await.unwrap(), None, "the name is free again");
    assert_eq!(t.c.owner("kiwi").await.unwrap(), Some(kiwi.global_id()), "a player seen online keeps theirs");
}

#[tokio::test]
async fn heartbeats_and_metrics_are_rate_limited() {
    let t = start("rates").await;
    let a = t.join("server-a").await;
    let mut statuses = Vec::new();
    for _ in 0..6 {
        statuses.push(t.call("POST", "/v1/heartbeat", Some(&a), Some(beat("server-a", &[]))).await.0);
    }
    assert_eq!(statuses.iter().filter(|s| **s == StatusCode::OK).count(), 5, "the join's heartbeat counts: {statuses:?}");
    assert_eq!(statuses[5], StatusCode::TOO_MANY_REQUESTS);
    let report = json!({ "metrics": { "players": { "online": 1 } }, "update": {} });
    assert_eq!(t.call("POST", "/v1/metrics", Some(&a), Some(report.clone())).await.0, StatusCode::OK);
    assert_eq!(t.call("POST", "/v1/metrics", Some(&a), Some(report.clone())).await.0, StatusCode::OK);
    assert_eq!(t.call("POST", "/v1/metrics", Some(&a), Some(report)).await.0, StatusCode::TOO_MANY_REQUESTS);
    let chart = t.c.series(3600).await.unwrap();
    assert_eq!(chart["points"]["server-a"][0]["players"], 1.0, "{chart}");
}

#[tokio::test]
async fn a_servers_names_are_limited_and_clashes_reported() {
    let t = start("server-names").await;
    let (_a, b) = (t.join("server-a").await, t.join("server-b").await);
    let (_, v) = t
        .call("POST", "/v1/heartbeat", Some(&b), Some(json!({ "name": "B", "host": "server-b", "names": ["server-a"] })))
        .await;
    assert!(v["warnings"][0].as_str().unwrap().contains("server-a is another member server's name"), "{v}");
    assert!(t.c.name_clashes.lock().unwrap()["server-b"][0].contains("server-a"));
    for round in 0..2 {
        let names: Vec<String> = (0..16).map(|i| format!("b{round}-{i}.example")).collect();
        let (_, v) = t
            .call("POST", "/v1/heartbeat", Some(&b), Some(json!({ "name": "B", "host": "server-b", "names": names })))
            .await;
        assert_eq!(v.get("warnings").is_some(), round == 1, "{v}");
    }
    let held: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM server_names WHERE server_id = 'server-b'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(held, MAX_SERVER_NAMES);
}

/// A relay lists the matchmaking server's name (--mm-record, for a failover): no warning for
/// that; a game server listing it still gets one.
#[tokio::test]
async fn relays_listing_the_matchmaking_servers_name_arent_warned() {
    let t = start("server-names-mm").await;
    let (_mm, relay, game) = (t.join("mm").await, t.join("relay").await, t.join("game").await);
    t.c.set_matchmaking_server("mm");
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&_mm), Some(json!({ "name": "MM", "host": "play.example" }))).await;
    assert!(v.get("warnings").is_none(), "{v}");
    let (_, v) = t
        .call(
            "POST",
            "/v1/heartbeat",
            Some(&relay),
            Some(json!({ "name": "R", "host": "relay.example", "names": ["play.example"], "role": "relay" })),
        )
        .await;
    assert!(v.get("warnings").is_none(), "a relay standing in for the matchmaking server: {v}");
    let (_, v) = t
        .call(
            "POST",
            "/v1/heartbeat",
            Some(&game),
            Some(json!({ "name": "G", "host": "game.example", "names": ["play.example"] })),
        )
        .await;
    assert!(v["warnings"][0].as_str().unwrap().contains("play.example is another member server's name"), "{v}");
}

#[test]
fn addresses_are_counted_by_network() {
    assert_eq!(limit_key("203.0.113.9".parse().unwrap()), "203.0.113.9");
    assert_eq!(limit_key("2001:db8:1:2:aaaa::1".parse().unwrap()), limit_key("2001:db8:1:2:bbbb::2".parse().unwrap()));
    assert_ne!(limit_key("2001:db8:1:2::1".parse().unwrap()), limit_key("2001:db8:1:3::1".parse().unwrap()));
    assert_eq!(limit_key("::ffff:203.0.113.9".parse().unwrap()), "203.0.113.9");
    for private in [
        "127.0.0.1",
        "10.1.2.3",
        "192.168.1.1",
        "172.16.0.1",
        "100.64.0.1",
        "169.254.1.1",
        "0.0.0.0",
        "::1",
        "fd00::1",
        "fe80::1",
        "::ffff:10.0.0.1",
    ] {
        assert!(!public_ip(private.parse().unwrap()), "{private}");
    }
    for public in ["1.1.1.1", "2606:4700::1111"] {
        assert!(public_ip(public.parse().unwrap()), "{public}");
    }
}

#[tokio::test]
async fn links_need_the_players_signature_for_that_server() {
    let t = start("links").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let kiwi = identity::Identity::generate();
    // A link signed for server A, replayed by server B: not B's host.
    let r = t.changes(&b, json!([link(&kiwi, "server-a", "Kiwi")])).await;
    assert!(r[0]["error"].as_str().unwrap().contains("isn't one of this server's names"), "{r:?}");
    // Someone else's key can't be claimed for another name either.
    let mut forged = link(&kiwi, "server-a", "Kiwi");
    forged["username"] = json!("Impostor");
    let r = t.changes(&a, json!([forged])).await;
    assert!(r[0]["error"].as_str().unwrap().contains("signature"));
    let r = t
        .changes(&a, json!([link(&kiwi, "server-a", "Kiwi"), { "op": "unlink", "global_id": kiwi.global_id() }]))
        .await;
    assert!(r.iter().all(|r| r.get("error").is_none()));
    let (status, _) = t.relations(&a, &kiwi.global_id()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unlinked");
}

#[tokio::test]
async fn names_belong_to_one_player_across_the_group() {
    let t = start("names").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let (kiwi, other) = (identity::Identity::generate(), identity::Identity::generate());
    let claim = |who: &identity::Identity, host: &str, name: &str| {
        let now = identity::now();
        json!({ "name": name, "global_id": who.global_id(), "host": host, "time": now, "signature": who.sign_link(host, name, now) })
    };

    // Kiwi takes the name on A; nobody else gets it on B, whatever the case; Kiwi does.
    let (status, _) = t.call("POST", "/v1/names/claim", Some(&a), Some(claim(&kiwi, "server-a", "Kiwi"))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = t.call("POST", "/v1/names/claim", Some(&b), Some(claim(&other, "server-b", "KIWI"))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = t.call("POST", "/v1/names/claim", Some(&b), Some(claim(&kiwi, "server-b", "kiwi"))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, v) = t.call("GET", "/v1/names/kIwI", Some(&b), None).await;
    assert_eq!(v, json!({ "claimed": true }), "taken, but whose isn't said");

    // Claims are made while the player waits: an old signature isn't one.
    let mut old = claim(&other, "server-b", "Fresh");
    old["time"] = json!(5);
    old["signature"] = json!(other.sign_link("server-b", "Fresh", 5));
    let (status, _) = t.call("POST", "/v1/names/claim", Some(&b), Some(old)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A claim signed for another server doesn't count.
    let (status, _) = t.call("POST", "/v1/names/claim", Some(&b), Some(claim(&other, "server-a", "Fresh"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Names follow the players' rules.
    let (status, _) = t.call("POST", "/v1/names/claim", Some(&b), Some(claim(&other, "server-b", "bad name"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // And the chat rules' line (a slur, kept reversed here): a name being taken now is refused,
    // one a player already has still links (the admins see it on the moderation page).
    let slur: String = "r3gg1n_1".chars().rev().collect();
    let (status, v) = t.call("POST", "/v1/names/claim", Some(&b), Some(claim(&other, "server-b", &slur))).await;
    assert_eq!(
        (status, v["error"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("That name isn't allowed (no slurs or hate). Try another one, or if it's a mistake, ask for a review in the launcher's Support.")
        )
    );
    let (status, _) = t.call("POST", "/v1/names/claim", Some(&b), Some(claim(&other, "server-b", "Logger35_1"))).await;
    assert_eq!(status, StatusCode::OK, "digits aren't letters in disguise");

    // Linking an account whose name someone else holds: linked, but flagged.
    let r = t.changes(&b, json!([link(&other, "server-b", "Kiwi")])).await;
    assert_eq!(r[0]["conflict"], true);
    let r = t.changes(&a, json!([link(&kiwi, "server-a", "Kiwi")])).await;
    assert_eq!(r[0]["conflict"], false);
}

#[tokio::test]
async fn a_merged_servers_links_are_copied_to_the_one_it_merged_into() {
    let t = start("copy-links").await;
    t.join("eu").await;
    t.join("mm").await;
    for (g, server, name) in [("aa", "eu", "Ann"), ("bb", "eu", "Bob"), ("cc", "eu", "Cy"), ("bb", "mm", "Bob"), ("dd", "mm", "Cy")] {
        sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES (?, ?, ?, 5)")
            .bind(g)
            .bind(server)
            .bind(name)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let (copied, left) = t.c.copy_links("eu", "mm").await.unwrap();
    assert_eq!(copied, 1, "Ann: Bob was there already");
    assert_eq!(left, vec![("cc".to_string(), "Cy".to_string())], "another identity has Cy on mm");
    assert!(t.c.linked("mm", "aa").await.unwrap());
    assert!(t.c.linked("eu", "aa").await.unwrap(), "eu's stay");
    assert_eq!(t.c.copy_links("eu", "mm").await.unwrap(), (0, left), "again: nothing new");
    // A name another identity has on mm in another case is taken too.
    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('ee', 'eu', 'ANN', 5)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    assert!(t.c.copy_links("eu", "mm").await.unwrap().1.contains(&("ee".to_string(), "ANN".to_string())));
    assert!(t.c.copy_links("eu", "nowhere").await.is_err(), "not a member");
    assert!(t.c.copy_links("eu", "eu").await.is_err(), "the same one");
}

/// A merge rolled back: mm's links saved before copy-links come back as they were (the copied
/// ones go, a player's link made on mm since the save stays, one lost comes back).
#[tokio::test]
async fn a_rolled_back_merges_links_are_put_back() {
    let t = start("restore-links").await;
    t.join("eu").await;
    t.join("mm").await;
    let link = |g: &'static str, server: &'static str, name: &'static str, at: i64| {
        sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES (?, ?, ?, ?)")
            .bind(g)
            .bind(server)
            .bind(name)
            .bind(at)
    };
    for (g, server, name) in [("aa", "eu", "Ann"), ("bb", "eu", "Bob"), ("bb", "mm", "Bob"), ("dd", "mm", "Dee")] {
        link(g, server, name, 5).execute(&t.c.pool).await.unwrap();
    }
    let saved = t.c.save_links("mm").await.unwrap().unwrap();
    assert_eq!(saved.links.len(), 2);
    assert!(t.c.save_links("nowhere").await.unwrap().is_none());
    // The file round trip, as the operator keeps it.
    let saved: SavedLinks = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();

    assert_eq!(t.c.copy_links("eu", "mm").await.unwrap().0, 1, "Ann");
    // Meanwhile: a new player links on mm, and Dee's link is gone.
    link("ff", "mm", "Fay", identity::now() + 1).execute(&t.c.pool).await.unwrap();
    sqlx::query("DELETE FROM links WHERE server_id = 'mm' AND global_id = 'dd'")
        .execute(&t.c.pool)
        .await
        .unwrap();

    assert_eq!(t.c.restore_links(&saved).await.unwrap(), Some((1, 1, 1)), "Ann's copy goes, Dee's comes back, Fay's stays");
    assert!(!t.c.linked("mm", "aa").await.unwrap());
    assert!(t.c.linked("eu", "aa").await.unwrap(), "eu's own untouched");
    assert!(t.c.linked("mm", "bb").await.unwrap() && t.c.linked("mm", "dd").await.unwrap() && t.c.linked("mm", "ff").await.unwrap());
    assert_eq!(t.c.restore_links(&saved).await.unwrap(), Some((0, 0, 1)), "again: nothing to do");
    let gone = SavedLinks {
        server: "nowhere".into(),
        ..saved
    };
    assert_eq!(t.c.restore_links(&gone).await.unwrap(), None);
}

#[tokio::test]
async fn links_made_before_names_existed_reserve_theirs() {
    let dir = std::env::temp_dir().join(format!("fe-coord-backfill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("c.db").to_string_lossy().to_string();
    let first = identity::Identity::generate();
    {
        let c = Coordinator::open(&db, "T".into()).await.unwrap();
        sqlx::query("INSERT INTO servers (id, secret_hash, joined_at) VALUES ('s', 'h', 0)")
            .execute(&c.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO links VALUES (?, 's', 'Old', 1)")
            .bind(first.global_id())
            .execute(&c.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO links VALUES ('ZZZ', 's', 'old', 2)").execute(&c.pool).await.unwrap();
        sqlx::query("DELETE FROM names").execute(&c.pool).await.unwrap();
    }
    let c = Coordinator::open(&db, "T".into()).await.unwrap();
    assert_eq!(c.owner("old").await.unwrap(), Some(first.global_id()), "the older link keeps it");
    let _ = std::fs::remove_dir_all(dir);
}

/// The admin UI's router, for a site at https://admin.example.
fn admin_router(t: &Test) -> Router {
    let _ = t.c.admin.set(admin::Config::new("https://admin.example", false).unwrap());
    admin::router(Arc::clone(&t.c)).layer(axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from(([192, 0, 2, 1], 1))))
}

async fn admin_get(router: &Router, path: &str, headers: &[(&str, &str)]) -> axum::response::Response {
    let mut req = Request::builder().method("GET").uri(path);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    router.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
}

#[tokio::test]
async fn admin_ui_is_served_with_its_assets() {
    let t = start("admin-ui").await;
    let r = admin_router(&t);
    let page = admin_get(&r, "/", &[]).await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
    assert!(page.headers()["content-security-policy"].to_str().unwrap().contains("script-src 'self'"));
    assert_eq!(page.headers()["cache-control"], "no-store, no-transform");
    // A built asset (when the UI was built in): cached for good, its name being its hash.
    if let Some(asset) = admin::ui_asset_paths().into_iter().find(|p| p.starts_with("/assets/")) {
        let resp = admin_get(&r, asset, &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers()["cache-control"].to_str().unwrap().contains("immutable"));
    }
    assert_eq!(admin_get(&r, "/nothing-here.js", &[]).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn live_updates_want_the_admin_site_and_a_session() {
    let t = start("admin-live").await;
    let r = admin_router(&t);
    let upgrade = [
        ("connection", "upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-version", "13"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
    ];
    // Another site's page can't open it, even with the admin's cookie.
    let mut h = upgrade.to_vec();
    h.push(("origin", "https://evil.example"));
    assert_eq!(admin_get(&r, "/api/live", &h).await.status(), StatusCode::FORBIDDEN);
    // No origin at all (not a browser page) is refused too.
    assert_eq!(admin_get(&r, "/api/live", &upgrade).await.status(), StatusCode::FORBIDDEN);
    // The admin site, but nobody signed in.
    let mut h = upgrade.to_vec();
    h.push(("origin", "https://admin.example"));
    assert_eq!(admin_get(&r, "/api/live", &h).await.status(), StatusCode::UNAUTHORIZED);
    // Telling nobody is fine.
    t.c.publish(admin::live::Event::Metrics);
}

/// What 0.5.9's servers add to their metrics for the Servers page reaches the admin UI's
/// overview as sent: the matchmaking server's address checks by relay, and each member's
/// round trips on its links to the others.
#[tokio::test]
async fn link_round_trips_and_address_checks_reach_the_overview() {
    let t = start("link-rtt").await;
    let mm = t.join("mm-a").await;
    let relay = t.join("relay-b").await;
    let checks = json!([{ "relay": "relay-b", "checks": 10, "same": 7, "near": 2, "far": 1 }]);
    let rtt = json!([{ "to": "mm-a", "ms": 41.5, "min_ms": 40.0, "answered": 38, "lost": 1 }]);
    let post = |secret: String, metrics: Value| {
        let t = &t;
        async move { t.call("POST", "/v1/metrics", Some(&secret), Some(json!({ "metrics": metrics, "update": {} }))).await.0 }
    };
    assert_eq!(post(mm, json!({ "uptime_secs": 60, "relay_address_checks": checks })).await, StatusCode::OK);
    assert_eq!(post(relay, json!({ "uptime_secs": 60, "link_rtt": rtt })).await, StatusCode::OK);
    let o = t.c.admin_overview().await.unwrap();
    let server = |id: &str| o["servers"].as_array().unwrap().iter().find(|s| s["id"] == id).cloned().unwrap();
    assert_eq!(server("mm-a")["metrics"]["relay_address_checks"], checks);
    assert_eq!(server("relay-b")["metrics"]["link_rtt"], rtt);
}

/// A member's words reach the alerts (and the webhook's channel) only as plain text: its name,
/// and its update status, which is kept only as the fields its updater writes, each of its kind.
#[tokio::test]
async fn a_servers_words_in_alerts_are_plain_text() {
    let t = start("alert-words").await;
    let a = t.join("server-a").await;
    let name = "[sign in](https://evil.example) @everyone";
    let (status, v) = t
        .call(
            "POST",
            "/v1/heartbeat",
            Some(&a),
            Some(json!({ "name": name, "host": "server-a", "names": ["server-a"], "listed": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let report = json!({ "metrics": {}, "update": {
        "auto_update": true,
        "running": "1.0.0",
        "updater": { "state": "failed", "version": "[1.1](https://evil.example)", "error": "x".repeat(5000) },
        "verify": { "state": "mismatch", "detail": "[click here](https://evil.example/login)\n\n@here `code`" },
        "extra": "y".repeat(100_000),
    } });
    assert_eq!(t.call("POST", "/v1/metrics", Some(&a), Some(report)).await.0, StatusCode::OK);
    let kept: String = sqlx::query_scalar("SELECT update_status FROM servers WHERE id = 'server-a'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    let kept: Value = serde_json::from_str(&kept).unwrap();
    assert!(kept.get("extra").is_none(), "{kept}");
    assert_eq!((kept["running"].as_str(), kept["updater"]["state"].as_str()), (Some("1.0.0"), Some("failed")));
    assert!(kept["updater"]["version"].is_null(), "not a version");
    assert_eq!(kept["updater"]["error"].as_str().unwrap().chars().count(), 200);
    assert!(!kept["verify"]["detail"].as_str().unwrap().contains('\n'));
    // Not a status at all: kept as nothing.
    assert_eq!(metrics::update_status(&json!("nonsense")), json!({}));
    t.c.check_alerts().await.unwrap();
    let alerts = t.c.alerts().await.unwrap();
    let details: Vec<String> = alerts["active"].as_array().unwrap().iter().map(|a| a["detail"].as_str().unwrap().to_string()).collect();
    assert!(details.iter().any(|d| d.contains("update to ? failed")), "{details:?}");
    assert!(details.iter().any(|d| d.contains("click here")), "{details:?}");
    for d in &details {
        assert!(
            !d.contains("](") && !d.contains("://") && !d.contains("@everyone") && !d.contains("@here") && !d.contains('`'),
            "{d}"
        );
    }
}

#[tokio::test]
async fn reports_count_anonymised_players_traffic_and_alerts() {
    let t = start("reports").await;
    let a = t.join("server-a").await;
    // Two players online, a bad id (ignored), and traffic counters.
    let report = json!({ "metrics": {
        "players": { "online": 2 },
        "active": ["0123456789abcdef", "fedcba9876543210", "<script>"],
        "system": { "net_rx_bytes": 1000, "net_tx_bytes": 500 },
        "counters": { "failed_logins": 0 },
    }, "update": {} });
    assert_eq!(t.call("POST", "/v1/metrics", Some(&a), Some(report.clone())).await.0, StatusCode::OK);
    // The same two a minute later: still two players, two minutes each.
    assert_eq!(t.call("POST", "/v1/metrics", Some(&a), Some(report)).await.0, StatusCode::OK);
    let r = t.c.players_report(86_400).await.unwrap();
    assert_eq!(r["totals"]["players"], 2);
    assert_eq!(r["totals"]["new"], 2);
    assert_eq!(r["days"][0]["minutes"], 4);
    // The bandwidth report and the alert check run on what's there.
    let b = t.c.bandwidth(86_400, None).await.unwrap();
    assert!(b["allowances"].as_array().unwrap().iter().any(|a| a["server"] == "server-a"));
    t.c.check_alerts().await.unwrap();
    assert!(t.c.alerts().await.unwrap()["active"].as_array().unwrap().is_empty());
    // A pulse: kept for the live view, rate-limited like the rest.
    let pulse = json!({ "players": { "online": 2 }, "matches": 1, "counters": {} });
    assert_eq!(t.call("POST", "/v1/pulse", Some(&a), Some(pulse.clone())).await.0, StatusCode::OK);
    assert_eq!(t.call("POST", "/v1/pulse", None, Some(pulse.clone())).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(t.call("POST", "/v1/pulse", Some(&a), Some(json!({ "nonsense": true }))).await.0, StatusCode::BAD_REQUEST);
    assert!(t.c.pulses.lock().unwrap().contains_key("server-a"));
}

#[tokio::test]
async fn strangers_learn_nothing_from_bad_bodies() {
    let t = start("bad-bodies").await;
    // Without a server's secret: refused before the body is looked at.
    for path in [
        "/v1/heartbeat",
        "/v1/metrics",
        "/v1/pulse",
        "/v1/changes",
        "/v1/names/claim",
        "/v1/players",
        "/v1/actions/1",
        "/v1/reports",
    ] {
        let (status, v) = t.call("POST", path, None, Some(json!({ "nonsense": 1 }))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {v}");
    }
    // A bad body gets one plain answer, naming no fields.
    let (status, v) = t.call("POST", "/v1/join", None, Some(json!({ "nonsense": 1 }))).await;
    assert_eq!((status, v["error"].as_str()), (StatusCode::BAD_REQUEST, Some("not a valid request")));
    let secret = t.join("srv-a").await;
    let (status, v) = t.call("POST", "/v1/heartbeat", Some(&secret), Some(json!({ "nonsense": 1 }))).await;
    assert_eq!((status, v["error"].as_str()), (StatusCode::BAD_REQUEST, Some("not a valid request")));
}

#[tokio::test]
async fn an_address_adds_one_ping_per_server_in_a_while() {
    let t = start("ping-samples").await;
    t.join("srv-a").await;
    let report = json!({ "pings": [{ "server": "srv-a", "ms": 40 }, { "server": "srv-a", "ms": 41 }, { "server": "nowhere", "ms": 5 }] });
    let (status, v) = t.call("POST", "/v1/pings", None, Some(report.clone())).await;
    assert_eq!((status, v["recorded"].as_u64()), (StatusCode::OK, Some(1)), "{v}");
    let (status, v) = t.call("POST", "/v1/pings", None, Some(report)).await;
    assert_eq!((status, v["recorded"].as_u64()), (StatusCode::OK, Some(0)), "a second report counted again: {v}");
}

/// RL: a launcher's relay pings are kept as one batch with the picked one marked; an unknown
/// relay and an impossible ping are dropped, and a batch id that isn't one is left out.
#[tokio::test]
async fn a_launchers_relay_pings_are_one_batch_with_the_pick() {
    let t = start("relay-pings").await;
    t.join("relay-a").await;
    t.join("relay-b").await;
    let report = json!({ "batch": "00ff00ff00ff00ff", "pings": [
        { "server": "relay-a", "ms": 21, "picked": true },
        { "server": "relay-b", "ms": 180 },
        { "server": "nowhere", "ms": 30 },
        { "server": "relay-b", "ms": 0 },
    ] });
    let (status, v) = t.call("POST", "/v1/pings", None, Some(report)).await;
    assert_eq!((status, v["recorded"].as_u64()), (StatusCode::OK, Some(2)), "{v}");
    let rows: Vec<(String, i64, bool, String)> = sqlx::query_as("SELECT server_id, ms, picked, batch FROM player_pings ORDER BY ms")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(
        rows,
        vec![
            ("relay-a".into(), 21, true, "00ff00ff00ff00ff".into()),
            ("relay-b".into(), 180, false, "00ff00ff00ff00ff".into())
        ]
    );
    t.join("relay-c").await;
    let odd = json!({ "batch": "not a batch; DROP", "pings": [{ "server": "relay-c", "ms": 50 }] });
    assert_eq!(t.call("POST", "/v1/pings", None, Some(odd)).await.0, StatusCode::OK);
    let batch: String = sqlx::query_scalar("SELECT batch FROM player_pings WHERE server_id = 'relay-c'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(batch, "");
}

/// A players report entry.
fn player(id: i64, name: &str, identity: Option<&str>) -> Value {
    json!({ "id": id, "name": name, "identity": identity, "created_at": identity::now() - 86_400, "last_seen": identity::now(),
            "online": true, "play_seconds": 5400, "sessions": 12, "matches": 3, "banned": null })
}

#[tokio::test]
async fn players_and_sessions_are_taken_and_a_full_roster_deletes() {
    let t = start("players").await;
    let a = t.join("server-a").await;
    let now = identity::now();
    let body = json!({ "full": true,
        "players": [player(1007, "Exo", Some("ab12")), player(1008, "Kiwi", None), player(1009, "Tank", None), { "id": "nope" }],
        "sessions": [{ "id": 1, "player": 1007, "start": now - 600, "end": null }, { "id": 2, "player": 4242, "start": now - 60, "end": now }] });
    let (status, v) = t.call("POST", "/v1/players", Some(&a), Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        (v["ok"].as_bool(), v["players"].as_i64(), v["sessions"].as_i64(), v["skipped"].as_i64()),
        (Some(true), Some(3), Some(1), Some(2)),
        "{v}"
    );
    // Changes only: the session ends, a player is renamed; nobody is removed.
    let mut renamed = player(1009, "Tanker", None);
    renamed["online"] = json!(false);
    let body = json!({ "full": false, "players": [renamed.clone()], "sessions": [{ "id": 1, "player": 1007, "start": now - 600, "end": now - 10 }] });
    assert_eq!(t.call("POST", "/v1/players", Some(&a), Some(body)).await.0, StatusCode::OK);
    let ended: Option<i64> = sqlx::query_scalar("SELECT ended FROM play_sessions WHERE server_id = 'server-a' AND id = 1")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(ended, Some(now - 10));
    let list =
        t.c.player_list(&players::ListQuery {
            sort: "name".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let names: Vec<&str> = list["players"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Exo", "Kiwi", "Tanker"]);
    assert_eq!(list["players"][0]["week_seconds"], 590);
    // The whole roster again, without Kiwi: deleted there, so gone here; the sessions stay.
    let body = json!({ "full": true, "players": [player(1007, "Exo", Some("ab12")), renamed] });
    let (_, v) = t.call("POST", "/v1/players", Some(&a), Some(body)).await;
    assert_eq!(v["removed"], 1, "{v}");
    let list = t.c.player_list(&players::ListQuery::default()).await.unwrap();
    assert_eq!(list["total"], 2);
    // Search, filters.
    let found =
        t.c.player_list(&players::ListQuery {
            q: "xo".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(found["players"][0]["id"], 1007);
    let online =
        t.c.player_list(&players::ListQuery {
            online: "1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(online["total"], 1, "Tanker went offline: {online}");
    // The same identity on another server: "also on".
    let b = t.join("server-b").await;
    t.call("POST", "/v1/players", Some(&b), Some(json!({ "full": true, "players": [player(5, "Exo", Some("ab12"))] })))
        .await;
    // Only an identity linked where each account is counts.
    let unlinked = t.c.player_detail("server-a", 1007).await.unwrap().unwrap();
    assert_eq!(unlinked["others"], json!([]), "{unlinked}");
    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('ab12', 'server-a', 'Exo', 0), ('ab12', 'server-b', 'Exo', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    let found =
        t.c.player_list(&players::ListQuery {
            q: "ab12".into(),
            server: "server-a".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    // The row is the account seen last (server B's, if its roster came a second later).
    let shown = &found["players"][0];
    let other = if shown["server"] == "server-a" { "server-b" } else { "server-a" };
    assert_eq!(shown["also_on"], json!([other]), "{shown}");
    // One row for the person: both servers, their numbers added up; before the links, two.
    let all = t.c.player_list(&players::ListQuery::default()).await.unwrap();
    let exo: Vec<&Value> = all["players"].as_array().unwrap().iter().filter(|p| p["name"] == "Exo").collect();
    assert_eq!(exo.len(), 1, "{all}");
    assert_eq!(exo[0]["servers"], json!(["server-a", "server-b"]));
    assert_eq!(
        (exo[0]["accounts"].as_i64(), exo[0]["play_seconds"].as_i64(), exo[0]["sessions"].as_i64()),
        (Some(2), Some(10_800), Some(24))
    );
    assert_eq!(all["total"], 2, "Exo and Tanker: {all}");
    // A filter matching one of the accounts shows the person, with both servers.
    let on_b =
        t.c.player_list(&players::ListQuery {
            server: "server-b".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        (on_b["total"].as_i64(), on_b["players"][0]["servers"].as_array().map(Vec::len)),
        (Some(1), Some(2)),
        "{on_b}"
    );
    let d = t.c.player_detail("server-a", 1007).await.unwrap().unwrap();
    assert_eq!((d["sessions"][0]["seconds"].as_i64(), d["others"][0]["server"].as_str()), (Some(590), Some("server-b")));
    assert_eq!(d["days"].as_array().unwrap().len(), 30);
    assert_eq!(d["days"].as_array().unwrap().iter().map(|x| x["seconds"].as_i64().unwrap()).sum::<i64>(), 590);
}

#[tokio::test]
async fn players_reports_are_checked_and_capped() {
    let t = start("players-caps").await;
    let a = t.join("server-a").await;
    let (status, _) = t.call("POST", "/v1/players", None, Some(json!({ "players": [] }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = t.call("POST", "/v1/players", Some(&a), Some(json!({ "nonsense": 1 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let many: Vec<Value> = (0..=players::MAX_PLAYERS as i64).map(|i| json!({ "id": i, "name": "P" })).collect();
    let (status, _) = t.call("POST", "/v1/players", Some(&a), Some(json!({ "players": many }))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    // 2000 long-named players fit in one request (bigger than other calls may be).
    let many: Vec<Value> = (0..players::MAX_PLAYERS as i64).map(|i| player(i, &"N".repeat(64), Some(&"a".repeat(64)))).collect();
    let (status, v) = t.call("POST", "/v1/players", Some(&a), Some(json!({ "full": true, "players": many }))).await;
    assert_eq!((status, v["players"].as_i64()), (StatusCode::OK, Some(2000)), "{v}");
    // Names are cleaned, not refused; a name too long is cut.
    let body = json!({ "players": [{ "id": 1, "name": format!("Bad\u{202e}{}", "x".repeat(100)), "play_seconds": -3 }] });
    t.call("POST", "/v1/players", Some(&a), Some(body)).await;
    let (name, secs): (String, i64) = sqlx::query_as("SELECT name, play_seconds FROM players WHERE server_id = 'server-a' AND id = 1")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!((name.chars().count(), name.starts_with("Badx"), secs), (64, true, 0));
}

impl Test {
    /// The pending actions in a pulse's answer.
    async fn pulse_actions(&self, secret: &str) -> Vec<Value> {
        let (status, v) = self
            .call("POST", "/v1/pulse", Some(secret), Some(json!({ "players": { "online": 1 }, "counters": {} })))
            .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        v["actions"].as_array().unwrap().clone()
    }

    async fn action_done(&self, secret: &str, id: i64, result: Value) -> StatusCode {
        self.call("POST", &format!("/v1/actions/{id}"), Some(secret), Some(result)).await.0
    }
}

#[tokio::test]
async fn actions_go_with_the_pulse_and_only_their_server_answers() {
    let t = start("actions").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    t.call("POST", "/v1/players", Some(&a), Some(json!({ "full": true, "players": [player(1007, "Exo", None)] })))
        .await;
    let ban =
        t.c.queue_action("server-a", 1007, "ban", &json!({ "reason": "cheating", "until": null }), "admin1")
            .await
            .unwrap();
    let reset = t.c.queue_action("server-a", 1007, "reset_password", &json!({ "reason": "" }), "admin1").await.unwrap();
    let sent = t.pulse_actions(&a).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(
        (sent[0]["id"].as_i64(), sent[0]["kind"].as_str(), sent[0]["player"].as_i64()),
        (Some(ban), Some("ban"), Some(1007))
    );
    assert_eq!(sent[0]["reason"], "cheating");
    assert!(t.pulse_actions(&b).await.is_empty(), "server-b has none");
    // Sent again until answered; only server-a may answer.
    let result = json!({ "ok": true, "message": "Banned Exo", "password": null });
    assert_eq!(t.action_done(&b, ban, result.clone()).await, StatusCode::NOT_FOUND);
    assert_eq!(t.action_done(&a, ban, result).await, StatusCode::OK);
    let sent = t.pulse_actions(&a).await;
    assert_eq!(sent.len(), 1, "the ban is done: {sent:?}");
    let banned =
        t.c.player_list(&players::ListQuery {
            banned: "1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(banned["players"][0]["banned_accounts"], 1, "shown before the server's next report: {banned}");
    let d = t.c.player_detail("server-a", 1007).await.unwrap().unwrap();
    assert_eq!(d["player"]["banned"]["reason"], "cheating", "{d}");
    // A reset password: shown once, to the admin who asked.
    let result = json!({ "ok": true, "message": "Reset", "password": "temp-pass-123" });
    assert_eq!(t.action_done(&a, reset, result).await, StatusCode::OK);
    assert_eq!(t.c.read_action(reset, "admin2").await.unwrap().unwrap()["password"], Value::Null);
    let first = t.c.read_action(reset, "admin1").await.unwrap().unwrap();
    assert_eq!((first["status"].as_str(), first["password"].as_str()), (Some("done"), Some("temp-pass-123")));
    assert_eq!(t.c.read_action(reset, "admin1").await.unwrap().unwrap()["password"], Value::Null, "only once");
    // An hour without an answer: expired, and no longer sent.
    let kick = t.c.queue_action("server-a", 1007, "kick", &json!({}), "admin1").await.unwrap();
    sqlx::query("UPDATE player_actions SET created_at = created_at - 7200 WHERE id = ?")
        .bind(kick)
        .execute(&t.c.pool)
        .await
        .unwrap();
    assert!(t.pulse_actions(&a).await.is_empty());
    assert_eq!(t.c.read_action(kick, "admin1").await.unwrap().unwrap()["status"], "expired");
    // Results are checked.
    assert_eq!(t.action_done(&a, kick, json!({ "message": "?" })).await, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_rename_moves_the_players_name_across_the_network() {
    let t = start("rename").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let (kiwi, tank) = (identity::Identity::generate(), identity::Identity::generate());
    t.changes(&a, json!([link(&kiwi, "server-a", "Kiwi")])).await;
    t.changes(&b, json!([link(&tank, "server-b", "Tank")])).await;
    let roster = json!({ "full": true, "players": [player(1, "Kiwi", Some(&kiwi.global_id()))] });
    t.call("POST", "/v1/players", Some(&a), Some(roster)).await;
    // Another player's name is refused before anything is queued.
    assert!(t.c.rename_refused("server-a", 1, "TANK").await.unwrap().is_some());
    assert!(t.c.rename_refused("server-a", 1, "Kiwi2").await.unwrap().is_none());
    let id = t.c.queue_action("server-a", 1, "rename", &json!({ "name": "Kiwi2" }), "admin1").await.unwrap();
    assert_eq!(t.action_done(&a, id, json!({ "ok": true, "message": "Renamed", "password": null })).await, StatusCode::OK);
    assert_eq!(t.c.owner("kiwi2").await.unwrap(), Some(kiwi.global_id()));
    assert_eq!(t.c.owner("kiwi").await.unwrap(), None, "the old name is free");
    let username: String = sqlx::query_scalar("SELECT username FROM links WHERE server_id = 'server-a'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(username, "Kiwi2");
    // A failed one changes nothing.
    let id = t.c.queue_action("server-a", 1, "rename", &json!({ "name": "Kiwi3" }), "admin1").await.unwrap();
    t.action_done(&a, id, json!({ "ok": false, "message": "name taken here", "password": null })).await;
    assert_eq!(t.c.owner("kiwi3").await.unwrap(), None);
}

#[tokio::test]
async fn matches_are_stored_once_and_reported() {
    let t = start("matches").await;
    let a = t.join("server-a").await;
    let now = identity::now();
    let report = json!({ "metrics": { "players": { "online": 4 }, "counters": { "matches_started": 2, "failed_joins": 1 }, "matches": [
        { "mode": "svm", "map": 3_578_398_534_u32, "game_mode": 3, "started": now - 1800, "ended": now - 600, "players": 4, "private": false },
        { "mode": "coop", "map": 7, "game_mode": 1, "started": now - 1200, "ended": now - 300, "players": 2, "private": true },
        { "mode": "svm", "map": 7, "game_mode": 1, "started": now, "ended": now - 300, "players": 2 },
    ] }, "update": {} });
    // Sent twice (a retry): stored once. The bad one (ends before it starts) isn't.
    assert_eq!(t.call("POST", "/v1/metrics", Some(&a), Some(report.clone())).await.0, StatusCode::OK);
    assert_eq!(t.call("POST", "/v1/metrics", Some(&a), Some(report)).await.0, StatusCode::OK);
    let r = t.c.matches_report(7).await.unwrap();
    assert_eq!(r["totals"]["matches"], 2, "{r}");
    assert_eq!(r["totals"]["avg_seconds"], 1050.0);
    assert_eq!(r["totals"]["avg_players"], 3.0);
    assert_eq!((r["private"]["matches"].as_i64(), r["public"]["matches"].as_i64()), (Some(1), Some(1)));
    assert_eq!(r["days"].as_array().unwrap().len(), 7);
    let svm: i64 = r["days"].as_array().unwrap().iter().map(|d| d["svm"].as_i64().unwrap()).sum();
    assert_eq!(svm, 1);
    assert!(r["maps"].as_array().unwrap().iter().any(|m| m["map"] == 3_578_398_534_u32));
    // Older servers send no matches: nothing changes.
    t.c.record_matches("server-a", &Value::Null).await.unwrap();
}

#[tokio::test]
async fn play_time_comes_from_sessions_when_servers_send_them() {
    let t = start("play-time").await;
    let a = t.join("server-a").await;
    // Yesterday at noon (UTC): no session crosses midnight, whatever time the test runs.
    let now = identity::now();
    let noon = now - now % 86_400 - 86_400 + 43_200;
    let body = json!({ "full": true, "players": [player(1, "Exo", None), player(2, "Kiwi", None)], "sessions": [
        // Days ago: sessions are used from the day after a server's first.
        { "id": 1, "player": 1, "start": noon - 2 * 86_400, "end": noon - 2 * 86_400 + 600 },
        { "id": 2, "player": 1, "start": noon - 3600, "end": noon - 1800 },
        { "id": 3, "player": 2, "start": noon - 3000, "end": noon - 2400 },
    ] });
    assert_eq!(t.call("POST", "/v1/players", Some(&a), Some(body)).await.0, StatusCode::OK);
    let r = t.c.players_report(7 * 86_400).await.unwrap();
    let minutes: i64 = r["days"].as_array().unwrap().iter().map(|d| d["minutes"].as_i64().unwrap()).sum();
    assert_eq!(minutes, 40, "{r}");
    assert!(r["sessions_from"]["server-a"].is_i64());
    assert_eq!(r["totals"]["peak"], 2.0, "both played at once");
    assert_eq!(r["totals"]["players"], 2, "from sessions, though they cover only part of the week");
}

#[tokio::test]
async fn live_points_and_events_survive_a_restart() {
    let dir = std::env::temp_dir().join(format!("fe-coord-live-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("c.db").to_string_lossy().to_string();
    {
        let c = Coordinator::open(&db, "T".into()).await.unwrap();
        sqlx::query("INSERT INTO servers (id, secret_hash, joined_at) VALUES ('s', 'h', 0)")
            .execute(&c.pool)
            .await
            .unwrap();
        c.record_pulse("s", &json!({ "players": { "online": 1 }, "matches": 0, "counters": { "game_logins": 1 } }))
            .await
            .unwrap();
        // Ten seconds on (a point a second apart replaces the last).
        sqlx::query("UPDATE pulses SET at = at - 10").execute(&c.pool).await.unwrap();
        let last = c.pulses.lock().unwrap().get_mut("s").unwrap().last.as_mut().map(|l| l.0 -= 10);
        assert!(last.is_some());
        c.record_pulse("s", &json!({ "players": { "online": 3 }, "matches": 1, "counters": { "game_logins": 3 } }))
            .await
            .unwrap();
    }
    let c = Coordinator::open(&db, "T".into()).await.unwrap();
    assert_eq!(c.pulses.lock().unwrap()["s"].points.len(), 2);
    let feed = c.feed.lock().unwrap().clone();
    assert!(feed.iter().any(|e| e["text"] == "1 match started"), "{feed:?}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A signed-in admin's cookie for the admin router, their second factor proved `verified_ago`
/// seconds ago.
async fn admin_cookie(t: &Test, name: &str, verified_ago: i64) -> String {
    let now = identity::now();
    let id: i64 = sqlx::query_scalar("INSERT INTO admins (username, created_at) VALUES (?, ?) RETURNING id")
        .bind(name)
        .bind(now)
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    let token = admin::auth::random(32);
    sqlx::query(
        "INSERT INTO admin_sessions (token_hash, admin_id, stage, created_at, last_seen, verified_at, ip, country, user_agent)
         VALUES (?, ?, 'full', ?, ?, ?, '192.0.2.1', '', 'test')",
    )
    .bind(admin::auth::digest(&token))
    .bind(id)
    .bind(now)
    .bind(now)
    .bind(now - verified_ago)
    .execute(&t.c.pool)
    .await
    .unwrap();
    format!("__Host-fes-admin={token}")
}

async fn admin_call(router: &Router, method: &str, path: &str, cookie: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("cookie", cookie)
        .header("x-fes-admin", "1")
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn admins_manage_players_through_the_api() {
    let t = start("admin-players").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    t.call(
        "POST",
        "/v1/players",
        Some(&a),
        Some(json!({ "full": true, "players": [player(1007, "Exo", Some("ab12"))] })),
    )
    .await;
    assert_eq!(admin_call(&r, "GET", "/api/players", "", None).await.0, StatusCode::UNAUTHORIZED);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/players?q=exo&sort=play_time", &cookie, None).await;
    assert_eq!((status, v["total"].as_i64()), (StatusCode::OK, Some(1)), "{v}");
    let (status, v) = admin_call(&r, "GET", "/api/players/server-a/1007", &cookie, None).await;
    assert_eq!((status, v["player"]["name"].as_str()), (StatusCode::OK, Some("Exo")), "{v}");
    assert_eq!(admin_call(&r, "GET", "/api/players/server-a/1", &cookie, None).await.0, StatusCode::NOT_FOUND);
    // A kick needs a session; a ban a second factor proved lately.
    let (status, v) = admin_call(&r, "POST", "/api/players/server-a/1007/actions", &cookie, Some(json!({ "kind": "kick" }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let kick = v["actions"][0]["id"].as_i64().unwrap();
    let ban = json!({ "kind": "ban", "reason": "cheating", "until": identity::now() + 86_400 });
    let (status, v) = admin_call(&r, "POST", "/api/players/server-a/1007/actions", &cookie, Some(ban.clone())).await;
    assert_eq!((status, v["reverify"].as_bool()), (StatusCode::FORBIDDEN, Some(true)));
    let fresh = admin_cookie(&t, "admin2", 0).await;
    let (status, v) = admin_call(&r, "POST", "/api/players/server-a/1007/actions", &fresh, Some(ban)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    // Checked: kinds, names, reasons, ban ends.
    for bad in [
        json!({ "kind": "explode" }),
        json!({ "kind": "rename", "name": "x" }),
        json!({ "kind": "ban", "reason": "r".repeat(201) }),
        json!({ "kind": "ban", "until": 5 }),
    ] {
        let (status, _) = admin_call(&r, "POST", "/api/players/server-a/1007/actions", &fresh, Some(bad.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    // Every account of theirs, with all_servers.
    let b = t.join("server-b").await;
    t.call("POST", "/v1/players", Some(&b), Some(json!({ "full": true, "players": [player(9, "Exo", Some("ab12"))] })))
        .await;
    let all = json!({ "kind": "delete", "all_servers": true });
    // A server saying its player has someone's identity doesn't reach that person's accounts.
    let (_, v) = admin_call(&r, "POST", "/api/players/server-a/1007/actions", &fresh, Some(all.clone())).await;
    assert_eq!(v["actions"].as_array().unwrap().len(), 1, "{v}");
    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('ab12', 'server-a', 'Exo', 0), ('ab12', 'server-b', 'Exo', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    let (_, v) = admin_call(&r, "POST", "/api/players/server-a/1007/actions", &fresh, Some(all)).await;
    assert_eq!(v["actions"].as_array().unwrap().len(), 2, "{v}");
    let (status, v) = admin_call(&r, "GET", &format!("/api/actions/{kick}"), &cookie, None).await;
    assert_eq!((status, v["status"].as_str(), v["kind"].as_str()), (StatusCode::OK, Some("pending"), Some("kick")), "{v}");
    let audited: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit WHERE event LIKE 'player: %'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(audited, 4);
    let (status, v) = admin_call(&r, "GET", "/api/matches-report?days=30", &cookie, None).await;
    assert_eq!((status, v["days"].as_array().map(Vec::len)), (StatusCode::OK, Some(30)));
}

#[tokio::test]
async fn a_ban_is_across_the_network_and_reaches_accounts_made_later() {
    let t = start("network-bans").await;
    let r = admin_router(&t);
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let roster = |players: Vec<Value>| Some(json!({ "full": true, "players": players }));
    t.call("POST", "/v1/players", Some(&a), roster(vec![player(1007, "Exo", Some("ab12"))])).await;
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![player(9, "Exo", Some("ab12")), player(10, "Other", Some("cd34"))]),
    )
    .await;
    sqlx::query(
        "INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('ab12', 'server-a', 'Exo', 0), ('ab12', 'server-b', 'Exo', 0), ('cd34', 'server-b', 'Other', 0)",
    )
    .execute(&t.c.pool)
    .await
    .unwrap();
    let fresh = admin_cookie(&t, "admin2", 0).await;
    // Without all_servers: still every account of the identity, on every server.
    let ban = json!({ "kind": "ban", "reason": "aimbot", "until": null });
    let (status, v) = admin_call(&r, "POST", "/api/players/server-a/1007/actions", &fresh, Some(ban)).await;
    assert_eq!((status, v["actions"].as_array().map(Vec::len)), (StatusCode::OK, Some(2)), "{v}");
    let on_b = t.pulse_actions(&b).await;
    assert_eq!(
        (on_b.len(), on_b[0]["player"].as_i64(), on_b[0]["reason"].as_str()),
        (1, Some(9), Some("aimbot")),
        "{on_b:?}"
    );
    let d = t.c.player_detail("server-b", 9).await.unwrap().unwrap();
    assert_eq!(
        (d["network_ban"]["reason"].as_str(), d["network_ban"]["by"].as_str()),
        (Some("aimbot"), Some("admin2")),
        "{d}"
    );
    assert!(t.c.player_detail("server-b", 10).await.unwrap().unwrap()["network_ban"].is_null(), "another identity");
    // Server B carries it out, then the identity makes another account there.
    t.action_done(&b, on_b[0]["id"].as_i64().unwrap(), json!({ "ok": true, "message": "Banned" })).await;
    let mut banned = player(9, "Exo", Some("ab12"));
    banned["banned"] = json!({ "reason": "aimbot", "until": null, "at": identity::now() });
    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('ab12', 'server-b', 'Exo2', 0)")
        .execute(&t.c.pool)
        .await
        .ok();
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![banned.clone(), player(11, "Exo2", Some("ab12")), player(10, "Other", Some("cd34"))]),
    )
    .await;
    let later = t.pulse_actions(&b).await;
    assert_eq!(
        later.iter().map(|a| (a["kind"].as_str(), a["player"].as_i64())).collect::<Vec<_>>(),
        [(Some("ban"), Some(11))],
        "{later:?}"
    );
    // Asked once: the next report doesn't ask again while it's pending (or for an hour after).
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![banned, player(11, "Exo2", Some("ab12")), player(10, "Other", Some("cd34"))]),
    )
    .await;
    assert_eq!(t.pulse_actions(&b).await.len(), 1);
    // An unban lifts it everywhere, and later accounts are left alone.
    let (status, v) = admin_call(&r, "POST", "/api/players/server-b/9/actions", &fresh, Some(json!({ "kind": "unban" }))).await;
    assert_eq!((status, v["actions"].as_array().map(Vec::len)), (StatusCode::OK, Some(3)), "{v}");
    assert!(t.c.identity_ban("ab12").await.unwrap().is_none());
    t.call("POST", "/v1/players", Some(&b), roster(vec![player(12, "Exo3", Some("ab12"))])).await;
    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('ab12', 'server-b', 'Exo3', 0)")
        .execute(&t.c.pool)
        .await
        .ok();
    assert_eq!(t.c.enforce_identity_bans("server-b").await.unwrap(), 0);
}

#[tokio::test]
async fn stat_gains_far_above_normal_are_flagged_for_the_admins() {
    let t = start("stat-flags").await;
    let a = t.join("server-a").await;
    let now = identity::now();
    // 60 players ten minutes into a session gaining 10 each, and one five minutes in gaining
    // 100,000.
    let mut writes = Vec::new();
    for i in 0..61i64 {
        let who = format!("P{i}");
        let (started, gain) = if i == 60 { (now - 300, 100_000.0) } else { (now - 600, 10.0) };
        sqlx::query("INSERT INTO players (server_id, id, name, identity, updated_at) VALUES ('server-a', ?, ?, ?, 0)")
            .bind(i)
            .bind(&who)
            .bind(&who)
            .execute(&t.c.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO play_sessions (server_id, id, player, started, ended) VALUES ('server-a', ?, ?, ?, NULL)")
            .bind(i)
            .bind(i)
            .bind(started)
            .execute(&t.c.pool)
            .await
            .unwrap();
        writes.push(sw(i + 1, &who, 17, 1, 100, gain));
    }
    t.stats(&a, EPOCH, writes).await;
    let f = t.c.stat_flags().await.unwrap();
    let flags = f["flags"].as_array().unwrap();
    assert_eq!(flags.len(), 1, "{f}");
    assert_eq!((flags[0]["global_id"].as_str(), flags[0]["gain"].as_f64()), (Some("P60"), Some(100_000.0)), "{f}");
    assert!(flags[0]["times_normal"].as_f64().unwrap() > 10_000.0, "{f}");
    assert_eq!(f["stats"][0]["samples"], 61, "{f}");
    // Nothing changed for the players: the leaderboards keep it until an admin acts.
    assert_eq!(t.stat("P60", 17, 1, 100).await, Some(100_000.0));
    // An admin removing their stats deals with the flag.
    t.c.remove_stats("P60").await.unwrap();
    assert!(t.c.stat_flags().await.unwrap()["flags"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn too_few_gains_of_a_stat_flag_nothing() {
    let t = start("stat-flags-few").await;
    let a = t.join("server-a").await;
    sqlx::query("INSERT INTO players (server_id, id, name, identity, updated_at) VALUES ('server-a', 1, 'Huge', 'HUGE', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO play_sessions (server_id, id, player, started, ended) VALUES ('server-a', 1, 1, ?, NULL)")
        .bind(identity::now() - 60)
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.stats(&a, EPOCH, vec![sw(1, "HUGE", 17, 1, 100, 1e9)]).await;
    let f = t.c.stat_flags().await.unwrap();
    assert!(f["flags"].as_array().unwrap().is_empty(), "one gain is no normal to compare with: {f}");
}

/// A reported player with hardware ids (`ids`: (kind, a letter its hash is made of)).
fn on_pc(id: i64, name: &str, identity: Option<&str>, ids: &[(&str, char)]) -> Value {
    let mut p = player(id, name, identity);
    p["hardware"] = json!(ids.iter().map(|(kind, c)| json!({ "kind": kind, "hash": c.to_string().repeat(64) })).collect::<Vec<_>>());
    p
}

/// Exo (identity ab12, linked on server A) on his PC, banned by an admin until `until`.
async fn banned_exo(t: &Test, a: &str, until: i64) {
    let roster = |players: Vec<Value>| Some(json!({ "full": false, "players": players }));
    t.call(
        "POST",
        "/v1/players",
        Some(a),
        roster(vec![on_pc(1, "Exo", Some("ab12"), &[("machine-guid", 'a'), ("board-serial", 'b'), ("disk-serial", 'c')])]),
    )
    .await;
    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('ab12', 'server-a', 'Exo', 0), ('cd34', 'server-b', 'Exo2', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.set_identity_ban("ab12", Some(("aimbot", Some(until))), "admin1").await.unwrap();
}

#[tokio::test]
async fn a_ban_holds_for_the_pc_two_ids_ban_one_flags() {
    let t = start("hardware-bans").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let roster = |players: Vec<Value>| Some(json!({ "full": false, "players": players }));
    let until = identity::now() + 30 * 86_400;
    banned_exo(&t, &a, until).await;
    // A new identity on B with two of his ids: banned, as long as Exo is; one with one: flagged.
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![
            on_pc(7, "Exo2", Some("cd34"), &[("machine-guid", 'a'), ("disk-serial", 'c'), ("smbios-uuid", 'd')]),
            on_pc(8, "Sibling", Some("ef56"), &[("board-serial", 'b'), ("disk-serial", 'e')]),
        ]),
    )
    .await;
    let on_b = t.pulse_actions(&b).await;
    assert_eq!(
        on_b.iter().map(|a| (a["kind"].as_str(), a["player"].as_i64(), a["until"].as_i64())).collect::<Vec<_>>(),
        [(Some("ban"), Some(7), Some(until))],
        "{on_b:?}"
    );
    assert!(on_b[0]["reason"].as_str().unwrap().contains("aimbot"));
    let ban = t.c.identity_ban("cd34").await.unwrap().expect("the new, linked identity is banned across the network");
    assert_eq!((ban.1, ban.3.as_str()), (Some(until), "hardware"));
    assert!(t.c.identity_ban("ef56").await.unwrap().is_none(), "one id in common only flags");
    let d = t.c.player_detail("server-b", 8).await.unwrap().unwrap();
    assert_eq!(
        (d["hardware"]["matches"][0]["outcome"].as_str(), d["hardware"]["matches"][0]["name"].as_str()),
        (Some("flag"), Some("Exo")),
        "{d}"
    );
    let d = t.c.player_detail("server-b", 7).await.unwrap().unwrap();
    assert_eq!(d["hardware"]["matches"][0]["matched"].as_i64(), Some(2), "{d}");
    assert!(d.to_string().find(&"a".repeat(64)).is_none(), "never the hashes");
    // Reported again: not asked twice.
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![on_pc(7, "Exo2", Some("cd34"), &[("machine-guid", 'a'), ("disk-serial", 'c')])]),
    )
    .await;
    assert_eq!(t.pulse_actions(&b).await.len(), 1);
    // A ban made for a PC never leads to another: Exo2's PC bans nobody.
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![on_pc(9, "Other", Some("gh78"), &[("smbios-uuid", 'd'), ("disk-serial", 'e')])]),
    )
    .await;
    assert_eq!(t.pulse_actions(&b).await.len(), 1);
}

/// A member server can't ban anyone elsewhere with what it says of its own players: a ban it
/// only claims, ids it adds to a banned player afterwards, or an identity it names unlinked.
#[tokio::test]
async fn what_a_server_says_of_its_players_bans_no_one_elsewhere() {
    let t = start("hardware-forged").await;
    let (a, b, rogue) = (t.join("server-a").await, t.join("server-b").await, t.join("server-r").await);
    let roster = |players: Vec<Value>| Some(json!({ "full": false, "players": players }));
    // The victim plays on B.
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![on_pc(5, "Victim", Some("vv11"), &[("machine-guid", '5'), ("disk-serial", '6')])]),
    )
    .await;
    // The rogue server claims a banned player of its own with the victim's ids: no admin made that ban.
    let mut fake = on_pc(1, "Fake", Some("ff00"), &[("machine-guid", '5'), ("disk-serial", '6')]);
    fake["banned"] = json!({ "reason": "made up", "until": null, "at": identity::now() });
    t.call("POST", "/v1/players", Some(&rogue), roster(vec![fake])).await;
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![on_pc(5, "Victim", Some("vv11"), &[("machine-guid", '5'), ("disk-serial", '6')])]),
    )
    .await;
    assert!(t.pulse_actions(&b).await.is_empty(), "a ban a server only claims");
    // An admin banned Exo; ids added to him after the ban don't count.
    let until = identity::now() + 86_400;
    banned_exo(&t, &a, until).await;
    sqlx::query("UPDATE player_hardware SET first_seen = first_seen - 1000 WHERE server_id = 'server-a'")
        .execute(&t.c.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE identity_bans SET at = at - 500 WHERE identity = 'ab12'")
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.call(
        "POST",
        "/v1/players",
        Some(&a),
        roster(vec![on_pc(1, "Exo", Some("ab12"), &[("machine-guid", '5'), ("disk-serial", '6')])]),
    )
    .await;
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![on_pc(5, "Victim", Some("vv11"), &[("machine-guid", '5'), ("disk-serial", '6')])]),
    )
    .await;
    assert!(t.pulse_actions(&b).await.is_empty(), "ids added after the ban");
    // On Exo's PC, a player the rogue server says is the victim's identity: only that account.
    t.call(
        "POST",
        "/v1/players",
        Some(&rogue),
        roster(vec![on_pc(2, "Spoof", Some("vv11"), &[("machine-guid", 'a'), ("board-serial", 'b')])]),
    )
    .await;
    assert_eq!(t.pulse_actions(&rogue).await.len(), 1);
    assert!(t.c.identity_ban("vv11").await.unwrap().is_none(), "an identity named, not linked");
    // The victim linked on the rogue server once as "RealV"; another row it says is theirs isn't.
    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('vv11', 'server-r', 'RealV', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.call(
        "POST",
        "/v1/players",
        Some(&rogue),
        roster(vec![on_pc(3, "Spoof2", Some("vv11"), &[("machine-guid", 'a'), ("board-serial", 'b')])]),
    )
    .await;
    assert!(t.c.identity_ban("vv11").await.unwrap().is_none(), "an identity on a row that didn't link it");
    // An admin's ban of an account, then their unban: the server still saying it's banned holds nothing.
    let mut held = on_pc(4, "Held", None, &[("disk-serial", '7'), ("smbios-uuid", '8')]);
    held["banned"] = json!({ "reason": "test", "until": null, "at": identity::now() });
    t.call("POST", "/v1/players", Some(&a), roster(vec![held])).await;
    for (kind, status) in [("ban", "done"), ("unban", "pending")] {
        sqlx::query("INSERT INTO player_actions (server_id, player, kind, args, created_by, created_at, status) VALUES ('server-a', 4, ?, '{\"reason\":\"test\",\"until\":null}', 'admin1', ?, ?)")
            .bind(kind)
            .bind(identity::now() + 10)
            .bind(status)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![on_pc(6, "Fresh", None, &[("disk-serial", '7'), ("smbios-uuid", '8')])]),
    )
    .await;
    assert!(t.pulse_actions(&b).await.is_empty(), "a ban an admin took back");
    // An admin's ban of an account it carried out, not taken back: its PC holds, for that ban's end.
    let end = identity::now() + 3600;
    t.call(
        "POST",
        "/v1/players",
        Some(&a),
        roster(vec![on_pc(9, "Kept", None, &[("disk-serial", '4'), ("smbios-uuid", '3')])]),
    )
    .await;
    sqlx::query("INSERT INTO player_actions (server_id, player, kind, args, created_by, created_at, status) VALUES ('server-a', 9, 'ban', ?, 'admin1', ?, 'done')")
        .bind(json!({ "reason": "griefing", "until": end }).to_string())
        .bind(identity::now() + 10)
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![on_pc(10, "Fresh2", None, &[("disk-serial", '4'), ("smbios-uuid", '3')])]),
    )
    .await;
    let on_b = t.pulse_actions(&b).await;
    assert_eq!(
        on_b.iter().map(|a| (a["player"].as_i64(), a["until"].as_i64())).collect::<Vec<_>>(),
        [(Some(10), Some(end))],
        "{on_b:?}"
    );
}

/// A new account soon after an admin's ban that signs in from the banned player's network, or
/// whose friends are mostly theirs, is flagged (never banned); one with neither isn't.
#[tokio::test]
async fn a_banned_player_back_under_a_new_name_is_flagged() {
    let t = start("hardware-evasion").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let roster = |players: Vec<Value>| Some(json!({ "full": false, "players": players }));
    t.call(
        "POST",
        "/v1/players",
        Some(&a),
        roster(vec![on_pc(1, "Exo", Some("ab12"), &[("machine-guid", 'a'), ("network", '1')])]),
    )
    .await;
    sqlx::query("UPDATE player_hardware SET first_seen = first_seen - 100").execute(&t.c.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('ab12', 'server-a', 'Exo', 0), ('cd34', 'server-b', 'Neo', 0), ('ef56', 'server-b', 'Pal', 0), ('gh78', 'server-b', 'Stranger', 0)",
    )
    .execute(&t.c.pool)
    .await
    .unwrap();
    for (x, y) in [
        ("ab12", "f1"),
        ("f2", "ab12"),
        ("ab12", "f3"),
        ("ef56", "f1"),
        ("f2", "ef56"),
        ("ef56", "f3"),
        ("ef56", "f4"),
    ] {
        sqlx::query("INSERT INTO friendships (a, b, friends, updated) VALUES (?, ?, 1, 0)")
            .bind(x)
            .bind(y)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    t.c.set_identity_ban("ab12", Some(("aimbot", None)), "admin1").await.unwrap();
    let new = |id: i64, name: &str, identity: &str, ids: &[(&str, char)]| {
        let mut p = on_pc(id, name, Some(identity), ids);
        p["created_at"] = json!(identity::now());
        p
    };
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![
            new(7, "Neo", "cd34", &[("machine-guid", 'b'), ("network", '1')]),
            new(8, "Pal", "ef56", &[("machine-guid", 'c'), ("network", '2')]),
            new(9, "Stranger", "gh78", &[("machine-guid", 'd'), ("network", '3')]),
        ]),
    )
    .await;
    assert!(t.pulse_actions(&b).await.is_empty(), "flags only, never a ban (one network id isn't a PC)");
    let evasion = |d: Value| d["hardware"]["matches"].as_array().unwrap().iter().find(|m| m["outcome"] == "evasion").cloned();
    let neo = evasion(t.c.player_detail("server-b", 7).await.unwrap().unwrap()).expect("the same network");
    assert!(neo["detail"].as_str().unwrap().contains("same network"), "{neo}");
    let pal = evasion(t.c.player_detail("server-b", 8).await.unwrap().unwrap()).expect("friends mostly theirs");
    assert!(pal["detail"].as_str().unwrap().contains("3 of their 4 friends"), "{pal}");
    assert!(evasion(t.c.player_detail("server-b", 9).await.unwrap().unwrap()).is_none());
}

#[tokio::test]
async fn ids_many_share_never_ban_nor_do_ended_bans() {
    let t = start("hardware-shared").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let roster = |players: Vec<Value>| Some(json!({ "full": false, "players": players }));
    // Five players who aren't banned share an OEM's board serial and a cloned machine id.
    let shared: Vec<Value> = (20..25)
        .map(|i| on_pc(i, &format!("P{i}"), Some(&format!("id{i}")), &[("board-serial", 'f'), ("machine-guid", '9')]))
        .collect();
    t.call("POST", "/v1/players", Some(&b), roster(shared)).await;
    let mut cheat = on_pc(1, "Cheat", Some("ab12"), &[("board-serial", 'f'), ("machine-guid", '9')]);
    cheat["banned"] = json!({ "reason": "wallhack", "until": null, "at": identity::now() });
    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('ab12', 'server-a', 'Cheat', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.set_identity_ban("ab12", Some(("wallhack", None)), "admin1").await.unwrap();
    // A ban that ran out holds nothing.
    let mut old = on_pc(2, "Old", Some("cd34"), &[("disk-serial", '1'), ("smbios-uuid", '2')]);
    old["banned"] = json!({ "reason": "spam", "until": identity::now() - 60, "at": identity::now() - 86_400 });
    t.call("POST", "/v1/players", Some(&a), roster(vec![cheat, old])).await;
    t.call(
        "POST",
        "/v1/players",
        Some(&b),
        roster(vec![
            on_pc(30, "New", Some("gh78"), &[("board-serial", 'f'), ("machine-guid", '9')]),
            on_pc(31, "Back", Some("ij90"), &[("disk-serial", '1'), ("smbios-uuid", '2')]),
        ]),
    )
    .await;
    assert!(t.pulse_actions(&b).await.is_empty());
    // A new account on a virtual machine is flagged for the admins.
    let mut vm = on_pc(40, "Vee", Some("kl12"), &[("machine-guid", '3')]);
    vm["vm"] = json!("VMware");
    t.call("POST", "/v1/players", Some(&b), roster(vec![vm])).await;
    let d = t.c.player_detail("server-b", 40).await.unwrap().unwrap();
    assert_eq!(
        (d["hardware"]["vm"].as_str(), d["hardware"]["matches"][0]["outcome"].as_str()),
        (Some("VMware"), Some("vm")),
        "{d}"
    );
}

/// F1: a high score far above everyone else's on that mission, or a best time far below, is
/// flagged once enough players have one there; ordinary ones aren't.
#[tokio::test]
async fn records_far_from_everyone_elses_are_flagged() {
    let t = start("record-flags").await;
    let context = 101;
    let mut put = |who: String, board: u32, stat: u32, value: f64| {
        let pool = t.c.pool.clone();
        async move {
            sqlx::query("INSERT INTO global_stats (global_id, board, context, stat, value, updated_at) VALUES (?, ?, ?, ?, ?, 0)")
                .bind(who)
                .bind(board)
                .bind(context)
                .bind(stat)
                .bind(value)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    for i in 0..25 {
        put(format!("p{i}"), 22, 153, 1000.0 + f64::from(i) * 10.0).await;
        put(format!("p{i}"), 23, 154, 600.0 + f64::from(i) * 5.0).await;
    }
    put(String::from("cheat"), 22, 153, 9000.0).await;
    put(String::from("speedy"), 23, 154, 50.0).await;
    let v = t.c.stat_flags().await.unwrap();
    let found: Vec<(&str, &str)> = v["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["global_id"].as_str().unwrap(), r["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(found, [("speedy", "fast"), ("cheat", "high")], "{v}");
}

/// A stat write: `value` to `stat` on `board` in `context`, for `who` (named after them).
fn sw(id: i64, who: &str, board: u32, context: u32, stat: u32, value: f64) -> Value {
    json!({ "id": id, "global_id": who, "name": format!("Name{who}"), "board": board, "context": context, "stat": stat, "value": value })
}

const EPOCH: &str = "0123456789abcdef";

impl Test {
    /// Sends stat writes, for people linked on every server; answers the last applied id.
    async fn stats(&self, secret: &str, epoch: &str, writes: Vec<Value>) -> i64 {
        for w in &writes {
            if let Some(who) = w["global_id"].as_str() {
                sqlx::query("INSERT OR IGNORE INTO links (global_id, server_id, username, linked_at) SELECT ?, id, ?, 0 FROM servers")
                    .bind(who)
                    .bind(format!("Name{who}"))
                    .execute(&self.c.pool)
                    .await
                    .unwrap();
            }
        }
        self.unlinked_stats(secret, epoch, writes).await
    }

    /// Sends stat writes as they are; answers the last applied id.
    async fn unlinked_stats(&self, secret: &str, epoch: &str, writes: Vec<Value>) -> i64 {
        let (status, v) = self.call("POST", "/v1/stats", Some(secret), Some(json!({ "epoch": epoch, "writes": writes }))).await;
        assert_eq!((status, v["ok"].as_bool()), (StatusCode::OK, Some(true)), "{v}");
        v["last_id"].as_i64().unwrap()
    }

    async fn stat(&self, who: &str, board: u32, context: u32, stat: u32) -> Option<f64> {
        sqlx::query_scalar("SELECT value FROM global_stats WHERE global_id = ? AND board = ? AND context = ? AND stat = ?")
            .bind(who)
            .bind(board)
            .bind(context)
            .bind(stat)
            .fetch_optional(&self.c.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn stats_only_for_people_linked_on_the_server() {
    let t = start("stats-linked").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    sqlx::query("INSERT INTO links (global_id, server_id, username, linked_at) VALUES ('EXO', 'server-b', 'Exo', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    // Server A makes up stats for a player linked only on B: skipped, but done with.
    assert_eq!(t.unlinked_stats(&a, EPOCH, vec![sw(1, "EXO", 17, 1, 100, 5.0)]).await, 1);
    assert_eq!(t.stat("EXO", 17, 1, 100).await, None);
    assert_eq!(t.unlinked_stats(&b, EPOCH, vec![sw(1, "EXO", 17, 1, 100, 7.0)]).await, 1);
    assert_eq!(t.stat("EXO", 17, 1, 100).await, Some(7.0));
}

#[tokio::test]
async fn stat_writes_apply_once_per_sequence() {
    let t = start("stats-seq").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let writes = vec![sw(1, "EXO", 17, 1, 100, 5.0), sw(2, "EXO", 17, 1, 100, 5.0), sw(3, "EXO", 17, 1, 100, 5.0)];
    assert_eq!(t.stats(&a, EPOCH, writes.clone()).await, 3);
    assert_eq!(t.stat("EXO", 17, 1, 100).await, Some(15.0));
    // Sent again (the answer was lost): nothing changes.
    assert_eq!(t.stats(&a, EPOCH, writes.clone()).await, 3);
    assert_eq!(t.stat("EXO", 17, 1, 100).await, Some(15.0));
    // Partly new, out of order: only the new ones, in order.
    assert_eq!(
        t.stats(&a, EPOCH, vec![sw(5, "EXO", 17, 1, 100, 1.0), sw(3, "EXO", 17, 1, 100, 5.0), sw(4, "EXO", 17, 1, 100, 1.0)])
            .await,
        5
    );
    assert_eq!(t.stat("EXO", 17, 1, 100).await, Some(17.0));
    // A server whose database was reset starts again, and another server has its own sequence.
    assert_eq!(t.stats(&a, "fedcba9876543210", writes[..2].to_vec()).await, 2);
    assert_eq!(t.stats(&b, EPOCH, writes[..1].to_vec()).await, 1);
    assert_eq!(t.stat("EXO", 17, 1, 100).await, Some(32.0));
    // Nothing to apply: the last id as it was.
    assert_eq!(t.stats(&a, EPOCH, vec![]).await, 5);
    assert_eq!(t.stats(&a, "00000000000000aa", vec![]).await, 0);
}

#[tokio::test]
async fn stat_writes_add_up_as_the_board_says() {
    let t = start("stats-agg").await;
    let a = t.join("server-a").await;
    t.stats(
        &a,
        EPOCH,
        vec![
            // Add: kills on a ladder.
            sw(1, "EXO", 17, 2, 100, 3.0),
            sw(2, "EXO", 17, 2, 100, 4.0),
            // Maximum and Minimum: longest and shortest life in Spies vs Mercs.
            sw(3, "EXO", 10, 228, 212, 50.0),
            sw(4, "EXO", 10, 228, 212, 30.0),
            sw(5, "EXO", 10, 228, 213, 50.0),
            sw(6, "EXO", 10, 228, 213, 30.0),
            sw(7, "EXO", 10, 228, 213, 40.0),
            // Overwrite: a mission's high score.
            sw(8, "EXO", 22, 100, 153, 900.0),
            sw(9, "EXO", 22, 100, 153, 700.0),
        ],
    )
    .await;
    assert_eq!(t.stat("EXO", 17, 2, 100).await, Some(7.0));
    assert_eq!(t.stat("EXO", 10, 228, 212).await, Some(50.0));
    assert_eq!(t.stat("EXO", 10, 228, 213).await, Some(30.0));
    assert_eq!(t.stat("EXO", 22, 100, 153).await, Some(700.0));
    let name: String = sqlx::query_scalar("SELECT name FROM global_names WHERE global_id = 'EXO'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(name, "NameEXO");
    // A write naming them otherwise doesn't rename them: the name is the one they linked by.
    let mut posing = sw(10, "EXO", 17, 2, 100, 1.0);
    posing["name"] = json!("JDevWebb (admin)");
    t.stats(&a, EPOCH, vec![posing]).await;
    let name: String = sqlx::query_scalar("SELECT name FROM global_names WHERE global_id = 'EXO'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(name, "NameEXO");
}

#[tokio::test]
async fn invalid_stat_writes_are_skipped() {
    let t = start("stats-invalid").await;
    let a = t.join("server-a").await;
    let mut bad_name = sw(10, "EXO", 17, 1, 100, 1.0);
    bad_name["name"] = json!("Ex\u{202e}o");
    let last = t
        .stats(
            &a,
            EPOCH,
            vec![
                sw(1, "EXO", 99, 0, 100, 1.0),        // no such board
                sw(2, "EXO", 17, 0, 100, 1.0),        // no such context on it
                sw(3, "EXO", 17, 1, 999, 1.0),        // no such stat on it
                sw(4, "EXO", 10, 227, 102, 1.0),      // a ratio
                sw(5, "EXO", 17, 1, 100, 2e12),       // too large
                sw(6, "not an id!", 17, 1, 100, 1.0), // not a global id
                sw(7, &"A".repeat(129), 17, 1, 100, 1.0),
                json!({ "id": 8, "global_id": "EXO" }), // not a write
                json!({ "id": 9, "global_id": "EXO", "board": -1, "context": 1, "stat": 100, "value": 1 }),
                bad_name, // applied, but the name isn't taken
            ],
        )
        .await;
    assert_eq!(last, 10, "skipped writes are done with too");
    let stored: Vec<(String, u32, u32, u32, f64)> = sqlx::query_as("SELECT global_id, board, context, stat, value FROM global_stats")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(stored, [("EXO".to_string(), 17, 1, 100, 1.0)]);
    let names: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM global_names").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(names, 0);
    // Whole requests that aren't right.
    for (bad, want) in [
        (json!({ "epoch": "xyz", "writes": [] }), StatusCode::BAD_REQUEST),
        (json!({ "epoch": "0123456789abcdeg", "writes": [] }), StatusCode::BAD_REQUEST),
        (json!({ "epoch": EPOCH }), StatusCode::BAD_REQUEST),
        (
            json!({ "epoch": EPOCH, "writes": (1..=1001).map(|i| sw(i, "EXO", 17, 1, 100, 1.0)).collect::<Vec<_>>() }),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let (status, _) = t.call("POST", "/v1/stats", Some(&a), Some(bad)).await;
        assert_eq!(status, want);
    }
    assert_eq!(t.stat("EXO", 17, 1, 100).await, Some(1.0));
}

#[tokio::test]
async fn leaderboards_rank_across_servers() {
    let t = start("stats-boards").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    // Kills on ladder 1 (leaderboard 10): EXO plays on both servers, so 7 + 6 = 13.
    t.stats(
        &a,
        EPOCH,
        vec![sw(1, "EXO", 17, 1, 100, 7.0), sw(2, "KIWI", 17, 1, 100, 10.0), sw(3, "ZED", 17, 1, 100, 10.0)],
    )
    .await;
    t.stats(&b, EPOCH, vec![sw(1, "EXO", 17, 1, 100, 6.0), sw(2, "EXO", 17, 1, 122, 2.0)]).await;
    // Best times on solo mission 101 (leaderboard 2): lowest first, times never set left out.
    t.stats(
        &a,
        "1111111111111111",
        vec![
            sw(1, "EXO", 23, 101, 154, 90.0),
            sw(2, "KIWI", 23, 101, 154, 60.0),
            sw(3, "ZED", 23, 101, 154, 120.0),
            sw(4, "NONE", 23, 101, 154, f64::from(i32::MAX)),
            sw(5, "ZERO", 23, 101, 154, 0.0),
        ],
    )
    .await;
    let (status, v) = t.call("GET", "/v1/leaderboards", Some(&a), None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let list = |v: &Value, l: u64, c: u64| v["lists"].as_array().unwrap().iter().find(|x| x["leaderboard"] == l && x["context"] == c).cloned();
    let kills = list(&v, 10, 1).unwrap();
    assert_eq!(kills["total"], 3);
    let order: Vec<(&str, i64, f64)> = kills["top"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["global_id"].as_str().unwrap(), r["rank"].as_i64().unwrap(), r["value"].as_f64().unwrap()))
        .collect();
    assert_eq!(order, [("EXO", 1, 13.0), ("KIWI", 2, 10.0), ("ZED", 3, 10.0)]);
    assert_eq!(kills["top"][0]["name"], "NameEXO");
    assert_eq!(kills["top"][0]["stats"], json!([[100, 13.0], [122, 2.0]]));
    let times = list(&v, 2, 101).unwrap();
    let order: Vec<&str> = times["top"].as_array().unwrap().iter().map(|r| r["global_id"].as_str().unwrap()).collect();
    assert_eq!((order, times["total"].as_i64()), (vec!["KIWI", "EXO", "ZED"], Some(3)));
    // Empty lists are left out; wins on ladder 1 has EXO's 2.
    assert!(list(&v, 10, 2).is_none() && list(&v, 1, 100).is_none());
    assert_eq!(list(&v, 7, 1).unwrap()["total"], 1);
    // count, at most 100.
    let (_, v) = t.call("GET", "/v1/leaderboards?count=1", Some(&a), None).await;
    assert_eq!(list(&v, 10, 1).unwrap()["top"].as_array().unwrap().len(), 1);
    assert_eq!(list(&v, 10, 1).unwrap()["total"], 3);
    for bad in ["0", "101", "x"] {
        let (status, _) = t.call("GET", &format!("/v1/leaderboards?count={bad}"), Some(&a), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // Where people are, and every list's size.
    let (status, v) = t.call("POST", "/v1/leaderboards/players", Some(&b), Some(json!({ "ids": ["ZED", "NOBODY", 5] }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let ranks = v["ranks"].as_array().unwrap();
    assert_eq!(ranks.len(), 2, "{v}");
    let zed_kills = ranks.iter().find(|r| r["leaderboard"] == 10).unwrap();
    assert_eq!(
        (&zed_kills["global_id"], &zed_kills["context"], &zed_kills["rank"], &zed_kills["value"], &zed_kills["stats"]),
        (&json!("ZED"), &json!(1), &json!(3), &json!(10.0), &json!([[100, 10.0]]))
    );
    let zed_time = ranks.iter().find(|r| r["leaderboard"] == 2).unwrap();
    assert_eq!((&zed_time["rank"], &zed_time["context"], &zed_time["name"]), (&json!(3), &json!(101), &json!("NameZED")));
    let totals = v["totals"].as_array().unwrap();
    assert!(totals.contains(&json!({ "leaderboard": 10, "context": 1, "total": 3 })));
    assert!(totals.contains(&json!({ "leaderboard": 2, "context": 101, "total": 3 })));
    assert_eq!(totals.len(), 3, "{v}");
    let (status, _) = t.call("POST", "/v1/leaderboards/players", Some(&b), Some(json!({ "ids": vec!["X"; 201] }))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // Everything kept for them.
    let (status, v) = t.call("POST", "/v1/stats/players", Some(&b), Some(json!({ "ids": ["EXO", "ZERO"] }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        v["stats"],
        json!([
            { "global_id": "EXO", "board": 17, "context": 1, "stat": 100, "value": 13.0 },
            { "global_id": "EXO", "board": 17, "context": 1, "stat": 122, "value": 2.0 },
            { "global_id": "EXO", "board": 23, "context": 101, "stat": 154, "value": 90.0 },
            { "global_id": "ZERO", "board": 23, "context": 101, "stat": 154, "value": 0.0 },
        ])
    );
}

#[tokio::test]
async fn stats_are_for_members_only() {
    let t = start("stats-auth").await;
    let a = t.join("server-a").await;
    t.stats(&a, EPOCH, vec![sw(1, "EXO", 17, 1, 100, 1.0)]).await;
    for secret in [None, Some("not-a-secret")] {
        for (method, path, body) in [
            ("POST", "/v1/stats", Some(json!({ "epoch": EPOCH, "writes": [sw(2, "EXO", 17, 1, 100, 100.0)] }))),
            ("GET", "/v1/leaderboards", None),
            ("POST", "/v1/leaderboards/players", Some(json!({ "ids": ["EXO"] }))),
            ("POST", "/v1/stats/players", Some(json!({ "ids": ["EXO"] }))),
        ] {
            let (status, v) = t.call(method, path, secret, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            assert!(v.get("stats").is_none() && v.get("lists").is_none());
        }
    }
    assert_eq!(t.stat("EXO", 17, 1, 100).await, Some(1.0));
}

#[tokio::test]
async fn admins_see_leaderboards_and_remove_stats() {
    let t = start("stats-admin").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    t.stats(
        &a,
        EPOCH,
        vec![sw(1, "EXO", 17, 1, 100, 7.0), sw(2, "CHEAT", 17, 1, 100, 99999.0), sw(3, "CHEAT", 17, 1, 122, 500.0)],
    )
    .await;
    assert_eq!(admin_call(&r, "GET", "/api/leaderboards", "", None).await.0, StatusCode::UNAUTHORIZED);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/leaderboards?leaderboard=10&context=1&count=10", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["leaderboards"].as_array().unwrap().len(), stat_boards::LEADERBOARDS.len());
    assert_eq!(v["leaderboards"][1]["contexts"].as_array().unwrap().len(), 13);
    assert_eq!(v["list"]["top"][0]["global_id"], "CHEAT");
    assert_eq!(v["list"]["total"], 2);
    assert!(v["lists"].as_array().unwrap().contains(&json!({ "leaderboard": 7, "context": 1, "total": 1 })));
    for bad in [
        "leaderboard=99&context=1",
        "leaderboard=10&context=4",
        "leaderboard=10",
        "leaderboard=10&context=1&count=101",
    ] {
        assert_eq!(
            admin_call(&r, "GET", &format!("/api/leaderboards?{bad}"), &cookie, None).await.0,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    // The servers' answer is made now, and forgotten when stats are removed.
    let (_, before) = t.call("GET", "/v1/leaderboards", Some(&a), None).await;
    let kills = before["lists"].as_array().unwrap().iter().find(|l| l["leaderboard"] == 10).unwrap();
    assert_eq!(kills["top"].as_array().unwrap().len(), 2, "{before}");

    // Removing wants a second factor proved lately.
    let (status, v) = admin_call(&r, "DELETE", "/api/stats/CHEAT", &cookie, None).await;
    assert_eq!((status, v["reverify"].as_bool()), (StatusCode::FORBIDDEN, Some(true)));
    let fresh = admin_cookie(&t, "admin2", 0).await;
    let (status, v) = admin_call(&r, "DELETE", "/api/stats/CHEAT", &fresh, None).await;
    assert_eq!((status, v["removed"].as_u64()), (StatusCode::OK, Some(2)), "{v}");
    assert_eq!(admin_call(&r, "DELETE", "/api/stats/CHEAT", &fresh, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(admin_call(&r, "DELETE", "/api/stats/not%20an%20id", &fresh, None).await.0, StatusCode::BAD_REQUEST);
    let detail: String = sqlx::query_scalar("SELECT detail FROM audit WHERE event = 'stats: removed'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(detail, "NameCHEAT (CHEAT): 2 stats");
    let (_, v) = admin_call(&r, "GET", "/api/leaderboards?leaderboard=10&context=1", &cookie, None).await;
    assert_eq!((v["list"]["total"].as_i64(), v["list"]["top"][0]["global_id"].as_str()), (Some(1), Some("EXO")));
    let (_, after) = t.call("GET", "/v1/leaderboards", Some(&a), None).await;
    assert!(
        after["lists"]
            .as_array()
            .unwrap()
            .iter()
            .all(|l| l["top"].as_array().unwrap().iter().all(|p| p["global_id"] != "CHEAT")),
        "{after}"
    );
}

/// `text` gzipped and in base64, as a report's file carries it.
fn gz64(text: &[u8]) -> String {
    use std::io::Write as _;

    use base64::Engine as _;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(text).unwrap();
    base64::engine::general_purpose::STANDARD.encode(e.finish().unwrap())
}

/// Player 1011's identity (a real one: reports keep only those).
static GV7: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| identity::Identity::generate().global_id());

/// A report from player 1011 on its server, with one file.
fn report_body(id: &str) -> Value {
    json!({
        "id": id,
        "created_at": identity::now() - 60,
        "player": { "id": 1011, "name": "ijsman5530", "identity": *GV7 },
        "rating": "bad",
        "problems": ["join", "lag"],
        "comment": "couldn't join my friend",
        "triggers": ["failed_join", "relayed"],
        "client": { "launcher": "0.4.1", "client": "0.4.1", "build": "Steam DX11", "os": "Windows 11", "language": "pt-BR" },
        "summary": { "session": { "joins_failed": 2 }, "relayed": true },
        "files": [{ "name": "bl-tracing.log", "gzip_base64": gz64(b"line one\nline two\n"), "size": 18 }],
        "server_log": "12:00:01 1011 join refused\n",
    })
}

fn report_id(n: u32) -> String {
    format!("{n:032x}")
}

#[tokio::test]
async fn reports_are_taken_once_and_checked() {
    let t = start("reports-ingest").await;
    let body = report_body(&report_id(1));
    let (status, _) = t.call("POST", "/v1/reports", None, Some(body.clone())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "members only");
    let a = t.join("server-a").await;
    let (status, v) = t.call("POST", "/v1/reports", Some(&a), Some(body.clone())).await;
    assert_eq!((status, &v), (StatusCode::OK, &json!({ "ok": true })));
    // Stored as received: gzip on disk under the coordinator's folder.
    let stored = std::fs::read(t.dir.join("reports").join(report_id(1)).join("bl-tracing.log.gz")).unwrap();
    assert_eq!(reports::gunzip(&stored, 100).unwrap(), b"line one\nline two\n");
    // The same report again (a retry) is the same report.
    let (status, v) = t.call("POST", "/v1/reports", Some(&a), Some(body.clone())).await;
    assert_eq!((status, &v), (StatusCode::OK, &json!({ "ok": true })));
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM player_reports").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(n, 1);
    let server: String = sqlx::query_scalar("SELECT server_id FROM player_reports").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(server, "server-a", "the server is the one whose secret it is");

    let big = vec![b'x'; reports::MAX_FILE_SIZE + 1];
    let file = |name: &str, data: &[u8], size: usize| json!({ "name": name, "gzip_base64": gz64(data), "size": size });
    let mut n = 100;
    for (field, value, why) in [
        ("id", json!("not-hex"), "id"),
        ("created_at", json!(identity::now() + 3 * 86_400), "created_at"),
        ("created_at", json!(identity::now() - 100 * 86_400), "created_at"),
        ("player", json!({ "id": -1, "name": "x" }), "player.id"),
        ("player", json!({ "id": 1, "name": "" }), "player.name"),
        ("player", json!({ "id": 1, "name": "a\u{202e}b" }), "player.name"),
        ("player", json!({ "id": 1, "name": "x", "identity": "no spaces" }), "player.identity"),
        ("rating", json!("meh"), "rating"),
        ("problems", json!(["join", "explode"]), "problems"),
        ("problems", json!("join"), "problems"),
        ("comment", json!("c".repeat(2001)), "comment"),
        ("triggers", json!(vec!["t"; 17]), "triggers"),
        ("triggers", json!(["t".repeat(41)]), "triggers"),
        ("client", json!({ "os": "o".repeat(65) }), "client"),
        ("client", json!({ "bad key": "x" }), "client"),
        ("client", json!({ "os": 11 }), "client"),
        ("summary", json!([1, 2]), "summary"),
        ("summary", json!({ "big": "s".repeat(64 * 1024) }), "summary"),
        ("server_log", json!("l".repeat(1024 * 1024 + 1)), "server_log"),
        ("files", json!([file("../evil", b"x", 1)]), "name"),
        ("files", json!([file("a b.log", b"x", 1)]), "name"),
        ("files", json!([file("a.log", b"x", 1), file("a.log", b"y", 1)]), "same name"),
        ("files", json!((0..9).map(|i| file(&format!("f{i}"), b"x", 1)).collect::<Vec<_>>()), "at most 8"),
        ("files", json!([file("a.log", b"four", 5)]), "size isn't"),
        ("files", json!([file("a.log", &big, big.len())]), "4 MB"),
        ("files", json!([file("a.log", &big, 4)]), "4 MB"),
        ("files", json!([{ "name": "a.log", "gzip_base64": "%%%", "size": 1 }]), "base64"),
        (
            "files",
            json!([{ "name": "a.log", "gzip_base64": "aGVsbG8gdGhlcmUgdGhpcyBpc24ndCBnemlw", "size": 1 }]),
            "gzip",
        ),
        ("files", json!([{ "name": "a.log", "gzip_base64": "", "size": 0 }]), "gzip"),
    ] {
        n += 1;
        let mut body = report_body(&report_id(n));
        body[field] = value;
        let (status, v) = t.call("POST", "/v1/reports", Some(&a), Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {v}");
        assert!(v["error"].as_str().unwrap().contains(why), "{field}: {v}");
    }
    let (status, _) = t.call("POST", "/v1/reports", Some(&a), Some(json!("nonsense"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM player_reports").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(n, 1, "nothing refused was kept");
    // The least a report needs, and characters that hide in text taken out of what's kept.
    let mut lean = json!({ "id": report_id(2).to_uppercase(), "created_at": identity::now(), "player": { "id": 5, "name": "Kiwi" } });
    lean["comment"] = json!("fine\u{202e} really");
    let (status, v) = t.call("POST", "/v1/reports", Some(&a), Some(lean)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let comment: String = sqlx::query_scalar("SELECT comment FROM player_reports WHERE id = ?")
        .bind(report_id(2))
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(comment, "fine really");
}

#[tokio::test]
async fn reports_are_rate_limited_per_server() {
    let t = start("reports-limit").await;
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let lean = |n: u32| json!({ "id": report_id(n), "created_at": identity::now(), "player": { "id": 5, "name": "Kiwi" } });
    for n in 0..reports::PER_HOUR as u32 {
        assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(lean(n))).await.0, StatusCode::OK, "{n}");
    }
    assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(lean(1000))).await.0, StatusCode::TOO_MANY_REQUESTS);
    // A retry of one it has is still answered; another server has its own allowance.
    assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(lean(3))).await.0, StatusCode::OK);
    assert_eq!(t.call("POST", "/v1/reports", Some(&b), Some(lean(1001))).await.0, StatusCode::OK);
}

#[tokio::test]
async fn admins_read_resolve_and_delete_reports() {
    let t = start("reports-admin").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let b = t.join("server-b").await;
    t.call(
        "POST",
        "/v1/players",
        Some(&a),
        Some(json!({ "full": true, "players": [player(1011, "ijsman5530", Some(GV7.as_str()))] })),
    )
    .await;
    let (one, two, three, four) = (report_id(1), report_id(2), report_id(3), report_id(4));
    let mut first = report_body(&one);
    first["created_at"] = json!(identity::now() - 600);
    first["comment"] = json!("c".repeat(300));
    t.call("POST", "/v1/reports", Some(&a), Some(first)).await;
    t.call("POST", "/v1/reports", Some(&a), Some(report_body(&two))).await;
    // The same person on another server (their identity), and someone else.
    let mut elsewhere = report_body(&three);
    elsewhere["player"] = json!({ "id": 7, "name": "ijsman", "identity": *GV7 });
    elsewhere["problems"] = json!(["crash"]);
    elsewhere["created_at"] = json!(identity::now() - 30);
    t.call("POST", "/v1/reports", Some(&b), Some(elsewhere)).await;
    let mut other = report_body(&four);
    other["player"] = json!({ "id": 8, "name": "Kiwi", "identity": null });
    other["rating"] = json!("good");
    other["problems"] = json!([]);
    other["comment"] = json!("great games");
    t.call("POST", "/v1/reports", Some(&b), Some(other)).await;

    assert_eq!(admin_call(&r, "GET", "/api/reports", "", None).await.0, StatusCode::UNAUTHORIZED);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/reports", &cookie, None).await;
    assert_eq!((status, v["total"].as_i64(), v["per_page"].as_i64()), (StatusCode::OK, Some(4), Some(reports::PAGE)), "{v}");
    let row = v["reports"].as_array().unwrap().iter().find(|x| x["id"] == json!(one)).unwrap();
    assert_eq!(row["comment"].as_str().unwrap().chars().count(), 200);
    assert_eq!(row["player"], json!({ "id": 1011, "name": "ijsman5530", "identity": *GV7 }));
    assert_eq!(row["files"], json!([{ "name": "bl-tracing.log", "size": 18, "dropped": false }]));
    assert_eq!((row["status"].as_str(), row["server"].as_str()), (Some("open"), Some("server-a")));
    assert!(row.get("server_log").is_none() && row.get("summary").is_none(), "only in the detail");
    let by_id = format!("q={four}");
    for (query, total) in [
        ("server=server-b", 2),
        ("problem=crash", 1),
        ("problem=join", 2),
        ("q=kiwi", 1),
        ("q=great", 1),
        (&*format!("q={}", *GV7), 3),
        (by_id.as_str(), 1),
        ("status=resolved", 0),
        ("status=all", 4),
    ] {
        let (_, v) = admin_call(&r, "GET", &format!("/api/reports?{query}"), &cookie, None).await;
        assert_eq!(v["total"].as_i64(), Some(total), "{query}: {v}");
    }

    // The detail: everything, and the player's other reports, newest first.
    let (status, v) = admin_call(&r, "GET", &format!("/api/reports/{one}"), &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["comment"].as_str().unwrap().len(), 300);
    assert_eq!(v["summary"]["session"]["joins_failed"], 2);
    assert_eq!(v["server_log"], "12:00:01 1011 join refused\n");
    assert_eq!(v["client"]["language"], "pt-BR");
    assert_eq!(v["triggers"], json!(["failed_join", "relayed"]));
    assert_eq!(v["player_known"], true);
    let others: Vec<&str> = v["others"].as_array().unwrap().iter().map(|o| o["id"].as_str().unwrap()).collect();
    assert_eq!(others, [three.as_str(), two.as_str()]);
    assert_eq!(
        admin_call(&r, "GET", &format!("/api/reports/{}", report_id(9)), &cookie, None).await.0,
        StatusCode::NOT_FOUND
    );

    // A file: plain text, to save, never a page.
    let resp = admin_get(&r, &format!("/api/reports/{one}/files/bl-tracing.log"), &[("cookie", cookie.as_str())]).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(resp.headers()["content-disposition"], format!("attachment; filename=\"{one}-bl-tracing.log\"").as_str());
    assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
    let text = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&text[..], b"line one\nline two\n");
    for path in [format!("/api/reports/{one}/files/other.log"), format!("/api/reports/{one}/files/..")] {
        assert_eq!(admin_get(&r, &path, &[("cookie", cookie.as_str())]).await.status(), StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        admin_get(&r, &format!("/api/reports/{one}/files/bl-tracing.log"), &[]).await.status(),
        StatusCode::UNAUTHORIZED
    );

    // Resolving notes who and a note; reopening clears who.
    let (status, v) = admin_call(
        &r,
        "POST",
        &format!("/api/reports/{one}"),
        &cookie,
        Some(json!({ "status": "resolved", "note": "port forwarding" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        (v["status"].as_str(), v["note"].as_str(), v["resolved_by"].as_str()),
        (Some("resolved"), Some("port forwarding"), Some("admin1"))
    );
    let (_, v) = admin_call(&r, "GET", "/api/reports?status=resolved", &cookie, None).await;
    assert_eq!(v["total"], 1);
    let (_, v) = admin_call(&r, "POST", &format!("/api/reports/{one}"), &cookie, Some(json!({ "status": "open" }))).await;
    assert_eq!(
        (v["status"].as_str(), v["note"].as_str(), v["resolved_by"].as_str()),
        (Some("open"), Some("port forwarding"), None)
    );
    // A note alone (resolved twice: still who resolved it first).
    let (_, v) = admin_call(&r, "POST", &format!("/api/reports/{two}"), &cookie, Some(json!({ "status": "resolved" }))).await;
    let at = v["resolved_at"].clone();
    let fresh_eyes = admin_cookie(&t, "admin3", 3600).await;
    let (_, v) = admin_call(
        &r,
        "POST",
        &format!("/api/reports/{two}"),
        &fresh_eyes,
        Some(json!({ "status": "resolved", "note": "known issue" })),
    )
    .await;
    assert_eq!(
        (v["resolved_by"].as_str(), &v["resolved_at"], v["note"].as_str()),
        (Some("admin1"), &at, Some("known issue"))
    );
    admin_call(&r, "POST", &format!("/api/reports/{two}"), &cookie, Some(json!({ "status": "open" }))).await;
    for bad in [
        json!({ "status": "closed" }),
        json!({ "status": "open", "note": "n".repeat(501) }),
        json!({ "status": "open", "note": "a\u{7}" }),
    ] {
        assert_eq!(
            admin_call(&r, "POST", &format!("/api/reports/{one}"), &cookie, Some(bad.clone())).await.0,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    assert_eq!(
        admin_call(&r, "POST", &format!("/api/reports/{}", report_id(9)), &cookie, Some(json!({ "status": "open" })))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(t.c.open_reports().await.unwrap(), 4, "the nav's badge");

    // Deleting wants a second factor proved lately, and takes the files with it.
    let (status, v) = admin_call(&r, "DELETE", &format!("/api/reports/{one}"), &cookie, None).await;
    assert_eq!((status, v["reverify"].as_bool()), (StatusCode::FORBIDDEN, Some(true)));
    let fresh = admin_cookie(&t, "admin2", 0).await;
    assert_eq!(admin_call(&r, "DELETE", &format!("/api/reports/{one}"), &fresh, None).await.0, StatusCode::OK);
    assert!(!t.dir.join("reports").join(&one).exists());
    assert_eq!(admin_call(&r, "DELETE", &format!("/api/reports/{one}"), &fresh, None).await.0, StatusCode::NOT_FOUND);
    let events: Vec<String> = sqlx::query_scalar("SELECT event FROM audit WHERE event LIKE 'report: %' ORDER BY id")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(
        events,
        [
            "report: resolved",
            "report: reopened",
            "report: resolved",
            "report: noted",
            "report: reopened",
            "report: deleted"
        ]
    );

    // Which reports go to the webhook.
    let (_, v) = admin_call(&r, "GET", "/api/alerts", &cookie, None).await;
    assert_eq!(v["report_alerts"], "problems");
    // What leaves the network: a second factor lately.
    let (status, v) = admin_call(&r, "PUT", "/api/alerts/reports", &cookie, Some(json!({ "mode": "all" }))).await;
    assert_eq!((status, v["reverify"].as_bool()), (StatusCode::FORBIDDEN, Some(true)));
    assert_eq!(admin_call(&r, "PUT", "/api/alerts/reports", &fresh, Some(json!({ "mode": "all" }))).await.0, StatusCode::OK);
    assert_eq!(
        admin_call(&r, "PUT", "/api/alerts/reports", &fresh, Some(json!({ "mode": "loud" }))).await.0,
        StatusCode::BAD_REQUEST
    );
    let (_, v) = admin_call(&r, "GET", "/api/alerts", &cookie, None).await;
    assert_eq!(v["report_alerts"], "all");
}

#[tokio::test]
async fn game_logs_sent_on_their_own_are_kept_apart_from_reports() {
    let t = start("reports-auto").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let (log, mine) = (report_id(1), report_id(2));
    let mut auto = report_body(&log);
    auto["triggers"] = json!(["auto", "auto:join_failed"]);
    auto["rating"] = json!(null);
    auto["problems"] = json!([]);
    auto["comment"] = json!("");
    assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(auto)).await.0, StatusCode::OK);
    assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(report_body(&mine))).await.0, StatusCode::OK);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (_, v) = admin_call(&r, "GET", "/api/reports", &cookie, None).await;
    assert_eq!(
        (v["total"].as_i64(), v["reports"][0]["id"].as_str()),
        (Some(1), Some(mine.as_str())),
        "only the player's own are open: {v}"
    );
    let (_, v) = admin_call(&r, "GET", "/api/reports?status=auto", &cookie, None).await;
    assert_eq!((v["total"].as_i64(), v["reports"][0]["status"].as_str()), (Some(1), Some("auto")), "{v}");
    assert_eq!(t.c.open_reports().await.unwrap(), 1);
}

#[tokio::test]
async fn players_shadownet_snapshots_are_kept_for_admins() {
    use std::io::Write as _;

    use base64::Engine as _;
    let t = start("content").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let gz = |text: &str| {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(text.as_bytes()).unwrap();
        base64::engine::general_purpose::STANDARD.encode(e.finish().unwrap())
    };
    let body = |updated_at: i64, text: &str| json!({ "player": { "id": 1020, "name": "PlaySkill" }, "type": content::SHADOWNET, "size": text.len(), "updated_at": updated_at, "gzip_base64": gz(text) });
    let now = identity::now();
    let first = r#"{"Loadout:Items":{"1":["2"]},"Purchase":{},"Challenges":{"9":{"T":1,"P":5}}}"#;
    // Only for a player the server has told of (any id could be sent): later, not dropped.
    assert_eq!(
        t.call("POST", "/v1/content", Some(&a), Some(body(now - 60, first))).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    sqlx::query("INSERT INTO players (server_id, id, name, updated_at) VALUES ('server-a', 1020, 'PlaySkill', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(t.call("POST", "/v1/content", Some(&a), Some(body(now - 60, first))).await.0, StatusCode::OK);
    assert_eq!(t.call("POST", "/v1/content", None, Some(body(now, first))).await.0, StatusCode::UNAUTHORIZED);
    // Not JSON, or another type: refused.
    assert_eq!(t.call("POST", "/v1/content", Some(&a), Some(body(now, "not json"))).await.0, StatusCode::BAD_REQUEST);
    let mut other = body(now, first);
    other["type"] = json!(0x8000_0002_i64);
    assert_eq!(t.call("POST", "/v1/content", Some(&a), Some(other)).await.0, StatusCode::BAD_REQUEST);
    // An older one doesn't replace a newer.
    assert_eq!(
        t.call("POST", "/v1/content", Some(&a), Some(body(now - 600, r#"{"Purchase":{"x":1}}"#))).await.0,
        StatusCode::OK
    );

    let cookie = admin_cookie(&t, "admin1", 3600).await;
    assert_eq!(admin_call(&r, "GET", "/api/players/server-a/1020/content", "", None).await.0, StatusCode::UNAUTHORIZED);
    let (status, v) = admin_call(&r, "GET", "/api/players/server-a/1020/content", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!((v["summary"]["items"].as_u64(), v["summary"]["challenges_started"].as_u64()), (Some(1), Some(1)));
    assert_eq!(v["snapshot"]["Challenges"]["9"]["P"], 5);
    assert_eq!(admin_call(&r, "GET", "/api/players/server-a/7/content", &cookie, None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn players_read_the_admins_replies_to_their_reports() {
    let t = start("reports-replies").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let me = identity::Identity::generate();
    let one = report_id(1);
    let mut body = report_body(&one);
    body["player"] = json!({ "id": 1032, "name": "Oni", "identity": me.global_id() });
    assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(body)).await.0, StatusCode::OK);

    let mine = |who: &identity::Identity, signer: &identity::Identity| {
        let time = identity::now();
        format!(
            "/v1/reports/mine?identity={}&time={time}&signature={}",
            who.global_id(),
            signer.sign(&identity::reports_message("coordinator.test", time))
        )
    };
    let (status, v) = t.call("GET", &mine(&me, &me), None, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!((v["reports"][0]["id"].as_str(), v["reports"][0]["reply"].as_str()), (Some(one.as_str()), Some("")));
    assert!(
        v["reports"][0].get("note").is_none() && v["reports"][0].get("files").is_none(),
        "only what the player said, and the reply"
    );
    // Someone else's signature, or the suggestions' message, reads nothing.
    assert_eq!(t.call("GET", &mine(&me, &identity::Identity::generate()), None, None).await.0, StatusCode::FORBIDDEN);
    let time = identity::now();
    let wrong = format!(
        "/v1/reports/mine?identity={}&time={time}&signature={}",
        me.global_id(),
        me.sign(&identity::suggestions_message(time))
    );
    assert_eq!(t.call("GET", &wrong, None, None).await.0, StatusCode::FORBIDDEN);

    // An admin replies (and notes something only admins see).
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(
        &r,
        "POST",
        &format!("/api/reports/{one}"),
        &cookie,
        Some(json!({ "status": "resolved", "note": "false banner", "reply": "Thanks Oni! That warning was wrong; 0.4.3 fixes it." })),
    )
    .await;
    assert_eq!((status, v["replied_by"].as_str()), (StatusCode::OK, Some("admin1")), "{v}");
    let (_, v) = t.call("GET", &mine(&me, &me), None, None).await;
    let r0 = &v["reports"][0];
    assert_eq!(
        (r0["reply"].as_str(), r0["status"].as_str()),
        (Some("Thanks Oni! That warning was wrong; 0.4.3 fixes it."), Some("resolved"))
    );
    assert!(r0["replied_at"].as_i64().is_some());
    // Too long a reply is refused.
    let (status, _) = admin_call(
        &r,
        "POST",
        &format!("/api/reports/{one}"),
        &cookie,
        Some(json!({ "status": "resolved", "reply": "r".repeat(1001) })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn reports_files_keep_under_the_cap_and_reports_stay_past_90_days() {
    let t = start("reports-storage").await;
    let a = t.join("server-a").await;
    let ids: Vec<String> = (1..=3).map(report_id).collect();
    for id in &ids {
        assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(report_body(id))).await.0, StatusCode::OK);
    }
    let one: i64 = sqlx::query_scalar("SELECT stored FROM player_report_files LIMIT 1").fetch_one(&t.c.pool).await.unwrap();
    // Room for two reports' files: the oldest one's go, the report stays.
    sqlx::query("UPDATE player_reports SET received_at = received_at - 100 WHERE id = ?")
        .bind(&ids[0])
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.report_storage_cap.store(u64::try_from(one * 2).unwrap(), std::sync::atomic::Ordering::Relaxed);
    t.c.cap_report_storage().await.unwrap();
    assert!(!t.dir.join("reports").join(&ids[0]).exists());
    assert!(t.dir.join("reports").join(&ids[1]).exists() && t.dir.join("reports").join(&ids[2]).exists());
    assert_eq!(t.c.report_file(&ids[0], "bl-tracing.log").await.unwrap(), Some(None), "gone, said so");
    let r = admin_router(&t);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let resp = admin_get(&r, &format!("/api/reports/{}/files/bl-tracing.log", ids[0]), &[("cookie", cookie.as_str())]).await;
    assert_eq!(resp.status(), StatusCode::GONE);
    let (_, v) = admin_call(&r, "GET", &format!("/api/reports/{}", ids[0]), &cookie, None).await;
    assert_eq!(v["files"][0]["dropped"], true);
    assert_eq!(v["comment"], "couldn't join my friend", "the report itself stays");
    // A new report over the cap pushes out the next oldest.
    t.call("POST", "/v1/reports", Some(&a), Some(report_body(&report_id(4)))).await;
    assert!(!t.dir.join("reports").join(&ids[1]).exists());
    assert!(t.dir.join("reports").join(report_id(4)).exists());

    // Past 90 days: kept (retention, 0.5.7: until an admin deletes it), within the cap.
    sqlx::query("UPDATE player_reports SET received_at = received_at - 91 * 86400 WHERE id = ?")
        .bind(&ids[2])
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.roll_up().await.unwrap();
    assert!(t.c.report_exists(&ids[2]).await.unwrap());
    assert!(t.dir.join("reports").join(&ids[2]).exists());
}

#[tokio::test]
async fn all_servers_silent_is_one_alert_about_the_coordinator() {
    let t = start("all-silent").await;
    t.join("srv-a").await;
    t.join("srv-b").await;
    let now = identity::now();
    let seen = |id: &'static str, at: i64| sqlx::query("UPDATE servers SET last_seen = ? WHERE id = ?").bind(at).bind(id).execute(&t.c.pool);
    let active = || async {
        t.c.alerts().await.unwrap()["active"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["kind"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    // Both silent: the coordinator can't be reached, not two servers down.
    seen("srv-a", now - 600).await.unwrap();
    seen("srv-b", now - 600).await.unwrap();
    t.c.check_alerts().await.unwrap();
    assert_eq!(active().await, ["unreachable"]);
    // One back: the other is the one down.
    seen("srv-a", now).await.unwrap();
    t.c.check_alerts().await.unwrap();
    assert_eq!(active().await, ["offline"]);
    // srv-a sends heartbeats, but its API port stopped answering the coordinator's checks.
    for ago in [0, 60, 120] {
        sqlx::query("INSERT INTO server_pings (server_id, at, ms) VALUES ('srv-a', ?, NULL)")
            .bind(now - ago)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    t.c.check_alerts().await.unwrap();
    let mut kinds = active().await;
    kinds.sort();
    assert_eq!(kinds, ["api", "offline"]);
    // It answers again.
    sqlx::query("UPDATE server_pings SET ms = 1.5 WHERE server_id = 'srv-a' AND at = ?")
        .bind(now)
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.check_alerts().await.unwrap();
    assert_eq!(active().await, ["offline"]);
    // The coordinator couldn't look its name up three times running: its own DNS, not the
    // server's web server.
    for ago in [0, 60, 120] {
        sqlx::query("INSERT OR REPLACE INTO server_pings (server_id, at, ms, failure) VALUES ('srv-a', ?, NULL, 'lookup')")
            .bind(now - ago)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    t.c.check_alerts().await.unwrap();
    let mut kinds = active().await;
    kinds.sort();
    assert_eq!(kinds, ["dns", "offline"]);
    // One of the three was an unanswered connection: that's the API again.
    sqlx::query("UPDATE server_pings SET failure = 'connect' WHERE server_id = 'srv-a' AND at = ?")
        .bind(now - 60)
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.check_alerts().await.unwrap();
    let mut kinds = active().await;
    kinds.sort();
    assert_eq!(kinds, ["api", "offline"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn servers_reporting_at_once_dont_lock_each_other_out() {
    // In WAL mode a transaction that reads and then writes can't take the write lock once
    // another connection has written since it read: "database is locked", at once, without
    // waiting. Transactions begin IMMEDIATE, so they wait their turn.
    let t = start("concurrent-writes").await;
    for i in 0..6 {
        sqlx::query("INSERT INTO servers (id, secret_hash, joined_at) VALUES (?, ?, 0)")
            .bind(format!("s{i}"))
            .bind(format!("h{i}"))
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let mut set = tokio::task::JoinSet::new();
    for round in 0..30i64 {
        for i in 0..6 {
            let c = Arc::clone(&t.c);
            set.spawn(async move {
                let players: Vec<Value> = (0..5).map(|p| json!({ "id": p, "name": format!("P{p}"), "matches": round })).collect();
                c.record_players(&format!("s{i}"), &json!({ "full": true, "players": players }))
                    .await
                    .err()
                    .map(|e| e.to_string())
            });
        }
    }
    let mut failures = Vec::new();
    while let Some(r) = set.join_next().await {
        failures.extend(r.unwrap());
    }
    assert!(failures.is_empty(), "{} of 180 failed, e.g. {:?}", failures.len(), failures.first());
}

#[tokio::test]
async fn the_database_is_in_wal_mode_for_the_live_backup() {
    let t = start("wal").await;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(mode, "wal");
}

/// The add-on's own fair-play reports show on the player's page, the same finding folded into
/// one line; the player is found by their network name as well as their account's (0.5.2's V).
#[tokio::test]
async fn a_players_page_shows_what_their_game_reported() {
    let t = start("fair-play-tab").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let now = identity::now();
    t.call(
        "POST",
        "/v1/players",
        Some(&a),
        Some(json!({ "full": true, "players": [player(1189, "Butts", Some("ab12"))] })),
    )
    .await;
    sqlx::query("INSERT INTO names (name_key, name, global_id, claimed_at) VALUES ('osprey', 'Osprey', 'ab12', ?)")
        .bind(now)
        .execute(&t.c.pool)
        .await
        .unwrap();
    let code = json!({ "check": "code", "detail": "49 changes to the game's code", "value": 49.0, "wine": false });
    let events = json!({ "events": [
        { "id": 1, "at": now - 7200, "last_at": now - 7000, "player": 1189, "name": "Butts", "kind": "fair_play", "detail": code, "count": 2 },
        { "id": 2, "at": now - 600, "last_at": now - 600, "player": 1189, "name": "Butts", "kind": "fair_play", "detail": code, "count": 1 },
        { "id": 3, "at": now - 300, "last_at": now - 300, "player": 1189, "name": "Butts", "kind": "fair_play",
          "detail": { "check": "speed", "detail": "clock 1.8x", "value": 1.8, "wine": true }, "count": 1 },
        { "id": 4, "at": now - 200, "last_at": now - 200, "player": 1189, "name": "Butts", "kind": "join", "detail": { "room": 3 }, "count": 1 },
        { "id": 5, "at": now - 100, "last_at": now - 100, "player": 77, "name": "Other", "kind": "fair_play", "detail": code, "count": 1 },
    ] });
    assert_eq!(t.call("POST", "/v1/events", Some(&a), Some(events)).await.0, StatusCode::OK);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/players/server-a/1189", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    let lines = v["fair_play"].as_array().unwrap();
    assert_eq!(lines.len(), 2, "{v}");
    assert_eq!((lines[0]["check"].as_str(), lines[0]["wine"].as_bool()), (Some("speed"), Some(true)));
    assert_eq!((lines[1]["check"].as_str(), lines[1]["times"].as_i64()), (Some("code"), Some(3)));
    assert_eq!((lines[1]["first"].as_i64(), lines[1]["last"].as_i64()), (Some(now - 7200), Some(now - 600)));
    // Found by the network's name for them.
    let (_, v) = admin_call(&r, "GET", "/api/players?q=osprey", &cookie, None).await;
    assert_eq!((v["total"].as_i64(), v["players"][0]["name"].as_str()), (Some(1), Some("Butts")), "{v}");
}

#[tokio::test]
async fn session_events_are_taken_once_and_shown_with_their_problems() {
    let t = start("session-events").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let now = identity::now();
    t.call(
        "POST",
        "/v1/players",
        Some(&a),
        Some(json!({ "full": true, "players": [player(11, "Viper", None)], "sessions": [{ "id": 1, "player": 11, "start": now - 1800, "end": now - 60 }] })),
    )
    .await;
    let coop = json!({ "room": 16, "room_kind": "match", "mode": "coop", "private": true, "host": 5, "host_name": "Theusma" });
    let events = json!({ "events": [
        { "id": 1, "at": now - 1700, "last_at": now - 1700, "player": 11, "name": "Viper", "kind": "join", "detail": coop, "count": 1 },
        { "id": 2, "at": now - 300, "last_at": now - 300, "player": 11, "name": "Viper", "kind": "relay_drop",
          "detail": { "direction": "sending", "before": 65, "after": 8 }, "count": 1 },
        { "id": 3, "at": now - 240, "last_at": now - 240, "player": 11, "name": "Viper", "kind": "leave",
          "detail": { "room": 16, "how": "left", "ended": false, "room_kind": "match", "mode": "coop" }, "count": 1 },
        { "id": 4, "at": now - 900, "last_at": now - 100, "player": null, "name": "Renegade", "kind": "signin_refused",
          "detail": { "reason": "outdated", "via": "api", "client": "game/0.4.0" }, "count": 300 },
        { "id": 5, "at": now, "last_at": now, "player": 11, "name": "Viper", "kind": "made_up", "detail": {}, "count": 1 },
    ] });
    let (status, v) = t.call("POST", "/v1/events", Some(&a), Some(events)).await;
    assert_eq!((status, v["kept"].as_i64()), (StatusCode::OK, Some(4)), "{v}");
    // A repeat counted since comes again with the same id.
    let again = json!({ "events": [{ "id": 4, "at": now - 900, "last_at": now - 50, "player": null, "name": "Renegade", "kind": "signin_refused",
        "detail": { "reason": "outdated", "via": "api", "client": "game/0.4.0" }, "count": 351 }] });
    assert_eq!(t.call("POST", "/v1/events", Some(&a), Some(again)).await.0, StatusCode::OK);
    assert_eq!(t.call("POST", "/v1/events", None, Some(json!({ "events": [] }))).await.0, StatusCode::UNAUTHORIZED);

    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/sessions", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let titles: Vec<&str> = v["problems"].as_array().unwrap().iter().filter_map(|p| p["title"].as_str()).collect();
    assert!(titles.contains(&"Viper dropped out of a co-op match"), "{titles:?}");
    assert!(titles.contains(&"Renegade couldn't sign in"), "{titles:?}");
    let renegade = v["problems"].as_array().unwrap().iter().find(|p| p["name"] == "Renegade").unwrap();
    assert!(renegade["text"].as_str().unwrap().contains("351 times"), "{renegade}");
    let viper = v["players"].as_array().unwrap().iter().find(|p| p["name"] == "Viper").unwrap();
    assert_eq!(viper["rooms"][0]["with"], json!([]), "{viper}");
    assert_eq!(viper["rooms"][0]["to"].as_i64(), Some(now - 240));
    // One player's (their profile): Viper's timeline and problems, not Renegade's.
    let (status, v) = admin_call(&r, "GET", "/api/sessions?server=server-a&player=11", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let names: Vec<&str> = v["players"].as_array().unwrap().iter().filter_map(|p| p["name"].as_str()).collect();
    assert_eq!(names, vec!["Viper"], "{v}");
    assert!(v["problems"].as_array().unwrap().iter().all(|p| p["name"] == "Viper"), "{v}");
    assert!(!v["problems"].as_array().unwrap().is_empty());
    assert_eq!(admin_call(&r, "GET", "/api/sessions", "", None).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn crashes_are_grouped_marked_and_alerted() {
    let t = start("crashes").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let now = identity::now();
    let crash = |id: i64, player: i64, name: &str, place: &str, release: &str, fatal: bool| {
        json!({ "id": id, "at": now - 600 + id, "last_at": now - 600 + id, "player": player, "name": name, "kind": "crash", "count": 1,
            "detail": { "kind": "exception", "at": now - 600, "code": "0xC0000005 access violation (reading 0x00000538)", "place": place,
                "stack": ["Blacklist_DX11_game.exe+0xa94680", "Blacklist_DX11_game.exe+0x9881ec"], "registers": ["eax=00000000 ecx=1234abcd", "code at eip: 8b 80"],
                "callers": [], "doing": "in a match", "fatal": fatal, "release": release } })
    };
    let new_one = "Blacklist_DX11_game.exe+0x123456";
    let fixed = "Blacklist_DX11_game.exe+0x6f205a";
    let events = json!({ "events": [
        crash(1, 11, "Viper", new_one, "0.5.0", true),
        crash(2, 12, "Gex", new_one, "0.5.0", false),
        crash(3, 13, "Cloud", new_one, "0.5.0", true),
        crash(4, 11, "Viper", fixed, "0.4.7", true),
        { "id": 5, "at": now - 100, "last_at": now - 100, "player": 11, "name": "Viper", "kind": "crash_fixes", "count": 1,
          "detail": { "first": true, "exe": "Blacklist_DX11_game.exe", "release": "0.5.0",
            "installed": ["perception-fix"], "missing": ["storm-fix"], "saves": ["perception-fix:2"] } },
    ] });
    let (status, v) = t.call("POST", "/v1/events", Some(&a), Some(events)).await;
    assert_eq!((status, v["kept"].as_i64()), (StatusCode::OK, Some(5)), "{v}");

    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/crashes?days=7", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!((v["crashes"].as_i64(), v["fatal"].as_i64(), v["players"].as_i64()), (Some(4), Some(3), Some(3)), "{v}");
    let groups = v["groups"].as_array().unwrap();
    assert_eq!(groups[0]["signature"], new_one, "most players first");
    assert_eq!((groups[0]["players"].as_i64(), groups[0]["mark"].is_null()), (Some(3), true));
    let old = groups.iter().find(|g| g["signature"] == fixed).unwrap();
    assert_eq!(old["mark"]["status"], "fixed", "seeded");
    assert_eq!(old["seen_since_fix"], json!([]), "0.4.7 is before the fix");
    assert_eq!(old["latest"]["registers"], "eax=00000000 ecx=1234abcd; code at eip: 8b 80", "the parts joined again");
    assert_eq!(old["latest"]["stack"], "Blacklist_DX11_game.exe+0xa94680, Blacklist_DX11_game.exe+0x9881ec");
    let perception = v["fixes"].as_array().unwrap().iter().find(|f| f["name"] == "perception-fix").unwrap();
    assert_eq!((perception["saves"].as_i64(), perception["players"].as_i64()), (Some(2), Some(1)));
    let storm = v["fixes"].as_array().unwrap().iter().find(|f| f["name"] == "storm-fix").unwrap();
    assert_eq!(storm["missing"]["Blacklist_DX11_game.exe 0.5.0"].as_i64(), Some(1));

    // Three players in a day, not marked: an alert. Marked: it goes.
    t.c.check_alerts().await.unwrap();
    let open: Vec<(String, String)> = sqlx::query_as("SELECT kind, server_id FROM alerts WHERE resolved_at IS NULL")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert!(open.contains(&("crash".into(), new_one.into())), "{open:?}");
    let mark = json!({ "signature": new_one, "status": "fixed", "fixed_in": "0.5.1", "note": "found it" });
    assert_eq!(admin_call(&r, "PUT", "/api/crashes/mark", &cookie, Some(mark)).await.0, StatusCode::OK);
    t.c.check_alerts().await.unwrap();
    let open: Vec<(String, String)> = sqlx::query_as("SELECT kind, server_id FROM alerts WHERE resolved_at IS NULL")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert!(!open.iter().any(|(k, _)| k == "crash"), "{open:?}");
    // A fixed one seen on its fix's release: back, an alert again.
    // One player's say-so isn't enough: two.
    let back = json!({ "events": [crash(6, 14, "Tama", fixed, "0.5.0", true), crash(7, 15, "Niros", fixed, "0.5.0", false)] });
    assert_eq!(t.call("POST", "/v1/events", Some(&a), Some(back)).await.0, StatusCode::OK);
    t.c.check_alerts().await.unwrap();
    let level: Option<String> = sqlx::query_scalar("SELECT level FROM alerts WHERE resolved_at IS NULL AND kind = 'crash' AND server_id = ?")
        .bind(fixed)
        .fetch_optional(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(level.as_deref(), Some("bad"));
    let (_, v) = admin_call(&r, "GET", "/api/crashes", &cookie, None).await;
    let old = v["groups"].as_array().unwrap().iter().find(|g| g["signature"] == fixed).unwrap();
    assert_eq!(old["seen_since_fix"], json!(["0.5.0"]));

    // The Inbox has the fixed one back (an alert and a crash to look at), not the marked new one.
    let (status, v) = admin_call(&r, "GET", "/api/inbox", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let kinds: Vec<(String, String)> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["kind"].as_str().unwrap().to_string(), i["key"].to_string()))
        .collect();
    assert!(kinds.contains(&("crash".into(), json!(fixed).to_string())), "{kinds:?}");
    assert!(!kinds.contains(&("crash".into(), json!(new_one).to_string())), "{kinds:?}");
    assert!(kinds.iter().any(|(k, _)| k == "alert"), "{kinds:?}");
    assert_eq!(v["counts"]["all"].as_u64(), Some(kinds.len() as u64));

    let bad = json!({ "signature": new_one, "status": "fixed" });
    assert_eq!(
        admin_call(&r, "PUT", "/api/crashes/mark", &cookie, Some(bad)).await.0,
        StatusCode::BAD_REQUEST,
        "fixed needs its release"
    );
    assert_eq!(admin_call(&r, "GET", "/api/crashes", "", None).await.0, StatusCode::UNAUTHORIZED);
}

/// A log line's time as the add-on writes it (`2026-11-21T23:13:53.000000Z`), for Unix second `t`.
fn log_time(t: i64) -> String {
    // Days to a civil date (Howard Hinnant's algorithm).
    let (days, secs) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000000Z", secs / 3600, secs / 60 % 60, secs % 60)
}

/// CT: a report's game logs feed the Crashes page, each crash once: not again for the same
/// report, for the next report carrying the log as `bl-tracing.prev.log`, or for the game
/// sending it too.
#[tokio::test]
async fn crashes_in_a_reports_logs_count_once() {
    let t = start("crashes-from-reports").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let now = identity::now();
    let place = "Blacklist_DX11_game.exe+0x41a00c";
    let other = "Blacklist_DX11_game.exe+0x3d731d";
    let run = |start: i64, at: i64, place: &str| {
        format!(
            "{}  INFO ThreadId(01) hooks: 591: attaching\n\
             {} ERROR hooks::crash: The game hit an exception: 0xC0000005 access violation (writing 0x000000fc) at {place}. On the stack: Blacklist_DX11_game.exe+0x3d7646, Blacklist_DX11_game.exe+0x38d1dc. If the game handles it, it carries on.\n\
             {} ERROR hooks::crash: The game is closing on an unhandled exception\n",
            log_time(start),
            log_time(at),
            log_time(at + 1)
        )
    };
    let first = run(now - 7200, now - 7000, place);
    let second = run(now - 3600, now - 3500, other);
    let report = |id: &str, files: Vec<(&str, &str)>| {
        let mut body = report_body(id);
        body["files"] = json!(files
            .iter()
            .map(|(name, text)| json!({ "name": name, "gzip_base64": gz64(text.as_bytes()), "size": text.len() }))
            .collect::<Vec<_>>());
        body
    };
    // The first report has the first crash; the next has the second, and the first again in
    // the previous log.
    let one = report(&report_id(1), vec![("bl-tracing.log", &first)]);
    assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(one.clone())).await.0, StatusCode::OK);
    assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(one)).await.0, StatusCode::OK, "again: the same report");
    let two = report(&report_id(2), vec![("bl-tracing.log", &second), ("bl-tracing.prev.log", &first)]);
    assert_eq!(t.call("POST", "/v1/reports", Some(&a), Some(two)).await.0, StatusCode::OK);
    // The game sent the second crash itself at its next start.
    let sent = json!({ "events": [{ "id": 1, "at": now - 3000, "last_at": now - 3000, "player": 1011, "name": "ijsman5530", "kind": "crash", "count": 1,
        "detail": { "kind": "exception", "at": now - 3500, "code": "0xC0000005 access violation (writing 0x000000fc)", "place": other,
            "stack": [], "registers": [], "callers": [], "doing": "", "fatal": true, "release": "0.5.5" } }] });
    assert_eq!(t.call("POST", "/v1/events", Some(&a), Some(sent)).await.0, StatusCode::OK);

    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/crashes?days=7", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["crashes"].as_i64(), Some(2), "each crash once: {v}");
    let groups = v["groups"].as_array().unwrap();
    let from_report = groups.iter().find(|g| g["signature"] == place).unwrap();
    assert_eq!((from_report["count"].as_i64(), from_report["from_reports"].as_i64()), (Some(1), Some(1)), "{from_report}");
    assert_eq!(from_report["latest"]["report"], report_id(1));
    assert_eq!(from_report["latest"]["fatal"], true, "it closed on it");
    assert_eq!(from_report["latest"]["stack"], "Blacklist_DX11_game.exe+0x3d7646, Blacklist_DX11_game.exe+0x38d1dc");
    let game_sent = groups.iter().find(|g| g["signature"] == other).unwrap();
    assert_eq!(
        (game_sent["count"].as_i64(), game_sent["from_reports"].as_i64()),
        (Some(1), Some(0)),
        "the game's own: {game_sent}"
    );
    assert!(v["diagnostics"]["signed_in"].is_i64(), "{v}");

    // Reading the stored reports again (the first start's catch-up) adds nothing.
    t.c.crashes_from_stored_reports().await.unwrap();
    let (_, v) = admin_call(&r, "GET", "/api/crashes?days=7", &cookie, None).await;
    assert_eq!(v["crashes"].as_i64(), Some(2));
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_events WHERE kind = 'crash' AND id < 0")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(rows, 3, "one per crash per report, kept as found");
}

#[tokio::test]
async fn the_map_lists_who_is_online_from_the_last_pulse_only() {
    let t = start("online-now").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let pulse = json!({ "players": { "online": 1, "total": 3 }, "online": [
        { "id": 1011, "name": "Viper", "country": "AR", "country_name": "Argentina", "region": "Buenos Aires", "city": "Buenos Aires",
          "lat": -34.6, "lon": -58.4, "status": "match", "mode": "coop", "with": ["Theusma"], "since": 1, "network": "relayed", "extra": "dropped" },
    ] });
    assert_eq!(t.call("POST", "/v1/pulse", Some(&a), Some(pulse)).await.0, StatusCode::OK);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/online", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let players = v["players"].as_array().unwrap();
    assert_eq!(players.len(), 1);
    assert!(players[0].get("extra").is_none());
    assert_eq!(
        (players[0]["name"].as_str(), players[0]["server"].as_str(), players[0]["city"].as_str()),
        (Some("Viper"), Some("server-a"), Some("Buenos Aires"))
    );
    assert_eq!(admin_call(&r, "GET", "/api/online", "", None).await.0, StatusCode::UNAUTHORIZED);
    // Nothing of it is stored: only the live point.
    let stored: String = sqlx::query_scalar("SELECT point FROM pulses").fetch_one(&t.c.pool).await.unwrap();
    assert!(!stored.contains("Viper"), "{stored}");
}

/// The admin router as a browser at `ip` reaches it (each test its own address: sign-in
/// attempts are limited per address).
fn admin_router_at(t: &Test, ip: [u8; 4]) -> Router {
    let _ = t.c.admin.set(admin::Config::new("https://admin.example", false).unwrap());
    admin::router(Arc::clone(&t.c)).layer(axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from((ip, 1))))
}

/// A request from the admin UI's own pages, as a browser sends it: the status, the JSON, and
/// the session cookie it set (if any).
async fn admin_send(router: &Router, method: &str, path: &str, cookie: &str, body: Option<Value>) -> (StatusCode, Value, Option<String>) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("cookie", cookie)
        .header("origin", "https://admin.example")
        .header("x-fes-admin", "1")
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let set = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("__Host-fes-admin=") && !v.contains("Max-Age=0"))
        .map(|v| v.split(';').next().unwrap().to_string());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), set)
}

/// The authenticator app's code for a 30-second step.
fn totp_code(secret: &str, step: i64) -> String {
    format!("{:06}", admin::auth::totp_at(&identity::base32_decode(secret).unwrap(), step))
}

/// The current 30-second step, waiting first if it's about to end: codes from the step
/// before to the one after are taken, so a test that uses each of them once stays inside
/// that window.
async fn totp_step() -> i64 {
    let into = identity::now().rem_euclid(30);
    if into > 20 {
        tokio::time::sleep(std::time::Duration::from_secs((31 - into) as u64)).await;
    }
    identity::now().div_euclid(30)
}

#[tokio::test]
async fn an_admin_sets_up_and_signs_in_with_a_password_and_an_authenticator() {
    let step = totp_step().await;
    let t = start("admin-sign-in").await;
    let r = admin_router_at(&t, [192, 0, 2, 10]);
    let link = t.c.admin_setup_link("kiwi", false).await.unwrap();
    let token = link.split("#setup=").nth(1).unwrap().to_string();
    let password = "correct horse battery staple";

    // The setup link: a weak password is refused and the link still works; then it's used up.
    let (status, ..) = admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": "kiwi" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a weak password");
    let (status, v, enroll) = admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": password }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("enroll")), "{v}");
    let enroll = enroll.expect("a session to add a second factor in");
    let (status, ..) = admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": password }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a setup link works once");

    // Before a second factor, nothing else.
    assert_eq!(admin_send(&r, "GET", "/api/overview", &enroll, None).await.0, StatusCode::UNAUTHORIZED);
    let (status, v, _) = admin_send(&r, "POST", "/api/me/totp/begin", &enroll, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let secret = v["secret"].as_str().unwrap().to_string();
    assert!(v["uri"].as_str().unwrap().starts_with("otpauth://totp/"), "{v}");
    let (status, ..) = admin_send(&r, "POST", "/api/me/totp/confirm", &enroll, Some(json!({ "code": "000000" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a wrong code");
    let (status, v, full) = admin_send(&r, "POST", "/api/me/totp/confirm", &enroll, Some(json!({ "code": totp_code(&secret, step - 1) }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "{v}");
    let codes: Vec<String> = v["recovery_codes"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
    assert!(codes.len() >= 8, "recovery codes, the first time: {v}");
    let full = full.expect("a full session");
    assert_eq!(
        admin_send(&r, "GET", "/api/overview", &enroll, None).await.0,
        StatusCode::UNAUTHORIZED,
        "the enrolling session is gone"
    );
    let (status, v, _) = admin_send(&r, "GET", "/api/me", &full, None).await;
    assert_eq!((status, v["username"].as_str(), v["totp"].as_bool()), (StatusCode::OK, Some("kiwi"), Some(true)), "{v}");

    // Signing out ends the session.
    admin_send(&r, "POST", "/api/logout", &full, None).await;
    assert_eq!(admin_send(&r, "GET", "/api/me", &full, None).await.0, StatusCode::UNAUTHORIZED);

    // Signing in: the password, then the code. A code used before isn't taken again.
    let (status, ..) = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": "wrong password here" }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, v, half) = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": password }))).await;
    assert_eq!((status, v["stage"].as_str(), v["totp"].as_bool()), (StatusCode::OK, Some("password"), Some(true)), "{v}");
    let half = half.unwrap();
    assert_eq!(
        admin_send(&r, "GET", "/api/me", &half, None).await.0,
        StatusCode::UNAUTHORIZED,
        "a password alone isn't enough"
    );
    let (status, ..) = admin_send(&r, "POST", "/api/login/totp", &half, Some(json!({ "code": totp_code(&secret, step - 1) }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the code used to enrol, again");
    let (status, v, full) = admin_send(&r, "POST", "/api/login/totp", &half, Some(json!({ "code": totp_code(&secret, step) }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "{v}");
    let full = full.unwrap();
    assert_eq!(admin_send(&r, "GET", "/api/me", &full, None).await.0, StatusCode::OK);
    assert_eq!(
        admin_send(&r, "GET", "/api/me", &half, None).await.0,
        StatusCode::UNAUTHORIZED,
        "the half-way session is gone"
    );

    // Changes from other sites are refused, even with the cookie.
    let req = Request::builder()
        .method("POST")
        .uri("/api/logout")
        .header("cookie", &full)
        .header("origin", "https://evil.example")
        .header("x-fes-admin", "1")
        .body(Body::empty())
        .unwrap();
    assert_eq!(r.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
    let req = Request::builder().method("POST").uri("/api/logout").header("cookie", &full).body(Body::empty()).unwrap();
    assert_eq!(r.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN, "without the admin UI's header");
    assert_eq!(admin_send(&r, "GET", "/api/me", &full, None).await.0, StatusCode::OK, "still signed in");
}

#[tokio::test]
async fn sensitive_changes_want_a_second_factor_lately_and_recovery_codes_work_once() {
    let step = totp_step().await;
    let t = start("admin-recent").await;
    let r = admin_router_at(&t, [192, 0, 2, 11]);
    let token = t.c.admin_setup_link("kiwi", false).await.unwrap().split("#setup=").nth(1).unwrap().to_string();
    let password = "correct horse battery staple";
    let enroll = admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": password })))
        .await
        .2
        .unwrap();
    let secret = admin_send(&r, "POST", "/api/me/totp/begin", &enroll, None).await.1["secret"].as_str().unwrap().to_string();
    let (_, v, full) = admin_send(&r, "POST", "/api/me/totp/confirm", &enroll, Some(json!({ "code": totp_code(&secret, step - 1) }))).await;
    let codes: Vec<String> = v["recovery_codes"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
    let full = full.unwrap();

    // Just verified: adding an admin works. Ten minutes on, it wants the code again.
    let (status, v, _) = admin_send(&r, "POST", "/api/admins", &full, Some(json!({ "username": "tank" }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(v["link"].as_str().unwrap().starts_with("https://admin.example/#setup="), "{v}");
    sqlx::query("UPDATE admin_sessions SET verified_at = verified_at - 601").execute(&t.c.pool).await.unwrap();
    for (method, path, body) in [
        ("POST", "/api/admins", Some(json!({ "username": "tank2" }))),
        ("DELETE", "/api/servers/nope", None),
        ("POST", "/api/me/password", Some(json!({ "current": password, "new": "another long passphrase here" }))),
        ("PUT", "/api/restrictions", Some(json!({ "networks": [], "countries": [] }))),
    ] {
        let (status, v, _) = admin_send(&r, method, path, &full, body).await;
        assert_eq!((status, v["reverify"].as_bool()), (StatusCode::FORBIDDEN, Some(true)), "{method} {path}: {v}");
    }
    assert_eq!(admin_send(&r, "GET", "/api/me", &full, None).await.0, StatusCode::OK, "reading is fine");
    let (status, v, _) = admin_send(&r, "POST", "/api/login/totp", &full, Some(json!({ "code": totp_code(&secret, step) }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "confirming it's them: {v}");
    let (status, v, _) = admin_send(&r, "POST", "/api/admins", &full, Some(json!({ "username": "tank2" }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    // Rules that would lock out the admin making them are refused.
    let (status, v, _) = admin_send(&r, "PUT", "/api/restrictions", &full, Some(json!({ "networks": ["198.51.100.0/24"], "countries": [] }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"].as_str().unwrap().contains("lock you out"), "{v}");

    // A recovery code instead of the app: once.
    admin_send(&r, "POST", "/api/logout", &full, None).await;
    let half = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": password })))
        .await
        .2
        .unwrap();
    let (status, v, full) = admin_send(&r, "POST", "/api/login/recovery", &half, Some(json!({ "code": codes[0] }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "{v}");
    let (_, v, _) = admin_send(&r, "GET", "/api/me", full.as_deref().unwrap(), None).await;
    assert_eq!(v["recovery_left"].as_i64(), Some(codes.len() as i64 - 1), "{v}");
    admin_send(&r, "POST", "/api/logout", full.as_deref().unwrap(), None).await;
    let half = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": password })))
        .await
        .2
        .unwrap();
    let (status, ..) = admin_send(&r, "POST", "/api/login/recovery", &half, Some(json!({ "code": codes[0] }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a used recovery code");
}

#[tokio::test]
async fn failed_sign_ins_lock_an_account_and_admins_cant_lock_everyone_out() {
    let t = start("admin-lockout").await;
    let r = admin_router_at(&t, [192, 0, 2, 12]);
    let token = t.c.admin_setup_link("kiwi", false).await.unwrap().split("#setup=").nth(1).unwrap().to_string();
    let password = "correct horse battery staple";
    admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": password }))).await;

    // Five wrong passwords: this address waits, even for the right one, answered as a wrong
    // password (a locked account isn't told from a wrong name); the audit log says why.
    for _ in 0..5 {
        let (status, ..) = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": "not the password" }))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, v, cookie) = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": password }))).await;
    assert_eq!(
        (status, v["error"].as_str(), cookie),
        (StatusCode::UNAUTHORIZED, Some("wrong name or password"), None),
        "{v}"
    );
    let refusals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit WHERE admin = 'kiwi' AND event = 'sign-in refused'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(refusals, 1);
    // From another address the admin still signs in: a stranger's guesses lock only their own.
    let elsewhere = admin_router_at(&t, [192, 0, 2, 13]);
    let (status, v, _) = admin_send(&elsewhere, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": password }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    // Many from everywhere together: the account itself waits.
    sqlx::query("UPDATE admins SET failures = 49 WHERE username = 'kiwi'").execute(&t.c.pool).await.unwrap();
    admin_send(&elsewhere, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": "not the password" }))).await;
    let (status, v, _) = admin_send(&elsewhere, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": password }))).await;
    assert_eq!((status, v["error"].as_str()), (StatusCode::UNAUTHORIZED, Some("wrong name or password")), "{v}");
    sqlx::query("UPDATE admins SET locked_until = 0, failures = 0 WHERE username = 'kiwi'")
        .execute(&t.c.pool)
        .await
        .unwrap();
    // A name that doesn't exist answers as a wrong password does.
    let (status, v, _) = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "nobody", "password": password }))).await;
    assert_eq!((status, v["error"].as_str()), (StatusCode::UNAUTHORIZED, Some("wrong name or password")));

    // Nobody disables, removes or resets themselves here (so an admin always remains);
    // another admin's disable ends that admin's sessions.
    let tank = admin_cookie(&t, "tank", 0).await;
    let rata = admin_cookie(&t, "rata", 0).await;
    let ids: Vec<(i64, String)> = sqlx::query_as("SELECT id, username FROM admins").fetch_all(&t.c.pool).await.unwrap();
    let id_of = |name: &str| ids.iter().find(|(_, n)| n == name).unwrap().0;
    for action in ["disable", "remove", "reset"] {
        let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{}/{action}", id_of("tank")), &tank, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{action} themselves: {v}");
    }
    let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{}/disable", id_of("tank")), &rata, None).await;
    assert_eq!(status, StatusCode::OK, "another admin disables tank: {v}");
    assert_eq!(
        admin_send(&r, "GET", "/api/me", &tank, None).await.0,
        StatusCode::UNAUTHORIZED,
        "a disabled admin's sessions end"
    );
    let (status, ..) = admin_send(&r, "POST", "/api/admins/99999/disable", &rata, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no such admin");
    // Enabled again and reset: their sign-in is cleared, and a new setup link is the way back,
    // from the console only: the admin resetting them doesn't get one (they could take the
    // account over).
    admin_send(&r, "POST", &format!("/api/admins/{}/enable", id_of("kiwi")), &rata, None).await;
    let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{}/reset", id_of("kiwi")), &rata, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(v.get("link").is_none() && !v.to_string().contains("#setup="), "{v}");
    assert!(v["message"].as_str().unwrap().contains("--reset-admin kiwi"), "{v}");
    let links: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM setup_tokens").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(links, 0, "no link made that nobody sees");
    let (status, ..) = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": password }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a reset admin's old password");
}

/// A signed-in admin's cookie, as [`admin_cookie`] makes it (just verified), with `role`.
async fn admin_cookie_as(t: &Test, name: &str, role: &str) -> String {
    let cookie = admin_cookie(t, name, 0).await;
    sqlx::query("UPDATE admins SET role = ? WHERE username = ?")
        .bind(role)
        .bind(name)
        .execute(&t.c.pool)
        .await
        .unwrap();
    cookie
}

async fn admin_id(t: &Test, name: &str) -> i64 {
    sqlx::query_scalar("SELECT id FROM admins WHERE username = ?")
        .bind(name)
        .fetch_one(&t.c.pool)
        .await
        .unwrap()
}

async fn admin_role(t: &Test, name: &str) -> String {
    sqlx::query_scalar("SELECT role FROM admins WHERE username = ?")
        .bind(name)
        .fetch_one(&t.c.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn only_owners_manage_the_admins_and_the_security_settings() {
    let t = start("admin-roles").await;
    let r = admin_router_at(&t, [192, 0, 2, 30]);
    let boss = admin_cookie_as(&t, "boss", "owner").await;
    let helper = admin_cookie_as(&t, "helper", "admin").await;
    let (boss_id, helper_id) = (admin_id(&t, "boss").await, admin_id(&t, "helper").await);

    // The session says each one's role, for the page to show the right controls.
    assert_eq!(admin_send(&r, "GET", "/api/session", &boss, None).await.1["role"], "owner");
    assert_eq!(admin_send(&r, "GET", "/api/session", &helper, None).await.1["role"], "admin");

    // An admin is refused every owner's action, raising their own role too; nothing changed.
    let mut refused = vec![
        ("POST", "/api/admins".to_string(), Some(json!({ "username": "sneaky", "role": "owner" }))),
        ("PUT", "/api/restrictions".to_string(), Some(json!({ "networks": [], "countries": [] }))),
        ("PUT", "/api/clients".to_string(), Some(json!({ "mode": "off" }))),
        (
            "POST",
            "/api/clients/allowed".to_string(),
            Some(json!({ "identity": "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz", "note": "x" })),
        ),
        ("DELETE", "/api/clients/allowed/abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz".to_string(), None),
        ("POST", format!("/api/admins/{helper_id}/make-owner"), None),
    ];
    for action in ["reset", "disable", "enable", "remove", "make-owner", "make-admin"] {
        refused.push(("POST", format!("/api/admins/{boss_id}/{action}"), None));
    }
    for (method, path, body) in refused {
        let (status, v, _) = admin_send(&r, method, &path, &helper, body).await;
        assert_eq!((status, v["owner_only"].as_bool()), (StatusCode::FORBIDDEN, Some(true)), "{method} {path}: {v}");
    }
    assert_eq!(admin_role(&t, "helper").await, "admin");
    assert_eq!(admin_role(&t, "boss").await, "owner");
    let admins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM admins WHERE disabled = 0").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(admins, 2, "nobody added, disabled or removed");
    // Admins still read the page, and do everything else.
    let (status, v, _) = admin_send(&r, "GET", "/api/admins", &helper, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(v["admins"].as_array().unwrap().iter().any(|a| a["username"] == "boss" && a["role"] == "owner"), "{v}");
    assert_eq!(admin_send(&r, "GET", "/api/restrictions", &helper, None).await.0, StatusCode::OK);
    assert_eq!(admin_send(&r, "GET", "/api/overview", &helper, None).await.0, StatusCode::OK);

    // An owner adds an admin (the default) or an owner; no other role.
    let (status, v, _) = admin_send(&r, "POST", "/api/admins", &boss, Some(json!({ "username": "newbie" }))).await;
    assert_eq!((status, v["role"].as_str()), (StatusCode::OK, Some("admin")), "{v}");
    assert_eq!(admin_role(&t, "newbie").await, "admin");
    let (status, v, _) = admin_send(&r, "POST", "/api/admins", &boss, Some(json!({ "username": "partner", "role": "owner" }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(admin_role(&t, "partner").await, "owner");
    let (status, ..) = admin_send(&r, "POST", "/api/admins", &boss, Some(json!({ "username": "god", "role": "god" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no such role");
    // The other owner's actions on admins, and the security settings.
    for (method, path, body) in [
        ("PUT", "/api/restrictions", json!({ "networks": [], "countries": [] })),
        ("PUT", "/api/clients", json!({ "mode": "report" })),
    ] {
        let (status, v, _) = admin_send(&r, method, path, &boss, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {v}");
    }
    let newbie = admin_id(&t, "newbie").await;
    for action in ["disable", "enable", "reset", "remove"] {
        let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{newbie}/{action}"), &boss, None).await;
        assert_eq!(status, StatusCode::OK, "{action}: {v}");
    }

    // Roles: made an owner, the helper may then manage the admins; then back to admin.
    let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{helper_id}/make-owner"), &boss, None).await;
    assert_eq!((status, v["role"].as_str()), (StatusCode::OK, Some("owner")), "{v}");
    assert_eq!(admin_send(&r, "GET", "/api/session", &helper, None).await.1["role"], "owner");
    let (status, ..) = admin_send(&r, "POST", &format!("/api/admins/{helper_id}/make-owner"), &boss, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an owner already");
    let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{helper_id}/make-admin"), &boss, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let changes: Vec<String> = sqlx::query_scalar("SELECT detail FROM audit WHERE admin = 'boss' AND event = 'changed an admin''s role' ORDER BY id")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(changes, ["helper: admin to owner", "helper: owner to admin"]);
    let added: Vec<String> = sqlx::query_scalar("SELECT detail FROM audit WHERE admin = 'boss' AND event = 'added an admin' ORDER BY id")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(added, ["newbie (admin)", "partner (owner)"]);

    // The last enabled owner can't step down; a disabled owner doesn't count. With another
    // owner enabled, they may.
    let partner = admin_id(&t, "partner").await;
    let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{partner}/disable"), &boss, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{boss_id}/make-admin"), &boss, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "the last owner: {v}");
    assert!(v["error"].as_str().unwrap().contains("last owner"), "{v}");
    assert_eq!(admin_role(&t, "boss").await, "owner");
    for action in ["disable", "remove", "make-owner"] {
        let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{boss_id}/{action}"), &boss, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{action} themselves: {v}");
    }
    admin_send(&r, "POST", &format!("/api/admins/{partner}/enable"), &boss, None).await;
    let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{boss_id}/make-admin"), &boss, None).await;
    assert_eq!(status, StatusCode::OK, "another owner remains: {v}");
    assert_eq!(admin_role(&t, "boss").await, "admin");
    let (status, v, _) = admin_send(&r, "POST", &format!("/api/admins/{boss_id}/make-owner"), &boss, None).await;
    assert_eq!(
        (status, v["owner_only"].as_bool()),
        (StatusCode::FORBIDDEN, Some(true)),
        "no raising their own role back: {v}"
    );
}

#[tokio::test]
async fn the_console_adds_owners_and_a_reset_keeps_the_role() {
    let t = start("admin-console-roles").await;
    t.c.admin_setup_link("operator", false).await.unwrap();
    assert_eq!(admin_role(&t, "operator").await, "owner", "the console adds the server's owner");
    sqlx::query("UPDATE admins SET role = 'admin' WHERE username = 'operator'")
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.admin_setup_link("operator", true).await.unwrap();
    assert_eq!(admin_role(&t, "operator").await, "admin", "--reset-admin clears the sign-in, not the role");
    let listed = t.c.admin_list().await.unwrap();
    assert_eq!((listed[0].0.as_str(), listed[0].1.as_str()), ("operator", "admin"));
}

#[tokio::test]
async fn admins_from_before_roles_become_owners() {
    let dir = std::env::temp_dir().join(format!("fe-coord-admin-migrate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("c.db");
    {
        // The database as the release before roles left it, with its admins.
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        let mut before = sqlx::migrate!("./migrations");
        before.migrations = before.migrations.iter().filter(|m| m.version < 20261111000201).cloned().collect::<Vec<_>>().into();
        before.run(&pool).await.unwrap();
        for (name, disabled) in [("kiwi", 0), ("tui", 1)] {
            sqlx::query("INSERT INTO admins (username, created_at, disabled) VALUES (?, 0, ?)")
                .bind(name)
                .bind(disabled)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;
    }
    let c = Coordinator::open(&path.to_string_lossy(), "TOKEN".into()).await.unwrap();
    let roles: Vec<(String, String)> = sqlx::query_as("SELECT username, role FROM admins ORDER BY username").fetch_all(&c.pool).await.unwrap();
    assert_eq!(roles, [("kiwi".to_string(), "owner".to_string()), ("tui".to_string(), "owner".to_string())]);
    drop(c);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The admin UI's own site, as its pages' passkeys are made for it.
const ADMIN_SITE: admin::webauthn::Site<'static> = admin::webauthn::Site {
    rp_id: "admin.example",
    origin: "https://admin.example",
};

/// A passkey's `challenge_id` and challenge from a `begin` answer.
fn passkey_challenge(v: &Value) -> (Value, String) {
    (v["challenge_id"].clone(), v["options"]["challenge"].as_str().unwrap().to_string())
}

#[tokio::test]
async fn an_admin_adds_a_passkey_and_signs_in_with_it_alone_or_after_a_password() {
    use admin::webauthn::b64url;
    use admin::webauthn::SoftAuthenticator;
    let t = start("admin-passkeys").await;
    let r = admin_router_at(&t, [192, 0, 2, 20]);
    let token = t.c.admin_setup_link("kiwi", false).await.unwrap().split("#setup=").nth(1).unwrap().to_string();
    let password = "correct horse battery staple";
    let enroll = admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": password })))
        .await
        .2
        .unwrap();
    let admin_id: i64 = sqlx::query_scalar("SELECT id FROM admins WHERE username = 'kiwi'").fetch_one(&t.c.pool).await.unwrap();
    let handle = admin_id.to_string().into_bytes();

    // A passkey as the first second factor: made for this site and this admin, then the session
    // is a full one, with recovery codes.
    let mut key = SoftAuthenticator::new(b"kiwi-laptop-key");
    let (status, v, _) = admin_send(&r, "POST", "/api/me/passkeys/begin", &enroll, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        (v["options"]["rp"]["id"].as_str(), v["options"]["user"]["id"].as_str()),
        (Some("admin.example"), Some(b64url(&handle).as_str()))
    );
    let (id, challenge) = passkey_challenge(&v);
    let finish = json!({ "challenge_id": id, "credential": key.create(&challenge, &ADMIN_SITE), "name": "Laptop\u{7}" });
    let (status, v, full) = admin_send(&r, "POST", "/api/me/passkeys/finish", &enroll, Some(finish.clone())).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "{v}");
    assert!(!v["recovery_codes"].as_array().unwrap().is_empty(), "{v}");
    let full = full.unwrap();
    let (_, me, _) = admin_send(&r, "GET", "/api/me", &full, None).await;
    assert_eq!(me["passkeys"][0]["name"], "Laptop", "control characters are left out: {me}");
    let key_id = me["passkeys"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(key_id, b64url(&key.id));
    // A challenge is good once; the same passkey isn't added twice.
    let (status, ..) = admin_send(&r, "POST", "/api/me/passkeys/finish", &full, Some(finish)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a used challenge");
    let (_, v, _) = admin_send(&r, "POST", "/api/me/passkeys/begin", &full, None).await;
    assert_eq!(v["options"]["excludeCredentials"][0]["id"], key_id.as_str(), "{v}");
    let (id, challenge) = passkey_challenge(&v);
    let again = json!({ "challenge_id": id, "credential": key.create(&challenge, &ADMIN_SITE) });
    assert_eq!(admin_send(&r, "POST", "/api/me/passkeys/finish", &full, Some(again)).await.0, StatusCode::CONFLICT);

    // Signed out, the passkey alone signs in (it proves the person, not just the device).
    admin_send(&r, "POST", "/api/logout", &full, None).await;
    let begin = || async { passkey_challenge(&admin_send(&r, "POST", "/api/login/passkey/begin", "", None).await.1) };
    let (id, challenge) = begin().await;
    let assertion = key.get(&challenge, &ADMIN_SITE, ADMIN_SITE.rp_id, SoftAuthenticator::VERIFIED, &handle);
    let (status, v, cookie) = admin_send(&r, "POST", "/api/login/passkey/finish", "", Some(json!({ "challenge_id": id, "credential": assertion }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "{v}");
    assert_eq!(admin_send(&r, "GET", "/api/overview", &cookie.unwrap(), None).await.0, StatusCode::OK);

    // What doesn't sign in, each on a challenge of its own.
    let refused = |what: &'static str, credential: Value, id: Value| {
        let r = r.clone();
        async move {
            let (status, v, cookie) = admin_send(&r, "POST", "/api/login/passkey/finish", "", Some(json!({ "challenge_id": id, "credential": credential }))).await;
            assert!(cookie.is_none() && status != StatusCode::OK, "{what}: {status} {v}");
            v["error"].as_str().unwrap_or_default().to_string()
        }
    };
    let (id, challenge) = begin().await;
    let unverified = key.get(&challenge, &ADMIN_SITE, ADMIN_SITE.rp_id, SoftAuthenticator::PRESENT_ONLY, &handle);
    refused("the user wasn't verified", unverified, id).await;
    let (id, challenge) = begin().await;
    key.count -= 2;
    let replayed = key.get(&challenge, &ADMIN_SITE, ADMIN_SITE.rp_id, SoftAuthenticator::VERIFIED, &handle);
    refused("a counter that didn't go up (a cloned key)", replayed, id).await;
    key.count += 2;
    let (id, challenge) = begin().await;
    let someone_else = key.get(&challenge, &ADMIN_SITE, ADMIN_SITE.rp_id, SoftAuthenticator::VERIFIED, b"999");
    assert!(refused("another admin's user handle", someone_else, id).await.contains("someone else"));
    let (id, challenge) = begin().await;
    let mut stranger = SoftAuthenticator::new(b"not-registered");
    let unknown = stranger.get(&challenge, &ADMIN_SITE, ADMIN_SITE.rp_id, SoftAuthenticator::VERIFIED, &handle);
    assert!(refused("a passkey that isn't registered", unknown, id).await.contains("isn't registered"));
    let (id, challenge) = begin().await;
    let elsewhere = key.get(&challenge, &ADMIN_SITE, "evil.example", SoftAuthenticator::VERIFIED, &handle);
    refused("signed for another site", elsewhere, id.clone()).await;
    let fine = key.get(&challenge, &ADMIN_SITE, ADMIN_SITE.rp_id, SoftAuthenticator::VERIFIED, &handle);
    refused("a challenge already tried", fine, id).await;

    // After the password, the passkey is the second factor, and only this admin's are offered.
    let (_, v, half) = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": password }))).await;
    let half = half.unwrap_or_else(|| panic!("{v}"));
    let (_, v, _) = admin_send(&r, "POST", "/api/login/passkey/begin", &half, None).await;
    assert_eq!(v["options"]["allowCredentials"], json!([{ "type": "public-key", "id": key_id }]), "{v}");
    let (id, challenge) = passkey_challenge(&v);
    let assertion = key.get(&challenge, &ADMIN_SITE, ADMIN_SITE.rp_id, SoftAuthenticator::VERIFIED, &handle);
    let (status, v, full) = admin_send(&r, "POST", "/api/login/passkey/finish", &half, Some(json!({ "challenge_id": id, "credential": assertion }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "{v}");
    let full = full.unwrap();

    // An account always keeps a second factor: the only passkey stays until there's an app too.
    let path = format!("/api/me/passkeys/{key_id}");
    let (status, v, _) = admin_send(&r, "DELETE", &path, &full, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    let step = totp_step().await;
    let secret = admin_send(&r, "POST", "/api/me/totp/begin", &full, None).await.1["secret"].as_str().unwrap().to_string();
    let (status, v, _) = admin_send(&r, "POST", "/api/me/totp/confirm", &full, Some(json!({ "code": totp_code(&secret, step) }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(admin_send(&r, "DELETE", &path, &full, None).await.0, StatusCode::OK);
    assert_eq!(admin_send(&r, "DELETE", &path, &full, None).await.0, StatusCode::NOT_FOUND, "gone already");
    let (status, v, _) = admin_send(&r, "DELETE", "/api/me/totp", &full, None).await;
    assert!(status == StatusCode::BAD_REQUEST && v["error"].as_str().unwrap().contains("passkey"), "{status} {v}");
    assert_eq!(admin_send(&r, "GET", "/api/me", &full, None).await.1["passkeys"], json!([]));
}

#[tokio::test]
async fn an_admin_changes_their_password_and_recovery_codes_and_ends_their_other_sessions() {
    let step = totp_step().await;
    let t = start("admin-account").await;
    let r = admin_router_at(&t, [192, 0, 2, 21]);
    let token = t.c.admin_setup_link("kiwi", false).await.unwrap().split("#setup=").nth(1).unwrap().to_string();
    let password = "correct horse battery staple";
    let enroll = admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": password })))
        .await
        .2
        .unwrap();
    let secret = admin_send(&r, "POST", "/api/me/totp/begin", &enroll, None).await.1["secret"].as_str().unwrap().to_string();
    let (_, v, here) = admin_send(&r, "POST", "/api/me/totp/confirm", &enroll, Some(json!({ "code": totp_code(&secret, step - 1) }))).await;
    let old_codes: Vec<String> = v["recovery_codes"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
    let here = here.unwrap();
    let sign_in = |pass: &'static str, code: String| {
        let r = r.clone();
        async move {
            let (status, v, half) = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": pass }))).await;
            let half = half.ok_or_else(|| format!("{status} {v}"))?;
            let (status, v, full) = admin_send(&r, "POST", "/api/login/totp", &half, Some(json!({ "code": code }))).await;
            full.ok_or_else(|| format!("{status} {v}"))
        }
    };

    // Another session (another browser): listed, and ended from here.
    let there = sign_in(password, totp_code(&secret, step)).await.unwrap();
    let (_, me, _) = admin_send(&r, "GET", "/api/me", &here, None).await;
    let sessions = me["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2, "{me}");
    let other = sessions.iter().find(|s| s["current"] == false).unwrap()["id"].as_str().unwrap().to_string();
    assert_eq!(admin_send(&r, "DELETE", "/api/sessions/short", &here, None).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(admin_send(&r, "DELETE", &format!("/api/sessions/{other}"), &here, None).await.0, StatusCode::OK);
    assert_eq!(admin_send(&r, "GET", "/api/me", &there, None).await.0, StatusCode::UNAUTHORIZED, "ended");

    // A new password: the current one first, and a strong one; the other sessions end.
    let there = sign_in(password, totp_code(&secret, step + 1)).await.unwrap();
    let change = |current: &str, new: &str| json!({ "current": current, "new": new });
    let (status, ..) = admin_send(&r, "POST", "/api/me/password", &here, Some(change("not it", "another long passphrase here"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the current password wrong");
    let (status, ..) = admin_send(&r, "POST", "/api/me/password", &here, Some(change(password, "kiwi"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a weak one");
    let (status, v, _) = admin_send(&r, "POST", "/api/me/password", &here, Some(change(password, "another long passphrase here"))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(admin_send(&r, "GET", "/api/me", &there, None).await.0, StatusCode::UNAUTHORIZED, "other sessions end");
    assert_eq!(admin_send(&r, "GET", "/api/me", &here, None).await.0, StatusCode::OK, "this one stays");
    let (status, ..) = admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "kiwi", "password": password }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the old password");

    // New recovery codes: the old ones stop working.
    let (status, v, _) = admin_send(&r, "POST", "/api/me/recovery", &here, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let new_codes: Vec<String> = v["recovery_codes"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
    assert_eq!(new_codes.len(), old_codes.len());
    let half = |r: Router| async move {
        admin_send(
            &r,
            "POST",
            "/api/login",
            "",
            Some(json!({ "username": "kiwi", "password": "another long passphrase here" })),
        )
        .await
        .2
        .unwrap()
    };
    let h = half(r.clone()).await;
    assert_eq!(
        admin_send(&r, "POST", "/api/login/recovery", &h, Some(json!({ "code": old_codes[0] }))).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, v, _) = admin_send(&r, "POST", "/api/login/recovery", &h, Some(json!({ "code": new_codes[0] }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "{v}");
}

/// Every page of the admin UI answers a signed-in admin, nobody else, and says which ranges
/// it takes.
#[tokio::test]
async fn every_admin_page_answers_a_signed_in_admin_and_no_one_else() {
    let t = start("admin-pages").await;
    let r = admin_router_at(&t, [192, 0, 2, 22]);
    t.join("server-a").await;
    let cookie = admin_cookie(&t, "kiwi", 3600).await;
    for path in [
        "/api/me",
        "/api/admins",
        "/api/restrictions",
        "/api/audit",
        "/api/overview",
        "/api/online",
        "/api/series?range=3600",
        "/api/places?range=0",
        "/api/activity?range=86400",
        "/api/pings?range=86400",
        "/api/bandwidth?range=86400&server=server-a",
        "/api/players-report?range=604800",
        "/api/matches-report?days=7",
        "/api/alerts",
        "/api/updates",
        "/api/sessions",
        "/api/crashes?days=30",
        "/api/inbox",
        "/api/leaderboards",
        "/api/players",
        "/api/reports",
    ] {
        let (status, v, _) = admin_send(&r, "GET", path, &cookie, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {v}");
        assert!(v.is_object(), "{path}: {v}");
        assert_eq!(admin_send(&r, "GET", path, "", None).await.0, StatusCode::UNAUTHORIZED, "{path} signed out");
        let wrong = "__Host-fes-admin=not-a-session";
        assert_eq!(admin_send(&r, "GET", path, wrong, None).await.0, StatusCode::UNAUTHORIZED, "{path} with a made-up cookie");
    }
    let (_, v, _) = admin_send(&r, "GET", "/api/overview", &cookie, None).await;
    assert!(v.to_string().contains("server-a"), "the joined server is on the overview: {v}");
    for path in [
        "/api/series?range=0",
        "/api/series?range=5",
        "/api/places?range=-1",
        "/api/pings?range=0",
        "/api/bandwidth?range=3600",
        "/api/players-report?range=0",
        "/api/matches-report?days=0",
        "/api/matches-report?days=401",
    ] {
        assert_eq!(admin_send(&r, "GET", path, &cookie, None).await.0, StatusCode::BAD_REQUEST, "{path}");
    }
}

/// The admin UI's settings: names for maps and modes, servers' traffic allowances, the alert
/// webhook, the rollout's controls and removing a server; the sensitive ones want a second
/// factor proved lately, and each is in the audit log.
#[tokio::test]
async fn admins_change_the_networks_settings_and_each_change_is_audited() {
    let t = start("admin-settings").await;
    let r = admin_router_at(&t, [192, 0, 2, 23]);
    t.join("server-a").await;
    t.join("server-b").await;
    let cookie = admin_cookie(&t, "kiwi", 3600).await;
    let send = |method: &'static str, path: &'static str, body: Value| {
        let (r, cookie) = (r.clone(), cookie.clone());
        async move { admin_send(&r, method, path, &cookie, Some(body)).await }
    };

    // A map's name: shown wherever the map is.
    let label = |kind: &str, name: &str| json!({ "kind": kind, "id": 615_323_303, "name": name });
    assert_eq!(send("PUT", "/api/labels", label("weapon", "Silo")).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send("PUT", "/api/labels", label("map", &"x".repeat(49))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        send("PUT", "/api/labels", label("map", "Silo\u{7}")).await.0,
        StatusCode::BAD_REQUEST,
        "a control character"
    );
    assert_eq!(send("PUT", "/api/labels", label("map", "Silo by night")).await.0, StatusCode::OK);
    let (_, v, _) = admin_send(&r, "GET", "/api/activity?range=0", &cookie, None).await;
    assert!(v["labels"].to_string().contains("Silo by night"), "{v}");

    // A traffic allowance: for a server there is, 0 to 10,000 TB; 0 takes it away.
    let allowance = |server: &str, tb: f64| json!({ "server": server, "tb": tb });
    assert_eq!(send("PUT", "/api/allowances", allowance("nowhere", 1.0)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send("PUT", "/api/allowances", allowance("server-a", -1.0)).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send("PUT", "/api/allowances", allowance("server-a", 10_001.0)).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send("PUT", "/api/allowances", allowance("server-a", 2.5)).await.0, StatusCode::OK);
    let allowance_of = || async {
        let (_, v, _) = admin_send(&r, "GET", "/api/bandwidth?range=86400", &cookie, None).await;
        v["allowances"].as_array().unwrap().iter().find(|a| a["server"] == "server-a").unwrap()["allowance"].clone()
    };
    assert_eq!(allowance_of().await, json!(2.5e12));
    assert_eq!(send("PUT", "/api/allowances", allowance("server-a", 0.0)).await.0, StatusCode::OK);
    assert_eq!(allowance_of().await, Value::Null);

    // The alert webhook carries the network's alerts out: a second factor lately, and https.
    let hook = |url: &str| json!({ "url": url });
    let (status, v, _) = send("PUT", "/api/alerts/webhook", hook("https://hooks.example/alerts")).await;
    assert_eq!((status, v["reverify"].as_bool()), (StatusCode::FORBIDDEN, Some(true)), "{v}");
    assert_eq!(send("POST", "/api/alerts/test", json!({})).await.0, StatusCode::BAD_REQUEST, "no webhook to test");
    sqlx::query("UPDATE admin_sessions SET verified_at = ?")
        .bind(identity::now())
        .execute(&t.c.pool)
        .await
        .unwrap();
    for bad in [
        "http://hooks.example/alerts",
        "https://user:pass@hooks.example/",
        "not a url",
        &format!("https://hooks.example/{}", "a".repeat(500)),
    ] {
        assert_eq!(send("PUT", "/api/alerts/webhook", hook(bad)).await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(send("PUT", "/api/alerts/webhook", hook("https://hooks.example/alerts")).await.0, StatusCode::OK);
    assert_eq!(admin_send(&r, "GET", "/api/alerts", &cookie, None).await.1["webhook_host"], "hooks.example");
    assert_eq!(send("PUT", "/api/alerts/webhook", hook("")).await.0, StatusCode::OK, "empty takes it away");
    assert_eq!(admin_send(&r, "GET", "/api/alerts", &cookie, None).await.1["webhook_host"], Value::Null);

    // The rollout: paused and resumed, pinned and unpinned; nothing to roll back to yet.
    let rollout = || async { admin_send(&r, "GET", "/api/updates", &cookie, None).await.1["rollout"].clone() };
    for (action, field, value) in [("pause", "paused", true), ("resume", "paused", false), ("pin", "pinned", true), ("unpin", "pinned", false)] {
        let (status, v, _) = admin_send(&r, "POST", &format!("/api/updates/{action}"), &cookie, Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK, "{action}: {v}");
        assert_eq!(rollout().await[field], value, "{action}");
    }
    assert_eq!(send("POST", "/api/updates/explode", json!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(send("POST", "/api/updates/rollback", json!({})).await.0, StatusCode::BAD_REQUEST, "nothing before");
    assert_eq!(
        send("POST", "/api/updates/release", json!({ "version": "9.9.9" })).await.0,
        StatusCode::BAD_REQUEST,
        "not a recorded release"
    );

    // Removing a server, and the names it reserved for nobody.
    let (status, v, _) = send("POST", "/api/servers/server-b/purge-names", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(admin_send(&r, "DELETE", "/api/servers/nowhere", &cookie, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(admin_send(&r, "DELETE", "/api/servers/server-b", &cookie, None).await.0, StatusCode::OK);
    let (_, v, _) = admin_send(&r, "GET", "/api/overview", &cookie, None).await;
    assert!(!v.to_string().contains("server-b") && v.to_string().contains("server-a"), "{v}");
    // Ten minutes on, removing one wants the second factor again.
    sqlx::query("UPDATE admin_sessions SET verified_at = verified_at - 601").execute(&t.c.pool).await.unwrap();
    let (status, v, _) = admin_send(&r, "DELETE", "/api/servers/server-a", &cookie, None).await;
    assert_eq!((status, v["reverify"].as_bool()), (StatusCode::FORBIDDEN, Some(true)), "{v}");
    // So does stopping the rollout (pausing, pinning, halting); resuming and unpinning don't.
    for action in ["pause", "pin", "halt"] {
        let (status, v, _) = admin_send(&r, "POST", &format!("/api/updates/{action}"), &cookie, Some(json!({}))).await;
        assert_eq!((status, v["reverify"].as_bool()), (StatusCode::FORBIDDEN, Some(true)), "{action}: {v}");
    }
    assert_eq!(admin_send(&r, "POST", "/api/updates/resume", &cookie, Some(json!({}))).await.0, StatusCode::OK);

    let (_, v, _) = admin_send(&r, "GET", "/api/audit", &cookie, None).await;
    let events: Vec<&str> = v["events"].as_array().unwrap().iter().map(|e| e["event"].as_str().unwrap()).collect();
    for event in [
        "named a map or mode",
        "set a traffic allowance",
        "set the alert webhook",
        "updates: pause",
        "updates: unpin",
        "released a server's unused names",
        "removed a server",
    ] {
        assert!(events.contains(&event), "{event} isn't in the audit log: {events:?}");
    }
    assert!(v["events"].as_array().unwrap().iter().all(|e| e["admin"] == "kiwi"), "{v}");
}

/// A window closes its server to all but testers by default (0.5.2): the server hears it, and its
/// testers, in its heartbeat answer; an admin marks a tester on the player's page.
#[tokio::test]
async fn a_closed_window_and_its_testers_reach_the_server() {
    let t = start("maintenance-closed").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    t.call(
        "POST",
        "/v1/players",
        Some(&a),
        Some(json!({ "full": true, "players": [player(1006, "NexusX", None), player(1007, "Exo", None)] })),
    )
    .await;
    let now = identity::now();
    let cookie = admin_cookie(&t, "admin1", 60).await;
    let (status, v) = admin_call(
        &r,
        "POST",
        "/api/maintenance",
        &cookie,
        Some(json!({ "servers": ["server-a"], "start": now, "end": now + 3600 })),
    )
    .await;
    assert_eq!((status, v["windows"][0]["closed"].as_bool()), (StatusCode::OK, Some(true)), "closed by default: {v}");
    let (status, _) = admin_call(
        &r,
        "POST",
        "/api/maintenance",
        &cookie,
        Some(json!({ "network": true, "start": now + 7200, "end": now + 9000, "closed": false, "note": "Notice only" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        admin_call(&r, "POST", "/api/players/server-a/1/tester", &cookie, Some(json!({ "on": true }))).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, v) = admin_call(&r, "POST", "/api/players/server-a/1006/tester", &cookie, Some(json!({ "on": true }))).await;
    assert_eq!((status, v["tester"].as_bool()), (StatusCode::OK, Some(true)), "{v}");
    let (_, v) = admin_call(&r, "GET", "/api/players/server-a/1006", &cookie, None).await;
    assert_eq!(v["tester"].as_bool(), Some(true));

    let (status, v) = t
        .call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["maintenance_testers"], json!([1006]), "{v}");
    let windows = v["maintenance"].as_array().unwrap();
    assert_eq!(windows.len(), 2, "{v}");
    assert_eq!((windows[0]["closed"].as_bool(), windows[0]["network"].as_bool()), (Some(true), Some(false)));
    assert_eq!((windows[1]["closed"].as_bool(), windows[1]["network"].as_bool()), (Some(false), Some(true)));

    // A closed network window is every server's in the directory (launchers block Play by it).
    let (status, _) = admin_call(
        &r,
        "POST",
        "/api/maintenance",
        &cookie,
        Some(json!({ "network": true, "start": now + 10_000, "end": now + 11_000 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    let a_windows = dir["servers"][0]["maintenance"].as_array().unwrap();
    assert!(a_windows.iter().any(|w| w["start"] == json!(now + 10_000) && w["closed"] == json!(true)), "{dir}");
    assert!(!a_windows.iter().any(|w| w["start"] == json!(now + 7200)), "a notice-only network window isn't: {dir}");

    // No longer a tester.
    admin_call(&r, "POST", "/api/players/server-a/1006/tester", &cookie, Some(json!({ "on": false }))).await;
    let (_, v) = t
        .call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })))
        .await;
    assert_eq!(v["maintenance_testers"], json!([]));
}

/// A reboot the system's updates need waits for the server to be empty in its quiet hours, or
/// a booked window (0.5.2's M4 and M5); an admin can set the hours or say "any hour".
#[tokio::test]
async fn a_pending_reboot_is_answered_only_when_it_hurts_nobody() {
    let t = start("reboots").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let now = identity::now();
    let hour = now.rem_euclid(86_400) / 3600;
    let beat = |reboot: Value| {
        // More heartbeats than a server may send in a minute: the limit isn't what's tested here.
        t.c.heartbeats.seen.lock().unwrap().clear();
        json!({ "name": "server-a", "host": "server-a", "listed": true, "reboot": reboot })
    };
    // Nothing pending: nothing said.
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&a), Some(beat(json!({ "idle_since": now - 3600 })))).await;
    assert!(v.get("reboot").is_none(), "{v}");
    // Pending and empty, but no play anywhere yet: no quiet hours learned, so not now.
    let pending = json!({ "pending_since": now - 600, "idle_since": now - 3600 });
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&a), Some(beat(pending.clone()))).await;
    assert!(v.get("reboot").is_none(), "{v}");
    // An admin's quiet hours around now: it may.
    let cookie = admin_cookie(&t, "admin1", 60).await;
    let hours = format!("{}-{}", hour, (hour + 1) % 24);
    let (status, _) = admin_call(&r, "POST", "/api/servers/server-a/reboot", &cookie, Some(json!({ "quiet_hours": hours }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        admin_call(&r, "POST", "/api/servers/server-a/reboot", &cookie, Some(json!({ "quiet_hours": "nonsense" })))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&a), Some(beat(pending.clone()))).await;
    assert_eq!(v["reboot"]["why"], "quiet", "{v}");
    // Someone on it: not now.
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&a), Some(beat(json!({ "pending_since": now - 600 })))).await;
    assert!(v.get("reboot").is_none(), "{v}");
    // Other hours: not now, unless an admin says any hour, or a window is booked.
    let other = format!("{}-{}", (hour + 3) % 24, (hour + 4) % 24);
    admin_call(&r, "POST", "/api/servers/server-a/reboot", &cookie, Some(json!({ "quiet_hours": other }))).await;
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&a), Some(beat(pending.clone()))).await;
    assert!(v.get("reboot").is_none(), "{v}");
    let (status, v) = admin_call(&r, "POST", "/api/servers/server-a/reboot", &cookie, Some(json!({ "any_hour": true }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&a), Some(beat(pending.clone()))).await;
    assert_eq!(v["reboot"]["why"], "asked", "{v}");
    admin_call(&r, "POST", "/api/servers/server-a/reboot", &cookie, Some(json!({ "any_hour": false }))).await;
    admin_call(
        &r,
        "POST",
        "/api/maintenance",
        &cookie,
        Some(json!({ "servers": ["server-a"], "start": now, "end": now + 600, "closed": false })),
    )
    .await;
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&a), Some(beat(json!({ "pending_since": now - 600 })))).await;
    assert_eq!(v["reboot"]["why"], "window", "players were told: even with someone on it");
    // The Servers page's view.
    let (status, v) = admin_call(&r, "GET", "/api/servers/server-a/reboot", &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!((v["pending_since"].as_i64(), v["quiet_source"].as_str()), (Some(now - 600), Some("set")), "{v}");
}

#[tokio::test]
async fn maintenance_is_told_to_launchers_and_servers_and_holds_updates() {
    let t = start("maintenance").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let b = t.join("server-b").await;
    for (secret, name) in [(&a, "server-a"), (&b, "server-b")] {
        let (status, v) = t
            .call("POST", "/v1/heartbeat", Some(secret), Some(json!({ "name": name, "host": name, "listed": true })))
            .await;
        assert_eq!(status, StatusCode::OK, "{v}");
    }
    let now = identity::now();
    assert_eq!(admin_call(&r, "GET", "/api/maintenance", "", None).await.0, StatusCode::UNAUTHORIZED);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    // Checked: a target, a member, not in the past.
    for (bad, why) in [
        (json!({ "start": now + 60, "end": now + 120 }), "no target"),
        (json!({ "servers": ["nobody"], "start": now + 60, "end": now + 120 }), "not a member"),
        (json!({ "servers": ["server-a"], "start": now - 7200, "end": now - 3600 }), "in the past"),
        (json!({ "servers": ["server-a"], "start": now + 60, "end": now + 60 + 25 * 3600 }), "too long"),
    ] {
        let (status, v) = admin_call(&r, "POST", "/api/maintenance", &cookie, Some(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {v}");
    }
    let (status, v) = admin_call(
        &r,
        "POST",
        "/api/maintenance",
        &cookie,
        Some(json!({ "servers": ["server-a", "server-a"], "start": now + 3600, "end": now + 7200, "note": "Moving to a faster machine" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["windows"].as_array().unwrap().len(), 1, "one per server: {v}");
    assert_eq!(v["windows"][0]["server_name"], "server-a");
    let a_window = v["windows"][0]["id"].as_i64().unwrap();
    let (status, v) = admin_call(
        &r,
        "POST",
        "/api/maintenance",
        &cookie,
        // A notice only: a closed one would be every server's (see a_closed_window_and_its_testers_reach_the_server).
        Some(json!({ "network": true, "start": now + 86_400, "end": now + 90_000, "closed": false })),
    )
    .await;
    assert_eq!((status, v["windows"][0]["server_name"].as_str()), (StatusCode::OK, Some("Whole network")), "{v}");

    // An update window puts a release out when it starts: a second factor lately, as "Update now".
    sqlx::query("UPDATE admin_sessions SET verified_at = verified_at - 601").execute(&t.c.pool).await.unwrap();
    let (status, v) = admin_call(
        &r,
        "POST",
        "/api/maintenance",
        &cookie,
        Some(json!({ "servers": ["server-b"], "start": now + 3600, "end": now + 7200, "kind": "update" })),
    )
    .await;
    assert_eq!((status, v["reverify"].as_bool()), (StatusCode::FORBIDDEN, Some(true)), "{v}");
    sqlx::query("UPDATE admin_sessions SET verified_at = ?")
        .bind(identity::now())
        .execute(&t.c.pool)
        .await
        .unwrap();

    // Launchers: the server's windows and the network's.
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    let server = |id: &str| dir["servers"].as_array().unwrap().iter().find(|s| s["id"] == id).cloned().unwrap();
    assert_eq!(
        server("server-a")["maintenance"],
        json!([{ "start": now + 3600, "end": now + 7200, "note": "Moving to a faster machine", "closed": true }])
    );
    assert!(server("server-b").get("maintenance").is_none());
    assert_eq!(dir["network_maintenance"]["start"], json!(now + 86_400));

    // Servers: their own and the network's, marked, for their games' overlay.
    let (_, beat_a) = t
        .call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })))
        .await;
    assert_eq!(beat_a["maintenance"].as_array().unwrap().len(), 2, "{beat_a}");
    assert_eq!(
        (beat_a["maintenance"][0]["network"].as_bool(), beat_a["maintenance"][1]["network"].as_bool()),
        (Some(false), Some(true))
    );
    let (_, beat_b) = t
        .call("POST", "/v1/heartbeat", Some(&b), Some(json!({ "name": "server-b", "host": "server-b", "listed": true })))
        .await;
    assert_eq!(
        beat_b["maintenance"],
        json!([{ "start": now + 86_400, "end": now + 90_000, "note": "", "network": true, "update": false, "closed": false }])
    );

    // No update starts on a server in its window, or anywhere in the network's.
    assert!(!t.c.in_window("server-a", crate::maintenance::MAINTENANCE, now).await.unwrap());
    assert!(t.c.in_window("server-a", crate::maintenance::MAINTENANCE, now + 3600).await.unwrap());
    assert!(!t.c.in_window("server-b", crate::maintenance::MAINTENANCE, now + 3600).await.unwrap());
    assert!(t.c.in_window("server-b", crate::maintenance::MAINTENANCE, now + 86_400).await.unwrap());

    // Cancelled: gone from the directory, and audited.
    assert_eq!(admin_call(&r, "DELETE", &format!("/api/maintenance/{a_window}"), &cookie, None).await.0, StatusCode::OK);
    assert_eq!(
        admin_call(&r, "DELETE", &format!("/api/maintenance/{a_window}"), &cookie, None).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert!(dir["servers"].as_array().unwrap().iter().all(|s| s.get("maintenance").is_none()), "{dir}");
    let (_, list) = admin_call(&r, "GET", "/api/maintenance", &cookie, None).await;
    assert_eq!(list["windows"].as_array().unwrap().len(), 2, "cancelled ones stay listed: {list}");
    let events: Vec<String> = sqlx::query_scalar("SELECT event FROM audit ORDER BY id").fetch_all(&t.c.pool).await.unwrap();
    assert_eq!(events, ["maintenance: booked", "maintenance: booked", "maintenance: cancelled"]);
}

#[tokio::test]
async fn players_suggest_from_the_launcher_and_admins_keep_the_roadmap() {
    let t = start("roadmap").await;
    let r = admin_router(&t);
    let me = identity::Identity::generate();
    let suggest = |who: &identity::Identity, time: i64, area: &str, title: &str, text: &str| {
        json!({
            "identity": who.global_id(), "name": "Kiwi", "area": area, "title": title, "text": text, "time": time,
            "signature": who.sign(&identity::suggestion_message(time, area, title, text)), "server": "oceania.example.net", "launcher": "0.4.2",
        })
    };
    let now = identity::now();
    // Only the coordinator started with --roadmap (the community network's) keeps one.
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    assert_eq!(t.call("GET", "/v1/roadmap", None, None).await.0, StatusCode::NOT_FOUND);
    let (status, _) = t
        .call("POST", "/v1/suggestions", None, Some(suggest(&me, now, "Launcher", "Chat to find players", "Please.")))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no suggestions taken without a roadmap");
    assert_eq!(admin_call(&r, "GET", "/api/roadmap", &cookie, None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(admin_call(&r, "GET", "/api/me", &cookie, None).await.1["roadmap"], json!(false));
    t.c.enable_roadmap();
    assert_eq!(admin_call(&r, "GET", "/api/me", &cookie, None).await.1["roadmap"], json!(true));
    let a = t.join("server-a").await;
    t.changes(&a, json!([link(&me, "server-a", "Kiwi")])).await;
    // The name isn't signed: someone not linked anywhere is "a player", whatever they say.
    let stranger = identity::Identity::generate();
    let mut posing = suggest(&stranger, now, "Other", "Free admin rights", "From the developer.");
    posing["name"] = json!("JDevWebb");
    assert_eq!(t.call("POST", "/v1/suggestions", None, Some(posing)).await.0, StatusCode::OK);
    let name: String = sqlx::query_scalar("SELECT name FROM suggestions WHERE global_id = ?")
        .bind(stranger.global_id())
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(name, "a player");
    sqlx::query("DELETE FROM suggestions").execute(&t.c.pool).await.unwrap();
    // Signed, fresh and in a known area.
    let mut forged = suggest(&me, now, "Launcher", "Chat to find players", "A chat in the launcher.");
    forged["text"] = json!("Something else.");
    for (bad, why) in [
        (forged, "the text changed after signing"),
        (suggest(&me, now - 3600, "Launcher", "Chat", "Old."), "not fresh"),
        (suggest(&me, now, "Toasters", "Chat", "Unknown area."), "unknown area"),
        (suggest(&me, now, "Launcher", "Hi", "Too short a title."), "short title"),
    ] {
        let (status, v) = t.call("POST", "/v1/suggestions", None, Some(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {v}");
    }
    let mut ids = Vec::new();
    for title in ["Chat to find players", "Show who's in each match", "Favourite servers"] {
        let (status, v) = t.call("POST", "/v1/suggestions", None, Some(suggest(&me, now, "Launcher", title, "Please."))).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        ids.push(v["id"].as_i64().unwrap());
    }
    // Three a day.
    let (status, v) = t.call("POST", "/v1/suggestions", None, Some(suggest(&me, now, "Other", "A fourth one", "Too many."))).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert!(v["error"].as_str().unwrap().contains("try again tomorrow"));

    // The player reads theirs back, signed; nobody else can.
    let mine = |who: &identity::Identity, signer: &identity::Identity| {
        let time = identity::now();
        format!(
            "/v1/suggestions/mine?identity={}&time={time}&signature={}",
            who.global_id(),
            signer.sign(&identity::suggestions_message(time))
        )
    };
    let (status, v) = t.call("GET", &mine(&me, &me), None, None).await;
    assert_eq!((status, v["suggestions"].as_array().map(Vec::len)), (StatusCode::OK, Some(3)), "{v}");
    assert!(v["suggestions"][0].get("identity").is_none(), "players don't get admin fields");
    let other = identity::Identity::generate();
    assert_eq!(t.call("GET", &mine(&me, &other), None, None).await.0, StatusCode::FORBIDDEN);
    // Launchers from 0.5.0 sign for this coordinator by its name: taken here, not for another.
    let signed_for = |host: &str| {
        let time = identity::now();
        format!(
            "/v1/suggestions/mine?identity={}&time={time}&signature={}",
            me.global_id(),
            me.sign(&identity::suggestions_message_for(host, time))
        )
    };
    let (status, v) = t.call("GET", &signed_for("coordinator.test"), None, None).await;
    assert_eq!((status, v["suggestions"].as_array().map(Vec::len)), (StatusCode::OK, Some(3)), "{v}");
    assert_eq!(t.call("GET", &signed_for("other.example.net"), None, None).await.0, StatusCode::FORBIDDEN);

    // Admins answer, decline or promote them.
    let (status, v) = admin_call(&r, "GET", "/api/suggestions", &cookie, None).await;
    assert_eq!((status, v["suggestions"].as_array().map(Vec::len)), (StatusCode::OK, Some(3)), "{v}");
    assert_eq!(v["suggestions"][0]["identity"], json!(me.global_id()));
    let (status, v) = admin_call(
        &r,
        "PUT",
        &format!("/api/suggestions/{}", ids[2]),
        &cookie,
        Some(json!({ "status": "declined", "reply": "The menu already sorts by ping." })),
    )
    .await;
    assert_eq!((status, v["status"].as_str()), (StatusCode::OK, Some("declined")), "{v}");
    assert_eq!(
        admin_call(&r, "PUT", &format!("/api/suggestions/{}", ids[2]), &cookie, Some(json!({ "status": "maybe" })))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (status, item) = admin_call(&r, "POST", &format!("/api/suggestions/{}/promote", ids[0]), &cookie, Some(json!({ "lane": "later" }))).await;
    assert_eq!(status, StatusCode::OK, "{item}");
    assert_eq!(
        (item["lane"].as_str(), item["public"].as_bool(), item["source"].as_str()),
        (Some("later"), Some(false), Some("Suggested by Kiwi"))
    );
    let (_, v) = t.call("GET", &mine(&me, &me), None, None).await;
    let by_id = |id: i64| v["suggestions"].as_array().unwrap().iter().find(|s| s["id"] == id).cloned().unwrap();
    assert_eq!(by_id(ids[0])["status"], "planned");
    assert_eq!(by_id(ids[2])["reply"], "The menu already sorts by ping.");

    // Only public items reach launchers, without the admins' fields.
    let (_, road) = t.call("GET", "/v1/roadmap", None, None).await;
    assert!(road["lanes"].as_array().unwrap().iter().all(|l| l["items"].as_array().unwrap().is_empty()), "{road}");
    let id = item["id"].as_i64().unwrap();
    let edit = json!({ "lane": "next", "title": "Chat and who's online", "body": "Find people to play with.", "tags": ["Launcher"], "status": "0.4.4", "public": true });
    let (status, v) = admin_call(&r, "PUT", &format!("/api/roadmap/items/{id}"), &cookie, Some(edit)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        admin_call(&r, "PUT", "/api/roadmap/lanes/next", &cookie, Some(json!({ "release": "0.4.3" }))).await.0,
        StatusCode::OK
    );
    let (status, v) = admin_call(&r, "POST", "/api/roadmap/items", &cookie, Some(json!({ "lane": "someday", "title": "X" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    let (_, road) = t.call("GET", "/v1/roadmap", None, None).await;
    let next = road["lanes"].as_array().unwrap().iter().find(|l| l["id"] == "next").cloned().unwrap();
    assert_eq!(next["release"], "0.4.3");
    assert_eq!(
        next["items"],
        json!([{ "id": id, "title": "Chat and who's online", "body": "Find people to play with.", "tags": ["Launcher"], "status": "0.4.4" }])
    );
    assert_eq!(admin_call(&r, "DELETE", &format!("/api/roadmap/items/{id}"), &cookie, None).await.0, StatusCode::OK);
    let (_, v) = admin_call(&r, "GET", "/api/roadmap", &cookie, None).await;
    assert_eq!((v["items"].as_array().map(Vec::len), v["suggestions"]["new"].as_i64()), (Some(0), Some(1)), "{v}");
}

#[tokio::test]
async fn the_roadmap_comes_up_to_the_projects_keeping_players_requests() {
    let t = start("roadmap-project").await;
    let r = admin_router(&t);
    t.c.enable_roadmap();
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let item = |lane: &str, title: &str, body: &str| json!({ "lane": lane, "title": title, "body": body, "tags": ["Admin"], "status": "Planned", "public": true });
    let mut ids = std::collections::HashMap::new();
    for (lane, title, body) in [
        ("shipping", "Support", "Write to the admins."),
        ("next", "Chat and who's online", "Find people to play with."),
        ("later", "Code signing", "A signed launcher."),
        ("later", "Settings of our own", "Stop the launchers resetting each other."),
        ("requested", "Favourite servers", "An admin's note of a request."),
    ] {
        let (status, v) = admin_call(&r, "POST", "/api/roadmap/items", &cookie, Some(item(lane, title, body))).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        ids.insert(title, v["id"].as_i64().unwrap());
    }
    // Two players' suggestions on the roadmap, one promoted to Next and one to Requested.
    let mut promoted = Vec::new();
    for (title, lane) in [("Show who's in each match", "next"), ("Bigger lobbies", "requested")] {
        let sid: i64 = sqlx::query_scalar(
            "INSERT INTO suggestions (global_id, name, server, launcher, area, title, text, created_at, updated_at)
             VALUES ('ABC', 'Kiwi', '', '', 'Launcher', ?, 'Please.', 0, 0) RETURNING id",
        )
        .bind(title)
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
        let (status, v) = admin_call(&r, "POST", &format!("/api/suggestions/{sid}/promote"), &cookie, Some(json!({ "lane": lane }))).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        promoted.push((sid, v["id"].as_i64().unwrap()));
    }
    sqlx::query("UPDATE roadmap_items SET updated_at = 1").execute(&t.c.pool).await.unwrap();

    let project = json!({
        "items": [
            item("shipping", "Roadmap from the project", "One click after each release."),
            item("shipping", "chat and who's online", "Find people to play with."),
            item("later", "Code signing", "A signed launcher and DLL."),
            item("later", "Settings of our own", "Stop the launchers resetting each other."),
        ],
        "releases": { "shipping": "0.4.4", "next": "0.4.5" },
    });
    // Signed in fully, or nothing.
    assert_eq!(
        admin_call(&r, "POST", "/api/roadmap/from-project", "", Some(project.clone())).await.0,
        StatusCode::UNAUTHORIZED
    );
    let halfway = admin_cookie(&t, "admin2", 3600).await;
    sqlx::query("UPDATE admin_sessions SET stage = 'password' WHERE admin_id = (SELECT id FROM admins WHERE username = 'admin2')")
        .execute(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(
        admin_call(&r, "POST", "/api/roadmap/from-project", &halfway, Some(project.clone())).await.0,
        StatusCode::UNAUTHORIZED
    );
    // Requested isn't the project's to fill, and a bad item changes nothing.
    let mut bad = project.clone();
    bad["items"].as_array_mut().unwrap().push(item("requested", "Ours", ""));
    assert_eq!(admin_call(&r, "POST", "/api/roadmap/from-project", &cookie, Some(bad)).await.0, StatusCode::BAD_REQUEST);
    let mut bad = project.clone();
    bad["items"].as_array_mut().unwrap().push(item("next", "", ""));
    assert_eq!(admin_call(&r, "POST", "/api/roadmap/from-project", &cookie, Some(bad)).await.0, StatusCode::BAD_REQUEST);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM roadmap_items").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(count, 7);

    let (status, v) = admin_call(&r, "POST", "/api/roadmap/from-project", &cookie, Some(project.clone())).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v, json!({ "added": 1, "changed": 1, "moved": 1, "removed": 1, "kept": 1 }));
    let (_, road) = admin_call(&r, "GET", "/api/roadmap", &cookie, None).await;
    let lane = |id: &str| -> Vec<(i64, String)> {
        let mut items: Vec<&Value> = road["items"].as_array().unwrap().iter().filter(|i| i["lane"] == id).collect();
        items.sort_by_key(|i| (i["position"].as_i64(), i["id"].as_i64()));
        items.iter().map(|i| (i["id"].as_i64().unwrap(), i["title"].as_str().unwrap().to_string())).collect()
    };
    let shipping = lane("shipping");
    assert_eq!(shipping.len(), 2, "{road}");
    assert_eq!(shipping[0].1, "Roadmap from the project");
    // Matched by title whatever its case: the same item, moved, now spelt as the project's.
    assert_eq!(shipping[1], (ids["Chat and who's online"], "chat and who's online".to_string()));
    assert_eq!(lane("next"), [(promoted[0].1, "Show who's in each match".to_string())]);
    assert_eq!(
        lane("later"),
        [
            (ids["Code signing"], "Code signing".to_string()),
            (ids["Settings of our own"], "Settings of our own".to_string())
        ]
    );
    assert_eq!(
        lane("requested"),
        [(ids["Favourite servers"], "Favourite servers".to_string()), (promoted[1].1, "Bigger lobbies".to_string())]
    );
    // An item the project's left as it was isn't marked changed.
    let unchanged: i64 = sqlx::query_scalar("SELECT updated_at FROM roadmap_items WHERE id = ?")
        .bind(ids["Settings of our own"])
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(unchanged, 1);
    // The players' suggestions still lead to their items.
    for (sid, item_id) in &promoted {
        let linked: Option<i64> = sqlx::query_scalar("SELECT item_id FROM suggestions WHERE id = ?")
            .bind(sid)
            .fetch_one(&t.c.pool)
            .await
            .unwrap();
        assert_eq!(linked, Some(*item_id));
    }
    let releases: Vec<String> = road["lanes"].as_array().unwrap().iter().map(|l| l["release"].as_str().unwrap().to_string()).collect();
    assert_eq!(releases, ["0.4.4", "0.4.5", "", ""]);
    let (event, detail): (String, String) = sqlx::query_as("SELECT event, detail FROM audit ORDER BY id DESC LIMIT 1")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(event, "roadmap: updated from the project");
    assert_eq!(detail, "for 0.4.4: 1 added, 1 changed, 1 moved, 1 removed, 1 players' items kept");

    // Again: nothing more to do.
    let (status, v) = admin_call(&r, "POST", "/api/roadmap/from-project", &cookie, Some(project)).await;
    assert_eq!((status, v), (StatusCode::OK, json!({ "added": 0, "changed": 0, "moved": 0, "removed": 0, "kept": 1 })));
}

#[tokio::test]
async fn players_write_to_support_and_read_the_admins_answers() {
    use std::io::Write as _;

    use base64::Engine as _;
    let t = start("support").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let me = identity::Identity::generate();
    let gz = |text: &str| {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(text.as_bytes()).unwrap();
        e.finish().unwrap()
    };
    let message = |who: &identity::Identity, signer: &identity::Identity, text: &str, files: &[(&str, Vec<u8>, usize)]| {
        let time = identity::now();
        let digests: Vec<(&str, [u8; 32])> = files.iter().map(|(n, g, _)| (*n, identity::digest(g))).collect();
        json!({
            "identity": who.global_id(), "name": "Oni", "server": "server-a", "launcher": "0.4.3", "time": time, "text": text,
            "files": files.iter().map(|(n, g, size)| json!({ "name": n, "size": size, "gzip_base64": base64::engine::general_purpose::STANDARD.encode(g) })).collect::<Vec<_>>(),
            "signature": signer.sign(&identity::support_message("coordinator.test", time, text, &digests)),
        })
    };
    let mine = |who: &identity::Identity, read: bool| {
        let time = identity::now();
        format!(
            "/v1/support/mine?identity={}&time={time}&signature={}{}",
            who.global_id(),
            who.sign(&identity::support_read_message("coordinator.test", time)),
            if read { "&read=1" } else { "" }
        )
    };
    let log = "12:00 joined\n12:01 dropped\n";

    // Only the community network's coordinator has it.
    assert_eq!(t.call("POST", "/v1/support", None, Some(message(&me, &me, "hi", &[]))).await.0, StatusCode::NOT_FOUND);
    t.c.enable_roadmap();
    // A key no member server knows isn't a player: refused.
    let (status, v) = t.call("POST", "/v1/support", None, Some(message(&me, &me, "hi", &[]))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    t.changes(&a, json!([link(&me, "server-a", "Oni")])).await;
    // Signed by someone else, or for other text: refused.
    assert_eq!(
        t.call("POST", "/v1/support", None, Some(message(&me, &identity::Identity::generate(), "hi", &[]))).await.0,
        StatusCode::BAD_REQUEST
    );
    let mut moved = message(&me, &me, "hi", &[]);
    moved["text"] = json!("something else");
    assert_eq!(t.call("POST", "/v1/support", None, Some(moved)).await.0, StatusCode::BAD_REQUEST);
    // A file whose size isn't what it says: refused.
    let (status, _) = t.call("POST", "/v1/support", None, Some(message(&me, &me, "hi", &[("launcher.log", gz(log), 3)]))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, v) = t
        .call(
            "POST",
            "/v1/support",
            None,
            Some(message(&me, &me, "My game drops every match.\nOn eu1.", &[("launcher.log", gz(log), log.len())])),
        )
        .await;
    assert_eq!((status, v["files_kept"].as_bool()), (StatusCode::OK, Some(true)), "{v}");
    let first = v["id"].as_i64().unwrap();

    // The admins see it, unread, and read it with the player's account beside it.
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (_, v) = admin_call(&r, "GET", "/api/support", &cookie, None).await;
    assert_eq!(
        (v["threads"][0]["name"].as_str(), v["threads"][0]["unread"].as_i64(), v["threads"][0]["status"].as_str()),
        (Some("Oni"), Some(1), Some("open")),
        "{v}"
    );
    assert_eq!(t.c.support_unread_threads().await.unwrap(), 1);
    let path = format!("/api/support/{}", me.global_id());
    let (status, v) = admin_call(&r, "GET", &path, &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["messages"][0]["files"][0]["name"].as_str(), Some("launcher.log"), "{v}");
    assert_eq!(t.c.support_unread_threads().await.unwrap(), 0, "read once opened");
    let (status, _) = admin_call(&r, "GET", &format!("{path}/files/{first}/launcher.log"), &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    // Another conversation's message number doesn't open this file.
    let (status, _) = admin_call(
        &r,
        "GET",
        &format!("/api/support/{}/files/{first}/launcher.log", identity::Identity::generate().global_id()),
        &cookie,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // An admin answers: the player sees it (unread until their Support page shows it).
    let (status, v) = admin_call(
        &r,
        "POST",
        &path,
        &cookie,
        Some(json!({ "text": "Thanks Oni, can you send the game's log after the next drop?" })),
    )
    .await;
    assert_eq!((status, v["status"].as_str()), (StatusCode::OK, Some("waiting")), "{v}");
    let (status, v) = t.call("GET", &mine(&me, false), None, None).await;
    assert_eq!(
        (status, v["unread"].as_i64(), v["messages"][1]["admin"].as_str()),
        (StatusCode::OK, Some(1), Some("admin1")),
        "{v}"
    );
    assert_eq!(v["messages"][1]["from"].as_str(), Some("admin"));

    // Its server's pulse says so while the player's online there (for the overlay).
    let roster = json!({ "full": false, "players": [player(1032, "Oni", Some(&me.global_id()))] });
    assert_eq!(t.call("POST", "/v1/players", Some(&a), Some(roster)).await.0, StatusCode::OK);
    let pulse = json!({ "players": { "online": 1 }, "counters": {}, "online": [{ "id": 1032, "name": "Oni" }] });
    let (_, v) = t.call("POST", "/v1/pulse", Some(&a), Some(pulse.clone())).await;
    assert_eq!(v["support"], json!([{ "player": 1032, "unread": 1 }]), "{v}");

    // Read on the Support page: nothing unread, in the launcher or the pulse.
    let (_, v) = t.call("GET", &mine(&me, true), None, None).await;
    assert_eq!(v["unread"].as_i64(), Some(0));
    let (_, v) = t.call("GET", &mine(&me, false), None, None).await;
    assert_eq!(v["unread"].as_i64(), Some(0));
    let (_, v) = t.call("POST", "/v1/pulse", Some(&a), Some(pulse)).await;
    assert_eq!(v["support"], json!([]), "{v}");

    // Writing again reopens it; resolving is the admins' call.
    assert_eq!(
        t.call("POST", "/v1/support", None, Some(message(&me, &me, "It dropped again.", &[]))).await.0,
        StatusCode::OK
    );
    let (_, v) = admin_call(&r, "GET", "/api/support?status=open", &cookie, None).await;
    assert_eq!(v["threads"].as_array().map(Vec::len), Some(1), "{v}");
    let (status, _) = admin_call(&r, "PUT", &format!("{path}/status"), &cookie, Some(json!({ "status": "resolved" }))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, v) = admin_call(&r, "GET", "/api/support", &cookie, None).await;
    assert_eq!(v["threads"].as_array().map(Vec::len), Some(0), "resolved isn't active: {v}");

    // The player's account deleted on its server: the conversation goes with it.
    let roster = json!({ "full": true, "players": [] });
    assert_eq!(t.call("POST", "/v1/players", Some(&a), Some(roster)).await.0, StatusCode::OK);
    let (_, v) = admin_call(&r, "GET", "/api/support?status=all", &cookie, None).await;
    assert_eq!(v["threads"].as_array().map(Vec::len), Some(0), "{v}");
}

#[tokio::test]
async fn admins_write_first_to_a_player_the_network_knows() {
    let t = start("support-first").await;
    t.c.enable_roadmap();
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let neutron = identity::Identity::generate();
    let ask = json!({ "text": "Hi Neutron, could you send your game's log from the Support page?" });
    // Nobody with that identity: nobody to write to.
    let (status, _) = admin_call(&r, "POST", &format!("/api/support/{}", neutron.global_id()), &cookie, Some(ask.clone())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let roster = json!({ "full": false, "players": [player(1026, "Neutron", Some(&neutron.global_id()))] });
    assert_eq!(t.call("POST", "/v1/players", Some(&a), Some(roster)).await.0, StatusCode::OK);
    t.changes(&a, json!([link(&neutron, "server-a", "Neutron")])).await;
    let (status, v) = admin_call(&r, "POST", &format!("/api/support/{}", neutron.global_id()), &cookie, Some(ask)).await;
    assert_eq!(
        (status, v["name"].as_str(), v["status"].as_str()),
        (StatusCode::OK, Some("Neutron"), Some("waiting")),
        "{v}"
    );
    // The player's launcher sees it, unread, and so does the overlay (through the pulse).
    let time = identity::now();
    let mine = format!(
        "/v1/support/mine?identity={}&time={time}&signature={}",
        neutron.global_id(),
        neutron.sign(&identity::support_read_message("coordinator.test", time))
    );
    let (_, v) = t.call("GET", &mine, None, None).await;
    assert_eq!((v["unread"].as_i64(), v["messages"][0]["admin"].as_str()), (Some(1), Some("admin1")), "{v}");
    let pulse = json!({ "players": { "online": 1 }, "counters": {}, "online": [{ "id": 1026, "name": "Neutron" }] });
    let (_, v) = t.call("POST", "/v1/pulse", Some(&a), Some(pulse)).await;
    assert_eq!(v["support"], json!([{ "player": 1026, "unread": 1 }]), "{v}");
}

/// With its names set (`--name`), a coordinator takes players' signatures made for one of
/// them only: one made for another coordinator, replayed here with that one's name as the
/// Host, reads nothing.
#[tokio::test]
async fn signed_reads_are_for_this_coordinators_names() {
    let t = start("signed-names").await;
    // Its new name and the one older launchers still use (the community network's from 0.4.5).
    let _ = t.c.names.set(vec!["coordinator.test".into(), "old.coordinator.test".into()]);
    let me = identity::Identity::generate();
    let read = |host: &str, signed_for: &str| {
        let time = identity::now();
        let path = format!(
            "/v1/reports/mine?identity={}&time={time}&signature={}",
            me.global_id(),
            me.sign(&identity::reports_message(signed_for, time))
        );
        let req = Request::builder().method("GET").uri(path).header("host", host).body(Body::empty()).unwrap();
        let router = t.router.clone();
        async move { router.oneshot(req).await.unwrap().status() }
    };
    assert_eq!(read("coordinator.test", "coordinator.test").await, StatusCode::OK);
    assert_eq!(read("Coordinator.test:443", "coordinator.test").await, StatusCode::OK, "the same name, another way");
    assert_eq!(read("evil.example", "evil.example").await, StatusCode::FORBIDDEN);
    assert_eq!(
        read("old.coordinator.test", "old.coordinator.test").await,
        StatusCode::OK,
        "an older launcher, by the old name"
    );
    assert_eq!(
        read("coordinator.test", "old.coordinator.test").await,
        StatusCode::FORBIDDEN,
        "signed for one name, sent to the other: replayed"
    );
}

/// Support files: one player's are capped (their message keeps its text), and past the cap in
/// all the oldest go to make room for new ones, not the new ones dropped. An address's files
/// for the day are capped too. Admins delete a conversation (a second factor proved lately).
#[tokio::test]
async fn support_files_are_capped_per_player_and_the_oldest_make_room() {
    let t = start("support-caps").await;
    let r = admin_router(&t);
    t.c.enable_roadmap();
    let sent = |who: &identity::Identity| crate::support::Sent {
        identity: who.global_id(),
        name: "Oni".into(),
        server: String::new(),
        launcher: String::new(),
        time: identity::now(),
        text: "hi".into(),
        files: vec![],
        signature: String::new(),
    };
    let file = |kib: usize| crate::support::File {
        name: "game.log".into(),
        size: 1,
        gzip: vec![7; kib * 1024],
    };
    let caps = (300 * 1024, 200 * 1024);
    let (oni, kiwi) = (identity::Identity::generate(), identity::Identity::generate());
    let now = identity::now();
    // Oni: two of 100 KiB, then a third over their 200 KiB.
    for _ in 0..2 {
        assert!(t.c.add_support_message_within(&sent(&oni), &[file(100)], now, caps).await.unwrap().1);
    }
    let (_, kept) = t.c.add_support_message_within(&sent(&oni), &[file(100)], now, caps).await.unwrap();
    assert!(!kept, "over the player's cap: text only");
    // Kiwi's 150 KiB is past the 300 KiB in all, and Oni's files are recent and open: none
    // go, and Kiwi's message keeps its text only.
    let (_, kept) = t.c.add_support_message_within(&sent(&kiwi), &[file(150)], now, caps).await.unwrap();
    assert!(!kept, "recent files of an open conversation aren't pushed out");
    // Once Oni's conversation is resolved, its oldest file goes to make room.
    assert!(t.c.set_support_status(&oni.global_id(), "resolved").await.unwrap());
    let (_, kept) = t.c.add_support_message_within(&sent(&kiwi), &[file(150)], now, caps).await.unwrap();
    assert!(kept);
    let files: Vec<(String, i64)> = sqlx::query_as("SELECT m.identity, length(f.gzip) FROM support_files f JOIN support_messages m ON m.id = f.message_id ORDER BY f.message_id")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(files, vec![(oni.global_id(), 100 * 1024), (kiwi.global_id(), 150 * 1024)]);

    // An address's files for the day.
    assert!(t.c.support_bytes_allowed("192.0.2.9", crate::support::ADDRESS_FILES_A_DAY - 10, now));
    assert!(!t.c.support_bytes_allowed("192.0.2.9", 11, now));
    assert!(t.c.support_bytes_allowed("192.0.2.9", 11, now + 86_400), "the next day");
    assert!(t.c.support_bytes_allowed("192.0.2.10", 11, now), "another address");

    // Deleting a conversation takes a second factor proved lately, and takes its files.
    let path = format!("/api/support/{}", oni.global_id());
    let stale = admin_cookie(&t, "admin1", 3600).await;
    assert_eq!(admin_call(&r, "DELETE", &path, &stale, None).await.0, StatusCode::FORBIDDEN);
    let fresh = admin_cookie(&t, "admin2", 0).await;
    assert_eq!(admin_call(&r, "DELETE", &path, &fresh, None).await.0, StatusCode::OK);
    assert_eq!(admin_call(&r, "GET", &path, &fresh, None).await.0, StatusCode::NOT_FOUND);
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM support_files").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(left, 1, "Kiwi's file only");
    assert_eq!(admin_call(&r, "DELETE", &path, &fresh, None).await.0, StatusCode::NOT_FOUND);
}

/// A member server can name any identity on an account of its own, but it isn't that player's:
/// it isn't listed beside their conversation, its pulse isn't told of their unread answers,
/// and dropping the account doesn't delete their conversation (before, it was deleted once no
/// account named the identity: here Oni is linked on A, which hasn't sent its roster yet).
#[tokio::test]
async fn a_server_naming_someone_elses_identity_gets_nothing_of_theirs() {
    let t = start("support-claimed").await;
    t.c.enable_roadmap();
    let r = admin_router(&t);
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let oni = identity::Identity::generate();
    t.changes(&a, json!([link(&oni, "server-a", "Oni")])).await;
    // Server B names Oni's identity on an account of its own.
    let claim = json!({ "full": true, "players": [player(7, "Oni-alt", Some(&oni.global_id()))] });
    assert_eq!(t.call("POST", "/v1/players", Some(&b), Some(claim)).await.0, StatusCode::OK);
    let path = format!("/api/support/{}", oni.global_id());
    assert_eq!(admin_call(&r, "POST", &path, &cookie, Some(json!({ "text": "Hi Oni" }))).await.0, StatusCode::OK);
    let (_, v) = admin_call(&r, "GET", &path, &cookie, None).await;
    assert_eq!(v["accounts"], json!([]), "B's account isn't Oni's: {v}");
    let pulse = json!({ "players": { "online": 1 }, "counters": {}, "online": [{ "id": 7, "name": "Oni-alt" }] });
    let (_, v) = t.call("POST", "/v1/pulse", Some(&b), Some(pulse)).await;
    assert_eq!(v["support"], json!([]), "{v}");
    // B drops its account: Oni's conversation stays.
    let empty = json!({ "full": true, "players": [] });
    assert_eq!(t.call("POST", "/v1/players", Some(&b), Some(empty)).await.0, StatusCode::OK);
    assert_eq!(admin_call(&r, "GET", &path, &cookie, None).await.0, StatusCode::OK);
    // A server that had them linked letting their last account go still deletes it.
    let roster = json!({ "full": true, "players": [player(1, "Oni", Some(&oni.global_id()))] });
    assert_eq!(t.call("POST", "/v1/players", Some(&a), Some(roster)).await.0, StatusCode::OK);
    assert_eq!(
        t.call("POST", "/v1/players", Some(&a), Some(json!({ "full": true, "players": [] }))).await.0,
        StatusCode::OK
    );
    assert_eq!(admin_call(&r, "GET", &path, &cookie, None).await.0, StatusCode::NOT_FOUND);
}

/// Codes while signing in: one sign-in under way per admin (a new one ends the last, so a
/// password can't open many to try codes on), and none taken while the account waits after
/// failures, the right one included.
#[tokio::test]
async fn second_factor_codes_wait_with_the_account() {
    let step = totp_step().await;
    let t = start("admin-code-lock").await;
    let r = admin_router_at(&t, [192, 0, 2, 11]);
    let link = t.c.admin_setup_link("tui", false).await.unwrap();
    let token = link.split("#setup=").nth(1).unwrap().to_string();
    let password = "correct horse battery staple";
    let (_, _, enroll) = admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": password }))).await;
    let enroll = enroll.unwrap();
    let (_, v, _) = admin_send(&r, "POST", "/api/me/totp/begin", &enroll, None).await;
    let secret = v["secret"].as_str().unwrap().to_string();
    let (status, ..) = admin_send(&r, "POST", "/api/me/totp/confirm", &enroll, Some(json!({ "code": totp_code(&secret, step - 1) }))).await;
    assert_eq!(status, StatusCode::OK);

    let sign_in = || async {
        admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "tui", "password": password })))
            .await
            .2
            .unwrap()
    };
    let first = sign_in().await;
    let second = sign_in().await;
    let (status, ..) = admin_send(&r, "POST", "/api/login/totp", &first, Some(json!({ "code": "000000" }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the first sign-in ended with the second");
    sqlx::query("UPDATE admins SET locked_until = ? WHERE username = 'tui'")
        .bind(identity::now() + 900)
        .execute(&t.c.pool)
        .await
        .unwrap();
    let (status, ..) = admin_send(&r, "POST", "/api/login/totp", &second, Some(json!({ "code": totp_code(&secret, step) }))).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "the right code, while the account waits");
    let (status, ..) = admin_send(&r, "POST", "/api/login/recovery", &second, Some(json!({ "code": "aaaa-bbbb-cccc" }))).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let locked: i64 = sqlx::query_scalar("SELECT locked_until FROM admins WHERE username = 'tui'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert!(locked > identity::now(), "still waiting");
    sqlx::query("UPDATE admins SET locked_until = 0 WHERE username = 'tui'").execute(&t.c.pool).await.unwrap();
    let (status, v, _) = admin_send(&r, "POST", "/api/login/totp", &second, Some(json!({ "code": totp_code(&secret, step) }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "{v}");
}

/// Wrong codes count for the account from everywhere: new sign-ins (each with its own few
/// tries) don't give someone with the password more guesses, and another address's sign-in
/// doesn't clear them; they fade a day after the last.
#[tokio::test]
async fn wrong_codes_count_for_the_account_across_sign_ins() {
    let step = totp_step().await;
    let t = start("admin-code-count").await;
    let r = admin_router_at(&t, [192, 0, 2, 40]);
    let token = t.c.admin_setup_link("pua", false).await.unwrap().split("#setup=").nth(1).unwrap().to_string();
    let password = "correct horse battery staple";
    let enroll = admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": password })))
        .await
        .2
        .unwrap();
    let secret = admin_send(&r, "POST", "/api/me/totp/begin", &enroll, None).await.1["secret"].as_str().unwrap().to_string();
    let (status, ..) = admin_send(&r, "POST", "/api/me/totp/confirm", &enroll, Some(json!({ "code": totp_code(&secret, step - 1) }))).await;
    assert_eq!(status, StatusCode::OK);
    let sign_in = |r: Router| async move {
        admin_send(&r, "POST", "/api/login", "", Some(json!({ "username": "pua", "password": password })))
            .await
            .2
            .unwrap()
    };
    for wrong in [3, 2] {
        let half = sign_in(r.clone()).await;
        for _ in 0..wrong {
            let (status, ..) = admin_send(&r, "POST", "/api/login/totp", &half, Some(json!({ "code": "000000" }))).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
    }
    let half = sign_in(r.clone()).await;
    let (status, ..) = admin_send(&r, "POST", "/api/login/totp", &half, Some(json!({ "code": totp_code(&secret, step) }))).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "five wrong codes over two sign-ins: the right one waits too");
    let elsewhere = admin_router_at(&t, [192, 0, 2, 41]);
    let half = sign_in(elsewhere.clone()).await;
    let (status, ..) = admin_send(&elsewhere, "POST", "/api/login/totp", &half, Some(json!({ "code": totp_code(&secret, step) }))).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "and from another address");
    // A day after the last, and no longer waiting: counted from one again.
    sqlx::query("UPDATE admins SET code_locked_until = 0, code_failed_at = code_failed_at - 86401 WHERE username = 'pua'")
        .execute(&t.c.pool)
        .await
        .unwrap();
    let (status, ..) = admin_send(&elsewhere, "POST", "/api/login/totp", &half, Some(json!({ "code": "000000" }))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let failures: i64 = sqlx::query_scalar("SELECT code_failures FROM admins WHERE username = 'pua'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(failures, 1);
    let (status, v, _) = admin_send(&elsewhere, "POST", "/api/login/totp", &half, Some(json!({ "code": totp_code(&secret, step) }))).await;
    assert_eq!((status, v["stage"].as_str()), (StatusCode::OK, Some("full")), "{v}");
    let failures: i64 = sqlx::query_scalar("SELECT code_failures FROM admins WHERE username = 'pua'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(failures, 0, "the last wrong code came from here: the admin's own slip");
}

/// Passkey challenges for nobody signed in are capped; a signed-in admin's still come.
#[tokio::test]
async fn open_passkey_challenges_are_capped() {
    let t = start("admin-challenge-cap").await;
    let r = admin_router_at(&t, [192, 0, 2, 42]);
    assert_eq!(admin_send(&r, "POST", "/api/login/passkey/begin", "", None).await.0, StatusCode::OK);
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
         INSERT INTO webauthn_challenges (id, admin_id, kind, challenge, expires_at) SELECT 'cap' || i, NULL, 'login', 'x', ? FROM n",
    )
    .bind(identity::now() + 300)
    .execute(&t.c.pool)
    .await
    .unwrap();
    assert_eq!(admin_send(&r, "POST", "/api/login/passkey/begin", "", None).await.0, StatusCode::SERVICE_UNAVAILABLE);
    let cookie = admin_cookie(&t, "kiwi", 0).await;
    assert_eq!(admin_send(&r, "POST", "/api/login/passkey/begin", &cookie, None).await.0, StatusCode::OK);
}

/// A weak password at a setup link leaves the link usable, but no longer than it was.
#[tokio::test]
async fn a_setup_link_keeps_its_expiry_through_weak_passwords() {
    let t = start("setup-expiry").await;
    let r = admin_router_at(&t, [192, 0, 2, 12]);
    let link = t.c.admin_setup_link("weka", false).await.unwrap();
    let token = link.split("#setup=").nth(1).unwrap().to_string();
    let soon = identity::now() + 60;
    sqlx::query("UPDATE setup_tokens SET expires_at = ?").bind(soon).execute(&t.c.pool).await.unwrap();
    let (status, ..) = admin_send(&r, "POST", "/api/setup", "", Some(json!({ "token": token, "password": "weka" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let expires: i64 = sqlx::query_scalar("SELECT expires_at FROM setup_tokens").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(expires, soon);
}

/// A listing can't top the directory with a made-up count.
#[tokio::test]
async fn listings_keep_to_a_believable_count() {
    let t = start("listing-bounds").await;
    let a = t.join("server-a").await;
    let (status, _) = t
        .call(
            "POST",
            "/v1/heartbeat",
            Some(&a),
            Some(json!({ "name": "Server A", "host": "server-a", "names": ["server-a"], "players_online": u32::MAX, "players_total": u32::MAX })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, v) = t.call("GET", "/v1/servers", None, None).await;
    let a_listed = v["servers"].as_array().unwrap().iter().find(|s| s["name"] == "Server A").cloned().unwrap();
    assert_eq!(a_listed["players_online"], json!(MAX_LISTED_PLAYERS));
}

/// What a server says is being played is listed with it, cut to what a listing may say.
#[tokio::test]
async fn listings_say_what_is_being_played() {
    let t = start("listing-playing").await;
    let a = t.join("server-a").await;
    let matches: Vec<Value> = (0..40).map(|_| json!({ "game_mode": 8, "kind": "<i>", "map": 1, "players": 999, "seats": 999 })).collect();
    let playing = json!({ "matches": matches, "private_matches": 1_000_000, "lobby_players": 3, "names": ["Kiwi"] });
    let (status, _) = t
        .call(
            "POST",
            "/v1/heartbeat",
            Some(&a),
            Some(json!({ "name": "Server A", "host": "server-a", "names": ["server-a"], "players_online": 20, "players_total": 50, "playing": playing })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, v) = t.call("GET", "/v1/servers", None, None).await;
    let listed = v["servers"].as_array().unwrap().iter().find(|s| s["name"] == "Server A").cloned().unwrap();
    let playing = &listed["playing"];
    assert_eq!(playing["matches"].as_array().unwrap().len(), 12);
    assert_eq!(playing["matches"][0], json!({ "game_mode": 8, "kind": "", "map": 1, "players": 16, "seats": 16 }));
    assert_eq!(playing["private_matches"], 20, "not past the players online");
    assert_eq!(playing["lobby_players"], 3);
    assert!(playing.get("names").is_none(), "nothing else is kept");
}

/// Waits until every server's host check is of `target`; their results by id.
async fn checked(t: &Test, target: &str) -> HashMap<String, Value> {
    let mut checks = HashMap::new();
    for _ in 0..300 {
        let o = t.c.admin_overview().await.unwrap();
        checks = o["servers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["id"].as_str().unwrap().to_string(), s["host_check"].clone()))
            .collect();
        if checks.values().all(|c| c["target"] == target) {
            return checks;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the checks of {target} didn't finish: {checks:?}");
}

/// A game server's `/api/info` on loopback, saying it's `id`; its port.
async fn info_server(id: &'static str) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route(
        "/api/info",
        get(move || async move { axum::Json(json!({ "name": "5th Echelon", "version": "1.0.0", "id": id })) }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await });
    port
}

#[tokio::test]
async fn a_server_is_listed_only_where_it_answers_as_itself() {
    let t = start("host-check").await;
    t.c.check_hosts();
    // The test's servers are on loopback.
    t.c.check_private_hosts();
    let (honest, liar) = (t.join("honest").await, t.join("liar").await);
    // Its config server (port 80 on a real one); the listed API port is the launcher's gRPC.
    let port = info_server("honest").await;
    t.c.host_check_http_port.store(port, std::sync::atomic::Ordering::Relaxed);
    let beat = |name: &str, host: &str| json!({ "name": name, "host": host, "listed": true, "ports": { "api": 50051, "login": 21126 } });
    let listed = || async {
        let (_, v) = t.call("GET", "/v1/servers", None, None).await;
        let mut ids: Vec<String> = v["servers"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect();
        ids.sort();
        ids
    };
    // Both say they're at the honest server's address.
    t.call("POST", "/v1/heartbeat", Some(&honest), Some(beat("Honest", "127.0.0.1"))).await;
    t.call("POST", "/v1/heartbeat", Some(&liar), Some(beat("Honest (official)", "127.0.0.1"))).await;
    checked(&t, "127.0.0.1 -").await;
    assert_eq!(listed().await, ["honest"], "the liar's listing names another server's address");
    // The liar hears that, on its next heartbeat.
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&liar), Some(beat("Honest (official)", "127.0.0.1"))).await;
    assert!(v["warnings"].to_string().contains("not in the directory"), "{v}");
    // Moving to an address nobody answers at: out of the directory until checked there.
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&honest), Some(beat("Honest", "127.0.0.2"))).await;
    assert!(v.get("warnings").is_none(), "{v}");
    assert!(listed().await.is_empty(), "not checked at the new address yet");
    // The admin UI says what the check found.
    let mut found = Value::Null;
    for _ in 0..50 {
        found = t.c.admin_overview().await.unwrap()["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "liar")
            .unwrap()["host_check"]
            .clone();
        if !found.is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(found["ok"], false, "{found}");
    assert!(found["why"].as_str().unwrap().contains("\"honest\""), "{found}");
    // The liar hears only that it failed, not what answered there.
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&liar), Some(beat("Honest (official)", "127.0.0.1"))).await;
    assert!(!v["warnings"].to_string().contains("honest\\\""), "{v}");
}

#[tokio::test]
async fn a_host_on_this_machine_or_its_network_isnt_asked() {
    let t = start("host-check-private").await;
    t.c.check_hosts();
    let secret = t.join("local").await;
    let port = info_server("local").await;
    t.c.host_check_http_port.store(port, std::sync::atomic::Ordering::Relaxed);
    t.call(
        "POST",
        "/v1/heartbeat",
        Some(&secret),
        Some(json!({ "name": "Local", "host": "127.0.0.1", "listed": true, "ports": { "api": 50051, "login": 21126 } })),
    )
    .await;
    let mut found = Value::Null;
    for _ in 0..50 {
        found = t.c.admin_overview().await.unwrap()["servers"][0]["host_check"].clone();
        if found["target"].as_str().is_some_and(|t| t.starts_with("127.0.0.1")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(found["ok"], false, "{found}");
    assert!(found["why"].as_str().unwrap().contains("not a public address"), "{found}");
    let (_, v) = t.call("GET", "/v1/servers", None, None).await;
    assert!(v["servers"].as_array().unwrap().is_empty());
}

/// Heartbeat answers say which client builds servers take: nothing judged until a signed
/// release is recorded; then its client files' SHA-256, the mode (report until an admin
/// chooses) and the identities allowed other builds, all set from the admin UI.
#[tokio::test]
async fn heartbeats_carry_the_client_builds_servers_take() {
    let t = start("client-builds").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let beat = || async {
        let (status, v) = t
            .call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })))
            .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        v["clients"].clone()
    };
    assert_eq!(beat().await["mode"], "off", "no release recorded");
    let launcher = "a".repeat(64);
    let sums = format!(
        "{launcher}  launcher.exe\n{}  uplay_r1_loader.dll\n{}  dedicated_server-linux-x86_64\n",
        "b".repeat(64),
        "c".repeat(64)
    );
    t.c.note_client_builds("0.4.5", &sums).await.unwrap();
    let rules = beat().await;
    assert_eq!(rules["mode"], "report");
    assert_eq!(rules["builds"].as_array().unwrap().len(), 2, "the server's file isn't a client's: {rules}");
    assert!(rules["builds"].as_array().unwrap().contains(&json!(launcher)));

    let cookie = admin_cookie(&t, "admin1", 10).await;
    let (status, v) = admin_call(&r, "PUT", "/api/clients", &cookie, Some(json!({ "mode": "sometimes" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    let (status, v) = admin_call(&r, "PUT", "/api/clients", &cookie, Some(json!({ "mode": "enforce" }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let dev = identity::Identity::generate().global_id();
    let (status, v) = admin_call(&r, "POST", "/api/clients/allowed", &cookie, Some(json!({ "identity": "not-one" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    let (status, v) = admin_call(&r, "POST", "/api/clients/allowed", &cookie, Some(json!({ "identity": dev, "note": "mouse fix" }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let rules = beat().await;
    assert_eq!(rules["mode"], "enforce");
    assert_eq!(rules["allowed"], json!([dev]));
    let (status, v) = admin_call(&r, "GET", "/api/clients", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["allowed"][0]["note"], "mouse fix");
    let (status, _) = admin_call(&r, "DELETE", &format!("/api/clients/allowed/{dev}"), &cookie, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(beat().await["allowed"], json!([]));
}

/// A message typed in the game (its overlay) says so to every server reading it, kept with it;
/// one from a server that doesn't say (an older one) is the launcher's.
#[tokio::test]
async fn chat_keeps_whether_a_message_came_from_the_game() {
    let t = start("chat-from-game").await;
    let a = t.join("server-a").await;
    let kiwi = identity::Identity::generate();
    t.changes(&a, json!([link(&kiwi, "server-a", "Kiwi")])).await;
    t.c.enable_chat();
    t.c.chat_from_unverified();
    let from = t.call("GET", "/v1/chat/wait?after=-1", Some(&a), None).await.1["last"].as_i64().unwrap();
    let lobby = |text: &str| json!({ "room": "lobby", "from": kiwi.global_id(), "session": 5, "text": text });
    let mut typed = lobby("ready");
    typed["from_game"] = true.into();
    let (status, v) = t.call("POST", "/v1/chat/send", Some(&a), Some(typed)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["message"]["from_game"], true, "as sent");
    let (_, v) = t.call("POST", "/v1/chat/send", Some(&a), Some(lobby("start it"))).await;
    assert_eq!(v["message"]["from_game"], false, "none said: the launcher");
    let v = t.call("GET", &format!("/v1/chat/wait?after={from}"), Some(&a), None).await.1;
    let read: Vec<(String, bool)> = v["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["body"].as_str().unwrap().to_string(), m["from_game"].as_bool().unwrap()))
        .collect();
    assert_eq!(read, [("ready".to_string(), true), ("start it".to_string(), false)], "kept with each");
}

/// Chat (docs/chat.md): only with `--chat`, only from servers running the signed release, a
/// server only for its own players; Global to every server, a direct message only to the two
/// friends' servers, a lobby only to its own server; links refused, slurs masked, a pace kept;
/// a conversation read only by its two; unread counts, reports and deletes.
#[tokio::test]
async fn chat_goes_only_where_it_should() {
    let t = start("chat").await;
    let (a, b, c) = (t.join("server-a").await, t.join("server-b").await, t.join("server-c").await);
    let (kiwi, tank, stranger) = (identity::Identity::generate(), identity::Identity::generate(), identity::Identity::generate());
    let r = t
        .changes(
            &a,
            json!([link(&kiwi, "server-a", "Kiwi"), link(&tank, "server-a", "Tank"), { "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": true }]),
        )
        .await;
    assert!(r.iter().all(|r| r.get("error").is_none()), "{r:?}");
    t.changes(&b, json!([link(&tank, "server-b", "Tank"), link(&stranger, "server-b", "Stranger")])).await;
    let send = |secret: &str, body: Value| {
        let secret = secret.to_string();
        let t = &t;
        async move { t.call("POST", "/v1/chat/send", Some(&secret), Some(body)).await }
    };
    let global = |who: &identity::Identity, text: &str| json!({ "room": "global", "from": who.global_id(), "text": text });

    // Off without --chat; then only for servers running the signed release.
    assert_eq!(send(&a, global(&kiwi, "hi")).await.0, StatusCode::NOT_FOUND);
    t.c.enable_chat();
    assert_eq!(send(&a, global(&kiwi, "hi")).await.0, StatusCode::FORBIDDEN, "not checked against the release");
    t.c.chat_from_unverified();

    // Where each server starts reading.
    let start = |secret: &str| {
        let secret = secret.to_string();
        let t = &t;
        async move { t.call("GET", "/v1/chat/wait?after=-1", Some(&secret), None).await.1["last"].as_i64().unwrap() }
    };
    let (from_b, from_c) = (start(&b).await, start(&c).await);

    // Global: as the player linked there, by that name; a server can't post for another's.
    let (status, v) = send(&a, global(&kiwi, "anyone up for co-op?")).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        (v["message"]["from_name"].as_str(), v["message"]["body"].as_str()),
        (Some("Kiwi"), Some("anyone up for co-op?"))
    );
    assert_eq!(send(&a, global(&stranger, "hello")).await.0, StatusCode::FORBIDDEN, "not server-a's player");

    // Direct: friends only; to the two players' servers.
    let direct = |from: &identity::Identity, to: &identity::Identity, text: &str| json!({ "room": "direct", "from": from.global_id(), "to": to.global_id(), "text": text });
    let (_, v) = send(&a, direct(&kiwi, &tank, "ready?")).await;
    assert!(v["message"]["id"].is_i64(), "{v}");
    let (_, v) = send(&b, direct(&stranger, &tank, "hey")).await;
    assert_eq!(v["refused"], "not_friends", "{v}");
    // Lobby: its own server's only.
    send(&a, json!({ "room": "lobby", "from": kiwi.global_id(), "session": 5, "text": "in the lobby" })).await;

    let read = |secret: &str, after: i64| {
        let secret = secret.to_string();
        let t = &t;
        async move {
            let v = t.call("GET", &format!("/v1/chat/wait?after={after}"), Some(&secret), None).await.1;
            v["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["body"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        read(&b, from_b).await,
        ["anyone up for co-op?", "ready?"],
        "Global and the direct message to Tank, not server-a's lobby"
    );
    assert_eq!(read(&c, from_c).await, ["anyone up for co-op?"], "nobody of server-c's in the direct message");

    // A conversation is read only by its two (and their servers).
    let conv = crate::chat::direct_conv(&kiwi.global_id(), &tank.global_id());
    let history = |secret: &str, who: &identity::Identity| {
        let (secret, path) = (secret.to_string(), format!("/v1/chat/history?for={}&conv={}", who.global_id(), urlencode(&conv)));
        let t = &t;
        async move { t.call("GET", &path, Some(&secret), None).await }
    };
    assert_eq!(history(&b, &tank).await.1["messages"][0]["body"], "ready?");
    assert_eq!(history(&b, &stranger).await.0, StatusCode::FORBIDDEN, "not theirs");
    assert_eq!(history(&c, &tank).await.0, StatusCode::FORBIDDEN, "not server-c's player");

    // Rules: a link is refused (and kept for the admins), a slur masked; the pace.
    let (_, v) = send(&a, global(&kiwi, "free skins at example.com")).await;
    assert_eq!(v["refused"], "link", "{v}");
    let refused: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_refused").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(refused, 1);
    let slur: String = "regg1n".chars().rev().collect();
    let (_, v) = send(&a, global(&kiwi, &format!("you {slur}"))).await;
    assert_eq!(v["message"]["body"], "you ***");
    let mut slowed = false;
    for i in 0..8 {
        if send(&a, global(&kiwi, &format!("spam {i}"))).await.1["refused"] == "slow" {
            slowed = true;
            break;
        }
    }
    assert!(slowed, "five in ten seconds at most");

    // Unread counts, read, report, delete.
    let convs = t.call("GET", &format!("/v1/chat/conversations?for={}", tank.global_id()), Some(&b), None).await.1;
    assert_eq!(
        (convs["conversations"][0]["with_name"].as_str(), convs["conversations"][0]["unread"].as_i64()),
        (Some("Kiwi"), Some(1))
    );
    let last = convs["conversations"][0]["last"].as_i64().unwrap();
    t.call("POST", "/v1/chat/read", Some(&b), Some(json!({ "for": tank.global_id(), "conv": conv, "up_to": last })))
        .await;
    let convs = t.call("GET", &format!("/v1/chat/conversations?for={}", tank.global_id()), Some(&b), None).await.1;
    assert_eq!(convs["conversations"][0]["unread"], 0);
    assert_eq!(
        t.call("POST", "/v1/chat/report", Some(&b), Some(json!({ "for": tank.global_id(), "id": last, "why": "rude" })))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        t.call("POST", "/v1/chat/delete", Some(&b), Some(json!({ "for": tank.global_id(), "id": last }))).await.0,
        StatusCode::NOT_FOUND,
        "not Tank's message to delete"
    );
    assert_eq!(
        t.call("POST", "/v1/chat/delete", Some(&a), Some(json!({ "for": kiwi.global_id(), "id": last }))).await.0,
        StatusCode::OK
    );
    assert!(history(&b, &tank).await.1["messages"].as_array().unwrap().is_empty(), "deleted");
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// A server waiting for messages gets one as soon as it's sent, not after the wait runs out.
#[tokio::test]
async fn a_waiting_server_gets_a_message_at_once() {
    let t = start("chat-wait").await;
    t.c.enable_chat();
    t.c.chat_from_unverified();
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let kiwi = identity::Identity::generate();
    t.changes(&a, json!([link(&kiwi, "server-a", "Kiwi")])).await;
    let from = t.call("GET", "/v1/chat/wait?after=-1", Some(&b), None).await.1["last"].as_i64().unwrap();
    let started = std::time::Instant::now();
    let waiting = {
        let router = t.router.clone();
        let b = b.clone();
        tokio::spawn(async move {
            let req = Request::builder()
                .uri(format!("/v1/chat/wait?after={from}"))
                .header("authorization", format!("Bearer {b}"))
                .header("host", "coordinator.test")
                .body(Body::empty())
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    t.call(
        "POST",
        "/v1/chat/send",
        Some(&a),
        Some(json!({ "room": "global", "from": kiwi.global_id(), "text": "now" })),
    )
    .await;
    let v = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("the wait didn't end when a message came")
        .unwrap();
    assert_eq!(v["messages"][0]["body"], "now");
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// A server holds a few chat waits open at most (its relay holds one): past that it's refused,
/// so it can't take the coordinator's connections from the rest. Other servers aren't held up.
#[tokio::test]
async fn a_server_holds_a_few_chat_waits_at_most() {
    let t = start("chat-waits").await;
    t.c.enable_chat();
    t.c.chat_from_unverified();
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let kiwi = identity::Identity::generate();
    t.changes(&a, json!([link(&kiwi, "server-a", "Kiwi")])).await;
    let from = t.call("GET", "/v1/chat/wait?after=-1", Some(&b), None).await.1["last"].as_i64().unwrap();
    t.call(
        "POST",
        "/v1/chat/send",
        Some(&a),
        Some(json!({ "room": "global", "from": kiwi.global_id(), "text": "hello" })),
    )
    .await;
    let held: Vec<_> = (0..chat::MAX_WAITS_PER_SERVER).map(|_| t.c.chat.wait_slot("server-b").unwrap()).collect();
    let path = format!("/v1/chat/wait?after={from}");
    assert_eq!(t.call("GET", &path, Some(&b), None).await.0, StatusCode::TOO_MANY_REQUESTS);
    let (status, v) = t.call("GET", &path, Some(&a), None).await;
    assert_eq!((status, v["messages"][0]["body"].as_str()), (StatusCode::OK, Some("hello")), "another server");
    drop(held);
    let (status, v) = t.call("GET", &path, Some(&b), None).await;
    assert_eq!((status, v["messages"][0]["body"].as_str()), (StatusCode::OK, Some("hello")), "{v}");
}

/// Chat shows senders by name, so only under their own: a player whose account elsewhere has
/// another player's name can't post as them. And an identity's chat goes once it has no links.
#[tokio::test]
async fn chat_names_are_their_own_and_go_with_the_links() {
    let t = start("chat-names").await;
    t.c.enable_chat();
    t.c.chat_from_unverified();
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let (kiwi, imposter) = (identity::Identity::generate(), identity::Identity::generate());
    t.changes(&a, json!([link(&kiwi, "server-a", "Kiwi")])).await;
    // On server-b, an account also called Kiwi (the link notes the conflict).
    let r = t.changes(&b, json!([link(&imposter, "server-b", "Kiwi")])).await;
    assert_eq!(r[0]["conflict"], true, "{r:?}");
    let send = |secret: &str, who: &identity::Identity, text: &str| {
        let (secret, body) = (secret.to_string(), json!({ "room": "global", "from": who.global_id(), "text": text }));
        let t = &t;
        async move { t.call("POST", "/v1/chat/send", Some(&secret), Some(body)).await.1 }
    };
    assert_eq!(send(&b, &imposter, "hello").await["refused"], "name_conflict");
    assert_eq!(send(&a, &kiwi, "hello").await["message"]["from_name"], "Kiwi");

    // A message of Kiwi's reported by another player, and one not.
    let watcher = identity::Identity::generate();
    t.changes(&b, json!([link(&watcher, "server-b", "Watcher")])).await;
    let reported = send(&a, &kiwi, "something abusive").await["message"]["id"].as_i64().unwrap();
    t.call(
        "POST",
        "/v1/chat/report",
        Some(&b),
        Some(json!({ "for": watcher.global_id(), "id": reported, "why": "abuse" })),
    )
    .await;

    // Kiwi unlinks everywhere: their chat goes with the next hourly rollup, but not what's
    // reported and waiting for the admins (no wiping the evidence by unlinking).
    t.changes(&a, json!([{ "op": "unlink", "global_id": kiwi.global_id() }])).await;
    t.c.prune_chat().await.unwrap();
    let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM chat_messages").fetch_all(&t.c.pool).await.unwrap();
    assert_eq!(left, [reported]);
    // But not for ever: a report holds it 90 days at most.
    sqlx::query("UPDATE chat_reports SET at = at - 91 * 86400").execute(&t.c.pool).await.unwrap();
    t.c.prune_chat().await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_messages").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(left, 0);
}

/// The Moderation page: a report shows the message and what came before it; deleting it sends a
/// deletion after it (and wants a second factor proved lately); mutes; the rules' settings,
/// which reach names and messages at once; names that fail them listed.
#[tokio::test]
async fn admins_moderate_chat_and_names() {
    let t = start("moderation").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let (kiwi, tank) = (identity::Identity::generate(), identity::Identity::generate());
    t.changes(
        &a,
        json!([link(&kiwi, "server-a", "Kiwi"), link(&tank, "server-a", "Tank"), { "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": true }]),
    )
    .await;
    t.call(
        "POST",
        "/v1/players",
        Some(&a),
        Some(json!({ "full": true, "players": [player(1, "Kiwi", Some(&kiwi.global_id())), player(2, "Tank", Some(&tank.global_id())), player(3, "Pineapple", None)] })),
    )
    .await;
    t.c.enable_chat();
    t.c.chat_from_unverified();
    let send = |who: &identity::Identity, text: &str| {
        let (a, body) = (a.clone(), json!({ "room": "global", "from": who.global_id(), "text": text }));
        let t = &t;
        async move { t.call("POST", "/v1/chat/send", Some(&a), Some(body)).await.1 }
    };
    let start = t.call("GET", "/v1/chat/wait?after=-1", Some(&a), None).await.1["last"].as_i64().unwrap();
    send(&kiwi, "evening all").await;
    let bad = send(&kiwi, "something nasty").await["message"]["id"].as_i64().unwrap();
    let (status, _) = t
        .call("POST", "/v1/chat/report", Some(&a), Some(json!({ "for": tank.global_id(), "id": bad, "why": "rude" })))
        .await;
    assert_eq!(status, StatusCode::OK);

    let stale = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/moderation", &stale, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let report = &v["reports"][0];
    assert_eq!(report["message"]["body"], "something nasty");
    assert_eq!(report["reports"][0]["name"], "Tank");
    assert_eq!(report["reports"][0]["why"], "rude");
    assert_eq!(report["before"][0]["body"], "evening all");
    assert_eq!(report["sender"]["accounts"][0]["id"], 1, "the sender's accounts, for a ban");
    assert_eq!(t.c.admin_overview().await.unwrap()["chat_reports"], 1, "the rail's badge");

    // Deleting wants a second factor proved lately; then a deletion follows the message.
    let (status, _) = admin_call(&r, "POST", &format!("/api/moderation/reports/{bad}"), &stale, Some(json!({ "action": "delete" }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let fresh = admin_cookie(&t, "admin2", 0).await;
    let (status, v) = admin_call(
        &r,
        "POST",
        &format!("/api/moderation/reports/{bad}"),
        &fresh,
        Some(json!({ "action": "delete", "note": "rude" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let v = t.call("GET", &format!("/v1/chat/wait?after={start}"), Some(&a), None).await.1;
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "evening all, and the deletion (the deleted message is gone): {v}");
    assert_eq!((messages[1]["deletes"].as_i64(), messages[1]["body"].as_str()), (Some(bad), Some("")));
    let path = format!("/v1/chat/history?for={}&conv=global", tank.global_id());
    let v = t.call("GET", &path, Some(&a), None).await.1;
    assert_eq!(v["messages"].as_array().unwrap().len(), 1, "history shows neither: {v}");
    assert_eq!(t.c.admin_overview().await.unwrap()["chat_reports"], 0);
    let (status, _) = admin_call(&r, "POST", &format!("/api/moderation/reports/{bad}"), &fresh, Some(json!({ "action": "dismiss" }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "dealt with already");

    // A mute, then lifted.
    let mute = json!({ "identity": kiwi.global_id(), "room": "global", "hours": 1, "reason": "cool off" });
    assert_eq!(admin_call(&r, "POST", "/api/moderation/mutes", &stale, Some(mute.clone())).await.0, StatusCode::FORBIDDEN);
    assert_eq!(admin_call(&r, "POST", "/api/moderation/mutes", &fresh, Some(mute)).await.0, StatusCode::OK);
    assert_eq!(send(&kiwi, "am I muted?").await["refused"], "muted");
    let (_, v) = admin_call(&r, "GET", "/api/moderation", &stale, None).await;
    assert_eq!((v["mutes"][0]["name"].as_str(), v["mutes"][0]["room"].as_str()), (Some("Kiwi"), Some("global")));
    // For good, then another admin's hour: still for good.
    let for_good = json!({ "identity": kiwi.global_id(), "room": "global", "hours": null, "reason": "for good" });
    assert_eq!(admin_call(&r, "POST", "/api/moderation/mutes", &fresh, Some(for_good)).await.0, StatusCode::OK);
    let hour = json!({ "identity": kiwi.global_id(), "room": "global", "hours": 1, "reason": "an hour" });
    assert_eq!(admin_call(&r, "POST", "/api/moderation/mutes", &fresh, Some(hour)).await.0, StatusCode::OK);
    let until: Option<i64> = sqlx::query_scalar("SELECT until FROM chat_mutes WHERE room = 'global'").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(until, None, "a mute for good isn't shortened");
    let unmute = format!("/api/moderation/mutes/{}/global", kiwi.global_id());
    assert_eq!(admin_call(&r, "DELETE", &unmute, &stale, None).await.0, StatusCode::OK);
    assert!(send(&kiwi, "back again").await["message"].is_object());

    // The network's own words: masked in chat, refused in new names, and names listed.
    let settings = json!({ "allow": [], "extra": ["Pineapple", "pineapple "], "discord_invites": true });
    let (status, v) = admin_call(&r, "PUT", "/api/moderation/settings", &fresh, Some(settings)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["settings"]["extra"], json!(["pineapple"]), "lower case, once");
    assert_eq!(v["names"][0]["name"], "Pineapple", "{v}");
    assert_eq!(send(&tank, "who likes pineapple").await["message"]["body"], "who likes ***");
    let (_, pulse) = t
        .call("POST", "/v1/pulse", Some(&a), Some(json!({ "players": { "online": 0 }, "matches": 0, "counters": {} })))
        .await;
    assert_eq!(pulse["rules"]["extra"], json!(["pineapple"]), "{pulse}");
    assert_eq!(pulse["chat"], true);
    // Cleared again by the allow list.
    let settings = json!({ "allow": ["pineapple"], "extra": ["pineapple"], "discord_invites": false });
    let (_, v) = admin_call(&r, "PUT", "/api/moderation/settings", &fresh, Some(settings)).await;
    assert!(v["names"].as_array().unwrap().is_empty(), "{v}");
    let events: Vec<String> = sqlx::query_scalar("SELECT event FROM audit ORDER BY id").fetch_all(&t.c.pool).await.unwrap();
    for e in ["chat: report deleted", "chat: muted", "chat: unmuted", "moderation: rules changed"] {
        assert!(events.iter().any(|x| x == e), "{e} in {events:?}");
    }
}

/// The Moderation page's transcript: every room, newest first, a player's sent and received
/// with their conversations, one conversation, text, pages; deleted messages shown, marked; reading
/// a player's or a direct conversation goes to the audit log.
#[tokio::test]
async fn admins_read_the_whole_chat() {
    let t = start("transcript").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let (kiwi, tank, moa) = (identity::Identity::generate(), identity::Identity::generate(), identity::Identity::generate());
    t.changes(
        &a,
        json!([link(&kiwi, "server-a", "Kiwi"), link(&tank, "server-a", "Tank"), link(&moa, "server-a", "Moa"),
               { "op": "friends", "a": kiwi.global_id(), "b": tank.global_id(), "friends": true }]),
    )
    .await;
    t.c.enable_chat();
    t.c.chat_from_unverified();
    let send = |body: Value| {
        let a = a.clone();
        let t = &t;
        async move { t.call("POST", "/v1/chat/send", Some(&a), Some(body)).await.1 }
    };
    send(json!({ "room": "global", "from": moa.global_id(), "text": "hello from moa" })).await;
    send(json!({ "room": "global", "from": kiwi.global_id(), "text": "evening all" })).await;
    send(json!({ "room": "direct", "from": kiwi.global_id(), "to": tank.global_id(), "text": "psst tank" })).await;
    let gone = send(json!({ "room": "direct", "from": tank.global_id(), "to": kiwi.global_id(), "text": "oops 100%" })).await["message"]["id"]
        .as_i64()
        .unwrap();
    t.call("POST", "/v1/chat/delete", Some(&a), Some(json!({ "for": tank.global_id(), "id": gone }))).await;

    let admin = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/moderation/chat", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let bodies: Vec<&str> = v["messages"].as_array().unwrap().iter().map(|m| m["body"].as_str().unwrap()).collect();
    assert_eq!(bodies, ["oops 100%", "psst tank", "evening all", "hello from moa"], "newest first, the deleted one too");
    assert!(v["messages"][0]["deleted_at"].is_i64(), "marked deleted: {v}");
    assert_eq!(v["messages"][0]["deleted_by"], "sender");
    assert_eq!(v["messages"][1]["to_name"], "Tank");
    assert_eq!(v["more"], false);

    // A player: what they sent and were sent, and their conversations.
    let (_, v) = admin_call(&r, "GET", &format!("/api/moderation/chat?player={}", tank.global_id()), &admin, None).await;
    let bodies: Vec<&str> = v["messages"].as_array().unwrap().iter().map(|m| m["body"].as_str().unwrap()).collect();
    assert_eq!(bodies, ["oops 100%", "psst tank"]);
    assert_eq!(v["player"]["name"], "Tank");
    assert_eq!(v["conversations"][0]["room"], "direct");
    assert_eq!(v["conversations"][0]["with_name"], "Kiwi", "{v}");
    assert_eq!(v["conversations"][0]["count"], 2);
    // One conversation, a room, text (% is literal), and pages.
    let conv = v["conversations"][0]["conv"].as_str().unwrap().to_owned();
    let (_, v) = admin_call(&r, "GET", &format!("/api/moderation/chat?conv={}", conv.replace('|', "%7C")), &admin, None).await;
    assert_eq!(v["messages"].as_array().unwrap().len(), 2, "{v}");
    let (_, v) = admin_call(&r, "GET", "/api/moderation/chat?room=global", &admin, None).await;
    assert_eq!(v["messages"].as_array().unwrap().len(), 2);
    let (_, v) = admin_call(&r, "GET", "/api/moderation/chat?q=100%25", &admin, None).await;
    assert_eq!(v["messages"][0]["body"], "oops 100%");
    assert_eq!(v["messages"].as_array().unwrap().len(), 1);
    let (_, v) = admin_call(&r, "GET", "/api/moderation/chat?q=moa", &admin, None).await;
    assert_eq!(v["messages"].as_array().unwrap().len(), 1, "by sender's name or text: {v}");
    let newest_global = sqlx::query_scalar::<_, i64>("SELECT MAX(id) FROM chat_messages WHERE room = 'global'")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    let (_, v) = admin_call(&r, "GET", &format!("/api/moderation/chat?room=global&before={newest_global}"), &admin, None).await;
    assert_eq!(v["messages"][0]["body"], "hello from moa");
    assert_eq!(admin_call(&r, "GET", "/api/moderation/chat?room=party", &admin, None).await.0, StatusCode::BAD_REQUEST);

    let reads: Vec<String> = sqlx::query_scalar("SELECT detail FROM audit WHERE event = 'chat: transcript read' ORDER BY id")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(reads, [format!("player {}", tank.global_id()), format!("conversation {conv}")]);
}

/// A match recording comes here only once an admin asked its server for it, from that server,
/// and only when it reads as a recording; the pulse carries the ask with the recording's id.
#[tokio::test]
async fn a_recording_is_taken_only_when_asked_for() {
    let t = start("recordings").await;
    let _ = t.c.data_dir.set(t.dir.clone());
    let (a, b) = (t.join("server-a").await, t.join("server-b").await);
    let now = identity::now();
    let id = "0123456789abcdef";
    let events = json!({ "events": [{ "id": 1, "at": now - 60, "last_at": now - 60, "player": 11, "name": "Viper", "kind": "recording",
        "detail": { "id": id, "map": "ADV_01", "seconds": 612, "characters": 8, "named": 8, "shots": 120, "kills": 9 }, "count": 1 }] });
    assert_eq!(t.call("POST", "/v1/events", Some(&a), Some(events)).await.0, StatusCode::OK);
    assert!(t.c.recording_known("server-a", 11, id).await.unwrap());
    assert!(!t.c.recording_known("server-a", 12, id).await.unwrap(), "another player's");
    let post = |secret: &str, id: &str, body: Vec<u8>| {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/v1/recordings/{id}"))
            .header("content-type", "application/octet-stream")
            .header("host", "coordinator.test")
            .header("authorization", format!("Bearer {secret}"))
            .body(Body::from(body))
            .unwrap();
        let router = t.router.clone();
        async move { router.oneshot(req).await.unwrap().status() }
    };
    let recording = {
        let mut w = replay::Writer::new(
            Vec::new(),
            &replay::Header {
                map: "ADV_01".into(),
                ..Default::default()
            },
        )
        .unwrap();
        w.write(&replay::Record::Pawn {
            t: 0,
            id: 1,
            class: "EMPSpy".into(),
            name: "Viper".into(),
            team: 0,
        })
        .unwrap();
        w.finish().unwrap()
    };
    assert_eq!(post(&a, id, recording.clone()).await, StatusCode::NOT_FOUND, "nobody asked");
    let action = t.c.ask_for_recording("server-a", 11, id, "admin1").await.unwrap();
    let sent = t.c.pending_actions("server-a").await.unwrap();
    assert_eq!(
        (sent[0]["id"].as_i64(), sent[0]["kind"].as_str(), sent[0]["recording"].as_str()),
        (Some(action), Some("send_recording"), Some(id))
    );
    assert_eq!(post(&b, id, recording.clone()).await, StatusCode::NOT_FOUND, "another server's");
    assert_eq!(post(&a, id, b"not one".to_vec()).await, StatusCode::BAD_REQUEST);
    assert_eq!(post(&a, "../../etc", recording.clone()).await, StatusCode::NOT_FOUND);
    assert_eq!(post(&a, id, recording.clone()).await, StatusCode::OK);
    let kept = t.c.recording_path("server-a", id).unwrap();
    assert_eq!(std::fs::read(&kept).unwrap(), recording);
    assert!(t.c.recording_path("../server-a", id).is_none());
    assert_eq!(t.c.recording_asked("server-a", id).await.unwrap().map(|(s, _)| s), Some("pending".to_string()));
}

/// A recording's body may be 8 MB, so the body budget reserves that much for it, and only a
/// member server may send one: a stranger is refused before the body is read.
#[tokio::test]
async fn recordings_are_for_members_only_and_reserve_their_size() {
    assert_eq!(body_rule("/v1/recordings/0123456789abcdef"), (recordings::MAX_BODY, true));
    assert_eq!(body_rule("/v1/recordings"), (MAX_BODY, false), "not the recordings route");
    let t = start("recordings-auth").await;
    for secret in [None, Some("not-a-secret")] {
        let mut req = Request::builder()
            .method("POST")
            .uri("/v1/recordings/0123456789abcdef")
            .header("content-type", "application/octet-stream")
            .header("host", "coordinator.test");
        if let Some(s) = secret {
            req = req.header("authorization", format!("Bearer {s}"));
        }
        let req = req.body(Body::from(vec![0u8; 1024 * 1024])).unwrap();
        assert_eq!(t.router.clone().oneshot(req).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }
}

/// 0.5.2's U: an urgent notice posted in the admin UI reaches every launcher (the directory),
/// shows again when edited (its version), and stops when ended or when its hours are up.
#[tokio::test]
async fn urgent_notices_reach_every_launcher_until_ended() {
    let t = start("notices").await;
    let r = admin_router(&t);
    assert_eq!(admin_call(&r, "GET", "/api/notices", "", None).await.0, StatusCode::UNAUTHORIZED);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    for (bad, why) in [
        (json!({ "text": "", "kind": "info" }), "empty"),
        (json!({ "text": "hi", "kind": "urgent" }), "kind"),
        (json!({ "text": "a\nb", "kind": "info" }), "two lines"),
        (json!({ "text": "hi", "kind": "info", "hours": 0 }), "hours"),
    ] {
        assert_eq!(admin_call(&r, "POST", "/api/notices", &cookie, Some(bad)).await.0, StatusCode::BAD_REQUEST, "{why}");
    }
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert!(dir.get("notices").is_none(), "none live: {dir}");

    let (status, v) = admin_call(
        &r,
        "POST",
        "/api/notices",
        &cookie,
        Some(json!({ "text": " We're looking into connection problems ", "kind": "issue" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let id = v["id"].as_i64().unwrap();
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert_eq!(dir["notices"][0]["text"], "We're looking into connection problems");
    assert_eq!(dir["notices"][0]["kind"], "issue");
    let version = dir["notices"][0]["version"].as_i64().unwrap();
    // Servers hear it in their heartbeat answer, for their games' overlay.
    let a = t.join("server-a").await;
    let (status, hb) = t
        .call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })))
        .await;
    assert_eq!((status, hb["notices"][0]["id"].as_i64()), (StatusCode::OK, Some(id)), "{hb}");

    // Edited: a new version, so launchers that closed it show it again.
    let (status, _) = admin_call(
        &r,
        "PUT",
        &format!("/api/notices/{id}"),
        &cookie,
        Some(json!({ "text": "Fixed: matches connect again", "kind": "fixed", "hours": 6 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert_eq!((dir["notices"][0]["kind"].as_str(), dir["notices"].as_array().unwrap().len()), (Some("fixed"), 1));
    assert!(dir["notices"][0]["ends"].as_i64().is_some(), "{dir}");
    assert_ne!(dir["notices"][0]["version"].as_i64().unwrap(), version);

    // Three live at most.
    for n in 0..2 {
        assert_eq!(
            admin_call(&r, "POST", "/api/notices", &cookie, Some(json!({ "text": format!("news {n}"), "kind": "info" })))
                .await
                .0,
            StatusCode::OK
        );
    }
    assert_eq!(
        admin_call(&r, "POST", "/api/notices", &cookie, Some(json!({ "text": "one too many", "kind": "info" })))
            .await
            .0,
        StatusCode::CONFLICT
    );

    // Ended: gone from launchers, still listed for the admins.
    assert_eq!(admin_call(&r, "DELETE", &format!("/api/notices/{id}"), &cookie, None).await.0, StatusCode::OK);
    assert_eq!(admin_call(&r, "DELETE", &format!("/api/notices/{id}"), &cookie, None).await.0, StatusCode::NOT_FOUND);
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert_eq!(dir["notices"].as_array().unwrap().len(), 2);
    assert!(dir["notices"].as_array().unwrap().iter().all(|n| n["id"] != id));
    let (_, v) = admin_call(&r, "GET", "/api/notices", &cookie, None).await;
    let ended = v["notices"].as_array().unwrap().iter().find(|n| n["id"] == id).cloned().unwrap();
    assert_eq!((ended["live"].as_bool(), ended["posted_by"].as_str()), (Some(false), Some("admin1")));

    // Its hours up: gone by itself.
    sqlx::query("UPDATE notices SET ends_at = ? WHERE ended_at IS NULL")
        .bind(identity::now() - 1)
        .execute(&t.c.pool)
        .await
        .unwrap();
    let (_, dir) = t.call("GET", "/v1/servers", None, None).await;
    assert!(dir.get("notices").is_none(), "{dir}");
}

/// RP4/RP5: a match's events fill the matches table: its players, how they left, its end, and
/// each player's result from their stats writes (a write sent again doesn't count twice).
#[tokio::test]
async fn a_matchs_events_make_its_row_and_results() {
    let t = start("matches").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let now = identity::now();
    let since = now - 1200;
    let room = |extra: Value| {
        let mut d =
            json!({ "room": 77, "room_kind": "match", "since": since, "mode": "svm", "game_mode": 7, "map": 615323303, "host": 11, "host_name": "Viper", "private": false });
        for (k, v) in extra.as_object().unwrap() {
            d[k] = v.clone();
        }
        d
    };
    let ev = |id: i64, at: i64, player: i64, name: &str, kind: &str, detail: Value, count: i64| json!({ "id": id, "at": at, "last_at": at, "player": player, "name": name, "kind": kind, "count": count, "detail": detail });
    let stats = json!({ "room": 77, "kills": 3, "deaths": 1, "wins": 1, "score": 900 });
    let events = json!({ "events": [
        ev(1, since, 11, "Viper", "room", room(json!({})), 1),
        ev(2, since + 30, 12, "Gex", "join", room(json!({ "via": "invite" })), 1),
        ev(3, since + 60, 11, "Viper", "match_state", json!({ "rooms": [77], "state": "RoundState_Started", "under_way": true }), 1),
        ev(4, since + 900, 11, "Viper", "stats", stats.clone(), 1),
        ev(5, since + 900, 12, "Gex", "stats", json!({ "room": 77, "kills": 1, "deaths": 3, "losses": 1, "score": 300 }), 1),
        ev(6, since + 950, 12, "Gex", "leave", room(json!({ "how": "left" })), 1),
        ev(9, since + 500, 11, "Viper", "round_result", json!({ "room": 77, "host": true, "round": 1, "winner_team": 0, "hacks": 2 }), 1),
        ev(10, since + 501, 12, "Gex", "round_result", json!({ "room": 77, "host": false, "round": 1, "winner_team": 1 }), 1),
        ev(7, since + 960, 11, "Viper", "leave", room(json!({ "how": "left", "ended": true })), 1),
        ev(8, since + 10, 13, "Nova", "room", json!({ "room": 78, "room_kind": "party", "since": since }), 1),
    ] });
    let (status, v) = t.call("POST", "/v1/events", Some(&a), Some(events)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    // The same stats event again: not counted twice. Then a repeat (count 2): once more.
    let again = json!({ "events": [ev(4, since + 900, 11, "Viper", "stats", stats.clone(), 1)] });
    assert_eq!(t.call("POST", "/v1/events", Some(&a), Some(again)).await.0, StatusCode::OK);

    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (status, v) = admin_call(&r, "GET", "/api/matches", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let list = v["matches"].as_array().unwrap();
    assert_eq!(list.len(), 1, "the party isn't a match: {v}");
    let m = &list[0];
    assert_eq!((m["room"].as_i64(), m["since"].as_i64(), m["mode"].as_str()), (Some(77), Some(since), Some("svm")));
    assert_eq!(
        (m["under_way"].as_bool(), m["ended_at"].as_i64(), m["results"].as_i64()),
        (Some(true), Some(since + 960), Some(2))
    );
    let players: Vec<(&str, Option<&str>)> = m["players"].as_array().unwrap().iter().map(|p| (p["name"].as_str().unwrap(), p["how"].as_str())).collect();
    assert_eq!(players, vec![("Viper", Some("left")), ("Gex", Some("left"))]);
    let (_, v) = admin_call(&r, "GET", "/api/matches?player=gex", &cookie, None).await;
    assert_eq!(v["matches"].as_array().unwrap().len(), 1, "by part of a name");
    let (_, v) = admin_call(&r, "GET", "/api/matches?player=nobody", &cookie, None).await;
    assert!(v["matches"].as_array().unwrap().is_empty());
    let (_, v) = admin_call(&r, "GET", "/api/matches?recordings=true", &cookie, None).await;
    assert!(v["matches"].as_array().unwrap().is_empty(), "no recordings");

    let (status, v) = admin_call(&r, "GET", &format!("/api/match-results/server-a/77/{since}"), &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let lines = v["lines"].as_array().unwrap();
    let viper = lines.iter().find(|l| l["name"] == "Viper").unwrap();
    assert_eq!(
        (viper["writes"].as_i64(), viper["result"]["kills"].as_f64(), viper["result"]["score"].as_f64()),
        (Some(1), Some(3.0), Some(900.0)),
        "{v}"
    );
    assert_eq!(v["checks"], json!([]), "4 kills, 4 deaths: they add up");
    let rounds = v["rounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 1, "the host's word only: {v}");
    assert_eq!(
        (rounds[0]["round"].as_i64(), rounds[0]["winner_team"].as_i64(), rounds[0]["hacks"].as_i64()),
        (Some(1), Some(0), Some(2))
    );
    assert_eq!(admin_call(&r, "GET", "/api/matches", "", None).await.0, StatusCode::UNAUTHORIZED);
}

/// 0.5.7's beta programme (beta.rs): players ask to join from the launcher (signed, linked
/// players only), admins approve or decline, a full programme keeps a waiting list whose
/// first is offered a freed place, the programme's server gets its active members with each
/// pulse, and quiet members are warned, then paused.
#[tokio::test]
async fn players_ask_to_join_a_beta_and_admins_let_them_in_in_turn() {
    let t = start("beta").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let (oni, kai, mia) = (identity::Identity::generate(), identity::Identity::generate(), identity::Identity::generate());
    t.changes(&a, json!([link(&oni, "server-a", "Oni"), link(&kai, "server-a", "Kai"), link(&mia, "server-a", "Mia")]))
        .await;
    let form = |why: &str| json!({ "why": why, "dx": "dx11", "os": "windows", "region": "Oceania", "times": ["evening"], "terms": true }).to_string();
    let ask = |who: &identity::Identity, signer: &identity::Identity, programme: &str, answers: String| {
        let time = identity::now();
        json!({ "identity": who.global_id(), "time": time, "answers": answers,
                "signature": signer.sign(&identity::beta_request_message("coordinator.test", time, programme, &answers)) })
    };
    let act = |who: &identity::Identity, programme: &str, action: &str, value: i64| {
        let time = identity::now();
        let v = if action == "away" { value.to_string() } else { String::new() };
        json!({ "identity": who.global_id(), "time": time, "value": value,
                "signature": who.sign(&identity::beta_action_message("coordinator.test", time, programme, action, &v)) })
    };
    let mine = |who: &identity::Identity| {
        let time = identity::now();
        format!(
            "/v1/beta?identity={}&time={time}&signature={}",
            who.global_id(),
            who.sign(&identity::beta_read_message("coordinator.test", time))
        )
    };
    let beat = || t.call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })));

    // No programme yet: nothing to join.
    let (status, v) = t.call("POST", "/v1/beta/dedicated/request", None, Some(ask(&oni, &oni, "dedicated", form("hi")))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    // An admin makes one: 1 place, its server server-a, open.
    let programme =
        json!({ "id": "dedicated", "name": "Dedicated host", "description": "Live tests of the dedicated host.", "state": "open", "capacity": 1, "server_id": "server-a" });
    let mut unknown = programme.clone();
    unknown["server_id"] = json!("nope");
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(unknown)).await.0,
        StatusCode::BAD_REQUEST,
        "no such server"
    );
    let (status, v) = admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(programme.clone())).await;
    assert_eq!(status, StatusCode::OK, "{v}");

    // Signed by someone else, for other answers, or by a stranger: refused.
    let stranger = identity::Identity::generate();
    assert_eq!(
        t.call("POST", "/v1/beta/dedicated/request", None, Some(ask(&oni, &kai, "dedicated", form("hi")))).await.0,
        StatusCode::FORBIDDEN
    );
    let mut moved = ask(&oni, &oni, "dedicated", form("hi"));
    moved["answers"] = json!(form("other words"));
    assert_eq!(t.call("POST", "/v1/beta/dedicated/request", None, Some(moved)).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        t.call("POST", "/v1/beta/dedicated/request", None, Some(ask(&stranger, &stranger, "dedicated", form("hi"))))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    // A form without the terms: refused, with why.
    let no_terms = json!({ "why": "hi", "dx": "dx11", "os": "windows", "terms": false }).to_string();
    let (status, v) = t.call("POST", "/v1/beta/dedicated/request", None, Some(ask(&oni, &oni, "dedicated", no_terms))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");

    // Three ask; asking twice is refused.
    for who in [&oni, &kai, &mia] {
        let (status, v) = t
            .call("POST", "/v1/beta/dedicated/request", None, Some(ask(who, who, "dedicated", form("I play nightly"))))
            .await;
        assert_eq!(status, StatusCode::OK, "{v}");
    }
    assert_eq!(
        t.call("POST", "/v1/beta/dedicated/request", None, Some(ask(&oni, &oni, "dedicated", form("again"))))
            .await
            .0,
        StatusCode::CONFLICT
    );
    let (_, v) = t.call("GET", &mine(&oni), None, None).await;
    assert_eq!(v["programmes"][0]["request"]["state"].as_str(), Some("pending"), "{v}");

    // The admins see them, with the answers, and the overview counts them.
    let (_, v) = admin_call(&r, "GET", "/api/beta/dedicated/requests?state=pending", &cookie, None).await;
    let requests = v["requests"].as_array().unwrap().clone();
    assert_eq!(requests.len(), 3, "{v}");
    assert_eq!(requests[0]["answers"]["why"].as_str(), Some("I play nightly"));
    let id = |name: &str| requests.iter().find(|q| q["name"] == name).unwrap()["id"].as_i64().unwrap();
    let (_, v) = admin_call(&r, "GET", "/api/beta", &cookie, None).await;
    assert_eq!(v["programmes"][0]["pending"].as_i64(), Some(3), "{v}");

    // A decline needs a reason; Oni is approved (the one place), Kai waits in line, Mia is declined.
    assert_eq!(
        admin_call(&r, "POST", &format!("/api/beta/requests/{}", id("Mia")), &cookie, Some(json!({ "approve": false })))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (_, v) = admin_call(&r, "POST", &format!("/api/beta/requests/{}", id("Oni")), &cookie, Some(json!({ "approve": true }))).await;
    assert_eq!(v["state"].as_str(), Some("approved"), "{v}");
    let (_, v) = admin_call(&r, "POST", &format!("/api/beta/requests/{}", id("Kai")), &cookie, Some(json!({ "approve": true }))).await;
    assert_eq!(v["state"].as_str(), Some("waiting"), "{v}");
    let (_, v) = admin_call(
        &r,
        "POST",
        &format!("/api/beta/requests/{}", id("Mia")),
        &cookie,
        Some(json!({ "approve": false, "reason": "Full for now" })),
    )
    .await;
    assert_eq!(v["state"].as_str(), Some("declined"), "{v}");
    let (_, v) = t.call("GET", &mine(&kai), None, None).await;
    assert_eq!(
        (v["programmes"][0]["request"]["state"].as_str(), v["programmes"][0]["request"]["place"].as_i64()),
        (Some("waiting"), Some(1)),
        "{v}"
    );
    let (_, v) = t.call("GET", &mine(&mia), None, None).await;
    assert_eq!(v["programmes"][0]["request"]["reason"].as_str(), Some("Full for now"), "{v}");
    assert!(v["programmes"][0]["request"]["ask_again_at"].as_i64().is_some(), "{v}");
    assert_eq!(
        t.call("POST", "/v1/beta/dedicated/request", None, Some(ask(&mia, &mia, "dedicated", form("please"))))
            .await
            .0,
        StatusCode::CONFLICT,
        "30 days after a decline"
    );

    // The programme's server gets its active member, Oni, with each pulse.
    let (status, v) = beat().await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        v["beta"],
        json!({ "programme": "dedicated", "members": [oni.global_id()], "game_files": [], "beta_files": [], "switches": {},
                "build": null, "issues": [], "checklist": [], "playtest": null }),
        "{v}"
    );

    // Oni leaves: the place is offered to Kai, who accepts.
    let (status, v) = t.call("POST", "/v1/beta/dedicated/leave", None, Some(act(&oni, "dedicated", "leave", 0))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (_, v) = t.call("GET", &mine(&kai), None, None).await;
    assert_eq!(v["programmes"][0]["request"]["state"].as_str(), Some("offered"), "{v}");
    assert_eq!(
        t.call("POST", "/v1/beta/dedicated/accept", None, Some(act(&oni, "dedicated", "accept", 0))).await.0,
        StatusCode::CONFLICT,
        "nothing offered to Oni"
    );
    let (status, v) = t.call("POST", "/v1/beta/dedicated/accept", None, Some(act(&kai, "dedicated", "accept", 0))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (_, v) = beat().await;
    assert_eq!(v["beta"]["members"], json!([kai.global_id()]), "{v}");

    // Removed by an admin (a reason needed, shown to the player): out of the server's list.
    let remove = format!("/api/beta/dedicated/members/{}", kai.global_id());
    assert_eq!(
        admin_call(&r, "POST", &remove, &cookie, Some(json!({ "state": "removed" }))).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        admin_call(&r, "POST", &remove, &cookie, Some(json!({ "state": "removed", "reason": "Shared the build" })))
            .await
            .0,
        StatusCode::OK
    );
    let (_, v) = beat().await;
    assert_eq!(v["beta"]["members"], json!([]), "{v}");
    let (_, v) = t.call("GET", &mine(&kai), None, None).await;
    assert_eq!(
        (v["programmes"][0]["member"]["state"].as_str(), v["programmes"][0]["member"]["reason"].as_str()),
        (Some("removed"), Some("Shared the build")),
        "{v}"
    );
    assert_eq!(
        t.call("POST", "/v1/beta/dedicated/request", None, Some(ask(&kai, &kai, "dedicated", form("again"))))
            .await
            .0,
        StatusCode::CONFLICT,
        "removed"
    );

    // Back as a member (an admin), then quiet: warned after 30 days, paused 7 days later; an
    // away date holds the rule off.
    assert_eq!(admin_call(&r, "POST", &remove, &cookie, Some(json!({ "state": "active" }))).await.0, StatusCode::OK);
    let now = identity::now();
    t.c.beta_daily(now + beta::QUIET_FOR + 1).await.unwrap();
    let (_, v) = t.call("GET", &mine(&kai), None, None).await;
    assert!(v["programmes"][0]["member"]["pause_at"].as_i64().is_some(), "warned: {v}");
    t.c.beta_daily(now + beta::QUIET_FOR + beta::WARNED_FOR + 2).await.unwrap();
    let (_, v) = t.call("GET", &mine(&kai), None, None).await;
    assert_eq!(v["programmes"][0]["member"]["state"].as_str(), Some("paused"), "{v}");
    assert_eq!(admin_call(&r, "POST", &remove, &cookie, Some(json!({ "state": "active" }))).await.0, StatusCode::OK);
    let (status, v) = t
        .call("POST", "/v1/beta/dedicated/away", None, Some(act(&kai, "dedicated", "away", now + 60 * 86_400)))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    t.c.beta_daily(now + beta::QUIET_FOR + 1).await.unwrap();
    let (_, v) = t.call("GET", &mine(&kai), None, None).await;
    assert!(v["programmes"][0]["member"]["pause_at"].is_null(), "away: not warned: {v}");

    // Every decision is in the audit log.
    let (_, v) = admin_call(&r, "GET", "/api/audit", &cookie, None).await;
    let events: Vec<&str> = v["events"].as_array().unwrap().iter().filter_map(|x| x["event"].as_str()).collect();
    for want in ["beta: programme saved", "beta: request approved", "beta: request declined", "beta: member removed"] {
        assert!(events.contains(&want), "{want}: {v}");
    }
}

/// 0.5.7's beta builds (BP4): a build is published with the beta key's signature over its
/// manifest, each higher than the last; an active member gets the current one, nobody else;
/// download links need the betas' bucket; a retired build isn't handed out.
#[tokio::test]
async fn beta_builds_are_signed_and_go_to_active_members_only() {
    let t = start("beta-builds").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let beta_key = identity::Identity::generate();
    beta::add_beta_key(beta_key.global_id());
    let (oni, kai) = (identity::Identity::generate(), identity::Identity::generate());
    t.changes(&a, json!([link(&oni, "server-a", "Oni"), link(&kai, "server-a", "Kai")])).await;
    let programme = json!({ "id": "ded", "name": "Dedicated host", "state": "open", "capacity": 5, "server_id": "server-a" });
    assert_eq!(admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(programme)).await.0, StatusCode::OK);
    let manifest = |programme: &str, build: u64| {
        json!({ "programme": programme, "build": build, "version": format!("ded-0.1.{build}"), "domain": "beta.example.org",
                "files": [{ "path": "src/SYSTEM/uplay_r1_loader.dll", "sha256": "ab".repeat(32), "size": 1000, "kind": "dll" }] })
        .to_string()
    };
    let publish = |m: String, signer: &identity::Identity| json!({ "signature": signer.sign(&identity::beta_manifest_message(m.as_bytes())), "manifest": m });

    // Another key's signature, another programme's manifest, or one that doesn't read: refused.
    let stranger = identity::Identity::generate();
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish(manifest("ded", 1), &stranger)))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish(manifest("other", 1), &beta_key)))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish("{}".into(), &beta_key))).await.0,
        StatusCode::BAD_REQUEST
    );
    let (status, v) = admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish(manifest("ded", 2), &beta_key))).await;
    assert_eq!((status, v["build"].as_i64()), (StatusCode::OK, Some(2)), "{v}");
    // Not higher than the last: refused (no downgrades).
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish(manifest("ded", 2), &beta_key)))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish(manifest("ded", 1), &beta_key)))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    let act = |who: &identity::Identity, action: &str, value: i64| {
        let time = identity::now();
        let v = if action == "files" { value.to_string() } else { String::new() };
        json!({ "identity": who.global_id(), "time": time, "value": value,
                "signature": who.sign(&identity::beta_action_message("coordinator.test", time, "ded", action, &v)) })
    };
    // Oni is a member, Kai isn't.
    let answers = json!({ "why": "testing", "dx": "dx11", "os": "windows", "terms": true }).to_string();
    let time = identity::now();
    let ask = json!({ "identity": oni.global_id(), "time": time, "answers": answers,
                      "signature": oni.sign(&identity::beta_request_message("coordinator.test", time, "ded", &answers)) });
    assert_eq!(t.call("POST", "/v1/beta/ded/request", None, Some(ask)).await.0, StatusCode::OK);
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/requests?state=pending", &cookie, None).await;
    let id = v["requests"][0]["id"].as_i64().unwrap();
    assert_eq!(
        admin_call(&r, "POST", &format!("/api/beta/requests/{id}"), &cookie, Some(json!({ "approve": true })))
            .await
            .0,
        StatusCode::OK
    );

    let (status, v) = t.call("POST", "/v1/beta/ded/build", None, Some(act(&oni, "build", 0))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let m = v["manifest"].as_str().unwrap();
    assert_eq!(m, manifest("ded", 2), "the manifest exactly as signed");
    assert!(identity::beta_signed(&[&beta_key.global_id()], m.as_bytes(), v["signature"].as_str().unwrap()));
    assert_eq!(
        t.call("POST", "/v1/beta/ded/build", None, Some(act(&kai, "build", 0))).await.0,
        StatusCode::NOT_FOUND,
        "not a member"
    );
    // No bucket on this coordinator: no links (and nothing logged).
    let (status, v) = t.call("POST", "/v1/beta/ded/files", None, Some(act(&oni, "files", 2))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
    assert!(v["error"].as_str().unwrap_or_default().contains("aren't set up"), "{v}");
    // Signed for another build than asked: refused.
    let mut moved = act(&oni, "files", 2);
    moved["value"] = json!(3);
    assert_eq!(t.call("POST", "/v1/beta/ded/files", None, Some(moved)).await.0, StatusCode::FORBIDDEN);

    // Retired: no build handed out; back again: it is.
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/builds/2", &cookie, Some(json!({ "retired": true }))).await.0,
        StatusCode::OK
    );
    assert_eq!(t.call("POST", "/v1/beta/ded/build", None, Some(act(&oni, "build", 0))).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/builds/2", &cookie, Some(json!({ "retired": false }))).await.0,
        StatusCode::OK
    );
    assert_eq!(t.call("POST", "/v1/beta/ded/build", None, Some(act(&oni, "build", 0))).await.0, StatusCode::OK);
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/builds", &cookie, None).await;
    assert_eq!((v["builds"][0]["build"].as_i64(), v["builds"][0]["files"].as_i64()), (Some(2), Some(1)), "{v}");
    // The test server gets the build's own files with its members (BP11's check at sign-in).
    let (_, v) = t
        .call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })))
        .await;
    assert_eq!(v["beta"]["beta_files"], json!(["uplay_r1_loader.dll"]), "{v}");
}

/// R2's backfill export: one server's players' seconds in finished matches of two or more that
/// ended before the given time, each match at its whole length for everyone in it.
#[tokio::test]
async fn match_hours_are_exported_per_player_for_one_server() {
    let t = start("match-hours").await;
    let r = admin_router(&t);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    // (server, room, since, ended_at, players)
    let matches: [(&str, i64, i64, Option<i64>, &[i64]); 5] = [
        ("server-a", 1, 1000, Some(1600), &[7, 8]),    // 600 s each
        ("server-a", 2, 2000, Some(2300), &[7, 8, 9]), // 300 s each
        ("server-a", 3, 3000, Some(3900), &[7]),       // alone: not counted
        ("server-a", 4, 4000, None, &[7, 8]),          // not ended: not counted
        ("server-b", 1, 1000, Some(5000), &[7, 8]),    // another server's
    ];
    for (server, room, since, ended, players) in matches {
        sqlx::query("INSERT INTO played_matches (server_id, room, since, first_at, last_at, ended_at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(server)
            .bind(room)
            .bind(since)
            .bind(since)
            .bind(ended.unwrap_or(since))
            .bind(ended)
            .execute(&t.c.pool)
            .await
            .unwrap();
        for p in players {
            sqlx::query("INSERT INTO played_players (server_id, room, since, player, first_at, last_at) VALUES (?, ?, ?, ?, ?, ?)")
                .bind(server)
                .bind(room)
                .bind(since)
                .bind(p)
                .bind(since)
                .bind(since)
                .execute(&t.c.pool)
                .await
                .unwrap();
        }
    }
    let text = |path: &'static str| {
        let (r, cookie) = (r.clone(), cookie.clone());
        async move {
            let req = Request::builder()
                .method("GET")
                .uri(path)
                .header("cookie", cookie)
                .header("origin", "https://admin.example")
                .header("x-fes-admin", "1")
                .body(Body::empty())
                .unwrap();
            let resp = r.oneshot(req).await.unwrap();
            let status = resp.status();
            (status, String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap())
        }
    };
    let (status, body) = text("/api/match-hours?server=server-a&before=10000").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let lines: Vec<&str> = body.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(lines, ["7 900", "8 900", "9 300"], "{body}");
    // Matches that ended after the server counted for itself: left out.
    let (_, body) = text("/api/match-hours?server=server-a&before=2000").await;
    assert_eq!(body.lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>(), ["7 600", "8 600"], "{body}");
}

/// 0.5.7's BP23: a member's copy is marked in its slot only (the beta key's hash still holds),
/// a bucket copy that isn't the build's own is never marked, and a leaked file's mark names the
/// member it was handed to; a forged or blank one says so.
#[tokio::test]
async fn beta_marks_name_the_member_a_copy_was_handed_to() {
    use hooks_config::beta::File;
    use hooks_config::beta::Mark;
    use hooks_config::beta::Slot;
    let t = start("beta-marks").await;
    let r = admin_router(&t);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let w = beta::Watermark::new(identity::Identity::generate());
    beta::set_watermark(identity::Identity::from_secret(&w.key.secret()));
    let (oni, kai) = (identity::Identity::generate().global_id(), identity::Identity::generate().global_id());

    let mut base = vec![0x90u8; 1000];
    base[900..964].fill(0);
    let slot = Slot { offset: 900, len: 64 };
    let f = File {
        path: "src/SYSTEM/uplay_r1_loader.dll".into(),
        sha256: hooks_config::beta::sha256_slot_zeroed(&base, Some(slot)),
        size: 1000,
        kind: "dll".into(),
        slot: Some(slot),
    };
    let mark = w.mark("ded", 2, &oni, [1; 12]);
    let copy = beta::marked_copy(&f, &base, &mark).unwrap();
    assert!(hooks_config::beta::matches(&f, &copy), "the beta key's manifest still holds");
    assert!(w.made("ded", &oni, &mark) && !w.made("ded", &kai, &mark), "the mark is Oni's, not Kai's");
    let mut changed = base.clone();
    changed[10] = 0;
    assert!(beta::marked_copy(&f, &changed, &mark).is_err(), "a changed bucket copy isn't marked");
    let mut filled = base.clone();
    filled[900] = 1;
    assert!(beta::marked_copy(&f, &filled, &mark).is_err(), "nor one with its slot not blank");

    // The coordinator kept which nonce it handed Oni.
    sqlx::query("INSERT INTO beta_programmes (id, name) VALUES ('ded', 'Dedicated host')")
        .execute(&t.c.pool)
        .await
        .ok();
    sqlx::query("INSERT INTO beta_marks (programme, build, identity, path, nonce, sha256, object, made_at) VALUES ('ded', 2, ?, ?, ?, ?, 'x', 1000)")
        .bind(&oni)
        .bind(&f.path)
        .bind("01".repeat(12))
        .bind(hooks_config::beta::sha256_hex(&copy))
        .execute(&t.c.pool)
        .await
        .unwrap();
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let trace = |mark: String| admin_call(&r, "POST", "/api/beta/ded/trace", &cookie, Some(json!({ "mark": mark })));
    let (status, v) = trace(hex(hooks_config::beta::slot_bytes(&copy, slot).unwrap())).await;
    assert_eq!(
        (status, v["found"].as_bool(), v["identity"].as_str()),
        (StatusCode::OK, Some(true), Some(oni.as_str())),
        "{v}"
    );
    // A forged mark (Kai's tag on Oni's nonce, or a MAC made up), a blank slot: no member.
    let mut forged = mark;
    forged.tag = Mark::tag_of(&kai);
    assert_eq!(trace(hex(&forged.to_bytes())).await.1["found"], json!(false));
    let mut forged = mark;
    forged.mac = [7; 32];
    let (_, v) = trace(hex(&forged.to_bytes())).await;
    assert!(v["found"] == json!(false) && v["why"].as_str().unwrap().contains("forged"), "{v}");
    let (_, v) = trace("00".repeat(64)).await;
    assert!(v["why"].as_str().unwrap().contains("blank"), "{v}");
    let (_, v) = trace(hex(&w.mark("ded", 2, &kai, [2; 12]).to_bytes())).await;
    assert!(v["why"].as_str().unwrap().contains("never handed out"), "{v}");
}

/// Retention (0.5.7): session events older than 30 days move to the archive bucket (recording
/// events stay) and the Sessions page still shows them; nothing is lost without a bucket.
#[tokio::test]
async fn old_session_events_are_archived_not_deleted() {
    let t = start("retention-archive").await;
    let r = admin_router(&t);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let _a = t.join("server-a").await;
    let now = identity::now();
    let old = now - 40 * 86_400;
    for (id, at, kind, detail) in [
        (1, old, "witness", r#"{"suspect":"x"}"#),
        (2, old, "recording", r#"{"id":"abc","key":"recordings/2026/10/abc.fer"}"#),
        (3, now - 60, "signin", "{}"),
    ] {
        sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', ?, ?, ?, 7, 'Oni', ?, ?)")
            .bind(id)
            .bind(at)
            .bind(at)
            .bind(kind)
            .bind(detail)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let live = |t: &Test| {
        let pool = t.c.pool.clone();
        async move { sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM session_events").fetch_one(&pool).await.unwrap() }
    };
    // No archive bucket: kept.
    t.c.archive_session_events(now).await.unwrap();
    assert_eq!(live(&t).await, 3);
    *crate::archive::TEST_BUCKET.lock().unwrap() = Some(Default::default());
    t.c.archive_session_events(now).await.unwrap();
    assert_eq!(live(&t).await, 2, "the old witness event moved; the recording's and the new one stay");
    let (status, v) = admin_call(&r, "GET", &format!("/api/sessions?server=server-a&from={}&to={}", old - 600, old + 600), &cookie, None).await;
    *crate::archive::TEST_BUCKET.lock().unwrap() = None;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(v.to_string().contains("witness"), "the archived event is shown: {v}");
}

/// 0.5.8: a server at its live limit of events keeps the new events and sheds the oldest log
/// lines and room updates (before, the new ones were dropped: the main server lost a day's
/// events on 2 Dec 2026 with no archive bucket). Events that matter are never what's shed, and
/// with nothing left to shed the new ones are dropped and said so.
#[tokio::test]
async fn a_server_at_its_event_limit_sheds_old_chatter_not_new_events() {
    let t = start("events-limit").await;
    let _a = t.join("server-a").await;
    let now = identity::now();
    for (id, at, kind) in [
        (1, now - 5000, "client_log"),
        (2, now - 4000, "witness"),
        (3, now - 3000, "room_update"),
        (4, now - 2000, "client_log"),
        (5, now - 1000, "signin"),
    ] {
        sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', ?, ?, ?, 7, 'Oni', ?, '{}')")
            .bind(id)
            .bind(at)
            .bind(at)
            .bind(kind)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let ids = |t: &Test| {
        let pool = t.c.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT id FROM session_events WHERE server_id = 'server-a' ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    // A limit of 6: one new event fits without shedding.
    let one = |id: i64, kind: &str| json!({ "events": [{ "id": id, "at": now, "last_at": now, "player": 7, "name": "Oni", "kind": kind, "detail": {}, "count": 1 }] });
    assert_eq!(t.c.record_events_up_to("server-a", &one(6, "join"), 6).await.unwrap(), 1);
    assert_eq!(ids(&t).await, vec![1, 2, 3, 4, 5, 6]);
    // Past it: the oldest chatter goes (the slack takes all the chatter here), the new one is kept.
    assert_eq!(t.c.record_events_up_to("server-a", &one(7, "leave"), 6).await.unwrap(), 1);
    let left = ids(&t).await;
    assert_eq!(
        left,
        vec![2, 5, 6, 7],
        "the log lines and the room update shed; the witness report, sign-in, join and new leave stay"
    );
    // Nothing left to shed (only what matters): the new event is dropped, and it's marked.
    assert_eq!(t.c.record_events_up_to("server-a", &one(8, "leave"), 4).await.unwrap(), 0);
    assert_eq!(ids(&t).await, left);
    assert!(t.c.events_full_at().await.unwrap().1 >= now, "dropping is noted for the alerts");
    assert!(t.c.conditions().await.unwrap().iter().any(|c| c.0 == "events" && c.2 == "bad"), "and it's an alert");
}

/// Retention (0.5.7): an admin deletes a match (its rows, recordings, and the server's history
/// by an action), a player's data with them (their solo recordings, not ones of matches with
/// others), and reviews what's kept every three months.
#[tokio::test]
async fn matches_and_players_are_deleted_on_purpose_and_reviewed() {
    let t = start("retention-delete").await;
    let r = admin_router(&t);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let fresh = admin_cookie(&t, "admin2", 0).await;
    let _a = t.join("server-a").await;
    let now = identity::now();
    let old = now - 400 * 86_400;
    // (room, since, players): a match of Oni and Kai a year ago, and Oni alone.
    for (room, since, players) in [(1, old, vec![7, 8]), (2, old + 5000, vec![7])] {
        sqlx::query("INSERT INTO played_matches (server_id, room, since, first_at, last_at, ended_at, host) VALUES ('server-a', ?, ?, ?, ?, ?, 7)")
            .bind(room)
            .bind(since)
            .bind(since)
            .bind(since + 600)
            .bind(since + 600)
            .execute(&t.c.pool)
            .await
            .unwrap();
        for p in players {
            sqlx::query("INSERT INTO played_players (server_id, room, since, player, first_at, last_at) VALUES ('server-a', ?, ?, ?, ?, ?)")
                .bind(room)
                .bind(since)
                .bind(p)
                .bind(since)
                .bind(since)
                .execute(&t.c.pool)
                .await
                .unwrap();
        }
        // Oni's game recorded each.
        sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', ?, ?, ?, 7, 'Oni', 'recording', ?)")
            .bind(room)
            .bind(since + 610)
            .bind(since + 610)
            .bind(json!({ "id": format!("rec{room}"), "key": format!("recordings/x/rec{room}.fer"), "seconds": 580.0 }).to_string())
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let recordings = |t: &Test| {
        let pool = t.c.pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT json_extract(detail, '$.id') FROM session_events WHERE kind = 'recording' ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };

    // The Replays page: each match with its recordings, to open the whole match.
    let (_, v) = admin_call(&r, "GET", &format!("/api/matches?from={}&recordings=true", old - 10), &cookie, None).await;
    let m = v["matches"].as_array().unwrap().iter().find(|m| m["room"] == 1).cloned().unwrap_or_default();
    assert_eq!(
        (m["recordings"].as_i64(), m["recording_list"][0]["id"].as_str(), m["recording_list"][0]["player"].as_i64()),
        (Some(1), Some("rec1"), Some(7)),
        "{v}"
    );

    // The review lists both, and is due (never done).
    let (status, v) = admin_call(&r, "GET", "/api/retention/review", &cookie, None).await;
    assert_eq!((status, v["due"].as_bool(), v["older"].as_i64()), (StatusCode::OK, Some(true), Some(2)), "{v}");
    assert_eq!(v["matches"][0]["recordings"].as_i64(), Some(1), "{v}");

    // Deleting the shared match: a second factor proved lately; its rows and recording go,
    // and its server is asked to delete its history.
    let path = format!("/api/matches/server-a/1/{old}");
    assert_eq!(admin_call(&r, "DELETE", &path, &cookie, None).await.0, StatusCode::FORBIDDEN);
    let (status, v) = admin_call(&r, "DELETE", &path, &fresh, None).await;
    assert_eq!((status, v["recordings"].as_i64()), (StatusCode::OK, Some(1)), "{v}");
    assert_eq!(v["left_in_r2"], json!(["recordings/x/rec1.fer"]), "no R2 key here: said, not hidden");
    assert_eq!(recordings(&t).await, ["rec2"]);
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM played_players WHERE room = 1").fetch_one(&t.c.pool).await.unwrap();
    assert_eq!(left, 0);
    let action: (String, String) = sqlx::query_as("SELECT kind, args FROM player_actions ORDER BY id DESC LIMIT 1")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(action.0, "delete_match");
    let args: Value = serde_json::from_str(&action.1).unwrap();
    assert_eq!((args["room"].as_i64(), args["since"].as_i64()), (Some(1), Some(old)));
    let sent = t.c.pending_actions("server-a").await.unwrap();
    assert!(sent.iter().any(|a| a["kind"] == "delete_match" && a["since"] == json!(old)), "{sent:?}");
    assert_eq!(admin_call(&r, "DELETE", &path, &fresh, None).await.0, StatusCode::NOT_FOUND);

    // A recording in a match with others is kept when a player's data goes; a solo one isn't.
    sqlx::query("INSERT INTO played_players (server_id, room, since, player, first_at, last_at) VALUES ('server-a', 2, ?, 9, ?, ?)")
        .bind(old + 5000)
        .bind(old + 5000)
        .bind(old + 5000)
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.forget_player("server-a", 7).await.unwrap();
    assert_eq!(recordings(&t).await, ["rec2"], "player 9 was in it too, so it stays");
    let oni: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM played_players WHERE player = 7")
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(oni, 0);
    sqlx::query("DELETE FROM played_players WHERE player = 9").execute(&t.c.pool).await.unwrap();
    sqlx::query("INSERT INTO played_players (server_id, room, since, player, first_at, last_at) VALUES ('server-a', 2, ?, 7, ?, ?)")
        .bind(old + 5000)
        .bind(old + 5000)
        .bind(old + 5000)
        .execute(&t.c.pool)
        .await
        .unwrap();
    t.c.forget_player("server-a", 7).await.unwrap();
    assert!(recordings(&t).await.is_empty(), "alone in it: their recording goes with them");

    // A replay on its own: deleted the same way.
    assert_eq!(admin_call(&r, "DELETE", "/api/recordings/server-a/nope", &fresh, None).await.0, StatusCode::NOT_FOUND);

    // The review, noted: not due again for three months.
    assert_eq!(
        admin_call(&r, "POST", "/api/retention/review", &cookie, Some(json!({ "note": "1 match deleted" }))).await.0,
        StatusCode::OK
    );
    let (_, v) = admin_call(&r, "GET", "/api/retention/review", &cookie, None).await;
    assert_eq!((v["due"].as_bool(), v["last_by"].as_str()), (Some(false), Some("admin1")), "{v}");
}

/// A recording belongs to the match it began in: back-to-back matches of the same players, the
/// first's recording sent once the next had begun (the lab's 0.5.7 admin check: the Replays page
/// gave a match its neighbour's recordings, "4 of 2 recorded"), and deleting one match leaves the
/// other's recording.
#[tokio::test]
async fn a_recording_is_its_own_matchs_only() {
    let t = start("recording-own-match").await;
    let r = admin_router(&t);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let fresh = admin_cookie(&t, "admin2", 0).await;
    let _a = t.join("server-a").await;
    let s = identity::now() - 7200;
    // (room, since, end, recording sent at, its seconds): the second match began 10 s after the
    // first ended; the first's recording came 20 s into it.
    for (room, since, end, sent, seconds) in [(1, s, s + 300, s + 330, 280.0), (2, s + 310, s + 600, s + 605, 280.0)] {
        sqlx::query("INSERT INTO played_matches (server_id, room, since, first_at, last_at, ended_at, host) VALUES ('server-a', ?, ?, ?, ?, ?, 7)")
            .bind(room)
            .bind(since)
            .bind(since)
            .bind(end)
            .bind(end)
            .execute(&t.c.pool)
            .await
            .unwrap();
        for p in [7, 8] {
            sqlx::query("INSERT INTO played_players (server_id, room, since, player, first_at, last_at) VALUES ('server-a', ?, ?, ?, ?, ?)")
                .bind(room)
                .bind(since)
                .bind(p)
                .bind(since)
                .bind(end)
                .execute(&t.c.pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', ?, ?, ?, 7, 'Oni', 'recording', ?)")
            .bind(room)
            .bind(sent)
            .bind(sent)
            .bind(json!({ "id": format!("rec{room}"), "seconds": seconds }).to_string())
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let (status, v) = admin_call(&r, "GET", &format!("/api/matches?from={}&recordings=true", s - 10), &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let ids = |room: i64| -> Vec<String> {
        v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["room"] == room)
            .flat_map(|m| m["recording_list"].as_array().cloned().unwrap_or_default())
            .filter_map(|r| r["id"].as_str().map(str::to_string))
            .collect()
    };
    assert_eq!((ids(1), ids(2)), (vec!["rec1".to_string()], vec!["rec2".to_string()]), "{v}");
    let (status, v) = admin_call(&r, "DELETE", &format!("/api/matches/server-a/1/{s}"), &fresh, None).await;
    assert_eq!((status, v["recordings"].as_i64()), (StatusCode::OK, Some(1)), "{v}");
    let left: Vec<String> = sqlx::query_scalar("SELECT json_extract(detail, '$.id') FROM session_events WHERE kind = 'recording'")
        .fetch_all(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(left, ["rec2"], "the next match's recording stays");
}

/// 0.5.7's BP7: members send feedback on the build they're on, admins read and answer it (in the
/// player's Support conversation), and the Beta page counts logs and crashes per build.
#[tokio::test]
async fn beta_feedback_and_each_builds_logs_and_crashes() {
    let t = start("beta-feedback").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let beta_key = identity::Identity::generate();
    beta::add_beta_key(beta_key.global_id());
    let (oni, kai) = (identity::Identity::generate(), identity::Identity::generate());
    t.changes(&a, json!([link(&oni, "server-a", "Oni"), link(&kai, "server-a", "Kai")])).await;
    let programme = json!({ "id": "ded", "name": "Dedicated host", "state": "open", "capacity": 5, "server_id": "server-a" });
    assert_eq!(admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(programme)).await.0, StatusCode::OK);
    let m = json!({ "programme": "ded", "build": 2, "version": "ded-0.1.2", "domain": "beta.example.org",
                    "files": [{ "path": "src/SYSTEM/uplay_r1_loader.dll", "sha256": "ab".repeat(32), "size": 1000, "kind": "dll" }] })
    .to_string();
    let publish = json!({ "signature": beta_key.sign(&identity::beta_manifest_message(m.as_bytes())), "manifest": m });
    assert_eq!(admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish)).await.0, StatusCode::OK);
    // Oni joins.
    let answers = json!({ "why": "testing", "dx": "dx11", "os": "windows", "terms": true }).to_string();
    let time = identity::now();
    let ask = json!({ "identity": oni.global_id(), "time": time, "answers": answers,
                      "signature": oni.sign(&identity::beta_request_message("coordinator.test", time, "ded", &answers)) });
    assert_eq!(t.call("POST", "/v1/beta/ded/request", None, Some(ask)).await.0, StatusCode::OK);
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/requests?state=pending", &cookie, None).await;
    let id = v["requests"][0]["id"].as_i64().unwrap();
    admin_call(&r, "POST", &format!("/api/beta/requests/{id}"), &cookie, Some(json!({ "approve": true }))).await;

    let feedback = |who: &identity::Identity, build: i64, text: &str| {
        let time = identity::now();
        json!({ "identity": who.global_id(), "time": time, "value": build, "text": text,
                "signature": who.sign(&identity::beta_feedback_message("coordinator.test", time, "ded", build, text)) })
    };
    let (status, v) = t
        .call("POST", "/v1/beta/ded/feedback", None, Some(feedback(&oni, 2, "Lobby froze when the host left")))
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        t.call("POST", "/v1/beta/ded/feedback", None, Some(feedback(&kai, 2, "not a member"))).await.0,
        StatusCode::BAD_REQUEST
    );
    let mut forged = feedback(&oni, 2, "one text");
    forged["text"] = json!("another");
    assert_eq!(t.call("POST", "/v1/beta/ded/feedback", None, Some(forged)).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        t.call("POST", "/v1/beta/ded/feedback", None, Some(feedback(&oni, 2, "   "))).await.0,
        StatusCode::BAD_REQUEST
    );
    let (_, v) = admin_call(&r, "GET", "/api/beta", &cookie, None).await;
    assert_eq!(v["programmes"][0]["feedback"].as_i64(), Some(1), "{v}");
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/feedback?state=open", &cookie, None).await;
    let f = &v["feedback"][0];
    assert_eq!((f["name"].as_str(), f["build"].as_i64()), (Some("Oni"), Some(2)), "{v}");
    // Answered: in Oni's Support conversation (their account, as the server reports it), and no
    // longer new.
    sqlx::query("INSERT INTO players (server_id, id, name, identity, updated_at) VALUES ('server-a', 7, 'Oni', ?, 0)")
        .bind(oni.global_id())
        .execute(&t.c.pool)
        .await
        .unwrap();
    let fid = f["id"].as_i64().unwrap();
    let (status, v) = admin_call(&r, "POST", &format!("/api/beta/feedback/{fid}"), &cookie, Some(json!({ "answer": "Fixed in build 3" }))).await;
    assert_eq!((status, v["state"].as_str()), (StatusCode::OK, Some("answered")), "{v}");
    let body: String = sqlx::query_scalar("SELECT body FROM support_messages WHERE identity = ? AND admin = 'admin1'")
        .bind(oni.global_id())
        .fetch_one(&t.c.pool)
        .await
        .unwrap();
    assert_eq!(body, "About your beta feedback (build 2): Fixed in build 3");
    assert_eq!(admin_call(&r, "GET", "/api/beta", &cookie, None).await.1["programmes"][0]["feedback"].as_i64(), Some(0));

    // Logs tagged with the build, and a crash after one: both counted on build 2 (published a
    // while before them; a crash before the first build isn't the beta's).
    let now = identity::now();
    sqlx::query("UPDATE beta_builds SET published_at = ? WHERE programme = 'ded'")
        .bind(now - 1000)
        .execute(&t.c.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO player_reports (id, server_id, created_at, received_at, player_id, player_name, problems, triggers, client, summary, comment, server_log, status)
         VALUES ('r1', 'server-a', ?1, ?1, 7, 'Oni', '[]', '[\"beta\"]', '{\"beta_programme\":\"ded\",\"beta_build\":\"2\"}', '{}', '', '', 'auto')",
    )
    .bind(now - 100)
    .execute(&t.c.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', 900, ?, ?, 7, 'Oni', 'crash', '{}')")
        .bind(now - 50)
        .bind(now - 50)
        .execute(&t.c.pool)
        .await
        .unwrap();
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/builds", &cookie, None).await;
    assert_eq!((v["builds"][0]["logs"].as_i64(), v["builds"][0]["crashes"].as_i64()), (Some(1), Some(1)), "{v}");
}

/// 0.5.7's BP18: a programme's switches, checked, go to its test server with each heartbeat
/// answer; a server that isn't a beta's gets none.
#[tokio::test]
async fn beta_switches_go_to_the_test_server_only() {
    let t = start("beta-switches").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let b = t.join("server-b").await;
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let programme = json!({ "id": "ded", "name": "Dedicated host", "state": "open", "capacity": 5, "server_id": "server-a" });
    assert_eq!(admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(programme)).await.0, StatusCode::OK);
    for bad in [json!({ "Bad Name": "x" }), json!({ "x": [1] }), json!("not an object")] {
        assert_eq!(
            admin_call(&r, "POST", "/api/beta/ded/switches", &cookie, Some(json!({ "switches": bad }))).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let (status, v) = admin_call(
        &r,
        "POST",
        "/api/beta/ded/switches",
        &cookie,
        Some(json!({ "switches": { "referee": "on", "timeout_s": 30, "strict": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let beat = |id: &'static str| json!({ "name": id, "host": id, "listed": true });
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&a), Some(beat("server-a"))).await;
    assert_eq!(v["beta"]["switches"], json!({ "referee": "on", "timeout_s": "30", "strict": "true" }), "{v}");
    let (_, v) = t.call("POST", "/v1/heartbeat", Some(&b), Some(beat("server-b"))).await;
    assert!(v["beta"].is_null(), "{v}");
    let (_, v) = admin_call(&r, "GET", "/api/beta", &cookie, None).await;
    assert_eq!(v["programmes"][0]["switches"]["referee"], "on");
}

/// 0.5.7's BP13, BP15, BP16: known issues and the checklist (admins and lead testers), members'
/// answers, the overlay's bug reports and after-match answers filed from the test server's events.
#[tokio::test]
async fn beta_known_issues_checklist_bug_reports_and_ratings() {
    let t = start("beta-testing").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let beta_key = identity::Identity::generate();
    beta::add_beta_key(beta_key.global_id());
    let (oni, kai) = (identity::Identity::generate(), identity::Identity::generate());
    t.changes(&a, json!([link(&oni, "server-a", "Oni"), link(&kai, "server-a", "Kai")])).await;
    for (id, name, who) in [(7, "Oni", &oni), (8, "Kai", &kai)] {
        sqlx::query("INSERT INTO players (server_id, id, name, identity, updated_at) VALUES ('server-a', ?, ?, ?, 0)")
            .bind(id)
            .bind(name)
            .bind(who.global_id())
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let programme = json!({ "id": "ded", "name": "Dedicated host", "state": "open", "capacity": 5, "server_id": "server-a" });
    admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(programme)).await;
    let m = json!({ "programme": "ded", "build": 2, "version": "ded-0.1.2", "domain": "beta.example.org",
                    "files": [{ "path": "src/SYSTEM/uplay_r1_loader.dll", "sha256": "ab".repeat(32), "size": 1000, "kind": "dll" }] })
    .to_string();
    let publish = json!({ "signature": beta_key.sign(&identity::beta_manifest_message(m.as_bytes())), "manifest": m });
    admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish)).await;
    let answers = json!({ "why": "testing", "dx": "dx11", "os": "windows", "terms": true }).to_string();
    let time = identity::now();
    let ask = json!({ "identity": oni.global_id(), "time": time, "answers": answers,
                      "signature": oni.sign(&identity::beta_request_message("coordinator.test", time, "ded", &answers)) });
    t.call("POST", "/v1/beta/ded/request", None, Some(ask)).await;
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/requests?state=pending", &cookie, None).await;
    let rid = v["requests"][0]["id"].as_i64().unwrap();
    admin_call(&r, "POST", &format!("/api/beta/requests/{rid}"), &cookie, Some(json!({ "approve": true }))).await;

    // An admin adds a known issue and an item to test; Oni sees them, and answers the item.
    let (status, v) = admin_call(
        &r,
        "POST",
        "/api/beta/ded/issues",
        &cookie,
        Some(json!({ "build": 2, "title": "Lobby freezes", "workaround": "Leave and rejoin" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let issue = v["id"].as_i64().unwrap();
    let (_, v) = admin_call(&r, "POST", "/api/beta/ded/checklist", &cookie, Some(json!({ "build": 2, "item": "Host leaves mid-round" }))).await;
    let item = v["id"].as_i64().unwrap();
    let signed = |who: &identity::Identity, action: &str, value: i64, text: &str| {
        let time = identity::now();
        json!({ "identity": who.global_id(), "time": time, "value": value, "text": text,
                "signature": who.sign(&identity::beta_payload_message("coordinator.test", time, "ded", action, value, text)) })
    };
    assert_eq!(
        t.call("POST", "/v1/beta/ded/check", None, Some(signed(&oni, "check", item, "broken"))).await.0,
        StatusCode::OK
    );
    assert_eq!(
        t.call("POST", "/v1/beta/ded/check", None, Some(signed(&oni, "check", item, "sort of"))).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        t.call("POST", "/v1/beta/ded/check", None, Some(signed(&kai, "check", item, "works"))).await.0,
        StatusCode::BAD_REQUEST,
        "not a member"
    );
    let time = identity::now();
    let url = format!(
        "/v1/beta?identity={}&time={time}&signature={}",
        oni.global_id(),
        oni.sign(&identity::beta_read_message("coordinator.test", time))
    );
    let (_, v) = t.call("GET", &url, None, None).await;
    let testing = &v["programmes"][0]["testing"];
    assert_eq!((testing["build"].as_i64(), testing["lead"].as_bool()), (Some(2), Some(false)), "{v}");
    assert_eq!(testing["issues"][0]["title"], "Lobby freezes");
    assert_eq!(testing["checklist"][0]["mine"], "broken");

    // Not a lead: Oni can't add issues; made one, can.
    let new_issue = json!({ "build": 2, "title": "Scoreboard empty" }).to_string();
    assert_eq!(
        t.call("POST", "/v1/beta/ded/issue", None, Some(signed(&oni, "issue", 0, &new_issue))).await.0,
        StatusCode::BAD_REQUEST
    );
    let path = format!("/api/beta/ded/members/{}/lead", oni.global_id());
    assert_eq!(admin_call(&r, "POST", &path, &cookie, Some(json!({ "lead": true }))).await.0, StatusCode::OK);
    let (status, v) = t.call("POST", "/v1/beta/ded/issue", None, Some(signed(&oni, "issue", 0, &new_issue))).await;
    assert_eq!(status, StatusCode::OK, "{v}");

    // The test server's events: a bug report and a rating from Oni, a bug from Kai (not a member).
    let now = identity::now();
    let events = json!({ "events": [
        { "id": 1, "at": now - 30, "player": 7, "name": "Oni", "kind": "beta_bug",
          "detail": { "build": 2, "room": 44, "round": 2, "text": "Hit didn't count", "category": "hits", "severity": "high", "replay_at": 312.5, "dx": "dx11", "files_ok": true } },
        { "id": 2, "at": now - 20, "player": 7, "name": "Oni", "kind": "beta_rating", "detail": { "build": 2, "room": 44, "lag": "some", "hits": "mostly", "broke": "no" } },
        { "id": 3, "at": now - 19, "player": 7, "name": "Oni", "kind": "beta_rating", "detail": { "build": 2, "room": 44, "lag": "bad" } },
        { "id": 4, "at": now - 10, "player": 8, "name": "Kai", "kind": "beta_bug", "detail": { "build": 2, "room": 44, "text": "not a tester" } },
    ] });
    assert_eq!(t.call("POST", "/v1/events", Some(&a), Some(events)).await.0, StatusCode::OK);
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/feedback", &cookie, None).await;
    let bugs: Vec<&Value> = v["feedback"].as_array().unwrap().iter().filter(|f| f["kind"] == "bug").collect();
    assert_eq!(bugs.len(), 1, "Kai's isn't taken: {v}");
    assert_eq!(
        (bugs[0]["category"].as_str(), bugs[0]["room"].as_i64(), bugs[0]["replay_at"].as_f64()),
        (Some("hits"), Some(44), Some(312.5))
    );
    // Linked to the known issue: Oni sees it.
    let fid = bugs[0]["id"].as_i64().unwrap();
    assert_eq!(
        admin_call(&r, "POST", &format!("/api/beta/feedback/{fid}"), &cookie, Some(json!({ "issue": issue })))
            .await
            .0,
        StatusCode::OK
    );
    let time = identity::now();
    let url = format!(
        "/v1/beta?identity={}&time={time}&signature={}",
        oni.global_id(),
        oni.sign(&identity::beta_read_message("coordinator.test", time))
    );
    let (_, v) = t.call("GET", &url, None, None).await;
    assert_eq!(v["programmes"][0]["testing"]["linked"][0]["issue"], "Lobby freezes", "{v}");
    // The Beta page: coverage, and one rating for the match (the first).
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/testing", &cookie, None).await;
    assert_eq!(v["checklist"][0]["broken"].as_i64(), Some(1), "{v}");
    assert_eq!((v["ratings"][0]["answers"].as_i64(), v["ratings"][0]["lag"]["some"].as_i64()), (Some(1), Some(1)), "{v}");
    assert_eq!(v["issues"].as_array().unwrap().len(), 2);
    // The test server's answer carries the build's open issues and checklist (the overlay's tab).
    let (_, v) = t
        .call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })))
        .await;
    assert_eq!(
        (v["beta"]["build"].as_i64(), v["beta"]["checklist"][0]["item"].as_str()),
        (Some(2), Some("Host leaves mid-round")),
        "{v}"
    );
}

/// 0.5.7's BP12, BP14, BP20: a playtest is scheduled (Discord told), members answer it and see it,
/// its notices go a day and 15 minutes before (once), the test server gets it (with its bots and
/// switches), a call-off is told, and the Beta page shows answers and, once over, its summary.
#[tokio::test]
async fn beta_playtests_are_scheduled_answered_and_told() {
    let t = start("beta-playtests").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let fresh = admin_cookie(&t, "admin2", 0).await;
    let oni = identity::Identity::generate();
    t.changes(&a, json!([link(&oni, "server-a", "Oni")])).await;
    let programme = json!({ "id": "ded", "name": "Dedicated host", "state": "open", "capacity": 5, "server_id": "server-a" });
    admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(programme)).await;
    let answers = json!({ "why": "testing", "dx": "dx11", "os": "windows", "terms": true }).to_string();
    let time = identity::now();
    let ask = json!({ "identity": oni.global_id(), "time": time, "answers": answers,
                      "signature": oni.sign(&identity::beta_request_message("coordinator.test", time, "ded", &answers)) });
    t.call("POST", "/v1/beta/ded/request", None, Some(ask)).await;
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/requests?state=pending", &cookie, None).await;
    let rid = v["requests"][0]["id"].as_i64().unwrap();
    admin_call(&r, "POST", &format!("/api/beta/requests/{rid}"), &cookie, Some(json!({ "approve": true }))).await;
    // The Discord webhook: a second factor proved lately; only https.
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/discord", &cookie, Some(json!({ "url": "https://discord.com/api/webhooks/1/x" })))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/discord", &fresh, Some(json!({ "url": "http://discord.com/x" })))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/discord", &fresh, Some(json!({ "url": "https://discord.com/api/webhooks/1/x" })))
            .await
            .0,
        StatusCode::OK
    );
    crate::beta_playtests::TEST_POSTS.lock().unwrap().clear();

    let now = identity::now();
    let at = now + 2 * 86_400;
    let playtest = json!({ "starts_at": at, "minutes": 90, "modes": "Blacklist", "maps": "Mill", "what": "Host leaves", "min_players": 4, "bots": 6,
                           "switches": { "referee": "off" } });
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/ded/playtests", &cookie, Some(json!({ "starts_at": now, "minutes": 5 })))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (status, v) = admin_call(&r, "POST", "/api/beta/ded/playtests", &cookie, Some(playtest)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let id = v["id"].as_i64().unwrap();
    // Oni answers, and sees it.
    let rsvp = |answer: &str| {
        let time = identity::now();
        json!({ "identity": oni.global_id(), "time": time, "value": id, "text": answer,
                "signature": oni.sign(&identity::beta_payload_message("coordinator.test", time, "ded", "rsvp", id, answer)) })
    };
    assert_eq!(t.call("POST", "/v1/beta/ded/rsvp", None, Some(rsvp("perhaps"))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(t.call("POST", "/v1/beta/ded/rsvp", None, Some(rsvp("coming"))).await.0, StatusCode::OK);
    let time = identity::now();
    let url = format!(
        "/v1/beta?identity={}&time={time}&signature={}",
        oni.global_id(),
        oni.sign(&identity::beta_read_message("coordinator.test", time))
    );
    let (_, v) = t.call("GET", &url, None, None).await;
    let p = &v["programmes"][0]["playtests"][0];
    assert_eq!(
        (p["starts_at"].as_i64(), p["mine"].as_str(), p["about"].as_str()),
        (Some(at), Some("coming"), Some("Blacklist on Mill")),
        "{v}"
    );

    // A day before: told once; 15 minutes before: told once.
    t.c.beta_playtest_notices(at - 86_000).await.unwrap();
    t.c.beta_playtest_notices(at - 85_000).await.unwrap();
    t.c.beta_playtest_notices(at - 800).await.unwrap();
    let posts = crate::beta_playtests::TEST_POSTS.lock().unwrap().clone();
    assert_eq!(posts.len(), 3, "{posts:?}");
    assert!(
        posts[0].starts_with("Playtest scheduled: ") && posts[1].starts_with("Playtest tomorrow: ") && posts[2].starts_with("Playtest in 15 minutes: "),
        "{posts:?}"
    );
    assert!(posts.iter().all(|p| !p.contains("Oni")), "no player names before it's played");

    // Under way: the test server's answer carries it.
    sqlx::query("UPDATE beta_playtests SET starts_at = ? WHERE id = ?")
        .bind(now - 60)
        .bind(id)
        .execute(&t.c.pool)
        .await
        .unwrap();
    let (_, v) = t
        .call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })))
        .await;
    let pt = &v["beta"]["playtest"];
    assert_eq!(
        (pt["now"].as_bool(), pt["bots"].as_i64(), pt["switches"]["referee"].as_str()),
        (Some(true), Some(6), Some("off")),
        "{v}"
    );
    // The Beta page: Oni coming.
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/playtests", &cookie, None).await;
    assert_eq!(v["playtests"][0]["answers"][0], json!({ "name": "Oni", "answer": "coming" }), "{v}");
    // Over: a summary.
    sqlx::query("UPDATE beta_playtests SET starts_at = ? WHERE id = ?")
        .bind(now - 7200)
        .bind(id)
        .execute(&t.c.pool)
        .await
        .unwrap();
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/playtests", &cookie, None).await;
    assert!(v["playtests"][0]["summary"]["matches"].is_i64(), "{v}");
    // Called off: told.
    let (status, v) = admin_call(&r, "POST", "/api/beta/ded/playtests", &cookie, Some(json!({ "starts_at": now + 3600, "minutes": 60 }))).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let second = v["id"].as_i64().unwrap();
    assert_eq!(
        admin_call(
            &r,
            "POST",
            &format!("/api/beta/ded/playtests/{second}/cancel"),
            &cookie,
            Some(json!({ "reason": "Host's VPS is down" }))
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(crate::beta_playtests::TEST_POSTS.lock().unwrap().last().unwrap().contains("called off: Host's VPS is down"));
}

/// 0.5.7's BP17: a build's health from its players' time and crashes, the pull rule retiring it
/// (members back to the build before, an alert), staged shares and cohorts.
#[tokio::test]
async fn beta_builds_are_pulled_staged_and_kept_to_cohorts() {
    let t = start("beta-health").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let beta_key = identity::Identity::generate();
    beta::add_beta_key(beta_key.global_id());
    // Not in every share of build 3 (its bucket 0 is in all of 1 to 100): the test takes it out
    // of one below.
    let oni = std::iter::repeat_with(identity::Identity::generate)
        .find(|id| !crate::beta_health::in_share(&id.global_id(), 3, 1))
        .unwrap();
    t.changes(&a, json!([link(&oni, "server-a", "Oni")])).await;
    let programme = json!({ "id": "ded", "name": "Dedicated host", "state": "open", "capacity": 5, "server_id": "server-a" });
    admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(programme)).await;
    let answers = json!({ "why": "testing", "dx": "dx11", "os": "windows", "terms": true }).to_string();
    let time = identity::now();
    let ask = json!({ "identity": oni.global_id(), "time": time, "answers": answers,
                      "signature": oni.sign(&identity::beta_request_message("coordinator.test", time, "ded", &answers)) });
    t.call("POST", "/v1/beta/ded/request", None, Some(ask)).await;
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/requests?state=pending", &cookie, None).await;
    let rid = v["requests"][0]["id"].as_i64().unwrap();
    admin_call(&r, "POST", &format!("/api/beta/requests/{rid}"), &cookie, Some(json!({ "approve": true }))).await;
    let publish = |build: u64| {
        let m = json!({ "programme": "ded", "build": build, "version": format!("ded-0.1.{build}"), "domain": "beta.example.org",
                        "files": [{ "path": "src/SYSTEM/uplay_r1_loader.dll", "sha256": "ab".repeat(32), "size": 1000, "kind": "dll" }] })
        .to_string();
        json!({ "signature": beta_key.sign(&identity::beta_manifest_message(m.as_bytes())), "manifest": m })
    };
    let now = identity::now();
    assert_eq!(admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish(1))).await.0, StatusCode::OK);
    assert_eq!(admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish(2))).await.0, StatusCode::OK);
    sqlx::query("UPDATE beta_builds SET published_at = ? WHERE build = 1")
        .bind(now - 20 * 3600)
        .execute(&t.c.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE beta_builds SET published_at = ? WHERE build = 2")
        .bind(now - 10 * 3600)
        .execute(&t.c.pool)
        .await
        .unwrap();
    // 8 hours played on build 2 (by its beta logs) and 4 crashes: 5 per 10 h.
    for (i, (start, end)) in [(now - 9 * 3600, now - 5 * 3600), (now - 4 * 3600, now - 60)].into_iter().enumerate() {
        sqlx::query("INSERT INTO play_sessions (server_id, id, player, started, ended) VALUES ('server-a', ?, 7, ?, ?)")
            .bind(i as i64 + 1)
            .bind(start)
            .bind(end)
            .execute(&t.c.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO player_reports (id, server_id, created_at, received_at, player_id, player_name, problems, triggers, client, summary, comment, server_log, status)
             VALUES (?1, 'server-a', ?2, ?2, 7, 'Oni', '[]', '[]', '{\"beta_programme\":\"ded\",\"beta_build\":\"2\"}', '{}', '', '', 'auto')",
        )
        .bind(format!("log{i}"))
        .bind(end + 30)
        .execute(&t.c.pool)
        .await
        .unwrap();
    }
    for i in 0..4 {
        sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', ?, ?, ?, 7, 'Oni', 'crash', '{}')")
            .bind(900 + i)
            .bind(now - 5 * 3600 + 120 + i)
            .bind(now - 5 * 3600 + 120 + i)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let (_, v) = admin_call(&r, "GET", "/api/beta/ded/health", &cookie, None).await;
    let b2 = &v["builds"][0];
    assert_eq!(
        (b2["build"].as_i64(), b2["crashes"].as_i64(), b2["crashes_per_10h"].as_f64()),
        (Some(2), Some(4), Some(5.0)),
        "{v}"
    );
    assert!((7.9..8.1).contains(&b2["hours"].as_f64().unwrap()), "{v}");
    assert_eq!(b2["previous"]["build"].as_i64(), Some(1));

    // A rule it breaks: pulled, and Oni goes back to build 1 (told build 2 was pulled).
    assert_eq!(
        admin_call(
            &r,
            "POST",
            "/api/beta/ded/rules",
            &cookie,
            Some(json!({ "pull_rule": { "crashes_per_10h": 3, "after_hours": 5 }, "rollout_hours": 24 }))
        )
        .await
        .0,
        StatusCode::OK
    );
    t.c.beta_rollouts(now).await.unwrap();
    let act = |action: &str| {
        let time = identity::now();
        json!({ "identity": oni.global_id(), "time": time, "value": 0, "signature": oni.sign(&identity::beta_action_message("coordinator.test", time, "ded", action, "")) })
    };
    let (_, v) = t.call("POST", "/v1/beta/ded/build", None, Some(act("build"))).await;
    assert_eq!((v["build"].as_i64(), v["pulled"].clone()), (Some(1), json!([2])), "{v}");
    t.c.check_alerts().await.unwrap();
    let (_, v) = admin_call(&r, "GET", "/api/alerts", &cookie, None).await;
    assert!(v["active"].to_string().contains("build 2 pulled automatically"), "{v}");

    // Build 3 for DirectX 9 players only: Oni (DirectX 11) stays on build 1; then for everyone
    // at a share Oni isn't in, then 100%.
    assert_eq!(admin_call(&r, "POST", "/api/beta/ded/builds", &cookie, Some(publish(3))).await.0, StatusCode::OK);
    assert_eq!(
        admin_call(
            &r,
            "POST",
            "/api/beta/ded/builds/3/rollout",
            &cookie,
            Some(json!({ "share": 100, "cohort": { "dx": "dx9" } }))
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(t.call("POST", "/v1/beta/ded/build", None, Some(act("build"))).await.1["build"].as_i64(), Some(1));
    let out_of_share = (1..=100).find(|s| !crate::beta_health::in_share(&oni.global_id(), 3, *s)).unwrap();
    admin_call(&r, "POST", "/api/beta/ded/builds/3/rollout", &cookie, Some(json!({ "share": out_of_share }))).await;
    assert_eq!(
        t.call("POST", "/v1/beta/ded/build", None, Some(act("build"))).await.1["build"].as_i64(),
        Some(1),
        "not in the share yet"
    );
    // The rollout's time passes without a pull: everyone.
    t.c.beta_rollouts(now + 25 * 3600).await.unwrap();
    assert_eq!(t.call("POST", "/v1/beta/ded/build", None, Some(act("build"))).await.1["build"].as_i64(), Some(3));
}

/// 0.5.7's BP21 and BP22: a release candidates' programme has no test server; every server's
/// build rules carry its builds and members; a member wears the tester badge if they choose; the
/// credits list who agreed to be named.
#[tokio::test]
async fn release_candidates_play_live_for_their_testers_and_testers_are_credited() {
    let t = start("beta-rc").await;
    let r = admin_router(&t);
    let a = t.join("server-a").await;
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let beta_key = identity::Identity::generate();
    beta::add_beta_key(beta_key.global_id());
    let oni = identity::Identity::generate();
    t.changes(&a, json!([link(&oni, "server-a", "Oni")])).await;
    let with_server = json!({ "id": "rc", "name": "Release candidates", "state": "open", "capacity": 20, "server_id": "server-a", "live": true });
    assert_eq!(
        admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(with_server)).await.0,
        StatusCode::BAD_REQUEST,
        "no test server"
    );
    let rc = json!({ "id": "rc", "name": "Release candidates", "state": "open", "capacity": 20, "live": true });
    assert_eq!(admin_call(&r, "POST", "/api/beta/programmes", &cookie, Some(rc)).await.0, StatusCode::OK);
    let answers = json!({ "why": "testing", "dx": "dx11", "os": "windows", "terms": true, "credit": true }).to_string();
    let time = identity::now();
    let ask = json!({ "identity": oni.global_id(), "time": time, "answers": answers,
                      "signature": oni.sign(&identity::beta_request_message("coordinator.test", time, "rc", &answers)) });
    t.call("POST", "/v1/beta/rc/request", None, Some(ask)).await;
    let (_, v) = admin_call(&r, "GET", "/api/beta/rc/requests?state=pending", &cookie, None).await;
    let rid = v["requests"][0]["id"].as_i64().unwrap();
    admin_call(&r, "POST", &format!("/api/beta/requests/{rid}"), &cookie, Some(json!({ "approve": true }))).await;
    let dll = "cd".repeat(32);
    let m = json!({ "programme": "rc", "build": 1, "version": "0.5.7-rc.1", "domain": "scbl.example.org",
                    "files": [{ "path": "src/SYSTEM/uplay_r1_loader.dll", "sha256": dll, "size": 1000, "kind": "dll" }],
                    "game_files": [{ "name": "Blacklist_DX11_game.exe", "sha256": "ef".repeat(32) }] })
    .to_string();
    let publish = json!({ "signature": beta_key.sign(&identity::beta_manifest_message(m.as_bytes())), "manifest": m });
    assert_eq!(admin_call(&r, "POST", "/api/beta/rc/builds", &cookie, Some(publish)).await.0, StatusCode::OK);
    // Every server's answer: the rc's build and its testers.
    let (_, v) = t
        .call("POST", "/v1/heartbeat", Some(&a), Some(json!({ "name": "server-a", "host": "server-a", "listed": true })))
        .await;
    let rules = &v["clients"]["rc"];
    assert_eq!((rules["builds"].clone(), rules["members"].clone()), (json!([dll]), json!([oni.global_id()])), "{v}");
    assert_eq!(rules["beta_files"], json!(["uplay_r1_loader.dll"]));
    assert!(v["beta"].is_null(), "not a beta's test server");

    // The badge: Oni's choice, from the member list.
    assert!(t.c.beta_testers().await.is_empty());
    let badge = |on: i64| {
        let time = identity::now();
        json!({ "identity": oni.global_id(), "time": time, "value": on,
                "signature": oni.sign(&identity::beta_action_message("coordinator.test", time, "rc", "badge", &on.to_string())) })
    };
    assert_eq!(t.call("POST", "/v1/beta/rc/badge", None, Some(badge(1))).await.0, StatusCode::OK);
    assert!(t.c.beta_testers().await.contains(&oni.global_id()));
    // Every server hears who wears it with its pulse: its overlays show it on friend lists too.
    let (_, v) = t.call("POST", "/v1/pulse", Some(&a), Some(json!({ "players": { "online": 1 }, "counters": {} }))).await;
    assert_eq!(v["testers"], json!([oni.global_id()]), "{v}");
    // The credits: Oni played and agreed to be named.
    sqlx::query("UPDATE beta_members SET last_seen = ? WHERE identity = ?")
        .bind(identity::now())
        .bind(oni.global_id())
        .execute(&t.c.pool)
        .await
        .unwrap();
    let (_, v) = admin_call(&r, "GET", "/api/beta/rc/credits?since=0", &cookie, None).await;
    assert_eq!(v["names"], json!(["Oni"]), "{v}");
    assert_eq!(t.call("POST", "/v1/beta/rc/badge", None, Some(badge(0))).await.0, StatusCode::OK);
    assert!(t.c.beta_testers().await.is_empty());
}

/// Home (the admin redesign): each day's players, play time, new players, crashes and joins;
/// the last day's fair-play signals and crash places; and the search box finds a player, their
/// report and a crash place.
#[tokio::test]
async fn home_shows_the_network_day_by_day_and_search_finds_across_kinds() {
    let t = start("admin-home").await;
    let r = admin_router(&t);
    let cookie = admin_cookie(&t, "admin1", 3600).await;
    let _a = t.join("server-a").await;
    sqlx::query("INSERT INTO players (server_id, id, name, updated_at) VALUES ('server-a', 7, 'Oni', 0)")
        .execute(&t.c.pool)
        .await
        .unwrap();
    let now = identity::now();
    let today = now - now.rem_euclid(86_400);
    for (server, day, player, minutes) in [("server-a", today, "7", 30), ("server-a", today, "8", 10), ("server-a", today - 86_400, "7", 5)] {
        sqlx::query("INSERT INTO daily_players (server_id, day, player, minutes) VALUES (?, ?, ?, ?)")
            .bind(server)
            .bind(day)
            .bind(player)
            .bind(minutes)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO first_seen (server_id, player, day) VALUES ('server-a', '8', ?)")
        .bind(today)
        .execute(&t.c.pool)
        .await
        .unwrap();
    let at = now - 60;
    for (id, name, kind, detail) in [
        (1, "Oni", "crash", r#"{"place":"Blacklist_DX11_game.exe+0x113582"}"#),
        (2, "Oni", "join", r#"{"room_kind":"match"}"#),
        (3, "Tank", "join", r#"{"room_kind":"match","via":"migration"}"#),
        (4, "Tank", "join_failed", r#"{"room_kind":"match","code":"0xb08a1a05"}"#),
        (5, "Tank", "join_failed", r#"{"room_kind":"match","code":"0xcf964066"}"#),
        (6, "Oni", "fair_play", r#"{"check":"weapon"}"#),
        (7, "Tank", "fair_play", r#"{"check":"weapon"}"#),
        (8, "Kai", "signin_refused", r#"{"reason":"outdated"}"#),
    ] {
        sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', ?, ?, ?, 7, ?, ?, ?)")
            .bind(id)
            .bind(at)
            .bind(at)
            .bind(name)
            .bind(kind)
            .bind(detail)
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let (status, v) = admin_call(&r, "GET", "/api/home?days=2", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let days = v["days"].as_array().unwrap();
    assert_eq!(days.len(), 2);
    assert_eq!(
        (days[0]["day"].as_i64(), days[0]["players"].as_i64(), days[0]["minutes"].as_i64()),
        (Some(today - 86_400), Some(1), Some(5))
    );
    let d = &days[1];
    assert_eq!(
        (d["players"].as_i64(), d["minutes"].as_i64(), d["new_players"].as_i64()),
        (Some(2), Some(40), Some(1)),
        "{d}"
    );
    assert_eq!((d["crashes"].as_i64(), d["crash_players"].as_i64()), (Some(1), Some(1)), "{d}");
    // A host migration's join and the game's own refusal (full) aren't counted.
    assert_eq!((d["joined"].as_i64(), d["join_failed"].as_i64()), (Some(1), Some(1)), "{d}");
    assert_eq!(v["fair_play"], json!([{ "check": "weapon", "count": 2, "players": 2 }]));
    assert_eq!(v["crash_places"][0]["place"], "Blacklist_DX11_game.exe+0x113582");
    assert_eq!((v["outdated"]["refused"].as_i64(), v["outdated"]["not_back"].as_i64()), (Some(1), Some(1)));

    // The search box: the player, a report by them, a crash place (by its place or the player).
    sqlx::query(
        "INSERT INTO player_reports (id, server_id, created_at, received_at, player_id, player_name, problems, triggers, client, summary, comment, server_log)
         VALUES ('r1', 'server-a', ?, ?, 7, 'Oni', '[\"lag\"]', '[]', '{}', '{}', 'nobody could spawn', '')",
    )
    .bind(now)
    .bind(now)
    .execute(&t.c.pool)
    .await
    .unwrap();
    // Their timeline: their own events, newest first, without what games send all the time.
    sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', 20, ?, ?, 7, 'Oni', 'witness', '{}')")
        .bind(now)
        .bind(now)
        .execute(&t.c.pool)
        .await
        .unwrap();
    let (status, v) = admin_call(&r, "GET", "/api/players/server-a/7/timeline?days=1", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let kinds: Vec<&str> = v["events"].as_array().unwrap().iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(kinds.contains(&"crash") && kinds.contains(&"join") && kinds.contains(&"fair_play"), "{kinds:?}");
    assert!(!kinds.contains(&"witness"), "{kinds:?}");
    // The player's page has the reports they sent.
    let (_, v) = admin_call(&r, "GET", "/api/players/server-a/7", &cookie, None).await;
    assert_eq!(v["reports_sent"][0]["id"], "r1", "{v}");
    let (status, v) = admin_call(&r, "GET", "/api/search?q=oni", &cookie, None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["players"][0]["name"], "Oni", "{v}");
    assert_eq!(v["reports"][0]["id"], "r1");
    assert_eq!(v["crashes"][0]["place"], "Blacklist_DX11_game.exe+0x113582");
    let (_, v) = admin_call(&r, "GET", "/api/search?q=0x113582", &cookie, None).await;
    assert_eq!(v["crashes"].as_array().map(Vec::len), Some(1), "{v}");
    assert!(v["players"].as_array().unwrap().is_empty());
    let (_, v) = admin_call(&r, "GET", "/api/search?q=%25", &cookie, None).await;
    assert!(v["reports"].as_array().unwrap().is_empty(), "% is itself, not everything: {v}");
}

/// A bug report opens at its own match's recording, never a later match's: in 0.5.7's gamebox
/// run a report whose match recording never came was given one sent three hours later.
#[tokio::test]
async fn a_bug_report_takes_only_its_own_matchs_recording() {
    let t = start("report-recording").await;
    let a = t.join("server-a").await;
    let now = identity::now();
    let at = now - 3 * 3600;
    let rec = |id: u64, sent: i64, started: i64| {
        json!({ "id": id, "at": sent, "last_at": sent, "player": 11, "name": "Viper", "kind": "recording",
            "detail": { "id": format!("{id:016x}"), "map": "ADV_01", "seconds": 600, "started": started }, "count": 1 })
    };
    // A later match's only (started after the report): none.
    let later = json!({ "events": [rec(1, now - 60, now - 700)] });
    assert_eq!(t.call("POST", "/v1/events", Some(&a), Some(later)).await.0, StatusCode::OK);
    assert_eq!(t.c.beta_report_recording("server-a", 11, at).await.unwrap(), None);
    // Its own (started before it, sent after): that one.
    let own = json!({ "events": [rec(2, at + 300, at - 500)] });
    assert_eq!(t.call("POST", "/v1/events", Some(&a), Some(own)).await.0, StatusCode::OK);
    assert_eq!(t.c.beta_report_recording("server-a", 11, at).await.unwrap().as_deref(), Some("0000000000000002"));
}

/// A game that ended with a crash's exit code and left no crash record (0.5.9): a crash of kind
/// `exit_code` on the Crashes page and in Home's day, not once more for a run whose record came.
#[tokio::test]
async fn a_crash_exit_code_with_no_record_is_a_crash_of_its_own() {
    let t = start("exit-code-crash").await;
    let _a = t.join("server-a").await;
    let now = identity::now();
    let report = |id: &'static str, player: i64, at: i64, triggers: &'static str, code: &'static str| {
        let pool = t.c.pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO player_reports (id, server_id, created_at, received_at, player_id, player_name, problems, triggers, client, summary, comment, server_log, status)
                 VALUES (?1, 'server-a', ?2, ?2, ?3, 'Someone', '[]', ?4, ?5, '{}', '', '', 'auto')",
            )
            .bind(id)
            .bind(at)
            .bind(player)
            .bind(triggers)
            .bind(json!({ "launcher": "0.5.8", "exit_code": code }).to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    // The beta log and the player's answer from one close.
    report("x1", 7, now - 600, r#"["auto","beta"]"#, "0xC0000409").await;
    report("x2", 7, now - 595, r#"["exit_code"]"#, "0xC0000409").await;
    // A report from Settings, long after: its exit may be any run's.
    report("x3", 7, now - 100, r#"["manual"]"#, "0xC0000005").await;
    // A run whose game sent its crash record: counted once, there.
    report("x4", 8, now - 300, r#"["exit_code"]"#, "0xC0000005").await;
    sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', 901, ?1, ?1, 8, 'Other', 'crash', ?2)")
        .bind(now - 60)
        .bind(json!({ "at": now - 320, "place": "Blacklist_DX11_game.exe+0x1234", "kind": "exception", "fatal": true, "release": "0.5.8" }).to_string())
        .execute(&t.c.pool)
        .await
        .unwrap();
    // A silent end for player 7 is not a crash record and doesn't account for their exit code.
    sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', 902, ?1, ?1, 7, 'Someone', 'crash', ?2)")
        .bind(now - 400)
        .bind(
            json!({ "at": now - 500, "place": "Blacklist_DX11_game.exe", "kind": "silent_end", "fatal": true,
            "code": "the log just stopped, exit code not known", "doing": "ran 299 s", "release": "0.5.9" })
            .to_string(),
        )
        .execute(&t.c.pool)
        .await
        .unwrap();
    let exits = t.c.exit_crashes(now - 86_400).await.unwrap();
    assert_eq!(exits.len(), 1, "the silent end doesn't suppress the exit code report: {exits:?}");
    let v = t.c.crashes_view(7).await.unwrap();
    assert_eq!((v["crashes"].as_i64(), v["exit_only"].as_i64(), v["players"].as_u64()), (Some(2), Some(1), Some(2)), "{v}");
    assert_eq!(v["silent_ends"]["count"].as_i64(), Some(1), "{v}");
    let g = v["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["signature"] == "exit code 0xC0000409")
        .expect("its own group");
    assert_eq!((g["kind"].as_str(), g["count"].as_i64(), g["fatal"].as_i64()), (Some("exit_code"), Some(1), Some(1)));
    assert_eq!(g["latest"]["code"], "0xC0000409 stack buffer overrun or fail-fast");
    let home = t.c.home(1, now).await.unwrap();
    assert_eq!(home["days"][0]["exit_crashes"].as_u64(), Some(1), "{home}");
    assert_eq!(home["days"][0]["crash_players"].as_u64(), Some(2), "the exit-code crash's player counts too: {home}");
}

/// A silent end (0.5.9's F8: the log just stopped) next to a crash: the Crashes page lists it on
/// its own, never as a group named after the game's executable, and Home's crash count and the
/// admin search's crash places leave it out.
#[tokio::test]
async fn a_silent_end_is_not_counted_as_a_crash() {
    let t = start("silent-end").await;
    let _a = t.join("server-a").await;
    let now = identity::now();
    let event = |id: i64, player: i64, name: &'static str, detail: Value| {
        let pool = t.c.pool.clone();
        async move {
            sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', ?1, ?2, ?2, ?3, ?4, 'crash', ?5)")
                .bind(id)
                .bind(now - 60)
                .bind(player)
                .bind(name)
                .bind(detail.to_string())
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    event(
        901,
        8,
        "Other",
        json!({ "at": now - 320, "place": "Blacklist_DX11_game.exe+0x1234", "kind": "exception", "fatal": true, "release": "0.5.9" }),
    )
    .await;
    event(
        902,
        7,
        "shimo",
        json!({ "at": now - 300, "place": "Blacklist_DX11_game.exe", "kind": "silent_end", "fatal": true,
            "code": "the log just stopped, exit code not known", "doing": "ran 299 s", "release": "0.5.9" }),
    )
    .await;
    let v = t.c.crashes_view(7).await.unwrap();
    assert_eq!(v["crashes"].as_i64(), Some(1), "{v}");
    let groups = v["groups"].as_array().unwrap();
    assert!(
        !groups.iter().any(|g| g["signature"].as_str().is_some_and(|s| s.to_ascii_lowercase().ends_with(".exe"))),
        "{v}"
    );
    assert_eq!(v["silent_ends"]["count"].as_i64(), Some(1), "{v}");
    assert_eq!(v["silent_ends"]["by_place"][0]["what"], "Blacklist_DX11_game.exe");
    let home = t.c.home(1, now).await.unwrap();
    assert_eq!(home["days"][0]["crashes"].as_i64(), Some(1), "{home}");
    let found = t.c.admin_search("Blacklist").await.unwrap();
    let places: Vec<&str> = found["crashes"].as_array().unwrap().iter().filter_map(|c| c["place"].as_str()).collect();
    assert_eq!(places, vec!["Blacklist_DX11_game.exe+0x1234"], "{found}");
}

/// A public match the matchmaking server hid as letting nobody in (0.5.9's `unjoinable`): the
/// coordinator takes the event, and it's an alert while the room stays hidden, not after it's
/// back or its time is up.
#[tokio::test]
async fn a_match_that_lets_nobody_in_is_an_alert_while_hidden() {
    let t = start("unjoinable").await;
    let _a = t.join("server-a").await;
    let now = identity::now();
    let event = |id: i64, at: i64, detail: Value| json!({ "events": [{ "id": id, "at": at, "last_at": at, "player": 7, "name": "Host", "kind": "unjoinable", "detail": detail, "count": 1 }] });
    let alerted = |t: &Test| {
        let c = Arc::clone(&t.c);
        async move { c.conditions().await.unwrap().into_iter().filter(|c| c.0 == "unjoinable").collect::<Vec<_>>() }
    };
    assert!(alerted(&t).await.is_empty());
    let hidden = |room: i64| json!({ "room": room, "hidden": true, "failures": 4, "networks": 3, "secs": 161, "for": 600 });
    assert_eq!(
        t.c.record_events_up_to("server-a", &event(1, now - 60, hidden(1783)), 1000).await.unwrap(),
        1,
        "a kind the coordinator takes"
    );
    let found = alerted(&t).await;
    assert_eq!(found.len(), 1);
    assert!(found[0].3.contains("1 public match on") && found[0].3.contains("room 1783"), "{}", found[0].3);
    assert!(!found[0].3.contains("Host"), "no player's name in the alert");
    // An older one whose time is up isn't.
    t.c.record_events_up_to("server-a", &event(2, now - 700, hidden(1700)), 1000).await.unwrap();
    let one = std::collections::BTreeSet::from([1783]);
    assert_eq!(t.c.unjoinable_now(now).await.unwrap().get("server-a"), Some(&one));
    // Repeated hidden events for the same server and room count once.
    t.c.record_events_up_to("server-a", &event(4, now - 30, hidden(1783)), 1000).await.unwrap();
    assert_eq!(t.c.unjoinable_now(now).await.unwrap().get("server-a"), Some(&one));
    let found = alerted(&t).await;
    assert_eq!(found.len(), 1);
    assert!(found[0].3.contains("1 public match on") && found[0].3.contains("room 1783"), "{}", found[0].3);
    // Back in searches: no alert.
    t.c.record_events_up_to("server-a", &event(3, now - 10, json!({ "room": 1783, "hidden": false, "why": "joined" })), 1000)
        .await
        .unwrap();
    assert!(alerted(&t).await.is_empty());
}

/// An exit-code crash after the game said it was closing is at exit: listed apart (not in the
/// groups, exit_only or Home's crash counts).
#[tokio::test]
async fn an_exit_code_crash_after_closing_is_at_exit() {
    let t = start("exit-code-at-exit").await;
    let _a = t.join("server-a").await;
    let now = identity::now();
    sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', 1, ?1, ?1, 7, 'Host', 'signout', ?2)")
        .bind(now - 130)
        .bind(json!({ "how": "closing" }).to_string())
        .execute(&t.c.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO player_reports (id, server_id, created_at, received_at, player_id, player_name, problems, triggers, client, summary, comment, server_log, status)
         VALUES ('c1', 'server-a', ?1, ?1, 7, 'Host', '[]', '[\"exit_code\"]', ?2, '{}', '', '', 'auto')",
    )
    .bind(now - 100)
    .bind(json!({ "launcher": "0.5.8", "exit_code": "0xC0000409" }).to_string())
    .execute(&t.c.pool)
    .await
    .unwrap();
    let v = t.c.crashes_view(7).await.unwrap();
    assert_eq!(v["exit_only"].as_i64(), Some(0), "{v}");
    assert!(
        !v["groups"].as_array().unwrap().iter().any(|g| g["signature"] == "exit code 0xC0000409"),
        "an at-exit crash isn't a group: {v}"
    );
    let at_exit = v["at_exit"].as_array().unwrap().iter().find(|x| x["place"] == "exit code 0xC0000409").expect("at_exit");
    assert_eq!(at_exit["count"].as_i64(), Some(1), "{v}");
    let home = t.c.home(1, now).await.unwrap();
    assert_eq!(home["days"][0]["exit_crashes"].as_u64(), Some(0), "{home}");
}

/// Three players hitting the same exit-code-only crash in a day raise the crash alert.
#[tokio::test]
async fn an_exit_code_crash_hitting_three_players_alerts() {
    let t = start("exit-code-alert").await;
    let _a = t.join("server-a").await;
    let now = identity::now();
    for i in 0..3 {
        let id = format!("e{i}");
        sqlx::query(
            "INSERT INTO player_reports (id, server_id, created_at, received_at, player_id, player_name, problems, triggers, client, summary, comment, server_log, status)
             VALUES (?1, 'server-a', ?2, ?2, ?3, ?4, '[]', '[\"exit_code\"]', ?5, '{}', '', '', 'auto')",
        )
        .bind(&id)
        .bind(now - 100 - i)
        .bind(i + 1)
        .bind(format!("P{}", i + 1))
        .bind(json!({ "launcher": "0.5.8", "exit_code": "0xC0000409" }).to_string())
        .execute(&t.c.pool)
        .await
        .unwrap();
    }
    let conditions = t.c.crash_conditions().await.unwrap();
    let found = conditions
        .iter()
        .find(|(kind, sig, ..)| kind == "crash" && sig == "exit code 0xC0000409")
        .unwrap_or_else(|| panic!("an alert for the exit-code crash: {conditions:?}"));
    assert_eq!(found.2, "warn");
    assert!(found.3.contains("3 players"), "{}", found.3);
}

/// A silent end whose event omits `place` is kept (the game isn't named), not dropped.
#[tokio::test]
async fn a_silent_end_without_a_place_is_kept() {
    let t = start("silent-end-no-place").await;
    let _a = t.join("server-a").await;
    let now = identity::now();
    sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', 1, ?1, ?1, 7, 'shimo', 'crash', ?2)")
        .bind(now - 60)
        .bind(
            json!({ "at": now - 300, "kind": "silent_end", "fatal": true, "code": "the log just stopped, exit code not known",
            "doing": "ran 299 s", "release": "0.5.9" })
            .to_string(),
        )
        .execute(&t.c.pool)
        .await
        .unwrap();
    let v = t.c.crashes_view(7).await.unwrap();
    assert_eq!(v["silent_ends"]["count"].as_i64(), Some(1), "{v}");
    assert_eq!(v["silent_ends"]["by_place"][0]["what"], "game not named");
}

/// The player timeline marks noise for both kinds: the permanent ones (`noise()`) and the
/// pre-0.5.6 co-op character states (`noise_at()`).
#[tokio::test]
async fn a_players_timeline_marks_noise_for_both_noise_kinds() {
    let t = start("timeline-noise").await;
    let _a = t.join("server-a").await;
    let threshold = 1_795_658_400;
    let now = threshold + 3 * 86_400;
    let old_pawn = threshold - 1;
    let old_weapon = now - 60;
    let real_weapon = now - 30;
    for (id, at, check, detail) in [
        (1, old_pawn, "pawn", "own character: m_bStateInvisible"),
        (
            2,
            old_weapon,
            "weapon",
            "live weapons with a cheat switch on: m_bUnlimitedAmmo on 1 weapon (ADV_Merc_LMG_U100)",
        ),
        (3, real_weapon, "weapon", "own weapon with a cheat switch on: m_bNoReloadNecessary (ADV_Spy_SMG_U45)"),
    ] {
        sqlx::query("INSERT INTO session_events (server_id, id, at, last_at, player, name, kind, detail) VALUES ('server-a', ?, ?, ?, 7, 'Viper', 'fair_play', ?)")
            .bind(id)
            .bind(at)
            .bind(at)
            .bind(json!({ "check": check, "detail": detail, "value": 1.0, "wine": false }).to_string())
            .execute(&t.c.pool)
            .await
            .unwrap();
    }
    let v = t.c.player_timeline("server-a", 7, 7, now).await.unwrap();
    let events = v["events"].as_array().unwrap();
    let noise_of = |at: i64| events.iter().find(|e| e["at"].as_i64() == Some(at)).unwrap_or_else(|| panic!("no event at {at}: {v}"))["noise"].clone();
    assert!(noise_of(old_pawn).as_str().is_some_and(|s| s.contains("co-op's own states")), "{v}");
    assert!(noise_of(old_weapon).as_str().is_some_and(|s| s.contains("another character's gun")), "{v}");
    assert!(noise_of(real_weapon).is_null(), "{v}");
}

#[tokio::test]
async fn the_crashes_page_looks_back_only_the_live_window() {
    let t = start("crashes-window").await;
    let v = t.c.crashes_view(30).await.unwrap();
    assert_eq!(v["days"], 14);
}
