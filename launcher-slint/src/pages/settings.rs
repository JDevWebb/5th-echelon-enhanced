//! Settings (the Tauri launcher's Settings.vue, section by section): each control changes one
//! setting through settings.rs's `set`; the work some start (a save imported, the client
//! installed) shows in the activity bar.

use serde_json::json;
use serde_json::Value;

use super::*;
use crate::commands::Launcher;
use crate::tauri::Manager;
use crate::tauri::WindowCall;

const NAT: [(&str, &str); 3] = [("auto", "Automatic"), ("relay", "Always through the server"), ("off", "LAN or VPN only")];

fn nat_says(id: &str) -> &'static str {
    match id {
        "relay" => "All match traffic goes through the server. Use it when direct connections fail; it adds a little delay.",
        "off" => "The game advertises this PC's local address, as it always did: other players must be on your network or VPN.",
        _ => "The server tells the game this PC's public address, so players connect directly; when your router can't be reached, play goes through the server.",
    }
}

#[derive(Default)]
pub struct SettingsPage {
    pub section: String,
    /// A question open: "new-save", "uninstall", "import-identity".
    confirm: Option<&'static str>,
    renaming: Option<(String, String)>,
    show_passwords: bool,
    passwords: Vec<(String, String)>,
    tests: Option<Result<Vec<(String, String, String)>, String>>,
    testing: bool,
    checking_network: bool,
    command_line: Option<String>,
    import_text: String,
    import_error: Option<String>,
    directory: Option<String>,
    directory_error: Option<String>,
    reports: Option<Result<Option<Vec<Value>>, String>>,
    update: Option<Result<(String, bool), String>>,
    found: Vec<String>,
    size: f32,
    /// Why starting with the system couldn't be changed, if it couldn't.
    autostart_failed: Option<String>,
    /// The player's betas, once read (0.5.7).
    beta: Option<Result<::setup::beta::Status, String>>,
    /// The request form, for the beta it's open for.
    beta_form: Option<(String, ::setup::beta::Answers)>,
    /// Feedback being written, for a beta the player is a member of (BP7).
    beta_feedback: String,
    /// A lead tester's new known issue (title) and checklist item being written (BP16).
    beta_new_issue: String,
    beta_new_item: String,
    /// The relays being measured (Settings › Network's Test again), on a thread of their own.
    relays_probing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The server whose relays were measured on their own when the card first showed.
    relays_asked: Option<String>,
}

impl SettingsPage {
    pub fn new() -> Self {
        Self {
            section: "game".into(),
            size: launcher::prefs::Prefs::ui_scale(),
            ..Default::default()
        }
    }

    fn set(&mut self, app: &AppHandle, key: &str, value: Value) {
        if let Err(e) = crate::settings::set(app.clone(), app.state::<Launcher>(), key.into(), value) {
            let launcher = app.state::<Launcher>();
            launcher.lock().notices.error(e);
            crate::commands::changed(app);
        }
    }

    fn act(&mut self, app: &AppHandle, action: &str, arg: Option<Value>) {
        if let Err(e) = crate::settings::act(app.clone(), action.into(), arg) {
            app.state::<Launcher>().lock().notices.error(e);
            crate::commands::changed(app);
        }
    }

    /// The connection test's results as if it had run (the screenshots).
    pub(crate) fn tested(&mut self, list: Vec<(String, String, String)>) {
        self.tests = Some(Ok(list));
    }

    /// Measures `server`'s relays on a thread of its own (never the page's: the page stays
    /// usable), then shows Settings again. The pick is kept, as a start would keep it.
    fn measure_relays(&mut self, app: &AppHandle, server: String) -> bool {
        if !self.begin_relays_probe() {
            return false;
        }
        let (probing, app) = (self.relays_probing.clone(), app.clone());
        std::thread::spawn(move || {
            let _ = launcher::task::guarded(|| {
                launcher::services::rt().block_on(launcher::relays::measure(server));
                Ok::<_, String>(())
            });
            probing.store(false, std::sync::atomic::Ordering::SeqCst);
            let _ = crate::tauri::Emitter::emit(&app, "settings", ());
        });
        true
    }

    /// Whether the Relays card should measure `server` on its own: no list cached for it, and
    /// it hasn't been asked about yet.
    fn relays_due(&self, listing: bool, server: &str) -> bool {
        !listing && self.relays_asked.as_deref() != Some(server)
    }

    /// Takes the one probe slot; false when a measurement is already running.
    fn begin_relays_probe(&self) -> bool {
        !self.relays_probing.swap(true, std::sync::atomic::Ordering::SeqCst)
    }

    /// Records `server` as asked only when its measurement actually started.
    fn note_relays_asked(&mut self, server: &str, started: bool) -> bool {
        if started {
            self.relays_asked = Some(server.to_string());
        }
        started
    }

    /// The current server's relays and how the game uses them: its address, and the use.
    fn relay_use(app: &AppHandle) -> Option<(String, launcher::relays::Use)> {
        let running = crate::core::info(&app.state::<Launcher>().0).running;
        let launcher = app.state::<Launcher>();
        let inner = launcher.lock();
        let g = inner.game.as_ref()?;
        let server = g.cfg.current_profile()?.server.clone();
        let n = &g.cfg.hook_config.networking;
        let using = if running {
            launcher::relays::Use::Running {
                nat_host: n.nat_host.clone(),
                // Through the server's own tunnel (not the one through a relay, SR).
                tunnel: n.tunnel.as_ref().is_some_and(|t| t.via.is_none()),
            }
        } else {
            launcher::relays::Use::Next {
                tunnel: launcher::prefs::Prefs::tunnel_always() && !launcher::prefs::Prefs::sign_in_via_relay(),
            }
        };
        Some((server, using))
    }

    fn relays(&mut self, app: &AppHandle, r: &mut Rows) {
        let Some((server, using)) = Self::relay_use(app) else { return };
        let listing = launcher::relays::last(&server);
        // Not measured yet in this run: measured now, once, as a start would.
        if self.relays_due(listing.is_none(), &server) {
            let started = self.measure_relays(app, server.clone());
            self.note_relays_asked(&server, started);
        }
        let probing = self.relays_probing.load(std::sync::atomic::Ordering::SeqCst);
        let measured = listing.as_ref().map(|l| launcher::relays::measured_text(l.at, identity::now()));
        relays_card(r, &launcher::relays::card(listing.as_ref(), &using), measured, probing);
    }

    pub fn set_size(&mut self, app: &AppHandle, size: f32) {
        self.size = launcher::prefs::clamp((size * 10.0).round() / 10.0);
        launcher::prefs::Prefs::set_ui_scale(self.size);
        app.window(WindowCall::Size(self.size));
    }
}

impl Screen for SettingsPage {
    fn live_edits(&self) -> bool {
        true
    }

    fn section(&mut self, id: &str) {
        self.section = id.into();
        self.confirm = None;
        if id == "feedback" {
            self.reports = None;
        }
    }

    fn view(&mut self, app: &AppHandle) -> PageView {
        let v = json(&crate::settings::settings(app.state::<Launcher>()));
        let sections = pairs(arr(&v, "sections"));
        if !sections.iter().any(|(id, _)| *id == self.section) {
            self.section = "game".into();
        }
        let label = sections.iter().find(|(id, _)| *id == self.section).map(|(_, l)| l.clone()).unwrap_or_default();
        let managed = st(&v, "managed");
        let mut r = Rows::default();
        if !managed.is_empty() && matches!(self.section.as_str(), "network" | "servers") {
            r.add(note(format!("{managed} manages this install: server, account and network settings are read-only here.")));
        }
        let has_game = v.get("game").is_some_and(|g| !g.is_null());
        if !has_game && !matches!(self.section.as_str(), "game" | "identity" | "display" | "feedback" | "beta" | "about") {
            r.add(note("Find the game first (Settings › Game)."));
        }
        match self.section.as_str() {
            "game" => self.game(app, &v, &mut r),
            "network" => self.network(app, &v, &mut r),
            "servers" => self.servers(app, &v, &mut r),
            "identity" => self.identity(app, &v, &mut r),
            "notifications" => notifications(&v, &mut r),
            "save" => self.save(&v, &mut r),
            "client" => self.client(&v, &mut r),
            "advanced" => advanced(&v, &mut r),
            "display" => self.display(&mut r),
            "feedback" => self.feedback(&v, &mut r),
            "beta" => self.beta(app, &mut r),
            "about" => self.about(&v, &mut r),
            _ => {}
        }
        PageView {
            kicker: "Loadout".into(),
            title: "Settings".into(),
            summary: label,
            sections,
            section: self.section.clone(),
            rows: r.done(),
            ..Default::default()
        }
    }

