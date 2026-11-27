//! The launcher's beta testing (Settings › Beta testing) without the window, for a lab: what a
//! tester's launcher does, step by step, against a lab coordinator (a `test-community` build;
//! with `lab-keys`, the lab's throwaway keys from FE_LAB_BETA_KEYS / FE_LAB_WATERMARK_KEYS).
//!
//!   beta_lab link <api url> <host>                 link the identity to an account there, as
//!                                                  connecting does (FE_TEST_USER, FE_TEST_PASSWORD)
//!   beta_lab status
//!   beta_lab ask <programme>
//!   beta_lab install <programme> <SYSTEM folder>   fetch, check, check the game files, install
//!   beta_lab restore <SYSTEM folder>               back to normal play
//!   beta_lab act <programme> <action> <value>      a member's action (badge 1: the TESTER tag)
//!
//! The player's identity is the launcher's own (made here the first time). Never released: built
//! by hand for the dedicated beta's lab run (docs/0.5.7-plan.md).
use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let id = setup::player_identity::load_or_create().expect("the player's identity");
    println!("identity {}", id.global_id());
    let result = match a.as_slice() {
        ["link", api, host] => {
            let user = std::env::var("FE_TEST_USER").expect("FE_TEST_USER");
            let password = std::env::var("FE_TEST_PASSWORD").expect("FE_TEST_PASSWORD");
            launcher::services::rt()
                .block_on(launcher::network::link_identity(api.to_string(), &id, host, &user, &password))
                .map(|()| format!("linked to {user} on {host}"))
                .map_err(|e| format!("{e:?}"))
        }
        ["status"] => launcher::beta::status().map(|s| format!("{s:#?}")),
        ["ask", programme] => {
            let answers = setup::beta::Answers {
                why: "Lab run of the dedicated beta.".into(),
                dx: "dx11".into(),
                os: "linux".into(),
                region: "Lab".into(),
                times: vec!["evening".into()],
                contact: String::new(),
                terms: true,
                credit: false,
            };
            launcher::beta::ask(programme, &answers).map(|()| "asked".into())
        }
        ["install", programme, system] => install(programme, Path::new(system)),
        ["act", programme, action, value] => value
            .parse::<i64>()
            .map_err(|e| e.to_string())
            .and_then(|v| launcher::beta::act(programme, action, v))
            .map(|()| format!("{action} {value} on {programme}")),
        ["restore", system] => launcher::beta::restore(Path::new(system)).map(|()| "back to normal play".into()),
        _ => Err("beta_lab link <api> <host> | status | ask <programme> | install <programme> <SYSTEM> | restore <SYSTEM> | act <programme> <action> <value>".into()),
    };
    match result {
        Ok(text) => println!("{text}"),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

fn install(programme: &str, system: &Path) -> Result<String, String> {
    let ready = launcher::beta::fetch(system, programme)?;
    println!("fetched build {} ({} file(s)), every one checked", ready.manifest.build, ready.files.len());
    let problems = launcher::beta::check_files(&ready.manifest, &hooks_config::game_files::look(system));
    for p in &problems {
        println!("game files: {} ({})", p.why, if p.movable { "movable" } else { "not movable" });
    }
    if problems.iter().any(|p| !p.movable) {
        return Err("the game's files aren't the originals: not installed".into());
    }
    let s = launcher::beta::install(system, &ready)?;
    Ok(format!(
        "installed: build {} of {}, domain {}, phase {}, {} file(s)",
        s.build,
        s.programme,
        s.domain,
        s.phase,
        s.files.len()
    ))
}
