//! Asking players how their game went, and sending what they say with their logs.
//!
//! When the game closes the launcher reads the client's log ([`read_log`]) and asks the
//! server what it saw of the session (`Misc.SessionSummary`), then decides whether to ask
//! the player ([`triggers`], [`Asked`]): after something went wrong, or now and then after a
//! normal game. What goes with their answer, if they agree, is their logs with the names,
//! folders and addresses on their PC hidden ([`redact`]), each compressed and capped
//! ([`prepare`]).

use std::io::Write as _;
use std::path::Path;

/// What the client's log says about the game that just closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogSignals {
    /// The game went online: Storm's socket opened, or a session was announced.
    pub played_online: bool,
    /// Its matches went through the server's relay.
    pub relayed: bool,
    pub panicked: bool,
    /// The game froze (the hooks' freeze watch wrote where it was).
    pub froze: bool,
    /// The server refused the client's sign-in.
    pub signin_refused: bool,
}

pub fn read_log(text: &str) -> LogSignals {
    let mut s = LogSignals::default();
    for line in text.lines() {
        s.played_online |= line.contains("NAT: Storm socket bound") || line.contains("Session Some(");
        s.relayed |= line.contains("(through the server's relay)");
        s.panicked |= line.contains("panicked at");
        s.froze |= line.contains("hooks::crash: The game froze");
        s.signin_refused |= line.contains("The server refused this client") || line.contains("Login error:") || line.contains("Sign-in failed:");
    }
    s
}

/// What the server saw of the session (`Misc.SessionSummary`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerSaw {
    pub failed_joins: i32,
    pub version_mismatches: i32,
    pub relayed: bool,
    /// Searches that found nothing while lobbies with other game data were open.
    pub searches_other_data: i32,
    /// Of those, the ones the game's overlay already explained as they happened (servers
    /// from 0.4.4, games that show notices): failed joins other than version mismatches,
    /// version mismatches, searches. Explained, they aren't asked about again.
    pub joins_explained: i32,
    pub mismatches_explained: i32,
    pub searches_explained: i32,
}

// The lines saying whose game data differs: shared with the server, which says them in the
// game's overlay the moment a join or a search runs into it.
pub use server_api::notices::mismatch_line;
pub use server_api::notices::search_mismatch_line;

/// Whether a game's exit code means it crashed: the same strict list of Windows exception
/// codes the add-on and coordinator use (`hooks_config::crash_log::crash_exit_code`). A plain
/// exit, a missing DLL or a Windows integrity block isn't taken for one.
#[allow(clippy::cast_sign_loss)]
pub fn crashed(code: Option<i32>) -> bool {
    code.is_some_and(|c| hooks_config::crash_log::crash_exit_code(c as u32).is_some())
}

/// Whether a report's exit line deserves a warning even when it isn't a crash: Windows or
/// antivirus stopped the game before it could start.
#[allow(clippy::cast_sign_loss)]
fn exit_is_a_problem(code: Option<i32>) -> bool {
    crashed(code) || code.is_some_and(|c| matches!(c as u32, 0xC000_0135 | 0xC000_0142 | 0xC000_0906 | 0xC0E9_0002 | 0xCFFF_FFFF))
}

/// How the game ended, as far as the launcher knows: what a report says of it, so the admins
/// can tell a crash from the game being ended (Task Manager) or quit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameExit {
    /// It exited with this code: the launcher started it and saw it end.
    Code(i32),
    /// It closed, but the launcher didn't start it (it was started some other way, or before
    /// the launcher was), so it has no exit code; or it hasn't seen the game close.
    Unknown,
    /// Still running: a report sent from Settings while playing.
    Running,
}

impl GameExit {
    /// The game the launcher watched closed, with its exit code if it had one.
    pub fn closed(code: Option<i32>) -> Self {
        code.map_or(Self::Unknown, Self::Code)
    }

