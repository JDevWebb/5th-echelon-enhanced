//! The crashes and freezes in a game log, as the add-on's crash handler writes them
//! (`hooks::crash`), for sending to the server when the game starts again: every player's,
//! not only those who send a report (the 0.5.0 crash work, item 1).
//!
//! The handler's lines:
//! * `The game hit an exception: 0xC0000005 access violation (reading 0x00000538) at
//!   Blacklist_DX11_game.exe+0x6f205a. On the stack: A, B. If the game handles it, it carries on.`
//! * then `Crash registers: eax=... ; code at eip: 8b 80 ...; pointing to: ...` and
//!   `Crash callers: A, B; the game was: ...` (0.5.0; older logs have neither);
//! * `The game is closing on an unhandled exception ...` when nothing handled it (0.5.0);
//! * `The game froze: no frame for 11 s; the thread that draws (thread 1) is at X. On the
//!   stack: ...` (and the main thread's), then a warning that it froze.
//!
//! A log can hold more than one run (a run that closed at once is added to, not replaced):
//! each run starts at the add-on's `attaching` line, and each is read on its own.

/// What went wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Exception,
    Freeze,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Exception => "exception",
            Kind::Freeze => "freeze",
        }
    }
}

/// One crash or freeze.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crash {
    pub kind: Kind,
    /// Unix seconds (the log's UTC time).
    pub at: i64,
    /// `0xC0000005 access violation (reading 0x00000538)`, or `no frame for 11 s`.
    pub code: String,
    /// Where: `Blacklist_DX11_game.exe+0x6f205a` (a freeze: the drawing thread's first frame
    /// in the game's code, else where it was).
    pub place: String,
    /// The code addresses on the stack, as written.
    pub stack: String,
    /// The registers line (empty before 0.5.0).
    pub registers: String,
    /// The callers by frame pointers (empty before 0.5.0).
    pub callers: String,
    /// What the game was doing (empty before 0.5.0).
    pub doing: String,
    /// The game didn't carry on: nothing handled it, or the run ended soon after without
    /// closing normally.
    pub fatal: bool,
    /// The add-on's release in the run that crashed ([`RELEASE_LINE`]), when its log says (from
    /// 0.5.5): its crashes are sent at the next start, which may be a newer release's.
    pub release: Option<String>,
}

impl Crash {
    /// What crashes with the same cause share: where, plus the kind for a freeze.
    pub fn signature(&self) -> String {
        match self.kind {
            Kind::Exception => self.place.clone(),
            Kind::Freeze => format!("freeze at {}", self.place),
        }
    }
}

/// A run that ends this soon after its last crash, without closing normally, ended with it.
const ENDED_WITHIN: i64 = 60;

const EXCEPTION: &str = "hooks::crash: The game hit an exception: ";
const REGISTERS: &str = "hooks::crash: Crash registers: ";
const CALLERS: &str = "hooks::crash: Crash callers: ";
// The game's deliberate crash (its allocator found a damaged block): the frames above the
// allocator's own, and the thread (0.5.9). Both are added to the crash's `stack`.
const DEEPER: &str = "hooks::crash: Crash deeper stack: ";
const THREAD: &str = "hooks::crash: Crash thread: ";
const UNHANDLED: &str = "hooks::crash: The game is closing on an unhandled exception";
const FROZE: &str = "hooks::crash: The game froze: no frame for ";
const CLOSING: &str = "The game is closing";
/// The freeze watch's line when frames come again after a freeze: it recovered.
const FRAMES_BACK: &str = "The game's frames came back";
/// The add-on's line after `attaching` that names its release (from 0.5.5).
pub const RELEASE_LINE: &str = "5th Echelon add-on release ";
/// The add-on's first line in a run (`hooks: 591: attaching`).
fn starts_run(line: &str) -> bool {
    line.contains(" hooks: ") && line.trim_end().ends_with(": attaching")
}

