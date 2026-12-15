//! The relay the game uses (global matchmaking, G1 item 3). A network's matchmaking server
//! offers its relays in `/api/info` (one near each region's players); the launcher pings each
//! helper as the game will reach it and has the game use the nearest (`networking.nat_host`
//! in uplay.toml). A server that offers none (every server before the matchmaking one) keeps
//! its own helper, as before.
//!
//! The server's list and the pick are kept for [`KEPT_FOR`], so a start doesn't wait on them
//! twice. Each server's list is also saved ([`CACHE_FILE`]) and used when the server doesn't
//! answer: a player whose route to the matchmaking server fails is the one who signs in through
//! a relay (0.5.5's SR), and the relays are known only from that server.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use setup::directory::Helper;

/// How long a server's relays and the pick among them are kept.
const KEPT_FOR: Duration = Duration::from_secs(600);
/// How long each helper's answer is waited for.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long the server's list is waited for at a start.
const INFO_TIMEOUT: Duration = Duration::from_secs(3);
/// Pings within this of the best count as the same: the server's order (busiest first) wins.
const TIE: u32 = 15;
/// Each server's last list of relays, in the launcher's data folder.
pub const CACHE_FILE: &str = "relays-cache.json";
/// How long a saved list is used when the server doesn't answer.
const SAVED_FOR: i64 = 30 * 24 * 3600;
/// The most servers whose lists are saved.
const MAX_SAVED: usize = 16;
/// Guards the cache file's read-modify-write, so two saves can't lose each other.
static CACHE_LOCK: Mutex<()> = Mutex::new(());

/// One server's relays, as saved.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
struct Saved {
    server: String,
    /// Unix seconds.
    at: i64,
    relays: Vec<Helper>,
}

