//! The beta programme in the game (0.5.7): what the overlay shows and sends only in beta mode,
//! that is with the launcher's `beta-state.json` in the game's SYSTEM folder saying "on"
//! (`hooks_config::beta::mode_from`). A normal player's game has none of it: no Beta tab, no
//! bug report key, no questions after a match.
//!
//! - BP16: the beta's known issues and what to test, from the server (`Misc.BetaInfo`), asked
//!   when the Beta tab shows and again a minute later at the soonest.
//! - BP13: a bug report (`Misc.BetaReport`, kind "bug") with the build, the room and round, the
//!   recording's time and the game's DirectX.
//! - BP15: when a match ends, three quick questions once a room (kind "rating").
//!
//! Every call goes on a thread of its own: the render thread never waits on the network.

use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use hooks_config::beta::Matches;
use hooks_config::beta::Mode;
use hooks_config::text::clip;
use tracing::info;
use tracing::warn;

/// BetaInfo is asked again this long after the last time at the soonest while the Beta tab
/// shows, and this often otherwise (for the playtest's toast, BP12).
const INFO_EVERY: Duration = Duration::from_secs(60);
const INFO_HIDDEN_EVERY: Duration = Duration::from_secs(5 * 60);
/// A playtest this close is told once, in a toast.
const PLAYTEST_SOON: i64 = 15 * 60;
/// The most the Beta tab shows of the server's lists, and of each line.
const MAX_ITEMS: usize = 20;
const MAX_TITLE: usize = 100;
const MAX_LINE: usize = 300;
/// A bug's one line, at most.
pub const MAX_BUG_TEXT: usize = 200;

/// A bug's kinds and how bad it is: the server's word, and the form's.
pub const CATEGORIES: [(&str, &str); 6] = [
    ("crash", "Crash or freeze"),
    ("hits", "Hits"),
    ("movement", "Movement"),
    ("ui", "Menus and overlay"),
    ("match_flow", "Match flow (joins, rounds)"),
    ("other", "Something else"),
];
pub const SEVERITIES: [(&str, &str); 4] = [("low", "Low"), ("medium", "Medium"), ("high", "High"), ("blocker", "Blocker")];
/// The quick questions' answers, as the server takes them, and as they're shown.
pub const LAG: [(&str, &str); 3] = [("none", "None"), ("some", "Some"), ("bad", "Bad")];
pub const HITS: [(&str, &str); 3] = [("yes", "Yes"), ("mostly", "Mostly"), ("no", "No")];
pub const BROKE: [(&str, &str); 2] = [("no", "No"), ("yes", "Yes")];

/// Beta mode, read once: the launcher only switches it with the game closed.
pub fn mode() -> Option<&'static Mode> {
    static MODE: OnceLock<Option<Mode>> = OnceLock::new();
    if let Some(mode) = MODE.get() {
        return mode.as_ref();
    }
    // Not cached before the game's folder is known (it is from the DLL's start).
    let dir = crate::community::folder()?;
    MODE.get_or_init(|| {
        let mode = std::fs::read(dir.join(hooks_config::beta::STATE_FILE)).ok().and_then(|b| hooks_config::beta::mode_from(&b));
        if let Some(m) = &mode {
            info!("Beta mode: {} build {}", m.programme, m.build);
        }
        mode
    })
    .as_ref()
}

pub fn on() -> bool {
    mode().is_some()
}

/// The build in place (0: not in beta mode).
pub fn build() -> u64 {
    mode().map_or(0, |m| m.build)
}

/// What the server says of the beta (BP16), cut and cleaned as any server text.
#[derive(Debug, Clone, Default)]
pub struct Info {
    /// False: the server isn't the beta's test server.
    pub beta: bool,
    pub programme: String,
    pub build: u64,
    /// Known issues: a title and its workaround.
    pub issues: Vec<(String, String)>,
    /// What to test.
    pub checklist: Vec<String>,
    /// The next playtest within a day (Unix seconds; 0: none), its modes and maps, and whether
    /// it's under way (BP12).
    pub playtest_at: i64,
    pub playtest: String,
    pub playtest_now: bool,
}

#[derive(Default)]
struct InfoState {
    /// The last answer, or why there's none.
    last: Option<Result<Info, String>>,
    asked: Option<Instant>,
    busy: bool,
}

static INFO: Mutex<InfoState> = Mutex::new(InfoState {
    last: None,
    asked: None,
    busy: false,
});

fn info_state() -> std::sync::MutexGuard<'static, InfoState> {
    INFO.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Asks the server, unless it was asked lately or is being: within the last minute while the