/// The crashes and freezes in `log`, oldest first.
pub fn crashes(log: &str) -> Vec<Crash> {
    let mut runs: Vec<Vec<&str>> = vec![Vec::new()];
    for line in log.lines() {
        if starts_run(line) && runs.last().is_some_and(|r| !r.is_empty()) {
            runs.push(Vec::new());
        }
        if let Some(run) = runs.last_mut() {
            run.push(line);
        }
    }
    runs.iter().flat_map(|run| in_run(run)).collect()
}

fn in_run(lines: &[&str]) -> Vec<Crash> {
    let mut found: Vec<Crash> = Vec::new();
    let mut unhandled_after: Option<usize> = None;
    let mut closed = false;
    let mut last_time = None;
    // Index into `found` of the last exception, for the lines that follow it.
    let mut last_exception: Option<usize> = None;
    // The freeze being read: its drawing thread's line seen, waiting for the main thread's.
    let mut freeze: Option<usize> = None;
    let mut release: Option<String> = None;
    // The last crash found was a freeze whose frames came back.
    let mut recovered = false;
    for line in lines {
        let time = crate::diagnostics::line_time(line);
        if time.is_some() {
            last_time = time;
        }
        if let Some(rest) = after(line, RELEASE_LINE).filter(|_| line.contains(" hooks: ")) {
            let rest = rest.trim();
            if !rest.is_empty() && rest.len() <= 32 && rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')) {
                release = Some(rest.to_string());
            }
        } else if let Some(rest) = after(line, EXCEPTION) {
            if let Some(c) = exception(rest, time.unwrap_or(0)) {
                found.push(c);
                last_exception = Some(found.len() - 1);
                recovered = false;
            }
            freeze = None;
        } else if let Some(rest) = after(line, REGISTERS) {
            if let Some(c) = last_exception.and_then(|i| found.get_mut(i)) {
                if c.registers.is_empty() {
                    c.registers = rest.trim().to_string();
                }
            }
        } else if let Some(rest) = after(line, CALLERS) {
            if let Some(c) = last_exception.and_then(|i| found.get_mut(i)) {
                if c.callers.is_empty() {
                    let (callers, doing) = rest.split_once("; the game was: ").unwrap_or((rest, ""));
                    c.callers = callers.trim().to_string();
                    c.doing = doing.trim().trim_end_matches('.').to_string();
                }
            }
        } else if let Some(rest) = after(line, DEEPER).or_else(|| after(line, THREAD)) {
            let deeper = line.contains(DEEPER);
            if let Some(c) = last_exception.and_then(|i| found.get_mut(i)) {
                let rest = rest.trim();
                if !rest.is_empty() {
                    c.stack = format!("{}; {} {rest}", c.stack, if deeper { "deeper:" } else { "thread:" });
                }
            }
        } else if line.contains(UNHANDLED) {
            unhandled_after = Some(found.len());
        } else if let Some(rest) = after(line, FROZE) {
            // The drawing thread's line first, then the main thread's: one freeze.
            let drawing = rest.contains("the thread that draws");
            match freeze {
                Some(i) if !drawing => {
                    if let Some(c) = found.get_mut(i) {
                        if let Some((_, main)) = rest.split_once(" is at ") {
                            c.stack = format!("{}; main thread at {}", c.stack, main.trim());
                            // The drawing thread only waited: the freeze is where the main
                            // thread was.
                            if is_idle_wait(&c.place) {
                                if let Some(place) = main_thread_place(main) {
                                    c.stack = format!("drawing thread idle at {}; {}", c.place, c.stack);
                                    c.place = place;
                                }
                            }
                        }
                    }
                    freeze = None;
                }
                _ => {
                    if let Some(c) = froze(rest, time.unwrap_or(0)) {
                        found.push(c);
                        freeze = Some(found.len() - 1);
                        recovered = false;
                    }
                }
            }
        } else if line.contains(FRAMES_BACK) && line.contains("hooks::crash") {
            // Of the last crash found, when that is a freeze (a freeze the watch didn't write
            // lines for has no recovery line either).
            recovered = found.last().is_some_and(|c| c.kind == Kind::Freeze);
        } else if line.contains(CLOSING) && line.contains(" hooks: ") {
            closed = true;
        }
    }
    for c in &mut found {
        c.release.clone_from(&release);
    }
    // Nothing handled them: those before the unhandled line are fatal (its last one, really).
    if let Some(n) = unhandled_after {
        if let Some(c) = found[..n].iter_mut().rev().find(|c| c.kind == Kind::Exception) {
            c.fatal = true;
        }
    }
    // A run that didn't close, and ended soon after its last crash: that one ended it. Not a
    // freeze whose frames came back: the game went on.
    if !closed && !recovered {
        if let (Some(c), Some(end)) = (found.last_mut(), last_time) {
            if end - c.at <= ENDED_WITHIN {
                c.fatal = true;
            }
        }
    }
    found
}

