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
//!
//! A run whose log just stops, with no closing line and no crash or freeze line, is a silent
//! end ([`silent_end`], 0.5.9's F8: shimo's game "just stops" within five minutes, 9 Dec 2026):
//! not one of [`crashes`], which the coordinator also reads from reports' logs (a report sent
//! while the game runs has a log that hasn't ended).

/// What went wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Exception,
    Freeze,
    /// The log just stopped ([`silent_end`]).
    SilentEnd,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Exception => "exception",
            Kind::Freeze => "freeze",
            Kind::SilentEnd => "silent_end",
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
            Kind::SilentEnd if self.place.is_empty() => "silent end".to_string(),
            Kind::SilentEnd => format!("silent end in {}", self.place),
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
    runs(log).iter().flat_map(|run| in_run(run)).collect()
}

/// `log`'s runs, each from its `attaching` line (the first may have none: a log read from its
/// end).
fn runs(log: &str) -> Vec<Vec<&str>> {
    let mut runs: Vec<Vec<&str>> = vec![Vec::new()];
    for line in log.lines() {
        if starts_run(line) && runs.last().is_some_and(|r| !r.is_empty()) {
            runs.push(Vec::new());
        }
        if let Some(run) = runs.last_mut() {
            run.push(line);
        }
    }
    runs
}

// ---------- Silent ends (0.5.9's F8) ----------

/// The add-on's line when the DLL unloads from a game that goes on running (lib.rs): not an end.
const UNLOADED: &str = "Unloaded from a running game";
/// A panic of the add-on's, written straight to the file (lib.rs's panic hook).
const PANIC: &str = "hooks::panic:";
/// The add-on's line naming the game's executable (`Running Blacklist_DX11_game.exe, started by
/// the launcher`).
const RUNNING: &str = "Running ";
/// A run shorter than this is Steam's or Ubisoft Connect's start-and-close, not a game played
/// (the launcher's `SHORT_RUN_SECS`, the add-on's stub log).
const SILENT_END_SHORTEST: i64 = 10;
/// The file beside the log that names the silent end sent already (its time, [`Crash::at`]): the
/// launcher sends it as soon as the game has gone, and the add-on doesn't send it again at the
/// next start.
pub const SILENT_END_SENT: &str = "bl-tracing.silent-end.sent";

