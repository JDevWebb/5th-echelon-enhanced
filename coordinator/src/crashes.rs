//! The admin UI's Crashes page (the 0.5.0 crash work, item 4): every player's crashes and
//! freezes as their games sent them at their next start (`crash` session events), grouped by
//! where they happened, with how many players each hit, how often it ended the game, which
//! releases, the latest one's details (registers, the code there, callers, what the game was
//! doing) and the reports sent around it; and what the add-on's crash fixes did in players'
//! games (`crash_fixes` events): how often each kept a game going, and the builds where one
//! didn't go in.
//!
//! A report a player sent themselves (logs included, their choice) adds the crashes in its game
//! logs too (0.5.6's CT): crashes are sent at the next start only with diagnostics on, and a
//! report was often the only sign of them (Tea_bag's round-end crashes, 21-22 Nov). They're
//! `crash` events with the report's id in them, at negative ids (a server's own are positive),
//! and one the game sent as well, or another report carried (a log goes again as
//! `bl-tracing.prev.log`), counts once.
//!
//! An admin marks a group: `fixed` (in a release: crashes from that release or later show it
//! came back), `known` (nothing to do, an audio driver's say) or `watching`. A new crash, not
//! marked, that hits [`ALERT_PLAYERS`] players in a day is an alert, as is a fixed one seen
//! again since its fix.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;

use serde_json::json;
use serde_json::Value;

use crate::Coordinator;

/// What a group can be marked.
pub const STATUSES: &[&str] = &["fixed", "known", "watching"];
/// The longest the page looks back (events are kept 30 days).
const LONGEST_DAYS: i64 = 30;
/// A new crash this many players hit in a day is an alert.
pub(crate) const ALERT_PLAYERS: usize = 3;
/// A report sent this long after a crash by the same player is linked to it.
const REPORT_WITHIN: i64 = 3 * 3600;
/// The most players named, and reports linked, per group.
const MOST_NAMED: usize = 12;
/// The most crashes taken from one report's logs.
const MOST_FROM_A_REPORT: usize = 10;
/// A crash from a report and one the game sent this close together, at the same place, by the
/// same player, are one.
const SAME_CRASH_WITHIN: i64 = 120;
/// Two rows of one player at one place whose crash times are this close (seconds) are one
/// crash stored twice (a game sends a run's last five at each start).
const DUPLICATE_WITHIN: i64 = 2;
/// A teardown record counts as after a normal exit if the game said it was closing up to this
/// long before it (a player's clock is not the server's, so the window is wide) ...
const EXIT_BEFORE: i64 = 120;
/// ... or this long after.
const EXIT_AFTER: i64 = 300;
/// The setting that says the reports already here were read for crashes (once, on the first
/// start with CT).
const FROM_REPORTS_DONE: &str = "crashes_from_reports";

/// Whether a report's file is a game log the add-on writes.
pub(crate) fn is_game_log(name: &str) -> bool {
    matches!(name, "bl-tracing.log" | "bl-tracing.prev.log")
}

/// The event id of crash `n` from report `report`: negative, never a server's own, and the same
/// each time, so a report read twice adds nothing.
fn report_crash_id(report: &str, n: usize) -> i64 {
    use sha2::Digest as _;
    let h = sha2::Sha256::digest(format!("{report}/{n}").as_bytes());
    let v = i64::from_be_bytes([h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]]) & i64::MAX;
    -v.max(1)
}

/// The crashes in a report's game logs, as `crash` events' details (the fields the game server
/// gives one the game sent, and the report's id), oldest first, at most [`MOST_FROM_A_REPORT`]
/// (the latest).
pub(crate) fn crashes_in_logs(logs: &[String], report: &str, created_at: i64) -> Vec<(i64, Value)> {
    let short = |t: &str, max: usize| t.chars().filter(|c| !c.is_control()).take(max).collect::<String>();
    let parts = |text: &str, by: &str| text.split(by).map(str::trim).filter(|p| !p.is_empty()).take(16).map(|p| short(p, 190)).collect::<Vec<_>>();
    let mut found: Vec<hooks_config::crash_log::Crash> = logs.iter().flat_map(|l| hooks_config::crash_log::crashes(l)).filter(|c| valid_place(&c.place)).collect();
    found.sort_by_key(|c| c.at);
    found.dedup_by(|a, b| a.at == b.at && a.place == b.place && a.kind == b.kind);
    let skip = found.len().saturating_sub(MOST_FROM_A_REPORT);
    found
        .into_iter()
        .skip(skip)
        .map(|c| {
            let release = c.release.clone().unwrap_or_default();
            (
                c.at,
                json!({
                    "kind": c.kind.as_str(),
                    "at": c.at,
                    "code": short(&c.code, 120),
                    "place": short(&c.place, 120),
                    "stack": parts(&c.stack, ", "),
                    "registers": parts(&c.registers, "; "),
                    "callers": parts(&c.callers, ", "),
                    "doing": short(&c.doing, 190),
                    "fatal": c.fatal,
                    "release": short(&release, 32),
                    "release_from": if release.is_empty() { "" } else { "log" },
                    "reported_after_s": (created_at - c.at).max(0),
                    "report": report,
                }),
            )
        })
        .collect()
}