fn read_saved(dir: &std::path::Path) -> Vec<Saved> {
    std::fs::read(dir.join(CACHE_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Keeps `relays` as `server`'s last list.
fn save(dir: &std::path::Path, server: &str, relays: &[Helper], now: i64) {
    let _guard = CACHE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut all = read_saved(dir);
    all.retain(|s| s.server != server);
    if !relays.is_empty() {
        all.insert(
            0,
            Saved {
                server: server.to_string(),
                at: now,
                relays: relays.to_vec(),
            },
        );
        all.truncate(MAX_SAVED);
    }
    if let Ok(json) = serde_json::to_vec(&all) {
        let _ = std::fs::create_dir_all(dir);
        let _ = setup::write_atomic(&dir.join(CACHE_FILE), &json);
    }
}

/// `server`'s last list, when it's no older than [`SAVED_FOR`].
fn saved(dir: &std::path::Path, server: &str, now: i64) -> Option<Vec<Helper>> {
    read_saved(dir).into_iter().find(|s| s.server == server && now - s.at < SAVED_FOR).map(|s| s.relays)
}

/// The relay picked: where the game reaches its helper, and the port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    /// The relay's id (the coordinator's for it too).
    pub id: String,
    pub host: String,
    pub port: u16,
    pub name: String,
    pub ms: u32,
    /// Every relay's address range ("IP:first-last"), for the game to reach players at them.
    pub ranges: Vec<String>,
    /// Each relay that answered, by id, and its round trip ("id:ms"), for the game's sign-in.
    pub pings: Vec<String>,
}

type Kept = HashMap<String, (Instant, Option<Picked>)>;
static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Mutex::default);

fn kept() -> std::sync::MutexGuard<'static, Kept> {
    KEPT.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The relay nearest the player among those `server` offers, or None to keep the server's
/// own helper (it offers none, or none answered).
pub fn pick_for(server: &str) -> Option<Picked> {
    crate::services::rt().block_on(pick(server.to_string()))
}

/// [`pick_for`], from async code: the server menu shows the picked relay's ping as the
/// server's, since the game's traffic goes there, not to the matchmaking server.
pub async fn pick(server: String) -> Option<Picked> {
    if let Some((at, picked)) = kept().get(&server) {
        if at.elapsed() < KEPT_FOR {
            return picked.clone();
        }
    }
    measured(server).await.1
}

/// Measures `server`'s relays now, as a start does when nothing is kept (Settings › Network's
/// Test again): the pick is kept for the next start, the same pick a start would make.
pub async fn measure(server: String) -> Listing {
    measured(server).await.0
}

/// The server's relays, pinged, and the pick among them; both kept.
async fn measured(server: String) -> (Listing, Option<Picked>) {
    let asked = server.clone();
    let answer = tokio::task::spawn_blocking(move || setup::server_info::fetch(&asked, INFO_TIMEOUT).map(|i| i.relays))
        .await
        .ok()
        .flatten();
    let now = identity::now();
    let answered = answer.is_some();
    let relays = match (answer, setup::app_data_dir()) {
        (Some(relays), Some(dir)) => {
            // An answer, even an empty one, replaces the saved list: a stale list mustn't
            // come back when the server later doesn't answer.
            save(&dir, &server, &relays, now);
            relays
        }
        (Some(relays), None) => relays,
        // No answer: the relays it offered last (a player whose route to it fails).
        (None, Some(dir)) => {
            let last = saved(&dir, &server, now).unwrap_or_default();
            if !last.is_empty() {
                tracing::info!("relay: {server} didn't answer; its {} relays as it last offered them", last.len());
            }
            last
        }
        (None, None) => Vec::new(),
    };
    let from = match (answered, relays.is_empty()) {
        (true, _) => Source::Server,
        (false, false) => Source::Saved,
        (false, true) => Source::Nowhere,
    };
    let pings = if relays.is_empty() { Vec::new() } else { ping_all(&relays).await };
    // Always the nearest: players don't choose a relay (a far one would only make their own
    // connection worse).
    let picked = nearest(&relays, &pings).map(|i| Picked {
        id: relays[i].id.clone(),
        host: setup::directory::helper_host(&relays[i]),
        port: relays[i].port,
        name: shown_name(&relays[i]),
        ms: pings[i].unwrap_or(0),
        ranges: relays.iter().map(|r| format!("{}:{}-{}", r.ip, r.ports.0, r.ports.1)).collect(),
        pings: relays.iter().zip(&pings).filter_map(|(r, ms)| Some(format!("{}:{}", r.id, (*ms)?))).collect(),
    });
    match &picked {
        Some(p) => tracing::info!("relay: {} ({}:{}, {} ms) of {} offered by {server}", p.name, p.host, p.port, p.ms, relays.len()),
        None if !relays.is_empty() => tracing::warn!("relay: none of the {} relays {server} offers answered; its own helper", relays.len()),
        None => {}
    }
    let listing = Listing {
        at: now,
        from,
        relays: relays
            .iter()
            .zip(&pings)
            .map(|(r, ms)| Listed {
                id: r.id.clone(),
                name: shown_name(r),
                region: r.region.clone(),
                host: setup::directory::helper_host(r),
                ms: *ms,
            })
            .collect(),
        picked: picked.as_ref().map(|p| p.id.clone()),
    };
    kept().insert(server.clone(), (Instant::now(), picked.clone()));
    listings().insert(server, listing.clone());
    (listing, picked)
}

fn shown_name(r: &Helper) -> String {
    if r.name.is_empty() {
        r.id.clone()
    } else {
        r.name.clone()
    }
}

/// Each helper's round trip, probed as the game probes it (its address, its port), side by side.
async fn ping_all(relays: &[Helper]) -> Vec<Option<u32>> {
    let probes: Vec<_> = relays
        .iter()
        .map(|r| {
            let (ip, port) = (r.ip.to_string(), r.port);
            tokio::spawn(async move {
                let started = Instant::now();
                match tokio::time::timeout(PROBE_TIMEOUT, crate::network::probe_helper(&ip, port)).await {
                    Ok(Ok(_)) => Some(u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)),
                    _ => None,
                }
            })
        })
        .collect();
    let mut pings = Vec::with_capacity(probes.len());
    for probe in probes {
        pings.push(probe.await.ok().flatten());
    }
    pings
}

/// The relay to use: the lowest ping, the first in the server's order among those within
/// [`TIE`] of it; None when none answered.
fn nearest(relays: &[Helper], pings: &[Option<u32>]) -> Option<usize> {
    let best = pings.iter().flatten().min()?;
    (0..relays.len()).find(|&i| pings[i].is_some_and(|ms| ms <= best.saturating_add(TIE)))
}

