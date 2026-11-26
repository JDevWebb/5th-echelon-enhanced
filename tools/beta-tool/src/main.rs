//! A beta build's manifest and upload (0.5.7's beta programme; the process agreed with
//! 5ee-dedicated on 27 Nov, in docs/0.5.7-plan.md).
//!
//! ```text
//! beta-tool manifest <folder> --programme <id> --build <n> --version <label> --domain <host>
//!     [--notes <text>] [--game-files <game SYSTEM folder>] [--known-hashes <file>]
//!     [--setting Name=value ...] [--no-slot]
//!     [--out manifest.json]
//! beta-tool upload <folder> <manifest.json>
//! ```
//!
//! **manifest:** `<folder>` is laid out as the build goes under the game folder (`src/SYSTEM/...`).
//! Every file is hashed; a DLL's mark slot is found by its marker (BP23) and its hash taken with the
//! slot zeroed. A `dedicated` build must have exactly one slot, unless `--no-slot` says it's
//! meant to go unmarked. `--game-files` hashes the original game files the add-on's own file
//! check hashes (`hooks_config::game_files`), from a game folder: the hashes only, never the
//! files. `--known-hashes` adds other stores' builds of those files (`name sha256` lines).
//! `--setting` adds a signed setting the launcher writes in beta mode (`true`/`false`,
//! numbers, text, or a comma list in `[...]`). The manifest is written for `scripts/sign-beta.sh`.
//!
//! **upload:** checks every file in `<folder>` against the signed manifest (size and hash, slot
//! zeroed) and puts it in the betas' bucket at `<programme>/<build>/<path>`, with the write key from
//! `FE_BETA_UPLOAD_R2_*` (never printed). Nothing goes up if any file differs.

use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use hooks_config::beta;

fn files_in(folder: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let e = e.map_err(|e| e.to_string())?;
            let path = e.path();
            if e.file_type().map_err(|e| e.to_string())?.is_dir() {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(folder).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
                out.push((rel, path));
            }
        }
    }
    out.sort();
    Ok(out)
}

fn setting_value(text: &str) -> serde_json::Value {
    let one = |t: &str| -> serde_json::Value {
        let t = t.trim();
        match t {
            "true" => true.into(),
            "false" => false.into(),
            _ => t.parse::<i64>().map(Into::into).or_else(|_| t.parse::<f64>().map(Into::into)).unwrap_or_else(|_| t.into()),
        }
    };
    match text.trim().strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        Some(list) => serde_json::Value::Array(list.split(',').filter(|x| !x.trim().is_empty()).map(one).collect()),
        None => one(text),
    }
}

struct ManifestArgs {
    folder: PathBuf,
    programme: String,
    build: u64,
    version: String,
    domain: String,
    notes: String,
    game_files: Option<PathBuf>,
    /// `name sha256` lines: more original hashes of a game file (another store's build).
    known_hashes: Option<PathBuf>,
    settings: Vec<(String, String)>,
    no_slot: bool,
    out: PathBuf,
}

fn parse_manifest_args(args: &[String]) -> Result<ManifestArgs, String> {
    let mut it = args.iter();
    let folder = PathBuf::from(it.next().ok_or("the build's folder first")?);
    let mut a = ManifestArgs {
        folder,
        programme: String::new(),
        build: 0,
        version: String::new(),
        domain: String::new(),
        notes: String::new(),
        game_files: None,
        known_hashes: None,
        settings: Vec::new(),
        no_slot: false,
        out: PathBuf::from("manifest.json"),
    };
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--programme" => a.programme = value()?,
            "--build" => a.build = value()?.parse().map_err(|_| "--build is a number")?,
            "--version" => a.version = value()?,
            "--domain" => a.domain = value()?,
            "--notes" => a.notes = value()?,
            "--game-files" => a.game_files = Some(PathBuf::from(value()?)),
            "--known-hashes" => a.known_hashes = Some(PathBuf::from(value()?)),
            "--setting" => {
                let v = value()?;
                let (k, val) = v.split_once('=').ok_or("--setting is Name=value")?;
                a.settings.push((k.trim().to_string(), val.to_string()));
            }
            "--no-slot" => a.no_slot = true,
            "--out" => a.out = PathBuf::from(value()?),
            other => return Err(format!("not an option: {other}")),
        }
    }
    Ok(a)
}