    fn toggled(&mut self, app: &AppHandle, id: &str, on: bool) {
        match id {
            "show_passwords" => {
                self.show_passwords = on;
                if on {
                    let names: Vec<String> = app
                        .state::<Launcher>()
                        .lock()
                        .game
                        .as_ref()
                        .map(|g| g.cfg.profiles.iter().map(|p| p.name.clone()).collect())
                        .unwrap_or_default();
                    self.passwords = names
                        .into_iter()
                        .map(|n| (n.clone(), crate::settings::profile_password(app.state::<Launcher>(), n)))
                        .collect();
                }
            }
            "tunnel_always" => launcher::prefs::Prefs::set_tunnel_always(on),
            "sign_in_via_relay" => launcher::prefs::Prefs::set_sign_in_via_relay(on),
            // The system's own setting (autostart.rs), not the launcher's.
            // Turned on as it last was (or minimised); turned off, gone.
            "start_with_system" => {
                let how = launcher::autostart::how().unwrap_or(launcher::autostart::Start::Minimised);
                self.autostart_failed = launcher::autostart::set(on, how).err();
            }
            "beta:terms" | "beta:credit" => {
                if let Some((_, a)) = self.beta_form.as_mut() {
                    if id == "beta:terms" {
                        a.terms = on;
                    } else {
                        a.credit = on;
                    }
                }
            }
            // BP22: "beta:badge:<programme>", the tester badge on or off.
            _ if id.starts_with("beta:badge:") => {
                crate::settings::beta_badge(app, id["beta:badge:".len()..].to_string(), on);
                self.beta = None;
            }
            _ if id.starts_with("beta:time:") => {
                if let Some((_, a)) = self.beta_form.as_mut() {
                    let t = id["beta:time:".len()..].to_string();
                    a.times.retain(|x| *x != t);
                    if on {
                        a.times.push(t);
                    }
                }
            }
            _ if id.starts_with("hook:") => self.set(app, "hook", json!([&id[5..], on])),
            _ => self.set(app, id, Value::Bool(on)),
        }
    }

    fn chosen(&mut self, app: &AppHandle, id: &str, index: usize) {
        if let Some((_, a)) = self.beta_form.as_mut().filter(|_| matches!(id, "beta:dx" | "beta:os")) {
            if id == "beta:dx" {
                a.dx = if index == 1 { "dx9" } else { "dx11" }.into();
            } else {
                a.os = if index == 1 { "linux" } else { "windows" }.into();
            }
            return;
        }
        let v = json(&crate::settings::settings(app.state::<Launcher>()));
        let g = v.get("game").cloned().unwrap_or(Value::Null);
        let n = v.get("network").cloned().unwrap_or(Value::Null);
        let pick = |list: Vec<String>| list.get(index).cloned();
        let value: Option<Value> = match id {
            "renderer" => pick(vec!["dx11".into(), "dx9".into()]).map(Value::String),
            "overlay_key" => pick(arr(&g, "overlay_keys").iter().filter_map(|k| k.as_str().map(String::from)).collect()).map(Value::String),
            "bug_key" => pick(arr(&g, "overlay_keys").iter().filter_map(|k| k.as_str().map(String::from)).collect()).map(Value::String),
            "log_level" => pick(arr(&g, "log_levels").iter().filter_map(|k| k.as_str().map(String::from)).collect()).map(Value::String),
            "nat" => pick(NAT.iter().map(|(i, _)| i.to_string()).collect()).map(Value::String),
            "adapter" => {
                if index == 0 {
                    Some(Value::Null)
                } else {
                    arr(&n, "adapters").get(index - 1).and_then(|a| a.get(0)).cloned()
                }
            }
            "notify_global" | "notify_lobby" | "notify_direct" => pick(pairs(arr(&v, "toasts")).into_iter().map(|(i, _)| i).collect()).map(Value::String),
            "start_how" => {
                let how = [launcher::autostart::Start::Minimised, launcher::autostart::Start::Tray][index.min(1)];
                self.autostart_failed = launcher::autostart::set(true, how).err();
                None
            }
            "theme" => {
                let theme = [launcher::prefs::Theme::Dark, launcher::prefs::Theme::Light, launcher::prefs::Theme::System][index.min(2)];
                launcher::prefs::Prefs::set_theme(theme);
                app.window(WindowCall::Theme(theme));
                None
            }
            "other_install" => {
                if let Some(dir) = self.found.get(index).cloned() {
                    crate::core::choose_game_dir(&app.state::<Launcher>().0, &dir);
                }
                None
            }
            _ => None,
        };
        if let Some(value) = value {
            self.set(app, id, value);
        }
    }

    fn slid(&mut self, app: &AppHandle, id: &str, value: f32) {
        if id == "brightness" {
            self.set(app, "brightness", json!(value.round() as u32));
        }
    }

    fn edited(&mut self, id: &str, text: &str) {
        match id {
            "command_line" => self.command_line = Some(text.into()),
            "import" => {
                self.import_text = text.into();
                self.import_error = None;
                if self.confirm == Some("import-identity") {
                    self.confirm = None;
                }
            }
            "directory" => self.directory = Some(text.into()),
            "beta:feedback" => self.beta_feedback = text.chars().take(::setup::beta::MAX_FEEDBACK).collect(),
            "beta:new-issue" => self.beta_new_issue = text.chars().take(120).collect(),
            "beta:new-item" => self.beta_new_item = text.chars().take(200).collect(),
            "beta:why" | "beta:contact" | "beta:region" => {
                if let Some((_, a)) = self.beta_form.as_mut() {
                    match id {
                        "beta:why" => a.why = text.into(),
                        "beta:contact" => a.contact = text.chars().take(60).collect(),
                        _ => a.region = text.chars().take(40).collect(),
                    }
                }
            }
            "rename" => {
                if let Some((_, to)) = self.renaming.as_mut() {
                    *to = text.into();
                }
            }
            _ => {}
        }
    }

    fn accepted(&mut self, app: &AppHandle, id: &str, text: &str) {
        self.edited(id, text);
        match id {
            "command_line" => self.pressed(app, "save-command-line"),
            "import" => self.pressed(app, "import"),
            "directory" => self.pressed(app, "save-directory"),
            "rename" => self.pressed(app, "rename-save"),
            _ => {}
        }
    }

