//! A beta's test server (0.5.7's beta programme, BP6): the coordinator names this server as a
//! beta's test domain, and sends its active members (their identities) with each heartbeat
//! answer (`beta`). Then only they sign in here, to the game and to the API; anyone else is
//! refused with how to ask, and a member removed or paused is signed out.
//!
//! The last programme and members heard are kept in [`FILE`] in the server's directory, so a
//! restart while the coordinator can't be reached doesn't open the server to everyone. An
//! answer without `beta` (not a beta's server, or an older coordinator) opens it again.

use std::collections::HashSet;
use std::sync::Mutex;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// Where the last beta heard is kept, in the server's working directory.
pub const FILE: &str = "beta.json";
/// The most members kept.
const MAX_MEMBERS: usize = 10_000;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    /// The beta this server is the test server of; none: not one, open to all.
    programme: Option<String>,
    members: Vec<String>,
}

pub struct Gate {
    kept: Mutex<Kept>,
    path: std::path::PathBuf,
}

static GATE: std::sync::LazyLock<Gate> = std::sync::LazyLock::new(|| {
    if cfg!(test) {
        Gate::new(std::env::temp_dir().join(format!("fe-test-{}-{FILE}", std::process::id())))
    } else {
        Gate::new(FILE)
    }
});

impl Gate {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            kept: Mutex::new(Kept::default()),
            path: path.into(),
        }
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reads its file: the gate holds before the first heartbeat answer.
    pub fn load(&self) {
        if let Some(k) = std::fs::read_to_string(&self.path).ok().and_then(|s| serde_json::from_str::<Kept>(&s).ok()) {
            *self.kept() = k;
        }
    }

    /// Keeps a heartbeat answer's beta (written to its file when it changed). Whether this
    /// server is a beta's test server now.
    pub fn note(&self, answer: &Value) -> bool {
        let beta = &answer["beta"];
        let new = Kept {
            programme: beta["programme"].as_str().filter(|p| !p.is_empty()).map(|p| p.chars().take(32).collect()),
            members: beta["members"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str().filter(|m| identity::is_global_id(m)).map(String::from))
                .take(MAX_MEMBERS)
                .collect(),
        };
        let mut k = self.kept();
        if *k != new {
            if let Ok(s) = serde_json::to_string(&new) {
                let _ = std::fs::write(&self.path, s);
            }
            *k = new;
        }
        k.programme.is_some()
    }

    /// The beta this server is the test server of.
    pub fn programme(&self) -> Option<String> {
        self.kept().programme.clone()
    }

    /// Whether the player with identity `id` (none: an account without one) may play here: an
    /// error with what to tell them when this is a beta's server and they aren't a member.
    pub fn admits(&self, id: Option<&str>) -> Result<(), String> {
        let k = self.kept();
        let Some(programme) = k.programme.as_deref() else { return Ok(()) };
        if id.is_some_and(|id| k.members.iter().any(|m| m == id)) {
            Ok(())
        } else {
            Err(message(programme))
        }
    }

    /// Of `online` (each player's id and identity), the ones to sign out: not members of this
    /// server's beta. None when it isn't a beta's server.
    pub fn sign_outs(&self, online: &[(u32, Option<String>)]) -> Vec<u32> {
        let k = self.kept();
        if k.programme.is_none() {
            return vec![];
        }
        let members: HashSet<&str> = k.members.iter().map(String::as_str).collect();
        online
            .iter()
            .filter(|(_, id)| !id.as_deref().is_some_and(|id| members.contains(id)))
            .map(|(u, _)| *u)
            .collect()
    }
}

/// What a player kept out is told.
pub fn message(programme: &str) -> String {
    format!("This is a test server for the {programme} beta: only its testers can play here. Ask to join it in the launcher's Settings › Beta testing.")
}

/// The server's gate (see [`Gate`]).
pub fn gate() -> &'static Gate {
    &GATE
}

/// Whether `user_id` may play here (the beta gate, by their identity).
pub async fn may_play(storage: &crate::storage::Storage, user_id: u32) -> Result<(), String> {
    if GATE.programme().is_none() {
        return Ok(());
    }
    let id = storage.global_id_of(user_id).await.ok().flatten();
    GATE.admits(id.as_deref())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_betas_server_lets_in_its_members_only() {
        let dir = std::env::temp_dir().join(format!("fe-beta-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        let (a, b) = (identity::Identity::generate().global_id(), identity::Identity::generate().global_id());
        let gate = Gate::new(&path);
        assert!(gate.admits(None).is_ok(), "not a beta's server: open");
        assert!(gate.note(&json!({ "beta": { "programme": "dedicated", "members": [a, "not an identity"] } })));
        assert!(gate.admits(Some(&a)).is_ok());
        let refused = gate.admits(Some(&b)).unwrap_err();
        assert!(refused.contains("dedicated beta") && refused.contains("Settings › Beta testing"), "{refused}");
        assert!(gate.admits(None).is_err(), "an account without an identity");
        assert_eq!(gate.sign_outs(&[(1, Some(a.clone())), (2, Some(b.clone())), (3, None)]), vec![2, 3]);

        // Kept across a restart: the gate holds before the coordinator answers.
        let again = Gate::new(&path);
        again.load();
        assert!(again.admits(Some(&b)).is_err() && again.admits(Some(&a)).is_ok());

        // No longer a beta's server: open, nobody signed out.
        assert!(!again.note(&json!({ "maintenance_testers": [] })));
        assert!(again.admits(Some(&b)).is_ok());
        assert!(again.sign_outs(&[(2, Some(b))]).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