    pub fn code(self) -> Option<i32> {
        match self {
            Self::Code(c) => Some(c),
            Self::Unknown | Self::Running => None,
        }
    }

    /// The report's `exit_code`: the code in hex as Windows shows it (`0xC0000005`), else
    /// `running` or `unknown`.
    #[allow(clippy::cast_sign_loss)]
    pub fn value(self) -> String {
        match self {
            Self::Code(c) => format!("0x{:08X}", c as u32),
            Self::Unknown => "unknown".into(),
            Self::Running => "running".into(),
        }
    }

    /// What the exit means, in a few words.
    #[allow(clippy::cast_sign_loss)]
    pub fn meaning(self) -> &'static str {
        match self {
            Self::Code(0) => "a normal quit",
            // TerminateProcess's code when Task Manager ends a process.
            Self::Code(1) => "ended from outside (Task Manager ends games with 1), or the game's own error",
            Self::Code(c) => match c as u32 {
                0xC000_0005 => "an access violation: a crash",
                0xC000_0409 => "a stack buffer overrun or fail-fast: a crash",
                0xC000_00FD => "a stack overflow: a crash",
                0xC000_0374 => "heap corruption: a crash",
                0xC000_001D => "an illegal instruction: a crash",
                0xC000_0017 | 0xC000_009A => "out of memory: a crash",
                // Windows closing it (shutting down, signing out) or a console's Ctrl+C.
                0xC000_013A => "closed by Windows or Ctrl+C",
                0x4001_0004 => "ended by a debugger or Windows shutting down",
                0xC000_0135 => "Windows couldn't find a DLL it needs: not a crash",
                0xC000_0142 => "a DLL couldn't start: not a crash",
                0xC000_0906 => "antivirus software blocked the game: not a crash",
                0xC0E9_0002 => "Windows blocked the game (Code Integrity or Smart App Control): not a crash",
                0xCFFF_FFFF => "the game ended without a Windows exception: not a crash",
                _ if crashed(Some(c)) => "a Windows exception: a crash",
                _ => "the game's own exit code",
            },
            Self::Unknown => "the launcher didn't start the game, so it can't tell",
            Self::Running => "the game is still running",
        }
    }

    /// The line for the report's `checklist.txt`, in its form (status, title, detail).
    pub fn checklist_line(self) -> String {
        let status = if exit_is_a_problem(self.code()) { "Warn" } else { "Ok" };
        format!("{status}\tGame exit code {}\t{}", self.value(), self.meaning())
    }
}

/// Why to ask the player how it went, if at all: what went wrong, or "routine" now and then
/// after a game that went online. Empty: don't ask.
pub fn triggers(log: LogSignals, server: Option<ServerSaw>, exit_code: Option<i32>, routine_due: bool) -> Vec<&'static str> {
    let mut t = Vec::new();
    let server = server.unwrap_or_default();
    if log.panicked {
        t.push("panic");
    }
    if crashed(exit_code) {
        t.push("exit_code");
    }
    if log.froze {
        t.push("froze");
    }
    if log.signin_refused {
        t.push("signin_refused");
    }
    if server.version_mismatches > server.mismatches_explained {
        t.push("version_mismatch");
    }
    if server.failed_joins - server.version_mismatches > server.joins_explained {
        t.push("failed_join");
    }
    if server.searches_other_data > server.searches_explained {
        t.push("search_mismatch");
    }
    if log.relayed || server.relayed {
        t.push("relayed");
    }
    if t.is_empty() && log.played_online && routine_due {
        t.push("routine");
    }
    t
}

/// When the player was last asked, kept between runs: not more than once a day, and a
/// routine ask only once a week.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Asked {
    /// Unix seconds.
    pub last: i64,
    pub last_routine: i64,
}

const DAY: i64 = 86_400;

impl Asked {
    pub fn routine_due(&self, now: i64) -> bool {
        now - self.last_routine >= 7 * DAY
    }

