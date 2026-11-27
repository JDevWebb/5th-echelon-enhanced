//! `testbot beta …`: a beta's members as their launchers and games act, for scripts/beta-test.sh
//! (0.5.7's bot scenarios). Each member's identity is made from their name, so the script can
//! act for them in later steps without keeping a key.
//!
//!   beta member NAME              an account with that identity (prints its global id)
//!   beta sign-build NAME PROG HOST  the launcher's signed body for POST /v1/beta/PROG/build
//!                                 at the coordinator reached as HOST (the script posts it)
//!   beta info NAME                the game's beta info (BetaInfo), as JSON
//!   beta bug NAME ROOM            a bug report from the game (BetaReport), then its recording
//!   beta crash NAME COUNT         crash reports from the game (Crash)

use std::net::IpAddr;

use eyre::eyre;
use eyre::Result;
use testbot::bot::target;
use testbot::bot::Bot;

use crate::PASSWORD;

/// A member's identity, the same for a name every time.
fn identity_of(name: &str) -> identity::Identity {
    use sha2::Digest as _;
    let seed: [u8; 32] = sha2::Sha256::digest(format!("testbot-beta-member\0{}", name.to_lowercase())).into();
    identity::Identity::from_secret(&seed)
}

pub async fn run(server: IpAddr, args: &[String]) -> Result<()> {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["member", name] => {
            let id = identity_of(name);
            let host = target(server).host;
            Bot::register_as(server, name, PASSWORD, Some((&id, &host)))
                .await
                .map_err(|e| eyre!("{name}: {}", e.message()))?;
            println!("{}", id.global_id());
            Ok(())
        }
        ["sign-build", name, programme, host] => {
            let id = identity_of(name);
            let time = identity::now();
            let signature = id.sign(&identity::beta_action_message(host, time, programme, "build", ""));
            println!("{}", serde_json::json!({ "identity": id.global_id(), "time": time, "signature": signature }));
            Ok(())
        }
        ["info", name] => {
            let bot = Bot::login(server, name, PASSWORD).await?;
            let r = bot.beta_info().await.map_err(|e| eyre!("{name}: {}", e.message()))?;
            println!(
                "{}",
                serde_json::json!({
                    "beta": r.beta, "programme": r.programme, "build": r.build, "issues": r.issues.len(), "checklist": r.checklist.len(),
                    "playtest_at": r.playtest_at, "playtest_now": r.playtest_now, "playtest": r.playtest,
                })
            );
            Ok(())
        }
        ["bug", name, room] => {
            let room: u32 = room.parse().map_err(|_| eyre!("ROOM is a number"))?;
            let bot = Bot::login(server, name, PASSWORD).await?;
            bot.beta_report(server_api::misc::BetaReportRequest {
                kind: "bug".into(),
                build: 1,
                room,
                round: 1,
                text: "Bot scenario: a bug in the round".into(),
                category: "hits".into(),
                severity: "medium".into(),
                replay_at: 42.5,
                dx: "dx11".into(),
                ..Default::default()
            })
            .await
            .map_err(|e| eyre!("{name}: the bug report: {}", e.message()))?;
            // As a game sends it: its match's recording after the report, when the match ends.
            let id = bot.recording(recording_of(name)?).await.map_err(|e| eyre!("{name}: the recording: {}", e.message()))?;
            println!("{id}");
            Ok(())
        }
        ["crash", name, count] => {
            let count: u32 = count.parse().map_err(|_| eyre!("COUNT is a number"))?;
            let bot = Bot::login(server, name, PASSWORD).await?;
            for n in 0..count {
                bot.crash(server_api::misc::CrashRequest {
                    kind: "exception".into(),
                    at: identity::now() - i64::from(n),
                    code: "0xC0000005 access violation".into(),
                    place: "Blacklist_DX11_game.exe+0x1234".into(),
                    fatal: true,
                    ..Default::default()
                })
                .await
                .map_err(|e| eyre!("{name}: crash {n}: {}", e.message()))?;
            }
            println!("{count} crashes");
            Ok(())
        }
        _ => Err(eyre!("beta member NAME | sign-build NAME PROGRAMME HOST | info NAME | bug NAME ROOM | crash NAME COUNT")),
    }
}

/// A short recording by `name` with two characters (the server keeps one with players in it).
fn recording_of(name: &str) -> Result<Vec<u8>> {
    let mut w = replay::Writer::new(
        Vec::new(),
        &replay::Header {
            recorder: name.into(),
            map: "ADV_01".into(),
            ..Default::default()
        },
    )?;
    for id in 1..=2u16 {
        w.write(&replay::Record::Pawn {
            t: 0,
            id,
            class: "EMPSpy".into(),
            name: format!("P{id}"),
            team: 0,
        })?;
    }
    for i in 0..=610u32 {
        #[allow(clippy::cast_precision_loss)]
        let pawns = (1..=2u16)
            .map(|id| replay::PawnState {
                id,
                at: [i as f32 * 10.0, f32::from(id) * 100.0, 0.0],
                yaw: 0,
                pitch: 0,
                health: 100,
                firing: false,
            })
            .collect();
        w.write(&replay::Record::Frame { t: i * 100, pawns })?;
    }
    Ok(w.finish()?)
}