/// Where a server's relays were last read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The server's answer.
    Server,
    /// It didn't answer: the list it gave last, saved on this PC.
    Saved,
    /// It didn't answer, and no list of its is saved.
    Nowhere,
}

/// A server's relays as last measured (at a start, the server menu's pings, or Settings ›
/// Network's Test again): Settings shows them, a report carries them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// Unix seconds.
    pub at: i64,
    pub from: Source,
    /// In the server's order (busiest first).
    pub relays: Vec<Listed>,
    /// The relay picked, by id; None: the server's own helper.
    pub picked: Option<String>,
}

/// One relay in a [`Listing`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub name: String,
    pub region: String,
    /// Where the game reaches it (to know the one a running game uses; never shown).
    pub host: String,
    /// Its round trip; None: no answer.
    pub ms: Option<u32>,
}

static LISTINGS: LazyLock<Mutex<HashMap<String, Listing>>> = LazyLock::new(Mutex::default);

fn listings() -> std::sync::MutexGuard<'static, HashMap<String, Listing>> {
    LISTINGS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `server`'s relays as last measured in this run of the launcher.
pub fn last(server: &str) -> Option<Listing> {
    listings().get(server).cloned()
}

/// How the game uses the relays, for the one the list marks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Use {
    /// The game is running: the helper it was started with (None: the server's own), and
    /// whether it goes through the server's tunnel over HTTPS.
    Running { nat_host: Option<String>, tunnel: bool },
    /// It isn't: whether the next start goes through HTTPS anyway (Always go through HTTPS).
    Next { tunnel: bool },
}

/// A relay's marker in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    /// The running game's relay.
    InUse,
    /// The one the next start uses.
    Picked,
    /// Within [`TIE`] of the best, as the marked one is.
    Tied,
    None,
}

impl Tag {
    pub fn text(self) -> &'static str {
        match self {
            Tag::InUse => "in use",
            Tag::Picked => "picked",
            Tag::Tied => "tied",
            Tag::None => "",
        }
    }
}

/// One line of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub region: String,
    pub ms: Option<u32>,
    pub tag: Tag,
}

/// What Settings › Network's Relays card shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Card {
    /// Not measured yet in this run of the launcher.
    NotMeasured,
    /// The server offers no relays.
    OwnOnly,
    /// The server didn't answer, and no list of its is saved.
    Unreachable,
    /// Through the tunnel, and no relay answered over UDP: nothing to show for them.
    Tunnel,
    /// The relays, nearest first, and what to say under them.
    List { rows: Vec<Row>, notes: Vec<&'static str> },
}

pub const EXPLAIN: &str = "The nearest relay is chosen automatically at each start. Relays within 15 ms of the best count as tied, and the server's order (busiest first) decides between them. The list is measured when the game starts, or with Test again.";
pub const OWN_ONLY: &str = "This server has its own relay only: the game always uses it.";
pub const UNREACHABLE: &str = "The server didn't answer, and there's no list of its relays saved on this PC. Test again when it's back.";
// The tunnel these texts name is the server's own (`Use`'s `tunnel`: no relay in it), which is
// only ever a WebSocket over HTTPS (hooks' tunnel.rs). The tunnel over UDP (0.5.8) is the one
// through a relay for sign-in (0.5.5's SR), where the card marks that relay in use instead.
pub const TUNNEL: &str =
    "Not measured: you're using the tunnel. The game goes through the server over HTTPS, and the relays can only be pinged over UDP, which gets no answer here.";
pub const SAVED: &str = "The server didn't answer: these are the relays it offered last time, saved on this PC.";
pub const NONE_ANSWERED: &str = "No relay answered: the game uses the server's own relay.";
pub const TUNNEL_CHOSEN: &str = "Always go through HTTPS is on: the game goes through the server over HTTPS, not through one of these relays.";
pub const RUNNING_TUNNEL: &str = "The game running now goes through the server over HTTPS, not through one of these relays.";
pub const RUNNING_OWN: &str = "The game running now uses the server's own relay, not one of these.";
pub const NOT_MEASURED: &str = "Not measured yet.";

/// A ping as the list shows it: "no answer" for none, never 0 ms.
pub fn ping_text(ms: Option<u32>) -> String {
    match ms {
        None => "no answer".into(),
        Some(0) => "<1 ms".into(),
        Some(ms) => format!("{ms} ms"),
    }
}