/// A release as `0.5.0` or `0.5.0-dev` (a dev build comes before its release).
fn release_key(r: &str) -> Option<(u32, u32, u32, bool)> {
    let (v, dev) = match r.split_once('-') {
        Some((v, _)) => (v, true),
        None => (r, false),
    };
    let mut parts = v.split('.').map(|p| p.parse::<u32>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??, !dev))
}

/// Whether `release` is `fixed_in` or later.
fn since_fix(release: &str, fixed_in: &str) -> bool {
    match (release_key(release), release_key(fixed_in)) {
        (Some(r), Some(f)) => r >= f,
        _ => false,
    }
}

/// A predicate on a `session_events` row of kind `crash` that leaves out the records Windows
/// makes as a game quits (thread teardown after "The game is closing"): for the readers that
/// count crash rows in SQL (the Home page, the beta's health), which don't have the Crashes
/// page's account of each player's exit.
pub(crate) const NOT_TEARDOWN: &str = "(COALESCE(json_extract(detail, '$.place'), '') NOT LIKE '%+0x125077d' \
     AND COALESCE(json_extract(detail, '$.place'), '') NOT LIKE 'ntdll%+0x38fec' \
     AND COALESCE(json_extract(detail, '$.place'), '') NOT LIKE 'ntdll%+0x4df7f')";

/// The game's two executables, as a crash's place names them (lowercase): DirectX 11, and
/// DirectX 9 (which is `Blacklist_game.exe`).
const DX11: &str = "blacklist_dx11_game.exe";
const DX9: &str = "blacklist_game.exe";

/// Crashes known to be fixed, as data: (the modules it's seen in, exactly, lowercase; offset;
/// release it was fixed in; note). The page shows them as marked `fixed`, like an admin's mark
/// (an admin's own mark wins, but not the one the setup migration seeded), and a crash seen again
/// from that release on is an alert as for any fixed one. A place is only ever one module's:
/// an offset is nothing without it.
const BUILT_IN_FIXES: &[(&[&str], &str, &str, &str)] = &[
    (&[DX11], "+0x121efb", "0.5.6", "Customize Gear package (CG)"),
    (&[DX9], "+0x3ccf0b", "0.5.6", "Customize Gear package (CG)"),
    (&[DX11], "+0x504e8", "0.5.0", ""),
    (&[DX11], "+0x5bdb36", "0.5.6", "Ragdoll in co-op, narrowed in 0.5.7; co-op is still guarded"),
    (&[DX11], "+0x5b9b03", "0.5.6", "Ragdoll in co-op, narrowed in 0.5.7; co-op is still guarded"),
    (&[DX9], "+0x8533e3", "0.5.6", "Ragdoll in co-op (the DX9 one)"),
    (&[DX11, DX9], "+0x2ebf7", "0.5.6", "Boot video freeze"),
    (&[DX11, DX9], "+0x2ed4a", "0.5.6", "Boot video freeze"),
    (&[DX11], "+0xa72c73", "0.5.0", ""),
    (&[DX11], "+0x6a88ce", "0.5.0", ""),
    (&[DX9], "+0x94129e", "0.5.0", ""),
    (&[DX11], "+0x6f205a", "0.5.0", ""),
    (&[DX11], "+0xb116b5", "0.5.0", ""),
    (&["splintercellblacklist.fusionfix.asi"], "+0x55b8f", "0.5.4", "FusionFix, our hook was the cause"),
    (&["splintercellblacklist.fusionfix.asi"], "+0x4ebfa", "0.5.4", "FusionFix, our hook was the cause"),
    (&["xaudio2.dll", "xaudio2_7.dll"], "+0x3da72", "0.5.6", "XAudio2 2.7, guarded since 0.5.6; not the driver"),
    // 0.5.8
    (&[DX11], "+0x9ee589", "0.5.8", "Pawn hit handler with no hit actor"),
    (&[DX11], "+0xaec8a8", "0.5.8", "Noise stimulus to an NPC with no controller"),
    (&[DX11], "+0xa5eb40", "0.5.8", "Item getter with no item held"),
    (&[DX11], "+0xd83b92", "0.5.8", "An AI group with a null member"),
    (&[DX11], "+0xd4a8a6", "0.5.8", "A player joining a co-op match under way, past the per-player array"),
    (&[DX11], "+0xf15e90", "0.5.8", "A pawn whose zone can't be found"),
];

/// The built-in `fixed` mark for a group's signature, if it is one of [`BUILT_IN_FIXES`].
fn builtin_mark(sig: &str) -> Option<Mark> {
    let place = sig.strip_prefix("freeze at ").unwrap_or(sig).to_ascii_lowercase();
    let (module, offset) = place.split_once("+0x")?;
    BUILT_IN_FIXES
        .iter()
        .find(|(modules, off, _, _)| modules.contains(&module) && off.strip_prefix("+0x") == Some(offset))
        .map(|(_, _, release, note)| Mark {
            status: "fixed".into(),
            fixed_in: (*release).into(),
            note: (*note).into(),
            by: "built-in".into(),
            at: 0,
        })
}

