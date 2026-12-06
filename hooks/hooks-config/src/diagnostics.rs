//! Which of the game's log lines go to the server as its diagnostics (the hooks DLL's
//! `diagnostics.rs` sends them, `send_diagnostics`), and finding those lines in a log file
//! written before (the launcher shows a player an example of what's sent).

/// Modules whose ordinary (INFO) lines go too: the network code.
const NETWORK: &[&str] = &["hooks::hooks::nat", "hooks::hooks::portmap", "hooks::hooks::nla"];
/// What the game is doing: its session, saves, achievements and the overlay (`hooks::game_state`).
const GAME_STATE: &str = "hooks::game_state";
/// The add-on's fixes, quick start and betas: whether each went in, and what it did (a
/// migration given up or finished and how long it took, the lobby reached). A few lines a
/// game, so the admins can see them working across players' PCs, not only on a tester's.
const FIXES: &[&str] = &[
    "hooks::scheme_pool_fix",
    "hooks::particle_fix",
    "hooks::storm_fix",
    "hooks::voice_device_fix",
    "hooks::migration_fix",
    "hooks::quickstart",
    "hooks::mouse_turn_fix",
    "hooks::mouse_fix",
    "hooks::autoclimb",
    "hooks::game_data",
];
/// The overlay: whether it started, and on DirectX 11 which test device it needed (hudhook's
/// own line when the first was refused).
const OVERLAY_UP: [(&str, &str); 2] = [("hooks::uplay_r1_loader", "Overlay initialized"), ("hudhook::hooks::dx11", "DirectX 11 dummy device")];

/// Whether a log line goes to the server: this client's warnings and errors, and the network
/// code's lines but its packet dumps (those are for the player's own packet logging).
/// `level` as the log writes it: ERROR, WARN, INFO, DEBUG or TRACE.
#[must_use]
pub fn wanted(level: &str, target: &str, message: &str) -> bool {
    if level == "INFO" && OVERLAY_UP.iter().any(|(t, m)| target.starts_with(t) && message.starts_with(m)) {
        return true;
    }
    if !target.starts_with("hooks") || target.starts_with("hooks::diagnostics") {
        return false;
    }
    match level {
        "ERROR" | "WARN" => true,
        "INFO" if target.starts_with(GAME_STATE) => true,
        "INFO" if FIXES.iter().any(|m| target == *m || target.starts_with(&format!("{m}::"))) => true,
        "INFO" => NETWORK.iter().any(|m| target.starts_with(m)) && !message.starts_with("sendto ") && !message.starts_with("recvfrom "),
        _ => false,
    }
}