/// When a listing was measured, from `now` (Unix seconds).
pub fn measured_text(at: i64, now: i64) -> String {
    match (now - at).max(0) {
        s if s < 60 => "Measured just now.".into(),
        s if s < 3600 => format!("Measured {} min ago.", s / 60),
        s => format!("Measured {} h ago.", s / 3600),
    }
}

/// The relays nearest first (those that didn't answer last, in the server's order), the one
/// in use or picked marked, and those tied with the best marked when more than one is.
pub fn rows(l: &Listing, using: &Use) -> Vec<Row> {
    let marked: Option<(&str, Tag)> = match using {
        Use::Running { tunnel: true, .. } => None,
        Use::Running { nat_host: Some(h), .. } => l.relays.iter().find(|r| r.host == *h).map(|r| (r.id.as_str(), Tag::InUse)),
        Use::Running { nat_host: None, .. } | Use::Next { tunnel: true } => None,
        Use::Next { tunnel: false } => l.picked.as_deref().map(|id| (id, Tag::Picked)),
    };
    let tied: Vec<&str> = l
        .relays
        .iter()
        .filter_map(|r| r.ms)
        .min()
        .map(|best| {
            l.relays
                .iter()
                .filter(|r| r.ms.is_some_and(|ms| ms <= best.saturating_add(TIE)))
                .map(|r| r.id.as_str())
                .collect()
        })
        .unwrap_or_default();
    let mut rows: Vec<Row> = l
        .relays
        .iter()
        .map(|r| Row {
            id: r.id.clone(),
            name: r.name.clone(),
            region: r.region.clone(),
            ms: r.ms,
            tag: match marked {
                Some((id, tag)) if id == r.id => tag,
                _ if tied.len() > 1 && tied.contains(&r.id.as_str()) => Tag::Tied,
                _ => Tag::None,
            },
        })
        .collect();
    rows.sort_by_key(|r| (r.ms.is_none(), r.ms));
    rows
}

/// The card for `listing` (None: not measured yet) as the game uses the relays.
pub fn card(listing: Option<&Listing>, using: &Use) -> Card {
    let Some(l) = listing else { return Card::NotMeasured };
    if l.from == Source::Nowhere {
        return Card::Unreachable;
    }
    if l.relays.is_empty() {
        return Card::OwnOnly;
    }
    let tunnel = matches!(using, Use::Running { tunnel: true, .. } | Use::Next { tunnel: true });
    let answered = l.relays.iter().any(|r| r.ms.is_some());
    if tunnel && !answered {
        return Card::Tunnel;
    }
    let rows = rows(l, using);
    let mut notes = Vec::new();
    if l.from == Source::Saved {
        notes.push(SAVED);
    }
    match using {
        Use::Running { tunnel: true, .. } => notes.push(RUNNING_TUNNEL),
        Use::Running { .. } if !rows.iter().any(|r| r.tag == Tag::InUse) => notes.push(RUNNING_OWN),
        Use::Next { tunnel: true } => notes.push(TUNNEL_CHOSEN),
        _ if !answered => notes.push(NONE_ANSWERED),
        _ => {}
    }
    Card::List { rows, notes }
}

/// `server`'s relays as last measured, for a report: ids, regions and pings only.
pub fn report_block(server: &str) -> Option<String> {
    last(server).map(|l| report_text(&l, identity::now()))
}