/// The last run of `log` (a game that has ended) as a silent end, if it was one: its log just
/// stops, with no closing line (`The game is closing`, or the add-on unloaded from a running
/// game), no crash or freeze line, no unhandled exception and no panic of the add-on's, after
/// at least [`SILENT_END_SHORTEST`]. Something ended the game without a word: Task Manager, a
/// fail-fast (`0xC0000409`, which no exception handler sees), another program's hook, power.
///
/// `exit_code` is the game's, when the launcher started it and saw it end: a normal quit (0) and
/// Windows closing it (`0xC000013A`: a shutdown or sign-out) aren't silent ends.
pub fn silent_end(log: &str, exit_code: Option<u32>) -> Option<Crash> {
    if matches!(exit_code, Some(0 | 0xC000_013A)) {
        return None;
    }
    let runs = runs(log);
    let run = runs.last()?;
    if !run.iter().any(|l| starts_run(l)) {
        return None;
    }
    let mut times = run.iter().filter_map(|l| crate::diagnostics::line_time(l));
    let first = times.next()?;
    let last = times.last().unwrap_or(first);
    if last - first < SILENT_END_SHORTEST {
        return None;
    }
    let ended_with_a_word = run
        .iter()
        .any(|l| (l.contains(" hooks: ") && (l.contains(CLOSING) || l.contains(UNLOADED))) || l.contains(UNHANDLED) || l.contains(PANIC));
    if ended_with_a_word || in_run(run).iter().any(|c| c.fatal) {
        return None;
    }
    let release = run
        .iter()
        .find_map(|l| after(l, RELEASE_LINE).filter(|_| l.contains(" hooks: ")))
        .map(str::trim)
        .filter(|r| !r.is_empty() && r.len() <= 32 && r.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')));
    let exe = run
        .iter()
        .filter(|l| l.contains(" hooks: "))
        .filter_map(|l| after(l, RUNNING))
        .map(|rest| rest.split(',').next().unwrap_or_default().trim())
        .find(|e| (1..=64).contains(&e.len()) && e.to_ascii_lowercase().ends_with(".exe") && e.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')))
        .unwrap_or_default();
    let code = match exit_code {
        None => "the log just stopped, exit code not known".to_string(),
        Some(c) => match crash_exit_code(c) {
            Some(what) => format!("the log just stopped, exit code {c:#010X} {what}"),
            None => format!("the log just stopped, exit code {c:#010X}"),
        },
    };
    let mut doing = format!("ran {} s", last - first);
    if let Some(overlays) = run.iter().rev().find_map(|l| other_overlays_line(l)) {
        doing.push_str("; other overlays: ");
        doing.push_str(overlays);
    }
    // Where the last line is from, not what it says (a chat line, another player's name): a
    // crash record holds nothing of the player's.
    if let Some(source) = run.iter().rev().find(|l| crate::diagnostics::line_time(l).is_some()).and_then(|l| line_source(l)) {
        doing.push_str("; last line: ");
        doing.push_str(&source);
    }
    Some(Crash {
        kind: Kind::SilentEnd,
        at: last,
        code,
        place: exe.to_string(),
        stack: String::new(),
        registers: String::new(),
        callers: String::new(),
        doing,
        fatal: true,
        release: release.map(str::to_string),
    })
}

/// Where a log line is from, without what it says: its level, target and source line
/// (`INFO hooks::chat: 325`), from `<time> <level> [thread] [spans] <target>: <line>: <message>`.
fn line_source(line: &str) -> Option<String> {
    let mut words = line.split_whitespace().skip(1);
    let level = words.next().filter(|w| matches!(*w, "TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR"))?;
    let words: Vec<&str> = words.collect();
    fn number(w: &str) -> Option<&str> {
        w.strip_suffix(':').filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
    let at = words.iter().position(|w| number(w).is_some())?;
    let target = words.get(at.checked_sub(1)?)?.strip_suffix(':')?;
    let fits = (1..=64).contains(&target.len()) && target.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'));
    fits.then(|| format!("{level} {target}: {}", number(words[at]).unwrap_or_default()))
}

// ---------- Other overlays (0.5.9's F9) ----------

/// Other programs' overlays, by the DLL they load into the game, and the short name crash and
/// freeze records give them (their `doing` is cut at 190 characters). RivaTuner (with MSI
/// Afterburner) clashes with ours unless its Detours hooking is on (docs/future-investigations.md).
/// The game is 32-bit, so the `64` ones never load into it; listed all the same.
pub const OTHER_OVERLAYS: [(&str, &str); 6] = [
    ("RTSSHooks.dll", "RTSS"),
    ("RTSSHooks64.dll", "RTSS"),
    ("GameOverlayRenderer.dll", "Steam"),
    ("GameOverlayRenderer64.dll", "Steam"),
    ("DiscordHook.dll", "Discord"),
    ("DiscordHook64.dll", "Discord"),
];

/// The add-on's line at the overlay's start that names them ([`other_overlays_text`]); a silent
/// end carries it.
pub const OTHER_OVERLAYS_LINE: &str = "Other overlays in the game: ";

/// The overlay text of a real add-on overlay log line (`hooks::overlay`), or None: a chat line
/// or another player's text that merely contains [`OTHER_OVERLAYS_LINE`] is ignored, and what
/// follows must be only the known overlay DLL names (or `none`), so nothing of the player's can
/// leak into a crash record's `doing`.
fn other_overlays_line(line: &str) -> Option<&str> {
    let marker = line.find(OTHER_OVERLAYS_LINE)?;
    let mut before = line[..marker].trim_end();
    // The overlay's log line carries its source line number: `hooks::overlay: 3670: Other...`.
    if let Some((head, number)) = before.rsplit_once(' ') {
        if number.strip_suffix(':').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            before = head.trim_end();
        }
    }
    if !(before.ends_with(" hooks::overlay:") || before == "hooks::overlay:") {
        return None;
    }
    let text = line[marker + OTHER_OVERLAYS_LINE.len()..].trim();
    let known = |dll: &str| OTHER_OVERLAYS.iter().any(|(name, _)| *name == dll);
    let valid = text == "none" || (!text.is_empty() && text.split(", ").all(known));
    valid.then_some(text)
}

/// The DLLs of [`OTHER_OVERLAYS`] whose bits are set in `loaded` (bit `i`: the `i`th), as the
/// overlay's start line gives them: `RTSSHooks.dll, DiscordHook.dll`, or `none`.
pub fn other_overlays_text(loaded: u32) -> String {
    let dlls: Vec<&str> = OTHER_OVERLAYS
        .iter()
        .enumerate()
        .filter(|(i, _)| loaded & (1 << i) != 0)
        .map(|(_, (dll, _))| *dll)
        .collect();
    if dlls.is_empty() {
        "none".to_string()
    } else {
        dlls.join(", ")
    }
}

/// The short names of those in `loaded`, each once, in [`OTHER_OVERLAYS`]' order: `RTSS, Discord`.
pub fn other_overlays_short(loaded: u32) -> String {
    let mut names: Vec<&str> = Vec::new();
    for (i, (_, short)) in OTHER_OVERLAYS.iter().enumerate() {
        if loaded & (1 << i) != 0 && !names.contains(short) {
            names.push(short);
        }
    }
    names.join(", ")
}

// ---------- Exceptions the add-on's handler doesn't list (0.5.9's F10) ----------

/// Whether an exception code the crash handler doesn't list is worth the one line a run has for
/// one: a warning or an error (its top two bits `10` or `11`, a C++ exception among them), not
/// success or information (a thread being named, `0x406D1388`; debug output, `0x40010006`).
pub fn unlisted_worth_a_line(code: u32) -> bool {
    code >> 30 >= 2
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

/// What a game's exit code says of a crash, when it says one: Windows' exception codes a
/// process ends with when nothing handled the exception, as the launcher sees the game's exit
/// code. Not codes that aren't a crash: Ctrl+C or Windows closing it (0xC000013A), a debugger
/// or shutdown (0x40010004), a start that failed for a missing DLL (0xC0000135), an antivirus
/// refusing the file (0xC0000906), nor codes no Windows exception has (0xCFFFFFFF: the add-on's
/// own panic in its unload, before 0.5.8).
pub fn crash_exit_code(code: u32) -> Option<&'static str> {
    Some(match code {
        0xC000_0005 => "access violation",
        0xC000_0006 => "in-page error",
        0xC000_001D => "illegal instruction",
        0xC000_0025 => "noncontinuable exception",
        0xC000_008C => "array bounds exceeded",
        0xC000_008D..=0xC000_0093 => "floating-point exception",
        0xC000_0094 => "integer divide by zero",
        0xC000_0095 => "integer overflow",
        0xC000_0096 => "privileged instruction",
        0xC000_0017 => "out of memory",
        0xC000_009A => "insufficient system resources",
        0xC000_00FD => "stack overflow",
        0xC000_0374 => "heap corruption",
        0xC000_0409 => "stack buffer overrun or fail-fast",
        0xC000_0417 => "invalid C runtime parameter",
        0xC000_0420 => "assertion failure",
        0x8000_0001 => "guard page violation",
        0x8000_0002 => "datatype misalignment",
        0x8000_0003 => "breakpoint",
        0xE06D_7363 => "unhandled C++ exception",
        _ => return None,
    })
}

/// An exit code as a report gives it (`0xC0000005`, as Windows shows it), as a number.
pub fn parse_exit_code(text: &str) -> Option<u32> {
    let hex = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    if hex.is_empty() || hex.len() > 8 {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

#[cfg(test)]
mod exit_code_tests {
    use super::*;

    #[test]
    fn crash_exit_codes_are_windows_exceptions_only() {
        let named = |t: &str| parse_exit_code(t).and_then(crash_exit_code);
        assert_eq!(named("0xC0000005"), Some("access violation"));
        assert_eq!(named("0xC0000409"), Some("stack buffer overrun or fail-fast"));
        assert_eq!(named("0xC0000017"), Some("out of memory"));
        assert_eq!(named("0xC000009A"), Some("insufficient system resources"));
        assert_eq!(named("0xC00000FD"), Some("stack overflow"));
        assert_eq!(named("0xC0000374"), Some("heap corruption"));
        assert_eq!(named("0x80000003"), Some("breakpoint"));
        assert_eq!(named("0xc0000090"), Some("floating-point exception"), "lower case too");
        for not in [
            "0x00000000",
            "0x00000001",
            "0xC000013A",
            "0x40010004",
            "0xC0000135",
            "0xC0000906",
            "0xCFFFFFFF",
            "unknown",
            "running",
            "",
            "0x",
            "0x1C0000005",
        ] {
            assert_eq!(named(not), None, "{not}");
        }
    }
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

    /// A run of five minutes whose log just stops: shimo's (9 Dec 2026).
    const STOPPED: &str = "\
2026-12-09T10:00:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-12-09T10:00:00.100000Z  INFO ThreadId(01) hooks: 779: 5th Echelon add-on release 0.5.8
2026-12-09T10:00:00.200000Z  INFO ThreadId(01) hooks: 696: Running Blacklist_DX11_game.exe, started by the launcher
2026-12-09T10:00:25.000000Z  INFO      overlay-thread ThreadId(05) hooks::overlay: 3670: Other overlays in the game: RTSSHooks.dll
2026-12-09T10:04:59.000000Z  INFO      overlay-chat ThreadId(17) hooks::chat: 325: Chat: 3 new messages
";

    #[test]
    fn a_log_that_just_stops_is_a_silent_end() {
        let c = silent_end(STOPPED, None).expect("a silent end");
        assert_eq!(c.kind, Kind::SilentEnd);
        assert_eq!(c.kind.as_str(), "silent_end");
        assert_eq!(c.at, crate::diagnostics::line_time("2026-12-09T10:04:59").unwrap(), "when the log stopped");
        assert_eq!(c.code, "the log just stopped, exit code not known");
        assert_eq!(c.place, "Blacklist_DX11_game.exe");
        assert_eq!(c.signature(), "silent end in Blacklist_DX11_game.exe");
        assert_eq!(
            c.doing, "ran 299 s; other overlays: RTSSHooks.dll; last line: INFO hooks::chat: 325",
            "where the last line is from, not what it says"
        );
        assert_eq!(c.release.as_deref(), Some("0.5.8"));
        assert!(c.fatal);
        // Not one of the crashes the coordinator counts from reports' logs.
        assert!(crashes(STOPPED).is_empty());
    }

    #[test]
    fn a_silent_end_says_the_exit_code_the_launcher_saw() {
        assert_eq!(
            silent_end(STOPPED, Some(0xC000_0409)).unwrap().code,
            "the log just stopped, exit code 0xC0000409 stack buffer overrun or fail-fast"
        );
        assert_eq!(silent_end(STOPPED, Some(1)).unwrap().code, "the log just stopped, exit code 0x00000001");
        // A normal quit, and Windows closing it (a shutdown): not silent ends.
        assert!(silent_end(STOPPED, Some(0)).is_none());
        assert!(silent_end(STOPPED, Some(0xC000_013A)).is_none());
    }

    #[test]
    fn a_log_that_says_how_it_ended_is_no_silent_end() {
        let with = |line: &str| format!("{STOPPED}2026-12-09T10:05:00.000000Z {line}\n");
        for ended in [
            "  INFO hooks: The game is closing (a normal exit)",
            "  INFO hooks: Unloaded from a running game",
            " ERROR hooks::crash: The game is closing on an unhandled exception 0xC0000005 at Blacklist_DX11_game.exe+0x6f205a",
            " ERROR hooks::panic: Panic occurred in file 'x.rs' at line 1 | boom",
            "ERROR hooks::crash: The game hit an exception: 0xC0000005 access violation (reading 0x00000538) at Blacklist_DX11_game.exe+0x6f205a. On the stack: Blacklist_DX11_game.exe+0xa94680. If the game handles it, it carries on.",
            "ERROR hooks::crash: The game froze: no frame for 11 s; the thread that draws (thread 1) is at Blacklist_DX11_game.exe+0x123456. On the stack: ntdll.dll+0x1",
        ] {
            assert!(silent_end(&with(ended), None).is_none(), "{ended}");
        }
    }

    #[test]
    fn only_the_last_run_of_a_played_game_can_end_silently() {
        // A run of a few seconds (Steam's start-and-close).
        let short = "\
2026-12-09T10:00:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-12-09T10:00:04.000000Z  INFO ThreadId(01) hooks::overlay: 1: something
";
        assert!(silent_end(short, None).is_none());
        // No `attaching` line: not the add-on's run, or a log read from its end.
        assert!(silent_end("2026-12-09T10:00:00Z a\n2026-12-09T10:09:00Z b\n", None).is_none());
        assert!(silent_end("", None).is_none());
        // The run that stopped, then one that closed: the last one closed.
        let closed = format!(
            "{STOPPED}2026-12-09T10:06:00.000000Z  INFO ThreadId(01) hooks: 591: attaching\n2026-12-09T10:20:00.000000Z  INFO hooks: The game is closing (a normal exit)\n"
        );
        assert!(silent_end(&closed, None).is_none());
        // A closed run, then the one that stopped: that one.
        let stopped_after = format!(
            "2026-12-09T09:00:00.000000Z  INFO ThreadId(01) hooks: 591: attaching\n2026-12-09T09:30:00.000000Z  INFO hooks: The game is closing (a normal exit)\n{STOPPED}"
        );
        assert_eq!(silent_end(&stopped_after, None).unwrap().doing.split(';').next(), Some("ran 299 s"));
    }

    #[test]
    fn a_silent_end_without_the_newer_lines_has_less_to_say() {
        let old = "\
2026-12-09T10:00:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-12-09T10:01:00.000000Z  WARN hooks::chat: 325: Kiwi: see you
";
        let c = silent_end(old, None).unwrap();
        assert_eq!(c.place, "");
        assert_eq!(c.signature(), "silent end");
        assert_eq!(c.release, None);
        assert_eq!(c.doing, "ran 60 s; last line: WARN hooks::chat: 325");
        // A line in spans, and one that isn't the add-on's form: its source, or nothing.
        assert_eq!(
            line_source("2026-11-04T21:13:06.800418Z  INFO ThreadId(01) UPLAY_SAVE_Close{out_save_handle=0x23e883d0}: hooks::uplay_r1_loader::save: 54: UPLAY_SAVE_Close")
                .as_deref(),
            Some("INFO hooks::uplay_r1_loader::save: 54")
        );
        assert_eq!(line_source("2026-11-04T21:13:06Z  INFO hooks: The game is closing (a normal exit)"), None);
        assert_eq!(line_source("2026-11-04T21:13:06Z something 12: else"), None);
    }

    #[test]
    fn other_overlays_are_named_by_their_dlls_and_short_names() {
        // The game (crash.rs) finds them by these names, loaded or not; the bits follow the list.
        assert_eq!(OTHER_OVERLAYS[0].0, "RTSSHooks.dll");
        assert!(OTHER_OVERLAYS.iter().all(|(dll, _)| dll.ends_with(".dll")));
        assert_eq!(other_overlays_text(0), "none");
        assert_eq!(other_overlays_text(1 | (1 << 4)), "RTSSHooks.dll, DiscordHook.dll");
        assert_eq!(other_overlays_short(0), "");
        assert_eq!(other_overlays_short(1 | (1 << 1) | (1 << 2)), "RTSS, Steam", "each once");
        // Bits past the list are nothing.
        assert_eq!(other_overlays_text(1 << 20), "none");
    }

    /// A chat message can spell the overlay line's words: it's not the add-on's overlay log,
    /// and its text must never leak into a silent end's `doing`.
    #[test]
    fn a_spoofed_other_overlays_line_is_ignored() {
        let log = "\
2026-12-09T10:00:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-12-09T10:01:00.000000Z  INFO ThreadId(17) hooks::chat: 325: Other overlays in the game: SecretOverlay.dll
2026-12-09T10:01:30.000000Z  INFO ThreadId(17) hooks::overlay: 3670: Other overlays in the game: A Player's Name
2026-12-09T10:02:00.000000Z  INFO ThreadId(17) hooks::chat: 325: Chat: 2 new messages
";
        let c = silent_end(log, None).expect("a silent end");
        assert_eq!(c.doing, "ran 120 s; last line: INFO hooks::chat: 325");
        assert!(!c.doing.contains("other overlays"), "{:?}", c.doing);
        assert!(!c.doing.contains("SecretOverlay") && !c.doing.contains("Player"), "{:?}", c.doing);
        // A real overlay line still counts; `none` is accepted.
        let real = STOPPED.replace("RTSSHooks.dll", "none");
        assert_eq!(silent_end(&real, None).unwrap().doing, "ran 299 s; other overlays: none; last line: INFO hooks::chat: 325");
    }

    /// A handled exception earlier in the run doesn't hide a silent stop later: only a fatal
    /// crash (or freeze) means the log didn't just stop.
    #[test]
    fn a_handled_exception_doesnt_mask_a_silent_end() {
        let log = "\
2026-12-09T10:00:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-12-09T10:01:00.000000Z ERROR hooks::crash: The game hit an exception: 0xC0000005 access violation (reading 0x00000538) at Blacklist_DX11_game.exe+0x6f205a. On the stack: Blacklist_DX11_game.exe+0xa94680. If the game handles it, it carries on.
2026-12-09T10:04:59.000000Z  INFO ThreadId(17) hooks::chat: 325: Chat: 3 new messages
";
        let c = silent_end(log, None).expect("a silent end after a handled exception");
        assert_eq!(c.kind, Kind::SilentEnd);
        assert_eq!(c.doing, "ran 299 s; last line: INFO hooks::chat: 325");
        let recovered = "\
2026-12-09T10:00:00.000000Z  INFO ThreadId(01) hooks: 591: attaching
2026-12-09T10:00:42.988000Z ERROR hooks::crash: The game froze: no frame for 11 s; the thread that draws (thread 1) is at ntdll.dll+0x7826c. On the stack: Blacklist_DX11_game.exe+0x123456
2026-12-09T10:00:42.989000Z ERROR hooks::crash: The game froze: no frame for 11 s; the main thread (thread 2) is at ntdll.dll+0x88d802. On the stack: ntdll.dll+0x93dc9
2026-12-09T10:00:52.000000Z  INFO      freeze-watch ThreadId(02) hooks::crash: 1: The game's frames came back: it was frozen for 50 s
2026-12-09T10:04:59.000000Z  INFO ThreadId(17) hooks::chat: 325: Chat: 3 new messages
";
        let c = silent_end(recovered, None).expect("a silent end after a recovered freeze");
        assert_eq!(c.kind, Kind::SilentEnd);
    }

    #[test]
    fn unlisted_exceptions_worth_a_line_are_warnings_and_errors() {
        assert!(unlisted_worth_a_line(0xE06D_7363), "a C++ exception");
        assert!(unlisted_worth_a_line(0xC000_0409));
        assert!(unlisted_worth_a_line(0x8000_0003), "a breakpoint");
        assert!(!unlisted_worth_a_line(0x406D_1388), "a thread being named");
        assert!(!unlisted_worth_a_line(0x4001_0006), "debug output");
        assert!(!unlisted_worth_a_line(0x0000_0001));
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