/// Where the thread that draws waits for work, idle: a freeze found there was elsewhere, on the
/// main thread (the crash review of 1 Dec 2026: DX11's job-pool workers wait at `+0x113582`
/// and `+0x113222`, `+0x121d491` under Proton; DX9's render thread waits for the main thread at
/// `+0x3beb02`). Grouped by these, 74 freezes of a month with a dozen causes were one or two
/// groups.
pub const IDLE_WAITS: [&str; 4] = [
    "Blacklist_DX11_game.exe+0x113582",
    "Blacklist_DX11_game.exe+0x113222",
    "Blacklist_DX11_game.exe+0x121d491",
    "Blacklist_game.exe+0x3beb02",
];

/// Whether a freeze's place is the drawing thread waiting for work ([`IDLE_WAITS`]).
pub fn is_idle_wait(place: &str) -> bool {
    IDLE_WAITS.iter().any(|w| w.eq_ignore_ascii_case(place.trim()))
}

/// The main thread's place at a freeze, from its line's text after "is at " (`X. On the stack:
/// A, B; callers: C, D`, any part missing): `X` if it's the game's code, else its first caller in
/// the game's code, else the first such address on its stack.
pub fn main_thread_place(main: &str) -> Option<String> {
    let main = main.split_once("; the game was: ").map_or(main, |(m, _)| m);
    let (at_stack, callers) = main.split_once("; callers: ").unwrap_or((main, ""));
    let (eip, stack) = at_stack.split_once(". On the stack:").unwrap_or((at_stack, ""));
    let game = |f: &str| f.to_ascii_lowercase().contains("_game.exe+");
    let first = |s: &str| s.split([',', ';']).map(str::trim).find(|f| game(f)).map(|f| f.trim_end_matches('.').to_string());
    let eip = eip.trim();
    if game(eip) {
        return Some(eip.to_string());
    }
    first(callers).or_else(|| first(stack))
}

/// What's after `marker` in `line`.
fn after<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    line.find(marker).map(|i| &line[i + marker.len()..])
}

fn exception(rest: &str, at: i64) -> Option<Crash> {
    let (code, rest) = rest.split_once(" at ")?;
    // `X (eip Y). On the stack: ...` or `X. On the stack: ...`
    let (place, rest) = match rest.split_once(". On the stack:") {
        Some((p, r)) => (p, r),
        None => (rest.split_once(". If the game").map_or(rest, |(p, _)| p), ""),
    };
    let place = place.split_once(" (eip ").map_or(place, |(p, _)| p).trim();
    let stack = rest.split_once(". If the game").map_or(rest, |(s, _)| s).trim();
    Some(Crash {
        kind: Kind::Exception,
        at,
        code: code.trim().to_string(),
        place: place.to_string(),
        stack: stack.to_string(),
        registers: String::new(),
        callers: String::new(),
        doing: String::new(),
        fatal: false,
        release: None,
    })
}

