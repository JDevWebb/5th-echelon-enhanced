//! Known cheat tools running beside the game (0.5.8, report only; the user's decision, 1 Dec
//! 2026). Some trainers never change the game's code: they write values into its memory from
//! their own process (sILeNt heLLsCrEAm's, Cheat Engine's "freeze"), which the code check
//! (`code_check`) can't see. While the game runs, this looks for the tools themselves:
//!
//! * processes by their file name (Cheat Engine, CheatEvolution, ALI213's starter, WeMod's
//!   services), and any process run from Cheat Engine's trainer folder (`%TEMP%\cetrainers`,
//!   where MrAntiFun's and Abolfazl.k's trainers unpack Cheat Engine);
//! * windows whose title names a trainer and this game ("Splinter Cell Blacklist … Trainer",
//!   FLiNG's, LinGon's), or Cheat Engine, or Cheat Happens' MegaTrainer eXperience, unless a web
//!   browser owns the window (a search or a download page, not a tool running: 0.5.9);
//! * DLLs loaded into the game: Cheat Engine's injected ones, ALI213's, and `Trainer.dll`.
//!
//! **Only what it recognises is sent**, by the tool's name (and a matching window's title, which
//! names the game): never a list of the PC's programs or windows, and no paths. The launcher
//! tells every player once that this happens and why (`Prefs::tell_tool_scan`).

use std::collections::BTreeSet;
use std::time::Duration;

use tracing::warn;

/// The first look, and how often after it.
const FIRST: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(120);

/// A process's file name, lowercased, and what it is.
const PROCESSES: &[(&str, &str)] = &[
    ("cheatevolution.exe", "CheatEvolution (a Cheat Engine fork)"),
    ("gcstarter.exe", "ALI213's trainer"),
    ("wemod.exe", "WeMod"),
    ("wemodauxiliaryservice.exe", "WeMod"),
    ("wandauxiliaryservice.exe", "WeMod"),
];

/// DLLs in the game's own process, lowercased.
const MODULES: &[(&str, &str)] = &[
    ("speedhack-i386.dll", "Cheat Engine's speed hack, injected"),
    ("vehdebug-i386.dll", "Cheat Engine's debugger, injected"),
    ("luaclient-i386.dll", "Cheat Engine's Lua client, injected"),
    ("winhook-i386.dll", "Cheat Engine's window hook, injected"),
    ("allochook-i386.dll", "Cheat Engine's allocation hook, injected"),
    ("gctrainer.dll", "ALI213's trainer, injected"),
    ("gcguarder.dll", "ALI213's trainer, injected"),
    ("trainer.dll", "an injected Trainer.dll"),
];

/// What `name` (a process's file name) and `path` (its full path, if known) are, if a known tool.
fn process_tool(name: &str, path: &str) -> Option<String> {
    let name = name.to_lowercase();
    let path = path.to_lowercase().replace('/', "\\");
    if name.starts_with("cheatengine") {
        return Some(String::from("Cheat Engine"));
    }
    if path.contains("\\cetrainers\\") {
        return Some(String::from("a Cheat Engine trainer (run from its cetrainers folder)"));
    }
    PROCESSES.iter().find(|(n, _)| name == *n).map(|(_, what)| (*what).to_string())
}

/// What a window titled `title` is, if a known tool's.
fn window_tool(title: &str) -> Option<String> {
    let t = title.to_lowercase();
    if t.contains("cheat engine") {
        return Some(String::from("Cheat Engine"));
    }
    if t.contains("megatrainer") {
        return Some(String::from("Cheat Happens' MegaTrainer eXperience"));
    }
    let names_game = t.contains("blacklist") || t.contains("splinter cell") || t.contains("splintercell");
    if t.contains("trainer") && names_game {
        // The title names the game, so it's said (cut short): it tells which trainer.
        let shown: String = title.chars().filter(|c| !c.is_control()).take(60).collect();
        return Some(format!("a trainer window (\"{shown}\")"));
    }
    None
}

/// What a DLL loaded in the game (its file name) is, if a known tool's.
fn module_tool(file: &str) -> Option<String> {
    let f = file.to_lowercase();
    let f = f.rsplit(['\\', '/']).next().unwrap_or(&f);
    MODULES.iter().find(|(n, _)| f == *n).map(|(_, what)| (*what).to_string())
}

#[cfg(target_os = "windows")]
mod os {
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> isize;
        fn Process32FirstW(snapshot: isize, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: isize, entry: *mut ProcessEntry) -> i32;
        fn OpenProcess(access: u32, inherit: i32, id: u32) -> isize;
        fn QueryFullProcessImageNameW(process: isize, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(callback: extern "system" fn(isize, isize) -> i32, param: isize) -> i32;
        fn GetWindowTextW(window: isize, text: *mut u16, max: i32) -> i32;
        fn IsWindowVisible(window: isize) -> i32;
        fn GetWindowThreadProcessId(window: isize, process: *mut u32) -> u32;
    }