/// The game's log without the lines that only trace its calls into the Uplay loader: each
/// call writes the call, "Running the hook" and "result: true", and the game polls its
/// overlapped operations constantly. In PlaySkill's 1 MB log (2 h 40 min) they were 98% of
/// it; the calls themselves stay, so does any result but `true`.
pub fn without_call_tracing(text: &str) -> String {
    let noise = |line: &str| {
        line.contains("uplay_r1_loader")
            && (line.ends_with(": Running the hook")
                || line.ends_with(": result: true")
                || line.contains("UPLAY_HasOverlappedOperationCompleted")
                || line.contains("UPLAY_GetOverlappedOperationResult"))
    };
    let mut out = String::with_capacity(text.len() / 3);
    let mut left_out = 0usize;
    for line in text.lines() {
        if noise(line.trim_end()) {
            left_out += 1;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if left_out == 0 {
        return text.to_string();
    }
    if !text.ends_with('\n') {
        out.pop();
    }
    out.insert_str(0, &format!("({left_out} lines tracing the game's calls left out)\n"));
    out
}

/// The lines of the game's log (`bl-tracing.log`) written at or after `since` (Unix seconds,
/// as the log's UTC times say), for the log the server asks for when something went wrong.
/// A line without a time of its own (the rest of one that spans lines) goes with the one
/// before it.
#[must_use]
pub fn log_since(text: &str, since: i64) -> String {
    let mut out = String::new();
    let mut keep = false;
    for line in text.lines() {
        if let Some(at) = line_time(line) {
            keep = at >= since;
        }
        if keep {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// A log line's time, from its start (`2026-10-06T06:36:50.793543Z`), in Unix seconds.
#[must_use]
pub fn line_time(line: &str) -> Option<i64> {
    let t = line.get(..19)?;
    let b = t.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| t.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, s) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    // Days since 1970-01-01 (the civil calendar, from Howard Hinnant's days_from_civil).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + s)
}

/// A line of the game's log (`bl-tracing.log`) taken apart: its level, target and message.
/// The log writes the time, the level, the thread, spans, the target with a colon, the source
/// file and line, then the message.
#[must_use]
pub fn parse_line(line: &str) -> Option<(&str, &str, &str)> {
    let mut rest = line;
    let mut level = None;
    // The level: the first of its words.
    while let Some((word, after)) = next_word(rest) {
        rest = after;
        if matches!(word, "ERROR" | "WARN" | "INFO" | "DEBUG" | "TRACE") {
            level = Some(word);
            break;
        }
    }
    let level = level?;
    // The target: the first word ending in a colon that names a module of this client.
    loop {
        let (word, after) = next_word(rest)?;
        rest = after;
        if let Some(target) = word.strip_suffix(':').filter(|t| t.starts_with("hooks") && !t.contains('/') && !t.contains('\\')) {
            let mut message = rest.trim_start();
            // The source file and line, when the log has them.
            if let Some((file, after)) = message.split_once(": ") {
                if file.contains(".rs:") && !file.contains(' ') {
                    message = after;
                }
            }
            return Some((level, target, message.trim_end()));
        }
    }
}

fn next_word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    Some((&text[..end], &text[end..]))
}

/// The last `count` lines of a log that would have gone to the server, as
/// `LEVEL target: message` (not yet redacted).
#[must_use]
pub fn example(log: &str, count: usize) -> Vec<String> {
    let mut lines: Vec<String> = log
        .lines()
        .filter_map(parse_line)
        .filter(|(level, target, message)| wanted(level, target, message))
        .map(|(level, target, message)| format!("{level} {target}: {message}"))
        .collect();
    let skip = lines.len().saturating_sub(count);
    lines.drain(..skip);
    lines
}

/// How often a line that keeps repeating is still written: once a minute.
const REPEAT_EVERY_SECS: i64 = 60;
/// How many different lines are watched for repeats.
const REPEAT_WATCHED: usize = 8;

/// Keeps a line written over and over from filling the game's log: the overlay's renderer
/// logs two errors every frame while the window has no size (minimised), and a report keeps
/// only the log's end (2026-10-13: PsykoGun's log reached 92 MB, about 140 KB/s; Tea_bag's
/// report held 8 seconds of it). A line the same as one written in the last minute but for
/// its time is left out; it's written again after a minute, and when another line comes, a
/// note says how many were left out.
#[derive(Debug, Default)]
pub struct Repeats {
    /// Lines (without their time) lately written: when last, and how many left out since.
    recent: Vec<(String, i64, u64)>,
}

impl Repeats {
    /// What to write for `line` (one event, possibly several lines, ending in a newline):
    /// nothing, the line, or notes on lines left out and the line.
    pub fn filter(&mut self, line: &str) -> String {
        let Some(at) = line_time(line) else {
            return line.to_string();
        };
        let (stamp, body) = line.split_once(' ').unwrap_or((line, ""));
        // The thread's id may differ between the same messages.
        let body = without_thread(body.trim_start());
        let body = body.as_str();
        if let Some(i) = self.recent.iter().position(|(b, _, _)| b == body) {
            let (_, written, left_out) = &mut self.recent[i];
            if at - *written < REPEAT_EVERY_SECS {
                *left_out += 1;
                return String::new();
            }
            let note = note(stamp, body, *left_out);
            *written = at;
            *left_out = 0;
            return note + line;
        }
        let mut out = String::new();
        for (body, _, left_out) in &mut self.recent {
            if *left_out > 0 {
                out.push_str(&note(stamp, body, *left_out));
                *left_out = 0;
            }
        }
        if self.recent.len() >= REPEAT_WATCHED {
            self.recent.remove(0);
        }
        self.recent.push((body.to_string(), at, 0));
        out + line
    }
}

/// A log line's level and the rest without its thread's id (`ThreadId(17) `).
fn without_thread(body: &str) -> String {
    match body.find("ThreadId(") {
        Some(i) => match body[i..].find(") ") {
            Some(j) => format!("{}{}", &body[..i], &body[i + j + 2..]),
            None => body.to_string(),
        },
        None => body.to_string(),
    }
}

fn note(stamp: &str, body: &str, left_out: u64) -> String {
    if left_out == 0 {
        return String::new();
    }
    let first = body.lines().next().unwrap_or_default();
    let first = first.get(..first.char_indices().nth(120).map_or(first.len(), |(i, _)| i)).unwrap_or(first);
    format!("{stamp}  INFO (left out {left_out} more of: {first})\n")
}

/// Whether the log `text` is of a run that lasted under `secs`: the game starts, closes at
/// once and is started again (Steam and Ubisoft Connect do this), and that run isn't worth
/// keeping as the previous run's log in place of the one before it.
#[must_use]
pub fn short_run(text: &str, secs: i64) -> bool {
    let mut times = text.lines().filter_map(line_time);
    let Some(first) = times.next() else {
        return true;
    };
    times.last().unwrap_or(first) - first < secs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_lines_are_left_out_and_counted() {
        let mut r = Repeats::default();
        let line = |t: &str, m: &str| format!("2026-10-13T22:10:{t}.352542Z ERROR ThreadId(17) hudhook::renderer::pipeline: 141: {m}\n");
        assert_eq!(r.filter(&line("02", "Insufficient display size: 0x0")), line("02", "Insufficient display size: 0x0"));
        assert_eq!(r.filter(&line("03", "Render error")), line("03", "Render error"));
        for t in 4..30 {
            assert_eq!(r.filter(&line(&format!("{t:02}"), "Insufficient display size: 0x0")), "");
            assert_eq!(r.filter(&line(&format!("{t:02}"), "Render error")), "");
        }
        let other = "2026-10-13T22:10:31.000000Z  INFO ThreadId(01) hooks::game_state: 72: Overlay opened (F5)\n";
        let out = r.filter(other);
        assert!(
            out.contains("(left out 26 more of: ERROR hudhook::renderer::pipeline: 141: Insufficient display size: 0x0)"),
            "{out}"
        );
        assert!(out.contains("(left out 26 more of: ERROR hudhook::renderer::pipeline: 141: Render error)"), "{out}");
        assert!(out.ends_with(other));
        assert!(log_since(&out, 0).lines().count() == 3, "the notes have a time");
        // A minute on, the line is written again, with how many were left out.
        assert_eq!(r.filter(&line("40", "Render error")), "");
        let later = "2026-10-13T22:11:41.000000Z ERROR ThreadId(17) hudhook::renderer::pipeline: 141: Render error\n";
        assert_eq!(
            r.filter(later),
            format!("2026-10-13T22:11:41.000000Z  INFO (left out 1 more of: ERROR hudhook::renderer::pipeline: 141: Render error)\n{later}")
        );
        assert_eq!(r.filter("a line without a time\n"), "a line without a time\n");
    }

    #[test]
    fn a_run_that_closed_at_once_is_short() {
        let stub = "2026-10-13T22:07:55.328339Z  INFO ThreadId(01) hooks: 481: attaching\n2026-10-13T22:07:55.583807Z  INFO hooks: The game is closing (a normal exit)\n";
        assert!(short_run(stub, 10));
        assert!(short_run("", 10));
        let real = "2026-10-13T22:07:55.328339Z  INFO hooks: attaching\n2026-10-13T22:37:55.000000Z  INFO hooks: closing\n";
        assert!(!short_run(real, 10));
    }

    #[test]
    fn the_log_since_a_time_and_its_times() {
        assert_eq!(line_time("2026-10-06T06:36:50.793543Z  INFO x"), Some(1_791_268_610));
        assert_eq!(line_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(line_time("not a time"), None);
        let log = "2026-10-06T06:36:49Z  INFO before\n2026-10-06T06:36:50Z  WARN after\n  more of it\n2026-10-06T06:36:51Z  INFO later\n";
        assert_eq!(
            log_since(log, 1_791_268_610),
            "2026-10-06T06:36:50Z  WARN after\n  more of it\n2026-10-06T06:36:51Z  INFO later\n"
        );
        assert_eq!(log_since(log, 1_791_268_700), "");
    }

    #[test]
    fn the_fixes_at_work_go_too() {
        assert!(wanted(
            "INFO",
            "hooks::migration_fix",
            "migration-fix: the host migration (match) ended by itself after 4 s"
        ));
        assert!(wanted(
            "INFO",
            "hooks::scheme_pool_fix",
            "scheme-pool-fix: pawn teardown @ 0x00d5e51b now keeps the shared action-scheme pool"
        ));
        assert!(wanted("INFO", "hooks::quickstart", "quickstart: +5320 ms done, in the lobby"));
        assert!(wanted(
            "INFO",
            "hooks::mouse_turn_fix",
            "mouse-turn-fix (beta): scaling the mouse's turn (120 frames so far)"
        ));
        assert!(wanted("INFO", "hooks::uplay_r1_loader", "Overlay initialized"));
        assert!(wanted("INFO", "hudhook::hooks::dx11", "DirectX 11 dummy device: WARP (the null device was refused: ...)"));
        assert!(!wanted("INFO", "hooks::uplay_r1_loader", "UPLAY_USER_GetUsername"), "the loader's calls stay out");
        assert!(!wanted("INFO", "hudhook::renderer::pipeline", "anything else of hudhook's"));
        assert!(!wanted("INFO", "hooks::quickstart_other", "a module that only starts with the name"));
        assert!(!wanted("DEBUG", "hooks::migration_fix", "debug lines stay"));
    }

    #[test]
    fn what_the_game_is_doing_goes_too() {
        assert!(wanted("INFO", "hooks::game_state", "Saved the game (422 KB): a checkpoint, or a mission's end"));
        assert!(!wanted("INFO", "hooks::uplay_r1_loader::save", "UPLAY_SAVE_Write"), "not the calls themselves");
        assert!(!wanted("DEBUG", "hooks::game_state", "anything"));
    }

    #[test]
    fn warnings_errors_and_network_lines_go_packet_dumps_dont() {
        assert!(wanted("WARN", "hooks::overlay", "Lost the server"));
        assert!(wanted("ERROR", "hooks::api", "sign-in failed"));
        assert!(wanted("INFO", "hooks::hooks::nat", "NAT: told the game to advertise 1.2.3.4:5"));
        assert!(!wanted("INFO", "hooks::hooks::nat", "sendto Some(1.2.3.4:5): 00ff"));
        assert!(!wanted("INFO", "hooks::overlay", "refreshing"));
        assert!(!wanted("DEBUG", "hooks::hooks::nat", "probe"));
        assert!(!wanted("ERROR", "hyper::proto", "connection error"), "only this client's own");
        assert!(!wanted("WARN", "hooks::diagnostics", "x"), "never its own");
    }

    #[test]
    fn lines_of_the_log_are_taken_apart() {
        let full = "2026-10-04T22:12:40.090123Z  INFO ThreadId(07) fe-api hooks::hooks::nat: hooks/src/hooks/nat.rs:452: NAT: this PC is 203.0.113.5:13000 to the server";
        assert_eq!(parse_line(full), Some(("INFO", "hooks::hooks::nat", "NAT: this PC is 203.0.113.5:13000 to the server")));
        let short = "2026-09-30T10:00:02Z ERROR hooks::hooks: Hook GetAdaptersInfo failed: NotFound";
        assert_eq!(parse_line(short), Some(("ERROR", "hooks::hooks", "Hook GetAdaptersInfo failed: NotFound")));
        assert_eq!(parse_line("random text"), None);
        let log = format!("{full}\n{short}\n2026-09-30T10:00:03Z  INFO hooks::overlay: refreshing\n");
        assert_eq!(example(&log, 1), ["ERROR hooks::hooks: Hook GetAdaptersInfo failed: NotFound"]);
        assert_eq!(example(&log, 10).len(), 2);
    }
}