    /// Whether to ask now, for these triggers. "relayed" alone is asked about like a routine
    /// ask: it's often fine.
    pub fn may_ask(&self, triggers: &[&str], now: i64) -> bool {
        if triggers.is_empty() || now - self.last < DAY {
            return false;
        }
        let only_mild = triggers.iter().all(|t| matches!(*t, "relayed" | "routine"));
        !only_mild || self.routine_due(now)
    }

    pub fn note(&mut self, triggers: &[&str], now: i64) {
        self.last = now;
        if triggers.iter().all(|t| matches!(*t, "relayed" | "routine")) {
            self.last_routine = now;
        }
    }
}

pub use hooks_config::redact::redact;
pub use hooks_config::redact::Private;

/// The address of a coordinator's `GET /v1/reports/mine`, signed with `identity` at `time`:
/// the player's own reports, with the admins' replies.
pub fn my_reports_url(coordinator: &str, identity: &identity::Identity, time: i64) -> String {
    let base = format!("{}/v1/reports/mine", coordinator.trim().trim_end_matches('/'));
    let Ok(mut url) = url::Url::parse(&base) else { return base };
    let host = url.host_str().unwrap_or_default().to_string();
    url.query_pairs_mut()
        .append_pair("identity", &identity.global_id())
        .append_pair("time", &time.to_string())
        .append_pair("signature", &identity.sign(&identity::reports_message(&host, time)));
    url.into()
}

/// One of the player's reports, with the admins' reply if there is one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct MyReport {
    pub id: String,
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub rating: Option<String>,
    #[serde(default)]
    pub problems: Vec<String>,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub reply: String,
    #[serde(default)]
    pub replied_at: Option<i64>,
}

/// The player's reports from the coordinator's answer, newest first as it gives them; their
/// texts cut and cleaned as any server's.
pub fn parse_my_reports(json: &str) -> anyhow::Result<Vec<MyReport>> {
    #[derive(serde::Deserialize)]
    struct Answer {
        reports: Vec<MyReport>,
    }
    let mut reports = serde_json::from_str::<Answer>(json)?.reports;
    reports.truncate(20);
    for r in &mut reports {
        r.server = hooks_config::text::clip(&r.server, 64);
        r.comment = hooks_config::text::clip(&r.comment, 200);
        r.reply = hooks_config::text::clip_keeping_lines(&r.reply, 1000);
    }
    Ok(reports)
}

/// A file going with a report: what's sent (gzip) and what the player can look at first.
#[derive(Debug, Clone)]
pub struct Attachment {
    pub name: String,
    pub gzip: Vec<u8>,
    /// Uncompressed.
    pub size: u64,
    /// The redacted text, as sent.
    pub text: String,
}

/// The most of each file sent: the end of a longer one (where the problem usually is).
pub const MAX_FILE: usize = 3 * 1024 * 1024;

/// A file's text, redacted and cut to [`MAX_FILE`] bytes, as an attachment: a log's last
/// part (where the trouble is), the data version's first (its summary).
pub fn attach(name: &str, text: &str, private: &Private) -> std::io::Result<Attachment> {
    attach_within(name, text, private, MAX_FILE)
}