    /// `PROCESSENTRY32W`.
    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        process: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        exe: [u16; 260],
    }

    /// The running processes: id, file name and full path (empty when Windows won't say).
    pub fn processes() -> Vec<(u32, String, String)> {
        let mut out = Vec::new();
        // SAFETY: plain Win32 calls on a snapshot this function owns and closes.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(0x2, 0);
            if snapshot == -1 || snapshot == 0 {
                return out;
            }
            let mut entry: ProcessEntry = std::mem::zeroed();
            entry.size = std::mem::size_of::<ProcessEntry>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry) != 0;
            while more && out.len() < 4096 {
                let n = entry.exe.iter().position(|c| *c == 0).unwrap_or(entry.exe.len());
                let name = String::from_utf16_lossy(&entry.exe[..n]);
                let mut path = String::new();
                // PROCESS_QUERY_LIMITED_INFORMATION.
                let handle = OpenProcess(0x1000, 0, entry.process);
                if handle != 0 {
                    let mut buf = [0u16; 520];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) != 0 {
                        path = String::from_utf16_lossy(&buf[..len as usize]);
                    }
                    CloseHandle(handle);
                }
                out.push((entry.process, name, path));
                more = Process32NextW(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
        }
        out
    }

    extern "system" fn each_window(window: isize, param: isize) -> i32 {
        // SAFETY: `param` is the Vec `windows` passed below, alive for the whole EnumWindows call.
        let titles = unsafe { &mut *(param as *mut Vec<(String, u32)>) };
        if titles.len() >= 4096 {
            return 0;
        }
        let mut buf = [0u16; 256];
        // SAFETY: a window handle from EnumWindows, into a buffer of its stated size.
        let n = unsafe {
            if IsWindowVisible(window) == 0 {
                return 1;
            }
            GetWindowTextW(window, buf.as_mut_ptr(), buf.len() as i32)
        };
        if n > 0 {
            let mut owner = 0u32;
            // SAFETY: the same window handle, and a u32 to write its process's id to.
            unsafe { GetWindowThreadProcessId(window, &mut owner) };
            titles.push((String::from_utf16_lossy(&buf[..n as usize]), owner));
        }
        1
    }

    /// The visible top-level windows' titles, and their processes' ids (0: not known).
    pub fn windows() -> Vec<(String, u32)> {
        let mut titles: Vec<(String, u32)> = Vec::new();
        // SAFETY: the callback only touches `titles`, which outlives the call.
        unsafe { EnumWindows(each_window, std::ptr::addr_of_mut!(titles) as isize) };
        titles
    }
}

/// The known tools among what's running now (sorted, each once): processes (id, file name, path),
/// windows (title, owner's process id) and the game's DLLs. A window a web browser owns is a page
/// or a tab, so its title doesn't count.
fn found(processes: &[(u32, String, String)], windows: &[(String, u32)], modules: &[String]) -> BTreeSet<String> {
    let browsers: BTreeSet<u32> = processes
        .iter()
        .filter(|(id, n, _)| *id != 0 && hooks_config::fair_play::browser_process(n))
        .map(|(id, _, _)| *id)
        .collect();
    let mut out = BTreeSet::new();
    out.extend(processes.iter().filter_map(|(_, n, p)| process_tool(n, p)));
    out.extend(windows.iter().filter(|(_, owner)| !browsers.contains(owner)).filter_map(|(t, _)| window_tool(t)));
    out.extend(modules.iter().filter_map(|m| module_tool(m)));
    out
}

