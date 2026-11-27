//! Match hours and stones (R2, from 5ee-dedicated's spec): each account's time in matches of two
//! players or more (kept by the storage's stints), and the stone tier its hours reach, for the
//! game to show beside a player's name (`misc.PlayerHours`). The bands are `[stones]` in
//! service.toml.
//!
//! Two admin tools on the command line:
//! * `--add-match-hours <file>`: adds lines of `<account id or name> <seconds>` to the accounts'
//!   time, once per file (by its SHA-256: a second run refuses); a name it doesn't know is said,
//!   and the rest go on. For hours from before this release (the coordinator's export).
//! * `--match-hours-spread`: the spread of every account's hours (percentiles), read only, for
//!   setting the bands.

use std::sync::OnceLock;

use sha2::Digest as _;

/// The most names one PlayerHours call may ask for.
pub const MOST_NAMES: usize = 16;

static STONES: OnceLock<dedicated_server_config::StonesConfig> = OnceLock::new();

/// Takes the bands from service.toml (at start).
pub fn init(stones: dedicated_server_config::StonesConfig) {
    let _ = STONES.set(stones);
}

/// The stone `hours` reach.
pub fn stone(hours: u32) -> &'static str {
    STONES.get().copied().unwrap_or_default().stone(hours)
}

/// Each stone and the hours it starts at, lowest first (0.5.7's R16: clients show the
/// server's own bands).
pub fn bands() -> [(&'static str, u32); 7] {
    STONES.get().copied().unwrap_or_default().bands()
}

/// Whole hours in `seconds`, rounded down.
pub fn hours(seconds: i64) -> u32 {
    u32::try_from(seconds.max(0) / 3600).unwrap_or(u32::MAX)
}

/// What an import did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    pub added: usize,
    pub seconds: i64,
    /// Lines naming no account here.
    pub unknown: Vec<String>,
    /// Lines that can't be read.
    pub bad: Vec<String>,
}

/// Adds an import file's lines (`<account id or name> <seconds>`, `#` comments and blank lines
/// left out) to the accounts' time. Refused when this file was imported before.
pub async fn import(storage: &crate::storage::Storage, text: &str) -> eyre::Result<Imported> {
    let digest: String = sha2::Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    if storage.note_match_hours_import(&digest, lines.len() as i64).await? {
        eyre::bail!("this file was imported before (its SHA-256 {}…): nothing added", &digest[..16]);
    }
    let mut done = Imported::default();
    for line in lines {
        let Some((who, seconds)) = line.rsplit_once(char::is_whitespace).and_then(|(w, s)| Some((w.trim(), s.parse::<i64>().ok()?))) else {
            done.bad.push(line.to_string());
            continue;
        };
        if who.is_empty() || seconds < 0 {
            done.bad.push(line.to_string());
            continue;
        }
        if storage.add_match_seconds(who, seconds).await? {
            done.added += 1;
            done.seconds += seconds;
        } else {
            done.unknown.push(who.to_string());
        }
    }
    Ok(done)
}

/// The spread of every account's match hours: the 50th, 75th, 90th, 97th and 99th
/// percentiles, and the most, as a line.
pub async fn spread(storage: &crate::storage::Storage) -> eyre::Result<String> {
    let all = storage.all_match_seconds().await?;
    if all.is_empty() {
        return Ok("No accounts yet.".into());
    }
    let at = |p: usize| hours(all[(all.len() - 1) * p / 100]);
    Ok(format!(
        "{} accounts' match hours: 50% {} h, 75% {} h, 90% {} h, 97% {} h, 99% {} h, most {} h",
        all.len(),
        at(50),
        at(75),
        at(90),
        at(97),
        at(99),
        hours(*all.last().unwrap_or(&0))
    ))
}