/// [`attach`], cut to `max` bytes.
fn attach_within(name: &str, text: &str, private: &Private, max: usize) -> std::io::Result<Attachment> {
    let stripped;
    let text = if name.starts_with("bl-tracing") {
        stripped = without_call_tracing(text);
        &stripped
    } else {
        text
    };
    let mut text = redact(text, private);
    if text.len() > max && name == "bl-dataversion.txt" {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text = format!("{}\n(the last {} bytes left out)", &text[..end], text.len() - end);
    } else if text.len() > max {
        let mut start = text.len() - max;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text = format!("(the first {} bytes left out)\n{}", start, &text[start..]);
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(text.as_bytes())?;
    Ok(Attachment {
        name: name.to_string(),
        gzip: gz.finish()?,
        size: text.len() as u64,
        text,
    })
}

use hooks_config::diagnostics::without_call_tracing;

/// The files that go with a report from `game_dir` (the client's log, the one before, the
/// data version's makeup) and the launcher's log, those that exist, plus `extra` texts
/// (name, text) such as the launcher's checklist.
pub fn prepare(game_dir: &Path, launcher_log: Option<&Path>, extra: &[(&str, String)], private: &Private) -> Vec<Attachment> {
    let mut files: Vec<(String, String)> = ["bl-tracing.log", "bl-tracing.prev.log", "bl-dataversion.txt"]
        .iter()
        .filter_map(|name| {
            std::fs::read(game_dir.join(name))
                .ok()
                .map(|b| (name.to_string(), String::from_utf8_lossy(&b).into_owned()))
        })
        .collect();
    if let Some(text) = launcher_log.and_then(|p| std::fs::read(p).ok()) {
        files.push(("launcher.log".into(), String::from_utf8_lossy(&text).into_owned()));
    }
    files.extend(extra.iter().map(|(n, t)| (n.to_string(), t.clone())));
    within_total(files, private, MAX_TOTAL_GZIP)
}

/// The most a report's files may come to, compressed: under the 4 MB a server's proxy took
/// before 0.4.2 (a larger report was refused before reaching the server), with room for the
/// rest of the report.
pub const MAX_TOTAL_GZIP: usize = 3 * 1024 * 1024 + 512 * 1024;

/// Files that go first when a report is too large, least useful first.
const LEAST_USEFUL: [&str; 2] = ["bl-tracing.prev.log", "launcher.log"];

/// The files as attachments, coming to at most `max_total` bytes compressed: the least
/// useful ones left out first, then the client's log cut to a shorter end.
fn within_total(files: Vec<(String, String)>, private: &Private, max_total: usize) -> Vec<Attachment> {
    let mut attached: Vec<Attachment> = files.iter().filter_map(|(name, text)| attach(name, text, private).ok()).collect();
    let total = |a: &[Attachment]| a.iter().map(|f| f.gzip.len()).sum::<usize>();
    for name in LEAST_USEFUL {
        if total(&attached) <= max_total {
            return attached;
        }
        attached.retain(|f| f.name != name);
    }
    let mut max = MAX_FILE;
    while total(&attached) > max_total && max > 16 * 1024 {
        max /= 2;
        let Some((name, text)) = files.iter().find(|(n, _)| n == "bl-tracing.log") else { break };
        if let (Some(i), Ok(cut)) = (attached.iter().position(|f| f.name == *name), attach_within(name, text, private, max)) {
            attached[i] = cut;
        } else {
            break;
        }
    }
    attached
}

#[cfg(test)]
mod tests {

    /// A report too large for a server's proxy leaves out the least useful files first, then
    /// keeps a shorter end of the client's log.
    #[test]
    fn reports_stay_within_what_a_server_takes() {
        // Text that hardly compresses (random letters and digits), 3 MB each.
        let noisy = |seed: u64| {
            const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut x = seed;
            (0..3 * 1024 * 1024)
                .map(|_| {
                    x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    char::from(ABC[(x >> 58) as usize])
                })
                .collect::<String>()
        };
        let files = vec![
            ("bl-tracing.log".to_string(), noisy(1)),
            ("bl-tracing.prev.log".to_string(), noisy(2)),
            ("launcher.log".to_string(), "small".to_string()),
        ];
        let out = super::within_total(files.clone(), &Private::default(), super::MAX_TOTAL_GZIP);
        let names: Vec<&str> = out.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["bl-tracing.log", "launcher.log"], "the log before goes first");
        assert!(out.iter().map(|f| f.gzip.len()).sum::<usize>() <= super::MAX_TOTAL_GZIP);
        let out = super::within_total(files, &Private::default(), 1024 * 1024);
        assert_eq!(out[0].name, "bl-tracing.log", "the client's log stays, its end");
        assert!(out.iter().map(|f| f.gzip.len()).sum::<usize>() <= 1024 * 1024);
        assert!(out[0].text.starts_with("(the first"));
    }
    use std::net::Ipv4Addr;

    use super::*;

    #[test]
    fn the_log_tells_what_happened() {
        let log = "INFO hooks::hooks::nat: NAT: Storm socket bound on 192.168.0.2:13000\n\
                   INFO NAT: this PC is 122.58.93.144:13000 to the server; advertising 139.99.171.113:40000 (through the server's relay)\n";
        let s = read_log(log);
        assert!(s.played_online && s.relayed && !s.panicked && !s.signin_refused);
        assert!(read_log("ERROR The server refused this client: update").signin_refused);
        let froze = "2026-10-20T16:31:27.000000Z ERROR hooks::crash: The game froze: no frame for 10 s; the thread that draws (thread 4) is at Blacklist_DX11_game.exe+0x1234";
        assert!(read_log(froze).froze && !s.froze);
        assert_eq!(triggers(read_log(froze), None, None, false), ["froze"]);
        assert!(read_log("ERROR relogin: hooks::api: 320: Sign-in failed: Invalid login").signin_refused);
        // The server never answering isn't a refusal (a player on a bad connection was asked
        // why the server didn't let them in, 2026-10-21).
        assert!(!read_log("ERROR relogin: hooks::api: 330: Couldn't reach the server to sign in: Timeout expired").signin_refused);
        assert!(read_log("thread 'main' panicked at src/x.rs").panicked);
        assert_eq!(read_log(""), LogSignals::default());
    }

    #[test]
    fn a_mismatch_says_whose_data_differs() {
        assert_eq!(
            mismatch_line("Theusma01", "balaclava mod", "unmodified").as_deref(),
            Some("Theusma01's game is unmodified; yours has the balaclava mod. Everyone in a match needs the same mods.")
        );
        assert_eq!(
            mismatch_line("", "unmodified", "0x12345678").as_deref(),
            Some("The host's game has other game data (0x12345678); yours is unmodified. Everyone in a match needs the same mods.")
        );
        assert_eq!(
            mismatch_line("Host", "balaclava mod", "").as_deref(),
            Some("Your game has the balaclava mod. Everyone in a match needs the same mods.")
        );
        assert_eq!(mismatch_line("Host", "", ""), None, "an older server's");
        assert_eq!(mismatch_line("Host", "unmodified", "unmodified"), None, "no difference to tell");
    }

    #[test]
    fn lobbies_hidden_by_game_data_are_explained() {
        assert_eq!(
            search_mismatch_line("0xc37ed697", "unmodified").as_deref(),
            Some(
                "The open lobbies were unmodified games, and yours has other game data (0xc37ed697): the game only shows lobbies \
                 with the same game data, so remove your mods (or verify the game files in Steam or Ubisoft Connect) to see them."
            )
        );
        assert_eq!(
            search_mismatch_line("unmodified", "balaclava mod").as_deref(),
            Some(
                "The open lobbies had the balaclava mod, and yours is unmodified: the game only shows lobbies with the same game \
                 data, so they need the same game files as you to show up."
            )
        );
        assert_eq!(search_mismatch_line("", ""), None, "a server before 0.4.4");
        assert_eq!(search_mismatch_line("unmodified", "unmodified"), None);
    }

    #[test]
    fn when_to_ask() {
        let online = LogSignals {
            played_online: true,
            ..LogSignals::default()
        };
        assert_eq!(triggers(online, None, Some(0), false), Vec::<&str>::new());
        assert_eq!(triggers(online, None, Some(0), true), ["routine"]);
        assert_eq!(
            triggers(LogSignals::default(), None, Some(0), true),
            Vec::<&str>::new(),
            "never online: nothing to ask about"
        );
        let saw = ServerSaw {
            failed_joins: 2,
            version_mismatches: 1,
            relayed: true,
            searches_other_data: 0,
            ..ServerSaw::default()
        };
        assert_eq!(triggers(online, Some(saw), Some(0), true), ["version_mismatch", "failed_join", "relayed"]);
        let hidden = ServerSaw {
            searches_other_data: 3,
            ..ServerSaw::default()
        };
        assert_eq!(triggers(online, Some(hidden), Some(0), true), ["search_mismatch"]);
        // What the overlay explained as it happened isn't asked about again; the rest is.
        let explained = ServerSaw {
            failed_joins: 3,
            version_mismatches: 1,
            searches_other_data: 2,
            joins_explained: 2,
            mismatches_explained: 1,
            searches_explained: 2,
            ..ServerSaw::default()
        };
        assert_eq!(triggers(online, Some(explained), Some(0), false), Vec::<&str>::new(), "all explained in the game");
        let one_unexplained = ServerSaw { joins_explained: 1, ..explained };
        assert_eq!(triggers(online, Some(one_unexplained), Some(0), false), ["failed_join"]);
        assert!(Asked::default().may_ask(&["search_mismatch"], 10 * 86_400), "not a mild one");
        #[allow(clippy::cast_possible_wrap)]
        let access_violation = 0xC000_0005_u32 as i32;
        assert_eq!(triggers(online, None, Some(access_violation), false), ["exit_code"]);
        #[allow(clippy::cast_possible_wrap)]
        let guard_page = 0x8000_0001_u32 as i32;
        assert_eq!(triggers(online, None, Some(guard_page), false), ["exit_code"]);
        #[allow(clippy::cast_possible_wrap)]
        let blocked = 0xC0E9_0002_u32 as i32;
        assert_eq!(triggers(online, None, Some(blocked), false), Vec::<&str>::new());
        assert!(!crashed(Some(1)) && !crashed(None));
        assert!(crashed(Some(guard_page)) && !crashed(Some(blocked)));

        let day = 86_400;
        let asked = Asked { last: 0, last_routine: 0 };
        assert!(asked.may_ask(&["failed_join"], 10 * day));
        assert!(
            !Asked {
                last: 10 * day - 100,
                last_routine: 0
            }
            .may_ask(&["failed_join"], 10 * day),
            "once a day"
        );
        let routine_lately = Asked { last: 0, last_routine: 8 * day };
        assert!(!routine_lately.may_ask(&["routine"], 10 * day), "routine once a week");
        assert!(!routine_lately.may_ask(&["relayed"], 10 * day), "relayed alone is like routine");
        assert!(routine_lately.may_ask(&["relayed", "panic"], 10 * day));
        let mut a = Asked::default();
        a.note(&["routine"], 5);
        assert_eq!(a, Asked { last: 5, last_routine: 5 });
        a.note(&["panic"], 9);
        assert_eq!(a, Asked { last: 9, last_routine: 5 });
    }

    /// Renegade, Oni and nano_machine on eu1, 10-09: games that stopped mid-match, and nothing
    /// in the reports to tell a crash from a quit.
    #[test]
    fn reports_say_how_the_game_ended() {
        #[allow(clippy::cast_possible_wrap)]
        let access_violation = GameExit::Code(0xC000_0005_u32 as i32);
        assert_eq!(access_violation.value(), "0xC0000005");
        assert_eq!(access_violation.checklist_line(), "Warn\tGame exit code 0xC0000005\tan access violation: a crash");
        assert_eq!(GameExit::closed(Some(0)).value(), "0x00000000");
        assert_eq!(GameExit::closed(Some(0)).checklist_line(), "Ok\tGame exit code 0x00000000\ta normal quit");
        assert!(GameExit::Code(1).meaning().contains("Task Manager"));
        #[allow(clippy::cast_possible_wrap)]
        let other_exception = GameExit::Code(0xC000_0096_u32 as i32);
        assert_eq!(other_exception.meaning(), "a Windows exception: a crash");
        #[allow(clippy::cast_possible_wrap)]
        let guard_page = GameExit::Code(0x8000_0001_u32 as i32);
        assert_eq!(guard_page.meaning(), "a Windows exception: a crash");
        assert_eq!(guard_page.checklist_line(), "Warn\tGame exit code 0x80000001\ta Windows exception: a crash");
        #[allow(clippy::cast_possible_wrap)]
        let blocked = GameExit::Code(0xC0E9_0002_u32 as i32);
        assert_eq!(blocked.meaning(), "Windows blocked the game (Code Integrity or Smart App Control): not a crash");
        assert_eq!(
            blocked.checklist_line(),
            "Warn\tGame exit code 0xC0E90002\tWindows blocked the game (Code Integrity or Smart App Control): not a crash"
        );
        #[allow(clippy::cast_possible_wrap)]
        let missing_dll = GameExit::Code(0xC000_0135_u32 as i32);
        assert_eq!(missing_dll.meaning(), "Windows couldn't find a DLL it needs: not a crash");
        assert_eq!(missing_dll.checklist_line().split('\t').next(), Some("Warn"));
        assert_eq!(GameExit::closed(None), GameExit::Unknown);
        assert_eq!(GameExit::Unknown.value(), "unknown");
        assert_eq!(GameExit::Running.value(), "running");
        assert_eq!(GameExit::Running.code(), None);
    }

    #[test]
    fn private_things_are_hidden() {
        let private = Private {
            names: vec!["DESKTOP-NASN".into(), "msjou".into()],
            keep: vec![Ipv4Addr::new(139, 99, 171, 113)],
            ..Private::default()
        };
        let text = r#"Save game name: "C:\\Users\\msjou\\AppData\\Roaming\\5th-Echelon"
path="C:\Users\Kiwi\Documents" and /home/deck/.steam
gethostbyname: called with "DESKTOP-NASN" by MSJOU
this PC is 122.58.93.144:13000; advertising 139.99.171.113:40000; LAN 192.168.0.2; version 1.2.3.4.5"#;
        let out = redact(text, &private);
        assert!(out.contains(r"C:\\Users\\<user>\\AppData"), "{out}");
        assert!(out.contains(r"C:\Users\<user>\Documents"), "{out}");
        assert!(out.contains("/home/<user>/.steam"), "{out}");
        assert!(out.contains("called with \"<private>\" by <private>"), "{out}");
        assert!(out.contains("122.58.x.x:13000"), "{out}");
        assert!(out.contains("139.99.171.113:40000"), "the server's address stays: {out}");
        assert!(out.contains("192.168.0.2"), "LAN addresses stay: {out}");
        assert!(!out.contains("msjou") && !out.contains("Kiwi") && !out.contains("deck"));
    }

    #[test]
    fn names_with_spaces_and_other_alphabets_are_hidden() {
        let private = Private {
            names: vec!["Jo Smith".into(), "DESKTOP-NASN".into()],
            ..Private::default()
        };
        let text = "İstanbul: C:\\Users\\Jo Smith\\AppData and C:\\Users\\Other Name\\x; on desktop-nasn";
        let out = redact(text, &private);
        assert!(!out.contains("Smith") && !out.contains("Other Name") && !out.to_lowercase().contains("nasn"), "{out}");
        assert!(out.contains("İstanbul") && out.contains("Users\\<user>\\AppData"), "{out}");
    }

    #[test]
    fn a_pc_name_holding_the_account_name_is_hidden_whole() {
        // As Windows lists them (USERNAME before COMPUTERNAME), and the other way round.
        for names in [vec!["Jon".to_string(), "Jons-Aero15KD".to_string()], vec!["Jons-Aero15KD".to_string(), "jon".to_string()]] {
            let private = Private { names, ..Private::default() };
            let out = redact(r#"gethostbyname: called with "Jons-Aero15KD" by JON"#, &private);
            assert_eq!(out, r#"gethostbyname: called with "<private>" by <private>"#);
        }
    }

    #[test]
    fn the_games_log_goes_without_its_call_tracing() {
        let log = "\
2026-10-06T06:36:50Z  INFO ThreadId(01) UPLAY_SAVE_Write{save_handle=0x1}: hooks::uplay_r1_loader::save: 218: UPLAY_SAVE_Write
2026-10-06T06:36:50Z  INFO ThreadId(01) UPLAY_SAVE_Write{save_handle=0x1}: hooks::uplay_r1_loader::save: 218: Running the hook
2026-10-06T06:36:50Z  INFO ThreadId(01) UPLAY_SAVE_Write{save_handle=0x1}: hooks::uplay_r1_loader::save: 218: result: true
2026-10-06T06:36:50Z  INFO ThreadId(01) UPLAY_HasOverlappedOperationCompleted{overlapped=0x2}: hooks::uplay_r1_loader: 245: UPLAY_HasOverlappedOperationCompleted
2026-10-06T06:36:51Z  INFO ThreadId(01) UPLAY_ACH_EarnAchievement{achievement_id=0x25}: hooks::uplay_r1_loader::ach: 8: result: false
2026-10-06T06:59:14Z  WARN fe-nat ThreadId(04) hooks::hooks::nat: 784: NAT: sending a probe failed (-1)
";
        let a = attach("bl-tracing.log", log, &Private::default()).unwrap();
        assert!(a.text.starts_with("(3 lines tracing the game's calls left out)"), "{}", a.text);
        assert!(a.text.contains("218: UPLAY_SAVE_Write\n") && a.text.contains("result: false") && a.text.contains("NAT: sending"));
        assert!(!a.text.contains("Running the hook") && !a.text.contains("result: true") && !a.text.contains("HasOverlapped"));
        // Other files are as they were.
        assert_eq!(attach("launcher.log", log, &Private::default()).unwrap().text, log);
    }

    #[test]
    fn my_reports_are_read_signed_and_cleaned() {
        let me = identity::Identity::generate();
        let url = my_reports_url("https://play.example.net/", &me, 1_791_300_000);
        assert!(url.starts_with("https://play.example.net/v1/reports/mine?identity="), "{url}");
        assert!(url.contains("&time=1791300000&signature="));
        let json = r#"{"reports":[{"id":"0ac6","server":"EU","created_at":5,"rating":"bad","problems":["join"],"comment":"Said no other players can see you","status":"resolved","reply":"Thanks!\nFixed in 0.4.3.\u0007","replied_at":9,"extra":1}]}"#;
        let r = &parse_my_reports(json).unwrap()[0];
        assert_eq!((r.id.as_str(), r.status.as_str(), r.replied_at), ("0ac6", "resolved", Some(9)));
        assert_eq!(r.reply, "Thanks!\nFixed in 0.4.3.");
        assert!(parse_my_reports("{}").is_err());
    }

    #[test]
    fn long_files_keep_their_end() {
        let text = format!("{}THE END", "x".repeat(MAX_FILE + 10));
        let a = attach("bl-tracing.log", &text, &Private::default()).unwrap();
        assert!(a.text.ends_with("THE END") && a.text.starts_with("(the first"));
        assert!(a.size as usize <= MAX_FILE + 64);
        assert_eq!(&a.gzip[..2], &[0x1f, 0x8b]);
        // The data version's summary is at its start.
        let text = format!("data version: 0x1234\n{}", "x".repeat(MAX_FILE + 10));
        let a = attach("bl-dataversion.txt", &text, &Private::default()).unwrap();
        assert!(a.text.starts_with("data version: 0x1234") && a.text.ends_with("left out)"));
    }
}
