use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use serde::Deserialize;
use serde::Serialize;
use tracing::info;
use tracing::instrument;
use url::Url;

pub mod beta;
pub mod clock;
pub mod crash_log;
pub mod diagnostics;
pub mod fair_play;
pub mod fusion_fix;
pub mod game_files;
pub mod join_request;
pub mod last_run;
pub mod navigation;
pub mod new_match_request;
pub mod redact;
pub mod stock_files;

#[cfg(target_os = "windows")]
mod saves;
pub mod text;
#[cfg(target_os = "windows")]
pub use saves::SaveGameExt;

#[cfg(target_os = "windows")]
mod msgbox {
    use std::ffi::CString;

    use windows::core::PCSTR;
    use windows::Win32::UI::WindowsAndMessaging::MessageBoxA;
    use windows::Win32::UI::WindowsAndMessaging::IDOK;
    use windows::Win32::UI::WindowsAndMessaging::MB_ICONQUESTION;
    use windows::Win32::UI::WindowsAndMessaging::MB_OK;
    use windows::Win32::UI::WindowsAndMessaging::MB_OKCANCEL;

    pub fn show_msgbox(msg: &str, caption: &str) {
        let msg = CString::new(msg).unwrap();
        let caption = CString::new(caption).unwrap();
        unsafe {
            MessageBoxA(None, PCSTR(msg.as_ptr().cast::<u8>()), PCSTR(caption.as_ptr().cast::<u8>()), MB_OK);
        }
    }

    pub fn show_msgbox_ok_cancel(msg: &str, caption: &str) -> bool {
        let msg = CString::new(msg).unwrap();
        let caption = CString::new(caption).unwrap();
        unsafe { MessageBoxA(None, PCSTR(msg.as_ptr().cast::<u8>()), PCSTR(caption.as_ptr().cast::<u8>()), MB_OKCANCEL | MB_ICONQUESTION) == IDOK }
    }
}

static CONFIG: OnceLock<Config> = OnceLock::new();
pub static URL: OnceLock<Url> = OnceLock::new();

fn default_password() -> String {
    String::from("password1234")
}
fn default_username() -> String {
    String::from("sam_the_fisher")
}
fn default_account_id() -> String {
    String::from("00000000-0000-4000-0000-000000000000")
}
fn default_overlay() -> bool {
    true
}
fn default_overlay_key() -> String {
    String::from("F5")
}
fn is_default_overlay_key(key: &String) -> bool {
    *key == default_overlay_key()
}
fn default_bug_key() -> String {
    String::from("F9")
}
fn is_default_bug_key(key: &String) -> bool {
    *key == default_bug_key()
}

/// The overlay's look: the launcher's (dark or light), written by the launcher when the game
/// starts, so the panel over the game matches the window it was started from.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum OverlayTheme {
    Light,
    // Last: serde's catch-all has to be.
    #[default]
    #[serde(other)]
    Dark,
}

impl OverlayTheme {
    pub fn is_default(&self) -> bool {
        *self == Self::Dark
    }
}

/// The keys the overlay can open with, by name, with their Windows virtual-key codes. The
/// function keys first: on most laptops (and some keyboards) they need Fn held, which is why
/// the key can be changed (Icky's report, eu1, 2026-10-06: "my F5 key does nothing").
pub const OVERLAY_KEYS: &[(&str, u16)] = &[
    ("F1", 0x70),
    ("F2", 0x71),
    ("F3", 0x72),
    ("F4", 0x73),
    ("F5", 0x74),
    ("F6", 0x75),
    ("F7", 0x76),
    ("F8", 0x77),
    ("F9", 0x78),
    ("F10", 0x79),
    ("F11", 0x7A),
    ("F12", 0x7B),
    ("Insert", 0x2D),
    ("Home", 0x24),
    ("End", 0x23),
    ("Page Up", 0x21),
    ("Page Down", 0x22),
    ("Pause", 0x13),
    ("Scroll Lock", 0x91),
    ("`", 0xC0),
];

/// The virtual-key code of the overlay key named `key`; F5's for a name not in
/// [`OVERLAY_KEYS`].
pub fn overlay_key_code(key: &str) -> u16 {
    OVERLAY_KEYS.iter().find(|(name, _)| name.eq_ignore_ascii_case(key)).map_or(0x74, |(_, vk)| *vk)
}

/// The virtual-key code of the bug report key named `key` (beta mode, BP13); F9's for a name not
/// in [`OVERLAY_KEYS`]. None when it's the overlay's own key: that one opens the panel.
pub fn bug_key_code(key: &str, overlay_key: &str) -> Option<u16> {
    let vk = OVERLAY_KEYS.iter().find(|(name, _)| name.eq_ignore_ascii_case(key)).map_or(0x78, |(_, vk)| *vk);
    (vk != overlay_key_code(overlay_key)).then_some(vk)
}

/// How to say the overlay key to a player: "F5 (Fn+F5 on most laptops)" for a function key.
pub fn overlay_key_hint(key: &str) -> String {
    let key = OVERLAY_KEYS.iter().find(|(name, _)| name.eq_ignore_ascii_case(key)).map_or("F5", |(name, _)| name);
    if key.starts_with('F') && key.len() > 1 {
        format!("{key} (Fn+{key} on most laptops)")
    } else {
        key.to_string()
    }
}