/// Looks now and then while the game runs, and tells the server of tools not said yet.
#[cfg(target_os = "windows")]
pub fn start() {
    let wine = hooks_config::running_under_wine();
    let spawned = std::thread::Builder::new().name("fe-tool-scan".into()).spawn(move || {
        std::thread::sleep(FIRST);
        let mut said: BTreeSet<String> = BTreeSet::new();
        loop {
            let now = found(&os::processes(), &os::windows(), &crate::code_check::modules());
            let new: Vec<&String> = now.iter().filter(|t| !said.contains(*t)).collect();
            if !new.is_empty() {
                let in_match = if crate::round_state::current().1 { ", in a match under way" } else { "" };
                let detail = format!("known cheat tools running with the game{in_match}: {}", now.iter().cloned().collect::<Vec<_>>().join("; "));
                warn!("Tool scan: {detail}");
                #[allow(clippy::cast_precision_loss)]
                crate::api::fair_play_check("tools", &detail, now.len() as f64, wine);
                said.extend(now);
            }
            std::thread::sleep(EVERY);
        }
    });
    if let Err(e) = spawned {
        warn!("Tool scan: couldn't start ({e})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_processes_are_named() {
        assert_eq!(process_tool("cheatengine-x86_64-SSE4-AVX2.exe", "").as_deref(), Some("Cheat Engine"));
        assert_eq!(process_tool("WeMod.exe", "C:\\Users\\a\\AppData\\Local\\WeMod\\app-9\\WeMod.exe").as_deref(), Some("WeMod"));
        assert!(process_tool("anything.exe", "C:\\Users\\a\\AppData\\Local\\Temp\\cetrainers\\CET1.tmp\\extracted\\anything.exe").is_some());
        assert_eq!(process_tool("GCStarter.exe", "").as_deref(), Some("ALI213's trainer"));
        // Everyday programs aren't.
        for p in ["explorer.exe", "Discord.exe", "steam.exe", "chrome.exe", "Wand.exe", "Blacklist_DX11_game.exe"] {
            assert!(process_tool(p, "C:\\Program Files\\x\\y.exe").is_none(), "{p}");
        }
    }

    #[test]
    fn trainer_windows_must_name_this_game() {
        assert!(window_tool("Splinter Cell Blacklist v1.0-1.03 Plus 10 Trainer").is_some());
        assert!(window_tool("Cheat Engine 7.5").is_some());
        assert!(window_tool("MegaTrainer eXperience").is_some());
        assert!(window_tool("Personal Trainer - workout notes.docx - Word").is_none());
        assert!(window_tool("Blacklist - Google Chrome").is_none());
    }

    #[test]
    fn known_modules_and_only_those() {
        assert!(module_tool("C:\\x\\speedhack-i386.dll").is_some());
        assert!(module_tool("C:\\Users\\a\\Desktop\\Trainer.dll").is_some());
        assert!(module_tool("C:\\Windows\\SysWOW64\\kernel32.dll").is_none());
        assert!(module_tool("uplay_r1_loader.dll").is_none());
    }

    /// The scan on this PC (Windows; run by hand: `--ignored scan_this_pc`): it lists and names
    /// without failing, and finds the PC's processes and windows.
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore]
    fn scan_this_pc() {
        let (p, w, m) = (os::processes(), os::windows(), crate::code_check::modules());
        let with_paths = p.iter().filter(|(_, _, path)| !path.is_empty()).count();
        println!(
            "{} processes ({with_paths} with paths), {} windows, {} modules; found {:?}",
            p.len(),
            w.len(),
            m.len(),
            found(&p, &w, &m)
        );
        assert!(p.len() > 5 && with_paths > 0 && p.iter().any(|(_, n, _)| n.eq_ignore_ascii_case("explorer.exe") || n.eq_ignore_ascii_case("svchost.exe")));
    }

    #[test]
    fn each_tool_is_said_once() {
        let procs = vec![
            (1, String::from("cheatengine-i386.exe"), String::new()),
            (2, String::from("cheatengine-x86_64.exe"), String::new()),
        ];
        let wins = vec![(String::from("Cheat Engine 7.5"), 2)];
        let f = found(&procs, &wins, &[]);
        assert_eq!(f.into_iter().collect::<Vec<_>>(), ["Cheat Engine"]);
    }

    #[test]
    fn a_browsers_tab_naming_a_trainer_isnt_one() {
        let procs = vec![(10, String::from("firefox.exe"), String::new()), (20, String::from("FLiNG Trainer.exe"), String::new())];
        // A search in a browser: not a tool.
        let search = (String::from("splinter cell trainer - Recherche Google \u{2014} Mozilla Firefox"), 10);
        assert!(found(&procs, std::slice::from_ref(&search), &[]).is_empty());
        // The same title from another program is; a process match stays whatever its windows.
        let trainer = (String::from("Splinter Cell Blacklist v1.03 Plus 12 Trainer"), 20);
        assert_eq!(found(&procs, &[search.clone(), trainer], &[]).len(), 1);
        let with_wemod = vec![(10, String::from("firefox.exe"), String::new()), (30, String::from("WeMod.exe"), String::new())];
        let wemod = (String::from("WeMod"), 30);
        assert_eq!(found(&with_wemod, &[search.clone(), wemod], &[]).into_iter().collect::<Vec<_>>(), ["WeMod"]);
        // An owner not known (0) isn't taken for a browser.
        assert_eq!(found(&procs, &[(search.0, 0)], &[]).len(), 1);
    }
}
