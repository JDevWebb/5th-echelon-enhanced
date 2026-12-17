//! Checks that every crash fix (and the quick start) finds its place in the game's executables, without starting the
//! game: the same search the hooks run on the game as loaded (`hooks_addresses::crash_fixes`),
//! on the files.
//!
//!   check_crash_fixes <game folder or executable> ...
//!
//! A folder is searched for `Blacklist_game.exe` (DX9) and `Blacklist_DX11_game.exe`, in it and
//! in `src/SYSTEM`. Prints what each fix found, and exits 1 when any fix wouldn't go in.

use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use hooks_addresses::catalogue;
use hooks_addresses::chat_relay;
use hooks_addresses::crash_fixes::ai_guards;
use hooks_addresses::crash_fixes::async_linker;
use hooks_addresses::crash_fixes::disruption;
use hooks_addresses::crash_fixes::gear_list;
use hooks_addresses::crash_fixes::load_order;
use hooks_addresses::crash_fixes::migration;
use hooks_addresses::crash_fixes::movement;
use hooks_addresses::crash_fixes::null_guards;
use hooks_addresses::crash_fixes::particle;
use hooks_addresses::crash_fixes::peer_wait;
use hooks_addresses::crash_fixes::perception;
use hooks_addresses::crash_fixes::ragdoll;
use hooks_addresses::crash_fixes::scheme_pool;
use hooks_addresses::crash_fixes::storm;
use hooks_addresses::crash_fixes::tagging_device;
use hooks_addresses::crash_fixes::teams;
use hooks_addresses::crash_fixes::texture_upload;
use hooks_addresses::crash_fixes::umd_read;
use hooks_addresses::crash_fixes::voice_device;
use hooks_addresses::crash_fixes::Image;
use hooks_addresses::engine_tables;
use hooks_addresses::host_migration;
use hooks_addresses::loadout_chooser;
use hooks_addresses::mouse_turn;
use hooks_addresses::quick_start;
use hooks_addresses::unreachable;

const EXECUTABLES: [&str; 2] = ["Blacklist_game.exe", "Blacklist_DX11_game.exe"];

fn executables(arg: &Path) -> Vec<PathBuf> {
    if !arg.is_dir() {
        return vec![arg.to_path_buf()];
    }
    [arg.to_path_buf(), arg.join("src").join("SYSTEM")]
        .iter()
        .flat_map(|dir| EXECUTABLES.iter().map(move |exe| dir.join(exe)))
        .filter(|p| p.is_file())
        .collect()
}