macro_rules! enum_gui {
    (
        $(#[$attr:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[cfg(feature = $feature:literal)])?
                #[label=$label:literal]
                $field:ident,
            )*
        }
    ) => {
        $(#[$attr])*
        $vis enum $name {
            $(
                $(#[cfg(feature = $feature)])?
                $field,
            )*
        }

        impl $name {
            enum_gui!(@1 $name, [$($(#[cfg(feature = $feature)])?$name::$field),*]);
            enum_gui!(@2 [$($(#[cfg(feature = $feature)])?$label),*]);
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    $(
                        $(#[cfg(feature = $feature)])?
                        $name::$field => write!(f, "{}::{}", stringify!($name), stringify!($field)),
                    )*
                }
            }
        }
    };

    (@1 $name:ident, $value:expr) => {
        pub const VARIANTS: [$name; $value.len()] = $value;
    };

    (@2 $value:expr) => {
        pub const LABELS: [&'static str; $value.len()] = $value;
    };
}

enum_gui! {
    #[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Hash)]
    #[serde(rename_all = "PascalCase")]
    pub enum Hook {
        #[label="Log internal messages"]
        Printer,
        #[label="Log when a state is exiting"]
        LeaveState,
        #[label="Log what state is coming up next"]
        NextState,
        #[label="Log NetResultBase"]
        NetResultBase,
        #[label="Log goals"]
        Goal,
        #[label="Log next step"]
        SetStep,
        #[label="Log new threads"]
        Thread,
        #[label="Log state changes"]
        ChangeState,
        #[label="Enforce LAN mode?"]
        NetCore,
        #[label="Log NetResultCore"]
        NetResultCore,
        #[label="Log NetResultSession"]
        NetResultSession,
        #[label="Log NetResultRdvSession"]
        NetResultRdvSession,
        #[label="Log NetResultLobby"]
        NetResultLobby,
        #[label="Log IP:PORT used by Storm"]
        StormHostPortToString,
        #[label="Enforce IP returned by GetAdaptersInfo"]
        GetAdaptersInfo,
        #[label="Enforce IP returned by gethostbyname"]
        Gethostbyname,
        #[label="Log generated IDs"]
        GenerateID,
        #[label="Log storm states"]
        StormSetState,
        #[label="Log storm state transitions"]
        StormStateMachineActionExecute,
        #[label="Log storm errors"]
        StormErrorFormatter,
        #[label="Log gear destructors (LARGE)"]
        GearStrDestructor,
        #[label="Log storm events"]
        StormEventDispatcher,
        #[label="Log storm udp packets"]
        StormPackets,
        #[label="Log RMC messages"]
        RMCMessages,
        #[cfg(feature = "modding")]
        #[label="Override packaged files"]
        OverridePackaged,
    }
}

/// Which field of Uplay's friend structure carries the session a friend can be joined in.
///
/// Blacklist reads a friend's session straight out of the structure that
/// `UPLAY_FRIENDS_GetFriendList` fills in - it does not ask a second time. Either it finds
/// the session there, or an accepted invitation dies with "Failed to find party session for
/// invite." Which of the unnamed fields holds it has not been established, so the candidates
/// are selectable here: trying one out costs a game restart instead of a rebuild.
///
/// The names follow the fields of the `Friend` and `FriendDetails` structures in
/// `hooks/src/uplay_r1_loader/types.rs`.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum SessionField {
    /// Fill nothing in - how it behaved before this existed.
    #[default]
    None,
    /// `Friend.unknown1`
    FriendUnknown1,
    /// `Friend.unknown2`
    FriendUnknown2,
    /// `Friend.unknown3`
    FriendUnknown3,
    /// `FriendDetails.unknown3`
    DetailsUnknown3,
    /// `FriendDetails.unknown2`, as a decimal string
    DetailsUnknown2Str,
}

/// Which Uplay event an accepted invitation raises.
///
/// The kind of event decides which join route the game takes afterwards:
///
/// * `Friends` (`FriendsGameInviteAccepted`, event 10002) makes the client search with
///   `SearchSessionsWithParticipants` (protocol 42, method 24) and then run
///   `AbandonSession` -> `SplitSession` -> `AddParticipants`.
/// * `Party` (`PartyGameInviteAccepted`, event 20004) goes through the party layer instead.
///
/// The client picks its route on its own; no server answer redirects it. That is why this
/// switch lives here and not in the server.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum InviteAcceptEvent {
    /// `FriendsGameInviteAccepted` - the previous behaviour.
    #[default]
    Friends,
    /// `PartyGameInviteAccepted`.
    Party,
}

/// The online lobby [`Config::quick_start_lobby`] starts into.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QuickStartLobby {
    /// Spies vs Mercs.
    Svm,
    /// Co-op.
    Coop,
}

/// Beta features (`[Beta]` in `uplay.toml`; the launcher's Settings › Beta features): changes
/// still being tried out, each off unless the player turns it on. While any is on, the launcher
/// sends the game's whole log to the server's admins each time the game closes (the player is
/// told so where they turn them on), so what a beta does can be seen in real games.
///
/// The 0.4.6–0.5.9 betas (`MouseTurnPerSecond`, `NoCameraShake`, `WiderFieldOfView`) graduated
/// to standard game options on `Config` in 0.5.10; their legacy `[Beta]` keys still deserialize
/// so existing configs keep working until saved, and are not written back.
#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Beta {
    #[serde(default, skip_serializing)]
    pub mouse_turn_per_second: bool,
    #[serde(default, skip_serializing)]
    pub no_camera_shake: bool,
    #[serde(default, skip_serializing)]
    pub wider_field_of_view: bool,
}

impl Beta {
    /// Every beta feature's name, as reports and logs use them (and the launcher, in this
    /// order).
    pub const NAMES: [&'static str; 0] = [];

    /// The beta features on, by the names reports and logs use.
    #[must_use]
    pub fn on(&self) -> Vec<&'static str> {
        Vec::new()
    }

    #[must_use]
    pub fn is_off(&self) -> bool {
        self.on().is_empty()
    }
}

/// [`Config::quick_start_lobby`] as written, any case; anything else (a typo, another type) is
/// off, and said so in the log: the rest of `uplay.toml` mustn't fail over an opt-in.
fn quick_start_lobby<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<QuickStartLobby>, D::Error> {
    let value = Option::<toml::Value>::deserialize(d)?;
    let lobby = match value.as_ref().and_then(toml::Value::as_str).map(str::to_ascii_lowercase).as_deref() {
        Some("svm") => Some(QuickStartLobby::Svm),
        Some("coop") => Some(QuickStartLobby::Coop),
        _ => None,
    };
    if let (Some(value), None) = (&value, lobby) {
        tracing::warn!("QuickStartLobby = {value} isn't \"svm\" or \"coop\": the quick start is off");
    }
    Ok(lobby)
}

/// Whose in-match chat a game shows ([`Config::in_match_chat`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InMatchChat {
    /// Everyone's: the game as it is.
    #[default]
    All,
    /// The player's own team's lines only.
    Team,
    /// None.
    Off,
}

impl InMatchChat {
    pub fn is_all(&self) -> bool {
        *self == Self::All
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Config {
    pub user: User,
    #[serde(default)]
    #[serde(skip_serializing_if = "Save::is_default")]
    pub save: Save,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forward_calls: Vec<String>,
    #[serde(default)]
    pub forward_all_calls: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub internal_command_line: String,
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub enable_hooks: HashSet<Hook>,
    #[serde(default)]
    pub enable_all_hooks: bool,
    #[serde(default = "default_overlay")]
    pub enable_overlay: bool,
    /// The key that opens the overlay's panel: a name in [`OVERLAY_KEYS`].
    #[serde(default = "default_overlay_key", skip_serializing_if = "is_default_overlay_key")]
    pub overlay_key: String,
    /// In beta mode only (0.5.7's BP13): the key that opens the overlay's bug report, a name in
    /// [`OVERLAY_KEYS`] as the overlay's is. Bound only while a beta is in place.
    #[serde(default = "default_bug_key", skip_serializing_if = "is_default_bug_key")]
    pub bug_key: String,
    /// The overlay's look, the launcher's (an unknown one reads as dark).
    #[serde(default, skip_serializing_if = "OverlayTheme::is_default")]
    pub overlay_theme: OverlayTheme,
    /// Shows the overlay's developer window (send test invite events). Off for
    /// players.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overlay_debug: bool,
    pub config_server: Option<String>,
    pub api_server: url::Url,
    /// The server's id as its `/api/info` gives it, which the launcher writes whenever it sets
    /// the server: what the game salts this PC's hardware hashes with ([`hardware_salt`]), the
    /// same as the launcher. Missing (an older launcher, a file written by hand), the API's host
    /// name is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Networking::is_default")]
    pub networking: Networking,
    #[serde(default)]
    #[serde(skip_serializing_if = "Logging::is_default")]
    pub logging: Logging,
    #[serde(default)]
    pub auto_join_invite: bool,
    /// Start without Ubisoft Connect: the add-on answers the game's startup itself instead of
    /// Ubisoft's DLL, which starts Ubisoft Connect (as under Wine, always). On by default from
    /// 0.5.0 on Windows too (the user, 2026-11-07: the same as Linux); Settings › Game turns it
    /// off, for Ubisoft's own overlay. Only `false` is written, so a copy that never chose is on.
    #[serde(default = "default_without_ubisoft_connect", skip_serializing_if = "is_true")]
    pub without_ubisoft_connect: bool,
    /// Witness reports (the 0.5.0 plan's F9): the add-on watches the other players' characters
    /// move and tells the server of speeds past what the game allows. On for every player
    /// (all are its testers, the user decided 2026-10-31); `WitnessReports = false` turns it off, but not on the community network ([`Config::witness_reports_on`]).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub witness_reports: bool,
    /// Match recordings (the 0.5.0 plan's replay research): the add-on records where every
    /// character is, faces and shoots in each match to the game folder's `replays` (the newest
    /// 20 kept; sent to the player's server too, `replay_upload`). On for every player, as witness reports;
    /// `ReplayRecording = false` turns it off (not on the community network).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub replay_recording: bool,
    /// Each finished recording (a minute or longer, two characters or more) goes to the
    /// player's server, which keeps it 30 days for its admins (the replay viewer). On with
    /// recordings; `ReplayUpload = false` keeps them on this PC (not on the community network).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub replay_upload: bool,
    /// Match traffic captures (the replay research, way 3): while a match is recorded, the
    /// game's Storm packets (sent and received, the relay's wrapping off) go to a `.fen` beside
    /// the recording, on this PC only (the newest 10). On for every player with recordings;
    /// `NetCapture = false` turns it off (not on the community network).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub net_capture: bool,
    /// Removes the engine's negative mouse acceleration (widens the per-frame look-delta clamp,
    /// see the hooks' `mouse_fix`). Off until the player chose: the launcher asks once, with it
    /// on as the recommendation (its `new_options`), and Settings › Game changes it. Nothing to
    /// do while Fusion Fix removes the acceleration itself ([`fusion_fix`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disable_mouse_accel: bool,
    /// Opt-in: remove the engine's automatic climb/vault ("Active Sprint"), so climbing over
    /// edges is only ever manual. Off by default. See `hooks::autoclimb`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disable_autoclimb: bool,
    /// Match 60 FPS steering for the local Sam or Spy while moving upright, crouching
    /// or sprinting. Keep the original SprintTurnFix key for existing settings.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sprint_turn_fix: bool,
    /// Opt-in: the Spies vs Mercs mercs' holographic sight draws the red dot's sight model and
    /// the red dot the holographic's (the holographic's own is blurry and close to the face).
    /// Off by default. See `hooks::game_data`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub holo_sight_fix: bool,
    /// Opt-in: a Spies vs Mercs spy drops their EMP (escape bomb) with one press of the whistle
    /// key, as well as the game's double tap. Off by default. See `hooks::game_data`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quick_drop_emp: bool,
    /// Opt-in: mouse turning the same at any frame rate above 60 fps (`hooks::mouse_turn_fix`,
    /// graduated from Beta in 0.5.10). Off until chosen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mouse_turn_per_second: bool,
    /// Opt-in: turn camera shakes (explosions, hits, sprinting) off (`hooks::camera`, graduated
    /// from Beta in 0.5.10). Off until chosen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_camera_shake: bool,
    /// Opt-in: widen the camera's field of view by 10 degrees (`hooks::camera`, graduated from
    /// Beta in 0.5.10). Off until chosen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wider_field_of_view: bool,
    /// Turns off the fixes for the game's own crashes and hangs (hooks' `scheme_pool_fix`, `particle_fix`, `storm_fix`,
    /// `voice_device_fix`, `tagging_device_fix`, `perception_fix`, `gear_list_fix`, `disruption_fix`, `umd_read_fix`, `load_order_fix`, `migration_fix`), which are on otherwise. Not shown in the launcher: for ruling them out when something goes wrong.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disable_crash_fixes: bool,
    /// Turns off only `umd_read_fix` (package reads off a UMD's recorded read sequence), for comparing with and without it.
    /// Not shown in the launcher.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disable_umd_read_fix: bool,
    /// Passes a player's chat in a match on to the other players (`hooks::chat_relay`): the game
    /// sends it only to the host, which shows it but passes it on to nobody, so only the host's
    /// game needs this. Team chat stays team chat. On by default; `ChatRelay = false` turns it off.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub chat_relay: bool,
    /// Whose lines of the game's in-match chat this game shows (0.5.6's TK2): everyone's (the
    /// game's own), the player's team's only, or nobody's. Blocked players' lines and those of
    /// players muted in the match are never shown. `InMatchChat = "Team"`.
    #[serde(default, skip_serializing_if = "InMatchChat::is_all")]
    pub in_match_chat: InMatchChat,
    /// Opt-in: start straight into an online lobby, `"svm"` (Spies vs Mercs) or `"coop"`
    /// (Co-op), skipping the boot videos and the title screen. Unset by default: the game starts
    /// as it always did. The launcher's Play button sets it on each start (its Play SvM / Play
    /// Coop). See `hooks::quickstart`.
    #[serde(default, deserialize_with = "quick_start_lobby", skip_serializing_if = "Option::is_none")]
    pub quick_start_lobby: Option<QuickStartLobby>,
    /// Test clients only (the gamebox's copies of the game; a DLL built with the hooks'
    /// `test-commands` feature, never a release's): after the quick start, the online
    /// menus' entries are logged, and a `gamebox-command` file beside the game's log
    /// (`select <id>`) selects that entry through the menu's own handler. Off for players.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test_commands: bool,
    /// Beta features, all off unless turned on; not written while they are.
    #[serde(default, skip_serializing_if = "Beta::is_off")]
    pub beta: Beta,
    /// Let the server join you to a match without your click (its `force_join`).
    /// Off: a server shouldn't be able to put you into a match by itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_force_join: bool,
    /// Lets players whose game data differs from this one's (a mod that changes the game's
    /// files, such as a loose PEC.ini) into a match this game hosts, past the game's "data
    /// version mismatch". Off by default: they get into the lobby but can't start the match
    /// with the others (the match's details don't read on a copy with other data). For
    /// experiments only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_data_mismatch: bool,
    /// Which Uplay event an accepted invitation raises. See [`InviteAcceptEvent`]; switching
    /// costs a game restart rather than a rebuild.
    #[serde(default)]
    pub invite_accept_event: InviteAcceptEvent,
    /// Where a friend's session is written into the Uplay friend structure. See
    /// [`SessionField`]; only needed while the right field is still being determined.
    #[serde(default)]
    pub session_field: SessionField,
    /// Whether a friend's session payload is passed on in `FriendDetails.unknown4`.
    ///
    /// Without it the other side gets past the lookup but opens a session of its own instead
    /// of joining. Switchable so that a counter-test does not need a rebuild.
    #[serde(default = "default_share_session_data")]
    pub share_session_data: bool,

    /// Where a friend's principal id is written into the Uplay friend structure. See
    /// [`PidField`].
    #[serde(default)]
    pub pid_field: PidField,

    /// Tells the game when the friend list changes (Uplay event 10000), so a friend made
    /// mid-session shows up in its menus without a restart. Off: the game reads the list
    /// once, at the online menu.
    #[serde(default = "default_push_friend_list")]
    pub push_friend_list: bool,

    /// Sends the server the game's warnings, errors and network events as they happen
    /// (private names, folders and addresses hidden first), so its admins can see why a
    /// join or a connection failed. The launcher asks once (on by default) and writes it;
    /// Settings › Feedback changes it.
    #[serde(default = "default_send_diagnostics")]
    pub send_diagnostics: bool,

    /// Writes what the game's data version is made of to `bl-dataversion.txt` (and, with
    /// `bl-dataversion.full` in the game's folder, every name to `bl-dataversion-full.txt`),
    /// to find out why two copies refuse each other's joins. Off: the files are deleted when
    /// the launcher opens the game and when the game starts. Advanced › Hooks in the launcher.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub log_data_version: bool,

    /// When chat messages pop up in the game (the overlay's toasts), per room: Settings ›
    /// Notifications in the launcher. Invitations and friend requests always do.
    #[serde(default, deserialize_with = "notifications", skip_serializing_if = "Notifications::is_default")]
    pub notifications: Notifications,

    /// Set when another tool manages this install (from the override file's
    /// `[Managed]`); never read from or written to `uplay.toml`.
    #[serde(skip)]
    pub managed: Option<Managed>,
}

const fn default_without_ubisoft_connect() -> bool {
    true
}

const fn default_share_session_data() -> bool {
    true
}

const fn default_push_friend_list() -> bool {
    true
}

/// Off until the player answered the launcher's question (on by default there): nothing is
/// sent from an install nobody asked.
/// The files the data version logging writes in the game's folder (`log_data_version`).
pub const DATA_VERSION_FILES: [&str; 2] = ["bl-dataversion.txt", "bl-dataversion-full.txt"];

/// Deletes the data version logging's files from `game_dir`, when they're there (with the
/// logging off: nothing needs them any more).
pub fn remove_data_version_files(game_dir: &Path) {
    for name in DATA_VERSION_FILES {
        let path = game_dir.join(name);
        if path.exists() {
            match fs::remove_file(&path) {
                Ok(()) => info!("Deleted {} (data version logging is off)", path.display()),
                Err(e) => tracing::warn!("Couldn't delete {}: {e}", path.display()),
            }
        }
    }
}

const fn default_send_diagnostics() -> bool {
    false
}

/// Which field of Uplay's friend structure carries a friend's Quazal principal id.
///
/// On the working matchmaking path the guest finds the host through
/// `SearchSessionsWithParticipants`, which takes participant ids. On the invitation path the
/// game never makes that call - the suspicion being that it has no pid to search with,
/// because the friend structure only ever held the ubi id as a string.
///
/// `Friend.unknown1` is taken by the session (see [`SessionField`]), so the remaining
/// candidates are the ones below.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum PidField {
    /// Fill nothing in.
    #[default]
    None,
    /// `Friend.unknown2`
    FriendUnknown2,
    /// `Friend.unknown3`
    FriendUnknown3,
    /// `FriendDetails.unknown3`
    DetailsUnknown3,
}

#[derive(Default, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct User {
    #[serde(default = "default_username")]
    pub username: String,
    /// The password in plain text. Empty when it's kept in
    /// `ProtectedPassword` instead.
    #[serde(default = "default_password")]
    pub password: String,
    /// The password, encrypted for this Windows user (DPAPI, hex). Written
    /// by the launcher on Windows; only this Windows account on this PC can
    /// read it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub protected_password: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cd_keys: Vec<String>,
    #[serde(default = "default_account_id")]
    pub account_id: String,
}

/// Never prints the password: configs end up in logs and error messages.
impl std::fmt::Debug for User {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hidden = |s: &str| if s.is_empty() { "" } else { "<hidden>" };
        f.debug_struct("User")
            .field("username", &self.username)
            .field("password", &hidden(&self.password))
            .field("protected_password", &hidden(&self.protected_password))
            .field("cd_keys", &self.cd_keys.len())
            .field("account_id", &self.account_id)
            .finish()
    }
}

/// The community network's servers (its matchmaking server and relays) are this
/// name or under it.
pub const COMMUNITY_DOMAIN: &str = "scbl.jdevwebb.net";

impl Config {
    /// Whether the game plays on the community network: its API server is [`COMMUNITY_DOMAIN`]
    /// or a name under it, over HTTPS (the network serves its API on nothing else).
    pub fn on_community_network(&self) -> bool {
        self.api_server.scheme() == "https"
            && self
                .api_server
                .host_str()
                .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
                .is_some_and(|h| h == COMMUNITY_DOMAIN || h.ends_with(&format!(".{COMMUNITY_DOMAIN}")))
    }

    /// The salt for this PC's hardware hashes on the game's server ([`hardware_salt`]).
    pub fn hardware_salt(&self) -> String {
        hardware_salt(self.server_id.as_deref(), &self.api_server)
    }
}

/// The salt for this PC's hardware hashes (the hwid crate) on the server whose API is
/// `api_server`: its host name (lower case, no port, no trailing dot), with the server's id from
/// its `/api/info` beside it when it gives one. The host is always in it: an id is the server's
/// own word, and a server could give another's (ids are public) to be sent that server's hashes;
/// the host it can't choose. The launcher and the game both use this, so they send the same
/// server the same hashes, and every other server unrelated ones: servers can't link a player
/// across them by their PC. An id that isn't one (empty, over 128 characters, spaces or control
/// characters) is taken as missing.
pub fn hardware_salt(server_id: Option<&str>, api_server: &Url) -> String {
    let host = api_server.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    match server_id
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_graphic()))
    {
        Some(id) => format!("id:{id}@{host}"),
        None => format!("host:{host}"),
    }
}

/// Whether calls to the API at `url` would cross the internet unencrypted: plain `http://` to a
/// host that isn't on this PC or the local network (an address that's loopback, private, shared
/// or link-local, or a name like `localhost`, a single label or one under `.local`, `.lan`,
/// `.home.arpa` or `.internal`). The password and the sign-in token go in the clear there. A LAN
/// server on plain HTTP is fine.
pub fn api_in_clear(url: &Url) -> bool {
    if url.scheme() != "http" {
        return false;
    }
    let local_ip = |ip: std::net::IpAddr| match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified() || (a == 100 && (64..128).contains(&b))
        }
        std::net::IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback() || v6.is_unspecified() || first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80
        }
    };
    match url.host() {
        Some(url::Host::Ipv4(ip)) => !local_ip(ip.into()),
        Some(url::Host::Ipv6(ip)) => !local_ip(ip.into()),
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            let local = name == "localhost" || !name.contains('.') || [".localhost", ".local", ".lan", ".home.arpa", ".internal"].iter().any(|end| name.ends_with(end));
            !local
        }
        None => false,
    }
}

