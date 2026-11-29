//! Finding the betas (0.5.7): the community network's betas looked at now and then, for the Play
//! screen's invitation to one taking testers and Settings' dot when a request was answered or a
//! place offered. The form and everything else stay in Settings › Beta testing.

use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use launcher::prefs::Prefs;
use tauri::Emitter;
use tauri::Manager;

use crate::tauri;

/// How often the betas are looked at (the network's admins answer requests in hours or days).
const LOOK_EVERY: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
pub struct BetaWatch {
    inner: Mutex<State>,
}

#[derive(Default)]
struct State {
    status: Option<setup::beta::Status>,
    read_at: Option<Instant>,
}

/// The Play screen's invitation: the beta's id, name and what the launcher shows of it.
pub struct Invitation {
    pub programme: String,
    pub name: String,
    pub description: String,
}

impl BetaWatch {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The beta to invite the player to, if any.
    pub fn invitation(&self) -> Option<Invitation> {
        let st = self.lock();
        let status = st.status.as_ref()?;
        launcher::beta::invitation(status, identity::now(), Prefs::notice_closed).map(|p| Invitation {
            programme: p.id.clone(),
            name: p.name.clone(),
            description: p.description.clone(),
        })
    }

    /// Settings' dot.
    pub fn news(&self) -> bool {
        self.lock().status.as_ref().is_some_and(|s| launcher::beta::news(s, Prefs::beta_seen().as_deref()))
    }

    /// The betas as Settings › Beta testing just showed them: kept, and seen (the dot goes).
    /// Told on each build of the page, so the window hears of it only when something changed.
    pub fn shown(&self, app: &tauri::AppHandle, status: &setup::beta::Status) {
        let key = launcher::beta::standing_key(status);
        let changed = Prefs::beta_seen().as_deref() != Some(key.as_str()) || self.lock().status.as_ref() != Some(status);
        if !changed {
            return;
        }
        Prefs::set_beta_seen(&key);
        {
            let mut st = self.lock();
            st.status = Some(status.clone());
            st.read_at = Some(Instant::now());
        }
        let _ = app.emit("beta", ());
    }
}

/// Not now on the Play screen's invitation: that beta isn't offered there again.
pub fn put_off(app: &tauri::AppHandle, programme: &str) {
    Prefs::close_notice(&launcher::beta::invite_key(programme));
    let _ = app.emit("beta", ());
}

/// Looks at the betas from start to the end, every 10 minutes, on the community network with
/// an identity (as Support).
pub fn start(app: &tauri::AppHandle) {
    let app = app.clone();
    std::thread::Builder::new()
        .name("beta-watch".into())
        .spawn(move || loop {
            let due = app.state::<BetaWatch>().lock().read_at.is_none_or(|t| t.elapsed() >= LOOK_EVERY);
            if due && launcher::support::available() {
                let read = launcher::task::guarded(launcher::beta::status);
                {
                    let watch = app.state::<BetaWatch>();
                    let mut st = watch.lock();
                    st.read_at = Some(Instant::now());
                    // Unreachable: what was known stays, and it's asked again next time.
                    if let Ok(status) = read {
                        st.status = Some(status);
                    }
                }
                let _ = app.emit("beta", ());
            }
            std::thread::sleep(Duration::from_secs(30));
        })
        .ok();
}