/// The manifest's text for `a` (checked as the coordinator and launcher will check it).
pub fn make_manifest(a: &ManifestArgs) -> Result<String, String> {
    let mut files = Vec::new();
    let mut slots_found = 0;
    for (rel, path) in files_in(&a.folder)? {
        let data = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let kind = if rel.to_ascii_lowercase().ends_with(".dll") { "dll" } else { "data" };
        let slots = if kind == "dll" { beta::find_slots(&data) } else { vec![] };
        if slots.len() > 1 {
            return Err(format!("{rel} has {} mark slots: one at most", slots.len()));
        }
        let slot = slots.first().copied();
        if let Some(s) = slot {
            if beta::slot_bytes(&data, s).is_none_or(|b| b.iter().any(|&x| x != 0)) {
                return Err(format!("{rel}: its mark slot isn't blank"));
            }
            slots_found += 1;
        }
        files.push(serde_json::json!({
            "path": rel, "sha256": beta::sha256_slot_zeroed(&data, slot), "size": data.len(), "kind": kind,
            "slot": slot.map(|s| serde_json::json!({ "offset": s.offset, "len": s.len })),
        }));
    }
    if a.programme == "dedicated" && slots_found != 1 && !a.no_slot {
        return Err(format!(
            "a dedicated build has exactly one mark slot (found {slots_found}); --no-slot if it's meant to go unmarked"
        ));
    }
    let mut game_files: Vec<serde_json::Value> = match &a.game_files {
        Some(system) => {
            let found = hooks_config::game_files::look(system);
            if found.hashed.is_empty() {
                return Err(format!("{}: none of the game's files there (point at the game's SYSTEM folder)", system.display()));
            }
            found.hashed.into_iter().map(|h| serde_json::json!({ "name": h.name, "sha256": h.sha256 })).collect()
        }
        None => vec![],
    };
    // Other stores' builds of the same files (each name's hashes are all taken): `name sha256`
    // lines, `#` for a comment.
    if let Some(path) = &a.known_hashes {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let (name, sha) = line.rsplit_once(char::is_whitespace).ok_or(format!("{}: {line:?} isn't `name sha256`", path.display()))?;
            let (name, sha) = (name.trim(), sha.trim().to_ascii_lowercase());
            if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) || !hooks_config::game_files::CORE.iter().any(|c| c.eq_ignore_ascii_case(name)) {
                return Err(format!("{}: {line:?} isn't one of the game's checked files and a SHA-256", path.display()));
            }
            let entry = serde_json::json!({ "name": name, "sha256": sha });
            if !game_files.contains(&entry) {
                game_files.push(entry);
            }
        }
    }
    let settings: serde_json::Map<String, serde_json::Value> = a.settings.iter().map(|(k, v)| (k.clone(), setting_value(v))).collect();
    let mut m = serde_json::json!({
        "programme": a.programme, "build": a.build, "version": a.version, "domain": a.domain,
        "issued": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        "notes": a.notes, "files": files, "game_files": game_files,
    });
    if !settings.is_empty() {
        m["settings"] = settings.into();
    }
    // Slots left out where there are none (the format's `slot` is optional).
    for f in m["files"].as_array_mut().into_iter().flatten() {
        if f["slot"].is_null() {
            f.as_object_mut().map(|o| o.remove("slot"));
        }
    }
    let text = serde_json::to_string_pretty(&m).map_err(|e| e.to_string())? + "\n";
    beta::parse(text.as_bytes()).map_err(|e| format!("the manifest wouldn't be taken: {e}"))?;
    Ok(text)
}