impl Config {
    /// Fair play's watching and recording, on: always on the community network, where they're
    /// part of playing (the user, 2026-11-07: its `WitnessReports`, `ReplayRecording`,
    /// `ReplayUpload` and `NetCapture = false` are ignored there); elsewhere as set (a server of
    /// the player's own).
    pub fn witness_reports_on(&self) -> bool {
        self.witness_reports || self.on_community_network()
    }
    pub fn replay_recording_on(&self) -> bool {
        self.replay_recording || self.on_community_network()
    }
    pub fn replay_upload_on(&self) -> bool {
        self.replay_upload || self.on_community_network()
    }
    pub fn net_capture_on(&self) -> bool {
        self.net_capture || self.on_community_network()
    }
    /// Whether the graduated 0.5.10 game options are enabled (including legacy `[Beta]` keys).
    pub fn mouse_turn_per_second_on(&self) -> bool {
        self.mouse_turn_per_second || self.beta.mouse_turn_per_second
    }
    pub fn no_camera_shake_on(&self) -> bool {
        self.no_camera_shake || self.beta.no_camera_shake
    }
    pub fn wider_field_of_view_on(&self) -> bool {
        self.wider_field_of_view || self.beta.wider_field_of_view
    }
}

impl User {
    /// The password to sign in with: decrypted from `ProtectedPassword`, or
    /// `Password`. None when the protected one can't be read here (another
    /// PC or Windows account).
    pub fn secret(&self) -> Option<String> {
        if self.protected_password.is_empty() {
            Some(self.password.clone())
        } else {
            protect::unprotect(&self.protected_password)
        }
    }

    /// Stores `password`, encrypted where this system can (DPAPI on Windows,
    /// but not under Wine, whose prefixes don't share keys); in plain text
    /// otherwise.
    pub fn set_secret(&mut self, password: &str) {
        match protect::protect(password) {
            Some(blob) => {
                self.protected_password = blob;
                self.password = String::new();
            }
            None => {
                self.protected_password = String::new();
                self.password = password.to_string();
            }
        }
    }
}