/// The mark a signature has: an admin's own, else the built-in one. What the setup migration
/// seeded (`marked_by` "setup") gives way to the built-in table, which is kept up to date.
fn mark_of<'a>(stored: Option<&'a Mark>, builtin: Option<&'a Mark>) -> Option<&'a Mark> {
    match (stored, builtin) {
        (Some(m), Some(b)) if m.by == "setup" => Some(b),
        (Some(m), _) => Some(m),
        (None, b) => b,
    }
}

/// What a crash's module is, for the page: Some(label) for the ones that aren't plainly the
/// game's own. `uplay_r1_loader.dll` is our add-on (it is installed under that name; the game's
/// own loader is kept as `uplay_r1_loader.orig.dll`).
fn module_label(sig: &str, stack: &str) -> Option<&'static str> {
    let place = sig.strip_prefix("freeze at ").unwrap_or(sig).to_ascii_lowercase();
    let module = place.split_once("+0x").map_or(place.as_str(), |(m, _)| m);
    let cheat = |t: &str| t.contains("trainer.dll") || t.contains("trainerlibplugin") || t.contains("celib");
    if cheat(module) || cheat(&stack.to_ascii_lowercase()) {
        return Some("cheat tool (Trainer / CELIB): a fair-play signal");
    }
    match module {
        "uplay_r1_loader.orig.dll" => Some("Ubisoft's loader"),
        "uplay_r1_loader.dll" => Some("our add-on (installed under the loader's name)"),
        _ => None,
    }
}

/// Whether `place` is one of the places Windows tears a thread down at when the game quits:
/// `ntdll+0x38fec`, `ntdll+0x4df7f` and the D3DRenderer teardown `+0x125077d`.
fn teardown_place(place: &str) -> bool {
    let p = place.to_ascii_lowercase();
    p.ends_with("+0x125077d") || (p.starts_with("ntdll") && (p.ends_with("+0x38fec") || p.ends_with("+0x4df7f")))
}

/// Whether a crash at `crash_at` is a teardown record after a normal exit: `d` says so itself
/// (`at_exit`, stored with it), or it's at a [`teardown_place`] and the player's game said it
/// was closing (`closings`: the first and last time of each) around then.
fn at_exit(d: &Value, crash_at: i64, closings: &[(i64, i64)]) -> bool {
    d["at_exit"] == true
        // An exception only: a freeze at one of these places after "closing" is a hang at exit.
        || (d["kind"].as_str().unwrap_or("exception") == "exception"
            && d["place"].as_str().is_some_and(teardown_place)
            && closings
                .iter()
                .any(|(first, last)| crash_at >= first - EXIT_BEFORE && crash_at <= (*last).max(*first) + EXIT_AFTER))
}

struct Mark {
    status: String,
    fixed_in: String,
    note: String,
    by: String,
    at: i64,
}

#[derive(Default)]
struct Group {
    kind: String,
    count: i64,
    fatal: i64,
    first: i64,
    last: i64,
    players: BTreeSet<(String, String)>,
    names: BTreeSet<String>,
    releases: BTreeSet<String>,
    /// The players seen on each release.
    by_release: BTreeMap<String, BTreeSet<(String, String)>>,
    servers: BTreeSet<String>,
    /// The latest one's details.
    latest: Value,
    /// How many came from reports players sent, not from their games (CT).
    from_reports: i64,
    /// (server, player, at) of each, for the reports around them.
    hits: Vec<(String, i64, i64)>,
}

/// A list of strings as one (a string as it is).
fn joined(v: &Value, by: &str) -> String {
    match v {
        Value::Array(items) => items.iter().filter_map(|i| i.as_str()).collect::<Vec<_>>().join(by),
        Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

/// A place as the game server lets it through: `module+0xhex`, or a bare `0xhex`. Others
/// (from a server that doesn't check) are left out.
fn valid_place(place: &str) -> bool {
    let hex = |h: &str| (1..=8).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit());
    match place.split_once("+0x") {
        Some((module, offset)) => (1..=64).contains(&module.len()) && module.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) && hex(offset),
        None => place.strip_prefix("0x").is_some_and(hex),
    }
}

/// A fixed crash seen again by this many players is back (one could be anyone's say-so).
const BACK_PLAYERS: usize = 2;

/// One event's signature: where (and "freeze at" for a freeze).
///
/// A freeze sent before 0.5.8 is named by where the thread that draws was, which is mostly that
/// thread waiting for work ([`hooks_config::crash_log::IDLE_WAITS`]): such a one is named by the
/// main thread's place in its stack (`...; main thread at X. On the stack: ...`), as a 0.5.8 game
/// names it itself, so a month's freezes aren't one group.
fn signature(d: &Value) -> String {
    let place = d["place"].as_str().unwrap_or("?");
    if d["kind"] == "freeze" {
        let place = hooks_config::crash_log::is_idle_wait(place)
            .then(|| joined(&d["stack"], ", "))
            .and_then(|stack| stack.split_once("main thread at ").and_then(|(_, main)| hooks_config::crash_log::main_thread_place(main)))
            .unwrap_or_else(|| place.to_string());
        format!("freeze at {place}")
    } else {
        place.to_string()
    }
}