/// Checks one executable; whether every fix went in.
fn check(path: &Path) -> bool {
    println!("{}", path.display());
    let file = match std::fs::read(path) {
        Ok(file) => file,
        Err(e) => {
            println!("  FAILED: couldn't read it: {e}");
            return false;
        }
    };
    let img = match Image::from_pe(&file) {
        Ok(img) => img,
        Err(e) => {
            println!("  FAILED: {e}");
            return false;
        }
    };
    let mut ok = true;
    let mut report = |fix: &str, found: Result<String, String>| match found {
        Ok(what) => println!("  ok      {fix:<18} {what}"),
        Err(why) => {
            println!("  FAILED  {fix:<18} {why}");
            ok = false;
        }
    };
    report(
        "scheme-pool-fix",
        scheme_pool::locate(&img).map(|s| format!("hook {:#010x}, skip {:#010x}, continue {:#010x}", s.hook, s.skip, s.cont)),
    );
    report(
        "particle-fix",
        particle::locate(&img).map(|s| format!("fill {:#010x} (pushed at {:#010x}), streams {:#010x}", s.fill, s.fill_slot, s.streams)),
    );
    let sites = storm::locate(&img);
    for (what, found) in [("remove", sites.remove), ("state change", sites.set_state), ("ack", sites.on_result)] {
        report(&format!("storm-fix {what}"), found.map(|at| format!("{at:#010x}")));
    }
    report(
        "voice-device-fix",
        voice_device::locate(&img).map(|s| {
            format!(
                "vtables {:#010x}, {:#010x}; teardowns {:#010x}, {:#010x}; callback {:#010x} (slot {:#010x})",
                s.playback_vtable, s.capture_vtable, s.playback_teardown, s.capture_teardown, s.callback, s.callback_slot
            )
        }),
    );
    report(
        "tagging-device-fix",
        tagging_device::locate(&img).map(|s| format!("hook {:#010x}, end {:#010x}, continue {:#010x}", s.hook, s.skip, s.cont)),
    );
    report(
        "perception-fix",
        perception::locate(&img).map(|s| format!("hook {:#010x}, no {:#010x}, continue {:#010x}", s.hook, s.skip, s.cont)),
    );
    report("ragdoll-fix", ragdoll::locate(&img).map(|s| format!("hook {:#010x}, continue {:#010x}", s.hook, s.cont)));
    report("teams-fix", teams::locate(&img).map(|s| format!("hook {:#010x}, continue {:#010x}", s.hook, s.cont)));
    report("movement-fix", movement::locate(&img).map(|s| format!("hook {:#010x}, continue {:#010x}", s.hook, s.cont)));
    report(
        "gear-list-fix",
        gear_list::locate(&img).map(|s| format!("hook {:#010x}, continue {:#010x}, next name {:#010x}", s.hook, s.cont, s.skip)),
    );
    report(
        "disruption-fix",
        disruption::locate(&img).map(|s| format!("lookup {:#010x}, nav-disruption tick {:#010x} (end {:#010x})", s.lookup, s.tick, s.tick_end)),
    );
    report("hit-fix", null_guards::hit(&img).map(|h| format!("actor test {:#010x}, exit {:#010x}", h.site, h.exit)));
    report(
        "stimulus-fix",
        null_guards::stimulus(&img).map(|s| format!("site {:#010x}, next character {:#010x}", s.site, s.next_character)),
    );
    report("held-item-fix", null_guards::held_item(&img).map(|g| format!("getter {g:#010x}")));
    report(
        "extraction-row-fix",
        null_guards::extraction_row(&img).map(|r| {
            format!(
                "sites {:#010x} / {:#010x}, zero {:#010x}, second continues {:#010x} / {:#010x}",
                r.site, r.second, r.zero, r.second_cont, r.skip
            )
        }),
    );
    report(
        "group-fix",
        ai_guards::group_member(&img).map(|g| format!("member test {:#010x}, next member {:#010x}", g.site, g.fail)),
    );
    report(
        "slot-fix",
        ai_guards::player_slot(&img).map(|g| format!("array read {:#010x}, goes on at {:#010x}", g.site, g.fail)),
    );
    report(
        "zone-fix",
        ai_guards::zone(&img).map(|g| format!("zone read {:#010x}, no-zone exit {:#010x}", g.site, g.fail)),
    );
    report(
        "peer-wait-fix",
        peer_wait::locate(&img).map(|w| format!("Sleep call operand {:#010x} (import {:#010x})", w.operand, w.sleep_import)),
    );
    // DirectX 11 only: DirectX 9 uploads its video another way, without this code.
    if path.file_name().is_some_and(|n| n.to_string_lossy().contains("DX11")) {
        report(
            "texture-upload-fix",
            texture_upload::locate(&img).map(|s| format!("copies {:#010x}, {:#010x} (memcpy {:#010x})", s.whole, s.rows, s.memcpy)),
        );
    } else {
        match texture_upload::locate(&img) {
            Err(_) => println!("  ok      {:<18} not in DirectX 9 (as expected)", "texture-upload-fix"),
            Ok(s) => println!(
                "  note    {:<18} found in DirectX 9 too ({:#010x}): the hooks leave it there",
                "texture-upload-fix", s.whole
            ),
        }
    }
    report(
        "load-order-fix",
        load_order::locate(&img).map(|s| format!("reads {:#010x}, {:#010x}, end {:#010x}", s.first, s.second, s.done)),
    );
    report(
        "async-linker-fix",
        async_linker::locate(&img).map(|s| format!("linker read {:#010x}, out of time {:#010x}", s.site, s.stop)),
    );
    report(
        "migration-fix",
        migration::locate(&img)
            .map(|(tick, _)| format!("tick {tick:#010x}"))
            .map_err(|what| format!("{what} wasn't found or didn't match")),
    );
    report("session lock", migration::lock_test(&img).map(|at| format!("test {at:#010x}")));
    report(
        "lost-pistol",
        catalogue::locate(&img).map(|s| format!("XML parse {:#010x}, allocator {:#010x}, free {:#010x}", s.parse, s.alloc_ptr, s.free_ptr)),
    );
    report(
        "umd-read-fix",
        umd_read::locate(&img).map(|s| {
            format!(
                "vtable {:#010x} (Serialize {:#010x}, sync slot {:#010x}, Precache {:#010x}), sync {:#010x}, switches {:#010x}/{:#010x}",
                s.vtable, s.serialize, s.sync_only, s.precache, s.sync, s.linear_on, s.linear_off
            )
        }),
    );
    report(
        "umd-read-fix (file manager)",
        umd_read::locate(&img).and_then(|s| umd_read::locate_manager(&img, s.vtable)).map(|m| {
            format!(
                "vtable {:#010x} (FileSize {:#010x}, CreateFileReader {:#010x}), switch {:#010x}, alloc {:#010x}, reader ctor {:#010x}",
                m.vtable, m.file_size, m.create_reader, m.thread_switch, m.alloc, m.reader_ctor
            )
        }),
    );
    // Not a crash fix, but found the same way: the quick start (QuickStartLobby).
    report(
        "quick-start",
        quick_start::locate(&img).map(|s| format!("{s:#x?}").split_whitespace().collect::<Vec<_>>().join(" ")),
    );
    report(
        "loadout-chooser",
        loadout_chooser::locate(&img).map(|s| format!("compare {:#010x}, choice {:#010x}", s.check, s.choice)),
    );
    // Not a crash fix either: the host passing a player's chat on to the others (ChatRelay).
    report(
        "chat relay",
        chat_relay::locate(&img).map(|s| {
            format!(
                "display {:#010x}, unicast {:#010x}, mode {:#010x}, channel {:#010x}, release {:#010x}, session +{:#x}/+{:#x}",
                s.display, s.unicast, s.mode, s.channel, s.release, s.own_peer, s.peers
            )
        }),
    );
    // Beta (Settings › Beta features): found the same way.
    report(
        "beta: mouse turn",
        mouse_turn::locate(&img).map(|s| format!("{:#010x}, back to {:#010x}", s.patch, s.resume)),
    );
    // Host migration (on by default): both builds.
    report(
        "host migration",
        host_migration::locate(&img).map(|s| {
            format!(
                "setter {:#010x}, check {:#010x}, leader action {:#010x}, sync {:#010x}/{:#010x}, follow task {:#010x}, \
                 FollowDelegate {:#010x}, facade {:#010x}, task runner {:#010x}",
                s.setter, s.check, s.leader_action, s.sync_enter, s.sync_tick, s.follow_task, s.follow_delegate, s.facade, s.facade_gate
            )
        }),
    );
    // Naming the peer Storm couldn't reach (JC4): both builds.
    report(
        "unreachable peers",
        unreachable::locate(&img).map(|s| format!("report {:#010x}, CONNECTION_FAILED {:#010x}", s.report, s.connection_failed)),
    );
    // The engine's tables (match state, witness reports, recordings, the data version file).
    report(
        "engine tables",
        engine_tables::locate(&img).map(|t| {
            format!(
                "objects {:#010x} (lookup {:#010x}), names {:#010x}/{:#010x}, ranges {:#010x} {:#010x} {:#010x}, version count {:#010x}",
                t.object_hash, t.hash_lookup, t.names, t.names_count, t.native_end, t.startup_start, t.startup_end, t.game_version_count
            )
        }),
    );
    ok
}

fn main() -> ExitCode {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if args.is_empty() {
        eprintln!("usage: check_crash_fixes <game folder or executable> ...");
        return ExitCode::from(2);
    }
    let exes: Vec<PathBuf> = args.iter().flat_map(|a| executables(a)).collect();
    if exes.is_empty() {
        eprintln!("no game executable found in {args:?}");
        return ExitCode::from(2);
    }
    let mut all = true;
    for exe in &exes {
        all &= check(exe);
    }
    if all {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
