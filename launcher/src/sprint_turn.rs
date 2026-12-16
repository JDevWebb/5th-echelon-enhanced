//! Optional Sprint Lab ASI, independent of the mouse and automatic climbing settings.
//! The game directory here is src/SYSTEM. Never load or move third-party code.

use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;

const PLUGIN: &str = "BlacklistSprintLab.asi";
const CAPABILITY: &[u8] = b"BlacklistSprintOptionV1\0";
const FLAG: &str = "BlacklistSprintLab.enabled";
const ON: &[u8] = b"ControllerSprintTurn=1\n";
const INVALID: &str = "Sprint Lab has an unrecognized settings file. It was left unchanged.";

fn plain(path: &Path, directory: bool) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Ok(false); // FILE_ATTRIBUTE_REPARSE_POINT, including junctions
        }
    }
    Ok(if directory { meta.is_dir() } else { meta.is_file() })
}

/// Offer the switch only for a build which understands the setting. Older
/// test builds ignored it. Bound reads and never execute the ASI to check it.
fn supported(scripts: &Path) -> io::Result<bool> {
    let plugin = scripts.join(PLUGIN);
    if !plain(scripts, true)? || !plain(&plugin, false)? {
        return Ok(false);
    }
    let mut bytes = Vec::new();
    fs::File::open(plugin)?.take(4 * 1024 * 1024).read_to_end(&mut bytes)?;
    Ok(bytes.starts_with(b"MZ") && bytes.windows(CAPABILITY.len()).any(|b| b == CAPABILITY))
}

/// None means the optional ASI is absent or predates the switch.
pub fn current(game: &Path) -> Result<Option<bool>, String> {
    let scripts = game.join("scripts");
    if !supported(&scripts).map_err(|e| format!("Couldn't check the sprint steering plugin. {e}"))? {
        return Ok(None);
    }
    let flag = scripts.join(FLAG);
    match fs::symlink_metadata(&flag) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(false)),
        Ok(m) if m.len() == ON.len() as u64 && plain(&flag, false).unwrap_or(false) => {}
        _ => return Err(INVALID.into()),
    }
    let mut bytes = [0; ON.len()];
    fs::File::open(flag)
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("Couldn't read the sprint setting. {e}"))?;
    if bytes != ON {
        return Err(INVALID.into());
    }
    Ok(Some(true))
}

pub fn set(game: &Path, on: bool, running: bool) -> Result<(), String> {
    if running {
        return Err("Close Blacklist before changing sprint steering.".into());
    }
    if current(game)?.ok_or("The optional sprint steering plugin is unavailable.")? == on {
        return Ok(());
    }
    let flag = game.join("scripts").join(FLAG);
    if on {
        fs::File::create_new(&flag).and_then(|mut f| f.write_all(ON))
    } else {
        // Only the exact one-line marker can be removed.
        fs::remove_file(&flag)
    }
    .map_err(|e| format!("Couldn't save the sprint steering setting. {e}"))?;
    if current(game)? != Some(on) {
        return Err("Couldn't verify the sprint steering setting.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_plugin_round_trip() {
        let game = std::env::temp_dir().join(format!(
            "sprint-option-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir(&game).unwrap();
        let scripts = game.join("scripts");
        let flag = scripts.join(FLAG);
        let plugin = scripts.join(PLUGIN);
        assert_eq!(current(&game), Ok(None));
        fs::create_dir(&scripts).unwrap();
        fs::write(&plugin, b"MZold").unwrap();
        assert!(set(&game, true, false).is_err());
        assert!(!flag.exists());
        fs::write(&plugin, b"MZtest\0BlacklistSprintOptionV1\0").unwrap();
        assert_eq!(current(&game), Ok(Some(false)));
        assert!(set(&game, true, true).is_err());
        assert!(!flag.exists());
        set(&game, true, false).unwrap();
        assert_eq!(fs::read(&flag).unwrap(), b"ControllerSprintTurn=1\n");
        assert!(set(&game, false, true).is_err());
        assert_eq!(current(&game), Ok(Some(true)));
        set(&game, true, false).unwrap();
        set(&game, false, false).unwrap();
        assert_eq!(current(&game), Ok(Some(false)));
        assert!(!flag.exists());
        fs::write(&flag, b"ControllerSprintTurn=0\n").unwrap();
        assert!(set(&game, false, false).is_err());
        assert!(set(&game, true, false).is_err());
        assert_eq!(fs::read(&flag).unwrap(), b"ControllerSprintTurn=0\n");
        fs::remove_file(flag).unwrap();
        fs::remove_file(plugin).unwrap();
        fs::remove_dir(scripts).unwrap();
        fs::remove_dir(game).unwrap();
    }
}