/// Encrypting the saved password for the Windows user (DPAPI).
pub mod protect {
    /// `secret` encrypted and hex-encoded; None where DPAPI isn't usable.
    pub fn protect(secret: &str) -> Option<String> {
        #[cfg(target_os = "windows")]
        {
            if crate::running_under_wine() {
                return None;
            }
            imp::run(secret.as_bytes(), true).map(|b| hex(&b))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = secret;
            None
        }
    }

    /// Decrypts [`protect`]'s output; None if this user can't.
    pub fn unprotect(blob: &str) -> Option<String> {
        #[cfg(target_os = "windows")]
        {
            let bytes = unhex(blob)?;
            imp::run(&bytes, false).and_then(|b| String::from_utf8(b).ok())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = blob;
            None
        }
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fn unhex(text: &str) -> Option<Vec<u8>> {
        let text = text.trim();
        if text.len() % 2 != 0 {
            return None;
        }
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
    }

    #[cfg(target_os = "windows")]
    mod imp {
        use windows::Win32::Foundation::LocalFree;
        use windows::Win32::Foundation::HLOCAL;
        use windows::Win32::Security::Cryptography::CryptProtectData;
        use windows::Win32::Security::Cryptography::CryptUnprotectData;
        use windows::Win32::Security::Cryptography::CRYPTPROTECT_UI_FORBIDDEN;
        use windows::Win32::Security::Cryptography::CRYPT_INTEGER_BLOB;

        /// Encrypts (`protect`) or decrypts `data` for the current user.
        pub fn run(data: &[u8], protect: bool) -> Option<Vec<u8>> {
            let input = CRYPT_INTEGER_BLOB {
                cbData: u32::try_from(data.len()).ok()?,
                pbData: data.as_ptr().cast_mut(),
            };
            let mut output = CRYPT_INTEGER_BLOB::default();
            // SAFETY: the input blob points at `data`, which outlives the call; the output is
            // allocated by Windows and freed with LocalFree below.
            unsafe {
                let done = if protect {
                    CryptProtectData(&input, windows::core::PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
                } else {
                    CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
                };
                done.ok()?;
                let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
                let _ = LocalFree(HLOCAL(output.pbData.cast()));
                Some(bytes)
            }
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn hex_round_trips() {
            let bytes = [0u8, 1, 0xab, 0xff];
            assert_eq!(super::unhex(&super::hex(&bytes)).unwrap(), bytes);
            assert!(super::unhex("abc").is_none());
            assert!(super::unhex("zz").is_none());
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum SaveDir {
    InstallLocation,
    #[default]
    Roaming,
    Custom(String),
}

impl SaveDir {
    pub fn is_default(&self) -> bool {
        matches!(self, SaveDir::Roaming)
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "PascalCase")]
pub struct Save {
    #[serde(default)]
    #[serde(skip_serializing_if = "SaveDir::is_default")]
    pub save_dir: SaveDir,
}

impl Save {
    pub fn is_default(&self) -> bool {
        self.save_dir.is_default()
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct SaveGame {
    pub slot_id: usize,
    pub name: String,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Networking {
    pub ip_address: Option<std::net::Ipv4Addr>,
    pub adapter: Option<String>,
    /// Refuse to start unless `adapter` exists and has an address, instead of
    /// quietly advertising another network (the home LAN, Radmin, ...) to
    /// other players, which makes their joins fail.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_adapter: bool,
    /// Playing over the internet without a VPN; see [`NatMode`].
    #[serde(default, skip_serializing_if = "NatMode::is_default")]
    pub nat: NatMode,
    /// Ask the router (UPnP, then NAT-PMP) to forward the game's
    /// peer-to-peer port while the game runs.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub port_mapping: bool,
    /// The server's NAT helper port (UDP, 21128 unless the server changed it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nat_port: Option<u16>,
    /// The NAT helper and relay to use, when it isn't the game server's own (global
    /// matchmaking: one server for the whole network, a relay near each region's players; the
    /// launcher picks the nearest). None: the game server's (`config_server`), as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nat_host: Option<String>,
    /// The network's relays' address ranges ("IP:first-last"), from the matchmaking server: a
    /// game packet for an address in one goes through this game's own relay, which forwards it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<String>,
    /// The launcher's round trip to each of the network's relays at the last start ("id:ms"):
    /// the game's sign-in carries them, so the matchmaking server can tell how far apart two
    /// players are through the relays they share (G3), not only from where they are.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relay_pings: Vec<String>,
    /// Keep the game's connection to the servers on port 3074, as the game binds it. Off (the
    /// default), it's on a port the system picks: two PCs behind one router each on 3074 to the
    /// same server can have the second's packets dropped by the router ("the service is
    /// unavailable"; the gamebox and a Windows PC, 2026-11-07). For a router forwarded to 3074 by
    /// hand, or a firewall that only lets 3074 out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fixed_server_port: bool,
    /// `ip_address` was worked out at start (nothing pinned), not set by the player.
    #[serde(skip)]
    pub ip_address_automatic: bool,
    /// For this start, the game's UDP goes through the server's tunnel over HTTPS (0.5.2's T):
    /// the launcher found UDP blocked, or the player chose it. Written by the launcher at each
    /// start; none is the usual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<Tunnel>,
    /// For this start, on Automatic: the launcher knows this network can't be reached directly
    /// (0.5.2's J4: its check, or what the game found here before), and why. The game asks for
    /// the relay from its first probe, instead of finding out in its first seconds. Written by
    /// the launcher at each start; none is the usual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_relayed: Option<String>,
    /// For this start, the API is reached through this relay (0.5.5's SR): its Caddy passes the
    /// calls on to the server. Only the connection: the server's name (`api_server`) stays what
    /// the game signs in to and salts its hardware ids with. Written by the launcher at each
    /// start; none is the usual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_via: Option<String>,
}

/// What the game found about reaching this PC (0.5.2's J4), written by the add-on beside the
/// game's settings ([`REACH_FILE`]) once its registration with the relay settles; the launcher
/// keeps it for the network it was on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ReachFound {
    /// Unix seconds.
    pub at: i64,
    /// The public address the relay saw the game at.
    pub public: String,
    /// Reached through the relay (or directly).
    pub relayed: bool,
    /// Why, in a few words ("the router's forward lets nothing in", "strict NAT", ...).
    pub why: String,
}

/// [`ReachFound`]'s file, in the game's folder.
pub const REACH_FILE: &str = "5th-echelon-reach.json";

/// Where the tunnel goes, and the server's UDP services it carries (0.5.2's T).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Tunnel {
    /// The server's host name: the tunnel is `wss://<host>/tunnel`.
    pub host: String,
    /// The ports the game sends to on the server: the sign-in, the secure service, the helper.
    pub login: u16,
    pub secure: u16,
    pub helper: u16,
    /// Through this relay instead (0.5.5's SR): the tunnel is `wss://<via>/tunnel`, the sign-in
    /// and the secure service stay `host`'s (the relay passes them on), and the helper is the
    /// relay's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

/// What the game found about its connection to the server (0.5.5's SR), written by the add-on
/// beside the game's settings ([`VIA_RELAY_FILE`]) when its calls to the server kept failing: the
/// launcher signs in through the nearest relay on this network from the next start.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ViaRelayFound {
    /// Unix seconds.
    pub at: i64,
    /// What happened, in a few words.
    pub why: String,
    /// Which of the game's calls lost their answers, each with how many: "api" (the API, gRPC),
    /// "http" (the server's HTTP: its /api/info, news), "quazal" (the server's reliable sign-in
    /// replies). Empty from add-ons before it was kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    /// The network the game found it on, by every name it has (`portmap::network_ids`: "mac …"
    /// when the gateway's hardware address was known, then "gw …"), so the launcher credits that
    /// network even when the PC moved before it read this, and even when one of the two couldn't
    /// look the hardware address up (0.5.9's F4). Empty from add-ons before it was kept, or when
    /// the add-on couldn't name the network: the launcher then takes it for the network it reads
    /// it on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<String>,
}

/// [`ViaRelayFound`]'s file, in the game's folder.
pub const VIA_RELAY_FILE: &str = "5th-echelon-via-relay.json";

const fn default_true() -> bool {
    true
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_true(b: &bool) -> bool {
    *b
}

impl Default for Networking {
    fn default() -> Self {
        Self {
            ip_address: None,
            adapter: None,
            require_adapter: false,
            nat: NatMode::default(),
            port_mapping: true,
            nat_port: None,
            nat_host: None,
            relays: Vec::new(),
            relay_pings: Vec::new(),
            fixed_server_port: false,
            ip_address_automatic: false,
            tunnel: None,
            start_relayed: None,
            api_via: None,
        }
    }
}

impl Networking {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// How the game gets through the players' routers (NAT) to reach the others.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum NatMode {
    /// Ask the server's NAT helper for this PC's public address and advertise
    /// it, so players can connect directly; go through the server's relay
    /// when the router can't be punched through.
    #[default]
    Auto,
    /// Always go through the server's relay. For routers direct connections
    /// don't work with; adds a little latency.
    Relay,
    /// Advertise the local address only (the game's own behaviour): for LAN
    /// and VPN play.
    Off,
}

impl NatMode {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Does the Windows adapter `friendly_name` match the configured `wanted`?
///
/// Case-insensitive, and tolerant of the "<name> - <ip>" form that upstream's
/// launcher saved from its adapter picker, which never matched any adapter
/// (so the pin silently did nothing).
pub fn adapter_name_matches(friendly_name: &str, wanted: &str) -> bool {
    let wanted = match wanted.rsplit_once(" - ") {
        Some((name, ip)) if ip.trim().parse::<std::net::IpAddr>().is_ok() => name,
        _ => wanted,
    };
    friendly_name.trim().eq_ignore_ascii_case(wanted.trim())
}

/// Settings managed by another tool (an installer, a VPN client, a
/// community's own app), read from `uplay.override.toml` next to
/// `uplay.toml`. They take precedence over `uplay.toml`, which the launcher
/// rewrites whenever it launches the game; the launcher never touches this
/// file.
///
/// With this file present the game also starts without the launcher ever
/// having run (see `_get_or_load`), so a tool can install and set up the
/// game on its own.
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Overrides {
    pub config_server: Option<String>,
    pub api_server: Option<url::Url>,
    /// The server's id (`/api/info`), for the hardware hashes' salt ([`hardware_salt`]). An
    /// override of the API server to another host without it salts by that host's name.
    pub server_id: Option<String>,
    pub user: Option<User>,
    pub networking: Option<Networking>,
    pub managed: Option<Managed>,
}

/// The tool that manages this install. The launcher shows its settings as
/// read-only and leaves updates to that tool; the overlay points players to
/// it when something needs fixing.
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Managed {
    /// The tool's name, e.g. "Community Hub".
    pub by: String,
    /// What to tell players when the server can't be reached or the account
    /// is refused, e.g. "Open Community Hub and check the server is online."
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help_text: Option<String>,
}

impl Overrides {
    /// Applies the overrides to `cfg`.
    pub fn apply(self, cfg: &mut Config) {
        if let Some(server) = self.config_server {
            cfg.config_server = Some(server);
        }
        if let Some(api) = self.api_server {
            // uplay.toml's server id is another server's when the host changes.
            if api.host_str() != cfg.api_server.host_str() {
                cfg.server_id = None;
            }
            cfg.api_server = api;
        }
        if let Some(id) = self.server_id {
            cfg.server_id = Some(id);
        }
        if let Some(user) = self.user {
            // Keep CD keys from uplay.toml unless the overrides set their own.
            let cd_keys = if user.cd_keys.is_empty() {
                std::mem::take(&mut cfg.user.cd_keys)
            } else {
                user.cd_keys.clone()
            };
            cfg.user = User { cd_keys, ..user };
        }
        if let Some(networking) = self.networking {
            cfg.networking = networking;
        }
        if let Some(managed) = self.managed {
            cfg.managed = Some(managed);
        }
    }
}

/// File name of the overrides, next to `uplay.toml`.
pub const OVERRIDES_FILE: &str = "uplay.override.toml";

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, PartialOrd, Eq, Ord, Copy)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LogLevel {
    Trace,
    Debug,
    #[default]
    Info,
    Warning,
    Error,
}

impl AsRef<str> for LogLevel {
    fn as_ref(&self) -> &str {
        match self {
            LogLevel::Trace => "Trace",
            LogLevel::Debug => "Debug",
            LogLevel::Info => "Info",
            LogLevel::Warning => "Warning",
            LogLevel::Error => "Error",
        }
    }
}

/// When a chat message pops up in the game.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum ChatToasts {
    Never,
    /// Only messages that name the player (@name).
    OnlyMentions,
    /// Not while they're in a match (mentions still do).
    OutsideMatches,
    Always,
}

impl ChatToasts {
    pub const ALL: [Self; 4] = [Self::Never, Self::OnlyMentions, Self::OutsideMatches, Self::Always];

    pub fn label(self) -> &'static str {
        match self {
            Self::Never => "Never",
            Self::OnlyMentions => "Only when they name me",
            Self::OutsideMatches => "Outside matches",
            Self::Always => "Always",
        }
    }

    /// Whether a message pops up: one naming the player or not, while in a match or not.
    pub fn shows(self, mentions_me: bool, in_match: bool) -> bool {
        match self {
            Self::Never => false,
            Self::OnlyMentions => mentions_me,
            Self::OutsideMatches => mentions_me || !in_match,
            Self::Always => true,
        }
    }
}

/// Chat's toasts in the game, per room.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Notifications {
    #[serde(default = "outside_matches")]
    pub global: ChatToasts,
    #[serde(default = "always")]
    pub lobby: ChatToasts,
    #[serde(default = "always")]
    pub direct: ChatToasts,
}

const fn outside_matches() -> ChatToasts {
    ChatToasts::OutsideMatches
}

const fn always() -> ChatToasts {
    ChatToasts::Always
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            global: outside_matches(),
            lobby: always(),
            direct: always(),
        }
    }
}

impl Notifications {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// [`Config::notifications`] as written; a room set to something this build doesn't know (a
/// newer launcher's choice, a typo) keeps its default, and said so in the log: the rest of
/// `uplay.toml` mustn't fail over it, as the game would start without the add-on.
fn notifications<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Notifications, D::Error> {
    let value = Option::<toml::Value>::deserialize(d)?;
    let mut n = Notifications::default();
    let Some(table) = value.as_ref().and_then(toml::Value::as_table) else {
        if let Some(value) = value {
            tracing::warn!("Notifications = {value} isn't a table: the defaults apply");
        }
        return Ok(n);
    };
    for (room, slot) in [("Global", &mut n.global), ("Lobby", &mut n.lobby), ("Direct", &mut n.direct)] {
        let Some(v) = table.get(room) else { continue };
        match v.clone().try_into::<ChatToasts>() {
            Ok(t) => *slot = t,
            Err(_) => tracing::warn!("Notifications.{room} = {v} isn't one this build knows: {:?} instead", *slot),
        }
    }
    Ok(n)
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Logging {
    #[serde(default)]
    pub level: LogLevel,
}

impl Logging {
    pub fn is_default(&self) -> bool {
        matches!(self.level, LogLevel::Info)
    }
}

const DEFAULT_CONFIG: &str = r#"
# Where to find the config server
ConfigServer = "127.0.0.1"
# Where to find the api server (typically the same as the config server)
ApiServer = "http://127.0.0.1:50051"
# Automatically join invites without user intervention
AutoJoinInvite = false
# Which Uplay event an accepted invitation raises: "Friends" or "Party".
# It decides which join route the game takes - see InviteAcceptEvent.
InviteAcceptEvent = "Friends"

[User]
# Username for the community server
Username = "sam_the_fisher"
# Password for the community server
Password = "password1234"

[Save]
SaveDir = "Roaming"
"#;

pub fn get() -> Option<&'static Config> {
    CONFIG.get()
}

#[cfg(target_os = "windows")]
fn get_adapter_infos<T>(f: impl Fn(*mut windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_INFO) -> anyhow::Result<T>) -> anyhow::Result<T> {
    #![allow(clippy::cast_possible_truncation, clippy::crosspointer_transmute)]

    use anyhow::bail;
    use windows::core::PWSTR;
    use windows::Win32::Foundation::LocalFree;
    use windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Foundation::HLOCAL;
    use windows::Win32::Foundation::WIN32_ERROR;
    use windows::Win32::NetworkManagement::IpHelper::GetAdaptersInfo;
    use windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_INFO;
    use windows::Win32::System::Diagnostics::Debug::FormatMessageW;
    use windows::Win32::System::Diagnostics::Debug::FORMAT_MESSAGE_ALLOCATE_BUFFER;

    let mut adapterinfo = vec![0u8; std::mem::size_of::<IP_ADAPTER_INFO>()];
    let mut size = adapterinfo.len() as u32;
    let mut res = WIN32_ERROR(unsafe { GetAdaptersInfo(Some(adapterinfo.as_mut_ptr().cast()), &mut size) });
    if res == ERROR_BUFFER_OVERFLOW {
        adapterinfo.resize(size as usize, 0);
        res = WIN32_ERROR(unsafe { GetAdaptersInfo(Some(adapterinfo.as_mut_ptr().cast()), &mut size) });
    }
    match res {
        ERROR_BUFFER_OVERFLOW => {
            bail!("Couldn't allocate enough memory for network adapters");
        }
        ERROR_SUCCESS => f(adapterinfo.as_mut_ptr().cast()),
        _ => unsafe {
            let mut buffer_ptr: PWSTR = PWSTR::null();
            let ptr_ptr: *mut PWSTR = &mut buffer_ptr;
            let chars = FormatMessageW(FORMAT_MESSAGE_ALLOCATE_BUFFER, None, res.0, 0, std::mem::transmute::<*mut PWSTR, PWSTR>(ptr_ptr), 256, None);
            let msg = if chars > 0 {
                String::from_utf16(std::slice::from_raw_parts(buffer_ptr.0, chars as _))?
            } else {
                String::from("unknown")
            };
            LocalFree(std::mem::transmute::<PWSTR, HLOCAL>(buffer_ptr))?;
            bail!("Couldn't enumerate adapters: {}", msg);
        },
    }
}

#[cfg(target_os = "windows")]
fn get_adapter_addresses<T>(f: impl Fn(*mut windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_ADDRESSES_LH) -> anyhow::Result<T>) -> anyhow::Result<T> {
    #![allow(clippy::cast_possible_truncation, clippy::crosspointer_transmute, clippy::cast_lossless)]

    use anyhow::bail;
    use windows::core::PWSTR;
    use windows::Win32::Foundation::LocalFree;
    use windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Foundation::HLOCAL;
    use windows::Win32::Foundation::WIN32_ERROR;
    use windows::Win32::NetworkManagement::IpHelper::GetAdaptersAddresses;
    use windows::Win32::NetworkManagement::IpHelper::GAA_FLAG_SKIP_ANYCAST;
    use windows::Win32::NetworkManagement::IpHelper::GAA_FLAG_SKIP_DNS_SERVER;
    use windows::Win32::NetworkManagement::IpHelper::GAA_FLAG_SKIP_MULTICAST;
    use windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_ADDRESSES_LH;
    use windows::Win32::Networking::WinSock::AF_INET;
    use windows::Win32::System::Diagnostics::Debug::FormatMessageW;
    use windows::Win32::System::Diagnostics::Debug::FORMAT_MESSAGE_ALLOCATE_BUFFER;

    let mut adapter_addresses = vec![0u8; std::mem::size_of::<IP_ADAPTER_ADDRESSES_LH>()];
    let mut size = adapter_addresses.len() as u32;
    let mut res = WIN32_ERROR(unsafe {
        GetAdaptersAddresses(
            AF_INET.0 as u32,
            GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
            None,
            Some(adapter_addresses.as_mut_ptr().cast()),
            &mut size,
        )
    });
    if res == ERROR_BUFFER_OVERFLOW {
        adapter_addresses.resize(size as usize, 0);
        res = WIN32_ERROR(unsafe {
            GetAdaptersAddresses(
                AF_INET.0 as u32,
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                None,
                Some(adapter_addresses.as_mut_ptr().cast()),
                &mut size,
            )
        });
    }
    match res {
        ERROR_BUFFER_OVERFLOW => {
            bail!("Couldn't allocate enough memory for network adapters");
        }
        ERROR_SUCCESS => f(adapter_addresses.as_mut_ptr().cast()),
        _ => unsafe {
            let mut buffer_ptr: PWSTR = PWSTR::null();
            let ptr_ptr: *mut PWSTR = &mut buffer_ptr;
            let chars = FormatMessageW(FORMAT_MESSAGE_ALLOCATE_BUFFER, None, res.0, 0, std::mem::transmute::<*mut PWSTR, PWSTR>(ptr_ptr), 256, None);
            let msg = if chars > 0 {
                String::from_utf16(std::slice::from_raw_parts(buffer_ptr.0, chars as _))?
            } else {
                String::from("unknown")
            };
            LocalFree(std::mem::transmute::<PWSTR, HLOCAL>(buffer_ptr))?;
            bail!("Couldn't enumerate adapters: {}", msg);
        },
    }
}

#[cfg(target_os = "windows")]
fn find_ipaddress_for_adapter(target_adapter: &str) -> anyhow::Result<Option<std::net::Ipv4Addr>> {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;

    use tracing::debug;
    use tracing::warn;
    use windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_ADDRESSES_LH;
    use windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_INFO;
    use windows::Win32::Networking::WinSock::AF_INET;
    use windows::Win32::Networking::WinSock::SOCKADDR_IN;

    if cfg!(feature = "GetAdapterInfos") {
        get_adapter_infos(|adapterinfo| {
            let mut result = None;
            let mut next_adapter: *mut IP_ADAPTER_INFO = adapterinfo;
            while let Some(current_adapter) = unsafe { next_adapter.as_ref() } {
                let adapter_name = CStr::from_bytes_until_nul(&current_adapter.Description)?;
                debug!("{adapter_name:?} == {target_adapter:?}");
                if adapter_name_matches(adapter_name.to_str()?, target_adapter) {
                    result = Some(CStr::from_bytes_until_nul(&current_adapter.IpAddressList.IpAddress.String)?.to_str()?.parse()?);
                    break;
                }
                next_adapter = current_adapter.Next;
            }
            if result.is_none() {
                warn!("No adapter {target_adapter:?} found");
            }
            Ok(result)
        })
    } else {
        get_adapter_addresses(|adapter_addresses| {
            let mut result = None;
            let mut next_adapter: *mut IP_ADAPTER_ADDRESSES_LH = adapter_addresses;
            while let Some(current_adapter) = unsafe { next_adapter.as_ref() } {
                let adapter_name = unsafe { current_adapter.FriendlyName.to_string()? };
                debug!("{adapter_name:?} == {target_adapter:?}");
                if adapter_name_matches(&adapter_name, target_adapter) {
                    if let Some(ip) = unsafe { current_adapter.FirstUnicastAddress.as_ref() } {
                        #[allow(clippy::cast_ptr_alignment)]
                        let sockaddr = unsafe { ip.Address.lpSockaddr.cast::<SOCKADDR_IN>().as_ref().unwrap() };
                        if sockaddr.sin_family == AF_INET {
                            result = Some(Ipv4Addr::new(
                                unsafe { sockaddr.sin_addr.S_un.S_un_b.s_b1 },
                                unsafe { sockaddr.sin_addr.S_un.S_un_b.s_b2 },
                                unsafe { sockaddr.sin_addr.S_un.S_un_b.s_b3 },
                                unsafe { sockaddr.sin_addr.S_un.S_un_b.s_b4 },
                            ));
                            break;
                        }
                        warn!("Can't handle family {:?}", sockaddr.sin_family);
                    }
                }
                next_adapter = current_adapter.Next;
            }
            if result.is_none() {
                warn!("No adapter {target_adapter:?} found");
            }
            Ok(result)
        })
    }
}

/// This PC's address on the way to `server` (a host name or address): the one the
/// system would send from. `None` for a server on this PC, or one that can't be found.
/// Nothing is sent: connecting a UDP socket only picks the route.
pub fn route_ip_towards(server: &str) -> Option<std::net::Ipv4Addr> {
    use std::net::Ipv4Addr;
    use std::net::ToSocketAddrs;
    let target = (server.trim(), 21126).to_socket_addrs().ok()?.find(std::net::SocketAddr::is_ipv4)?;
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(target).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// Whether the game runs under Wine or Proton (ntdll exports
/// `wine_get_version` there, never on Windows).
pub fn running_under_wine() -> bool {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows::core::s;
        use windows::Win32::System::LibraryLoader::GetModuleHandleA;
        use windows::Win32::System::LibraryLoader::GetProcAddress;
        GetModuleHandleA(s!("ntdll.dll")).is_ok_and(|ntdll| GetProcAddress(ntdll, s!("wine_get_version")).is_some())
    }
    #[cfg(not(target_os = "windows"))]
    false
}

pub fn get_or_load(path: impl AsRef<Path>) -> anyhow::Result<&'static Config> {
    _get_or_load(path.as_ref())
}

#[instrument]
fn _get_or_load(path: &Path) -> anyhow::Result<&'static Config> {
    if let Some(cfg) = get() {
        return Ok(cfg);
    }
    let overrides_path = path.with_file_name(OVERRIDES_FILE);
    let overrides: Option<Overrides> = match fs::read_to_string(&overrides_path) {
        Ok(content) => Some(toml::from_str(content.trim_start_matches('\u{feff}')).map_err(|e| anyhow::anyhow!("{}: {e}", overrides_path.display()))?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        // Set up by another tool; the launcher never ran.
        Err(ref err) if err.kind() == std::io::ErrorKind::NotFound && overrides.is_some() => DEFAULT_CONFIG.to_string(),
        #[cfg(target_os = "windows")]
        Err(ref err) if err.kind() == std::io::ErrorKind::NotFound && msgbox::show_msgbox_ok_cancel("Configuration not found, generate and exit?", "Configuration not found") => {
            fs::write(path, DEFAULT_CONFIG)?;
            msgbox::show_msgbox(&format!("Config file placed at {}", path.to_str().unwrap()), "Done");
            std::process::exit(0);
        }
        Err(err) => return Err(err.into()),
    };
    // A byte-order mark (an editor's) is no reason to fail.
    let mut cfg: Config = toml::from_str(content.trim_start_matches('\u{feff}'))?;
    if let Some(overrides) = overrides {
        info!("Applying {}", overrides_path.display());
        overrides.apply(&mut cfg);
    }
    if cfg.user.cd_keys.is_empty() {
        // Without a CD key, startup goes to Ubisoft's own DLL, which starts
        // Ubisoft Connect. Under Wine/Proton there usually is none, and the
        // game hangs waiting for it; run without it there.
        if running_under_wine() {
            info!("Wine detected: running without Ubisoft Connect");
        } else if cfg.without_ubisoft_connect {
            info!("Running without Ubisoft Connect (the launcher's setting)");
        } else {
            info!("Passing startup to original dll");
            cfg.forward_calls.push("UPLAY_Startup".into());
            cfg.forward_calls.push("UPLAY_Quit".into());
        }
        //        cfg.forward_calls.push("UPLAY_USER_GetCdKeys".into());
        cfg.user.cd_keys.push("ABCD-EFGH-IJKL-MNOP".into());
    }

    // A pinned adapter wins over a stored IpAddress, which goes stale (upstream
    // preferred the IP and never looked at the adapter when one was set). The
    // IP stays the fallback when the adapter isn't there.
    #[cfg(target_os = "windows")]
    if let Some(target_adapter) = cfg.networking.adapter.clone() {
        info!("Getting IP address of adapter {target_adapter:?}");
        match find_ipaddress_for_adapter(&target_adapter) {
            Ok(Some(ip)) => {
                if cfg.networking.ip_address.is_some_and(|stored| stored != ip) {
                    tracing::warn!("IpAddress {:?} is stale; using {ip} from adapter {target_adapter:?}", cfg.networking.ip_address);
                }
                cfg.networking.ip_address = Some(ip);
            }
            Ok(None) if cfg.networking.require_adapter => {
                anyhow::bail!("The network adapter \"{target_adapter}\" isn't connected. Connect it (e.g. turn your VPN on) and start the game again.");
            }
            Ok(None) => tracing::warn!("Adapter {target_adapter:?} not found; other players may not be able to join you"),
            Err(e) if cfg.networking.require_adapter => anyhow::bail!("Couldn't check network adapter \"{target_adapter}\": {e}"),
            Err(e) => tracing::warn!("Couldn't check adapter {target_adapter:?}: {e}"),
        }
    }

    // Nothing pinned: the address this PC reaches the server from, worked out at every
    // start. A laptop moving from Wi-Fi to Ethernet doesn't matter, and the game can't pick
    // a VPN's adapter (Radmin) nobody else can reach it on.
    #[cfg(target_os = "windows")]
    if cfg.networking.adapter.is_none() && cfg.networking.ip_address.is_none() {
        match cfg.config_server.as_deref().and_then(route_ip_towards) {
            Some(ip) => {
                info!("Playing over {ip}, the address that reaches the server");
                cfg.networking.ip_address = Some(ip);
                cfg.networking.ip_address_automatic = true;
            }
            None => tracing::warn!("Couldn't tell which address reaches the server; the game picks its own"),
        }
    }

    if let Some(ip) = &cfg.networking.ip_address {
        info!("Enforcing {ip} for networking");
    }

    // if let Some(ref api_server) = cfg.api_server {
    crate::URL.set(cfg.api_server.clone()).map_err(|cfg| anyhow::anyhow!("Couldn't store api url {:?}", cfg))?;
    // }
    CONFIG.set(cfg).map_err(|cfg| anyhow::anyhow!("Couldn't store config {:?}", cfg))?;

    get().ok_or_else(|| anyhow::anyhow!("Config not loaded"))
}

pub fn get_config_path(path: impl AsRef<Path>) -> PathBuf {
    path.as_ref().join("uplay.toml")
}

pub fn default() -> Config {
    toml::from_str(DEFAULT_CONFIG).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_via_relay_finding_names_its_network_when_it_can() {
        // From an add-on before 0.5.9's F4: no network, still read.
        let old: ViaRelayFound = serde_json::from_str(r#"{"at":1700000000,"why":"4 calls lost","failed":["api 4"]}"#).unwrap();
        assert!(old.networks.is_empty());
        let mut found = ViaRelayFound {
            networks: vec!["mac 00:11:22:33:44:55".into(), "gw 192.168.1.1".into()],
            ..old
        };
        let text = serde_json::to_string(&found).unwrap();
        assert!(text.contains(r#""networks":["mac 00:11:22:33:44:55","gw 192.168.1.1"]"#), "{text}");
        assert_eq!(serde_json::from_str::<ViaRelayFound>(&text).unwrap(), found);
        found.networks.clear();
        assert!(!serde_json::to_string(&found).unwrap().contains("network"), "nothing written without one");
    }

    #[test]
    fn the_overlay_key_is_f5_unless_chosen() {
        assert_eq!(overlay_key_code("F5"), 0x74);
        assert_eq!(overlay_key_code("insert"), 0x2D);
        assert_eq!(overlay_key_code("nonsense"), 0x74, "an unknown name opens with F5");
        assert_eq!(overlay_key_hint("F6"), "F6 (Fn+F6 on most laptops)");
        assert_eq!(overlay_key_hint("Insert"), "Insert");
        let mut cfg = super::default();
        assert_eq!(cfg.overlay_key, "F5");
        assert!(!toml::to_string(&cfg).unwrap().contains("OverlayKey"), "the default isn't written");
        cfg.overlay_key = "F8".into();
        let back: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.overlay_key, "F8");
    }

    #[test]
    fn the_bug_key_is_f9_unless_chosen_and_never_the_overlays() {
        let mut cfg = super::default();
        assert_eq!(cfg.bug_key, "F9");
        assert!(!toml::to_string(&cfg).unwrap().contains("BugKey"), "the default isn't written");
        assert_eq!(bug_key_code(&cfg.bug_key, &cfg.overlay_key), Some(0x78));
        assert_eq!(bug_key_code("nonsense", "F5"), Some(0x78), "an unknown name is F9");
        assert_eq!(bug_key_code("Home", "F5"), Some(0x24));
        assert_eq!(bug_key_code("F9", "F9"), None, "the overlay's key opens the panel");
        cfg.bug_key = "F7".into();
        let back: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.bug_key, "F7");
    }

    #[test]
    fn the_hardware_salt_is_the_servers_id_else_its_host() {
        let mut cfg = super::default();
        cfg.api_server = "https://Play.Example.NET.:8443/api".parse().unwrap();
        assert_eq!(cfg.server_id, None, "none unless the launcher wrote one");
        assert_eq!(cfg.hardware_salt(), "host:play.example.net");
        assert!(!toml::to_string(&cfg).unwrap().contains("ServerId"), "nothing written without one");
        cfg.server_id = Some("6jjuqf7i6cbxxcss".into());
        let text = toml::to_string(&cfg).unwrap();
        assert!(text.contains("ServerId = \"6jjuqf7i6cbxxcss\""), "{text}");
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.server_id.as_deref(), Some("6jjuqf7i6cbxxcss"));
        assert_eq!(back.hardware_salt(), "id:6jjuqf7i6cbxxcss@play.example.net");
        // The host is always in it: a server elsewhere giving this one's id (ids are public)
        // isn't sent its hashes.
        let other: Url = "http://10.8.0.10:50051".parse().unwrap();
        assert_eq!(hardware_salt(Some("6jjuqf7i6cbxxcss"), &other), "id:6jjuqf7i6cbxxcss@10.8.0.10");
        assert_ne!(hardware_salt(Some("6jjuqf7i6cbxxcss"), &other), back.hardware_salt());
        assert_eq!(hardware_salt(None, &other), "host:10.8.0.10");
        for bad in ["", "  ", "has space", "tab\there", &"x".repeat(129)] {
            assert_eq!(hardware_salt(Some(bad), &other), "host:10.8.0.10", "{bad:?}");
        }
    }

    #[test]
    fn overrides_to_another_server_drop_its_id() {
        let mut cfg = super::default();
        cfg.api_server = "https://a.example.net".parse().unwrap();
        cfg.server_id = Some("aaaa".into());
        Overrides {
            api_server: Some("https://a.example.net:8443".parse().unwrap()),
            ..Default::default()
        }
        .apply(&mut cfg);
        assert_eq!(cfg.server_id.as_deref(), Some("aaaa"), "the same host keeps it");
        Overrides {
            api_server: Some("https://b.example.net".parse().unwrap()),
            ..Default::default()
        }
        .apply(&mut cfg);
        assert_eq!(cfg.hardware_salt(), "host:b.example.net");
        Overrides {
            server_id: Some("bbbb".into()),
            ..Default::default()
        }
        .apply(&mut cfg);
        assert_eq!(cfg.hardware_salt(), "id:bbbb@b.example.net");
    }

    #[test]
    fn the_server_port_is_the_systems_unless_kept() {
        let mut cfg = super::default();
        assert!(!cfg.networking.fixed_server_port, "off by default");
        assert!(!toml::to_string(&cfg).unwrap().contains("FixedServerPort"), "the default isn't written");
        cfg.networking.fixed_server_port = true;
        let text = toml::to_string(&cfg).unwrap();
        assert!(text.contains("FixedServerPort = true"), "{text}");
        let back: Config = toml::from_str(&text).unwrap();
        assert!(back.networking.fixed_server_port);
    }

    #[test]
    fn the_game_starts_without_ubisoft_connect_unless_turned_off() {
        let mut cfg = super::default();
        assert!(cfg.without_ubisoft_connect, "on by default (as under Wine)");
        assert!(!toml::to_string(&cfg).unwrap().contains("WithoutUbisoftConnect"), "the default isn't written");
        cfg.without_ubisoft_connect = false;
        let text = toml::to_string(&cfg).unwrap();
        assert!(text.contains("WithoutUbisoftConnect = false"), "{text}");
        let back: Config = toml::from_str(&text).unwrap();
        assert!(!back.without_ubisoft_connect, "turned off stays off");
        let older: Config = toml::from_str(&text.replace("WithoutUbisoftConnect = false", "WithoutUbisoftConnect = true")).unwrap();
        assert!(older.without_ubisoft_connect, "an older launcher's 'on' still reads");
    }

    #[test]
    fn fair_play_cant_be_turned_off_on_the_community_network() {
        let mut cfg = super::default();
        cfg.witness_reports = false;
        cfg.replay_recording = false;
        cfg.replay_upload = false;
        cfg.net_capture = false;
        cfg.api_server = "https://test.scbl.jdevwebb.net/".parse().unwrap();
        assert!(cfg.on_community_network());
        assert!(cfg.witness_reports_on() && cfg.replay_recording_on() && cfg.replay_upload_on() && cfg.net_capture_on());
        cfg.api_server = "https://scbl.jdevwebb.net".parse().unwrap();
        assert!(cfg.on_community_network());
        cfg.api_server = "https://play.mygroup.org/".parse().unwrap();
        assert!(!cfg.on_community_network(), "a server of the player's own");
        assert!(!cfg.witness_reports_on() && !cfg.replay_recording_on() && !cfg.replay_upload_on() && !cfg.net_capture_on());
        cfg.api_server = "https://notscbl.jdevwebb.net.evil.example/".parse().unwrap();
        assert!(!cfg.on_community_network(), "only the name or under it");
        cfg.api_server = "http://scbl.jdevwebb.net".parse().unwrap();
        assert!(!cfg.on_community_network(), "only over HTTPS");
    }

    #[test]
    fn the_api_in_the_clear_is_plain_http_past_the_local_network() {
        let clear = |url: &str| super::api_in_clear(&url.parse().unwrap());
        assert!(clear("http://play.mygroup.org:50051/"));
        assert!(clear("http://203.0.113.5:50051"));
        assert!(clear("http://[2001:db8::1]:50051"));
        assert!(!clear("https://play.mygroup.org/"));
        for local in [
            "http://127.0.0.1:50051",
            "http://192.168.1.20:50051",
            "http://10.0.0.2",
            "http://172.16.4.4",
            "http://100.100.1.1",
            "http://169.254.3.3",
            "http://[::1]:50051",
            "http://[fd00::5]",
            "http://localhost:50051",
            "http://gamebox:50051",
            "http://server.lan",
            "http://pc.local.",
            "http://nas.home.arpa",
        ] {
            assert!(!clear(local), "{local}");
        }
    }

    #[test]
    fn the_overlay_is_dark_unless_the_launcher_is_light() {
        let mut cfg = super::default();
        assert_eq!(cfg.overlay_theme, OverlayTheme::Dark);
        assert!(!toml::to_string(&cfg).unwrap().contains("OverlayTheme"), "the default isn't written");
        cfg.overlay_theme = OverlayTheme::Light;
        let text = toml::to_string(&cfg).unwrap();
        assert!(text.contains("OverlayTheme = \"Light\""), "{text}");
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.overlay_theme, OverlayTheme::Light);
        let newer: Config = toml::from_str(&text.replace("\"Light\"", "\"Sepia\"")).unwrap();
        assert_eq!(newer.overlay_theme, OverlayTheme::Dark, "a look this release doesn't know is dark");
    }

    #[test]
    fn beta_features_are_off_and_unwritten_unless_turned_on() {
        let mut cfg = super::default();
        assert!(cfg.beta.is_off());
        assert!(!cfg.mouse_turn_per_second_on() && !cfg.no_camera_shake_on() && !cfg.wider_field_of_view_on());
        let base = toml::to_string(&cfg).unwrap();
        assert!(!base.contains("Beta"), "nothing written while off");

        cfg.mouse_turn_per_second = true;
        cfg.no_camera_shake = true;
        cfg.wider_field_of_view = true;
        let written = toml::to_string(&cfg).unwrap();
        assert!(
            written.contains("MouseTurnPerSecond = true") && written.contains("NoCameraShake = true") && written.contains("WiderFieldOfView = true"),
            "{written}"
        );
        let back: Config = toml::from_str(&written).unwrap();
        assert!(back.mouse_turn_per_second_on() && back.no_camera_shake_on() && back.wider_field_of_view_on());
        assert!(back.beta.is_off());

        // Legacy `[Beta]` keys still enable the graduated options on read, and drop `[Beta]` on save.
        let legacy = format!("{base}\n[Beta]\nMouseTurnPerSecond = true\nNoCameraShake = true\nWiderFieldOfView = true\n");
        let back: Config = toml::from_str(&legacy).unwrap();
        assert!(back.mouse_turn_per_second_on() && back.no_camera_shake_on() && back.wider_field_of_view_on());
        assert!(back.beta.is_off());
        assert!(!toml::to_string(&back).unwrap().contains("[Beta]"));
    }

    /// Host migration is part of every game, not a setting (the user, 2026-11-06): the keys that
    /// once turned it on (`[Beta] HostMigration`, 0.5.0's test builds) or off
    /// (`DisableHostMigration`) still read, change nothing, and are gone once the file is saved.
    #[test]
    fn old_host_migration_keys_read_and_are_dropped() {
        let base = toml::to_string(&super::default()).unwrap();
        for extra in ["DisableHostMigration = true\n", "\n[Beta]\nHostMigration = false\n"] {
            let old = if extra.starts_with('\n') { format!("{base}{extra}") } else { format!("{extra}{base}") };
            let back: Config = toml::from_str(&old).unwrap_or_else(|e| panic!("{extra}: {e}"));
            assert!(back.beta.is_off());
            assert!(!toml::to_string(&back).unwrap().contains("HostMigration"), "{extra} written back");
        }
    }

    #[test]
    fn chat_relay_is_on_unless_turned_off() {
        let mut cfg = super::default();
        assert!(cfg.chat_relay, "on by default");
        assert!(!toml::to_string(&cfg).unwrap().contains("ChatRelay"), "nothing written while on");
        cfg.chat_relay = false;
        let written = toml::to_string(&cfg).unwrap();
        assert!(written.contains("ChatRelay = false"), "{written}");
        assert!(!toml::from_str::<Config>(&written).unwrap().chat_relay);
    }

    #[test]
    fn quick_start_lobby_is_off_unless_set_and_reads_svm_or_coop() {
        let mut cfg = super::default();
        assert_eq!(cfg.quick_start_lobby, None);
        assert!(!toml::to_string(&cfg).unwrap().contains("QuickStartLobby"), "unset isn't written");
        for (lobby, text) in [(QuickStartLobby::Svm, "QuickStartLobby = \"svm\""), (QuickStartLobby::Coop, "QuickStartLobby = \"coop\"")] {
            cfg.quick_start_lobby = Some(lobby);
            let written = toml::to_string(&cfg).unwrap();
            assert!(written.contains(text), "{written}");
            let back: Config = toml::from_str(&written).unwrap();
            assert_eq!(back.quick_start_lobby, Some(lobby));
        }
        let written = toml::to_string(&cfg).unwrap();
        let with = |value: &str| toml::from_str::<Config>(&written.replace("QuickStartLobby = \"coop\"", &format!("QuickStartLobby = {value}"))).map(|c| c.quick_start_lobby);
        assert_eq!(with("\"SvM\"").unwrap(), Some(QuickStartLobby::Svm), "any case");
        // Off, not a guess, and never the whole file refused over it (the game would start
        // without its config).
        for value in ["\"hub\"", "\"\"", "1", "true"] {
            assert_eq!(with(value).unwrap(), None, "{value}");
        }
    }

    #[test]
    fn a_chat_toast_this_build_doesnt_know_keeps_its_default() {
        let mut cfg = super::default();
        cfg.notifications.lobby = ChatToasts::Never;
        cfg.notifications.direct = ChatToasts::OnlyMentions;
        let written = toml::to_string(&cfg).unwrap();
        let back: Config = toml::from_str(&written).unwrap();
        assert_eq!(back.notifications, cfg.notifications, "{written}");
        // A newer launcher's choice, or a typo: that room's default, the rest as written, and
        // never the whole file refused over it.
        let odd = written.replace("Lobby = \"Never\"", "Lobby = \"WhenFriendsSpeak\"");
        assert_ne!(odd, written);
        let back: Config = toml::from_str(&odd).unwrap();
        assert_eq!((back.notifications.lobby, back.notifications.direct), (ChatToasts::Always, ChatToasts::OnlyMentions));
        assert_eq!(
            toml::from_str::<Config>(&written.replace("[Notifications]", "Notifications = 3\n[Old]"))
                .map(|c| c.notifications)
                .ok(),
            Some(Notifications::default())
        );
    }

    #[test]
    fn chat_toasts_default_per_room_and_are_written_only_when_changed() {
        let mut cfg = super::default();
        assert_eq!((cfg.notifications.global, cfg.notifications.direct), (ChatToasts::OutsideMatches, ChatToasts::Always));
        assert!(!toml::to_string(&cfg).unwrap().contains("Notifications"), "the default isn't written");
        cfg.notifications.global = ChatToasts::OnlyMentions;
        let back: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.notifications.global, ChatToasts::OnlyMentions);
        assert_eq!(back.notifications.lobby, ChatToasts::Always);
        assert!(ChatToasts::OutsideMatches.shows(true, true), "a mention in a match");
        assert!(!ChatToasts::OutsideMatches.shows(false, true));
        assert!(ChatToasts::OutsideMatches.shows(false, false));
        assert!(!ChatToasts::OnlyMentions.shows(false, false));
    }

    #[test]
    fn adapter_names_match_like_windows_would() {
        assert!(adapter_name_matches("Game VPN", "Game VPN"));
        assert!(adapter_name_matches("Game VPN", "game vpn"));
        assert!(adapter_name_matches("Game VPN", "Game VPN - 10.8.1.2"), "upstream launcher's picker format");
        assert!(adapter_name_matches("Ethernet - Virtual", "Ethernet - Virtual"), "only an IP suffix is stripped");
        assert!(!adapter_name_matches("Radmin VPN", "Game VPN"));
        assert!(!adapter_name_matches("Game VPN 2", "Game VPN"));
    }

    #[test]
    fn overrides_win_over_uplay_toml() {
        let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        cfg.user.cd_keys.push("KEEP-ME".into());
        let overrides: Overrides = toml::from_str(
            r#"
ConfigServer = "10.8.0.10"
ApiServer = "http://10.8.0.10:50051"
[User]
Username = "Kiwi"
Password = "secret"
[Networking]
Adapter = "Game VPN"
RequireAdapter = true
[Managed]
By = "Community Hub"
HelpText = "Open Community Hub and check the server is online."
"#,
        )
        .unwrap();
        overrides.apply(&mut cfg);
        assert_eq!(cfg.config_server.as_deref(), Some("10.8.0.10"));
        assert_eq!(cfg.api_server.as_str(), "http://10.8.0.10:50051/");
        assert_eq!(cfg.user.username, "Kiwi");
        assert_eq!(cfg.user.cd_keys, ["KEEP-ME"], "CD keys from uplay.toml survive");
        assert_eq!(cfg.networking.adapter.as_deref(), Some("Game VPN"));
        assert!(cfg.networking.require_adapter);
        let managed = cfg.managed.clone().unwrap();
        assert_eq!(managed.by, "Community Hub");
        assert_eq!(managed.help_text.as_deref(), Some("Open Community Hub and check the server is online."));
        assert!(!toml::to_string(&cfg).unwrap().contains("Community Hub"), "never written to uplay.toml");

        // An empty override file changes nothing.
        let before = cfg.clone();
        toml::from_str::<Overrides>("").unwrap().apply(&mut cfg);
        assert_eq!(cfg, before);
    }

    #[test]
    fn sprint_turn_fix_is_opt_in_and_round_trips() {
        let mut cfg = super::default();
        assert!(!cfg.sprint_turn_fix);
        assert!(!toml::to_string(&cfg).unwrap().contains("SprintTurnFix"));

        cfg.sprint_turn_fix = true;
        let text = toml::to_string(&cfg).unwrap();
        assert!(text.contains("SprintTurnFix = true"));
        let mut back: Config = toml::from_str(&text).unwrap();
        assert!(back.sprint_turn_fix);
        back.sprint_turn_fix = false;
        let off = toml::to_string(&back).unwrap();
        assert!(!off.contains("SprintTurnFix"));
        assert!(!toml::from_str::<Config>(&off).unwrap().sprint_turn_fix);
    }

    #[test]
    fn nat_settings_default_to_automatic_and_stay_out_of_the_file() {
        let mut cfg = super::default();
        assert_eq!(cfg.networking.nat, super::NatMode::Auto);
        assert!(cfg.networking.port_mapping);
        assert!(!toml::to_string(&cfg).unwrap().contains("Nat"), "defaults aren't written");
        cfg.networking.nat = super::NatMode::Relay;
        cfg.networking.port_mapping = false;
        let text = toml::to_string(&cfg).unwrap();
        let back: super::Config = toml::from_str(&text).unwrap();
        assert_eq!((back.networking.nat, back.networking.port_mapping), (super::NatMode::Relay, false));
        let old: super::Networking = toml::from_str("Adapter = \"Ethernet\"").unwrap();
        assert_eq!((old.nat, old.port_mapping), (super::NatMode::Auto, true));
    }

    #[test]
    fn upstream_configs_still_parse() {
        let cfg: Config = toml::from_str(
            r#"
ApiServer = "http://10.8.0.10:50051"
[User]
Username = "Nexus"
Password = "pw"
[Networking]
IpAddress = "10.8.1.2"
Adapter = "Game VPN - 10.8.1.2"
"#,
        )
        .unwrap();
        assert!(!cfg.networking.require_adapter);
        assert!(!toml::to_string(&cfg).unwrap().contains("RequireAdapter"), "not written unless set");
    }

    #[test]
    pub fn test_default_config() {
        let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        println!("{}", toml::to_string_pretty(&cfg).unwrap());
    }
}