    fn pressed(&mut self, app: &AppHandle, id: &str) {
        match id {
            "pick-folder" => {
                if let Some(dir) = rfd::FileDialog::new().set_title("Choose the folder with Blacklist_game.exe").pick_folder() {
                    crate::core::choose_game_dir(&app.state::<Launcher>().0, &dir.display().to_string());
                }
            }
            "beta:refresh" => self.beta = None,
            "beta:off" => crate::settings::beta_off(app),
            "beta:aside" => crate::settings::beta_move_aside(app),
            "beta:cancel" => self.beta_form = None,
            "beta:send" => {
                if let Some((programme, answers)) = self.beta_form.clone() {
                    match answers.check() {
                        Ok(()) => {
                            crate::settings::beta_ask(app, programme, answers);
                            self.beta_form = None;
                            self.beta = None;
                        }
                        Err(why) => app.state::<Launcher>().lock().notices.error(why),
                    }
                }
            }
            _ if id.starts_with("beta:") => {
                let rest = &id[5..];
                if let Some((action, programme)) = rest.split_once(':') {
                    let programme = programme.to_string();
                    match action {
                        "ask" => {
                            let answers = ::setup::beta::Answers {
                                dx: "dx11".into(),
                                os: if cfg!(windows) { "windows" } else { "linux" }.into(),
                                ..::setup::beta::Answers::default()
                            };
                            self.beta_form = Some((programme, answers));
                        }
                        "on" => crate::settings::beta_on(app, programme),
                        "withdraw" => crate::settings::beta_act(app, programme, "withdraw"),
                        "leave" => crate::settings::beta_act(app, programme, "leave"),
                        "accept" => crate::settings::beta_act(app, programme, "accept"),
                        // BP16: "check-<result>:<programme>:<item>", a lead's "add-issue" / "add-item".
                        // BP12: "rsvp-<answer>:<programme>:<playtest>".
                        "rsvp-coming" | "rsvp-maybe" | "rsvp-cant" => {
                            if let Some((programme, id)) = programme.split_once(':') {
                                crate::settings::beta_payload(app, programme.to_string(), "rsvp", id.parse().unwrap_or(0), action["rsvp-".len()..].to_string());
                            }
                        }
                        "check-works" | "check-broken" | "check-untried" => {
                            if let Some((programme, item)) = programme.split_once(':') {
                                let item = item.parse().unwrap_or(0);
                                crate::settings::beta_payload(app, programme.to_string(), "check", item, action["check-".len()..].to_string());
                            }
                        }
                        "add-issue" | "add-item" => {
                            let build = self
                                .beta
                                .as_ref()
                                .and_then(|b| b.as_ref().ok())
                                .and_then(|s| s.programmes.iter().find(|p| p.id == programme))
                                .and_then(|p| p.testing.as_ref())
                                .map_or(0, |t| t.build);
                            let (text, kind) = if action == "add-issue" {
                                (std::mem::take(&mut self.beta_new_issue), "issue")
                            } else {
                                (std::mem::take(&mut self.beta_new_item), "item")
                            };
                            if !text.trim().is_empty() {
                                let json = if kind == "issue" {
                                    serde_json::json!({ "build": build, "title": text.trim() })
                                } else {
                                    serde_json::json!({ "build": build, "item": text.trim() })
                                };
                                crate::settings::beta_payload(app, programme, kind, 0, json.to_string());
                            }
                        }
                        "feedback-send" => {
                            let text = std::mem::take(&mut self.beta_feedback);
                            if text.trim().is_empty() {
                                app.state::<Launcher>().lock().notices.error("Say what you found first.");
                                self.beta_feedback = text;
                            } else {
                                crate::settings::beta_feedback(app, programme, text);
                            }
                            return;
                        }
                        _ => {}
                    }
                    self.beta = None;
                }
            }
            "save-command-line" => {
                if let Some(t) = self.command_line.take() {
                    self.set(app, "command_line", Value::String(t));
                }
            }
            _ if id.starts_with("copy:") => {
                app.window(WindowCall::Copy(id[5..].to_string()));
            }
            "allow-game" => {
                let (tone, note) = crate::settings::allow_game(app);
                // Let in now: what this network allows is checked again (J4), or games would
                // keep asking for the relay the firewall made them need.
                if tone == "ok" {
                    let _ = crate::settings::check_network(app, true);
                }
                if let Some(Ok(list)) = &mut self.tests {
                    if let Some(row) = list.iter_mut().find(|(name, ..)| name == launcher::settings::FIREWALL_TEST) {
                        *row = (row.0.clone(), tone.to_string(), note);
                    }
                }
            }
            "relays-test" => {
                if let Some((server, _)) = Self::relay_use(app) {
                    let _ = self.measure_relays(app, server);
                }
            }
            "check-network" => {
                self.checking_network = true;
                let _ = crate::settings::check_network(app, true);
                self.checking_network = false;
            }
            "test" => {
                self.testing = true;
                self.tests = Some(crate::settings::connection_test(app.clone()).map(|list| {
                    list.into_iter()
                        .map(|(name, status, note)| (name.to_string(), status.to_string(), note.unwrap_or_default()))
                        .collect()
                }));
                self.testing = false;
            }
            "export-identity" => {
                if let Some(text) = crate::settings::export_identity(app.clone()) {
                    app.window(WindowCall::Copy(text));
                }
            }
            "import" | "import-confirmed" => match crate::settings::import_identity(app.clone(), self.import_text.trim().into(), id == "import-confirmed") {
                Ok("confirm") => self.confirm = Some("import-identity"),
                Ok(_) => {
                    self.import_text.clear();
                    self.confirm = None;
                }
                Err(e) => self.import_error = Some(e),
            },
            "save-directory" => {
                if let Some(url) = self.directory.clone() {
                    match crate::settings::set_directory(app.clone(), app.state::<Launcher>(), url) {
                        Ok(()) => {
                            self.directory = None;
                            self.directory_error = None;
                        }
                        Err(e) => self.directory_error = Some(e),
                    }
                }
            }
            "rename-save" => {
                if let Some((name, to)) = self.renaming.take() {
                    if !to.trim().is_empty() {
                        self.act(app, "rename", Some(json!([name, to.trim()])));
                    }
                }
            }
            "rename-cancel" => self.renaming = None,
            "check-update" => {
                self.update = Some(crate::update::check_update(app.clone(), app.state::<crate::update::Update>()));
            }
            "reports" => self.reports = None,
            "send-feedback" => crate::feedback::ask_feedback(app.clone(), app.state::<crate::feedback::Feedback>()),
            "releases" => {
                let _ = crate::core::open_url("https://github.com/JDevWebb/5th-echelon-enhanced/releases");
            }
            "whats-new" => {
                app.window(WindowCall::WhatsNew);
            }
            "source" | "profile" | "revivals" | "upstream" | "mpw" | super::KOFI_ID => {
                let _ = crate::core::open_url(super::about_link(id));
            }
            "smaller" => self.set_size(app, self.size - 0.1),
            "bigger" => self.set_size(app, self.size + 0.1),
            "size-reset" => self.set_size(app, 1.0),
            "fullscreen" => {
                app.window(WindowCall::FullScreen);
            }
            "ask-new-save" => self.confirm = Some("new-save"),
            "ask-uninstall" => self.confirm = Some("uninstall"),
            "cancel" => self.confirm = None,
            "new-save" | "uninstall" => {
                self.confirm = None;
                self.act(app, id, None);
            }
            _ if id.starts_with("rename:") => {
                let name = id[7..].to_string();
                let user = app
                    .state::<Launcher>()
                    .lock()
                    .game
                    .as_ref()
                    .and_then(|g| g.cfg.profiles.iter().find(|p| p.name == name).map(|p| p.user.username.clone()))
                    .unwrap_or_default();
                self.renaming = Some((name, user));
            }
            _ if id.starts_with("use:") => self.set(app, "use_profile", Value::String(id[4..].into())),
            _ if id.starts_with("remove:") => self.set(app, "remove_profile", Value::String(id[7..].into())),
            _ if id.starts_with("act:") => self.act(app, &id[4..], None),
            _ => {}
        }
    }
}

