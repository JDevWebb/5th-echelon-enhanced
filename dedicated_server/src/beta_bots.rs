//! Bots fill empty seats on a beta's test server during a playtest (0.5.7's BP14): this
//! server's side. The bot itself is private (the Storm test bot, never offered as a download);
//! this only starts and stops it.
//!
//! While a playtest that asks for bots is under way, the server writes [`FILE`] each heartbeat:
//! how many seats to fill to, how many players (not bots) are online, the playtest's modes and
//! maps. `dedicated_server --beta-bots "<command>"`, run beside the server on the beta's VPS
//! (never on live servers: the file is written only on a beta's test server), reads it every 15
//! seconds and keeps that many bots running: `<command> --name Bot-1`, `Bot-2`... started as seats
//! are short and stopped (the highest first) as players come, all stopped when the playtest ends.
//! On Linux each bot is also stopped (SIGTERM) when the manager itself ends.

use std::process::Child;

use serde::Deserialize;
use serde::Serialize;

/// Written by the server, in its working directory.
pub const FILE: &str = "beta-bots.json";
/// A bot's name: `Bot-<n>`; players named so aren't counted as players.
pub const PREFIX: &str = "Bot-";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wanted {
    pub playtest: i64,
    /// Seats to fill to (players and bots together).
    pub fill_to: u32,
    /// Players online (not bots).
    pub players: u32,
    #[serde(default)]
    pub modes: String,
    #[serde(default)]
    pub maps: String,
    /// When it was written (Unix seconds): an old file (the server stopped) wants no bots.
    pub at: i64,
}

/// How many bots to run for `w` at `now`: the seats players leave empty, none if the file is
/// more than two minutes old, at most 16.
pub fn bots_wanted(w: Option<&Wanted>, now: i64) -> usize {
    match w {
        Some(w) if now - w.at <= 120 => w.fill_to.saturating_sub(w.players).min(16) as usize,
        _ => 0,
    }
}

/// The server's side: writes what the playtest under way asks for (or takes the file away).
pub fn write(wanted: Option<&Wanted>) {
    match wanted {
        Some(w) if w.fill_to > 0 => {
            if let Ok(s) = serde_json::to_string(w) {
                let _ = std::fs::write(FILE, s);
            }
        }
        _ => {
            let _ = std::fs::remove_file(FILE);
        }
    }
}

/// The bot manager: keeps the bots `FILE` asks for running with `command` until stopped.
pub fn run(command: &str) -> eyre::Result<()> {
    let parts: Vec<&str> = command.split_whitespace().collect();
    let Some((program, base_args)) = parts.split_first() else {
        eyre::bail!("--beta-bots needs the bot's command");
    };
    let mut bots: Vec<(usize, Child)> = Vec::new();
    loop {
        let wanted: Option<Wanted> = std::fs::read_to_string(FILE).ok().and_then(|s| serde_json::from_str(&s).ok());
        let n = bots_wanted(wanted.as_ref(), identity::now());
        // Bots that stopped by themselves go from the list (and come back if still wanted).
        bots.retain_mut(|(i, child)| match child.try_wait() {
            Ok(Some(status)) => {
                eprintln!("{PREFIX}{i} stopped ({status})");
                false
            }
            _ => true,
        });
        while bots.len() > n {
            let (i, mut child) = bots.pop().expect("more than n");
            let _ = child.kill();
            let _ = child.wait();
            eprintln!("{PREFIX}{i} stopped: a player took the seat, or the playtest ended");
        }
        for i in 1..=16 {
            if bots.len() >= n {
                break;
            }
            if bots.iter().any(|(j, _)| *j == i) {
                continue;
            }
            let mut cmd = std::process::Command::new(program);
            cmd.args(base_args).arg("--name").arg(format!("{PREFIX}{i}"));
            if let Some(w) = &wanted {
                cmd.env("FE_PLAYTEST", w.playtest.to_string())
                    .env("FE_PLAYTEST_MODES", &w.modes)
                    .env("FE_PLAYTEST_MAPS", &w.maps);
            }
            // A bot ends with the manager, however the manager ends (the gamebox, 0.5.7: the
            // manager stopped mid-playtest and its bots ran on, holding their seats).
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::process::CommandExt as _;
                // SAFETY: only an async-signal-safe call, in the child before exec.
                unsafe {
                    cmd.pre_exec(|| {
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                        Ok(())
                    });
                }
            }
            match cmd.spawn() {
                Ok(child) => {
                    eprintln!("{PREFIX}{i} started");
                    bots.push((i, child));
                }
                Err(e) => {
                    eprintln!("{PREFIX}{i} didn't start: {e}");
                    break;
                }
            }
        }
        bots.sort_by_key(|(i, _)| *i);
        std::thread::sleep(std::time::Duration::from_secs(15));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bots_fill_the_seats_players_leave() {
        let w = |fill_to, players, at| Wanted {
            playtest: 1,
            fill_to,
            players,
            at,
            ..Wanted::default()
        };
        assert_eq!(bots_wanted(Some(&w(8, 3, 1000)), 1010), 5);
        assert_eq!(bots_wanted(Some(&w(8, 9, 1000)), 1010), 0, "more players than seats: none");
        assert_eq!(bots_wanted(Some(&w(40, 0, 1000)), 1010), 16, "at most 16");
        assert_eq!(bots_wanted(Some(&w(8, 3, 1000)), 1200), 0, "an old file: the server stopped");
        assert_eq!(bots_wanted(None, 1000), 0);
    }
}