impl Coordinator {
    async fn crash_marks(&self) -> sqlx::Result<HashMap<String, Mark>> {
        let rows: Vec<(String, String, String, String, String, i64)> = sqlx::query_as("SELECT signature, status, fixed_in, note, marked_by, marked_at FROM crash_marks")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(sig, status, fixed_in, note, by, at)| (sig, Mark { status, fixed_in, note, by, at }))
            .collect())
    }

    /// The crash events since `since`, grouped by signature.
    async fn crash_groups(&self, since: i64) -> sqlx::Result<BTreeMap<String, Group>> {
        Ok(self.crash_groups_split(since).await?.0)
    }

    /// The groups, and apart from them how many teardown records after a normal exit there were,
    /// by place (not in the groups, so not in the counts or the alerts). A crash one player's
    /// game stored more than once counts once.
    async fn crash_groups_split(&self, since: i64) -> sqlx::Result<(BTreeMap<String, Group>, BTreeMap<String, i64>)> {
        // Each player's "game is closing" (a `signout` event), a few days before the range too:
        // a crash is sent at the next start.
        // Only the players who have a crash in the range (the index is on kind and time).
        let closing_rows: Vec<(String, i64, Option<i64>, i64)> = sqlx::query_as(
            "SELECT server_id, player, last_at, at FROM session_events
              WHERE kind = 'signout' AND at >= ?1 AND player IN (SELECT DISTINCT player FROM session_events WHERE kind = 'crash' AND at >= ?2)
                AND json_extract(detail, '$.how') = 'closing'",
        )
        .bind(since - 7 * 86_400)
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let mut closings: HashMap<(String, i64), Vec<(i64, i64)>> = HashMap::new();
        for (server, player, last_at, at) in closing_rows {
            closings.entry((server, player)).or_default().push((at, last_at.unwrap_or(at)));
        }
        let rows: Vec<(String, Option<i64>, Option<String>, i64, i64, String)> =
            sqlx::query_as("SELECT server_id, player, name, at, count, detail FROM session_events WHERE kind = 'crash' AND at >= ? ORDER BY at")
                .bind(since)
                .fetch_all(&self.pool)
                .await?;
        let rows: Vec<(String, Option<i64>, Option<String>, i64, i64, Value)> = rows
            .into_iter()
            .filter_map(|(server, player, name, at, count, detail)| Some((server, player, name, at, count, serde_json::from_str::<Value>(&detail).ok()?)))
            .collect();
        // When each player's game sent a crash at each place (the crash's own time), for the
        // ones a report carried as well.
        let mut sent: HashMap<(String, i64, String), Vec<i64>> = HashMap::new();
        for (server, player, _, at, _, d) in &rows {
            if let (Some(p), None) = (player, d.get("report")) {
                sent.entry((server.clone(), *p, signature(d))).or_default().push(d["at"].as_i64().unwrap_or(*at));
            }
        }
        let mut from_reports_seen: BTreeSet<(String, Option<i64>, String, i64)> = BTreeSet::new();
        let mut groups: BTreeMap<String, Group> = BTreeMap::new();
        let mut at_exit_places: BTreeMap<String, i64> = BTreeMap::new();
        // The crash times seen for each player (or name) and signature, for the duplicates.
        let mut stored: HashMap<(String, Option<i64>, String, String), Vec<i64>> = HashMap::new();
        for (server, player, name, at, count, d) in rows {
            if !d["place"].as_str().is_some_and(valid_place) {
                continue;
            }
            let crash_at = d["at"].as_i64().unwrap_or(at);
            let key = (
                server.clone(),
                player,
                if player.is_some() { String::new() } else { name.clone().unwrap_or_default() },
                signature(&d),
            );
            // A crash with no time (a log line without one) is never taken for another's twin.
            if crash_at > 0 && stored.get(&key).is_some_and(|times| times.iter().any(|t| (t - crash_at).abs() <= DUPLICATE_WITHIN)) {
                continue;
            }
            if at_exit(&d, crash_at, player.and_then(|p| closings.get(&(server.clone(), p))).map_or(&[][..], Vec::as_slice)) {
                stored.entry(key).or_default().push(crash_at);
                *at_exit_places.entry(d["place"].as_str().unwrap_or("?").to_string()).or_default() += count;
                continue;
            }
            let from_report = d.get("report").is_some();
            if from_report {
                let game_sent = player.is_some_and(|p| {
                    sent.get(&(server.clone(), p, signature(&d)))
                        .is_some_and(|times| times.iter().any(|t| (t - crash_at).abs() <= SAME_CRASH_WITHIN))
                });
                if game_sent || !from_reports_seen.insert((server.clone(), player, signature(&d), crash_at)) {
                    continue;
                }
            }
            // Counted: a later row of the same crash is a duplicate (a report's crash a game
            // also sent was skipped above, so it doesn't hide the game's own).
            stored.entry(key).or_default().push(crash_at);
            let g = groups.entry(signature(&d)).or_default();
            g.kind = d["kind"].as_str().unwrap_or("exception").to_string();
            g.count += count;
            if from_report {
                g.from_reports += count;
            }
            if d["fatal"] == true {
                g.fatal += count;
            }
            if g.first == 0 || at < g.first {
                g.first = at;
            }
            g.last = g.last.max(at);
            let who = player.map_or_else(|| name.clone().unwrap_or_default(), |p| p.to_string());
            g.players.insert((server.clone(), who.clone()));
            if let Some(n) = name.as_ref().filter(|n| !n.is_empty()) {
                g.names.insert(n.clone());
            }
            if let Some(r) = d["release"].as_str().filter(|r| !r.is_empty()) {
                g.releases.insert(r.to_string());
                g.by_release.entry(r.to_string()).or_default().insert((server.clone(), who));
            }
            g.servers.insert(server.clone());
            if let Some(p) = player {
                g.hits.push((server.clone(), p, at));
            }
            g.latest = json!({
                "at": at,
                "server": server,
                "name": name,
                "code": d["code"],
                "stack": joined(&d["stack"], ", "),
                "registers": joined(&d["registers"], "; "),
                "callers": joined(&d["callers"], ", "),
                "doing": d["doing"],
                "release": d["release"],
                "fatal": d["fatal"],
                "report": d["report"],
            });
        }
        Ok((groups, at_exit_places))
    }

    /// The crashes in the game logs of report `report` (sent by `player`, `name`, on `server`),
    /// noted as `crash` events (CT). Answers how many were new.
    pub(crate) async fn crashes_from_report(&self, server: &str, report: &str, player: i64, name: &str, created_at: i64, logs: Vec<String>) -> sqlx::Result<u64> {
        let id = report.to_string();
        let found = tokio::task::spawn_blocking(move || crashes_in_logs(&logs, &id, created_at)).await.unwrap_or_default();
        let oldest = identity::now() - LONGEST_DAYS * 86_400;
        let mut added = 0;
        for (n, (at, detail)) in found.into_iter().enumerate() {
            if at < oldest {
                continue;
            }
            added += sqlx::query("INSERT OR IGNORE INTO session_events (server_id, id, at, last_at, player, name, kind, detail, count) VALUES (?, ?, ?, ?, ?, ?, 'crash', ?, 1)")
                .bind(server)
                .bind(report_crash_id(report, n))
                .bind(at)
                .bind(at)
                .bind(player)
                .bind(name)
                .bind(detail.to_string())
                .execute(&self.pool)
                .await?
                .rows_affected();
        }
        Ok(added)
    }

    /// The game logs of a stored report, from disk.
    async fn report_logs(&self, report: &str) -> Vec<String> {
        let mut logs = Vec::new();
        for name in ["bl-tracing.log", "bl-tracing.prev.log"] {
            if let Ok(Some(Some(text))) = self.report_file(report, name).await {
                logs.push(String::from_utf8_lossy(&text).into_owned());
            }
        }
        logs
    }

    /// Once: the crashes in the reports already here (the last 30 days'), for the first start
    /// with CT.
    pub async fn crashes_from_stored_reports(&self) -> sqlx::Result<()> {
        let done: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
            .bind(FROM_REPORTS_DONE)
            .fetch_optional(&self.pool)
            .await?;
        if done.is_some() {
            return Ok(());
        }
        let since = identity::now() - LONGEST_DAYS * 86_400;
        let reports: Vec<(String, String, i64, String, i64)> = sqlx::query_as(
            "SELECT id, server_id, player_id, player_name, created_at FROM player_reports WHERE created_at >= ? AND id IN (SELECT report_id FROM player_report_files WHERE name LIKE 'bl-tracing%')",
        )
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let mut added = 0;
        for (id, server, player, name, created_at) in &reports {
            let logs = self.report_logs(id).await;
            if !logs.is_empty() {
                added += self.crashes_from_report(server, id, *player, name, *created_at, logs).await?;
            }
        }
        tracing::info!("crashes from the reports already here: {added} from {} reports", reports.len());
        self.set_setting(FROM_REPORTS_DONE, "1").await
    }

    /// The Crashes page: the groups of the last `days` days, the crash fixes' counts, and the
    /// marks.
    pub(crate) async fn crashes_view(&self, days: i64) -> sqlx::Result<Value> {
        let days = days.clamp(1, LONGEST_DAYS);
        let since = identity::now() - days * 86_400;
        let (groups, at_exit_places) = self.crash_groups_split(since).await?;
        let marks = self.crash_marks().await?;
        let servers: HashMap<String, String> = sqlx::query_as::<_, (String, Option<String>)>("SELECT id, json_extract(listing, '$.name') FROM servers")
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|(id, name)| (id.clone(), name.unwrap_or(id)))
            .collect();
        let mut out = Vec::new();
        let (mut total, mut fatal) = (0, 0);
        let mut everyone = BTreeSet::new();
        for (sig, g) in &groups {
            total += g.count;
            fatal += g.fatal;
            everyone.extend(g.players.iter().cloned());
            // The reports these players sent soon after.
            let mut reports = Vec::new();
            for (server, player, at) in g.hits.iter().rev() {
                if reports.len() >= MOST_NAMED {
                    break;
                }
                let found: Vec<(String,)> =
                    sqlx::query_as("SELECT id FROM player_reports WHERE server_id = ? AND player_id = ? AND created_at BETWEEN ? AND ? ORDER BY created_at LIMIT 2")
                        .bind(server)
                        .bind(player)
                        .bind(at)
                        .bind(at + REPORT_WITHIN)
                        .fetch_all(&self.pool)
                        .await?;
                for (id,) in found {
                    if !reports.contains(&id) {
                        reports.push(id);
                    }
                }
            }
            let builtin = builtin_mark(sig);
            let mark = mark_of(marks.get(sig), builtin.as_ref());
            let again: Vec<&String> = mark
                .filter(|m| m.status == "fixed")
                .map(|m| g.releases.iter().filter(|r| since_fix(r, &m.fixed_in)).collect())
                .unwrap_or_default();
            out.push(json!({
                "signature": sig,
                "kind": g.kind,
                "count": g.count,
                "fatal": g.fatal,
                "from_reports": g.from_reports,
                "players": g.players.len(),
                "names": g.names.iter().take(MOST_NAMED).collect::<Vec<_>>(),
                "first": g.first,
                "last": g.last,
                "releases": g.releases,
                "servers": g.servers.iter().map(|s| servers.get(s).cloned().unwrap_or_else(|| s.clone())).collect::<Vec<_>>(),
                "latest": g.latest,
                "reports": reports,
                "mark": mark.map(|m| json!({ "status": m.status, "fixed_in": m.fixed_in, "note": m.note, "by": m.by, "at": m.at })),
                "builtin": mark.is_some_and(|m| m.by == "built-in"),
                "label": module_label(sig, &joined(&g.latest["stack"], ", ")),
                "seen_since_fix": again,
            }));
        }
        out.sort_by(|a, b| (b["players"].as_u64(), b["count"].as_i64(), b["last"].as_i64()).cmp(&(a["players"].as_u64(), a["count"].as_i64(), a["last"].as_i64())));
        // Marks for crashes not seen in the range, so the list of what's known stays whole.
        let unseen: Vec<Value> = marks
            .iter()
            .filter(|(sig, _)| !groups.contains_key(*sig))
            .map(|(sig, m)| json!({ "signature": sig, "status": m.status, "fixed_in": m.fixed_in, "note": m.note, "by": m.by, "at": m.at }))
            .collect();
        // The crash events are a sample: only games with diagnostics on send theirs, and those
        // send what the crash fixes did on each start (`crash_fixes`).
        let players_in = |kind: &'static str| {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(DISTINCT server_id || ':' || player) FROM session_events WHERE kind = ? AND at >= ? AND player IS NOT NULL")
                .bind(kind)
                .bind(since)
                .fetch_one(&self.pool)
        };
        let signed_in = players_in("signin").await?;
        let sending = players_in("crash_fixes").await?.min(signed_in);
        Ok(json!({
            "since": since,
            "days": days,
            "crashes": total,
            "fatal": fatal,
            "players": everyone.len(),
            "diagnostics": { "sending": sending, "signed_in": signed_in },
            "groups": out,
            // Teardown records after a normal exit: not in the counts above.
            "at_exit": at_exit_places.iter().map(|(place, n)| json!({ "place": place, "count": n })).collect::<Vec<_>>(),
            "fixes": self.fix_counts(since).await?,
            "marked_unseen": unseen,
        }))
    }

    /// What the crash fixes did since `since`: per fix, the times it kept a game going and the
    /// players whose games it did; per fix and build, the runs it went in and didn't.
    async fn fix_counts(&self, since: i64) -> sqlx::Result<Value> {
        let rows: Vec<(String, Option<i64>, i64, String)> = sqlx::query_as("SELECT server_id, player, count, detail FROM session_events WHERE kind = 'crash_fixes' AND at >= ?")
            .bind(since)
            .fetch_all(&self.pool)
            .await?;
        #[derive(Default)]
        struct Fix {
            saves: i64,
            players: BTreeSet<(String, i64)>,
            runs: i64,
            missing: BTreeMap<String, i64>,
        }
        let mut fixes: BTreeMap<String, Fix> = BTreeMap::new();
        for (server, player, count, detail) in rows {
            let Ok(d) = serde_json::from_str::<Value>(&detail) else { continue };
            let build = format!("{} {}", d["exe"].as_str().unwrap_or("?"), d["release"].as_str().unwrap_or("?"));
            let names = |key: &str| {
                d[key]
                    .as_array()
                    .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect::<Vec<_>>())
                    .unwrap_or_default()
            };
            // "perception-fix:2": that fix kept the game going twice since the last count.
            for s in names("saves") {
                let Some((name, n)) = s.rsplit_once(':') else { continue };
                let saves = n.parse::<i64>().unwrap_or(0) * count;
                if saves > 0 {
                    let x = fixes.entry(name.to_string()).or_default();
                    x.saves += saves;
                    if let Some(p) = player {
                        x.players.insert((server.clone(), p));
                    }
                }
            }
            if d["first"] == true {
                for name in names("installed") {
                    fixes.entry(name).or_default().runs += count;
                }
                for name in names("missing") {
                    let x = fixes.entry(name).or_default();
                    x.runs += count;
                    *x.missing.entry(build.clone()).or_default() += count;
                }
            }
        }
        Ok(Value::Array(
            fixes
                .into_iter()
                .map(|(name, f)| json!({ "name": name, "saves": f.saves, "players": f.players.len(), "runs": f.runs, "missing": f.missing }))
                .collect(),
        ))
    }

    /// Marks a group (`status` empty clears it).
    pub(crate) async fn mark_crash(&self, signature: &str, status: &str, fixed_in: &str, note: &str, by: &str) -> sqlx::Result<()> {
        if status.is_empty() {
            sqlx::query("DELETE FROM crash_marks WHERE signature = ?").bind(signature).execute(&self.pool).await?;
        } else {
            sqlx::query(
                "INSERT INTO crash_marks (signature, status, fixed_in, note, marked_by, marked_at) VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (signature) DO UPDATE SET status = excluded.status, fixed_in = excluded.fixed_in, note = excluded.note, marked_by = excluded.marked_by, marked_at = excluded.marked_at",
            )
            .bind(signature)
            .bind(status)
            .bind(fixed_in)
            .bind(note)
            .bind(by)
            .bind(identity::now())
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    /// The alerts' crash conditions: a crash not marked that hit [`ALERT_PLAYERS`] players in
    /// the last day, or a fixed one seen again from its fix's release on. Keyed by signature.
    pub(crate) async fn crash_conditions(&self) -> sqlx::Result<Vec<(String, String, &'static str, String)>> {
        let groups = self.crash_groups(identity::now() - 86_400).await?;
        let marks = self.crash_marks().await?;
        let mut found = Vec::new();
        for (sig, g) in groups {
            let what = if g.kind == "freeze" { "freeze" } else { "crash" };
            // Where it crashed, as the players' games said: shown as code in the webhook's
            // channel, so on one line, cut, and with no backtick to end the code early.
            let at: String = sig.split_whitespace().collect::<Vec<_>>().join(" ").replace('`', "'").chars().take(120).collect();
            let builtin = builtin_mark(&sig);
            match mark_of(marks.get(&sig), builtin.as_ref()) {
                None if g.players.len() >= ALERT_PLAYERS => found.push((
                    "crash".to_string(),
                    sig.clone(),
                    "warn",
                    format!(
                        "A new {what} at `{at}` hit {} players in the last day ({} times, {} ended the game)",
                        g.players.len(),
                        g.count,
                        g.fatal
                    ),
                )),
                Some(m) if m.status == "fixed" => {
                    let again: Vec<&String> = g.releases.iter().filter(|r| since_fix(r, &m.fixed_in)).collect();
                    let players: BTreeSet<&(String, String)> = again.iter().filter_map(|r| g.by_release.get(*r)).flatten().collect();
                    if players.len() >= BACK_PLAYERS {
                        found.push((
                            "crash".to_string(),
                            sig.clone(),
                            "bad",
                            format!(
                                "The {what} at `{at}`, fixed in {}, came back: {} times in the last day on {}",
                                m.fixed_in,
                                g.count,
                                again.iter().take(8).map(|r| crate::reports::chat_safe(r, 32)).collect::<Vec<_>>().join(", ")
                            ),
                        ));
                    }
                }
                _ => {}
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_compare_with_dev_builds_before_their_release() {
        assert!(since_fix("0.5.0", "0.5.0"));
        assert!(since_fix("0.5.1", "0.5.0"));
        assert!(since_fix("0.10.0", "0.5.0"));
        assert!(!since_fix("0.5.0-dev", "0.5.0"));
        assert!(!since_fix("0.4.7", "0.5.0"));
        assert!(!since_fix("", "0.5.0"));
        assert!(!since_fix("0.5.0", "soon"));
    }

    #[test]
    fn known_fixes_are_marked_by_place() {
        let m = builtin_mark("Blacklist_DX11_game.exe+0x121efb").unwrap();
        assert_eq!((m.status.as_str(), m.fixed_in.as_str()), ("fixed", "0.5.6"));
        // The DX9 offset in the DX11 exe is another place; a longer offset isn't a match.
        assert!(builtin_mark("Blacklist_DX11_game.exe+0x3ccf0b").is_none());
        assert_eq!(
            builtin_mark("Blacklist_game.exe+0x3ccf0b").unwrap().fixed_in,
            "0.5.6",
            "DirectX 9's exe is Blacklist_game.exe"
        );
        assert!(builtin_mark("Blacklist_game.exe+0x121efb").is_none(), "an offset of the other exe");
        assert!(builtin_mark("d3d9.dll+0x121efb").is_none(), "another module's");
        assert!(
            builtin_mark("SplinterCellBlacklist.FusionMod.asi+0x504e8").is_none(),
            "a module that merely has Blacklist in its name"
        );
        assert!(builtin_mark("d3d9.dll+0xfa96").is_none());
        assert!(builtin_mark("Blacklist_DX11_game.exe+0x1121efb").is_none());
        assert_eq!(builtin_mark("freeze at Blacklist_game.exe+0x2ebf7").unwrap().fixed_in, "0.5.6");
        assert_eq!(builtin_mark("Blacklist_DX11_game.exe+0xA5EB40").unwrap().fixed_in, "0.5.8");
        assert!(builtin_mark("0x1e41f20").is_none());
    }

    #[test]
    fn the_setup_seed_gives_way_to_the_built_in_mark_and_an_admins_doesnt() {
        let mk = |by: &str, status: &str| Mark {
            status: status.into(),
            fixed_in: String::new(),
            note: String::new(),
            by: by.into(),
            at: 1,
        };
        let builtin = builtin_mark("xaudio2.dll+0x3da72");
        let (seeded, admin) = (mk("setup", "known"), mk("Alex", "known"));
        assert_eq!(mark_of(Some(&seeded), builtin.as_ref()).map(|m| m.status.as_str()), Some("fixed"));
        assert_eq!(mark_of(Some(&admin), builtin.as_ref()).map(|m| m.status.as_str()), Some("known"));
        assert_eq!(mark_of(None, builtin.as_ref()).map(|m| m.status.as_str()), Some("fixed"));
        assert!(mark_of(None, None).is_none());
    }

    #[test]
    fn modules_are_labelled() {
        assert!(module_label("Trainer.dll+0x10", "").unwrap().contains("cheat"));
        assert!(module_label("x.exe+0x1", "a.dll+0x1, TrainerLibPlugin_x86.dll+0x2").unwrap().contains("cheat"));
        assert_eq!(module_label("uplay_r1_loader.orig.dll+0x5", ""), Some("Ubisoft's loader"));
        assert!(module_label("uplay_r1_loader.dll+0x5", "").unwrap().starts_with("our add-on"));
        assert_eq!(module_label("Blacklist_DX11_game.exe+0x1", ""), None);
    }

    #[test]
    fn teardown_after_closing_is_at_exit() {
        let d = json!({"place": "ntdll.dll+0x38fec"});
        assert!(at_exit(&d, 1000, &[(990, 990)]));
        assert!(at_exit(&d, 1000 + EXIT_AFTER, &[(1000, 1000)]));
        assert!(!at_exit(&d, 1000 + EXIT_AFTER + 1, &[(1000, 1000)]));
        assert!(!at_exit(&d, 1000, &[]));
        // Not a teardown place, or a different place at the same time: a real crash.
        assert!(!at_exit(&json!({"place": "Blacklist_DX11_game.exe+0x121efb"}), 1000, &[(1000, 1000)]));
        assert!(at_exit(&json!({"place": "x.exe+0x1", "at_exit": true}), 1000, &[]));
        assert!(
            !at_exit(&json!({"place": "ntdll.dll+0x38fec", "kind": "freeze"}), 1000, &[(1000, 1000)]),
            "a hang at exit isn't teardown"
        );
        assert!(at_exit(&json!({"place": "Blacklist_DX11_game.exe+0x125077d"}), 1000, &[(1000, 1000)]));
    }

    #[test]
    fn places_are_a_module_and_offset() {
        assert!(valid_place("Blacklist_DX11_game.exe+0x6f205a"));
        assert!(valid_place("0x1e41f20"));
        assert!(!valid_place("**look** [here](https://x.example)"));
        assert!(!valid_place("x.exe+0xzz"));
    }

    #[test]
    fn a_freeze_is_its_own_group() {
        assert_eq!(signature(&json!({"kind": "exception", "place": "x.exe+0x1"})), "x.exe+0x1");
        assert_eq!(signature(&json!({"kind": "freeze", "place": "x.exe+0x1"})), "freeze at x.exe+0x1");
        // Sent before 0.5.8: the drawing thread idle, so the main thread's place.
        let old = json!({"kind": "freeze", "place": "Blacklist_DX11_game.exe+0x113582", "stack": [
            "KERNELBASE.dll+0x1600c8", "Blacklist_DX11_game.exe+0x113582",
            "KERNEL32.dll+0x15d30; main thread at ntdll.dll+0x7869c. On the stack: ntdll.dll+0x93a89", "KERNELBASE.dll+0x16bb50", "Blacklist_DX11_game.exe+0x18e18fc"
        ]});
        assert_eq!(signature(&old), "freeze at Blacklist_DX11_game.exe+0x18e18fc");
        // Its main thread nowhere in the game's code (or not in the stack): as it was.
        let none = json!({"kind": "freeze", "place": "Blacklist_DX11_game.exe+0x113582", "stack": ["x; main thread at ntdll.dll+0x1. On the stack: user32.dll+0x2"]});
        assert_eq!(signature(&none), "freeze at Blacklist_DX11_game.exe+0x113582");
    }
}