impl SettingsPage {
    fn game(&mut self, app: &AppHandle, v: &Value, r: &mut Rows) {
        let g = v.get("game").filter(|g| !g.is_null());
        r.card("Game folder");
        let current = g.map(|g| st(g, "dir")).unwrap_or_default();
        let shown = ::setup::game::tidy_dir(std::path::Path::new(&current)).display().to_string();
        r.add(text(if current.is_empty() { "Not found yet.".into() } else { shown }));
        self.found = crate::core::find_games();
        // The same folder written another way ('/' for '\', another case) isn't another install.
        self.found
            .retain(|d| current.is_empty() || !::setup::game::same_dir(std::path::Path::new(d), std::path::Path::new(&current)));
        if !self.found.is_empty() {
            r.add(choice(
                "other_install",
                "Other installs found",
                &self.found.iter().map(|d| (d.clone(), d.clone())).collect::<Vec<_>>(),
                "",
            ));
        }
        let mut row = vec![super::b("pick-folder", "Choose folder…")];
        if g.is_some() {
            row.push(super::b("act:open-game-folder", "Open folder"));
        }
        r.add(buttons(row));
        let Some(g) = g else { return };
        let running = bo(g, "running");
        r.card("Options");
        if !st(g, "renderer").is_empty() {
            r.add(segments(
                "renderer",
                "Renderer",
                &[("dx11".into(), "DirectX 11 (recommended)".into()), ("dx9".into(), "DirectX 9".into())],
                &st(g, "renderer"),
            ));
            let note_text = st(g, "renderer_note");
            if !note_text.is_empty() {
                r.add(if bo(g, "renderer_warn") { warn(note_text) } else { note(note_text) });
            }
        }
        if let Some(on) = g.get("through_steam").and_then(Value::as_bool) {
            r.add(switch("through_steam", "Start the game through Steam (for Steam Input and controllers)", on));
            r.add_if(on, || note("Steam then picks DirectX 9 or 11 (its Play menu or launch options), not the Renderer above, and the launcher can't tell from its exit code whether the game crashed."));
        }
        if let Some(proton) = g.get("proton").filter(|p| !p.is_null()) {
            r.add(note("Runs through Steam and Proton; Play asks Steam to start it."));
            let radv = g.get("radv_sonar").and_then(Value::as_str);
            if let Some(options) = proton.as_str() {
                r.add(text(if radv == Some(options) {
                    "This PC needs these Steam launch options (Properties › Launch options): for its CPU, or the game can freeze at start, and for its AMD graphics, or the sonar goggles show a flat white screen on DirectX 11:"
                } else {
                    "This CPU needs these Steam launch options (Properties › Launch options) or the game can freeze at start:"
                }));
                r.add(code(options).button(super::b(format!("copy:{options}"), "Copy")));
            }
            if let Some(options) = radv.filter(|r| proton.as_str() != Some(*r)) {
                r.add(text(
                    "AMD graphics: on DirectX 11 the sonar goggles show a flat white screen without these Steam launch options (Properties › Launch options):",
                ));
                r.add(code(options).button(super::b(format!("copy:{options}"), "Copy")));
            }
        }
        let overlay = bo(g, "overlay");
        r.add(switch("overlay", "In-game overlay", overlay));
        let keys: Vec<(String, String)> = arr(g, "overlay_keys").iter().filter_map(|k| k.as_str()).map(|k| (k.to_string(), k.to_string())).collect();
        let key = st(g, "overlay_key");
        r.add(choice("overlay_key", "Opened with", &keys, &key).enabled(overlay));
        r.add_if(overlay && key.starts_with('F') && key[1..].chars().all(|c| c.is_ascii_digit()), || {
            note(format!(
                "On most laptops, and some keyboards, hold Fn and press {key}. If nothing happens, pick another key here."
            ))
        });
        // In beta mode: the bug report's key (BP13), one of the overlay's keys but not the one
        // that opens it (that one opens the panel, where the Beta tab has the report too).
        if let Some(bug_key) = g.get("bug_key").and_then(Value::as_str) {
            r.add(choice("bug_key", "Bug report opened with (beta mode)", &keys, bug_key).enabled(overlay));
            r.add_if(overlay && bug_key == key, || note(format!("{key} opens the overlay: pick another key for the bug report.")));
        }
        r.add(switch("auto_join_invite", "Join invites automatically", bo(g, "auto_join_invite")));
        if let Some(on) = g.get("without_ubisoft_connect").and_then(Value::as_bool) {
            r.add(
                switch("without_ubisoft_connect", "Start without Ubisoft Connect", on)
                    .sub("On by default: the game starts without opening Ubisoft Connect. Ubisoft's own overlay isn't there; everything 5th Echelon does works the same. Turn it off to start through Ubisoft Connect."),
            );
        } else if bo(g, "ubisoft_connect_later") {
            r.add(note(
                "Starting without Ubisoft Connect is offered here once the game has started through it and signed in on this PC.",
            ));
        }
        let blocked = st(g, "mouse_accel_blocked");
        if !blocked.is_empty() {
            r.add(switch("disable_mouse_accel", "Mouse moves 1:1", false).enabled(false).sub(blocked));
        } else {
            let mut s = switch("disable_mouse_accel", "Mouse moves 1:1", bo(g, "disable_mouse_accel"))
                .sub("The game caps how far the view can turn in one frame, so fast flicks feel like the mouse slows down. This widens that cap for a linear, 1:1 feel.");
            s.text = "RECOMMENDED".into();
            r.add(s);
        }
        let brighten = bo(g, "brighten");
        let missing = st(g, "brighten_missing");
        r.add(
            switch("brighten", "Brighten the picture", brighten)
                .enabled(!running && (brighten || missing.is_empty()))
                .sub(st(g, "brighten_hover")),
        );
        if brighten {
            let range = arr(g, "brightness_range");
            let (min, max) = (
                range.first().and_then(Value::as_f64).unwrap_or(50.0) as f32,
                range.get(1).and_then(Value::as_f64).unwrap_or(200.0) as f32,
            );
            let value = num(g, "brightness") as f32;
            let shown = if bo(g, "brighten_vkbasalt") {
                format!("{:.2}", 1.0 + (value.clamp(min, max) - min) / (max - min))
            } else {
                format!("{:.2}", value / 100.0)
            };
            r.add(slider("brightness", "Brightness", value, min, max, shown).enabled(!running));
        }
        if !missing.is_empty() {
            r.add(note(missing));
        } else if bo(g, "brighten_vkbasalt") && brighten {
            r.add(note("In the game, Home turns the brightening off and on."));
        }
        r.add_if(running && brighten, || note("Close the game to change the picture brightness."));
        r.add(
            switch("disable_autoclimb", "No automatic climbing (Active Sprint)", bo(g, "disable_autoclimb"))
                .enabled(!running)
                .sub("The game climbs and vaults over edges by itself when you sprint into them. This turns that off, so climbing is only ever manual. Takes effect the next time the game starts."),
        );
        r.add(
            switch("sprint_turn_fix", launcher::new_options::SPRINT_TURN_TITLE, bo(g, "sprint_turn_fix"))
                .enabled(!running)
                .sub(format!("{} Takes effect the next time the game starts.", launcher::new_options::SPRINT_TURN_TEXT)),
        );
        r.add_if(running, || note("Close the game to change automatic climbing or sprint turning."));
        r.add(
            switch("holo_sight_fix", "Holographic sight fix (Spies vs Mercs mercs)", bo(g, "holo_sight_fix"))
                .enabled(!running)
                .sub("The mercs' holographic sight is blurry and sits close to your face. This gives it the red dot's sight model, and the red dot the holographic's. Only the look changes. Takes effect the next time the game starts."),
        );
        r.add(
            switch("quick_drop_emp", "Quick-drop EMP on the whistle key (Spies vs Mercs Classic)", bo(g, "quick_drop_emp"))
                .enabled(!running)
                .sub("A spy in Spies vs Mercs Classic drops their EMP with one press of the whistle key, as well as the game's double tap. The Blacklist rules' EMP grenade isn't changed. Your key bindings stay as they are. Takes effect the next time the game starts."),
        );
        r.add_if(running, || note("Close the game to change the sight and EMP options."));
        r.add(
            switch("mouse_turn_per_second", "Mouse turning the same at any frame rate", bo(g, "mouse_turn_per_second"))
                .enabled(!running)
                .sub("Above 60 fps the game turns less for the same mouse movement, so turning feels slow and players cap their frame rate. This scales the mouse's turn by the frame rate, so it turns as it does at 60 fps. Only the mouse: controllers are left as they are. Takes effect the next time the game starts."),
        );
        r.add(switch("no_camera_shake", "No camera shake", bo(g, "no_camera_shake")).enabled(!running).sub(
            "The camera no longer shakes from explosions, hits and the like. Only your view: nothing changes for the other players. Takes effect the next time the game starts.",
        ));
        r.add(switch("wider_field_of_view", "Wider field of view", bo(g, "wider_field_of_view")).enabled(!running).sub(
            "You see 10 degrees more to each side than the game's own view. Only your view: nothing changes for the other players. Takes effect the next time the game starts.",
        ));
        r.add_if(running, || note("Close the game to change the mouse turn and camera options."));
        let chat: Vec<(String, String)> = [("all", "Everyone"), ("team", "Team only"), ("off", "Off")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        r.add(note("In-match chat: whose lines the game's text chat shows you in a match. Blocked players are never shown; the overlay's Match tab mutes someone for a match. Takes effect the next time the game starts."));
        r.add(segments("in_match_chat", "", &chat, &st(g, "in_match_chat")).enabled(!running));
        let levels: Vec<(String, String)> = arr(g, "log_levels").iter().filter_map(|k| k.as_str()).map(|k| (k.to_string(), k.to_string())).collect();
        r.add(choice("log_level", "Client log detail", &levels, &st(g, "log_level")));
        let typed = self.command_line.clone().unwrap_or_else(|| st(g, "command_line"));
        r.add(
            field("command_line", "Extra command line", typed)
                .placeholder("Unreal Engine options")
                .button(super::b("save-command-line", "Save").enabled(self.command_line.is_some())),
        );
        let betas = arr(g, "beta_features");
        if !betas.is_empty() {
            r.card("Beta features");
            r.add(warn(
                "Experimental: these may feel wrong, stutter, or crash the game. Turn one off if it gives you trouble.",
            ));
            r.add(note("While any of them is on, the launcher sends the game's full log (names, folders and addresses on your PC hidden) to your server's admins each time the game closes, so they can see how it went. Each takes effect the next time the game starts."));
            let mut any = false;
            for f in betas {
                let (Some(k), Some(l), Some(hover), Some(on)) = (
                    f.get(0).and_then(Value::as_str),
                    f.get(1).and_then(Value::as_str),
                    f.get(2).and_then(Value::as_str),
                    f.get(3).and_then(Value::as_bool),
                ) else {
                    continue;
                };
                any |= on;
                r.add(switch(k, l, on).sub(hover));
            }
            r.add_if(any, || accent("Beta on: your game's log is sent after each game."));
        }
        let _ = app;
    }

    fn network(&mut self, _app: &AppHandle, v: &Value, r: &mut Rows) {
        let Some(n) = v.get("network").filter(|n| !n.is_null()) else { return };
        let locked = !st(v, "managed").is_empty();
        let nat = st(n, "nat");
        r.card("Internet play");
        r.add(note("How other players reach this PC."));
        r.add(segments("nat", "", &NAT.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>(), &nat).enabled(!locked));
        r.add(note(nat_says(&nat)));
        r.add_if(nat == "off", || {
            warn("On a server with a relay, like the community network, players on the internet can't join you, and you can't join players whose games play through the relay. Use it for LAN or VPN servers.")
        });
        r.add(
            switch("port_mapping", "Open the game's port on the router (UPnP / NAT-PMP)", bo(n, "port_mapping"))
                .enabled(nat != "off" && !locked)
                .sub("Asks the router to forward UDP 13000 to this PC while the game runs, so other players can always reach you directly."),
        );
        // J4: what the launcher knows about this network, on Automatic.
        if nat == "auto" && !locked {
            r.add(note(crate::settings::network_known(_app).unwrap_or_else(|| {
                "The launcher checks each network you play on, and starts your games the way that works there.".into()
            })));
            if self.checking_network {
                r.add(working("Checking this network…"));
            } else {
                r.add(buttons(vec![super::b("check-network", "Check this network")]));
            }
        }
        r.card("Connection test");
        r.add(note("Checks each part of the connection in turn: the server's config, its API, signing in to the game service, how other players reach this PC (as the overlay shows it in game), and the server's helper for playing over the internet."));
        if self.testing {
            r.add(working("Testing…"));
        } else {
            r.add(buttons(vec![super::b("test", "Run the test")]));
        }
        match &self.tests {
            Some(Err(e)) => {
                r.add(note(e.clone()));
            }
            Some(Ok(list)) => {
                for (name, status, note_text) in list {
                    let tone = match status.as_str() {
                        "ok" => "ok",
                        "warn" => "warn",
                        _ => "fail",
                    };
                    // The launcher can fix this one, with the player's yes (one UAC prompt).
                    let fixable = cfg!(target_os = "windows") && name == launcher::settings::FIREWALL_TEST && tone == "warn";
                    let row = result(name.clone(), tone, note_text.clone());
                    r.add(if fixable {
                        row.button(super::b("allow-game", "Allow the game").kind("fix"))
                    } else {
                        row
                    });
                }
            }
            None => {}
        }
        self.relays(_app, r);
        r.card("Network adapter");
        r.add(note("The game uses one network adapter for matches: automatically, the one that reaches your server, chosen each time the game starts. Pin one only if your group plays over a VPN on purpose."));
        let mut options = vec![(String::new(), st(n, "automatic"))];
        for a in arr(n, "adapters") {
            if let (Some(name), Some(ip)) = (a.get(0).and_then(Value::as_str), a.get(1).and_then(Value::as_str)) {
                options.push((name.to_string(), format!("{name} · {ip}")));
            }
        }
        let adapter = st(n, "adapter");
        r.add(choice("adapter", "Adapter", &options, &adapter).enabled(!locked));
        r.add_if(!adapter.is_empty(), || {
            switch("require_adapter", "Don't start the game without this adapter", bo(n, "require_adapter"))
                .enabled(!locked)
                .sub("Stops the game from quietly playing over the wrong network when your VPN is off.")
        });
        r.card("Through HTTPS");
        r.add(note("Where the game's traffic (UDP) is blocked, as on some mobile data, the game goes through the server over HTTPS instead: the launcher checks at every start. Slower than usual, so only when needed."));
        r.add(
            switch("tunnel_always", "Always go through HTTPS", launcher::prefs::Prefs::tunnel_always())
                .sub("For a connection that lets some of the game's traffic through but loses most of it, which the check at start can miss."),
        );
        r.card("Signing in");
        r.add(note("Where your connection to the server keeps losing its answers, the game signs in through the relay near you instead: the game notices, and the next start goes that way on this network for a week."));
        r.add(
            switch(
                "sign_in_via_relay",
                "Always sign in through the relay near you",
                launcher::prefs::Prefs::sign_in_via_relay(),
            )
            .sub("On every network. Only on a network with relays, and slower to sign in than directly when the direct way works."),
        );
    }

    fn servers(&mut self, _app: &AppHandle, v: &Value, r: &mut Rows) {
        if v.get("game").is_none_or(Value::is_null) {
            return;
        }
        let locked = !st(v, "managed").is_empty();
        let profiles = arr(v, "profiles");
        r.card("Servers and accounts");
        if profiles.is_empty() {
            r.add(note("None yet. Join one on the Play screen."));
            return;
        }
        r.add(switch("show_passwords", "Show passwords", self.show_passwords));
        for p in profiles {
            let name = st(p, "name");
            let password = if self.show_passwords {
                self.passwords.iter().find(|(n, _)| *n == name).map_or("…".to_string(), |(_, pw)| pw.clone())
            } else {
                "••••••••".into()
            };
            if self.renaming.as_ref().is_some_and(|(n, _)| *n == name) {
                let to = self.renaming.as_ref().map(|(_, t)| t.clone()).unwrap_or_default();
                r.add(item(st(p, "server"), "A new name on this server; friends and invites carry on"));
                r.add(
                    field("rename", "", to.clone())
                        .placeholder("new name")
                        .button(super::b("rename-save", "Save name").enabled(!to.trim().is_empty()))
                        .button(super::b("rename-cancel", "Cancel")),
                );
                continue;
            }
            let mut actions = vec![super::b(format!("rename:{name}"), "Rename").kind("fix").enabled(!locked)];
            if !bo(p, "current") {
                actions.push(super::b(format!("use:{name}"), "Use").kind("fix").enabled(!locked));
            }
            actions.push(super::b(format!("remove:{name}"), "Remove").kind("fix").enabled(!locked));
            r.add(
                item(st(p, "server"), format!("{} · {password}", st(p, "username")))
                    .on(bo(p, "current"))
                    .tone(if bo(p, "current") { "accent" } else { "" })
                    .buttons(actions),
            );
        }
    }

    fn identity(&mut self, app: &AppHandle, v: &Value, r: &mut Rows) {
        let id = json(&crate::settings::identity(app.state::<Launcher>()));
        r.card("Identity and friends");
        r.add(note(
            "Your identity follows you between servers that share friends: friends you make on one show up on the others. It also signs you in to your accounts on a new PC.",
        ));
        let short = st(&id, "short");
        if !short.is_empty() {
            r.add(item(format!("Your identity {short}"), "").button(super::b("export-identity", "Copy to move it to another PC").kind("fix")));
        } else if !st(&id, "error").is_empty() {
            r.add(bad(format!("Your identity can't be read: {}", st(&id, "error"))));
        } else {
            r.add(note("None yet: it's made when you join a server that supports it."));
        }
        r.add(note(
            "On a new PC, import your identity before you connect to a server: connecting first makes a new identity, and a new account under another name.",
        ));
        r.add(
            field("import", "Import", self.import_text.clone())
                .placeholder("5th-echelon-identity:v1:…")
                .secret()
                .button(super::b("import", "Use this identity").enabled(!self.import_text.trim().is_empty() && self.confirm.is_none())),
        );
        if let Some(e) = &self.import_error {
            r.add(bad(e.clone()));
        }
        if self.confirm == Some("import-identity") {
            let accounts = num(&id, "accounts") as usize;
            let linked = match accounts {
                0 => String::new(),
                1 => " Your saved account here is linked to it.".into(),
                n => format!(" Your {n} saved accounts here are linked to it."),
            };
            let current = if short.is_empty() { "this PC's identity".to_string() } else { short.clone() };
            r.add(warn(format!(
                "This replaces {current}.{linked} Accounts made with it can only be signed in to with it: if you'll want them, copy it first. A copy of it stays in the launcher's folder."
            )));
            r.add(buttons(vec![super::b("import-confirmed", "Replace it").kind("danger"), super::b("cancel", "Cancel")]));
        }
        r.add(rule());
        // The community network's shows as the box's placeholder (players never see its
        // coordinator's own name); another network's address as it is.
        let saved = st(v, "directory");
        let community = launcher::prefs::Prefs::is_community(&saved);
        let shown = if community { String::new() } else { saved.clone() };
        let typed = self.directory.clone().unwrap_or_else(|| shown.clone());
        r.add(
            field("directory", "Server directory", typed.clone())
                .placeholder(if community { "The community network" } else { "https://coordinator.example.com" })
                .button(super::b("save-directory", "Save").enabled(typed != shown && !typed.trim().is_empty())),
        );
        if let Some(e) = &self.directory_error {
            r.add(bad(e.clone()));
        }
        r.add(note("The servers to choose from: the community network unless you join another network. Empty: none."));
    }

    pub(crate) fn save(&mut self, v: &Value, r: &mut Rows) {
        let Some(s) = v.get("save").filter(|s| !s.is_null()) else { return };
        r.card("Save game");
        let no_folder = st(s, "no_folder");
        if !no_folder.is_empty() {
            r.add(note(no_folder));
            return;
        }
        // What the save is: when it was saved, how far along, its backups; then what can be
        // done with it. Bringing another in is a card of its own (five buttons in one row ran off
        // the card).
        if bo(s, "missing") {
            r.add(item("No save yet", "Play makes a rank 5 one, or bring one in below."));
        } else {
            r.add(item("Last saved", st(s, "saved")));
            let progress = st(s, "progress");
            if !progress.is_empty() {
                r.add(item("Progress", progress));
            }
            let backups = num(s, "backups") as u64;
            r.add(item(
                "Backups",
                match backups {
                    0 => "None yet: one's made before anything replaces it".to_string(),
                    1 => format!("1, made {}", st(s, "last_backup")),
                    n => format!("{n}, the latest {}", st(s, "last_backup")),
                },
            ));
        }
        r.add(note(st(s, "path")));
        let mut row = Vec::new();
        if !bo(s, "missing") {
            row.push(super::b("act:backup-save", "Back up now"));
        }
        row.push(super::b("act:open-save-folder", "Open folder"));
        r.add(buttons(row));

        r.card("Bring in another save");
        r.add(note(
            "Yours from Ubisoft Connect, a save file, or a new one at rank 5. The current save is backed up first.",
        ));
        let mut row = Vec::new();
        if !st(s, "ubisoft").is_empty() {
            row.push(super::b("act:import-ubisoft", "From Ubisoft Connect"));
        }
        row.push(super::b("act:import-save", "A save file…"));
        row.push(super::b("ask-new-save", "New rank 5 save…"));
        r.add(buttons(row));
        if self.confirm == Some("new-save") {
            r.add(warn("Replace your save with a new rank 5 one? The current save is backed up first."));
            r.add(buttons(vec![super::b("new-save", "Replace").kind("danger"), super::b("cancel", "Cancel")]));
        }
    }

    fn client(&mut self, v: &Value, r: &mut Rows) {
        let Some(c) = v.get("client").filter(|c| !c.is_null()) else { return };
        r.card("5th Echelon client");
        r.add(note(st(c, "state")));
        if !st(c, "version").is_empty() {
            r.add(note(format!("Carried by this launcher: {}", st(c, "version"))));
        }
        let mut row = Vec::new();
        if bo(c, "can_install") {
            row.push(super::b("act:install", "Install"));
        }
        if bo(c, "can_uninstall") {
            row.push(super::b("ask-uninstall", "Uninstall…"));
        }
        if !row.is_empty() {
            r.add(buttons(row));
        }
        if self.confirm == Some("uninstall") {
            r.add(warn("Put the game's own online DLL back? The game then won't connect to 5th Echelon servers. Your 5th Echelon settings, accounts, saves and identity stay on this PC, so Install brings it all back."));
            r.add(buttons(vec![super::b("uninstall", "Uninstall").kind("danger"), super::b("cancel", "Cancel")]));
        }
    }

    fn display(&mut self, r: &mut Rows) {
        r.card("Look");
        r.add(note(
            "Dark, light, or as your system is; the title bar's button changes it too. The game's overlay follows it.",
        ));
        let current = match launcher::prefs::Prefs::theme() {
            launcher::prefs::Theme::Dark => "dark",
            launcher::prefs::Theme::Light => "light",
            launcher::prefs::Theme::System => "system",
        };
        r.add(segments(
            "theme",
            "",
            &[("dark".into(), "Dark".into()), ("light".into(), "Light".into()), ("system".into(), "As the system".into())],
            current,
        ));
        r.card("Starting");
        // The docs' screenshots show Windows, started in the tray.
        let docs = crate::docs_shots::as_windows();
        let windows = cfg!(target_os = "windows") || docs;
        r.add(note(if windows {
            "Start the launcher when you sign in to Windows, so friends and invitations reach you: minimised, or in the tray (no window until you click its icon). Windows' Startup apps can turn it off too."
        } else {
            "Start the launcher when you sign in, minimised, so friends and invitations reach you."
        }));
        let how = if docs { Some(launcher::autostart::Start::Tray) } else { launcher::autostart::how() };
        r.add(switch(
            "start_with_system",
            if windows { "Start with Windows" } else { "Start when I sign in" },
            how.is_some(),
        ));
        if let (Some(how), true) = (how, launcher::autostart::TRAY_HERE || docs) {
            r.add(segments(
                "start_how",
                "",
                &[("minimised".into(), "Minimised".into()), ("tray".into(), "In the tray".into())],
                match how {
                    launcher::autostart::Start::Minimised => "minimised",
                    launcher::autostart::Start::Tray => "tray",
                },
            ));
        }
        if let Some(why) = &self.autostart_failed {
            r.add(warn(format!("Couldn't change it: {why}")));
        }
        r.card("Size");
        r.add(note(
            "The launcher scales with its window: resize it, maximise it, or go full screen. Make everything bigger or smaller here; Reset puts it back.",
        ));
        let (min, max) = (launcher::prefs::clamp(0.0), launcher::prefs::clamp(9.0));
        let mut row = vec![
            super::b("smaller", "−").enabled(self.size > min + 0.01),
            super::b("bigger", "+").enabled(self.size < max - 0.01),
        ];
        if (self.size - 1.0).abs() > 0.01 {
            row.push(super::b("size-reset", "Reset"));
        }
        row.push(super::b("fullscreen", "Full screen (F11)"));
        r.add(bold(format!("{} %", (self.size * 100.0).round())));
        r.add(buttons(row));
    }

    fn feedback(&mut self, v: &Value, r: &mut Rows) {
        if v.get("game").is_some_and(|g| !g.is_null()) {
            r.card("While you play");
            r.add(note("The game sends the server it's signed in to its warnings, errors and network events as they happen, and what it's doing (the game session it's in, its checkpoint saves, which of 5th Echelon's fixes went in and what they did), so the server's admins can see why a join, a connection or a mission failed. If the game crashed or froze, it says where in the game's code (and what it was doing) when it next starts, so crashes can be fixed even when nobody sends a report. Your PC's name, your user folder and your internet address are hidden first."));
            r.add(switch("send_diagnostics", "Send the game's diagnostics to the server", bo(v, "send_diagnostics")));
            r.add(note("With it on, when the server sees a problem in your game (a join that failed, your connection dropping, the game restarting in a match), it can also ask for the 15 minutes of the game's log before it, at most once an hour (never the whole log), private details hidden the same way."));
        }
        r.card("After a game");
        r.add(note("When something goes wrong in a game (a join that fails, a crash), and now and then otherwise, the launcher asks how it went once the game closes. Your answer goes to the server's admins, with your logs if you agree: your PC's name, your user folder and your internet address are hidden first."));
        r.add(switch("ask_feedback", "Ask me how my games went", bo(v, "ask_feedback")));
        r.card("Report a problem");
        r.add(note("Something wrong now? Tell the admins of the server you play on, with your logs."));
        r.add(buttons(vec![super::b("send-feedback", "Send feedback")]));
        r.card("Your reports");
        r.add(note("What you sent, and what the admins replied."));
        if self.reports.is_none() {
            self.reports = Some(crate::settings::my_reports().map(|o| o.map(|list| list.iter().map(json).collect())));
        }
        match self.reports.as_ref() {
            Some(Ok(None)) => {
                r.add(note("Connect to a server first: your reports are read with the identity made then."));
            }
            Some(Err(e)) => {
                r.add(note(e.clone()));
            }
            Some(Ok(Some(list))) if list.is_empty() => {
                r.add(note("None yet."));
            }
            Some(Ok(Some(list))) => {
                for rep in list {
                    let reply = st(rep, "reply");
                    let mut row = item(st(rep, "line"), st(rep, "said"));
                    if !reply.is_empty() {
                        row = row.text(format!("Reply: {reply}")).tone("accent");
                    }
                    r.add(row);
                }
            }
            None => {}
        }
        r.add(buttons(vec![super::b("reports", "Check again").kind("link")]));
    }

    /// Beta testing (0.5.7): the betas, asking to join, and beta mode.
    fn beta(&mut self, app: &AppHandle, r: &mut Rows) {
        r.card("Beta testing");
        r.add(note("Help test what's coming before it's released. Builds are unfinished and may crash; while beta mode is on the game's logs go to the admins after every game; the beta's files and its test server's address are not to be shared. Leaving is one click, and Back to normal play puts the game's own files back."));
        // Beta mode, when it's on.
        if let Some(s) = crate::settings::beta_mode(app).filter(|s| s.phase == "on") {
            r.card("Beta mode is on");
            r.add(item(format!("{} build {}", s.programme, s.build), format!("Plays on its test server, {}", s.domain)));
            let server = app
                .state::<Launcher>()
                .lock()
                .game
                .as_ref()
                .and_then(|g| g.cfg.current_profile().map(|p| p.server.clone()))
                .unwrap_or_default();
            if let Some((why, movable)) = app.state::<Launcher>().lock().game.as_ref().and_then(|g| launcher::beta::before_play(&g.dir, &server)) {
                r.add(warn(why));
                r.add_if(!movable.is_empty(), || buttons(vec![super::b("beta:aside", "Move the mods aside")]));
            }
            r.add(buttons(vec![super::b("beta:off", "Back to normal play").kind("primary")]));
        }
        if self.beta.is_none() {
            self.beta = Some(crate::settings::beta_status());
        }
        let now = identity::now();
        match self.beta.as_ref() {
            Some(Err(e)) => {
                r.add(note(e.clone()));
            }
            Some(Ok(status)) if status.programmes.is_empty() => {
                app.state::<crate::beta_watch::BetaWatch>().shown(app, status);
                r.add(note("No beta is taking requests now."));
            }
            Some(Ok(status)) => {
                // Seen here: Settings' dot goes, and the Play screen hears of a request sent.
                app.state::<crate::beta_watch::BetaWatch>().shown(app, status);
                for p in &status.programmes {
                    r.card(&p.name);
                    r.add_if(!p.description.is_empty(), || text(p.description.clone()));
                    let standing = p.standing(now);
                    r.add_if(!standing.is_empty(), || bold(standing.clone()));
                    let mut row = Vec::new();
                    if p.active() && crate::settings::beta_mode(app).is_none_or(|s| s.programme != p.id || s.phase != "on") {
                        row.push(super::b(format!("beta:on:{}", p.id), "Turn on beta mode").kind("primary"));
                    }
                    if p.may_ask(now) && self.beta_form.as_ref().is_none_or(|(id, _)| *id != p.id) {
                        row.push(super::b(format!("beta:ask:{}", p.id), "Ask to join").kind("primary"));
                    }
                    if p.request.as_ref().is_some_and(|q| q.state == "offered") {
                        row.push(super::b(format!("beta:accept:{}", p.id), "Take the place").kind("primary"));
                    }
                    if p.request.as_ref().is_some_and(|q| matches!(q.state.as_str(), "pending" | "waiting" | "offered")) {
                        row.push(super::b(format!("beta:withdraw:{}", p.id), "Withdraw my request"));
                    }
                    if p.member.as_ref().is_some_and(|m| matches!(m.state.as_str(), "active" | "paused")) {
                        row.push(super::b(format!("beta:leave:{}", p.id), "Leave this beta").kind("link"));
                    }
                    r.add_if(!row.is_empty(), || buttons(row));
                    // BP12: playtests to come, in this PC's time, answered here.
                    if p.active() && !p.playtests.is_empty() {
                        let clock = ::setup::clock::Clock::local();
                        r.add(bold("Playtests"));
                        for pt in &p.playtests {
                            // A week or more away: the date, not just a weekday.
                            let at = if pt.starts_at - now < 6 * 86_400 {
                                clock.time(pt.starts_at, now)
                            } else {
                                format!("{} {} {}", clock.date(pt.starts_at), clock.clock_time(pt.starts_at), clock.zone)
                            };
                            let when = format!("{at} for {} min", pt.minutes);
                            if pt.cancelled {
                                r.add(note(format!("{when}: called off. {}", pt.cancel_reason)));
                                continue;
                            }
                            let what = if pt.what.is_empty() { String::new() } else { format!(" Test: {}", pt.what) };
                            r.add(text(format!("{}{when}: {}.{what}", if pt.now { "Under way now, " } else { "" }, pt.about)));
                            if pt.now {
                                let on = crate::settings::beta_mode(app).is_some_and(|s| s.programme == p.id && s.phase == "on");
                                if on {
                                    r.add(note("Beta mode is on: press Play to join the playtest."));
                                } else {
                                    r.add(buttons(vec![
                                        super::b(format!("beta:on:{}", p.id), "Join the playtest (turns on beta mode)").kind("primary")
                                    ]));
                                }
                            } else {
                                r.add(buttons(
                                    [("coming", "Coming"), ("maybe", "Maybe"), ("cant", "Can't")]
                                        .into_iter()
                                        .map(|(id, label)| {
                                            let b = super::b(format!("beta:rsvp-{id}:{}:{}", p.id, pt.id), label);
                                            if pt.mine.as_deref() == Some(id) {
                                                b.kind("primary")
                                            } else {
                                                b
                                            }
                                        })
                                        .collect(),
                                ));
                            }
                        }
                    }
                    // BP16: the current build's known issues and what to test, answered here.
                    if let Some(t) = p.testing.as_ref().filter(|_| p.active()) {
                        if !t.issues.is_empty() {
                            r.add(bold(format!("Known issues in build {}", t.build)));
                            for i in &t.issues {
                                r.add(text(if i.workaround.is_empty() {
                                    i.title.clone()
                                } else {
                                    format!("{}: {}", i.title, i.workaround)
                                }));
                            }
                        }
                        if !t.checklist.is_empty() {
                            r.add(bold("What to test"));
                            for item in &t.checklist {
                                let mine = item.mine.as_deref().unwrap_or("not answered");
                                r.add(text(format!("{} ({mine})", item.item)));
                                r.add(buttons(
                                    [("works", "Works"), ("broken", "Broken"), ("untried", "Didn't try")]
                                        .into_iter()
                                        .map(|(id, label)| {
                                            let b = super::b(format!("beta:check-{id}:{}:{}", p.id, item.id), label);
                                            if item.mine.as_deref() == Some(id) {
                                                b.kind("primary")
                                            } else {
                                                b
                                            }
                                        })
                                        .collect(),
                                ));
                            }
                        }
                        for l in &t.linked {
                            r.add(note(format!("Your report \"{}\" is the known issue \"{}\" ({}).", l.text, l.issue, l.status)));
                        }
                        r.add(switch(format!("beta:badge:{}", p.id), "Show a TESTER tag by my name in chat", t.badge));
                        if t.lead {
                            r.add(field("beta:new-issue", "Lead tester: a known issue to add", self.beta_new_issue.clone()));
                            r.add(buttons(vec![super::b(format!("beta:add-issue:{}", p.id), "Add the known issue")]));
                            r.add(field("beta:new-item", "Lead tester: something to test on this build", self.beta_new_item.clone()));
                            r.add(buttons(vec![super::b(format!("beta:add-item:{}", p.id), "Add to what to test")]));
                        }
                    }
                    // A member's feedback (BP7): to the beta's admins, with the build in place.
                    if p.active() {
                        let build = crate::settings::beta_mode(app).filter(|s| s.programme == p.id).map(|s| s.build);
                        r.add(area(
                            "beta:feedback",
                            &match build {
                                Some(b) => format!("Feedback on build {b}: what you found, what broke, what you'd change"),
                                None => "Feedback: what you found, what broke, what you'd change".to_string(),
                            },
                            self.beta_feedback.clone(),
                        ));
                        r.add(buttons(vec![super::b(format!("beta:feedback-send:{}", p.id), "Send feedback")]));
                        r.add(note("Your game's log goes with every game in beta mode already. The admins answer in Support."));
                    }
                    if let Some((_, a)) = self.beta_form.as_ref().filter(|(id, _)| *id == p.id) {
                        r.add(area("beta:why", "Why you'd like to test (at most 500 characters)", a.why.clone()));
                        r.add(choice(
                            "beta:dx",
                            "Which DirectX you play",
                            &[("dx11".into(), "DirectX 11".into()), ("dx9".into(), "DirectX 9".into())],
                            &a.dx,
                        ));
                        r.add(choice(
                            "beta:os",
                            "Your system",
                            &[("windows".into(), "Windows".into()), ("linux".into(), "Linux or Steam Deck (Proton)".into())],
                            &a.os,
                        ));
                        r.add(field("beta:region", "Your region (optional)", a.region.clone()));
                        r.add(note("When you usually play:"));
                        for (id, label) in ::setup::beta::TIMES {
                            r.add(switch(format!("beta:time:{id}"), label, a.times.iter().any(|t| t == id)));
                        }
                        r.add(field("beta:contact", "A contact, e.g. your Discord name (optional)", a.contact.clone()));
                        r.add(switch("beta:credit", "Thank me by name in What's new", a.credit));
                        r.add(switch(
                            "beta:terms",
                            "I agree: unfinished builds, logs sent after each game, files and address kept private",
                            a.terms,
                        ));
                        r.add(buttons(vec![
                            super::b("beta:send", "Send my request").kind("primary").enabled(a.check().is_ok()),
                            super::b("beta:cancel", "Cancel").kind("link"),
                        ]));
                    }
                }
            }
            None => {}
        }
        r.add(buttons(vec![super::b("beta:refresh", "Check again").kind("link")]));
    }

    pub(crate) fn about(&mut self, v: &Value, r: &mut Rows) {
        // Its head: what it is, its release, and whether it's current once asked.
        let (status, tone) = match &self.update {
            Some(Ok((version, true))) => (format!("Version {version} is available"), "warn"),
            Some(Ok((version, false))) => (format!("Up to date (latest release {version})"), "ok"),
            Some(Err(e)) => (e.clone(), "bad"),
            None => (String::new(), ""),
        };
        r.out().add(
            super::about(
                "Splinter Cell: Blacklist · online again",
                st(v, "product"),
                st(v, "release"),
                status,
                tone,
                "Free servers and launcher that bring back Splinter Cell: Blacklist's online play: Spies vs Mercs and co-op, kept running by its players.",
            )
            .buttons(vec![
                super::b("check-update", "Check for updates"),
                super::b("whats-new", "What's new"),
                super::b("source", "Source on GitHub").kind("link"),
                super::b("releases", "Release notes").kind("link"),
            ]),
        );
        r.card("");
        r.add(caps("Developed by"));
        r.add(
            person(
                "jdevwebb",
                "JDevWebb",
                "Builds the launcher, the servers and the game client, and runs the community network.",
                76.0,
                true,
            )
            .buttons(vec![
                super::b("profile", "github.com/JDevWebb").kind("link"),
                super::b("revivals", "Other game revivals").kind("link"),
            ]),
        );
        r.card("");
        r.add(caps("Built on the shoulders of").tone("accent"));
        let mut unixoide = person(
            "U",
            "unixoide",
            "5th Echelon is where this began: unixoide reverse-engineered Blacklist's online services and wrote the original server, launcher and game hook. Everything here, the matchmaking, the relays and the fixes, stands on that work.",
            64.0,
            false,
        )
        .sub("· creator of 5th Echelon")
        .button(super::b("upstream", "github.com/unixoide/5th-echelon").kind("link"));
        unixoide.placeholder = "Upstream's code keeps its authors' rights (see the licence)".into();
        r.add(unixoide);
        r.card("");
        r.add(caps("Contributors"));
        let mut mpw = person(
            "MW",
            "Matthias Walther",
            "Host migration, so a match carries on when its host leaves; in-match chat that reaches every player; quick start straight into Spies vs Mercs or Co-op; a fix for the crash on the way back to the lobby; and much of the Linux and Steam Deck support.",
            56.0,
            false,
        )
        .sub("(MPW1412)")
        .button(super::b("mpw", "github.com/MPW1412").kind("link"));
        mpw.options = vec!["Active contributor".into()];
        r.add(mpw);
        r.add(rule());
        r.add(note("And every player who reports a problem, sends a log or tests a release."));
        r.out().add(
            support(
                "Support the community servers",
                "5th Echelon Enhanced is free, and always will be. If you'd like to, you can chip in towards hosting the community servers, about US$50 a month. It's entirely optional: there are no perks, and any amount is appreciated.",
                "ko-fi.com/jdevwebb",
                "A matchmaking server in Canada, and relays in Germany, Canada, California, Chile, Singapore and Australia.",
                true,
            )
            .button(super::b(super::KOFI_ID, "Support on Ko-fi").kind("primary")),
        );
        r.out();
        r.add(super::made_with_slint(
            "Free, and provided as is, without warranty of any kind. Not affiliated with or endorsed by Ubisoft. The launcher is made with Slint (slint.dev), under its royalty-free licence; its type is IBM Plex (SIL Open Font License). Every library it uses and its licence is listed in THIRD-PARTY-NOTICES.txt, with each release's downloads.",
        ));
    }
}

/// Settings › Network's Relays card (0.5.9): the relays the server offers and the ping to each,
/// to look at only (the nearest is always the one used); `measured` when, `probing` while
/// they're measured again.
pub(crate) fn relays_card(r: &mut Rows, card: &launcher::relays::Card, measured: Option<String>, probing: bool) {
    use launcher::relays::Card;
    use launcher::relays::Tag;
    r.card("Relays");
    // How the relay is chosen, where there's a choice among relays to show.
    r.add_if(matches!(card, Card::List { .. } | Card::NotMeasured), || note(launcher::relays::EXPLAIN));
    match card {
        Card::NotMeasured => {
            r.add_if(!probing, || note(launcher::relays::NOT_MEASURED));
        }
        Card::OwnOnly => {
            r.add(text(launcher::relays::OWN_ONLY));
        }
        Card::Unreachable => {
            r.add(warn(launcher::relays::UNREACHABLE));
        }
        Card::Tunnel => {
            r.add(text(launcher::relays::TUNNEL));
        }
        Card::List { rows, notes } => {
            r.add(relay_head());
            for row in rows {
                let tone = match row.tag {
                    Tag::InUse | Tag::Picked => "accent",
                    Tag::Tied => "muted",
                    Tag::None => "",
                };
                r.add(relay(&row.name, &row.region, launcher::relays::ping_text(row.ms), row.tag.text(), tone, row.ms.is_some()));
            }
            for n in notes {
                r.add(note(*n));
            }
        }
    }
    if probing {
        r.add(working("Measuring the relays…"));
    } else {
        let mut row = line(measured.unwrap_or_default());
        row = row.button(super::b("relays-test", "Test again"));
        r.add(row);
    }
}

fn notifications(v: &Value, r: &mut Rows) {
    let Some(n) = v.get("notifications").and_then(Value::as_array) else { return };
    let toasts = pairs(arr(v, "toasts"));
    r.card("Chat in the game");
    r.add(note(
        "When a chat message pops up in the corner of the game. Messages that name you (@name) count as mentions. Invitations and friend requests always pop up.",
    ));
    for (i, (key, label)) in [("notify_global", "Global"), ("notify_lobby", "Lobby"), ("notify_direct", "Messages from friends")]
        .into_iter()
        .enumerate()
    {
        let current = n.get(i).and_then(Value::as_str).unwrap_or("");
        r.add(choice(key, label, &toasts, current));
    }
    r.add(note(
        "\"Outside matches\" keeps Global quiet while you play a match; it still tells you when someone names you.",
    ));
}

fn advanced(v: &Value, r: &mut Rows) {
    if v.get("game").is_none_or(Value::is_null) {
        return;
    }
    let all = bo(v, "hooks_all");
    r.card("Hooks");
    r.add(note("Which parts of the game the client patches. Leave these alone unless you're debugging."));
    r.add(switch("hooks_all", "All hooks", all));
    for h in arr(v, "hooks") {
        if let (Some(id), Some(label), Some(on)) = (h.get(0).and_then(Value::as_str), h.get(1).and_then(Value::as_str), h.get(2).and_then(Value::as_bool)) {
            r.add(switch(format!("hook:{id}"), label, on).enabled(!all));
        }
    }
    r.add(note("For working out why two copies of the game refuse each other (\"a different version of the game\"): the game writes what its data version is made of to bl-dataversion.txt in its folder. Off, the file is deleted."));
    r.add(switch("log_data_version", "Write the game's data version (bl-dataversion.txt)", bo(v, "log_data_version")));
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use super::SettingsPage;

    /// Switching servers while the first server's relays are being measured must not record the
    /// new server as asked: once the probe finishes, the new one is measured.
    #[test]
    fn switching_servers_while_probing_still_asks_the_new_one_afterwards() {
        let mut page = SettingsPage {
            relays_probing: Arc::new(AtomicBool::new(false)),
            ..Default::default()
        };
        // The first server is due; its probe starts and is recorded as asked.
        assert!(page.relays_due(false, "a.example"));
        let started = page.begin_relays_probe();
        assert!(started);
        assert!(page.note_relays_asked("a.example", started));
        assert_eq!(page.relays_asked.as_deref(), Some("a.example"));
        // Switch to b while a's probe is still running: b is due, but the probe refuses to
        // start, and b must not be recorded as asked.
        assert!(page.relays_due(false, "b.example"));
        let started = page.begin_relays_probe();
        assert!(!started, "a probe is already running");
        assert!(!page.note_relays_asked("b.example", started));
        assert_eq!(page.relays_asked.as_deref(), Some("a.example"));
        // a's probe finishes: b is still due and starts now.
        page.relays_probing.store(false, Ordering::SeqCst);
        assert!(page.relays_due(false, "b.example"));
        let started = page.begin_relays_probe();
        assert!(started);
        assert!(page.note_relays_asked("b.example", started));
        assert_eq!(page.relays_asked.as_deref(), Some("b.example"));
        // A cached listing isn't measured again automatically.
        assert!(!page.relays_due(true, "c.example"));
    }
}
