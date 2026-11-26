//! The game's files that change play, hashed for the sign-in (hooks_config::game_files; the
//! 0.5.1 plan's D0 in 0.5.0, report only). The launcher hashed them before Play was ready, so
//! this reads its cache in a few ms; a game started without the launcher hashes them here, in
//! the background, and the sign-in waits for it a few seconds ([`ready`]): a sign-in without
//! them stood for the whole game (a beta's server then refused every game sign-in, 0.5.7).

use std::path::PathBuf;
use std::sync::OnceLock;

use hooks_config::game_files::Files;
use tracing::info;
use tracing::warn;

static FILES: OnceLock<Files> = OnceLock::new();
/// Whether hashing was started (a game folder was found).
static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The longest a sign-in waits for the files: from the launcher's cache they take a few ms,
/// hashed here first ~70 ms, a slow disk's first hashing longer.
pub const WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Waits (up to `wait`) for the files to be read, when they're being read: the sign-in carries
/// them, and a beta's server lets in only a game that said them.
pub async fn ready(wait: std::time::Duration) -> Option<&'static Files> {
    let until = std::time::Instant::now() + wait;
    while FILES.get().is_none() && STARTED.load(std::sync::atomic::Ordering::Relaxed) && std::time::Instant::now() < until {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    FILES.get()
}

/// The game's files, once read (`None` while they're still being hashed).
pub fn files() -> Option<&'static Files> {
    FILES.get()
}

/// Reads (or hashes) the files in `system`, the game's SYSTEM folder, in the background.
pub fn start(system: PathBuf) {
    STARTED.store(true, std::sync::atomic::Ordering::Relaxed);
    let spawned = std::thread::Builder::new().name("file-check".into()).spawn(move || {
        let started = std::time::Instant::now();
        let files = hooks_config::game_files::look(&system);
        info!(
            "Game files: {} hashed, {} others{} ({} ms)",
            files.hashed.len(),
            files.others.len(),
            if files.others.is_empty() {
                String::new()
            } else {
                format!(" ({})", files.others.join(", "))
            },
            started.elapsed().as_millis()
        );
        let _ = FILES.set(files);
    });
    if let Err(e) = spawned {
        warn!("Couldn't start hashing the game's files: {e}");
    }
}