fn report_text(l: &Listing, now: i64) -> String {
    let from = match l.from {
        Source::Server => "the server's list",
        Source::Saved => "the list saved on this PC (the server didn't answer)",
        Source::Nowhere => return "Relays: the server didn't answer and no list is saved".into(),
    };
    if l.relays.is_empty() {
        return "Relays: none offered (the server's own relay)".into();
    }
    let mut out = format!("Relays, measured {} s ago, from {from}:", (now - l.at).max(0));
    for r in &l.relays {
        let picked = if l.picked.as_deref() == Some(r.id.as_str()) { "\tpicked" } else { "" };
        let region = if r.region.is_empty() { "-" } else { r.region.as_str() };
        out.push_str(&format!("\n{}\t{region}\t{}{picked}", r.id, ping_text(r.ms)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server's relays are kept for when it doesn't answer, the newest list, for a while.
    #[test]
    fn a_servers_relays_are_kept_for_when_it_doesnt_answer() {
        let dir = std::env::temp_dir().join(format!("fe-relays-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(saved(&dir, "mm.example", 0), None);
        save(&dir, "mm.example", &[relay("syd")], 1000);
        save(&dir, "other.example", &[relay("fra")], 1000);
        save(&dir, "mm.example", &[relay("syd"), relay("fra")], 2000);
        let kept = saved(&dir, "mm.example", 2000 + 3600).unwrap();
        assert_eq!(kept.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["syd", "fra"], "the newest list");
        assert_eq!(saved(&dir, "mm.example", 2000 + SAVED_FOR), None, "too old");
        assert_eq!(saved(&dir, "other.example", 1000).unwrap()[0].id, "fra");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_answer_clears_the_saved_list() {
        let dir = std::env::temp_dir().join(format!("fe-relays-cache-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        save(&dir, "mm.example", &[relay("syd")], 1000);
        assert!(saved(&dir, "mm.example", 1000).is_some());
        save(&dir, "mm.example", &[], 2000);
        assert_eq!(saved(&dir, "mm.example", 2000), None, "the stale list is cleared");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn relay(id: &str) -> Helper {
        Helper {
            id: id.into(),
            name: String::new(),
            region: String::new(),
            host: String::new(),
            role: "relay".into(),
            ip: "1.2.3.4".parse().unwrap(),
            port: 21128,
            ports: (40000, 40999),
        }
    }

    #[test]
    fn the_nearest_relay_wins_and_near_ties_keep_the_servers_order() {
        let relays = [relay("na1"), relay("syd"), relay("eu1")];
        assert_eq!(nearest(&relays, &[Some(140), Some(30), Some(300)]), Some(1));
        assert_eq!(nearest(&relays, &[Some(40), Some(30), None]), Some(0), "within 15 ms: the server's order");
        assert_eq!(nearest(&relays, &[None, None, Some(250)]), Some(2), "the only one that answered");
        assert_eq!(nearest(&relays, &[None, None, None]), None, "none: the server's own helper");
        // The u32::MAX sentinel mustn't overflow the tie window.
        assert_eq!(nearest(&relays, &[Some(u32::MAX), Some(u32::MAX), None]), Some(0), "ties keep the server's order");
    }

    fn listed(id: &str, ms: Option<u32>) -> Listed {
        Listed {
            id: id.into(),
            name: id.to_uppercase(),
            region: "Somewhere".into(),
            host: format!("{id}.example.net"),
            ms,
        }
    }

    /// The server's order na1, syd, eu1, sgp, ca1: syd and sgp tied, syd picked by the order.
    fn listing(from: Source) -> Listing {
        let relays = vec![
            listed("na1", Some(140)),
            listed("syd", Some(30)),
            listed("eu1", None),
            listed("sgp", Some(40)),
            listed("ca1", Some(0)),
        ];
        Listing {
            at: 1000,
            from,
            relays,
            picked: Some("ca1".into()),
        }
    }

    fn order(rows: &[Row]) -> Vec<(&str, Tag)> {
        rows.iter().map(|r| (r.id.as_str(), r.tag)).collect()
    }

    #[test]
    fn the_list_is_nearest_first_with_no_answer_last_and_its_markers_truthful() {
        let mut l = listing(Source::Server);
        l.relays[4].ms = Some(200);
        l.picked = Some("syd".into());
        let next = rows(&l, &Use::Next { tunnel: false });
        assert_eq!(
            order(&next),
            [("syd", Tag::Picked), ("sgp", Tag::Tied), ("na1", Tag::None), ("ca1", Tag::None), ("eu1", Tag::None)],
            "nearest first, no answer last; the pick marked, the one tied with it too"
        );
        // Running: the relay it was started with is the one in use, even if no longer the nearest.
        let running = rows(
            &l,
            &Use::Running {
                nat_host: Some("na1.example.net".into()),
                tunnel: false,
            },
        );
        assert_eq!(order(&running)[2], ("na1", Tag::InUse));
        assert_eq!(order(&running)[0], ("syd", Tag::Tied), "the two within 15 ms still show as tied");
        // Started with the server's own helper, or the next start through HTTPS: nothing marked.
        let own = rows(&l, &Use::Running { nat_host: None, tunnel: false });
        assert!(own.iter().all(|r| matches!(r.tag, Tag::Tied | Tag::None)));
        let tunneled = rows(
            &l,
            &Use::Running {
                nat_host: Some("na1.example.net".into()),
                tunnel: true,
            },
        );
        assert!(tunneled.iter().all(|r| r.tag != Tag::InUse), "through HTTPS no relay is in use");
        assert!(tunneled.iter().all(|r| r.tag != Tag::Picked), "and no relay is picked");
        assert!(rows(&l, &Use::Next { tunnel: true }).iter().all(|r| r.tag != Tag::Picked));
        // A lone nearest: nothing tied.
        l.relays[3].ms = Some(90);
        assert_eq!(order(&rows(&l, &Use::Next { tunnel: false }))[1], ("sgp", Tag::None));
    }

    #[test]
    fn the_card_says_what_it_can_for_each_state() {
        let next = Use::Next { tunnel: false };
        assert_eq!(card(None, &next), Card::NotMeasured);
        let mut none = listing(Source::Server);
        none.relays.clear();
        none.picked = None;
        assert_eq!(card(Some(&none), &next), Card::OwnOnly, "a server with no relays");
        none.from = Source::Nowhere;
        assert_eq!(card(Some(&none), &next), Card::Unreachable);
        // The saved list, said so.
        let Card::List { rows, notes } = card(Some(&listing(Source::Saved)), &next) else {
            panic!()
        };
        assert_eq!(rows.len(), 5);
        assert_eq!(notes, [SAVED]);
        // None answered: through the tunnel, no wall of "no answer"; else said under the list.
        let mut silent = listing(Source::Server);
        silent.relays.iter_mut().for_each(|r| r.ms = None);
        silent.picked = None;
        assert_eq!(card(Some(&silent), &Use::Next { tunnel: true }), Card::Tunnel);
        assert_eq!(card(Some(&silent), &Use::Running { nat_host: None, tunnel: true }), Card::Tunnel);
        let Card::List { notes, .. } = card(Some(&silent), &next) else { panic!() };
        assert_eq!(notes, [NONE_ANSWERED]);
        // Answered, but the game goes through HTTPS or the server's own relay: said so.
        let Card::List { notes, .. } = card(Some(&listing(Source::Server)), &Use::Next { tunnel: true }) else {
            panic!()
        };
        assert_eq!(notes, [TUNNEL_CHOSEN]);
        let Card::List { notes, .. } = card(Some(&listing(Source::Server)), &Use::Running { nat_host: None, tunnel: false }) else {
            panic!()
        };
        assert_eq!(notes, [RUNNING_OWN]);
        let Card::List { notes, .. } = card(
            Some(&listing(Source::Server)),
            &Use::Running {
                nat_host: Some("syd.example.net".into()),
                tunnel: false,
            },
        ) else {
            panic!()
        };
        assert!(notes.is_empty());
    }

    #[test]
    fn pings_read_as_answers_or_no_answer_never_zero() {
        assert_eq!(ping_text(None), "no answer");
        assert_eq!(ping_text(Some(0)), "<1 ms");
        assert_eq!(ping_text(Some(38)), "38 ms");
        assert_eq!(measured_text(1000, 1030), "Measured just now.");
        assert_eq!(measured_text(1000, 1000 + 180), "Measured 3 min ago.");
        assert_eq!(measured_text(1000, 1000 + 7300), "Measured 2 h ago.");
    }

    #[test]
    fn a_report_carries_ids_regions_and_pings_in_the_servers_order() {
        let text = report_text(&listing(Source::Server), 1060);
        assert_eq!(
            text,
            "Relays, measured 60 s ago, from the server's list:\nna1\tSomewhere\t140 ms\nsyd\tSomewhere\t30 ms\neu1\tSomewhere\tno answer\nsgp\tSomewhere\t40 ms\nca1\tSomewhere\t<1 ms\tpicked"
        );
        let mut none = listing(Source::Server);
        none.relays.clear();
        assert_eq!(report_text(&none, 1060), "Relays: none offered (the server's own relay)");
    }
}