/// Beta tab shows (`shown`), five otherwise.
pub fn want_info(shown: bool) {
    if !on() {
        return;
    }
    {
        let mut st = info_state();
        let every = if shown { INFO_EVERY } else { INFO_HIDDEN_EVERY };
        if st.busy || st.asked.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        st.asked = Some(Instant::now());
        st.busy = true;
    }
    let spawned = std::thread::Builder::new().name("fe-beta-info".into()).spawn(|| {
        let answer = crate::api::beta_info().map(|r| Info {
            beta: r.beta,
            programme: clip(&r.programme, MAX_TITLE),
            build: r.build,
            issues: r
                .issues
                .iter()
                .take(MAX_ITEMS)
                .map(|i| (clip(&i.title, MAX_TITLE), clip(&i.workaround, MAX_LINE)))
                .collect(),
            checklist: r.checklist.iter().take(MAX_ITEMS).map(|l| clip(l, MAX_LINE)).filter(|l| !l.is_empty()).collect(),
            playtest_at: r.playtest_at,
            playtest: clip(&r.playtest, MAX_LINE),
            playtest_now: r.playtest_now,
        });
        if let Ok(info) = &answer {
            tell_playtest_soon(info);
        }
        let answer = answer.map_err(|e| {
            warn!("Beta: the server's beta info: {e}");
            crate::community::reason(&e).unwrap_or_else(|| String::from("The server didn't answer; it's asked again in a minute."))
        });
        let mut st = info_state();
        st.last = Some(answer);
        st.busy = false;
    });
    if let Err(e) = spawned {
        warn!("Beta: couldn't start the beta info thread: {e}");
        info_state().busy = false;
    }
}

/// A playtest starting within [`PLAYTEST_SOON`]: a toast, once for each playtest; and another
/// as it starts, once (the gamebox, 0.5.7: a tester in the game heard of it only from the Beta
/// tab once it began).
fn tell_playtest_soon(info: &Info) {
    static TOLD: Mutex<i64> = Mutex::new(0);
    static TOLD_STARTED: Mutex<i64> = Mutex::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    if info.beta && info.playtest_now && info.playtest_at != 0 {
        let mut told = TOLD_STARTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *told != info.playtest_at {
            *told = info.playtest_at;
            drop(told);
            crate::community::tell("Playtest started", &playtest_line(info, now));
        }
        return;
    }
    let left = info.playtest_at - now;
    if !info.beta || info.playtest_now || info.playtest_at == 0 || !(0..=PLAYTEST_SOON).contains(&left) {
        return;
    }
    let mut told = TOLD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if *told == info.playtest_at {
        return;
    }
    *told = info.playtest_at;
    drop(told);
    crate::community::tell("Playtest soon", &playtest_line(info, now));
}

/// The playtest as the Beta tab and its toast say it: "Playtest at 8:00 pm NZDT (in 1 h 5 min):
/// Spies vs Mercs on ...", or "Playtest under way now: ...". None without one.
pub fn playtest_line(info: &Info, now: i64) -> String {
    let what = if info.playtest.is_empty() { String::new() } else { format!(": {}", info.playtest) };
    if info.playtest_now {
        return format!("Playtest under way now{what}");
    }
    let clock = hooks_config::clock::Clock::local();
    format!(
        "Playtest at {} ({}){what}",
        clock.time(info.playtest_at, now),
        hooks_config::beta::time_until(info.playtest_at - now)
    )
}

/// The server's last answer (None: not asked yet, or still waiting for the first).
pub fn info() -> Option<Result<Info, String>> {
    info_state().last.clone()
}

/// Sends a bug report or a match's answers, and tells the player how it went ("Sent: thanks",
/// or the server's reason) on the overlay's notice line.
pub fn send(request: server_api::misc::BetaReportRequest) {
    if !on() {
        return;
    }
    let spawned = std::thread::Builder::new().name("fe-beta-report".into()).spawn(move || {
        let kind = request.kind.clone();
        match crate::api::beta_report(request) {
            Ok(()) => {
                info!("Beta: {kind} report sent");
                crate::community::say(String::from("Sent: thanks"), false);
            }
            Err(e) => {
                warn!("Beta: the {kind} report wasn't taken: {e}");
                let why = crate::community::reason(&e).unwrap_or_else(|| String::from("The server didn't answer; try again in a moment."));
                crate::community::say(format!("Not sent: {why}"), true);
            }
        }
    });
    if let Err(e) = spawned {
        warn!("Beta: couldn't start the report thread: {e}");
    }
}

/// The matches played (rooms and rounds), as the match state changes.
static MATCHES: Mutex<Matches> = Mutex::new(Matches::new());
/// A match that just ended, to ask about: its room and last round, and when it ended.
static ASK: Mutex<Option<(u32, u32, Instant)>> = Mutex::new(None);

/// The match state changed (round_state.rs): its room and round, and its end.
pub fn match_state(state: &str, under_way: bool) {
    if !on() {
        return;
    }
    let mut matches = MATCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let before = matches.now();
    if let Some(room) = matches.state(state, under_way, crate::game_state::room()) {
        info!("Beta: the match in room {room} ended; its quick questions are asked");
        *ASK.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((room, before.1.max(matches.now().1), Instant::now()));
    }
}

/// The room and round now, for a bug report (0: not known); out of a match, the game session
/// the game is in (a lobby's).
pub fn where_now() -> (u32, u32) {
    let (room, round) = MATCHES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).now();
    if room != 0 {
        return (room, round);
    }
    (crate::game_state::room().unwrap_or(0), 0)
}

/// A match that just ended to ask about (taken once): its room, round, and when it ended.
pub fn take_ask() -> Option<(u32, u32, Instant)> {
    ASK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
}