async fn upload(folder: &Path, manifest_path: &Path) -> Result<(), String> {
    let text = std::fs::read(manifest_path).map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    let m = beta::parse(&text).map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    let sig = PathBuf::from(format!("{}.sig", manifest_path.display()));
    if !sig.exists() {
        return Err(format!("{} isn't signed yet (scripts/sign-beta.sh {})", manifest_path.display(), manifest_path.display()));
    }
    // Every file checked before anything goes up.
    let mut ready = Vec::new();
    for f in &m.files {
        let path = folder.join(&f.path);
        let data = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !beta::matches(f, &data) {
            return Err(format!("{} isn't the file the manifest names (its size or hash differs): nothing uploaded", f.path));
        }
        ready.push((f.path.clone(), data));
    }
    let store = match objstore::Store::from_env("FE_BETA_UPLOAD_R2") {
        Some(Ok(s)) => s,
        Some(Err(e)) => return Err(format!("FE_BETA_UPLOAD_R2: {e}")),
        None => return Err("no write key: FE_BETA_UPLOAD_R2_ENDPOINT, _BUCKET, _KEY_ID and _SECRET (scripts/beta-upload.sh reads them from its env file)".into()),
    };
    let client = reqwest::Client::new();
    for (path, data) in ready {
        let key = format!("{}/{}/{path}", m.programme, m.build);
        let size = data.len();
        store.put(&client, &key, data, "application/octet-stream").await.map_err(|e| format!("{key}: {e}"))?;
        println!("put {key} ({size} bytes)");
    }
    println!(
        "Uploaded build {} of {}. Next: publish {} and its .sig on the admin UI's Beta page (Builds).",
        m.build,
        m.programme,
        manifest_path.display()
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let done = match args.split_first() {
        Some((cmd, rest)) if cmd == "manifest" => parse_manifest_args(rest).and_then(|a| {
            let text = make_manifest(&a)?;
            std::fs::write(&a.out, &text).map_err(|e| format!("{}: {e}", a.out.display()))?;
            println!("Wrote {}: build {} of {}. Next: scripts/sign-beta.sh {}", a.out.display(), a.build, a.programme, a.out.display());
            Ok(())
        }),
        Some((cmd, [folder, manifest])) if cmd == "upload" => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
            .and_then(|rt| rt.block_on(upload(Path::new(folder), Path::new(manifest)))),
        _ => Err("usage: beta-tool manifest <folder> --programme <id> --build <n> --version <label> --domain <host> [--notes <text>] [--game-files <SYSTEM folder>] [--setting Name=value ...] [--no-slot] [--out manifest.json] | beta-tool upload <folder> <manifest.json>".into()),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("beta-tool: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_folder(name: &str, with_slot: bool) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fe-beta-tool-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src/SYSTEM")).unwrap();
        let mut dll = vec![7u8; 200];
        if with_slot {
            dll.extend_from_slice(beta::SLOT_MARKER);
            dll.extend_from_slice(&[0; 64]);
        }
        dll.extend_from_slice(&[9; 20]);
        std::fs::write(d.join("src/SYSTEM/uplay_r1_loader.dll"), dll).unwrap();
        d
    }

    fn args(folder: PathBuf) -> ManifestArgs {
        ManifestArgs {
            folder,
            programme: "dedicated".into(),
            build: 3,
            version: "ded-0.1.3".into(),
            domain: "beta.example.org".into(),
            notes: String::new(),
            game_files: None,
            known_hashes: None,
            settings: vec![("DedicatedRooms".into(), "true".into()), ("Ids".into(), "[1234, 1235]".into())],
            no_slot: false,
            out: PathBuf::new(),
        }
    }

    #[test]
    fn a_dedicated_build_has_one_slot_and_its_settings() {
        let text = make_manifest(&args(build_folder("slot", true))).unwrap();
        let m = beta::parse(text.as_bytes()).unwrap();
        assert_eq!(m.files[0].slot.map(|s| s.len), Some(64));
        assert_eq!(
            (m.settings["DedicatedRooms"].clone(), m.settings["Ids"].clone()),
            (serde_json::json!(true), serde_json::json!([1234, 1235]))
        );
        let unmarked = args(build_folder("noslot", false));
        assert!(make_manifest(&unmarked).unwrap_err().contains("exactly one mark slot"));
        let chosen = ManifestArgs {
            no_slot: true,
            ..args(build_folder("noslot2", false))
        };
        assert!(make_manifest(&chosen).is_ok(), "--no-slot: unmarked by choice");
    }
}