fn froze(rest: &str, at: i64) -> Option<Crash> {
    // `11 s; the thread that draws (thread 1) is at X. On the stack: A, B; callers: ...;
    // the game was: ...`
    let (secs, rest) = rest.split_once(';')?;
    let (_, rest) = rest.split_once(" is at ")?;
    let (doing_rest, doing) = rest.split_once("; the game was: ").unwrap_or((rest, ""));
    let (at_stack, callers) = doing_rest.split_once("; callers: ").unwrap_or((doing_rest, ""));
    let (place, stack) = at_stack.split_once(". On the stack:").unwrap_or((at_stack, ""));
    let game = |s: &str| s.split(", ").map(str::trim).find(|f| f.to_ascii_lowercase().contains("_game.exe+")).map(str::to_string);
    let place = game(callers).or_else(|| game(stack)).unwrap_or_else(|| place.trim().to_string());
    Some(Crash {
        kind: Kind::Freeze,
        at,
        code: format!("no frame for {}", secs.trim()),
        place,
        stack: stack.trim().to_string(),
        registers: String::new(),
        callers: callers.trim().to_string(),
        doing: doing.trim().trim_end_matches('.').to_string(),
        fatal: false,
        release: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANGLED: &str = "\
2026-11-04T21:10:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-11-04T21:13:06.800418Z  INFO ThreadId(01) UPLAY_SAVE_Close{out_save_handle=0x23e883d0}: hooks::uplay_r1_loader::save: 54: UPLAY_SAVE_Close
2026-11-04T21:14:32.094000Z ERROR hooks::crash: The game hit an exception: 0xC0000005 access violation (reading 0x00000538) at Blacklist_DX11_game.exe+0x6f205a. On the stack: Blacklist_DX11_game.exe+0xa94680, Blacklist_DX11_game.exe+0x9881ec. If the game handles it, it carries on.
2026-11-04T21:14:40.140116Z  WARN      overlay-chat ThreadId(17) hooks::chat: 325: Chat: waiting for messages failed
";

    #[test]
    fn a_deliberate_crash_carries_its_deeper_stack_and_thread() {
        let log = "\
2026-12-06T10:00:00.000000Z ERROR hooks::crash: The game hit an exception: 0xC0000005 access violation (writing 0x00000000) at Blacklist_DX11_game.exe+0x21aff6d. On the stack: Blacklist_DX11_game.exe+0x21aff6d. If the game handles it, it carries on.
2026-12-06T10:00:00.001000Z ERROR hooks::crash: Crash registers: eax=00000000
2026-12-06T10:00:00.002000Z ERROR hooks::crash: Crash callers: Blacklist_DX11_game.exe+0x1; the game was: in a lobby.
2026-12-06T10:00:00.003000Z ERROR hooks::crash: Crash deeper stack: Blacklist_DX11_game.exe+0x2, Blacklist_DX11_game.exe+0x3
2026-12-06T10:00:00.004000Z ERROR hooks::crash: Crash thread: thread 7 started at Blacklist_DX11_game.exe+0x4; the game crashed itself on purpose
2026-12-06T10:00:00.005000Z ERROR hooks::crash: The game is closing on an unhandled exception
";
        let c = crashes(log);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].place, "Blacklist_DX11_game.exe+0x21aff6d");
        assert!(c[0].stack.contains("; deeper: Blacklist_DX11_game.exe+0x2, Blacklist_DX11_game.exe+0x3"));
        assert!(c[0].stack.contains("; thread: thread 7 started at Blacklist_DX11_game.exe+0x4;"));
    }

    #[test]
    fn a_crash_from_before_0_5_0_that_ended_the_game() {
        let c = crashes(ANGLED);
        assert_eq!(c.len(), 1);
        let c = &c[0];
        assert_eq!(c.kind, Kind::Exception);
        assert_eq!(c.code, "0xC0000005 access violation (reading 0x00000538)");
        assert_eq!(c.place, "Blacklist_DX11_game.exe+0x6f205a");
        assert_eq!(c.signature(), "Blacklist_DX11_game.exe+0x6f205a");
        assert_eq!(c.stack, "Blacklist_DX11_game.exe+0xa94680, Blacklist_DX11_game.exe+0x9881ec");
        assert_eq!(c.at, crate::diagnostics::line_time("2026-11-04T21:14:32").unwrap());
        assert!(c.fatal, "the log ended 8 s later without closing");
    }

    /// A run's crashes carry its own release, which its log names after `attaching` (from 0.5.5);
    /// a log before that names none.
    #[test]
    fn a_crash_carries_the_release_of_its_run() {
        assert_eq!(crashes(ANGLED)[0].release, None, "a log before 0.5.5");
        let log = ANGLED.replacen(
            "hooks: 591: attaching\n",
            &format!("hooks: 591: attaching\n2026-11-04T21:10:00.100000Z  INFO ThreadId(01) hooks: 712: {RELEASE_LINE}0.5.3\n"),
            1,
        );
        assert_eq!(crashes(&log)[0].release.as_deref(), Some("0.5.3"));
        // Two runs: each its own.
        let two = format!("{log}{}", ANGLED.replace("21:1", "22:1"));
        let c = crashes(&two);
        assert_eq!((c[0].release.as_deref(), c[1].release.as_deref()), (Some("0.5.3"), None));
    }

    #[test]
    fn a_handled_exception_is_not_fatal() {
        let log = format!("{ANGLED}2026-11-04T21:30:00.000000Z  INFO hooks: The game is closing (a normal exit)\n");
        assert!(!crashes(&log)[0].fatal);
        // Still running long after, killed later: not this one's doing either.
        let log = format!("{ANGLED}2026-11-04T21:40:00.000000Z  INFO ThreadId(01) hooks::overlay: 1646: something\n");
        assert!(!crashes(&log)[0].fatal);
    }

    #[test]
    fn the_details_lines_and_the_unhandled_line() {
        let log = "\
2026-11-09T10:00:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-11-09T10:05:00.000000Z ERROR hooks::crash: The game hit an exception: 0xC0000005 access violation (reading 0x00000538) at Blacklist_DX11_game.exe+0x6f205a (eip Blacklist_DX11_game.exe+0x6f205a). On the stack: Blacklist_DX11_game.exe+0xa94680. If the game handles it, it carries on.
2026-11-09T10:05:00.000000Z ERROR hooks::crash: Crash registers: eax=00000000 ecx=1234abcd; code at eip: 8b 80 38 05 00 00
2026-11-09T10:05:00.000000Z ERROR hooks::crash: Crash callers: Blacklist_DX11_game.exe+0xa94680, Blacklist_DX11_game.exe+0x9881ec; the game was: in a match, co-op, map Site F, saved 90 s before.
2026-11-09T10:05:00.000000Z ERROR hooks::crash: The game is closing on an unhandled exception 0xC0000005 at Blacklist_DX11_game.exe+0x6f205a
2026-11-09T10:09:00.000000Z  INFO ThreadId(17) hooks::chat: 325: still going somehow
";
        let c = &crashes(log)[0];
        assert_eq!(c.place, "Blacklist_DX11_game.exe+0x6f205a");
        assert_eq!(c.registers, "eax=00000000 ecx=1234abcd; code at eip: 8b 80 38 05 00 00");
        assert_eq!(c.callers, "Blacklist_DX11_game.exe+0xa94680, Blacklist_DX11_game.exe+0x9881ec");
        assert_eq!(c.doing, "in a match, co-op, map Site F, saved 90 s before");
        assert!(c.fatal, "nothing handled it");
    }

    #[test]
    fn a_freeze_is_one_crash_named_by_the_games_code() {
        let log = "\
2026-11-05T18:39:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-11-05T18:39:42.988000Z ERROR hooks::crash: The game froze: no frame for 11 s; the thread that draws (thread 20488) is at ntdll.dll+0x7826c. On the stack: KERNELBASE.dll+0x15e808, Blacklist_DX11_game.exe+0x123456, Blacklist_DX11_game.exe+0x654321
2026-11-05T18:39:42.989000Z ERROR hooks::crash: The game froze: no frame for 11 s; the main thread (thread 8368) is at ntdll.dll+0x7858c. On the stack: ntdll.dll+0x93dc9
2026-11-05T18:39:42.993654Z  WARN      freeze-watch ThreadId(02) hooks::crash: 419: The game froze: no frame for 11 s with its window in front (where its threads were is above)
2026-11-05T18:45:00.000000Z  INFO hooks: The game is closing (a normal exit)
";
        let c = crashes(log);
        assert_eq!(c.len(), 1, "the warning after the two threads' lines isn't another");
        let c = &c[0];
        assert_eq!(c.kind, Kind::Freeze);
        assert_eq!(c.code, "no frame for 11 s");
        assert_eq!(c.place, "Blacklist_DX11_game.exe+0x123456");
        assert_eq!(c.signature(), "freeze at Blacklist_DX11_game.exe+0x123456");
        assert!(c.stack.ends_with("; main thread at ntdll.dll+0x7858c. On the stack: ntdll.dll+0x93dc9"));
        assert!(!c.fatal);
    }

    #[test]
    fn a_freeze_whose_frames_came_back_didnt_end_the_game() {
        let frozen = "\
2026-12-02T18:39:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-12-02T18:39:42.988000Z ERROR hooks::crash: The game froze: no frame for 11 s; the thread that draws (thread 1) is at ntdll.dll+0x7826c. On the stack: Blacklist_DX11_game.exe+0x123456
2026-12-02T18:39:42.989000Z ERROR hooks::crash: The game froze: no frame for 11 s; the main thread (thread 2) is at Blacklist_DX11_game.exe+0x88d802. On the stack: ntdll.dll+0x93dc9
2026-12-02T18:39:42.993654Z  WARN      freeze-watch ThreadId(02) hooks::crash: 419: The game froze: no frame for 11 s with its window marked not responding by Windows (where its threads were is above)
2026-12-02T18:40:12.000000Z  WARN      freeze-watch ThreadId(02) hooks::crash: 419: The game is still frozen: no frame for 41 s, Windows says it's not responding
";
        // The run ends soon after, without a normal close: the freeze ended it.
        let ended = format!("{frozen}2026-12-02T18:40:20.000000Z  INFO ThreadId(17) hooks::chat: 325: last line\n");
        assert!(crashes(&ended)[0].fatal, "no frames again, no close");
        // Frames came back: the game went on, whatever its end was.
        let back = format!(
            "{frozen}2026-12-02T18:40:20.000000Z  INFO      freeze-watch ThreadId(02) hooks::crash: 1: The game's frames came back: it was frozen for 50 s\n2026-12-02T18:40:25.000000Z  INFO ThreadId(17) hooks::chat: 325: last line\n"
        );
        let c = crashes(&back);
        assert_eq!(c.len(), 1, "neither of the later lines is another freeze");
        assert!(!c[0].fatal, "it recovered");
    }

    #[test]
    fn a_freeze_with_the_drawing_thread_idle_is_where_the_main_thread_was() {
        let log = "\
2026-11-22T05:07:21.310000Z ERROR hooks::crash: The game froze: no frame for 10 s; the thread that draws (thread 9388) is at ntdll.dll+0x7837c. On the stack: KERNELBASE.dll+0x1600c8, Blacklist_DX11_game.exe+0x113582, Blacklist_DX11_game.exe+0x1131d0; callers: KERNELBASE.dll+0x160032, Blacklist_DX11_game.exe+0x113582; the game was: in a match
2026-11-22T05:07:21.312000Z ERROR hooks::crash: The game froze: no frame for 10 s; the main thread (thread 14172) is at Blacklist_DX11_game.exe+0xd74d8. On the stack: Blacklist_DX11_game.exe+0x21ddf38, Blacklist_DX11_game.exe+0xd77fd; callers: Blacklist_DX11_game.exe+0xd77fd
";
        let c = crashes(log);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].place, "Blacklist_DX11_game.exe+0xd74d8", "the main thread's own place, in the game's code");
        assert!(c[0].stack.starts_with("drawing thread idle at Blacklist_DX11_game.exe+0x113582; "));
        assert_eq!(c[0].signature(), "freeze at Blacklist_DX11_game.exe+0xd74d8");
        // Main thread in Windows: its first caller in the game's code.
        assert_eq!(
            main_thread_place(
                "ntdll.dll+0xd410. On the stack: kernelbase.dll+0x61ef1, Blacklist_DX11_game.exe+0x48d808; callers: KERNEL32.dll+0x1, Blacklist_DX11_game.exe+0x88d6d0"
            ),
            Some("Blacklist_DX11_game.exe+0x88d6d0".into())
        );
        // No callers: the stack's.
        assert_eq!(
            main_thread_place("ntdll.dll+0xd410. On the stack: kernelbase.dll+0x61ef1, Blacklist_DX11_game.exe+0x48d808"),
            Some("Blacklist_DX11_game.exe+0x48d808".into())
        );
        assert_eq!(main_thread_place("win32u.dll+0x11ac. On the stack: user32.dll+0x1"), None);
        // A drawing thread that isn't idle keeps its place.
        assert!(!is_idle_wait("Blacklist_DX11_game.exe+0x2ebf7"));
    }

    #[test]
    fn the_other_threads_at_a_freeze_are_no_crashes_of_their_own() {
        let log = "\
2026-11-23T10:00:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-11-23T10:00:42.988000Z ERROR hooks::crash: The game froze: no frame for 11 s; the thread that draws (thread 14928) is at ntdll.dll+0x7a08c. On the stack: d3d9.dll+0x13db0d, Blacklist_game.exe+0x15d626b
2026-11-23T10:00:42.989000Z ERROR hooks::crash: The game froze: no frame for 11 s; the main thread (thread 16372) is at ntdll.dll+0x7826c. On the stack: Blacklist_game.exe+0x3bea0e
2026-11-23T10:00:42.990000Z  WARN hooks::crash: At the freeze, thread 9000 is at win32u.dll+0x373c. On the stack: d3d9.dll+0x41d90
2026-11-23T10:00:42.991000Z  WARN hooks::crash: At the freeze, thread 9004 is at ntdll.dll+0x7826c. On the stack: KERNELBASE.dll+0x15e808
2026-11-23T10:00:42.993654Z  WARN      freeze-watch ThreadId(02) hooks::crash: 419: The game froze: no frame for 11 s with its window in front (where its threads were is above)
";
        let c = crashes(log);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].place, "Blacklist_game.exe+0x15d626b");
        assert!(c[0].stack.contains("main thread at ntdll.dll+0x7826c"));
    }

    #[test]
    fn each_run_is_read_on_its_own() {
        // The run that crashed, then a run that closed at once added to the same file.
        let log =
            format!("{ANGLED}2026-11-04T21:14:54.166153Z  INFO ThreadId(01) hooks: 591: attaching\n2026-11-04T21:14:58.000000Z  INFO hooks: The game is closing (a normal exit)\n");
        let c = crashes(&log);
        assert_eq!(c.len(), 1);
        assert!(c[0].fatal, "the later run's normal close isn't the crashed run's");
        assert!(crashes("2026-11-04T21:14:54Z nothing here\n").is_empty());
    }
}
